use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use serde_json::json;

use super::fake::{account, signed_out, usage, Call, FakeClaude};
use super::folders::fixtures::TempPlaces;
use super::report::fixtures::{limit, ran_as_prompt, run, run_with};
use super::report::{parse_usage, UsageAnswer};
use super::*;
use crate::alerts::{evaluate, AlertData};
use crate::config::AppConfig;
use crate::crud::NewProvider;
use crate::manage;
use crate::providers::ProviderRow;
use crate::secrets::SecretStore;
use crate::sync::{SyncCoordinator, SyncTriggerError};

/// 2026-12-20 12:00 UTC.
const NOW: i64 = 1_797_768_000;
const RESET: &str = "2026-12-27T15:00:00+00:00";
const RESET_TS: i64 = 1_798_383_600;
const LOGIN_END: i64 = 1_799_582_400;
const MINUTE: i64 = 60;

struct Env {
    temp: TempPlaces,
    db: Database,
    claude: Arc<FakeClaude>,
    now: Arc<AtomicI64>,
    subs: Subscriptions,
}

fn env() -> Env {
    let temp = TempPlaces::new();
    let db = Database::open_in_memory().unwrap();
    let claude = Arc::new(FakeClaude::new());
    let now = Arc::new(AtomicI64::new(NOW));
    let clock = Arc::clone(&now);
    let subs = Subscriptions::with_parts(db.clone(), claude.clone(), temp.places.clone(), move || {
        Clock { now: clock.load(Ordering::SeqCst), utc_offset_secs: 0 }
    });
    Env { temp, db, claude, now, subs }
}

impl Env {
    /// Adds a subscription without starting a check.
    fn add(&self, name: &str, folder: Option<&Path>) -> i64 {
        self.try_add(name, folder).unwrap()
    }

    fn try_add(&self, name: &str, folder: Option<&Path>) -> Result<i64> {
        self.db.with_transaction(|tx| {
            let new = NewProvider {
                provider_type: store::PROVIDER_TYPE,
                display_name: name,
                account_label: None,
                keystore_account: None,
                key_hint: None,
                created_at: NOW,
            };
            let id = crud::create_provider(tx, &new)?;
            store::insert(tx, id, folder)?;
            Ok(id)
        })
    }

    /// Adds one with a folder that exists and is signed in to `email`.
    fn add_signed_in(&self, name: &str, email: &str) -> (i64, PathBuf) {
        let folder = self.temp.root.join(name);
        create_folder(&folder).unwrap();
        self.claude.sign_in(Some(&folder), account(email));
        (self.add(name, Some(&folder)), folder)
    }

    fn wait(&self, seconds: i64) {
        self.now.fetch_add(seconds, Ordering::SeqCst);
    }

    fn answer(&self, answer: UsageAnswer) {
        self.claude.script().usage = Ok(answer);
    }

    fn view(&self, id: i64) -> Subscription {
        self.subs.list(false).unwrap().into_iter().find(|s| s.id == id).unwrap()
    }

    fn row(&self, id: i64) -> ProviderRow {
        self.db.with_conn(|c| crud::get_provider(c, id)).unwrap().unwrap()
    }

    async fn failure(&self, id: i64) -> SyncFailure {
        match self.subs.check(id).await {
            CheckOutcome::Failed(f) => f,
            other => panic!("expected a failure, got {other:?}"),
        }
    }
}

/// No usage report, and no sign that a prompt ran.
fn no_report() -> UsageAnswer {
    parse_usage(&run(None, json!({ "local_command": "usage", "num_turns": 0, "total_cost_usd": 0 })))
}

// ---------------------------------------------------------------------------
// A check that works
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_check_stores_the_reading_and_who_is_signed_in() {
    let env = env();
    let id = env.add("Personal", None);
    let before = env.view(id);
    assert_eq!((&before.reading, &before.last_check), (&None, &None));
    assert_eq!(before.sign_in.state, SignInState::Unknown);
    assert_eq!((before.next_check_at, before.refresh_available_at), (Some(NOW), None));

    env.answer(parse_usage(&run_with(json!({
        "limits": [
            limit("session", 86.0, "2026-12-20T14:00:00Z", None),
            limit("weekly_all", 47.0, RESET, None),
            limit("weekly_scoped", 68.0, RESET, Some("Opus")),
        ],
        "extra_usage": { "is_enabled": true, "monthly_limit": 5000, "used_credits": 1840,
                         "utilization": null, "currency": "USD" }
    }))));
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    assert_eq!(
        env.claude.take_calls(),
        [Call::Version, Call::Status(None), Call::Usage(None)],
        "the default sign-in is asked for without a folder"
    );

    let s = env.view(id);
    assert!(s.is_default && !s.checking);
    assert_eq!(s.folder, text(&env.temp.places.home.join(".claude")));
    assert_eq!(s.sign_in.state, SignInState::SignedIn);
    assert_eq!(s.sign_in.email.as_deref(), Some("someone@example.com"));
    assert_eq!(s.sign_in.plan_label.as_deref(), Some("Max 20x"));
    assert_eq!(s.sign_in.expires_at, Some(LOGIN_END));
    let reading = s.reading.unwrap();
    assert_eq!(reading.taken_at, NOW);
    let shown: Vec<_> =
        reading.limits.iter().map(|l| (l.key.as_str(), l.label.as_str(), l.percent_used)).collect();
    assert_eq!(
        shown,
        [
            ("session", "5-hour session", 86.0),
            ("weekly", "7-day, all models", 47.0),
            ("weekly_scoped:opus", "7-day, Opus", 68.0),
        ]
    );
    assert_eq!(reading.limits[1].resets_at, Some(RESET_TS));
    assert_eq!(reading.limits[2].scope.as_deref(), Some("Opus"));
    assert_eq!(reading.extra_usage.unwrap().used_credits, Some(1840.0));
    let check = s.last_check.unwrap();
    assert!(check.succeeded && check.error_message.is_none());
    assert_eq!(s.refresh_available_at, Some(NOW + 5 * MINUTE));
    assert_eq!(s.next_check_at, Some(NOW + 5 * MINUTE));

    // A limit that is no longer reported goes away; a missing one is not 0%.
    env.wait(5 * MINUTE);
    env.answer(usage(48.0));
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    let reading = env.view(id).reading.unwrap();
    assert_eq!(reading.limits.len(), 1);
    assert_eq!((reading.limits[0].percent_used, &reading.extra_usage), (48.0, &None));
}

#[tokio::test]
async fn a_folder_is_passed_on_and_each_subscription_has_its_own_reading() {
    let env = env();
    let personal = env.add("Personal", None);
    let (work, folder) = env.add_signed_in("Work", "work@example.com");
    env.subs.check(personal).await;
    env.claude.take_calls();

    env.answer(usage(71.0));
    assert_eq!(env.subs.check(work).await, CheckOutcome::Ok);
    assert_eq!(
        env.claude.take_calls(),
        [Call::Status(Some(folder.clone())), Call::Usage(Some(folder))],
        "the version is not asked for again"
    );
    let percent = |id| env.view(id).reading.unwrap().limits[0].percent_used;
    assert_eq!((percent(personal), percent(work)), (28.0, 71.0));
    assert!(env.view(work).same_account_as.is_empty());
}

#[test]
fn two_limits_with_the_same_name_are_both_kept() {
    let env = env();
    let id = env.add("Personal", None);
    let twice = json!({ "limits": [limit("burst", 1.0, RESET, None), limit("burst", 2.0, RESET, None)] });
    let UsageOutcome::Report(report) = parse_usage(&run_with(twice)).outcome else { panic!() };
    env.db.with_transaction(|tx| store::save_reading(tx, id, &report, None, NOW)).unwrap();
    let limits = env.view(id).reading.unwrap().limits;
    let found: Vec<_> = limits.iter().map(|l| (l.key.as_str(), l.percent_used)).collect();
    assert_eq!(found, [("other:burst", 1.0), ("other:burst#2", 2.0)]);
}

// ---------------------------------------------------------------------------
// Five minutes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_is_asked_for_at_most_every_five_minutes() {
    let env = env();
    let id = env.add("Personal", None);
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    env.claude.take_calls();

    env.wait(5 * MINUTE - 1);
    assert_eq!(env.subs.check(id).await, CheckOutcome::NotDue);
    assert_eq!(env.claude.take_calls(), [], "nothing is run");
    env.wait(1);
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    assert_eq!(env.claude.take_calls(), [Call::Usage(None)]);

    // A request that failed counts as well.
    env.wait(5 * MINUTE);
    env.claude.script().usage = Err(CliError::TimedOut);
    env.failure(id).await;
    assert_eq!(env.subs.check(id).await, CheckOutcome::NotDue);

    // The clock was set back: do not wait for hours.
    env.wait(-3600);
    env.claude.script().usage = Ok(usage(1.0));
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
}

#[tokio::test]
async fn a_check_that_never_asked_for_usage_can_be_repeated_by_the_user() {
    let env = env();
    let id = env.add("Personal", None);
    env.claude.script().located = Err(CliError::NotFound);
    env.failure(id).await;
    let s = env.view(id);
    assert_eq!(s.refresh_available_at, None);
    assert_eq!(s.next_check_at, Some(NOW + 5 * MINUTE), "but not by itself");
    assert_eq!(env.subs.next_due().await, None);
    env.claude.script().located =
        Ok(ProgramFile { path: "/bin/claude".into(), size: 1, modified: None });
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
}

#[tokio::test]
async fn the_longest_waiting_subscription_is_next() {
    let env = env();
    let a = env.add("A", None);
    let (b, _) = env.add_signed_in("B", "b@example.com");
    assert_eq!(env.subs.next_due().await, Some(a));
    env.subs.check(a).await;
    env.wait(20);
    assert_eq!(env.subs.next_due().await, Some(b));
    env.subs.check(b).await;
    assert_eq!(env.subs.next_due().await, None);

    env.wait(5 * MINUTE - 1);
    assert_eq!(env.subs.next_due().await, Some(a));
    // A paused subscription is never due, and a check leaves it alone.
    let pause = crud::ProviderUpdate { sync_paused: Some(true), ..Default::default() };
    env.db.with_conn(|c| crud::update_provider(c, a, &pause)).unwrap();
    assert_eq!(env.subs.next_due().await, None);
    assert_eq!(env.subs.check(a).await, CheckOutcome::Paused);
    assert_eq!(env.view(a).next_check_at, None);
    env.wait(1);
    assert_eq!(env.subs.next_due().await, Some(b));
    assert!(env.subs.list(true).unwrap().iter().all(|s| s.next_check_at.is_none()));
}

#[tokio::test]
async fn the_sign_in_is_checked_at_start_and_every_few_hours() {
    let env = env();
    let id = env.add("Personal", None);
    env.subs.check(id).await;
    env.claude.take_calls();

    let mut status_after = Vec::new();
    for round in 1..=60 {
        env.wait(5 * MINUTE);
        env.subs.check(id).await;
        if env.claude.take_calls().contains(&Call::Status(None)) {
            status_after.push(round);
        }
    }
    assert_eq!(status_after, [48], "after four hours");

    // A new start of the app.
    let now = env.now.load(Ordering::SeqCst) + 5 * MINUTE;
    let again = Subscriptions::with_parts(
        env.db.clone(),
        env.claude.clone(),
        env.temp.places.clone(),
        move || Clock { now, utc_offset_secs: 0 },
    );
    again.check(id).await;
    assert_eq!(env.claude.take_calls(), [Call::Version, Call::Status(None), Call::Usage(None)]);
}

// ---------------------------------------------------------------------------
// The safety valve
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_request_that_ran_as_a_prompt_stops_checks_for_all() {
    let env = env();
    let a = env.add("A", None);
    let (b, _) = env.add_signed_in("B", "b@example.com");
    env.answer(parse_usage(&ran_as_prompt()));
    let f = env.failure(a).await;
    assert_eq!((f.kind.as_str(), f.message.as_str()), ("response", HALTED));
    assert!(f.detail.contains("run as a prompt") && f.detail.contains("2.1.333"), "{}", f.detail);
    env.claude.take_calls();

    // The other one, later checks and a new start of the app: nothing is run.
    assert_eq!(env.failure(b).await.message, HALTED);
    env.wait(3600);
    assert_eq!(env.failure(a).await.message, HALTED);
    assert_eq!(env.claude.take_calls(), []);
    let again =
        Subscriptions::with_parts(env.db.clone(), env.claude.clone(), env.temp.places.clone(), || {
            Clock { now: NOW + 7200, utc_offset_secs: 0 }
        });
    assert!(matches!(again.check(a).await, CheckOutcome::Failed(f) if f.message == HALTED));
    assert_eq!(env.claude.take_calls(), [Call::Version]);

    let halt = env.subs.program().await.unwrap().checks_halted.unwrap();
    assert_eq!((halt.since, halt.version.as_str()), (NOW, "2.1.333"));
    assert_eq!(halt.next_attempt_at, None, "never without the user");
    assert_eq!(env.view(b).next_check_at, None);

    // The user asks to check again.
    env.answer(usage(5.0));
    let program = env.subs.check_again().await.unwrap();
    assert_eq!(program.checks_halted, None);
    assert_eq!(env.subs.check(a).await, CheckOutcome::Ok);
    assert_eq!(env.subs.check(b).await, CheckOutcome::Ok);
}

#[tokio::test]
async fn another_version_of_claude_code_resumes_checks() {
    let env = env();
    let id = env.add("A", None);
    env.answer(parse_usage(&ran_as_prompt()));
    assert_eq!(env.failure(id).await.message, HALTED);

    // A changed file with the same version changes nothing …
    env.wait(5 * MINUTE);
    env.answer(usage(5.0));
    env.claude.script().located.as_mut().unwrap().size = 2;
    assert_eq!(env.failure(id).await.message, HALTED);
    // … a new version does.
    {
        let mut script = env.claude.script();
        script.located.as_mut().unwrap().size = 3;
        script.version = Ok(Version(2, 1, 334));
    }
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    assert_eq!(env.subs.program().await.unwrap().checks_halted, None);
}

#[tokio::test]
async fn a_prompt_run_that_only_said_signed_out_does_not_stop_the_others() {
    let env = env();
    let id = env.add("A", None);
    env.subs.check(id).await;
    env.wait(5 * MINUTE);
    env.claude.sign_in(None, signed_out());
    env.answer(parse_usage(&run(None, json!({ "num_turns": 1, "total_cost_usd": 0 }))));
    let f = env.failure(id).await;
    assert_eq!((f.kind.as_str(), f.message.as_str()), ("auth", NOT_SIGNED_IN));
    assert_eq!(env.subs.program().await.unwrap().checks_halted, None);

    // A cost is a cost, whoever is signed in.
    env.claude.sign_in(None, account("someone@example.com"));
    env.subs.sign_in_status(None).await.unwrap();
    env.wait(5 * MINUTE);
    env.answer(parse_usage(&ran_as_prompt()));
    {
        // Signed out by the time ModelMeter looks for the reason.
        let sub = env.db.with_conn(|c| store::get(c, id)).unwrap().unwrap();
        env.claude.sign_in(None, signed_out());
        let (program, version) = env.subs.inner.usable_program().unwrap();
        let outcome = Ok(UsageOutcome::RanAsPrompt { had_cost: true });
        assert_eq!(env.subs.inner.explain(&sub, &program, version, NOW, outcome).message, HALTED);
    }
    assert!(env.subs.program().await.unwrap().checks_halted.is_some());
}

#[tokio::test]
async fn an_answer_without_a_report_concerns_one_subscription() {
    let env = env();
    let a = env.add("A", None);
    let (b, _) = env.add_signed_in("B", "b@example.com");
    env.answer(no_report());
    let f = env.failure(a).await;
    assert_eq!((f.kind.as_str(), f.message.as_str()), ("response", NO_REPORT));
    assert_eq!(env.view(a).sign_in.state, SignInState::SignedIn, "weeks before its end");
    assert_eq!(env.subs.program().await.unwrap().checks_halted, None);
    env.answer(usage(5.0));
    assert_eq!(env.subs.check(b).await, CheckOutcome::Ok);
}

#[tokio::test]
async fn a_subscription_that_never_gets_a_report_is_checked_hourly() {
    let env = env();
    let id = env.add("A", None);
    env.answer(no_report());
    let next_in = || env.view(id).next_check_at.unwrap() - env.now.load(Ordering::SeqCst);
    for expected in [5, 5, 60] {
        env.failure(id).await;
        assert_eq!(next_in(), expected * MINUTE);
        env.wait(5 * MINUTE);
    }
    assert_eq!(env.subs.next_due().await, None);
    assert_eq!(env.view(id).refresh_available_at, None, "the user can refresh earlier");
    env.wait(55 * MINUTE);
    assert_eq!(env.subs.next_due().await, Some(id));

    // Another kind of failure does not bring the pace back, a success does.
    env.claude.script().usage = Err(CliError::TimedOut);
    env.failure(id).await;
    assert_eq!(next_in(), 60 * MINUTE);
    env.wait(60 * MINUTE);
    env.answer(usage(5.0));
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    assert_eq!(next_in(), 5 * MINUTE);

    // So does a refresh by the user, also if it does not help at once.
    env.answer(no_report());
    for _ in 0..3 {
        env.wait(5 * MINUTE);
        env.failure(id).await;
    }
    assert_eq!(next_in(), 60 * MINUTE);
    env.wait(10 * MINUTE);
    let sync = coordinator(&env);
    sync.on_provider_added(id).await;
    assert_eq!(sync.refresh_subscription(id).await, Ok(true));
    assert_eq!(next_in(), 5 * MINUTE);
}

const TWICE_UNTIL_1_05: &str = "Claude Code did not answer in time twice. ModelMeter will try again \
    at 1:05 PM, or press Check again.";

impl Env {
    fn hang(&self) {
        self.claude.script().usage = Err(CliError::TimedOut);
    }

    async fn halt(&self) -> Option<ChecksHalted> {
        self.subs.program().await.unwrap().checks_halted
    }

    fn usage_calls(&self) -> usize {
        self.claude.take_calls().iter().filter(|c| matches!(c, Call::Usage(_))).count()
    }

    /// Two subscriptions, stopped at 12:05 because requests did not end.
    async fn stopped_by_timeouts(&self) -> (i64, i64) {
        let a = self.add("A", None);
        let (b, _) = self.add_signed_in("B", "b@example.com");
        self.hang();
        self.failure(a).await;
        self.wait(5 * MINUTE);
        self.failure(b).await;
        assert_eq!(self.halt().await.unwrap().next_attempt_at, Some(NOW + 65 * MINUTE));
        self.claude.take_calls();
        (a, b)
    }
}

#[tokio::test]
async fn requests_that_do_not_end_within_one_round_do_not_stop_checks() {
    let env = env();
    let a = env.add("A", None);
    let (b, _) = env.add_signed_in("B", "b@example.com");
    let (c, _) = env.add_signed_in("C", "c@example.com");
    env.hang();
    for id in [a, b, c] {
        let f = env.failure(id).await;
        assert_eq!((f.kind.as_str(), f.message.as_str()), ("timeout", TIMED_OUT));
        env.wait(MINUTE);
    }
    assert_eq!(env.halt().await, None);

    // Another version starts from the beginning.
    env.wait(2 * MINUTE);
    {
        let mut script = env.claude.script();
        script.located.as_mut().unwrap().size = 2;
        script.version = Ok(Version(2, 1, 334));
    }
    assert_eq!(env.failure(a).await.message, TIMED_OUT);
    assert_eq!(env.halt().await, None);
}

#[tokio::test]
async fn requests_that_do_not_end_on_two_rounds_stop_checks_for_all() {
    let env = env();
    let a = env.add("A", None);
    let (b, _) = env.add_signed_in("B", "b@example.com");
    env.hang();
    env.failure(a).await;

    // A usage report in between: from the beginning.
    env.wait(MINUTE);
    env.answer(usage(5.0));
    env.subs.check(b).await;
    env.wait(4 * MINUTE);
    env.hang();
    assert_eq!(env.failure(a).await.message, TIMED_OUT);
    // Just short of five minutes later.
    env.wait(5 * MINUTE - 1);
    assert_eq!(env.failure(b).await.message, TIMED_OUT);
    assert_eq!(env.halt().await, None);

    env.wait(1);
    let f = env.failure(a).await;
    assert_eq!(f.kind, "timeout");
    assert_eq!(
        f.message,
        "Claude Code did not answer in time twice. ModelMeter will try again at 1:10 PM, or press \
         Check again."
    );
    assert!(f.detail.contains("did not end in time"), "{}", f.detail);
    let halt = env.halt().await.unwrap();
    assert_eq!((halt.since, halt.next_attempt_at), (NOW + 10 * MINUTE, Some(NOW + 70 * MINUTE)));
    assert_eq!(halt.message, f.message);
    env.claude.take_calls();
    env.wait(5 * MINUTE);
    assert_eq!(env.failure(b).await.message, f.message);
    assert_eq!(env.claude.take_calls(), []);
    assert_eq!(env.view(b).next_check_at, None);

    // After "check again" it takes two once more.
    assert_eq!(env.subs.check_again().await.unwrap().checks_halted, None);
    env.wait(5 * MINUTE);
    assert_eq!(env.failure(a).await.message, TIMED_OUT);
    assert_eq!(env.halt().await, None);
}

#[tokio::test]
async fn after_an_hour_one_request_decides_whether_checks_go_on() {
    let env = env();
    let (a, b) = env.stopped_by_timeouts().await;
    env.wait(55 * MINUTE);
    for id in [a, b] {
        assert_eq!(env.failure(id).await.message, TWICE_UNTIL_1_05);
    }
    env.wait(5 * MINUTE - 1);
    assert_eq!(env.subs.next_due().await, None);
    assert_eq!(env.usage_calls(), 0);

    // An hour after it began: one request, which does not end either.
    env.wait(1);
    assert!(env.halt().await.unwrap().message.contains("will try again shortly"));
    assert_eq!(env.subs.next_due().await, Some(a), "asked the longest ago");
    let again = env.failure(a).await.message;
    assert!(again.contains("at 2:05 PM"), "{again}");
    assert_eq!(env.view(b).last_check.unwrap().error_message.as_ref(), Some(&again));
    assert_eq!(env.failure(b).await.message, again);
    assert_eq!(env.usage_calls(), 1);
    let halt = env.halt().await.unwrap();
    assert_eq!((halt.since, halt.next_attempt_at), (NOW + 5 * MINUTE, Some(NOW + 125 * MINUTE)));

    // The next one is for the other subscription, and is answered.
    env.wait(60 * MINUTE);
    env.answer(usage(5.0));
    assert_eq!(env.subs.next_due().await, Some(b));
    assert_eq!(env.subs.check(b).await, CheckOutcome::Ok);
    assert_eq!(env.halt().await, None);
    assert_eq!(env.view(a).last_check.unwrap().error_message.as_deref(), Some(TIMED_OUT));
    assert_eq!(env.subs.check(a).await, CheckOutcome::Ok);

    // It takes two on different rounds again.
    env.wait(5 * MINUTE);
    env.hang();
    assert_eq!(env.failure(a).await.message, TIMED_OUT);
}

#[tokio::test]
async fn the_request_after_an_hour_can_fail_in_other_ways() {
    // Not made at all: the next subscription is tried, each of them once.
    let e = env();
    let (a, b) = e.stopped_by_timeouts().await;
    e.wait(60 * MINUTE);
    e.claude.sign_in(None, signed_out());
    assert_eq!(e.subs.next_due().await, Some(a));
    e.now.fetch_add(4 * 3600, Ordering::SeqCst); // The sign-in is asked for again.
    assert_eq!(e.failure(a).await.kind, "auth");
    assert!(e.halt().await.is_some());
    assert_eq!(e.subs.next_due().await, Some(b));
    e.answer(usage(5.0));
    assert_eq!(e.subs.check(b).await, CheckOutcome::Ok);
    assert_eq!(e.halt().await, None);

    // Answered in time without a report: an ordinary failure.
    let e = env();
    let (a, _) = e.stopped_by_timeouts().await;
    e.wait(60 * MINUTE);
    e.answer(no_report());
    assert_eq!(e.failure(a).await.message, NO_REPORT);
    assert_eq!(e.halt().await, None);

    // Run as a prompt: stopped until the user acts.
    let e = env();
    let (a, b) = e.stopped_by_timeouts().await;
    e.wait(60 * MINUTE);
    e.answer(parse_usage(&ran_as_prompt()));
    assert_eq!(e.failure(a).await.message, HALTED);
    let halt = e.halt().await.unwrap();
    assert_eq!((halt.since, halt.next_attempt_at), (NOW + 65 * MINUTE, None));
    e.claude.take_calls();
    e.wait(24 * 3600);
    assert_eq!(e.failure(b).await.message, HALTED);
    assert_eq!(e.usage_calls(), 0);
}

#[tokio::test]
async fn a_new_start_keeps_the_stop_and_the_time_of_the_next_attempt() {
    let env = env();
    let (a, b) = env.stopped_by_timeouts().await;
    let clock = Arc::clone(&env.now);
    let again =
        Subscriptions::with_parts(env.db.clone(), env.claude.clone(), env.temp.places.clone(), move || {
            Clock { now: clock.load(Ordering::SeqCst), utc_offset_secs: 0 }
        });
    env.wait(60 * MINUTE - 1);
    let halt = again.program().await.unwrap().checks_halted.unwrap();
    assert_eq!((halt.since, halt.next_attempt_at), (NOW + 5 * MINUTE, Some(NOW + 65 * MINUTE)));
    assert_eq!(halt.message, TWICE_UNTIL_1_05);
    assert!(matches!(again.check(a).await, CheckOutcome::Failed(f) if f.message == halt.message));
    assert_eq!(env.usage_calls(), 0);

    env.wait(1);
    env.answer(usage(5.0));
    assert_eq!(again.check(b).await, CheckOutcome::Ok);
    assert_eq!(again.program().await.unwrap().checks_halted, None);
}

#[tokio::test]
async fn checks_stopped_by_timeouts_are_one_alert() {
    let env = env();
    let (a, b) = env.stopped_by_timeouts().await;
    for _ in 0..4 {
        env.wait(10 * MINUTE);
        for id in [a, b] {
            env.failure(id).await;
        }
    }
    let clock = Clock { now: env.now.load(Ordering::SeqCst), utc_offset_secs: 0 };
    let e = evaluate(&env.db, clock).unwrap();
    let found: Vec<_> = e.alerts.active.iter().map(|a| (a.title.as_str(), a.provider_id)).collect();
    assert_eq!(found, [("Claude subscriptions cannot be checked", None)]);
}

#[tokio::test]
async fn an_account_without_a_plan_affects_only_itself() {
    let env = env();
    let id = env.add("A", None);
    let mut no_plan = account("someone@example.com");
    (no_plan.subscription_type, no_plan.plan_tier) = (None, None);
    env.claude.sign_in(None, no_plan);
    env.answer(no_report());
    let f = env.failure(id).await;
    assert_eq!(f.kind, "permission");
    assert_eq!(f.message, "Claude Code reports no plan limits for this account.");
    assert_eq!(env.subs.program().await.unwrap().checks_halted, None);
}

// ---------------------------------------------------------------------------
// Failures
// ---------------------------------------------------------------------------

#[tokio::test]
async fn failures_are_recorded_and_the_last_reading_stays() {
    let env = env();
    let id = env.add("Personal", None);
    env.subs.check(id).await;

    env.answer(parse_usage(&run_with(json!(null))));
    for n in 1..=3 {
        env.wait(5 * MINUTE);
        let f = env.failure(id).await;
        assert_eq!(f.kind, "response");
        let row = env.row(id);
        assert_eq!(row.consecutive_failures, n);
        assert_eq!(row.failing_since, Some(NOW + 5 * MINUTE));
        assert_eq!(row.last_error_message, Some(f.message));
    }
    let s = env.view(id);
    assert_eq!(s.reading.unwrap().taken_at, NOW, "still there, with its own time");
    let check = s.last_check.unwrap();
    assert_eq!((check.succeeded, check.at), (false, NOW + 15 * MINUTE));

    // The "sync failing" alert works for subscriptions.
    let clock = Clock { now: NOW + 35 * MINUTE, utc_offset_secs: 0 };
    let alerts = evaluate(&env.db, clock).unwrap().alerts.active;
    let failing = alerts.iter().find(|a| matches!(a.data, AlertData::SyncFailing { .. })).unwrap();
    assert!(failing.title.starts_with("Claude (Personal) failed to sync"), "{}", failing.title);

    env.wait(5 * MINUTE);
    env.answer(usage(30.0));
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    let row = env.row(id);
    assert_eq!((row.consecutive_failures, row.failing_since, row.last_error_kind), (0, None, None));
}

#[tokio::test]
async fn problems_with_the_program_say_what_to_do() {
    let env = env();
    let id = env.add("Personal", None);
    let file = ProgramFile { path: "/bin/claude".into(), size: 1, modified: None };

    let cases = [
        (CliError::NotFound, "Claude Code was not found on this computer."),
        (CliError::CustomPathInvalid("/x".into()), "Claude Code is not at the location set"),
        (CliError::OnlyNpmLauncher("/x".into()), "This installation of Claude Code cannot be used"),
    ];
    for (error, expected) in cases {
        env.claude.script().located = Err(error);
        let f = env.failure(id).await;
        assert_eq!(f.kind, "program");
        assert!(f.message.starts_with(expected), "{}", f.message);
        let program = env.subs.program().await.unwrap();
        assert!(!program.found && !program.meets_minimum);
        assert_eq!(program.problem, Some(f.message));
    }

    env.claude.script().located = Ok(file);
    env.claude.script().version = Ok(Version(2, 1, 272));
    let f = env.failure(id).await;
    assert_eq!(f.kind, "program");
    assert_eq!(
        f.message,
        "Claude Code 2.1.272 is too old. ModelMeter needs version 2.1.273 or later; update Claude Code."
    );
    let program = env.subs.program().await.unwrap();
    assert!(program.found && !program.meets_minimum);
    assert_eq!(program.version.as_deref(), Some("2.1.272"));
    assert_eq!(program.minimum_version, "2.1.273");
    assert_eq!(program.problem, Some(f.message));
    let calls = env.claude.take_calls();
    assert!(calls.iter().all(|c| *c == Call::Version), "{calls:?}");
}

#[test]
fn every_program_error_has_a_kind_and_a_short_sentence() {
    let stderr = || "boom".to_string();
    let cases = [
        (CliError::NotFound, "program"),
        (CliError::CustomPathInvalid("/x".into()), "program"),
        (CliError::OnlyNpmLauncher("/x".into()), "program"),
        (CliError::CannotStart("denied".into()), "program"),
        (CliError::TimedOut, "timeout"),
        (CliError::Failed { exit_code: Some(2), stderr: stderr() }, "program"),
        (CliError::Unreadable { stderr: stderr() }, "response"),
    ];
    for (error, kind) in cases {
        let f = failure_of(&error, "usage request");
        assert_eq!(f.kind, kind, "{error:?}");
        assert!(f.message.ends_with('.') && f.message.len() <= 200, "{}", f.message);
        assert!(!f.message.contains("boom"));
    }
    let failed = CliError::Failed { exit_code: Some(2), stderr: stderr() };
    assert_eq!(failure_of(&failed, "usage request").detail, "usage request: exit code 2; stderr: boom");
}

#[tokio::test]
async fn sign_in_problems() {
    let env = env();
    let (id, folder) = env.add_signed_in("Work", "work@example.com");
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    env.claude.take_calls();

    // Signed out: noticed when usage cannot be read, and from then on usage
    // is not asked for.
    env.wait(5 * MINUTE);
    env.claude.sign_in(Some(&folder), signed_out());
    env.answer(no_report());
    let f = env.failure(id).await;
    assert_eq!((f.kind.as_str(), f.message.as_str()), ("auth", NOT_SIGNED_IN));
    assert_eq!(env.view(id).sign_in.state, SignInState::SignedOut);
    assert_eq!(env.view(id).sign_in.email.as_deref(), Some("work@example.com"), "still known");
    env.claude.take_calls();
    env.wait(5 * MINUTE);
    env.failure(id).await;
    assert_eq!(env.claude.take_calls(), [Call::Status(Some(folder.clone()))]);

    // Signed in with something else than a subscription: never ask for usage,
    // that would be billed.
    let mut api = account("work@example.com");
    api.auth_method = "api_key".into();
    env.claude.sign_in(Some(&folder), api);
    env.wait(5 * MINUTE);
    let f = env.failure(id).await;
    assert_eq!((f.kind.as_str(), f.message.as_str()), ("auth", NOT_A_SUBSCRIPTION));
    assert_eq!(env.view(id).sign_in.state, SignInState::NotSubscription);
    assert_eq!(env.claude.take_calls(), [Call::Status(Some(folder.clone()))]);

    // The folder is gone.
    std::fs::remove_dir(&folder).unwrap();
    let f = env.failure(id).await;
    assert_eq!(f.kind, "auth");
    assert!(f.message.starts_with("The folder of this subscription is missing."), "{}", f.message);
    assert_eq!(env.claude.take_calls(), []);
    assert!(!folder.exists());
    assert_eq!(env.subs.program().await.unwrap().checks_halted, None);
}

#[tokio::test]
async fn an_expired_sign_in_says_when_and_recovers() {
    let env = env();
    let id = env.add("Personal", None);
    env.subs.check(id).await;

    // Past the date, but still working: no complaint.
    env.wait(LOGIN_END - NOW + 3600);
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    assert_eq!(env.view(id).sign_in.state, SignInState::SignedIn);

    // Not working any more, whether or not Claude Code admits it.
    let expired = "The sign-in expired on Jan 10. Sign in again to get new readings.";
    env.wait(5 * MINUTE);
    env.answer(no_report());
    let f = env.failure(id).await;
    assert_eq!((f.kind.as_str(), f.message.as_str()), ("auth", expired));
    assert_eq!(env.view(id).sign_in.state, SignInState::Expired);
    assert_eq!(env.subs.program().await.unwrap().checks_halted, None);
    env.wait(5 * MINUTE);
    env.claude.sign_in(None, signed_out());
    assert_eq!(env.failure(id).await.message, expired);
    let s = env.view(id);
    assert_eq!((s.sign_in.state, s.sign_in.expires_at), (SignInState::Expired, Some(LOGIN_END)));
    assert!(s.reading.is_some());

    let mut renewed = account("someone@example.com");
    renewed.login_expires_at = Some(LOGIN_END + 30 * 86_400);
    env.claude.sign_in(None, renewed);
    env.answer(usage(3.0));
    env.wait(5 * MINUTE);
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    assert_eq!(env.view(id).sign_in.state, SignInState::SignedIn);
}

#[tokio::test]
async fn a_sign_in_that_stops_working_before_its_end_is_expired() {
    let env = env();
    let id = env.add("Personal", None);
    env.subs.check(id).await;
    env.answer(no_report());
    env.wait(LOGIN_END - NOW - STOPS_EARLY - 1);
    assert_eq!(env.failure(id).await.message, NO_REPORT, "too early for that");

    env.wait(5 * MINUTE);
    let expected = "The sign-in has stopped working, shortly before its end date of Jan 10. Sign in \
                    again to get new readings.";
    // Claude Code keeps calling it valid.
    for _ in 0..2 {
        let f = env.failure(id).await;
        assert_eq!((f.kind.as_str(), f.message.as_str()), ("auth", expected));
        assert_eq!(env.view(id).sign_in.state, SignInState::Expired);
        env.subs.sign_in_status(None).await.unwrap();
        assert_eq!(env.view(id).sign_in.state, SignInState::Expired);
        env.wait(5 * MINUTE);
    }
    assert_eq!(env.subs.program().await.unwrap().checks_halted, None);

    // Signing in again takes effect at once, whatever the pace was.
    env.subs.open_sign_in(None).await.unwrap();
    let mut renewed = account("someone@example.com");
    renewed.login_expires_at = Some(LOGIN_END + 30 * 86_400);
    env.claude.sign_in(None, renewed);
    env.answer(usage(3.0));
    assert_eq!(env.subs.next_due().await, Some(id));
    assert_eq!(env.view(id).sign_in.state, SignInState::SignedIn);
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
}

#[tokio::test]
async fn a_change_of_account_is_noticed_with_the_next_reading() {
    let env = env();
    let id = env.add("Personal", None);
    env.answer(parse_usage(&run_with(json!({ "limits": [
        limit("session", 60.0, "2026-12-20T14:00:00Z", None),
        limit("weekly_all", 90.0, RESET, None),
    ] }))));
    env.subs.check(id).await;
    env.wait(5 * MINUTE);
    env.claude.take_calls();

    // Outside ModelMeter, the user signs in to another account.
    let mut other = account("other@example.com");
    other.org_id = Some("org-2".into());
    other.login_expires_at = Some(LOGIN_END + 9 * 86_400);
    env.claude.sign_in(None, other);
    let mut answer = usage(4.0);
    answer.login_expires_at = Some(LOGIN_END + 9 * 86_400);
    env.answer(answer.clone());
    // Without knowing whose it is, the reading is not stored.
    let signed_in = env.claude.script().sign_ins.insert(None, Err(CliError::TimedOut)).unwrap();
    env.failure(id).await;
    assert_eq!(env.view(id).reading.unwrap().limits[1].percent_used, 90.0);
    env.claude.script().sign_ins.insert(None, signed_in);
    env.claude.take_calls();

    env.wait(5 * MINUTE);
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    assert_eq!(env.claude.take_calls(), [Call::Usage(None), Call::Status(None)]);
    let s = env.view(id);
    assert_eq!(s.sign_in.email.as_deref(), Some("other@example.com"));
    assert_eq!(s.sign_in.expires_at, answer.login_expires_at);
    let limits = s.reading.unwrap().limits;
    assert_eq!(limits.len(), 1);
    assert_eq!(limits[0].percent_used, 4.0);
    // The new window is not taken for the one of the other account.
    let clock = Clock { now: env.now.load(Ordering::SeqCst), utc_offset_secs: 0 };
    assert!(evaluate(&env.db, clock).unwrap().alerts.active.is_empty());

    // From then on the status is not needed for every reading.
    env.wait(5 * MINUTE);
    env.subs.check(id).await;
    assert_eq!(env.claude.take_calls(), [Call::Usage(None)]);
}

#[tokio::test]
async fn the_reading_of_another_account_is_not_shown() {
    let env = env();
    let id = env.add("Personal", None);
    env.subs.check(id).await;
    env.claude.sign_in(None, account("Someone@Example.com"));
    env.subs.sign_in_status(None).await.unwrap();
    assert!(env.view(id).reading.is_some(), "the same account, written differently");
    env.claude.sign_in(None, account("other@example.com"));
    env.subs.sign_in_status(None).await.unwrap();
    assert_eq!(env.view(id).reading, None);
}

// ---------------------------------------------------------------------------
// Alerts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn alerts_are_per_subscription_and_limit() {
    let env = env();
    let named = env.add("Claude", None);
    let (work, _) = env.add_signed_in("Work", "work@example.com");
    env.answer(parse_usage(&run_with(json!({ "limits": [
        limit("session", 91.0, "2026-12-20T14:00:00Z", None),
        limit("weekly_all", 20.0, RESET, None),
        limit("weekly_scoped", 95.0, RESET, Some("Opus")),
    ] }))));
    for id in [named, work] {
        assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    }
    let clock = |now| Clock { now, utc_offset_secs: 0 };
    let first = evaluate(&env.db, clock(NOW)).unwrap();
    let mut titles: Vec<_> = first.alerts.active.iter().map(|a| a.title.as_str()).collect();
    titles.sort_unstable();
    assert_eq!(
        titles,
        [
            "Claude (Work) session is at 91%",
            "Claude (Work) weekly Opus usage is at 95%",
            "Claude session is at 91%",
            "Claude weekly Opus usage is at 95%",
        ]
    );
    assert_eq!(first.notifications.len(), 4);

    // The next reading of the same window is no new alert.
    env.wait(5 * MINUTE);
    env.subs.check(work).await;
    assert_eq!(evaluate(&env.db, clock(NOW + 5 * MINUTE)).unwrap().notifications.len(), 0);
}

#[tokio::test]
async fn a_limit_that_returns_within_its_window_is_not_a_new_one() {
    let env = env();
    let id = env.add("Personal", None);
    let session = |percent, reset: &str| {
        parse_usage(&run_with(json!({ "limits": [limit("session", percent, reset, None)] })))
    };
    let evaluated = || {
        let clock = Clock { now: env.now.load(Ordering::SeqCst), utc_offset_secs: 0 };
        evaluate(&env.db, clock).unwrap()
    };
    env.answer(session(90.0, "2026-12-20T16:00:00Z"));
    env.subs.check(id).await;
    assert_eq!(evaluated().notifications.len(), 1);

    // Gone from the screen and from the open alerts …
    env.wait(5 * MINUTE);
    env.answer(usage(10.0));
    env.subs.check(id).await;
    assert_eq!(env.view(id).reading.unwrap().limits.len(), 1);
    assert!(evaluated().alerts.active.is_empty());
    // … but when it is back, with some jitter, it is the same one.
    env.wait(5 * MINUTE);
    env.answer(session(91.0, "2026-12-20T16:01:00Z"));
    env.subs.check(id).await;
    let e = evaluated();
    assert_eq!((e.alerts.active.len(), e.notifications.len()), (1, 0));

    // With another reset time it is another window.
    env.wait(5 * MINUTE);
    env.answer(usage(10.0));
    env.subs.check(id).await;
    env.wait(5 * MINUTE);
    env.answer(session(92.0, "2026-12-20T17:30:00Z"));
    env.subs.check(id).await;
    assert_eq!(evaluated().notifications.len(), 1);

    // It is forgotten once its window is over.
    env.wait(6 * 3600);
    env.answer(usage(10.0));
    env.subs.check(id).await;
    let rows: i64 = env
        .db
        .with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM usage_limit_readings", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn stopped_checks_are_one_alert() {
    let env = env();
    let a = env.add("A", None);
    let (b, _) = env.add_signed_in("B", "b@example.com");
    env.answer(parse_usage(&ran_as_prompt()));
    for _ in 0..4 {
        for id in [a, b] {
            assert_eq!(env.failure(id).await.message, HALTED);
        }
        env.wait(10 * MINUTE);
    }
    let clock = Clock { now: env.now.load(Ordering::SeqCst), utc_offset_secs: 0 };
    let e = evaluate(&env.db, clock).unwrap();
    let found: Vec<_> = e.alerts.active.iter().map(|a| (a.title.as_str(), a.provider_id)).collect();
    assert_eq!(found, [("Claude subscriptions cannot be checked", None)]);
    assert!(e.alerts.active[0].detail.starts_with(HALTED));
}

// ---------------------------------------------------------------------------
// Folders, accounts, signing in
// ---------------------------------------------------------------------------

#[test]
fn one_folder_one_subscription() {
    let env = env();
    env.add("Personal", None);
    let error = |name, folder| env.try_add(name, folder).unwrap_err().to_string();
    assert_eq!(error("Again", None), "The default Claude Code sign-in has already been added.");

    let folder = env.temp.root.join("Work");
    env.add("Work", Some(&folder));
    let same = env.temp.root.join("x").join("..").join("Work");
    assert_eq!(
        error("Again", Some(&same)),
        "\"Work\" already uses this folder. Each subscription needs a folder of its own."
    );
    assert_eq!(env.subs.list(false).unwrap().len(), 2, "nothing is left behind");
}

#[tokio::test]
async fn two_folders_with_the_same_account_are_pointed_out() {
    let env = env();
    let a = env.add("A", None);
    let (b, _) = env.add_signed_in("B", "SOMEONE@example.com");
    let (c, _) = env.add_signed_in("C", "c@example.com");
    for id in [a, b, c] {
        env.subs.check(id).await;
    }
    assert_eq!(env.view(a).same_account_as, [b]);
    assert_eq!(env.view(b).same_account_as, [a]);
    assert!(env.view(c).same_account_as.is_empty());

    // Also for a folder that is not a subscription yet.
    let folder = env.temp.root.join("new");
    create_folder(&folder).unwrap();
    env.claude.sign_in(Some(&folder), account("c@example.com"));
    let status = env.subs.sign_in_status(Some(text(&folder))).await.unwrap();
    assert_eq!((status.subscription_id, status.same_account_as), (None, vec![c]));
    assert_eq!(status.sign_in.state, SignInState::SignedIn);
    assert_eq!(status.sign_in.plan_label.as_deref(), Some("Max 20x"));
}

#[tokio::test]
async fn status_of_the_default_sign_in_and_of_unsuitable_folders() {
    let env = env();
    let status = env.subs.sign_in_status(None).await.unwrap();
    assert!(status.is_default && status.subscription_id.is_none());
    assert_eq!(status.sign_in.email.as_deref(), Some("someone@example.com"));
    let id = env.add("Personal", None);
    assert_eq!(env.subs.sign_in_status(None).await.unwrap().subscription_id, Some(id));

    // A folder that does not exist yet is not signed in; nothing is run.
    env.claude.take_calls();
    let folder = env.temp.root.join("new");
    let status = env.subs.sign_in_status(Some(text(&folder))).await.unwrap();
    assert_eq!(status.sign_in.state, SignInState::SignedOut);
    assert!(!folder.exists());
    for bad in ["", "relative", &text(&env.temp.places.data_dir)] {
        assert!(env.subs.sign_in_status(Some(bad.into())).await.is_err(), "{bad:?}");
    }
    assert_eq!(env.claude.take_calls(), []);

    env.claude.script().located = Err(CliError::NotFound);
    let error = env.subs.sign_in_status(None).await.unwrap_err().to_string();
    assert!(error.starts_with("Claude Code was not found"), "{error}");
}

#[tokio::test]
async fn proposals_for_a_folder() {
    let env = env();
    let base = env.temp.places.home.join(".claude-accounts");
    let p = env.subs.propose_folder("Work").unwrap();
    assert_eq!((p.folder.as_str(), p.exists), (text(&base.join("work")).as_str(), false));
    create_folder(&base.join("work")).unwrap();
    assert!(env.subs.propose_folder("Work").unwrap().exists, "left by an earlier subscription");
    env.add("Work", Some(&base.join("work")));
    assert_eq!(env.subs.propose_folder("Work").unwrap().folder, text(&base.join("work-2")));
}

#[tokio::test]
async fn signing_in_for_a_new_folder() {
    let env = env();
    let folder = env.temp.root.join("new one");
    let opened = env.subs.open_sign_in(Some(text(&folder))).await.unwrap();
    assert!(folder.is_dir(), "created for the sign-in");
    assert_eq!(opened.opened, cfg!(windows));
    assert_eq!(opened.shell, if cfg!(windows) { "powershell" } else { "sh" });
    assert!(opened.command.contains(&text(&folder)) && opened.command.contains("auth login --claudeai"));
    assert_eq!(env.claude.take_calls().last(), Some(&Call::OpenSignIn(Some(folder.clone()))));

    let ask = || env.subs.sign_in_status(Some(text(&folder)));
    let waiting = ask().await.unwrap();
    assert!(waiting.sign_in_pending && waiting.sign_in.state == SignInState::SignedOut);
    env.claude.sign_in(Some(&folder), account("new@example.com"));
    let done = ask().await.unwrap();
    assert!(!done.sign_in_pending);
    assert_eq!(done.sign_in.email.as_deref(), Some("new@example.com"));
}

#[tokio::test]
async fn signing_in_again_allows_one_early_check() {
    let env = env();
    let id = env.add("Personal", None);
    env.subs.check(id).await;
    env.wait(MINUTE);
    env.subs.open_sign_in(None).await.unwrap();

    // Still the old sign-in: keep waiting.
    assert_eq!(env.subs.next_due().await, None);
    assert_eq!(env.subs.check(id).await, CheckOutcome::NotDue);

    let mut renewed = account("someone@example.com");
    renewed.login_expires_at = Some(LOGIN_END + 86_400);
    env.claude.sign_in(None, renewed);
    env.wait(15);
    assert_eq!(env.subs.next_due().await, Some(id), "noticed without a screen asking");
    assert_eq!(env.view(id).refresh_available_at, None);
    assert_eq!(env.subs.check(id).await, CheckOutcome::Ok);
    assert_eq!(env.subs.check(id).await, CheckOutcome::NotDue, "only one");

    // A sign-in that is never completed is given up on.
    env.subs.open_sign_in(None).await.unwrap();
    env.wait(SIGN_IN_WAIT);
    env.subs.check(id).await;
    env.claude.take_calls();
    env.subs.next_due().await;
    assert_eq!(env.claude.take_calls(), []);
}

#[tokio::test]
async fn validating_a_sign_in() {
    let env = env();
    let id = env.add("Personal", None);
    for which in [None, Some(id)] {
        assert!(matches!(env.subs.validate(which).await.unwrap(), KeyValidation::Valid));
    }
    env.claude.sign_in(None, signed_out());
    let KeyValidation::Invalid { reason } = env.subs.validate(None).await.unwrap() else { panic!() };
    assert_eq!(reason.to_string(), NOT_SIGNED_IN);
    env.claude.script().located = Err(CliError::NotFound);
    let KeyValidation::Invalid { reason } = env.subs.validate(None).await.unwrap() else { panic!() };
    assert!(reason.to_string().contains("not found"), "{reason}");
    assert!(env.subs.validate(Some(99)).await.is_err());
}

// ---------------------------------------------------------------------------
// The program's location
// ---------------------------------------------------------------------------

#[tokio::test]
async fn setting_and_clearing_the_program_path() {
    let env = env();
    let path = text(&env.temp.root.join("claude.exe"));
    let program = env.subs.set_program_path(Some(format!(" \"{path}\" "))).await.unwrap();
    assert_eq!(program.custom_path.as_ref(), Some(&path));
    assert_eq!(program.path.as_ref(), Some(&path));
    assert!(program.meets_minimum && program.problem.is_none());

    assert!(env.subs.set_program_path(Some("claude".into())).await.is_err());
    env.claude.script().version = Err(CliError::Unreadable { stderr: String::new() });
    let error = env.subs.set_program_path(Some(text(&env.temp.root))).await.unwrap_err();
    assert_eq!(error.to_string(), "This program is not Claude Code.");
    let kept = env.db.with_conn(store::program).unwrap().custom_path;
    assert_eq!(kept.as_deref().map(text), Some(path), "a refused path changes nothing");

    env.claude.script().version = Ok(Version(2, 1, 333));
    let program = env.subs.set_program_path(Some("  ".into())).await.unwrap();
    assert_eq!((program.custom_path, program.path.as_deref()), (None, Some("/bin/claude")));
}

// ---------------------------------------------------------------------------
// Together with the sync coordinator
// ---------------------------------------------------------------------------

fn coordinator(env: &Env) -> SyncCoordinator {
    let secrets = SecretStore::in_memory();
    SyncCoordinator::with_subscriptions(env.db.clone(), secrets, AppConfig::default(), env.subs.clone()).0
}

#[tokio::test]
async fn adding_starts_the_first_check_and_a_refresh_respects_the_rule() {
    let env = env();
    let sync = coordinator(&env);
    let folder = env.temp.root.join("Work");
    create_folder(&folder).unwrap();
    std::fs::write(folder.join("settings.json"), "{}").unwrap();
    env.claude.sign_in(Some(&folder), account("work@example.com"));

    let folder_text = text(&folder);
    let add = |name: &'static str| {
        manage::add_subscription(&env.db, &sync, &env.subs, name, Some(&folder_text))
    };
    let id = add(" Work ").await.unwrap().id;
    assert_eq!(sync.refresh_subscription(id).await, Ok(true), "joins the first check");
    let s = env.view(id);
    assert_eq!((s.name.as_str(), s.is_default), ("Work", false));
    assert!(s.reading.is_some());
    assert_eq!(sync.get_status().await.providers[&id].state, "succeeded");

    assert!(add("Twice").await.unwrap_err().to_string().contains("already uses this folder"));
    assert!(add("  ").await.is_err());

    env.claude.take_calls();
    env.wait(MINUTE);
    let mut events = Vec::new();
    let mut changes = env.subs.changes();
    assert_eq!(sync.refresh_subscription(id).await, Ok(false));
    sync.trigger_all().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(env.claude.take_calls(), [], "\"sync all\" keeps to the rule as well");
    assert_eq!(sync.get_status().await.providers[&id].state, "succeeded");
    while let Ok(change) = changes.try_recv() {
        events.push(change.provider_id);
    }
    assert!(!events.is_empty() && events.iter().all(|e| *e == Some(id)));

    // Pausing.
    let set_paused = |paused| crud::ProviderUpdate { sync_paused: Some(paused), ..Default::default() };
    manage::update_provider(&env.db, &sync, id, set_paused(true)).await.unwrap();
    assert_eq!(sync.refresh_subscription(id).await, Err(SyncTriggerError::ProviderPaused(id)));
    manage::update_provider(&env.db, &sync, id, set_paused(false)).await.unwrap();

    // Removing: ModelMeter's rows go, the folder stays as it is.
    let removed = manage::remove_provider(&env.db, &SecretStore::in_memory(), &sync, id).await;
    assert!(removed.unwrap());
    assert!(folder.join("settings.json").exists());
    for table in ["claude_subscriptions", "usage_limit_readings"] {
        let count: i64 = env
            .db
            .with_conn(|c| {
                Ok(c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
    assert_eq!(env.subs.check(id).await, CheckOutcome::Gone);
}

#[tokio::test]
async fn a_failed_check_shows_in_the_sync_status() {
    let env = env();
    let id = env.add("Personal", None);
    env.claude.sign_in(None, signed_out());
    let sync = coordinator(&env);
    let mut changes = env.subs.changes();
    sync.on_provider_added(id).await;
    assert_eq!(sync.refresh_subscription(id).await, Ok(true));
    assert_eq!(sync.get_status().await.providers[&id].state, "failed");
    assert_eq!(changes.try_recv().unwrap().provider_id, Some(id));
    assert_eq!(env.row(id).last_error_kind.as_deref(), Some("auth"));
}

#[tokio::test(start_paused = true)]
async fn automatic_checks_are_five_minutes_apart_and_spread_out() {
    /// Notes when usage was asked for.
    struct Timed {
        fake: FakeClaude,
        clock: Arc<AtomicI64>,
        asked: Mutex<Vec<(Option<PathBuf>, i64)>>,
    }
    impl ClaudeCode for Timed {
        fn locate(&self, custom: Option<&Path>) -> Result<ProgramFile, CliError> {
            self.fake.locate(custom)
        }
        fn version(&self, program: &Path) -> Result<Version, CliError> {
            self.fake.version(program)
        }
        fn sign_in_status(&self, p: &Path, folder: Option<&Path>) -> Result<SignIn, CliError> {
            self.fake.sign_in_status(p, folder)
        }
        fn usage(&self, p: &Path, folder: Option<&Path>) -> Result<UsageAnswer, CliError> {
            let now = self.clock.load(Ordering::SeqCst);
            self.asked.lock().unwrap().push((folder.map(Into::into), now));
            self.fake.usage(p, folder)
        }
        fn open_sign_in(&self, p: &Path, folder: Option<&Path>) -> Result<bool, CliError> {
            self.fake.open_sign_in(p, folder)
        }
        fn stop(&self) {}
    }

    let mut env = env();
    let clock = Arc::clone(&env.now);
    let timed = Arc::new(Timed {
        fake: FakeClaude::new(),
        clock: Arc::clone(&clock),
        asked: Mutex::default(),
    });
    env.subs = Subscriptions::with_parts(
        env.db.clone(),
        timed.clone(),
        env.temp.places.clone(),
        move || Clock { now: clock.load(Ordering::SeqCst), utc_offset_secs: 0 },
    );
    env.add("A", None);
    for name in ["B", "C"] {
        let folder = env.temp.root.join(name);
        create_folder(&folder).unwrap();
        timed.fake.sign_in(Some(&folder), account("x@example.com"));
        env.add(name, Some(&folder));
    }

    // The wall clock follows tokio's.
    let sync = coordinator(&env);
    sync.start().await.unwrap();
    let now = &env.now;
    let run_seconds = |seconds: usize| async move {
        for _ in 0..seconds {
            tokio::time::sleep(Duration::from_secs(1)).await;
            now.fetch_add(1, Ordering::SeqCst);
        }
    };
    run_seconds(3600).await;

    let asked = std::mem::take(&mut *timed.asked.lock().unwrap());
    for pair in asked.windows(2) {
        assert!(pair[1].1 - pair[0].1 >= 14, "two checks at once: {pair:?}");
    }
    let mut by_folder: HashMap<_, Vec<i64>> = HashMap::new();
    for (folder, at) in asked {
        by_folder.entry(folder).or_default().push(at);
    }
    assert_eq!(by_folder.len(), 3);
    for times in by_folder.values() {
        assert!(times.len() >= 11, "{times:?}");
        assert!(times.windows(2).all(|t| (300..=330).contains(&(t[1] - t[0]))), "{times:?}");
    }

    // Nothing runs while syncing is paused.
    sync.pause().await;
    run_seconds(1).await;
    timed.asked.lock().unwrap().clear();
    run_seconds(1200).await;
    assert!(timed.asked.lock().unwrap().is_empty());
    sync.resume().await;
    run_seconds(60).await;
    assert_eq!(timed.asked.lock().unwrap().len(), 3);
}
