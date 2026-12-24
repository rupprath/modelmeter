//! Cost-summing invariant, exercised through the real provider adapters and
//! the real `crud::upsert_usage_records` write path.
//!
//! Both OpenAI's costs endpoint and Anthropic's cost report return several
//! line items per model per day. After any number of syncs of the same window
//! the stored cost for a (model, day) must equal the sum of every line item
//! the API reported for it — never just the last one written, and never a
//! multiple of the true figure after a re-sync.
//!
//! Each test starts a local wiremock server and points the provider at it via
//! `with_base_url`, so no real network calls are made.

use std::sync::Arc;
use std::time::Duration;

use modelmeter_core::config::AppConfig;
use modelmeter_core::crud;
use modelmeter_core::db::Database;
use modelmeter_core::providers::{
    anthropic::AnthropicProvider, openai::OpenAiProvider, BucketGranularity, CostSource,
    KeyHintProbe, Provider, TimeRange, UsageRecord,
};
use modelmeter_core::secrets::SecretStore;
use modelmeter_core::sync::{ProviderFactory, ProviderSyncComplete, SyncCoordinator};
use modelmeter_core::Zeroizing;
use wiremock::{
    matchers::{method, path, path_regex},
    Mock, MockServer, ResponseTemplate,
};

// 2025-06-01T00:00:00Z .. 2025-06-02T00:00:00Z
const DAY_START: i64 = 1_748_736_000;
const DAY_END: i64 = 1_748_822_400;

fn dummy_key() -> impl Fn() -> anyhow::Result<Zeroizing<String>> + Send + Sync + 'static {
    || Ok(Zeroizing::new("sk-test-key".to_string()))
}

fn range() -> TimeRange {
    TimeRange::new(DAY_START, DAY_END)
}

fn new_provider(db: &Database, provider_type: &str) -> i64 {
    db.with_conn(|c| {
        crud::create_provider(
            c,
            &crud::NewProvider {
                provider_type,
                display_name: provider_type,
                account_label: None,
                keystore_account: Some(provider_type),
                key_hint: None,
                created_at: 1_000,
            },
        )
    })
    .unwrap()
}

/// Stamps the sync-engine fields and writes the batch, exactly as
/// `SyncCoordinator::do_provider_sync` does.
fn write(db: &Database, provider_id: i64, mut records: Vec<UsageRecord>, fetched_at: i64) {
    for r in &mut records {
        r.provider_id = provider_id;
        r.fetched_at = fetched_at;
    }
    db.with_transaction(|tx| {
        crud::upsert_usage_records(tx, &records)?;
        Ok(())
    })
    .unwrap();
}

/// (model, cost, input_tokens, request_count) for every stored row of a
/// provider at the given granularity, ordered by model.
fn stored_rows(
    db: &Database,
    provider_id: i64,
    granularity: &str,
) -> Vec<(String, Option<f64>, Option<i64>, Option<i64>)> {
    db.with_conn(|c| {
        let mut stmt = c.prepare(
            "SELECT model, cost_usd, input_tokens, request_count
             FROM usage_records
             WHERE provider_id = ?1 AND bucket_granularity = ?2
             ORDER BY model",
        )?;
        let rows = stmt
            .query_map(rusqlite_params(provider_id, granularity), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    })
    .unwrap()
}

fn rusqlite_params(provider_id: i64, granularity: &str) -> (i64, String) {
    (provider_id, granularity.to_string())
}

fn total_cost(db: &Database, provider_id: i64) -> f64 {
    db.with_conn(|c| crud::get_usage_summary(c, provider_id, 0, i64::MAX))
        .unwrap()
        .total_cost_usd
}

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

// ---------------------------------------------------------------------------
// OpenAI
// ---------------------------------------------------------------------------

fn openai_cost_body() -> serde_json::Value {
    serde_json::json!({
        "object": "page",
        "data": [{
            "start_time": DAY_START,
            "end_time":   DAY_END,
            "results": [
                { "amount": { "value": 1.50, "currency": "usd" },
                  "line_item": "gpt-4o-2024-08-06, Input", "project_id": null },
                { "amount": { "value": 0.75, "currency": "usd" },
                  "line_item": "gpt-4o-2024-08-06, Output", "project_id": null },
                { "amount": { "value": 0.25, "currency": "usd" },
                  "line_item": "gpt-4o-2024-08-06, Cached Input", "project_id": null },
                { "amount": { "value": 0.10, "currency": "usd" },
                  "line_item": "gpt-4o-mini-2024-07-18, Input", "project_id": null },
                { "amount": { "value": 0.40, "currency": "usd" },
                  "line_item": "web search tool calls", "project_id": null },
                { "amount": { "value": 0.03, "currency": "usd" },
                  "line_item": "code interpreter", "project_id": null }
            ]
        }],
        "has_more": false,
        "next_page": null
    })
}

fn openai_usage_body() -> serde_json::Value {
    serde_json::json!({
        "object": "page",
        "data": [{
            "start_time": DAY_START,
            "end_time":   DAY_START + 3600,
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
    })
}

async fn openai_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/organization/usage/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(openai_usage_body()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("/v1/organization/usage/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object":"page","data":[],"has_more":false,"next_page":null
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/organization/costs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(openai_cost_body()))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn openai_stored_cost_is_sum_of_line_items_across_resyncs() {
    let server = openai_server().await;
    let provider = OpenAiProvider::with_base_url(&server.uri(), dummy_key());

    let db = Database::open_in_memory().unwrap();
    let pid = new_provider(&db, "openai");

    // Sync the same window three times.
    for pass in 0..3 {
        let records = provider.fetch_usage(range()).await.unwrap();
        write(&db, pid, records, 2_000 + pass);

        let day = stored_rows(&db, pid, "day");
        let cost_of = |model: &str| {
            day.iter()
                .find(|r| r.0 == model)
                .unwrap_or_else(|| panic!("pass {pass}: no stored cost row for '{model}': {day:?}"))
                .1
                .unwrap()
        };

        // Three line items for gpt-4o must be summed, not overwritten.
        assert!(
            approx(cost_of("gpt-4o-2024-08-06"), 2.50),
            "pass {pass}: gpt-4o cost should be 1.50 + 0.75 + 0.25 = 2.50, got {}",
            cost_of("gpt-4o-2024-08-06"),
        );
        assert!(approx(cost_of("gpt-4o-mini-2024-07-18"), 0.10));

        // Line items that belong to no model get their own readable rows.
        assert!(approx(cost_of("web search tool calls"), 0.40));
        assert!(approx(cost_of("code interpreter"), 0.03));
        assert!(
            day.iter().all(|r| !r.0.is_empty()),
            "pass {pass}: no cost row may be stored under an empty model: {day:?}"
        );

        // The provider total is the sum of every line item — no undercount,
        // and no double count after a re-sync.
        assert!(
            approx(total_cost(&db, pid), 3.03),
            "pass {pass}: total should be 3.03, got {}",
            total_cost(&db, pid),
        );

        // Token/request fields written by the usage endpoint are intact.
        let hour = stored_rows(&db, pid, "hour");
        let tokens = hour.iter().find(|r| r.0 == "gpt-4o-2024-08-06").unwrap();
        assert_eq!(tokens.2, Some(1000));
        assert_eq!(tokens.3, Some(3));
    }
}

// ---------------------------------------------------------------------------
// Anthropic
// ---------------------------------------------------------------------------

/// Amounts are in cents, as Anthropic reports them.
fn anthropic_cost_body() -> serde_json::Value {
    serde_json::json!({
        "data": [{
            "starting_at": "2025-06-01T00:00:00Z",
            "ending_at":   "2025-06-02T00:00:00Z",
            "results": [
                { "amount": "400.00", "currency": "USD", "cost_type": "tokens",
                  "description": "Claude Sonnet 4.6 Usage - Input Tokens",
                  "model": "claude-sonnet-4-6", "inference_geo": null, "workspace_id": null },
                { "amount": "650.00", "currency": "USD", "cost_type": "tokens",
                  "description": "Claude Sonnet 4.6 Usage - Output Tokens",
                  "model": "claude-sonnet-4-6", "inference_geo": null, "workspace_id": null },
                { "amount": "50.00", "currency": "USD", "cost_type": "tokens",
                  "description": "Claude Sonnet 4.6 Usage - Cache Read Input Tokens",
                  "model": "claude-sonnet-4-6", "inference_geo": null, "workspace_id": null },
                { "amount": "125.00", "currency": "USD", "cost_type": "tokens",
                  "description": "Claude Haiku 4.5 Usage - Output Tokens",
                  "model": "claude-haiku-4-5", "inference_geo": null, "workspace_id": null },
                { "amount": "30.00", "currency": "USD", "cost_type": "web_search",
                  "description": "Web Search Usage",
                  "model": null, "inference_geo": null, "workspace_id": null },
                { "amount": "5.00", "currency": "USD", "cost_type": "code_execution",
                  "description": "Code Execution Usage",
                  "model": null, "inference_geo": null, "workspace_id": null }
            ]
        }],
        "has_more": false,
        "next_page": null
    })
}

fn anthropic_usage_body() -> serde_json::Value {
    serde_json::json!({
        "data": [{
            "starting_at": "2025-06-01T00:00:00Z",
            "ending_at":   "2025-06-01T01:00:00Z",
            "results": [{
                "uncached_input_tokens": 2000,
                "cache_read_input_tokens": 500,
                "output_tokens": 400,
                "model": "claude-sonnet-4-6"
            }]
        }],
        "has_more": false,
        "next_page": null
    })
}

#[tokio::test]
async fn anthropic_stored_cost_is_sum_of_descriptions_across_resyncs() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex("/v1/organizations/usage_report/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(anthropic_usage_body()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/organizations/cost_report"))
        .respond_with(ResponseTemplate::new(200).set_body_json(anthropic_cost_body()))
        .mount(&server)
        .await;

    let provider = AnthropicProvider::with_base_url(&server.uri(), dummy_key());
    let db = Database::open_in_memory().unwrap();
    let pid = new_provider(&db, "anthropic");

    for pass in 0..3 {
        let records = provider.fetch_usage(range()).await.unwrap();
        write(&db, pid, records, 2_000 + pass);

        let day = stored_rows(&db, pid, "day");
        let cost_of = |model: &str| {
            day.iter()
                .find(|r| r.0 == model)
                .unwrap_or_else(|| panic!("pass {pass}: no stored cost row for '{model}': {day:?}"))
                .1
                .unwrap()
        };

        assert!(
            approx(cost_of("claude-sonnet-4-6"), 11.00),
            "pass {pass}: sonnet cost should be 4.00 + 6.50 + 0.50 = 11.00, got {}",
            cost_of("claude-sonnet-4-6"),
        );
        assert!(approx(cost_of("claude-haiku-4-5"), 1.25));
        assert!(approx(cost_of("Web search"), 0.30));
        assert!(approx(cost_of("Code execution"), 0.05));
        assert!(day.iter().all(|r| !r.0.is_empty()));

        assert!(
            approx(total_cost(&db, pid), 12.60),
            "pass {pass}: total should be 12.60, got {}",
            total_cost(&db, pid),
        );

        let hour = stored_rows(&db, pid, "hour");
        let tokens = hour.iter().find(|r| r.0 == "claude-sonnet-4-6").unwrap();
        assert_eq!(tokens.2, Some(2000));
    }
}

// ---------------------------------------------------------------------------
// Upgrade repair, end to end through the sync engine
// ---------------------------------------------------------------------------

fn legacy_cost_row(provider_id: i64, model: &str, cost: f64) -> UsageRecord {
    UsageRecord {
        id: 0,
        provider_id,
        provider: "openai".to_string(),
        model: model.to_string(),
        bucket_start: DAY_START,
        bucket_end: DAY_END,
        bucket_granularity: BucketGranularity::Day,
        input_tokens: None,
        output_tokens: None,
        cache_creation_tokens: None,
        cache_read_tokens: None,
        request_count: None,
        cost_usd: Some(cost),
        cost_source: CostSource::Reported,
        provider_metadata: None,
        fetched_at: 1,
    }
}

async fn next_event(
    events: &mut tokio::sync::broadcast::Receiver<ProviderSyncComplete>,
) -> ProviderSyncComplete {
    tokio::time::timeout(Duration::from_secs(30), events.recv())
        .await
        .expect("timed out waiting for the sync to complete")
        .expect("event channel closed")
}

/// The `start_time` of every request the mock received for `/v1/organization/costs`.
async fn cost_request_starts(server: &MockServer) -> Vec<i64> {
    server
        .received_requests()
        .await
        .expect("request recording is on")
        .iter()
        .filter(|r| r.url.path() == "/v1/organization/costs")
        .map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "start_time")
                .expect("costs request has start_time")
                .1
                .parse()
                .unwrap()
        })
        .collect()
}

/// A database upgraded from a build with the overwrite bug holds undercounted
/// cost rows, with every non-model line item collapsed under the model `""`.
/// Migration 10 marks such providers with `cost_backfill_from`. This runs the
/// real coordinator and the real OpenAI adapter against that state and checks
/// that the next sync asks the cost endpoint for the whole marked window,
/// replaces the stored rows with correct sums, and clears the marker — and
/// that a further sync changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upgrade_backfill_refetches_and_repairs_stored_cost_history() {
    let server = openai_server().await;
    let db = Database::open_in_memory().unwrap();
    let pid = new_provider(&db, "openai");

    let now = modelmeter_core::providers::unix_now();
    db.with_transaction(|tx| {
        crud::upsert_usage_records(
            tx,
            &[
                // What the bug left: the last line item written for each key.
                legacy_cost_row(pid, "gpt-4o-2024-08-06", 0.25),
                legacy_cost_row(pid, "gpt-4o-mini-2024-07-18", 0.10),
                legacy_cost_row(pid, "", 0.03),
            ],
        )?;
        // The provider synced fine minutes ago, so a normal sync would only
        // look back a week — nowhere near this day.
        crud::record_sync_success(tx, pid, now - 900)?;
        tx.execute(
            "UPDATE providers SET cost_backfill_from = ?1 WHERE id = ?2",
            [DAY_START, pid],
        )?;
        Ok(())
    })
    .unwrap();
    assert!(approx(total_cost(&db, pid), 0.38), "starting point is the undercount");

    let uri = server.uri();
    let factory: ProviderFactory = Arc::new(move |_row, _secrets| {
        let provider: Box<dyn Provider> = Box::new(OpenAiProvider::with_base_url(&uri, dummy_key()));
        Ok((provider, KeyHintProbe::default()))
    });
    // Retention far beyond the fixture's 2025 dates so pruning leaves it alone.
    let mut cfg = AppConfig::default();
    cfg.retention.max_days = 36_500;
    let (coord, mut events) =
        SyncCoordinator::with_provider_factory(db.clone(), SecretStore::in_memory(), cfg, factory);

    // Registering the provider starts its sync.
    coord.on_provider_added(pid).await;
    let evt = next_event(&mut events).await;
    assert_eq!(evt.status, "succeeded", "{:?}", evt.reason);

    // 1. The cost endpoint was asked for the whole marked window. (It is
    //    also asked for the month to date, by the balance fetch.)
    let starts = cost_request_starts(&server).await;
    assert_eq!(
        starts.iter().filter(|&&s| s == DAY_START).count(),
        1,
        "one cost request reaching back to the marker: {starts:?}"
    );

    // 2. Stored history now matches what the API reports.
    let day = stored_rows(&db, pid, "day");
    let cost_of = |model: &str| day.iter().find(|r| r.0 == model).map(|r| r.1.unwrap());
    assert!(approx(cost_of("gpt-4o-2024-08-06").unwrap(), 2.50), "{day:?}");
    assert!(approx(cost_of("gpt-4o-mini-2024-07-18").unwrap(), 0.10), "{day:?}");
    assert!(approx(cost_of("web search tool calls").unwrap(), 0.40), "{day:?}");
    assert!(approx(cost_of("code interpreter").unwrap(), 0.03), "{day:?}");
    assert_eq!(cost_of(""), None, "the collapsed \"\" row is gone: {day:?}");
    assert!(approx(total_cost(&db, pid), 3.03), "got {}", total_cost(&db, pid));

    // 3. The marker is cleared: the repair runs once.
    let row = db.with_conn(|c| crud::get_provider(c, pid)).unwrap().unwrap();
    assert_eq!(row.cost_backfill_from, None);
    assert_eq!(row.last_sync_status, "ok");

    // 4. The next sync uses the normal look-back and changes nothing.
    coord.trigger_provider(pid).await.unwrap();
    let evt = next_event(&mut events).await;
    assert_eq!(evt.status, "succeeded", "{:?}", evt.reason);
    let later = &cost_request_starts(&server).await[starts.len()..];
    assert!(!later.is_empty(), "the second sync also asks for cost");
    assert!(
        later.iter().all(|&s| s > now - 40 * 86_400),
        "normal windows only (7-day look-back, month to date), no second backfill: {later:?}"
    );
    assert!(
        later.contains(&modelmeter_core::providers::floor_to_day(now - 7 * 86_400))
            || later.contains(&modelmeter_core::providers::floor_to_day(now + 60 - 7 * 86_400)),
        "the 7-day cost look-back is requested: {later:?}"
    );
    assert!(approx(total_cost(&db, pid), 3.03), "got {}", total_cost(&db, pid));
}

// ---------------------------------------------------------------------------
// Upgrade repair when the cost endpoint does not answer the large request
// ---------------------------------------------------------------------------

const DAY: i64 = 86_400;

/// What the cost endpoint does with a request that reaches back more than a
/// week. Shorter requests are answered normally, except with `NoAccess`.
#[derive(Clone, Copy, Debug)]
enum LongRequest {
    /// HTTP 400.
    Refused,
    /// 200 with a body that cannot be read.
    Garbled,
    /// HTTP 401 / 403 / 404, whatever the period.
    NoAccess(u16),
}

fn query_time(req: &wiremock::Request, name: &str) -> i64 {
    let value = req.url.query_pairs().find(|(k, _)| k == name).expect("has a start").1.into_owned();
    value.parse().unwrap_or_else(|_| {
        let date: chrono::NaiveDate = value.parse().expect("a date");
        date.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp()
    })
}

/// A provider whose usage endpoints work. `recent` is a day within the last
/// week that costs $5.
async fn server_with_cost_endpoint(provider: &str, long: LongRequest, recent: i64) -> MockServer {
    let date = |ts: i64| {
        chrono::DateTime::from_timestamp(ts, 0).unwrap().format("%Y-%m-%dT%H:%M:%SZ").to_string()
    };
    let (usage, costs, start_name, no_usage, cost_body) = match provider {
        "openai" => (
            "/v1/organization/usage/",
            "/v1/organization/costs",
            "start_time",
            serde_json::json!({"object":"page","data":[],"has_more":false,"next_page":null}),
            serde_json::json!({"object":"page","has_more":false,"next_page":null,"data":[{
                "start_time": recent, "end_time": recent + DAY,
                "results":[{"amount":{"value":5.0,"currency":"usd"},"line_item":"m, Input","project_id":null}]
            }]}),
        ),
        _ => (
            "/v1/organizations/usage_report/",
            "/v1/organizations/cost_report",
            "starting_at",
            serde_json::json!({"data":[],"has_more":false,"next_page":null}),
            serde_json::json!({"has_more":false,"next_page":null,"data":[{
                "starting_at": date(recent), "ending_at": date(recent + DAY),
                "results":[{"amount":"500.0","currency":"USD","description":"d","model":"m",
                            "inference_geo":null,"workspace_id":null}]
            }]}),
        ),
    };
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(usage))
        .respond_with(ResponseTemplate::new(200).set_body_json(no_usage))
        .mount(&server)
        .await;
    let long_after = modelmeter_core::providers::unix_now() - 9 * DAY;
    Mock::given(method("GET"))
        .and(path(costs))
        .respond_with(move |req: &wiremock::Request| match long {
            LongRequest::NoAccess(status) => ResponseTemplate::new(status),
            _ if query_time(req, start_name) >= long_after => {
                ResponseTemplate::new(200).set_body_json(&cost_body)
            }
            LongRequest::Refused => ResponseTemplate::new(400).set_body_string("too large"),
            LongRequest::Garbled => ResponseTemplate::new(200).set_body_string("{\"data\": 1}"),
        })
        .mount(&server)
        .await;
    server
}

/// Usage succeeds and the cost endpoint does not answer the re-fetch: current
/// cost must still arrive, and the marker must stay unless the key simply may
/// not read cost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_cost_refetch_is_not_mistaken_for_a_repair() {
    let now = modelmeter_core::providers::unix_now();
    let recent = modelmeter_core::providers::floor_to_day(now - 3 * DAY);
    let old = modelmeter_core::providers::floor_to_day(now - 25 * DAY);

    for provider_type in ["openai", "anthropic"] {
        for long in [
            LongRequest::Refused,
            LongRequest::Garbled,
            LongRequest::NoAccess(401),
            LongRequest::NoAccess(403),
            LongRequest::NoAccess(404),
        ] {
            let case = format!("{provider_type}, {long:?}");
            let server = server_with_cost_endpoint(provider_type, long, recent).await;
            let db = Database::open_in_memory().unwrap();
            let pid = new_provider(&db, provider_type);
            db.with_transaction(|tx| {
                crud::record_sync_success(tx, pid, now - 900)?;
                crud::record_cost_backfill(tx, pid, Some(old), 0)
            })
            .unwrap();

            let uri = server.uri();
            let factory: ProviderFactory = Arc::new(move |row, _secrets| {
                let provider: Box<dyn Provider> = match row.provider_type.as_str() {
                    "openai" => Box::new(OpenAiProvider::with_base_url(&uri, dummy_key())),
                    _ => Box::new(AnthropicProvider::with_base_url(&uri, dummy_key())),
                };
                Ok((provider, KeyHintProbe::default()))
            });
            let (coord, mut events) = SyncCoordinator::with_provider_factory(
                db.clone(),
                SecretStore::in_memory(),
                AppConfig::default(),
                factory,
            );
            coord.on_provider_added(pid).await;
            let evt = next_event(&mut events).await;
            assert_eq!(evt.status, "succeeded", "{case}: {:?}", evt.reason);

            let row = db.with_conn(|c| crud::get_provider(c, pid)).unwrap().unwrap();
            if let LongRequest::NoAccess(_) = long {
                assert_eq!(row.cost_backfill_from, None, "{case}: nothing to repair");
                assert_eq!(total_cost(&db, pid), 0.0, "{case}");
            } else {
                assert_eq!(row.cost_backfill_from, Some(old), "{case}: still to do");
                assert!(row.cost_backfill_tried_at.is_some(), "{case}");
                assert!(approx(total_cost(&db, pid), 5.0), "{case}: current cost arrives");
            }
        }
    }
}
