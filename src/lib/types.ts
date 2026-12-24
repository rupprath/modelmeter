// Core application types — mirror the Rust DTOs from src-tauri/src/commands/.

export type ProviderKind = string;

// ── Provider catalog (fetched from backend via list_provider_kinds) ────────

export interface ProviderKindMeta {
  slug: string;
  display_name: string;
  short: string;
  color: string;
  key_docs_url: string | null;
  key_label: string;
  /** Which key is needed and where to get it, shown under the key field. */
  key_help: string | null;
  key_is_secret: boolean;
  /** Whether the user must supply a credential to add this provider. */
  key_required: boolean;
  /**
   * Whether more than one account of this type can be added. True for the
   * key-based providers and for `claude_code`, whose further accounts are added
   * with `addClaudeSubscription` (see subscriptions.ts): `addProvider` only
   * adds the default Claude Code sign-in. When false, `addProvider` rejects a
   * second account.
   */
  allows_multiple: boolean;
}

// ── Provider ───────────────────────────────────────────────────────────────

/** Outcome of a provider's most recent sync. */
export type SyncOutcomeStatus = "ok" | "failed" | "never";

/**
 * Category of a failed sync (`Provider.last_error_kind`,
 * `ProviderSyncCompleteEvent.error_kind`).
 *
 * - `auth`: the provider rejected the key (revoked, replaced, or missing
 *   from the keystore). Fix: replace the key.
 * - `permission`: the key is valid but may not read usage/billing data.
 * - `billing`: the provider reported a billing problem on the account.
 * - `rate_limited`: too many requests; retried at the next scheduled sync.
 * - `network`: the provider could not be reached.
 * - `timeout`: the provider did not answer in time.
 * - `server`: the provider answered with a 5xx error.
 * - `tls`: the secure connection could not be verified.
 * - `keystore`: the key exists but the OS keystore would not release it.
 * - `request`: the provider refused the request (other 4xx).
 * - `response`: the provider's answer could not be read.
 * - `internal`: a problem inside ModelMeter (e.g. its local database).
 * - `program`: Claude subscriptions only: Claude Code is missing, too old, or
 *   does not run.
 */
export type SyncErrorKind =
  | "auth"
  | "permission"
  | "billing"
  | "rate_limited"
  | "network"
  | "timeout"
  | "server"
  | "tls"
  | "keystore"
  | "request"
  | "response"
  | "internal"
  | "program";

/**
 * One configured provider account. Several accounts may share a
 * `provider_type`. All timestamps are unix seconds, UTC.
 */
export interface Provider {
  id: number;
  provider_type: ProviderKind;
  display_name: string;
  /** Optional label telling accounts of one type apart (e.g. "Work"); null when unset. */
  account_label: string | null;
  /** 0-based position in the user's ordering. `listProviders` returns rows already sorted by it. */
  sort_order: number;
  /** Whether this account counts toward cross-provider totals. Defaults to true. */
  include_in_totals: boolean;
  /**
   * Whether syncing is paused for this account only (scheduled rounds and
   * "sync all" skip it). Independent of the global pause in `SyncStatus.paused`.
   */
  sync_paused: boolean;
  /**
   * Last four characters of the stored key. Null for providers without a key
   * (`claude_code`), and for accounts added before hints existed until their
   * key is next used — the next sync or `testProviderKey` fills it in.
   */
  key_hint: string | null;
  /** When a sync was last attempted; null if never. */
  last_sync_attempted_at: number | null;
  /** When a sync last succeeded; null if never. Unchanged by later failures. */
  last_sync_succeeded_at: number | null;
  last_sync_status: SyncOutcomeStatus;
  /** Category of the latest failed sync. Null unless `last_sync_status` is "failed". */
  last_error_kind: SyncErrorKind | null;
  /** Plain-language sentence explaining the latest failed sync, ready to display. Null unless failed. */
  last_error_message: string | null;
  /** Raw technical detail of the latest failed sync, for a "copy details" action. Null unless failed. */
  last_error_detail: string | null;
  /**
   * When the current run of consecutive failed syncs began. Null when the
   * latest sync succeeded or none has failed.
   */
  failing_since: number | null;
  /** How many syncs in a row have failed. 0 after a success. */
  consecutive_failures: number;
  created_at: number;
}

/**
 * Editable provider settings for `updateProvider`. Omit a field to leave it
 * unchanged.
 */
export interface ProviderPatch {
  /** Trimmed by the backend; a blank name is rejected. */
  display_name?: string;
  /** `null` or a blank string clears the label. */
  account_label?: string | null;
  include_in_totals?: boolean;
  /** Pausing lets an in-flight sync finish; un-pausing starts a sync at once. */
  sync_paused?: boolean;
}

// Discriminated union matching the Rust #[serde(tag = "status")] enum.
export type KeyValidation =
  | { status: "valid" }
  | { status: "invalid"; reason: string }
  | { status: "insufficient_permission"; hint: string };

// ── Query results ──────────────────────────────────────────────────────────

export interface Balance {
  id: number;
  provider_id: number;
  amount_usd: number | null;
  shape: "remaining_credit" | "spend_against_cap" | "spend_this_period" | "unknown";
  note: string | null;
  as_of: number;
  fetched_at: number;
}

export interface UsageSummary {
  total_input_tokens: number;
  total_output_tokens: number;
  total_cache_creation_tokens: number;
  total_cache_read_tokens: number;
  total_cost_usd: number;
  total_request_count: number;
}

// ── Provider detail ────────────────────────────────────────────────────────

/** Chart bucket width for `getProviderDetail`. Buckets are whole UTC hours or whole UTC days. */
export type DetailGranularity = "hour" | "day";

/** A chartable metric: cost in USD, input + output tokens, or request count. */
export type DetailMetric = "cost" | "tokens" | "requests";

/**
 * Sums over a set of stored rows. A field is null when no row in the set
 * reported that figure at all (as opposed to reporting zero) — e.g.
 * `requests` for Anthropic, which does not report request counts, or
 * `cost_usd` for a model with usage rows but no cost rows.
 */
export interface DetailTotals {
  /** USD. */
  cost_usd: number | null;
  /**
   * Input tokens as the provider reports them: OpenAI's figure includes
   * cached input tokens, Anthropic's is uncached input only.
   */
  input_tokens: number | null;
  output_tokens: number | null;
  /** Tokens written to the prompt cache (Anthropic). Null for OpenAI. */
  cache_creation_tokens: number | null;
  /** Tokens read from the prompt cache. */
  cache_read_tokens: number | null;
  requests: number | null;
}

/**
 * Per-bucket values for one model. Every array has the same length as
 * `ProviderDetail.buckets` and lines up with it index for index; buckets
 * with no stored data hold 0.
 */
export interface ModelSeries {
  /** USD per bucket. */
  cost_usd: number[];
  /** `input_tokens + output_tokens` per bucket. */
  tokens: number[];
  input_tokens: number[];
  output_tokens: number[];
  requests: number[];
}

export interface ModelDetail {
  /**
   * Model id as the provider reports it, or a readable label for cost that
   * belongs to no model (e.g. "Web search", "Code execution",
   * "web search tool calls", "Other"). An empty string means usage the
   * provider did not attribute to any model.
   */
  model: string;
  /** Sums over the whole range, from all stored rows (hourly and daily). */
  totals: DetailTotals;
  /** This model's fraction of the range's total cost, 0–1. Null when the range has no cost. */
  cost_share: number | null;
  series: ModelSeries;
}

/** Cost for the period of equal length immediately before the requested range. */
export interface PriorPeriod {
  /** Inclusive start, unix seconds UTC (= `since - (until - since)`). */
  since: number;
  /** Exclusive end, unix seconds UTC (= the range's `since`). */
  until: number;
  /**
   * Total cost in USD, or null when no cost is stored for the prior period
   * (no comparison possible). Compare `since` with
   * `ProviderDetail.earliest_data_at` to tell whether stored history covers
   * the whole prior period.
   */
  cost_usd: number | null;
}

/**
 * Result of `getProviderDetail`: everything the provider detail screen needs
 * for one provider and range. Timestamps are unix seconds, UTC; money is USD.
 *
 * Stored data has mixed granularity — tokens/requests hourly, cost daily:
 * - series at "day" granularity include every stored row;
 * - series at "hour" granularity include only hourly rows (a day's cost
 *   cannot be placed in an hour), so only the metrics in `hourly_metrics`
 *   are non-zero there;
 * - `totals`, each model's `totals` and `prior` always include every stored
 *   row in the range, whatever the granularity.
 */
export interface ProviderDetail {
  provider_id: number;
  granularity: DetailGranularity;
  /** Width of one bucket in seconds: 3600 or 86400. */
  bucket_seconds: number;
  /** Inclusive start of the range actually used: the requested start floored to a UTC bucket boundary. */
  since: number;
  /** Exclusive end of the range actually used: the requested end rounded up to a UTC bucket boundary. */
  until: number;
  /**
   * Start of every bucket in the range, ascending and continuous — empty
   * buckets included. `buckets[i] === since + i * bucket_seconds`.
   */
  buckets: number[];
  /**
   * Per-model totals and series, sorted by total cost descending (then
   * tokens descending, then name). Models with no cost, tokens or requests
   * in the range are omitted.
   */
  models: ModelDetail[];
  /** Sums over all models for the range. */
  totals: DetailTotals;
  /** Length of the range in days (`(until - since) / 86400`). */
  days: number;
  /** `totals.cost_usd / days`. Null when the range has no cost data. */
  avg_cost_per_day_usd: number | null;
  prior: PriorPeriod;
  /** Metrics this provider has any stored data for (any granularity, all time — not just this range). */
  available_metrics: DetailMetric[];
  /** Metrics stored at hourly granularity, i.e. what an hourly chart can show. Empty when nothing is hourly. */
  hourly_metrics: DetailMetric[];
  /**
   * Point up to which cost data is stored: the end of the latest bucket
   * holding cost, capped at the time that bucket was last fetched (a bucket
   * still in progress only covers up to its fetch). Null when no cost is stored.
   */
  cost_data_through: number | null;
  /** Same as `cost_data_through`, for token/request data. */
  usage_data_through: number | null;
  /** Start of the oldest stored bucket for this provider. Null when nothing is stored. */
  earliest_data_at: number | null;
  /** When a sync last succeeded; null if never. */
  last_sync_succeeded_at: number | null;
  /** When a sync was last attempted; null if never. */
  last_sync_attempted_at: number | null;
  last_sync_status: SyncOutcomeStatus;
}

// ── ElevenLabs (credit-denominated, plan-based provider) ───────────────────

export interface DayCredits {
  bucket_start: number; // unix UTC seconds at 00:00 of the day
  credits: number;
}

export interface ElevenLabsState {
  tier: string;                  // "payg", "starter", "creator", ...
  status: string;                // "active", "inactive", ...
  character_count: number;       // credits consumed this period
  character_limit: number;       // credits allotted this period
  next_reset_unix: number;       // unix UTC seconds when the quota refreshes
  current_overage_usd: number;   // dollars billed above the included quota
  currency: string;              // "usd"
  fetched_at: number;            // unix UTC seconds when the snapshot was taken
  daily_credits: DayCredits[];   // oldest-first; zero days omitted
}

// ── Sync ───────────────────────────────────────────────────────────────────

export type WorkerState =
  | "idle"
  | "running"
  | "waiting_to_retry"
  | "succeeded"
  | "failed";

export interface ProviderSyncStateDto {
  state: WorkerState;
  /**
   * Set in the "failed" state: technical text, `"<kind> (<detail>)"`. For
   * display use the provider's `last_error_message` instead.
   */
  reason?: string | null;
}

export type SyncIndicator = "green" | "amber" | "spinner" | "grey";

/** Snapshot of the sync engine. Timestamps are unix seconds, UTC. */
export interface SyncStatus {
  /** Whether syncing is paused for all providers (see also `Provider.sync_paused`). */
  paused: boolean;
  /** When the last scheduled (or launch) sync round was started. Null before the first one. */
  last_tick_at: number | null;
  /**
   * When the next scheduled sync round is due. Null while sync is paused
   * globally (and briefly at startup, before the engine has started).
   * Individually paused providers are skipped by that round.
   */
  next_sync_at: number | null;
  /** Seconds between scheduled sync rounds, as configured when the app started. */
  interval_seconds: number;
  indicator: SyncIndicator;
  /** Live worker state per provider id. Providers that have never run are "idle". */
  providers: Record<number, ProviderSyncStateDto>;
}

/**
 * Payload of the `provider-sync-complete` event, emitted once per provider
 * per sync run. The outcome is already stored when this arrives, so
 * `listProviders()` called from the handler returns the updated row
 * (failure reason and streak included).
 */
export interface ProviderSyncCompleteEvent {
  provider_id: number;
  status: "succeeded" | "failed";
  /** Technical text on failure (`"<kind> (<detail>)"`); null on success. */
  reason: string | null;
  /** Failure category; null on success. Same value as `Provider.last_error_kind`. */
  error_kind: SyncErrorKind | null;
  /** Plain-language sentence on failure; null on success. Same value as `Provider.last_error_message`. */
  message: string | null;
  /** Unix seconds, UTC. */
  timestamp: number;
}

