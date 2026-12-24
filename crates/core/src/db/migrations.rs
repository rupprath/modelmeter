use anyhow::{Context, Result};
use rusqlite::{Connection, Transaction, TransactionBehavior};

use super::schema;

/// A single migration: an integer ID and the SQL to apply.
struct Migration {
    id: i64,
    sql: &'static str,
    /// When true the runner applies the SQL, a `PRAGMA foreign_key_check`,
    /// and the `schema_migrations` bookkeeping row inside one transaction, so
    /// the migration is all-or-nothing: on any error the database is left
    /// exactly as it was before the migration started.
    ///
    /// Migrations 1–7 predate this flag and keep their original
    /// statement-by-statement behaviour. Every migration from 8 onward must
    /// set it. Atomic migration SQL must not contain BEGIN/COMMIT itself.
    atomic: bool,
}

/// All migrations in order. Add new entries at the end; never modify existing ones.
fn migrations() -> Vec<Migration> {
    vec![
        Migration {
            id: 1,
            sql: concat!(
                "CREATE TABLE IF NOT EXISTS schema_migrations (\n",
                "    id         INTEGER PRIMARY KEY,\n",
                "    applied_at INTEGER NOT NULL\n",
                ");\n",
                // profiles
                "CREATE TABLE IF NOT EXISTS profiles (\n",
                "    id                     INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    name                   TEXT    NOT NULL,\n",
                "    provider               TEXT    NOT NULL\n",
                "                               CHECK (provider IN ('openai','anthropic')),\n",
                "    provider_config        TEXT,\n",
                "    last_sync_attempted_at INTEGER,\n",
                "    last_sync_succeeded_at INTEGER,\n",
                "    last_sync_status       TEXT    NOT NULL\n",
                "                               DEFAULT 'never'\n",
                "                               CHECK (last_sync_status IN ('ok','failed','never')),\n",
                "    created_at             INTEGER NOT NULL\n",
                ");\n",
                // api_keys
                "CREATE TABLE IF NOT EXISTS api_keys (\n",
                "    id         INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    profile_id INTEGER NOT NULL\n",
                "                   REFERENCES profiles(id) ON DELETE CASCADE,\n",
                "    label      TEXT    NOT NULL DEFAULT '',\n",
                "    created_at INTEGER NOT NULL\n",
                ");\n",
                "CREATE INDEX IF NOT EXISTS idx_api_keys_profile\n",
                "    ON api_keys (profile_id);\n",
                // usage_records
                "CREATE TABLE IF NOT EXISTS usage_records (\n",
                "    id                    INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    profile_id            INTEGER NOT NULL\n",
                "                              REFERENCES profiles(id) ON DELETE CASCADE,\n",
                "    key_id                INTEGER\n",
                "                              REFERENCES api_keys(id) ON DELETE SET NULL,\n",
                "    provider              TEXT    NOT NULL,\n",
                "    model                 TEXT    NOT NULL DEFAULT '',\n",
                "    bucket_start          INTEGER NOT NULL,\n",
                "    bucket_end            INTEGER NOT NULL,\n",
                "    bucket_granularity    TEXT    NOT NULL\n",
                "                              CHECK (bucket_granularity IN ('minute','hour','day')),\n",
                "    input_tokens          INTEGER,\n",
                "    output_tokens         INTEGER,\n",
                "    cache_creation_tokens INTEGER,\n",
                "    cache_read_tokens     INTEGER,\n",
                "    request_count         INTEGER,\n",
                "    cost_usd              REAL,\n",
                "    cost_source           TEXT    NOT NULL\n",
                "                              DEFAULT 'reported'\n",
                "                              CHECK (cost_source IN ('reported','computed')),\n",
                "    provider_metadata     TEXT,\n",
                "    fetched_at            INTEGER NOT NULL\n",
                ");\n",
                "CREATE INDEX IF NOT EXISTS idx_usage_records_profile_bucket\n",
                "    ON usage_records (profile_id, bucket_start);\n",
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_usage_records_upsert\n",
                "    ON usage_records (profile_id, model, bucket_start, bucket_granularity, provider);\n",
                // balances
                "CREATE TABLE IF NOT EXISTS balances (\n",
                "    id         INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    profile_id INTEGER NOT NULL\n",
                "                   REFERENCES profiles(id) ON DELETE CASCADE,\n",
                "    amount_usd REAL,\n",
                "    shape      TEXT    NOT NULL\n",
                "                   CHECK (shape IN (\n",
                "                       'remaining_credit',\n",
                "                       'spend_against_cap',\n",
                "                       'spend_this_period',\n",
                "                       'unknown'\n",
                "                   )),\n",
                "    note       TEXT,\n",
                "    as_of      INTEGER NOT NULL,\n",
                "    fetched_at INTEGER NOT NULL\n",
                ");\n",
                "CREATE INDEX IF NOT EXISTS idx_balances_profile\n",
                "    ON balances (profile_id, fetched_at DESC);\n",
                // widget_layouts
                "CREATE TABLE IF NOT EXISTS widget_layouts (\n",
                "    id   INTEGER PRIMARY KEY CHECK (id = 1),\n",
                "    blob TEXT NOT NULL\n",
                ");\n",
            ),
            atomic: false,
        },
        Migration {
            id: 2,
            sql: concat!(
                // v2: Keys are now provider-aware; profiles are provider-agnostic.
                "ALTER TABLE api_keys ADD COLUMN provider TEXT NOT NULL DEFAULT 'openai';\n",
                "ALTER TABLE api_keys ADD COLUMN key_preview TEXT NOT NULL DEFAULT '';\n",
                "UPDATE api_keys\n",
                "    SET provider = (SELECT provider FROM profiles WHERE profiles.id = api_keys.profile_id);\n",
                "CREATE TABLE profiles_new (\n",
                "    id                     INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    name                   TEXT    NOT NULL,\n",
                "    provider_config        TEXT,\n",
                "    last_sync_attempted_at INTEGER,\n",
                "    last_sync_succeeded_at INTEGER,\n",
                "    last_sync_status       TEXT    NOT NULL\n",
                "                               DEFAULT 'never'\n",
                "                               CHECK (last_sync_status IN ('ok','failed','never')),\n",
                "    created_at             INTEGER NOT NULL\n",
                ");\n",
                "INSERT INTO profiles_new\n",
                "    SELECT id, name, provider_config, last_sync_attempted_at,\n",
                "           last_sync_succeeded_at, last_sync_status, created_at\n",
                "    FROM profiles;\n",
                "DROP TABLE profiles;\n",
                "ALTER TABLE profiles_new RENAME TO profiles;\n",
            ),
            atomic: false,
        },
        Migration {
            id: 3,
            sql: concat!(
                // v3: Replace profiles + api_keys with a unified providers table.
                // Drop all data-bearing tables in FK-safe order, then recreate.
                "DROP TABLE IF EXISTS balances;\n",
                "DROP TABLE IF EXISTS usage_records;\n",
                "DROP TABLE IF EXISTS api_keys;\n",
                "DROP TABLE IF EXISTS profiles;\n",
                // providers table: one row per provider type, at most two rows.
                "CREATE TABLE providers (\n",
                "    id                     INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    provider_type          TEXT    NOT NULL UNIQUE\n",
                "                               CHECK (provider_type IN ('openai','anthropic')),\n",
                "    display_name           TEXT    NOT NULL,\n",
                "    last_sync_attempted_at INTEGER,\n",
                "    last_sync_succeeded_at INTEGER,\n",
                "    last_sync_status       TEXT    NOT NULL\n",
                "                               DEFAULT 'never'\n",
                "                               CHECK (last_sync_status IN ('ok','failed','never')),\n",
                "    created_at             INTEGER NOT NULL\n",
                ");\n",
                // usage_records now keyed to provider_id (no key_id).
                "CREATE TABLE usage_records (\n",
                "    id                    INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    provider_id           INTEGER NOT NULL\n",
                "                              REFERENCES providers(id) ON DELETE CASCADE,\n",
                "    provider              TEXT    NOT NULL,\n",
                "    model                 TEXT    NOT NULL DEFAULT '',\n",
                "    bucket_start          INTEGER NOT NULL,\n",
                "    bucket_end            INTEGER NOT NULL,\n",
                "    bucket_granularity    TEXT    NOT NULL\n",
                "                              CHECK (bucket_granularity IN ('minute','hour','day')),\n",
                "    input_tokens          INTEGER,\n",
                "    output_tokens         INTEGER,\n",
                "    cache_creation_tokens INTEGER,\n",
                "    cache_read_tokens     INTEGER,\n",
                "    request_count         INTEGER,\n",
                "    cost_usd              REAL,\n",
                "    cost_source           TEXT    NOT NULL\n",
                "                              DEFAULT 'reported'\n",
                "                              CHECK (cost_source IN ('reported','computed')),\n",
                "    provider_metadata     TEXT,\n",
                "    fetched_at            INTEGER NOT NULL\n",
                ");\n",
                "CREATE INDEX idx_usage_records_provider_bucket\n",
                "    ON usage_records (provider_id, bucket_start);\n",
                "CREATE UNIQUE INDEX idx_usage_records_upsert\n",
                "    ON usage_records (provider_id, model, bucket_start, bucket_granularity, provider);\n",
                // balances now keyed to provider_id.
                "CREATE TABLE balances (\n",
                "    id          INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    provider_id INTEGER NOT NULL\n",
                "                    REFERENCES providers(id) ON DELETE CASCADE,\n",
                "    amount_usd  REAL,\n",
                "    shape       TEXT    NOT NULL\n",
                "                    CHECK (shape IN (\n",
                "                        'remaining_credit',\n",
                "                        'spend_against_cap',\n",
                "                        'spend_this_period',\n",
                "                        'unknown'\n",
                "                    )),\n",
                "    note        TEXT,\n",
                "    as_of       INTEGER NOT NULL,\n",
                "    fetched_at  INTEGER NOT NULL\n",
                ");\n",
                "CREATE INDEX idx_balances_provider\n",
                "    ON balances (provider_id, fetched_at DESC);\n",
            ),
            atomic: false,
        },
        Migration {
            id: 4,
            // v4: Remove the CHECK constraint on provider_type so new providers
            // can be added without a schema migration. The Rust type system
            // enforces valid slugs at the application boundary.
            //
            // SQLite does not support DROP CONSTRAINT. The naive workaround
            // (rename providers → providers_old, create new providers, copy, drop
            // providers_old) fails because SQLite 3.26+ auto-updates FK references
            // in child tables when a parent is renamed — so usage_records and
            // balances end up referencing providers_old, which is then dropped.
            //
            // Safe approach: recreate all three tables with _v4 suffixes, copy data,
            // drop the old tables in FK-safe order (referencing tables first), then
            // rename the new tables into place. Renaming providers_v4 → providers
            // triggers SQLite's FK auto-update intentionally, rewriting
            // REFERENCES providers_v4(id) to REFERENCES providers(id) in the new
            // child tables before they are themselves renamed.
            sql: concat!(
                // New providers table (no CHECK constraint on provider_type).
                "CREATE TABLE providers_v4 (\n",
                "    id                     INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    provider_type          TEXT    NOT NULL UNIQUE,\n",
                "    display_name           TEXT    NOT NULL,\n",
                "    last_sync_attempted_at INTEGER,\n",
                "    last_sync_succeeded_at INTEGER,\n",
                "    last_sync_status       TEXT    NOT NULL\n",
                "                               DEFAULT 'never'\n",
                "                               CHECK (last_sync_status IN ('ok','failed','never')),\n",
                "    created_at             INTEGER NOT NULL\n",
                ");\n",
                // New child tables referencing providers_v4.
                "CREATE TABLE usage_records_v4 (\n",
                "    id                    INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    provider_id           INTEGER NOT NULL\n",
                "                              REFERENCES providers_v4(id) ON DELETE CASCADE,\n",
                "    provider              TEXT    NOT NULL,\n",
                "    model                 TEXT    NOT NULL DEFAULT '',\n",
                "    bucket_start          INTEGER NOT NULL,\n",
                "    bucket_end            INTEGER NOT NULL,\n",
                "    bucket_granularity    TEXT    NOT NULL\n",
                "                              CHECK (bucket_granularity IN ('minute','hour','day')),\n",
                "    input_tokens          INTEGER,\n",
                "    output_tokens         INTEGER,\n",
                "    cache_creation_tokens INTEGER,\n",
                "    cache_read_tokens     INTEGER,\n",
                "    request_count         INTEGER,\n",
                "    cost_usd              REAL,\n",
                "    cost_source           TEXT    NOT NULL\n",
                "                              DEFAULT 'reported'\n",
                "                              CHECK (cost_source IN ('reported','computed')),\n",
                "    provider_metadata     TEXT,\n",
                "    fetched_at            INTEGER NOT NULL\n",
                ");\n",
                "CREATE TABLE balances_v4 (\n",
                "    id          INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    provider_id INTEGER NOT NULL\n",
                "                    REFERENCES providers_v4(id) ON DELETE CASCADE,\n",
                "    amount_usd  REAL,\n",
                "    shape       TEXT    NOT NULL\n",
                "                    CHECK (shape IN (\n",
                "                        'remaining_credit',\n",
                "                        'spend_against_cap',\n",
                "                        'spend_this_period',\n",
                "                        'unknown'\n",
                "                    )),\n",
                "    note        TEXT,\n",
                "    as_of       INTEGER NOT NULL,\n",
                "    fetched_at  INTEGER NOT NULL\n",
                ");\n",
                // Copy data.
                "INSERT INTO providers_v4 SELECT * FROM providers;\n",
                "INSERT INTO usage_records_v4 SELECT * FROM usage_records;\n",
                "INSERT INTO balances_v4 SELECT * FROM balances;\n",
                // Drop old tables in FK-safe order: referencing before referenced.
                "DROP TABLE usage_records;\n",
                "DROP TABLE balances;\n",
                "DROP TABLE providers;\n",
                // Rename into place. Renaming providers_v4 → providers triggers
                // FK auto-update in usage_records_v4/balances_v4 (desired here).
                "ALTER TABLE providers_v4 RENAME TO providers;\n",
                "ALTER TABLE usage_records_v4 RENAME TO usage_records;\n",
                "ALTER TABLE balances_v4 RENAME TO balances;\n",
                // Recreate indices (dropped with old tables).
                "CREATE INDEX idx_usage_records_provider_bucket\n",
                "    ON usage_records (provider_id, bucket_start);\n",
                "CREATE UNIQUE INDEX idx_usage_records_upsert\n",
                "    ON usage_records (provider_id, model, bucket_start, bucket_granularity, provider);\n",
                "CREATE INDEX idx_balances_provider\n",
                "    ON balances (provider_id, fetched_at DESC);\n",
            ),
            atomic: false,
        },
        Migration {
            id: 5,
            sql: concat!(
                "CREATE TABLE IF NOT EXISTS cached_claude_code_result (\n",
                "    id         INTEGER PRIMARY KEY CHECK (id = 1),\n",
                "    blob       TEXT    NOT NULL,\n",
                "    fetched_at INTEGER NOT NULL\n",
                ");\n",
            ),
            atomic: false,
        },
        Migration {
            id: 6,
            // v6: Drop the widget_layouts table created in migration 1.
            // It was never used by any application code and is not planned for v1.x.
            sql: "DROP TABLE IF EXISTS widget_layouts;\n",
            atomic: false,
        },
        Migration {
            id: 7,
            // v7: Add a nullable `team_id` column on `providers`.
            //
            // Only the x.ai provider currently uses it (its billing endpoints
            // require a team UUID in the URL and x.ai exposes no introspection
            // path — see crates/core/src/providers/xai.rs module docs).
            // For every other provider this is NULL.
            sql: "ALTER TABLE providers ADD COLUMN team_id TEXT;\n",
            atomic: false,
        },
        Migration {
            id: 8,
            // v8: Drop x.ai (Grok) support.
            //
            // Deletes every `xai` provider row together with its usage and
            // balance rows. The child rows are deleted explicitly (children
            // first) rather than relying on ON DELETE CASCADE, so the result
            // does not depend on the connection's foreign_keys pragma.
            //
            // The x.ai API key itself lives in the OS keystore, which SQL
            // cannot reach. `pending_keystore_deletions` queues the keystore
            // account name; `manage::process_pending_keystore_deletions`
            // removes the secret (best-effort, idempotent) the first time the
            // migrated app starts and then clears the queue row. Before
            // multi-account support the keystore account name was the
            // provider type, hence the literal 'xai'.
            sql: concat!(
                "DELETE FROM usage_records\n",
                "    WHERE provider_id IN (SELECT id FROM providers WHERE provider_type = 'xai');\n",
                "DELETE FROM balances\n",
                "    WHERE provider_id IN (SELECT id FROM providers WHERE provider_type = 'xai');\n",
                "DELETE FROM providers WHERE provider_type = 'xai';\n",
                "CREATE TABLE pending_keystore_deletions (\n",
                "    account TEXT PRIMARY KEY\n",
                ");\n",
                "INSERT INTO pending_keystore_deletions (account) VALUES ('xai');\n",
            ),
            atomic: true,
        },
        Migration {
            id: 9,
            // v9: Rebuild `providers` for multi-account support, provider
            // management, and failed-sync tracking.
            //
            // Changes to `providers`:
            //   - drops UNIQUE on provider_type (several accounts of one type);
            //     a partial unique index keeps `claude_code` single, because
            //     it reads the one local Claude Code login
            //   - drops team_id (only x.ai used it; removed in v8)
            //   - adds account_label, sort_order, include_in_totals,
            //     sync_paused, keystore_account, key_hint
            //   - adds last_error_kind / last_error_message / last_error_detail,
            //     failing_since, consecutive_failures
            //   - adds cost_backfill_from and cost_backfill_tried_at (see v10)
            //
            // Existing rows keep pointing at their existing keystore entry:
            // keystore_account is set to the provider type, which is the
            // account name every pre-v9 build stored the secret under. No
            // secret is moved or rewritten. `claude_code` has no key, so its
            // keystore_account is NULL. sort_order preserves the previous
            // display order (created_at ascending).
            //
            // SQLite cannot drop a constraint or column in place, so the table
            // is rebuilt using the same pattern as v4 (see the comment there
            // for the rename trap it avoids): recreate all three tables with a
            // _v9 suffix, copy, drop the old tables children-first, rename the
            // new tables into place. `usage_records` and `balances` keep their
            // exact schema; they are rebuilt only so their foreign keys end up
            // referencing the new `providers`.
            //
            // The copies use explicit column lists. Child rows whose
            // provider_id has no provider row (not expected; foreign keys are
            // always on) are not copied — they are invisible to the app and
            // would otherwise abort the whole migration on the FK check.
            //
            // AUTOINCREMENT's high-water mark for `providers` is carried over
            // so a provider id is never reused after the rebuild.
            sql: concat!(
                "CREATE TABLE providers_v9 (\n",
                "    id                     INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    provider_type          TEXT    NOT NULL,\n",
                "    display_name           TEXT    NOT NULL,\n",
                "    account_label          TEXT,\n",
                "    sort_order             INTEGER NOT NULL DEFAULT 0,\n",
                "    include_in_totals      INTEGER NOT NULL DEFAULT 1\n",
                "                               CHECK (include_in_totals IN (0, 1)),\n",
                "    sync_paused            INTEGER NOT NULL DEFAULT 0\n",
                "                               CHECK (sync_paused IN (0, 1)),\n",
                "    keystore_account       TEXT,\n",
                "    key_hint               TEXT,\n",
                "    last_sync_attempted_at INTEGER,\n",
                "    last_sync_succeeded_at INTEGER,\n",
                "    last_sync_status       TEXT    NOT NULL\n",
                "                               DEFAULT 'never'\n",
                "                               CHECK (last_sync_status IN ('ok','failed','never')),\n",
                "    last_error_kind        TEXT,\n",
                "    last_error_message     TEXT,\n",
                "    last_error_detail      TEXT,\n",
                "    failing_since          INTEGER,\n",
                "    consecutive_failures   INTEGER NOT NULL DEFAULT 0,\n",
                "    cost_backfill_from     INTEGER,\n",
                "    cost_backfill_tried_at INTEGER,\n",
                "    created_at             INTEGER NOT NULL\n",
                ");\n",
                "CREATE TABLE usage_records_v9 (\n",
                "    id                    INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    provider_id           INTEGER NOT NULL\n",
                "                              REFERENCES providers_v9(id) ON DELETE CASCADE,\n",
                "    provider              TEXT    NOT NULL,\n",
                "    model                 TEXT    NOT NULL DEFAULT '',\n",
                "    bucket_start          INTEGER NOT NULL,\n",
                "    bucket_end            INTEGER NOT NULL,\n",
                "    bucket_granularity    TEXT    NOT NULL\n",
                "                              CHECK (bucket_granularity IN ('minute','hour','day')),\n",
                "    input_tokens          INTEGER,\n",
                "    output_tokens         INTEGER,\n",
                "    cache_creation_tokens INTEGER,\n",
                "    cache_read_tokens     INTEGER,\n",
                "    request_count         INTEGER,\n",
                "    cost_usd              REAL,\n",
                "    cost_source           TEXT    NOT NULL\n",
                "                              DEFAULT 'reported'\n",
                "                              CHECK (cost_source IN ('reported','computed')),\n",
                "    provider_metadata     TEXT,\n",
                "    fetched_at            INTEGER NOT NULL\n",
                ");\n",
                "CREATE TABLE balances_v9 (\n",
                "    id          INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    provider_id INTEGER NOT NULL\n",
                "                    REFERENCES providers_v9(id) ON DELETE CASCADE,\n",
                "    amount_usd  REAL,\n",
                "    shape       TEXT    NOT NULL\n",
                "                    CHECK (shape IN (\n",
                "                        'remaining_credit',\n",
                "                        'spend_against_cap',\n",
                "                        'spend_this_period',\n",
                "                        'unknown'\n",
                "                    )),\n",
                "    note        TEXT,\n",
                "    as_of       INTEGER NOT NULL,\n",
                "    fetched_at  INTEGER NOT NULL\n",
                ");\n",
                // Copy providers. sort_order = 0-based rank by (created_at, id).
                "INSERT INTO providers_v9 (\n",
                "    id, provider_type, display_name, account_label, sort_order,\n",
                "    include_in_totals, sync_paused, keystore_account, key_hint,\n",
                "    last_sync_attempted_at, last_sync_succeeded_at, last_sync_status,\n",
                "    last_error_kind, last_error_message, last_error_detail,\n",
                "    failing_since, consecutive_failures, cost_backfill_from, created_at)\n",
                "SELECT\n",
                "    p.id, p.provider_type, p.display_name, NULL,\n",
                "    (SELECT COUNT(*) FROM providers q\n",
                "      WHERE q.created_at < p.created_at\n",
                "         OR (q.created_at = p.created_at AND q.id < p.id)),\n",
                "    1, 0,\n",
                "    CASE WHEN p.provider_type = 'claude_code' THEN NULL ELSE p.provider_type END,\n",
                "    NULL,\n",
                "    p.last_sync_attempted_at, p.last_sync_succeeded_at, p.last_sync_status,\n",
                "    NULL, NULL, NULL,\n",
                "    NULL, 0, NULL, p.created_at\n",
                "FROM providers p;\n",
                // Carry over the AUTOINCREMENT high-water mark.
                "INSERT INTO sqlite_sequence (name, seq)\n",
                "    SELECT 'providers_v9', 0\n",
                "    WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'providers_v9');\n",
                "UPDATE sqlite_sequence\n",
                "    SET seq = MAX(seq, COALESCE(\n",
                "        (SELECT seq FROM sqlite_sequence WHERE name = 'providers'), 0))\n",
                "    WHERE name = 'providers_v9';\n",
                // Copy child rows.
                "INSERT INTO usage_records_v9 (\n",
                "    id, provider_id, provider, model, bucket_start, bucket_end,\n",
                "    bucket_granularity, input_tokens, output_tokens,\n",
                "    cache_creation_tokens, cache_read_tokens, request_count,\n",
                "    cost_usd, cost_source, provider_metadata, fetched_at)\n",
                "SELECT\n",
                "    id, provider_id, provider, model, bucket_start, bucket_end,\n",
                "    bucket_granularity, input_tokens, output_tokens,\n",
                "    cache_creation_tokens, cache_read_tokens, request_count,\n",
                "    cost_usd, cost_source, provider_metadata, fetched_at\n",
                "FROM usage_records\n",
                "WHERE provider_id IN (SELECT id FROM providers_v9);\n",
                "INSERT INTO balances_v9 (\n",
                "    id, provider_id, amount_usd, shape, note, as_of, fetched_at)\n",
                "SELECT id, provider_id, amount_usd, shape, note, as_of, fetched_at\n",
                "FROM balances\n",
                "WHERE provider_id IN (SELECT id FROM providers_v9);\n",
                // Drop old tables in FK-safe order: referencing before referenced.
                "DROP TABLE usage_records;\n",
                "DROP TABLE balances;\n",
                "DROP TABLE providers;\n",
                // Rename into place. Renaming providers_v9 → providers triggers
                // FK auto-update in usage_records_v9/balances_v9 (desired here).
                "ALTER TABLE providers_v9 RENAME TO providers;\n",
                "ALTER TABLE usage_records_v9 RENAME TO usage_records;\n",
                "ALTER TABLE balances_v9 RENAME TO balances;\n",
                // Recreate indices (dropped with old tables).
                "CREATE INDEX idx_usage_records_provider_bucket\n",
                "    ON usage_records (provider_id, bucket_start);\n",
                "CREATE UNIQUE INDEX idx_usage_records_upsert\n",
                "    ON usage_records (provider_id, model, bucket_start, bucket_granularity, provider);\n",
                "CREATE INDEX idx_balances_provider\n",
                "    ON balances (provider_id, fetched_at DESC);\n",
                // claude_code stays single-account.
                "CREATE UNIQUE INDEX idx_providers_single_claude_code\n",
                "    ON providers (provider_type) WHERE provider_type = 'claude_code';\n",
            ),
            atomic: true,
        },
        Migration {
            id: 10,
            // v10: Schedule a one-time re-fetch of cost history for OpenAI and
            // Anthropic providers.
            //
            // Before this release, cost line items that mapped to the same
            // (model, day) overwrote each other on write (INSERT OR REPLACE on
            // idx_usage_records_upsert), so stored daily cost is undercounted
            // for every day already in the database. The write path is fixed in
            // `crud::upsert_usage_records`; this migration makes the sync
            // engine repair the stored history.
            //
            // cost_backfill_from is the bucket_start of the provider's oldest
            // stored cost row. On the next sync the coordinator also asks the
            // provider for the cost from there on, the corrected upsert
            // overwrites every affected day, and the marker is cleared once
            // all of it has been stored. If that fails it is tried again at
            // most once a day; cost_backfill_tried_at is the last try.
            // Providers with no stored cost rows have nothing to repair and
            // stay NULL.
            sql: concat!(
                "UPDATE providers\n",
                "    SET cost_backfill_from = (\n",
                "        SELECT MIN(u.bucket_start) FROM usage_records u\n",
                "        WHERE u.provider_id = providers.id AND u.cost_usd IS NOT NULL)\n",
                "    WHERE provider_type IN ('openai', 'anthropic');\n",
            ),
            atomic: true,
        },
        Migration {
            id: 11,
            // v11: Budgets & alerts. Only adds tables; no existing row changes.
            //
            // - budgets: a soft monthly limit in USD. provider_id NULL is the
            //   overall budget across API providers; the unique index allows
            //   one budget per scope (provider ids start at 1, so 0 stands for
            //   "overall" without clashing).
            // - alerts: one row per alert occurrence, identified by
            //   occurrence_key (see `alerts` module docs). `data` is the JSON
            //   form of `alerts::AlertData`.
            // - alert_settings: at most one row holding `AlertSettings` as
            //   JSON; no row means defaults.
            // - usage_limit_readings: the latest percentage read for each
            //   plan limit or credit quota, so those rules can be evaluated
            //   again (settings change, app start) without a new API call.
            //   window_id identifies the reset window the reading belongs to.
            //
            // Everything tied to a provider goes when the provider goes.
            sql: concat!(
                "CREATE TABLE budgets (\n",
                "    id            INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    provider_id   INTEGER REFERENCES providers(id) ON DELETE CASCADE,\n",
                "    limit_usd     REAL    NOT NULL CHECK (limit_usd > 0),\n",
                "    alert_percent INTEGER NOT NULL DEFAULT 80\n",
                "                      CHECK (alert_percent BETWEEN 1 AND 100),\n",
                "    created_at    INTEGER NOT NULL,\n",
                "    updated_at    INTEGER NOT NULL\n",
                ");\n",
                "CREATE UNIQUE INDEX idx_budgets_scope\n",
                "    ON budgets (COALESCE(provider_id, 0));\n",
                "CREATE TABLE alerts (\n",
                "    id             INTEGER PRIMARY KEY AUTOINCREMENT,\n",
                "    occurrence_key TEXT    NOT NULL UNIQUE,\n",
                "    provider_id    INTEGER REFERENCES providers(id) ON DELETE CASCADE,\n",
                "    severity       TEXT    NOT NULL\n",
                "                       CHECK (severity IN ('warning','critical')),\n",
                "    title          TEXT    NOT NULL,\n",
                "    detail         TEXT    NOT NULL,\n",
                "    data           TEXT    NOT NULL,\n",
                "    raised_at      INTEGER NOT NULL,\n",
                "    notified_at    INTEGER,\n",
                "    notified_severity TEXT,\n",
                "    snoozed_until  INTEGER,\n",
                "    dismissed_at   INTEGER,\n",
                "    resolved_at    INTEGER\n",
                ");\n",
                "CREATE TABLE alert_settings (\n",
                "    id       INTEGER PRIMARY KEY CHECK (id = 1),\n",
                "    settings TEXT    NOT NULL\n",
                ");\n",
                "CREATE TABLE usage_limit_readings (\n",
                "    provider_id  INTEGER NOT NULL REFERENCES providers(id) ON DELETE CASCADE,\n",
                "    limit_key    TEXT    NOT NULL,\n",
                "    label        TEXT    NOT NULL,\n",
                "    percent_used REAL    NOT NULL,\n",
                "    used         REAL,\n",
                "    quota        REAL,\n",
                "    resets_at    INTEGER,\n",
                "    window_id    INTEGER NOT NULL,\n",
                "    read_at      INTEGER NOT NULL,\n",
                "    PRIMARY KEY (provider_id, limit_key)\n",
                ");\n",
            ),
            atomic: true,
        },
        Migration {
            id: 12,
            // v12: Claude subscriptions, read by asking the Claude Code
            // program instead of using its sign-in token.
            //
            // - Drops the cached answer of the retired usage request.
            // - Drops the index that kept `claude_code` single: there can be
            //   several subscriptions, one configuration folder each.
            // - claude_subscriptions: one row per `claude_code` provider.
            //   config_dir NULL is the default Claude Code sign-in.
            //   folder_key is the folder in normalised form ('' for the
            //   default); its UNIQUE constraint is what forbids two
            //   subscriptions on one folder and a second default.
            //   The sign-in columns hold what Claude Code last reported.
            //   usage_requested_at is when usage was last asked for, good
            //   or bad; reading_at is when the stored reading was taken.
            //   unanswered_checks counts requests in a row without a report.
            // - usage_limit_readings gains the fields of a Claude limit that
            //   alerts do not need, so a limit is stored once and the screen
            //   and the alerts cannot disagree. They are NULL for other
            //   providers. Rows of the old method keep serving open alerts
            //   until the first new reading replaces them; they are not
            //   shown, because reading_at is still NULL. A limit missing
            //   from the latest reading stays, with reported = 0, until its
            //   window is over, so that it is recognised if it returns.
            // - claude_code_program: at most one row; the optional
            //   user-set program path and the "checks stopped" marker.
            //   halt_retry_at is set if checks stopped because requests did
            //   not end in time: when the next one is tried. NULL if one may
            //   have run as a prompt: nothing is tried automatically.
            //
            // An existing `claude_code` row becomes the default subscription.
            sql: concat!(
                "DROP TABLE IF EXISTS cached_claude_code_result;\n",
                "DROP INDEX idx_providers_single_claude_code;\n",
                "ALTER TABLE usage_limit_readings ADD COLUMN kind TEXT;\n",
                "ALTER TABLE usage_limit_readings ADD COLUMN limit_group TEXT;\n",
                "ALTER TABLE usage_limit_readings ADD COLUMN scope_name TEXT;\n",
                "ALTER TABLE usage_limit_readings ADD COLUMN severity TEXT;\n",
                "ALTER TABLE usage_limit_readings ADD COLUMN is_active INTEGER;\n",
                "ALTER TABLE usage_limit_readings ADD COLUMN position INTEGER;\n",
                "ALTER TABLE usage_limit_readings\n",
                "    ADD COLUMN reported INTEGER NOT NULL DEFAULT 1;\n",
                "CREATE TABLE claude_code_program (\n",
                "    id             INTEGER PRIMARY KEY CHECK (id = 1),\n",
                "    custom_path    TEXT,\n",
                "    halted_version TEXT,\n",
                "    halted_at      INTEGER,\n",
                "    halt_retry_at  INTEGER\n",
                ");\n",
                "CREATE TABLE claude_subscriptions (\n",
                "    provider_id        INTEGER PRIMARY KEY\n",
                "                           REFERENCES providers(id) ON DELETE CASCADE,\n",
                "    config_dir         TEXT,\n",
                "    folder_key         TEXT    NOT NULL UNIQUE,\n",
                "    sign_in_state      TEXT    NOT NULL DEFAULT 'unknown'\n",
                "                           CHECK (sign_in_state IN ('unknown','signed_in',\n",
                "                               'signed_out','expired','not_subscription')),\n",
                "    email              TEXT,\n",
                "    org_id             TEXT,\n",
                "    organization       TEXT,\n",
                "    subscription_type  TEXT,\n",
                "    plan_tier          TEXT,\n",
                "    login_expires_at   INTEGER,\n",
                "    sign_in_checked_at INTEGER,\n",
                "    usage_requested_at INTEGER,\n",
                "    unanswered_checks  INTEGER NOT NULL DEFAULT 0,\n",
                "    reading_at         INTEGER,\n",
                "    extra_usage        TEXT,\n",
                "    CHECK ((config_dir IS NULL) = (folder_key = ''))\n",
                ");\n",
                "INSERT INTO claude_subscriptions (provider_id, folder_key)\n",
                "    SELECT id, '' FROM providers WHERE provider_type = 'claude_code';\n",
            ),
            atomic: true,
        },
    ]
}

/// Runs all unapplied migrations in order. Safe to call on every startup:
/// already-applied migrations are skipped.
///
/// The schema_migrations table is bootstrapped first (via CREATE TABLE IF NOT
/// EXISTS) so the runner works even on a brand-new database.
///
/// Callers that open an existing database *file* must call
/// `Database`'s pre-migration backup first (see `db::backup_before_migrations`);
/// this function only applies migrations.
pub fn run_migrations(conn: &Connection) -> Result<()> {
    run_migrations_up_to(conn, i64::MAX)
}

/// Applies unapplied migrations whose id is `<= max_id`. `run_migrations` is
/// this with no upper bound; tests use a bound to build a database at an
/// older schema version.
pub(crate) fn run_migrations_up_to(conn: &Connection, max_id: i64) -> Result<()> {
    // Bootstrap the migrations table itself.
    conn.execute_batch(schema::CREATE_SCHEMA_MIGRATIONS)
        .context("failed to create schema_migrations table")?;

    for migration in migrations() {
        if migration.id > max_id {
            break;
        }

        let already_applied: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM schema_migrations WHERE id = ?1",
                [migration.id],
                |row| row.get(0),
            )
            .context("failed to query schema_migrations")?;

        if already_applied {
            continue;
        }

        if migration.atomic {
            apply_atomic(conn, &migration)?;
        } else {
            conn.execute_batch(migration.sql)
                .with_context(|| format!("failed to apply migration {}", migration.id))?;
            record_applied(conn, migration.id)?;
        }
    }

    Ok(())
}

/// Applies one migration all-or-nothing.
///
/// The migration SQL, a foreign-key integrity check, and the
/// `schema_migrations` row are committed together. If any step fails the
/// transaction is rolled back (by `Transaction`'s drop) and the database —
/// schema and data — is exactly as it was before the call, with the migration
/// still unapplied.
fn apply_atomic(conn: &Connection, migration: &Migration) -> Result<()> {
    // IMMEDIATE takes the write lock up front, so the migration cannot fail
    // half-way through on a lock upgrade.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .with_context(|| format!("failed to begin migration {}", migration.id))?;

    // Dangling rows that are already there (only possible if something wrote
    // with foreign keys off) are not this migration's doing and must not make
    // the database un-openable; only *new* violations are a reason to stop.
    let violations_before = foreign_key_violations(&tx)
        .with_context(|| format!("failed to check foreign keys before migration {}", migration.id))?;

    tx.execute_batch(migration.sql)
        .with_context(|| format!("failed to apply migration {}", migration.id))?;

    // Refuse to commit a migration that leaves a dangling foreign key it did
    // not start with. This checks the data regardless of whether FK
    // enforcement is on for the connection.
    let violations = foreign_key_violations(&tx)
        .with_context(|| format!("failed to verify foreign keys after migration {}", migration.id))?;
    if violations > violations_before {
        anyhow::bail!(
            "migration {} would leave {} new foreign-key violation(s); rolled back",
            migration.id,
            violations - violations_before
        );
    }

    record_applied(&tx, migration.id)?;

    tx.commit()
        .with_context(|| format!("failed to commit migration {}", migration.id))?;
    Ok(())
}

fn record_applied(conn: &Connection, id: i64) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    conn.execute(
        "INSERT INTO schema_migrations (id, applied_at) VALUES (?1, ?2)",
        rusqlite::params![id, now],
    )
    .with_context(|| format!("failed to record migration {id}"))?;
    Ok(())
}

/// Number of rows reported by `PRAGMA foreign_key_check` (0 = clean).
pub(crate) fn foreign_key_violations(conn: &Connection) -> Result<usize> {
    let mut stmt = conn
        .prepare("PRAGMA foreign_key_check")
        .context("prepare foreign_key_check")?;
    let mut rows = stmt.query([]).context("run foreign_key_check")?;
    let mut count = 0;
    while rows.next().context("read foreign_key_check row")?.is_some() {
        count += 1;
    }
    Ok(count)
}

/// Which migrations a database has and has not applied.
pub(crate) struct MigrationState {
    /// Ids recorded in `schema_migrations`. Empty for a brand-new database.
    pub applied: Vec<i64>,
    /// Ids known to this build that are not yet applied, ascending.
    pub pending: Vec<i64>,
}

/// Reads the migration state without changing the database.
pub(crate) fn migration_state(conn: &Connection) -> Result<MigrationState> {
    let has_table: bool = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master
             WHERE type = 'table' AND name = 'schema_migrations'",
            [],
            |row| row.get(0),
        )
        .context("failed to inspect sqlite_master")?;

    let applied: Vec<i64> = if has_table {
        let mut stmt = conn
            .prepare("SELECT id FROM schema_migrations ORDER BY id")
            .context("prepare schema_migrations read")?;
        let ids = stmt
            .query_map([], |row| row.get(0))
            .context("query schema_migrations")?
            .collect::<rusqlite::Result<Vec<i64>>>()
            .context("read schema_migrations")?;
        ids
    } else {
        Vec::new()
    };

    let pending = migrations()
        .iter()
        .map(|m| m.id)
        .filter(|id| !applied.contains(id))
        .collect();

    Ok(MigrationState { applied, pending })
}

/// Test fixture: a database as a real v7 install would hold it.
#[cfg(test)]
pub(crate) mod fixtures {
    use rusqlite::Connection;

    /// 2026-04-15 00:00:00 UTC.
    pub(crate) const DAY: i64 = 1_776_211_200;
    pub(crate) const XAI_TEAM_ID: &str = "11111111-2222-3333-4444-555555555555";

    /// Rows per table after `populate_v7`, and how many of them belong to x.ai.
    pub(crate) const USAGE_ROWS: i64 = 15;
    pub(crate) const USAGE_ROWS_XAI: i64 = 3;
    pub(crate) const BALANCE_ROWS: i64 = 5;
    pub(crate) const BALANCE_ROWS_XAI: i64 = 2;

    /// Fills a database that is at schema v7 with providers (including `xai`
    /// with a team id), hour- and day-granularity usage rows, and balances.
    ///
    /// Provider id 6 is inserted and deleted again, so the AUTOINCREMENT
    /// high-water mark (6) is above the highest live id (5).
    pub(crate) fn populate_v7(conn: &Connection) {
        conn.execute_batch(&format!(
            "INSERT INTO providers
                 (id, provider_type, display_name, last_sync_attempted_at,
                  last_sync_succeeded_at, last_sync_status, created_at, team_id)
             VALUES
                 (1, 'openai',      'OpenAI',           5000, 5000, 'ok',     100, NULL),
                 (2, 'anthropic',   'Anthropic (work)', 5100, 4000, 'failed', 300, NULL),
                 (3, 'xai',         'Grok',             5200, 5200, 'ok',     200, '{team}'),
                 (4, 'claude_code', 'Claude Code',      NULL, NULL, 'never',  400, NULL),
                 (5, 'elevenlabs',  'ElevenLabs',       5300, 5300, 'ok',     300, NULL),
                 (6, 'temporary',   'Removed again',    NULL, NULL, 'never',  500, NULL);
             DELETE FROM providers WHERE id = 6;

             INSERT INTO usage_records
                 (provider_id, provider, model, bucket_start, bucket_end, bucket_granularity,
                  input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                  request_count, cost_usd, cost_source, provider_metadata, fetched_at)
             VALUES
                 -- openai: hourly tokens
                 (1, 'openai', 'gpt-4o',      {d},        {d} + 3600,  'hour', 1000, 200, NULL, 100, 3, NULL, 'reported', '{{\"endpoint\":\"completions\"}}', 5000),
                 (1, 'openai', 'gpt-4o',      {d} + 3600, {d} + 7200,  'hour', 2000, 400, NULL, 0,   5, NULL, 'reported', '{{\"endpoint\":\"completions\"}}', 5000),
                 (1, 'openai', 'gpt-4o-mini', {d},        {d} + 3600,  'hour', 300,  30,  NULL, 0,   1, NULL, 'reported', NULL, 5000),
                 -- openai: daily cost, as the overwrite bug left it
                 (1, 'openai', 'gpt-4o',      {d},         {d} + 86400, 'day', NULL, NULL, NULL, NULL, NULL, 0.25, 'reported', '{{\"line_item\":\"gpt-4o, cached input\"}}', 5000),
                 (1, 'openai', '',            {d},         {d} + 86400, 'day', NULL, NULL, NULL, NULL, NULL, 0.03, 'reported', '{{\"line_item\":\"code interpreter\"}}', 5000),
                 (1, 'openai', 'gpt-4o',      {d} - 86400, {d},         'day', NULL, NULL, NULL, NULL, NULL, 1.75, 'reported', NULL, 4000),
                 -- anthropic
                 (2, 'anthropic', 'claude-sonnet-4-6', {d},          {d} + 3600,   'hour', 2000, 400, 50, 500, NULL, NULL, 'reported', NULL, 4000),
                 (2, 'anthropic', 'claude-haiku-4-5',  {d},          {d} + 3600,   'hour', 100,  10,  0,  0,   NULL, NULL, 'reported', NULL, 4000),
                 (2, 'anthropic', 'claude-sonnet-4-6', {d},          {d} + 86400,  'day',  NULL, NULL, NULL, NULL, NULL, 0.5,  'reported', NULL, 4000),
                 (2, 'anthropic', 'claude-sonnet-4-6', {d} - 172800, {d} - 86400,  'day',  NULL, NULL, NULL, NULL, NULL, 6.5,  'reported', NULL, 3000),
                 -- xai
                 (3, 'xai', 'grok-4', {d},         {d} + 3600,  'hour', 10, 20, NULL, NULL, 1, NULL, 'reported', NULL, 5200),
                 (3, 'xai', '',       {d},         {d} + 86400, 'day',  NULL, NULL, NULL, NULL, NULL, 2.0, 'reported', NULL, 5200),
                 (3, 'xai', '',       {d} - 86400, {d},         'day',  NULL, NULL, NULL, NULL, NULL, 3.0, 'reported', NULL, 5200),
                 -- elevenlabs: credits in metadata, no cost
                 (5, 'elevenlabs', '', {d},         {d} + 86400, 'day', NULL, NULL, NULL, NULL, NULL, NULL, 'reported', '{{\"credits\":1200}}', 5300),
                 (5, 'elevenlabs', '', {d} - 86400, {d},         'day', NULL, NULL, NULL, NULL, NULL, NULL, 'reported', '{{\"credits\":800}}',  5300);

             INSERT INTO balances (provider_id, amount_usd, shape, note, as_of, fetched_at)
             VALUES
                 (1, 12.34, 'spend_this_period', 'calendar-month UTC spend', 4990, 5000),
                 (1, 10.00, 'spend_this_period', NULL,                       3990, 4000),
                 (2, NULL,  'unknown',           NULL,                       3990, 4000),
                 (3, 25.00, 'remaining_credit',  'prepaid',                  5190, 5200),
                 (3, 26.00, 'remaining_credit',  'prepaid',                  4190, 4200);",
            team = XAI_TEAM_ID,
            d = DAY,
        ))
        .expect("populate v7 fixture");
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use rusqlite::Connection;

    // -- v7 → latest on populated data ---------------------------------------

    /// An in-memory database at schema v7, populated.
    fn populated_v7() -> Connection {
        let conn = open_in_memory();
        run_migrations_up_to(&conn, 7).unwrap();
        populate_v7(&conn);
        conn
    }

    /// Every row of `sql` rendered as text, for before/after comparison.
    fn dump(conn: &Connection, sql: &str) -> Vec<String> {
        let mut stmt = conn.prepare(sql).unwrap();
        let cols = stmt.column_count();
        let mut out = Vec::new();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let cells: Vec<String> =
                (0..cols).map(|i| format!("{:?}", row.get_ref(i).unwrap())).collect();
            out.push(cells.join(" | "));
        }
        out
    }

    fn scalar(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn applied_ids(conn: &Connection) -> Vec<i64> {
        migration_state(conn).unwrap().applied
    }

    fn column_names(conn: &Connection, table: &str) -> Vec<String> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})")).unwrap();
        let names = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        names
    }

    const USAGE_DUMP: &str = "SELECT id, provider_id, provider, model, bucket_start, bucket_end,
            bucket_granularity, input_tokens, output_tokens, cache_creation_tokens,
            cache_read_tokens, request_count, cost_usd, cost_source, provider_metadata, fetched_at
         FROM usage_records WHERE provider != 'xai' ORDER BY id";
    const BALANCE_DUMP: &str = "SELECT b.id, b.provider_id, b.amount_usd, b.shape, b.note, b.as_of, b.fetched_at
         FROM balances b JOIN providers p ON p.id = b.provider_id
         WHERE p.provider_type != 'xai' ORDER BY b.id";
    const PROVIDER_DUMP: &str = "SELECT id, provider_type, display_name, last_sync_attempted_at,
            last_sync_succeeded_at, last_sync_status, created_at
         FROM providers WHERE provider_type != 'xai' ORDER BY id";

    #[test]
    fn fixture_is_a_v7_database() {
        let conn = populated_v7();
        assert_eq!(applied_ids(&conn), vec![1, 2, 3, 4, 5, 6, 7]);
        assert!(column_names(&conn, "providers").contains(&"team_id".to_string()));
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM providers"), 5);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM usage_records"), USAGE_ROWS);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM balances"), BALANCE_ROWS);
        assert_eq!(
            scalar(&conn, "SELECT COUNT(*) FROM usage_records WHERE bucket_granularity = 'hour'"),
            6
        );
        assert_eq!(
            scalar(&conn, "SELECT COUNT(*) FROM usage_records WHERE bucket_granularity = 'day'"),
            9
        );
    }

    #[test]
    fn v7_to_latest_keeps_every_surviving_row_and_value() {
        let conn = populated_v7();
        let usage_before = dump(&conn, USAGE_DUMP);
        let balances_before = dump(&conn, BALANCE_DUMP);
        let providers_before = dump(&conn, PROVIDER_DUMP);
        assert_eq!(usage_before.len() as i64, USAGE_ROWS - USAGE_ROWS_XAI);
        assert_eq!(balances_before.len() as i64, BALANCE_ROWS - BALANCE_ROWS_XAI);

        run_migrations(&conn).unwrap();

        assert_eq!(applied_ids(&conn), (1..=12).collect::<Vec<i64>>());

        // Row counts: everything except x.ai's rows.
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM providers"), 4);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM usage_records"), USAGE_ROWS - USAGE_ROWS_XAI);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM balances"), BALANCE_ROWS - BALANCE_ROWS_XAI);

        // Values: every column of every surviving row is unchanged, ids included.
        assert_eq!(dump(&conn, USAGE_DUMP), usage_before);
        assert_eq!(dump(&conn, BALANCE_DUMP), balances_before);
        assert_eq!(dump(&conn, PROVIDER_DUMP), providers_before);

        // Integrity.
        assert_eq!(foreign_key_violations(&conn).unwrap(), 0);
        let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
        assert_eq!(integrity, "ok");
    }

    #[test]
    fn v7_to_latest_removes_xai_and_queues_its_keystore_entry() {
        let conn = populated_v7();
        run_migrations(&conn).unwrap();

        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM providers WHERE provider_type = 'xai'"), 0);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM usage_records WHERE provider = 'xai'"), 0);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM usage_records WHERE provider_id = 3"), 0);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM balances WHERE provider_id = 3"), 0);
        assert!(!column_names(&conn, "providers").contains(&"team_id".to_string()));
        assert_eq!(
            dump(&conn, "SELECT account FROM pending_keystore_deletions"),
            vec![r#"Text([120, 97, 105])"#.to_string()], // "xai"
        );
        let account: String = conn
            .query_row("SELECT account FROM pending_keystore_deletions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(account, "xai");
    }

    #[test]
    fn v7_to_latest_fills_the_new_provider_columns() {
        let conn = populated_v7();
        run_migrations(&conn).unwrap();

        let rows = dump(
            &conn,
            "SELECT id, provider_type, sort_order, keystore_account, include_in_totals,
                    sync_paused, account_label, key_hint, consecutive_failures, failing_since,
                    last_error_kind, last_error_message, last_error_detail
             FROM providers ORDER BY sort_order",
        );
        let text = |s: &str| format!("Text({:?})", s.as_bytes());
        let row = |id: i64, kind: &str, order: i64, account: Option<&str>| {
            format!(
                "Integer({id}) | {} | Integer({order}) | {} | Integer(1) | Integer(0) | Null | Null | Integer(0) | Null | Null | Null | Null",
                text(kind),
                account.map(text).unwrap_or_else(|| "Null".into()),
            )
        };
        // Order = creation order (created_at, then id) of the surviving rows;
        // existing rows keep the keystore entry named after their type;
        // claude_code has no key.
        assert_eq!(
            rows,
            vec![
                row(1, "openai", 0, Some("openai")),
                row(2, "anthropic", 1, Some("anthropic")),
                row(5, "elevenlabs", 2, Some("elevenlabs")),
                row(4, "claude_code", 3, None),
            ]
        );
    }

    #[test]
    fn v7_to_latest_marks_cost_history_for_refetch() {
        let conn = populated_v7();
        // A second anthropic-like case with no cost rows cannot exist at v7
        // (one row per type), so cover "nothing to repair" with elevenlabs and
        // claude_code, and "no stored cost" by clearing anthropic's below.
        run_migrations(&conn).unwrap();

        let marker = |id: i64| -> Option<i64> {
            conn.query_row("SELECT cost_backfill_from FROM providers WHERE id = ?1", [id], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(marker(1), Some(DAY - 86_400), "openai: oldest stored cost bucket");
        assert_eq!(marker(2), Some(DAY - 172_800), "anthropic: oldest stored cost bucket");
        assert_eq!(marker(5), None, "elevenlabs has no cost endpoint to re-fetch");
        assert_eq!(marker(4), None);

        let conn = populated_v7();
        conn.execute("UPDATE usage_records SET cost_usd = NULL WHERE provider_id = 2", []).unwrap();
        run_migrations(&conn).unwrap();
        let none: Option<i64> = conn
            .query_row("SELECT cost_backfill_from FROM providers WHERE id = 2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(none, None, "no stored cost, nothing to repair");
    }

    #[test]
    fn v11_adds_budget_and_alert_tables_to_a_populated_v10_database() {
        let conn = populated_v7();
        run_migrations_up_to(&conn, 10).unwrap();
        let existing = [
            "SELECT * FROM providers ORDER BY id",
            "SELECT * FROM usage_records ORDER BY id",
            "SELECT * FROM balances ORDER BY id",
        ];
        let before: Vec<_> = existing.iter().map(|sql| dump(&conn, sql)).collect();
        assert!(before.iter().all(|rows| !rows.is_empty()));

        run_migrations_up_to(&conn, 11).unwrap();

        let after: Vec<_> = existing.iter().map(|sql| dump(&conn, sql)).collect();
        assert_eq!(after, before, "v11 must not change existing rows");
        let new_tables = ["budgets", "alerts", "alert_settings", "usage_limit_readings"];
        for table in new_tables {
            assert_eq!(scalar(&conn, &format!("SELECT COUNT(*) FROM {table}")), 0, "{table}");
        }

        // One budget per scope, "overall" (NULL) included.
        let add_budget = |provider: &str| {
            conn.execute(
                &format!(
                    "INSERT INTO budgets (provider_id, limit_usd, created_at, updated_at)
                     VALUES ({provider}, 100, 0, 0)"
                ),
                [],
            )
        };
        add_budget("NULL").unwrap();
        add_budget("1").unwrap();
        add_budget("2").unwrap();
        assert!(add_budget("NULL").is_err(), "only one overall budget");
        assert!(add_budget("1").is_err(), "only one budget per provider");
        assert!(add_budget("999").is_err(), "the provider must exist");

        // Everything tied to a provider goes with it.
        conn.execute_batch(
            "INSERT INTO alerts (occurrence_key, provider_id, severity, title, detail, data, raised_at)
                 VALUES ('a', 1, 'warning', 't', 'd', '{}', 0), ('b', NULL, 'warning', 't', 'd', '{}', 0);
             INSERT INTO usage_limit_readings (provider_id, limit_key, label, percent_used, window_id, read_at)
                 VALUES (1, 'session', 'session', 10, 0, 0);
             DELETE FROM providers WHERE id = 1;",
        )
        .unwrap();
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM budgets"), 2);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM alerts"), 1);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM usage_limit_readings"), 0);
        assert_eq!(foreign_key_violations(&conn).unwrap(), 0);
    }

    #[test]
    fn v11_that_fails_half_way_leaves_v10_untouched() {
        let conn = populated_v7();
        run_migrations_up_to(&conn, 10).unwrap();
        // Occupy the name of the last table v11 creates.
        conn.execute_batch("CREATE TABLE usage_limit_readings (x INTEGER);").unwrap();
        let before = snapshot(&conn);
        assert!(run_migrations(&conn).is_err());
        assert_eq!(snapshot(&conn), before);
        assert_eq!(applied_ids(&conn), (1..=10).collect::<Vec<i64>>());
    }

    /// A v11 database whose claude_code account has been renamed, moved to
    /// the front and used: a cached result, a failure streak, stored limits
    /// and an open alert.
    fn populated_v11() -> Connection {
        let conn = populated_v7();
        run_migrations_up_to(&conn, 11).unwrap();
        conn.execute_batch(
            "UPDATE providers SET sort_order = sort_order + 1;
             UPDATE providers
                 SET display_name = 'My Claude', account_label = 'Home', sort_order = 0,
                     last_sync_status = 'failed', consecutive_failures = 2, failing_since = 77
                 WHERE id = 4;
             INSERT INTO cached_claude_code_result (id, blob, fetched_at) VALUES (1, '{}', 5);
             INSERT INTO usage_limit_readings
                 (provider_id, limit_key, label, percent_used, resets_at, window_id, read_at)
                 VALUES (4, 'weekly', 'weekly usage', 85, 9000, 9000, 5),
                        (5, 'credits', 'credits', 10, 9000, 9000, 5);
             INSERT INTO alerts (occurrence_key, provider_id, severity, title, detail, data, raised_at)
                 VALUES ('plan_limit:4:weekly:9000', 4, 'warning', 't', 'd', '{}', 5);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn v12_turns_the_existing_claude_account_into_the_default_subscription() {
        let conn = populated_v11();
        let existing = [
            "SELECT * FROM providers ORDER BY id",
            "SELECT * FROM usage_records ORDER BY id",
            "SELECT * FROM balances ORDER BY id",
            "SELECT * FROM alerts ORDER BY id",
            "SELECT provider_id, limit_key, label, percent_used, used, quota, resets_at,
                    window_id, read_at FROM usage_limit_readings ORDER BY provider_id",
        ];
        let before: Vec<_> = existing.iter().map(|sql| dump(&conn, sql)).collect();
        assert!(before.iter().all(|rows| !rows.is_empty()));

        run_migrations(&conn).unwrap();

        let after: Vec<_> = existing.iter().map(|sql| dump(&conn, sql)).collect();
        assert_eq!(after, before, "id, name, position and everything else are kept");
        assert_eq!(
            scalar(&conn, "SELECT COUNT(*) FROM sqlite_master WHERE name = 'cached_claude_code_result'"),
            0
        );

        // Exactly one subscription: the default, with nothing known yet.
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM claude_subscriptions"), 1);
        assert_eq!(
            scalar(
                &conn,
                "SELECT COUNT(*) FROM claude_subscriptions
                 WHERE provider_id = 4 AND config_dir IS NULL AND folder_key = ''
                   AND sign_in_state = 'unknown' AND reading_at IS NULL
                   AND usage_requested_at IS NULL AND email IS NULL"
            ),
            1
        );
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM claude_code_program"), 0);
        assert_eq!(foreign_key_violations(&conn).unwrap(), 0);

        // A second default and a shared folder are refused by the schema.
        conn.execute_batch(
            "INSERT INTO providers (id, provider_type, display_name, created_at)
                 VALUES (20, 'claude_code', 'Work', 1), (21, 'claude_code', 'Work 2', 1);
             INSERT INTO claude_subscriptions (provider_id, config_dir, folder_key)
                 VALUES (20, '/x/work', '/x/work');",
        )
        .unwrap();
        for values in ["(21, NULL, '')", "(21, '/x/Work', '/x/work')", "(21, '/x/other', '')"] {
            let sql = format!(
                "INSERT INTO claude_subscriptions (provider_id, config_dir, folder_key) VALUES {values}"
            );
            assert!(conn.execute(&sql, []).is_err(), "{values}");
        }

        // It goes with its provider.
        conn.execute("DELETE FROM providers WHERE id = 4", []).unwrap();
        for table in ["claude_subscriptions", "usage_limit_readings", "alerts"] {
            let sql = format!("SELECT COUNT(*) FROM {table} WHERE provider_id = 4");
            assert_eq!(scalar(&conn, &sql), 0, "{table}");
        }
    }

    #[test]
    fn v12_without_a_claude_account_adds_no_subscription() {
        let conn = populated_v7();
        conn.execute("DELETE FROM providers WHERE provider_type = 'claude_code'", []).unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM claude_subscriptions"), 0);
    }

    #[test]
    fn v12_that_fails_half_way_leaves_v11_untouched() {
        let conn = populated_v11();
        // Occupy the name of the last table v12 creates.
        conn.execute_batch("CREATE TABLE claude_subscriptions (x INTEGER);").unwrap();
        let state = |conn: &Connection| {
            let mut all = snapshot(conn);
            all.extend(dump(conn, "SELECT * FROM cached_claude_code_result"));
            all.extend(dump(conn, "SELECT * FROM usage_limit_readings"));
            all
        };
        let before = state(&conn);
        assert!(run_migrations(&conn).is_err());
        assert_eq!(state(&conn), before);
        assert_eq!(applied_ids(&conn), (1..=11).collect::<Vec<i64>>());

        conn.execute_batch("DROP TABLE claude_subscriptions;").unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM claude_subscriptions"), 1);
    }

    #[test]
    fn v7_to_latest_leaves_the_expected_schema_objects() {
        let conn = populated_v7();
        run_migrations(&conn).unwrap();

        let indexes = dump(
            &conn,
            "SELECT name, tbl_name FROM sqlite_master
             WHERE type = 'index' AND name NOT LIKE 'sqlite_autoindex%' ORDER BY name",
        );
        let pair = |a: &str, b: &str| format!("Text({:?}) | Text({:?})", a.as_bytes(), b.as_bytes());
        assert_eq!(
            indexes,
            vec![
                pair("idx_balances_provider", "balances"),
                pair("idx_budgets_scope", "budgets"),
                pair("idx_usage_records_provider_bucket", "usage_records"),
                pair("idx_usage_records_upsert", "usage_records"),
            ]
        );
        let unique: i64 = conn
            .query_row(
                "SELECT \"unique\" FROM pragma_index_list('usage_records')
                 WHERE name = 'idx_usage_records_upsert'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unique, 1, "the upsert index must stay unique");

        let mut tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        tables.sort();
        assert_eq!(
            tables,
            vec![
                "alert_settings",
                "alerts",
                "balances",
                "budgets",
                "claude_code_program",
                "claude_subscriptions",
                "pending_keystore_deletions",
                "providers",
                "schema_migrations",
                "usage_limit_readings",
                "usage_records",
            ],
            "no _v9 scratch tables left behind"
        );

        // Child tables reference the rebuilt `providers`, with cascade.
        for child in ["usage_records", "balances"] {
            let (parent, on_delete): (String, String) = conn
                .query_row(
                    &format!("SELECT \"table\", on_delete FROM pragma_foreign_key_list('{child}')"),
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((parent.as_str(), on_delete.as_str()), ("providers", "CASCADE"), "{child}");
        }
    }

    #[test]
    fn migrated_database_behaves_like_a_fresh_one() {
        let conn = populated_v7();
        run_migrations(&conn).unwrap();

        // Provider ids are never reused: 6 was handed out (and deleted) at v7.
        conn.execute(
            "INSERT INTO providers (provider_type, display_name, created_at) VALUES ('openai', 'Second OpenAI', 900)",
            [],
        )
        .expect("a second account of a key-based type is allowed");
        assert_eq!(conn.last_insert_rowid(), 7);

        // Usage ids continue after the highest existing one.
        conn.execute(
            "INSERT INTO usage_records (provider_id, provider, model, bucket_start, bucket_end, bucket_granularity, fetched_at)
             VALUES (7, 'openai', 'gpt-4o', 0, 3600, 'hour', 0)",
            [],
        )
        .unwrap();
        assert_eq!(conn.last_insert_rowid(), USAGE_ROWS + 1);

        // Several claude_code accounts are allowed.
        conn.execute(
            "INSERT INTO providers (provider_type, display_name, created_at) VALUES ('claude_code', 'CC 2', 901)",
            [],
        )
        .unwrap();

        // The upsert key is still enforced.
        let dup = conn.execute(
            "INSERT INTO usage_records (provider_id, provider, model, bucket_start, bucket_end, bucket_granularity, fetched_at)
             VALUES (1, 'openai', 'gpt-4o', ?1, ?1 + 3600, 'hour', 0)",
            [DAY],
        );
        assert!(dup.is_err(), "duplicate storage key must be rejected");

        // Deleting a provider still cascades.
        conn.execute("DELETE FROM providers WHERE id = 1", []).unwrap();
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM usage_records WHERE provider_id = 1"), 0);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM balances WHERE provider_id = 1"), 0);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM usage_records WHERE provider_id = 2"), 4);

        // Re-running migrations is a no-op.
        let before = dump(&conn, "SELECT * FROM providers ORDER BY id");
        run_migrations(&conn).unwrap();
        assert_eq!(dump(&conn, "SELECT * FROM providers ORDER BY id"), before);
        assert_eq!(applied_ids(&conn), (1..=12).collect::<Vec<i64>>());
    }

    #[test]
    fn v7_without_xai_or_without_any_rows_migrates_cleanly() {
        // No x.ai provider.
        let conn = populated_v7();
        conn.execute("DELETE FROM providers WHERE provider_type = 'xai'", []).unwrap();
        let usage_before = dump(&conn, USAGE_DUMP);
        run_migrations(&conn).unwrap();
        assert_eq!(dump(&conn, USAGE_DUMP), usage_before);
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM providers"), 4);
        assert_eq!(foreign_key_violations(&conn).unwrap(), 0);

        // Empty v7 database.
        let conn = open_in_memory();
        run_migrations_up_to(&conn, 7).unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM providers"), 0);
        conn.execute(
            "INSERT INTO providers (provider_type, display_name, created_at) VALUES ('openai', 'OpenAI', 1)",
            [],
        )
        .unwrap();
        assert_eq!(conn.last_insert_rowid(), 1);
    }

    #[test]
    fn orphaned_child_rows_do_not_block_the_migration() {
        // Only possible if rows were written with foreign keys off; make sure
        // such a database still migrates instead of failing the FK check.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        run_migrations_up_to(&conn, 7).unwrap();
        populate_v7(&conn);
        conn.execute(
            "INSERT INTO usage_records (provider_id, provider, model, bucket_start, bucket_end, bucket_granularity, fetched_at)
             VALUES (999, 'openai', 'ghost', 0, 3600, 'hour', 0)",
            [],
        )
        .unwrap();
        let usage_before = dump(&conn, USAGE_DUMP);

        run_migrations(&conn).unwrap();

        assert_eq!(foreign_key_violations(&conn).unwrap(), 0);
        let after = dump(&conn, USAGE_DUMP);
        assert_eq!(after.len(), usage_before.len() - 1, "only the orphan is dropped");
        assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM usage_records WHERE provider_id = 999"), 0);
    }

    // -- atomicity ------------------------------------------------------------

    /// Everything that could differ between "before" and "after a rolled-back
    /// migration": schema text and all data.
    fn snapshot(conn: &Connection) -> Vec<String> {
        let mut all = dump(conn, "SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name");
        for table in ["providers", "usage_records", "balances", "schema_migrations", "sqlite_sequence"] {
            all.push(format!("-- {table}"));
            all.extend(dump(conn, &format!("SELECT * FROM {table} ORDER BY 1, 2")));
        }
        all
    }

    #[test]
    fn a_migration_that_fails_at_its_last_statement_changes_nothing() {
        let conn = populated_v7();
        // Occupy the name of the index migration 9 creates in its *final*
        // statement: by then it has rebuilt, dropped and renamed all three
        // tables. All of that must be undone.
        conn.execute_batch(
            "CREATE TABLE obstacle (x INTEGER);
             CREATE INDEX idx_providers_single_claude_code ON obstacle (x);",
        )
        .unwrap();

        // Migration 8 is separate and applies; capture the state it leaves.
        run_migrations_up_to(&conn, 8).unwrap();
        let before = snapshot(&conn);
        assert!(column_names(&conn, "providers").contains(&"team_id".to_string()));

        let err = run_migrations(&conn).expect_err("migration 9 must fail");
        assert!(format!("{err:#}").contains("migration 9"), "{err:#}");

        assert_eq!(snapshot(&conn), before, "a failed migration must leave schema and data untouched");
        assert_eq!(applied_ids(&conn), (1..=8).collect::<Vec<i64>>());
        assert_eq!(foreign_key_violations(&conn).unwrap(), 0);

        // With the cause removed, the same database migrates normally.
        conn.execute_batch("DROP TABLE obstacle;").unwrap();
        let usage_before = dump(&conn, USAGE_DUMP);
        run_migrations(&conn).unwrap();
        assert_eq!(applied_ids(&conn), (1..=12).collect::<Vec<i64>>());
        assert_eq!(dump(&conn, USAGE_DUMP), usage_before);
    }

    #[test]
    fn atomic_migration_rolls_back_ddl_and_data_on_error() {
        let conn = populated_v7();
        let before = snapshot(&conn);
        let bad = Migration {
            id: 999,
            sql: "CREATE TABLE scratch (x INTEGER);
                  DELETE FROM usage_records;
                  DROP TABLE balances;
                  INSERT INTO no_such_table VALUES (1);",
            atomic: true,
        };
        assert!(apply_atomic(&conn, &bad).is_err());
        assert_eq!(snapshot(&conn), before);
        assert!(!applied_ids(&conn).contains(&999));
    }

    #[test]
    fn atomic_migration_refuses_to_commit_a_foreign_key_violation() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        run_migrations_up_to(&conn, 7).unwrap();
        populate_v7(&conn);
        let before = snapshot(&conn);
        let bad = Migration {
            id: 999,
            // Removes a parent and leaves its children behind.
            sql: "DELETE FROM providers WHERE id = 1;",
            atomic: true,
        };
        let err = apply_atomic(&conn, &bad).expect_err("must be rejected");
        assert!(format!("{err:#}").contains("foreign-key violation"), "{err:#}");
        assert_eq!(snapshot(&conn), before);
    }

    #[test]
    fn migration_state_reports_applied_and_pending() {
        let conn = Connection::open_in_memory().unwrap();
        let fresh = migration_state(&conn).unwrap();
        assert!(fresh.applied.is_empty());
        assert_eq!(fresh.pending, (1..=12).collect::<Vec<i64>>());
        assert_eq!(
            scalar(&conn, "SELECT COUNT(*) FROM sqlite_master"),
            0,
            "reading the state must not create anything"
        );

        run_migrations_up_to(&conn, 7).unwrap();
        let v7 = migration_state(&conn).unwrap();
        assert_eq!(v7.applied, (1..=7).collect::<Vec<i64>>());
        assert_eq!(v7.pending, vec![8, 9, 10, 11, 12]);

        run_migrations(&conn).unwrap();
        assert!(migration_state(&conn).unwrap().pending.is_empty());
    }

    // -- pre-existing -----------------------------------------------------------

    fn open_in_memory() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn
    }

    #[test]
    fn migrations_run_on_empty_db() {
        let conn = open_in_memory();
        run_migrations(&conn).unwrap();
    }

    #[test]
    fn migrations_are_idempotent() {
        let conn = open_in_memory();
        run_migrations(&conn).unwrap();
        run_migrations(&conn).unwrap(); // second run must not error
    }

    #[test]
    fn all_tables_exist_after_migration() {
        let conn = open_in_memory();
        run_migrations(&conn).unwrap();

        let tables = ["providers", "usage_records", "balances", "schema_migrations"];
        for table in &tables {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "table '{table}' missing after migration");
        }
    }

    #[test]
    fn old_tables_removed_after_migration() {
        let conn = open_in_memory();
        run_migrations(&conn).unwrap();

        for table in &["profiles", "api_keys", "widget_layouts"] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 0, "old table '{table}' should not exist after migrations");
        }
    }

    #[test]
    fn foreign_keys_enforced() {
        let conn = open_in_memory();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        run_migrations(&conn).unwrap();

        let result = conn.execute(
            "INSERT INTO usage_records (provider_id, provider, model, bucket_start, bucket_end, bucket_granularity, fetched_at) VALUES (999, 'openai', '', 0, 1, 'hour', 0)",
            [],
        );
        assert!(result.is_err(), "expected FK violation for non-existent provider");
    }

    #[test]
    fn provider_delete_cascades_to_usage() {
        let conn = open_in_memory();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        run_migrations(&conn).unwrap();

        conn.execute(
            "INSERT INTO providers (id, provider_type, display_name, created_at) VALUES (1, 'openai', 'OpenAI', 0)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO usage_records (provider_id, provider, model, bucket_start, bucket_end, bucket_granularity, fetched_at) VALUES (1, 'openai', '', 0, 3600, 'hour', 0)",
            [],
        ).unwrap();

        conn.execute("DELETE FROM providers WHERE id = 1", []).unwrap();

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM usage_records", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn usage_record_upsert_index_exists() {
        let conn = open_in_memory();
        run_migrations(&conn).unwrap();

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_usage_records_upsert'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }
}
