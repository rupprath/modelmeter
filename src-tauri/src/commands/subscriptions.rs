#![forbid(unsafe_code)]

//! Tauri commands for Claude subscriptions: listing, adding and refreshing
//! them, signing in, and the state of the Claude Code program.
//!
//! Thin wrappers over `modelmeter_core::subscriptions`, where the types and
//! the behaviour are documented. Renaming, pausing, reordering and removing a
//! subscription go through the provider commands.

use serde::Serialize;
use tauri::State;

use modelmeter_core::{
    manage,
    providers::unix_now,
    subscriptions::{FolderProposal, FolderSignIn, OpenedSignIn, Program, Subscription},
};

use crate::{
    error::{CommandError, CommandResult},
    state::AppState,
};

/// Emitted when a subscription or the state of Claude Code may have changed.
/// Payload: `subscriptions::SubscriptionsChanged`.
pub const SUBSCRIPTIONS_CHANGED: &str = "claude-subscriptions-changed";

#[derive(Debug, Serialize)]
pub struct RefreshedSubscription {
    /// Whether a check ran. `false`: the last one was less than five minutes
    /// ago, so the stored reading is returned.
    pub checked: bool,
    /// Seconds since `subscription.reading` was taken; `None` without one.
    pub reading_age_seconds: Option<i64>,
    pub subscription: Subscription,
}

async fn list(state: &AppState) -> CommandResult<Vec<Subscription>> {
    let all_paused = state.sync.get_status().await.paused;
    Ok(state.subscriptions.list(all_paused)?)
}

async fn find(state: &AppState, id: i64) -> CommandResult<Subscription> {
    list(state)
        .await?
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| CommandError::new("This subscription no longer exists."))
}

/// All Claude subscriptions in the user's order, with sign-in, latest reading
/// and latest check. Reads the database only.
#[tauri::command]
pub async fn list_claude_subscriptions(
    state: State<'_, AppState>,
) -> CommandResult<Vec<Subscription>> {
    list(&state).await
}

/// Adds a subscription and starts its first check. Without a folder it uses
/// the default Claude Code sign-in; a folder is created if missing.
#[tauri::command]
pub async fn add_claude_subscription(
    state: State<'_, AppState>,
    name: String,
    folder: Option<String>,
) -> CommandResult<Subscription> {
    let row = manage::add_subscription(
        &state.db,
        &state.sync,
        &state.subscriptions,
        &name,
        folder.as_deref(),
    )
    .await?;
    state.subscriptions.notify_changed(Some(row.id));
    find(&state, row.id).await
}

/// Takes a new reading, if the last one was asked for at least five minutes
/// ago, and waits for it. A check that fails is not an error of this command;
/// see `subscription.last_check`. Fails while syncing is paused.
#[tauri::command]
pub async fn refresh_claude_subscription(
    state: State<'_, AppState>,
    id: i64,
) -> CommandResult<RefreshedSubscription> {
    let checked = state.sync.refresh_subscription(id).await?;
    let subscription = find(&state, id).await?;
    let age = |taken_at: i64| (unix_now() - taken_at).max(0);
    Ok(RefreshedSubscription {
        checked,
        reading_age_seconds: subscription.reading.as_ref().map(|r| age(r.taken_at)),
        subscription,
    })
}

/// Whether Claude Code is installed, where, and whether it can be used.
#[tauri::command]
pub async fn get_claude_program(state: State<'_, AppState>) -> CommandResult<Program> {
    Ok(state.subscriptions.program().await?)
}

/// Sets the location of Claude Code; `None` or blank goes back to finding it.
/// Fails if there is no Claude Code at that path.
#[tauri::command]
pub async fn set_claude_program_path(
    state: State<'_, AppState>,
    path: Option<String>,
) -> CommandResult<Program> {
    let program = state.subscriptions.set_program_path(path).await?;
    check_all(&state).await;
    Ok(program)
}

/// Resumes usage checks that were stopped because Claude Code did not answer
/// as expected.
#[tauri::command]
pub async fn resume_claude_checks(state: State<'_, AppState>) -> CommandResult<Program> {
    let program = state.subscriptions.check_again().await?;
    check_all(&state).await;
    Ok(program)
}

/// Starts a check of every subscription that may be checked now.
async fn check_all(state: &AppState) {
    let ids = match state.subscriptions.list(false) {
        Ok(all) => all.into_iter().map(|s| s.id).collect(),
        Err(e) => {
            tracing::warn!("could not list the claude subscriptions: {e:#}");
            return;
        }
    };
    // Refused while syncing is paused; the schedule takes over afterwards.
    let _ = state.sync.trigger_for_providers(ids).await;
}

/// Suggests a folder for a new subscription with this name. Creates nothing.
#[tauri::command]
pub async fn propose_claude_folder(
    state: State<'_, AppState>,
    name: String,
) -> CommandResult<FolderProposal> {
    Ok(state.subscriptions.propose_folder(&name)?)
}

/// Who is signed in to a folder, or with `None` to the default Claude Code
/// sign-in. The folder need not be a subscription, nor exist.
#[tauri::command]
pub async fn get_claude_sign_in(
    state: State<'_, AppState>,
    folder: Option<String>,
) -> CommandResult<FolderSignIn> {
    Ok(state.subscriptions.sign_in_status(folder).await?)
}

/// Opens Claude Code's own sign-in for a folder (`None`: the default one).
/// The folder is created if missing.
#[tauri::command]
pub async fn open_claude_sign_in(
    state: State<'_, AppState>,
    folder: Option<String>,
) -> CommandResult<OpenedSignIn> {
    Ok(state.subscriptions.open_sign_in(folder).await?)
}
