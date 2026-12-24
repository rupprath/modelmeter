#![forbid(unsafe_code)]

//! Provider abstraction: `Provider` trait, canonical types, `ProviderDescriptor`,
//! and the static `REGISTRY`.
//!
//! Each provider module exports a `pub const DESCRIPTOR: ProviderDescriptor` and
//! is listed in `REGISTRY`. All routing — building a live client, validating a
//! key, resolving a slug to a `ProviderKind` — is driven by iterating the
//! registry rather than by exhaustive match arms.
//!
//! # Adding a new provider
//!
//! 1. Create `src/providers/newprovider.rs` implementing `Provider` and
//!    exporting `pub const DESCRIPTOR: super::ProviderDescriptor`.
//! 2. Add `pub mod newprovider;` below.
//! 3. Add `newprovider::DESCRIPTOR` to `REGISTRY`.

pub mod anthropic;
pub mod claude_code;
pub mod elevenlabs;
pub mod openai;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use thiserror::Error;
use zeroize::Zeroizing;

use crate::secrets::SecretStore;

// ---------------------------------------------------------------------------
// BoxFuture — object-safe async return type
// ---------------------------------------------------------------------------

/// Heap-allocated, type-erased future. Used as the return type for all
/// `Provider` trait methods so that `Box<dyn Provider>` works without the
/// `async_trait` crate.
pub type BoxFuture<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

// ---------------------------------------------------------------------------
// Canonical types
// ---------------------------------------------------------------------------

/// Time range for a `fetch_usage` call.
#[derive(Debug, Clone, Copy)]
pub struct TimeRange {
    /// Inclusive start, unix UTC seconds.
    pub start: i64,
    /// Exclusive end, unix UTC seconds.
    pub end: i64,
}

/// How far back every sync re-reads day-granularity cost data, regardless of
/// when the last sync succeeded. Providers post charges up to a day or two
/// late, so recent days are always refreshed.
pub const COST_LOOKBACK_SECS: i64 = 7 * 86_400;

impl TimeRange {
    pub fn new(start: i64, end: i64) -> Self {
        Self { start, end }
    }

    /// Start of the window for hourly usage (token/request) data: `start`
    /// floored to the UTC hour, so the bucket that was still filling when the
    /// previous sync ran is fetched again in full and overwritten.
    pub fn usage_start(&self) -> i64 {
        floor_to_hour(self.start)
    }

    /// Start of the window for day-granularity cost data: the earlier of
    /// `start` and `end - COST_LOOKBACK_SECS`, floored to the UTC day so every
    /// bucket returned covers a whole day.
    pub fn cost_start(&self) -> i64 {
        floor_to_day(self.start.min(self.end.saturating_sub(COST_LOOKBACK_SECS)))
    }
}

/// Floors a unix timestamp to the start of its UTC hour.
pub fn floor_to_hour(ts: i64) -> i64 {
    ts.div_euclid(3_600) * 3_600
}

/// Floors a unix timestamp to the start of its UTC day.
pub fn floor_to_day(ts: i64) -> i64 {
    ts.div_euclid(86_400) * 86_400
}

/// Granularity of a usage bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BucketGranularity {
    Minute,
    Hour,
    Day,
}

impl BucketGranularity {
    pub fn as_str(self) -> &'static str {
        match self {
            BucketGranularity::Minute => "minute",
            BucketGranularity::Hour => "hour",
            BucketGranularity::Day => "day",
        }
    }
}

/// Whether a cost figure was reported by the provider or computed locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CostSource {
    Reported,
    Computed,
}

impl CostSource {
    pub fn as_str(self) -> &'static str {
        match self {
            CostSource::Reported => "reported",
            CostSource::Computed => "computed",
        }
    }
}

/// Canonical usage record. Fields set by provider impls are marked (P); fields
/// set by the sync engine before the DB write are marked (S).
#[derive(Debug, Clone)]
pub struct UsageRecord {
    /// (S) Set by the database on insert; provider impls leave this as 0.
    pub id: i64,
    /// (S) Database primary key of the owning provider.
    pub provider_id: i64,
    /// (S) Which provider produced this record.
    pub provider: String,
    /// (P) Provider's model identifier. Empty string when not reported.
    pub model: String,
    /// (P) Bucket start, unix UTC seconds (inclusive).
    pub bucket_start: i64,
    /// (P) Bucket end, unix UTC seconds (exclusive).
    pub bucket_end: i64,
    /// (P) Granularity of the bucket.
    pub bucket_granularity: BucketGranularity,
    /// (P) Input tokens (regular, non-cached). Null on cost-only rows.
    pub input_tokens: Option<i64>,
    /// (P) Output tokens. Null on cost-only rows.
    pub output_tokens: Option<i64>,
    /// (P) Cache-creation tokens. Null if not reported or on cost-only rows.
    pub cache_creation_tokens: Option<i64>,
    /// (P) Cache-read (cached input) tokens. Null if not reported.
    pub cache_read_tokens: Option<i64>,
    /// (P) Request count. Null on cost-only rows or when not reported.
    pub request_count: Option<i64>,
    /// (P) Cost in USD. Null on token-only rows.
    pub cost_usd: Option<f64>,
    /// (P) How the cost was determined.
    pub cost_source: CostSource,
    /// (P) JSON blob with provider-specific fields not in the canonical schema.
    pub provider_metadata: Option<String>,
    /// (S) When this record was fetched (unix UTC seconds).
    pub fetched_at: i64,
}

/// What the current balance / spend figure actually represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BalanceShape {
    /// Remaining prepay credit.
    RemainingCredit,
    /// Spend against a configured cap.
    SpendAgainstCap,
    /// Month-to-date spend (UTC calendar month). Both v1 providers produce this.
    SpendThisPeriod,
    /// Provider has no balance-shaped data.
    Unknown,
}

impl BalanceShape {
    pub fn as_str(self) -> &'static str {
        match self {
            BalanceShape::RemainingCredit => "remaining_credit",
            BalanceShape::SpendAgainstCap => "spend_against_cap",
            BalanceShape::SpendThisPeriod => "spend_this_period",
            BalanceShape::Unknown => "unknown",
        }
    }
}

impl std::str::FromStr for BalanceShape {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "remaining_credit" => Ok(BalanceShape::RemainingCredit),
            "spend_against_cap" => Ok(BalanceShape::SpendAgainstCap),
            "spend_this_period" => Ok(BalanceShape::SpendThisPeriod),
            "unknown" => Ok(BalanceShape::Unknown),
            other => anyhow::bail!("unknown balance shape '{other}'"),
        }
    }
}

// ---------------------------------------------------------------------------
// Merging records that share a storage key
// ---------------------------------------------------------------------------

fn add_opt<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, None) => a,
        (None, b) => b,
    }
}

/// Splits a metadata blob into its parts: the elements of a `{"parts":[…]}`
/// wrapper produced by an earlier merge, or the blob itself.
fn metadata_parts(s: &str) -> Vec<serde_json::Value> {
    match serde_json::from_str::<serde_json::Value>(s) {
        Ok(serde_json::Value::Object(mut o))
            if o.len() == 1 && o.get("parts").is_some_and(|p| p.is_array()) =>
        {
            match o.remove("parts") {
                Some(serde_json::Value::Array(parts)) => parts,
                _ => Vec::new(),
            }
        }
        Ok(v) => vec![v],
        Err(_) => vec![serde_json::Value::String(s.to_string())],
    }
}

fn merge_metadata(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => {
            let mut parts = metadata_parts(&a);
            parts.extend(metadata_parts(&b));
            Some(serde_json::json!({ "parts": parts }).to_string())
        }
        (a, None) => a,
        (None, b) => b,
    }
}

/// Collapses records that would be stored under the same key
/// `(provider_id, provider, model, bucket_start, bucket_granularity)` into one
/// record each, preserving first-seen order.
///
/// Provider APIs report several line items for one model and bucket (OpenAI:
/// `"gpt-4o, input"` / `"gpt-4o, output"`; Anthropic: one description per
/// token type). Stored one row per key, those line items must be *added*, not
/// written over each other. Merging rules:
///
/// - numeric fields (tokens, requests, cost): summed; `None` only when every
///   merged record had `None`
/// - `bucket_end` / `fetched_at`: the latest
/// - `cost_source`: `Computed` if any cost-bearing part was computed
/// - `provider_metadata`: the parts are kept side by side as
///   `{"parts":[…]}` (a single part is left as it is)
pub fn merge_usage_records(records: Vec<UsageRecord>) -> Vec<UsageRecord> {
    use std::collections::HashMap;

    let mut out: Vec<UsageRecord> = Vec::with_capacity(records.len());
    let mut index: HashMap<(i64, String, String, i64, &'static str), usize> = HashMap::new();

    for r in records {
        let key = (
            r.provider_id,
            r.provider.clone(),
            r.model.clone(),
            r.bucket_start,
            r.bucket_granularity.as_str(),
        );
        match index.get(&key) {
            None => {
                index.insert(key, out.len());
                out.push(r);
            }
            Some(&i) => {
                let acc = &mut out[i];
                if r.cost_usd.is_some()
                    && (acc.cost_usd.is_none() || r.cost_source == CostSource::Computed)
                {
                    acc.cost_source = r.cost_source;
                }
                acc.bucket_end = acc.bucket_end.max(r.bucket_end);
                acc.fetched_at = acc.fetched_at.max(r.fetched_at);
                acc.input_tokens = add_opt(acc.input_tokens, r.input_tokens);
                acc.output_tokens = add_opt(acc.output_tokens, r.output_tokens);
                acc.cache_creation_tokens =
                    add_opt(acc.cache_creation_tokens, r.cache_creation_tokens);
                acc.cache_read_tokens = add_opt(acc.cache_read_tokens, r.cache_read_tokens);
                acc.request_count = add_opt(acc.request_count, r.request_count);
                acc.cost_usd = add_opt(acc.cost_usd, r.cost_usd);
                acc.provider_metadata =
                    merge_metadata(acc.provider_metadata.take(), r.provider_metadata);
            }
        }
    }
    out
}

/// A balance snapshot returned by `Provider::fetch_balance`.
#[derive(Debug, Clone)]
pub struct Balance {
    /// Amount in USD; null when the provider did not return a figure.
    pub amount_usd: Option<f64>,
    /// When the snapshot was taken, unix UTC seconds.
    pub as_of: i64,
    /// What the figure represents.
    pub shape: BalanceShape,
    /// Optional human-readable note (e.g. "calendar-month UTC spend").
    pub note: Option<String>,
}

// ---------------------------------------------------------------------------
// KeyValidation
// ---------------------------------------------------------------------------

/// Reason a credential was rejected by `validate_credential`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidReason {
    /// 401, generic invalid credential.
    NotAccepted,
    /// Wrong shape (e.g. wrong prefix).
    Malformed,
    /// 402 payment required / billing issue.
    BillingIssue,
    /// Other rejection with sanitised detail.
    Other(String),
}

impl std::fmt::Display for InvalidReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InvalidReason::NotAccepted => f.write_str("Credential not accepted by the provider."),
            InvalidReason::Malformed => f.write_str("Key format is invalid."),
            InvalidReason::BillingIssue => f.write_str("Billing issue reported by provider."),
            InvalidReason::Other(msg) => f.write_str(msg),
        }
    }
}

/// Structured result of a `validate_credential` call.
#[derive(Debug, Clone)]
pub enum KeyValidation {
    /// Credential is accepted and has the required permissions.
    Valid,
    /// Credential is rejected.
    Invalid { reason: InvalidReason },
    /// Credential is accepted but lacks required permissions.
    InsufficientPermission { hint: String },
}

// ---------------------------------------------------------------------------
// ProviderError
// ---------------------------------------------------------------------------

/// Structured error type returned by every `Provider` trait method.
///
/// **Redaction contract:** `Display` and `Debug` must never contain the
/// credential value, any decrypted secret, or a full request URL with query
/// parameters. Provider impls sanitise before constructing these variants.
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("network error: {0}")]
    Network(String),

    #[error("request timeout reported by provider")]
    RequestTimeout,

    #[error("rate limited; retry after {retry_after_seconds:?}s")]
    RateLimited { retry_after_seconds: Option<u64> },

    #[error("provider server error: HTTP {status}")]
    ServerError { status: u16 },

    #[error("credential not accepted")]
    AuthInvalid,

    #[error("credential lacks required permissions: {detail}")]
    AuthInsufficientPermission { detail: String },

    #[error("billing issue reported by provider")]
    BillingIssue,

    #[error("forbidden: {detail}")]
    Forbidden { detail: String },

    #[error("endpoint not found: {detail}")]
    NotFound { detail: String },

    #[error("client error: HTTP {status}: {detail}")]
    ClientError { status: u16, detail: String },

    #[error("TLS certificate validation failed")]
    TlsCertInvalid,

    #[error("malformed response: {0}")]
    MalformedResponse(String),

    #[error("inconsistent response: {0}")]
    InconsistentResponse(String),
}

impl ProviderError {
    /// Whether the sync engine should treat this error as transient (retry once
    /// after the retry-after window) or permanent (mark the profile failed and
    /// wait for the next scheduled tick).
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            ProviderError::Network(_)
                | ProviderError::RequestTimeout
                | ProviderError::RateLimited { .. }
                | ProviderError::ServerError { .. }
        )
    }

    /// Extracts the `Retry-After` seconds hint, if present.
    pub fn retry_after_seconds(&self) -> Option<u64> {
        if let ProviderError::RateLimited { retry_after_seconds } = self {
            *retry_after_seconds
        } else {
            None
        }
    }

    /// Stable machine-readable category for this error, stored in
    /// `providers.last_error_kind` and sent to the UI. One of:
    /// `"auth"`, `"permission"`, `"billing"`, `"rate_limited"`, `"network"`,
    /// `"timeout"`, `"server"`, `"tls"`, `"keystore"`, `"request"`,
    /// `"response"`.
    pub fn kind(&self) -> &'static str {
        match self {
            ProviderError::AuthInvalid => "auth",
            ProviderError::AuthInsufficientPermission { .. } | ProviderError::Forbidden { .. } => {
                "permission"
            }
            ProviderError::BillingIssue => "billing",
            ProviderError::RateLimited { .. } => "rate_limited",
            // `resolve_creds` reports an unreadable keystore entry as a
            // Network error with this prefix (a *missing* entry is AuthInvalid).
            ProviderError::Network(msg) if msg.starts_with(CREDENTIAL_UNAVAILABLE_PREFIX) => {
                "keystore"
            }
            ProviderError::Network(_) => "network",
            ProviderError::RequestTimeout => "timeout",
            ProviderError::ServerError { .. } => "server",
            ProviderError::TlsCertInvalid => "tls",
            ProviderError::NotFound { .. } | ProviderError::ClientError { .. } => "request",
            ProviderError::MalformedResponse(_) | ProviderError::InconsistentResponse(_) => {
                "response"
            }
        }
    }

    /// A short plain-language sentence for the user explaining why a sync
    /// failed. Contains no raw provider output; the technical detail is this
    /// error's `Display`.
    pub fn user_message(&self) -> String {
        match self {
            ProviderError::AuthInvalid => {
                "The provider rejected the API key. It may have been revoked or replaced — \
                 enter a new key to resume syncing."
                    .into()
            }
            ProviderError::AuthInsufficientPermission { .. } | ProviderError::Forbidden { .. } => {
                "The API key was accepted but is not allowed to read usage and billing data. \
                 Use a key with admin (read) access."
                    .into()
            }
            ProviderError::BillingIssue => {
                "The provider reported a billing problem on this account.".into()
            }
            ProviderError::RateLimited { .. } => {
                "The provider is limiting how often usage can be requested. ModelMeter will \
                 try again at the next scheduled sync."
                    .into()
            }
            ProviderError::Network(msg) if msg.starts_with(CREDENTIAL_UNAVAILABLE_PREFIX) => {
                "The API key could not be read from the system keystore.".into()
            }
            ProviderError::Network(_) => {
                "Could not reach the provider. Check your internet connection.".into()
            }
            ProviderError::RequestTimeout => {
                "The provider took too long to respond.".into()
            }
            ProviderError::ServerError { status } => format!(
                "The provider had a temporary server problem (HTTP {status}). ModelMeter will \
                 try again at the next scheduled sync."
            ),
            ProviderError::TlsCertInvalid => {
                "A secure connection to the provider could not be verified.".into()
            }
            ProviderError::NotFound { .. } => {
                "The provider's usage service was not found at the expected address.".into()
            }
            ProviderError::ClientError { status, .. } => {
                format!("The provider refused the usage request (HTTP {status}).")
            }
            ProviderError::MalformedResponse(_) | ProviderError::InconsistentResponse(_) => {
                "The provider sent usage data ModelMeter could not read.".into()
            }
        }
    }
}

/// Prefix `resolve_creds` puts on a `ProviderError::Network` when the keystore
/// entry exists but cannot be read.
const CREDENTIAL_UNAVAILABLE_PREFIX: &str = "credential unavailable";

// ---------------------------------------------------------------------------
// Provider trait (object-safe)
// ---------------------------------------------------------------------------

/// The core abstraction every provider must implement.
///
/// All methods are single-attempt and async. Retry, scheduling, and
/// cancellation are the sync engine's responsibility — provider impls never
/// retry on their own. Pagination is handled internally; callers receive the
/// assembled result.
///
/// Methods return `BoxFuture` (a pinned `Box<dyn Future>`) so that
/// `Box<dyn Provider>` is object-safe without the `async_trait` crate.
pub trait Provider: Send + Sync {
    /// Validates the credential with a lightweight, non-writing call.
    fn validate_credential(&self) -> BoxFuture<'_, Result<KeyValidation, ProviderError>>;

    /// Fetches all usage records for the given time range.
    fn fetch_usage(
        &self,
        range: TimeRange,
    ) -> BoxFuture<'_, Result<Vec<UsageRecord>, ProviderError>>;

    /// Fetches only the daily cost of `[from, until)`, `from` being the start
    /// of a UTC day. The sync engine uses it to repair stored cost history.
    /// Unlike in `fetch_usage`, every failure of the cost endpoint is returned.
    /// Providers without a cost endpoint have nothing to fetch.
    fn fetch_cost_history(
        &self,
        _from: i64,
        _until: i64,
    ) -> BoxFuture<'_, Result<Vec<UsageRecord>, ProviderError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Fetches the current balance snapshot.
    fn fetch_balance(&self) -> BoxFuture<'_, Result<Option<Balance>, ProviderError>>;

    /// Reads how much of the billing period's credits is used, for the credits
    /// alert. `None` for providers without such a quota.
    fn fetch_credits(&self) -> BoxFuture<'_, Result<Option<CreditReading>, ProviderError>> {
        Box::pin(async { Ok(None) })
    }
}

/// Credits used in the current billing period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreditReading {
    pub used: i64,
    /// 0 if the plan includes none.
    pub limit: i64,
    /// Unix seconds UTC; `None` if unknown.
    pub resets_at: Option<i64>,
}

// ---------------------------------------------------------------------------
// Provider row (used by sync engine and IPC layer)
// ---------------------------------------------------------------------------

/// A row from the `providers` table, as read by the DB layer.
#[derive(Debug, Clone)]
pub struct ProviderRow {
    pub id: i64,
    pub provider_type: String,
    pub display_name: String,
    pub last_sync_attempted_at: Option<i64>,
    pub last_sync_succeeded_at: Option<i64>,
    /// `"ok"` | `"failed"` | `"never"`.
    pub last_sync_status: String,
    pub created_at: i64,
    /// Optional user-chosen label distinguishing several accounts of the same
    /// provider type (e.g. `"Work"`).
    pub account_label: Option<String>,
    /// Position in the user's ordering; rows are listed by `(sort_order, id)`.
    pub sort_order: i64,
    /// Whether this provider counts toward cross-provider totals. Default true.
    pub include_in_totals: bool,
    /// Whether scheduled and "sync all" runs skip this provider. Default false.
    pub sync_paused: bool,
    /// Account name of this row's secret in the OS keystore. `None` for
    /// providers that have no key (`claude_code`). Rows that predate
    /// multi-account support hold the legacy name (the provider type).
    pub keystore_account: Option<String>,
    /// Last four characters of the key, for display. `None` until known.
    pub key_hint: Option<String>,
    /// Category of the most recent failed sync (see `ProviderError::kind`,
    /// plus `"internal"`, and for Claude subscriptions `"program"`: Claude
    /// Code is missing, too old or does not run). `None` when the last sync succeeded.
    pub last_error_kind: Option<String>,
    /// Plain-language reason for the most recent failed sync.
    pub last_error_message: Option<String>,
    /// Raw technical detail for the most recent failed sync.
    pub last_error_detail: Option<String>,
    /// When the current run of consecutive failures began (unix UTC seconds).
    /// `None` when the last sync succeeded or none has failed yet.
    pub failing_since: Option<i64>,
    /// Number of sync runs that have failed in a row. 0 after a success.
    pub consecutive_failures: i64,
    /// One-time marker: stored cost from this unix UTC time on is too low and
    /// must be fetched again. Cleared once that has been done.
    pub cost_backfill_from: Option<i64>,
    /// When fetching it again was last tried without completing.
    pub cost_backfill_tried_at: Option<i64>,
}

// ---------------------------------------------------------------------------
// ProviderDescriptor and REGISTRY
// ---------------------------------------------------------------------------

/// A just-in-time keyring accessor, as returned by `SecretStore::accessor_for`.
pub type CredsAccessor = Box<dyn Fn() -> Result<Zeroizing<String>> + Send + Sync + 'static>;

/// Static metadata and factory functions for one provider.
///
/// Each provider module exports a `pub const DESCRIPTOR: ProviderDescriptor`
/// and lists it in `REGISTRY`. All routing is driven by iterating the registry.
pub struct ProviderDescriptor {
    /// URL-safe lowercase identifier stored in the database (e.g. `"openai"`).
    pub slug: &'static str,
    /// Human-readable name shown in the UI (e.g. `"OpenAI"`).
    pub display_name: &'static str,
    /// Single-letter abbreviation for compact UI contexts (e.g. `"O"`).
    pub short: &'static str,
    /// Brand hex color used in provider badges (e.g. `"#10a37f"`).
    pub color: &'static str,
    /// Page about obtaining a suitable key, shown on permission errors.
    pub key_docs_url: Option<&'static str>,
    /// Label shown above the credential input in the Add Provider modal.
    pub key_label: &'static str,
    /// Which key is needed and where to get it, shown under the credential
    /// input. `None` if there is nothing to explain.
    pub key_help: Option<&'static str>,
    /// Whether the credential field should be masked (password input).
    pub key_is_secret: bool,
    /// Whether the user must supply a credential. False for `claude_code`,
    /// where Claude Code does the signing in.
    pub key_required: bool,
    /// Whether the user may add more than one account of this provider type.
    pub allows_multiple: bool,
    /// Whether syncs store daily cost in USD for this provider. Only such
    /// providers can have, or count toward, a monthly budget.
    pub reports_cost_usd: bool,
    /// Builds a live provider using a just-in-time keyring accessor.
    pub build: fn(CredsAccessor) -> Box<dyn Provider>,
    /// Builds a provider wrapping a plaintext key (used for key validation
    /// only, before the key is stored).
    pub build_with_key: fn(Zeroizing<String>) -> Box<dyn Provider>,
}

/// All registered providers. Add one entry here when adding a new provider.
pub static REGISTRY: &[ProviderDescriptor] = &[
    openai::DESCRIPTOR,
    anthropic::DESCRIPTOR,
    claude_code::DESCRIPTOR,
    elevenlabs::DESCRIPTOR,
];

/// Looks up the descriptor for a provider type slug.
pub fn descriptor(slug: &str) -> Option<&'static ProviderDescriptor> {
    REGISTRY.iter().find(|d| d.slug == slug)
}

// ---------------------------------------------------------------------------
// Shared HTTP helpers (used by every provider module)
// ---------------------------------------------------------------------------

/// Default request timeout for the main HTTP client (seconds).
pub(super) const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Request timeout for credential-validation HTTP calls (seconds).
/// Shorter than `DEFAULT_TIMEOUT_SECS` so an unreachable provider doesn't make
/// the Add Provider modal feel hung.
pub(super) const VALIDATE_TIMEOUT_SECS: u64 = 10;

/// Builds the two `reqwest::Client`s every HTTP provider needs:
/// a main client with `DEFAULT_TIMEOUT_SECS` and a `validate_client` with
/// `VALIDATE_TIMEOUT_SECS`. `provider_label` is interpolated into the panic
/// message if the builder ever fails (it can only fail on invalid hardcoded
/// configuration, so a panic at startup is appropriate).
pub(super) fn build_clients(provider_label: &str) -> (reqwest::Client, reqwest::Client) {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(DEFAULT_TIMEOUT_SECS))
        .build()
        .unwrap_or_else(|e| panic!("failed to build {provider_label} HTTP client: {e}"));
    let validate_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(VALIDATE_TIMEOUT_SECS))
        .build()
        .unwrap_or_else(|e| panic!("failed to build {provider_label} validation HTTP client: {e}"));
    (client, validate_client)
}

/// Maps a `reqwest` transport error to a `ProviderError`.
pub(super) fn map_reqwest_err(e: reqwest::Error) -> ProviderError {
    if e.is_timeout() {
        return ProviderError::RequestTimeout;
    }
    let msg = format!("{e}");
    let lower = msg.to_lowercase();
    if lower.contains("certificate") || lower.contains("invalid cert") {
        return ProviderError::TlsCertInvalid;
    }
    ProviderError::Network(msg)
}

/// Checks the HTTP status and returns an error for any non-2xx response.
/// Reads the response body on client errors to include it in the detail.
pub(super) async fn check_status(
    resp: reqwest::Response,
) -> Result<reqwest::Response, ProviderError> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let code = status.as_u16();
    match code {
        401 => Err(ProviderError::AuthInvalid),
        402 => Err(ProviderError::BillingIssue),
        403 => Err(ProviderError::Forbidden { detail: "forbidden".into() }),
        404 => Err(ProviderError::NotFound { detail: "endpoint not found".into() }),
        408 => Err(ProviderError::RequestTimeout),
        429 => {
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            Err(ProviderError::RateLimited { retry_after_seconds: retry_after })
        }
        s if s >= 500 => Err(ProviderError::ServerError { status: s }),
        s => {
            let reason = status.canonical_reason().unwrap_or("unknown client error");
            // Cap the error body so a misbehaving / hostile endpoint streaming
            // a huge body cannot blow up the detail string. 4 KiB is more than
            // enough for any structured provider error payload.
            const MAX_ERR_BODY: usize = 4096;
            let mut body = resp.text().await.unwrap_or_default();
            if body.len() > MAX_ERR_BODY {
                // truncate on a char boundary to keep the string valid UTF-8
                let mut cut = MAX_ERR_BODY;
                while !body.is_char_boundary(cut) {
                    cut -= 1;
                }
                body.truncate(cut);
                body.push('…');
            }
            let detail = if body.is_empty() {
                reason.to_string()
            } else {
                format!("{reason}: {body}")
            };
            Err(ProviderError::ClientError { status: s, detail })
        }
    }
}

// ---------------------------------------------------------------------------
// Shared credential resolver
// ---------------------------------------------------------------------------

/// Calls the credential accessor, mapping keyring errors to `ProviderError`.
pub(super) fn resolve_creds(
    creds: &(dyn Fn() -> Result<Zeroizing<String>> + Send + Sync),
) -> Result<Zeroizing<String>, ProviderError> {
    creds().map_err(|e| {
        let msg = format!("{e:#}");
        if is_keyring_missing(&msg) {
            ProviderError::AuthInvalid
        } else {
            ProviderError::Network(format!("{CREDENTIAL_UNAVAILABLE_PREFIX}: {msg}"))
        }
    })
}

// ---------------------------------------------------------------------------
// Timestamp helper
// ---------------------------------------------------------------------------

/// Current time as unix UTC seconds.
///
/// If the system clock is set before the UNIX epoch (e.g. a dead CMOS battery
/// resetting Windows to 1601-01-01), returns `0` rather than panicking — the
/// sync engine treats `0` as "very long ago" and continues working.
pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Catalog helpers
// ---------------------------------------------------------------------------

/// Returns true if the anyhow error string indicates a missing keyring entry.
/// Covers all known platform-specific messages from the keyring crate v3.
pub(crate) fn is_keyring_missing(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("no matching entry")
        || lower.contains("no such entry")
        || lower.contains("not found in secure storage")
        || lower.contains("entry not found")
}

/// Captures a key's display hint the moment the key is read for a request.
///
/// Rows that predate key hints have none stored. Rather than add a keystore
/// read just to compute one, the accessor handed to a provider is wrapped so
/// that the first time the provider reads its key anyway (to sign a request),
/// the hint is left here for the caller to persist.
#[derive(Clone, Default)]
pub struct KeyHintProbe(Arc<Mutex<Option<String>>>);

impl KeyHintProbe {
    fn observe(&self, secret: &str) {
        let mut slot = self.0.lock().expect("key hint probe poisoned");
        if slot.is_none() {
            *slot = crate::secrets::key_hint(secret);
        }
    }

    /// Returns the hint if the key has been read since the probe was created.
    pub fn observed(&self) -> Option<String> {
        self.0.lock().expect("key hint probe poisoned").clone()
    }
}

/// Builds the just-in-time credential accessor for a provider row.
///
/// The secret is looked up under the row's own `keystore_account`, so two
/// accounts of the same provider type never read each other's key. When the
/// row has no stored `key_hint`, reads are observed through the returned
/// [`KeyHintProbe`].
pub fn creds_accessor_for_row(
    row: &ProviderRow,
    secrets: &SecretStore,
) -> (CredsAccessor, KeyHintProbe) {
    let probe = KeyHintProbe::default();
    let accessor: CredsAccessor = match &row.keystore_account {
        Some(account) => {
            let inner = secrets.accessor_for(account);
            if row.key_hint.is_none() {
                let probe = probe.clone();
                Box::new(move || {
                    let secret = inner()?;
                    probe.observe(secret.as_str());
                    Ok(secret)
                })
            } else {
                Box::new(inner)
            }
        }
        None => Box::new(|| Err(anyhow::anyhow!("this provider has no stored credential"))),
    };
    (accessor, probe)
}

/// Builds a live `Box<dyn Provider>` for a provider row, fetching credentials
/// just-in-time from the keystore entry the row points at.
pub fn build_provider(
    row: &ProviderRow,
    secrets: &SecretStore,
) -> Result<(Box<dyn Provider>, KeyHintProbe)> {
    let desc = descriptor(&row.provider_type).ok_or_else(|| {
        anyhow::anyhow!("no descriptor registered for provider '{}'", row.provider_type)
    })?;
    let (accessor, probe) = creds_accessor_for_row(row, secrets);
    Ok(((desc.build)(accessor), probe))
}

/// Builds a temporary `Box<dyn Provider>` wrapping a plaintext key, used for
/// key validation before the key is stored in the keyring.
pub fn build_provider_with_key(slug: &str, key: Zeroizing<String>) -> Result<Box<dyn Provider>> {
    let desc = descriptor(slug).ok_or_else(|| anyhow::anyhow!("unknown provider slug '{slug}'"))?;
    Ok((desc.build_with_key)(key))
}

// ---------------------------------------------------------------------------
// Mock provider (test-only)
// ---------------------------------------------------------------------------

#[cfg(test)]
pub struct MockProvider {
    pub usage: Vec<UsageRecord>,
    pub balance: Option<Balance>,
    pub validation: KeyValidation,
}

#[cfg(test)]
impl Provider for MockProvider {
    fn validate_credential(&self) -> BoxFuture<'_, Result<KeyValidation, ProviderError>> {
        let result = Ok(self.validation.clone());
        Box::pin(async move { result })
    }

    fn fetch_usage(&self, _range: TimeRange) -> BoxFuture<'_, Result<Vec<UsageRecord>, ProviderError>> {
        let result = Ok(self.usage.clone());
        Box::pin(async move { result })
    }

    fn fetch_balance(&self) -> BoxFuture<'_, Result<Option<Balance>, ProviderError>> {
        let result = Ok(self.balance.clone());
        Box::pin(async move { result })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_slugs_are_unique() {
        let slugs: Vec<_> = REGISTRY.iter().map(|d| d.slug).collect();
        let unique: std::collections::HashSet<_> = slugs.iter().copied().collect();
        assert_eq!(slugs.len(), unique.len(), "duplicate slugs in REGISTRY");
    }

    #[test]
    fn provider_error_transient_classification() {
        assert!(ProviderError::Network("timeout".into()).is_transient());
        assert!(ProviderError::RateLimited { retry_after_seconds: Some(30) }.is_transient());
        assert!(ProviderError::ServerError { status: 503 }.is_transient());
        assert!(!ProviderError::AuthInvalid.is_transient());
        assert!(!ProviderError::MalformedResponse("bad json".into()).is_transient());
    }

    #[test]
    fn provider_error_display_does_not_contain_key() {
        let err = ProviderError::AuthInsufficientPermission {
            detail: "needs admin key".into(),
        };
        let display = format!("{err}");
        assert!(!display.contains("sk-"));
    }

    #[test]
    fn balance_shape_as_str() {
        assert_eq!(BalanceShape::SpendThisPeriod.as_str(), "spend_this_period");
    }

    #[tokio::test]
    async fn mock_provider_validate_and_fetch() {
        let provider: Box<dyn Provider> = Box::new(MockProvider {
            usage: vec![],
            balance: Some(Balance {
                amount_usd: Some(1.23),
                as_of: 0,
                shape: BalanceShape::SpendThisPeriod,
                note: None,
            }),
            validation: KeyValidation::Valid,
        });

        assert!(matches!(provider.validate_credential().await.unwrap(), KeyValidation::Valid));
        assert!(provider.fetch_usage(TimeRange::new(0, 1)).await.unwrap().is_empty());
        let bal = provider.fetch_balance().await.unwrap().unwrap();
        assert_eq!(bal.amount_usd, Some(1.23));
    }

    #[test]
    fn registry_no_longer_offers_xai() {
        assert!(descriptor("xai").is_none());
        let slugs: Vec<_> = REGISTRY.iter().map(|d| d.slug).collect();
        assert_eq!(slugs, vec!["openai", "anthropic", "claude_code", "elevenlabs"]);
    }

    #[test]
    fn every_type_allows_several_accounts() {
        assert!(REGISTRY.iter().all(|d| d.allows_multiple));
    }

    #[test]
    fn error_kinds_cover_the_reportable_categories() {
        let cases: Vec<(ProviderError, &str)> = vec![
            (ProviderError::AuthInvalid, "auth"),
            (ProviderError::AuthInsufficientPermission { detail: "x".into() }, "permission"),
            (ProviderError::Forbidden { detail: "x".into() }, "permission"),
            (ProviderError::BillingIssue, "billing"),
            (ProviderError::RateLimited { retry_after_seconds: None }, "rate_limited"),
            (ProviderError::Network("connection refused".into()), "network"),
            (ProviderError::Network("credential unavailable: locked".into()), "keystore"),
            (ProviderError::RequestTimeout, "timeout"),
            (ProviderError::ServerError { status: 503 }, "server"),
            (ProviderError::TlsCertInvalid, "tls"),
            (ProviderError::NotFound { detail: "x".into() }, "request"),
            (ProviderError::ClientError { status: 400, detail: "x".into() }, "request"),
            (ProviderError::MalformedResponse("x".into()), "response"),
            (ProviderError::InconsistentResponse("x".into()), "response"),
        ];
        for (err, kind) in cases {
            assert_eq!(err.kind(), kind, "{err:?}");
        }
    }

    #[test]
    fn user_messages_are_plain_sentences_without_raw_detail() {
        let raw = "{\"error\":{\"type\":\"invalid_request_error\"}} at https://api.example/v1?x=1";
        let errors = vec![
            ProviderError::AuthInvalid,
            ProviderError::AuthInsufficientPermission { detail: raw.into() },
            ProviderError::Forbidden { detail: raw.into() },
            ProviderError::BillingIssue,
            ProviderError::RateLimited { retry_after_seconds: Some(12) },
            ProviderError::Network(raw.into()),
            ProviderError::Network(format!("credential unavailable: {raw}")),
            ProviderError::RequestTimeout,
            ProviderError::ServerError { status: 502 },
            ProviderError::TlsCertInvalid,
            ProviderError::NotFound { detail: raw.into() },
            ProviderError::ClientError { status: 400, detail: raw.into() },
            ProviderError::MalformedResponse(raw.into()),
            ProviderError::InconsistentResponse(raw.into()),
        ];
        for err in errors {
            let msg = err.user_message();
            assert!(msg.ends_with('.'), "{err:?}: {msg}");
            assert!(msg.chars().next().unwrap().is_uppercase(), "{err:?}: {msg}");
            assert!(!msg.contains('{') && !msg.contains("https://"), "{err:?} leaks raw detail: {msg}");
            assert!(msg.len() <= 200, "{err:?}: message too long ({})", msg.len());
        }
        assert!(ProviderError::AuthInvalid.user_message().contains("API key"));
        assert!(ProviderError::ServerError { status: 502 }.user_message().contains("502"));
    }

    fn rec(model: &str, bucket_start: i64, cost: Option<f64>, input: Option<i64>) -> UsageRecord {
        UsageRecord {
            id: 0,
            provider_id: 1,
            provider: "openai".into(),
            model: model.into(),
            bucket_start,
            bucket_end: bucket_start + 86_400,
            bucket_granularity: BucketGranularity::Day,
            input_tokens: input,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            request_count: None,
            cost_usd: cost,
            cost_source: CostSource::Reported,
            provider_metadata: None,
            fetched_at: 0,
        }
    }

    #[test]
    fn merge_sums_records_that_share_a_key() {
        let merged = merge_usage_records(vec![
            rec("gpt-4o", 0, Some(1.5), None),
            rec("gpt-4o-mini", 0, Some(0.1), None),
            rec("gpt-4o", 0, Some(0.75), Some(10)),
            rec("gpt-4o", 86_400, Some(4.0), None),
            rec("gpt-4o", 0, None, Some(5)),
        ]);
        assert_eq!(merged.len(), 3, "one record per (model, bucket)");
        // First-seen order is kept.
        assert_eq!(
            merged.iter().map(|r| (r.model.as_str(), r.bucket_start)).collect::<Vec<_>>(),
            vec![("gpt-4o", 0), ("gpt-4o-mini", 0), ("gpt-4o", 86_400)]
        );
        assert!((merged[0].cost_usd.unwrap() - 2.25).abs() < 1e-9);
        assert_eq!(merged[0].input_tokens, Some(15));
        assert_eq!(merged[0].output_tokens, None, "a field nobody reported stays None");
        assert!((merged[1].cost_usd.unwrap() - 0.1).abs() < 1e-9);
        assert!((merged[2].cost_usd.unwrap() - 4.0).abs() < 1e-9);
    }

    #[test]
    fn merge_keeps_different_granularities_and_providers_apart() {
        let mut hourly = rec("gpt-4o", 0, Some(1.0), None);
        hourly.bucket_granularity = BucketGranularity::Hour;
        let mut other_account = rec("gpt-4o", 0, Some(1.0), None);
        other_account.provider_id = 2;
        let merged =
            merge_usage_records(vec![rec("gpt-4o", 0, Some(1.0), None), hourly, other_account]);
        assert_eq!(merged.len(), 3);
    }

    #[test]
    fn merge_keeps_every_parts_metadata() {
        let mut a = rec("gpt-4o", 0, Some(1.0), None);
        a.provider_metadata = Some(r#"{"line_item":"gpt-4o, input"}"#.into());
        let mut b = rec("gpt-4o", 0, Some(2.0), None);
        b.provider_metadata = Some(r#"{"line_item":"gpt-4o, output"}"#.into());
        let mut c = rec("gpt-4o", 0, Some(3.0), None);
        c.provider_metadata = Some(r#"{"line_item":"gpt-4o, cached input"}"#.into());

        let merged = merge_usage_records(vec![a, b, c]);
        let meta: serde_json::Value =
            serde_json::from_str(merged[0].provider_metadata.as_deref().unwrap()).unwrap();
        let parts = meta["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 3, "flat list, not nested: {meta}");
        assert_eq!(parts[2]["line_item"], "gpt-4o, cached input");
    }

    #[test]
    fn cost_window_reaches_back_a_week() {
        let day = 86_400;
        let end = 1_776_211_200 + 5 * 3_600; // 2026-04-15 05:00 UTC
        let recent = TimeRange::new(end - 900, end);
        assert_eq!(recent.usage_start(), floor_to_hour(end - 900));
        assert_eq!(recent.cost_start(), floor_to_day(end - 7 * day));

        // A long gap since the last sync reaches further than the look-back.
        let gap = TimeRange::new(end - 20 * day, end);
        assert_eq!(gap.cost_start(), floor_to_day(end - 20 * day));

        assert_eq!(recent.cost_start() % day, 0);
        assert_eq!(recent.usage_start() % 3_600, 0);
    }
}
