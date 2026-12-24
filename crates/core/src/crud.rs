#![forbid(unsafe_code)]

//! CRUD operations and widget query primitives.
//!
//! Every function takes a `&Connection` (or any type that `Deref`s to it,
//! such as `Transaction<'_>`). Callers use `Database::with_conn` for simple
//! reads and writes, and `Database::with_transaction` when atomicity is needed
//! (e.g. the sync engine's per-provider write batch).

use anyhow::{Context, Result};
use rusqlite::{params, Connection};

use crate::providers::{merge_usage_records, Balance, BalanceShape, ProviderRow, UsageRecord};

// ---------------------------------------------------------------------------
// Supplementary types
// ---------------------------------------------------------------------------

/// A row from the `balances` table.
#[derive(Debug, Clone)]
pub struct BalanceRow {
    pub id: i64,
    pub provider_id: i64,
    pub amount_usd: Option<f64>,
    pub shape: BalanceShape,
    pub note: Option<String>,
    pub as_of: i64,
    pub fetched_at: i64,
}

/// Aggregated usage figures across all models for a provider and time window.
#[derive(Debug, Clone)]
pub struct UsageSummary {
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub total_cache_creation_tokens: i64,
    pub total_cache_read_tokens: i64,
    pub total_cost_usd: f64,
    pub total_request_count: i64,
}

/// One day's credit total for a credit-denominated provider (e.g. ElevenLabs).
/// `bucket_start` is unix UTC seconds at 00:00 of the day. `credits` is the
/// sum extracted from `usage_records.provider_metadata` for that day.
#[derive(Debug, Clone)]
pub struct DayCredits {
    pub bucket_start: i64,
    pub credits: i64,
}

// ---------------------------------------------------------------------------
// Provider CRUD
// ---------------------------------------------------------------------------

/// Column list shared by every provider read; must match `provider_from_row`.
const PROVIDER_COLUMNS: &str = "id, provider_type, display_name,
        last_sync_attempted_at, last_sync_succeeded_at, last_sync_status,
        created_at, account_label, sort_order, include_in_totals, sync_paused,
        keystore_account, key_hint, last_error_kind, last_error_message,
        last_error_detail, failing_since, consecutive_failures,
        cost_backfill_from, cost_backfill_tried_at";

fn provider_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProviderRow> {
    Ok(ProviderRow {
        id: row.get(0)?,
        provider_type: row.get(1)?,
        display_name: row.get(2)?,
        last_sync_attempted_at: row.get(3)?,
        last_sync_succeeded_at: row.get(4)?,
        last_sync_status: row.get(5)?,
        created_at: row.get(6)?,
        account_label: row.get(7)?,
        sort_order: row.get(8)?,
        include_in_totals: row.get(9)?,
        sync_paused: row.get(10)?,
        keystore_account: row.get(11)?,
        key_hint: row.get(12)?,
        last_error_kind: row.get(13)?,
        last_error_message: row.get(14)?,
        last_error_detail: row.get(15)?,
        failing_since: row.get(16)?,
        consecutive_failures: row.get(17)?,
        cost_backfill_from: row.get(18)?,
        cost_backfill_tried_at: row.get(19)?,
    })
}

/// Fields for a new provider row.
#[derive(Debug, Clone)]
pub struct NewProvider<'a> {
    /// Provider type slug (e.g. `"openai"`).
    pub provider_type: &'a str,
    pub display_name: &'a str,
    /// Optional label distinguishing accounts of the same type (e.g. "Work").
    pub account_label: Option<&'a str>,
    /// Account name of this row's secret in the OS keystore; `None` for
    /// providers without a key. Must be unique to this row.
    pub keystore_account: Option<&'a str>,
    /// Last four characters of the key, for display.
    pub key_hint: Option<&'a str>,
    pub created_at: i64,
}

/// Inserts a new provider row at the end of the sort order and returns the
/// new `id`.
///
/// Several rows of the same provider type are allowed. A `claude_code` row also
/// needs its `claude_subscriptions` row (`subscriptions::store::insert`),
/// inserted in the same transaction.
pub fn create_provider(conn: &Connection, new: &NewProvider<'_>) -> Result<i64> {
    conn.execute(
        "INSERT INTO providers
             (provider_type, display_name, account_label, keystore_account,
              key_hint, created_at, sort_order)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6,
                 (SELECT COALESCE(MAX(sort_order), -1) + 1 FROM providers))",
        params![
            new.provider_type,
            new.display_name,
            new.account_label,
            new.keystore_account,
            new.key_hint,
            new.created_at,
        ],
    )
    .context("insert provider")?;
    Ok(conn.last_insert_rowid())
}

/// Returns all providers in the user's sort order (`sort_order`, then `id`).
pub fn list_providers(conn: &Connection) -> Result<Vec<ProviderRow>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {PROVIDER_COLUMNS} FROM providers ORDER BY sort_order ASC, id ASC"
        ))
        .context("prepare list_providers")?;
    let rows = stmt
        .query_map([], provider_from_row)
        .context("query list_providers")?;
    rows.map(|r| r.context("read provider row")).collect()
}

/// Returns a single provider by id, or `None` if not found.
pub fn get_provider(conn: &Connection, id: i64) -> Result<Option<ProviderRow>> {
    let mut stmt = conn
        .prepare(&format!("SELECT {PROVIDER_COLUMNS} FROM providers WHERE id = ?1"))
        .context("prepare get_provider")?;
    let mut rows = stmt
        .query_map([id], provider_from_row)
        .context("query get_provider")?;
    rows.next().transpose().context("read provider row")
}

/// Number of provider rows of the given type.
pub fn count_providers_of_type(conn: &Connection, provider_type: &str) -> Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM providers WHERE provider_type = ?1",
        [provider_type],
        |r| r.get(0),
    )
    .context("count providers of type")
}

/// Deletes a provider by id (cascade-deletes its usage records and balances).
/// Returns `true` if a row was deleted.
pub fn delete_provider(conn: &Connection, id: i64) -> Result<bool> {
    let affected = conn
        .execute("DELETE FROM providers WHERE id = ?1", [id])
        .context("delete provider")?;
    Ok(affected > 0)
}

/// User-editable provider settings. Every field is optional: `None` leaves
/// the stored value unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderUpdate {
    pub display_name: Option<String>,
    /// `Some(None)` clears the label; `Some(Some(s))` sets it.
    pub account_label: Option<Option<String>>,
    pub include_in_totals: Option<bool>,
    pub sync_paused: Option<bool>,
}

/// Applies a `ProviderUpdate`. Returns `true` if the provider exists.
pub fn update_provider(conn: &Connection, id: i64, update: &ProviderUpdate) -> Result<bool> {
    let set_label = update.account_label.is_some();
    let label = update.account_label.clone().flatten();
    let affected = conn
        .execute(
            "UPDATE providers
             SET display_name      = COALESCE(?1, display_name),
                 account_label     = CASE WHEN ?2 THEN ?3 ELSE account_label END,
                 include_in_totals = COALESCE(?4, include_in_totals),
                 sync_paused       = COALESCE(?5, sync_paused)
             WHERE id = ?6",
            params![
                update.display_name,
                set_label,
                label,
                update.include_in_totals,
                update.sync_paused,
                id,
            ],
        )
        .context("update provider")?;
    Ok(affected > 0)
}

/// Rewrites every provider's `sort_order` so that rows list in the order of
/// `ordered_ids`.
///
/// `ordered_ids` must contain every existing provider id exactly once;
/// anything else (a missing, unknown or repeated id) is rejected and nothing
/// is changed. Call inside a transaction so a mid-way failure cannot leave a
/// half-applied order.
pub fn reorder_providers(conn: &Connection, ordered_ids: &[i64]) -> Result<()> {
    let mut existing: Vec<i64> = {
        let mut stmt = conn
            .prepare("SELECT id FROM providers")
            .context("prepare reorder_providers")?;
        let ids = stmt
            .query_map([], |r| r.get(0))
            .context("query provider ids")?
            .collect::<rusqlite::Result<Vec<i64>>>()
            .context("read provider ids")?;
        ids
    };
    let mut requested = ordered_ids.to_vec();
    existing.sort_unstable();
    requested.sort_unstable();
    if existing != requested {
        anyhow::bail!(
            "reorder must list every provider exactly once (have {} providers, got {} ids)",
            existing.len(),
            ordered_ids.len()
        );
    }

    let mut stmt = conn
        .prepare("UPDATE providers SET sort_order = ?1 WHERE id = ?2")
        .context("prepare sort_order update")?;
    for (position, id) in ordered_ids.iter().enumerate() {
        stmt.execute(params![position as i64, id])
            .context("update sort_order")?;
    }
    Ok(())
}

/// Stores (or clears) the provider's key display hint.
pub fn set_provider_key_hint(conn: &Connection, id: i64, hint: Option<&str>) -> Result<()> {
    conn.execute("UPDATE providers SET key_hint = ?1 WHERE id = ?2", params![hint, id])
        .context("set provider key hint")?;
    Ok(())
}

/// Stores the key display hint only if the row has none yet. Used to backfill
/// rows that predate key hints, the first time their key is read anyway.
pub fn set_provider_key_hint_if_missing(conn: &Connection, id: i64, hint: &str) -> Result<()> {
    conn.execute(
        "UPDATE providers SET key_hint = ?1 WHERE id = ?2 AND key_hint IS NULL",
        params![hint, id],
    )
    .context("backfill provider key hint")?;
    Ok(())
}

/// Returns `true` if any provider row stores its secret under `account`.
pub fn keystore_account_in_use(conn: &Connection, account: &str) -> Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) > 0 FROM providers WHERE keystore_account = ?1",
        [account],
        |r| r.get(0),
    )
    .context("check keystore account use")
}

/// Points the provider row at a different keystore account. Only used to
/// repair a key-based row that has none recorded.
pub fn set_provider_keystore_account(conn: &Connection, id: i64, account: &str) -> Result<()> {
    conn.execute(
        "UPDATE providers SET keystore_account = ?1 WHERE id = ?2",
        params![account, id],
    )
    .context("set provider keystore account")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Pending keystore deletions
// ---------------------------------------------------------------------------
//
// A queue of keystore account names whose secret must still be removed from
// the OS keystore. The database cannot delete from the keystore itself, so
// migration 8 (x.ai removal) and provider removal queue the name here and the
// application deletes the secret afterwards (`manage` module).

/// Queues a keystore account for deletion. Queuing the same name twice is
/// harmless.
pub fn queue_pending_keystore_deletion(conn: &Connection, account: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO pending_keystore_deletions (account) VALUES (?1)",
        [account],
    )
    .context("queue pending keystore deletion")?;
    Ok(())
}

/// Keystore account names whose secret still has to be removed from the OS
/// keystore.
pub fn list_pending_keystore_deletions(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT account FROM pending_keystore_deletions ORDER BY account")
        .context("prepare list_pending_keystore_deletions")?;
    let rows = stmt
        .query_map([], |r| r.get(0))
        .context("query pending_keystore_deletions")?;
    rows.map(|r| r.context("read pending keystore deletion")).collect()
}

/// Removes an account from the pending-deletion queue once its secret is gone.
pub fn clear_pending_keystore_deletion(conn: &Connection, account: &str) -> Result<()> {
    conn.execute("DELETE FROM pending_keystore_deletions WHERE account = ?1", [account])
        .context("clear pending keystore deletion")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Sync write operations (used by the sync engine, not exposed as commands)
// ---------------------------------------------------------------------------

/// Writes a batch of usage records, one row per storage key
/// `(provider_id, model, bucket_start, bucket_granularity, provider)` — the
/// columns of the unique index `idx_usage_records_upsert`.
///
/// Returns the number of records passed in.
///
/// # Guarantees
///
/// 1. **Line items add up.** Records in the batch that share a storage key are
///    merged first (`providers::merge_usage_records`): their costs, tokens and
///    request counts are summed. Provider APIs report several line items per
///    model and day; the stored row holds their total, never just the last one
///    written.
/// 2. **Re-syncing does not double count.** A value in the batch *replaces*
///    the stored value for that key; it is never added to it. Writing the same
///    window any number of times stores the same figures.
/// 3. **Endpoints do not wipe each other.** Only the fields a record carries
///    (`Some`) are written. A cost-only record leaves the row's token and
///    request columns alone, and a token-only record leaves its cost alone.
/// 4. **A batch is authoritative for the cost of the buckets it prices.** For
///    every `(provider_id, provider, bucket_start, bucket_granularity)` the
///    batch carries cost for, stored cost under a model the batch does *not*
///    list for that bucket is stale — the provider no longer reports it there
///    (for example a line item that was re-attributed, or a row written by an
///    older build under a different label). Such a row is deleted if cost was
///    all it held; otherwise only its cost is cleared. Buckets the batch has
///    no cost for are not touched. This is what lets a re-fetch repair
///    history instead of adding corrected rows next to wrong ones.
/// 5. **A whole day or hour replaces its parts.** Builds up to 1.3 requested
///    periods that began at any second, so their first bucket may start in the
///    middle of a day or hour. When the batch holds the whole UTC day (hour),
///    such a part is superseded too: for cost under any model, as in 4; for
///    usage under the same model.
///
/// All five hold together only if the caller passes everything fetched for a
/// provider in one batch and runs it in a transaction, as the sync engine
/// does.
pub fn upsert_usage_records(conn: &Connection, records: &[UsageRecord]) -> Result<usize> {
    let merged = merge_usage_records(records.to_vec());

    clear_superseded_costs(conn, &merged)?;
    delete_partial_usage(conn, &merged)?;

    let mut stmt = conn
        .prepare(
            "INSERT INTO usage_records
             (provider_id, provider, model, bucket_start, bucket_end,
              bucket_granularity, input_tokens, output_tokens,
              cache_creation_tokens, cache_read_tokens, request_count,
              cost_usd, cost_source, provider_metadata, fetched_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
             ON CONFLICT (provider_id, model, bucket_start, bucket_granularity, provider)
             DO UPDATE SET
                 bucket_end            = excluded.bucket_end,
                 input_tokens          = COALESCE(excluded.input_tokens, input_tokens),
                 output_tokens         = COALESCE(excluded.output_tokens, output_tokens),
                 cache_creation_tokens = COALESCE(excluded.cache_creation_tokens, cache_creation_tokens),
                 cache_read_tokens     = COALESCE(excluded.cache_read_tokens, cache_read_tokens),
                 request_count         = COALESCE(excluded.request_count, request_count),
                 cost_source           = CASE WHEN excluded.cost_usd IS NOT NULL
                                              THEN excluded.cost_source ELSE cost_source END,
                 cost_usd              = COALESCE(excluded.cost_usd, cost_usd),
                 provider_metadata     = COALESCE(excluded.provider_metadata, provider_metadata),
                 fetched_at            = excluded.fetched_at",
        )
        .context("prepare upsert_usage_records")?;

    for r in &merged {
        stmt.execute(params![
            r.provider_id,
            r.provider.as_str(),
            r.model,
            r.bucket_start,
            r.bucket_end,
            r.bucket_granularity.as_str(),
            r.input_tokens,
            r.output_tokens,
            r.cache_creation_tokens,
            r.cache_read_tokens,
            r.request_count,
            r.cost_usd,
            r.cost_source.as_str(),
            r.provider_metadata,
            r.fetched_at,
        ])
        .context("upsert usage record")?;
    }
    Ok(records.len())
}

/// End (exclusive) of the bucket starts that a bucket supersedes: those within
/// its UTC day or hour if it is a whole one, otherwise only its own.
fn superseded_until(bucket_start: i64, granularity: &str) -> i64 {
    let length = match granularity {
        "day" => 86_400,
        "hour" => 3_600,
        _ => 1,
    };
    if bucket_start % length == 0 {
        bucket_start + length
    } else {
        bucket_start + 1
    }
}

/// Guarantee 5 of `upsert_usage_records` for rows that hold usage, not cost.
fn delete_partial_usage(conn: &Connection, merged: &[UsageRecord]) -> Result<()> {
    let mut delete = conn
        .prepare(
            "DELETE FROM usage_records
             WHERE provider_id = ?1 AND provider = ?2 AND model = ?3
               AND bucket_granularity = ?4 AND cost_usd IS NULL
               AND bucket_start > ?5 AND bucket_start < ?6",
        )
        .context("prepare partial-usage delete")?;
    for r in merged.iter().filter(|r| r.cost_usd.is_none()) {
        let granularity = r.bucket_granularity.as_str();
        delete
            .execute(params![
                r.provider_id,
                r.provider,
                r.model,
                granularity,
                r.bucket_start,
                superseded_until(r.bucket_start, granularity),
            ])
            .context("delete partial usage rows")?;
    }
    Ok(())
}

/// Guarantees 4 and 5 of `upsert_usage_records` for cost: for each bucket the
/// batch prices, removes stored cost held under models the batch does not list
/// there, or in a part of that bucket.
fn clear_superseded_costs(conn: &Connection, merged: &[UsageRecord]) -> Result<()> {
    use std::collections::{BTreeMap, HashSet};

    // (provider_id, provider, bucket_start, granularity) -> models priced by the batch
    let mut priced: BTreeMap<(i64, &str, i64, &'static str), HashSet<&str>> = BTreeMap::new();
    for r in merged.iter().filter(|r| r.cost_usd.is_some()) {
        priced
            .entry((r.provider_id, r.provider.as_str(), r.bucket_start, r.bucket_granularity.as_str()))
            .or_default()
            .insert(r.model.as_str());
    }
    if priced.is_empty() {
        return Ok(());
    }

    let mut select = conn
        .prepare(
            "SELECT id, model, bucket_start,
                    (input_tokens IS NULL AND output_tokens IS NULL
                     AND cache_creation_tokens IS NULL AND cache_read_tokens IS NULL
                     AND request_count IS NULL) AS cost_only
             FROM usage_records
             WHERE provider_id = ?1 AND provider = ?2
               AND bucket_start >= ?3 AND bucket_start < ?5
               AND bucket_granularity = ?4 AND cost_usd IS NOT NULL",
        )
        .context("prepare superseded-cost scan")?;
    let mut delete = conn
        .prepare("DELETE FROM usage_records WHERE id = ?1")
        .context("prepare superseded-cost delete")?;
    let mut clear = conn
        .prepare("UPDATE usage_records SET cost_usd = NULL WHERE id = ?1")
        .context("prepare superseded-cost clear")?;

    for ((provider_id, provider, bucket_start, granularity), models) in &priced {
        let stale: Vec<(i64, bool)> = select
            .query_map(
                params![
                    provider_id,
                    provider,
                    bucket_start,
                    granularity,
                    superseded_until(*bucket_start, granularity),
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )
            .context("scan stored cost rows")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("read stored cost row")?
            .into_iter()
            .filter(|(_, model, start, _)| {
                start != bucket_start || !models.contains(model.as_str())
            })
            .map(|(id, _, _, cost_only)| (id, cost_only))
            .collect();

        for (id, cost_only) in stale {
            if cost_only {
                delete.execute([id]).context("delete superseded cost row")?;
            } else {
                clear.execute([id]).context("clear superseded cost")?;
            }
        }
    }
    Ok(())
}

/// Appends a balance snapshot for the given provider.
pub fn insert_balance(
    conn: &Connection,
    provider_id: i64,
    balance: &Balance,
    fetched_at: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO balances (provider_id, amount_usd, shape, note, as_of, fetched_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            provider_id,
            balance.amount_usd,
            balance.shape.as_str(),
            balance.note,
            balance.as_of,
            fetched_at,
        ],
    )
    .context("insert balance")?;
    Ok(())
}

/// Records a successful sync: stamps the attempt and success times, sets the
/// status to `"ok"` and clears the stored failure reason and failure streak.
pub fn record_sync_success(conn: &Connection, provider_id: i64, at: i64) -> Result<()> {
    conn.execute(
        "UPDATE providers
         SET last_sync_attempted_at = ?1,
             last_sync_succeeded_at = ?1,
             last_sync_status       = 'ok',
             last_error_kind        = NULL,
             last_error_message     = NULL,
             last_error_detail      = NULL,
             failing_since          = NULL,
             consecutive_failures   = 0
         WHERE id = ?2",
        params![at, provider_id],
    )
    .context("record sync success")?;
    Ok(())
}

/// Records an attempt to fetch the stored cost history again: `remaining` is
/// where the next attempt has to start, or `None` if there is nothing left.
pub fn record_cost_backfill(
    conn: &Connection,
    provider_id: i64,
    remaining: Option<i64>,
    at: i64,
) -> Result<()> {
    conn.execute(
        "UPDATE providers SET cost_backfill_from = ?1, cost_backfill_tried_at = ?2 WHERE id = ?3",
        params![remaining, remaining.map(|_| at), provider_id],
    )
    .context("record cost backfill")?;
    Ok(())
}

/// Why a sync failed, in the three forms stored on the provider row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncFailure {
    /// Stable machine-readable category (`"auth"`, `"rate_limited"`,
    /// `"network"`, … — see `ProviderError::kind`, plus `"internal"`).
    pub kind: String,
    /// Short plain-language sentence suitable for showing to the user.
    pub message: String,
    /// Raw technical detail, for a "copy details" action.
    pub detail: String,
}

/// Records a failed sync: stamps the attempt time, sets the status to
/// `"failed"`, stores the reason, extends the failure streak
/// (`consecutive_failures + 1`) and, if this is the first failure of the
/// streak, sets `failing_since`.
///
/// `last_sync_succeeded_at` is deliberately left alone — it still says when
/// data was last fetched successfully, and the next sync resumes from there.
pub fn record_sync_failure(
    conn: &Connection,
    provider_id: i64,
    at: i64,
    failure: &SyncFailure,
) -> Result<()> {
    conn.execute(
        "UPDATE providers
         SET last_sync_attempted_at = ?1,
             last_sync_status       = 'failed',
             last_error_kind        = ?2,
             last_error_message     = ?3,
             last_error_detail      = ?4,
             failing_since          = COALESCE(failing_since, ?1),
             consecutive_failures   = consecutive_failures + 1
         WHERE id = ?5",
        params![at, failure.kind, failure.message, failure.detail, provider_id],
    )
    .context("record sync failure")?;
    Ok(())
}

/// Forgets the current failure streak without recording a sync — used when
/// the user replaces a provider's key, which makes the old failures moot.
/// The status returns to `"ok"` if the provider has ever synced, else
/// `"never"`; the sync triggered right after sets the real outcome.
pub fn clear_sync_failure(conn: &Connection, provider_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE providers
         SET last_sync_status     = CASE WHEN last_sync_succeeded_at IS NULL
                                         THEN 'never' ELSE 'ok' END,
             last_error_kind      = NULL,
             last_error_message   = NULL,
             last_error_detail    = NULL,
             failing_since        = NULL,
             consecutive_failures = 0
         WHERE id = ?1",
        [provider_id],
    )
    .context("clear sync failure")?;
    Ok(())
}

/// Bytes of the database file that hold data. Pages freed by deleting rows stay
/// in the file, so they are not counted. `None` if SQLite does not say.
fn bytes_in_use(conn: &Connection) -> Option<i64> {
    let pragma = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).ok();
    let pages = pragma("PRAGMA page_count")? - pragma("PRAGMA freelist_count")?;
    Some(pages * pragma("PRAGMA page_size")?)
}

/// Deletes records older than `max_days`, then trims the space in use to
/// `max_size_mb` by removing the oldest records in batches of 1 000. Stops
/// early if a batch frees no space: deleting more would not help either.
///
/// Returns the total number of rows deleted.
pub fn prune_old_records(conn: &Connection, max_days: u32, max_size_mb: u64) -> Result<usize> {
    // See providers::unix_now for why we fall back to 0 on a bogus clock
    // rather than panicking.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let cutoff = now - (max_days as i64) * 86_400;

    let time_deleted = conn
        .execute(
            "DELETE FROM usage_records WHERE bucket_start < ?1",
            [cutoff],
        )
        .context("prune by time")?;

    let max_bytes = (max_size_mb as i64) * 1_024 * 1_024;
    let mut size_deleted: usize = 0;
    let mut previous = i64::MAX;
    // page_size can return no rows under SQLCipher in WAL mode; treat any
    // PRAGMA failure as "size unknown → skip size-based pruning".
    while let Some(used) = bytes_in_use(conn) {
        if used <= max_bytes || used >= previous {
            break;
        }
        previous = used;
        let n = conn
            .execute(
                "DELETE FROM usage_records WHERE id IN (
                    SELECT id FROM usage_records ORDER BY bucket_start ASC LIMIT 1000
                 )",
                [],
            )
            .context("prune by size")?;
        size_deleted += n;
        if n == 0 {
            break;
        }
    }

    Ok(time_deleted + size_deleted)
}

// ---------------------------------------------------------------------------
// Widget query primitives
// ---------------------------------------------------------------------------

/// Returns the most-recent balance snapshot for a provider, or `None` if none
/// has been recorded yet.
pub fn get_latest_balance(conn: &Connection, provider_id: i64) -> Result<Option<BalanceRow>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, provider_id, amount_usd, shape, note, as_of, fetched_at
             FROM balances
             WHERE provider_id = ?1
             ORDER BY fetched_at DESC
             LIMIT 1",
        )
        .context("prepare get_latest_balance")?;
    let mut rows = stmt
        .query_map([provider_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<f64>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .context("query get_latest_balance")?;
    if let Some(res) = rows.next() {
        let (id, pid, amount_usd, shape_str, note, as_of, fetched_at) = res?;
        let shape = shape_str
            .parse::<BalanceShape>()
            .map_err(|e| anyhow::anyhow!("invalid balance shape in db: {e}"))?;
        Ok(Some(BalanceRow { id, provider_id: pid, amount_usd, shape, note, as_of, fetched_at }))
    } else {
        Ok(None)
    }
}

/// Returns daily credit totals for a credit-denominated provider, oldest-first.
///
/// Reads `provider_metadata` JSON (expecting `{"credits": N}`) for every record
/// in `[since, until)` and sums by `bucket_start`. Rows missing or malformed
/// metadata are skipped. Days with zero credits are not returned (callers that
/// need a zero-filled time-series should backfill at the boundary).
pub fn get_daily_credits(
    conn: &Connection,
    provider_id: i64,
    since: i64,
    until: i64,
) -> Result<Vec<DayCredits>> {
    let mut stmt = conn
        .prepare(
            "SELECT bucket_start, provider_metadata
             FROM usage_records
             WHERE provider_id = ?1 AND bucket_start >= ?2 AND bucket_start < ?3
               AND provider_metadata IS NOT NULL
             ORDER BY bucket_start ASC",
        )
        .context("prepare get_daily_credits")?;

    let rows = stmt
        .query_map(params![provider_id, since, until], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .context("query get_daily_credits")?;

    let mut by_day: std::collections::BTreeMap<i64, i64> = std::collections::BTreeMap::new();
    for r in rows {
        let (bucket_start, meta) = r.context("read daily credits row")?;
        let credits = serde_json::from_str::<serde_json::Value>(&meta)
            .ok()
            .and_then(|v| v.get("credits").and_then(|c| c.as_i64()));
        if let Some(c) = credits {
            *by_day.entry(bucket_start).or_insert(0) += c;
        }
    }
    Ok(by_day
        .into_iter()
        .map(|(bucket_start, credits)| DayCredits { bucket_start, credits })
        .collect())
}

/// Returns aggregated token and cost totals for all usage records whose
/// `bucket_start` falls in `[since, until)`.
pub fn get_usage_summary(
    conn: &Connection,
    provider_id: i64,
    since: i64,
    until: i64,
) -> Result<UsageSummary> {
    conn.query_row(
        "SELECT
            COALESCE(SUM(input_tokens), 0),
            COALESCE(SUM(output_tokens), 0),
            COALESCE(SUM(cache_creation_tokens), 0),
            COALESCE(SUM(cache_read_tokens), 0),
            COALESCE(SUM(cost_usd), 0.0),
            COALESCE(SUM(request_count), 0)
         FROM usage_records
         WHERE provider_id = ?1 AND bucket_start >= ?2 AND bucket_start < ?3",
        params![provider_id, since, until],
        |row| {
            Ok(UsageSummary {
                total_input_tokens: row.get(0)?,
                total_output_tokens: row.get(1)?,
                total_cache_creation_tokens: row.get(2)?,
                total_cache_read_tokens: row.get(3)?,
                total_cost_usd: row.get(4)?,
                total_request_count: row.get(5)?,
            })
        },
    )
    .context("get_usage_summary")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::providers::{Balance, BalanceShape, BucketGranularity, CostSource};

    fn setup() -> Database {
        Database::open_in_memory().unwrap()
    }

    /// Inserts a provider of `provider_type` with keystore account `account`.
    fn add(db: &Database, provider_type: &str, account: Option<&str>) -> i64 {
        db.with_conn(|c| {
            create_provider(
                c,
                &NewProvider {
                    provider_type,
                    display_name: "Provider",
                    account_label: None,
                    keystore_account: account,
                    key_hint: None,
                    created_at: 1_000,
                },
            )
        })
        .unwrap()
    }

    fn add_openai(db: &Database) -> i64 {
        add(db, "openai", Some("openai"))
    }

    fn get(db: &Database, id: i64) -> ProviderRow {
        db.with_conn(|c| get_provider(c, id)).unwrap().unwrap()
    }

    fn make_record(provider_id: i64) -> UsageRecord {
        UsageRecord {
            id: 0,
            provider_id,
            provider: "openai".to_string(),
            model: String::new(),
            bucket_start: 1_000,
            bucket_end: 4_600,
            bucket_granularity: BucketGranularity::Hour,
            input_tokens: Some(10),
            output_tokens: Some(5),
            cache_creation_tokens: None,
            cache_read_tokens: None,
            request_count: Some(1),
            cost_usd: Some(0.01),
            cost_source: CostSource::Reported,
            provider_metadata: None,
            fetched_at: 0,
        }
    }

    const DAY: i64 = 1_776_211_200; // 2026-04-15 00:00:00 UTC

    /// A day-granularity cost-only record, as the cost endpoints produce.
    fn cost_record(provider_id: i64, model: &str, day: i64, cost: f64) -> UsageRecord {
        UsageRecord {
            id: 0,
            provider_id,
            provider: "openai".to_string(),
            model: model.to_string(),
            bucket_start: day,
            bucket_end: day + 86_400,
            bucket_granularity: BucketGranularity::Day,
            input_tokens: None,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            request_count: None,
            cost_usd: Some(cost),
            cost_source: CostSource::Reported,
            provider_metadata: None,
            fetched_at: 0,
        }
    }

    /// A day-granularity token-only record for the same key space.
    fn token_record(provider_id: i64, model: &str, day: i64, input: i64) -> UsageRecord {
        UsageRecord {
            input_tokens: Some(input),
            output_tokens: Some(input / 2),
            request_count: Some(3),
            cost_usd: None,
            ..cost_record(provider_id, model, day, 0.0)
        }
    }

    /// (model, cost, input_tokens, request_count) of every stored row, by model.
    fn stored(db: &Database, provider_id: i64) -> Vec<(String, Option<f64>, Option<i64>, Option<i64>)> {
        db.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT model, cost_usd, input_tokens, request_count FROM usage_records
                 WHERE provider_id = ?1 ORDER BY bucket_start, model",
            )?;
            let rows = stmt
                .query_map([provider_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap()
    }

    // -- Provider CRUD --

    #[test]
    fn create_and_list_providers() {
        let db = setup();
        let id = add_openai(&db);
        assert!(id > 0);
        let providers = db.with_conn(list_providers).unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].display_name, "Provider");
        assert_eq!(providers[0].provider_type, "openai");
    }

    #[test]
    fn new_provider_has_documented_defaults() {
        let db = setup();
        let id = db
            .with_conn(|c| {
                create_provider(
                    c,
                    &NewProvider {
                        provider_type: "anthropic",
                        display_name: "Anthropic",
                        account_label: Some("Work"),
                        keystore_account: Some("anthropic-0011223344556677"),
                        key_hint: Some("wxyz"),
                        created_at: 42,
                    },
                )
            })
            .unwrap();
        let p = get(&db, id);
        assert_eq!(p.account_label.as_deref(), Some("Work"));
        assert_eq!(p.keystore_account.as_deref(), Some("anthropic-0011223344556677"));
        assert_eq!(p.key_hint.as_deref(), Some("wxyz"));
        assert_eq!(p.created_at, 42);
        assert!(p.include_in_totals, "include-in-totals defaults to on");
        assert!(!p.sync_paused, "per-provider pause defaults to off");
        assert_eq!(p.last_sync_status, "never");
        assert_eq!(p.consecutive_failures, 0);
        assert_eq!(p.failing_since, None);
        assert_eq!(p.last_error_kind, None);
        assert_eq!(p.cost_backfill_from, None);
    }

    #[test]
    fn get_provider_returns_none_for_missing() {
        let db = setup();
        let row = db.with_conn(|c| get_provider(c, 999)).unwrap();
        assert!(row.is_none());
    }

    #[test]
    fn delete_provider_returns_true_on_success() {
        let db = setup();
        let id = add_openai(&db);
        assert!(db.with_conn(|c| delete_provider(c, id)).unwrap());
        assert!(!db.with_conn(|c| delete_provider(c, id)).unwrap());
    }

    #[test]
    fn several_accounts_of_one_key_based_type_are_allowed() {
        let db = setup();
        let a = add(&db, "openai", Some("openai"));
        let b = add(&db, "openai", Some("openai-aaaaaaaaaaaaaaaa"));
        let c = add(&db, "elevenlabs", Some("elevenlabs-bbbbbbbbbbbbbbbb"));
        assert_eq!(db.with_conn(|c| count_providers_of_type(c, "openai")).unwrap(), 2);

        // Listed in insertion order: each new row goes to the end.
        let rows = db.with_conn(list_providers).unwrap();
        assert_eq!(rows.iter().map(|p| p.id).collect::<Vec<_>>(), vec![a, b, c]);
        assert_eq!(rows.iter().map(|p| p.sort_order).collect::<Vec<_>>(), vec![0, 1, 2]);
    }

    #[test]
    fn update_provider_changes_only_given_fields() {
        let db = setup();
        let id = add_openai(&db);

        let changed = db
            .with_conn(|c| {
                update_provider(
                    c,
                    id,
                    &ProviderUpdate {
                        display_name: Some("Renamed".into()),
                        account_label: Some(Some("Personal".into())),
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        assert!(changed);
        let p = get(&db, id);
        assert_eq!(p.display_name, "Renamed");
        assert_eq!(p.account_label.as_deref(), Some("Personal"));
        assert!(p.include_in_totals);
        assert!(!p.sync_paused);

        db.with_conn(|c| {
            update_provider(
                c,
                id,
                &ProviderUpdate {
                    include_in_totals: Some(false),
                    sync_paused: Some(true),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let p = get(&db, id);
        assert_eq!(p.display_name, "Renamed", "name untouched when not given");
        assert_eq!(p.account_label.as_deref(), Some("Personal"), "label untouched when not given");
        assert!(!p.include_in_totals);
        assert!(p.sync_paused);

        // Some(None) clears the label.
        db.with_conn(|c| {
            update_provider(c, id, &ProviderUpdate { account_label: Some(None), ..Default::default() })
        })
        .unwrap();
        assert_eq!(get(&db, id).account_label, None);

        let missing = db
            .with_conn(|c| update_provider(c, 999, &ProviderUpdate::default()))
            .unwrap();
        assert!(!missing, "unknown id reports false");
    }

    #[test]
    fn reorder_rewrites_the_listing_order() {
        let db = setup();
        let a = add(&db, "openai", Some("openai"));
        let b = add(&db, "anthropic", Some("anthropic"));
        let c = add(&db, "elevenlabs", Some("elevenlabs"));

        db.with_transaction(|tx| reorder_providers(tx, &[c, a, b])).unwrap();
        let ids: Vec<i64> = db.with_conn(list_providers).unwrap().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![c, a, b]);

        // A provider added afterwards still goes to the end.
        let d = add(&db, "openai", Some("openai-cccccccccccccccc"));
        let ids: Vec<i64> = db.with_conn(list_providers).unwrap().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![c, a, b, d]);
    }

    #[test]
    fn reorder_rejects_anything_but_a_full_permutation() {
        let db = setup();
        let a = add(&db, "openai", Some("openai"));
        let b = add(&db, "anthropic", Some("anthropic"));
        let c = add(&db, "elevenlabs", Some("elevenlabs"));

        for bad in [vec![b, a], vec![a, b, c, 999], vec![a, a, b], vec![a, b, 999], vec![]] {
            let result = db.with_transaction(|tx| reorder_providers(tx, &bad));
            assert!(result.is_err(), "{bad:?} should be rejected");
        }
        let ids: Vec<i64> = db.with_conn(list_providers).unwrap().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![a, b, c], "a rejected reorder changes nothing");
    }

    #[test]
    fn key_hint_backfill_never_overwrites() {
        let db = setup();
        let id = add_openai(&db);
        db.with_conn(|c| set_provider_key_hint_if_missing(c, id, "aaaa")).unwrap();
        assert_eq!(get(&db, id).key_hint.as_deref(), Some("aaaa"));
        db.with_conn(|c| set_provider_key_hint_if_missing(c, id, "bbbb")).unwrap();
        assert_eq!(get(&db, id).key_hint.as_deref(), Some("aaaa"), "backfill keeps an existing hint");
        db.with_conn(|c| set_provider_key_hint(c, id, Some("cccc"))).unwrap();
        assert_eq!(get(&db, id).key_hint.as_deref(), Some("cccc"), "an explicit set replaces it");
    }

    #[test]
    fn keystore_account_in_use_tracks_rows() {
        let db = setup();
        let id = add(&db, "openai", Some("openai-dddddddddddddddd"));
        assert!(db.with_conn(|c| keystore_account_in_use(c, "openai-dddddddddddddddd")).unwrap());
        assert!(!db.with_conn(|c| keystore_account_in_use(c, "openai")).unwrap());
        db.with_conn(|c| delete_provider(c, id)).unwrap();
        assert!(!db.with_conn(|c| keystore_account_in_use(c, "openai-dddddddddddddddd")).unwrap());
    }

    #[test]
    fn pending_keystore_deletions_queue_roundtrip() {
        let db = setup();
        // Migration 8 queues the retired x.ai key.
        assert_eq!(db.with_conn(list_pending_keystore_deletions).unwrap(), vec!["xai".to_string()]);

        db.with_conn(|c| queue_pending_keystore_deletion(c, "openai-eeeeeeeeeeeeeeee")).unwrap();
        db.with_conn(|c| queue_pending_keystore_deletion(c, "openai-eeeeeeeeeeeeeeee")).unwrap();
        assert_eq!(
            db.with_conn(list_pending_keystore_deletions).unwrap(),
            vec!["openai-eeeeeeeeeeeeeeee".to_string(), "xai".to_string()]
        );

        db.with_conn(|c| clear_pending_keystore_deletion(c, "xai")).unwrap();
        db.with_conn(|c| clear_pending_keystore_deletion(c, "xai")).unwrap(); // idempotent
        assert_eq!(
            db.with_conn(list_pending_keystore_deletions).unwrap(),
            vec!["openai-eeeeeeeeeeeeeeee".to_string()]
        );
    }

    // -- Sync write ops --

    #[test]
    fn upsert_replaces_on_conflict() {
        let db = setup();
        let pid = add_openai(&db);

        let mut r = make_record(pid);
        r.input_tokens = Some(100);
        db.with_conn(|c| upsert_usage_records(c, &[r.clone()])).unwrap();

        r.input_tokens = Some(200);
        db.with_conn(|c| upsert_usage_records(c, &[r])).unwrap();

        let summary = db.with_conn(|c| get_usage_summary(c, pid, 0, i64::MAX)).unwrap();
        assert_eq!(summary.total_input_tokens, 200);
    }

    #[test]
    fn upsert_sums_line_items_that_share_a_key() {
        let db = setup();
        let pid = add_openai(&db);

        let batch = vec![
            cost_record(pid, "gpt-4o", DAY, 1.50),
            cost_record(pid, "gpt-4o", DAY, 0.75),
            cost_record(pid, "gpt-4o", DAY, 0.25),
            cost_record(pid, "gpt-4o-mini", DAY, 0.10),
        ];
        db.with_transaction(|tx| upsert_usage_records(tx, &batch)).unwrap();

        let rows = stored(&db, pid);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "gpt-4o");
        assert!((rows[0].1.unwrap() - 2.50).abs() < 1e-9, "three line items add up, got {:?}", rows[0].1);
        assert!((rows[1].1.unwrap() - 0.10).abs() < 1e-9);
    }

    #[test]
    fn upsert_resync_of_same_window_does_not_double_count() {
        let db = setup();
        let pid = add_openai(&db);
        let batch = vec![
            cost_record(pid, "gpt-4o", DAY, 1.50),
            cost_record(pid, "gpt-4o", DAY, 0.75),
            token_record(pid, "gpt-4o", DAY, 1_000),
        ];
        for _ in 0..4 {
            db.with_transaction(|tx| upsert_usage_records(tx, &batch)).unwrap();
        }
        let rows = stored(&db, pid);
        assert_eq!(rows.len(), 1);
        assert!((rows[0].1.unwrap() - 2.25).abs() < 1e-9, "got {:?}", rows[0].1);
        assert_eq!(rows[0].2, Some(1_000));
        assert_eq!(rows[0].3, Some(3));

        // A later sync reporting a revised figure replaces, it does not add.
        db.with_transaction(|tx| upsert_usage_records(tx, &[cost_record(pid, "gpt-4o", DAY, 3.00)]))
            .unwrap();
        let rows = stored(&db, pid);
        assert!((rows[0].1.unwrap() - 3.00).abs() < 1e-9, "got {:?}", rows[0].1);
    }

    #[test]
    fn upsert_cost_write_keeps_tokens_and_token_write_keeps_cost() {
        let db = setup();
        let pid = add_openai(&db);

        // Tokens first, cost in a later batch.
        db.with_transaction(|tx| upsert_usage_records(tx, &[token_record(pid, "gpt-4o", DAY, 800)]))
            .unwrap();
        db.with_transaction(|tx| upsert_usage_records(tx, &[cost_record(pid, "gpt-4o", DAY, 1.20)]))
            .unwrap();
        let rows = stored(&db, pid);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2, Some(800), "cost write must not wipe tokens");
        assert_eq!(rows[0].3, Some(3), "cost write must not wipe the request count");
        assert!((rows[0].1.unwrap() - 1.20).abs() < 1e-9);

        // Tokens again: cost survives.
        db.with_transaction(|tx| upsert_usage_records(tx, &[token_record(pid, "gpt-4o", DAY, 900)]))
            .unwrap();
        let rows = stored(&db, pid);
        assert_eq!(rows[0].2, Some(900));
        assert!((rows[0].1.unwrap() - 1.20).abs() < 1e-9, "token write must not wipe cost");
    }

    #[test]
    fn upsert_clears_stale_cost_for_buckets_the_batch_prices() {
        let db = setup();
        let pid = add_openai(&db);
        let other = add(&db, "anthropic", Some("anthropic"));

        // What an older build left behind: every non-model line item collapsed
        // into the "" model, plus an undercounted gpt-4o row.
        let legacy = vec![
            cost_record(pid, "", DAY, 0.03),
            cost_record(pid, "gpt-4o", DAY, 0.25),
            // A row for a model the provider no longer reports for this day,
            // which also holds token data.
            UsageRecord { cost_usd: Some(9.99), ..token_record(pid, "retired-model", DAY, 50) },
            // Untouched: another day, and another provider's same day.
            cost_record(pid, "", DAY - 86_400, 0.07),
            cost_record(other, "", DAY, 0.11),
        ];
        // One batch: every model is listed for its bucket, so nothing is
        // cleared on the way in.
        db.with_transaction(|tx| upsert_usage_records(tx, &legacy)).unwrap();

        // The re-fetch: correct per-model sums and readable labels.
        let refetch = vec![
            cost_record(pid, "gpt-4o", DAY, 1.50),
            cost_record(pid, "gpt-4o", DAY, 1.00),
            cost_record(pid, "web search tool calls", DAY, 0.40),
        ];
        db.with_transaction(|tx| upsert_usage_records(tx, &refetch)).unwrap();

        let rows = stored(&db, pid);
        let by_model = |m: &str| rows.iter().filter(|r| r.0 == m).cloned().collect::<Vec<_>>();

        // Previous day untouched (the batch had no cost for it).
        let empties = by_model("");
        assert_eq!(empties.len(), 1, "only the other day's \"\" row remains: {rows:?}");
        assert!((empties[0].1.unwrap() - 0.07).abs() < 1e-9);

        assert!((by_model("gpt-4o")[0].1.unwrap() - 2.50).abs() < 1e-9);
        assert!((by_model("web search tool calls")[0].1.unwrap() - 0.40).abs() < 1e-9);

        // The retired model keeps its tokens but no longer carries cost.
        let retired = by_model("retired-model");
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].1, None);
        assert_eq!(retired[0].2, Some(50));

        // Day total is exactly what the re-fetch reported.
        let total: f64 = db
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT SUM(cost_usd) FROM usage_records WHERE provider_id = ?1 AND bucket_start = ?2",
                    params![pid, DAY],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert!((total - 2.90).abs() < 1e-9, "got {total}");

        // The other provider's row is untouched.
        let other_rows = stored(&db, other);
        assert_eq!(other_rows.len(), 1);
        assert!((other_rows[0].1.unwrap() - 0.11).abs() < 1e-9);
    }

    #[test]
    fn upsert_token_only_batch_never_clears_cost() {
        let db = setup();
        let pid = add_openai(&db);
        db.with_transaction(|tx| {
            upsert_usage_records(tx, &[cost_record(pid, "gpt-4o", DAY, 1.0), cost_record(pid, "o3", DAY, 2.0)])
        })
        .unwrap();
        // A batch with tokens for one model and no cost at all.
        db.with_transaction(|tx| upsert_usage_records(tx, &[token_record(pid, "gpt-4o", DAY, 10)]))
            .unwrap();
        let rows = stored(&db, pid);
        assert_eq!(rows.len(), 2);
        assert!((rows[0].1.unwrap() - 1.0).abs() < 1e-9);
        assert!((rows[1].1.unwrap() - 2.0).abs() < 1e-9);
    }

    #[test]
    fn insert_balance_and_get_latest() {
        let db = setup();
        let pid = add_openai(&db);

        let bal = Balance {
            amount_usd: Some(12.34),
            as_of: 5_000,
            shape: BalanceShape::SpendThisPeriod,
            note: None,
        };
        db.with_conn(|c| insert_balance(c, pid, &bal, 6_000)).unwrap();

        let row = db.with_conn(|c| get_latest_balance(c, pid)).unwrap().unwrap();
        assert_eq!(row.amount_usd, Some(12.34));
        assert_eq!(row.shape, BalanceShape::SpendThisPeriod);
    }

    // -- Sync outcome bookkeeping --

    fn failure(kind: &str) -> SyncFailure {
        SyncFailure {
            kind: kind.to_string(),
            message: format!("plain sentence about {kind}"),
            detail: format!("raw detail for {kind}"),
        }
    }

    #[test]
    fn record_sync_success_sets_fields() {
        let db = setup();
        let pid = add_openai(&db);
        db.with_conn(|c| record_sync_success(c, pid, 9_000)).unwrap();

        let p = get(&db, pid);
        assert_eq!(p.last_sync_attempted_at, Some(9_000));
        assert_eq!(p.last_sync_succeeded_at, Some(9_000));
        assert_eq!(p.last_sync_status, "ok");
    }

    #[test]
    fn failures_build_a_streak_and_success_clears_it() {
        let db = setup();
        let pid = add_openai(&db);
        db.with_conn(|c| record_sync_success(c, pid, 1_000)).unwrap();

        db.with_conn(|c| record_sync_failure(c, pid, 2_000, &failure("network"))).unwrap();
        let p = get(&db, pid);
        assert_eq!(p.last_sync_status, "failed");
        assert_eq!(p.last_sync_attempted_at, Some(2_000));
        assert_eq!(p.last_sync_succeeded_at, Some(1_000), "last success time is kept");
        assert_eq!(p.failing_since, Some(2_000));
        assert_eq!(p.consecutive_failures, 1);
        assert_eq!(p.last_error_kind.as_deref(), Some("network"));
        assert_eq!(p.last_error_message.as_deref(), Some("plain sentence about network"));
        assert_eq!(p.last_error_detail.as_deref(), Some("raw detail for network"));

        db.with_conn(|c| record_sync_failure(c, pid, 3_000, &failure("auth"))).unwrap();
        db.with_conn(|c| record_sync_failure(c, pid, 4_000, &failure("rate_limited"))).unwrap();
        let p = get(&db, pid);
        assert_eq!(p.last_sync_attempted_at, Some(4_000));
        assert_eq!(p.failing_since, Some(2_000), "streak start is the first failure");
        assert_eq!(p.consecutive_failures, 3);
        assert_eq!(p.last_error_kind.as_deref(), Some("rate_limited"), "reason is the latest failure");
        assert_eq!(p.last_sync_succeeded_at, Some(1_000));

        db.with_conn(|c| record_sync_success(c, pid, 5_000)).unwrap();
        let p = get(&db, pid);
        assert_eq!(p.last_sync_status, "ok");
        assert_eq!(p.last_sync_succeeded_at, Some(5_000));
        assert_eq!(p.failing_since, None);
        assert_eq!(p.consecutive_failures, 0);
        assert_eq!(p.last_error_kind, None);
        assert_eq!(p.last_error_message, None);
        assert_eq!(p.last_error_detail, None);

        // A new failure starts a new streak.
        db.with_conn(|c| record_sync_failure(c, pid, 6_000, &failure("server"))).unwrap();
        let p = get(&db, pid);
        assert_eq!(p.failing_since, Some(6_000));
        assert_eq!(p.consecutive_failures, 1);
    }

    #[test]
    fn clear_sync_failure_forgets_the_streak_without_faking_a_sync() {
        let db = setup();
        let never = add_openai(&db);
        let synced = add(&db, "anthropic", Some("anthropic"));
        db.with_conn(|c| record_sync_success(c, synced, 1_000)).unwrap();
        for id in [never, synced] {
            db.with_conn(|c| record_sync_failure(c, id, 2_000, &failure("auth"))).unwrap();
            db.with_conn(|c| clear_sync_failure(c, id)).unwrap();
        }

        let p = get(&db, never);
        assert_eq!(p.last_sync_status, "never");
        assert_eq!(p.consecutive_failures, 0);
        assert_eq!(p.failing_since, None);
        assert_eq!(p.last_error_kind, None);
        assert_eq!(p.last_sync_succeeded_at, None);
        assert_eq!(p.last_sync_attempted_at, Some(2_000), "the attempt time is history, not cleared");

        let p = get(&db, synced);
        assert_eq!(p.last_sync_status, "ok");
        assert_eq!(p.last_sync_succeeded_at, Some(1_000));
    }

    #[test]
    fn cost_backfill_marker_survives_every_sync_until_it_is_recorded_as_done() {
        let db = setup();
        let pid = add_openai(&db);
        db.with_conn(|c| {
            c.execute("UPDATE providers SET cost_backfill_from = 123 WHERE id = ?1", [pid])?;
            Ok(())
        })
        .unwrap();

        db.with_conn(|c| record_sync_failure(c, pid, 2_000, &failure("network"))).unwrap();
        assert_eq!(get(&db, pid).cost_backfill_from, Some(123), "a failed sync has not repaired anything");

        db.with_conn(|c| record_sync_success(c, pid, 3_000)).unwrap();
        assert_eq!(get(&db, pid).cost_backfill_from, Some(123), "nor has a sync that skipped cost");

        db.with_conn(|c| record_cost_backfill(c, pid, Some(456), 4_000)).unwrap();
        let p = get(&db, pid);
        assert_eq!((p.cost_backfill_from, p.cost_backfill_tried_at), (Some(456), Some(4_000)));
        db.with_conn(|c| record_cost_backfill(c, pid, None, 5_000)).unwrap();
        let p = get(&db, pid);
        assert_eq!((p.cost_backfill_from, p.cost_backfill_tried_at), (None, None));
    }

    // -- Buckets of older builds --

    fn stored_buckets(db: &Database) -> Vec<(String, i64, Option<f64>, Option<i64>)> {
        db.with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT model, bucket_start, cost_usd, input_tokens FROM usage_records
                 ORDER BY bucket_start, model",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .unwrap()
    }

    /// Older builds asked for periods that began at any second, so a provider
    /// that cuts the first bucket short left rows in the middle of a day.
    #[test]
    fn a_whole_day_of_cost_replaces_partial_buckets_of_that_day() {
        const D: i64 = 86_400;
        let db = setup();
        let pid = add_openai(&db);
        let cost = |model: &str, start: i64, usd: f64| UsageRecord {
            model: model.into(),
            bucket_start: start,
            bucket_end: (start / D + 1) * D,
            bucket_granularity: BucketGranularity::Day,
            input_tokens: None,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            request_count: None,
            cost_usd: Some(usd),
            ..make_record(pid)
        };
        db.with_transaction(|tx| {
            upsert_usage_records(
                tx,
                &[
                    cost("gpt-4o", 10 * D - 1, 1.0), // the day before
                    cost("gpt-4o", 10 * D + 40_000, 2.0),
                    cost("", 10 * D + 41_000, 3.0),
                    cost("gpt-4o", 11 * D, 4.0), // the day after
                    cost("gpt-4o", 11 * D + 5, 5.0),
                ],
            )
        })
        .unwrap();

        db.with_transaction(|tx| upsert_usage_records(tx, &[cost("gpt-4o", 10 * D, 9.0)])).unwrap();
        let row = |m: &str, start: i64, usd: f64| (m.to_string(), start, Some(usd), None);
        assert_eq!(
            stored_buckets(&db),
            vec![
                row("gpt-4o", 10 * D - 1, 1.0),
                row("gpt-4o", 10 * D, 9.0),
                row("gpt-4o", 11 * D, 4.0),
                row("gpt-4o", 11 * D + 5, 5.0),
            ],
            "only the day that was written is cleaned up"
        );
    }

    #[test]
    fn a_whole_hour_of_usage_replaces_partial_buckets_of_that_model() {
        const H: i64 = 3_600;
        let db = setup();
        let pid = add_openai(&db);
        let usage = |model: &str, start: i64, tokens: i64| UsageRecord {
            model: model.into(),
            bucket_start: start,
            bucket_end: (start / H + 1) * H,
            bucket_granularity: BucketGranularity::Hour,
            input_tokens: Some(tokens),
            cost_usd: None,
            ..make_record(pid)
        };
        db.with_transaction(|tx| {
            upsert_usage_records(
                tx,
                &[
                    usage("gpt-4o", 10 * H, 1),
                    usage("gpt-4o", 10 * H + 900, 2),
                    usage("embedding", 10 * H + 900, 3), // its endpoint may have failed this time
                    usage("gpt-4o", 11 * H + 60, 4),
                ],
            )
        })
        .unwrap();

        db.with_transaction(|tx| upsert_usage_records(tx, &[usage("gpt-4o", 10 * H, 7)])).unwrap();
        let row = |m: &str, start: i64, n: i64| (m.to_string(), start, None, Some(n));
        assert_eq!(
            stored_buckets(&db),
            vec![
                row("gpt-4o", 10 * H, 7),
                row("embedding", 10 * H + 900, 3),
                row("gpt-4o", 11 * H + 60, 4),
            ]
        );
    }

    // -- Pruning by size --

    /// `n` recent rows of about 1 KB each, a minute apart, oldest first.
    fn fill(db: &Database, pid: i64, n: i64) {
        let now = crate::providers::unix_now();
        db.with_transaction(|tx| {
            let records: Vec<UsageRecord> = (0..n)
                .map(|i| UsageRecord {
                    bucket_start: now - (n - i) * 60,
                    bucket_end: now - (n - i) * 60 + 60,
                    provider_metadata: Some("x".repeat(1_000)),
                    ..make_record(pid)
                })
                .collect();
            upsert_usage_records(tx, &records)
        })
        .unwrap();
    }

    fn bucket_range(db: &Database) -> (i64, i64) {
        db.with_conn(|c| {
            Ok(c.query_row("SELECT COUNT(*), MAX(bucket_start) FROM usage_records", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?)
        })
        .unwrap()
    }

    #[test]
    fn pruning_by_size_stops_once_the_data_fits() {
        let db = setup();
        let pid = add_openai(&db);
        fill(&db, pid, 5_000); // about 5 MB
        let (_, newest) = bucket_range(&db);

        let deleted = db.with_conn(|c| prune_old_records(c, 90, 3)).unwrap();
        let (left, newest_left) = bucket_range(&db);
        assert!(deleted >= 1_000 && left >= 1_500, "deleted {deleted}, {left} left");
        assert_eq!(newest_left, newest, "the oldest go first");
        assert!(db.with_conn(|c| Ok(bytes_in_use(c).unwrap())).unwrap() <= 3 << 20);

        // The file has not become smaller, but nothing more is deleted.
        assert_eq!(db.with_conn(|c| prune_old_records(c, 90, 3)).unwrap(), 0);
        assert_eq!(bucket_range(&db).0, left);
    }

    #[test]
    fn free_pages_in_the_file_do_not_cost_any_history() {
        let db = setup();
        let pid = add_openai(&db);
        fill(&db, pid, 4_000);
        // What migration 9 leaves behind: a big file that is mostly empty.
        db.with_conn(|c| {
            c.execute(
                "DELETE FROM usage_records WHERE id NOT IN
                     (SELECT id FROM usage_records ORDER BY bucket_start DESC LIMIT 200)",
                [],
            )?;
            let pages: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0))?;
            let size: i64 = c.query_row("PRAGMA page_size", [], |r| r.get(0))?;
            assert!(pages * size > 3 << 20, "fixture: the file is over the limit");
            Ok(())
        })
        .unwrap();

        assert_eq!(db.with_conn(|c| prune_old_records(c, 90, 2)).unwrap(), 0);
        assert_eq!(bucket_range(&db).0, 200);
    }

    // -- Query primitives --

    #[test]
    fn usage_summary_aggregates_correctly() {
        let db = setup();
        let pid = add_openai(&db);

        let mut r1 = make_record(pid);
        r1.bucket_start = 1_000;
        r1.bucket_end = 4_600;
        r1.input_tokens = Some(100);
        r1.output_tokens = Some(50);
        r1.cost_usd = Some(1.0);

        let mut r2 = make_record(pid);
        r2.bucket_start = 2_000;
        r2.bucket_end = 5_600;
        r2.model = "gpt-4o".to_string();
        r2.input_tokens = Some(200);
        r2.output_tokens = Some(75);
        r2.cost_usd = Some(2.0);

        db.with_conn(|c| upsert_usage_records(c, &[r1, r2])).unwrap();

        let summary = db.with_conn(|c| get_usage_summary(c, pid, 0, i64::MAX)).unwrap();
        assert_eq!(summary.total_input_tokens, 300);
        assert_eq!(summary.total_output_tokens, 125);
        assert!((summary.total_cost_usd - 3.0).abs() < 1e-9);
    }

    #[test]
    fn with_transaction_commits_on_success() {
        let db = setup();
        db.with_transaction(|tx| {
            create_provider(
                tx,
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

        let count: i64 = db
            .with_conn(|c| {
                Ok(c.query_row("SELECT COUNT(*) FROM providers", [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn with_transaction_rolls_back_on_error() {
        let db = setup();
        let _ = db.with_transaction(|tx| -> Result<()> {
            create_provider(
                tx,
                &NewProvider {
                    provider_type: "openai",
                    display_name: "OpenAI",
                    account_label: None,
                    keystore_account: Some("openai"),
                    key_hint: None,
                    created_at: 1_000,
                },
            )?;
            anyhow::bail!("forced error");
        });

        let count: i64 = db
            .with_conn(|c| {
                Ok(c.query_row("SELECT COUNT(*) FROM providers", [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn get_usage_summary_10k_records_under_200ms() {
        use std::time::Instant;

        let db = setup();

        let pids: Vec<i64> = ["openai", "anthropic"]
            .iter()
            .map(|&slug| add(&db, slug, Some(slug)))
            .collect();

        const TOTAL: usize = 10_000;
        let records: Vec<UsageRecord> = (0..TOTAL)
            .map(|i| {
                let pid = pids[i % pids.len()];
                let bucket_start = 1_700_000_000_i64 + (i as i64) * 3600;
                UsageRecord {
                    id: 0,
                    provider_id: pid,
                    provider: "openai".to_string(),
                    model: format!("model-{}", i % 5),
                    bucket_start,
                    bucket_end: bucket_start + 3600,
                    bucket_granularity: BucketGranularity::Hour,
                    input_tokens: Some(100),
                    output_tokens: Some(50),
                    cache_creation_tokens: None,
                    cache_read_tokens: None,
                    request_count: Some(1),
                    cost_usd: Some(0.001),
                    cost_source: CostSource::Reported,
                    provider_metadata: None,
                    fetched_at: 0,
                }
            })
            .collect();

        db.with_transaction(|tx| upsert_usage_records(tx, &records)).unwrap();

        let since = 1_700_000_000_i64;
        let until = since + 30 * 24 * 3600;
        let start = Instant::now();
        for &pid in &pids {
            let _ = db.with_conn(|c| get_usage_summary(c, pid, since, until)).unwrap();
        }
        let elapsed = start.elapsed();

        assert!(
            elapsed.as_millis() < 200,
            "get_usage_summary over 10k records took {}ms (budget: 200ms)",
            elapsed.as_millis()
        );
    }
}
