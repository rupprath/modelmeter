//! Integration tests for OpenAI and Anthropic provider implementations.
//!
//! Each test starts a local wiremock server and points the provider at it via
//! `with_base_url`, so no real network calls are made.

use modelmeter_core::providers::{
    anthropic::AnthropicProvider,
    openai::OpenAiProvider,
    BucketGranularity, InvalidReason, KeyValidation, Provider, ProviderError, TimeRange,
};
use modelmeter_core::Zeroizing;
use wiremock::{
    matchers::{header, method, path, path_regex},
    Mock, MockServer, ResponseTemplate,
};

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn time_range() -> TimeRange {
    TimeRange::new(1_748_736_000, 1_748_739_600)
}

fn dummy_key() -> impl Fn() -> anyhow::Result<Zeroizing<String>> + Send + Sync + 'static {
    || Ok(Zeroizing::new("sk-test-key".to_string()))
}

// Empty success page used for endpoints whose data we don't care about in a
// given test.
fn openai_empty_usage_page() -> serde_json::Value {
    serde_json::json!({"object":"page","data":[],"has_more":false,"next_page":null})
}

fn openai_empty_cost_page() -> serde_json::Value {
    serde_json::json!({"object":"page","data":[],"has_more":false,"next_page":null})
}

fn anthropic_empty_usage_page() -> serde_json::Value {
    serde_json::json!({"data":[],"has_more":false,"next_page":null})
}

fn anthropic_empty_cost_page() -> serde_json::Value {
    serde_json::json!({"data":[],"has_more":false,"next_page":null})
}

// ---------------------------------------------------------------------------
// OpenAI — success path
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_fetch_usage_success_path() {
    let server = MockServer::start().await;

    // One completions bucket with real data.
    let usage_body = serde_json::json!({
        "object": "page",
        "data": [{
            "start_time": 1_748_736_000i64,
            "end_time":   1_748_739_600i64,
            "results": [{
                "input_tokens": 1000,
                "output_tokens": 200,
                "num_model_requests": 3,
                "input_cached_tokens": 100,
                "model": "gpt-4o-2024-08-06"
            }]
        }],
        "has_more": false,
        "next_page": null
    });

    // The completions endpoint returns real data; all others return empty.
    Mock::given(method("GET"))
        .and(path("/v1/organization/usage/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(usage_body))
        .mount(&server)
        .await;

    // All remaining usage endpoints and the costs endpoint return empty pages.
    Mock::given(method("GET"))
        .and(path_regex("/v1/organization/usage/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(openai_empty_usage_page()),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1/organization/costs"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(openai_empty_cost_page()),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::with_base_url(&server.uri(), dummy_key());
    let records = provider.fetch_usage(time_range()).await.unwrap();

    let completions: Vec<_> = records
        .iter()
        .filter(|r| r.model == "gpt-4o-2024-08-06")
        .collect();
    assert_eq!(completions.len(), 1);
    let r = completions[0];
    assert_eq!(r.input_tokens, Some(1000));
    assert_eq!(r.output_tokens, Some(200));
    assert_eq!(r.cache_read_tokens, Some(100));
    assert_eq!(r.request_count, Some(3));
    assert_eq!(r.bucket_granularity, BucketGranularity::Hour);
}

// ---------------------------------------------------------------------------
// OpenAI — auth failure (401)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_fetch_usage_auth_failure() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path_regex("/v1/organization/usage/"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1/organization/costs"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    let provider = OpenAiProvider::with_base_url(&server.uri(), dummy_key());
    let err = provider.fetch_usage(time_range()).await.unwrap_err();
    assert!(
        matches!(err, ProviderError::AuthInvalid),
        "expected AuthInvalid, got: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// OpenAI — rate limit (429)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_fetch_usage_rate_limited() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path_regex("/v1/organization/usage/"))
        .respond_with(
            ResponseTemplate::new(429).insert_header("retry-after", "60"),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1/organization/costs"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&server)
        .await;

    let provider = OpenAiProvider::with_base_url(&server.uri(), dummy_key());
    let err = provider.fetch_usage(time_range()).await.unwrap_err();
    assert!(
        matches!(err, ProviderError::RateLimited { .. }),
        "expected RateLimited, got: {err:?}"
    );
    assert!(err.is_transient(), "rate limit should be classified as transient");
}

// ---------------------------------------------------------------------------
// OpenAI — malformed response (200 with empty object)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_fetch_usage_malformed_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path_regex("/v1/organization/usage/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1/organization/costs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;

    let provider = OpenAiProvider::with_base_url(&server.uri(), dummy_key());
    let err = provider.fetch_usage(time_range()).await.unwrap_err();
    assert!(
        matches!(err, ProviderError::MalformedResponse(_)),
        "expected MalformedResponse, got: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// OpenAI — cost success path
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_fetch_balance_success_path() {
    let server = MockServer::start().await;

    let cost_body = serde_json::json!({
        "object": "page",
        "data": [{
            "start_time": 1_748_736_000i64,
            "end_time":   1_748_822_400i64,
            "results": [
                {
                    "amount": { "value": 1.50, "currency": "usd" },
                    "line_item": "gpt-4o-2024-08-06, Input",
                    "project_id": null
                },
                {
                    "amount": { "value": 0.75, "currency": "usd" },
                    "line_item": "gpt-4o-2024-08-06, Output",
                    "project_id": null
                }
            ]
        }],
        "has_more": false,
        "next_page": null
    });

    Mock::given(method("GET"))
        .and(path("/v1/organization/costs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(cost_body))
        .mount(&server)
        .await;

    let provider = OpenAiProvider::with_base_url(&server.uri(), dummy_key());
    let balance = provider.fetch_balance().await.unwrap().unwrap();
    assert!((balance.amount_usd.unwrap() - 2.25).abs() < 1e-9);
}

// ---------------------------------------------------------------------------
// Anthropic — success path
// ---------------------------------------------------------------------------

#[tokio::test]
async fn anthropic_fetch_usage_success_path() {
    let server = MockServer::start().await;

    let usage_body = serde_json::json!({
        "data": [{
            "starting_at": "2026-05-31T16:00:00Z",
            "ending_at":   "2026-05-31T17:00:00Z",
            "results": [{
                "uncached_input_tokens": 2000,
                "cache_read_input_tokens": 500,
                "output_tokens": 400,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 100,
                    "ephemeral_1h_input_tokens": 50
                },
                "model": "claude-sonnet-4-6"
            }]
        }],
        "has_more": false,
        "next_page": null
    });

    // messages endpoint
    Mock::given(method("GET"))
        .and(path_regex("/v1/organizations/usage_report/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(usage_body))
        .mount(&server)
        .await;

    // costs endpoint
    Mock::given(method("GET"))
        .and(path("/v1/organizations/cost_report"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(anthropic_empty_cost_page()),
        )
        .mount(&server)
        .await;

    let provider = AnthropicProvider::with_base_url(&server.uri(), dummy_key());
    let records = provider.fetch_usage(time_range()).await.unwrap();

    // messages endpoint returns one record.
    assert_eq!(records.len(), 1);
    for r in &records {
        assert_eq!(r.model, "claude-sonnet-4-6");
        assert_eq!(r.input_tokens, Some(2000));
        assert_eq!(r.output_tokens, Some(400));
        assert_eq!(r.cache_read_tokens, Some(500));
        assert_eq!(r.cache_creation_tokens, Some(150)); // 100 + 50
        assert_eq!(r.bucket_granularity, BucketGranularity::Hour);
        assert!(r.cost_usd.is_none());
    }
}

// ---------------------------------------------------------------------------
// Anthropic — auth failure (401)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn anthropic_fetch_usage_auth_failure() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path_regex("/v1/organizations/"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    let provider = AnthropicProvider::with_base_url(&server.uri(), dummy_key());
    let err = provider.fetch_usage(time_range()).await.unwrap_err();
    assert!(
        matches!(err, ProviderError::AuthInvalid),
        "expected AuthInvalid, got: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// Anthropic — rate limit (429)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn anthropic_fetch_usage_rate_limited() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path_regex("/v1/organizations/"))
        .respond_with(
            ResponseTemplate::new(429).insert_header("retry-after", "30"),
        )
        .mount(&server)
        .await;

    let provider = AnthropicProvider::with_base_url(&server.uri(), dummy_key());
    let err = provider.fetch_usage(time_range()).await.unwrap_err();
    assert!(
        matches!(err, ProviderError::RateLimited { .. }),
        "expected RateLimited, got: {err:?}"
    );
    assert!(err.is_transient());
}

// ---------------------------------------------------------------------------
// Anthropic — malformed response (200 with empty object)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn anthropic_fetch_usage_malformed_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path_regex("/v1/organizations/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;

    let provider = AnthropicProvider::with_base_url(&server.uri(), dummy_key());
    let err = provider.fetch_usage(time_range()).await.unwrap_err();
    assert!(
        matches!(err, ProviderError::MalformedResponse(_)),
        "expected MalformedResponse, got: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// Anthropic — cost success path
// ---------------------------------------------------------------------------

#[tokio::test]
async fn anthropic_fetch_balance_success_path() {
    let server = MockServer::start().await;

    // usage endpoints return empty
    Mock::given(method("GET"))
        .and(path_regex("/v1/organizations/usage_report/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(anthropic_empty_usage_page()),
        )
        .mount(&server)
        .await;

    let cost_body = serde_json::json!({
        "data": [{
            "starting_at": "2026-05-01T00:00:00Z",
            "ending_at":   "2026-05-02T00:00:00Z",
            "results": [
                {
                    "amount": "1234", // cents
                    "currency": "USD",
                    "description": "claude-sonnet-4-6 input",
                    "model": "claude-sonnet-4-6",
                    "inference_geo": null,
                    "workspace_id": null
                }
            ]
        }],
        "has_more": false,
        "next_page": null
    });

    Mock::given(method("GET"))
        .and(path("/v1/organizations/cost_report"))
        .respond_with(ResponseTemplate::new(200).set_body_json(cost_body))
        .mount(&server)
        .await;

    let provider = AnthropicProvider::with_base_url(&server.uri(), dummy_key());
    let balance = provider.fetch_balance().await.unwrap().unwrap();
    assert!((balance.amount_usd.unwrap() - 12.34).abs() < 1e-9);
}

// ---------------------------------------------------------------------------
// Anthropic — key validation
// ---------------------------------------------------------------------------

const ADMIN_KEY: &str = "sk-ant-admin01-fake-key-for-tests";
const REGULAR_KEY: &str = "sk-ant-api03-fake-key-for-tests";
const OTHER_KEY: &str = "fake-key-for-tests";

/// Validates `key` against a server that answers with `status` and `body`.
async fn validate_anthropic(
    key: &'static str,
    status: u16,
    body: &str,
) -> Result<KeyValidation, ProviderError> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/organizations/usage_report/messages"))
        .and(header("x-api-key", key))
        .respond_with(ResponseTemplate::new(status).set_body_string(body))
        .expect(1) // Anthropic is always asked, whatever the key looks like.
        .mount(&server)
        .await;
    AnthropicProvider::with_base_url(&server.uri(), move || Ok(Zeroizing::new(key.to_string())))
        .validate_credential()
        .await
}

fn hint(result: Result<KeyValidation, ProviderError>) -> String {
    match result {
        Ok(KeyValidation::InsufficientPermission { hint }) => {
            assert!(!hint.contains("fake-key"), "a hint must not contain the key");
            assert!(!hint.contains("  "), "stray spaces: {hint}");
            hint
        }
        other => panic!("expected InsufficientPermission, got: {other:?}"),
    }
}

const ORGANIZATION_BODY: &str = r#"{"error":{"message":"No Organization access"}}"#;

#[tokio::test]
async fn anthropic_validation_lets_anthropic_decide_whatever_the_prefix() {
    for key in [ADMIN_KEY, REGULAR_KEY, OTHER_KEY] {
        let result = validate_anthropic(key, 200, "{}").await;
        assert!(matches!(result, Ok(KeyValidation::Valid)), "{result:?}");
    }
}

#[tokio::test]
async fn anthropic_validation_names_the_key_type_when_a_non_admin_key_is_rejected() {
    for key in [REGULAR_KEY, OTHER_KEY] {
        for status in [401, 403] {
            for body in ["", ORGANIZATION_BODY] {
                let hint = hint(validate_anthropic(key, status, body).await);
                assert_eq!(
                    hint,
                    "Anthropic refused this key for usage data. It may be a valid key for calling \
                     Claude, but Anthropic only lets an Admin API key (it starts with \
                     sk-ant-admin) read usage and cost. An admin of a Claude Console organization \
                     creates one under Settings → Admin keys; no Enterprise plan is needed. An \
                     individual account has to set up an organization first, under Settings → \
                     Organization."
                );
            }
        }
    }
}

#[tokio::test]
async fn anthropic_validation_of_a_rejected_admin_key() {
    let organization = hint(validate_anthropic(ADMIN_KEY, 401, ORGANIZATION_BODY).await);
    assert!(
        organization.starts_with("Anthropic did not accept this key for organization usage data. "),
        "{organization}"
    );
    assert!(organization.contains("only for Claude Console organizations"), "{organization}");
    assert!(!organization.to_lowercase().contains("personal"), "{organization}");

    let plain = validate_anthropic(ADMIN_KEY, 401, "invalid x-api-key").await;
    assert!(
        matches!(plain, Ok(KeyValidation::Invalid { reason: InvalidReason::NotAccepted })),
        "{plain:?}"
    );

    let forbidden = hint(validate_anthropic(ADMIN_KEY, 403, "").await);
    assert!(forbidden.starts_with("This key lacks permission"), "{forbidden}");
    assert!(forbidden.contains("Claude Console under Settings → Admin keys"), "{forbidden}");
}

#[tokio::test]
async fn anthropic_validation_other_statuses_are_errors_not_verdicts() {
    for key in [ADMIN_KEY, REGULAR_KEY] {
        let limited = validate_anthropic(key, 429, "").await;
        assert!(matches!(limited, Err(ProviderError::RateLimited { .. })), "{limited:?}");
        let down = validate_anthropic(key, 500, "").await;
        assert!(matches!(down, Err(ProviderError::ServerError { status: 500 })), "{down:?}");
    }
}
