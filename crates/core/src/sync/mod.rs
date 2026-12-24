#![forbid(unsafe_code)]

//! Sync engine — coordinator + per-provider worker state machine.
//!
//! See docs/ModelMeter_Sync_Engine.md for the full specification.
//!
//! # Architecture
//!
//! `SyncCoordinator` is a clonable handle wrapping `Arc<Inner>`. `Inner` holds
//! the shared mutable state (a `tokio::sync::Mutex<CoordState>`), the DB, the
//! secret store, a concurrency semaphore, and a broadcast channel for
//! `ProviderSyncComplete` events.
//!
//! Workers are not long-lived tasks. Instead the coordinator maintains a
//! `HashMap<i64, WorkerState>` and spawns ad-hoc `tokio` tasks when a provider
//! needs syncing. WaitingToRetry is handled within the same spawned task: the
//! task drops its semaphore permit, sleeps `max(30s, Retry-After)`, atomically
//! rechecks state, and re-acquires the permit before retrying. A concurrent
//! `dispatch_providers` call that sees `WaitingToRetry` atomically transitions
//! the state to `Running` and spawns a fresh task; the sleeping task then sees
//! a non-WaitingToRetry state and exits without duplicating work.
//!
//! # Claude subscriptions
//!
//! `claude_code` providers have their own schedule: at most one check every
//! five minutes each, spread out instead of all at once. A second loop asks
//! `Subscriptions` which one is due, and the scheduled rounds leave them out.
//! Pausing, manual triggers, states and events work as for any provider.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{broadcast, Mutex, Semaphore};
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::alerts;
use crate::config::AppConfig;
use crate::crud::{self, SyncFailure};
use crate::db::Database;
use crate::providers::{
    build_provider, floor_to_day, unix_now, KeyHintProbe, Provider, ProviderError, ProviderRow,
    TimeRange, UsageRecord,
};
use crate::secrets::SecretStore;
use crate::subscriptions::{store::PROVIDER_TYPE as CLAUDE_SUBSCRIPTION, CheckOutcome, Subscriptions};

/// How far back the first sync of a provider reads (seconds).
const INITIAL_BACKFILL_SECS: i64 = 30 * 24 * 3600;

/// Stored cost history is fetched again in pieces of this length (seconds), so
/// that one report stays small enough to be answered.
const COST_HISTORY_PIECE_SECS: i64 = 30 * 86_400;

/// Least time between two attempts to fetch the cost history again (seconds).
const COST_HISTORY_RETRY_SECS: i64 = 86_400;

/// Time between two looks at whether a Claude subscription is due. Each look
/// starts at most one check, so this is also what keeps checks apart.
const SUBSCRIPTION_TICK: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Emitted after a worker transitions out of Running/WaitingToRetry.
/// Fired once per provider per sync run, after the DB write commits — the
/// outcome (success, or the failure reason and streak) is already stored on
/// the provider row when this is sent.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProviderSyncComplete {
    pub provider_id: i64,
    /// `"succeeded"` or `"failed"`.
    pub status: &'static str,
    /// Populated on failure: `"<kind> (<technical detail>)"`, prefixed with
    /// `"transient_exhausted: "` when the one automatic retry also failed.
    /// For display use `message`; for logic use `error_kind`.
    pub reason: Option<String>,
    /// Populated on failure: the failure category, same value as the
    /// provider row's `last_error_kind`.
    pub error_kind: Option<String>,
    /// Populated on failure: plain-language sentence, same value as the
    /// provider row's `last_error_message`.
    pub message: Option<String>,
    /// Unix UTC seconds.
    pub timestamp: i64,
}

/// Snapshot returned by `get_status`. Used by the dashboard indicator.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SyncStatus {
    /// Whether background sync is paused for *all* providers. Individual
    /// providers can also be paused; that is on the provider row
    /// (`sync_paused`), not here.
    pub paused: bool,
    /// When the last scheduled (or launch) sync round was dispatched, unix
    /// UTC seconds. `None` before the first one.
    pub last_tick_at: Option<i64>,
    /// When the next scheduled sync round is due, unix UTC seconds. `None`
    /// while sync is paused globally or before the coordinator has started.
    /// Providers that are individually paused are skipped by that round.
    pub next_sync_at: Option<i64>,
    /// Seconds between scheduled sync rounds (the configured interval this
    /// coordinator was started with).
    pub interval_seconds: u64,
    /// `"green"` | `"amber"` | `"spinner"` | `"grey"`.
    pub indicator: &'static str,
    pub providers: HashMap<i64, ProviderSyncStateDto>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ProviderSyncStateDto {
    /// `"idle"` | `"running"` | `"waiting_to_retry"` | `"succeeded"` | `"failed"`.
    pub state: &'static str,
    /// Populated in the `"failed"` state; same format as
    /// `ProviderSyncComplete::reason`. The persisted, user-facing reason is on
    /// the provider row (`last_error_message`).
    pub reason: Option<String>,
}

/// Error returned when a trigger command is rejected.
#[derive(Debug, PartialEq, Eq, thiserror::Error, serde::Serialize)]
pub enum SyncTriggerError {
    #[error("sync is paused")]
    Paused,
    #[error("sync is paused for this provider")]
    ProviderPaused(i64),
    #[error("unknown provider id: {0}")]
    UnknownProvider(i64),
}

/// Builds the live provider client for a row. The default is
/// `providers::build_provider` (registry + OS keystore); tests substitute a
/// factory that returns a scripted provider or a real adapter pointed at a
/// mock HTTP server.
pub type ProviderFactory = Arc<
    dyn Fn(&ProviderRow, &SecretStore) -> Result<(Box<dyn Provider>, KeyHintProbe)>
        + Send
        + Sync,
>;

// ---------------------------------------------------------------------------
// Internal state
// ---------------------------------------------------------------------------

enum WorkerState {
    Idle,
    Running,
    WaitingToRetry,
    Succeeded,
    Failed { reason: String },
}

impl WorkerState {
    fn as_str(&self) -> &'static str {
        match self {
            WorkerState::Idle => "idle",
            WorkerState::Running => "running",
            WorkerState::WaitingToRetry => "waiting_to_retry",
            WorkerState::Succeeded => "succeeded",
            WorkerState::Failed { .. } => "failed",
        }
    }
}

struct CoordState {
    providers: HashMap<i64, WorkerState>,
    paused: bool,
    last_tick_at: Option<i64>,
    /// When the tick loop will next fire (unix UTC seconds). `None` until
    /// `start()` has run.
    next_tick_at: Option<i64>,
    /// Tracks the last time a manual trigger was accepted, to enforce a
    /// minimum cooldown between back-to-back manual syncs.
    last_manual_trigger_at: Option<Instant>,
}

struct Inner {
    db: Database,
    secrets: SecretStore,
    cfg: AppConfig,
    factory: ProviderFactory,
    state: Mutex<CoordState>,
    semaphore: Arc<Semaphore>,
    events: broadcast::Sender<ProviderSyncComplete>,
    /// `None` in tests that have no Claude subscriptions.
    subscriptions: Option<Subscriptions>,
}

// ---------------------------------------------------------------------------
// SyncCoordinator
// ---------------------------------------------------------------------------

/// Clonable handle to the sync coordinator.
///
/// Create with `SyncCoordinator::new`, then call `start()` once to initialise
/// worker states from the database and start the background tick loop.
#[derive(Clone)]
pub struct SyncCoordinator {
    inner: Arc<Inner>,
}

impl SyncCoordinator {
    /// Creates the coordinator.
    ///
    /// Returns the coordinator plus a broadcast receiver for
    /// `ProviderSyncComplete` events. The Tauri layer subscribes to this
    /// receiver and re-emits events to the frontend.
    pub fn new(
        db: Database,
        secrets: SecretStore,
        cfg: AppConfig,
    ) -> (Self, broadcast::Receiver<ProviderSyncComplete>) {
        Self::build(db, secrets, cfg, Arc::new(build_provider), None)
    }

    /// Like `new`, and also keeps Claude subscriptions up to date.
    pub fn with_subscriptions(
        db: Database,
        secrets: SecretStore,
        cfg: AppConfig,
        subscriptions: Subscriptions,
    ) -> (Self, broadcast::Receiver<ProviderSyncComplete>) {
        Self::build(db, secrets, cfg, Arc::new(build_provider), Some(subscriptions))
    }

    /// Like `new`, but builds provider clients with `factory` instead of the
    /// registry. This is the seam tests use to run the real sync path against
    /// a scripted provider or a mock HTTP server.
    pub fn with_provider_factory(
        db: Database,
        secrets: SecretStore,
        cfg: AppConfig,
        factory: ProviderFactory,
    ) -> (Self, broadcast::Receiver<ProviderSyncComplete>) {
        Self::build(db, secrets, cfg, factory, None)
    }

    fn build(
        db: Database,
        secrets: SecretStore,
        cfg: AppConfig,
        factory: ProviderFactory,
        subscriptions: Option<Subscriptions>,
    ) -> (Self, broadcast::Receiver<ProviderSyncComplete>) {
        let max_concurrent = cfg.sync.max_concurrent_profiles as usize;
        let (events_tx, events_rx) = broadcast::channel(128);
        let inner = Arc::new(Inner {
            db,
            secrets,
            cfg: cfg.clone(),
            factory,
            state: Mutex::new(CoordState {
                providers: HashMap::new(),
                paused: cfg.sync.paused,
                last_tick_at: None,
                next_tick_at: None,
                last_manual_trigger_at: None,
            }),
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            events: events_tx,
            subscriptions,
        });
        (SyncCoordinator { inner }, events_rx)
    }

    /// Loads providers from the database, initialises worker states, fires the
    /// launch sync (unless paused), and starts the tick loop.
    ///
    /// Must be called exactly once after construction.
    pub async fn start(&self) -> Result<()> {
        let providers = self.inner.db.with_conn(crud::list_providers)?;
        let provider_ids: Vec<i64> =
            providers.iter().filter(|p| !is_subscription(p)).map(|p| p.id).collect();

        {
            let mut state = self.inner.state.lock().await;
            for p in &providers {
                // The launch sync gives the others a new state; a subscription
                // may not be due for minutes.
                let ws = if is_subscription(p) { stored_state(p) } else { WorkerState::Idle };
                state.providers.insert(p.id, ws);
            }
        }

        // Launch sync: immediate first tick unless paused or no providers.
        if !self.inner.state.lock().await.paused && !provider_ids.is_empty() {
            self.dispatch_providers(provider_ids).await;
            self.inner.state.lock().await.last_tick_at = Some(unix_now());
        }

        let secs = self.inner.cfg.sync.interval_seconds;
        self.inner.state.lock().await.next_tick_at = Some(unix_now() + secs as i64);

        // Tick loop.
        let coord = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(secs));
            // MissedTickBehavior::Delay: if a tick takes longer than the
            // interval, the next tick fires one interval *after it finishes*,
            // not immediately. This prevents burst ticks after suspend/resume.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // discard first immediate tick (launch sync above)
            loop {
                ticker.tick().await;
                let paused = {
                    let mut state = coord.inner.state.lock().await;
                    // The ticker keeps running while paused, so this stays
                    // the time of the next round whenever sync is resumed.
                    state.next_tick_at = Some(unix_now() + secs as i64);
                    state.paused
                };
                if paused {
                    continue;
                }
                let subscriptions = coord.provider_flags().subscriptions;
                let ids: Vec<i64> = {
                    let state = coord.inner.state.lock().await;
                    state.providers.keys().copied().filter(|id| !subscriptions.contains(id)).collect()
                };
                coord.dispatch_providers(ids).await;
                coord.inner.state.lock().await.last_tick_at = Some(unix_now());
            }
        });

        if let Some(subscriptions) = self.inner.subscriptions.clone() {
            let coord = self.clone();
            tokio::spawn(async move {
                loop {
                    if !coord.inner.state.lock().await.paused {
                        if let Some(id) = subscriptions.next_due().await {
                            coord.dispatch_providers(vec![id]).await;
                        }
                    }
                    tokio::select! {
                        () = tokio::time::sleep(SUBSCRIPTION_TICK) => {}
                        () = subscriptions.woken() => {}
                    }
                }
            });
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Public API
    // -----------------------------------------------------------------------

    /// Global manual refresh: bumps every eligible worker to Running.
    ///
    /// Calls within 30 seconds of a previous accepted trigger are silently
    /// coalesced — the in-flight sync already covers the period.
    pub async fn trigger_all(&self) -> Result<(), SyncTriggerError> {
        const MANUAL_COOLDOWN: Duration = Duration::from_secs(30);
        let ids: Vec<i64> = {
            let mut state = self.inner.state.lock().await;
            if state.paused {
                return Err(SyncTriggerError::Paused);
            }
            if let Some(last) = state.last_manual_trigger_at {
                if last.elapsed() < MANUAL_COOLDOWN {
                    return Ok(());
                }
            }
            state.last_manual_trigger_at = Some(Instant::now());
            state.providers.keys().copied().collect()
        };
        self.refresh_requested(&ids);
        self.dispatch_providers(ids).await;
        Ok(())
    }

    /// Manual refresh of a single provider.
    ///
    /// Rejected with `Paused` while sync is paused globally, with
    /// `ProviderPaused` while this provider is paused individually, and with
    /// `UnknownProvider` for an id the coordinator does not track. If the
    /// provider is already syncing the request is coalesced into that run.
    pub async fn trigger_provider(&self, provider_id: i64) -> Result<(), SyncTriggerError> {
        {
            let state = self.inner.state.lock().await;
            if state.paused {
                return Err(SyncTriggerError::Paused);
            }
            if !state.providers.contains_key(&provider_id) {
                return Err(SyncTriggerError::UnknownProvider(provider_id));
            }
        }
        if self.provider_flags().paused.contains(&provider_id) {
            return Err(SyncTriggerError::ProviderPaused(provider_id));
        }
        self.refresh_requested(&[provider_id]);
        self.dispatch_providers(vec![provider_id]).await;
        Ok(())
    }

    /// The user asked for these; see [`Subscriptions::refresh_requested`].
    fn refresh_requested(&self, ids: &[i64]) {
        if let Some(subscriptions) = &self.inner.subscriptions {
            subscriptions.refresh_requested(ids);
        }
    }

    /// Refreshes a Claude subscription and waits until that is done. Returns
    /// whether it was checked: `false` means that the last check was less than
    /// five minutes ago, so the stored reading stands.
    ///
    /// Rejected like [`Self::trigger_provider`].
    pub async fn refresh_subscription(&self, provider_id: i64) -> Result<bool, SyncTriggerError> {
        let attempted_at = || {
            blocking(|| self.inner.db.with_conn(|c| crud::get_provider(c, provider_id)))
                .ok()
                .flatten()
                .and_then(|p| p.last_sync_attempted_at)
        };
        let before = attempted_at();
        let mut events = self.inner.events.subscribe();
        self.trigger_provider(provider_id).await?;
        // Every check ends with an event, unless the subscription is paused or
        // removed meanwhile; then the state tells.
        while matches!(
            self.inner.state.lock().await.providers.get(&provider_id),
            Some(WorkerState::Running)
        ) {
            let _ = tokio::time::timeout(Duration::from_secs(1), events.recv()).await;
        }
        Ok(attempted_at() != before)
    }

    /// Per-widget manual refresh: bumps only the listed providers.
    /// Individually paused providers in the list are skipped.
    pub async fn trigger_for_providers(
        &self,
        provider_ids: Vec<i64>,
    ) -> Result<(), SyncTriggerError> {
        {
            let state = self.inner.state.lock().await;
            if state.paused {
                return Err(SyncTriggerError::Paused);
            }
            for id in &provider_ids {
                if !state.providers.contains_key(id) {
                    return Err(SyncTriggerError::UnknownProvider(*id));
                }
            }
        }
        self.refresh_requested(&provider_ids);
        self.dispatch_providers(provider_ids).await;
        Ok(())
    }

    /// Switches the coordinator to Paused. In-flight workers finish naturally.
    pub async fn pause(&self) {
        self.inner.state.lock().await.paused = true;
    }

    /// Switches the coordinator to Active. Restarts scheduling from now.
    pub async fn resume(&self) {
        self.inner.state.lock().await.paused = false;
    }

    /// Returns a snapshot of current state for the dashboard indicator.
    pub async fn get_status(&self) -> SyncStatus {
        let state = self.inner.state.lock().await;
        compute_status(&state, self.inner.cfg.sync.interval_seconds)
    }

    /// Called by the Tauri command layer when a new provider is created.
    /// Adds a worker and triggers an immediate sync.
    pub async fn on_provider_added(&self, provider_id: i64) {
        let paused = {
            let mut state = self.inner.state.lock().await;
            state.providers.insert(provider_id, WorkerState::Idle);
            state.paused
        };
        if !paused {
            self.dispatch_providers(vec![provider_id]).await;
        }
    }

    /// Called by the Tauri command layer when a provider is deleted.
    /// Removes the worker entry; any in-flight task discards its results.
    pub async fn on_provider_deleted(&self, provider_id: i64) {
        self.inner.state.lock().await.providers.remove(&provider_id);
        if let Some(subscriptions) = &self.inner.subscriptions {
            subscriptions.forget(provider_id);
        }
    }

    /// Called when a provider is paused individually. Returns its worker to
    /// Idle (unless a sync is in flight, which finishes naturally) so a paused
    /// provider's old failure does not keep the global indicator amber.
    pub async fn on_provider_paused(&self, provider_id: i64) {
        let mut state = self.inner.state.lock().await;
        if matches!(
            state.providers.get(&provider_id),
            Some(WorkerState::Succeeded | WorkerState::Failed { .. } | WorkerState::WaitingToRetry)
        ) {
            state.providers.insert(provider_id, WorkerState::Idle);
        }
    }

    /// Which providers are paused, and which are Claude subscriptions. The
    /// database is the source of truth, so this is read at every dispatch
    /// rather than cached. If the read fails nothing is treated as paused; the
    /// sync task re-checks the flag on the row it loads.
    fn provider_flags(&self) -> ProviderFlags {
        let rows = blocking(|| self.inner.db.with_conn(crud::list_providers)).unwrap_or_else(|e| {
            warn!(%e, "could not read per-provider pause flags");
            Vec::new()
        });
        let ids = |keep: fn(&ProviderRow) -> bool| {
            rows.iter().filter(|p| keep(p)).map(|p| p.id).collect()
        };
        ProviderFlags { paused: ids(|p| p.sync_paused), subscriptions: ids(is_subscription) }
    }

    // -----------------------------------------------------------------------
    // Internal dispatch
    // -----------------------------------------------------------------------

    /// Locks the state and transitions each eligible worker to Running, then
    /// spawns sync tasks. Called with the Mutex *not* held.
    ///
    /// Providers that are individually paused are never started, whatever
    /// asked for the dispatch (launch, scheduled tick, "sync all", retry).
    async fn dispatch_providers(&self, ids: Vec<i64>) {
        let flags = self.provider_flags();
        let to_start: Vec<i64> = {
            let mut state = self.inner.state.lock().await;
            let mut to_start = Vec::new();
            for id in ids {
                if flags.paused.contains(&id) {
                    continue;
                }
                match state.providers.get(&id) {
                    Some(WorkerState::Running) => { /* coalesce: skip */ }
                    Some(
                        WorkerState::Idle
                        | WorkerState::WaitingToRetry
                        | WorkerState::Succeeded
                        | WorkerState::Failed { .. },
                    ) => {
                        // Atomically transition to Running before releasing the lock.
                        // The sleeping retry task checks state while holding the lock
                        // and will see Running, preventing a duplicate run.
                        state.providers.insert(id, WorkerState::Running);
                        to_start.push(id);
                    }
                    None => { /* provider was deleted */ }
                }
            }
            to_start
        };

        for id in to_start {
            let coord = self.clone();
            match self.inner.subscriptions.clone().filter(|_| flags.subscriptions.contains(&id)) {
                Some(subs) => tokio::spawn(async move { coord.run_subscription_check(id, subs).await }),
                None => tokio::spawn(async move { coord.run_provider_sync(id).await }),
            };
        }
    }

    /// Checks a Claude subscription. `Subscriptions` records the outcome on
    /// the provider row; this updates the worker state and sends the event.
    async fn run_subscription_check(&self, provider_id: i64, subscriptions: Subscriptions) {
        match subscriptions.check(provider_id).await {
            CheckOutcome::Ok => {
                self.set_state(provider_id, WorkerState::Succeeded).await;
                self.emit_succeeded(provider_id);
                info!(provider_id, "claude subscription checked");
            }
            CheckOutcome::Failed(failure) => {
                // Not the detail: it can quote Claude Code's error output.
                warn!(provider_id, kind = %failure.kind, message = %failure.message,
                      "claude subscription check failed");
                let reason = format!("{} ({})", failure.kind, failure.detail);
                self.end_failed(provider_id, failure, reason, unix_now()).await;
            }
            CheckOutcome::NotDue => {
                // The outcome of the last check still stands; report that, for
                // whoever is waiting for this one.
                let db = &self.inner.db;
                let row = blocking(|| db.with_conn(|c| crud::get_provider(c, provider_id)));
                let Ok(Some(row)) = row else {
                    self.set_state(provider_id, WorkerState::Idle).await;
                    return;
                };
                match stored_state(&row) {
                    WorkerState::Failed { reason } => {
                        let failure = SyncFailure {
                            kind: row.last_error_kind.unwrap_or_default(),
                            message: row.last_error_message.unwrap_or_default(),
                            detail: row.last_error_detail.unwrap_or_default(),
                        };
                        let at = row.last_sync_attempted_at.unwrap_or_else(unix_now);
                        self.end_failed(provider_id, failure, reason, at).await;
                    }
                    ws => {
                        self.set_state(provider_id, ws).await;
                        self.emit_succeeded(provider_id);
                    }
                }
            }
            CheckOutcome::Paused => self.set_state(provider_id, WorkerState::Idle).await,
            CheckOutcome::Gone => {
                self.inner.state.lock().await.providers.remove(&provider_id);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Provider sync execution
    // -----------------------------------------------------------------------

    async fn run_provider_sync(&self, provider_id: i64) {
        // Acquire the semaphore before making any HTTP calls.
        let permit = Arc::clone(&self.inner.semaphore)
            .acquire_owned()
            .await
            .expect("semaphore should never close");

        match self.do_provider_sync(provider_id).await {
            SyncOutcome::Success => {
                self.set_state(provider_id, WorkerState::Succeeded).await;
                self.emit_succeeded(provider_id);
                info!(provider_id, "provider sync succeeded");
            }

            SyncOutcome::ProviderGone => {
                // Provider was deleted while in flight. Remove the worker state
                // entry if it still exists (may already be gone).
                self.inner.state.lock().await.providers.remove(&provider_id);
            }

            SyncOutcome::Skipped => {
                // Paused between dispatch and execution: nothing ran, nothing
                // to record.
                self.set_state(provider_id, WorkerState::Idle).await;
            }

            SyncOutcome::PermanentFailure { failure } => {
                error!(provider_id, kind = %failure.kind, detail = %failure.detail,
                       "provider sync failed permanently");
                self.finish_failed(provider_id, failure, false).await;
            }

            SyncOutcome::TransientFailure { retry_after_secs, failure } => {
                let wait_secs = retry_after_secs.max(30);
                warn!(provider_id, wait_secs, kind = %failure.kind, detail = %failure.detail,
                      "transient failure; will retry once");

                // Release semaphore during the retry wait per the spec.
                drop(permit);

                let until = Instant::now() + Duration::from_secs(wait_secs);
                {
                    let mut state = self.inner.state.lock().await;
                    if state.providers.contains_key(&provider_id) {
                        state.providers.insert(provider_id, WorkerState::WaitingToRetry);
                    } else {
                        return; // provider deleted
                    }
                }

                tokio::time::sleep_until(until).await;

                // Atomically check that state is still WaitingToRetry and
                // transition to Running. If a manual refresh already changed
                // the state (and spawned a new task), bail out here.
                {
                    let mut state = self.inner.state.lock().await;
                    match state.providers.get(&provider_id) {
                        Some(WorkerState::WaitingToRetry) => {
                            state.providers.insert(provider_id, WorkerState::Running);
                        }
                        _ => return, // manual refresh, paused, or provider gone
                    }
                }

                // Re-acquire semaphore for the one-shot retry.
                let _retry_permit = Arc::clone(&self.inner.semaphore)
                    .acquire_owned()
                    .await
                    .expect("semaphore should never close");

                match self.do_provider_sync(provider_id).await {
                    SyncOutcome::Success => {
                        if matches!(
                            self.inner.state.lock().await.providers.get(&provider_id),
                            Some(WorkerState::Running)
                        ) {
                            self.set_state(provider_id, WorkerState::Succeeded).await;
                        }
                        self.emit_succeeded(provider_id);
                    }
                    SyncOutcome::ProviderGone => {
                        self.inner.state.lock().await.providers.remove(&provider_id);
                    }
                    SyncOutcome::Skipped => {
                        self.set_state(provider_id, WorkerState::Idle).await;
                    }
                    SyncOutcome::TransientFailure { failure, .. }
                    | SyncOutcome::PermanentFailure { failure } => {
                        warn!(provider_id, kind = %failure.kind, detail = %failure.detail,
                              "retry also failed; provider in failed state");
                        self.finish_failed(provider_id, failure, true).await;
                    }
                }
            }
        }
    }

    /// Ends a sync run that failed: persists the failure on the provider row
    /// (reason, attempt time, streak), moves the worker to Failed, then emits
    /// the completion event — in that order, so a listener that reloads the
    /// provider on the event sees the stored reason.
    ///
    /// One call = one failed *run*. A transient error that is followed by the
    /// automatic retry is a single run, recorded once with the retry's error.
    async fn finish_failed(&self, provider_id: i64, failure: SyncFailure, retried: bool) {
        let (failure, reason) = if retried {
            let reason = format!("transient_exhausted: {} ({})", failure.kind, failure.detail);
            let failure = SyncFailure {
                detail: format!(
                    "retried once after a temporary failure; last error: {}",
                    failure.detail
                ),
                ..failure
            };
            (failure, reason)
        } else {
            let reason = format!("{} ({})", failure.kind, failure.detail);
            (failure, reason)
        };

        let now = unix_now();
        let db = &self.inner.db;
        if let Err(e) = blocking(|| {
            db.with_conn(|c| crud::record_sync_failure(c, provider_id, now, &failure))
        }) {
            warn!(provider_id, %e, "could not record sync failure");
        }

        self.end_failed(provider_id, failure, reason, now).await;
    }

    /// Moves the worker to Failed and emits the completion event. The failure
    /// is already on the provider row.
    async fn end_failed(&self, provider_id: i64, failure: SyncFailure, reason: String, at: i64) {
        self.set_state(provider_id, WorkerState::Failed { reason: reason.clone() }).await;
        self.emit(ProviderSyncComplete {
            provider_id,
            status: "failed",
            reason: Some(reason),
            error_kind: Some(failure.kind),
            message: Some(failure.message),
            timestamp: at,
        });
    }

    fn emit_succeeded(&self, provider_id: i64) {
        self.emit(ProviderSyncComplete {
            provider_id,
            status: "succeeded",
            reason: None,
            error_kind: None,
            message: None,
            timestamp: unix_now(),
        });
    }

    /// Performs the actual HTTP calls + DB write for one provider.
    async fn do_provider_sync(&self, provider_id: i64) -> SyncOutcome {
        let db = &self.inner.db;
        let secrets = &self.inner.secrets;

        // -- Read provider row from DB ----------------------------------------
        // `blocking`: the std::sync::Mutex inside with_conn is a blocking
        // call. On the multi-threaded runtime it is wrapped in block_in_place,
        // which evacuates other futures off this worker thread first, keeping
        // the tokio runtime responsive for IPC.
        let provider_row = match blocking(|| db.with_conn(move |c| crud::get_provider(c, provider_id))) {
            Ok(Some(p)) => p,
            Ok(None) => return SyncOutcome::ProviderGone,
            Err(e) => {
                return SyncOutcome::PermanentFailure {
                    failure: internal_failure(
                        "ModelMeter could not read this provider from its local database.",
                        format!("db: {e:#}"),
                    ),
                }
            }
        };

        // The dispatcher already skips paused providers; this covers a pause
        // that landed between dispatch and now (or during a retry wait).
        if provider_row.sync_paused {
            return SyncOutcome::Skipped;
        }
        // Subscriptions are not read through a provider client. Only reached
        // by a coordinator without `Subscriptions`.
        if is_subscription(&provider_row) {
            return SyncOutcome::Skipped;
        }

        // -- Build the provider client ----------------------------------------
        // The client reads its key from the keystore entry named on this row,
        // so several accounts of one provider type stay separate.
        let (provider, key_probe) = match (self.inner.factory)(&provider_row, secrets) {
            Ok(p) => p,
            Err(e) => {
                return SyncOutcome::PermanentFailure {
                    failure: internal_failure(
                        "ModelMeter does not know how to sync this provider type.",
                        format!("build_provider: {e:#}"),
                    ),
                }
            }
        };

        // -- Determine time range --------------------------------------------
        // Usage resumes from the last successful sync (30-day backfill on the
        // first). Cost is always re-read for the recent look-back window.
        let now_ts = unix_now();
        let start = provider_row.last_sync_succeeded_at.unwrap_or(now_ts - INITIAL_BACKFILL_SECS);
        let range = TimeRange::new(start, now_ts);

        // -- Fetch usage records ---------------------------------------------
        let usage_result = provider.fetch_usage(range).await;

        // Rows that predate key hints get theirs here, from the read the
        // provider just made to sign its requests — no extra keystore access.
        if provider_row.key_hint.is_none() {
            if let Some(hint) = key_probe.observed() {
                if let Err(e) = blocking(|| {
                    db.with_conn(|c| crud::set_provider_key_hint_if_missing(c, provider_id, &hint))
                }) {
                    warn!(provider_id, %e, "could not store key hint (non-fatal)");
                }
            }
        }

        let mut records = match usage_result {
            Ok(r) => r,
            Err(e) => return classify_provider_error(e),
        };

        // Stamp the sync-engine fields before writing.
        for r in &mut records {
            r.provider_id = provider_id;
            r.fetched_at = now_ts;
        }

        // -- Repair stored cost history, if that is pending ------------------
        // Separate from the normal cost request, so that current cost keeps
        // arriving whatever happens here. History that is about to be pruned
        // is not worth fetching.
        let max_days = self.inner.cfg.retention.max_days;
        let mut cost_history = match provider_row.cost_backfill_from {
            Some(from) if cost_history_due(&provider_row, now_ts) => {
                let from = from.max(now_ts - i64::from(max_days) * 86_400);
                Some(fetch_cost_history(provider.as_ref(), provider_id, from, now_ts).await)
            }
            _ => None,
        };
        for r in cost_history.iter_mut().flat_map(|h| h.pieces.iter_mut().flatten()) {
            r.provider_id = provider_id;
            r.fetched_at = now_ts;
        }

        // -- Fetch balance ---------------------------------------------------
        let latest_balance = match provider.fetch_balance().await {
            Ok(Some(b)) => Some(b),
            Ok(None) => None,
            Err(e) if e.is_transient() => return classify_provider_error(e),
            Err(e) => {
                // Non-transient balance failure: log but don't fail the whole
                // sync — usage data is more important.
                warn!(provider_id, %e, "balance fetch failed");
                None
            }
        };

        // -- Read the credit quota --------------------------------------------
        // Only the credits alert needs it, so a failure does not fail the sync;
        // the last reading stands.
        let credits = match provider.fetch_credits().await {
            Ok(credits) => credits,
            Err(e) => {
                warn!(provider_id, %e, "credit reading failed");
                None
            }
        };

        // -- Write everything in a single transaction -----------------------
        // `upsert_usage_records` sums line items that share a (model, bucket),
        // replaces what earlier syncs stored for the same keys, and drops
        // stored cost the provider no longer reports for a re-fetched day —
        // see its doc comment for the exact guarantees.
        // The re-fetched history goes first: where the two overlap, the later
        // write replaces the earlier one.
        let write_result = blocking(|| db.with_transaction(move |tx| {
            if let Some(history) = &cost_history {
                for piece in &history.pieces {
                    crud::upsert_usage_records(tx, piece)?;
                }
                crud::record_cost_backfill(tx, provider_id, history.remaining, now_ts)?;
            }
            crud::upsert_usage_records(tx, &records)?;
            if let Some(bal) = &latest_balance {
                crud::insert_balance(tx, provider_id, bal, now_ts)?;
            }
            if let Some(c) = credits {
                alerts::record_credit_usage(tx, provider_id, c.used, c.limit, c.resets_at, now_ts)?;
            }
            crud::record_sync_success(tx, provider_id, now_ts)?;
            Ok(())
        }));

        if let Err(e) = write_result {
            return SyncOutcome::PermanentFailure {
                failure: internal_failure(
                    "ModelMeter could not save the synced data to its local database.",
                    format!("db write: {e:#}"),
                ),
            };
        }

        // -- Prune old records (outside the transaction) --------------------
        // PRAGMA page_count / page_size cannot be used within an active
        // SQLCipher write transaction, so pruning runs on the connection
        // directly after the commit. Failure is non-fatal.
        let max_size_mb = self.inner.cfg.retention.max_size_mb;
        if let Err(e) = blocking(|| {
            db.with_conn(|c| crud::prune_old_records(c, max_days, max_size_mb))
        }) {
            warn!(provider_id, %e, "prune_old_records failed (non-fatal)");
        }

        SyncOutcome::Success
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    async fn set_state(&self, provider_id: i64, ws: WorkerState) {
        let mut state = self.inner.state.lock().await;
        if state.providers.contains_key(&provider_id) {
            state.providers.insert(provider_id, ws);
        }
    }

    fn emit(&self, event: ProviderSyncComplete) {
        // send() fails only if there are no receivers — that is safe to ignore.
        let _ = self.inner.events.send(event);
    }

}

struct ProviderFlags {
    paused: HashSet<i64>,
    subscriptions: HashSet<i64>,
}

/// What fetching the cost history again has brought.
struct CostHistory {
    /// The records of each piece that was fetched.
    pieces: Vec<Vec<UsageRecord>>,
    /// Start of the earliest piece that is still missing.
    remaining: Option<i64>,
}

/// Whether to try the pending repair in this sync. (A last attempt in the
/// future means that the clock was changed.)
fn cost_history_due(p: &ProviderRow, now: i64) -> bool {
    p.cost_backfill_tried_at
        .is_none_or(|tried| !(0..COST_HISTORY_RETRY_SECS).contains(&(now - tried)))
}

/// Fetches daily cost for `[from, until)` again, piece by piece. A failure
/// never fails the sync; what could not be fetched is left for a later attempt.
async fn fetch_cost_history(
    provider: &dyn Provider,
    provider_id: i64,
    from: i64,
    until: i64,
) -> CostHistory {
    let mut history = CostHistory { pieces: Vec::new(), remaining: None };
    let mut start = floor_to_day(from);
    while start < until {
        let mut end = start + COST_HISTORY_PIECE_SECS;
        if until - end < 86_400 {
            end = until; // no request for less than a day
        }
        match provider.fetch_cost_history(start, end).await {
            Ok(records) => history.pieces.push(records),
            Err(
                e @ (ProviderError::AuthInvalid
                | ProviderError::AuthInsufficientPermission { .. }
                | ProviderError::Forbidden { .. }
                | ProviderError::NotFound { .. }),
            ) => {
                info!(provider_id, %e, "this key cannot read cost; no cost history to repair");
                history.remaining = None;
                return history;
            }
            Err(e) => {
                warn!(provider_id, %e, "cost history could not be fetched; will try again later");
                history.remaining = history.remaining.or(Some(start));
                // Later pieces would run into the same outage or rate limit.
                if e.is_transient() {
                    break;
                }
            }
        }
        start = end;
    }
    history
}

fn is_subscription(p: &ProviderRow) -> bool {
    p.provider_type == CLAUDE_SUBSCRIPTION
}

/// The worker state that matches the last recorded outcome.
fn stored_state(p: &ProviderRow) -> WorkerState {
    match p.last_sync_status.as_str() {
        _ if p.sync_paused => WorkerState::Idle,
        "ok" => WorkerState::Succeeded,
        "failed" => {
            let part = |text: &Option<String>| text.clone().unwrap_or_default();
            let reason = format!("{} ({})", part(&p.last_error_kind), part(&p.last_error_detail));
            WorkerState::Failed { reason }
        }
        _ => WorkerState::Idle,
    }
}

/// Runs a short blocking closure (a database call) from async code.
///
/// On the multi-threaded runtime this is `block_in_place`. On a
/// current-thread runtime (used by `#[tokio::test]`), where `block_in_place`
/// would panic, the closure simply runs inline.
pub(crate) fn blocking<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

// ---------------------------------------------------------------------------
// Status computation
// ---------------------------------------------------------------------------

fn compute_status(state: &CoordState, interval_seconds: u64) -> SyncStatus {
    let mut any_running = false;
    let mut any_failed = false;
    let mut any_succeeded = false;

    for ws in state.providers.values() {
        match ws {
            WorkerState::Running | WorkerState::WaitingToRetry => any_running = true,
            WorkerState::Failed { .. } => any_failed = true,
            WorkerState::Succeeded => any_succeeded = true,
            WorkerState::Idle => {}
        }
    }

    let indicator = if state.paused {
        "grey"
    } else if any_running {
        "spinner"
    } else if any_failed {
        "amber"
    } else if any_succeeded {
        "green"
    } else {
        "grey" // no providers, or all Idle (startup before first run)
    };

    let providers = state
        .providers
        .iter()
        .map(|(&id, ws)| {
            (
                id,
                ProviderSyncStateDto {
                    state: ws.as_str(),
                    reason: if let WorkerState::Failed { reason } = ws {
                        Some(reason.clone())
                    } else {
                        None
                    },
                },
            )
        })
        .collect();

    SyncStatus {
        paused: state.paused,
        last_tick_at: state.last_tick_at,
        next_sync_at: if state.paused { None } else { state.next_tick_at },
        interval_seconds,
        indicator,
        providers,
    }
}

// ---------------------------------------------------------------------------
// Outcome types + helpers
// ---------------------------------------------------------------------------

enum SyncOutcome {
    Success,
    TransientFailure { retry_after_secs: u64, failure: SyncFailure },
    PermanentFailure { failure: SyncFailure },
    ProviderGone,
    /// The provider is individually paused; nothing was fetched.
    Skipped,
}

fn classify_provider_error(e: ProviderError) -> SyncOutcome {
    let failure = failure_from_provider_error(&e);
    if e.is_transient() {
        SyncOutcome::TransientFailure {
            retry_after_secs: e.retry_after_seconds().unwrap_or(30),
            failure,
        }
    } else {
        SyncOutcome::PermanentFailure { failure }
    }
}

/// Describes a provider error in the three forms stored on the provider row:
/// category, plain-language sentence, and raw detail (the error's `Display`,
/// which is sanitised by contract and additionally passed through the key
/// redactor).
fn failure_from_provider_error(e: &ProviderError) -> SyncFailure {
    SyncFailure {
        kind: e.kind().to_string(),
        message: e.user_message(),
        detail: crate::logging::redact_if_key(&e.to_string()).into_owned(),
    }
}

/// A failure inside ModelMeter itself (database, unknown provider type).
fn internal_failure(message: &str, detail: String) -> SyncFailure {
    SyncFailure {
        kind: "internal".to_string(),
        message: message.to_string(),
        detail: crate::logging::redact_if_key(&detail).into_owned(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, LogConfig, RetentionConfig, SyncConfig};
    use crate::db::Database;
    use crate::secrets::SecretStore;

    fn test_cfg() -> AppConfig {
        AppConfig {
            sync: SyncConfig {
                interval_seconds: 3600,
                max_concurrent_profiles: 4,
                paused: false,
            },
            retention: RetentionConfig { max_days: 90, max_size_mb: 1024 },
            log: LogConfig { level: "info".to_string() },
            ui: crate::config::UiConfig::default(),
        }
    }

    fn make_coordinator() -> (SyncCoordinator, broadcast::Receiver<ProviderSyncComplete>) {
        let db = Database::open_in_memory().unwrap();
        let secrets = SecretStore::in_memory();
        SyncCoordinator::new(db, secrets, test_cfg())
    }

    #[tokio::test]
    async fn initial_status_is_grey_no_providers() {
        let (coord, _) = make_coordinator();
        let status = coord.get_status().await;
        assert_eq!(status.indicator, "grey");
        assert!(!status.paused);
        assert!(status.providers.is_empty());
    }

    #[tokio::test]
    async fn pause_and_resume() {
        let (coord, _) = make_coordinator();
        coord.pause().await;
        assert!(coord.get_status().await.paused);
        assert_eq!(coord.get_status().await.indicator, "grey");

        coord.resume().await;
        assert!(!coord.get_status().await.paused);
    }

    #[tokio::test]
    async fn trigger_all_rejects_when_paused() {
        let (coord, _) = make_coordinator();
        coord.pause().await;
        let result = coord.trigger_all().await;
        assert!(matches!(result, Err(SyncTriggerError::Paused)));
    }

    #[tokio::test]
    async fn trigger_for_providers_rejects_unknown_id() {
        let (coord, _) = make_coordinator();
        let result = coord.trigger_for_providers(vec![999]).await;
        assert!(matches!(result, Err(SyncTriggerError::UnknownProvider(999))));
    }

    #[tokio::test]
    async fn on_provider_added_and_deleted() {
        let (coord, _) = make_coordinator();
        coord.on_provider_added(42).await;
        {
            let state = coord.inner.state.lock().await;
            assert!(state.providers.contains_key(&42));
        }

        coord.on_provider_deleted(42).await;
        {
            let state = coord.inner.state.lock().await;
            assert!(!state.providers.contains_key(&42));
        }
    }

    #[tokio::test]
    async fn dispatch_skips_running_providers() {
        let (coord, _) = make_coordinator();
        {
            let mut state = coord.inner.state.lock().await;
            state.providers.insert(1, WorkerState::Running);
            state.providers.insert(2, WorkerState::Idle);
        }
        // dispatch_providers transitions eligible workers to Running *before*
        // returning (atomically, inside the lock). Check state immediately
        // without yielding to avoid the spawned task modifying state.
        coord.dispatch_providers(vec![1, 2]).await;
        let state = coord.inner.state.lock().await;
        // Provider 1 was already Running → coalesced (still Running).
        assert_eq!(state.providers[&1].as_str(), "running");
        // Provider 2 was Idle → atomically transitioned to Running.
        assert_eq!(state.providers[&2].as_str(), "running");
    }

    #[tokio::test]
    async fn indicator_green_when_all_succeeded() {
        let (coord, _) = make_coordinator();
        {
            let mut state = coord.inner.state.lock().await;
            state.providers.insert(1, WorkerState::Succeeded);
            state.providers.insert(2, WorkerState::Succeeded);
        }
        assert_eq!(coord.get_status().await.indicator, "green");
    }

    #[tokio::test]
    async fn indicator_amber_when_any_failed() {
        let (coord, _) = make_coordinator();
        {
            let mut state = coord.inner.state.lock().await;
            state.providers.insert(1, WorkerState::Succeeded);
            state.providers.insert(2, WorkerState::Failed { reason: "auth".to_string() });
        }
        assert_eq!(coord.get_status().await.indicator, "amber");
    }

    #[tokio::test]
    async fn indicator_spinner_overrides_amber() {
        let (coord, _) = make_coordinator();
        {
            let mut state = coord.inner.state.lock().await;
            state.providers.insert(1, WorkerState::Running);
            state.providers.insert(2, WorkerState::Failed { reason: "auth".to_string() });
        }
        assert_eq!(coord.get_status().await.indicator, "spinner");
    }

    #[tokio::test]
    async fn indicator_grey_when_paused() {
        let (coord, _) = make_coordinator();
        {
            let mut state = coord.inner.state.lock().await;
            state.providers.insert(1, WorkerState::Succeeded);
            state.paused = true;
        }
        assert_eq!(coord.get_status().await.indicator, "grey");
    }

    // -- State machine transition helpers ------------------------------------

    /// Simulates idle → running by inserting Idle and calling dispatch_providers.
    #[tokio::test]
    async fn idle_transitions_to_running_on_dispatch() {
        let (coord, _) = make_coordinator();
        {
            let mut state = coord.inner.state.lock().await;
            state.providers.insert(10, WorkerState::Idle);
        }
        coord.dispatch_providers(vec![10]).await;
        let state = coord.inner.state.lock().await;
        assert_eq!(state.providers[&10].as_str(), "running");
    }

    /// Simulates the success terminal state by directly setting Succeeded.
    #[tokio::test]
    async fn succeeded_state_produces_green_indicator() {
        let (coord, _) = make_coordinator();
        {
            let mut state = coord.inner.state.lock().await;
            state.providers.insert(1, WorkerState::Succeeded);
        }
        let status = coord.get_status().await;
        assert_eq!(status.indicator, "green");
        assert_eq!(status.providers[&1].state, "succeeded");
    }

    /// Simulates the failure terminal state by directly setting Failed.
    #[tokio::test]
    async fn failed_state_produces_amber_indicator_with_reason() {
        let (coord, _) = make_coordinator();
        {
            let mut state = coord.inner.state.lock().await;
            state.providers.insert(1, WorkerState::Failed { reason: "auth".to_string() });
        }
        let status = coord.get_status().await;
        assert_eq!(status.indicator, "amber");
        assert_eq!(status.providers[&1].state, "failed");
        assert_eq!(status.providers[&1].reason.as_deref(), Some("auth"));
    }

    /// WaitingToRetry also contributes the spinner indicator.
    #[tokio::test]
    async fn waiting_to_retry_shows_spinner() {
        let (coord, _) = make_coordinator();
        {
            let mut state = coord.inner.state.lock().await;
            state.providers.insert(1, WorkerState::WaitingToRetry);
        }
        assert_eq!(coord.get_status().await.indicator, "spinner");
    }

    /// Dispatch transitions WaitingToRetry → Running (manual refresh beats the sleep).
    #[tokio::test]
    async fn waiting_to_retry_transitions_to_running_on_dispatch() {
        let (coord, _) = make_coordinator();
        {
            let mut state = coord.inner.state.lock().await;
            state.providers.insert(1, WorkerState::WaitingToRetry);
        }
        coord.dispatch_providers(vec![1]).await;
        let state = coord.inner.state.lock().await;
        assert_eq!(state.providers[&1].as_str(), "running");
    }

    #[test]
    fn provider_errors_are_classified_for_retry_and_reporting() {
        let outcome = classify_provider_error(ProviderError::AuthInvalid);
        let SyncOutcome::PermanentFailure { failure } = outcome else {
            panic!("an invalid key is a permanent failure");
        };
        assert_eq!(failure.kind, "auth");
        assert_eq!(failure.message, ProviderError::AuthInvalid.user_message());
        assert_eq!(failure.detail, "credential not accepted");

        let outcome =
            classify_provider_error(ProviderError::RateLimited { retry_after_seconds: Some(75) });
        let SyncOutcome::TransientFailure { retry_after_secs, failure } = outcome else {
            panic!("a rate limit is transient");
        };
        assert_eq!(retry_after_secs, 75);
        assert_eq!(failure.kind, "rate_limited");

        for (err, kind) in [
            (ProviderError::Network("connection reset".into()), "network"),
            (ProviderError::RequestTimeout, "timeout"),
            (ProviderError::ServerError { status: 503 }, "server"),
        ] {
            let SyncOutcome::TransientFailure { retry_after_secs, failure } =
                classify_provider_error(err)
            else {
                panic!("{kind} should be transient");
            };
            assert_eq!(retry_after_secs, 30);
            assert_eq!(failure.kind, kind);
        }

        for err in [
            ProviderError::BillingIssue,
            ProviderError::Forbidden { detail: "x".into() },
            ProviderError::MalformedResponse("x".into()),
            ProviderError::ClientError { status: 400, detail: "x".into() },
        ] {
            assert!(matches!(
                classify_provider_error(err),
                SyncOutcome::PermanentFailure { .. }
            ));
        }
    }

    #[test]
    fn failure_detail_never_carries_a_key() {
        let failure = failure_from_provider_error(&ProviderError::ClientError {
            status: 400,
            detail: "bad key sk-ant-admin01-abcdefghijklmnopqrstuvwxyz0123456789".into(),
        });
        assert!(!failure.detail.contains("abcdefghijklmnopqrstuvwxyz"), "{}", failure.detail);
        assert!(!failure.message.contains("sk-"), "{}", failure.message);
    }

    // -- Sync runs against a scripted provider -------------------------------

    use crate::crud::{NewProvider, ProviderUpdate};
    use crate::providers::{
        creds_accessor_for_row, Balance, BoxFuture, BucketGranularity, CostSource, CredsAccessor,
        KeyValidation,
    };
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;

    /// What one `fetch_usage` call should do.
    enum Step {
        Ok(Vec<UsageRecord>),
        Fail(ProviderError),
    }

    /// Per-provider script shared between the test and the provider clients
    /// the coordinator builds. Calls beyond the script succeed with no data.
    #[derive(Default)]
    struct Script {
        steps: StdMutex<VecDeque<Step>>,
        /// Every range `fetch_usage` was called with, in order.
        ranges: StdMutex<Vec<TimeRange>>,
        /// Whether `fetch_usage` reads the key first, as real adapters do.
        reads_key: bool,
        /// What `fetch_cost_history` calls do, in order; `Ok` with no data
        /// beyond the script.
        history: StdMutex<VecDeque<Step>>,
        /// Every `(from, until)` `fetch_cost_history` was called with.
        history_calls: StdMutex<Vec<(i64, i64)>>,
    }

    impl Script {
        fn new(steps: Vec<Step>) -> Arc<Self> {
            Arc::new(Script { steps: StdMutex::new(steps.into()), ..Default::default() })
        }
        fn calls(&self) -> usize {
            self.ranges.lock().unwrap().len()
        }
    }

    struct ScriptedProvider {
        script: Arc<Script>,
        creds: CredsAccessor,
    }

    impl Provider for ScriptedProvider {
        fn validate_credential(&self) -> BoxFuture<'_, Result<KeyValidation, ProviderError>> {
            Box::pin(async { Ok(KeyValidation::Valid) })
        }

        fn fetch_usage(
            &self,
            range: TimeRange,
        ) -> BoxFuture<'_, Result<Vec<UsageRecord>, ProviderError>> {
            Box::pin(async move {
                self.script.ranges.lock().unwrap().push(range);
                if self.script.reads_key {
                    (self.creds)().map_err(|_| ProviderError::AuthInvalid)?;
                }
                match self.script.steps.lock().unwrap().pop_front() {
                    Some(Step::Ok(records)) => Ok(records),
                    Some(Step::Fail(e)) => Err(e),
                    None => Ok(vec![]),
                }
            })
        }

        fn fetch_cost_history(
            &self,
            from: i64,
            until: i64,
        ) -> BoxFuture<'_, Result<Vec<UsageRecord>, ProviderError>> {
            Box::pin(async move {
                self.script.history_calls.lock().unwrap().push((from, until));
                match self.script.history.lock().unwrap().pop_front() {
                    Some(Step::Ok(records)) => Ok(records),
                    Some(Step::Fail(e)) => Err(e),
                    None => Ok(vec![]),
                }
            })
        }

        fn fetch_balance(&self) -> BoxFuture<'_, Result<Option<Balance>, ProviderError>> {
            Box::pin(async { Ok(None) })
        }
    }

    struct Harness {
        db: Database,
        secrets: SecretStore,
        coord: SyncCoordinator,
        events: broadcast::Receiver<ProviderSyncComplete>,
        scripts: Arc<StdMutex<HashMap<i64, Arc<Script>>>>,
    }

    impl Harness {
        fn new() -> Self {
            let db = Database::open_in_memory().unwrap();
            let secrets = SecretStore::in_memory();
            let scripts: Arc<StdMutex<HashMap<i64, Arc<Script>>>> = Arc::default();
            let lookup = Arc::clone(&scripts);
            let factory: ProviderFactory = Arc::new(move |row, secrets| {
                let script = lookup
                    .lock()
                    .unwrap()
                    .get(&row.id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("no script for provider {}", row.id))?;
                let (creds, probe) = creds_accessor_for_row(row, secrets);
                Ok((Box::new(ScriptedProvider { script, creds }) as Box<dyn Provider>, probe))
            });
            let (coord, events) = SyncCoordinator::with_provider_factory(
                db.clone(),
                secrets.clone(),
                test_cfg(),
                factory,
            );
            Harness { db, secrets, coord, events, scripts }
        }

        /// Creates a provider row, registers it with the coordinator (without
        /// starting a sync) and attaches its script.
        async fn provider(&self, provider_type: &str, account: &str, script: Arc<Script>) -> i64 {
            let id = self
                .db
                .with_conn(|c| {
                    crud::create_provider(
                        c,
                        &NewProvider {
                            provider_type,
                            display_name: provider_type,
                            account_label: None,
                            keystore_account: Some(account),
                            key_hint: None,
                            created_at: 1_000,
                        },
                    )
                })
                .unwrap();
            self.scripts.lock().unwrap().insert(id, script);
            self.coord.inner.state.lock().await.providers.insert(id, WorkerState::Idle);
            id
        }

        fn row(&self, id: i64) -> ProviderRow {
            self.db.with_conn(|c| crud::get_provider(c, id)).unwrap().unwrap()
        }

        /// Runs one sync of `id` and returns its completion event.
        async fn sync(&mut self, id: i64) -> ProviderSyncComplete {
            self.coord.trigger_provider(id).await.unwrap();
            self.next_event().await
        }

        async fn next_event(&mut self) -> ProviderSyncComplete {
            tokio::time::timeout(Duration::from_secs(300), self.events.recv())
                .await
                .expect("timed out waiting for a sync to complete")
                .expect("event channel closed")
        }
    }

    fn day_cost(model: &str, day: i64, cost: f64) -> UsageRecord {
        UsageRecord {
            id: 0,
            provider_id: 0,
            provider: "openai".into(),
            model: model.into(),
            bucket_start: day,
            bucket_end: day + 86_400,
            bucket_granularity: BucketGranularity::Day,
            input_tokens: None,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            request_count: None,
            cost_usd: Some(cost),
            cost_source: CostSource::Reported,
            provider_metadata: None,
            fetched_at: 0,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_syncs_are_recorded_and_success_clears_the_streak() {
        let mut h = Harness::new();
        let script = Script::new(vec![
            Step::Ok(vec![]),
            Step::Fail(ProviderError::AuthInvalid),
            Step::Fail(ProviderError::ClientError { status: 400, detail: "Bad Request".into() }),
            Step::Ok(vec![]),
        ]);
        let id = h.provider("openai", "openai", script).await;

        // 1. A first successful sync.
        let evt = h.sync(id).await;
        assert_eq!(evt.status, "succeeded");
        assert_eq!((evt.reason.clone(), evt.error_kind.clone(), evt.message.clone()), (None, None, None));
        let ok = h.row(id);
        assert_eq!(ok.last_sync_status, "ok");
        let last_success = ok.last_sync_succeeded_at.expect("success time recorded");

        // 2. First failure: the reason is on the row by the time the event
        //    arrives.
        let evt = h.sync(id).await;
        assert_eq!(evt.status, "failed");
        assert_eq!(evt.error_kind.as_deref(), Some("auth"));
        assert_eq!(evt.message, Some(ProviderError::AuthInvalid.user_message()));
        assert_eq!(evt.reason.as_deref(), Some("auth (credential not accepted)"));
        let first = h.row(id);
        assert_eq!(first.last_sync_status, "failed");
        assert_eq!(first.last_error_kind.as_deref(), Some("auth"));
        assert_eq!(first.last_error_message, Some(ProviderError::AuthInvalid.user_message()));
        assert_eq!(first.last_error_detail.as_deref(), Some("credential not accepted"));
        assert_eq!(first.consecutive_failures, 1);
        assert_eq!(first.failing_since, first.last_sync_attempted_at);
        assert!(first.failing_since.is_some());
        assert_eq!(first.last_sync_succeeded_at, Some(last_success), "last success time is kept");
        let status = h.coord.get_status().await;
        assert_eq!(status.providers[&id].state, "failed");
        assert_eq!(status.indicator, "amber");

        // Make the streak start distinguishable from later attempts.
        h.db.with_conn(|c| {
            c.execute("UPDATE providers SET failing_since = 5 WHERE id = ?1", [id])?;
            Ok(())
        })
        .unwrap();

        // 3. Second failure, different reason: the streak grows, its start stays.
        let evt = h.sync(id).await;
        assert_eq!(evt.error_kind.as_deref(), Some("request"));
        let second = h.row(id);
        assert_eq!(second.consecutive_failures, 2);
        assert_eq!(second.failing_since, Some(5));
        assert_eq!(second.last_error_kind.as_deref(), Some("request"));
        assert_eq!(
            second.last_error_message.as_deref(),
            Some("The provider refused the usage request (HTTP 400).")
        );
        assert_eq!(second.last_error_detail.as_deref(), Some("client error: HTTP 400: Bad Request"));

        // 4. Success clears everything.
        let evt = h.sync(id).await;
        assert_eq!(evt.status, "succeeded");
        let cleared = h.row(id);
        assert_eq!(cleared.last_sync_status, "ok");
        assert_eq!(cleared.consecutive_failures, 0);
        assert_eq!(cleared.failing_since, None);
        assert_eq!(cleared.last_error_kind, None);
        assert_eq!(cleared.last_error_message, None);
        assert_eq!(cleared.last_error_detail, None);
        assert_eq!(h.coord.get_status().await.indicator, "green");
    }

    /// A transient error is retried once after the wait; the run counts as one
    /// failure, recorded only when the retry has also failed.
    #[tokio::test(start_paused = true)]
    async fn transient_failure_is_recorded_once_after_the_retry_also_fails() {
        let mut h = Harness::new();
        let script = Script::new(vec![
            Step::Fail(ProviderError::RateLimited { retry_after_seconds: Some(45) }),
            Step::Fail(ProviderError::ServerError { status: 503 }),
        ]);
        let id = h.provider("anthropic", "anthropic", Arc::clone(&script)).await;

        h.coord.trigger_provider(id).await.unwrap();

        // Let the first attempt fail and the task park in its retry wait.
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(script.calls(), 1);
        assert_eq!(h.coord.get_status().await.providers[&id].state, "waiting_to_retry");
        let waiting = h.row(id);
        assert_eq!(waiting.consecutive_failures, 0, "nothing is recorded while a retry is pending");
        assert_eq!(waiting.last_sync_status, "never");

        // The paused clock auto-advances through the retry wait.
        let evt = h.next_event().await;
        assert_eq!(script.calls(), 2, "exactly one retry");
        assert_eq!(evt.status, "failed");
        assert_eq!(evt.error_kind.as_deref(), Some("server"));
        assert!(
            evt.reason.as_deref().unwrap().starts_with("transient_exhausted: server"),
            "{:?}",
            evt.reason
        );

        let row = h.row(id);
        assert_eq!(row.consecutive_failures, 1, "one run, one recorded failure");
        assert_eq!(row.last_error_kind.as_deref(), Some("server"));
        assert!(row.last_error_message.as_deref().unwrap().contains("HTTP 503"));
        let detail = row.last_error_detail.unwrap();
        assert!(detail.contains("retried once") && detail.contains("HTTP 503"), "{detail}");
    }

    #[tokio::test(start_paused = true)]
    async fn transient_failure_followed_by_a_good_retry_records_no_failure() {
        let mut h = Harness::new();
        let script =
            Script::new(vec![Step::Fail(ProviderError::Network("connection reset".into()))]);
        let id = h.provider("openai", "openai", Arc::clone(&script)).await;

        let evt = h.sync(id).await;
        assert_eq!(evt.status, "succeeded");
        assert_eq!(script.calls(), 2);
        let row = h.row(id);
        assert_eq!(row.last_sync_status, "ok");
        assert_eq!(row.consecutive_failures, 0);
        assert_eq!(row.failing_since, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn individually_paused_providers_are_skipped() {
        let mut h = Harness::new();
        let paused_script = Script::new(vec![]);
        let active_script = Script::new(vec![]);
        // Two accounts of the same provider type.
        let paused = h.provider("openai", "openai", Arc::clone(&paused_script)).await;
        let active = h.provider("openai", "openai-0123456789abcdef", Arc::clone(&active_script)).await;
        h.db.with_conn(|c| {
            crud::update_provider(
                c,
                paused,
                &ProviderUpdate { sync_paused: Some(true), ..Default::default() },
            )
        })
        .unwrap();

        // A full round (what the scheduled tick and "sync all" dispatch).
        h.coord.dispatch_providers(vec![paused, active]).await;
        let evt = h.next_event().await;
        assert_eq!(evt.provider_id, active);
        assert_eq!(evt.status, "succeeded");

        // Explicit requests are refused or skipped too.
        assert!(matches!(
            h.coord.trigger_provider(paused).await,
            Err(SyncTriggerError::ProviderPaused(id)) if id == paused
        ));
        h.coord.trigger_for_providers(vec![paused]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(paused_script.calls(), 0, "a paused provider is never fetched");
        assert_eq!(active_script.calls(), 1);
        assert_eq!(h.coord.get_status().await.providers[&paused].state, "idle");
        let row = h.row(paused);
        assert_eq!(row.last_sync_status, "never");
        assert_eq!(row.last_sync_attempted_at, None);

        // Un-pausing makes it sync again.
        h.db.with_conn(|c| {
            crud::update_provider(
                c,
                paused,
                &ProviderUpdate { sync_paused: Some(false), ..Default::default() },
            )
        })
        .unwrap();
        let evt = h.sync(paused).await;
        assert_eq!((evt.provider_id, evt.status), (paused, "succeeded"));
        assert_eq!(paused_script.calls(), 1);
    }

    /// A pause that lands after dispatch (or during a retry wait) is honoured
    /// by the sync task itself.
    #[tokio::test]
    async fn a_run_that_finds_its_provider_paused_does_nothing() {
        let h = Harness::new();
        let script = Script::new(vec![]);
        let id = h.provider("openai", "openai", Arc::clone(&script)).await;
        h.db.with_conn(|c| {
            crud::update_provider(c, id, &ProviderUpdate { sync_paused: Some(true), ..Default::default() })
        })
        .unwrap();

        assert!(matches!(h.coord.do_provider_sync(id).await, SyncOutcome::Skipped));
        assert_eq!(script.calls(), 0);

        h.coord.inner.state.lock().await.providers.insert(id, WorkerState::Running);
        h.coord.run_provider_sync(id).await;
        assert_eq!(h.coord.get_status().await.providers[&id].state, "idle");
        assert_eq!(h.row(id).last_sync_attempted_at, None);
    }

    #[tokio::test]
    async fn pausing_a_failed_provider_clears_its_amber_state() {
        let mut h = Harness::new();
        let id = h
            .provider("openai", "openai", Script::new(vec![Step::Fail(ProviderError::AuthInvalid)]))
            .await;
        h.sync(id).await;
        assert_eq!(h.coord.get_status().await.indicator, "amber");

        h.coord.on_provider_paused(id).await;
        let status = h.coord.get_status().await;
        assert_eq!(status.providers[&id].state, "idle");
        assert_eq!(status.indicator, "grey");
        // The stored failure record is history and stays on the row.
        assert_eq!(h.row(id).consecutive_failures, 1);
    }

    #[tokio::test]
    async fn sync_window_resumes_from_last_success_and_first_sync_backfills_30_days() {
        let mut h = Harness::new();
        let script = Script::new(vec![]);
        let id = h.provider("openai", "openai", Arc::clone(&script)).await;

        h.sync(id).await;
        let first = script.ranges.lock().unwrap()[0];
        assert_eq!(first.end - first.start, INITIAL_BACKFILL_SECS);

        let succeeded_at = h.row(id).last_sync_succeeded_at.unwrap();
        h.sync(id).await;
        let second = script.ranges.lock().unwrap()[1];
        assert_eq!(second.start, succeeded_at);
        assert!(script.history_calls.lock().unwrap().is_empty(), "no repair is pending");
    }

    /// The state migration 10 leaves: an undercounted row and a collapsed ""
    /// row on `old_day`, a recent last success, and the repair marker.
    fn mark_for_repair(h: &Harness, id: i64, old_day: i64) {
        h.db.with_transaction(|tx| {
            let mut legacy = vec![day_cost("gpt-4o", old_day, 0.25), day_cost("", old_day, 0.03)];
            for r in &mut legacy {
                r.provider_id = id;
            }
            crud::upsert_usage_records(tx, &legacy)?;
            crud::record_sync_success(tx, id, unix_now() - 900)?;
            crud::record_cost_backfill(tx, id, Some(old_day), 0)?;
            Ok(())
        })
        .unwrap();
    }

    /// Stored `(model, cost)` of a provider, by model.
    fn stored_costs(h: &Harness, id: i64) -> Vec<(String, f64)> {
        h.db.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT model, cost_usd FROM usage_records WHERE provider_id = ?1 ORDER BY model",
            )?;
            let rows = stmt
                .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap()
    }

    /// 60 days back: outside the normal 7-day cost look-back, inside the
    /// 90-day retention the harness is configured with.
    fn old_day() -> i64 {
        floor_to_day(unix_now() - 60 * 86_400)
    }

    /// The one-time cost repair overwrites what was stored, in pieces that
    /// cover everything from the marker to now, and then ends.
    #[tokio::test]
    async fn cost_history_is_fetched_again_once_and_overwrites_what_was_stored() {
        let old_day = old_day();
        let mut h = Harness::new();
        let script = Script::new(vec![Step::Fail(ProviderError::AuthInvalid)]);
        script.history.lock().unwrap().push_back(Step::Ok(vec![
            day_cost("gpt-4o", old_day, 2.50),
            day_cost("web search tool calls", old_day, 0.40),
        ]));
        let id = h.provider("openai", "openai", Arc::clone(&script)).await;
        mark_for_repair(&h, id, old_day);

        // A failed sync does not consume the marker, or the day's attempt.
        assert_eq!(h.sync(id).await.status, "failed");
        assert_eq!(h.row(id).cost_backfill_from, Some(old_day));
        assert!(script.history_calls.lock().unwrap().is_empty());

        assert_eq!(h.sync(id).await.status, "succeeded");
        let calls = script.history_calls.lock().unwrap().clone();
        assert_eq!(calls[0].0, old_day, "starts at the marker");
        assert!(calls.windows(2).all(|w| w[0].1 == w[1].0), "without gaps: {calls:?}");
        assert!(calls.iter().all(|(a, b)| b - a <= 31 * 86_400 && b - a >= 86_400), "{calls:?}");
        assert_eq!(
            calls.last().unwrap().1,
            script.ranges.lock().unwrap()[1].end,
            "up to the time of the sync"
        );
        assert_eq!(h.row(id).cost_backfill_from, None);
        assert_eq!(
            stored_costs(&h, id),
            vec![("gpt-4o".to_string(), 2.50), ("web search tool calls".to_string(), 0.40)],
            "stored history is replaced by the re-fetch, not added to"
        );

        h.sync(id).await;
        assert_eq!(script.history_calls.lock().unwrap().len(), calls.len(), "done once");
    }

    /// One piece fails for good, the others arrive: they are stored, the
    /// marker moves to the missing piece, and it is asked for a day later.
    #[tokio::test]
    async fn a_failed_piece_of_cost_history_is_tried_again_a_day_later() {
        let old_day = old_day();
        let mut h = Harness::new();
        let script = Script::new(vec![]);
        script.history.lock().unwrap().extend([
            Step::Ok(vec![day_cost("gpt-4o", old_day, 2.50)]),
            Step::Fail(ProviderError::MalformedResponse("too large".into())),
        ]);
        let id = h.provider("openai", "openai", Arc::clone(&script)).await;
        mark_for_repair(&h, id, old_day);

        assert_eq!(h.sync(id).await.status, "succeeded", "the sync itself is fine");
        let missing = old_day + COST_HISTORY_PIECE_SECS;
        assert_eq!(h.row(id).cost_backfill_from, Some(missing));
        assert_eq!(stored_costs(&h, id), vec![("gpt-4o".to_string(), 2.50)]);
        let calls = script.history_calls.lock().unwrap().len();

        h.sync(id).await;
        assert_eq!(script.history_calls.lock().unwrap().len(), calls, "not on every sync");
        assert_eq!(h.row(id).cost_backfill_from, Some(missing));

        h.db.with_conn(|c| crud::record_cost_backfill(c, id, Some(missing), unix_now() - 86_400))
            .unwrap();
        h.sync(id).await;
        assert_eq!(script.history_calls.lock().unwrap()[calls].0, missing);
        let row = h.row(id);
        assert_eq!((row.cost_backfill_from, row.cost_backfill_tried_at), (None, None));
    }

    /// An outage during the repair neither fails the sync nor ends the repair.
    #[tokio::test]
    async fn a_temporary_error_leaves_the_cost_history_repair_pending() {
        let old_day = old_day();
        let mut h = Harness::new();
        let script = Script::new(vec![]);
        script.history.lock().unwrap().push_back(Step::Fail(ProviderError::RequestTimeout));
        let id = h.provider("openai", "openai", Arc::clone(&script)).await;
        mark_for_repair(&h, id, old_day);

        assert_eq!(h.sync(id).await.status, "succeeded");
        assert_eq!(script.history_calls.lock().unwrap().len(), 1, "stops at the outage");
        let row = h.row(id);
        assert_eq!(row.cost_backfill_from, Some(old_day));
        assert!(row.cost_backfill_tried_at.is_some());
    }

    #[tokio::test]
    async fn an_elevenlabs_sync_takes_a_credit_reading() {
        use crate::budgets::fixtures::add_provider;
        use crate::providers::elevenlabs::ElevenLabsProvider;
        use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(path("/v1/usage/character-stats"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"time":[],"usage":{}}"#))
            .mount(&server)
            .await;
        let subscription = format!(
            r#"{{"character_count":9000,"character_limit":10000,"next_character_count_reset_unix":{}}}"#,
            unix_now() + 86_400
        );
        Mock::given(path("/v1/user/subscription"))
            .respond_with(ResponseTemplate::new(200).set_body_string(subscription))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "elevenlabs", "ElevenLabs");
        db.with_conn(|c| {
            let mut settings = alerts::get_alert_settings(c)?;
            settings.elevenlabs_credits.enabled = true;
            alerts::set_alert_settings(c, &settings)
        })
        .unwrap();
        let url = server.uri();
        let factory: ProviderFactory = Arc::new(move |row, secrets| {
            let provider =
                ElevenLabsProvider::with_base_url(&url, || Ok("sk_test".to_string().into()));
            Ok((Box::new(provider) as Box<dyn Provider>, creds_accessor_for_row(row, secrets).1))
        });
        let (coord, mut events) = SyncCoordinator::with_provider_factory(
            db.clone(),
            SecretStore::in_memory(),
            test_cfg(),
            factory,
        );
        coord.on_provider_added(id).await;
        let active = || {
            let clock = alerts::Clock { now: unix_now(), utc_offset_secs: 0 };
            let e = alerts::evaluate(&db, clock).unwrap();
            e.alerts.active.into_iter().map(|a| a.title).collect::<Vec<_>>()
        };
        // The second time the subscription cannot be read: not a failed sync,
        // and the earlier reading stands.
        for _ in 0..2 {
            coord.trigger_provider(id).await.unwrap();
            assert_eq!(events.recv().await.unwrap().status, "succeeded");
            assert_eq!(active(), ["ElevenLabs has used 90% of this period's credits"]);
        }
    }

    #[tokio::test]
    async fn key_hint_is_backfilled_from_the_read_the_sync_makes_anyway() {
        const KEY: &str = "sk-test-abcdefghijklmnop9876";
        let mut h = Harness::new();
        h.secrets.set("openai", KEY).unwrap();
        let script = Arc::new(Script { reads_key: true, ..Default::default() });
        let id = h.provider("openai", "openai", script).await;
        assert_eq!(h.row(id).key_hint, None);

        assert_eq!(h.sync(id).await.status, "succeeded");
        assert_eq!(h.row(id).key_hint.as_deref(), Some("9876"));
    }

    #[tokio::test]
    async fn accounts_of_one_type_read_their_own_keys() {
        let mut h = Harness::new();
        h.secrets.set("openai", "sk-test-first-account-key-1111").unwrap();
        // The second account's key is missing from the keystore.
        let first = h
            .provider("openai", "openai", Arc::new(Script { reads_key: true, ..Default::default() }))
            .await;
        let second = h
            .provider(
                "openai",
                "openai-feedfacefeedface",
                Arc::new(Script { reads_key: true, ..Default::default() }),
            )
            .await;

        assert_eq!(h.sync(first).await.status, "succeeded");
        let evt = h.sync(second).await;
        assert_eq!(evt.status, "failed", "the second account must not fall back to the first key");
        assert_eq!(evt.error_kind.as_deref(), Some("auth"));
        assert_eq!(h.row(first).key_hint.as_deref(), Some("1111"));
        assert_eq!(h.row(second).key_hint, None);
    }

    #[tokio::test]
    async fn status_reports_the_next_scheduled_sync() {
        let (coord, _rx) = make_coordinator();
        let status = coord.get_status().await;
        assert_eq!(status.next_sync_at, None, "unknown before the coordinator has started");
        assert_eq!(status.interval_seconds, 3600);

        let before = unix_now();
        coord.start().await.unwrap();
        let status = coord.get_status().await;
        let next = status.next_sync_at.expect("known once started");
        assert!((before + 3600..=unix_now() + 3600).contains(&next), "{next}");

        coord.pause().await;
        assert_eq!(coord.get_status().await.next_sync_at, None, "nothing is scheduled while paused");
        coord.resume().await;
        assert_eq!(coord.get_status().await.next_sync_at, Some(next));
    }

    #[tokio::test]
    async fn trigger_provider_rejects_unknown_ids_and_global_pause() {
        let h = Harness::new();
        let id = h.provider("openai", "openai", Script::new(vec![])).await;
        assert!(matches!(
            h.coord.trigger_provider(999).await,
            Err(SyncTriggerError::UnknownProvider(999))
        ));
        h.coord.pause().await;
        assert!(matches!(h.coord.trigger_provider(id).await, Err(SyncTriggerError::Paused)));
    }
}
