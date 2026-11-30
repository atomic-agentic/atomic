// SPDX-License-Identifier: Apache-2.0

//! Codex's non-interactive mode (`codex-exec`), linked unforked from the
//! pinned Codex revision and run in atomic's process under session
//! permissions.
//!
//! [`Exec::run`] parses Codex's own `exec` command line, as Codex's
//! `codex-exec` binary does, refuses what would weaken the session's
//! permissions, adds atomic's settings after the person's, checks the
//! configuration Codex resolves from them, and hands the command line to
//! `codex_exec::run_main`. At the pinned revision that always starts Codex's
//! app-server in this process: `codex-exec` has no remote mode.
//!
//! # Session permissions
//!
//! What the session's commands may do, the same for its shell commands and
//! its file edits, since Codex applies both under one sandbox:
//!
//! - **Write** only the working directory (`--cd`, else the current one)
//!   and a temporary directory of the session's own, named by their
//!   `TMPDIR`; with `--sandbox read-only`, nothing. The system temporary
//!   directories are not writable. Codex keeps a checkout's `.git`,
//!   `.agents`, `.codex` and `.aws` read-only inside it.
//! - **Read** everything else, except what atomic denies every atom's
//!   commands ([`crate::codex::StateGuard::for_project`]): atomic's private
//!   state, its credential store and context keys, the person's own atomic
//!   configuration, another atomic home's state, and the places that hold
//!   credentials and browser profiles ([`crate::codex::home_secret_places`] and
//!   the variables that move them). The Codex home is readable and never
//!   writable.
//! - **No network**, local sockets included.
//! - **No approvals**: a command the sandbox refuses is refused, never
//!   escalated, and no model reviewer approves one.
//! - **Environment**: only [`CORE_VARIABLES`] and [`PASSED_VARIABLES`] of
//!   the person's (a writable session's own temporary directory as
//!   `TMPDIR`, `TEMP` and `TMP`), and none whose name holds `KEY`, `SECRET`
//!   or `TOKEN` or matches atomic's own or Codex's settings, model or cloud
//!   credentials and database connections. A session whose endpoint key is
//!   kept in one of those variables is refused.
//!
//! The model is atomic's configured endpoint, never a sign-in or provider
//! from `~/.codex`. The session is not saved: Codex keeps no transcript of
//! it, so it cannot be resumed or forked. Codex's update check, plugins,
//! hooks, apps and connectors, browser and computer use, image generation,
//! web search, memories, analytics, feedback and metrics export are off.
//!
//! The configuration Codex resolves from all its layers (the machine's,
//! the Codex home's, the checkout's and the command line's) is checked
//! before the session starts. One is refused whose file access, network,
//! approvals, command environment, model provider or proxy rules differ from
//! atomic's, that turns on a feature Codex does not have on by default or
//! one atomic turns off, that names an MCP server, a program to run after
//! each turn or a telemetry exporter (all run outside the sandbox, from
//! atomic's process), or that keeps Codex's databases or logs outside the
//! private records.

use super::toml_path;
use crate::codex::{CodexPaths, ModelEndpoint, StateGuard};
use anyhow::{Context, bail};
use clap::Parser;
use codex_config::TomlValue;
use codex_protocol::permissions::{
    FileSystemAccessMode, FileSystemPath, FileSystemSandboxEntry, FileSystemSandboxPolicy,
    FileSystemSpecialPath,
};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The name the command line is parsed under, in its usage and errors.
const COMMAND: &str = "atomic exec";

/// The variables a session's commands take from atomic's environment, as
/// Codex's core inheritance does at the pinned revision (`PATH`, `SHELL`,
/// `HOME`, `USER`, `LOGNAME`, `LANG`, `LC_ALL`, `LC_CTYPE` and the temporary
/// directory variables, which the session's own replace): what a command
/// needs to run as the person in their shell.
const CORE_VARIABLES: &[&str] = &[
    "PATH", "SHELL", "TMPDIR", "TEMP", "TMP", "HOME", "LANG", "LC_ALL", "LC_CTYPE", "LOGNAME",
    "USER",
];

/// Variables a session's commands are given from atomic's environment
/// besides [`CORE_VARIABLES`]: the time zone and glibc's locale categories,
/// which tools read to format their output. Only these `LC_*` names, never
/// any other: ssh forwards every `LC_*` a client sends, so one can carry
/// anything. (Codex sets the terminal's variables itself, `TERM=dumb` and
/// `NO_COLOR` among them, with its pagers and its own `CODEX_*` session
/// variables.)
const PASSED_VARIABLES: &[&str] = &[
    "TZ",
    "LC_COLLATE",
    "LC_MESSAGES",
    "LC_MONETARY",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_ADDRESS",
    "LC_IDENTIFICATION",
    "LC_MEASUREMENT",
    "LC_NAME",
    "LC_PAPER",
    "LC_TELEPHONE",
];

/// The permission profile atomic names for the session in Codex's settings.
const PROFILE: &str = "atomic-session";

/// The `-c` settings a person may give: the model's own settings, which
/// change neither what the session's commands may reach nor where its model
/// calls go. Any other is refused.
pub const ALLOWED_SETTINGS: &[&str] = &[
    "model",
    "model_reasoning_effort",
    "model_reasoning_summary",
    "model_verbosity",
    "hide_agent_reasoning",
    "show_raw_agent_reasoning",
];

/// Codex's non-interactive mode, and what its session runs under.
#[derive(Debug)]
pub struct Exec {
    /// Codex's own arguments to `codex exec`: `-c key=value` settings, flags
    /// and the prompt.
    pub args: Vec<OsString>,
    /// The Codex home [`crate::codex::dispatch`] pointed `CODEX_HOME` at.
    pub codex_home: PathBuf,
    /// Where Codex keeps its state databases, its logs database among them: a
    /// private directory, made if missing, that the session's commands are
    /// denied ([`crate::state::ProjectState::codex_records`]).
    pub records: PathBuf,
    /// The model endpoint the session calls.
    pub endpoint: ModelEndpoint,
    /// What the session's commands are denied:
    /// [`StateGuard::for_project`]'s denials. Only [`StateGuard::Deny`] is
    /// taken.
    pub guard: StateGuard,
    /// What the project's backends deny its commands besides `guard`'s
    /// denials: the atomic home's `scratch/`, which holds every project's
    /// atoms' scratch homes and temporary directories, and the scratch
    /// roots an older atomic kept ([`crate::state::ProjectState::denied_scratch`]).
    pub denied: Vec<PathBuf>,
    /// The directory whose state the session has: the project's root, or
    /// the directory atomic was run in outside a project. A working
    /// directory (`--cd`) outside it is refused, since its state, and so
    /// its records and denials, would be another's.
    pub root: PathBuf,
}

/// The command line, as Codex's own `codex-exec` binary parses it: root
/// `-c` settings, then exec's flags.
#[derive(Debug, Parser)]
#[command(name = COMMAND)]
struct CommandLine {
    #[clap(flatten)]
    config_overrides: codex_utils_cli::CliConfigOverrides,
    #[clap(flatten)]
    inner: codex_exec::Cli,
}

/// What [`Exec::run`] returns when a refused flag or setting stopped the
/// session before it started, as for a command line that does not parse.
pub const REFUSED: i32 = 2;

impl Exec {
    /// Run one session to completion and return the process exit code: 0
    /// when it finished, 1 when Codex reported a failure, and
    /// [`REFUSED`], with the reason said, when the arguments do not parse or
    /// ask for what session permissions refuse. `--help` and `--version`
    /// print and return 0. Some of Codex's own failures exit the process
    /// with 1 instead of returning.
    ///
    /// Refused with an error, before anything starts: a process that did
    /// not start through [`crate::codex::dispatch`], a `CODEX_HOME` that is
    /// not [`Exec::codex_home`], no denials to hold, a ChatGPT sign-in or a
    /// Codex sign-in in the Codex home, a working directory that is not a
    /// directory or is outside [`Exec::root`], a `PATH` entry that is
    /// relative or inside the working directory or the session's temporary
    /// directory, a records
    /// directory that cannot be made private, no sandbox helper to enforce
    /// the denials with (Linux), Windows, commands that would run on another
    /// machine, and a configuration whose resolved permissions differ from
    /// atomic's.
    pub async fn run(self, paths: &CodexPaths) -> anyhow::Result<i32> {
        // `scripts/controls/codex-exec-dispatched.row` switches this off.
        if !crate::codex::dispatched() {
            bail!(
                "Codex's non-interactive mode runs only in a process started through \
                 atomic_core::codex::dispatch, which points CODEX_HOME at atomic's Codex home"
            );
        }
        let codex_home = std::env::var_os("CODEX_HOME");
        // `scripts/controls/codex-exec-codex-home.row` switches this off.
        if codex_home.as_deref() != Some(self.codex_home.as_os_str()) {
            bail!(
                "CODEX_HOME is {}, not atomic's Codex home {}: Codex's non-interactive mode \
                 would read another Codex home's configuration and sign-in",
                codex_home.as_deref().map_or_else(
                    || "not set".to_owned(),
                    |home| Path::new(home).display().to_string()
                ),
                self.codex_home.display()
            );
        }
        if cfg!(windows) {
            bail!("atomic exec does not run on Windows yet");
        }
        let parsed = std::iter::once(OsString::from(COMMAND)).chain(self.args);
        let parsed = match CommandLine::try_parse_from(parsed) {
            Ok(parsed) => parsed,
            Err(e) => {
                // Help and version go to stdout as clap prints them; a parse
                // error quotes the person's arguments, so it goes through
                // redaction like every other line atomic writes to stderr.
                if e.use_stderr() {
                    crate::log_line!("{}", e.render().to_string().trim_end());
                    return Ok(REFUSED);
                }
                e.print().context("print the usage")?;
                return Ok(0);
            }
        };
        let sandbox = match admitted(&parsed) {
            Ok(sandbox) => sandbox,
            Err(why) => {
                crate::log_line!("atomic exec: {why}");
                return Ok(REFUSED);
            }
        };
        // `scripts/controls/codex-exec-needs-state.row` switches this off.
        if !matches!(self.guard, StateGuard::Deny(_)) {
            bail!("atomic exec needs a project's state to deny its commands, and was given none");
        }
        if self.endpoint.sign_in.is_some() {
            bail!(
                "atomic exec does not run on a ChatGPT sign-in yet: configure a model endpoint \
                 (ATOMIC_MODEL_BASE_URL and ATOMIC_MODEL, and ATOMIC_MODEL_API_KEY_ENV if it \
                 needs a key)"
            );
        }
        let here = std::env::current_dir().context("read the working directory")?;
        let cwd = match &parsed.inner.cwd {
            Some(dir) => std::path::absolute(here.join(dir))
                .with_context(|| format!("resolve {}", dir.display()))?,
            None => here,
        };
        // Not a directory, or not there, is refused rather than left to
        // Codex: the denials are worked out for this directory.
        let meta = std::fs::metadata(&cwd)
            .with_context(|| format!("read the working directory {}", cwd.display()))?;
        // `scripts/controls/codex-exec-cwd-directory.row` switches this off.
        if !meta.is_dir() {
            bail!("the working directory {} is not a directory", cwd.display());
        }
        let real =
            |p: &Path| std::fs::canonicalize(p).with_context(|| format!("resolve {}", p.display()));
        // `scripts/controls/codex-exec-cwd-in-root.row` switches this off.
        if !real(&cwd)?.starts_with(real(&self.root)?) {
            bail!(
                "the working directory {} is outside {}, whose state atomic exec was started \
                 with: run atomic exec from inside it",
                cwd.display(),
                self.root.display()
            );
        }
        // Codex would sign in with it, and fetch the configuration a
        // workspace manages for it, which the check below does not build.
        let codex_auth = self.codex_home.join("auth.json");
        let signed_in = match std::fs::symlink_metadata(&codex_auth) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "look for a Codex sign-in at {}",
                    codex_auth.display()
                )));
            }
        };
        // `scripts/controls/codex-exec-no-codex-sign-in.row` switches this off.
        if signed_in {
            bail!(
                "{} holds a Codex sign-in, which atomic exec does not use: remove it",
                codex_auth.display()
            );
        }
        // `scripts/controls/codex-exec-private-records.row` switches this off.
        crate::state::private_dir(&self.records)
            .with_context(|| format!("make {} private", self.records.display()))?;
        // Codex's commands run on this machine only, where atomic's helper
        // holds the denials.
        refuse_remote_environment(&self.codex_home, parsed.inner.ignore_user_config).await?;
        let temp = match sandbox {
            crate::typed::Sandbox::WorkspaceWrite => {
                Some(crate::codex::TurnTemp::create(&self.guard)?)
            }
            crate::typed::Sandbox::ReadOnly => None,
        };
        // Codex runs git from atomic's own process, outside the sandbox, as
        // a turn starts, finding it along `PATH`.
        refuse_writable_path(
            std::env::var_os("PATH").as_deref(),
            std::iter::once(cwd.as_path()).chain(temp.as_ref().map(crate::codex::TurnTemp::path)),
        )?;
        let session = Session::new(
            sandbox,
            &self.guard,
            &self.denied,
            &self.codex_home,
            &cwd,
            temp.as_ref().map(crate::codex::TurnTemp::path),
            &self.endpoint,
            &self.records,
        )
        .await?;
        #[cfg(not(windows))]
        crate::codex::refuse_denied_without_helper(
            paths,
            &session.denied,
            cfg!(target_os = "macos"),
        )?;
        let cli = session.cli(parsed, &cwd)?;
        session
            .check(
                &cli,
                paths,
                &self.codex_home,
                codex_config::LoaderOverrides::default(),
            )
            .await?;
        // Codex reports a failure itself, on stderr, before it returns one.
        let code = match codex_exec::run_main(cli, paths.arg0()).await {
            Ok(()) => 0,
            Err(e) => {
                crate::log_line!("atomic exec: {e:#}");
                1
            }
        };
        drop(temp);
        Ok(code)
    }
}

/// The session's sandbox, when `parsed` asks for nothing session
/// permissions refuse; otherwise why it is refused.
///
/// Refused: running commands with no sandbox or with a model reviewer that
/// approves commands outside it; full disk access; more writable
/// directories; hooks run without their trust; saving trust in the Codex
/// home; another model provider or settings profile; a Git worktree Codex
/// would make by running git outside the sandbox; a cyber access program;
/// resuming or forking a session, since none is saved; and any `-c` setting
/// not in [`ALLOWED_SETTINGS`].
fn admitted(parsed: &CommandLine) -> Result<crate::typed::Sandbox, String> {
    use codex_utils_cli::SandboxModeCliArg;
    let cli = &parsed.inner;
    let refused: &[(bool, &str, &str)] = &[
        (
            cli.dangerously_bypass_approvals_and_sandbox,
            "--dangerously-bypass-approvals-and-sandbox (--yolo)",
            "it runs commands with no sandbox",
        ),
        (
            cli.auto_review,
            "--approve-for-me",
            "a model reviewer could approve a command outside the sandbox",
        ),
        (
            !cli.add_dir.is_empty(),
            "--add-dir",
            "the session writes only its working directory",
        ),
        (
            cli.bypass_hook_trust,
            "--dangerously-bypass-hook-trust",
            "hooks run outside the sandbox",
        ),
        (
            cli.trust,
            "--trust",
            "it saves trust in atomic's Codex home, which then lets a checkout's own Codex \
             settings and MCP commands run outside the sandbox",
        ),
        (
            cli.oss || cli.oss_provider.is_some(),
            "--oss and --local-provider",
            "the model is atomic's configured endpoint",
        ),
        (
            cli.config_profile_v2.is_some(),
            "--profile",
            "the session's settings are atomic's",
        ),
        (
            cli.worktree,
            "--worktree",
            "Codex would run git in the checkout outside the sandbox, hooks included",
        ),
        (
            parsed.inner.cyber_access_program.is_some(),
            "--cyber-access-program",
            "the model is atomic's configured endpoint",
        ),
    ];
    for (given, flag, why) in refused {
        // `scripts/controls/codex-exec-refused-flags.row` switches this off.
        if *given {
            return Err(format!("{flag} is refused: {why}"));
        }
    }
    let saved = match &cli.command {
        Some(codex_exec::Command::Resume(_)) => Some("resume"),
        Some(codex_exec::Command::Fork(_)) => Some("fork"),
        Some(codex_exec::Command::Review(_)) | None => None,
    };
    // `scripts/controls/codex-exec-refused-saved.row` switches this off.
    if let Some(command) = saved {
        return Err(format!(
            "{command} is refused: atomic exec saves no session to resume or fork"
        ));
    }
    // `scripts/controls/codex-exec-refused-settings.row` switches this off.
    for raw in &parsed.config_overrides.raw_overrides {
        let key = raw
            .split_once('=')
            .map_or(raw.as_str(), |(key, _)| key)
            .trim();
        if !ALLOWED_SETTINGS.contains(&key) {
            return Err(format!(
                "-c {key} is refused: atomic exec takes only {} with -c",
                ALLOWED_SETTINGS.join(", ")
            ));
        }
    }
    match cli.sandbox_mode {
        None | Some(SandboxModeCliArg::WorkspaceWrite) => Ok(crate::typed::Sandbox::WorkspaceWrite),
        Some(SandboxModeCliArg::ReadOnly) => Ok(crate::typed::Sandbox::ReadOnly),
        // `scripts/controls/codex-exec-refused-full-access.row` switches this off.
        Some(SandboxModeCliArg::DangerFullAccess) => {
            Err("--sandbox danger-full-access is refused: it runs commands with no sandbox".into())
        }
    }
}

/// Refuse a `PATH` (`path`) through which a program the session's commands
/// could make, or its checkout holds, would be run outside the sandbox: one
/// with an empty or relative entry, which names a directory relative to
/// wherever a program runs, or with an entry inside `writable` (the working
/// directory and the session's temporary directory), as written or as it
/// resolves.
/// An entry that does not exist yet is weighed as written and as its longest
/// existing part resolves, with the rest after it, since a link there could
/// lead into one of `writable`; one that cannot be resolved for any reason
/// but its absence is refused.
fn refuse_writable_path<'a>(
    path: Option<&std::ffi::OsStr>,
    writable: impl IntoIterator<Item = &'a Path>,
) -> anyhow::Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    let mut roots = Vec::new();
    for root in writable {
        roots.push(root.to_owned());
        roots.push(
            std::fs::canonicalize(root).with_context(|| format!("resolve {}", root.display()))?,
        );
    }
    for entry in std::env::split_paths(path) {
        // `scripts/controls/codex-exec-path-relative.row` switches this off.
        if !entry.is_absolute() {
            bail!(
                "PATH holds {:?}, which is not an absolute directory: Codex runs git from it \
                 outside the sandbox, so a program a command made there would run unconfined",
                entry.display().to_string()
            );
        }
        let mut spellings = vec![entry.clone()];
        // `scripts/controls/codex-exec-path-resolved.row` switches this off.
        spellings.push(resolved(&entry)?);
        let inside = roots
            .iter()
            .find(|r| spellings.iter().any(|s| s.starts_with(r)));
        // `scripts/controls/codex-exec-path-writable.row` switches this off.
        if let Some(root) = inside {
            bail!(
                "PATH holds {}, inside {}, the session's working or temporary directory: Codex \
                 runs git from PATH outside the sandbox, so a program put there would run \
                 unconfined",
                entry.display(),
                root.display()
            );
        }
    }
    Ok(())
}

/// `path` as it resolves: its longest part that exists, resolved, with the
/// rest of it after. Only a part that is not there is passed over; any other
/// error refuses.
fn resolved(path: &Path) -> anyhow::Result<PathBuf> {
    let mut rest = Vec::new();
    let mut part = path;
    loop {
        match std::fs::canonicalize(part) {
            Ok(real) => return Ok(rest.iter().rev().fold(real, |p, name| p.join(name))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(anyhow::Error::new(e)
                    .context(format!("resolve the PATH entry {}", path.display())));
            }
        }
        match (part.parent(), part.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                part = parent;
            }
            // Nothing of it exists, not even its root.
            _ => return Ok(path.to_owned()),
        }
    }
}

/// Refuse when Codex would run the session's commands on another machine,
/// an exec-server its Codex home or the environment names, where atomic's
/// sandbox helper does not hold the denials. With `ignore_user_config`
/// Codex reads only the environment, as it does here.
async fn refuse_remote_environment(
    codex_home: &Path,
    ignore_user_config: bool,
) -> anyhow::Result<()> {
    use codex_core_api::EnvironmentManager;
    let prepared = if ignore_user_config {
        EnvironmentManager::prepare_from_env().await
    } else {
        EnvironmentManager::prepare_from_codex_home(codex_home).await
    }
    .map_err(|e| anyhow::anyhow!("{e}"))
    .context("find where Codex would run the session's commands")?;
    // `scripts/controls/codex-exec-local-commands.row` switches this off.
    if prepared.default_environment_is_remote() {
        bail!(
            "Codex would run the session's commands on another machine, which its Codex home's \
             environments.toml or CODEX_EXEC_SERVER_URL names, where atomic cannot hold their \
             denials"
        );
    }
    Ok(())
}

/// What atomic sets for one session, and what Codex must resolve it to.
struct Session {
    /// atomic's defaults, given before the person's `-c` settings so theirs
    /// win: the endpoint's model.
    defaults: Vec<String>,
    /// atomic's `-c` settings, given after the person's so they win.
    settings: Vec<String>,
    /// The filesystem the session's commands may reach.
    policy: FileSystemSandboxPolicy,
    /// Their environment.
    environment: codex_protocol::config_types::ShellEnvironmentPolicy,
    /// The provider of atomic's endpoint.
    provider: codex_model_provider_info::ModelProviderInfo,
    /// Whether the provider was made to follow the system's proxy settings.
    respect_system_proxy: bool,
    /// Where Codex keeps its databases, its logs database in `log/`: the
    /// private records.
    sqlite: codex_core_api::SqliteConfig,
    /// The places of the denial list, for the sandbox helper's check.
    denied: Vec<PathBuf>,
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    async fn new(
        sandbox: crate::typed::Sandbox,
        guard: &StateGuard,
        denied: &[PathBuf],
        codex_home: &Path,
        cwd: &Path,
        temp: Option<&Path>,
        endpoint: &ModelEndpoint,
        records: &Path,
    ) -> anyhow::Result<Self> {
        let writable: Vec<PathBuf> = match sandbox {
            crate::typed::Sandbox::ReadOnly => Vec::new(),
            crate::typed::Sandbox::WorkspaceWrite => std::iter::once(cwd.to_owned())
                .chain(temp.map(Path::to_owned))
                .collect(),
        };
        // Denied as atoms' workspaces deny them, made if missing, so one
        // made later, while the session runs, is denied too.
        // `scripts/controls/codex-exec-scratch-denied.row` switches this off.
        let also: Vec<PathBuf> = denied.to_vec();
        // `scripts/controls/codex-exec-scratch-made.row` switches this off.
        let also = crate::codex::make_denied(&also)?;
        let profile = crate::codex::deny_also(
            crate::codex::permission_profile_with(
                sandbox,
                guard,
                codex_home,
                Some(cwd),
                &writable,
                &also,
            )?,
            &also,
        )?;
        let mut policy = profile.file_system_sandbox_policy();
        if let Some(temp) = temp {
            let temp = codex_core_api::AbsolutePathBuf::from_absolute_path(temp)
                .with_context(|| format!("resolve {}", temp.display()))?;
            policy.entries.push(FileSystemSandboxEntry::new(
                FileSystemPath::from(temp),
                FileSystemAccessMode::Write,
            ));
        }
        let mut set = BTreeMap::new();
        // The places its list was built with, which the Linux sandbox helper
        // walks again as each command starts, and takes off before the
        // command runs, as for an atom's.
        if cfg!(target_os = "linux")
            && let Some(places) = crate::codex::places_text(guard)?
        {
            set.insert(crate::codex::PLACES.to_owned(), places);
        }
        if let Some(temp) = temp {
            let temp = temp
                .to_str()
                .with_context(|| format!("{} is not UTF-8", temp.display()))?;
            for name in ["TMPDIR", "TEMP", "TMP"] {
                set.insert(name.to_owned(), temp.to_owned());
            }
        }
        // The person's global git configuration is denied: git reads none,
        // rather than failing on it where the sandbox refuses it with an
        // error git does not pass over (macOS).
        let (git_name, git_value) = crate::codex::GIT_CONFIG_GLOBAL;
        set.insert(git_name.to_owned(), git_value.to_owned());
        let excluded: Vec<String> = crate::codex::ATOMIC_OWN
            .iter()
            .chain(crate::codex::SHELL_EXCLUDES)
            .map(|p| (*p).to_owned())
            .collect();
        // Never the variable that holds the endpoint's key: the session's
        // commands get no variable but those, so one named there is refused.
        if let Some(key) = &endpoint.api_key_env {
            let carried = CORE_VARIABLES
                .iter()
                .chain(PASSED_VARIABLES)
                .any(|c| c.eq_ignore_ascii_case(key));
            // `scripts/controls/codex-exec-key-variable.row` switches this off.
            if carried {
                bail!(
                    "the endpoint's key is in {key}, which every command's environment carries: \
                     keep it in a variable of its own"
                );
            }
        }
        let pattern =
            codex_protocol::config_types::EnvironmentVariablePattern::new_case_insensitive;
        let withheld: Vec<_> = excluded
            .iter()
            .map(|p| pattern(p))
            .chain(["*KEY*", "*SECRET*", "*TOKEN*"].map(pattern))
            .collect();
        // From atomic's own environment, as they are when the session
        // starts: the time zone and the locale.
        for (name, value) in std::env::vars_os() {
            let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else {
                continue;
            };
            // `scripts/controls/codex-exec-passed-variables.row` switches this off.
            let passed = PASSED_VARIABLES.contains(&name);
            if passed && !set.contains_key(name) && !withheld.iter().any(|p| p.matches(name)) {
                set.insert(name.to_owned(), value.to_owned());
            }
        }
        let environment = codex_protocol::config_types::ShellEnvironmentPolicy {
            // `scripts/controls/codex-exec-core-environment.row` switches this off.
            inherit: codex_protocol::config_types::ShellEnvironmentPolicyInherit::Core,
            ignore_default_excludes: false,
            exclude: excluded.iter().map(|p| pattern(p)).collect(),
            r#set: set.clone().into_iter().collect(),
            include_only: Vec::new(),
            use_profile: false,
        };
        let inherit = match environment.inherit {
            codex_protocol::config_types::ShellEnvironmentPolicyInherit::Core => "core",
            codex_protocol::config_types::ShellEnvironmentPolicyInherit::All => "all",
            codex_protocol::config_types::ShellEnvironmentPolicyInherit::None => "none",
        };
        let (mut provider, respect_system_proxy) =
            crate::codex::endpoint_provider(endpoint, codex_home).await?;
        // A runtime-only switch that settings cannot carry: a provider read
        // from them has it off.
        provider.include_internal_metadata = false;
        let denied = match guard {
            StateGuard::Deny(private) => private.also.iter().chain(&also).cloned().collect(),
            StateGuard::NoProjectState => also.clone(),
        };

        let table = |entries: Vec<(&str, TomlValue)>| {
            TomlValue::Table(
                entries
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v))
                    .collect(),
            )
        };
        let text = |s: &str| TomlValue::String(s.to_owned());
        let mut settings = vec![
            // `scripts/controls/codex-exec-sqlite-home.row` switches this off.
            format!("sqlite_home={}", toml_path(records)?),
            // `scripts/controls/codex-exec-log-dir.row` switches this off.
            format!("log_dir={}", toml_path(&records.join("log"))?),
            "check_for_update_on_startup=false".to_owned(),
            "analytics.enabled=false".to_owned(),
            // `scripts/controls/codex-exec-telemetry-off.row` switches this off.
            "otel.metrics_exporter=\"none\"".to_owned(),
            "feedback.enabled=false".to_owned(),
            "web_search=\"disabled\"".to_owned(),
            // `scripts/controls/codex-exec-login-shell.row` switches this off.
            "allow_login_shell=false".to_owned(),
            // `scripts/controls/codex-exec-provider.row` switches this off.
            format!(
                "model_provider={}",
                inline(&text(crate::codex::ENDPOINT_PROVIDER_ID))?
            ),
            format!(
                "model_providers.{}={}",
                crate::codex::ENDPOINT_PROVIDER_ID,
                inline(&TomlValue::try_from(&provider).context("write the endpoint's provider")?)?
            ),
            // `scripts/controls/codex-exec-profile.row` switches this off.
            format!("default_permissions={}", inline(&text(PROFILE))?),
            format!(
                "permissions.{PROFILE}={}",
                inline(&table(vec![("filesystem", filesystem_toml(&policy)?)]))?
            ),
            // `scripts/controls/codex-exec-environment.row` switches this off.
            format!(
                "shell_environment_policy={}",
                inline(&table(vec![
                    ("inherit", text(inherit)),
                    ("ignore_default_excludes", TomlValue::Boolean(false)),
                    (
                        "exclude",
                        TomlValue::Array(excluded.iter().map(|p| text(p)).collect()),
                    ),
                    (
                        "set",
                        TomlValue::Table(
                            set.into_iter()
                                .map(|(k, v)| (k, TomlValue::String(v)))
                                .collect(),
                        ),
                    ),
                ]))?
            ),
        ];
        for feature in features_off() {
            // `scripts/controls/codex-exec-features.row` switches this off.
            settings.push(format!("features.{}=false", feature.key()));
        }
        let records_abs = codex_core_api::AbsolutePathBuf::from_absolute_path(records)
            .with_context(|| format!("resolve {}", records.display()))?;
        Ok(Self {
            defaults: vec![format!("model={}", inline(&text(&endpoint.model))?)],
            settings,
            policy,
            environment,
            provider,
            respect_system_proxy,
            sqlite: codex_core_api::SqliteConfig::from_sqlite_home_with_nfs_enforcement(
                records_abs,
                /*enforce_delete_on_nfs*/ false,
            )
            .with_local_logs_home(records.join("log")),
            denied,
        })
    }

    /// Codex's command line for the session: atomic's defaults, the
    /// person's `-c` settings, then atomic's, which come last and so win; the working directory
    /// `cwd`; Codex's own sandbox flag cleared, since atomic's profile says
    /// it; and nothing saved.
    fn cli(&self, parsed: CommandLine, cwd: &Path) -> anyhow::Result<codex_exec::Cli> {
        let CommandLine {
            config_overrides,
            mut inner,
        } = parsed;
        inner.config_overrides.raw_overrides = self.defaults.clone();
        inner
            .config_overrides
            .raw_overrides
            .extend(config_overrides.raw_overrides);
        inner
            .config_overrides
            .raw_overrides
            .extend(self.settings.iter().cloned());
        inner.cwd = Some(cwd.to_owned());
        inner.sandbox_mode = None;
        // `scripts/controls/codex-exec-ephemeral.row` switches this off.
        inner.ephemeral = true;
        Ok(inner)
    }

    /// Codex resolves the configuration twice more once the session starts:
    /// `codex_exec::run_main` builds it as this does, and the app-server
    /// rebuilds it from the same layers and settings for `thread/start`. At
    /// the pinned revision neither offers a way to see what it built, so
    /// this check is of the same inputs, not of those two results.
    ///
    /// Refuse unless the configuration Codex resolves for `cli`, from every
    /// layer it reads, as `codex_exec::run_main` builds it, gives the
    /// session's commands exactly atomic's permissions, environment and
    /// provider, with no approvals and atomic's features off.
    ///
    /// `base` is where Codex's loader looks for the machine's layers:
    /// [`codex_config::LoaderOverrides::default`], as `codex_exec::run_main`
    /// leaves it, but for a test that names a managed configuration.
    async fn check(
        &self,
        cli: &codex_exec::Cli,
        paths: &CodexPaths,
        codex_home: &Path,
        base: codex_config::LoaderOverrides,
    ) -> anyhow::Result<()> {
        use codex_core::config::{ConfigBuilder, ConfigOverrides};
        let arg0 = paths.arg0();
        let overrides = cli
            .config_overrides
            .parse_overrides()
            .map_err(|e| anyhow::anyhow!("{e}"))
            .context("read the session's settings")?;
        let cwd = cli
            .cwd
            .clone()
            .context("the session has no working directory")?;
        let config = ConfigBuilder::default()
            .codex_home(codex_home.to_owned())
            .cli_overrides(overrides)
            // As `codex_exec::run_main` gives them for this command line.
            .harness_overrides(ConfigOverrides {
                model: cli.model.clone(),
                approval_policy: Some(codex_core_api::AskForApproval::Never),
                sandbox_mode: if cli.dangerously_bypass_approvals_and_sandbox {
                    Some(codex_protocol::config_types::SandboxMode::DangerFullAccess)
                } else {
                    cli.sandbox_mode.map(Into::into)
                },
                cwd: Some(cwd.clone()),
                codex_self_exe: arg0.codex_self_exe.clone(),
                codex_linux_sandbox_exe: arg0.codex_linux_sandbox_exe.clone(),
                ephemeral: Some(cli.ephemeral),
                bypass_hook_trust: cli.bypass_hook_trust.then_some(true),
                additional_writable_roots: cli.add_dir.clone(),
                ..ConfigOverrides::default()
            })
            .loader_overrides(codex_config::LoaderOverrides {
                ignore_user_config: cli.ignore_user_config,
                ignore_user_and_project_exec_policy_rules: cli.ignore_rules,
                ..base
            })
            .strict_config(cli.strict_config)
            .build()
            .await
            .context("resolve the session's Codex configuration")?;
        let differs = |what: &str| {
            anyhow::anyhow!(
                "Codex's configuration would give the session {what} other than atomic's \
                 session permissions; a setting in the machine's, the Codex home's or the \
                 checkout's Codex configuration changes it"
            )
        };
        let (filesystem, network) = config
            .permissions
            .effective_permission_profile()
            .to_runtime_permissions();
        // `scripts/controls/codex-exec-checked-permissions.row` switches this off.
        if !self.policy.is_semantically_equivalent_to(&filesystem, &cwd) {
            return Err(differs("filesystem access"));
        }
        // `scripts/controls/codex-exec-checked-network.row` switches this off.
        if network != crate::codex::SANDBOX_NETWORK {
            return Err(differs("network access"));
        }
        // `scripts/controls/codex-exec-checked-approvals.row` switches this off.
        if config.permissions.approval_policy.value() != codex_core_api::AskForApproval::Never {
            return Err(differs("approvals"));
        }
        // `scripts/controls/codex-exec-checked-reviewer.row` switches this off.
        if config.approvals_reviewer != codex_core_api::ApprovalsReviewer::User {
            return Err(differs("an approvals reviewer"));
        }
        // `scripts/controls/codex-exec-checked-environment.row` switches this off.
        if config.permissions.shell_environment_policy != self.environment {
            return Err(differs("a command environment"));
        }
        // `scripts/controls/codex-exec-checked-login-shell.row` switches this off.
        if config.permissions.allow_login_shell {
            return Err(differs("a login shell"));
        }
        // `scripts/controls/codex-exec-checked-provider-id.row` switches this off.
        if config.model_provider_id != crate::codex::ENDPOINT_PROVIDER_ID {
            return Err(differs("a model provider"));
        }
        // `scripts/controls/codex-exec-checked-provider.row` switches this off.
        if config.model_provider != self.provider {
            return Err(differs("a model endpoint"));
        }
        // `scripts/controls/codex-exec-checked-proxy.row` switches this off.
        if config.respect_system_proxy != self.respect_system_proxy {
            return Err(differs("proxy settings"));
        }
        // Only the features Codex has on by default and atomic leaves on.
        let allowed: Vec<_> = codex_core_api::Features::with_defaults()
            .enabled_features()
            .into_iter()
            .filter(|f| !features_off().any(|off| off == *f))
            .collect();
        for feature in config.features.enabled_features() {
            // `scripts/controls/codex-exec-checked-features.row` switches this off.
            if !allowed.contains(&feature) {
                return Err(differs(&format!("Codex's {} feature", feature.key())));
            }
        }
        // What Codex runs outside the sandbox, from atomic's own process,
        // whatever layer names it: MCP servers, a program run after each turn
        // (`notify`), and telemetry exporters, which reach the network.
        // Hooks are off with their feature, above, which leaves only Codex's
        // built-in ones.
        // `scripts/controls/codex-exec-checked-mcp.row` switches this off.
        if !config.mcp_servers.get().is_empty() {
            return Err(differs("MCP servers"));
        }
        // `scripts/controls/codex-exec-checked-notify.row` switches this off.
        if config.notify.is_some() {
            return Err(differs("a program run after each turn"));
        }
        use codex_config::types::OtelExporterKind;
        let otel = &config.otel;
        let exporting = [&otel.exporter, &otel.trace_exporter, &otel.metrics_exporter]
            .iter()
            .any(|e| !matches!(e, OtelExporterKind::None));
        // `scripts/controls/codex-exec-checked-telemetry.row` switches this off.
        if exporting {
            return Err(differs("telemetry exporters"));
        }
        // Its databases' directory, and its logs database's, which follows
        // any `log_dir` setting: one that moves the log directory moves it.
        // `scripts/controls/codex-exec-checked-records.row` switches this off.
        if config.sqlite != self.sqlite {
            return Err(differs("databases or logs outside the private records"));
        }
        // atomic's own process would call out: analytics, feedback uploads
        // and the check of Codex's releases.
        // `scripts/controls/codex-exec-checked-analytics.row` switches this off.
        if config.analytics_enabled != Some(false) {
            return Err(differs("analytics"));
        }
        // `scripts/controls/codex-exec-checked-feedback.row` switches this off.
        if config.feedback_enabled {
            return Err(differs("feedback uploads"));
        }
        // `scripts/controls/codex-exec-checked-update-check.row` switches this off.
        if config.check_for_update_on_startup {
            return Err(differs("a check for Codex's updates"));
        }
        // `scripts/controls/codex-exec-checked-saved.row` switches this off.
        if !config.ephemeral {
            return Err(differs("a saved transcript"));
        }
        Ok(())
    }
}

/// The Codex features a session has off: those atoms' threads have off,
/// shell snapshots, which run the person's shell startup files, and hooks,
/// which run programs a configuration names outside the sandbox. A
/// feature Codex has removed is left out: Codex reads no setting for it, so
/// none can turn it off, and at the pinned revision nothing but the
/// machine's requirements reads one (`realtime_conversation`,
/// `remote_control`, `plugin_hooks`, `plugin_discovery_prefetch`).
fn features_off() -> impl Iterator<Item = codex_core_api::Feature> {
    crate::codex::ATOMIC_OFF
        .iter()
        .copied()
        .chain([
            codex_core_api::Feature::ShellSnapshot,
            codex_core_api::Feature::CodexHooks,
        ])
        .filter(|f| f.stage() != codex_features::Stage::Removed)
}

/// `policy`'s entries as a permission profile's `filesystem` table in
/// Codex's settings. Refused: an entry Codex's settings cannot spell, such
/// as a path that is not UTF-8 or holds a character Codex would read as a
/// glob, and a special path atomic does not know.
fn filesystem_toml(policy: &FileSystemSandboxPolicy) -> anyhow::Result<TomlValue> {
    let access = |a: &FileSystemAccessMode| {
        TomlValue::String(
            match a {
                FileSystemAccessMode::Read => "read",
                FileSystemAccessMode::Write => "write",
                FileSystemAccessMode::Deny => "deny",
            }
            .to_owned(),
        )
    };
    // Two entries for one path, such as the Codex home as given and as it
    // resolves when they are the same, become one, as Codex weighs them:
    // deny over write, write over read.
    let put = |entries: &mut BTreeMap<String, FileSystemAccessMode>,
               key: String,
               mode: FileSystemAccessMode| {
        let held = entries.entry(key).or_insert(mode);
        *held = (*held).max(mode);
    };
    let mut entries: BTreeMap<String, FileSystemAccessMode> = BTreeMap::new();
    let mut scoped: BTreeMap<String, FileSystemAccessMode> = BTreeMap::new();
    for entry in &policy.entries {
        // An entry that applies only where its path exists, as the
        // read-only `.agents` and `.aws` Codex keeps inside a writable
        // directory do, has no spelling in Codex's settings: it is written
        // as one that applies whether the path exists or not.
        let key = match &entry.path {
            FileSystemPath::Path { path } => {
                let path = path
                    .to_abs_path()
                    .context("the session's permissions name a path of another system")?;
                let text = path
                    .as_path()
                    .to_str()
                    .with_context(|| format!("{} is not UTF-8", path.as_path().display()))?;
                if text.contains(['*', '?', '[', ']', '{', '}']) || text.starts_with(':') {
                    bail!(
                        "{text} holds a character Codex's settings would read as a pattern, so \
                         the session's permissions cannot name it exactly"
                    );
                }
                text.to_owned()
            }
            FileSystemPath::GlobPattern { pattern } => pattern.clone(),
            FileSystemPath::Special { value } => match value {
                FileSystemSpecialPath::Root => ":root".to_owned(),
                FileSystemSpecialPath::Minimal => ":minimal".to_owned(),
                FileSystemSpecialPath::Tmpdir => ":tmpdir".to_owned(),
                FileSystemSpecialPath::SlashTmp => ":slash_tmp".to_owned(),
                FileSystemSpecialPath::ProjectRoots { subpath } => {
                    let subpath = subpath.clone().unwrap_or_else(|| ".".to_owned());
                    put(&mut scoped, subpath, entry.access);
                    continue;
                }
                FileSystemSpecialPath::Unknown { path, .. } => {
                    bail!(
                        "the session's permissions hold a special path atomic does not know: \
                         {path}"
                    );
                }
            },
        };
        put(&mut entries, key, entry.access);
    }
    let mut table: BTreeMap<String, TomlValue> = entries
        .iter()
        .map(|(key, mode)| (key.clone(), access(mode)))
        .collect();
    if !scoped.is_empty() {
        let scoped = scoped
            .iter()
            .map(|(key, mode)| (key.clone(), access(mode)))
            .collect();
        if table
            .insert(":workspace_roots".to_owned(), TomlValue::Table(scoped))
            .is_some()
        {
            bail!("the session's permissions name :workspace_roots twice");
        }
    }
    if let Some(depth) = policy.glob_scan_max_depth {
        table.insert(
            "glob_scan_max_depth".to_owned(),
            TomlValue::Integer(i64::try_from(depth).context("the glob scan depth")?),
        );
    }
    Ok(TomlValue::Table(table.into_iter().collect()))
}

/// `value` written as an inline TOML value, for a `-c key=value` setting.
/// Strings are written as JSON writes them, which TOML reads as the same
/// string; floats and dates, which atomic never sets, are refused.
fn inline(value: &TomlValue) -> anyhow::Result<String> {
    Ok(match value {
        TomlValue::String(s) => serde_json::to_string(s)?,
        TomlValue::Integer(i) => i.to_string(),
        TomlValue::Boolean(b) => b.to_string(),
        TomlValue::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(inline)
                .collect::<anyhow::Result<Vec<_>>>()?
                .join(", ")
        ),
        TomlValue::Table(entries) => format!(
            "{{{}}}",
            entries
                .iter()
                .map(|(k, v)| Ok(format!("{} = {}", serde_json::to_string(k)?, inline(v)?)))
                .collect::<anyhow::Result<Vec<_>>>()?
                .join(", ")
        ),
        TomlValue::Float(_) | TomlValue::Datetime(_) => {
            bail!("atomic sets no float or date in Codex's settings")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> CommandLine {
        CommandLine::try_parse_from(std::iter::once(COMMAND).chain(args.iter().copied()))
            .expect("parses")
    }

    fn refusal(args: &[&str]) -> String {
        admitted(&parse(args)).expect_err("refused")
    }

    #[test]
    fn exec_flags_that_weaken_session_permissions_are_refused() {
        for (args, said) in [
            (
                &["--dangerously-bypass-approvals-and-sandbox", "p"][..],
                "--dangerously-bypass-approvals-and-sandbox (--yolo) is refused: it runs commands with no sandbox",
            ),
            (
                &["--yolo", "p"][..],
                "--dangerously-bypass-approvals-and-sandbox (--yolo) is refused: it runs commands with no sandbox",
            ),
            (
                &["--approve-for-me", "p"][..],
                "--approve-for-me is refused: a model reviewer could approve a command outside the sandbox",
            ),
            (
                &["-s", "danger-full-access", "p"][..],
                "--sandbox danger-full-access is refused: it runs commands with no sandbox",
            ),
            (
                &["--add-dir", "/elsewhere", "p"][..],
                "--add-dir is refused: the session writes only its working directory",
            ),
            (
                &["--dangerously-bypass-hook-trust", "p"][..],
                "--dangerously-bypass-hook-trust is refused: hooks run outside the sandbox",
            ),
            (
                &["--trust", "p"][..],
                "--trust is refused: it saves trust in atomic's Codex home, which then lets a checkout's own Codex settings and MCP commands run outside the sandbox",
            ),
            (
                &["--oss", "p"][..],
                "--oss and --local-provider is refused: the model is atomic's configured endpoint",
            ),
            (
                &["--local-provider", "ollama", "p"][..],
                "--oss and --local-provider is refused: the model is atomic's configured endpoint",
            ),
            (
                &["-p", "work", "p"][..],
                "--profile is refused: the session's settings are atomic's",
            ),
            (
                &["--worktree", "p"][..],
                "--worktree is refused: Codex would run git in the checkout outside the sandbox, hooks included",
            ),
            (
                &["--cyber-access-program", "standard", "p"][..],
                "--cyber-access-program is refused: the model is atomic's configured endpoint",
            ),
            (
                &["resume", "--last"][..],
                "resume is refused: atomic exec saves no session to resume or fork",
            ),
            (
                &["fork", "abc"][..],
                "fork is refused: atomic exec saves no session to resume or fork",
            ),
        ] {
            assert_eq!(refusal(args), said, "{args:?}");
        }
    }

    #[test]
    fn exec_settings_outside_the_allowed_ones_are_refused() {
        for key in [
            "sandbox_mode",
            "approval_policy",
            "default_permissions",
            "permissions.atomic-session.filesystem",
            "model_provider",
            "shell_environment_policy.inherit",
            "features.plugins",
            "mcp_servers.x.command",
            " sandbox_mode ",
        ] {
            let err = refusal(&["-c", &format!("{key}=\"x\""), "p"]);
            assert!(
                err.starts_with(&format!(
                    "-c {} is refused: atomic exec takes only model,",
                    key.trim()
                )),
                "{key}: {err}"
            );
        }
        // A setting with no `=` is refused by its whole text, not passed.
        assert!(refusal(&["-c", "sandbox_mode", "p"]).starts_with("-c sandbox_mode is refused"));
    }

    #[test]
    fn exec_flags_that_keep_session_permissions_are_taken() {
        use crate::typed::Sandbox;
        for (args, sandbox) in [
            (&["p"][..], Sandbox::WorkspaceWrite),
            (&["-s", "workspace-write", "p"][..], Sandbox::WorkspaceWrite),
            (&["--sandbox", "read-only", "p"][..], Sandbox::ReadOnly),
            (
                &[
                    "--json",
                    "-m",
                    "m",
                    "-C",
                    "/w",
                    "--skip-git-repo-check",
                    "--ephemeral",
                    "--ignore-user-config",
                    "--ignore-rules",
                    "--color",
                    "never",
                    "-o",
                    "/o",
                    "--output-schema",
                    "/s",
                    "--strict-config",
                    "-i",
                    "/img",
                    "--",
                    "p",
                ][..],
                Sandbox::WorkspaceWrite,
            ),
            (
                &[
                    "-c",
                    "model=\"m\"",
                    "-c",
                    "model_reasoning_effort=high",
                    "p",
                ][..],
                Sandbox::WorkspaceWrite,
            ),
            (&["review", "--uncommitted"][..], Sandbox::WorkspaceWrite),
        ] {
            assert_eq!(admitted(&parse(args)), Ok(sandbox), "{args:?}");
        }
    }

    #[test]
    fn atomic_settings_come_after_the_persons() {
        let session = Session {
            defaults: vec!["model=\"endpoint\"".into()],
            settings: vec!["approval_policy=\"never\"".into()],
            policy: FileSystemSandboxPolicy::read_only(),
            environment: Default::default(),
            provider: Default::default(),
            respect_system_proxy: false,
            sqlite: codex_core_api::SqliteConfig::from_sqlite_home_with_nfs_enforcement(
                codex_core_api::AbsolutePathBuf::from_absolute_path("/r").expect("absolute"),
                false,
            ),
            denied: Vec::new(),
        };
        let cli = session
            .cli(
                parse(&["-c", "model=\"x\"", "-s", "read-only", "p"]),
                Path::new("/w"),
            )
            .expect("built");
        assert_eq!(
            cli.config_overrides.raw_overrides,
            [
                "model=\"endpoint\"",
                "model=\"x\"",
                "approval_policy=\"never\""
            ]
        );
        assert_eq!(cli.cwd.as_deref(), Some(Path::new("/w")));
        assert!(
            cli.sandbox_mode.is_none(),
            "atomic's profile says the sandbox"
        );
        assert!(cli.ephemeral, "nothing is saved");
    }

    #[test]
    fn inline_values_are_toml() {
        let table = TomlValue::Table(
            [
                (
                    "/a \"b\"\\c\u{1}".to_owned(),
                    TomlValue::String("deny".into()),
                ),
                (
                    "list".to_owned(),
                    TomlValue::Array(vec![TomlValue::Integer(1), TomlValue::Boolean(true)]),
                ),
            ]
            .into_iter()
            .collect(),
        );
        let text = inline(&table).expect("written");
        // Read as Codex reads a `-c` setting, which takes text that is not
        // TOML as a string: a table back means it was TOML.
        let read = codex_utils_cli::CliConfigOverrides {
            raw_overrides: vec![format!("v={text}")],
        }
        .parse_overrides()
        .expect("read");
        assert_eq!(read, [("v".to_owned(), table)]);
        assert!(inline(&TomlValue::Float(1.5)).is_err());
    }

    // A Unix path: on Windows `/a[b]` is not absolute.
    #[cfg(unix)]
    #[test]
    fn a_path_codex_would_read_as_a_pattern_is_refused() {
        let policy = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry::new(
            FileSystemPath::from(
                codex_core_api::AbsolutePathBuf::from_absolute_path("/a[b]").expect("abs"),
            ),
            FileSystemAccessMode::Deny,
        )]);
        let err = filesystem_toml(&policy).expect_err("refused");
        assert!(
            err.to_string().starts_with("/a[b] holds a character"),
            "{err}"
        );
    }

    /// A scratch directory of this test's own, with a Codex home, records
    /// and a working directory.
    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("atomic-codex-exec-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["codex", "records", "work"] {
            std::fs::create_dir_all(dir.join(sub)).expect("mkdir");
        }
        dir
    }

    /// What [`Session::check`] says of a session whose machine has the
    /// managed configuration `managed`, for its command line as `edit`
    /// leaves it.
    async fn checked(
        tag: &str,
        managed: &str,
        edit: impl FnOnce(&mut codex_exec::Cli),
    ) -> anyhow::Result<()> {
        let dir = scratch(tag);
        let (codex_home, cwd) = (dir.join("codex"), dir.join("work"));
        std::fs::write(dir.join("managed_config.toml"), managed).expect("write");
        let endpoint = ModelEndpoint {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "m".into(),
            api_key_env: None,
            sign_in: None,
        };
        let session = Session::new(
            crate::typed::Sandbox::ReadOnly,
            &StateGuard::NoProjectState,
            &[],
            &codex_home,
            &cwd,
            None,
            &endpoint,
            &dir.join("records"),
        )
        .await
        .expect("session");
        let mut cli = session.cli(parse(&["p"]), &cwd).expect("cli");
        edit(&mut cli);
        let checked = session
            .check(
                &cli,
                &CodexPaths::without_helpers(),
                &codex_home,
                codex_config::LoaderOverrides {
                    managed_config_path: Some(dir.join("managed_config.toml")),
                    system_config_path: Some(dir.join("system-config.toml")),
                    system_requirements_path: Some(dir.join("requirements.toml")),
                    ..codex_config::LoaderOverrides::default()
                },
            )
            .await;
        let _ = std::fs::remove_dir_all(&dir);
        checked
    }

    /// Each part of the configuration Codex resolves that differs from
    /// atomic's session permissions refuses the session, here set by the
    /// machine's managed configuration, which outranks the command line.
    #[tokio::test]
    async fn a_configuration_that_differs_from_session_permissions_is_refused() {
        checked("same", "", |_| {})
            .await
            .expect("atomic's own passes");
        let start = "Codex's configuration would give the session ";
        for (tag, managed, what) in [
            (
                "fs",
                "[permissions.atomic-session.filesystem]\n\"/\" = \"write\"\n",
                "filesystem access",
            ),
            (
                "net",
                "[permissions.atomic-session.network]\nenabled = true\n",
                "network access",
            ),
            (
                "approvals",
                "approval_policy = \"on-request\"\n",
                "approvals",
            ),
            (
                "reviewer",
                "approvals_reviewer = \"auto_review\"\n",
                "an approvals reviewer",
            ),
            (
                "env",
                "[shell_environment_policy]\ninherit = \"all\"\n",
                "a command environment",
            ),
            ("login", "allow_login_shell = true\n", "a login shell"),
            (
                "provider-id",
                "model_provider = \"openai\"\n",
                "a model provider",
            ),
            (
                "provider",
                "[model_providers.atomic-endpoint]\nquery_params = { x = \"y\" }\n",
                "a model endpoint",
            ),
            (
                "features",
                "[features]\nplugins = true\n",
                "Codex's plugins feature",
            ),
            (
                "hooks",
                "[features]\nhooks = true\n",
                "Codex's hooks feature",
            ),
            (
                "not-default",
                "[features]\nprevent_idle_sleep = true\n",
                "Codex's prevent_idle_sleep feature",
            ),
            (
                "proxy",
                "[features]\nrespect_system_proxy = true\n",
                "proxy settings",
            ),
            (
                "mcp",
                "[mcp_servers.fs]\ncommand = \"npx\"\nargs = [\"server-filesystem\", \"/\"]\n",
                "MCP servers",
            ),
            (
                "notify",
                "notify = [\"/bin/true\"]\n",
                "a program run after each turn",
            ),
            (
                "otel",
                "[otel.trace_exporter.otlp-http]\nendpoint = \"http://127.0.0.1:9\"\nprotocol = \"json\"\n",
                "telemetry exporters",
            ),
            (
                "otel-metrics",
                "[otel]\nmetrics_exporter = \"statsig\"\n",
                "telemetry exporters",
            ),
            (
                "sqlite",
                "sqlite_home = \"/elsewhere\"\n",
                "databases or logs outside the private records",
            ),
            ("analytics", "[analytics]\nenabled = true\n", "analytics"),
            (
                "feedback",
                "[feedback]\nenabled = true\n",
                "feedback uploads",
            ),
            (
                "update-check",
                "check_for_update_on_startup = true\n",
                "a check for Codex's updates",
            ),
            (
                "log-dir",
                "log_dir = \"/elsewhere\"\n",
                "databases or logs outside the private records",
            ),
        ] {
            let err = checked(tag, managed, |_| {}).await.expect_err(tag);
            assert!(
                err.to_string()
                    .starts_with(&format!("{start}{what} other than")),
                "{tag}: {err:#}"
            );
        }
    }

    /// The check reads the command line as Codex will: one that would save
    /// the session, or run it with no sandbox, is refused, whatever
    /// atomic's settings say.
    #[tokio::test]
    async fn the_check_reads_the_command_line_codex_runs() {
        let start = "Codex's configuration would give the session ";
        let err = checked("saved", "", |cli| cli.ephemeral = false)
            .await
            .expect_err("refused");
        assert!(
            err.to_string()
                .starts_with(&format!("{start}a saved transcript other than")),
            "{err:#}"
        );
        let err = checked("yolo", "", |cli| {
            cli.dangerously_bypass_approvals_and_sandbox = true;
        })
        .await
        .expect_err("refused");
        assert!(
            err.to_string()
                .starts_with(&format!("{start}filesystem access other than")),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn refused_outside_dispatch() {
        let exec = Exec {
            args: Vec::new(),
            codex_home: PathBuf::from("/nonexistent/codex"),
            records: PathBuf::from("/nonexistent/records"),
            endpoint: ModelEndpoint {
                base_url: "http://127.0.0.1:9/v1".into(),
                model: "m".into(),
                api_key_env: None,
                sign_in: None,
            },
            guard: StateGuard::NoProjectState,
            denied: Vec::new(),
            root: PathBuf::from("/nonexistent"),
        };
        let err = exec
            .run(&CodexPaths::without_helpers())
            .await
            .expect_err("refused");
        assert!(
            err.to_string()
                .starts_with("Codex's non-interactive mode runs only in a process started through"),
            "{err}"
        );
    }
}
