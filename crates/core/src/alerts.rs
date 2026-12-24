#![forbid(unsafe_code)]

//! Budget and usage alerts: settings, rules, alert lifecycle, storage.
//!
//! # How an evaluation works
//!
//! [`evaluate`] is the single entry point. In one transaction it
//!
//! 1. loads the facts the rules need (spend, budgets, provider rows, the
//!    latest plan-limit / credit readings);
//! 2. [`check_rules`] (pure) lists the conditions that hold right now;
//! 3. [`reconcile`] (pure) compares them with the stored alerts and decides
//!    what to raise, update, resolve and notify;
//! 4. writes the result and returns the alerts plus the notifications to show.
//!
//! Every rule is checked every time, so callers only decide *when* to
//! evaluate. Evaluating twice in a row changes nothing the second time.
//!
//! # Occurrences
//!
//! Each alert row is one *occurrence*, identified by a key:
//!
//! | Rule | Key | One alert per |
//! |---|---|---|
//! | budget threshold | `budget_threshold:<budget>:<yyyy-mm>` | budget and month |
//! | projected overrun | `projected_overrun:<budget>:<yyyy-mm>` | budget and month |
//! | daily spike | `daily_spike:<provider>:<day>` | provider and UTC day |
//! | plan limit | `plan_limit:<provider>:<limit>:<window>` | limit and reset window |
//! | ElevenLabs credits | `elevenlabs_credits:<provider>:<window>` | credit period |
//! | sync failing | `sync_failing:<provider>:<failing since>` | failure streak |
//! | Claude Code failing | `claude_code_failing:<failing since>` | outage of the program |
//!
//! While its condition holds, an alert is updated in place. When it no longer
//! holds the alert is resolved. If it then holds *again* for the same key (a
//! projection hovering around the limit), the same alert silently reopens,
//! still dismissed if it was dismissed — no second notification. The one
//! exception: a budget the user has edited since starts a fresh occurrence.
//!
//! An occurrence is notified once, and once more when its severity rises to
//! critical, unless the user has dismissed it.
//!
//! # Times
//!
//! Timestamps are unix seconds UTC. Functions take the current time (and the
//! local UTC offset, for quiet hours and clock times in text) in [`Clock`].
//!
//! The types that derive `Serialize` are the IPC contract with the frontend.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::budgets::{
    day_start, exceeds, list_budgets, load_spend, reaches, utc, Budget, SpendSnapshot, DAY,
};
use crate::crud;
use crate::db::Database;
use crate::providers::ProviderRow;
use crate::subscriptions::{is_program_failure, store::PROVIDER_TYPE};

/// How long a snoozed alert stays hidden.
pub const SNOOZE_SECS: i64 = 24 * 3600;

/// Day of the month (0-based) from which a projection can raise an alert.
/// Before that it says more about last month than about this one.
const OVERRUN_FROM_DAY: i64 = 3;

/// The spike rule compares against at most this many preceding days …
const SPIKE_AVERAGE_DAYS: i64 = 14;
/// … and at least this many; with less history nothing counts as unusual.
const SPIKE_MIN_DAYS: i64 = 7;
/// A day cheaper than this (USD) is never a spike.
const SPIKE_FLOOR_USD: f64 = 1.0;

/// Two reset times this close (seconds) are the same reset. Providers report
/// them with some jitter.
const RESET_TOLERANCE: i64 = 30 * 60;

/// How long an account must have been failing before that is worth an alert,
/// however many syncs failed meanwhile. Seconds.
const FAILING_FOR: i64 = 30 * 60;

/// Start of the key of the alert about the Claude Code program.
const PROGRAM_FAILING: &str = "claude_code_failing:";

/// `limit_key` under which ElevenLabs credit readings are stored.
const CREDITS_KEY: &str = "credits";

/// `limit_key` of the Claude 5-hour session limit.
pub const SESSION_LIMIT: &str = "session";
/// `limit_key` of the Claude weekly limit.
pub const WEEKLY_LIMIT: &str = "weekly";

/// Resolved alerts are deleted after this long. Longer than a month, so a
/// monthly occurrence is always remembered until its month is over.
const KEEP_RESOLVED_SECS: i64 = 60 * DAY;
/// Resolved and dismissed alerts are listed as "recent" for this long …
const RECENT_SECS: i64 = 30 * DAY;
/// … and at most this many of them.
const RECENT_MAX: usize = 20;

// ---------------------------------------------------------------------------
// Clock
// ---------------------------------------------------------------------------

/// The current time as the rules see it.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    /// Unix seconds UTC.
    pub now: i64,
    /// Local time minus UTC, in seconds.
    pub utc_offset_secs: i32,
}

impl Clock {
    /// Minutes since local midnight.
    fn local_minute(&self) -> u16 {
        ((self.now + i64::from(self.utc_offset_secs)).rem_euclid(DAY) / 60) as u16
    }

    /// `ts` as local wall-clock time: `today` followed by the time if it is
    /// today (`"at 4:52 PM"`), otherwise with the date (`"Dec 27 at 4:52 PM"`).
    /// Rounded to the minute.
    pub(crate) fn local_time(&self, ts: i64, today: &str) -> String {
        let offset = i64::from(self.utc_offset_secs);
        let local = (ts + 30).div_euclid(60) * 60 + offset;
        if day_start(local) == day_start(self.now + offset) {
            format!("{today}{}", utc(local).format("%-I:%M %p"))
        } else {
            utc(local).format("%b %-d at %-I:%M %p").to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// On/off switch of a rule without further options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleToggle {
    pub enabled: bool,
}

/// Daily spike rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpikeRule {
    pub enabled: bool,
    /// Alert when a day costs more than this many times the average of the 14
    /// days before it. 1.1–100.
    pub multiplier: f64,
}

/// A rule that fires at a percentage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PercentRule {
    pub enabled: bool,
    /// 1–100.
    pub alert_percent: u8,
}

/// Sync failing rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncFailingRule {
    pub enabled: bool,
    /// Alert after this many failed syncs in a row, once the first of them is
    /// at least 30 minutes ago. 1–100.
    pub failures: u32,
}

/// Hours during which no notifications are shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuietHours {
    pub enabled: bool,
    /// Local wall-clock time, 24-hour `"HH:MM"`. Inclusive.
    pub start: String,
    /// Local wall-clock time, 24-hour `"HH:MM"`. Exclusive. Earlier than
    /// `start` means quiet hours run past midnight.
    pub end: String,
}

/// All alert settings. Changes apply from the next evaluation, which the app
/// runs right after saving.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertSettings {
    /// "Pause all alerts": nothing new is raised, no notifications, no tray
    /// badge. Alerts that are already open stay listed and still resolve.
    pub paused: bool,
    /// Month-to-date spend reaches a budget's alert percentage. (The
    /// percentage is on each budget.)
    pub budget_threshold: RuleToggle,
    /// The month-end projection is above a budget.
    pub projected_overrun: RuleToggle,
    pub daily_spike: SpikeRule,
    /// A Claude session or weekly limit reaches a percentage.
    pub plan_limits: PercentRule,
    /// A percentage of the ElevenLabs credit period is used.
    pub elevenlabs_credits: PercentRule,
    pub sync_failing: SyncFailingRule,
    /// Show a system notification for each new alert.
    pub notifications: bool,
    /// Mark the tray icon while alerts are active.
    pub tray_badge: bool,
    pub quiet_hours: QuietHours,
}

impl Default for AlertSettings {
    fn default() -> Self {
        Self {
            paused: false,
            budget_threshold: RuleToggle { enabled: true },
            projected_overrun: RuleToggle { enabled: true },
            daily_spike: SpikeRule { enabled: true, multiplier: 2.0 },
            plan_limits: PercentRule { enabled: true, alert_percent: 80 },
            elevenlabs_credits: PercentRule { enabled: false, alert_percent: 80 },
            sync_failing: SyncFailingRule { enabled: true, failures: 3 },
            notifications: true,
            tray_badge: true,
            quiet_hours: QuietHours { enabled: false, start: "22:00".into(), end: "07:00".into() },
        }
    }
}

impl AlertSettings {
    /// Checks every value; errors are plain sentences for the user.
    fn validate(&self) -> Result<()> {
        for percent in [self.plan_limits.alert_percent, self.elevenlabs_credits.alert_percent] {
            if !(1..=100).contains(&percent) {
                bail!("The alert level must be between 1% and 100%.");
            }
        }
        if !(1.1..=100.0).contains(&self.daily_spike.multiplier) {
            bail!("The daily spike factor must be between 1.1 and 100.");
        }
        if !(1..=100).contains(&self.sync_failing.failures) {
            bail!("The number of failed syncs must be between 1 and 100.");
        }
        match (parse_minute(&self.quiet_hours.start), parse_minute(&self.quiet_hours.end)) {
            (Some(a), Some(b)) if a != b => Ok(()),
            (Some(_), Some(_)) => bail!("Quiet hours must start and end at different times."),
            _ => bail!("Quiet hours need a start and end time such as 22:00."),
        }
    }

    /// Whether notifications are held back at this moment.
    fn is_quiet(&self, clock: Clock) -> bool {
        if !self.quiet_hours.enabled {
            return false;
        }
        match (parse_minute(&self.quiet_hours.start), parse_minute(&self.quiet_hours.end)) {
            (Some(start), Some(end)) => in_quiet_hours(clock.local_minute(), start, end),
            _ => false,
        }
    }
}

/// Parses `"HH:MM"` (24-hour, two digits each) into minutes since midnight.
fn parse_minute(s: &str) -> Option<u16> {
    let (h, m) = s.split_once(':')?;
    let part = |p: &str| {
        (p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse::<u16>().ok())?
    };
    let (h, m) = (part(h)?, part(m)?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// Whether `minute` lies in `[start, end)`, which may run past midnight.
fn in_quiet_hours(minute: u16, start: u16, end: u16) -> bool {
    if start <= end {
        (start..end).contains(&minute)
    } else {
        minute >= start || minute < end
    }
}

/// Reads the alert settings; defaults if none were saved. Settings that
/// cannot be read (written by a different version) also fall back to defaults.
pub fn get_alert_settings(conn: &Connection) -> Result<AlertSettings> {
    let json: Option<String> = conn
        .query_row("SELECT settings FROM alert_settings WHERE id = 1", [], |r| r.get(0))
        .optional()
        .context("read alert settings")?;
    Ok(match json {
        None => AlertSettings::default(),
        Some(json) => serde_json::from_str(&json).unwrap_or_else(|e| {
            tracing::warn!(%e, "stored alert settings are unreadable; using defaults");
            AlertSettings::default()
        }),
    })
}

/// Validates and saves the alert settings. On error nothing is changed and
/// the message is a plain sentence.
pub fn set_alert_settings(conn: &Connection, settings: &AlertSettings) -> Result<()> {
    settings.validate()?;
    let json = serde_json::to_string(settings).context("serialise alert settings")?;
    conn.execute(
        "INSERT INTO alert_settings (id, settings) VALUES (1, ?1)
         ON CONFLICT (id) DO UPDATE SET settings = excluded.settings",
        [json],
    )
    .context("save alert settings")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Alert types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Warning,
    /// The limit itself is reached (100% or more), not just its alert level.
    Critical,
}

impl Severity {
    fn as_str(self) -> &'static str {
        match self {
            Severity::Warning => "warning",
            Severity::Critical => "critical",
        }
    }

    fn for_percent(percent: f64) -> Self {
        if reaches(percent, 100.0) {
            Severity::Critical
        } else {
            Severity::Warning
        }
    }
}

/// The numbers behind an alert, by rule. Money is USD, percentages are 0–100
/// (and can exceed 100), times are unix seconds UTC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum AlertData {
    BudgetThreshold {
        budget_id: i64,
        spent_usd: f64,
        limit_usd: f64,
        percent_used: f64,
        alert_percent: u8,
        /// `None` when there is not enough data to project.
        projected_usd: Option<f64>,
        daily_pace_usd: Option<f64>,
        /// Start of the UTC day on which spend is expected to pass the limit.
        /// `None` if it already has, or is not expected to this month.
        passes_budget_on: Option<i64>,
        month_start: i64,
        month_end: i64,
    },
    ProjectedOverrun {
        budget_id: i64,
        spent_usd: f64,
        limit_usd: f64,
        projected_usd: f64,
        /// `projected_usd - limit_usd`.
        over_by_usd: f64,
        daily_pace_usd: f64,
        passes_budget_on: Option<i64>,
        month_start: i64,
        month_end: i64,
    },
    DailySpike {
        /// Start of the UTC day that spiked.
        day: i64,
        cost_usd: f64,
        /// Average daily cost over the days before it.
        average_usd: f64,
        /// How many days the average covers (7–14).
        average_days: i64,
        /// `cost_usd / average_usd`; `None` when the average is 0.
        ratio: Option<f64>,
    },
    PlanLimit {
        /// `"session"`, `"weekly"`, or another key the reading supplied.
        limit_key: String,
        /// The limit as named in the alert text, e.g. `"session"`.
        limit_label: String,
        percent_used: f64,
        alert_percent: u8,
        /// `None` when the provider did not say.
        resets_at: Option<i64>,
    },
    ElevenlabsCredits {
        credits_used: f64,
        credits_limit: f64,
        percent_used: f64,
        alert_percent: u8,
        resets_at: Option<i64>,
    },
    SyncFailing {
        consecutive_failures: i64,
        failing_since: i64,
        /// Same values as the provider's `last_error_kind` / `last_error_message`.
        error_kind: Option<String>,
        error_message: Option<String>,
    },
}

/// What an alert currently is to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertState {
    Active,
    /// Hidden until `snoozed_until`.
    Snoozed,
    /// Hidden for good, although the condition may still hold.
    Dismissed,
    /// The condition no longer holds.
    Resolved,
}

/// One alert, as shown to the user. Timestamps are unix seconds UTC.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Alert {
    pub id: i64,
    pub state: AlertState,
    pub severity: Severity,
    /// Provider account it is about; `None` for the overall budget and for a
    /// problem with the Claude Code program.
    pub provider_id: Option<i64>,
    /// Short sentence, e.g. `"OpenAI is at 85% of its $350 December budget"`.
    pub title: String,
    /// One line with the numbers behind it.
    pub detail: String,
    /// Which rule raised it (`data.rule`) and that rule's numbers.
    pub data: AlertData,
    pub raised_at: i64,
    /// Set while snoozed; `None` otherwise.
    pub snoozed_until: Option<i64>,
    pub dismissed_at: Option<i64>,
    pub resolved_at: Option<i64>,
}

/// Alerts grouped for display.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlertList {
    /// Critical first, then newest first.
    pub active: Vec<Alert>,
    /// Soonest to return first.
    pub snoozed: Vec<Alert>,
    /// Dismissed or resolved within the last 30 days, newest first, at most 20.
    pub recent: Vec<Alert>,
    /// Same as `AlertSettings::paused`: while true, `active` holds only alerts
    /// raised before pausing.
    pub paused: bool,
}

/// A notification to show now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertNotification {
    pub title: String,
    pub body: String,
}

/// Result of [`evaluate`].
#[derive(Debug, Clone)]
pub struct Evaluation {
    pub alerts: AlertList,
    /// Alerts to notify the user about, once each. They are already recorded
    /// as notified, so a caller that drops them loses them.
    pub notifications: Vec<AlertNotification>,
    /// Number for the tray badge: active alerts, or 0 when alerts are paused
    /// or the badge is switched off.
    pub badge_count: usize,
}

/// A row of the `alerts` table.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AlertRow {
    /// 0 until inserted.
    id: i64,
    key: String,
    provider_id: Option<i64>,
    severity: Severity,
    title: String,
    detail: String,
    data: AlertData,
    raised_at: i64,
    /// When its notification was sent (or skipped because notifications were
    /// off). `None` = the user still has to be told.
    notified_at: Option<i64>,
    /// The highest severity the user has been told of.
    notified_severity: Option<Severity>,
    snoozed_until: Option<i64>,
    dismissed_at: Option<i64>,
    resolved_at: Option<i64>,
}

impl AlertRow {
    fn raise(condition: Condition, now: i64) -> Self {
        Self {
            id: 0,
            key: condition.key,
            provider_id: condition.provider_id,
            severity: condition.severity,
            title: condition.title,
            detail: condition.detail,
            data: condition.data,
            raised_at: now,
            notified_at: None,
            notified_severity: None,
            snoozed_until: None,
            dismissed_at: None,
            resolved_at: None,
        }
    }

    fn state(&self, now: i64) -> AlertState {
        if self.resolved_at.is_some() {
            AlertState::Resolved
        } else if self.dismissed_at.is_some() {
            AlertState::Dismissed
        } else if self.snoozed_until.is_some_and(|until| until > now) {
            AlertState::Snoozed
        } else {
            AlertState::Active
        }
    }

    fn to_alert(&self, now: i64) -> Alert {
        let state = self.state(now);
        Alert {
            id: self.id,
            state,
            severity: self.severity,
            provider_id: self.provider_id,
            title: self.title.clone(),
            detail: self.detail.clone(),
            data: self.data.clone(),
            raised_at: self.raised_at,
            snoozed_until: self.snoozed_until.filter(|_| state == AlertState::Snoozed),
            dismissed_at: self.dismissed_at,
            resolved_at: self.resolved_at,
        }
    }
}

// ---------------------------------------------------------------------------
// Usage readings (plan limits, credits)
// ---------------------------------------------------------------------------

/// One plan limit as just read from the provider.
#[derive(Debug, Clone)]
pub struct PlanLimitReading {
    /// Stable identifier within the provider: [`SESSION_LIMIT`],
    /// [`WEEKLY_LIMIT`], or any other key for further limits.
    pub limit_key: String,
    /// How the alert names it, completing "Claude … is at 86%", e.g.
    /// `"session"` or `"weekly usage"`.
    pub label: String,
    /// 0–100 (can exceed 100).
    pub percent_used: f64,
    /// Unix seconds UTC; `None` if unknown.
    pub resets_at: Option<i64>,
}

/// A stored reading.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StoredReading {
    provider_id: i64,
    limit_key: String,
    label: String,
    percent_used: f64,
    used: Option<f64>,
    quota: Option<f64>,
    resets_at: Option<i64>,
    /// Identifies the reset window: the reset time first seen for it.
    window_id: i64,
    read_at: i64,
}

/// Stores the latest plan-limit readings of a provider account, for the
/// plan-limit rule. Call [`evaluate`] afterwards to act on them.
///
/// Limits missing from `limits` keep their previous reading; see
/// [`retire_other_limits`]. An unknown `provider_id` is an error.
pub fn record_plan_usage(
    conn: &Connection,
    provider_id: i64,
    limits: &[PlanLimitReading],
    read_at: i64,
) -> Result<()> {
    for limit in limits {
        store_reading(
            conn,
            provider_id,
            &limit.limit_key,
            &limit.label,
            limit.percent_used,
            None,
            limit.resets_at,
            read_at,
        )?;
    }
    Ok(())
}

/// Takes the stored limits of a provider account that are not in `reported` out
/// of use: the latest reading no longer has them. Each is remembered until its
/// window is over, so that a limit that comes back before is the same one to
/// the alerts.
pub fn retire_other_limits(
    conn: &Connection,
    provider_id: i64,
    reported: &HashSet<&str>,
    read_at: i64,
) -> Result<()> {
    let mut stmt = conn
        .prepare("SELECT limit_key FROM usage_limit_readings WHERE provider_id = ?1")
        .context("prepare stored limits")?;
    let stored: Vec<String> = stmt
        .query_map([provider_id], |r| r.get(0))
        .and_then(Iterator::collect)
        .context("read stored limits")?;
    for key in stored.iter().filter(|k| !reported.contains(k.as_str())) {
        conn.execute(
            "UPDATE usage_limit_readings SET reported = 0
             WHERE provider_id = ?1 AND limit_key = ?2",
            params![provider_id, key],
        )
        .context("retire usage limit")?;
    }
    conn.execute(
        "DELETE FROM usage_limit_readings
         WHERE provider_id = ?1 AND reported = 0
           AND MAX(window_id, COALESCE(resets_at, window_id)) < ?2",
        [provider_id, read_at - RESET_TOLERANCE],
    )
    .context("drop usage limits that are over")?;
    Ok(())
}

/// Stores the latest ElevenLabs credit reading of a provider account, for the
/// credits rule. Call [`evaluate`] afterwards to act on it.
///
/// A plan without included credits (`credits_limit <= 0`) has no percentage;
/// any earlier reading is dropped.
pub fn record_credit_usage(
    conn: &Connection,
    provider_id: i64,
    credits_used: i64,
    credits_limit: i64,
    resets_at: Option<i64>,
    read_at: i64,
) -> Result<()> {
    if credits_limit <= 0 {
        conn.execute(
            "DELETE FROM usage_limit_readings WHERE provider_id = ?1 AND limit_key = ?2",
            params![provider_id, CREDITS_KEY],
        )
        .context("drop credit reading")?;
        return Ok(());
    }
    let (used, quota) = (credits_used as f64, credits_limit as f64);
    store_reading(
        conn,
        provider_id,
        CREDITS_KEY,
        CREDITS_KEY,
        used / quota * 100.0,
        Some((used, quota)),
        resets_at,
        read_at,
    )
}

#[allow(clippy::too_many_arguments)]
fn store_reading(
    conn: &Connection,
    provider_id: i64,
    limit_key: &str,
    label: &str,
    percent_used: f64,
    used_of_quota: Option<(f64, f64)>,
    resets_at: Option<i64>,
    read_at: i64,
) -> Result<()> {
    if !percent_used.is_finite() {
        return Ok(());
    }
    let previous: Option<(Option<i64>, i64, bool)> = conn
        .query_row(
            "SELECT resets_at, window_id, reported FROM usage_limit_readings
             WHERE provider_id = ?1 AND limit_key = ?2",
            params![provider_id, limit_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .context("read previous usage reading")?;
    let previous = previous
        // A limit that was away is in its old window only if the reset time
        // says so; if none is known, there is nothing against it.
        .filter(|(reset, window, reported)| match (reset, resets_at) {
            (Some(old), Some(new)) => *reported || is_same_reset(new, *old) || is_same_reset(new, *window),
            _ => true,
        })
        .map(|(reset, window, _)| (reset, window));
    let (resets_at, window_id) = identify_window(previous, resets_at, read_at);
    conn.execute(
        "INSERT INTO usage_limit_readings
             (provider_id, limit_key, label, percent_used, used, quota,
              resets_at, window_id, read_at, reported)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)
         ON CONFLICT (provider_id, limit_key) DO UPDATE SET
             label = excluded.label, percent_used = excluded.percent_used,
             used = excluded.used, quota = excluded.quota,
             resets_at = excluded.resets_at, window_id = excluded.window_id,
             read_at = excluded.read_at, reported = 1",
        params![
            provider_id,
            limit_key,
            label,
            percent_used,
            used_of_quota.map(|(used, _)| used),
            used_of_quota.map(|(_, quota)| quota),
            resets_at,
            window_id,
            read_at,
        ],
    )
    .context("store usage reading")?;
    Ok(())
}

/// Works out which reset window a new reading belongs to, given the previous
/// reading's `(resets_at, window_id)`. Returns the new `(resets_at, window_id)`.
///
/// It is the same window while the previous one has not ended yet, or if the
/// two reset times differ only by jitter. That holds even if the provider's
/// reset time slides along with every reading, so a sliding limit cannot
/// raise a new alert each time it is read.
///
/// Without a reset time each UTC day counts as a window. Such a window (its
/// `resets_at` is `None`) is only a stand-in: it ends when a reset time is
/// reported, and does not replace a window whose reset is still to come.
fn identify_window(
    previous: Option<(Option<i64>, i64)>,
    resets_at: Option<i64>,
    read_at: i64,
) -> (Option<i64>, i64) {
    let previous_end = previous
        .and_then(|(reset, window)| [reset?, window].into_iter().find(|t| *t > read_at));
    match (previous, resets_at.or(previous_end)) {
        (Some((Some(_), window)), Some(reset))
            if read_at < window || is_same_reset(reset, window) =>
        {
            (Some(reset), window)
        }
        (_, Some(reset)) => (Some(reset), reset),
        (Some((None, window)), None) if read_at < window => (None, window),
        (_, None) => (None, day_start(read_at) + DAY),
    }
}

fn is_same_reset(a: i64, b: i64) -> bool {
    (a - b).abs() <= RESET_TOLERANCE
}

fn list_readings(conn: &Connection) -> Result<Vec<StoredReading>> {
    let mut stmt = conn
        .prepare(
            "SELECT provider_id, limit_key, label, percent_used, used, quota,
                    resets_at, window_id, read_at
             FROM usage_limit_readings WHERE reported ORDER BY provider_id, limit_key",
        )
        .context("prepare list_readings")?;
    let rows = stmt
        .query_map([], |r| {
            Ok(StoredReading {
                provider_id: r.get(0)?,
                limit_key: r.get(1)?,
                label: r.get(2)?,
                percent_used: r.get(3)?,
                used: r.get(4)?,
                quota: r.get(5)?,
                resets_at: r.get(6)?,
                window_id: r.get(7)?,
                read_at: r.get(8)?,
            })
        })
        .context("query list_readings")?;
    rows.map(|r| r.context("read usage reading")).collect()
}

// ---------------------------------------------------------------------------
// Rules (pure)
// ---------------------------------------------------------------------------

/// Everything the rules look at.
pub(crate) struct Facts {
    pub spend: SpendSnapshot,
    pub budgets: Vec<Budget>,
    pub providers: Vec<ProviderRow>,
    pub readings: Vec<StoredReading>,
    /// Key of the unresolved alert about the Claude Code program, if any.
    pub program_alert: Option<String>,
}

/// A condition that holds right now and warrants an alert.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Condition {
    key: String,
    provider_id: Option<i64>,
    severity: Severity,
    title: String,
    detail: String,
    data: AlertData,
    /// When the user last changed what this is measured against. A resolved
    /// alert raised before that starts over instead of silently reopening.
    changed_by_user_at: Option<i64>,
}

/// Outcome of checking all rules.
#[derive(Debug, Default)]
pub(crate) struct Checked {
    conditions: Vec<Condition>,
    /// Keys that cannot be decided for lack of current data. An open alert
    /// with such a key is left as it is.
    undecided: HashSet<String>,
}

/// Checks every enabled rule against the facts.
pub(crate) fn check_rules(facts: &Facts, settings: &AlertSettings, clock: Clock) -> Checked {
    let mut out = Checked::default();
    check_budgets(facts, settings, &mut out);
    if settings.daily_spike.enabled {
        check_spikes(facts, settings.daily_spike.multiplier, &mut out);
    }
    check_readings(facts, settings, clock, &mut out);
    if settings.sync_failing.enabled {
        check_sync_failing(facts, settings.sync_failing.failures, clock, &mut out);
    }
    out
}

/// Budget threshold and projected overrun.
///
/// At most one of the two holds per budget: once spend has reached the alert
/// percentage, the threshold alert takes over and carries the projection in
/// its text, instead of two alerts about one budget.
fn check_budgets(facts: &Facts, settings: &AlertSettings, out: &mut Checked) {
    let month = facts.spend.month;
    let day_of_month = (day_start(facts.spend.now) - month.start) / DAY;
    let last_day = utc(month.end - 1).format("%b %-d");

    for budget in &facts.budgets {
        let status = facts.spend.status(budget.provider_id, Some(budget));
        let limit = usd(budget.limit_usd);
        let name = match budget.provider_id {
            None => "API spending".to_string(),
            Some(id) => provider_name(&facts.providers, id),
        };
        let its = if budget.provider_id.is_none() { "your" } else { "its" };
        let budget_name = format!("{its} {limit} {} budget", month.name());
        let spent = usd(status.spent_usd);
        let percent_used = status.percent_used.unwrap_or(0.0);

        if settings.budget_threshold.enabled && status.over_alert_threshold {
            let severity = Severity::for_percent(percent_used);
            out.conditions.push(Condition {
                key: format!("budget_threshold:{}:{}", budget.id, month.key()),
                provider_id: budget.provider_id,
                severity,
                title: match severity {
                    Severity::Critical => {
                        format!("{name} has used {} of {budget_name}", percent(percent_used))
                    }
                    Severity::Warning => {
                        format!("{name} is at {} of {budget_name}", percent(percent_used))
                    }
                },
                detail: match status.projected_usd {
                    Some(p) => format!(
                        "{spent} of {limit} spent. Projected {} by {last_day}.",
                        usd_estimate(p)
                    ),
                    None => format!("{spent} of {limit} spent."),
                },
                data: AlertData::BudgetThreshold {
                    budget_id: budget.id,
                    spent_usd: status.spent_usd,
                    limit_usd: budget.limit_usd,
                    percent_used,
                    alert_percent: budget.alert_percent,
                    projected_usd: status.projected_usd,
                    daily_pace_usd: status.daily_pace_usd,
                    passes_budget_on: status.passes_budget_on,
                    month_start: month.start,
                    month_end: month.end,
                },
                changed_by_user_at: Some(budget.updated_at),
            });
        } else if settings.projected_overrun.enabled && day_of_month >= OVERRUN_FROM_DAY {
            let key = format!("projected_overrun:{}:{}", budget.id, month.key());
            let (Some(projected_usd), Some(daily_pace_usd)) =
                (status.projected_usd, status.daily_pace_usd)
            else {
                out.undecided.insert(key);
                continue;
            };
            if !status.projected_over_budget {
                continue;
            }
            let over_by_usd = projected_usd - budget.limit_usd;
            out.conditions.push(Condition {
                key,
                provider_id: budget.provider_id,
                severity: Severity::Warning,
                // Already past it only if the threshold rule is switched off.
                title: if status.over_budget {
                    format!("{name} has passed {budget_name}")
                } else {
                    format!("{name} is on pace to pass {budget_name}")
                },
                detail: format!(
                    "Projected {} by {last_day}, {} over. {spent} spent so far, about {} a day.",
                    usd_estimate(projected_usd),
                    usd_estimate(over_by_usd),
                    usd(daily_pace_usd),
                ),
                data: AlertData::ProjectedOverrun {
                    budget_id: budget.id,
                    spent_usd: status.spent_usd,
                    limit_usd: budget.limit_usd,
                    projected_usd,
                    over_by_usd,
                    daily_pace_usd,
                    passes_budget_on: status.passes_budget_on,
                    month_start: month.start,
                    month_end: month.end,
                },
                changed_by_user_at: Some(budget.updated_at),
            });
        }
    }
}

/// Yesterday (UTC) cost more than `multiplier` × the average of the 14 days
/// before it.
fn check_spikes(facts: &Facts, multiplier: f64, out: &mut Checked) {
    let yesterday = day_start(facts.spend.now) - DAY;
    for spend in &facts.spend.providers {
        let id = spend.provider.id;
        let key = |day: i64| format!("daily_spike:{id}:{day}");

        // The latest day a sync has seen all of. Until one has seen all of
        // yesterday, there is nothing to say about yesterday and an alert
        // about the day before stands (but not indefinitely).
        let Some(through) = spend.costs.data_through else { continue };
        let latest = day_start(through) - DAY;
        if latest < yesterday || spend.provider.cost_backfill_from.is_some() {
            if yesterday - latest <= 2 * DAY {
                out.undecided.insert(key(latest));
            }
            continue;
        }

        let day = yesterday;
        let cost_usd = spend.costs.sum(day, day + DAY);
        let Some((average_usd, average_days)) =
            spend.costs.trailing_average(day, SPIKE_AVERAGE_DAYS)
        else {
            continue;
        };
        if average_days < SPIKE_MIN_DAYS
            || !reaches(cost_usd, SPIKE_FLOOR_USD)
            || !exceeds(cost_usd, multiplier * average_usd)
        {
            continue;
        }

        let ratio = exceeds(average_usd, 0.0).then(|| cost_usd / average_usd);
        out.conditions.push(Condition {
            key: key(day),
            provider_id: Some(id),
            severity: Severity::Warning,
            title: format!(
                "{} cost {} on {}",
                provider_name(&facts.providers, id),
                usd(cost_usd),
                utc(day).format("%b %-d")
            ),
            detail: match ratio {
                Some(ratio) => format!(
                    "{ratio:.1}× the average of {} a day over the {average_days} days before.",
                    usd(average_usd)
                ),
                None => format!("There was no spending in the {average_days} days before."),
            },
            data: AlertData::DailySpike { day, cost_usd, average_usd, average_days, ratio },
            changed_by_user_at: None,
        });
    }
}

/// Plan limits and ElevenLabs credits, from the latest stored readings.
fn check_readings(facts: &Facts, settings: &AlertSettings, clock: Clock, out: &mut Checked) {
    for reading in &facts.readings {
        let is_credits = reading.limit_key == CREDITS_KEY;
        let rule = if is_credits { &settings.elevenlabs_credits } else { &settings.plan_limits };
        // `window_id` also ends windows whose reset time is unknown.
        let window_over = clock.now >= reading.resets_at.unwrap_or(reading.window_id);
        if !rule.enabled
            || window_over
            || !reaches(reading.percent_used, f64::from(rule.alert_percent))
        {
            continue;
        }

        let name = provider_name(&facts.providers, reading.provider_id);
        let used = percent(reading.percent_used);
        let resets = reading.resets_at.map(|t| format!("Resets {}.", clock.local_time(t, "at ")));
        let (key, title, detail, data) = if is_credits {
            let credits_used = reading.used.unwrap_or(0.0);
            let credits_limit = reading.quota.unwrap_or(0.0);
            let amount =
                format!("{} of {} credits used.", count(credits_used), count(credits_limit));
            (
                format!("elevenlabs_credits:{}:{}", reading.provider_id, reading.window_id),
                format!("{name} has used {used} of this period's credits"),
                match resets {
                    Some(resets) => format!("{amount} {resets}"),
                    None => amount,
                },
                AlertData::ElevenlabsCredits {
                    credits_used,
                    credits_limit,
                    percent_used: reading.percent_used,
                    alert_percent: rule.alert_percent,
                    resets_at: reading.resets_at,
                },
            )
        } else {
            (
                format!(
                    "plan_limit:{}:{}:{}",
                    reading.provider_id, reading.limit_key, reading.window_id
                ),
                format!("{name} {} is at {used}", reading.label),
                resets.unwrap_or_else(|| format!("Your alert level is {}%.", rule.alert_percent)),
                AlertData::PlanLimit {
                    limit_key: reading.limit_key.clone(),
                    limit_label: reading.label.clone(),
                    percent_used: reading.percent_used,
                    alert_percent: rule.alert_percent,
                    resets_at: reading.resets_at,
                },
            )
        };
        out.conditions.push(Condition {
            key,
            provider_id: Some(reading.provider_id),
            severity: Severity::for_percent(reading.percent_used),
            title,
            detail,
            data,
            changed_by_user_at: None,
        });
    }
}

/// A provider failed several syncs in a row, for some time. An account the
/// user has paused is not failing, it is off.
///
/// If the cause is the Claude Code program, all subscriptions fail for the same
/// reason: that is one alert.
fn check_sync_failing(facts: &Facts, failures: u32, clock: Clock, out: &mut Checked) {
    let mut program_failures = Vec::new();
    for provider in &facts.providers {
        let Some(failing_since) = provider.failing_since else { continue };
        if provider.sync_paused
            || provider.consecutive_failures < i64::from(failures)
            || clock.now - failing_since < FAILING_FOR
        {
            continue;
        }
        if is_program_failure(provider) {
            program_failures.push((failing_since, provider));
            continue;
        }
        let n = provider.consecutive_failures;
        let name = provider_name(&facts.providers, provider.id);
        let since = format!("Failing since {}.", clock.local_time(failing_since, ""));
        out.conditions.push(Condition {
            key: format!("sync_failing:{}:{failing_since}", provider.id),
            provider_id: Some(provider.id),
            severity: Severity::Warning,
            title: match n {
                1 => format!("{name} failed to sync"),
                _ => format!("{name} failed to sync {n} times in a row"),
            },
            detail: match &provider.last_error_message {
                Some(message) => format!("{message} {since}"),
                None => since,
            },
            data: AlertData::SyncFailing {
                consecutive_failures: n,
                failing_since,
                error_kind: provider.last_error_kind.clone(),
                error_message: provider.last_error_message.clone(),
            },
            changed_by_user_at: None,
        });
    }

    let Some(failing_since) = program_failures.iter().map(|(since, _)| *since).min() else {
        return;
    };
    // The one checked last knows best what is wrong now.
    let latest = program_failures.iter().map(|(_, p)| p).max_by_key(|p| p.last_sync_attempted_at);
    let since = format!("Failing since {}.", clock.local_time(failing_since, ""));
    let message = latest.and_then(|p| p.last_error_message.clone());
    out.conditions.push(Condition {
        // The subscriptions fail and recover one after the other; the alert
        // stays the same one meanwhile.
        key: facts
            .program_alert
            .clone()
            .unwrap_or_else(|| format!("{PROGRAM_FAILING}{failing_since}")),
        provider_id: None,
        severity: Severity::Warning,
        title: "Claude subscriptions cannot be checked".into(),
        detail: match &message {
            Some(message) => format!("{message} {since}"),
            None => since,
        },
        data: AlertData::SyncFailing {
            consecutive_failures: program_failures
                .iter()
                .map(|(_, p)| p.consecutive_failures)
                .max()
                .unwrap_or_default(),
            failing_since,
            error_kind: latest.and_then(|p| p.last_error_kind.clone()),
            error_message: message,
        },
        changed_by_user_at: None,
    });
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

/// Display name plus account label, e.g. `"OpenAI (Work)"`. Claude
/// subscriptions are usually named just `"Work"`; those get `"Claude (Work)"`.
fn provider_name(providers: &[ProviderRow], id: i64) -> String {
    match providers.iter().find(|p| p.id == id) {
        Some(p)
            if p.provider_type == PROVIDER_TYPE
                && !p.display_name.to_lowercase().contains("claude") =>
        {
            match &p.account_label {
                Some(label) => format!("Claude ({}, {label})", p.display_name),
                None => format!("Claude ({})", p.display_name),
            }
        }
        Some(ProviderRow { display_name, account_label: Some(label), .. }) => {
            format!("{display_name} ({label})")
        }
        Some(p) => p.display_name.clone(),
        None => "A provider".to_string(),
    }
}

/// `"$1,234"` for whole dollars, `"$1,234.50"` otherwise.
fn usd(amount: f64) -> String {
    let cents = (amount * 100.0).round() as i64;
    let sign = if cents < 0 { "-" } else { "" };
    let (whole, fraction) = (cents.unsigned_abs() / 100, cents.unsigned_abs() % 100);
    let whole = group_thousands(whole);
    if fraction == 0 {
        format!("{sign}${whole}")
    } else {
        format!("{sign}${whole}.{fraction:02}")
    }
}

/// Like `usd`, without false precision: whole dollars from $10 up.
fn usd_estimate(amount: f64) -> String {
    usd(if amount.abs() >= 10.0 { amount.round() } else { amount })
}

fn count(n: f64) -> String {
    group_thousands(n.max(0.0).round() as u64)
}

fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Whole percent. Never rounds up to 100% before 100% is reached.
fn percent(p: f64) -> String {
    let whole = if reaches(p, 100.0) { p.round() } else { p.round().min(99.0) };
    format!("{whole:.0}%")
}

// ---------------------------------------------------------------------------
// Lifecycle (pure)
// ---------------------------------------------------------------------------

/// Brings the stored alerts in line with what the rules found.
///
/// `rows` is every stored alert; the result is every alert afterwards, new
/// ones appended with `id` 0. Also returns the notifications to show now.
pub(crate) fn reconcile(
    mut rows: Vec<AlertRow>,
    checked: Checked,
    settings: &AlertSettings,
    clock: Clock,
) -> (Vec<AlertRow>, Vec<AlertNotification>) {
    let now = clock.now;
    let by_key: HashMap<String, usize> =
        rows.iter().enumerate().map(|(i, r)| (r.key.clone(), i)).collect();
    let mut holding: HashSet<String> = checked.undecided;

    for condition in checked.conditions {
        holding.insert(condition.key.clone());
        let Some(&i) = by_key.get(&condition.key) else {
            if !settings.paused {
                rows.push(AlertRow::raise(condition, now));
            }
            continue;
        };
        let row = &mut rows[i];
        if row.resolved_at.is_some() {
            if settings.paused {
                continue;
            }
            if condition.changed_by_user_at.is_some_and(|at| at > row.raised_at) {
                *row = AlertRow { id: row.id, ..AlertRow::raise(condition, now) };
                continue;
            }
            row.resolved_at = None;
        }
        row.severity = condition.severity;
        row.title = condition.title;
        row.detail = condition.detail;
        row.data = condition.data;
    }

    for row in &mut rows {
        if row.resolved_at.is_none() && !holding.contains(&row.key) {
            row.resolved_at = Some(now);
        }
    }

    let mut notifications = Vec::new();
    if !settings.paused {
        let quiet = settings.is_quiet(clock);
        for row in &mut rows {
            let is_told = row.notified_at.is_some() && row.notified_severity >= Some(row.severity);
            if is_told || row.state(now) != AlertState::Active {
                continue;
            }
            // With notifications off the alert counts as delivered, so that
            // switching them on later does not replay old alerts.
            if settings.notifications {
                if quiet {
                    continue; // stays due; sent by the first evaluation after quiet hours
                }
                notifications.push(AlertNotification {
                    title: row.title.clone(),
                    body: row.detail.clone(),
                });
            }
            row.notified_at = Some(now);
            row.notified_severity = row.notified_severity.max(Some(row.severity));
        }
    }
    (rows, notifications)
}

/// Groups rows for display.
fn group(rows: &[AlertRow], paused: bool, now: i64) -> AlertList {
    let mut list = AlertList { active: vec![], snoozed: vec![], recent: vec![], paused };
    for row in rows {
        let alert = row.to_alert(now);
        match alert.state {
            AlertState::Active => list.active.push(alert),
            AlertState::Snoozed => list.snoozed.push(alert),
            AlertState::Dismissed | AlertState::Resolved => {
                if closed_at(&alert) > now - RECENT_SECS {
                    list.recent.push(alert);
                }
            }
        }
    }
    list.active.sort_by_key(|a| (std::cmp::Reverse(a.severity), -a.raised_at, -a.id));
    list.snoozed.sort_by_key(|a| (a.snoozed_until, a.id));
    list.recent.sort_by_key(|a| (-closed_at(a), -a.id));
    list.recent.truncate(RECENT_MAX);
    list
}

/// When a dismissed or resolved alert left the user's sight.
fn closed_at(a: &Alert) -> i64 {
    match (a.dismissed_at, a.resolved_at) {
        (Some(d), Some(r)) => d.min(r),
        (d, r) => d.or(r).unwrap_or(0),
    }
}

// ---------------------------------------------------------------------------
// Storage and entry points
// ---------------------------------------------------------------------------

/// All alerts, and the ids of rows whose `data` cannot be read (written by
/// another version, or damaged).
fn load_rows(conn: &Connection) -> Result<(Vec<AlertRow>, Vec<i64>)> {
    let mut stmt = conn
        .prepare(
            "SELECT id, occurrence_key, provider_id, severity, title, detail, data,
                    raised_at, notified_at, snoozed_until, dismissed_at, resolved_at,
                    notified_severity
             FROM alerts ORDER BY id",
        )
        .context("prepare alerts")?;
    let mut rows = stmt.query([]).context("query alerts")?;
    let severity = |text: String| match text.as_str() {
        "critical" => Severity::Critical,
        _ => Severity::Warning,
    };
    let (mut out, mut unreadable) = (Vec::new(), Vec::new());
    while let Some(r) = rows.next().context("read alert row")? {
        let Ok(data) = serde_json::from_str(&r.get::<_, String>(6)?) else {
            unreadable.push(r.get(0)?);
            continue;
        };
        out.push(AlertRow {
            id: r.get(0)?,
            key: r.get(1)?,
            provider_id: r.get(2)?,
            severity: severity(r.get(3)?),
            title: r.get(4)?,
            detail: r.get(5)?,
            data,
            raised_at: r.get(7)?,
            notified_at: r.get(8)?,
            snoozed_until: r.get(9)?,
            dismissed_at: r.get(10)?,
            resolved_at: r.get(11)?,
            notified_severity: r.get::<_, Option<String>>(12)?.map(severity),
        });
    }
    Ok((out, unreadable))
}

/// Inserts a new row (setting its `id`) or updates an existing one.
fn save_row(conn: &Connection, row: &mut AlertRow) -> Result<()> {
    let data = serde_json::to_string(&row.data).context("serialise alert data")?;
    conn.execute(
        "INSERT INTO alerts
             (id, occurrence_key, provider_id, severity, title, detail, data,
              raised_at, notified_at, snoozed_until, dismissed_at, resolved_at,
              notified_severity)
         VALUES (NULLIF(?1, 0), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT (id) DO UPDATE SET
             severity = excluded.severity, title = excluded.title,
             detail = excluded.detail, data = excluded.data,
             raised_at = excluded.raised_at, notified_at = excluded.notified_at,
             snoozed_until = excluded.snoozed_until,
             dismissed_at = excluded.dismissed_at, resolved_at = excluded.resolved_at,
             notified_severity = excluded.notified_severity",
        params![
            row.id,
            row.key,
            row.provider_id,
            row.severity.as_str(),
            row.title,
            row.detail,
            data,
            row.raised_at,
            row.notified_at,
            row.snoozed_until,
            row.dismissed_at,
            row.resolved_at,
            row.notified_severity.map(Severity::as_str),
        ],
    )
    .context("save alert")?;
    if row.id == 0 {
        row.id = conn.last_insert_rowid();
    }
    Ok(())
}

/// Checks all rules and updates the stored alerts, in one transaction.
///
/// Call after anything that can change the outcome: a finished sync, a new
/// usage reading, a change to a budget, a setting or a provider, and at
/// startup. Returns the alerts and the notifications to show; see
/// [`Evaluation`].
pub fn evaluate(db: &Database, clock: Clock) -> Result<Evaluation> {
    db.with_transaction(|tx| {
        let settings = get_alert_settings(tx)?;
        tx.execute(
            "DELETE FROM alerts WHERE resolved_at < ?1",
            [clock.now - KEEP_RESOLVED_SECS],
        )
        .context("prune resolved alerts")?;
        let (before, unreadable) = load_rows(tx)?;
        // If its condition still holds, the alert is raised anew.
        for id in unreadable {
            tracing::warn!(id, "removing an alert that cannot be read");
            tx.execute("DELETE FROM alerts WHERE id = ?1", [id])
                .context("remove unreadable alert")?;
        }

        let facts = Facts {
            spend: load_spend(tx, clock.now)?,
            budgets: list_budgets(tx)?,
            providers: crud::list_providers(tx)?,
            readings: list_readings(tx)?,
            program_alert: before
                .iter()
                .find(|r| r.resolved_at.is_none() && r.key.starts_with(PROGRAM_FAILING))
                .map(|r| r.key.clone()),
        };
        let checked = check_rules(&facts, &settings, clock);
        let (mut rows, notifications) = reconcile(before.clone(), checked, &settings, clock);
        for (i, row) in rows.iter_mut().enumerate() {
            if before.get(i) != Some(row) {
                save_row(tx, row)?;
            }
        }

        let alerts = group(&rows, settings.paused, clock.now);
        let badge_count =
            if settings.tray_badge && !settings.paused { alerts.active.len() } else { 0 };
        Ok(Evaluation { alerts, notifications, badge_count })
    })
}

/// Reads the alerts without evaluating the rules.
pub fn list_alerts(conn: &Connection, now: i64) -> Result<AlertList> {
    let settings = get_alert_settings(conn)?;
    Ok(group(&load_rows(conn)?.0, settings.paused, now))
}

/// Dismisses an alert: hidden for the rest of its occurrence, even while the
/// condition still holds. No effect on an alert that has already resolved.
pub fn dismiss_alert(conn: &Connection, id: i64, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE alerts SET dismissed_at = ?2
         WHERE id = ?1 AND dismissed_at IS NULL AND resolved_at IS NULL",
        [id, now],
    )
    .context("dismiss alert")?;
    ensure_exists(conn, id)
}

/// Snoozes an alert for [`SNOOZE_SECS`]. If its condition still holds after
/// that, it is active again and notified again. No effect on an alert that is
/// already dismissed or resolved.
pub fn snooze_alert(conn: &Connection, id: i64, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE alerts SET snoozed_until = ?2, notified_at = NULL
         WHERE id = ?1 AND dismissed_at IS NULL AND resolved_at IS NULL",
        [id, now + SNOOZE_SECS],
    )
    .context("snooze alert")?;
    ensure_exists(conn, id)
}

fn ensure_exists(conn: &Connection, id: i64) -> Result<()> {
    let exists: bool = conn
        .query_row("SELECT COUNT(*) > 0 FROM alerts WHERE id = ?1", [id], |r| r.get(0))
        .context("find alert")?;
    if !exists {
        bail!("This alert no longer exists.");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budgets::fixtures::{add_provider, set_cost, set_steady_cost, synced, NOW};
    use crate::budgets::{delete_budget, set_budget, UtcMonth};
    use crate::crud::SyncFailure;

    const HOUR: i64 = 3600;
    /// Dec 22 2026, the last complete day at `NOW` (Dec 23, 12:00 UTC).
    const YESTERDAY: i64 = NOW - 36 * HOUR;

    /// UTC as local time, so clock times in assertions are UTC.
    fn at(now: i64) -> Clock {
        Clock { now, utc_offset_secs: 0 }
    }

    fn eval(db: &Database, now: i64) -> Evaluation {
        evaluate(db, at(now)).unwrap()
    }

    fn change_settings(db: &Database, f: impl FnOnce(&mut AlertSettings)) {
        db.with_conn(|c| {
            let mut s = get_alert_settings(c)?;
            f(&mut s);
            set_alert_settings(c, &s)
        })
        .unwrap();
    }

    fn budget(db: &Database, provider: Option<i64>, limit: f64, percent: u8, now: i64) {
        db.with_conn(|c| set_budget(c, provider, limit, Some(percent), now)).unwrap();
    }

    fn fail_sync(db: &Database, id: i64, at: i64) {
        let failure = SyncFailure {
            kind: "auth".into(),
            message: "The provider rejected this key.".into(),
            detail: "401".into(),
        };
        db.with_conn(|c| crud::record_sync_failure(c, id, at, &failure)).unwrap();
    }

    fn session(db: &Database, id: i64, percent: f64, resets_at: Option<i64>, now: i64) {
        let reading = PlanLimitReading {
            limit_key: SESSION_LIMIT.into(),
            label: "session".into(),
            percent_used: percent,
            resets_at,
        };
        db.with_conn(|c| record_plan_usage(c, id, &[reading], now)).unwrap();
    }

    fn titles(list: &[Alert]) -> Vec<&str> {
        list.iter().map(|a| a.title.as_str()).collect()
    }

    /// OpenAI at $10 a day for 40 days: $220 in December so far, $305 projected.
    fn openai() -> (Database, i64) {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        set_steady_cost(&db, id, NOW, 40, 10.0);
        synced(&db, id, NOW);
        (db, id)
    }

    // -- first run --------------------------------------------------------------

    #[test]
    fn an_empty_database_raises_nothing() {
        let db = Database::open_in_memory().unwrap();
        let e = eval(&db, NOW);
        assert!(e.alerts.active.is_empty() && e.alerts.recent.is_empty());
        assert!(e.notifications.is_empty());
        assert_eq!(e.badge_count, 0);
    }

    #[test]
    fn first_run_on_months_of_history_does_not_flood() {
        let db = Database::open_in_memory().unwrap();
        for name in ["OpenAI", "Second"] {
            let id = add_provider(&db, "openai", name);
            // Spiky history: every 5th day costs 10x. Yesterday was normal.
            for n in 1..=90 {
                let usd = if n % 5 == 0 { 100.0 } else { 10.0 };
                set_cost(&db, id, day_start(NOW) - n * DAY, usd);
            }
            synced(&db, id, NOW);
        }
        let e = eval(&db, NOW);
        assert!(e.alerts.active.is_empty(), "{:?}", titles(&e.alerts.active));

        // A spike yesterday is reported once, past ones never.
        set_cost(&db, 1, YESTERDAY, 300.0);
        assert_eq!(eval(&db, NOW).notifications.len(), 1);
        assert_eq!(eval(&db, NOW).notifications.len(), 0);
    }

    // -- budget threshold ---------------------------------------------------------

    #[test]
    fn budget_threshold_raises_once_and_describes_itself() {
        let (db, id) = openai();
        budget(&db, Some(id), 275.0, 80, NOW - 1); // exactly 80%
        let e = eval(&db, NOW);
        assert_eq!(e.alerts.active.len(), 1, "no separate overrun alert for the same budget");
        let a = &e.alerts.active[0];
        assert_eq!(a.title, "OpenAI is at 80% of its $275 December budget");
        assert_eq!(a.detail, "$220 of $275 spent. Projected $305 by Dec 31.");
        assert_eq!((a.severity, a.provider_id, a.raised_at), (Severity::Warning, Some(id), NOW));
        assert_eq!(e.notifications.len(), 1);
        assert_eq!(e.notifications[0].title, a.title);
        assert_eq!(e.badge_count, 1);

        let again = eval(&db, NOW + 900);
        assert_eq!(again.alerts, e.alerts, "evaluating again changes nothing");
        assert!(again.notifications.is_empty());

        // More spend updates the alert in place, without another notification.
        set_cost(&db, id, day_start(NOW), 60.0);
        let more = eval(&db, NOW + 1800);
        assert_eq!(more.alerts.active.len(), 1);
        let b = &more.alerts.active[0];
        assert_eq!(b.title, "OpenAI has used 102% of its $275 December budget");
        assert_eq!((b.id, b.raised_at, b.severity), (a.id, NOW, Severity::Critical));
        // Reaching the limit itself is worth a second notification, but one.
        assert_eq!(more.notifications.len(), 1);
        assert_eq!(more.notifications[0].title, b.title);
        assert!(eval(&db, NOW + 2700).notifications.is_empty());
        set_cost(&db, id, day_start(NOW), 40.0);
        assert_eq!(eval(&db, NOW + 3600).alerts.active[0].severity, Severity::Warning);
        set_cost(&db, id, day_start(NOW), 60.0);
        assert!(eval(&db, NOW + 4500).notifications.is_empty(), "already told");
    }

    #[test]
    fn a_dismissed_or_snoozed_alert_that_becomes_critical() {
        let (db, id) = claude();
        let reset = Some(NOW + 100 * HOUR);
        session(&db, id, 85.0, reset, NOW);
        let alert = eval(&db, NOW).alerts.active[0].id;
        db.with_conn(|c| snooze_alert(c, alert, NOW)).unwrap();
        session(&db, id, 100.0, reset, NOW + HOUR);
        assert!(eval(&db, NOW + HOUR).notifications.is_empty(), "not while snoozed");
        assert_eq!(eval(&db, NOW + SNOOZE_SECS).notifications.len(), 1, "one, not two");
        assert!(eval(&db, NOW + SNOOZE_SECS + 1).notifications.is_empty());

        let (db, id) = claude();
        session(&db, id, 85.0, reset, NOW);
        let alert = eval(&db, NOW).alerts.active[0].id;
        db.with_conn(|c| dismiss_alert(c, alert, NOW)).unwrap();
        session(&db, id, 100.0, reset, NOW + HOUR);
        assert!(eval(&db, NOW + HOUR).notifications.is_empty());

        // Critical from the start: told once.
        let (db, id) = claude();
        session(&db, id, 100.0, reset, NOW);
        assert_eq!(eval(&db, NOW).notifications.len(), 1);
        assert!(eval(&db, NOW + 1).notifications.is_empty());
    }

    #[test]
    fn just_below_the_threshold_nothing_is_raised() {
        let (db, id) = openai();
        change_settings(&db, |s| s.projected_overrun.enabled = false);
        budget(&db, Some(id), 275.1, 80, NOW);
        assert!(eval(&db, NOW).alerts.active.is_empty());
    }

    #[test]
    fn raising_the_budget_resolves_and_reaching_the_new_one_alerts_again() {
        let (db, id) = openai();
        budget(&db, Some(id), 250.0, 80, NOW - 1);
        let first = eval(&db, NOW).alerts.active[0].id;
        db.with_conn(|c| dismiss_alert(c, first, NOW + 1)).unwrap();
        assert!(eval(&db, NOW + 1).alerts.active.is_empty());

        budget(&db, Some(id), 1000.0, 80, NOW + 60);
        let e = eval(&db, NOW + 60);
        assert!(e.alerts.active.is_empty());
        assert_eq!(e.alerts.recent.len(), 1);

        // The new budget is a new promise: dismissing the old alert does not
        // silence it.
        set_cost(&db, id, day_start(NOW), 700.0);
        let e = eval(&db, NOW + 120);
        assert_eq!(titles(&e.alerts.active), ["OpenAI is at 92% of its $1,000 December budget"]);
        assert_eq!(e.notifications.len(), 1);
        assert_eq!(e.alerts.active[0].raised_at, NOW + 120);
        assert!(e.alerts.active[0].dismissed_at.is_none());
    }

    #[test]
    fn a_new_month_resolves_the_old_alert_and_can_raise_a_new_one() {
        let (db, id) = openai();
        change_settings(&db, |s| s.daily_spike.enabled = false);
        budget(&db, Some(id), 250.0, 80, NOW - 1);
        eval(&db, NOW);

        let january = UtcMonth::containing(NOW).end;
        let e = eval(&db, january);
        assert!(e.alerts.active.is_empty());
        assert_eq!(e.alerts.recent[0].state, AlertState::Resolved);

        set_cost(&db, id, january, 230.0);
        synced(&db, id, january + HOUR);
        let e = eval(&db, january + HOUR);
        assert_eq!(titles(&e.alerts.active), ["OpenAI is at 92% of its $250 January budget"]);
        assert_eq!(e.notifications.len(), 1);
    }

    #[test]
    fn deleting_the_budget_resolves_its_alert() {
        let (db, id) = openai();
        budget(&db, Some(id), 250.0, 80, NOW);
        eval(&db, NOW);
        db.with_conn(|c| delete_budget(c, Some(id))).unwrap();
        assert!(eval(&db, NOW).alerts.active.is_empty());
    }

    #[test]
    fn the_overall_budget_ignores_providers_excluded_from_totals() {
        let (db, _) = openai();
        let other = add_provider(&db, "anthropic", "Anthropic");
        set_steady_cost(&db, other, NOW, 40, 10.0);
        synced(&db, other, NOW);
        budget(&db, None, 500.0, 80, NOW - 1);
        let e = eval(&db, NOW);
        assert_eq!(titles(&e.alerts.active), ["API spending is at 88% of your $500 December budget"]);
        assert_eq!(e.alerts.active[0].provider_id, None);

        let include = |on: bool| {
            let update = crud::ProviderUpdate { include_in_totals: Some(on), ..Default::default() };
            db.with_conn(|c| crud::update_provider(c, other, &update)).unwrap();
        };
        include(false);
        assert!(eval(&db, NOW + 1).alerts.active.is_empty());

        // The excluded account still answers to a budget of its own.
        budget(&db, Some(other), 250.0, 80, NOW + 1);
        assert_eq!(eval(&db, NOW + 2).alerts.active[0].provider_id, Some(other));
    }

    // -- projected overrun ----------------------------------------------------------

    #[test]
    fn projected_overrun_raises_and_gives_way_to_the_threshold_alert() {
        let (db, id) = openai();
        budget(&db, Some(id), 300.0, 80, NOW - 1); // 73% used, $305 projected
        let e = eval(&db, NOW);
        assert_eq!(titles(&e.alerts.active), ["OpenAI is on pace to pass its $300 December budget"]);
        assert_eq!(
            e.alerts.active[0].detail,
            "Projected $305 by Dec 31, $5 over. $220 spent so far, about $10 a day."
        );
        assert_eq!(e.notifications.len(), 1);
        assert!(eval(&db, NOW + 1).notifications.is_empty());

        set_cost(&db, id, day_start(NOW), 20.0);
        let e = eval(&db, NOW + 2);
        assert_eq!(titles(&e.alerts.active), ["OpenAI is at 80% of its $300 December budget"]);
        assert_eq!(e.notifications.len(), 1);
    }

    #[test]
    fn a_projection_hovering_around_the_budget_notifies_once() {
        let (db, id) = openai();
        budget(&db, Some(id), 300.0, 80, NOW - 1);
        assert_eq!(eval(&db, NOW).notifications.len(), 1);
        set_cost(&db, id, YESTERDAY, 2.0); // projection drops below the budget
        assert!(eval(&db, NOW + 1).alerts.active.is_empty());
        set_cost(&db, id, YESTERDAY, 10.0);
        let e = eval(&db, NOW + 2);
        assert_eq!(e.alerts.active.len(), 1, "the alert is back");
        assert!(e.notifications.is_empty(), "but silently");
        assert_eq!(e.alerts.active[0].raised_at, NOW);
    }

    #[test]
    fn projected_overrun_waits_for_the_fourth_of_the_month() {
        let (db, id) = openai();
        change_settings(&db, |s| s.daily_spike.enabled = false);
        let january = UtcMonth::containing(NOW).end;
        set_steady_cost(&db, id, january + 4 * DAY, 40, 10.0);
        budget(&db, Some(id), 200.0, 80, NOW - DAY);
        for day in 0..3 {
            synced(&db, id, january + day * DAY + HOUR);
            assert!(eval(&db, january + day * DAY + HOUR).alerts.active.is_empty(), "day {day}");
        }
        synced(&db, id, january + 3 * DAY);
        assert_eq!(eval(&db, january + 3 * DAY).alerts.active.len(), 1);
    }

    #[test]
    fn missing_data_neither_raises_nor_resolves_an_overrun() {
        let (db, id) = openai();
        budget(&db, Some(id), 300.0, 80, NOW - 1);
        eval(&db, NOW);
        // No sync for four days: too old to project from.
        let e = eval(&db, NOW + 4 * DAY);
        assert_eq!(e.alerts.active.len(), 1, "unknown is not the same as resolved");

        let (db, id) = openai();
        budget(&db, Some(id), 300.0, 80, NOW - 1);
        assert!(eval(&db, NOW + 4 * DAY).alerts.active.is_empty());
    }

    // -- daily spike ----------------------------------------------------------------

    #[test]
    fn spike_raises_once_per_day_and_resolves_the_next() {
        let (db, id) = openai();
        assert!(eval(&db, NOW).alerts.active.is_empty());
        set_cost(&db, id, YESTERDAY, 31.0);
        let e = eval(&db, NOW);
        assert_eq!(titles(&e.alerts.active), ["OpenAI cost $31 on Dec 22"]);
        assert_eq!(
            e.alerts.active[0].detail,
            "3.1× the average of $10 a day over the 14 days before."
        );
        assert_eq!(e.notifications.len(), 1);
        assert!(eval(&db, NOW + HOUR).notifications.is_empty());

        // Next day, before the first sync has seen all of Dec 23: unchanged.
        let tomorrow = NOW + DAY;
        assert_eq!(eval(&db, tomorrow).alerts.active.len(), 1);
        // Dec 23 turns out normal: resolved.
        set_cost(&db, id, day_start(NOW), 10.0);
        synced(&db, id, tomorrow);
        assert!(eval(&db, tomorrow).alerts.active.is_empty());
        // Another spike is a new alert.
        set_cost(&db, id, day_start(NOW), 50.0);
        assert_eq!(eval(&db, tomorrow).notifications.len(), 1);
    }

    #[test]
    fn spike_threshold_floor_and_minimum_history() {
        // Exactly 2x is not more than 2x.
        let (db, id) = openai();
        set_cost(&db, id, YESTERDAY, 20.0);
        assert!(eval(&db, NOW).alerts.active.is_empty());
        change_settings(&db, |s| s.daily_spike.multiplier = 1.5);
        assert_eq!(eval(&db, NOW).alerts.active.len(), 1);

        // Cents never spike.
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        set_steady_cost(&db, id, NOW, 30, 0.05);
        set_cost(&db, id, YESTERDAY, 0.90);
        synced(&db, id, NOW);
        assert!(eval(&db, NOW).alerts.active.is_empty());

        // Six days of history before yesterday are not enough, seven are.
        for (days, expected) in [(7, 0), (8, 1)] {
            let db = Database::open_in_memory().unwrap();
            let id = add_provider(&db, "openai", "OpenAI");
            set_steady_cost(&db, id, NOW, days, 10.0);
            set_cost(&db, id, YESTERDAY, 90.0);
            synced(&db, id, NOW);
            assert_eq!(eval(&db, NOW).alerts.active.len(), expected, "{days} days");
        }

        // Spending out of nowhere has no ratio.
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        set_cost(&db, id, day_start(NOW) - 40 * DAY, 1.0);
        set_cost(&db, id, YESTERDAY, 5.0);
        synced(&db, id, NOW);
        let e = eval(&db, NOW);
        assert_eq!(e.alerts.active[0].detail, "There was no spending in the 14 days before.");
    }

    // -- plan limits and credits -------------------------------------------------------

    fn claude() -> (Database, i64) {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "claude_code", "Claude");
        (db, id)
    }

    #[test]
    fn plan_limit_raises_once_per_window() {
        let (db, id) = claude();
        let reset = NOW + 100 * 60;
        session(&db, id, 79.9, Some(reset), NOW);
        assert!(eval(&db, NOW).alerts.active.is_empty());

        session(&db, id, 80.0, Some(reset), NOW + 60);
        let e = eval(&db, NOW + 60);
        assert_eq!(titles(&e.alerts.active), ["Claude session is at 80%"]);
        assert_eq!(e.alerts.active[0].detail, "Resets at 1:40 PM.");
        assert_eq!(e.notifications.len(), 1);

        // Jitter in the reported reset time is not a new window.
        for (i, jitter) in [-1, 1, 2].into_iter().enumerate() {
            let now = NOW + 120 + i as i64;
            session(&db, id, 86.0, Some(reset + jitter), now);
            let e = eval(&db, now);
            assert_eq!(titles(&e.alerts.active), ["Claude session is at 86%"]);
            assert!(e.notifications.is_empty());
        }

        // The window ends: resolved without a new reading.
        assert!(eval(&db, reset + 2).alerts.active.is_empty());

        // The next window can alert again.
        session(&db, id, 95.0, Some(reset + 5 * HOUR), reset + HOUR);
        assert_eq!(eval(&db, reset + HOUR).notifications.len(), 1);
    }

    #[test]
    fn a_sliding_or_missing_reset_time_does_not_repeat_the_alert() {
        let (db, id) = claude();
        let mut sent = 0;
        for i in 0..20 {
            let now = NOW + i * HOUR;
            session(&db, id, 90.0, Some(now + 7 * DAY), now);
            sent += eval(&db, now).notifications.len();
        }
        assert_eq!(sent, 1);

        let (db, id) = claude();
        let mut sent = 0;
        for i in 0..11 {
            session(&db, id, 90.0, None, NOW + i * HOUR);
            sent += eval(&db, NOW + i * HOUR).notifications.len();
        }
        assert_eq!(sent, 1);
    }

    #[test]
    fn a_reset_time_after_a_reading_without_one_starts_a_window() {
        let (db, id) = claude();
        session(&db, id, 90.0, None, NOW);
        let first = eval(&db, NOW).alerts.active[0].id;
        db.with_conn(|c| dismiss_alert(c, first, NOW)).unwrap();

        // The next session is not hidden behind the dismissed alert.
        let reset = NOW + 5 * HOUR;
        session(&db, id, 85.0, Some(reset), NOW + HOUR);
        let e = eval(&db, NOW + HOUR);
        assert_eq!((e.alerts.active.len(), e.notifications.len()), (1, 1));
        assert_ne!(e.alerts.active[0].id, first);
    }

    #[test]
    fn a_window_with_a_reset_time_outlasts_readings_without_one() {
        let (db, id) = claude();
        let reset = NOW + 4 * DAY; // well past the next UTC midnight
        let mut sent = 0;
        for hour in 0..4 * 24 {
            let now = NOW + hour * HOUR;
            // Known at first and now and then.
            let known = Some(reset + hour % 3).filter(|_| hour % 7 == 0);
            session(&db, id, 90.0, known, now);
            let e = eval(&db, now);
            assert_eq!(e.alerts.active.len(), 1);
            sent += e.notifications.len();
        }
        assert_eq!(sent, 1);
        // Over is over: from then on each day counts.
        session(&db, id, 90.0, None, reset + HOUR);
        assert_eq!(eval(&db, reset + HOUR).notifications.len(), 1);
    }

    #[test]
    fn windows_of_mixed_readings() {
        let midnight = day_start(NOW) + DAY;
        let (reset, later) = (NOW + 30 * HOUR, NOW + 60 * HOUR);
        for (previous, resets_at, expected) in [
            (None, None, (None, midnight)),
            (None, Some(reset), (Some(reset), reset)),
            (Some((None, midnight)), None, (None, midnight)),
            (Some((None, midnight)), Some(reset), (Some(reset), reset)),
            (Some((None, midnight - DAY)), None, (None, midnight)),
            (Some((Some(reset), reset)), None, (Some(reset), reset)),
            // A reset time that had moved along, and jitter around the end.
            (Some((Some(later), reset)), None, (Some(later), reset)),
            (Some((Some(later), NOW - HOUR)), None, (Some(later), later)),
            (Some((Some(NOW - 1), NOW + 1)), None, (Some(NOW + 1), NOW + 1)),
            (Some((Some(NOW), NOW)), None, (None, midnight)),
        ] {
            let found = identify_window(previous, resets_at, NOW);
            assert_eq!(found, expected, "{previous:?} then {resets_at:?}");
        }
    }

    #[test]
    fn plan_limit_follows_threshold_changes_without_a_new_reading() {
        let (db, id) = claude();
        session(&db, id, 75.0, Some(NOW + 4 * HOUR), NOW);
        assert!(eval(&db, NOW).alerts.active.is_empty());
        change_settings(&db, |s| s.plan_limits.alert_percent = 70);
        assert_eq!(eval(&db, NOW).alerts.active.len(), 1);
        change_settings(&db, |s| s.plan_limits.enabled = false);
        assert!(eval(&db, NOW).alerts.active.is_empty());
    }

    #[test]
    fn several_limits_and_accounts_alert_separately() {
        let (db, id) = claude();
        let update = crud::ProviderUpdate {
            account_label: Some(Some("Work".into())),
            ..Default::default()
        };
        db.with_conn(|c| crud::update_provider(c, id, &update)).unwrap();
        let limit = |key: &str, label: &str, percent_used, hours| PlanLimitReading {
            limit_key: key.into(),
            label: label.into(),
            percent_used,
            resets_at: Some(NOW + hours * HOUR),
        };
        let limits =
            [limit(SESSION_LIMIT, "session", 85.0, 2), limit(WEEKLY_LIMIT, "weekly usage", 100.0, 90)];
        db.with_conn(|c| record_plan_usage(c, id, &limits, NOW)).unwrap();
        let e = eval(&db, NOW);
        assert_eq!(
            titles(&e.alerts.active),
            ["Claude (Work) weekly usage is at 100%", "Claude (Work) session is at 85%"],
            "critical first"
        );
        assert_eq!(e.alerts.active[0].detail, "Resets Dec 27 at 6:00 AM.");
    }

    #[test]
    fn credits_alert_only_when_switched_on() {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "elevenlabs", "ElevenLabs");
        let read = |used, limit| {
            db.with_conn(|c| record_credit_usage(c, id, used, limit, Some(NOW + 12 * DAY), NOW))
                .unwrap()
        };
        read(8_500, 10_000);
        assert!(eval(&db, NOW).alerts.active.is_empty(), "off by default");
        change_settings(&db, |s| s.elevenlabs_credits.enabled = true);
        let e = eval(&db, NOW);
        assert_eq!(titles(&e.alerts.active), ["ElevenLabs has used 85% of this period's credits"]);
        assert_eq!(
            e.alerts.active[0].detail,
            "8,500 of 10,000 credits used. Resets Jan 4 at 12:00 PM."
        );
        // A plan without included credits has nothing to measure against.
        read(8_500, 0);
        assert!(eval(&db, NOW).alerts.active.is_empty());
    }

    // -- sync failing --------------------------------------------------------------------

    #[test]
    fn sync_failing_raises_once_per_streak() {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        fail_sync(&db, id, NOW - 3 * HOUR);
        fail_sync(&db, id, NOW - 2 * HOUR);
        assert!(eval(&db, NOW).alerts.active.is_empty());
        fail_sync(&db, id, NOW - HOUR);
        let e = eval(&db, NOW);
        assert_eq!(titles(&e.alerts.active), ["OpenAI failed to sync 3 times in a row"]);
        assert_eq!(
            e.alerts.active[0].detail,
            "The provider rejected this key. Failing since 9:00 AM."
        );
        assert_eq!(e.notifications.len(), 1);

        fail_sync(&db, id, NOW);
        let e = eval(&db, NOW);
        assert_eq!(titles(&e.alerts.active), ["OpenAI failed to sync 4 times in a row"]);
        assert!(e.notifications.is_empty());

        synced(&db, id, NOW + HOUR);
        assert!(eval(&db, NOW + HOUR).alerts.active.is_empty());
        for n in 2..=4 {
            fail_sync(&db, id, NOW + n * HOUR);
        }
        assert_eq!(eval(&db, NOW + 4 * HOUR).notifications.len(), 1, "a new streak");
    }

    #[test]
    fn failing_for_less_than_half_an_hour_is_no_alert() {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        for n in 0..6 {
            fail_sync(&db, id, NOW + n * 5 * 60);
        }
        assert!(eval(&db, NOW + 30 * 60 - 1).alerts.active.is_empty());
        assert_eq!(eval(&db, NOW + 30 * 60).notifications.len(), 1);
    }

    #[test]
    fn a_problem_with_claude_code_is_one_alert() {
        let db = Database::open_in_memory().unwrap();
        let ids = ["Personal", "Work", "Team"].map(|n| add_provider(&db, "claude_code", n));
        let fail = |id, kind: &str, at| {
            let failure = SyncFailure {
                kind: kind.into(),
                message: format!("A {kind} problem."),
                detail: String::new(),
            };
            db.with_conn(|c| crud::record_sync_failure(c, id, at, &failure)).unwrap();
        };
        for n in 0..4 {
            for (i, id) in ids.iter().enumerate() {
                // One of them has a problem of its own.
                let kind = if i == 2 { "auth" } else { "program" };
                fail(*id, kind, NOW + n * 600 + i as i64);
            }
        }
        let now = NOW + FAILING_FOR + 60;
        let e = eval(&db, now);
        let mut found = titles(&e.alerts.active);
        found.sort_unstable();
        assert_eq!(
            found,
            ["Claude (Team) failed to sync 4 times in a row", "Claude subscriptions cannot be checked"]
        );
        assert_eq!(e.notifications.len(), 2);
        let alert = e.alerts.active.iter().find(|a| a.provider_id.is_none()).unwrap();
        assert_eq!(alert.detail, "A program problem. Failing since 12:00 PM.");

        // It stays the same alert while they recover one after the other.
        synced(&db, ids[0], now);
        let e = eval(&db, now + 60);
        assert!(e.alerts.active.iter().any(|a| a.id == alert.id));
        assert!(e.notifications.is_empty());
        synced(&db, ids[1], now + 120);
        assert_eq!(eval(&db, now + 120).alerts.active.len(), 1);

        // The next outage is a new one.
        for n in 0..4 {
            fail(ids[1], "program", now + HOUR + n * 600);
        }
        assert_eq!(eval(&db, now + 2 * HOUR).notifications.len(), 1);
    }

    #[test]
    fn a_paused_account_is_not_failing() {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        for n in 0..3 {
            fail_sync(&db, id, NOW - HOUR + n);
        }
        assert_eq!(eval(&db, NOW).alerts.active.len(), 1);
        let update = crud::ProviderUpdate { sync_paused: Some(true), ..Default::default() };
        db.with_conn(|c| crud::update_provider(c, id, &update)).unwrap();
        assert!(eval(&db, NOW).alerts.active.is_empty());
    }

    // -- dismiss, snooze -------------------------------------------------------------------

    fn failing() -> (Database, i64) {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        for n in 1..=3 {
            fail_sync(&db, id, NOW - n * HOUR);
        }
        let alert = eval(&db, NOW).alerts.active[0].id;
        (db, alert)
    }

    #[test]
    fn a_dismissed_alert_stays_away_for_its_occurrence() {
        let (db, alert) = failing();
        db.with_conn(|c| dismiss_alert(c, alert, NOW)).unwrap();
        for i in 0..5 {
            fail_sync(&db, 1, NOW + i * DAY);
            let e = eval(&db, NOW + i * DAY);
            assert!(e.alerts.active.is_empty() && e.notifications.is_empty());
            assert_eq!(e.badge_count, 0);
            assert_eq!(e.alerts.recent[0].state, AlertState::Dismissed);
        }
    }

    #[test]
    fn a_snoozed_alert_returns_after_a_day_if_still_true() {
        let (db, alert) = failing();
        db.with_conn(|c| snooze_alert(c, alert, NOW)).unwrap();
        for now in [NOW, NOW + SNOOZE_SECS - 1] {
            let e = eval(&db, now);
            assert!(e.alerts.active.is_empty() && e.notifications.is_empty());
            assert_eq!(e.badge_count, 0);
            assert_eq!(e.alerts.snoozed[0].snoozed_until, Some(NOW + SNOOZE_SECS));
        }
        let e = eval(&db, NOW + SNOOZE_SECS);
        assert_eq!(e.alerts.active.len(), 1);
        assert_eq!(e.alerts.active[0].snoozed_until, None);
        assert_eq!(e.notifications.len(), 1, "it returns audibly");
        assert!(eval(&db, NOW + SNOOZE_SECS + 1).notifications.is_empty());

        // Cleared while snoozed: it never comes back.
        let (db, alert) = failing();
        db.with_conn(|c| snooze_alert(c, alert, NOW)).unwrap();
        synced(&db, 1, NOW + HOUR);
        eval(&db, NOW + HOUR);
        let e = eval(&db, NOW + SNOOZE_SECS);
        assert!(e.alerts.active.is_empty() && e.notifications.is_empty());
    }

    #[test]
    fn acting_on_a_missing_or_closed_alert() {
        let (db, alert) = failing();
        db.with_conn(|c| {
            assert!(dismiss_alert(c, 999, NOW).is_err());
            assert!(snooze_alert(c, 999, NOW).is_err());
            dismiss_alert(c, alert, NOW)?;
            // Snoozing cannot revive a dismissed alert.
            snooze_alert(c, alert, NOW)?;
            dismiss_alert(c, alert, NOW + 5)?;
            let list = list_alerts(c, NOW)?;
            assert_eq!(list.recent[0].dismissed_at, Some(NOW));
            Ok(())
        })
        .unwrap();
    }

    // -- delivery -----------------------------------------------------------------------------

    #[test]
    fn quiet_hours_hold_notifications_until_they_end() {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        // 22:00-07:00, evaluated from 23:00 on.
        change_settings(&db, |s| s.quiet_hours.enabled = true);
        let night = NOW + 11 * HOUR;
        for n in 1..=3 {
            fail_sync(&db, id, night - n * HOUR);
        }
        for now in [night, night + 2 * HOUR, night + 8 * HOUR - 1] {
            let e = eval(&db, now);
            assert_eq!(e.alerts.active.len(), 1, "visible in the app");
            assert_eq!(e.badge_count, 1);
            assert!(e.notifications.is_empty());
        }
        assert_eq!(eval(&db, night + 8 * HOUR).notifications.len(), 1);
        assert!(eval(&db, night + 9 * HOUR).notifications.is_empty());
    }

    #[test]
    fn an_alert_that_clears_during_quiet_hours_is_never_notified() {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        change_settings(&db, |s| s.quiet_hours.enabled = true);
        let night = NOW + 11 * HOUR;
        for n in 1..=3 {
            fail_sync(&db, id, night - n * HOUR);
        }
        eval(&db, night);
        synced(&db, id, night + HOUR);
        eval(&db, night + HOUR);
        assert!(eval(&db, night + 9 * HOUR).notifications.is_empty());
    }

    #[test]
    fn quiet_hours_use_local_time_and_cross_midnight() {
        let (start, end) = (22 * 60, 7 * 60);
        for (minute, quiet) in
            [(21 * 60 + 59, false), (22 * 60, true), (0, true), (7 * 60 - 1, true), (7 * 60, false)]
        {
            assert_eq!(in_quiet_hours(minute, start, end), quiet, "{minute}");
        }
        assert!(in_quiet_hours(13 * 60, 12 * 60, 14 * 60));
        assert!(!in_quiet_hours(14 * 60, 12 * 60, 14 * 60));
        assert!(!in_quiet_hours(600, 600, 600));

        let mut s = AlertSettings::default();
        s.quiet_hours.enabled = true;
        // 12:00 UTC is 23:00 at UTC+11 and 04:00 at UTC-8.
        assert!(!s.is_quiet(at(NOW)));
        assert!(s.is_quiet(Clock { now: NOW, utc_offset_secs: 11 * 3600 }));
        assert!(s.is_quiet(Clock { now: NOW, utc_offset_secs: -8 * 3600 }));
    }

    #[test]
    fn notifications_switched_off_are_not_replayed_later() {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        change_settings(&db, |s| s.notifications = false);
        for n in 1..=3 {
            fail_sync(&db, id, NOW - n * HOUR);
        }
        let e = eval(&db, NOW);
        assert_eq!((e.notifications.len(), e.badge_count), (0, 1));
        change_settings(&db, |s| {
            s.notifications = true;
            s.tray_badge = false;
        });
        let e = eval(&db, NOW + 1);
        assert_eq!((e.notifications.len(), e.badge_count), (0, 0));
        assert_eq!(e.alerts.active.len(), 1);
    }

    #[test]
    fn pausing_stops_new_alerts_but_lets_open_ones_resolve() {
        let (db, _) = failing();
        let claude = add_provider(&db, "claude_code", "Claude");
        change_settings(&db, |s| s.paused = true);
        session(&db, claude, 90.0, Some(NOW + 4 * HOUR), NOW);
        let e = eval(&db, NOW);
        assert_eq!(titles(&e.alerts.active), ["OpenAI failed to sync 3 times in a row"]);
        assert!(e.alerts.paused && e.notifications.is_empty());
        assert_eq!(e.badge_count, 0);

        synced(&db, 1, NOW + 1);
        assert!(eval(&db, NOW + 1).alerts.active.is_empty());

        change_settings(&db, |s| s.paused = false);
        let e = eval(&db, NOW + 2);
        assert_eq!(titles(&e.alerts.active), ["Claude session is at 90%"]);
        assert_eq!(e.notifications.len(), 1);
    }

    // -- housekeeping ---------------------------------------------------------------------------

    #[test]
    fn deleting_a_provider_removes_its_budget_alerts_and_readings() {
        let (db, id) = openai();
        budget(&db, Some(id), 250.0, 80, NOW);
        budget(&db, None, 250.0, 80, NOW);
        session(&db, id, 90.0, Some(NOW + HOUR), NOW);
        assert_eq!(eval(&db, NOW).alerts.active.len(), 3);
        db.with_conn(|c| crud::delete_provider(c, id)).unwrap();
        let e = eval(&db, NOW + 1);
        assert!(e.alerts.active.is_empty(), "{:?}", titles(&e.alerts.active));
        db.with_conn(|c| {
            assert!(list_readings(c)?.is_empty());
            let left = list_budgets(c)?;
            assert_eq!(left.len(), 1);
            assert_eq!(left[0].provider_id, None);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn old_resolved_alerts_are_pruned_and_recent_ones_age_out() {
        let (db, _) = failing();
        synced(&db, 1, NOW);
        assert_eq!(eval(&db, NOW).alerts.recent.len(), 1);
        assert!(eval(&db, NOW + RECENT_SECS).alerts.recent.is_empty());
        let rows = |db: &Database| db.with_conn(load_rows).unwrap().0.len();
        assert_eq!(rows(&db), 1);
        eval(&db, NOW + KEEP_RESOLVED_SECS + 1);
        assert_eq!(rows(&db), 0);
    }

    #[test]
    fn an_alert_that_cannot_be_read_does_not_stop_the_others() {
        let (db, id) = openai();
        budget(&db, Some(id), 300.0, 80, NOW);
        set_cost(&db, id, YESTERDAY, 40.0);
        eval(&db, NOW);
        for data in ["not json", r#"{"rule":"from_a_later_version"}"#] {
            db.with_conn(|c| {
                c.execute("UPDATE alerts SET data = ?1 WHERE occurrence_key LIKE 'daily%'", [data])?;
                assert_eq!(list_alerts(c, NOW)?.active.len(), 1);
                Ok(())
            })
            .unwrap();
            // Its condition still holds, so it is raised again.
            assert_eq!(eval(&db, NOW + 1).alerts.active.len(), 2);
        }
    }

    #[test]
    fn stored_alerts_read_back_as_evaluated() {
        let (db, id) = openai();
        budget(&db, Some(id), 300.0, 80, NOW);
        set_cost(&db, id, YESTERDAY, 40.0);
        let e = eval(&db, NOW);
        assert_eq!(e.alerts.active.len(), 2);
        let list = db.with_conn(|c| list_alerts(c, NOW)).unwrap();
        assert_eq!(titles(&list.active), titles(&e.alerts.active));
        assert_eq!(list.active[0].data, e.alerts.active[0].data);
    }

    // -- settings -------------------------------------------------------------------------------

    #[test]
    fn settings_default_until_saved_and_round_trip() {
        let db = Database::open_in_memory().unwrap();
        let read = || db.with_conn(get_alert_settings).unwrap();
        assert_eq!(read(), AlertSettings::default());
        change_settings(&db, |s| {
            s.quiet_hours = QuietHours { enabled: true, start: "23:30".into(), end: "06:15".into() };
            s.sync_failing.failures = 5;
        });
        assert_eq!(read().sync_failing.failures, 5);
        assert_eq!(read().quiet_hours.start, "23:30");

        // Settings saved by a version that lacked a field, or unreadable ones.
        for (json, paused) in [(r#"{"paused": true}"#, true), ("not json", false)] {
            db.with_conn(|c| {
                c.execute("UPDATE alert_settings SET settings = ?1", [json])?;
                Ok(())
            })
            .unwrap();
            assert_eq!(read(), AlertSettings { paused, ..Default::default() });
        }
    }

    #[test]
    fn invalid_settings_are_rejected_and_change_nothing() {
        let db = Database::open_in_memory().unwrap();
        let bad: [fn(&mut AlertSettings); 9] = [
            |s| s.plan_limits.alert_percent = 0,
            |s| s.elevenlabs_credits.alert_percent = 101,
            |s| s.daily_spike.multiplier = 1.0,
            |s| s.daily_spike.multiplier = f64::NAN,
            |s| s.sync_failing.failures = 0,
            |s| s.quiet_hours.start = "24:00".into(),
            |s| s.quiet_hours.start = "9:00".into(),
            |s| s.quiet_hours.end = "+7:00".into(),
            |s| s.quiet_hours.end = s.quiet_hours.start.clone(),
        ];
        for (i, change) in bad.into_iter().enumerate() {
            let mut s = AlertSettings::default();
            change(&mut s);
            assert!(db.with_conn(|c| set_alert_settings(c, &s)).is_err(), "case {i}");
        }
        assert_eq!(db.with_conn(get_alert_settings).unwrap(), AlertSettings::default());
    }

    // -- text and wire format --------------------------------------------------------------------

    #[test]
    fn money_and_percent_formatting() {
        assert_eq!(usd(350.0), "$350");
        assert_eq!(usd(296.7), "$296.70");
        assert_eq!(usd(1234567.891), "$1,234,567.89");
        assert_eq!(usd(-3.5), "-$3.50");
        assert_eq!(usd_estimate(430.6), "$431");
        assert_eq!(usd_estimate(4.25), "$4.25");
        assert_eq!(percent(84.77), "85%");
        assert_eq!(percent(99.7), "99%");
        assert_eq!(percent(100.0), "100%");
    }

    #[test]
    fn alerts_serialize_with_a_rule_tag() {
        let (db, _) = failing();
        let json = serde_json::to_value(eval(&db, NOW).alerts).unwrap();
        let a = &json["active"][0];
        assert_eq!(a["state"], "active");
        assert_eq!(a["severity"], "warning");
        assert_eq!(a["data"]["rule"], "sync_failing");
        assert_eq!(a["data"]["consecutive_failures"], 3);
        assert!(a["snoozed_until"].is_null());
    }
}
