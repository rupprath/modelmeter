#![forbid(unsafe_code)]

//! Claude subscriptions: what is left of the plan's usage limits, for one or
//! more accounts.
//!
//! ModelMeter asks the installed Claude Code program for its usage report and
//! never sees a sign-in token. Claude Code keeps accounts apart by
//! configuration folder; each subscription here has one, or uses the default
//! sign-in.
//!
//! - [`report`]: what Claude Code prints
//! - [`cli`]: running it
//! - [`folders`]: rules for configuration folders
//! - [`store`]: the database
//! - this file: when to ask, and what to make of the answer
//!
//! # Rules kept here
//!
//! - Usage is asked for at most once every [`CHECK_INTERVAL`] per
//!   subscription, whoever asks. The exceptions: a subscription that has
//!   never been asked for, and the first check after the user signed in again.
//! - The program runs once at a time.
//! - If there is reason to believe that Claude Code took the request for a
//!   prompt, which would use up the subscription, requests stop for *all*
//!   subscriptions. They resume when Claude Code's version changes or the user
//!   asks to check again. Reasons are a cost, a model turn or an answer of the
//!   model.
//! - What a request did that was cut off at the time limit is not known. After
//!   two in a row, at least [`CHECK_INTERVAL`] apart, requests stop for all
//!   subscriptions as well, but every [`RETRY_INTERVAL`] one is made to see
//!   whether Claude Code answers again.
//! - An answer without a report and without any of these signs concerns only
//!   the subscription it was for. After [`SLOW_AFTER`] of them in a row that
//!   subscription is checked every [`SLOW_INTERVAL`] by itself.
//! - A reading is only stored for the account it belongs to: if the end of the
//!   sign-in named with it is not the known one, Claude Code is first asked
//!   who is signed in.

pub mod cli;
pub mod folders;
pub mod report;
pub mod store;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{anyhow, bail, Result};
use chrono::DateTime;
use serde::Serialize;
use tokio::sync::{broadcast, Notify};
use tracing::warn;

use crate::alerts::Clock;
use crate::crud::{self, SyncFailure};
use crate::db::Database;
use crate::providers::{InvalidReason, KeyValidation, ProviderRow};
use crate::sync::blocking;
use cli::{sign_in_command, ClaudeCode, CliError, InstalledClaudeCode, ProgramFile};
use folders::{check_folder, create_folder, folder_key, propose_folder, Places};
use report::{readable, ExtraUsage, SignIn, UsageOutcome, UsageReport, Version, MINIMUM_VERSION};
use store::{Halt, Limit, SignInState, Stored, SLOW_AFTER};

/// Shortest time between two usage requests for one subscription, and the
/// time between automatic checks. Seconds.
pub const CHECK_INTERVAL: i64 = 5 * 60;
/// Time between automatic checks of a subscription for which Claude Code keeps
/// giving no usage report. Seconds.
const SLOW_INTERVAL: i64 = 3600;
/// Time until a usage request is tried again after they were stopped because
/// they did not end in time. Seconds.
const RETRY_INTERVAL: i64 = 3600;
/// How long a sign-in status is relied on. Seconds.
const SIGN_IN_VALID_FOR: i64 = 4 * 3600;
/// A sign-in can stop working this long before the end date Claude Code names,
/// while the sign-in status still calls it valid. Seconds.
const STOPS_EARLY: i64 = 3 * 86_400;
/// How long to wait for the user to complete a sign-in. Seconds.
const SIGN_IN_WAIT: i64 = 15 * 60;

const HALTED: &str = "Claude Code may have run ModelMeter's usage request as a prompt, which would \
    count toward your plan. Checks of all subscriptions are stopped until Claude Code is updated or \
    you check again.";
/// How the message begins while checks are stopped because requests did not end
/// in time; see [`halt_message`].
const TIMED_OUT_TWICE: &str = "Claude Code did not answer in time twice.";
const TIMED_OUT: &str = "Claude Code did not answer in time. ModelMeter will try again.";
const NO_REPORT: &str =
    "Claude Code gave no usage report for this subscription. ModelMeter will try again.";
const NOT_SIGNED_IN: &str =
    "Not signed in to Claude Code for this subscription. Sign in to get new readings.";
const NOT_A_SUBSCRIPTION: &str =
    "This Claude Code sign-in is not a Claude subscription. Sign in with a claude.ai account.";

// ---------------------------------------------------------------------------
// What the screens see
// ---------------------------------------------------------------------------

/// A subscription with everything a screen shows about it. Times are unix
/// seconds UTC.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Subscription {
    /// The provider id, for the generic provider commands.
    pub id: i64,
    pub name: String,
    pub account_label: Option<String>,
    pub sync_paused: bool,
    /// Uses the default Claude Code sign-in.
    pub is_default: bool,
    /// The configuration folder; for the default sign-in, Claude Code's
    /// normal one.
    pub folder: String,
    pub sign_in: SignInInfo,
    /// Other subscriptions that are signed in to the same account.
    pub same_account_as: Vec<i64>,
    /// The latest good reading. Stays when later checks fail.
    pub reading: Option<Reading>,
    /// How the latest check went. `None` before the first one.
    pub last_check: Option<LastCheck>,
    /// A check is waiting or running.
    pub checking: bool,
    /// When the next automatic check is due; it may already be past, since
    /// checks are spread out. `None` while there are none (paused or stopped).
    pub next_check_at: Option<i64>,
    /// From when a refresh takes a new reading instead of returning the
    /// stored one. `None`: now.
    pub refresh_available_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SignInInfo {
    pub state: SignInState,
    pub email: Option<String>,
    pub organization: Option<String>,
    /// As Claude Code names it, e.g. `"max"`.
    pub subscription_type: Option<String>,
    /// For the screen, e.g. `"Max 20x"`.
    pub plan_label: Option<String>,
    /// When the sign-in ends.
    pub expires_at: Option<i64>,
    pub checked_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reading {
    pub taken_at: i64,
    /// In Claude's order. May be empty: the plan reports no limits.
    pub limits: Vec<Limit>,
    pub extra_usage: Option<ExtraUsage>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LastCheck {
    pub at: i64,
    pub succeeded: bool,
    /// The failure, as on the provider row. `None` after a success.
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
    pub error_detail: Option<String>,
    pub failing_since: Option<i64>,
    pub consecutive_failures: i64,
}

/// The state of the installed Claude Code program.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Program {
    pub found: bool,
    pub path: Option<String>,
    /// The path the user has set, if any.
    pub custom_path: Option<String>,
    pub version: Option<String>,
    pub minimum_version: String,
    pub meets_minimum: bool,
    /// Why Claude Code cannot be used; `None` if it can.
    pub problem: Option<String>,
    /// Set while usage requests are stopped for all subscriptions, because
    /// this version may have run one as a prompt or did not answer in time.
    pub checks_halted: Option<ChecksHalted>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChecksHalted {
    pub since: i64,
    pub version: String,
    pub message: String,
    /// When a request is tried again automatically, which `message` also
    /// says; it may already be past. `None`: not without the user.
    pub next_attempt_at: Option<i64>,
}

/// The sign-in of a folder, which need not be a subscription yet.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FolderSignIn {
    pub is_default: bool,
    pub folder: String,
    pub sign_in: SignInInfo,
    /// The subscription that uses this folder.
    pub subscription_id: Option<i64>,
    /// Other subscriptions that are signed in to the same account.
    pub same_account_as: Vec<i64>,
    /// A sign-in was opened for this folder and has not been completed yet.
    pub sign_in_pending: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FolderProposal {
    pub folder: String,
    /// The folder is already there, for example from a subscription that was
    /// removed earlier; it may still be signed in.
    pub exists: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OpenedSignIn {
    /// Whether a window with Claude Code's sign-in was opened. If not, the
    /// user has to run `command`.
    pub opened: bool,
    pub folder: String,
    pub command: String,
    /// What `command` is written for: `"powershell"` or `"sh"`.
    pub shell: &'static str,
}

/// Sent when anything in [`Subscription`] or [`Program`] may have changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SubscriptionsChanged {
    /// `None`: possibly several, or the program.
    pub provider_id: Option<i64>,
}

/// What became of a request to check a subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// New reading stored.
    Ok,
    /// Recorded on the provider row.
    Failed(SyncFailure),
    /// Last asked less than [`CHECK_INTERVAL`] ago; nothing was done.
    NotDue,
    /// The subscription is paused; nothing was done.
    Paused,
    /// The subscription does not exist (any more).
    Gone,
}

// ---------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------

/// Clonable handle to the subscriptions.
///
/// [`SyncCoordinator`](crate::sync::SyncCoordinator) decides when a check
/// runs (it owns pausing and the provider states); this does the check.
#[derive(Clone)]
pub struct Subscriptions {
    inner: Arc<Inner>,
}

struct Inner {
    db: Database,
    claude: Arc<dyn ClaudeCode>,
    places: Places,
    clock: Box<dyn Fn() -> Clock + Send + Sync>,
    started_at: i64,
    /// Held by whoever runs the program.
    turn: Arc<tokio::sync::Mutex<()>>,
    state: Mutex<State>,
    changes: broadcast::Sender<SubscriptionsChanged>,
    /// Signalled when a check should not wait for the next look at the schedule.
    wake: Notify,
}

#[derive(Default)]
struct State {
    checking: HashSet<i64>,
    /// Signed in again: the next check may come early.
    exempt: HashSet<i64>,
    /// The version of the program file last looked at.
    program: Option<(ProgramFile, Version)>,
    /// The first usage request that did not end in time since the last usage
    /// report: the version asked, and when.
    timed_out: Option<(Version, i64)>,
    /// Sign-ins that were opened, by folder key.
    pending_sign_ins: HashMap<String, PendingSignIn>,
}

struct PendingSignIn {
    opened_at: i64,
    /// The sign-in at that time; a different one means the user is done.
    before: SignIn,
}

/// A folder that was asked about.
struct Target {
    /// `None`: the default sign-in.
    config_dir: Option<PathBuf>,
    key: String,
    subscription: Option<Stored>,
}

impl Subscriptions {
    /// Uses the installed Claude Code and the system clock.
    pub fn new(db: Database) -> Result<Self> {
        let places = Places::of_this_user()?;
        let claude = InstalledClaudeCode::new(places.home.clone(), &places.data_dir);
        Ok(Self::with_parts(db, Arc::new(claude), places, || Clock {
            now: crate::providers::unix_now(),
            utc_offset_secs: chrono::Local::now().offset().local_minus_utc(),
        }))
    }

    /// The seam for tests.
    pub fn with_parts(
        db: Database,
        claude: Arc<dyn ClaudeCode>,
        places: Places,
        clock: impl Fn() -> Clock + Send + Sync + 'static,
    ) -> Self {
        let started_at = clock().now;
        Self {
            inner: Arc::new(Inner {
                db,
                claude,
                places,
                clock: Box::new(clock),
                started_at,
                turn: Arc::default(),
                state: Mutex::default(),
                changes: broadcast::channel(64).0,
                wake: Notify::new(),
            }),
        }
    }

    pub fn changes(&self) -> broadcast::Receiver<SubscriptionsChanged> {
        self.inner.changes.subscribe()
    }

    /// Tells listeners that a subscription was added, edited, moved or removed.
    pub fn notify_changed(&self, provider_id: Option<i64>) {
        self.inner.changed(provider_id);
    }

    /// Ends a running program: the app is closing.
    pub fn stop(&self) {
        self.inner.claude.stop();
    }

    /// The folder for a new subscription as the user entered it, checked and
    /// created if missing. Errors are plain sentences.
    pub fn prepare_folder(&self, raw: &str) -> Result<PathBuf> {
        let folder = check_folder(raw, &self.inner.places)?;
        create_folder(&folder)?;
        Ok(folder)
    }

    /// All subscriptions, in the user's order. `all_paused`: syncing is
    /// paused globally.
    pub fn list(&self, all_paused: bool) -> Result<Vec<Subscription>> {
        blocking(|| self.inner.list(all_paused))
    }

    /// Suggests a folder for a new subscription with this name.
    pub fn propose_folder(&self, name: &str) -> Result<FolderProposal> {
        let all = blocking(|| self.inner.db.with_conn(store::list))?;
        let taken = all.into_iter().map(|s| s.folder_key).collect();
        let folder = propose_folder(name, &self.inner.places, &taken);
        Ok(FolderProposal { exists: folder.exists(), folder: text(&folder) })
    }

    /// Takes a new reading, if one is due. See [`CHECK_INTERVAL`].
    pub async fn check(&self, id: i64) -> CheckOutcome {
        self.inner.state().checking.insert(id);
        self.inner.changed(Some(id));
        let outcome = self.with_program(move |inner| inner.check(id)).await;
        self.inner.state().checking.remove(&id);
        self.inner.changed(Some(id));
        outcome.unwrap_or_else(|e| CheckOutcome::Failed(internal(&e)))
    }

    /// The program's state. Runs it only if its version is not known yet.
    pub async fn program(&self) -> Result<Program> {
        if let Some(known) = blocking(|| self.inner.program_if_known())? {
            return Ok(known);
        }
        self.with_program(|inner| inner.program()).await?
    }

    /// Sets where Claude Code is, or with `None` goes back to looking for it.
    /// A path that does not lead to Claude Code is refused.
    pub async fn set_program_path(&self, path: Option<String>) -> Result<Program> {
        let program = self.with_program(move |inner| inner.set_program_path(path)).await??;
        self.inner.changed(None);
        Ok(program)
    }

    /// The user asks to try again after requests were stopped. Subscriptions
    /// are then checked as they become due.
    pub async fn check_again(&self) -> Result<Program> {
        blocking(|| self.inner.resume())?;
        self.program().await
    }

    /// Asks Claude Code who is signed in to a folder (`None`: the default
    /// sign-in). If it is a subscription's folder the answer is also stored,
    /// and a completed sign-in makes a check due at once.
    pub async fn sign_in_status(&self, folder: Option<String>) -> Result<FolderSignIn> {
        self.with_program(move |inner| {
            let target = inner.target(folder.as_deref())?;
            inner.folder_sign_in(target)
        })
        .await?
    }

    /// Opens Claude Code's own sign-in for a folder, which is created if
    /// missing. Follow up with [`Self::sign_in_status`].
    pub async fn open_sign_in(&self, folder: Option<String>) -> Result<OpenedSignIn> {
        self.with_program(move |inner| inner.open_sign_in(folder.as_deref())).await?
    }

    /// Whether the default sign-in, or that of subscription `id`, can be used.
    pub async fn validate(&self, id: Option<i64>) -> Result<KeyValidation> {
        let config_dir = match id {
            None => None,
            Some(id) => blocking(|| self.inner.db.with_conn(|c| store::get(c, id)))?
                .ok_or_else(|| anyhow!("This subscription no longer exists."))?
                .config_dir,
        };
        let folder = config_dir.as_deref().map(text);
        let reason = match self.sign_in_status(folder).await {
            Ok(status) => match status.sign_in.state {
                SignInState::SignedIn => return Ok(KeyValidation::Valid),
                SignInState::NotSubscription => NOT_A_SUBSCRIPTION.to_string(),
                _ => NOT_SIGNED_IN.to_string(),
            },
            Err(e) => e.to_string(),
        };
        Ok(KeyValidation::Invalid { reason: InvalidReason::Other(reason) })
    }

    /// The user asked for these to be refreshed: checks that had been slowed
    /// down go back to the normal pace.
    pub(crate) fn refresh_requested(&self, ids: &[i64]) {
        let reset = |c: &rusqlite::Connection| {
            ids.iter().try_for_each(|id| store::clear_unanswered(c, *id))
        };
        if let Err(e) = blocking(|| self.inner.db.with_conn(reset)) {
            warn!("could not reset the pace of claude checks: {e:#}");
        }
    }

    /// Forgets what is remembered about a removed subscription.
    pub(crate) fn forget(&self, id: i64) {
        let mut state = self.inner.state();
        state.exempt.remove(&id);
        state.checking.remove(&id);
        drop(state);
        self.inner.changed(Some(id));
    }

    /// Looks whether sign-ins the user has open are completed, then names the
    /// subscription to check next, if one is due.
    pub(crate) async fn next_due(&self) -> Option<i64> {
        for folder in self.inner.open_sign_ins() {
            if let Err(e) = self.sign_in_status(folder).await {
                warn!("could not check on a sign-in: {e:#}");
            }
        }
        blocking(|| self.inner.next_due()).unwrap_or_else(|e| {
            warn!("could not read the claude subscriptions: {e:#}");
            None
        })
    }

    /// Completes when [`Self::next_due`] should be asked without delay.
    pub(crate) async fn woken(&self) {
        self.inner.wake.notified().await;
    }

    /// Runs `f`, which may run the program, when no one else does.
    async fn with_program<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Inner) -> T + Send + 'static,
    ) -> Result<T> {
        let turn = Arc::clone(&self.inner.turn).lock_owned().await;
        let inner = Arc::clone(&self.inner);
        // The turn goes along: it must last as long as the program runs, even
        // if nobody waits for the result any more.
        tokio::task::spawn_blocking(move || {
            let _turn = turn;
            f(&inner)
        })
        .await
        .map_err(|e| anyhow!("subscription task failed: {e}"))
    }
}

// ---------------------------------------------------------------------------
// Schedule
// ---------------------------------------------------------------------------

/// Whether usage may be asked for, going by when it last was. A time in the
/// future means the computer's clock was set back.
fn may_request(last: Option<i64>, now: i64) -> bool {
    !last.is_some_and(|t| t <= now && now - t < CHECK_INTERVAL)
}

/// Time between two automatic checks.
fn interval(sub: &Stored) -> i64 {
    if sub.unanswered_checks < SLOW_AFTER {
        CHECK_INTERVAL
    } else {
        SLOW_INTERVAL
    }
}

/// When the next automatic check is due; `None`: now, there was none yet.
/// Failed checks count too, even if they never got as far as asking for usage.
fn due_at(sub: &Stored) -> Option<i64> {
    sub.usage_requested_at.max(sub.provider.last_sync_attempted_at).map(|t| t + interval(sub))
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self) -> i64 {
        (self.clock)().now
    }

    fn changed(&self, provider_id: Option<i64>) {
        // Fails only without listeners.
        let _ = self.changes.send(SubscriptionsChanged { provider_id });
    }

    /// The one that has been due the longest; one the user has just signed in
    /// to again goes first.
    ///
    /// Once requests that were stopped may be tried again, every subscription
    /// is due that has not been checked since then: the first one that gets as
    /// far as asking for usage decides for all. The one asked the longest ago
    /// goes first, so that it is not the same one every time.
    fn next_due(&self) -> Result<Option<i64>> {
        let (all, program) =
            self.db.with_conn(|c| Ok((store::list(c)?, store::program(c)?)))?;
        let now = self.now();
        let retry_at = program.halt.and_then(|h| h.retry_at).filter(|t| *t <= now);
        let state = self.state();
        Ok(all
            .iter()
            .filter(|s| !s.provider.sync_paused && !state.checking.contains(&s.provider.id))
            .map(|s| {
                let due = if state.exempt.contains(&s.provider.id) { None } else { due_at(s) };
                let retry = retry_at.filter(|t| s.provider.last_sync_attempted_at < Some(*t));
                (due.map(|due| retry.unwrap_or(due)), s)
            })
            // Due more than an interval ahead: the clock was set back.
            .filter(|(due, s)| !due.is_some_and(|t| now < t && t <= now + interval(s)))
            .min_by_key(|(due, s)| (*due, s.usage_requested_at))
            .map(|(_, s)| s.provider.id))
    }

    /// Folders of subscriptions with an open sign-in. Folders that are not a
    /// subscription are left to the screen that asks about them.
    fn open_sign_ins(&self) -> Vec<Option<String>> {
        let now = self.now();
        let mut state = self.state();
        state.pending_sign_ins.retain(|_, p| (0..SIGN_IN_WAIT).contains(&(now - p.opened_at)));
        if state.pending_sign_ins.is_empty() {
            return Vec::new();
        }
        let all = blocking(|| self.db.with_conn(store::list)).unwrap_or_default();
        all.iter()
            .filter(|s| state.pending_sign_ins.contains_key(&s.folder_key))
            .map(|s| s.config_dir.as_deref().map(text))
            .collect()
    }

    // -----------------------------------------------------------------------
    // Checking a subscription
    // -----------------------------------------------------------------------

    fn check(&self, id: i64) -> CheckOutcome {
        let sub = match self.db.with_conn(|c| store::get(c, id)) {
            Ok(Some(sub)) => sub,
            Ok(None) => return CheckOutcome::Gone,
            Err(e) => return CheckOutcome::Failed(internal(&e)),
        };
        if sub.provider.sync_paused {
            return CheckOutcome::Paused;
        }
        let exempt = self.state().exempt.remove(&id);
        if !exempt && !may_request(sub.usage_requested_at, self.now()) {
            return CheckOutcome::NotDue;
        }

        let result = self.read_usage(&sub).and_then(|(report, expires_at)| {
            self.db
                .with_transaction(|tx| {
                    let exists = store::get(tx, id)?.is_some();
                    if exists {
                        store::save_reading(tx, id, &report, expires_at, self.now())?;
                    }
                    Ok(exists)
                })
                .map_err(|e| internal(&e))
        });
        match result {
            Ok(true) => CheckOutcome::Ok,
            Ok(false) => CheckOutcome::Gone,
            Err(failure) => {
                let now = self.now();
                match self.db.with_conn(|c| {
                    crud::record_sync_failure(c, id, now, &failure)?;
                    store::get(c, id)
                }) {
                    Ok(None) => return CheckOutcome::Gone,
                    Ok(Some(_)) => {}
                    Err(e) => warn!(provider_id = id, "could not record failed check: {e:#}"),
                }
                CheckOutcome::Failed(failure)
            }
        }
    }

    /// Asks for usage, after making sure that this can work. Also returns the
    /// end of the sign-in, if named.
    fn read_usage(&self, sub: &Stored) -> Result<(UsageReport, Option<i64>), SyncFailure> {
        let id = sub.provider.id;
        let (program, version) = self.usable_program()?;
        let halt = self.db.with_conn(store::program).map_err(|e| internal(&e))?.halt;
        // Only one request is tried: its outcome lifts or renews the stop
        // before the next subscription has its turn.
        if let Some(halt) = halt.as_ref().filter(|h| h.retry_at.is_none_or(|t| self.now() < t)) {
            return Err(self.halted(halt, format!("stopped since Claude Code {}", halt.version)));
        }
        let folder = sub.config_dir.as_deref();
        if folder.is_some_and(|f| !f.is_dir()) {
            return Err(failure(
                "auth",
                "The folder of this subscription is missing. Sign in again to recreate it, or \
                 remove the subscription.",
                "configuration folder not found",
            ));
        }

        let now = self.now();
        let fresh = sub.sign_in_state == SignInState::SignedIn
            && sub
                .sign_in_checked_at
                .is_some_and(|t| t >= self.started_at && (0..SIGN_IN_VALID_FOR).contains(&(now - t)));
        if !fresh {
            let status = self
                .claude
                .sign_in_status(&program.path, folder)
                .map_err(|e| failure_of(&e, "sign-in status"))?;
            self.signed_in(id, &status)?;
        }

        // Recorded first: a request that cannot be recorded is not made.
        self.db
            .with_conn(|c| store::set_usage_requested(c, id, now))
            .map_err(|e| internal(&e))?;
        let answer = match self.claude.usage(&program.path, folder) {
            Ok(answer) => match answer.outcome {
                UsageOutcome::Report(report) => {
                    self.state().timed_out = None;
                    if halt.is_some() {
                        self.resume().map_err(|e| internal(&e))?;
                    }
                    self.confirm_account(id, &program, folder, answer.login_expires_at)?;
                    return Ok((report, answer.login_expires_at));
                }
                other => Ok(other),
            },
            Err(e) => Err(e),
        };
        Err(self.explain(sub, &program, version, now, answer))
    }

    /// Makes sure that a reading is stored for the account it belongs to. The
    /// user can sign in to another one at any time without ModelMeter; the end
    /// of the sign-in tells, as every sign-in has its own.
    fn confirm_account(
        &self,
        id: i64,
        program: &ProgramFile,
        folder: Option<&Path>,
        expires_at: Option<i64>,
    ) -> Result<(), SyncFailure> {
        let sub = self.db.with_conn(|c| store::get(c, id)).map_err(|e| internal(&e))?;
        if expires_at.is_none() || sub.is_none_or(|s| s.login_expires_at == expires_at) {
            return Ok(());
        }
        let status = self
            .claude
            .sign_in_status(&program.path, folder)
            .map_err(|e| failure_of(&e, "sign-in status"))?;
        self.signed_in(id, &status)
    }

    /// Notes that a usage request made at `asked_at` did not end in time.
    /// Whether another one did not either, on an earlier round of checks: a
    /// short network failure hits several subscriptions, which counts once.
    fn timed_out_again(&self, version: Version, asked_at: i64) -> bool {
        let mut state = self.state();
        match state.timed_out {
            // A time in the future: the clock was set back.
            Some((v, first)) if v == version && first <= asked_at => {
                asked_at - first >= CHECK_INTERVAL
            }
            _ => {
                state.timed_out = Some((version, asked_at));
                false
            }
        }
    }

    /// Lifts the stop of requests.
    fn resume(&self) -> Result<()> {
        self.db.with_conn(|c| store::set_halt(c, None))?;
        self.wake.notify_one();
        self.changed(None);
        Ok(())
    }

    /// Finds out why there is no report, and stops all requests if one may
    /// have been run as a prompt. `asked_at`: when usage was asked for.
    fn explain(
        &self,
        sub: &Stored,
        program: &ProgramFile,
        version: Version,
        asked_at: i64,
        answer: Result<UsageOutcome, CliError>,
    ) -> SyncFailure {
        let id = sub.provider.id;
        // If requests are stopped, this was the one to try again. Read now, as
        // the user may have lifted the stop meanwhile.
        let retried = self.db.with_conn(store::program).ok().and_then(|p| p.halt);
        let had_cost = answer == Ok(UsageOutcome::RanAsPrompt { had_cost: true });
        let timed_out_again = answer == Err(CliError::TimedOut)
            && (retried.is_some() || self.timed_out_again(version, asked_at));
        let in_time = matches!(
            answer,
            Ok(UsageOutcome::NoReport | UsageOutcome::Unavailable)
                | Err(CliError::Failed { .. } | CliError::Unreadable { .. })
        );
        if in_time && retried.is_some() {
            // It failed, but not in the way for which requests were stopped.
            if let Err(e) = self.resume() {
                warn!("could not store that claude checks go on: {e:#}");
            }
        }
        let no_report = answer == Ok(UsageOutcome::NoReport);
        if let Err(e) = self.db.with_conn(|c| store::note_unanswered(c, id, no_report)) {
            warn!(provider_id = id, "could not store the outcome of a check: {e:#}");
        }
        let status = self.claude.sign_in_status(&program.path, sub.config_dir.as_deref()).ok();

        // A sign-in that has ended explains anything but a cost, or requests
        // of which nobody knows what they did.
        if let Some(status) = status.as_ref() {
            let signed_in = self.signed_in(id, status);
            let ran = !matches!(answer, Err(CliError::TimedOut | CliError::CannotStart(_)));
            let end = status.login_expires_at.filter(|t| *t <= self.now() && ran);
            if !had_cost && !timed_out_again {
                if let Err(failure) = signed_in {
                    return failure;
                }
                if let Some(end) = end {
                    return self.set_expired(id, end);
                }
            }
        }

        let reason = match answer {
            Err(_) if timed_out_again => "two usage requests in a row did not end in time",
            Err(e) => return failure_of(&e, "usage request"),
            Ok(UsageOutcome::Unavailable | UsageOutcome::Report(_)) => {
                return failure(
                    "response",
                    "Claude Code could not get this subscription's usage. ModelMeter will try \
                     again.",
                    "the usage report has no rate limits",
                )
            }
            Ok(UsageOutcome::NoReport) => {
                // Claude Code leaves the report out for accounts without a plan.
                if status.as_ref().is_some_and(|s| s.subscription_type.is_none() && s.plan_tier.is_none()) {
                    return failure(
                        "permission",
                        "Claude Code reports no plan limits for this account.",
                        "no usage report; the account has no plan",
                    );
                }
                // It also does for a sign-in that has stopped working, which it
                // can do before its end date.
                let end = status.map_or(sub.login_expires_at, |s| s.login_expires_at);
                if let Some(end) = end.filter(|t| t - self.now() <= STOPS_EARLY) {
                    return self.set_expired(id, end);
                }
                return failure("response", NO_REPORT, "no usage report in the answer");
            }
            Ok(UsageOutcome::RanAsPrompt { .. }) => "the usage request was run as a prompt",
        };

        warn!(%version, reason, "stopping claude usage checks");
        self.state().timed_out = None;
        let now = self.now();
        let halt = Halt {
            version: version.to_string(),
            since: retried.filter(|_| timed_out_again).map_or(now, |h| h.since),
            retry_at: timed_out_again.then_some(now + RETRY_INTERVAL),
        };
        if let Err(e) = self.db.with_conn(|c| store::set_halt(c, Some(&halt))) {
            // Requests would go on; better none at all.
            warn!("could not store that claude checks are stopped: {e:#}");
            self.claude.stop();
        }
        self.changed(None);
        self.halted(&halt, format!("{reason} (Claude Code {version})"))
    }

    fn halted(&self, halt: &Halt, detail: String) -> SyncFailure {
        let kind = if halt.retry_at.is_some() { "timeout" } else { "response" };
        failure(kind, &halt_message(halt, (self.clock)()), &detail)
    }

    /// Stores a sign-in status; an error unless it is a subscription.
    fn signed_in(&self, id: i64, status: &SignIn) -> Result<(), SyncFailure> {
        let now = self.now();
        let saved = self.db.with_transaction(|tx| {
            let Some(sub) = store::get(tx, id)? else { return Ok(None) };
            store::save_sign_in(tx, &sub, status, now)?;
            store::get(tx, id)
        });
        let sub = saved.map_err(|e| internal(&e))?;
        if status.is_subscription() {
            return Ok(());
        }
        if status.logged_in {
            return Err(failure("auth", NOT_A_SUBSCRIPTION, "signed in without a subscription"));
        }
        match sub {
            Some(Stored {
                sign_in_state: SignInState::Expired, login_expires_at: Some(end), ..
            }) => Err(self.expired(end)),
            _ => Err(failure("auth", NOT_SIGNED_IN, "signed out")),
        }
    }

    /// Records that the sign-in, which ends at `end`, does not work any more.
    fn set_expired(&self, id: i64, end: i64) -> SyncFailure {
        let state = SignInState::Expired;
        if let Err(e) = self.db.with_conn(|c| store::set_sign_in_state(c, id, state)) {
            warn!(provider_id = id, "could not store expired sign-in: {e:#}");
        }
        self.expired(end)
    }

    fn expired(&self, end: i64) -> SyncFailure {
        let offset = i64::from((self.clock)().utc_offset_secs);
        let day = DateTime::from_timestamp(end + offset, 0)
            .map_or_else(|| "an earlier day".into(), |d| d.format("%b %-d").to_string());
        let message = if end <= self.now() {
            format!("The sign-in expired on {day}. Sign in again to get new readings.")
        } else {
            format!(
                "The sign-in has stopped working, shortly before its end date of {day}. Sign in \
                 again to get new readings."
            )
        };
        failure("auth", &message, "sign-in expired")
    }

    // -----------------------------------------------------------------------
    // The program
    // -----------------------------------------------------------------------

    /// Finds the program and its version. Asks for the version again when the
    /// file has changed, and lifts the stop once the version is another one.
    fn find_program(&self) -> Result<(ProgramFile, Version), SyncFailure> {
        let stored = self.db.with_conn(store::program).map_err(|e| internal(&e))?;
        let file = self
            .claude
            .locate(stored.custom_path.as_deref())
            .map_err(|e| failure_of(&e, "locating Claude Code"))?;
        let known = self.state().program.clone().filter(|(f, _)| *f == file);
        let version = match known {
            Some((_, version)) => version,
            None => {
                let version =
                    self.claude.version(&file.path).map_err(|e| failure_of(&e, "version check"))?;
                self.state().program = Some((file.clone(), version));
                self.changed(None);
                version
            }
        };
        if stored.halt.is_some_and(|h| h.version != version.to_string()) {
            self.db.with_conn(|c| store::set_halt(c, None)).map_err(|e| internal(&e))?;
            self.changed(None);
        }
        Ok((file, version))
    }

    fn usable_program(&self) -> Result<(ProgramFile, Version), SyncFailure> {
        let (file, version) = self.find_program()?;
        if version < MINIMUM_VERSION {
            return Err(failure("program", &too_old(version), &format!("Claude Code {version}")));
        }
        Ok((file, version))
    }

    /// The state without running the program; `None` if that is not possible.
    fn program_if_known(&self) -> Result<Option<Program>> {
        let stored = self.db.with_conn(store::program)?;
        let found = self.claude.locate(stored.custom_path.as_deref());
        let known = self.state().program.clone();
        let clock = (self.clock)();
        Ok(match (found, known) {
            (Err(e), _) => Some(program_view(stored, Err(failure_of(&e, "").message), None, clock)),
            (Ok(file), Some((known, version))) if known == file => {
                Some(program_view(stored, Ok(version), Some(file), clock))
            }
            _ => None,
        })
    }

    fn program(&self) -> Result<Program> {
        let found = self.find_program();
        // Read after: finding the program may lift the stop.
        let stored = self.db.with_conn(store::program)?;
        let file = self.claude.locate(stored.custom_path.as_deref()).ok();
        let version = found.map(|(_, v)| v).map_err(|f| f.message);
        Ok(program_view(stored, version, file, (self.clock)()))
    }

    fn set_program_path(&self, path: Option<String>) -> Result<Program> {
        let path = path.map(|p| p.trim().trim_matches('"').to_string()).filter(|p| !p.is_empty());
        let path = path.map(PathBuf::from);
        if let Some(path) = &path {
            if !path.is_absolute() {
                bail!("Enter the full path of the Claude Code program.");
            }
            self.claude
                .locate(Some(path))
                .and_then(|file| self.claude.version(&file.path))
                .map_err(|e| match e {
                    CliError::Unreadable { .. } | CliError::Failed { .. } => {
                        anyhow!("This program is not Claude Code.")
                    }
                    e => anyhow!(failure_of(&e, "").message),
                })?;
        }
        self.db.with_conn(|c| store::set_custom_path(c, path.as_deref()))?;
        self.program()
    }

    // -----------------------------------------------------------------------
    // Signing in
    // -----------------------------------------------------------------------

    fn target(&self, folder: Option<&str>) -> Result<Target> {
        let all = self.db.with_conn(store::list)?;
        let raw = folder.map(str::trim);
        let key = raw.map(|f| folder_key(Path::new(f))).unwrap_or_default();
        let subscription = all.into_iter().find(|s| s.folder_key == key && raw != Some(""));
        let config_dir = match (&subscription, raw) {
            (Some(s), _) => s.config_dir.clone(),
            (None, None) => None,
            (None, Some(raw)) => Some(check_folder(raw, &self.places)?),
        };
        Ok(Target { config_dir, key, subscription })
    }

    /// Who is signed in; a folder that does not exist has no sign-in, and
    /// Claude Code must not create it.
    fn ask_sign_in(&self, config_dir: Option<&Path>) -> Result<SignIn> {
        if config_dir.is_some_and(|d| !d.is_dir()) {
            return Ok(SignIn::default());
        }
        let (program, _) = self.usable_program().map_err(|f| anyhow!(f.message))?;
        self.claude
            .sign_in_status(&program.path, config_dir)
            .map_err(|e| anyhow!(failure_of(&e, "sign-in status").message))
    }

    fn folder_sign_in(&self, target: Target) -> Result<FolderSignIn> {
        let status = self.ask_sign_in(target.config_dir.as_deref())?;
        let now = self.now();
        let id = target.subscription.as_ref().map(|s| s.provider.id);
        let all = self.db.with_transaction(|tx| {
            if let Some(sub) = &target.subscription {
                store::save_sign_in(tx, sub, &status, now)?;
            }
            store::list(tx)
        })?;

        let mut signed_in_again = None;
        let pending = {
            let mut state = self.state();
            let done = state.pending_sign_ins.get(&target.key).is_some_and(|p| {
                (status.is_subscription() && status != p.before)
                    || !(0..SIGN_IN_WAIT).contains(&(now - p.opened_at))
            });
            if done {
                state.pending_sign_ins.remove(&target.key);
                if let Some(id) = id.filter(|_| status.is_subscription()) {
                    state.exempt.insert(id);
                    signed_in_again = Some(id);
                }
            }
            state.pending_sign_ins.contains_key(&target.key)
        };
        if let Some(id) = signed_in_again {
            self.db.with_conn(|c| store::clear_unanswered(c, id))?;
            self.wake.notify_one();
        }
        if id.is_some() {
            self.changed(id);
        }

        let same_account_as = if status.is_subscription() {
            store::same_account(&all, status.email.as_deref(), status.org_id.as_deref(), id)
        } else {
            Vec::new()
        };
        let sign_in = match all.iter().find(|s| Some(s.provider.id) == id) {
            Some(sub) => sign_in_info(sub),
            None => SignInInfo {
                state: match (status.is_subscription(), status.logged_in) {
                    (true, _) => SignInState::SignedIn,
                    (false, true) => SignInState::NotSubscription,
                    (false, false) => SignInState::SignedOut,
                },
                plan_label: plan_label(&status.plan_tier, &status.subscription_type),
                email: status.email,
                organization: status.organization,
                subscription_type: status.subscription_type,
                expires_at: status.login_expires_at,
                checked_at: Some(now),
            },
        };
        Ok(FolderSignIn {
            is_default: target.config_dir.is_none(),
            folder: self.folder_text(target.config_dir.as_deref()),
            sign_in,
            subscription_id: id,
            same_account_as,
            sign_in_pending: pending,
        })
    }

    fn open_sign_in(&self, folder: Option<&str>) -> Result<OpenedSignIn> {
        let target = self.target(folder)?;
        let (program, _) = self.usable_program().map_err(|f| anyhow!(f.message))?;
        let config_dir = target.config_dir.as_deref();
        if let Some(dir) = config_dir {
            create_folder(dir)?;
        }
        let before = self.ask_sign_in(config_dir)?;
        let opened = self
            .claude
            .open_sign_in(&program.path, config_dir)
            .map_err(|e| anyhow!(failure_of(&e, "opening the sign-in").message))?;
        self.state()
            .pending_sign_ins
            .insert(target.key, PendingSignIn { opened_at: self.now(), before });
        Ok(OpenedSignIn {
            opened,
            folder: self.folder_text(config_dir),
            command: sign_in_command(&program.path, config_dir),
            shell: if cfg!(windows) { "powershell" } else { "sh" },
        })
    }

    // -----------------------------------------------------------------------
    // Views
    // -----------------------------------------------------------------------

    fn folder_text(&self, config_dir: Option<&Path>) -> String {
        config_dir.map_or_else(|| text(&self.places.default_folder()), text)
    }

    fn list(&self, all_paused: bool) -> Result<Vec<Subscription>> {
        // One transaction, so that a reading is never half old, half new.
        let (all, limits, halt) = self.db.with_transaction(|tx| {
            let all = store::list(tx)?;
            let limits = all
                .iter()
                .map(|s| store::limits(tx, s.provider.id))
                .collect::<Result<Vec<_>>>()?;
            Ok((all, limits, store::program(tx)?.halt))
        })?;
        let clock = (self.clock)();
        let now = clock.now;
        // A stored message names the time of the next attempt as it was then.
        let up_to_date = |message: &String| match &halt {
            _ if !message.starts_with(TIMED_OUT_TWICE) => message.clone(),
            Some(halt) => halt_message(halt, clock),
            None => TIMED_OUT.into(),
        };
        let state = self.state();
        Ok(all
            .iter()
            .zip(limits)
            .map(|(s, limits)| {
                let p = &s.provider;
                let exempt = state.exempt.contains(&p.id);
                let wait = !exempt && !may_request(s.usage_requested_at, now);
                Subscription {
                    id: p.id,
                    name: p.display_name.clone(),
                    account_label: p.account_label.clone(),
                    sync_paused: p.sync_paused,
                    is_default: s.config_dir.is_none(),
                    folder: self.folder_text(s.config_dir.as_deref()),
                    sign_in: sign_in_info(s),
                    same_account_as: if s.sign_in_state == SignInState::SignedIn {
                        let (email, org) = (s.email.as_deref(), s.org_id.as_deref());
                        store::same_account(&all, email, org, Some(p.id))
                    } else {
                        Vec::new()
                    },
                    reading: s.reading_at.map(|taken_at| Reading {
                        taken_at,
                        limits,
                        extra_usage: s.extra_usage.clone(),
                    }),
                    last_check: p.last_sync_attempted_at.map(|at| LastCheck {
                        at,
                        succeeded: p.last_sync_status == "ok",
                        error_kind: p.last_error_kind.clone(),
                        error_message: p.last_error_message.as_ref().map(up_to_date),
                        error_detail: p.last_error_detail.clone(),
                        failing_since: p.failing_since,
                        consecutive_failures: p.consecutive_failures,
                    }),
                    checking: state.checking.contains(&p.id),
                    next_check_at: (!all_paused && !p.sync_paused && halt.is_none())
                        .then(|| due_at(s).filter(|_| !exempt).unwrap_or(now)),
                    refresh_available_at: s
                        .usage_requested_at
                        .filter(|_| wait)
                        .map(|t| t + CHECK_INTERVAL),
                }
            })
            .collect())
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn sign_in_info(s: &Stored) -> SignInInfo {
    SignInInfo {
        state: s.sign_in_state,
        email: s.email.clone(),
        organization: s.organization.clone(),
        subscription_type: s.subscription_type.clone(),
        plan_label: plan_label(&s.plan_tier, &s.subscription_type),
        expires_at: s.login_expires_at,
        checked_at: s.sign_in_checked_at,
    }
}

fn plan_label(tier: &Option<String>, kind: &Option<String>) -> Option<String> {
    tier.as_deref().or(kind.as_deref()).map(readable)
}

fn program_view(
    stored: store::ProgramRow,
    version: Result<Version, String>,
    file: Option<ProgramFile>,
    clock: Clock,
) -> Program {
    let known = version.as_ref().ok().copied();
    let meets_minimum = known.is_some_and(|v| v >= MINIMUM_VERSION);
    Program {
        found: file.is_some(),
        path: file.map(|f| text(&f.path)),
        custom_path: stored.custom_path.as_deref().map(text),
        version: known.map(|v| v.to_string()),
        minimum_version: MINIMUM_VERSION.to_string(),
        meets_minimum,
        problem: match version {
            Ok(v) => (!meets_minimum).then(|| too_old(v)),
            Err(message) => Some(message),
        },
        checks_halted: stored.halt.map(|h| ChecksHalted {
            since: h.since,
            message: halt_message(&h, clock),
            next_attempt_at: h.retry_at,
            version: h.version,
        }),
    }
}

// ---------------------------------------------------------------------------
// Failures
// ---------------------------------------------------------------------------

fn failure(kind: &str, message: &str, detail: &str) -> SyncFailure {
    SyncFailure { kind: kind.into(), message: message.into(), detail: detail.into() }
}

fn internal(e: &anyhow::Error) -> SyncFailure {
    let detail = format!("{e:#}");
    failure(
        "internal",
        "ModelMeter could not read or save this subscription in its local database.",
        &crate::logging::redact_if_key(&detail),
    )
}

/// Why requests are stopped for all subscriptions, and what happens next.
fn halt_message(halt: &Halt, clock: Clock) -> String {
    let Some(retry_at) = halt.retry_at else { return HALTED.into() };
    let when = if clock.now < retry_at {
        clock.local_time(retry_at, "at ")
    } else {
        "shortly".into()
    };
    format!("{TIMED_OUT_TWICE} ModelMeter will try again {when}, or press Check again.")
}

fn too_old(version: Version) -> String {
    format!(
        "Claude Code {version} is too old. ModelMeter needs version {MINIMUM_VERSION} or later; \
         update Claude Code."
    )
}

/// Whether the latest failure of a subscription lies with the Claude Code
/// program, and so concerns all subscriptions.
pub(crate) fn is_program_failure(provider: &ProviderRow) -> bool {
    provider.provider_type == store::PROVIDER_TYPE
        && (provider.last_error_kind.as_deref() == Some("program")
            || provider
                .last_error_message
                .as_deref()
                .is_some_and(|m| m == HALTED || m.starts_with(TIMED_OUT_TWICE)))
}

/// `doing`: what was being done, for the technical detail.
fn failure_of(e: &CliError, doing: &str) -> SyncFailure {
    let ended = |stderr: &str| match stderr {
        "" => String::new(),
        stderr => format!("; stderr: {stderr}"),
    };
    match e {
        CliError::NotFound => failure(
            "program",
            "Claude Code was not found on this computer. Install it, or set its location in \
             ModelMeter.",
            "not on PATH and not in ~/.local/bin",
        ),
        CliError::CustomPathInvalid(path) => failure(
            "program",
            "Claude Code is not at the location set in ModelMeter. Correct the location or clear \
             it.",
            &format!("not a program: {}", path.display()),
        ),
        CliError::OnlyNpmLauncher(path) => failure(
            "program",
            "This installation of Claude Code cannot be used by ModelMeter. Install the native \
             version of Claude Code.",
            &format!("only an npm launcher was found: {}", path.display()),
        ),
        CliError::CannotStart(why) => {
            failure("program", "Claude Code could not be started.", &format!("{doing}: {why}"))
        }
        CliError::TimedOut => failure(
            "timeout",
            TIMED_OUT,
            &format!("{doing}: no answer after 30 seconds"),
        ),
        CliError::Failed { exit_code, stderr } => {
            let code = exit_code.map_or("none".into(), |c| c.to_string());
            failure(
                "program",
                "Claude Code stopped with an error. ModelMeter will try again.",
                &format!("{doing}: exit code {code}{}", ended(stderr)),
            )
        }
        CliError::Unreadable { stderr } => failure(
            "response",
            "Claude Code gave an answer that ModelMeter could not read.",
            &format!("{doing}: unreadable answer{}", ended(stderr)),
        ),
    }
}

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod tests;
