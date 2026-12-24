//! Live check of the Claude Code integration, for running by hand:
//!
//! ```text
//! cargo test -p modelmeter-core --test claude_code_live -- --ignored --nocapture
//! ```
//!
//! Runs the installed Claude Code with the default sign-in: its version, its
//! sign-in status and one usage request. The usage request should cost
//! nothing; the test fails if Claude Code took it for a prompt. Prints
//! percentages and states, no account details.

use modelmeter_core::subscriptions::cli::{ClaudeCode, InstalledClaudeCode};
use modelmeter_core::subscriptions::report::{limit_label, UsageOutcome, MINIMUM_VERSION};

#[test]
#[ignore = "runs the installed Claude Code with your own sign-in"]
fn live_usage_of_the_default_sign_in() {
    let home = dirs::home_dir().expect("home folder");
    let data_dir = std::env::temp_dir().join(format!("modelmeter-live-{}", std::process::id()));
    let claude = InstalledClaudeCode::new(home, &data_dir);

    let program = claude.locate(None).expect("Claude Code should be installed");
    let version = claude.version(&program.path).expect("version");
    println!("{} is version {version}", program.path.display());
    assert!(version >= MINIMUM_VERSION, "older than {MINIMUM_VERSION}");

    let sign_in = claude.sign_in_status(&program.path, None).expect("sign-in status");
    println!("plan: {:?} / {:?}", sign_in.subscription_type, sign_in.plan_tier);
    assert!(sign_in.is_subscription(), "not signed in with a Claude subscription");

    let answer = claude.usage(&program.path, None).expect("usage");
    let _ = std::fs::remove_dir_all(&data_dir);
    let UsageOutcome::Report(report) = answer.outcome else {
        panic!("no usage report: {:?}", answer.outcome);
    };
    for l in &report.limits {
        println!(
            "{}: {}% (kind {}, group {}, severity {:?}, active {})",
            limit_label(&l.kind, l.scope.as_deref()),
            l.percent_used, l.kind, l.group, l.severity, l.is_active
        );
    }
    println!("extra usage: {:?}", report.extra_usage);
}
