#![forbid(unsafe_code)]

//! Provider management: the operations behind the Providers screen.
//!
//! Each function here is one complete user action — it keeps the database
//! row, the OS keystore entry and the sync coordinator consistent with each
//! other, so the Tauri command layer is a thin wrapper and the behaviour is
//! testable without a window.
//!
//! # Keystore naming
//!
//! Every key-based provider row records the keystore account its secret lives
//! under (`providers.keystore_account`):
//!
//! - rows created before multi-account support keep the entry they always
//!   had, named after the provider type (`"openai"`); no secret is ever moved;
//! - rows created here get a fresh unique name (`"openai-3f9c…"`), so two
//!   accounts of one provider type never share or overwrite a secret.
//!
//! Removing a provider deletes the entry its row names and no other.
//!
//! # Errors
//!
//! Functions return `anyhow::Result`. The top-level message of every error
//! raised *by this module* is a plain sentence suitable for showing to the
//! user.

use anyhow::{anyhow, bail, Context, Result};
use tracing::{info, warn};
use zeroize::Zeroizing;

use crate::crud::{self, NewProvider, ProviderUpdate};
use crate::db::Database;
use crate::providers::{
    build_provider, build_provider_with_key, descriptor, unix_now, InvalidReason, KeyHintProbe,
    KeyValidation, Provider, ProviderError, ProviderRow,
};
use crate::secrets::{key_hint, new_keystore_account, SecretStore};
use crate::subscriptions::{store, Subscriptions};
use crate::sync::{blocking, SyncCoordinator};

/// Longest display name / account label accepted, in characters.
pub const MAX_NAME_CHARS: usize = 80;

// ---------------------------------------------------------------------------
// Add / remove
// ---------------------------------------------------------------------------

/// Input for [`add_provider`].
pub struct AddProvider {
    /// Provider type slug (e.g. `"openai"`).
    pub provider_type: String,
    /// Name shown in the UI. Blank falls back to the provider type's name.
    pub display_name: String,
    /// Optional label distinguishing accounts of one type (e.g. `"Work"`).
    pub account_label: Option<String>,
    /// The API key. Ignored for provider types that need none.
    pub key: Zeroizing<String>,
}

/// Adds a provider account: creates the row (at the end of the sort order),
/// stores the key under a keystore name unique to the row, and starts its
/// first sync.
///
/// The key is *not* validated here; callers validate first
/// (`validate_provider_key`). If the key cannot be stored the row is removed
/// again, so a failed add leaves nothing behind.
///
/// For `claude_code` this adds the default Claude Code sign-in; see
/// [`add_subscription`] for others.
///
/// Fails if the type is unknown, if the type allows only one account and one
/// exists, if a required key is blank, or if the default Claude Code sign-in
/// was added before.
pub async fn add_provider(
    db: &Database,
    secrets: &SecretStore,
    sync: &SyncCoordinator,
    request: AddProvider,
) -> Result<ProviderRow> {
    let desc = descriptor(&request.provider_type)
        .ok_or_else(|| anyhow!("Unknown provider type: {}.", request.provider_type))?;

    let display_name = match request.display_name.trim() {
        "" => desc.display_name.to_string(),
        name => checked_name(name, "Display name")?,
    };
    let account_label = normalise_label(request.account_label.as_deref())?;

    if desc.key_required && request.key.trim().is_empty() {
        bail!("{} is required.", desc.key_label);
    }

    let (keystore_account, hint) = if desc.key_required {
        (Some(new_keystore_account(desc.slug)?), key_hint(request.key.as_str()))
    } else {
        (None, None)
    };

    // 1. Row first: it reserves the keystore name.
    let slug = desc.slug;
    let allows_multiple = desc.allows_multiple;
    let type_name = desc.display_name;
    let row = blocking(|| {
        db.with_transaction(|tx| {
            if !allows_multiple && crud::count_providers_of_type(tx, slug)? > 0 {
                bail!("Only one {type_name} provider can be added.");
            }
            let id = crud::create_provider(
                tx,
                &NewProvider {
                    provider_type: slug,
                    display_name: &display_name,
                    account_label: account_label.as_deref(),
                    keystore_account: keystore_account.as_deref(),
                    key_hint: hint.as_deref(),
                    created_at: unix_now(),
                },
            )?;
            if slug == store::PROVIDER_TYPE {
                store::insert(tx, id, None)?;
            }
            crud::get_provider(tx, id)?.context("provider row missing right after insert")
        })
    })?;

    // 2. Secret under the row's own keystore name.
    if let Some(account) = &row.keystore_account {
        if let Err(e) = blocking(|| secrets.set(account, request.key.as_str())) {
            // Roll the row back; nothing was stored.
            let id = row.id;
            if let Err(rollback) = blocking(|| db.with_conn(|c| crud::delete_provider(c, id))) {
                warn!(provider_id = id, %rollback, "could not roll back provider row");
            }
            return Err(e.context("The key could not be saved to the system keystore."));
        }
    }

    // 3. Register with the sync coordinator; this starts the first sync.
    sync.on_provider_added(row.id).await;
    info!(provider_id = row.id, provider_type = slug, "provider added");
    Ok(row)
}

/// Adds a Claude subscription and starts its first check. `folder` is the
/// Claude Code configuration folder, created if missing; `None` is the
/// default Claude Code sign-in.
///
/// Fails with a plain sentence if the name is blank or too long, the folder
/// is not suitable, or another subscription uses it.
pub async fn add_subscription(
    db: &Database,
    sync: &SyncCoordinator,
    subscriptions: &Subscriptions,
    name: &str,
    folder: Option<&str>,
) -> Result<ProviderRow> {
    let name = checked_name(name, "Name")?;
    let folder = folder.map(|f| subscriptions.prepare_folder(f)).transpose()?;
    let row = blocking(|| {
        db.with_transaction(|tx| {
            let id = crud::create_provider(
                tx,
                &NewProvider {
                    provider_type: store::PROVIDER_TYPE,
                    display_name: &name,
                    account_label: None,
                    keystore_account: None,
                    key_hint: None,
                    created_at: unix_now(),
                },
            )?;
            store::insert(tx, id, folder.as_deref())?;
            crud::get_provider(tx, id)?.context("provider row missing right after insert")
        })
    })?;
    sync.on_provider_added(row.id).await;
    info!(provider_id = row.id, "claude subscription added");
    Ok(row)
}

/// Removes a provider account: deletes the row (its usage records and
/// balances go with it), deletes the keystore entry that row named — and only
/// that one — and stops syncing it.
///
/// Returns `false` if no such provider exists.
///
/// For a Claude subscription, the Claude Code configuration folder and the
/// sign-in in it are left as they are.
///
/// The keystore entry is queued for deletion in the same transaction that
/// deletes the row, then deleted. If the delete fails (or the app dies in
/// between) the entry stays queued and is retried at the next start, see
/// [`process_pending_keystore_deletions`].
pub async fn remove_provider(
    db: &Database,
    secrets: &SecretStore,
    sync: &SyncCoordinator,
    id: i64,
) -> Result<bool> {
    let removed = blocking(|| {
        db.with_transaction(|tx| {
            let Some(row) = crud::get_provider(tx, id)? else {
                return Ok(None);
            };
            crud::delete_provider(tx, id)?;
            // Rows without a recorded account (claude_code) may still own an
            // entry under the type name, written by versions that stored a
            // placeholder for every provider.
            let account = row.keystore_account.clone().unwrap_or_else(|| row.provider_type.clone());
            // Never delete an entry another row still points at.
            let orphaned = !crud::keystore_account_in_use(tx, &account)?;
            if orphaned {
                crud::queue_pending_keystore_deletion(tx, &account)?;
            }
            Ok(Some((row, orphaned.then_some(account))))
        })
    })?;

    let Some((row, account)) = removed else {
        return Ok(false);
    };

    if let Some(account) = account {
        delete_queued_secret(db, secrets, &account);
    }

    sync.on_provider_deleted(id).await;
    info!(provider_id = id, provider_type = %row.provider_type, "provider removed");
    Ok(true)
}

/// Deletes one queued keystore entry and takes it off the queue. Failure is
/// logged and leaves it queued.
fn delete_queued_secret(db: &Database, secrets: &SecretStore, account: &str) -> bool {
    match blocking(|| secrets.delete(account)) {
        Ok(()) => {
            if let Err(e) =
                blocking(|| db.with_conn(|c| crud::clear_pending_keystore_deletion(c, account)))
            {
                warn!(%e, "could not clear pending keystore deletion");
            }
            true
        }
        Err(e) => {
            warn!(%e, "could not delete keystore entry; will retry at next start");
            false
        }
    }
}

/// Deletes keystore entries that were queued for removal: the retired x.ai
/// key (queued by migration 8) and any entry a provider removal could not
/// delete at the time.
///
/// Call once at startup, after the database is open. Best effort and
/// idempotent: an entry that does not exist counts as deleted, a failure is
/// logged and retried at the next start, and nothing here ever returns an
/// error or reads a secret. An account that a provider row points at is never
/// deleted — it is just dropped from the queue.
///
/// Returns the number of queue entries cleared.
pub fn process_pending_keystore_deletions(db: &Database, secrets: &SecretStore) -> usize {
    let pending = match db.with_conn(crud::list_pending_keystore_deletions) {
        Ok(p) => p,
        Err(e) => {
            warn!(%e, "could not read pending keystore deletions");
            return 0;
        }
    };

    let mut cleared = 0;
    for account in pending {
        let in_use = match db.with_conn(|c| crud::keystore_account_in_use(c, &account)) {
            Ok(v) => v,
            Err(e) => {
                warn!(%e, "could not check keystore account use; leaving it queued");
                continue;
            }
        };
        if in_use {
            if db.with_conn(|c| crud::clear_pending_keystore_deletion(c, &account)).is_ok() {
                cleared += 1;
            }
            continue;
        }
        if delete_queued_secret(db, secrets, &account) {
            cleared += 1;
        }
    }
    cleared
}

// ---------------------------------------------------------------------------
// Edit / reorder
// ---------------------------------------------------------------------------

/// Changes a provider's user-editable settings (display name, account label,
/// include-in-totals, paused). Fields left `None` are not touched.
///
/// - The display name is trimmed and must not be blank.
/// - The label is trimmed; a blank label clears it.
/// - Pausing takes effect for every later sync round (a sync already in
///   flight finishes). Un-pausing starts a sync straight away, unless sync is
///   paused globally.
///
/// Returns the updated row.
pub async fn update_provider(
    db: &Database,
    sync: &SyncCoordinator,
    id: i64,
    update: ProviderUpdate,
) -> Result<ProviderRow> {
    let update = ProviderUpdate {
        display_name: match update.display_name.as_deref() {
            Some(name) => Some(checked_name(name, "Display name")?),
            None => None,
        },
        account_label: match &update.account_label {
            Some(label) => Some(normalise_label(label.as_deref())?),
            None => None,
        },
        ..update
    };

    let (before, after) = blocking(|| {
        db.with_transaction(|tx| {
            let before = crud::get_provider(tx, id)?.ok_or_else(not_found)?;
            crud::update_provider(tx, id, &update)?;
            let after = crud::get_provider(tx, id)?.ok_or_else(not_found)?;
            Ok((before, after))
        })
    })?;

    if !before.sync_paused && after.sync_paused {
        sync.on_provider_paused(id).await;
    } else if before.sync_paused && !after.sync_paused {
        // Rejected while sync is paused globally; the next round picks it up.
        let _ = sync.trigger_provider(id).await;
    }
    Ok(after)
}

/// Sets the order providers are listed in. `ordered_ids` must contain every
/// provider id exactly once; otherwise nothing changes and an error is
/// returned. Returns all providers in the new order.
pub fn reorder_providers(db: &Database, ordered_ids: &[i64]) -> Result<Vec<ProviderRow>> {
    db.with_transaction(|tx| {
        crud::reorder_providers(tx, ordered_ids)?;
        crud::list_providers(tx)
    })
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// Replaces a provider's API key.
///
/// The new key is validated against the provider first. Only if it is fully
/// valid is anything changed: the key is stored under the row's existing
/// keystore name (overwriting the old key), the key hint is updated, the
/// failure streak is cleared and a sync is started. All synced history is
/// kept. Any other validation result is returned as-is and the old key stays
/// in place.
///
/// Fails if the provider does not exist, takes no key, the key is blank, or
/// the provider could not be reached to validate it.
pub async fn replace_provider_key(
    db: &Database,
    secrets: &SecretStore,
    sync: &SyncCoordinator,
    id: i64,
    key: Zeroizing<String>,
) -> Result<KeyValidation> {
    let row = load(db, id)?;
    require_key_based(&row)?;
    let validator = build_provider_with_key(&row.provider_type, key.clone())?;
    replace_provider_key_with(db, secrets, sync, id, key, validator.as_ref()).await
}

/// [`replace_provider_key`] with the validating client supplied by the caller
/// (`validator` must be built around `key`). Exists so tests can validate
/// without a network.
pub async fn replace_provider_key_with(
    db: &Database,
    secrets: &SecretStore,
    sync: &SyncCoordinator,
    id: i64,
    key: Zeroizing<String>,
    validator: &dyn Provider,
) -> Result<KeyValidation> {
    let row = load(db, id)?;
    let desc = require_key_based(&row)?;
    if key.trim().is_empty() {
        bail!("{} is required.", desc.key_label);
    }

    let validation = check_key(validator).await?;
    if !matches!(validation, KeyValidation::Valid) {
        return Ok(validation);
    }

    // Same keystore name as before, so the swap is a single overwrite. A
    // key-based row always has one; allocate a name if it somehow does not.
    let (account, newly_named) = match row.keystore_account.clone() {
        Some(account) => (account, false),
        None => (new_keystore_account(&row.provider_type)?, true),
    };
    blocking(|| secrets.set(&account, key.as_str()))
        .context("The key could not be saved to the system keystore.")?;

    let hint = key_hint(key.as_str());
    blocking(|| {
        db.with_transaction(|tx| {
            if newly_named {
                crud::set_provider_keystore_account(tx, id, &account)?;
            }
            crud::set_provider_key_hint(tx, id, hint.as_deref())?;
            crud::clear_sync_failure(tx, id)
        })
    })?;

    // Rejected while this provider or all syncing is paused; that is fine,
    // the key is stored and the next sync will use it.
    let _ = sync.trigger_provider(id).await;
    info!(provider_id = id, "provider key replaced");
    Ok(validation)
}

/// Checks the key currently stored for a provider against the provider's API.
/// Nothing is changed, apart from recording the key hint of a row that has
/// none yet (the key is being read anyway).
///
/// Not for Claude subscriptions, which have no key; see
/// `Subscriptions::validate`.
pub async fn test_provider_key(
    db: &Database,
    secrets: &SecretStore,
    id: i64,
) -> Result<KeyValidation> {
    let row = load(db, id)?;
    let (provider, probe) = build_provider(&row, secrets)?;
    test_provider_key_with(db, id, provider.as_ref(), &probe).await
}

/// [`test_provider_key`] with the client supplied by the caller.
pub async fn test_provider_key_with(
    db: &Database,
    id: i64,
    provider: &dyn Provider,
    probe: &KeyHintProbe,
) -> Result<KeyValidation> {
    let validation = check_key(provider).await;
    if let Some(hint) = probe.observed() {
        if let Err(e) =
            blocking(|| db.with_conn(|c| crud::set_provider_key_hint_if_missing(c, id, &hint)))
        {
            warn!(provider_id = id, %e, "could not store key hint (non-fatal)");
        }
    }
    validation
}

/// Runs the provider's credential check and folds "the provider said no"
/// errors into a `KeyValidation`, so callers get one answer about the key.
/// Only failures to get an answer at all (network, server, …) are errors,
/// reported with the plain-language sentence for that failure.
async fn check_key(provider: &dyn Provider) -> Result<KeyValidation> {
    match provider.validate_credential().await {
        Ok(v) => Ok(v),
        Err(ProviderError::AuthInvalid) => {
            Ok(KeyValidation::Invalid { reason: InvalidReason::NotAccepted })
        }
        Err(ProviderError::BillingIssue) => {
            Ok(KeyValidation::Invalid { reason: InvalidReason::BillingIssue })
        }
        Err(
            ProviderError::AuthInsufficientPermission { detail }
            | ProviderError::Forbidden { detail },
        ) => Ok(KeyValidation::InsufficientPermission { hint: detail }),
        Err(e) => {
            warn!(kind = e.kind(), error = %e, "key check could not be completed");
            Err(anyhow!("{}", e.user_message()))
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn not_found() -> anyhow::Error {
    anyhow!("This provider no longer exists.")
}

fn load(db: &Database, id: i64) -> Result<ProviderRow> {
    blocking(|| db.with_conn(|c| crud::get_provider(c, id)))?.ok_or_else(not_found)
}

fn require_key_based(row: &ProviderRow) -> Result<&'static crate::providers::ProviderDescriptor> {
    let desc = descriptor(&row.provider_type)
        .ok_or_else(|| anyhow!("Unknown provider type: {}.", row.provider_type))?;
    if !desc.key_required {
        bail!("{} does not use an API key.", desc.display_name);
    }
    Ok(desc)
}

fn checked_name(raw: &str, what: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        bail!("{what} cannot be empty.");
    }
    if name.chars().count() > MAX_NAME_CHARS {
        bail!("{what} cannot be longer than {MAX_NAME_CHARS} characters.");
    }
    Ok(name.to_string())
}

/// Trims a label; blank (or absent) means "no label".
fn normalise_label(raw: Option<&str>) -> Result<Option<String>> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(label) => checked_name(label, "Account label").map(Some),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::crud::SyncFailure;
    use crate::providers::MockProvider;
    use crate::sync::{ProviderFactory, SyncTriggerError};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const KEY_A: &str = "sk-test-aaaaaaaaaaaaaaaa1111";
    const KEY_B: &str = "sk-test-bbbbbbbbbbbbbbbb2222";
    const KEY_C: &str = "sk-test-cccccccccccccccc3333";

    struct Env {
        db: Database,
        secrets: SecretStore,
        sync: SyncCoordinator,
        /// Number of provider clients the coordinator has built, i.e. syncs started.
        syncs: Arc<AtomicUsize>,
    }

    /// In-memory database + in-memory secrets + a coordinator whose provider
    /// clients are mocks. Nothing here can reach the OS keystore or a network.
    fn env() -> Env {
        let db = Database::open_in_memory().unwrap();
        let secrets = SecretStore::in_memory();
        let syncs = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&syncs);
        let factory: ProviderFactory = Arc::new(move |_row, _secrets| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok((mock(KeyValidation::Valid), KeyHintProbe::default()))
        });
        let (sync, _rx) =
            SyncCoordinator::with_provider_factory(db.clone(), secrets.clone(), AppConfig::default(), factory);
        Env { db, secrets, sync, syncs }
    }

    fn mock(validation: KeyValidation) -> Box<dyn Provider> {
        Box::new(MockProvider { usage: vec![], balance: None, validation })
    }

    async fn add(env: &Env, provider_type: &str, name: &str, key: &str) -> ProviderRow {
        add_provider(
            &env.db,
            &env.secrets,
            &env.sync,
            AddProvider {
                provider_type: provider_type.into(),
                display_name: name.into(),
                account_label: None,
                key: Zeroizing::new(key.into()),
            },
        )
        .await
        .unwrap()
    }

    fn get(env: &Env, id: i64) -> ProviderRow {
        env.db.with_conn(|c| crud::get_provider(c, id)).unwrap().unwrap()
    }

    /// Lets spawned sync tasks run to completion (they are all in-memory).
    async fn settle(env: &Env) {
        for _ in 0..200 {
            tokio::task::yield_now().await;
            let status = env.sync.get_status().await;
            if status.providers.values().all(|p| p.state != "running") {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("sync tasks did not settle");
    }

    // -- add --

    #[tokio::test]
    async fn add_stores_the_key_under_a_name_unique_to_the_row() {
        let env = env();
        let a = add(&env, "openai", "OpenAI", KEY_A).await;
        let b = add(&env, "openai", "OpenAI (work)", KEY_B).await;

        let account_a = a.keystore_account.clone().unwrap();
        let account_b = b.keystore_account.clone().unwrap();
        assert_ne!(account_a, account_b);
        assert!(account_a.starts_with("openai-") && account_b.starts_with("openai-"));
        assert_ne!(account_a, "openai", "new rows never take the legacy name");

        assert_eq!(env.secrets.get(&account_a).unwrap().as_str(), KEY_A);
        assert_eq!(env.secrets.get(&account_b).unwrap().as_str(), KEY_B);
        assert!(!env.secrets.contains("openai"), "nothing is written under the type name");

        assert_eq!(a.key_hint.as_deref(), Some("1111"));
        assert_eq!(b.key_hint.as_deref(), Some("2222"));
        assert_eq!((a.sort_order, b.sort_order), (0, 1));
        assert!(a.include_in_totals && !a.sync_paused);
    }

    #[tokio::test]
    async fn add_starts_a_first_sync() {
        let env = env();
        let a = add(&env, "anthropic", "Anthropic", KEY_A).await;
        settle(&env).await;
        assert_eq!(env.syncs.load(Ordering::SeqCst), 1);
        assert_eq!(get(&env, a.id).last_sync_status, "ok");
    }

    #[tokio::test]
    async fn add_trims_names_and_falls_back_to_the_type_name() {
        let env = env();
        let row = add_provider(
            &env.db,
            &env.secrets,
            &env.sync,
            AddProvider {
                provider_type: "elevenlabs".into(),
                display_name: "   ".into(),
                account_label: Some("  Studio  ".into()),
                key: Zeroizing::new(KEY_A.into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(row.display_name, "ElevenLabs");
        assert_eq!(row.account_label.as_deref(), Some("Studio"));
    }

    #[tokio::test]
    async fn add_rejects_unknown_types_blank_keys_and_a_second_default_claude() {
        let env = env();

        let request = |provider_type: &str, key: &str| AddProvider {
            provider_type: provider_type.into(),
            display_name: "X".into(),
            account_label: None,
            key: Zeroizing::new(key.into()),
        };

        // x.ai is no longer a provider type.
        let err = add_provider(&env.db, &env.secrets, &env.sync, request("xai", KEY_A)).await;
        assert!(err.unwrap_err().to_string().contains("Unknown provider type"));

        let err = add_provider(&env.db, &env.secrets, &env.sync, request("openai", "  ")).await;
        assert!(err.unwrap_err().to_string().contains("required"));

        // claude_code: needs no key, stores no secret; one default sign-in.
        let cc = add_provider(&env.db, &env.secrets, &env.sync, request("claude_code", ""))
            .await
            .unwrap();
        assert_eq!(cc.keystore_account, None);
        assert_eq!(cc.key_hint, None);
        let err = add_provider(&env.db, &env.secrets, &env.sync, request("claude_code", "")).await;
        assert_eq!(
            err.unwrap_err().to_string(),
            "The default Claude Code sign-in has already been added."
        );

        let rows = env.db.with_conn(crud::list_providers).unwrap();
        assert_eq!(rows.len(), 1, "failed adds leave no row behind");
    }

    // -- remove --

    #[tokio::test]
    async fn remove_deletes_its_own_keystore_entry_and_only_its_own() {
        let env = env();
        let a = add(&env, "openai", "A", KEY_A).await;
        let b = add(&env, "openai", "B", KEY_B).await;
        let c = add(&env, "anthropic", "C", KEY_C).await;
        // An unrelated entry that no provider row names.
        env.secrets.set("db-key-like-entry", "unrelated").unwrap();
        settle(&env).await;

        assert!(remove_provider(&env.db, &env.secrets, &env.sync, b.id).await.unwrap());

        assert!(!env.secrets.contains(b.keystore_account.as_deref().unwrap()));
        assert_eq!(env.secrets.get(a.keystore_account.as_deref().unwrap()).unwrap().as_str(), KEY_A);
        assert_eq!(env.secrets.get(c.keystore_account.as_deref().unwrap()).unwrap().as_str(), KEY_C);
        assert!(env.secrets.contains("db-key-like-entry"));

        let ids: Vec<i64> =
            env.db.with_conn(crud::list_providers).unwrap().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![a.id, c.id]);
        assert!(!env.sync.get_status().await.providers.contains_key(&b.id));

        // Nothing left queued except the x.ai entry from the migration.
        assert_eq!(
            env.db.with_conn(crud::list_pending_keystore_deletions).unwrap(),
            vec!["xai".to_string()]
        );

        // Removing again reports "not there" and touches nothing.
        assert!(!remove_provider(&env.db, &env.secrets, &env.sync, b.id).await.unwrap());
        assert!(env.secrets.contains(a.keystore_account.as_deref().unwrap()));
    }

    #[tokio::test]
    async fn remove_of_a_pre_multi_account_row_deletes_the_legacy_entry() {
        let env = env();
        // A row as migration 9 leaves it: the secret lives under the type name.
        env.secrets.set("openai", KEY_A).unwrap();
        let legacy = env
            .db
            .with_conn(|c| {
                crud::create_provider(
                    c,
                    &NewProvider {
                        provider_type: "openai",
                        display_name: "OpenAI",
                        account_label: None,
                        keystore_account: Some("openai"),
                        key_hint: None,
                        created_at: 1,
                    },
                )
            })
            .unwrap();
        let second = add(&env, "openai", "Second", KEY_B).await;

        // Removing the *new* account must not touch the legacy entry.
        assert!(remove_provider(&env.db, &env.secrets, &env.sync, second.id).await.unwrap());
        assert_eq!(env.secrets.get("openai").unwrap().as_str(), KEY_A);

        assert!(remove_provider(&env.db, &env.secrets, &env.sync, legacy).await.unwrap());
        assert!(!env.secrets.contains("openai"));
    }

    #[tokio::test]
    async fn remove_keeps_an_entry_another_row_still_names() {
        let env = env();
        env.secrets.set("shared", KEY_A).unwrap();
        let mut ids = Vec::new();
        for kind in ["openai", "anthropic"] {
            let id = env
                .db
                .with_conn(|c| {
                    crud::create_provider(
                        c,
                        &NewProvider {
                            provider_type: kind,
                            display_name: kind,
                            account_label: None,
                            keystore_account: Some("shared"),
                            key_hint: None,
                            created_at: 1,
                        },
                    )
                })
                .unwrap();
            ids.push(id);
        }
        assert!(remove_provider(&env.db, &env.secrets, &env.sync, ids[0]).await.unwrap());
        assert!(env.secrets.contains("shared"), "still named by the other row");
        assert!(remove_provider(&env.db, &env.secrets, &env.sync, ids[1]).await.unwrap());
        assert!(!env.secrets.contains("shared"));
    }

    // -- pending keystore deletions --

    #[test]
    fn startup_cleanup_removes_the_xai_key_once_and_is_idempotent() {
        let db = Database::open_in_memory().unwrap();
        let secrets = SecretStore::in_memory();
        secrets.set("xai", "xai-secret-value").unwrap();
        secrets.set("openai", KEY_A).unwrap();

        assert_eq!(process_pending_keystore_deletions(&db, &secrets), 1);
        assert!(!secrets.contains("xai"));
        assert!(secrets.contains("openai"), "other entries are untouched");
        assert!(db.with_conn(crud::list_pending_keystore_deletions).unwrap().is_empty());

        // Second start: nothing queued, nothing to do, no error.
        assert_eq!(process_pending_keystore_deletions(&db, &secrets), 0);
    }

    #[test]
    fn startup_cleanup_is_fine_when_the_xai_key_never_existed() {
        let db = Database::open_in_memory().unwrap();
        let secrets = SecretStore::in_memory();
        assert_eq!(process_pending_keystore_deletions(&db, &secrets), 1);
        assert!(db.with_conn(crud::list_pending_keystore_deletions).unwrap().is_empty());
    }

    #[test]
    fn startup_cleanup_never_deletes_an_entry_a_row_names() {
        let db = Database::open_in_memory().unwrap();
        let secrets = SecretStore::in_memory();
        secrets.set("openai", KEY_A).unwrap();
        db.with_conn(|c| {
            crud::create_provider(
                c,
                &NewProvider {
                    provider_type: "openai",
                    display_name: "OpenAI",
                    account_label: None,
                    keystore_account: Some("openai"),
                    key_hint: None,
                    created_at: 1,
                },
            )?;
            crud::queue_pending_keystore_deletion(c, "openai")
        })
        .unwrap();

        process_pending_keystore_deletions(&db, &secrets);
        assert_eq!(secrets.get("openai").unwrap().as_str(), KEY_A);
        assert!(db.with_conn(crud::list_pending_keystore_deletions).unwrap().is_empty());
    }

    // -- update --

    #[tokio::test]
    async fn update_validates_and_normalises_text_fields() {
        let env = env();
        let a = add(&env, "openai", "OpenAI", KEY_A).await;

        let row = update_provider(
            &env.db,
            &env.sync,
            a.id,
            ProviderUpdate {
                display_name: Some("  Team account ".into()),
                account_label: Some(Some("  Work ".into())),
                include_in_totals: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(row.display_name, "Team account");
        assert_eq!(row.account_label.as_deref(), Some("Work"));
        assert!(!row.include_in_totals);

        // A blank label clears it.
        let row = update_provider(
            &env.db,
            &env.sync,
            a.id,
            ProviderUpdate { account_label: Some(Some("   ".into())), ..Default::default() },
        )
        .await
        .unwrap();
        assert_eq!(row.account_label, None);
        assert_eq!(row.display_name, "Team account");

        let blank = update_provider(
            &env.db,
            &env.sync,
            a.id,
            ProviderUpdate { display_name: Some("  ".into()), ..Default::default() },
        )
        .await;
        assert!(blank.unwrap_err().to_string().contains("cannot be empty"));
        assert_eq!(get(&env, a.id).display_name, "Team account");

        let missing = update_provider(&env.db, &env.sync, 999, ProviderUpdate::default()).await;
        assert!(missing.unwrap_err().to_string().contains("no longer exists"));
    }

    #[tokio::test]
    async fn pausing_stops_syncs_and_resuming_starts_one() {
        let env = env();
        let a = add(&env, "openai", "A", KEY_A).await;
        let b = add(&env, "anthropic", "B", KEY_B).await;
        settle(&env).await;
        assert_eq!(env.syncs.load(Ordering::SeqCst), 2);

        let row = update_provider(
            &env.db,
            &env.sync,
            a.id,
            ProviderUpdate { sync_paused: Some(true), ..Default::default() },
        )
        .await
        .unwrap();
        assert!(row.sync_paused);
        assert_eq!(env.sync.get_status().await.providers[&a.id].state, "idle");

        // "Sync all" now reaches only the other provider.
        env.sync.trigger_all().await.unwrap();
        settle(&env).await;
        assert_eq!(env.syncs.load(Ordering::SeqCst), 3, "only B synced");
        assert!(matches!(
            env.sync.trigger_provider(a.id).await,
            Err(SyncTriggerError::ProviderPaused(id)) if id == a.id
        ));
        let _ = b;

        // Resuming syncs it straight away.
        let row = update_provider(
            &env.db,
            &env.sync,
            a.id,
            ProviderUpdate { sync_paused: Some(false), ..Default::default() },
        )
        .await
        .unwrap();
        assert!(!row.sync_paused);
        settle(&env).await;
        assert_eq!(env.syncs.load(Ordering::SeqCst), 4);
    }

    // -- reorder --

    #[tokio::test]
    async fn reorder_returns_rows_in_the_new_order() {
        let env = env();
        let a = add(&env, "openai", "A", KEY_A).await;
        let b = add(&env, "anthropic", "B", KEY_B).await;
        let c = add(&env, "openai", "C", KEY_C).await;

        let rows = reorder_providers(&env.db, &[c.id, a.id, b.id]).unwrap();
        assert_eq!(rows.iter().map(|p| p.id).collect::<Vec<_>>(), vec![c.id, a.id, b.id]);
        assert_eq!(rows.iter().map(|p| p.sort_order).collect::<Vec<_>>(), vec![0, 1, 2]);

        assert!(reorder_providers(&env.db, &[c.id, a.id]).is_err());
        let ids: Vec<i64> =
            env.db.with_conn(crud::list_providers).unwrap().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![c.id, a.id, b.id], "a rejected reorder changes nothing");
    }

    // -- replace key --

    fn fail(env: &Env, id: i64, at: i64) {
        env.db
            .with_conn(|c| {
                crud::record_sync_failure(
                    c,
                    id,
                    at,
                    &SyncFailure { kind: "auth".into(), message: "m".into(), detail: "d".into() },
                )
            })
            .unwrap();
    }

    #[tokio::test]
    async fn replace_key_stores_under_the_same_name_keeps_history_and_resyncs() {
        let env = env();
        let a = add(&env, "openai", "A", KEY_A).await;
        let other = add(&env, "openai", "Other", KEY_C).await;
        settle(&env).await;
        let account = a.keystore_account.clone().unwrap();

        // Some history (recent enough to be inside the retention window),
        // then a failure streak.
        let yesterday = unix_now() - 86_400;
        env.db
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO usage_records (provider_id, provider, model, bucket_start, bucket_end,
                        bucket_granularity, cost_usd, cost_source, fetched_at)
                     VALUES (?1, 'openai', 'gpt-4o', ?2, ?2 + 86400, 'day', 1.5, 'reported', 1)",
                    [a.id, yesterday],
                )?;
                Ok(())
            })
            .unwrap();
        fail(&env, a.id, 10);
        fail(&env, a.id, 20);
        assert_eq!(get(&env, a.id).consecutive_failures, 2);
        let syncs_before = env.syncs.load(Ordering::SeqCst);

        let validator = mock(KeyValidation::Valid);
        let result = replace_provider_key_with(
            &env.db,
            &env.secrets,
            &env.sync,
            a.id,
            Zeroizing::new(KEY_B.into()),
            validator.as_ref(),
        )
        .await
        .unwrap();
        assert!(matches!(result, KeyValidation::Valid));

        // Same keystore name, new secret; the other account's key untouched.
        assert_eq!(env.secrets.get(&account).unwrap().as_str(), KEY_B);
        assert_eq!(
            env.secrets.get(other.keystore_account.as_deref().unwrap()).unwrap().as_str(),
            KEY_C
        );

        settle(&env).await;
        let row = get(&env, a.id);
        assert_eq!(row.keystore_account.as_deref(), Some(account.as_str()));
        assert_eq!(row.key_hint.as_deref(), Some("2222"));
        assert_eq!(row.consecutive_failures, 0);
        assert_eq!(row.failing_since, None);
        assert_eq!(row.last_error_kind, None);
        assert_eq!(env.syncs.load(Ordering::SeqCst), syncs_before + 1, "a sync was triggered");

        let history: i64 = env
            .db
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM usage_records WHERE provider_id = ?1",
                    [a.id],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(history, 1, "history is kept");
    }

    #[tokio::test]
    async fn replace_key_changes_nothing_when_the_new_key_is_not_valid() {
        let env = env();
        let a = add(&env, "openai", "A", KEY_A).await;
        settle(&env).await;
        fail(&env, a.id, 10);
        let account = a.keystore_account.clone().unwrap();
        let syncs_before = env.syncs.load(Ordering::SeqCst);

        for rejected in [
            KeyValidation::Invalid { reason: InvalidReason::NotAccepted },
            KeyValidation::InsufficientPermission { hint: "needs admin".into() },
        ] {
            let validator = mock(rejected);
            let result = replace_provider_key_with(
                &env.db,
                &env.secrets,
                &env.sync,
                a.id,
                Zeroizing::new(KEY_B.into()),
                validator.as_ref(),
            )
            .await
            .unwrap();
            assert!(!matches!(result, KeyValidation::Valid));
        }

        assert_eq!(env.secrets.get(&account).unwrap().as_str(), KEY_A, "old key stays");
        let row = get(&env, a.id);
        assert_eq!(row.key_hint.as_deref(), Some("1111"));
        assert_eq!(row.consecutive_failures, 1, "the streak is not cleared");
        settle(&env).await;
        assert_eq!(env.syncs.load(Ordering::SeqCst), syncs_before, "no sync triggered");
    }

    #[tokio::test]
    async fn replace_key_rejects_blank_keys_keyless_providers_and_unknown_ids() {
        let env = env();
        let a = add(&env, "openai", "A", KEY_A).await;
        let cc = add(&env, "claude_code", "Claude Code", "").await;
        let validator = mock(KeyValidation::Valid);

        let blank = replace_provider_key_with(
            &env.db, &env.secrets, &env.sync, a.id, Zeroizing::new("  ".into()), validator.as_ref(),
        )
        .await;
        assert!(blank.unwrap_err().to_string().contains("required"));

        let keyless = replace_provider_key_with(
            &env.db, &env.secrets, &env.sync, cc.id, Zeroizing::new(KEY_B.into()), validator.as_ref(),
        )
        .await;
        assert!(keyless.unwrap_err().to_string().contains("does not use an API key"));

        let unknown = replace_provider_key_with(
            &env.db, &env.secrets, &env.sync, 999, Zeroizing::new(KEY_B.into()), validator.as_ref(),
        )
        .await;
        assert!(unknown.unwrap_err().to_string().contains("no longer exists"));

        assert_eq!(
            env.secrets.get(a.keystore_account.as_deref().unwrap()).unwrap().as_str(),
            KEY_A
        );
    }

    // -- test key --

    /// A provider whose credential check reads the key through the row's
    /// accessor, like the real adapters do.
    struct KeyReadingProvider {
        creds: crate::providers::CredsAccessor,
        outcome: fn() -> Result<KeyValidation, ProviderError>,
    }

    impl Provider for KeyReadingProvider {
        fn validate_credential(
            &self,
        ) -> crate::providers::BoxFuture<'_, Result<KeyValidation, ProviderError>> {
            Box::pin(async move {
                (self.creds)().map_err(|_| ProviderError::AuthInvalid)?;
                (self.outcome)()
            })
        }
        fn fetch_usage(
            &self,
            _range: crate::providers::TimeRange,
        ) -> crate::providers::BoxFuture<'_, Result<Vec<crate::providers::UsageRecord>, ProviderError>>
        {
            Box::pin(async { Ok(vec![]) })
        }
        fn fetch_balance(
            &self,
        ) -> crate::providers::BoxFuture<'_, Result<Option<crate::providers::Balance>, ProviderError>>
        {
            Box::pin(async { Ok(None) })
        }
    }

    #[tokio::test]
    async fn test_key_reports_the_result_and_backfills_a_missing_hint() {
        let env = env();
        // A pre-existing row: legacy keystore name, no hint recorded.
        env.secrets.set("anthropic", KEY_A).unwrap();
        let id = env
            .db
            .with_conn(|c| {
                crud::create_provider(
                    c,
                    &NewProvider {
                        provider_type: "anthropic",
                        display_name: "Anthropic",
                        account_label: None,
                        keystore_account: Some("anthropic"),
                        key_hint: None,
                        created_at: 1,
                    },
                )
            })
            .unwrap();
        let row = get(&env, id);

        let (creds, probe) = crate::providers::creds_accessor_for_row(&row, &env.secrets);
        let provider = KeyReadingProvider { creds, outcome: || Ok(KeyValidation::Valid) };
        let result = test_provider_key_with(&env.db, id, &provider, &probe).await.unwrap();
        assert!(matches!(result, KeyValidation::Valid));
        assert_eq!(get(&env, id).key_hint.as_deref(), Some("1111"));
        assert_eq!(env.secrets.get("anthropic").unwrap().as_str(), KEY_A, "the key is not changed");
    }

    #[tokio::test]
    async fn test_key_folds_rejections_into_a_result_and_outages_into_an_error() {
        let env = env();
        let a = add(&env, "openai", "A", KEY_A).await;
        let row = get(&env, a.id);
        let check = |outcome: fn() -> Result<KeyValidation, ProviderError>| {
            let (creds, probe) = crate::providers::creds_accessor_for_row(&row, &env.secrets);
            (KeyReadingProvider { creds, outcome }, probe)
        };

        let (p, probe) = check(|| Err(ProviderError::AuthInvalid));
        let result = test_provider_key_with(&env.db, a.id, &p, &probe).await.unwrap();
        assert!(matches!(result, KeyValidation::Invalid { reason: InvalidReason::NotAccepted }));

        let (p, probe) = check(|| Err(ProviderError::Forbidden { detail: "forbidden".into() }));
        let result = test_provider_key_with(&env.db, a.id, &p, &probe).await.unwrap();
        assert!(matches!(result, KeyValidation::InsufficientPermission { .. }));

        let (p, probe) = check(|| Err(ProviderError::Network("dns failure xyz".into())));
        let err = test_provider_key_with(&env.db, a.id, &p, &probe).await.unwrap_err().to_string();
        assert!(err.contains("Could not reach the provider"), "{err}");
        assert!(!err.contains("xyz"), "raw detail stays out of the user message: {err}");

        // A key that has gone missing from the keystore reads as "not accepted".
        env.secrets.delete(row.keystore_account.as_deref().unwrap()).unwrap();
        let (p, probe) = check(|| Ok(KeyValidation::Valid));
        let result = test_provider_key_with(&env.db, a.id, &p, &probe).await.unwrap();
        assert!(matches!(result, KeyValidation::Invalid { reason: InvalidReason::NotAccepted }));
    }
}
