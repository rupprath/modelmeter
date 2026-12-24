#![forbid(unsafe_code)]

//! Provider detail query: everything the provider detail screen needs for one
//! provider and one time range, computed in a single call.
//!
//! The result types derive `Serialize` and are sent to the frontend as-is
//! (the Tauri command is a thin wrapper), so field names and doc comments
//! here are the IPC contract.
//!
//! # Time and buckets
//!
//! All timestamps are unix seconds, UTC. Buckets are UTC-aligned — whole UTC
//! hours or whole UTC days — matching how the providers report (OpenAI and
//! Anthropic both bucket usage and cost in UTC). A stored row belongs to the
//! bucket that contains its `bucket_start`.
//!
//! # What is summed where
//!
//! Stored data has mixed granularity: token/request rows are hourly, cost rows
//! are daily. A daily chart can place every row. An hourly chart can only
//! place hourly rows — a day's cost cannot be assigned to an hour — so:
//!
//! - **series** at `Day` granularity include every stored row; at `Hour`
//!   granularity they include only rows stored at hour (or finer) granularity
//!   (`hourly_metrics` says which metrics that leaves)
//! - **totals** (per model and overall) and the **prior-period** cost always
//!   include every stored row in the range, whatever the chart granularity

use std::collections::HashMap;

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::crud;

/// Largest number of buckets one call may return (100 days of hourly data).
pub const MAX_DETAIL_BUCKETS: i64 = 2_400;

/// Chart bucket width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DetailGranularity {
    Hour,
    Day,
}

impl DetailGranularity {
    pub fn seconds(self) -> i64 {
        match self {
            DetailGranularity::Hour => 3_600,
            DetailGranularity::Day => 86_400,
        }
    }
}

/// A chartable metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DetailMetric {
    /// Cost in USD.
    Cost,
    /// Input + output tokens.
    Tokens,
    /// Request count.
    Requests,
}

/// Sums over a set of stored rows. Every field is `None` when no row in the
/// set reported that figure (as opposed to reporting zero) — e.g. `requests`
/// for Anthropic, which does not report request counts, or `cost_usd` for a
/// model that has usage rows but no cost rows.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DetailTotals {
    /// USD.
    pub cost_usd: Option<f64>,
    /// Input tokens as the provider reports them. OpenAI's figure includes
    /// cached input tokens; Anthropic's is uncached input only.
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    /// Tokens written to the prompt cache (Anthropic). `None` for OpenAI.
    pub cache_creation_tokens: Option<i64>,
    /// Tokens read from the prompt cache.
    pub cache_read_tokens: Option<i64>,
    pub requests: Option<i64>,
}

/// Per-bucket values for one model, each array the same length as
/// `ProviderDetail::buckets` and aligned to it index for index. Buckets with
/// no stored data hold 0.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelSeries {
    /// USD per bucket.
    pub cost_usd: Vec<f64>,
    /// `input_tokens + output_tokens` per bucket.
    pub tokens: Vec<i64>,
    pub input_tokens: Vec<i64>,
    pub output_tokens: Vec<i64>,
    pub requests: Vec<i64>,
}

/// One model's (or non-model cost label's) share of the range.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelDetail {
    /// Model identifier as reported by the provider, or a readable label for
    /// cost that belongs to no model (e.g. `"Web search"`,
    /// `"web search tool calls"`, `"Other"`). An empty string means usage the
    /// provider did not attribute to any model.
    pub model: String,
    /// Sums over the whole range, all stored granularities.
    pub totals: DetailTotals,
    /// This model's fraction of the range's total cost, 0–1. `None` when the
    /// range has no cost at all.
    pub cost_share: Option<f64>,
    pub series: ModelSeries,
}

/// Cost for the period of equal length immediately before the range.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PriorPeriod {
    /// Inclusive start (unix seconds UTC) = `since - (until - since)`.
    pub since: i64,
    /// Exclusive end (unix seconds UTC) = the range's `since`.
    pub until: i64,
    /// Total cost in USD, or `None` when no cost row is stored for the prior
    /// period (so no comparison can be made). Compare with
    /// `ProviderDetail::earliest_data_at` to tell whether stored history
    /// covers the whole prior period.
    pub cost_usd: Option<f64>,
}

/// Result of `get_provider_detail`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProviderDetail {
    pub provider_id: i64,
    pub granularity: DetailGranularity,
    /// Width of one bucket in seconds: 3600 or 86400.
    pub bucket_seconds: i64,
    /// Inclusive start of the range actually used (unix seconds UTC): the
    /// requested start floored to a bucket boundary.
    pub since: i64,
    /// Exclusive end of the range actually used (unix seconds UTC): the
    /// requested end rounded up to a bucket boundary.
    pub until: i64,
    /// Start of every bucket in the range, ascending and continuous —
    /// buckets with no data are included. `buckets[i] = since + i *
    /// bucket_seconds`.
    pub buckets: Vec<i64>,
    /// Per-model totals and series, sorted by total cost descending (then
    /// tokens descending, then name). Models with no cost, tokens or requests
    /// in the range are omitted.
    pub models: Vec<ModelDetail>,
    /// Sums over all models for the range, all stored granularities.
    pub totals: DetailTotals,
    /// Length of the range in days (`(until - since) / 86400`).
    pub days: f64,
    /// `totals.cost_usd / days`. `None` when the range has no cost data.
    pub avg_cost_per_day_usd: Option<f64>,
    pub prior: PriorPeriod,
    /// Metrics this provider has any stored data for (at any granularity,
    /// over all time, not just this range).
    pub available_metrics: Vec<DetailMetric>,
    /// Metrics this provider has stored at hourly granularity, i.e. the ones
    /// an hourly chart can show. Empty when nothing is stored hourly.
    pub hourly_metrics: Vec<DetailMetric>,
    /// Point up to which cost data is stored (unix seconds UTC): the end of
    /// the latest bucket holding cost, capped at the time that bucket was
    /// last fetched (a still-open bucket only covers up to its fetch).
    /// `None` when no cost is stored.
    pub cost_data_through: Option<i64>,
    /// Same as `cost_data_through`, for token/request data.
    pub usage_data_through: Option<i64>,
    /// `bucket_start` of the oldest stored row for this provider (unix
    /// seconds UTC). `None` when nothing is stored.
    pub earliest_data_at: Option<i64>,
    /// When a sync last succeeded (unix seconds UTC), or `None` if never.
    pub last_sync_succeeded_at: Option<i64>,
    /// When a sync was last attempted (unix seconds UTC), or `None` if never.
    pub last_sync_attempted_at: Option<i64>,
    /// `"ok"` | `"failed"` | `"never"`.
    pub last_sync_status: String,
}

fn add_opt<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, None) => a,
        (None, b) => b,
    }
}

impl DetailTotals {
    fn add(&mut self, other: &DetailTotals) {
        self.cost_usd = add_opt(self.cost_usd, other.cost_usd);
        self.input_tokens = add_opt(self.input_tokens, other.input_tokens);
        self.output_tokens = add_opt(self.output_tokens, other.output_tokens);
        self.cache_creation_tokens =
            add_opt(self.cache_creation_tokens, other.cache_creation_tokens);
        self.cache_read_tokens = add_opt(self.cache_read_tokens, other.cache_read_tokens);
        self.requests = add_opt(self.requests, other.requests);
    }

    /// True when the set holds nothing worth a table row.
    fn is_empty(&self) -> bool {
        self.cost_usd.unwrap_or(0.0) == 0.0
            && self.input_tokens.unwrap_or(0) == 0
            && self.output_tokens.unwrap_or(0) == 0
            && self.cache_creation_tokens.unwrap_or(0) == 0
            && self.cache_read_tokens.unwrap_or(0) == 0
            && self.requests.unwrap_or(0) == 0
    }
}

/// Computes the provider detail for `[since, until)`.
///
/// `since`/`until` are unix seconds UTC and are widened to bucket boundaries
/// (`since` floored, `until` rounded up). Pass a UTC-day-aligned range to get
/// identical totals from the `Hour` and `Day` granularities.
///
/// Errors if the provider does not exist, the range is empty, or it spans
/// more than `MAX_DETAIL_BUCKETS` buckets.
pub fn get_provider_detail(
    conn: &Connection,
    provider_id: i64,
    since: i64,
    until: i64,
    granularity: DetailGranularity,
) -> Result<ProviderDetail> {
    let provider = crud::get_provider(conn, provider_id)?
        .ok_or_else(|| anyhow::anyhow!("provider {provider_id} not found"))?;

    let width = granularity.seconds();
    if until <= since {
        anyhow::bail!("empty time range: until ({until}) must be after since ({since})");
    }
    let since = since.div_euclid(width) * width;
    let until = (until + width - 1).div_euclid(width) * width;
    let bucket_count = (until - since) / width;
    if bucket_count > MAX_DETAIL_BUCKETS {
        anyhow::bail!(
            "time range too long: {bucket_count} buckets at this granularity \
             (maximum {MAX_DETAIL_BUCKETS})"
        );
    }
    let bucket_count = bucket_count as usize;
    let buckets: Vec<i64> = (0..bucket_count as i64).map(|i| since + i * width).collect();

    // -- Per-model totals: every stored row in the range --------------------
    let mut totals_by_model: Vec<(String, DetailTotals)> = {
        let mut stmt = conn
            .prepare(
                "SELECT model,
                        SUM(cost_usd), SUM(input_tokens), SUM(output_tokens),
                        SUM(cache_creation_tokens), SUM(cache_read_tokens),
                        SUM(request_count)
                 FROM usage_records
                 WHERE provider_id = ?1 AND bucket_start >= ?2 AND bucket_start < ?3
                 GROUP BY model",
            )
            .context("prepare detail totals")?;
        let rows = stmt
            .query_map(params![provider_id, since, until], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    DetailTotals {
                        cost_usd: row.get(1)?,
                        input_tokens: row.get(2)?,
                        output_tokens: row.get(3)?,
                        cache_creation_tokens: row.get(4)?,
                        cache_read_tokens: row.get(5)?,
                        requests: row.get(6)?,
                    },
                ))
            })
            .context("query detail totals")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("read detail totals")?;
        rows
    };
    totals_by_model.retain(|(_, t)| !t.is_empty());

    let tokens_of = |t: &DetailTotals| t.input_tokens.unwrap_or(0) + t.output_tokens.unwrap_or(0);
    totals_by_model.sort_by(|(name_a, a), (name_b, b)| {
        b.cost_usd
            .unwrap_or(0.0)
            .total_cmp(&a.cost_usd.unwrap_or(0.0))
            .then_with(|| tokens_of(b).cmp(&tokens_of(a)))
            .then_with(|| name_a.cmp(name_b))
    });

    let mut totals = DetailTotals::default();
    for (_, t) in &totals_by_model {
        totals.add(t);
    }

    // -- Series: rows that can be placed in a bucket of this width ----------
    let mut series: HashMap<String, ModelSeries> = totals_by_model
        .iter()
        .map(|(model, _)| {
            (
                model.clone(),
                ModelSeries {
                    cost_usd: vec![0.0; bucket_count],
                    tokens: vec![0; bucket_count],
                    input_tokens: vec![0; bucket_count],
                    output_tokens: vec![0; bucket_count],
                    requests: vec![0; bucket_count],
                },
            )
        })
        .collect();
    {
        // An hourly chart cannot place a day-granularity row.
        let granularity_filter = match granularity {
            DetailGranularity::Hour => "AND bucket_granularity IN ('hour', 'minute')",
            DetailGranularity::Day => "",
        };
        let mut stmt = conn
            .prepare(&format!(
                "SELECT model, (bucket_start / ?4) * ?4 AS bucket,
                        SUM(cost_usd), SUM(input_tokens), SUM(output_tokens),
                        SUM(request_count)
                 FROM usage_records
                 WHERE provider_id = ?1 AND bucket_start >= ?2 AND bucket_start < ?3
                       {granularity_filter}
                 GROUP BY model, bucket"
            ))
            .context("prepare detail series")?;
        let rows = stmt
            .query_map(params![provider_id, since, until, width], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                ))
            })
            .context("query detail series")?;
        for row in rows {
            let (model, bucket, cost, input, output, requests) =
                row.context("read detail series row")?;
            let Some(s) = series.get_mut(&model) else { continue };
            let idx = ((bucket - since) / width) as usize;
            if idx >= bucket_count {
                continue;
            }
            let input = input.unwrap_or(0);
            let output = output.unwrap_or(0);
            s.cost_usd[idx] = cost.unwrap_or(0.0);
            s.input_tokens[idx] = input;
            s.output_tokens[idx] = output;
            s.tokens[idx] = input + output;
            s.requests[idx] = requests.unwrap_or(0);
        }
    }

    let total_cost = totals.cost_usd.filter(|c| *c != 0.0);
    let models: Vec<ModelDetail> = totals_by_model
        .into_iter()
        .map(|(model, t)| {
            let series = series.remove(&model).expect("series created for every model");
            ModelDetail {
                cost_share: total_cost.map(|total| t.cost_usd.unwrap_or(0.0) / total),
                model,
                totals: t,
                series,
            }
        })
        .collect();

    // -- Prior period -------------------------------------------------------
    let prior_since = since - (until - since);
    let prior_cost: Option<f64> = conn
        .query_row(
            "SELECT SUM(cost_usd) FROM usage_records
             WHERE provider_id = ?1 AND bucket_start >= ?2 AND bucket_start < ?3",
            params![provider_id, prior_since, since],
            |row| row.get(0),
        )
        .context("query prior-period cost")?;

    // -- Facts about everything stored for this provider --------------------
    struct Facts {
        any: [bool; 3],
        hourly: [bool; 3],
        cost_through: Option<i64>,
        usage_through: Option<i64>,
        earliest: Option<i64>,
    }
    let facts = conn
        .query_row(
            "SELECT
                COALESCE(MAX(cost_usd IS NOT NULL), 0),
                COALESCE(MAX(input_tokens IS NOT NULL OR output_tokens IS NOT NULL), 0),
                COALESCE(MAX(request_count IS NOT NULL), 0),
                COALESCE(MAX(bucket_granularity IN ('hour', 'minute')
                             AND cost_usd IS NOT NULL), 0),
                COALESCE(MAX(bucket_granularity IN ('hour', 'minute')
                             AND (input_tokens IS NOT NULL OR output_tokens IS NOT NULL)), 0),
                COALESCE(MAX(bucket_granularity IN ('hour', 'minute')
                             AND request_count IS NOT NULL), 0),
                MAX(CASE WHEN cost_usd IS NOT NULL
                         THEN MIN(bucket_end, fetched_at) END),
                MAX(CASE WHEN input_tokens IS NOT NULL OR output_tokens IS NOT NULL
                              OR request_count IS NOT NULL
                         THEN MIN(bucket_end, fetched_at) END),
                MIN(bucket_start)
             FROM usage_records
             WHERE provider_id = ?1",
            [provider_id],
            |row| {
                Ok(Facts {
                    any: [row.get(0)?, row.get(1)?, row.get(2)?],
                    hourly: [row.get(3)?, row.get(4)?, row.get(5)?],
                    cost_through: row.get(6)?,
                    usage_through: row.get(7)?,
                    earliest: row.get(8)?,
                })
            },
        )
        .context("query provider data facts")?;

    const METRICS: [DetailMetric; 3] =
        [DetailMetric::Cost, DetailMetric::Tokens, DetailMetric::Requests];
    let pick = |flags: [bool; 3]| -> Vec<DetailMetric> {
        METRICS.iter().zip(flags).filter(|(_, on)| *on).map(|(m, _)| *m).collect()
    };

    let days = (until - since) as f64 / 86_400.0;

    Ok(ProviderDetail {
        provider_id,
        granularity,
        bucket_seconds: width,
        since,
        until,
        buckets,
        models,
        avg_cost_per_day_usd: totals.cost_usd.map(|c| c / days),
        totals,
        days,
        prior: PriorPeriod { since: prior_since, until: since, cost_usd: prior_cost },
        available_metrics: pick(facts.any),
        hourly_metrics: pick(facts.hourly),
        cost_data_through: facts.cost_through,
        usage_data_through: facts.usage_through,
        earliest_data_at: facts.earliest,
        last_sync_succeeded_at: provider.last_sync_succeeded_at,
        last_sync_attempted_at: provider.last_sync_attempted_at,
        last_sync_status: provider.last_sync_status,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crud::{create_provider, upsert_usage_records, NewProvider};
    use crate::db::Database;
    use crate::providers::{BucketGranularity, CostSource, UsageRecord};

    const DAY: i64 = 86_400;
    const HOUR: i64 = 3_600;
    /// 2026-03-01T00:00:00Z — a UTC midnight.
    const D0: i64 = 1_772_323_200;

    fn setup() -> (Database, i64) {
        let db = Database::open_in_memory().unwrap();
        let pid = db
            .with_conn(|c| {
                create_provider(
                    c,
                    &NewProvider {
                        provider_type: "openai",
                        display_name: "OpenAI",
                        account_label: None,
                        keystore_account: Some("openai"),
                        key_hint: None,
                        created_at: 1_000,
                    },
                )
            })
            .unwrap();
        (db, pid)
    }

    fn tokens(pid: i64, model: &str, start: i64, input: i64, output: i64, requests: i64) -> UsageRecord {
        UsageRecord {
            id: 0,
            provider_id: pid,
            provider: "openai".into(),
            model: model.into(),
            bucket_start: start,
            bucket_end: start + HOUR,
            bucket_granularity: BucketGranularity::Hour,
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_creation_tokens: None,
            cache_read_tokens: Some(0),
            request_count: Some(requests),
            cost_usd: None,
            cost_source: CostSource::Reported,
            provider_metadata: None,
            fetched_at: start + 10 * DAY,
        }
    }

    fn cost(pid: i64, model: &str, day_start: i64, usd: f64) -> UsageRecord {
        UsageRecord {
            id: 0,
            provider_id: pid,
            provider: "openai".into(),
            model: model.into(),
            bucket_start: day_start,
            bucket_end: day_start + DAY,
            bucket_granularity: BucketGranularity::Day,
            input_tokens: None,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            request_count: None,
            cost_usd: Some(usd),
            cost_source: CostSource::Reported,
            provider_metadata: None,
            fetched_at: day_start + 10 * DAY,
        }
    }

    /// Writes one batch, as a sync does. Cost rows for the same day must go
    /// in the same call: a batch is authoritative for the cost of the buckets
    /// it prices (see `upsert_usage_records`).
    fn write(db: &Database, records: Vec<UsageRecord>) {
        db.with_transaction(|tx| {
            upsert_usage_records(tx, &records)?;
            Ok(())
        })
        .unwrap();
    }

    fn detail(db: &Database, pid: i64, since: i64, until: i64, g: DetailGranularity) -> ProviderDetail {
        db.with_conn(|c| get_provider_detail(c, pid, since, until, g)).unwrap()
    }

    /// Three days of data: tokens hourly, cost daily, two models plus a
    /// non-model cost label. Day 1 (the middle day) is left empty.
    fn seed(db: &Database, pid: i64) {
        write(
            db,
            vec![
                // Day 0
                tokens(pid, "gpt-4o", D0 + 2 * HOUR, 1_000, 200, 3),
                tokens(pid, "gpt-4o", D0 + 5 * HOUR, 500, 100, 2),
                tokens(pid, "gpt-4o-mini", D0 + 5 * HOUR, 300, 30, 1),
                cost(pid, "gpt-4o", D0, 2.50),
                cost(pid, "gpt-4o-mini", D0, 0.10),
                cost(pid, "web search tool calls", D0, 0.40),
                // Day 2
                tokens(pid, "gpt-4o", D0 + 2 * DAY + 23 * HOUR, 2_000, 400, 4),
                cost(pid, "gpt-4o", D0 + 2 * DAY, 4.00),
            ],
        );
    }

    #[test]
    fn daily_buckets_are_continuous_and_include_empty_days() {
        let (db, pid) = setup();
        seed(&db, pid);
        let d = detail(&db, pid, D0, D0 + 3 * DAY, DetailGranularity::Day);

        assert_eq!(d.bucket_seconds, DAY);
        assert_eq!(d.buckets, vec![D0, D0 + DAY, D0 + 2 * DAY]);
        assert_eq!(d.days, 3.0);
        for m in &d.models {
            assert_eq!(m.series.cost_usd.len(), 3, "{}", m.model);
            assert_eq!(m.series.tokens.len(), 3);
            assert_eq!(m.series.input_tokens.len(), 3);
            assert_eq!(m.series.output_tokens.len(), 3);
            assert_eq!(m.series.requests.len(), 3);
        }
    }

    #[test]
    fn daily_series_are_aligned_to_buckets_per_metric() {
        let (db, pid) = setup();
        seed(&db, pid);
        let d = detail(&db, pid, D0, D0 + 3 * DAY, DetailGranularity::Day);

        let gpt = d.models.iter().find(|m| m.model == "gpt-4o").unwrap();
        assert_eq!(gpt.series.cost_usd, vec![2.50, 0.0, 4.00]);
        // Hourly token rows roll up into their UTC day.
        assert_eq!(gpt.series.input_tokens, vec![1_500, 0, 2_000]);
        assert_eq!(gpt.series.output_tokens, vec![300, 0, 400]);
        assert_eq!(gpt.series.tokens, vec![1_800, 0, 2_400]);
        assert_eq!(gpt.series.requests, vec![5, 0, 4]);

        let search = d.models.iter().find(|m| m.model == "web search tool calls").unwrap();
        assert_eq!(search.series.cost_usd, vec![0.40, 0.0, 0.0]);
        assert_eq!(search.series.tokens, vec![0, 0, 0]);
    }

    #[test]
    fn models_sorted_by_cost_desc_with_totals_and_share() {
        let (db, pid) = setup();
        seed(&db, pid);
        let d = detail(&db, pid, D0, D0 + 3 * DAY, DetailGranularity::Day);

        let names: Vec<&str> = d.models.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(names, vec!["gpt-4o", "web search tool calls", "gpt-4o-mini"]);

        let gpt = &d.models[0];
        assert_eq!(gpt.totals.cost_usd, Some(6.50));
        assert_eq!(gpt.totals.input_tokens, Some(3_500));
        assert_eq!(gpt.totals.output_tokens, Some(700));
        assert_eq!(gpt.totals.requests, Some(9));

        // A cost-only label reports "no data" for tokens and requests, not 0.
        let search = &d.models[1];
        assert_eq!(search.totals.input_tokens, None);
        assert_eq!(search.totals.requests, None);

        assert!((d.totals.cost_usd.unwrap() - 7.00).abs() < 1e-9);
        assert_eq!(d.totals.input_tokens, Some(3_800));
        assert_eq!(d.totals.output_tokens, Some(730));
        assert_eq!(d.totals.requests, Some(10));
        assert!((d.avg_cost_per_day_usd.unwrap() - 7.00 / 3.0).abs() < 1e-9);

        assert!((gpt.cost_share.unwrap() - 6.50 / 7.00).abs() < 1e-9);
        let share_sum: f64 = d.models.iter().map(|m| m.cost_share.unwrap()).sum();
        assert!((share_sum - 1.0).abs() < 1e-9);
    }

    #[test]
    fn hourly_series_place_hourly_rows_only_but_totals_keep_daily_cost() {
        let (db, pid) = setup();
        seed(&db, pid);
        let d = detail(&db, pid, D0, D0 + DAY, DetailGranularity::Hour);

        assert_eq!(d.bucket_seconds, HOUR);
        assert_eq!(d.buckets.len(), 24);
        assert_eq!(d.buckets[0], D0);
        assert_eq!(d.buckets[23], D0 + 23 * HOUR);

        let gpt = d.models.iter().find(|m| m.model == "gpt-4o").unwrap();
        let mut expected_tokens = vec![0i64; 24];
        expected_tokens[2] = 1_200;
        expected_tokens[5] = 600;
        assert_eq!(gpt.series.tokens, expected_tokens);
        let mut expected_requests = vec![0i64; 24];
        expected_requests[2] = 3;
        expected_requests[5] = 2;
        assert_eq!(gpt.series.requests, expected_requests);

        // Cost is stored per day: it cannot be drawn per hour…
        assert!(gpt.series.cost_usd.iter().all(|c| *c == 0.0));
        // …but the day's totals are unchanged by the chart granularity.
        assert_eq!(gpt.totals.cost_usd, Some(2.50));
        assert!((d.totals.cost_usd.unwrap() - 3.00).abs() < 1e-9);

        assert_eq!(d.hourly_metrics, vec![DetailMetric::Tokens, DetailMetric::Requests]);
        assert_eq!(
            d.available_metrics,
            vec![DetailMetric::Cost, DetailMetric::Tokens, DetailMetric::Requests]
        );
    }

    #[test]
    fn hour_and_day_granularity_agree_on_totals_for_a_day_aligned_range() {
        let (db, pid) = setup();
        seed(&db, pid);
        let by_day = detail(&db, pid, D0, D0 + 3 * DAY, DetailGranularity::Day);
        let by_hour = detail(&db, pid, D0, D0 + 3 * DAY, DetailGranularity::Hour);
        assert_eq!(by_day.totals, by_hour.totals);
        assert_eq!(by_hour.buckets.len(), 72);
    }

    #[test]
    fn range_is_widened_to_bucket_boundaries() {
        let (db, pid) = setup();
        seed(&db, pid);
        // 01:30 on day 0 .. 00:30 on day 2 → days 0, 1 and 2 in full.
        let d = detail(&db, pid, D0 + 5_400, D0 + 2 * DAY + 1_800, DetailGranularity::Day);
        assert_eq!(d.since, D0);
        assert_eq!(d.until, D0 + 3 * DAY);
        assert_eq!(d.buckets.len(), 3);

        let h = detail(&db, pid, D0 + 5_400, D0 + 3 * HOUR + 1, DetailGranularity::Hour);
        assert_eq!(h.since, D0 + HOUR);
        assert_eq!(h.until, D0 + 4 * HOUR);
        assert_eq!(h.buckets, vec![D0 + HOUR, D0 + 2 * HOUR, D0 + 3 * HOUR]);
    }

    #[test]
    fn prior_period_is_the_equal_length_window_before_the_range() {
        let (db, pid) = setup();
        seed(&db, pid);

        // Range = day 2 only → prior = day 1 (no rows) → null.
        let d = detail(&db, pid, D0 + 2 * DAY, D0 + 3 * DAY, DetailGranularity::Day);
        assert_eq!(d.prior.since, D0 + DAY);
        assert_eq!(d.prior.until, D0 + 2 * DAY);
        assert_eq!(d.prior.cost_usd, None, "no cost rows in the prior period");
        assert_eq!(d.totals.cost_usd, Some(4.00));

        // Range = days 1–2 → prior = days -1..0, which holds day 0's cost.
        let d = detail(&db, pid, D0 + DAY, D0 + 3 * DAY, DetailGranularity::Day);
        assert_eq!(d.prior.since, D0 - DAY);
        assert_eq!(d.prior.until, D0 + DAY);
        assert!((d.prior.cost_usd.unwrap() - 3.00).abs() < 1e-9);
    }

    #[test]
    fn data_through_and_earliest_reflect_everything_stored() {
        let (db, pid) = setup();
        seed(&db, pid);
        let d = detail(&db, pid, D0, D0 + DAY, DetailGranularity::Day);

        // Latest cost bucket is day 2; latest usage bucket is its 23:00 hour.
        assert_eq!(d.cost_data_through, Some(D0 + 3 * DAY));
        assert_eq!(d.usage_data_through, Some(D0 + 3 * DAY));
        assert_eq!(d.earliest_data_at, Some(D0));
    }

    #[test]
    fn data_through_is_capped_at_fetch_time_for_an_open_bucket() {
        let (db, pid) = setup();
        // Today's cost bucket, fetched at 14:00 — it only covers up to then.
        let mut r = cost(pid, "gpt-4o", D0, 1.0);
        r.fetched_at = D0 + 14 * HOUR;
        write(&db, vec![r]);
        let d = detail(&db, pid, D0, D0 + DAY, DetailGranularity::Day);
        assert_eq!(d.cost_data_through, Some(D0 + 14 * HOUR));
        assert_eq!(d.usage_data_through, None, "no token or request rows stored");
    }

    #[test]
    fn provider_without_data_returns_empty_but_well_formed_detail() {
        let (db, pid) = setup();
        let d = detail(&db, pid, D0, D0 + 7 * DAY, DetailGranularity::Day);
        assert_eq!(d.buckets.len(), 7);
        assert!(d.models.is_empty());
        assert_eq!(d.totals, DetailTotals::default());
        assert_eq!(d.avg_cost_per_day_usd, None);
        assert_eq!(d.prior.cost_usd, None);
        assert!(d.available_metrics.is_empty());
        assert!(d.hourly_metrics.is_empty());
        assert_eq!(d.cost_data_through, None);
        assert_eq!(d.earliest_data_at, None);
        assert_eq!(d.last_sync_status, "never");
    }

    #[test]
    fn models_with_only_zero_rows_are_omitted() {
        let (db, pid) = setup();
        write(&db, vec![tokens(pid, "", D0, 0, 0, 0), tokens(pid, "gpt-4o", D0, 10, 5, 1)]);
        let d = detail(&db, pid, D0, D0 + DAY, DetailGranularity::Day);
        let names: Vec<&str> = d.models.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(names, vec!["gpt-4o"]);
        // No cost anywhere → no share can be computed.
        assert_eq!(d.models[0].cost_share, None);
        assert_eq!(d.totals.cost_usd, None);
    }

    #[test]
    fn only_the_requested_provider_is_counted() {
        let (db, pid) = setup();
        seed(&db, pid);
        let other = db
            .with_conn(|c| {
                create_provider(
                    c,
                    &NewProvider {
                        provider_type: "openai",
                        display_name: "OpenAI (second account)",
                        account_label: Some("Work"),
                        keystore_account: Some("openai-0000000000000000"),
                        key_hint: None,
                        created_at: 2_000,
                    },
                )
            })
            .unwrap();
        write(&db, vec![cost(other, "gpt-4o", D0, 100.0)]);

        let d = detail(&db, pid, D0, D0 + 3 * DAY, DetailGranularity::Day);
        assert!((d.totals.cost_usd.unwrap() - 7.00).abs() < 1e-9);
        let o = detail(&db, other, D0, D0 + 3 * DAY, DetailGranularity::Day);
        assert_eq!(o.totals.cost_usd, Some(100.0));
    }

    #[test]
    fn rejects_empty_unknown_and_oversized_requests() {
        let (db, pid) = setup();
        let err = |since, until, g| {
            db.with_conn(|c| get_provider_detail(c, pid, since, until, g)).unwrap_err().to_string()
        };
        assert!(err(D0, D0, DetailGranularity::Day).contains("empty time range"));
        assert!(err(D0, D0 + 101 * DAY, DetailGranularity::Hour).contains("too long"));
        // 100 days hourly is exactly the limit.
        detail(&db, pid, D0, D0 + 100 * DAY, DetailGranularity::Hour);

        let missing = db
            .with_conn(|c| get_provider_detail(c, 9_999, D0, D0 + DAY, DetailGranularity::Day))
            .unwrap_err()
            .to_string();
        assert!(missing.contains("not found"));
    }

    #[test]
    fn serializes_with_lowercase_enums() {
        let (db, pid) = setup();
        seed(&db, pid);
        let d = detail(&db, pid, D0, D0 + DAY, DetailGranularity::Hour);
        let json = serde_json::to_value(&d).unwrap();
        assert_eq!(json["granularity"], "hour");
        assert_eq!(json["hourly_metrics"], serde_json::json!(["tokens", "requests"]));
        assert_eq!(json["prior"]["cost_usd"], serde_json::Value::Null);
    }
}
