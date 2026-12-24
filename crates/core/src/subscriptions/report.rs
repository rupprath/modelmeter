#![forbid(unsafe_code)]

//! Reads what Claude Code prints: its version, its sign-in status and its
//! usage report.
//!
//! Parsing is tolerant: lines that are not JSON and unknown fields are
//! ignored, a limit of an unknown kind is kept, and anything Claude Code did
//! not say stays absent. The report's documented form is `SDKUsageReport`
//! (<https://code.claude.com/docs/en/agent-sdk/typescript#sdkusagereport>),
//! marked experimental there.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::alerts::{SESSION_LIMIT, WEEKLY_LIMIT};

// ---------------------------------------------------------------------------
// Version
// ---------------------------------------------------------------------------

/// A Claude Code version, e.g. `2.1.273`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64, pub u64, pub u64);

/// The first version whose usage report is structured.
pub const MINIMUM_VERSION: Version = Version(2, 1, 273);

impl Version {
    /// Reads the version at the start of `claude --version` output, such as
    /// `"2.1.333 (Claude Code)"`.
    pub fn parse(text: &str) -> Option<Self> {
        let word = text.split_whitespace().next()?;
        let number = word.split(['-', '+']).next()?;
        let mut parts = number.split('.').map(|p| p.parse::<u64>().ok());
        let version = Version(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

// ---------------------------------------------------------------------------
// Sign-in status
// ---------------------------------------------------------------------------

/// What `claude auth status` says about one configuration folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SignIn {
    pub logged_in: bool,
    /// `"claude.ai"` for a subscription, `"none"` when signed out, other
    /// values for API keys and the like.
    pub auth_method: String,
    pub email: Option<String>,
    pub org_id: Option<String>,
    pub organization: Option<String>,
    /// E.g. `"max"`.
    pub subscription_type: Option<String>,
    /// E.g. `"max_20x"`.
    pub plan_tier: Option<String>,
    /// Unix seconds UTC.
    pub login_expires_at: Option<i64>,
}

impl SignIn {
    /// Signed in with a Claude subscription account.
    pub fn is_subscription(&self) -> bool {
        self.logged_in && self.auth_method == "claude.ai"
    }
}

/// Parses `claude auth status` output (one JSON object). `None` if it does
/// not say whether anyone is signed in.
pub fn parse_sign_in(stdout: &str) -> Option<SignIn> {
    let json: Value = serde_json::from_str(stdout.get(stdout.find('{')?..)?.trim()).ok()?;
    let text = |key: &str| {
        json.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
    };
    Some(SignIn {
        logged_in: json.get("loggedIn")?.as_bool()?,
        auth_method: text("authMethod").unwrap_or_default(),
        email: text("email"),
        org_id: text("orgId"),
        organization: text("orgName"),
        subscription_type: text("subscriptionType"),
        plan_tier: text("planTier"),
        login_expires_at: json.get("loginExpiresAt").and_then(timestamp),
    })
}

// ---------------------------------------------------------------------------
// Usage report
// ---------------------------------------------------------------------------

/// One usage limit as Claude Code reported it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportedLimit {
    /// Documented values: `session`, `weekly_all`, `weekly_scoped`.
    pub kind: String,
    /// `session`, `weekly`, …
    pub group: String,
    /// Share of the limit used, 0–100.
    pub percent_used: f64,
    /// Unix seconds UTC.
    pub resets_at: Option<i64>,
    /// Model or surface a scoped limit is for, as Claude names it.
    pub scope: Option<String>,
    /// `normal`, `warning`, `critical`, …
    pub severity: Option<String>,
    /// The one limit Claude would show if it could show only one.
    pub is_active: bool,
}

/// Usage credits beyond the plan ("extra usage") for the billing period.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtraUsage {
    /// False while usage credits cannot pay for requests.
    pub is_enabled: bool,
    /// Spending cap in minor units of `currency` (cents for USD). `None`: no
    /// cap of its own, which on Team and Enterprise plans does not mean
    /// unlimited.
    pub monthly_limit: Option<f64>,
    /// Spent so far, in minor units of `currency` (cents for USD).
    pub used_credits: Option<f64>,
    /// Currency code as reported, e.g. `"USD"`.
    pub currency: Option<String>,
    /// `used_credits` as a percentage of `monthly_limit`; `None` unless both
    /// are known and the limit is above 0.
    pub percent_used: Option<f64>,
    /// Claude's own figure. Its scale is not documented.
    pub utilization: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageReport {
    /// In Claude's order. Can be empty: the plan has no limits to report.
    pub limits: Vec<ReportedLimit>,
    pub extra_usage: Option<ExtraUsage>,
}

/// What a usage request turned out to be.
#[derive(Debug, Clone, PartialEq)]
pub enum UsageOutcome {
    Report(UsageReport),
    /// Answered in the expected form, but Claude Code could not get the
    /// plan's usage.
    Unavailable,
    /// No usage report in the answer, or not one ModelMeter understands.
    NoReport,
    /// Claude Code did not treat the request as its built-in command but as a
    /// prompt for the model: it reported a cost (`had_cost`) or a turn of the
    /// model, or printed an answer of the model.
    RanAsPrompt { had_cost: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageAnswer {
    pub outcome: UsageOutcome,
    /// When the sign-in used for the request ends, unix seconds UTC.
    pub login_expires_at: Option<i64>,
}

/// Parses the `stream-json` output of a usage request; also usable on output
/// that was cut off.
pub fn parse_usage(stdout: &str) -> UsageAnswer {
    let mut report = None;
    let mut result = None;
    let mut model_answered = false;
    for line in stdout.lines() {
        let Ok(json) = serde_json::from_str::<Value>(line.trim()) else { continue };
        match json.get("type").and_then(Value::as_str) {
            Some("assistant") => match json.get("usage_report") {
                Some(r) if !r.is_null() => report = Some(r.clone()),
                // An answer of the built-in command carries a local_command_*
                // field; one without comes from the model.
                _ => {
                    model_answered |= json.as_object().is_some_and(|o| {
                        !o.keys().any(|k| k.starts_with("local_command"))
                    })
                }
            },
            Some("result") => result = Some(json),
            _ => {}
        }
    }

    let number = |key: &str| {
        result.as_ref().and_then(|r| r.get(key)).and_then(Value::as_f64).unwrap_or(0.0)
    };
    let had_cost = number("total_cost_usd") > 0.0;
    // The report, or a result that names the command, proves that the
    // built-in command ran; then only turns or cost count.
    let named = result
        .as_ref()
        .is_some_and(|r| r.get("local_command").and_then(Value::as_str) == Some("usage"));
    let ran_as_prompt = had_cost
        || number("num_turns") > 0.0
        || (report.is_none() && !named && model_answered);

    UsageAnswer {
        outcome: if ran_as_prompt {
            UsageOutcome::RanAsPrompt { had_cost }
        } else {
            report.as_ref().map_or(UsageOutcome::NoReport, read_report)
        },
        login_expires_at: result
            .as_ref()
            .and_then(|r| r.get("credential_expires_at"))
            .and_then(timestamp),
    }
}

fn read_report(report: &Value) -> UsageOutcome {
    let rate_limits = match report.get("rate_limits") {
        None => return UsageOutcome::NoReport,
        Some(Value::Null) => return UsageOutcome::Unavailable,
        Some(v) => v,
    };
    let rows = match rate_limits.get("limits") {
        Some(Value::Null) => return UsageOutcome::Unavailable,
        Some(Value::Array(rows)) => rows,
        _ => return UsageOutcome::NoReport,
    };
    let limits: Vec<ReportedLimit> = rows.iter().filter_map(read_limit).collect();
    if limits.is_empty() && !rows.is_empty() {
        return UsageOutcome::NoReport;
    }
    let extra_usage = rate_limits.get("extra_usage").and_then(read_extra_usage);
    UsageOutcome::Report(UsageReport { limits, extra_usage })
}

/// `None` for a row without a kind or percentage: it says nothing.
fn read_limit(row: &Value) -> Option<ReportedLimit> {
    let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::to_string);
    let scope = row.get("scope").and_then(|scope| {
        ["model", "surface"].iter().find_map(|part| {
            let name = scope.get(part)?.get("display_name")?.as_str()?.trim();
            (!name.is_empty()).then(|| name.to_string())
        })
    });
    Some(ReportedLimit {
        kind: text("kind").filter(|k| !k.is_empty())?,
        group: text("group").unwrap_or_default(),
        percent_used: row.get("percent")?.as_f64()?.clamp(0.0, 100.0),
        resets_at: row.get("resets_at").and_then(timestamp),
        scope,
        severity: text("severity"),
        is_active: row.get("is_active").and_then(Value::as_bool).unwrap_or(false),
    })
}

fn read_extra_usage(block: &Value) -> Option<ExtraUsage> {
    let number = |key: &str| block.get(key).and_then(Value::as_f64);
    let (monthly_limit, used_credits) = (number("monthly_limit"), number("used_credits"));
    Some(ExtraUsage {
        is_enabled: block.get("is_enabled")?.as_bool()?,
        monthly_limit,
        used_credits,
        currency: block.get("currency").and_then(Value::as_str).map(str::to_string),
        percent_used: match (used_credits, monthly_limit) {
            (Some(used), Some(limit)) if limit > 0.0 => Some(used / limit * 100.0),
            _ => None,
        },
        utilization: number("utilization"),
    })
}

/// An ISO 8601 time as unix seconds.
fn timestamp(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?).ok().map(|t| t.timestamp())
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

/// Stable identifier of a limit within its subscription. Two limits have the
/// same key only if they have the same kind and scope.
pub fn limit_key(kind: &str, scope: Option<&str>) -> String {
    let base = match kind {
        "session" => SESSION_LIMIT.to_string(),
        "weekly_all" => WEEKLY_LIMIT.to_string(),
        "weekly_scoped" => kind.to_string(),
        other => format!("other:{other}"),
    };
    match scope {
        Some(scope) => format!("{base}:{}", scope.to_lowercase()),
        None => base,
    }
}

/// The limit's name on screen, e.g. `"7-day, Opus"`.
pub fn limit_label(kind: &str, scope: Option<&str>) -> String {
    match (kind, scope) {
        ("session", None) => "5-hour session".into(),
        ("session", Some(scope)) => format!("5-hour session, {scope}"),
        ("weekly_all", None) => "7-day, all models".into(),
        ("weekly_scoped", Some(scope)) => format!("7-day, {scope}"),
        (other, None) => readable(other),
        (other, Some(scope)) => format!("{}, {scope}", readable(other)),
    }
}

/// The limit's name inside an alert title: "Claude (Work) *weekly Opus usage*
/// is at 86%".
pub fn alert_label(kind: &str, scope: Option<&str>) -> String {
    match (kind, scope) {
        ("session", None) => "session".into(),
        ("session", Some(scope)) => format!("{scope} session"),
        ("weekly_all", None) => "weekly usage".into(),
        ("weekly_scoped", Some(scope)) => format!("weekly {scope} usage"),
        (other, None) => format!("{} limit", readable(other).to_lowercase()),
        (other, Some(scope)) => format!("{} limit for {scope}", readable(other).to_lowercase()),
    }
}

/// `"max_20x"` → `"Max 20x"`.
pub fn readable(id: &str) -> String {
    let words = id.split(['_', '-']).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Unnamed".into(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Synthetic output in the form Claude Code 2.1.333 prints.
#[cfg(test)]
pub(crate) mod fixtures {
    use serde_json::{json, Value};

    pub const SIGNED_OUT: &str = r#"{
  "loggedIn": false,
  "authMethod": "none",
  "apiProvider": "firstParty",
  "configDirectory": "/home/someone/.claude",
  "loginExpiresAt": null
}
"#;

    pub fn signed_in(email: &str, org: &str, expires: &str) -> String {
        serde_json::to_string_pretty(&json!({
            "loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty",
            "configDirectory": "/home/someone/.claude", "loginExpiresAt": expires,
            "email": email, "orgId": org, "orgName": "Example Org",
            "subscriptionType": "max", "planTier": "max_20x"
        }))
        .unwrap()
    }

    pub fn limit(kind: &str, percent: f64, resets_at: &str, model: Option<&str>) -> Value {
        json!({
            "kind": kind, "group": if kind == "session" { "session" } else { "weekly" },
            "percent": percent, "resets_at": resets_at,
            "scope": model.map(|m| json!({ "model": { "display_name": m }, "surface": null })),
            "severity": "normal", "is_active": false
        })
    }

    /// A complete run answering with `rate_limits`.
    pub fn run_with(rate_limits: Value) -> String {
        let report = json!({ "session": { "total_cost_usd": 0, "model_usage": {} }, "rate_limits": rate_limits });
        run(Some(report), json!({ "local_command": "usage", "num_turns": 0, "total_cost_usd": 0 }))
    }

    /// A run with the given report and the given fields on its result line.
    pub fn run(report: Option<Value>, result: Value) -> String {
        let mut assistant = json!({
            "type": "assistant", "message": { "content": [{ "type": "text", "text": "Usage" }] }
        });
        if let Some(report) = report {
            assistant["usage_report"] = report;
        }
        let mut last = json!({
            "type": "result", "subtype": "success", "is_error": false,
            "credential_expires_at": "2027-01-10T12:00:00.500Z"
        });
        last.as_object_mut().unwrap().extend(result.as_object().unwrap().clone());
        format!("{}\n{assistant}\n{last}\n", json!({ "type": "system", "subtype": "init", "tools": [] }))
    }

    pub fn ran_as_prompt() -> String {
        run(None, json!({ "num_turns": 1, "total_cost_usd": 0.021 }))
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use serde_json::json;

    const RESET: &str = "2026-12-27T15:00:00+00:00";
    const RESET_TS: i64 = 1_798_383_600;

    fn report(stdout: &str) -> UsageReport {
        match parse_usage(stdout).outcome {
            UsageOutcome::Report(r) => r,
            other => panic!("expected a report, got {other:?}"),
        }
    }

    #[test]
    fn versions_parse_and_compare() {
        assert_eq!(Version::parse("2.1.333 (Claude Code)\n"), Some(Version(2, 1, 333)));
        assert_eq!(Version::parse("2.1.300-beta.1"), Some(Version(2, 1, 300)));
        for bad in ["", "Claude Code", "2.1", "2.1.x", "2.1.3.4"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert!(Version(2, 1, 272) < MINIMUM_VERSION && Version(2, 0, 999) < MINIMUM_VERSION);
        assert!(Version(2, 1, 273) >= MINIMUM_VERSION && Version(2, 2, 0) > MINIMUM_VERSION);
        assert!(Version(10, 0, 0) > MINIMUM_VERSION, "numbers, not text");
        assert_eq!(MINIMUM_VERSION.to_string(), "2.1.273");
    }

    #[test]
    fn sign_in_status_signed_in_and_out() {
        let s = parse_sign_in(&signed_in("someone@example.com", "org-1", "2027-01-10T12:00:00Z")).unwrap();
        assert!(s.is_subscription());
        assert_eq!(s.email.as_deref(), Some("someone@example.com"));
        assert_eq!(s.org_id.as_deref(), Some("org-1"));
        assert_eq!(s.organization.as_deref(), Some("Example Org"));
        assert_eq!(s.subscription_type.as_deref(), Some("max"));
        assert_eq!(s.plan_tier.as_deref(), Some("max_20x"));
        assert_eq!(s.login_expires_at, Some(1_799_582_400));

        let s = parse_sign_in(SIGNED_OUT).unwrap();
        assert!(!s.logged_in && !s.is_subscription());
        assert_eq!((s.email, s.login_expires_at), (None, None));

        let key = parse_sign_in(r#"{"loggedIn": true, "authMethod": "api_key"}"#).unwrap();
        assert!(key.logged_in && !key.is_subscription());

        assert_eq!(parse_sign_in("not json"), None);
        assert_eq!(parse_sign_in(r#"{"email": "someone@example.com"}"#), None);
    }

    #[test]
    fn weekly_limits_only_leaves_the_session_limit_absent() {
        let out = run_with(json!({
            "limits": [limit("weekly_all", 28.0, RESET, None), limit("weekly_scoped", 4.0, RESET, Some("Fable"))],
            "extra_usage": { "is_enabled": false, "monthly_limit": null, "used_credits": null,
                             "utilization": null, "currency": null }
        }));
        let r = report(&out);
        assert_eq!(r.limits.len(), 2);
        assert_eq!(r.limits[0].kind, "weekly_all");
        assert_eq!(r.limits[0].percent_used, 28.0);
        assert_eq!(r.limits[0].resets_at, Some(RESET_TS));
        assert_eq!(r.limits[1].scope.as_deref(), Some("Fable"));
        let extra = r.extra_usage.unwrap();
        assert!(!extra.is_enabled);
        assert_eq!((extra.used_credits, extra.percent_used), (None, None));
        assert_eq!(parse_usage(&out).login_expires_at, Some(1_799_582_400));
    }

    #[test]
    fn session_limit_surface_scope_and_extra_usage() {
        let mut surface = limit("weekly_scoped", 9.0, RESET, None);
        surface["scope"] = json!({ "model": null, "surface": { "display_name": "Cowork" } });
        let r = report(&run_with(json!({
            "limits": [limit("session", 86.5, RESET, None), surface],
            "extra_usage": { "is_enabled": true, "monthly_limit": 5000, "used_credits": 1840,
                             "utilization": 36.8, "currency": "USD" }
        })));
        assert_eq!((r.limits[0].kind.as_str(), r.limits[0].percent_used), ("session", 86.5));
        assert_eq!(r.limits[1].scope.as_deref(), Some("Cowork"));
        let extra = r.extra_usage.unwrap();
        assert!(extra.is_enabled);
        assert_eq!((extra.monthly_limit, extra.used_credits), (Some(5000.0), Some(1840.0)));
        assert!((extra.percent_used.unwrap() - 36.8).abs() < 1e-9);
        assert_eq!(extra.currency.as_deref(), Some("USD"));
    }

    #[test]
    fn unknown_kinds_and_sparse_rows() {
        let r = report(&run_with(json!({
            "limits": [
                { "kind": "monthly_burst", "group": "monthly", "percent": 12, "surprise": [1] },
                { "kind": "weekly_all", "group": "weekly" },
                { "percent": 3 }
            ]
        })));
        assert_eq!(r.limits.len(), 1, "a row without a percentage is absent, not 0%");
        let l = &r.limits[0];
        assert_eq!((l.kind.as_str(), l.resets_at, &l.severity, l.is_active), ("monthly_burst", None, &None, false));
        assert_eq!(r.extra_usage, None);

        assert_eq!(report(&run_with(json!({ "limits": [] }))).limits, vec![]);
    }

    #[test]
    fn usage_that_claude_code_could_not_get_is_not_a_reading() {
        for limits in [json!(null), json!({ "limits": null })] {
            assert_eq!(parse_usage(&run_with(limits)).outcome, UsageOutcome::Unavailable);
        }
    }

    #[test]
    fn a_missing_or_reshaped_report_is_no_report() {
        let local = json!({ "local_command": "usage", "num_turns": 0, "total_cost_usd": 0 });
        assert_eq!(parse_usage(&run(None, local)).outcome, UsageOutcome::NoReport);
        assert_eq!(parse_usage("").outcome, UsageOutcome::NoReport);
        assert_eq!(parse_usage(&run_with(json!({ "limits": {} }))).outcome, UsageOutcome::NoReport);
        let renamed = json!({ "limits": [{ "meter": "weekly", "used": 5 }] });
        assert_eq!(parse_usage(&run_with(renamed)).outcome, UsageOutcome::NoReport);
        // Ended without a cost, a turn or an answer: no sign of a prompt.
        let result = json!({ "type": "result", "is_error": true, "num_turns": 0, "total_cost_usd": 0 });
        assert_eq!(parse_usage(&result.to_string()).outcome, UsageOutcome::NoReport);
    }

    #[test]
    fn a_request_that_ran_as_a_prompt_is_recognised() {
        let prompt = |had_cost| UsageOutcome::RanAsPrompt { had_cost };
        assert_eq!(parse_usage(&ran_as_prompt()).outcome, prompt(true));
        // Each sign on its own.
        let run = |result| parse_usage(&fixtures::run(None, result)).outcome;
        assert_eq!(run(json!({ "num_turns": 0, "total_cost_usd": 0 })), prompt(false));
        assert_eq!(run(json!({ "local_command": "usage", "num_turns": 1 })), prompt(false));
        assert_eq!(run(json!({ "local_command": "usage", "total_cost_usd": 0.01 })), prompt(true));
        // Even next to a report.
        let report = json!({ "rate_limits": { "limits": [] } });
        let both = fixtures::run(Some(report.clone()), json!({ "num_turns": 1 }));
        assert_eq!(parse_usage(&both).outcome, prompt(false));
        // A report from a version that does not name the command is fine.
        let older = fixtures::run(Some(report), json!({ "num_turns": 0, "total_cost_usd": 0 }));
        assert!(matches!(parse_usage(&older).outcome, UsageOutcome::Report(_)));
        // Output cut off after the model had answered.
        let all = ran_as_prompt();
        let cut = all.lines().take(2).collect::<Vec<_>>().join("\n");
        assert_eq!(parse_usage(&cut).outcome, prompt(false));
        assert_eq!(parse_usage(all.lines().next().unwrap()).outcome, UsageOutcome::NoReport);
    }

    #[test]
    fn junk_lines_are_skipped() {
        let good = run_with(json!({ "limits": [limit("weekly_all", 28.0, RESET, None)] }));
        let noisy = format!("Update available!\n{{broken\n[1,2]\n\"text\"\n\n{good}trailing words\n");
        assert_eq!(parse_usage(&noisy), parse_usage(&good));
    }

    #[test]
    fn names_of_limits() {
        let names = |kind, scope| {
            (limit_key(kind, scope), limit_label(kind, scope), alert_label(kind, scope))
        };
        let of = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
        assert_eq!(names("session", None), of("session", "5-hour session", "session"));
        assert_eq!(names("weekly_all", None), of("weekly", "7-day, all models", "weekly usage"));
        assert_eq!(
            names("weekly_scoped", Some("Opus")),
            of("weekly_scoped:opus", "7-day, Opus", "weekly Opus usage")
        );
        assert_eq!(
            names("monthly_burst", None),
            of("other:monthly_burst", "Monthly burst", "monthly burst limit")
        );
        assert_eq!(names("credits", None).0, "other:credits", "never the ElevenLabs key");
        assert_eq!(readable("max_20x"), "Max 20x");
    }
}
