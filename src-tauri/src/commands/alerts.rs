#![forbid(unsafe_code)]

//! Tauri commands for budgets and alerts.
//!
//! Thin wrappers over `modelmeter_core::{budgets, alerts}`, whose serialized
//! types are the IPC contract. Every command that changes something evaluates
//! the alert rules before it returns, so its result already reflects the
//! change; an `alerts-changed` event is emitted if any alert changed.

use tauri::{AppHandle, State};

use modelmeter_core::{
    alerts::{self, AlertList, AlertSettings},
    budgets::{self, BudgetOverview},
    db::Database,
    providers::unix_now,
};

use crate::{
    alerts::refresh,
    error::{CommandError, CommandResult},
    state::AppState,
};

/// Runs a database operation on the blocking pool.
async fn with_db<T: Send + 'static>(
    state: &AppState,
    what: &'static str,
    f: impl FnOnce(&Database) -> anyhow::Result<T> + Send + 'static,
) -> CommandResult<T> {
    let db = state.db.clone();
    let result = tokio::task::spawn_blocking(move || f(&db))
        .await
        .map_err(|e| CommandError::new(format!("{what} task panicked: {e}")))??;
    Ok(result)
}

// ---------------------------------------------------------------------------
// Budgets
// ---------------------------------------------------------------------------

/// Spend, projection and budget for the current UTC month: overall and for
/// every account that reports cost in USD.
#[tauri::command]
pub async fn get_budget_overview(state: State<'_, AppState>) -> CommandResult<BudgetOverview> {
    with_db(&state, "get_budget_overview", |db| {
        db.with_conn(|c| budgets::get_budget_overview(c, unix_now()))
    })
    .await
}

/// Creates or changes the monthly budget of one provider account, or the
/// overall budget if `provider_id` is null. `alert_percent` null keeps the
/// current percentage (80 for a new budget). Returns the updated overview.
#[tauri::command]
pub async fn set_budget(
    app: AppHandle,
    state: State<'_, AppState>,
    provider_id: Option<i64>,
    limit_usd: f64,
    alert_percent: Option<u8>,
) -> CommandResult<BudgetOverview> {
    let overview = with_db(&state, "set_budget", move |db| {
        db.with_transaction(|tx| {
            let now = unix_now();
            budgets::set_budget(tx, provider_id, limit_usd, alert_percent, now)?;
            budgets::get_budget_overview(tx, now)
        })
    })
    .await?;
    refresh(&app).await;
    Ok(overview)
}

/// Deletes the budget of one provider account, or the overall budget if
/// `provider_id` is null; its alert resolves. No error if there was none.
/// Returns the updated overview.
#[tauri::command]
pub async fn delete_budget(
    app: AppHandle,
    state: State<'_, AppState>,
    provider_id: Option<i64>,
) -> CommandResult<BudgetOverview> {
    let overview = with_db(&state, "delete_budget", move |db| {
        db.with_transaction(|tx| {
            budgets::delete_budget(tx, provider_id)?;
            budgets::get_budget_overview(tx, unix_now())
        })
    })
    .await?;
    refresh(&app).await;
    Ok(overview)
}

// ---------------------------------------------------------------------------
// Alerts
// ---------------------------------------------------------------------------

/// Active, snoozed and recently closed alerts.
#[tauri::command]
pub async fn list_alerts(state: State<'_, AppState>) -> CommandResult<AlertList> {
    read_alerts(&state).await
}

/// Dismisses an alert for the rest of its occurrence. Returns the updated
/// alerts.
#[tauri::command]
pub async fn dismiss_alert(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> CommandResult<AlertList> {
    with_db(&state, "dismiss_alert", move |db| {
        db.with_conn(|c| alerts::dismiss_alert(c, id, unix_now()))
    })
    .await?;
    refreshed_alerts(&app, &state).await
}

/// Snoozes an alert for 24 hours. Returns the updated alerts.
#[tauri::command]
pub async fn snooze_alert(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> CommandResult<AlertList> {
    with_db(&state, "snooze_alert", move |db| {
        db.with_conn(|c| alerts::snooze_alert(c, id, unix_now()))
    })
    .await?;
    refreshed_alerts(&app, &state).await
}

async fn read_alerts(state: &AppState) -> CommandResult<AlertList> {
    with_db(state, "list_alerts", |db| db.with_conn(|c| alerts::list_alerts(c, unix_now()))).await
}

async fn refreshed_alerts(app: &AppHandle, state: &AppState) -> CommandResult<AlertList> {
    match refresh(app).await {
        Some(list) => Ok(list),
        None => read_alerts(state).await,
    }
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// Alert rules, thresholds, delivery and quiet hours; defaults until saved.
#[tauri::command]
pub async fn get_alert_settings(state: State<'_, AppState>) -> CommandResult<AlertSettings> {
    with_db(&state, "get_alert_settings", |db| db.with_conn(alerts::get_alert_settings)).await
}

/// Saves all alert settings; they apply at once. Fails without changing
/// anything if a value is out of range.
#[tauri::command]
pub async fn set_alert_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: AlertSettings,
) -> CommandResult<()> {
    with_db(&state, "set_alert_settings", move |db| {
        db.with_conn(|c| alerts::set_alert_settings(c, &settings))
    })
    .await?;
    refresh(&app).await;
    Ok(())
}
