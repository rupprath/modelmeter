#![forbid(unsafe_code)]

//! Monthly budgets: storage, month-to-date spend, month-end projection, and
//! the one-call overview behind the budget meters.
//!
//! A budget is a *soft* monthly limit in USD with an alert percentage. Its
//! scope is one provider account or "overall" (every account whose
//! `include_in_totals` flag is on). Only provider types that store cost in
//! USD (`ProviderDescriptor::reports_cost_usd`) can have or count toward one.
//!
//! Months are calendar months in UTC, matching how providers bucket cost by
//! UTC day. Everything that depends on the time takes `now` as a parameter.
//!
//! The types that derive `Serialize` are sent to the frontend as they are, so
//! field names and doc comments here are the IPC contract.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Datelike, TimeZone, Utc};
use rusqlite::{params, Connection};
use serde::Serialize;

use crate::crud;
use crate::providers::{descriptor, ProviderRow};

/// Seconds in a day.
pub(crate) const DAY: i64 = 86_400;

/// Alert percentage of a budget when the user does not choose one.
pub const DEFAULT_ALERT_PERCENT: u8 = 80;

/// Largest accepted monthly limit, USD.
pub const MAX_LIMIT_USD: f64 = 1_000_000_000.0;

/// The projection averages at most this many of the latest complete days.
const PACE_DAYS: i64 = 7;

/// Fewest complete days of cost history a projection is based on.
const MIN_PACE_DAYS: i64 = 3;

/// No projection when the stored cost data is older than this (seconds).
const MAX_DATA_AGE: i64 = 3 * DAY;

/// How far back daily cost is loaded: enough for the spike rule's 14 days
/// before yesterday, and for a projection from slightly old data.
const HISTORY_DAYS: i64 = 20;

/// Tolerance for comparing money and percentages (USD or percentage points).
/// Sums of daily costs carry binary rounding noise; without it, spend of
/// exactly 80% could compare as 79.999…%.
const EPSILON: f64 = 1e-6;

/// `value >= threshold`, ignoring floating-point noise.
pub(crate) fn reaches(value: f64, threshold: f64) -> bool {
    value >= threshold - EPSILON
}

/// `value > threshold`, ignoring floating-point noise.
pub(crate) fn exceeds(value: f64, threshold: f64) -> bool {
    value > threshold + EPSILON
}

/// Start of the UTC day containing `ts`.
pub(crate) fn day_start(ts: i64) -> i64 {
    ts.div_euclid(DAY) * DAY
}

// ---------------------------------------------------------------------------
// Month
// ---------------------------------------------------------------------------

/// A calendar month in UTC, as unix seconds: `start` inclusive, `end` exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtcMonth {
    pub start: i64,
    pub end: i64,
}

impl UtcMonth {
    pub fn containing(ts: i64) -> Self {
        let date = utc(ts);
        let first = |year: i32, month: u32| {
            Utc.with_ymd_and_hms(year, month, 1, 0, 0, 0)
                .single()
                .map(|d| d.timestamp())
                .unwrap_or(0)
        };
        let (next_year, next_month) = match date.month() {
            12 => (date.year() + 1, 1),
            m => (date.year(), m + 1),
        };
        Self { start: first(date.year(), date.month()), end: first(next_year, next_month) }
    }

    /// `"2026-12"`.
    pub fn key(&self) -> String {
        utc(self.start).format("%Y-%m").to_string()
    }

    /// `"December"`.
    pub fn name(&self) -> String {
        utc(self.start).format("%B").to_string()
    }

    /// Fraction of the month that has passed at `now`, 0–1.
    pub fn fraction_elapsed(&self, now: i64) -> f64 {
        ((now - self.start) as f64 / (self.end - self.start).max(1) as f64).clamp(0.0, 1.0)
    }
}

/// `ts` as a UTC date-time (the epoch for a value chrono cannot represent).
pub(crate) fn utc(ts: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(ts, 0).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Daily cost and projection (pure)
// ---------------------------------------------------------------------------

/// One provider's stored cost per UTC day.
#[derive(Debug, Clone, Default)]
pub struct DailyCosts {
    /// USD by UTC day start. A day without an entry cost nothing.
    pub by_day: BTreeMap<i64, f64>,
    /// Oldest UTC day with stored cost, over all time. `None` = no cost ever.
    pub first_day: Option<i64>,
    /// Time up to which the data is complete: the last successful sync.
    /// `None` when none has succeeded.
    pub data_through: Option<i64>,
}

impl DailyCosts {
    /// Total cost of the days starting in `[from, until)`.
    pub fn sum(&self, from: i64, until: i64) -> f64 {
        if until <= from {
            return 0.0;
        }
        self.by_day.range(from..until).map(|(_, usd)| usd).sum()
    }

    /// Average daily cost over the (up to) `max_days` days that end where
    /// `before_day` starts, and how many days that was. Days before the
    /// provider's first stored cost are not counted; later days without cost
    /// count as 0. `None` when no day qualifies.
    pub fn trailing_average(&self, before_day: i64, max_days: i64) -> Option<(f64, i64)> {
        let available = (before_day - self.first_day?).div_euclid(DAY);
        let days = available.min(max_days);
        if days <= 0 {
            return None;
        }
        let total = self.sum(before_day - days * DAY, before_day);
        Some(((total / days as f64).max(0.0), days))
    }
}

/// A month-end projection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Projection {
    /// Expected spend for the whole month, USD.
    pub projected_usd: f64,
    /// Average daily spend the projection assumes for the rest of the month.
    pub daily_pace_usd: f64,
    /// Time the projection starts from (how far the cost data reaches).
    pub from: i64,
}

/// Projects a provider's spend for `month`, as seen at `now`.
///
/// `month-to-date + average of the latest complete days × days remaining`
///
/// - The average covers the latest 7 complete UTC days, or all of them if the
///   provider's cost history is shorter. It may reach into the previous
///   month, so there is a projection from the 1st on.
/// - A day is complete once a sync succeeded after it ended.
/// - "Days remaining" is counted from the last successful sync, so the rest
///   of today is a fraction of a day; what today has cost so far is already
///   in month-to-date.
///
/// Returns `None` — never a guess — when there are fewer than 3 complete days
/// of history, no cost at all, or the data is more than 3 days old.
pub fn project_month_end(costs: &DailyCosts, month: UtcMonth, now: i64) -> Option<Projection> {
    let through = costs.data_through?.min(now);
    if now - through > MAX_DATA_AGE {
        return None;
    }
    let (daily_pace_usd, days) = costs.trailing_average(day_start(through), PACE_DAYS)?;
    if days < MIN_PACE_DAYS {
        return None;
    }
    let from = through.clamp(month.start, month.end);
    let days_remaining = (month.end - from) as f64 / DAY as f64;
    Some(Projection {
        projected_usd: costs.sum(month.start, month.end) + daily_pace_usd * days_remaining,
        daily_pace_usd,
        from,
    })
}

/// The part of a paused account in the overall projection: the user has
/// switched it off, so what it has cost so far is taken as all it will cost.
fn no_further_spend(spent: f64, now: i64) -> Projection {
    Projection { projected_usd: spent, daily_pace_usd: 0.0, from: now }
}

/// Adds up providers into the overall projection. Each part is a provider's
/// month-to-date spend and its projection.
///
/// `None` if no part has a projection, or if one that has spend this month
/// does not: leaving its future spend out would understate the total.
fn combine_projections(parts: &[(f64, Option<Projection>)]) -> Option<Projection> {
    let mut total: Option<Projection> = None;
    for (spent, projection) in parts {
        match (projection, &mut total) {
            (Some(p), Some(t)) => {
                t.projected_usd += p.projected_usd;
                t.daily_pace_usd += p.daily_pace_usd;
                t.from = t.from.min(p.from);
            }
            (Some(p), None) => total = Some(*p),
            (None, _) if exceeds(*spent, 0.0) => return None,
            (None, _) => {}
        }
    }
    total
}

/// The UTC day on which spend passes `limit` at the projected pace. `None`
/// when it already has, or is not expected to this month.
fn passes_budget_on(p: &Projection, spent: f64, limit: f64, month: UtcMonth) -> Option<i64> {
    if exceeds(spent, limit) || !exceeds(p.projected_usd, limit) || p.daily_pace_usd <= 0.0 {
        return None;
    }
    let days = ((limit - spent) / p.daily_pace_usd).max(0.0);
    let at = p.from + (days * DAY as f64) as i64;
    Some(day_start(at.min(month.end - 1)))
}

// ---------------------------------------------------------------------------
// Budget storage
// ---------------------------------------------------------------------------

/// A stored monthly budget.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Budget {
    pub id: i64,
    /// Provider account this budget is for; `None` = the overall budget
    /// across all API providers that count toward totals.
    pub provider_id: Option<i64>,
    /// Monthly limit, USD. Always greater than 0.
    pub limit_usd: f64,
    /// Percentage of the limit (1–100) at which to alert.
    pub alert_percent: u8,
    /// Unix seconds UTC.
    pub created_at: i64,
    /// When the limit or alert percentage last changed, unix seconds UTC.
    pub updated_at: i64,
}

/// All budgets, the overall one first.
pub fn list_budgets(conn: &Connection) -> Result<Vec<Budget>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, provider_id, limit_usd, alert_percent, created_at, updated_at
             FROM budgets ORDER BY COALESCE(provider_id, 0)",
        )
        .context("prepare list_budgets")?;
    let rows = stmt
        .query_map([], |row| {
            Ok(Budget {
                id: row.get(0)?,
                provider_id: row.get(1)?,
                limit_usd: row.get(2)?,
                alert_percent: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })
        .context("query list_budgets")?;
    rows.map(|r| r.context("read budget row")).collect()
}

/// Creates or changes the budget of a scope (`provider_id: None` = overall).
///
/// `limit_usd` is rounded to cents. `alert_percent: None` keeps the current
/// percentage, or uses 80 for a new budget.
///
/// Errors (plain sentences, nothing changed) if the provider does not exist
/// or does not report cost in USD, or if a value is out of range.
pub fn set_budget(
    conn: &Connection,
    provider_id: Option<i64>,
    limit_usd: f64,
    alert_percent: Option<u8>,
    now: i64,
) -> Result<()> {
    if let Some(id) = provider_id {
        let provider = crud::get_provider(conn, id)?
            .ok_or_else(|| anyhow::anyhow!("This provider no longer exists."))?;
        if !reports_cost(&provider) {
            bail!("{} does not report cost in dollars, so it cannot have a budget.", provider.display_name);
        }
    }
    let limit_usd = (limit_usd * 100.0).round() / 100.0;
    if limit_usd > MAX_LIMIT_USD {
        bail!("Enter a monthly budget of $1 billion or less.");
    }
    // Written so that NaN fails too.
    if !(0.01..=MAX_LIMIT_USD).contains(&limit_usd) {
        bail!("Enter a monthly budget greater than $0.");
    }
    if alert_percent.is_some_and(|p| !(1..=100).contains(&p)) {
        bail!("The alert level must be between 1% and 100%.");
    }

    // `updated_at` moves only on a real change: the alert rules use it to
    // tell an edited budget from an unchanged one.
    conn.execute(
        "INSERT INTO budgets (provider_id, limit_usd, alert_percent, created_at, updated_at)
         VALUES (?1, ?2, COALESCE(?3, ?4), ?5, ?5)
         ON CONFLICT (COALESCE(provider_id, 0)) DO UPDATE SET
             limit_usd     = excluded.limit_usd,
             alert_percent = COALESCE(?3, alert_percent),
             updated_at    = excluded.updated_at
         WHERE limit_usd != excluded.limit_usd
            OR alert_percent != COALESCE(?3, alert_percent)",
        params![provider_id, limit_usd, alert_percent, DEFAULT_ALERT_PERCENT, now],
    )
    .context("save budget")?;
    Ok(())
}

/// Deletes the budget of a scope (`None` = overall). Returns `false` if the
/// scope had none.
pub fn delete_budget(conn: &Connection, provider_id: Option<i64>) -> Result<bool> {
    let affected = conn
        .execute("DELETE FROM budgets WHERE provider_id IS ?1", [provider_id])
        .context("delete budget")?;
    Ok(affected > 0)
}

/// Whether this account's cost is in USD, i.e. can be budgeted.
fn reports_cost(provider: &ProviderRow) -> bool {
    descriptor(&provider.provider_type).is_some_and(|d| d.reports_cost_usd)
}

// ---------------------------------------------------------------------------
// Spend snapshot (input to both the overview and the alert rules)
// ---------------------------------------------------------------------------

/// Spend of one cost-reporting provider account.
#[derive(Debug, Clone)]
pub struct ProviderSpend {
    pub provider: ProviderRow,
    pub costs: DailyCosts,
    pub spent_usd: f64,
    pub projection: Option<Projection>,
}

/// Spend of every cost-reporting provider account for the month of `now`.
#[derive(Debug, Clone)]
pub struct SpendSnapshot {
    pub now: i64,
    pub month: UtcMonth,
    /// In the user's sort order.
    pub providers: Vec<ProviderSpend>,
}

impl SpendSnapshot {
    /// Assembles a snapshot from already loaded data (pure).
    pub fn new(now: i64, providers: Vec<(ProviderRow, DailyCosts)>) -> Self {
        let month = UtcMonth::containing(now);
        let providers = providers
            .into_iter()
            .filter(|(provider, _)| reports_cost(provider))
            .map(|(provider, costs)| ProviderSpend {
                spent_usd: costs.sum(month.start, month.end),
                // While a repair of the stored cost history is pending, that
                // history is known to be too low; don't extrapolate from it.
                projection: match provider.cost_backfill_from {
                    Some(_) => None,
                    None => project_month_end(&costs, month, now),
                },
                provider,
                costs,
            })
            .collect();
        Self { now, month, providers }
    }

    /// Status of one scope against `budget` (`provider_id: None` = overall).
    /// An unknown provider id has no spend.
    pub fn status(&self, provider_id: Option<i64>, budget: Option<&Budget>) -> BudgetStatus {
        let in_scope: Vec<&ProviderSpend> = self
            .providers
            .iter()
            .filter(|p| match provider_id {
                Some(id) => p.provider.id == id,
                None => p.provider.include_in_totals,
            })
            .collect();
        let spent_usd: f64 = in_scope.iter().map(|p| p.spent_usd).sum();
        let parts: Vec<_> = in_scope
            .iter()
            .map(|p| {
                let off = provider_id.is_none() && p.provider.sync_paused;
                let projection = if off {
                    // Without spend it says nothing about the total.
                    exceeds(p.spent_usd, 0.0).then(|| no_further_spend(p.spent_usd, self.now))
                } else {
                    p.projection
                };
                (p.spent_usd, projection)
            })
            .collect();
        let projection = combine_projections(&parts);
        let percent_used = budget.map(|b| spent_usd / b.limit_usd * 100.0);

        BudgetStatus {
            provider_id,
            spent_usd,
            projected_usd: projection.map(|p| p.projected_usd),
            daily_pace_usd: projection.map(|p| p.daily_pace_usd),
            data_through: in_scope.iter().filter_map(|p| p.costs.data_through).min(),
            percent_used,
            over_alert_threshold: match (budget, percent_used) {
                (Some(b), Some(used)) => reaches(used, f64::from(b.alert_percent)),
                _ => false,
            },
            over_budget: budget.is_some_and(|b| exceeds(spent_usd, b.limit_usd)),
            projected_over_budget: match (budget, projection) {
                (Some(b), Some(p)) => exceeds(p.projected_usd, b.limit_usd),
                _ => false,
            },
            passes_budget_on: match (budget, projection) {
                (Some(b), Some(p)) => passes_budget_on(&p, spent_usd, b.limit_usd, self.month),
                _ => None,
            },
            budget: budget.cloned(),
        }
    }
}

/// Loads the spend snapshot for the month of `now`.
pub fn load_spend(conn: &Connection, now: i64) -> Result<SpendSnapshot> {
    let month = UtcMonth::containing(now);
    let since = month.start.min(day_start(now) - HISTORY_DAYS * DAY);

    let mut costs: BTreeMap<i64, DailyCosts> = BTreeMap::new();
    let mut first = conn
        .prepare(
            "SELECT provider_id, MIN(bucket_start) FROM usage_records
             WHERE cost_usd IS NOT NULL GROUP BY provider_id",
        )
        .context("prepare first cost day")?;
    let rows = first
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
        .context("query first cost day")?;
    for row in rows {
        let (id, first_bucket) = row.context("read first cost day")?;
        costs.entry(id).or_default().first_day = Some(day_start(first_bucket));
    }

    let mut daily = conn
        .prepare(
            "SELECT provider_id, (bucket_start / 86400) * 86400 AS day, SUM(cost_usd)
             FROM usage_records
             WHERE cost_usd IS NOT NULL AND bucket_start >= ?1 AND bucket_start < ?2
             GROUP BY provider_id, day",
        )
        .context("prepare daily cost")?;
    let rows = daily
        .query_map([since, month.end], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, f64>(2)?))
        })
        .context("query daily cost")?;
    for row in rows {
        let (id, day, usd) = row.context("read daily cost")?;
        costs.entry(id).or_default().by_day.insert(day, usd);
    }

    let providers = crud::list_providers(conn)?
        .into_iter()
        .map(|provider| {
            let mut c = costs.remove(&provider.id).unwrap_or_default();
            c.data_through = provider.last_sync_succeeded_at;
            (provider, c)
        })
        .collect();
    Ok(SpendSnapshot::new(now, providers))
}

// ---------------------------------------------------------------------------
// Overview
// ---------------------------------------------------------------------------

/// This month's spend for one scope, and how it compares with its budget.
/// Money is USD; percentages are 0–100 and can exceed 100.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BudgetStatus {
    /// Provider account; `None` for the overall scope.
    pub provider_id: Option<i64>,
    /// Month-to-date spend, USD. 0 when nothing is stored for this month.
    pub spent_usd: f64,
    /// Projected spend at the end of the month, USD. `None` when there is not
    /// enough recent data for an honest figure (see `project_month_end`). In
    /// the overall scope, an account whose sync the user has paused counts as
    /// its spend so far.
    pub projected_usd: Option<f64>,
    /// Average daily spend the projection assumes, USD. `None` exactly when
    /// `projected_usd` is.
    pub daily_pace_usd: Option<f64>,
    /// How far the cost data reaches, unix seconds UTC: the last successful
    /// sync (for the overall scope, the oldest among its providers). `None`
    /// if no provider in scope has synced.
    pub data_through: Option<i64>,
    /// The scope's budget, or `None` if it has none. The fields below are
    /// `None` / `false` without one.
    pub budget: Option<Budget>,
    /// `spent_usd` as a percentage of the limit.
    pub percent_used: Option<f64>,
    /// Spend has reached the budget's alert percentage.
    pub over_alert_threshold: bool,
    /// Spend is above the limit.
    pub over_budget: bool,
    /// The projection is above the limit. `false` when there is no projection.
    pub projected_over_budget: bool,
    /// Start of the UTC day on which spend is expected to pass the limit,
    /// unix seconds. `None` when it already has, is not expected to this
    /// month, or there is no projection.
    pub passes_budget_on: Option<i64>,
}

/// `BudgetStatus` of one provider account, with what is needed to label it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProviderBudgetStatus {
    pub provider_type: String,
    pub display_name: String,
    pub account_label: Option<String>,
    /// Whether this account counts toward the overall scope.
    pub include_in_totals: bool,
    #[serde(flatten)]
    pub status: BudgetStatus,
}

/// Everything the budget meters and the budgets table show for the current
/// month. Timestamps are unix seconds, UTC.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BudgetOverview {
    /// When this was computed.
    pub as_of: i64,
    /// Start of the current UTC calendar month (inclusive).
    pub month_start: i64,
    /// End of the current UTC calendar month (exclusive).
    pub month_end: i64,
    /// Fraction of the month that has passed, 0–1.
    pub month_fraction_elapsed: f64,
    /// All API providers that count toward totals.
    pub overall: BudgetStatus,
    /// Every account that reports cost in USD, in the user's sort order —
    /// with or without a budget, counted in totals or not.
    pub providers: Vec<ProviderBudgetStatus>,
}

/// Computes the budget overview for the month of `now`.
pub fn get_budget_overview(conn: &Connection, now: i64) -> Result<BudgetOverview> {
    let spend = load_spend(conn, now)?;
    let budgets = list_budgets(conn)?;
    let status = |provider_id: Option<i64>| {
        spend.status(provider_id, budgets.iter().find(|b| b.provider_id == provider_id))
    };
    Ok(BudgetOverview {
        as_of: now,
        month_start: spend.month.start,
        month_end: spend.month.end,
        month_fraction_elapsed: spend.month.fraction_elapsed(now),
        overall: status(None),
        providers: spend
            .providers
            .iter()
            .map(|p| ProviderBudgetStatus {
                provider_type: p.provider.provider_type.clone(),
                display_name: p.provider.display_name.clone(),
                account_label: p.provider.account_label.clone(),
                include_in_totals: p.provider.include_in_totals,
                status: status(Some(p.provider.id)),
            })
            .collect(),
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Fixtures shared with the alert tests.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use crate::crud::NewProvider;
    use crate::db::Database;

    /// 2026-12-23 12:00:00 UTC.
    pub(crate) const NOW: i64 = 1_798_027_200;

    pub(crate) fn add_provider(db: &Database, provider_type: &str, name: &str) -> i64 {
        db.with_conn(|c| {
            crud::create_provider(
                c,
                &NewProvider {
                    provider_type,
                    display_name: name,
                    account_label: None,
                    keystore_account: None,
                    key_hint: None,
                    created_at: 0,
                },
            )
        })
        .unwrap()
    }

    /// Stores (replaces) the cost of one UTC day.
    pub(crate) fn set_cost(db: &Database, provider_id: i64, day: i64, usd: f64) {
        db.with_conn(|c| {
            c.execute(
                "INSERT OR REPLACE INTO usage_records
                     (provider_id, provider, model, bucket_start, bucket_end,
                      bucket_granularity, cost_usd, fetched_at)
                 VALUES (?1, 'x', 'm', ?2, ?2 + 86400, 'day', ?3, 0)",
                params![provider_id, day, usd],
            )?;
            Ok(())
        })
        .unwrap();
    }

    /// The same cost on each of the `days` days before the day of `now`.
    pub(crate) fn set_steady_cost(db: &Database, provider_id: i64, now: i64, days: i64, usd: f64) {
        for n in 1..=days {
            set_cost(db, provider_id, day_start(now) - n * DAY, usd);
        }
    }

    pub(crate) fn synced(db: &Database, provider_id: i64, at: i64) {
        db.with_conn(|c| crud::record_sync_success(c, provider_id, at)).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::db::Database;

    fn ts(y: i32, m: u32, d: u32, h: u32) -> i64 {
        Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap().timestamp()
    }

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    /// `usd` a day on every day in `[from, until)`, synced at `through`.
    fn costs(from: i64, until: i64, usd: f64, through: i64) -> DailyCosts {
        let mut by_day = BTreeMap::new();
        let mut day = from;
        while day < until {
            by_day.insert(day, usd);
            day += DAY;
        }
        DailyCosts { by_day, first_day: Some(from), data_through: Some(through) }
    }

    fn project(c: &DailyCosts, now: i64) -> Option<Projection> {
        project_month_end(c, UtcMonth::containing(now), now)
    }

    // -- month ----------------------------------------------------------------

    #[test]
    fn months_are_utc_calendar_months() {
        assert_eq!(NOW, ts(2026, 12, 23, 12));
        let dec = UtcMonth::containing(NOW);
        assert_eq!((dec.start, dec.end), (ts(2026, 12, 1, 0), ts(2027, 1, 1, 0)));
        assert_eq!((dec.key().as_str(), dec.name().as_str()), ("2026-12", "December"));
        assert!(approx(dec.fraction_elapsed(NOW), 22.5 / 31.0));

        assert_eq!(UtcMonth::containing(dec.end - 1), dec);
        assert_eq!(UtcMonth::containing(dec.end).key(), "2027-01");
        let feb = UtcMonth::containing(ts(2028, 2, 29, 5));
        assert_eq!(feb.end - feb.start, 29 * DAY);
    }

    // -- projection -----------------------------------------------------------

    #[test]
    fn projection_adds_the_recent_pace_for_the_rest_of_the_month() {
        // $10 a day since Nov 1, $4 so far today (Dec 23, noon).
        let mut c = costs(ts(2026, 11, 1, 0), ts(2026, 12, 23, 0), 10.0, NOW);
        c.by_day.insert(ts(2026, 12, 23, 0), 4.0);
        let p = project(&c, NOW).unwrap();
        // 22 full days + today so far + half of today + 8 days.
        assert!(approx(p.projected_usd, 220.0 + 4.0 + 5.0 + 80.0), "{p:?}");
        assert!(approx(p.daily_pace_usd, 10.0));
    }

    #[test]
    fn projection_uses_only_the_latest_seven_complete_days() {
        let mut c = costs(ts(2026, 11, 1, 0), ts(2026, 12, 16, 0), 100.0, NOW);
        for d in 16..23 {
            c.by_day.insert(ts(2026, 12, d, 0), 7.0);
        }
        assert!(approx(project(&c, NOW).unwrap().daily_pace_usd, 7.0));
    }

    #[test]
    fn projection_on_the_first_of_the_month_uses_last_months_days() {
        let now = ts(2026, 12, 1, 6);
        let c = costs(ts(2026, 11, 1, 0), ts(2026, 12, 1, 0), 10.0, now);
        let p = project(&c, now).unwrap();
        assert!(approx(p.projected_usd, 10.0 * 30.75), "{p:?}");
    }

    #[test]
    fn projection_on_the_last_day_adds_only_the_rest_of_today() {
        let now = ts(2026, 12, 31, 18);
        let c = costs(ts(2026, 12, 1, 0), ts(2026, 12, 31, 0), 10.0, now);
        assert!(approx(project(&c, now).unwrap().projected_usd, 300.0 + 2.5));

        // One second before the month ends there is nothing left to add.
        let now = ts(2027, 1, 1, 0) - 1;
        let c = costs(ts(2026, 12, 1, 0), ts(2027, 1, 1, 0), 10.0, now);
        let p = project(&c, now).unwrap().projected_usd;
        assert!((p - 310.0).abs() < 0.001, "{p}");
    }

    #[test]
    fn projection_needs_three_complete_days_of_history() {
        // First cost on Dec 21: only the 21st and 22nd are complete.
        let c = costs(ts(2026, 12, 21, 0), ts(2026, 12, 24, 0), 10.0, NOW);
        assert_eq!(project(&c, NOW), None);
        // Added mid-month, three complete days: averaged over those three only.
        let c = costs(ts(2026, 12, 20, 0), ts(2026, 12, 23, 0), 10.0, NOW);
        assert!(approx(project(&c, NOW).unwrap().daily_pace_usd, 10.0));
    }

    #[test]
    fn projection_without_history_or_with_old_data_is_none() {
        assert_eq!(project(&DailyCosts::default(), NOW), None);
        let synced_only = DailyCosts { data_through: Some(NOW), ..Default::default() };
        assert_eq!(project(&synced_only, NOW), None);
        let never_synced =
            DailyCosts { data_through: None, ..costs(ts(2026, 12, 1, 0), NOW, 10.0, NOW) };
        assert_eq!(project(&never_synced, NOW), None);
        let old = costs(ts(2026, 12, 1, 0), ts(2026, 12, 19, 0), 10.0, NOW - 4 * DAY);
        assert_eq!(project(&old, NOW), None);
    }

    #[test]
    fn projection_from_slightly_old_data_does_not_count_missing_days_as_free() {
        // Last sync Dec 21 noon; the days since are unknown, not $0.
        let c = costs(ts(2026, 12, 1, 0), ts(2026, 12, 21, 0), 10.0, NOW - 2 * DAY);
        let p = project(&c, NOW).unwrap();
        assert!(approx(p.daily_pace_usd, 10.0));
        assert!(approx(p.projected_usd, 200.0 + 105.0), "{p:?}");
    }

    #[test]
    fn days_without_cost_count_as_zero_and_a_quiet_provider_projects_its_spend() {
        let mut c = costs(ts(2026, 12, 1, 0), ts(2026, 12, 3, 0), 5.0, NOW);
        assert!(approx(project(&c, NOW).unwrap().projected_usd, 10.0));
        c.by_day.insert(ts(2026, 12, 20, 0), 14.0);
        assert!(approx(project(&c, NOW).unwrap().daily_pace_usd, 2.0));
    }

    #[test]
    fn net_credits_never_make_the_pace_negative() {
        let c = costs(ts(2026, 12, 1, 0), ts(2026, 12, 23, 0), -1.0, NOW);
        assert_eq!(project(&c, NOW).unwrap().daily_pace_usd, 0.0);
    }

    #[test]
    fn overall_projection_is_withheld_rather_than_understated() {
        let p = Projection { projected_usd: 100.0, daily_pace_usd: 2.0, from: 10 };
        assert_eq!(combine_projections(&[]), None);
        assert_eq!(combine_projections(&[(0.0, None)]), None);
        assert_eq!(combine_projections(&[(50.0, Some(p)), (0.0, None)]), Some(p));
        assert_eq!(combine_projections(&[(50.0, Some(p)), (5.0, None)]), None);
        let two = combine_projections(&[(50.0, Some(p)), (50.0, Some(p))]).unwrap();
        assert!(approx(two.projected_usd, 200.0) && approx(two.daily_pace_usd, 4.0));
    }

    #[test]
    fn a_paused_account_counts_as_its_spend_so_far() {
        let db = Database::open_in_memory().unwrap();
        let ids = ["A", "B"].map(|name| add_provider(&db, "openai", name));
        for id in ids {
            set_steady_cost(&db, id, NOW, 40, 10.0);
        }
        let pause = |id, on| {
            let update = crud::ProviderUpdate { sync_paused: Some(on), ..Default::default() };
            db.with_conn(|c| crud::update_provider(c, id, &update)).unwrap();
        };
        // B has not synced for four days: not enough for a projection.
        synced(&db, ids[0], NOW);
        synced(&db, ids[1], NOW - 4 * DAY);
        assert_eq!(overview(&db, NOW).overall.projected_usd, None);

        pause(ids[1], true);
        let o = overview(&db, NOW);
        assert_eq!(o.providers[1].status.projected_usd, None, "its own is unknown all the same");
        let a = o.providers[0].status.clone();
        let spent = o.providers[1].status.spent_usd;
        assert!(spent > 0.0);
        assert!(approx(o.overall.projected_usd.unwrap(), a.projected_usd.unwrap() + spent));
        assert!(approx(o.overall.daily_pace_usd.unwrap(), a.daily_pace_usd.unwrap()));

        // Also while it could still be projected, and if there is no other.
        synced(&db, ids[1], NOW);
        assert_eq!(overview(&db, NOW).overall.projected_usd, o.overall.projected_usd);
        pause(ids[0], true);
        let o = overview(&db, NOW).overall;
        assert_eq!((o.projected_usd, o.daily_pace_usd), (Some(o.spent_usd), Some(0.0)));
    }

    #[test]
    fn passes_budget_on_names_the_day_the_limit_is_reached() {
        let month = UtcMonth::containing(NOW);
        let p = Projection { projected_usd: 309.0, daily_pace_usd: 10.0, from: NOW };
        assert_eq!(passes_budget_on(&p, 224.0, 259.0, month), Some(ts(2026, 12, 27, 0)));
        assert_eq!(passes_budget_on(&p, 224.0, 400.0, month), None, "not this month");
        assert_eq!(passes_budget_on(&p, 260.0, 259.0, month), None, "already passed");
    }

    // -- storage --------------------------------------------------------------

    #[test]
    fn a_scope_has_at_most_one_budget() {
        let db = Database::open_in_memory().unwrap();
        let openai = add_provider(&db, "openai", "OpenAI");
        db.with_conn(|c| {
            set_budget(c, None, 1000.0, None, 10)?;
            set_budget(c, Some(openai), 350.0, Some(75), 10)?;
            set_budget(c, Some(openai), 400.004, None, 20)?;
            let all = list_budgets(c)?;
            assert_eq!(all.len(), 2);
            assert_eq!((all[0].provider_id, all[0].limit_usd, all[0].alert_percent), (None, 1000.0, 80));
            assert_eq!((all[1].provider_id, all[1].limit_usd, all[1].alert_percent), (Some(openai), 400.0, 75));
            assert_eq!((all[1].created_at, all[1].updated_at), (10, 20));

            // Saving the same values is not a change.
            set_budget(c, Some(openai), 400.0, Some(75), 30)?;
            set_budget(c, None, 1000.0, None, 30)?;
            assert_eq!(list_budgets(c)?, all);

            assert!(delete_budget(c, None)?);
            assert!(!delete_budget(c, None)?);
            assert_eq!(list_budgets(c)?.len(), 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn invalid_budgets_are_rejected() {
        let db = Database::open_in_memory().unwrap();
        let openai = add_provider(&db, "openai", "OpenAI");
        let claude = add_provider(&db, "claude_code", "Claude");
        let eleven = add_provider(&db, "elevenlabs", "ElevenLabs");
        db.with_conn(|c| {
            for limit in [0.0, -5.0, 0.001, f64::NAN, f64::INFINITY, 2e9] {
                assert!(set_budget(c, Some(openai), limit, None, 0).is_err(), "{limit}");
            }
            let error = |limit| set_budget(c, None, limit, None, 0).unwrap_err().to_string();
            assert_eq!(error(0.0), "Enter a monthly budget greater than $0.");
            for limit in [MAX_LIMIT_USD + 1.0, f64::INFINITY] {
                assert_eq!(error(limit), "Enter a monthly budget of $1 billion or less.");
            }
            for percent in [0, 101, 255] {
                assert!(set_budget(c, Some(openai), 10.0, Some(percent), 0).is_err(), "{percent}");
            }
            assert!(set_budget(c, Some(claude), 10.0, None, 0).is_err());
            assert!(set_budget(c, Some(eleven), 10.0, None, 0).is_err());
            assert!(set_budget(c, Some(999), 10.0, None, 0).is_err());
            assert!(list_budgets(c)?.is_empty());
            Ok(())
        })
        .unwrap();
    }

    // -- overview -------------------------------------------------------------

    fn overview(db: &Database, now: i64) -> BudgetOverview {
        db.with_conn(|c| get_budget_overview(c, now)).unwrap()
    }

    #[test]
    fn overview_of_an_empty_database_is_well_formed() {
        let db = Database::open_in_memory().unwrap();
        let o = overview(&db, NOW);
        assert_eq!((o.overall.spent_usd, o.overall.projected_usd), (0.0, None));
        assert!(o.overall.budget.is_none() && o.providers.is_empty());
        assert!(!o.overall.over_alert_threshold && !o.overall.projected_over_budget);
    }

    #[test]
    fn overview_covers_every_cost_provider_and_sums_the_included_ones() {
        let db = Database::open_in_memory().unwrap();
        let openai = add_provider(&db, "openai", "OpenAI");
        let anthropic = add_provider(&db, "anthropic", "Anthropic");
        let hidden = add_provider(&db, "openai", "Client");
        let eleven = add_provider(&db, "elevenlabs", "ElevenLabs");
        add_provider(&db, "claude_code", "Claude");
        for (id, usd) in [(openai, 10.0), (anthropic, 20.0), (hidden, 40.0)] {
            set_steady_cost(&db, id, NOW, 40, usd);
            synced(&db, id, NOW);
        }
        synced(&db, eleven, NOW);
        db.with_conn(|c| {
            c.execute("UPDATE providers SET include_in_totals = 0 WHERE id = ?1", [hidden])?;
            set_budget(c, None, 1000.0, None, 0)?;
            set_budget(c, Some(openai), 275.0, None, 0)
        })
        .unwrap();

        let o = overview(&db, NOW);
        assert_eq!((o.month_start, o.month_end), (ts(2026, 12, 1, 0), ts(2027, 1, 1, 0)));
        assert!(approx(o.month_fraction_elapsed, 22.5 / 31.0));

        let ids: Vec<_> = o.providers.iter().map(|p| p.status.provider_id.unwrap()).collect();
        assert_eq!(ids, vec![openai, anthropic, hidden], "cost providers only, in sort order");

        // Only this month's 22 complete days count, not the 18 before.
        let s = &o.providers[0].status;
        assert!(approx(s.spent_usd, 220.0));
        assert!(approx(s.percent_used.unwrap(), 80.0));
        assert!(s.over_alert_threshold, "exactly 80% reaches the threshold");
        assert!(approx(s.projected_usd.unwrap(), 305.0));
        assert!(s.projected_over_budget && !s.over_budget);
        assert_eq!(s.passes_budget_on, Some(ts(2026, 12, 29, 0)));

        let s = &o.providers[1].status;
        assert!(s.budget.is_none() && s.percent_used.is_none() && !s.over_alert_threshold);
        assert!(approx(s.projected_usd.unwrap(), 610.0));

        assert!(approx(o.overall.spent_usd, 660.0), "the excluded account is left out");
        assert!(approx(o.overall.projected_usd.unwrap(), 915.0));
        assert!(approx(o.overall.percent_used.unwrap(), 66.0));
        assert!(!o.overall.over_alert_threshold && !o.overall.projected_over_budget);

        // A new month starts from zero.
        let jan = overview(&db, ts(2027, 1, 1, 0));
        assert_eq!(jan.overall.spent_usd, 0.0);
        assert!(!jan.providers[0].status.over_alert_threshold);
    }

    #[test]
    fn thresholds_tolerate_floating_point_sums() {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        // 0.1 + 0.2 + … style sums that land just below 8.0.
        for d in 1..=20 {
            set_cost(&db, id, ts(2026, 12, d, 0), 0.4);
        }
        synced(&db, id, NOW);
        db.with_conn(|c| set_budget(c, Some(id), 10.0, Some(80), 0)).unwrap();
        assert!(overview(&db, NOW).providers[0].status.over_alert_threshold);
        db.with_conn(|c| set_budget(c, Some(id), 8.0, Some(100), 0)).unwrap();
        let s = &overview(&db, NOW).providers[0].status;
        assert!(s.over_alert_threshold && !s.over_budget, "exactly at the limit is not over it");
    }

    #[test]
    fn no_projection_while_stored_history_awaits_repair() {
        let db = Database::open_in_memory().unwrap();
        let id = add_provider(&db, "openai", "OpenAI");
        set_steady_cost(&db, id, NOW, 30, 10.0);
        synced(&db, id, NOW);
        assert!(overview(&db, NOW).overall.projected_usd.is_some());
        db.with_conn(|c| {
            c.execute("UPDATE providers SET cost_backfill_from = 1", [])?;
            Ok(())
        })
        .unwrap();
        let o = overview(&db, NOW);
        assert!(o.overall.projected_usd.is_none());
        assert!(approx(o.overall.spent_usd, 220.0));
    }

    #[test]
    fn overview_serializes_flat_provider_rows() {
        let db = Database::open_in_memory().unwrap();
        add_provider(&db, "openai", "OpenAI");
        let json = serde_json::to_value(overview(&db, NOW)).unwrap();
        let row = &json["providers"][0];
        assert_eq!(row["display_name"], "OpenAI");
        assert_eq!(row["spent_usd"], 0.0);
        assert!(row["projected_usd"].is_null() && row["budget"].is_null());
        assert!(json["overall"]["provider_id"].is_null());
    }
}
