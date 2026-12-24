#![forbid(unsafe_code)]

//! Claude subscriptions in the database.
//!
//! A subscription is a `claude_code` provider row plus a row in
//! `claude_subscriptions`. Its limits are in `usage_limit_readings`, the same
//! rows the alert rules read, so the screen and the alerts cannot disagree.
//! Whether the latest check worked is on the provider row, as for every other
//! provider.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use super::folders::folder_key;
use super::report::{
    alert_label, limit_key, limit_label, ExtraUsage, ReportedLimit, SignIn, UsageReport,
};
use crate::alerts::{self, PlanLimitReading};
use crate::crud;
use crate::providers::ProviderRow;

/// The provider type of a subscription's provider row.
pub const PROVIDER_TYPE: &str = "claude_code";

/// From this many usage requests in a row that were answered without a report,
/// automatic checks of the subscription are slowed down.
pub const SLOW_AFTER: i64 = 3;

/// What is known about a folder's sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignInState {
    /// Not checked yet.
    Unknown,
    SignedIn,
    SignedOut,
    /// The sign-in stopped working at its end date, or shortly before it.
    Expired,
    /// Signed in, but with something other than a Claude subscription.
    NotSubscription,
}

impl SignInState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::SignedIn => "signed_in",
            Self::SignedOut => "signed_out",
            Self::Expired => "expired",
            Self::NotSubscription => "not_subscription",
        }
    }

    fn from_str(text: &str) -> Self {
        [Self::SignedIn, Self::SignedOut, Self::Expired, Self::NotSubscription]
            .into_iter()
            .find(|s| s.as_str() == text)
            .unwrap_or(Self::Unknown)
    }
}

/// A subscription as stored.
#[derive(Debug, Clone)]
pub struct Stored {
    pub provider: ProviderRow,
    /// `None`: the default Claude Code sign-in.
    pub config_dir: Option<PathBuf>,
    /// Normalised folder; empty for the default sign-in.
    pub folder_key: String,
    pub sign_in_state: SignInState,
    /// The account fields are what Claude Code last said while signed in;
    /// they are kept when the sign-in ends.
    pub email: Option<String>,
    pub org_id: Option<String>,
    pub organization: Option<String>,
    pub subscription_type: Option<String>,
    pub plan_tier: Option<String>,
    pub login_expires_at: Option<i64>,
    pub sign_in_checked_at: Option<i64>,
    /// When usage was last asked for, whatever came of it.
    pub usage_requested_at: Option<i64>,
    /// How many usage requests in a row were answered without a report. Once
    /// it is [`SLOW_AFTER`], other failures do not reset it.
    pub unanswered_checks: i64,
    /// When the stored reading was taken; `None` without one.
    pub reading_at: Option<i64>,
    pub extra_usage: Option<ExtraUsage>,
}

/// One limit of the stored reading.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Limit {
    /// Stable identifier within the subscription; the `limit_key` of alerts.
    pub key: String,
    /// Name for the screen, e.g. `"7-day, Opus"`.
    pub label: String,
    /// 0–100.
    pub percent_used: f64,
    /// Unix seconds UTC.
    pub resets_at: Option<i64>,
    pub is_active: bool,
    pub severity: Option<String>,
    pub kind: String,
    pub group: String,
    /// Model or surface the limit is for.
    pub scope: Option<String>,
}

// ---------------------------------------------------------------------------
// Subscriptions
// ---------------------------------------------------------------------------

/// Makes a provider row a subscription for `folder` (`None`: the default
/// sign-in). Call in the transaction that creates the provider. The error for
/// a folder that is already in use is a plain sentence.
pub fn insert(conn: &Connection, provider_id: i64, folder: Option<&Path>) -> Result<()> {
    let key = folder.map(folder_key).unwrap_or_default();
    if let Some(other) = list(conn)?.into_iter().find(|s| s.folder_key == key) {
        match folder {
            None => bail!("The default Claude Code sign-in has already been added."),
            Some(_) => bail!(
                "\"{}\" already uses this folder. Each subscription needs a folder of its own.",
                other.provider.display_name
            ),
        }
    }
    conn.execute(
        "INSERT INTO claude_subscriptions (provider_id, config_dir, folder_key) VALUES (?1, ?2, ?3)",
        params![provider_id, folder.map(|f| f.to_string_lossy()), key],
    )
    .context("insert claude subscription")?;
    Ok(())
}

/// All subscriptions, in the user's order.
pub fn list(conn: &Connection) -> Result<Vec<Stored>> {
    let mut providers: HashMap<i64, ProviderRow> = HashMap::new();
    let mut order = Vec::new();
    for p in crud::list_providers(conn)? {
        order.push(p.id);
        providers.insert(p.id, p);
    }
    let mut stmt = conn
        .prepare(
            "SELECT provider_id, config_dir, folder_key, sign_in_state, email, org_id,
                    organization, subscription_type, plan_tier, login_expires_at,
                    sign_in_checked_at, usage_requested_at, unanswered_checks, reading_at,
                    extra_usage
             FROM claude_subscriptions",
        )
        .context("prepare claude subscriptions")?;
    let mut found: Vec<Stored> = stmt
        .query_map([], |r| {
            let Some(provider) = providers.remove(&r.get(0)?) else { return Ok(None) };
            Ok(Some(Stored {
                provider,
                config_dir: r.get::<_, Option<String>>(1)?.map(PathBuf::from),
                folder_key: r.get(2)?,
                sign_in_state: SignInState::from_str(&r.get::<_, String>(3)?),
                email: r.get(4)?,
                org_id: r.get(5)?,
                organization: r.get(6)?,
                subscription_type: r.get(7)?,
                plan_tier: r.get(8)?,
                login_expires_at: r.get(9)?,
                sign_in_checked_at: r.get(10)?,
                usage_requested_at: r.get(11)?,
                unanswered_checks: r.get(12)?,
                reading_at: r.get(13)?,
                extra_usage: r
                    .get::<_, Option<String>>(14)?
                    .and_then(|json| serde_json::from_str(&json).ok()),
            }))
        })
        .context("query claude subscriptions")?
        .filter_map(Result::transpose)
        .collect::<rusqlite::Result<_>>()
        .context("read claude subscriptions")?;
    found.sort_by_key(|s| order.iter().position(|id| *id == s.provider.id));
    Ok(found)
}

pub fn get(conn: &Connection, provider_id: i64) -> Result<Option<Stored>> {
    Ok(list(conn)?.into_iter().find(|s| s.provider.id == provider_id))
}

/// The subscriptions, other than `except`, that are signed in to this account.
pub fn same_account(
    all: &[Stored],
    email: Option<&str>,
    org_id: Option<&str>,
    except: Option<i64>,
) -> Vec<i64> {
    let Some(email) = email else { return Vec::new() };
    all.iter()
        .filter(|s| Some(s.provider.id) != except && s.sign_in_state == SignInState::SignedIn)
        .filter(|s| is_account(s, email, org_id))
        .map(|s| s.provider.id)
        .collect()
}

fn is_account(stored: &Stored, email: &str, org_id: Option<&str>) -> bool {
    stored.email.as_deref().is_some_and(|e| e.to_lowercase() == email.to_lowercase())
        && stored.org_id.as_deref() == org_id
}

// ---------------------------------------------------------------------------
// What checks find out
// ---------------------------------------------------------------------------

/// Stores what the sign-in status said and returns the resulting state.
///
/// If the folder is now signed in to another account, the reading of the
/// earlier one is dropped.
pub fn save_sign_in(
    conn: &Connection,
    stored: &Stored,
    sign_in: &SignIn,
    now: i64,
) -> Result<SignInState> {
    let id = stored.provider.id;
    let was_expired = stored.sign_in_state == SignInState::Expired;
    let has_ended = stored.login_expires_at.is_some_and(|t| t <= now);
    let other_account = sign_in.is_subscription()
        && stored.email.is_some()
        && !sign_in
            .email
            .as_deref()
            .is_some_and(|e| is_account(stored, e, sign_in.org_id.as_deref()));
    let state = if sign_in.is_subscription() {
        // Claude Code can still call a sign-in valid that has been found not
        // to work any more; a new one has a new end date.
        let unchanged = !other_account && sign_in.login_expires_at == stored.login_expires_at;
        if was_expired && unchanged {
            SignInState::Expired
        } else {
            SignInState::SignedIn
        }
    } else if sign_in.logged_in {
        SignInState::NotSubscription
    } else if was_expired || has_ended {
        SignInState::Expired
    } else {
        SignInState::SignedOut
    };

    if sign_in.is_subscription() {
        if other_account {
            conn.execute("DELETE FROM usage_limit_readings WHERE provider_id = ?1", [id])
                .context("drop reading of another account")?;
            conn.execute(
                "UPDATE claude_subscriptions SET reading_at = NULL, extra_usage = NULL
                 WHERE provider_id = ?1",
                [id],
            )
            .context("drop reading of another account")?;
        }
        conn.execute(
            "UPDATE claude_subscriptions
             SET email = ?2, org_id = ?3, organization = ?4, subscription_type = ?5,
                 plan_tier = ?6, login_expires_at = ?7
             WHERE provider_id = ?1",
            params![
                id,
                sign_in.email,
                sign_in.org_id,
                sign_in.organization,
                sign_in.subscription_type,
                sign_in.plan_tier,
                sign_in.login_expires_at,
            ],
        )
        .context("store claude account")?;
    }
    conn.execute(
        "UPDATE claude_subscriptions SET sign_in_state = ?2, sign_in_checked_at = ?3
         WHERE provider_id = ?1",
        params![id, state.as_str(), now],
    )
    .context("store claude sign-in state")?;
    Ok(state)
}

pub fn set_sign_in_state(conn: &Connection, provider_id: i64, state: SignInState) -> Result<()> {
    conn.execute(
        "UPDATE claude_subscriptions SET sign_in_state = ?2 WHERE provider_id = ?1",
        params![provider_id, state.as_str()],
    )
    .context("store claude sign-in state")?;
    Ok(())
}

pub fn set_usage_requested(conn: &Connection, provider_id: i64, at: i64) -> Result<()> {
    conn.execute(
        "UPDATE claude_subscriptions SET usage_requested_at = ?2 WHERE provider_id = ?1",
        params![provider_id, at],
    )
    .context("store time of usage request")?;
    Ok(())
}

/// Notes how a usage request ended: answered without a report, or otherwise.
/// (A good reading is noted by [`save_reading`].)
pub fn note_unanswered(conn: &Connection, provider_id: i64, unanswered: bool) -> Result<()> {
    conn.execute(
        "UPDATE claude_subscriptions
         SET unanswered_checks = CASE
             WHEN ?2 THEN unanswered_checks + 1
             WHEN unanswered_checks < ?3 THEN 0
             ELSE unanswered_checks END
         WHERE provider_id = ?1",
        params![provider_id, unanswered, SLOW_AFTER],
    )
    .context("store unanswered usage request")?;
    Ok(())
}

/// Lets automatic checks run at the normal pace again.
pub fn clear_unanswered(conn: &Connection, provider_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE claude_subscriptions SET unanswered_checks = 0 WHERE provider_id = ?1",
        [provider_id],
    )
    .context("reset unanswered usage requests")?;
    Ok(())
}

/// Stores a good reading: replaces the previous one, hands every limit to the
/// alert rules and records the check as successful. Call in a transaction.
/// `login_expires_at` is updated if the answer named one.
pub fn save_reading(
    conn: &Connection,
    provider_id: i64,
    report: &UsageReport,
    login_expires_at: Option<i64>,
    at: i64,
) -> Result<()> {
    let keyed = with_keys(&report.limits);
    let readings: Vec<PlanLimitReading> = keyed
        .iter()
        .map(|(key, l)| PlanLimitReading {
            limit_key: key.clone(),
            label: alert_label(&l.kind, l.scope.as_deref()),
            percent_used: l.percent_used,
            resets_at: l.resets_at,
        })
        .collect();
    alerts::record_plan_usage(conn, provider_id, &readings, at)?;

    for (position, (key, l)) in keyed.iter().enumerate() {
        conn.execute(
            "UPDATE usage_limit_readings
             SET kind = ?3, limit_group = ?4, scope_name = ?5, severity = ?6, is_active = ?7,
                 position = ?8
             WHERE provider_id = ?1 AND limit_key = ?2",
            params![
                provider_id, key, l.kind, l.group, l.scope, l.severity, l.is_active,
                position as i64
            ],
        )
        .context("store claude limit")?;
    }
    let reported: HashSet<&str> = keyed.iter().map(|(key, _)| key.as_str()).collect();
    alerts::retire_other_limits(conn, provider_id, &reported, at)?;

    let extra_usage = report.extra_usage.as_ref().map(serde_json::to_string).transpose()?;
    conn.execute(
        "UPDATE claude_subscriptions
         SET reading_at = ?2, extra_usage = ?3, sign_in_state = 'signed_in',
             unanswered_checks = 0,
             login_expires_at = COALESCE(?4, login_expires_at)
         WHERE provider_id = ?1",
        params![provider_id, at, extra_usage, login_expires_at],
    )
    .context("store claude reading")?;
    crud::record_sync_success(conn, provider_id, at)
}

/// Pairs each limit with its key; a repeated key gets a number.
fn with_keys(limits: &[ReportedLimit]) -> Vec<(String, &ReportedLimit)> {
    let mut seen: HashMap<String, u32> = HashMap::new();
    limits
        .iter()
        .map(|limit| {
            let key = limit_key(&limit.kind, limit.scope.as_deref());
            let count = seen.entry(key.clone()).or_default();
            *count += 1;
            (if *count == 1 { key } else { format!("{key}#{count}") }, limit)
        })
        .collect()
}

/// The limits of the stored reading, in Claude's order. Empty also while
/// there is no reading (`reading_at` is `None`).
pub fn limits(conn: &Connection, provider_id: i64) -> Result<Vec<Limit>> {
    let mut stmt = conn
        .prepare(
            "SELECT limit_key, percent_used, resets_at, is_active, severity, kind, limit_group,
                    scope_name
             FROM usage_limit_readings
             WHERE provider_id = ?1 AND kind IS NOT NULL AND reported ORDER BY position",
        )
        .context("prepare claude limits")?;
    let rows = stmt
        .query_map([provider_id], |r| {
            let kind: String = r.get(5)?;
            let scope: Option<String> = r.get(7)?;
            Ok(Limit {
                key: r.get(0)?,
                label: limit_label(&kind, scope.as_deref()),
                percent_used: r.get(1)?,
                resets_at: r.get(2)?,
                is_active: r.get(3)?,
                severity: r.get(4)?,
                kind,
                group: r.get(6)?,
                scope,
            })
        })
        .and_then(Iterator::collect)
        .context("read claude limits")?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// The program
// ---------------------------------------------------------------------------

/// What is stored about the Claude Code program.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProgramRow {
    /// Set by the user.
    pub custom_path: Option<PathBuf>,
    pub halt: Option<Halt>,
}

/// Usage requests are stopped for all subscriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Halt {
    /// The version that did not answer as expected.
    pub version: String,
    pub since: i64,
    /// Set if requests did not end in time: when one is tried again. `None`:
    /// a request may have run as a prompt, and none is made automatically.
    pub retry_at: Option<i64>,
}

pub fn program(conn: &Connection) -> Result<ProgramRow> {
    let row = conn
        .query_row(
            "SELECT custom_path, halted_version, halted_at, halt_retry_at
             FROM claude_code_program WHERE id = 1",
            [],
            |r| {
                let halt: (Option<String>, Option<i64>) = (r.get(1)?, r.get(2)?);
                let retry_at = r.get(3)?;
                Ok(ProgramRow {
                    custom_path: r.get::<_, Option<String>>(0)?.map(PathBuf::from),
                    halt: halt.0.zip(halt.1).map(|(version, since)| Halt { version, since, retry_at }),
                })
            },
        )
        .optional()
        .context("read claude code program")?;
    Ok(row.unwrap_or_default())
}

pub fn set_custom_path(conn: &Connection, path: Option<&Path>) -> Result<()> {
    conn.execute(
        "INSERT INTO claude_code_program (id, custom_path) VALUES (1, ?1)
         ON CONFLICT (id) DO UPDATE SET custom_path = excluded.custom_path",
        [path.map(|p| p.to_string_lossy())],
    )
    .context("store claude code path")?;
    Ok(())
}

pub fn set_halt(conn: &Connection, halt: Option<&Halt>) -> Result<()> {
    conn.execute(
        "INSERT INTO claude_code_program (id, halted_version, halted_at, halt_retry_at)
             VALUES (1, ?1, ?2, ?3)
         ON CONFLICT (id) DO UPDATE SET
             halted_version = excluded.halted_version, halted_at = excluded.halted_at,
             halt_retry_at = excluded.halt_retry_at",
        params![halt.map(|h| &h.version), halt.map(|h| h.since), halt.and_then(|h| h.retry_at)],
    )
    .context("store stop of claude checks")?;
    Ok(())
}
