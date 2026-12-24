#![forbid(unsafe_code)]

//! Alert delivery: runs the alert rules and brings the outcome to the user —
//! system notifications, the tray badge and tooltip, and the
//! `alerts-changed` event.
//!
//! What to raise and when to notify is decided (and tested) in
//! `modelmeter_core::alerts`; this module only carries it out. Everything
//! goes through [`refresh`], which is safe to call at any time and as often
//! as needed.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use modelmeter_core::{
    alerts::{self, AlertList, AlertNotification, Clock},
    providers::{elevenlabs::SubscriptionState, unix_now, CreditReading},
};
use serde::Serialize;
use tauri::{image::Image, AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;

use crate::state::AppState;

/// Id the tray icon is built with, so it can be looked up here.
pub const TRAY_ID: &str = "main";

/// Emitted whenever the alerts shown to the user change.
pub const ALERTS_CHANGED: &str = "alerts-changed";

/// Payload of `alerts-changed`.
#[derive(Debug, Clone, Serialize)]
pub struct AlertsChanged {
    /// Number of active alerts (not snoozed, dismissed or resolved).
    pub active_count: usize,
}

/// What was last shown, so that only changes are published. Tauri managed
/// state.
#[derive(Default)]
pub struct AlertDelivery {
    published: Mutex<Published>,
}

#[derive(Default)]
struct Published {
    alerts: Option<AlertList>,
    badge_count: Option<usize>,
}

/// The current time and local UTC offset.
fn clock() -> Clock {
    Clock {
        now: unix_now(),
        utc_offset_secs: chrono::Local::now().offset().local_minus_utc(),
    }
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

/// Evaluates all alert rules and delivers the result: notifications for new
/// alerts, tray badge, and `alerts-changed` if anything changed. Returns the
/// alerts, or `None` if they could not be evaluated (logged).
///
/// Call after anything that can change an alert: a finished sync, a changed
/// budget, setting or provider, and a dismissed or snoozed alert. What changes
/// only with time is left to [`refresh_regularly`].
pub async fn refresh(app: &AppHandle) -> Option<AlertList> {
    let app = app.clone();
    // Blocking pool: this uses the database and waits for the main thread to
    // update the tray.
    match tokio::task::spawn_blocking(move || evaluate_and_deliver(&app)).await {
        Ok(alerts) => alerts,
        Err(e) => {
            tracing::error!("alert evaluation panicked: {e}");
            None
        }
    }
}

/// Evaluates at once and then every minute, whether or not anything is synced:
/// quiet hours and snoozes end, limits reset and months begin by themselves.
/// Never returns.
pub async fn refresh_regularly(app: &AppHandle) {
    const EVERY: Duration = Duration::from_secs(60);
    loop {
        refresh(app).await;
        tokio::time::sleep(EVERY).await;
    }
}

/// Takes the ElevenLabs subscription the dashboard has just read and evaluates
/// the credits rule. Returns at once; the work happens in the background.
/// (A sync takes a credit reading of its own.)
pub fn on_credit_reading(app: &AppHandle, provider_id: i64, reading: &SubscriptionState) {
    let app = app.clone();
    let CreditReading { used, limit, resets_at } = reading.credits();
    tauri::async_runtime::spawn(async move {
        let db = app.state::<AppState>().db.clone();
        let stored = tokio::task::spawn_blocking(move || {
            db.with_conn(|c| {
                alerts::record_credit_usage(c, provider_id, used, limit, resets_at, unix_now())
            })
        })
        .await;
        finish_reading(&app, stored).await;
    });
}

async fn finish_reading(
    app: &AppHandle,
    stored: Result<anyhow::Result<()>, tokio::task::JoinError>,
) {
    match stored {
        Ok(Ok(())) => {
            refresh(app).await;
        }
        Ok(Err(e)) => tracing::warn!("could not store usage reading: {e:#}"),
        Err(e) => tracing::error!("storing usage reading panicked: {e}"),
    }
}

// ---------------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------------

/// Must not run on the main thread: it waits for the main thread while
/// holding the `published` lock.
fn evaluate_and_deliver(app: &AppHandle) -> Option<AlertList> {
    let state = app.state::<AppState>();
    let delivery = app.state::<AlertDelivery>();
    // Held throughout, so that of two overlapping refreshes the one that
    // evaluated last also publishes last.
    let mut published = delivery.published.lock().unwrap_or_else(PoisonError::into_inner);

    let evaluation = match alerts::evaluate(&state.db, clock()) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!("could not evaluate alerts: {e:#}");
            return None;
        }
    };

    for notification in &evaluation.notifications {
        show_notification(app, notification);
    }

    if published.badge_count != Some(evaluation.badge_count) {
        match update_tray(app, evaluation.badge_count) {
            Ok(()) => published.badge_count = Some(evaluation.badge_count),
            Err(e) => tracing::warn!("could not update the tray icon: {e}"),
        }
    }

    if published.alerts.as_ref() != Some(&evaluation.alerts) {
        let payload = AlertsChanged { active_count: evaluation.alerts.active.len() };
        if let Err(e) = app.emit(ALERTS_CHANGED, &payload) {
            tracing::warn!("failed to emit {ALERTS_CHANGED}: {e}");
        }
        published.alerts = Some(evaluation.alerts.clone());
    }
    Some(evaluation.alerts)
}

/// Shows a system notification (title and body only; the plugin version in
/// use supports neither buttons nor click handling on desktop).
fn show_notification(app: &AppHandle, notification: &AlertNotification) {
    #[cfg(windows)]
    register_notification_identity(app);

    if let Err(e) = app
        .notification()
        .builder()
        .title(&notification.title)
        .body(&notification.body)
        .show()
    {
        tracing::warn!("could not show notification: {e}");
    }
}

/// Tells Windows the name to show on this app's notifications.
///
/// Windows drops notifications from an app id it does not know. An installer
/// makes the id known through its Start-menu shortcut, but ModelMeter is
/// also distributed as a bare .exe. For that case the id is registered under
/// `HKCU\Software\Classes\AppUserModelId\<app id>`: per user, no admin rights.
/// Done only when there is a notification to show, and only if missing.
///
/// Debug builds skip it: there the plugin borrows PowerShell's identity.
#[cfg(windows)]
fn register_notification_identity(app: &AppHandle) {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};

    if cfg!(debug_assertions) {
        return;
    }
    let config = app.config();
    let name = config.product_name.as_deref().unwrap_or("ModelMeter");
    let path = format!("Software\\Classes\\AppUserModelId\\{}", config.identifier);
    let result = RegKey::predef(HKEY_CURRENT_USER).create_subkey(&path).and_then(|(key, _)| {
        match key.get_value::<String, _>("DisplayName") {
            Ok(current) if current == name => Ok(()),
            _ => key.set_value("DisplayName", &name),
        }
    });
    if let Err(e) = result {
        tracing::warn!("could not register for notifications: {e}");
    }
}

/// Shows or clears the badge on the tray icon and sets its tooltip.
fn update_tray(app: &AppHandle, count: usize) -> tauri::Result<()> {
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return Ok(()) };
    let icon = crate::tray_icon(app)?;
    let icon = if count == 0 {
        icon
    } else {
        let (width, height) = (icon.width(), icon.height());
        Image::new_owned(with_badge(icon.rgba(), width, height), width, height)
    };
    tray.set_icon(Some(icon))?;
    tray.set_tooltip(Some(tooltip(count)))
}

/// Tray tooltip for a number of active alerts.
pub fn tooltip(count: usize) -> String {
    match count {
        0 => "ModelMeter".to_string(),
        1 => "ModelMeter: 1 active alert".to_string(),
        n => format!("ModelMeter: {n} active alerts"),
    }
}

/// Badge fill.
const BADGE_RGB: [u8; 3] = [0xef, 0x44, 0x44];
/// Badge radius and the clear gap around it, as fractions of the icon width.
const BADGE_RADIUS: f32 = 0.23;
const BADGE_GAP: f32 = 0.06;

/// Draws a round badge into the bottom-right corner of an RGBA image and
/// returns the new pixels.
///
/// The badge is cut out of the icon with a transparent gap, so it stands out
/// on light and dark taskbars alike, and is large enough to survive scaling
/// down to 16 px. Edges are antialiased. Pixels that do not match the stated
/// size are returned unchanged.
fn with_badge(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut out = rgba.to_vec();
    if rgba.len() != width as usize * height as usize * 4 {
        return out;
    }
    let size = width.min(height) as f32;
    let radius = size * BADGE_RADIUS;
    let gap = size * BADGE_GAP;
    let (cx, cy) = (width as f32 - radius, height as f32 - radius);

    for (i, pixel) in out.chunks_exact_mut(4).enumerate() {
        let (x, y) = (i as u32 % width, i as u32 / width);
        let distance = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy);
        // 1 inside a circle, 0 outside, a one-pixel ramp in between.
        let inside = |r: f32| (r - distance + 0.5).clamp(0.0, 1.0);
        let (badge, cutout) = (inside(radius), inside(radius + gap));

        if badge > 0.0 {
            // Everything under the badge has already been cut away.
            pixel[..3].copy_from_slice(&BADGE_RGB);
            pixel[3] = (badge * 255.0).round() as u8;
        } else if cutout > 0.0 {
            pixel[3] = (f32::from(pixel[3]) * (1.0 - cutout)).round() as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: u32 = 128;

    fn pixel(rgba: &[u8], x: u32, y: u32) -> [u8; 4] {
        let i = ((y * SIZE + x) * 4) as usize;
        rgba[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn badge_marks_the_corner_and_leaves_the_rest_alone() {
        let icon = [10, 20, 30, 255].repeat((SIZE * SIZE) as usize);
        let badged = with_badge(&icon, SIZE, SIZE);
        assert_eq!(badged.len(), icon.len());

        let centre = SIZE - (SIZE as f32 * BADGE_RADIUS) as u32;
        assert_eq!(pixel(&badged, centre, centre), [0xef, 0x44, 0x44, 255]);
        // Just outside the badge: the transparent gap.
        let gap = centre - (SIZE as f32 * (BADGE_RADIUS + BADGE_GAP / 2.0)) as u32;
        assert_eq!(pixel(&badged, gap, centre)[3], 0);
        // The other three quarters are untouched.
        for (x, y) in [(0, 0), (60, 60), (127, 40), (40, 127)] {
            assert_eq!(pixel(&badged, x, y), [10, 20, 30, 255], "({x}, {y})");
        }
    }

    #[test]
    fn badge_ignores_pixels_of_the_wrong_size() {
        assert_eq!(with_badge(&[1, 2, 3], 1, 1), vec![1, 2, 3]);
        assert!(with_badge(&[], 0, 0).is_empty());
    }

    #[test]
    fn the_bundled_tray_icon_can_be_badged() {
        let icon = Image::from_bytes(crate::TRAY_ICON_BYTES).unwrap();
        let badged = with_badge(icon.rgba(), icon.width(), icon.height());
        assert_ne!(badged, icon.rgba());
    }

    #[test]
    fn tooltip_counts_alerts() {
        assert_eq!(tooltip(0), "ModelMeter");
        assert_eq!(tooltip(1), "ModelMeter: 1 active alert");
        assert_eq!(tooltip(3), "ModelMeter: 3 active alerts");
    }
}
