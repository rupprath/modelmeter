// Not `forbid`: `startup_error` makes one call to show a Windows message box.
#![deny(unsafe_code)]

mod alerts;
mod commands;
mod error;
mod startup_error;
mod state;

use modelmeter_core::{
    config::load_config,
    db::Database,
    logging::init_tracing,
    secrets::SecretStore,
    subscriptions::Subscriptions,
    sync::SyncCoordinator,
};

use commands::{
    alerts::{
        delete_budget, dismiss_alert, get_alert_settings, get_budget_overview, list_alerts,
        set_alert_settings, set_budget, snooze_alert,
    },
    elevenlabs::get_elevenlabs_state,
    providers::{
        add_provider, list_provider_kinds, list_providers, remove_provider, reorder_providers,
        replace_provider_key, test_provider_key, update_provider, validate_provider_key,
    },
    queries::{get_latest_balance, get_provider_detail, get_usage_summary},
    settings::{get_config, set_config},
    subscriptions::{
        add_claude_subscription, get_claude_program, get_claude_sign_in, list_claude_subscriptions,
        open_claude_sign_in, propose_claude_folder, refresh_claude_subscription,
        resume_claude_checks, set_claude_program_path, SUBSCRIPTIONS_CHANGED,
    },
    sync::{get_sync_status, trigger_sync_all, trigger_sync_provider},
};

use tauri::{
    image::Image,
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager,
};

const TRAY_ICON_BYTES: &[u8] = include_bytes!("../icons/128x128.png");

use state::AppState;

/// The tray icon without a badge.
///
/// Uses the high-res PNG so Windows can downscale it to any tray DPI with
/// antialiasing, rather than picking the cramped 16x16 frame embedded in
/// icon.ico.
fn tray_icon(app: &tauri::AppHandle) -> tauri::Result<Image<'static>> {
    Image::from_bytes(TRAY_ICON_BYTES)
        .or_else(|e| app.default_window_icon().cloned().map(Image::to_owned).ok_or(e))
}

/// Brings the main window to the front, also if it is hidden or minimized.
fn show_main_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let cfg = load_config().unwrap_or_default();
    let _ = init_tracing(cfg.log.level.as_str());

    let db = Database::open().unwrap_or_else(|e| startup_error::exit_with(&e));
    let secrets = SecretStore::new();

    let subscriptions =
        Subscriptions::new(db.clone()).unwrap_or_else(|e| startup_error::exit_with(&e));
    let mut subscription_changes = subscriptions.changes();

    let (sync, mut events_rx) = SyncCoordinator::with_subscriptions(
        db.clone(),
        secrets.clone(),
        cfg.clone(),
        subscriptions.clone(),
    );

    let app = tauri::Builder::default()
        // First, so that a second copy of the app ends before anything else
        // starts: `build` below does not return in it, and the copy that is
        // already running shows its window.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main_window(app)))
        .plugin(tauri_plugin_notification::init())
        .manage(AppState { db, secrets, sync: sync.clone(), subscriptions })
        .manage(alerts::AlertDelivery::default())
        .setup(move |app| {
            let app_handle = app.handle().clone();

            // ── Tray icon + menu ────────────────────────────────────────────
            let open_item =
                MenuItem::with_id(app, "open", "Open ModelMeter", true, None::<&str>)?;
            let sync_item =
                MenuItem::with_id(app, "sync_now", "Sync now", true, None::<&str>)?;
            let pause_item =
                CheckMenuItem::with_id(app, "pause", "Pause syncing", true, false, None::<&str>)?;
            let settings_item =
                MenuItem::with_id(app, "settings", "Settings\u{2026}", true, None::<&str>)?;
            let quit_item =
                MenuItem::with_id(app, "quit", "Quit ModelMeter", true, None::<&str>)?;

            let menu = Menu::with_items(app, &[
                &open_item,
                &PredefinedMenuItem::separator(app)?,
                &sync_item,
                &PredefinedMenuItem::separator(app)?,
                &pause_item,
                &PredefinedMenuItem::separator(app)?,
                &settings_item,
                &quit_item,
            ])?;

            // Clone before move into on_menu_event closure.
            let pause_for_menu = pause_item.clone();
            let app_for_tray = app_handle.clone();

            let tray = TrayIconBuilder::with_id(alerts::TRAY_ID)
                .icon(tray_icon(&app_handle)?)
                .tooltip(alerts::tooltip(0))
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |ah, event| match event.id.as_ref() {
                    "open" | "settings" => show_main_window(ah),
                    "sync_now" => {
                        let ah = ah.clone();
                        tauri::async_runtime::spawn(async move {
                            let state = ah.state::<AppState>();
                            let _ = state.sync.trigger_all().await;
                        });
                    }
                    "pause" => {
                        let item = pause_for_menu.clone();
                        let ah = ah.clone();
                        tauri::async_runtime::spawn(async move {
                            let state = ah.state::<AppState>();
                            if item.is_checked().unwrap_or(false) {
                                state.sync.pause().await;
                            } else {
                                state.sync.resume().await;
                            }
                            // The time of the next check has changed.
                            state.subscriptions.notify_changed(None);
                        });
                    }
                    "quit" => ah.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(move |_tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        if let Some(w) = app_for_tray.get_webview_window("main") {
                            if w.is_visible().unwrap_or(false) {
                                let _ = w.hide();
                            } else {
                                show_main_window(&app_for_tray);
                            }
                        }
                    }
                })
                .build(app)?;

            // Tray must outlive setup; leak deliberately — it lives until process exit.
            std::mem::forget(tray);

            // ── Hide-to-tray on window close ────────────────────────────────
            if let Some(main_window) = app.get_webview_window("main") {
                let w = main_window.clone();
                main_window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = w.hide();
                    }
                });
            }

            // ── Alerts: now, and as time passes ─────────────────────────────
            let app_for_alerts = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                alerts::refresh_regularly(&app_for_alerts).await;
            });

            // ── Sync coordinator startup ────────────────────────────────────
            tauri::async_runtime::spawn(async move {
                if let Err(e) = sync.start().await {
                    tracing::error!("sync coordinator failed to start: {e}");
                }
            });

            // ── Forward changes of Claude subscriptions to frontend ─────────
            let app_for_subscriptions = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                use modelmeter_core::subscriptions::SubscriptionsChanged;
                use tokio::sync::broadcast::error::RecvError;
                loop {
                    let change = match subscription_changes.recv().await {
                        Ok(change) => change,
                        // Some were missed: any may have changed.
                        Err(RecvError::Lagged(_)) => SubscriptionsChanged { provider_id: None },
                        Err(RecvError::Closed) => break,
                    };
                    if let Err(e) = app_for_subscriptions.emit(SUBSCRIPTIONS_CHANGED, change) {
                        tracing::warn!("failed to emit {SUBSCRIPTIONS_CHANGED}: {e}");
                    }
                }
            });

            // ── Forward ProviderSyncComplete events to frontend, then
            //    evaluate the alert rules against the new data ───────────────
            tauri::async_runtime::spawn(async move {
                loop {
                    match events_rx.recv().await {
                        Ok(evt) => {
                            if let Err(e) = app_handle.emit("provider-sync-complete", &evt) {
                                tracing::warn!("failed to emit provider-sync-complete: {e}");
                            }
                            alerts::refresh(&app_handle).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(
                                "sync events lagged by {n}; some frontend updates dropped"
                            );
                            alerts::refresh(&app_handle).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // Provider CRUD
            list_providers,
            add_provider,
            remove_provider,
            update_provider,
            reorder_providers,
            // Provider keys
            replace_provider_key,
            test_provider_key,
            // Key validation
            validate_provider_key,
            // Provider catalog
            list_provider_kinds,
            // Widget queries
            get_latest_balance,
            get_usage_summary,
            get_provider_detail,
            // Settings / config
            get_config,
            set_config,
            // Sync engine
            trigger_sync_all,
            trigger_sync_provider,
            get_sync_status,
            // Claude subscriptions
            list_claude_subscriptions,
            add_claude_subscription,
            refresh_claude_subscription,
            get_claude_program,
            set_claude_program_path,
            resume_claude_checks,
            propose_claude_folder,
            get_claude_sign_in,
            open_claude_sign_in,
            // ElevenLabs subscription + daily credits
            get_elevenlabs_state,
            // Budgets
            get_budget_overview,
            set_budget,
            delete_budget,
            // Alerts
            list_alerts,
            dismiss_alert,
            snooze_alert,
            get_alert_settings,
            set_alert_settings,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    // Remove keystore entries queued for deletion: the retired x.ai key (once,
    // after the migration that dropped x.ai) and any entry a provider removal
    // could not delete earlier. Best effort; never blocks startup. Only here,
    // where this is known to be the only copy of the app, and before `run`
    // opens the window and starts syncing.
    {
        let state = app.state::<AppState>();
        modelmeter_core::manage::process_pending_keystore_deletions(&state.db, &state.secrets);
    }

    app.run(|app, event| {
        if let tauri::RunEvent::Exit = event {
            let state = app.state::<AppState>();
            // Do not leave a running Claude Code behind.
            state.subscriptions.stop();
            // The process ends without closing the database; leave all of
            // it in the one file, so that copying or replacing it is safe.
            if let Err(e) = state.db.checkpoint() {
                tracing::warn!("could not checkpoint the database on exit: {e:#}");
            }
        }
    });
}
