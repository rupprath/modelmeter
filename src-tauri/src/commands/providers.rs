#![forbid(unsafe_code)]

//! Tauri commands for provider management: listing, adding, editing,
//! reordering and removing provider accounts, and checking or replacing
//! their keys.
//!
//! Every command is a thin wrapper over `modelmeter_core::manage` (or `crud`
//! for plain reads); the behaviour, including what touches the OS keystore,
//! is documented and tested there.

use serde::{Deserialize, Deserializer, Serialize};
use tauri::{AppHandle, State};
use zeroize::Zeroizing;

use modelmeter_core::{
    crud,
    manage::{self, AddProvider},
    providers::{build_provider_with_key, KeyValidation, ProviderRow, REGISTRY},
    subscriptions::store::PROVIDER_TYPE as CLAUDE_SUBSCRIPTION,
};

use crate::{
    alerts,
    error::{CommandError, CommandResult},
    state::AppState,
};

// ---------------------------------------------------------------------------
// Data-transfer objects
// ---------------------------------------------------------------------------

/// One configured provider account. All timestamps are unix seconds, UTC.
#[derive(Debug, Serialize)]
pub struct ProviderDto {
    pub id: i64,
    /// Provider type slug (`"openai"`, `"anthropic"`, `"claude_code"`,
    /// `"elevenlabs"`). Several accounts may share a type.
    pub provider_type: String,
    pub display_name: String,
    /// Optional label telling accounts of one type apart (e.g. `"Work"`).
    pub account_label: Option<String>,
    /// Position in the user's ordering, 0-based. `list_providers` returns
    /// rows already sorted by it.
    pub sort_order: i64,
    /// Whether this account counts toward cross-provider totals.
    pub include_in_totals: bool,
    /// Whether syncing is paused for this account only.
    pub sync_paused: bool,
    /// Last four characters of the stored key. `None` for providers without
    /// a key, and for accounts added before hints existed until their key is
    /// next used (the next sync or key test fills it in).
    pub key_hint: Option<String>,
    pub last_sync_attempted_at: Option<i64>,
    pub last_sync_succeeded_at: Option<i64>,
    /// `"ok"` | `"failed"` | `"never"`.
    pub last_sync_status: String,
    /// Category of the latest failed sync; `None` unless
    /// `last_sync_status == "failed"`. One of `"auth"`, `"permission"`,
    /// `"billing"`, `"rate_limited"`, `"network"`, `"timeout"`, `"server"`,
    /// `"tls"`, `"keystore"`, `"request"`, `"response"`, `"internal"`, and for
    /// Claude subscriptions `"program"` (Claude Code is missing, too old or
    /// does not run).
    pub last_error_kind: Option<String>,
    /// Plain-language sentence explaining the latest failed sync.
    pub last_error_message: Option<String>,
    /// Raw technical detail of the latest failed sync, for "copy details".
    pub last_error_detail: Option<String>,
    /// When the current run of consecutive failed syncs began. `None` when
    /// the latest sync succeeded or no sync has failed.
    pub failing_since: Option<i64>,
    /// How many syncs in a row have failed; 0 after a success.
    pub consecutive_failures: i64,
    pub created_at: i64,
}

impl From<ProviderRow> for ProviderDto {
    fn from(r: ProviderRow) -> Self {
        // `keystore_account` and `cost_backfill_*` are internal and stay
        // on the Rust side.
        Self {
            id: r.id,
            provider_type: r.provider_type,
            display_name: r.display_name,
            account_label: r.account_label,
            sort_order: r.sort_order,
            include_in_totals: r.include_in_totals,
            sync_paused: r.sync_paused,
            key_hint: r.key_hint,
            last_sync_attempted_at: r.last_sync_attempted_at,
            last_sync_succeeded_at: r.last_sync_succeeded_at,
            last_sync_status: r.last_sync_status,
            last_error_kind: r.last_error_kind,
            last_error_message: r.last_error_message,
            last_error_detail: r.last_error_detail,
            failing_since: r.failing_since,
            consecutive_failures: r.consecutive_failures,
            created_at: r.created_at,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum KeyValidationDto {
    Valid,
    Invalid { reason: String },
    InsufficientPermission { hint: String },
}

impl From<KeyValidation> for KeyValidationDto {
    fn from(kv: KeyValidation) -> Self {
        match kv {
            KeyValidation::Valid => KeyValidationDto::Valid,
            KeyValidation::Invalid { reason } => {
                KeyValidationDto::Invalid { reason: reason.to_string() }
            }
            KeyValidation::InsufficientPermission { hint } => {
                KeyValidationDto::InsufficientPermission { hint }
            }
        }
    }
}

/// Fields of a provider the user can edit. A field that is absent from the
/// JSON object is left unchanged.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderPatch {
    /// New display name (trimmed; must not be blank).
    #[serde(default)]
    pub display_name: Option<String>,
    /// New account label. `null` or a blank string clears the label.
    #[serde(default, deserialize_with = "present")]
    pub account_label: Option<Option<String>>,
    #[serde(default)]
    pub include_in_totals: Option<bool>,
    #[serde(default)]
    pub sync_paused: Option<bool>,
}

/// Deserializes a field that is present — even as `null` — to `Some(..)`, so
/// "set to null" can be told apart from "not mentioned" (`#[serde(default)]`).
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl From<ProviderPatch> for crud::ProviderUpdate {
    fn from(p: ProviderPatch) -> Self {
        crud::ProviderUpdate {
            display_name: p.display_name,
            account_label: p.account_label,
            include_in_totals: p.include_in_totals,
            sync_paused: p.sync_paused,
        }
    }
}

// ---------------------------------------------------------------------------
// Provider commands
// ---------------------------------------------------------------------------

/// All provider accounts, in the user's sort order.
#[tauri::command]
pub async fn list_providers(state: State<'_, AppState>) -> CommandResult<Vec<ProviderDto>> {
    let db = state.db.clone();
    let rows = tokio::task::spawn_blocking(move || db.with_conn(crud::list_providers))
        .await
        .map_err(|e| CommandError::new(format!("list_providers task panicked: {e}")))??;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Adds a provider account and starts its first sync. Returns the new id.
///
/// The key is stored in the OS keystore under a name unique to the new
/// account; it is not validated here (call `validate_provider_key` first).
/// `claude_code` adds the default Claude Code sign-in, which can be added
/// only once; for others see `add_claude_subscription`.
#[tauri::command]
pub async fn add_provider(
    state: State<'_, AppState>,
    provider_type: String,
    display_name: String,
    key: String,
    account_label: Option<String>,
) -> CommandResult<i64> {
    // Wrap immediately so the plaintext is zeroed from memory when dropped.
    let key = Zeroizing::new(key);
    let row = manage::add_provider(
        &state.db,
        &state.secrets,
        &state.sync,
        AddProvider { provider_type, display_name, account_label, key },
    )
    .await?;
    if row.provider_type == CLAUDE_SUBSCRIPTION {
        state.subscriptions.notify_changed(Some(row.id));
    }
    Ok(row.id)
}

/// Removes a provider account: its row, usage history and balances, and the
/// keystore entry that belongs to it (no other account's), and its budget and
/// alerts. Returns `false` if the id does not exist.
#[tauri::command]
pub async fn remove_provider(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> CommandResult<bool> {
    tracing::info!(provider_id = id, "remove_provider: invoked");
    let deleted = manage::remove_provider(&state.db, &state.secrets, &state.sync, id).await?;
    tracing::info!(provider_id = id, deleted, "remove_provider: completed");
    alerts::refresh(&app).await;
    Ok(deleted)
}

/// Edits a provider's display name, account label, include-in-totals flag
/// and/or paused flag. Returns the updated provider.
#[tauri::command]
pub async fn update_provider(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
    patch: ProviderPatch,
) -> CommandResult<ProviderDto> {
    let row = manage::update_provider(&state.db, &state.sync, id, patch.into()).await?;
    if row.provider_type == CLAUDE_SUBSCRIPTION {
        state.subscriptions.notify_changed(Some(id));
    }
    // The name is in alert texts; the flags decide what counts.
    alerts::refresh(&app).await;
    Ok(row.into())
}

/// Sets the order of all providers. `ordered_ids` must list every provider
/// id exactly once. Returns all providers in the new order.
#[tauri::command]
pub async fn reorder_providers(
    state: State<'_, AppState>,
    ordered_ids: Vec<i64>,
) -> CommandResult<Vec<ProviderDto>> {
    let db = state.db.clone();
    let rows = tokio::task::spawn_blocking(move || manage::reorder_providers(&db, &ordered_ids))
        .await
        .map_err(|e| CommandError::new(format!("reorder_providers task panicked: {e}")))??;
    state.subscriptions.notify_changed(None);
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Validates `key` and, only if it is fully valid, makes it this provider's
/// key: history is kept, the failure streak is cleared and a sync starts.
/// Any other result is returned and the old key stays in use.
#[tauri::command]
pub async fn replace_provider_key(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
    key: String,
) -> CommandResult<KeyValidationDto> {
    let key = Zeroizing::new(key);
    let result =
        manage::replace_provider_key(&state.db, &state.secrets, &state.sync, id, key).await?;
    // A new key clears the failure streak.
    alerts::refresh(&app).await;
    Ok(result.into())
}

/// Checks the key currently stored for a provider against the provider's
/// API. Changes nothing. For a Claude subscription: whether its folder is
/// signed in.
#[tauri::command]
pub async fn test_provider_key(
    state: State<'_, AppState>,
    id: i64,
) -> CommandResult<KeyValidationDto> {
    let row = state.db.with_conn(|c| crud::get_provider(c, id))?;
    if row.is_some_and(|r| r.provider_type == CLAUDE_SUBSCRIPTION) {
        return Ok(state.subscriptions.validate(Some(id)).await?.into());
    }
    let result = manage::test_provider_key(&state.db, &state.secrets, id).await?;
    Ok(result.into())
}

// ---------------------------------------------------------------------------
// Provider catalog (static metadata from the in-process REGISTRY)
// ---------------------------------------------------------------------------

/// Static metadata for one provider type, sent to the frontend.
#[derive(Debug, Serialize)]
pub struct ProviderKindDto {
    pub slug: String,
    pub display_name: String,
    pub short: String,
    pub color: String,
    pub key_docs_url: Option<String>,
    pub key_label: String,
    /// Which key is needed and where to get it, if that needs explaining.
    pub key_help: Option<String>,
    pub key_is_secret: bool,
    /// Whether the user must supply a credential to add this provider.
    pub key_required: bool,
    /// Whether more than one account of this type can be added.
    pub allows_multiple: bool,
}

/// Returns the list of supported provider types with their display metadata.
#[tauri::command]
pub async fn list_provider_kinds() -> Vec<ProviderKindDto> {
    REGISTRY
        .iter()
        .map(|d| ProviderKindDto {
            slug: d.slug.to_string(),
            display_name: d.display_name.to_string(),
            short: d.short.to_string(),
            color: d.color.to_string(),
            key_docs_url: d.key_docs_url.map(|s| s.to_string()),
            key_label: d.key_label.to_string(),
            key_help: d.key_help.map(|s| s.to_string()),
            key_is_secret: d.key_is_secret,
            key_required: d.key_required,
            allows_multiple: d.allows_multiple,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Key validation (non-writing, separate from the main sync path)
// ---------------------------------------------------------------------------

/// Validates a raw API key against the provider without persisting anything.
/// For `claude_code`, which has no key: whether the default Claude Code
/// sign-in can be used.
#[tauri::command]
pub async fn validate_provider_key(
    state: State<'_, AppState>,
    provider_type: String,
    key: String,
) -> CommandResult<KeyValidationDto> {
    // Wrap immediately so the plaintext is zeroed from memory when dropped.
    let key = Zeroizing::new(key);

    if provider_type == CLAUDE_SUBSCRIPTION {
        return Ok(state.subscriptions.validate(None).await?.into());
    }
    let provider = build_provider_with_key(&provider_type, key)
        .map_err(|_| CommandError::new(format!("unknown provider type: {provider_type}")))?;

    let result = provider.validate_credential().await?;
    Ok(result.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(json: &str) -> ProviderPatch {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn patch_tells_absent_from_null() {
        let p = patch("{}");
        assert!(p.display_name.is_none() && p.account_label.is_none());
        assert!(p.include_in_totals.is_none() && p.sync_paused.is_none());

        assert_eq!(patch(r#"{"account_label": null}"#).account_label, Some(None));
        assert_eq!(
            patch(r#"{"account_label": "Work"}"#).account_label,
            Some(Some("Work".to_string()))
        );

        let p = patch(r#"{"display_name": "X", "include_in_totals": false, "sync_paused": true}"#);
        assert_eq!(p.display_name.as_deref(), Some("X"));
        assert_eq!((p.include_in_totals, p.sync_paused), (Some(false), Some(true)));
        assert!(p.account_label.is_none());
    }

    #[test]
    fn patch_rejects_unknown_fields() {
        assert!(serde_json::from_str::<ProviderPatch>(r#"{"sort_order": 3}"#).is_err());
    }

    #[tokio::test]
    async fn provider_kinds_say_which_key_is_needed() {
        let kinds = list_provider_kinds().await;
        let kind = |slug: &str| kinds.iter().find(|k| k.slug == slug).unwrap();
        for (slug, start) in [
            ("anthropic", "Needs an Admin API key, which starts with sk-ant-admin."),
            ("openai", "Needs an Admin API key."),
        ] {
            let k = kind(slug);
            assert_eq!(k.key_label, "Admin API key");
            assert!(k.key_help.as_deref().unwrap().starts_with(start), "{:?}", k.key_help);
        }
        assert_eq!(kind("elevenlabs").key_help, None);
        assert_eq!(kind("claude_code").key_help, None);
    }

    #[test]
    fn provider_dto_does_not_expose_the_keystore_account() {
        let dto = ProviderDto::from(ProviderRow {
            id: 1,
            provider_type: "openai".into(),
            display_name: "OpenAI".into(),
            last_sync_attempted_at: None,
            last_sync_succeeded_at: None,
            last_sync_status: "never".into(),
            created_at: 0,
            account_label: None,
            sort_order: 0,
            include_in_totals: true,
            sync_paused: false,
            keystore_account: Some("openai-0123456789abcdef".into()),
            key_hint: Some("abcd".into()),
            last_error_kind: None,
            last_error_message: None,
            last_error_detail: None,
            failing_since: None,
            consecutive_failures: 0,
            cost_backfill_from: Some(1),
            cost_backfill_tried_at: Some(2),
        });
        let json = serde_json::to_string(&dto).unwrap();
        assert!(!json.contains("keystore"), "{json}");
        assert!(!json.contains("0123456789abcdef"), "{json}");
        assert!(!json.contains("cost_backfill"), "{json}");
        assert!(json.contains(r#""key_hint":"abcd""#), "{json}");
    }
}
