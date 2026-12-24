#![forbid(unsafe_code)]

//! Runs the installed Claude Code program.
//!
//! This is the only place that starts it. It is started directly with an
//! argument list, never through a shell; without the caller's Claude and
//! Anthropic environment variables; with its telemetry, error reports and
//! updates switched off; in an empty folder of ModelMeter's own; with a time
//! limit and a cap on how much output is kept. Its standard output is parsed
//! and dropped: it contains account details, so it is never logged or put
//! into an error.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;

use super::report::{parse_sign_in, parse_usage, SignIn, UsageAnswer, UsageOutcome, Version};

/// Asks for the usage report of the signed-in account.
///
/// `/usage` is a built-in command of Claude Code: it takes no model turn and
/// costs nothing. Should it ever be taken for a prompt, `--max-turns 1`
/// limits the damage and `UsageOutcome::RanAsPrompt` reports it. The other
/// flags keep Claude Code from saving a session and from loading
/// customisations, tools and servers.
pub const USAGE_ARGS: [&str; 15] = [
    "-p",
    "/usage",
    "--output-format",
    "stream-json",
    "--verbose",
    "--no-session-persistence",
    "--max-turns",
    "1",
    "--safe-mode",
    "--strict-mcp-config",
    "--setting-sources",
    "",
    "--tools",
    "",
    "--no-chrome",
];
const STATUS_ARGS: [&str; 3] = ["auth", "status", "--json"];
const VERSION_ARGS: [&str; 1] = ["--version"];
const SIGN_IN_ARGS: [&str; 3] = ["auth", "login", "--claudeai"];

/// How long one call may take before it is ended.
const TIME_LIMIT: Duration = Duration::from_secs(30);
/// How much of each output stream is kept.
const MAX_OUTPUT: usize = 1024 * 1024;
/// How much of standard error goes into an error's technical detail.
const MAX_STDERR_EXCERPT: usize = 300;

/// The variable that selects Claude Code's configuration folder.
const CONFIG_DIR_VAR: &str = "CLAUDE_CONFIG_DIR";

/// Claude Code's documented variables for opting out of usage metrics, error
/// reports and updates; each is set to `1`, whatever was inherited.
///
/// ModelMeter runs the program in the background every few minutes. Those
/// runs should not add metrics, error reports or update downloads to what
/// Claude Code already does when its owner uses it. Checked on 2026-12-24
/// with Claude Code 2.1.333 and 2.1.358: the usage report still arrives with
/// them set.
const OPT_OUT_VARS: [&str; 3] =
    ["DISABLE_TELEMETRY", "DISABLE_ERROR_REPORTING", "DISABLE_AUTOUPDATER"];

// ---------------------------------------------------------------------------
// Interface
// ---------------------------------------------------------------------------

/// The program file, with what changes when it is updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramFile {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// Why Claude Code gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    /// Not on `PATH` and not in the usual place.
    NotFound,
    /// The user-set path does not lead to a program.
    CustomPathInvalid(PathBuf),
    /// Only npm's `.cmd` launcher was found, without a program behind it.
    OnlyNpmLauncher(PathBuf),
    /// The operating system would not start it.
    CannotStart(String),
    TimedOut,
    /// It ended with an error and without a usable answer.
    Failed { exit_code: Option<i32>, stderr: String },
    /// It ended normally, but the answer could not be read.
    Unreadable { stderr: String },
}

/// Claude Code, as far as ModelMeter uses it. `folder` is the configuration
/// folder; `None` is the default sign-in.
///
/// Calls block. Never make two at the same time ([`super::Subscriptions`]
/// sees to that).
pub trait ClaudeCode: Send + Sync {
    /// Finds the program; `custom` is the path the user has set, if any.
    fn locate(&self, custom: Option<&Path>) -> Result<ProgramFile, CliError>;
    fn version(&self, program: &Path) -> Result<Version, CliError>;
    fn sign_in_status(&self, program: &Path, folder: Option<&Path>) -> Result<SignIn, CliError>;
    fn usage(&self, program: &Path, folder: Option<&Path>) -> Result<UsageAnswer, CliError>;
    /// Opens Claude Code's own sign-in in a window of its own and returns at
    /// once. `Ok(false)` where ModelMeter cannot open one.
    fn open_sign_in(&self, program: &Path, folder: Option<&Path>) -> Result<bool, CliError>;
    /// Ends the call in progress and refuses further ones: the app is closing.
    fn stop(&self);
}

// ---------------------------------------------------------------------------
// The installed program
// ---------------------------------------------------------------------------

/// The real [`ClaudeCode`].
pub struct InstalledClaudeCode {
    home: PathBuf,
    /// Empty folder the program runs in.
    work_dir: PathBuf,
    running: Mutex<Running>,
}

#[derive(Default)]
struct Running {
    child: Option<Child>,
    stopped: bool,
}

impl InstalledClaudeCode {
    pub fn new(home: PathBuf, data_dir: &Path) -> Self {
        Self { home, work_dir: data_dir.join("claude-code-empty"), running: Mutex::default() }
    }

    fn ask(
        &self,
        program: &Path,
        args: &[&str],
        folder: Option<&Path>,
    ) -> Result<Finished, CliError> {
        prepare_work_dir(&self.work_dir).map_err(|e| CliError::CannotStart(format!("{e:#}")))?;
        let command = command(program, args, folder, &self.work_dir, inherited_names());
        run(command, TIME_LIMIT, MAX_OUTPUT, &self.running)
    }
}

impl ClaudeCode for InstalledClaudeCode {
    fn locate(&self, custom: Option<&Path>) -> Result<ProgramFile, CliError> {
        locate(custom, std::env::var_os("PATH").as_deref(), &self.home)
    }

    fn version(&self, program: &Path) -> Result<Version, CliError> {
        let out = self.ask(program, &VERSION_ARGS, None)?;
        if out.timed_out {
            return Err(CliError::TimedOut);
        }
        match Version::parse(&out.stdout) {
            Some(version) if out.stdout.contains("Claude Code") => Ok(version),
            _ => Err(out.no_answer()),
        }
    }

    fn sign_in_status(&self, program: &Path, folder: Option<&Path>) -> Result<SignIn, CliError> {
        let out = self.ask(program, &STATUS_ARGS, folder)?;
        if out.timed_out {
            return Err(CliError::TimedOut);
        }
        // Exit code 1 just means "signed out"; the answer is there all the same.
        parse_sign_in(&out.stdout).ok_or_else(|| out.no_answer())
    }

    fn usage(&self, program: &Path, folder: Option<&Path>) -> Result<UsageAnswer, CliError> {
        usage_answer(&self.ask(program, &USAGE_ARGS, folder)?)
    }

    fn open_sign_in(&self, program: &Path, folder: Option<&Path>) -> Result<bool, CliError> {
        prepare_work_dir(&self.work_dir).map_err(|e| CliError::CannotStart(format!("{e:#}")))?;
        let command = command(program, &SIGN_IN_ARGS, folder, &self.work_dir, inherited_names());
        open_in_console(command)
    }

    fn stop(&self) {
        let mut running = lock(&self.running);
        running.stopped = true;
        if let Some(child) = &mut running.child {
            let _ = child.kill();
        }
    }
}

/// Signs that the request ran as a prompt count however the run ended.
fn usage_answer(out: &Finished) -> Result<UsageAnswer, CliError> {
    let answer = parse_usage(&out.stdout);
    match answer.outcome {
        UsageOutcome::RanAsPrompt { .. } => Ok(answer),
        _ if out.timed_out => Err(CliError::TimedOut),
        UsageOutcome::NoReport if out.exit_code != Some(0) => Err(out.no_answer()),
        _ => Ok(answer),
    }
}

// ---------------------------------------------------------------------------
// Finding the program
// ---------------------------------------------------------------------------

const PROGRAM_NAME: &str = if cfg!(windows) { "claude.exe" } else { "claude" };

/// The user-set path if there is one; otherwise `PATH`, then
/// `~/.local/bin`, then the program behind an npm launcher on `PATH`.
fn locate(
    custom: Option<&Path>,
    path_var: Option<&OsStr>,
    home: &Path,
) -> Result<ProgramFile, CliError> {
    if let Some(custom) = custom {
        let program = if is_launcher(custom) { behind_npm_launcher(custom) } else { Some(custom.into()) };
        return program
            .filter(|p| p.is_absolute())
            .and_then(|p| program_file(&p))
            .ok_or_else(|| CliError::CustomPathInvalid(custom.into()));
    }

    // Relative entries would depend on the current folder; skip them.
    let dirs: Vec<PathBuf> = path_var
        .map(|v| std::env::split_paths(v).filter(|d| d.is_absolute()).collect())
        .unwrap_or_default();
    let usual = home.join(".local").join("bin");
    if let Some(found) =
        dirs.iter().chain([&usual]).find_map(|d| program_file(&d.join(PROGRAM_NAME)))
    {
        return Ok(found);
    }
    if cfg!(windows) {
        let launchers = dirs.iter().map(|d| d.join("claude.cmd")).filter(|p| p.is_file());
        let mut seen = None;
        for launcher in launchers {
            if let Some(found) = behind_npm_launcher(&launcher).and_then(|p| program_file(&p)) {
                return Ok(found);
            }
            seen.get_or_insert(launcher);
        }
        if let Some(launcher) = seen {
            return Err(CliError::OnlyNpmLauncher(launcher));
        }
    }
    Err(CliError::NotFound)
}

/// A batch file. Starting one goes through `cmd.exe`, whose quoting rules are
/// not safe for these arguments, so it is never started.
fn is_launcher(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// Where npm keeps the program its launcher starts.
fn behind_npm_launcher(launcher: &Path) -> Option<PathBuf> {
    let package = launcher.parent()?.join("node_modules").join("@anthropic-ai").join("claude-code");
    Some(package.join("bin").join("claude.exe"))
}

fn program_file(path: &Path) -> Option<ProgramFile> {
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    if cfg!(windows) && !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) {
        return None;
    }
    Some(ProgramFile { path: path.into(), size: meta.len(), modified: meta.modified().ok() })
}

// ---------------------------------------------------------------------------
// Building a command
// ---------------------------------------------------------------------------

/// Names of this process's environment variables.
fn inherited_names() -> impl Iterator<Item = OsString> {
    std::env::vars_os().map(|(name, _)| name)
}

/// Whether a variable is kept from Claude Code. An inherited API key would
/// switch it to API billing, and `CLAUDE*` variables change what it does.
fn is_withheld(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_uppercase();
    ["CLAUDE", "ANTHROPIC", "MCP_"].iter().any(|prefix| name.starts_with(prefix))
}

fn command(
    program: &Path,
    args: &[&str],
    folder: Option<&Path>,
    work_dir: &Path,
    inherited: impl Iterator<Item = OsString>,
) -> Command {
    let mut command = Command::new(program);
    command.args(args).current_dir(work_dir);
    for name in inherited.filter(|n| is_withheld(n)) {
        command.env_remove(name);
    }
    command.envs(OPT_OUT_VARS.map(|name| (name, "1")));
    if let Some(folder) = folder {
        command.env(CONFIG_DIR_VAR, folder);
    }
    command
}

/// Makes sure the working folder exists and is empty.
fn prepare_work_dir(dir: &Path) -> anyhow::Result<()> {
    let is_empty = |dir: &Path| std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none());
    if dir.exists() && !is_empty(dir) {
        std::fs::remove_dir_all(dir).context("could not empty the working folder")?;
    }
    std::fs::create_dir_all(dir).context("could not create the working folder")
}

/// The command that signs in to `folder`, for the user to run in a terminal.
/// It leaves the terminal as it was: what is started there later must not use
/// this account by accident.
pub fn sign_in_command(program: &Path, folder: Option<&Path>) -> String {
    let program = program.to_string_lossy();
    let folder = folder.map(Path::to_string_lossy);
    let args = SIGN_IN_ARGS.join(" ");
    if cfg!(windows) {
        let value = folder.map_or("$null".into(), |f| powershell_quote(&f));
        // `finally` also runs after Ctrl+C. Setting `$null` removes a variable.
        format!(
            "$before = $env:{CONFIG_DIR_VAR}; try {{ $env:{CONFIG_DIR_VAR} = {value}; & {} {args} }} \
             finally {{ $env:{CONFIG_DIR_VAR} = $before }}",
            powershell_quote(&program)
        )
    } else {
        let env = match folder {
            Some(f) => format!("env {CONFIG_DIR_VAR}={}", sh_quote(&f)),
            None => format!("env -u {CONFIG_DIR_VAR}"),
        };
        format!("{env} {} {args}", sh_quote(&program))
    }
}

/// PowerShell also ends a quoted string at a typographic quote; each kind is
/// escaped by doubling it.
fn powershell_quote(text: &str) -> String {
    let mut out = String::from("'");
    for c in text.chars() {
        out.push(c);
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

/// How a call ended.
struct Finished {
    /// `None` if it was ended from outside.
    exit_code: Option<i32>,
    timed_out: bool,
    /// Never log this or put it into an error.
    stdout: String,
    stderr: String,
}

impl Finished {
    fn no_answer(&self) -> CliError {
        let stderr = excerpt(&self.stderr);
        match self.exit_code {
            Some(0) => CliError::Unreadable { stderr },
            exit_code => CliError::Failed { exit_code, stderr },
        }
    }
}

/// The start of an error text on one line, with addresses and tokens masked
/// (before it is cut, or the rest of one would not be recognised). For the
/// stored detail only: never log it.
fn excerpt(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let line: String = line.chars().filter(|c| !c.is_control()).collect();
    crate::logging::mask_private(&line).chars().take(MAX_STDERR_EXCERPT).collect()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs a command to its end, or ends it after `time_limit`. While it runs,
/// its process is in `running`, so it can be ended from another thread.
fn run(
    mut command: Command,
    time_limit: Duration,
    max_output: usize,
    running: &Mutex<Running>,
) -> Result<Finished, CliError> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    hide_window(&mut command);

    let (stdout, stderr) = {
        let mut running = lock(running);
        if running.stopped {
            return Err(CliError::CannotStart("ModelMeter is closing".into()));
        }
        let mut child = command.spawn().map_err(|e| CliError::CannotStart(e.to_string()))?;
        let pipes = (
            Collector::start(child.stdout.take(), max_output),
            Collector::start(child.stderr.take(), max_output),
        );
        running.child = Some(child);
        pipes
    };

    let deadline = Instant::now() + time_limit;
    let mut timed_out = false;
    let status = loop {
        {
            let mut running = lock(running);
            let child = running.child.as_mut().expect("the child is there until this loop ends");
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {}
                result => {
                    timed_out = result.is_ok();
                    let _ = child.kill();
                    break child.wait().ok();
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    lock(running).child = None;

    Ok(Finished {
        exit_code: status.and_then(|s| s.code()).filter(|_| !timed_out),
        timed_out,
        stdout: stdout.finish(),
        stderr: stderr.finish(),
    })
}

/// Reads a stream on its own thread, keeping at most the first `max` bytes
/// and discarding the rest.
struct Collector {
    kept: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

impl Collector {
    fn start(stream: Option<impl Read + Send + 'static>, max: usize) -> Self {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let (tx, done) = mpsc::channel();
        if let Some(mut stream) = stream {
            let kept = Arc::clone(&kept);
            std::thread::spawn(move || {
                let mut buffer = [0u8; 8192];
                while let Ok(n @ 1..) = stream.read(&mut buffer) {
                    let mut kept = lock(&kept);
                    let room = max - kept.len();
                    kept.extend_from_slice(&buffer[..n.min(room)]);
                }
                let _ = tx.send(());
            });
        }
        Self { kept, done }
    }

    /// What was read. Does not wait long for the end of the stream: a process
    /// started by the one that ended could keep it open.
    fn finish(self) -> String {
        let _ = self.done.recv_timeout(Duration::from_secs(2));
        String::from_utf8_lossy(&lock(&self.kept)).into_owned()
    }
}

/// Keeps a console window from flashing up.
fn hide_window(_command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        _command.creation_flags(CREATE_NO_WINDOW);
    }
}

/// Starts the command in a console window of its own, which stays open until
/// the command ends, also if ModelMeter is closed before.
#[cfg(windows)]
fn open_in_console(mut command: Command) -> Result<bool, CliError> {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    command.creation_flags(CREATE_NEW_CONSOLE);
    command.spawn().map(|_| true).map_err(|e| CliError::CannotStart(e.to_string()))
}

/// There is no one reliable way to open a terminal elsewhere; the user gets
/// the command to run instead.
#[cfg(not(windows))]
fn open_in_console(_command: Command) -> Result<bool, CliError> {
    Ok(false)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::folders::fixtures::TempPlaces;
    use super::super::report::fixtures;
    use super::*;
    use std::collections::BTreeMap;

    fn names(list: &[&str]) -> std::vec::IntoIter<OsString> {
        list.iter().map(OsString::from).collect::<Vec<_>>().into_iter()
    }

    /// Variables a command changes: name → new value, or `None` if removed.
    fn env_changes(command: &Command) -> BTreeMap<String, Option<String>> {
        let text = |s: &OsStr| s.to_string_lossy().into_owned();
        command.get_envs().map(|(k, v)| (text(k), v.map(text))).collect()
    }

    /// The same without the opt-outs, which every run sets.
    fn other_env_changes(command: &Command) -> BTreeMap<String, Option<String>> {
        let mut changes = env_changes(command);
        changes.retain(|name, _| !OPT_OUT_VARS.contains(&name.as_str()));
        changes
    }

    // -- what is run --

    #[test]
    fn the_usage_request_is_exactly_this() {
        let c = command(Path::new("claude"), &USAGE_ARGS, None, Path::new("work"), names(&[]));
        let args: Vec<_> = c.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "-p", "/usage", "--output-format", "stream-json", "--verbose",
                "--no-session-persistence", "--max-turns", "1", "--safe-mode",
                "--strict-mcp-config", "--setting-sources", "", "--tools", "", "--no-chrome",
            ]
        );
        assert_eq!(c.get_program(), "claude");
        assert_eq!(c.get_current_dir(), Some(Path::new("work")));
    }

    #[test]
    fn claude_and_anthropic_variables_are_withheld() {
        let inherited = [
            "PATH", "Home", "ANTHROPIC_API_KEY", "anthropic_base_url", "CLAUDE_CONFIG_DIR",
            "ClaudeCode", "CLAUDE_CODE_OAUTH_TOKEN", "mcp_timeout", "MCPX", "MY_CLAUDE",
        ];
        let run = |folder| {
            other_env_changes(&command(Path::new("claude"), &USAGE_ARGS, folder, Path::new("w"), names(&inherited)))
        };

        let changes = run(None);
        let removed: Vec<&str> = changes.keys().map(String::as_str).collect();
        assert!(changes.values().all(Option::is_none), "nothing else is set for the default sign-in");
        let mut expected = vec![
            "ANTHROPIC_API_KEY", "anthropic_base_url", "CLAUDE_CONFIG_DIR", "ClaudeCode",
            "CLAUDE_CODE_OAUTH_TOKEN", "mcp_timeout",
        ];
        expected.sort_unstable();
        assert_eq!(removed, expected);

        let changes = run(Some(Path::new("/accounts/work")));
        assert_eq!(changes["CLAUDE_CONFIG_DIR"].as_deref(), Some("/accounts/work"));
        assert_eq!(changes.values().filter(|v| v.is_some()).count(), 1);
        assert_eq!(changes["ANTHROPIC_API_KEY"], None);
    }

    #[test]
    fn telemetry_error_reports_and_updates_are_off_in_every_run() {
        let runs: [&[&str]; 4] = [&USAGE_ARGS, &STATUS_ARGS, &VERSION_ARGS, &SIGN_IN_ARGS];
        for args in runs {
            for folder in [None, Some(Path::new("/accounts/work"))] {
                for inherited in [names(&[]), names(&OPT_OUT_VARS)] {
                    let c = command(Path::new("claude"), args, folder, Path::new("w"), inherited);
                    let changes = env_changes(&c);
                    for name in ["DISABLE_TELEMETRY", "DISABLE_ERROR_REPORTING", "DISABLE_AUTOUPDATER"] {
                        assert_eq!(changes[name].as_deref(), Some("1"), "{name} {args:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn sign_in_runs_claude_codes_own_login_for_the_folder() {
        let folder = Path::new("/accounts/work");
        let c = command(
            Path::new("claude"), &SIGN_IN_ARGS, Some(folder), Path::new("w"),
            names(&["ANTHROPIC_API_KEY"]),
        );
        assert_eq!(c.get_args().collect::<Vec<_>>(), ["auth", "login", "--claudeai"]);
        let changes = other_env_changes(&c);
        assert_eq!(changes["CLAUDE_CONFIG_DIR"].as_deref(), Some("/accounts/work"));
        assert_eq!(changes["ANTHROPIC_API_KEY"], None);
        assert_eq!(changes.len(), 2);
    }

    #[test]
    fn the_command_to_copy_is_quoted() {
        assert_eq!(powershell_quote("C:\\it's"), "'C:\\it''s'");
        assert_eq!(powershell_quote("a\u{2019}b $x"), "'a\u{2019}\u{2019}b $x'");
        assert_eq!(sh_quote("/it's"), r"'/it'\''s'");

        let program = Path::new("/bin dir/claude");
        let with = sign_in_command(program, Some(Path::new("/accounts/my work")));
        let default = sign_in_command(program, None);
        if cfg!(windows) {
            assert_eq!(
                with,
                "$before = $env:CLAUDE_CONFIG_DIR; try { $env:CLAUDE_CONFIG_DIR = \
                 '/accounts/my work'; & '/bin dir/claude' auth login --claudeai } finally { \
                 $env:CLAUDE_CONFIG_DIR = $before }"
            );
            assert_eq!(
                default,
                "$before = $env:CLAUDE_CONFIG_DIR; try { $env:CLAUDE_CONFIG_DIR = $null; & \
                 '/bin dir/claude' auth login --claudeai } finally { $env:CLAUDE_CONFIG_DIR = \
                 $before }"
            );
        } else {
            assert_eq!(
                with,
                "env CLAUDE_CONFIG_DIR='/accounts/my work' '/bin dir/claude' auth login --claudeai"
            );
            assert_eq!(default, "env -u CLAUDE_CONFIG_DIR '/bin dir/claude' auth login --claudeai");
        }
    }

    /// Runs the command in PowerShell, with a program that ignores its
    /// arguments in the place of Claude Code.
    #[cfg(windows)]
    #[test]
    fn the_command_to_copy_leaves_the_terminal_as_it_was() {
        let t = TempPlaces::new();
        let program = t.root.join("it's a stand-in.ps1");
        std::fs::write(&program, "Write-Output \"during=$env:CLAUDE_CONFIG_DIR;\"\n").unwrap();
        for (before, folder, during) in [
            ("'other'", Some(Path::new("C:\\it's mine")), "C:\\it's mine"),
            ("$null", Some(Path::new("C:\\it's mine")), "C:\\it's mine"),
            ("'other'", None, ""),
        ] {
            let command = sign_in_command(&program, folder);
            let script = format!(
                "$env:CLAUDE_CONFIG_DIR = {before}; {command}; \"after=$env:CLAUDE_CONFIG_DIR;\"; \
                 \"set=$(Test-Path Env:CLAUDE_CONFIG_DIR)\""
            );
            let out = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command"])
                .arg(script)
                .output()
                .unwrap();
            let lines = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
            let expected = match before {
                "$null" => format!("during={during};\nafter=;\nset=False\n"),
                _ => format!("during={during};\nafter=other;\nset=True\n"),
            };
            assert_eq!(lines, expected, "{}", String::from_utf8_lossy(&out.stderr));
        }
    }

    #[test]
    fn the_working_folder_is_kept_empty() {
        let t = TempPlaces::new();
        let dir = t.places.data_dir.join("claude-code-empty");
        prepare_work_dir(&dir).unwrap();
        std::fs::create_dir(dir.join("left")).unwrap();
        std::fs::write(dir.join("left").join("over"), "x").unwrap();
        prepare_work_dir(&dir).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    // -- finding the program --

    fn touch(path: PathBuf) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "x").unwrap();
        path
    }

    #[test]
    fn the_program_is_looked_for_in_order() {
        let t = TempPlaces::new();
        let home = &t.places.home;
        let (a, b) = (t.root.join("a"), t.root.join("b"));
        let path_var = std::env::join_paths([Path::new("relative"), &a, &b]).unwrap();
        let find = |custom: Option<&Path>| locate(custom, Some(&path_var), home).map(|p| p.path);

        assert_eq!(find(None), Err(CliError::NotFound));
        assert_eq!(locate(None, None, home), Err(CliError::NotFound));

        let usual = touch(home.join(".local").join("bin").join(PROGRAM_NAME));
        assert_eq!(find(None), Ok(usual));
        let on_path = touch(b.join(PROGRAM_NAME));
        assert_eq!(find(None), Ok(on_path));

        let custom = touch(t.root.join("custom").join(PROGRAM_NAME));
        assert_eq!(find(Some(&custom)), Ok(custom.clone()));
        std::fs::remove_file(&custom).unwrap();
        assert_eq!(
            find(Some(&custom)),
            Err(CliError::CustomPathInvalid(custom)),
            "no silent fallback to another program"
        );
    }

    #[cfg(windows)]
    #[test]
    fn an_npm_launcher_is_never_run_itself() {
        let t = TempPlaces::new();
        let npm = t.root.join("npm");
        let launcher = touch(npm.join("claude.cmd"));
        let find = |custom| locate(custom, Some(npm.as_os_str()), &t.places.home).map(|p| p.path);
        assert_eq!(find(None), Err(CliError::OnlyNpmLauncher(launcher.clone())));
        assert_eq!(find(Some(&launcher)), Err(CliError::CustomPathInvalid(launcher.clone())));

        let real = touch(npm.join("node_modules/@anthropic-ai/claude-code/bin/claude.exe"));
        assert_eq!(find(None).unwrap(), real);
        assert_eq!(find(Some(&launcher)).unwrap(), real);

        // A real program elsewhere is preferred.
        let native = touch(t.places.home.join(".local").join("bin").join("claude.exe"));
        assert_eq!(find(None).unwrap(), native);
    }

    // -- running, with this test program in the role of the child --

    const ROLE: &str = "MODELMETER_TEST_CHILD";

    /// Not a test: what the child process does, chosen by the variable.
    #[test]
    fn child_role() {
        match std::env::var(ROLE).as_deref() {
            Ok("echo") => {
                println!("said this");
                eprintln!("and   complained\nabout that");
                std::process::exit(3);
            }
            Ok("flood") => {
                let line = "x".repeat(1000);
                for _ in 0..1000 {
                    println!("{line}");
                }
            }
            Ok("hang") => {
                println!("before hanging");
                std::thread::sleep(Duration::from_secs(60));
            }
            _ => {}
        }
    }

    fn child(role: &str) -> Command {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["subscriptions::cli::tests::child_role", "--exact", "--nocapture"]).env(ROLE, role);
        c
    }

    const LONG: Duration = Duration::from_secs(30);

    #[test]
    fn a_run_returns_output_and_exit_code() {
        let running = Mutex::default();
        let out = run(child("echo"), LONG, MAX_OUTPUT, &running).unwrap();
        assert!(out.stdout.contains("said this"));
        assert_eq!((out.exit_code, out.timed_out), (Some(3), false));
        assert!(lock(&running).child.is_none());

        let CliError::Failed { exit_code: Some(3), stderr } = out.no_answer() else { panic!() };
        assert_eq!(stderr, "and complained about that");

        let missing = Command::new("/no/such/program-of-ours");
        assert!(matches!(run(missing, LONG, 10, &running), Err(CliError::CannotStart(_))));
    }

    #[test]
    fn output_is_capped_without_blocking_the_program() {
        let out = run(child("flood"), LONG, 5_000, &Mutex::default()).unwrap();
        assert_eq!(out.stdout.len(), 5_000);
        assert_eq!(out.exit_code, Some(0));
    }

    #[test]
    fn a_run_that_takes_too_long_is_ended() {
        let start = Instant::now();
        let out = run(child("hang"), Duration::from_secs(2), MAX_OUTPUT, &Mutex::default()).unwrap();
        assert!(out.timed_out && out.exit_code.is_none());
        assert!(out.stdout.contains("before hanging"), "what it said so far is kept");
        assert!(start.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn stopping_ends_the_run_and_refuses_new_ones() {
        let t = TempPlaces::new();
        let claude =
            Arc::new(InstalledClaudeCode::new(t.places.home.clone(), &t.places.data_dir));
        let start = Instant::now();
        let runner = {
            let claude = Arc::clone(&claude);
            std::thread::spawn(move || run(child("hang"), LONG, MAX_OUTPUT, &claude.running))
        };
        while lock(&claude.running).child.is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
        claude.stop();
        assert!(runner.join().unwrap().is_ok_and(|out| out.exit_code != Some(0)));
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(run(child("echo"), LONG, MAX_OUTPUT, &claude.running).is_err());
    }

    #[test]
    fn how_a_usage_run_ended_and_what_it_said() {
        let finished = |stdout: String, exit_code, timed_out| Finished {
            exit_code, timed_out, stdout, stderr: "note".into(),
        };
        let good = fixtures::run_with(serde_json::json!({ "limits": [] }));
        assert!(usage_answer(&finished(good, Some(0), false)).is_ok());

        let error = |f| usage_answer(&f).unwrap_err();
        assert_eq!(error(finished(String::new(), None, true)), CliError::TimedOut);
        let failed = CliError::Failed { exit_code: Some(1), stderr: "note".into() };
        assert_eq!(error(finished("secret".into(), Some(1), false)), failed);

        // A normal end without a report is not an error of the run.
        let none = usage_answer(&finished("hello".into(), Some(0), false)).unwrap();
        assert_eq!(none.outcome, UsageOutcome::NoReport);

        // A prompt that ran shows, also when the run failed or was cut off.
        for (code, timed_out) in [(Some(1), false), (None, true)] {
            let out = finished(fixtures::ran_as_prompt(), code, timed_out);
            let outcome = usage_answer(&out).unwrap().outcome;
            assert_eq!(outcome, UsageOutcome::RanAsPrompt { had_cost: true });
        }
    }

    #[test]
    fn the_stderr_excerpt_is_short_and_carries_no_key() {
        // Put together here, so that no scanner takes it for a real key.
        let key = format!("sk-{}-{}", "ant", "abcdefghijklmnopqrstuvwxyz");
        let text = format!("bad key {key} {}", "y ".repeat(2000));
        let short = excerpt(&text);
        assert!(short.chars().count() <= MAX_STDERR_EXCERPT + 20, "{}", short.len());
        assert!(!short.contains("abcdefghijklmnop"), "{short}");

        let text = "HTTP 403 for someone@example.com, session 0f8fad5bd9cb469fa165";
        assert_eq!(excerpt(text), "HTTP 403 for [EMAIL], session [REDACTED]");
        // Also where the text is cut.
        let text = format!("{} someone@example.com", "y ".repeat(MAX_STDERR_EXCERPT / 2 - 4));
        assert!(!excerpt(&text).contains("someone"), "{}", excerpt(&text));
    }
}
