//! A stand-in for the Claude Code program.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use super::cli::{ClaudeCode, CliError, ProgramFile};
use super::report::fixtures::{limit, run_with, signed_in, SIGNED_OUT};
use super::report::{parse_sign_in, parse_usage, SignIn, UsageAnswer, Version};

/// One call, with the folder it was made for (`None`: default sign-in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Version,
    Status(Option<PathBuf>),
    Usage(Option<PathBuf>),
    OpenSignIn(Option<PathBuf>),
}

/// What the fake answers; tests change it as they go.
pub struct Script {
    pub located: Result<ProgramFile, CliError>,
    pub version: Result<Version, CliError>,
    /// By folder; a folder without an entry is signed out.
    pub sign_ins: HashMap<Option<PathBuf>, Result<SignIn, CliError>>,
    /// For every folder.
    pub usage: Result<UsageAnswer, CliError>,
    pub calls: Vec<Call>,
    pub stopped: bool,
}

pub struct FakeClaude(Mutex<Script>);

impl FakeClaude {
    /// Installed, signed in to the default folder, with one weekly limit.
    pub fn new() -> Self {
        let mut script = Script {
            located: Ok(ProgramFile { path: "/bin/claude".into(), size: 1, modified: None }),
            version: Ok(Version(2, 1, 333)),
            sign_ins: HashMap::new(),
            usage: Ok(usage(28.0)),
            calls: Vec::new(),
            stopped: false,
        };
        script.sign_ins.insert(None, Ok(account("someone@example.com")));
        Self(Mutex::new(script))
    }

    pub fn script(&self) -> MutexGuard<'_, Script> {
        self.0.lock().unwrap()
    }

    pub fn sign_in(&self, folder: Option<&Path>, sign_in: SignIn) {
        self.script().sign_ins.insert(folder.map(Into::into), Ok(sign_in));
    }

    /// The calls since the last time this was asked.
    pub fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut self.script().calls)
    }
}

pub fn account(email: &str) -> SignIn {
    parse_sign_in(&signed_in(email, "org-1", "2027-01-10T12:00:00Z")).unwrap()
}

pub fn signed_out() -> SignIn {
    parse_sign_in(SIGNED_OUT).unwrap()
}

/// An answer with one weekly limit.
pub fn usage(percent: f64) -> UsageAnswer {
    let weekly = limit("weekly_all", percent, "2026-12-27T15:00:00+00:00", None);
    parse_usage(&run_with(serde_json::json!({ "limits": [weekly], "extra_usage": null })))
}

impl ClaudeCode for FakeClaude {
    fn locate(&self, custom: Option<&Path>) -> Result<ProgramFile, CliError> {
        let file = self.script().located.clone()?;
        Ok(match custom {
            Some(path) => ProgramFile { path: path.into(), ..file },
            None => file,
        })
    }

    fn version(&self, _program: &Path) -> Result<Version, CliError> {
        let mut script = self.script();
        script.calls.push(Call::Version);
        script.version.clone()
    }

    fn sign_in_status(&self, _program: &Path, folder: Option<&Path>) -> Result<SignIn, CliError> {
        let folder = folder.map(PathBuf::from);
        let mut script = self.script();
        script.calls.push(Call::Status(folder.clone()));
        script.sign_ins.get(&folder).cloned().unwrap_or_else(|| Ok(signed_out()))
    }

    fn usage(&self, _program: &Path, folder: Option<&Path>) -> Result<UsageAnswer, CliError> {
        let mut script = self.script();
        script.calls.push(Call::Usage(folder.map(Into::into)));
        script.usage.clone()
    }

    fn open_sign_in(&self, _program: &Path, folder: Option<&Path>) -> Result<bool, CliError> {
        self.script().calls.push(Call::OpenSignIn(folder.map(Into::into)));
        Ok(cfg!(windows))
    }

    fn stop(&self) {
        self.script().stopped = true;
    }
}
