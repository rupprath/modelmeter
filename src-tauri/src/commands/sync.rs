#![forbid(unsafe_code)]

//! Tauri commands for the sync engine (trigger, status).

use tauri::State;

use modelmeter_core::sync::{SyncStatus, SyncTriggerError};

use crate::{
    error::{CommandError, CommandResult},
    state::AppState,
};

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

/// Re-export as-is; `SyncStatus` and `ProviderSyncStateDto` already derive
/// `Serialize` and are safe to send across the Tauri boundary.
pub type SyncStatusDto = SyncStatus;

impl From<SyncTriggerError> for CommandError {
    fn from(e: SyncTriggerError) -> Self {
        CommandError::new(e)
    }
}

// ---------------------------------------------------------------------------
// Sync commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn trigger_sync_all(state: State<'_, AppState>) -> CommandResult<()> {
    state.sync.trigger_all().await.map_err(Into::into)
}

/// Starts a sync of one provider now. Fails if sync is paused globally, if
/// this provider is paused, or if the id is unknown. If the provider is
/// already syncing, the request is folded into that run. The outcome arrives
/// as a `provider-sync-complete` event.
///
/// For a Claude subscription this means "refresh": if it was checked less
/// than five minutes ago the event repeats that outcome.
#[tauri::command]
pub async fn trigger_sync_provider(state: State<'_, AppState>, id: i64) -> CommandResult<()> {
    state.sync.trigger_provider(id).await.map_err(Into::into)
}

/// Current sync state: global pause, last and next scheduled round, the
/// dashboard indicator, and each provider's worker state.
#[tauri::command]
pub async fn get_sync_status(state: State<'_, AppState>) -> CommandResult<SyncStatusDto> {
    Ok(state.sync.get_status().await)
}
