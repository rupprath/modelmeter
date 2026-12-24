#![forbid(unsafe_code)]

//! Claude subscription (Claude Code) provider type.
//!
//! Only the registry entry lives here. A subscription's usage limits are read
//! by `crate::subscriptions`, which asks the installed Claude Code program;
//! no key or sign-in token is involved, and the sync engine never uses this
//! client. Limits are a state, not a history, so there are no usage records.

use zeroize::Zeroizing;

use super::{
    Balance, BoxFuture, CredsAccessor, InvalidReason, KeyValidation, Provider, ProviderDescriptor,
    ProviderError, TimeRange, UsageRecord,
};

pub struct ClaudeCodeProvider;

fn build(_creds: CredsAccessor) -> Box<dyn Provider> {
    Box::new(ClaudeCodeProvider)
}

fn build_with_key(_key: Zeroizing<String>) -> Box<dyn Provider> {
    Box::new(ClaudeCodeProvider)
}

pub const DESCRIPTOR: ProviderDescriptor = ProviderDescriptor {
    slug: "claude_code",
    display_name: "Claude",
    short: "C",
    color: "#cc785c",
    key_docs_url: None,
    key_label: "",
    key_help: None,
    key_is_secret: false,
    key_required: false,
    // One per Claude Code configuration folder.
    allows_multiple: true,
    reports_cost_usd: false,
    build,
    build_with_key,
};

impl Provider for ClaudeCodeProvider {
    /// There is no key to check; see `Subscriptions::validate`.
    fn validate_credential(&self) -> BoxFuture<'_, Result<KeyValidation, ProviderError>> {
        Box::pin(async {
            Ok(KeyValidation::Invalid {
                reason: InvalidReason::Other(
                    "Claude subscriptions are checked through Claude Code.".into(),
                ),
            })
        })
    }

    fn fetch_usage(
        &self,
        _range: TimeRange,
    ) -> BoxFuture<'_, Result<Vec<UsageRecord>, ProviderError>> {
        Box::pin(async { Ok(vec![]) })
    }

    fn fetch_balance(&self) -> BoxFuture<'_, Result<Option<Balance>, ProviderError>> {
        Box::pin(async { Ok(None) })
    }
}
