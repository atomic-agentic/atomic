// SPDX-License-Identifier: Apache-2.0

//! Codex's terminal client (`codex-tui`), linked unforked from the pinned
//! Codex revision and run in atomic's process.
//!
//! [`TerminalClient::run`] parses Codex's own command line, as Codex's
//! `codex-tui` binary does, and hands it to `codex_tui::run_main`. With no
//! remote address the client starts Codex's app-server in this process; with
//! one (`unix://PATH` or `ws://host:port`) it attaches to an app-server
//! already listening there. At the pinned revision no entry point takes an
//! app-server client or handle the host already holds, so an app-server
//! atomic hosts is reached over a socket.
//!
//! The client reads its configuration and sign-in from the Codex home
//! [`crate::codex::dispatch`] pointed `CODEX_HOME` at, never the person's
//! own, and keeps its state databases and logs in a private directory the
//! caller names (`ProjectState::codex_records`). Codex has no setting that
//! moves the rest out of that Codex home: the prompt history
//! (`history.jsonl`, capped at [`HISTORY_MAX_BYTES`] or the person's own
//! cap, by `-c` or in the Codex home's `config.toml`, whichever is less),
//! how often each mention was used
//! (`mention_usage.json`, rewritten under `mention_usage.lock` through a
//! temporary `.tmp*` file beside it; Linux matches these files as each
//! command starts), a
//! marker for each thread it opens (`tui-thread-reference-capabilities/`), a
//! cache of the model a thread returns to (`tui-luna-reserve/`), its
//! visualization viewers (`visualization-viewers/`) and, on an app-server
//! of its own, its session transcripts (`sessions/`) and the files a person
//! attaches (`attachments/`). atomic makes each of them, empty and private,
//! before any atom's thread starts, so that each is among the Codex home's
//! entries atoms' commands are denied however late the client first writes
//! it (see `crate::codex::CLIENT_FILES`). On atomic's app-server a
//! session's transcript is kept in the server's memory, never on disk, and
//! the attachments and feedback logs the client writes through the server
//! go to the server's own home, which there is the project's private
//! state. Without a remote address it
//! never starts or attaches to Codex's shared background daemon. Its settings turn off the check of
//! Codex's releases for an update and its plugins; a requirement the
//! machine's managed Codex configuration sets still wins over them, as it
//! wins over any setting.
//!
//! While the client runs, atomic keeps its own redacting panic hook as the
//! process's: Codex's client replaces it with its own as it starts, which
//! would write a panic's message unredacted, and atomic puts its own back
//! (see [`keeping_the_panic_hook`]). It may also set this process's standard
//! error aside while the client draws on the terminal
//! ([`TerminalClient::stderr_log`]). When the client closes, it prints no
//! hint to resume its session with `codex`: that command does not reach
//! atomic's app-server, and the hint would quote the session's name, which
//! a model wrote.

use crate::codex::CodexPaths;
use anyhow::{Context, bail};
use clap::Parser;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
mod aside;

mod exec;
pub use exec::{ALLOWED_SETTINGS, Exec, REFUSED};
/// The name the client's command line is parsed under, in its usage and
/// errors.
const COMMAND: &str = "atomic";

/// Codex's terminal client, and where it reads and records.
#[derive(Debug)]
pub struct TerminalClient {
    /// Codex's own arguments to the client, as its `codex-tui` binary takes
    /// them: `-c key=value` overrides, flags and an optional prompt.
    pub args: Vec<OsString>,
    /// An app-server already listening, `unix://PATH` or `ws://host:port`,
    /// to attach to; `None` starts Codex's app-server in this process.
    pub remote: Option<String>,
    /// The Codex home [`crate::codex::dispatch`] pointed `CODEX_HOME` at,
    /// where the client reads its configuration and sign-in.
    pub codex_home: PathBuf,
    /// Where the client keeps its state databases, and its logs in `log/`:
    /// a private directory, made if missing, outside the Codex home (the
    /// caller's choice; nothing here checks that it is outside).
    pub records: PathBuf,
    /// Where what this process writes to its standard error goes while the
    /// client is open, so that nothing draws over it: a file made private
    /// (`0600`, never through a link), each line redacted as atomic's own
    /// log lines are, whoever wrote it. When the client closes, standard
    /// error is put back and its last lines are said again there. `None`
    /// leaves standard error as it is. Linux and macOS only; elsewhere it
    /// is refused.
    pub stderr_log: Option<PathBuf>,
}

/// How often, while the client runs, atomic looks whether its panic hook is
/// still the process's.
const HOOK_CHECK: Duration = Duration::from_millis(50);

/// The client's command line, as Codex's own `codex-tui` binary parses it:
/// root `-c` overrides, then the client's flags.
#[derive(Debug, Parser)]
#[command(name = COMMAND)]
struct CommandLine {
    #[clap(flatten)]
    config_overrides: codex_utils_cli::CliConfigOverrides,
    #[clap(flatten)]
    inner: codex_tui::Cli,
}

impl TerminalClient {
    /// Run the client until the person quits it, and return the process exit
    /// code: 0 when they quit, 1 when the client stopped on a fatal error,
    /// and 2, with clap's message printed, when the arguments do not parse.
    /// `--help` and `--version` print and return 0.
    ///
    /// Refused, before anything starts: a process that did not start through
    /// [`crate::codex::dispatch`], a `CODEX_HOME` that is not
    /// [`TerminalClient::codex_home`], a remote address Codex does not take,
    /// a records directory that is not an absolute path in plain text or
    /// cannot be made private, and a [`TerminalClient::stderr_log`] that
    /// cannot be opened privately.
    pub async fn run(self, paths: &CodexPaths) -> anyhow::Result<i32> {
        let (cli, endpoint) = match self.prepared()? {
            Prepared::Run(cli, endpoint) => (*cli, endpoint),
            Prepared::Said(code) => return Ok(code),
        };
        let aside = match &self.stderr_log {
            None => None,
            Some(log) => Some(set_aside(log)?),
        };
        keep_client_tracing_empty();
        let exit = keeping_the_panic_hook(Box::pin(codex_tui::run_main(
            cli,
            paths.arg0(),
            codex_config::LoaderOverrides::default(),
            endpoint,
        )))
        .await;
        // Standard error back, and what was written to it said, before
        // anything else is.
        drop(aside);
        let mut exit = exit.context("Codex's terminal client")?;
        let fatal = match &exit.exit_reason {
            codex_tui::ExitReason::Fatal(message) => {
                crate::log_line!("ERROR: {message}");
                true
            }
            codex_tui::ExitReason::UserRequested | codex_tui::ExitReason::TurnInterrupted => false,
        };
        // `codex resume` reaches no session of atomic's app-server, and the
        // hint would print the name a model gave the session as it is.
        // `scripts/controls/codex-client-no-resume-hint.row` switches this off.
        (exit.resume_hint, exit.disconnect_info) = (None, None);
        for line in exit.format_exit_messages(/*color_enabled*/ false) {
            println!("{}", crate::terminal::block(&line));
        }
        Ok(if fatal { 1 } else { 0 })
    }
}

impl TerminalClient {
    /// Check, before anything else starts, what [`TerminalClient::run`]
    /// refuses before the client starts, and load the configuration the
    /// client starts with as it will: Codex's client ends the whole process
    /// on some errors at its start, such as a configuration that does not
    /// load, rather than return them.
    pub async fn preflight(&self) -> anyhow::Result<()> {
        let Prepared::Run(cli, _) = self.prepared()? else {
            bail!("Codex's terminal client was given arguments it does not take");
        };
        let overrides = cli
            .config_overrides
            .parse_overrides()
            .map_err(|e| anyhow::anyhow!("{e}"))
            .context("read the client's -c settings")?;
        let cwd = match &cli.cwd {
            Some(dir) => Some(
                codex_core_api::AbsolutePathBuf::from_absolute_path(dir)
                    .with_context(|| format!("resolve {}", dir.display()))?,
            ),
            None => None,
        };
        // `scripts/controls/codex-client-preflight.row` switches this off.
        codex_core_api::load_config_toml_with_layer_stack(
            &self.codex_home,
            cwd.as_ref(),
            overrides,
            codex_core_api::ConfigLoadOptions::default(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
        .context("load the configuration Codex's terminal client starts with")?;
        Ok(())
    }

    /// What the client runs with, after the checks that refuse it.
    fn prepared(&self) -> anyhow::Result<Prepared> {
        // `scripts/controls/codex-client-dispatched.row` switches this off.
        if !crate::codex::dispatched() {
            bail!(
                "Codex's terminal client runs only in a process started through \
                 atomic_core::codex::dispatch, which points CODEX_HOME at atomic's Codex home"
            );
        }
        let codex_home = std::env::var_os("CODEX_HOME");
        // `scripts/controls/codex-client-codex-home.row` switches this off.
        if codex_home.as_deref() != Some(self.codex_home.as_os_str()) {
            bail!(
                "CODEX_HOME is {}, not atomic's Codex home {}: Codex's terminal client \
                 would read another Codex home's configuration and sign-in",
                codex_home.as_deref().map_or_else(
                    || "not set".to_owned(),
                    |home| Path::new(home).display().to_string()
                ),
                self.codex_home.display()
            );
        }
        let endpoint = match self.remote.as_deref() {
            None => None,
            Some(addr) => Some(
                codex_tui::resolve_remote_addr(addr)
                    .map_err(|e| anyhow::anyhow!("{e:#}"))
                    .with_context(|| format!("attach Codex's terminal client to {addr}"))?,
            ),
        };
        let parsed = std::iter::once(OsString::from(COMMAND)).chain(self.args.iter().cloned());
        let parsed = match CommandLine::try_parse_from(parsed) {
            Ok(parsed) => parsed,
            Err(e) => {
                // Help and version go to stdout as clap prints them; a parse
                // error quotes the person's arguments, so it goes through
                // redaction like every other line atomic writes to stderr.
                if e.use_stderr() {
                    crate::log_line!("{}", e.render().to_string().trim_end());
                    return Ok(Prepared::Said(2));
                }
                e.print().context("print the usage")?;
                return Ok(Prepared::Said(0));
            }
        };
        let cli = client_cli(parsed, endpoint.is_some(), &self.records, &self.codex_home)?;
        // `scripts/controls/codex-client-private-records.row` switches this off.
        crate::state::private_dir(&self.records)
            .with_context(|| format!("make {} private", self.records.display()))?;
        Ok(Prepared::Run(Box::new(cli), endpoint))
    }
}

/// What [`TerminalClient::prepared`] gives.
enum Prepared {
    /// The client's command line, and the app-server it attaches to.
    Run(
        Box<codex_tui::Cli>,
        Option<codex_tui::RemoteAppServerEndpoint>,
    ),
    /// Its arguments asked for help or the version, or did not parse, and
    /// that was said: the exit code.
    Said(i32),
}

/// Keep Codex's client's own tracing sinks (its log file, its log database
/// and the buffer `/feedback` sends) empty: it installs them only where no
/// subscriber is set, so one that keeps nothing is set first. What it
/// traces, among it a panic its hook reports, is then written nowhere,
/// unredacted or not. A process that set a subscriber of its own keeps it.
fn keep_client_tracing_empty() {
    // `scripts/controls/codex-client-no-tracing.row` switches this off.
    let _ = tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::default());
}

/// Set this process's standard error aside in `log` (see
/// [`TerminalClient::stderr_log`]) until what this returns is dropped.
#[cfg(unix)]
fn set_aside(log: &Path) -> anyhow::Result<aside::ErrorsAside> {
    aside::ErrorsAside::start(log)
        .with_context(|| format!("set standard error aside in {}", log.display()))
}

/// Elsewhere standard error is not set aside, and a client that asks is
/// refused.
#[cfg(not(unix))]
fn set_aside(log: &Path) -> anyhow::Result<std::convert::Infallible> {
    bail!(
        "standard error is set aside in {} on Linux and macOS only",
        log.display()
    )
}

/// `client` run to its end with atomic's redacting panic hook kept as the
/// process's. Codex's client replaces it as it starts (`color_eyre::install`
/// sets a hook that writes a panic unredacted, and the client then wraps that
/// in one that also restores the terminal). This installs atomic's hook again
/// each [`HOOK_CHECK`], in one swap that replaces whatever hook is the
/// process's, on the task that polls the client, so never between the
/// client's two steps of that startup, which no await separates, and once
/// more when the client has ended. A panic of
/// the client's own task then restores the terminal as it unwinds through
/// the client's guards, rather than in a hook.
async fn keeping_the_panic_hook<F: std::future::Future>(client: F) -> F::Output {
    let mut client = std::pin::pin!(client);
    let mut check = tokio::time::interval(HOOK_CHECK);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let out = loop {
        tokio::select! {
            out = &mut client => break out,
            _ = check.tick() => keep_panic_hook(),
        }
    };
    keep_panic_hook();
    out
}

/// Put atomic's redacting panic hook back if something replaced it.
fn keep_panic_hook() {
    // `scripts/controls/codex-client-panic-hook.row` switches this off.
    crate::redact::keep_panic_hook();
}

/// The most the client's prompt history (`history.jsonl` in the Codex home)
/// keeps, in bytes, unless a person set less: past it, Codex drops the
/// oldest prompts down to four fifths of it, keeping the newest whatever its
/// size.
pub const HISTORY_MAX_BYTES: usize = 1024 * 1024;

/// The cap a person set on the client's prompt history: by their last
/// `-c history.max_bytes=` among `overrides`, else in the Codex home's
/// `config.toml`. `None` when neither sets a positive one, which Codex reads
/// as no cap, or what is set cannot be read: atomic's cap then holds alone.
fn persons_history_cap(
    overrides: &codex_utils_cli::CliConfigOverrides,
    codex_home: &Path,
) -> Option<usize> {
    let mut config = std::fs::read_to_string(codex_home.join("config.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .map(codex_config::TomlValue::Table)
        .unwrap_or_else(|| codex_config::TomlValue::Table(Default::default()));
    let overrides = overrides.parse_overrides().ok()?;
    let layer = codex_config::build_cli_overrides_layer(&overrides);
    codex_config::merge_toml_values(&mut config, &layer);
    let cap = config.get("history")?.get("max_bytes")?.as_integer()?;
    usize::try_from(cap).ok().filter(|n| *n > 0)
}

/// The client's settings: the person's root `-c` overrides first, then the
/// client's own, then atomic's, which come last and so win over both.
///
/// atomic's are: what the client records goes in `records` (its state
/// databases in it, its logs in `log/`) rather than the Codex home; its
/// prompt history, which stays in `codex_home`, is capped at
/// [`HISTORY_MAX_BYTES`] or the person's own cap there, whichever is less; no check
/// of Codex's releases for an update; and no plugins, whose startup sync
/// clones Codex's plugin repository into the Codex home. Without a remote
/// address it never starts or attaches to Codex's shared background daemon,
/// which would run this executable detached under arguments atomic does not
/// take. (Codex refuses `--no-daemon` with a remote address, which starts no
/// daemon.)
fn client_cli(
    parsed: CommandLine,
    remote: bool,
    records: &Path,
    codex_home: &Path,
) -> anyhow::Result<codex_tui::Cli> {
    let CommandLine {
        config_overrides,
        mut inner,
    } = parsed;
    inner
        .config_overrides
        .raw_overrides
        .splice(0..0, config_overrides.raw_overrides);
    let persons = persons_history_cap(&inner.config_overrides, codex_home);
    // `scripts/controls/codex-client-history-persons-cap.row` switches this off.
    let history_cap = persons.unwrap_or(HISTORY_MAX_BYTES).min(HISTORY_MAX_BYTES);
    let atomic = [
        // `scripts/controls/codex-client-sqlite-home.row` switches this off.
        format!("sqlite_home={}", toml_path(records)?),
        // `scripts/controls/codex-client-log-dir.row` switches this off.
        format!("log_dir={}", toml_path(&records.join("log"))?),
        "check_for_update_on_startup=false".to_owned(),
        "features.plugins=false".to_owned(),
        // `scripts/controls/codex-client-history-bounded.row` switches this off.
        format!("history.max_bytes={history_cap}"),
    ];
    inner.config_overrides.raw_overrides.extend(atomic);
    // `scripts/controls/codex-client-no-daemon.row` switches this off.
    inner.no_daemon = !remote;
    Ok(inner)
}

/// `path` as a TOML string, for a `-c key=value` override. Codex reads a
/// value that does not parse as TOML as the literal text instead, so a path
/// that could not be written exactly is refused: one that is relative, is
/// not valid Unicode or holds a control character.
fn toml_path(path: &Path) -> anyhow::Result<String> {
    let Some(text) = path.to_str() else {
        bail!("{} is not valid Unicode", path.display());
    };
    if !path.is_absolute() {
        bail!("{text} is not an absolute path");
    }
    if text.chars().any(char::is_control) {
        bail!("{} holds a control character", path.display());
    }
    // A JSON string with no control characters escapes only `"` and `\`,
    // as a TOML basic string does.
    Ok(serde_json::to_string(text)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> CommandLine {
        CommandLine::try_parse_from(std::iter::once(COMMAND).chain(args.iter().copied()))
            .expect("accepted")
    }

    #[test]
    fn atomic_settings_come_after_the_persons() {
        let records = Path::new("/state/private/p/codex");
        let cli = client_cli(
            parse(&[
                "-c",
                "sqlite_home=\"/elsewhere\"",
                "-c",
                "features.plugins=true",
                "--no-alt-screen",
                "-c",
                "log_dir=\"/elsewhere\"",
            ]),
            false,
            records,
            Path::new("/nonexistent"),
        )
        .expect("accepted");
        assert_eq!(
            cli.config_overrides.raw_overrides,
            [
                "sqlite_home=\"/elsewhere\"",
                "features.plugins=true",
                "log_dir=\"/elsewhere\"",
                "sqlite_home=\"/state/private/p/codex\"",
                "log_dir=\"/state/private/p/codex/log\"",
                "check_for_update_on_startup=false",
                "features.plugins=false",
                "history.max_bytes=1048576",
            ]
        );
        assert!(cli.no_alt_screen);
    }

    /// The client's prompt history keeps the smaller of atomic's cap and a
    /// person's own, set with `-c` (the last one) or in the Codex home's
    /// `config.toml`; a person's larger cap, no cap (0) or one that cannot
    /// be read leaves atomic's.
    #[test]
    fn a_persons_smaller_history_cap_is_kept() {
        let records = Path::new("/r");
        let cap = |args: &[&str], home: &Path| {
            client_cli(parse(args), false, records, home)
                .expect("accepted")
                .config_overrides
                .raw_overrides
                .last()
                .cloned()
                .expect("atomic's cap")
        };
        let none = Path::new("/nonexistent");
        assert_eq!(cap(&[], none), "history.max_bytes=1048576");
        assert_eq!(
            cap(
                &["-c", "history.max_bytes=9", "-c", "history.max_bytes=1000"],
                none
            ),
            "history.max_bytes=1000"
        );
        for args in [
            vec!["-c", "history.max_bytes=1_024"],
            vec!["-c", "history={max_bytes=1024}"],
            vec![
                "-c",
                "history.max_bytes=9",
                "-c",
                "history={max_bytes=1024}",
            ],
            vec![
                "-c",
                "history={max_bytes=9}",
                "-c",
                "history.max_bytes=1_024",
            ],
        ] {
            assert_eq!(cap(&args, none), "history.max_bytes=1024", "{args:?}");
        }
        for kept in ["0", "5000000", "lots"] {
            let set = format!("history.max_bytes={kept}");
            assert_eq!(
                cap(&["-c", &set], none),
                "history.max_bytes=1048576",
                "{kept}"
            );
        }
        let home = std::env::temp_dir().join(format!("atomic-history-cap-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("a home");
        std::fs::write(home.join("config.toml"), "[history]\nmax_bytes = 2000\n").expect("config");
        assert_eq!(cap(&[], &home), "history.max_bytes=2000");
        // The person's `-c` comes before their file, as Codex reads them.
        assert_eq!(
            cap(&["-c", "history.max_bytes=3000"], &home),
            "history.max_bytes=3000"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_daemon_is_off_unless_attaching_to_a_remote_server() {
        let records = Path::new("/r");
        assert!(
            client_cli(parse(&[]), false, records, Path::new("/nonexistent"))
                .expect("accepted")
                .no_daemon
        );
        assert!(
            !client_cli(parse(&[]), true, records, Path::new("/nonexistent"))
                .expect("accepted")
                .no_daemon
        );
    }

    #[test]
    fn a_records_path_that_cannot_be_written_exactly_is_refused() {
        let quoted = client_cli(
            parse(&[]),
            false,
            Path::new("/a \"b\" \\c"),
            Path::new("/nonexistent"),
        )
        .expect("accepted");
        assert_eq!(
            cli_override(&quoted, "sqlite_home"),
            "sqlite_home=\"/a \\\"b\\\" \\\\c\""
        );
        for (path, why) in [
            ("relative/records", "is not an absolute path"),
            ("/a\nb", "holds a control character"),
            ("/a\u{7f}b", "holds a control character"),
        ] {
            let err = client_cli(
                parse(&[]),
                false,
                Path::new(path),
                Path::new("/nonexistent"),
            )
            .expect_err("refused");
            assert!(err.to_string().ends_with(why), "{path:?}: {err}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let path = Path::new(std::ffi::OsStr::from_bytes(b"/a\xffb"));
            let err = client_cli(parse(&[]), false, path, Path::new("/nonexistent"))
                .expect_err("refused");
            assert!(err.to_string().ends_with("is not valid Unicode"), "{err}");
        }
    }

    fn cli_override<'a>(cli: &'a codex_tui::Cli, key: &str) -> &'a str {
        cli.config_overrides
            .raw_overrides
            .iter()
            .rev()
            .find(|o| o.starts_with(&format!("{key}=")))
            .expect("the override is set")
    }

    /// Release archives ship the licences of the syntax definitions and
    /// themes the client embeds through two-face, as two-face itself lists
    /// them, for the one two-face the build holds.
    #[test]
    fn the_embedded_syntax_and_theme_licences_ship_with_atomic() {
        let lock = include_str!("../../../Cargo.lock");
        assert_eq!(
            lock.matches("\n[[package]]\nname = \"two-face\"\n").count(),
            1,
            "Cargo.lock holds one two-face"
        );
        let shipped = include_str!("../assets/TWO-FACE-SYNTAXES-AND-THEMES-LICENSES.md");
        assert!(
            shipped == two_face::acknowledgement::listing().to_md(),
            "crates/atomic-core/assets/TWO-FACE-SYNTAXES-AND-THEMES-LICENSES.md is not \
             two-face's listing; regenerate it from two_face::acknowledgement::listing().to_md()"
        );
    }

    #[tokio::test]
    async fn refused_outside_dispatch() {
        let client = TerminalClient {
            args: Vec::new(),
            remote: None,
            codex_home: PathBuf::from("/nonexistent/codex"),
            records: PathBuf::from("/nonexistent/records"),
            stderr_log: None,
        };
        let err = client
            .run(&CodexPaths::without_helpers())
            .await
            .expect_err("refused");
        assert!(
            err.to_string()
                .starts_with("Codex's terminal client runs only in a process started through"),
            "{err}"
        );
    }
}
