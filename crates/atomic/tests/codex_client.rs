// SPDX-License-Identifier: Apache-2.0

//! Codex's terminal client, linked unforked into atomic, run through
//! `atomic_core::codex_client` against the scripted fake model on loopback.
//! No provider and no network: every proxy variable points at a closed port
//! on loopback, so anything the client tries to fetch from anywhere but
//! loopback fails.
//!
//! Each test starts this test binary again as the client's process, in the
//! ignored test [`codex_client_child`], which enters through
//! `atomic_core::codex::dispatch` as the atomic binary does. The terminal
//! client itself runs on a pseudo-terminal that this test reads and types
//! into.
//!
//! Bare `atomic` opens the same client: the tests at the end run the atomic
//! binary itself on a pseudo-terminal in a project, as its own control plane
//! and attached to another's, and off a terminal.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, unsafe_code)]

use atomic_core::testing::{FakeModel, Reply};

#[cfg(feature = "sandbox-tests")]
mod support;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const ANSWER: &str = "Hello from the scripted fake model.";
/// Set in the child's environment: a JSON object with what the child runs.
const CHILD: &str = "ATOMIC_TEST_CODEX_CLIENT_CHILD";
/// What a child prints when the client refuses to start, before the error.
const REFUSED: &str = "codex_client refused: ";

/// What the child runs, from [`CHILD`].
#[derive(serde::Serialize, serde::Deserialize)]
struct Child {
    /// The Codex home `dispatch` points `CODEX_HOME` at.
    dispatch_home: PathBuf,
    /// The client's `codex_home`.
    codex_home: PathBuf,
    records: PathBuf,
    remote: Option<String>,
    args: Vec<String>,
    stderr_log: Option<PathBuf>,
    /// Something the child does on a thread of its own once this file
    /// exists, while the client is open.
    poke: Option<(PathBuf, Poke)>,
}

/// What a child does while its client is open (see [`Child::poke`]).
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
enum Poke {
    /// Panic with [`SEEDED`] in the message.
    Panic,
    /// Write a line holding [`SEEDED`] straight to standard error, as a
    /// library that is not atomic's would.
    Write,
}

/// A key, planted where it must never be shown.
const SEEDED: &str = concat!("glpat-", "CLIENTpokeSEEDED0123456789");

/// The client's process: run only when a test starts this binary again with
/// [`CHILD`] set. It exits with the client's exit code, or 3 when the client
/// refused to start.
#[test]
#[ignore = "the client's process, started by the tests below"]
fn codex_client_child() {
    // As atomic's `main` does first.
    atomic_core::redact::install_panic_hook();
    let child: Child = serde_json::from_str(&std::env::var(CHILD).unwrap()).unwrap();
    let dispatch_home = child.dispatch_home.clone();
    if let Some((when, poke)) = child.poke.clone() {
        std::thread::Builder::new()
            .name("atomic-test-poke".into())
            .spawn(move || {
                while !when.exists() {
                    std::thread::sleep(Duration::from_millis(50));
                }
                match poke {
                    Poke::Panic => panic!("the provider said {SEEDED}"),
                    Poke::Write => {
                        let line = format!("a library said {SEEDED}\n");
                        std::io::stderr().write_all(line.as_bytes()).unwrap();
                    }
                }
            })
            .unwrap();
    }
    let result = atomic_core::codex::dispatch(&dispatch_home, move |paths| async move {
        let client = atomic_core::codex_client::TerminalClient {
            args: child.args.into_iter().map(Into::into).collect(),
            remote: child.remote,
            codex_home: child.codex_home,
            records: child.records,
            stderr_log: child.stderr_log,
        };
        let code = match client.run(&paths).await {
            Ok(code) => code,
            Err(e) => {
                eprintln!("{REFUSED}{e:#}");
                3
            }
        };
        std::process::exit(code);
    });
    panic!("dispatch returned: {result:?}");
}

/// A fresh scratch directory under Cargo's target tmp, with `work`, a git
/// repository of its own (so Codex decides trust for it, not for this
/// checkout), and the Codex home and records directory a project would have.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("codex-client")
            .join(name);
        if dir.exists() {
            // A run that stopped part way may have left a closed directory.
            let _ = std::fs::set_permissions(
                dir.join("closed"),
                std::fs::Permissions::from_mode(0o700),
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }
        for sub in ["work", "home", "state/codex", "private"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let git = Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.join("work"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(git.success());
        Self { dir }
    }

    fn codex_home(&self) -> PathBuf {
        self.dir.join("state/codex")
    }

    fn records(&self) -> PathBuf {
        self.dir.join("private/codex")
    }

    fn child(
        &self,
        codex_home: PathBuf,
        records: PathBuf,
        remote: Option<&str>,
        args: Vec<String>,
    ) -> Child {
        Child {
            dispatch_home: self.codex_home(),
            codex_home,
            records,
            remote: remote.map(str::to_owned),
            args,
            stderr_log: None,
            poke: None,
        }
    }

    /// This binary as `child`'s process, in `work`, with nothing of the
    /// person's: its own `HOME`, no `CODEX_HOME` or API key of theirs, and
    /// every proxy at a closed port on loopback, for all but loopback.
    fn command(&self, child: &Child) -> Command {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args([
            "--ignored",
            "--exact",
            "codex_client_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .current_dir(self.dir.join("work"))
        .env(CHILD, serde_json::to_string(child).unwrap())
        .env("HOME", self.dir.join("home"))
        .env("ATOMIC_HOME", self.dir.join("atomic-home"))
        .env_remove("CODEX_HOME")
        .env_remove("CODEX_SQLITE_HOME")
        .env_remove("OPENAI_API_KEY")
        .env("RUST_LOG", "error");
        for proxy in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            c.env(proxy, "http://127.0.0.1:9");
        }
        // The fake model, on loopback, is reached directly.
        c.env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost");
        c
    }

    /// Run `child` with no terminal, and return what it printed.
    fn run(&self, child: &Child) -> Output {
        self.command(child).stdin(Stdio::null()).output().unwrap()
    }
}

/// Codex settings that point a session at `model` and trust `work`.
fn provider_args(model_url: &str, work: &Path) -> Vec<String> {
    [
        "-c",
        "model_provider=\"fake\"",
        "-c",
        "model_providers.fake.name=\"fake\"",
        "-c",
        &format!("model_providers.fake.base_url=\"{model_url}\""),
        "-c",
        "model_providers.fake.wire_api=\"responses\"",
        "-c",
        "model_providers.fake.requires_openai_auth=false",
        "-c",
        &format!("projects.\"{}\".trust_level=\"trusted\"", work.display()),
        "-m",
        "synthetic",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// The error a refused child printed, from its standard error.
fn refusal(out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "the client was refused: {stderr}"
    );
    stderr
        .lines()
        .find_map(|l| l.strip_prefix(REFUSED))
        .unwrap_or_else(|| panic!("no refusal in: {stderr}"))
        .to_owned()
}

/// A pseudo-terminal pair: the controller side, and the device.
fn open_pty(rows: u16, cols: u16) -> (std::fs::File, OwnedFd) {
    let (mut controller, mut device) = (-1, -1);
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty fills the two descriptors; the size is only read.
    let r = unsafe {
        libc::openpty(
            &mut controller,
            &mut device,
            std::ptr::null_mut(),
            std::ptr::null(),
            &size,
        )
    };
    assert_eq!(r, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: both descriptors are fresh and owned here.
    unsafe {
        (
            std::fs::File::from_raw_fd(controller),
            OwnedFd::from_raw_fd(device),
        )
    }
}

/// Text with escape sequences removed, for what the screen shows.
fn plain(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            if !c.is_control() || c == '\n' {
                out.push(c);
            }
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
                out.push(' ');
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Answer the queries the client sends its terminal (cursor position,
/// device attributes, keyboard enhancement, colours) as a terminal would.
fn answer_queries(chunk: &[u8], controller: &mut std::fs::File) {
    let s = String::from_utf8_lossy(chunk);
    let replies: [(&str, &[u8]); 6] = [
        ("\u{1b}[6n", b"\x1b[1;1R"),
        ("\u{1b}[?u", b"\x1b[?0u"),
        ("\u{1b}[c", b"\x1b[?62;22c"),
        ("\u{1b}[0c", b"\x1b[?62;22c"),
        ("\u{1b}]10;?", b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\"),
        ("\u{1b}]11;?", b"\x1b]11;rgb:0000/0000/0000\x1b\\"),
    ];
    for (query, reply) in replies {
        if s.contains(query) {
            controller.write_all(reply).unwrap();
        }
    }
}

/// Every file below `dir` whose name ends in `.sqlite`.
fn databases(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        let entries = match std::fs::read_dir(&d) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("read {}: {e}", d.display()),
        };
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "sqlite") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// A process on a pseudo-terminal of its own, its controlling terminal, on
/// standard input, output and error alike: what it draws, as read so far,
/// and what this test types into it.
struct Session {
    controller: std::fs::File,
    process: std::process::Child,
    screen: Vec<u8>,
    status: Option<std::process::ExitStatus>,
    /// Whether Codex's question whether to trust the folder was answered.
    trusted: bool,
}

impl Session {
    /// `command` started on a new pseudo-terminal of 40 rows by 120 columns.
    fn start(mut command: Command) -> Self {
        let (controller, device) = open_pty(40, 120);
        command
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR")
            .stdin(Stdio::from(device.try_clone().unwrap()))
            .stdout(Stdio::from(device.try_clone().unwrap()))
            .stderr(Stdio::from(device));
        // SAFETY: setsid and ioctl are async-signal-safe; the child makes the
        // pseudo-terminal its controlling terminal, as a shell would.
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let process = command.spawn().unwrap();
        drop(command);
        // SAFETY: fcntl on a descriptor this test owns.
        unsafe {
            let fd = controller.as_raw_fd();
            let flags = libc::fcntl(fd, libc::F_GETFL);
            assert!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0);
        }
        Self {
            controller,
            process,
            screen: Vec::new(),
            status: None,
            trusted: false,
        }
    }

    /// Read what it drew since, answering the client's queries, and Codex's
    /// question whether to trust the folder with its first choice, as a
    /// person would.
    fn pump(&mut self) {
        self.drain();
        if !self.trusted && self.text().contains("Trust this folder?") {
            std::thread::sleep(Duration::from_millis(300));
            self.controller.write_all(b"\r").unwrap();
            self.trusted = true;
        }
        self.collect_exit();
    }

    fn drain(&mut self) {
        let mut buf = [0u8; 65536];
        loop {
            match self.controller.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if self.status.is_none() {
                        answer_queries(&buf[..n], &mut self.controller);
                    }
                    self.screen.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                // The device side has closed: the process is exiting.
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => panic!("read the pseudo-terminal: {e}"),
            }
        }
    }

    fn collect_exit(&mut self) {
        if self.status.is_none() {
            self.status = self.process.try_wait().unwrap();
            if self.status.is_some() {
                // The child may have written after drain observed WouldBlock.
                self.drain();
            }
        }
    }

    /// What it drew, escape sequences removed.
    fn text(&self) -> String {
        plain(&self.screen)
    }

    /// Whether `seen` holds for what it drew within `patience`, read every
    /// 50 ms; false at once if the process ends first.
    fn wait_until(&mut self, patience: Duration, seen: impl Fn(&str) -> bool) -> bool {
        let until = Instant::now() + patience;
        loop {
            self.pump();
            if seen(&self.text()) {
                return true;
            }
            if self.status.is_some() || Instant::now() > until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Type `prompt` into the client and send it, once its composer is
    /// ready after `after` in what it drew: it has shown the model's name,
    /// `synthetic`, or its hints for a new session.
    fn prompt(&mut self, after: &str, prompt: &str) -> bool {
        let shown = |text: &str| {
            text.find(after).is_some_and(|at| {
                text[at..].contains("synthetic") || text[at..].contains("To get started")
            })
        };
        if !self.wait_until(Duration::from_secs(90), shown) {
            return false;
        }
        // The composer takes input once the client has settled.
        std::thread::sleep(Duration::from_secs(3));
        self.pump();
        // The client enables bracketed paste. Frame the text so that even when
        // the client reads it and Enter together, Enter submits the prompt.
        write!(self.controller, "\x1b[200~{prompt}\x1b[201~\r").unwrap();
        true
    }

    /// Quit the client, Ctrl-C twice (Codex's client interrupts, then quits),
    /// and wait up to `patience` for the process to exit; killed then.
    fn quit(&mut self, patience: Duration) -> Option<std::process::ExitStatus> {
        std::thread::sleep(Duration::from_millis(500));
        self.controller.write_all(b"\x03").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        self.controller.write_all(b"\x03").unwrap();
        self.wait_until(patience, |_| false);
        if self.status.is_none() {
            self.process.kill().unwrap();
            self.process.wait().unwrap();
        }
        self.status
    }

    /// Keep what it drew in `path`, for a person to look at.
    fn keep(&self, path: &Path) {
        std::fs::write(path, &self.screen).unwrap();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.status.is_none() {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }
}

#[test]
fn pty_collects_output_written_between_drain_and_exit_check() {
    let mut command = Command::new("sh");
    command.args(["-c", "read -r line && printf finished"]);
    let mut session = Session::start(command);

    assert!(!session.wait_until(Duration::ZERO, |_| false));
    assert!(session.status.is_none());
    assert!(session.screen.is_empty());
    session.controller.write_all(b"\n").unwrap();
    // Child::wait caches its exit status for the harness's later try_wait.
    assert!(session.process.wait().unwrap().success());
    session.collect_exit();

    assert!(session.status.is_some_and(|status| status.success()));
    let text = session.text();
    assert!(
        text.contains("finished"),
        "missing final PTY output: {text:?}"
    );
}

/// The client opens on the app-server it starts in this process, under a
/// pseudo-terminal: it draws its composer, sends the typed prompt to the
/// model, draws the answer and quits on Ctrl-C twice. What it records goes
/// in the records directory, not the Codex home, though the person's own
/// `-c` overrides name other places.
#[test]
fn terminal_client_runs_on_its_in_process_app_server() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::start(vec![
            Reply::Text(ANSWER.into()),
            Reply::Text("A title".into()),
        ]))
        .unwrap();
    let s = Scratch::new("embedded");
    let elsewhere = s.codex_home().join("elsewhere");
    let mut args = vec![
        "-c".to_owned(),
        format!("sqlite_home=\"{}\"", elsewhere.display()),
        "-c".to_owned(),
        format!("log_dir=\"{}\"", elsewhere.display()),
    ];
    args.extend(provider_args(&model.base_url(), &s.dir.join("work")));
    let child = s.child(s.codex_home(), s.records(), None, args);

    // Whatever the client would log, it would log at this level.
    let mut command = s.command(&child);
    command.env("RUST_LOG", "info");
    let mut session = Session::start(command);
    let prompted = session.prompt("", "Say hello.");
    let answered =
        prompted && session.wait_until(Duration::from_secs(60), |text| text.contains(ANSWER));
    let status = if answered {
        session.quit(Duration::from_secs(20))
    } else {
        None
    };
    session.keep(&s.dir.join("screen.txt"));
    let text = session.text();
    assert!(prompted, "the client drew its composer: {text}");
    assert!(answered, "the fake model's answer was drawn: {text}");
    assert!(
        status.is_some_and(|s| s.success()),
        "the client quit on Ctrl-C with 0: {status:?}: {text}"
    );
    assert!(model.calls() >= 1, "the prompt reached the model");
    // Nothing tells the person to resume the session with `codex`, which
    // does not reach atomic's app-server.
    let closed = &text[text.rfind(ANSWER).unwrap()..];
    assert!(
        !closed.contains("codex resume") && !closed.contains("To continue this session"),
        "no hint to resume with codex: {closed}"
    );

    // What the client recorded is in the records directory, and none of it in
    // the Codex home, where the person's overrides pointed.
    let recorded = databases(&s.records());
    assert!(
        recorded.iter().any(|p| p
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("state_"))),
        "the client's state database is in the records: {recorded:?}"
    );
    assert_eq!(
        databases(&s.codex_home()),
        Vec::<PathBuf>::new(),
        "no database in the Codex home"
    );
    // Its log goes to the records' log/, and holds nothing: its tracing goes
    // nowhere.
    let log = s.records().join("log/codex-tui.log");
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(logged.is_empty(), "the client logged: {logged}");
    assert!(
        !elsewhere.exists(),
        "nothing went where the person's overrides pointed"
    );
    let mode = std::fs::metadata(s.records()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "the records directory is private");
}

/// A process whose `CODEX_HOME` is not the client's Codex home is refused
/// before the client starts: it would read another home's configuration
/// and sign-in.
#[test]
fn terminal_client_refuses_another_codex_home() {
    let s = Scratch::new("other-home");
    let other = s.dir.join("person-codex");
    let child = s.child(
        other.clone(),
        s.records(),
        None,
        provider_args("http://127.0.0.1:9/v1", &s.dir.join("work")),
    );
    let err = refusal(&s.run(&child));
    assert_eq!(
        err,
        format!(
            "CODEX_HOME is {}, not atomic's Codex home {}: Codex's terminal client would read \
             another Codex home's configuration and sign-in",
            s.codex_home().display(),
            other.display()
        )
    );
    assert!(!s.records().exists(), "nothing was recorded");
}

/// A records directory that cannot be made, here because its parent is
/// closed to its owner, refuses the client before it starts.
#[test]
fn terminal_client_refuses_records_it_cannot_make_private() {
    let s = Scratch::new("closed-records");
    let closed = s.dir.join("closed");
    std::fs::create_dir(&closed).unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let records = closed.join("codex");
    let child = s.child(
        s.codex_home(),
        records.clone(),
        None,
        provider_args("http://127.0.0.1:9/v1", &s.dir.join("work")),
    );
    let out = s.run(&child);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
    let err = refusal(&out);
    assert!(
        err.starts_with(&format!("make {} private: ", records.display())),
        "{err}"
    );
    assert!(err.ends_with("(os error 13)"), "permission denied: {err}");
    assert!(!records.exists(), "the records directory was not made");
}

/// A remote address Codex does not take is refused before the client
/// starts, rather than falling back to an app-server of its own.
#[test]
fn terminal_client_refuses_a_remote_address_codex_does_not_take() {
    let s = Scratch::new("bad-remote");
    let child = s.child(
        s.codex_home(),
        s.records(),
        Some("http://127.0.0.1:9"),
        Vec::new(),
    );
    let err = refusal(&s.run(&child));
    assert!(
        err.starts_with(
            "attach Codex's terminal client to http://127.0.0.1:9: invalid remote address"
        ),
        "{err}"
    );
}

/// Arguments Codex's client does not take print clap's usage error and exit
/// 2, without starting it.
#[test]
fn terminal_client_rejects_unknown_arguments() {
    let s = Scratch::new("bad-args");
    let child = s.child(
        s.codex_home(),
        s.records(),
        None,
        vec!["--no-such-flag".to_owned()],
    );
    let out = s.run(&child);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("unexpected argument '--no-such-flag'"),
        "{stderr}"
    );
}

/// A child of `s` whose client runs on its own in-process server, on
/// `model`, and pokes once `s.dir/poke` exists.
fn poking(s: &Scratch, model: &FakeModel, poke: Poke, stderr_log: Option<PathBuf>) -> Child {
    let mut child = s.child(
        s.codex_home(),
        s.records(),
        None,
        provider_args(&model.base_url(), &s.dir.join("work")),
    );
    child.poke = Some((s.dir.join("poke"), poke));
    child.stderr_log = stderr_log;
    child
}

/// Open `child`'s client, wait for its composer, poke it, and quit it once
/// what it drew holds `then`: what it drew, and how it exited.
fn poked(s: &Scratch, child: &Child, then: &str) -> (String, Option<std::process::ExitStatus>) {
    let mut session = Session::start(s.command(child));
    let ready = session.wait_until(Duration::from_secs(90), |text| text.contains("synthetic"));
    assert!(ready, "the client drew its composer: {}", session.text());
    // Codex's client has replaced the process's panic hook by now, and
    // atomic has had time to put its own back.
    std::thread::sleep(Duration::from_secs(3));
    std::fs::write(s.dir.join("poke"), "").unwrap();
    let seen = session.wait_until(Duration::from_secs(20), |text| text.contains(then));
    let status = session.quit(Duration::from_secs(20));
    session.keep(&s.dir.join("screen.txt"));
    let text = session.text();
    assert!(seen, "it drew {then:?}: {text}");
    (text, status)
}

/// A panic while Codex's terminal client is open is written through
/// atomic's redaction, though the client replaced the process's panic hook
/// with its own as it started: the key in its message is never shown, and
/// the client, whose terminal no hook took back, goes on until it is quit.
#[test]
fn a_panic_while_the_client_is_open_is_written_redacted() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let s = Scratch::new("panic");
    let child = poking(&s, &model, Poke::Panic, None);
    let (text, status) = poked(&s, &child, "the provider said");
    assert!(!text.contains(SEEDED), "the key was shown: {text}");
    assert!(
        text.contains("thread 'atomic-test-poke' panicked at"),
        "atomic's hook wrote the panic: {text}"
    );
    assert!(
        text.contains("the provider said [REDACTED]"),
        "redacted: {text}"
    );
    assert!(
        status.is_some_and(|s| s.success()),
        "the client went on and quit with 0: {status:?}: {text}"
    );
}

/// While the client is open, what anything in the process writes to its
/// standard error goes to the log it names, each line redacted, and nothing
/// of it draws over the client; when the client closes, standard error is
/// back and its lines are said again there. The log is the owner's alone.
#[test]
fn standard_error_while_the_client_is_open_is_set_aside_redacted() {
    use std::os::unix::fs::PermissionsExt;
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let s = Scratch::new("aside");
    let log = s.dir.join("private/terminal-client.log");
    // One an earlier client left, open to others, is emptied and made private.
    // Longer than what this client writes, so that none of it is left.
    std::fs::write(&log, "an earlier line\n".repeat(2000)).unwrap();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    let child = poking(&s, &model, Poke::Write, Some(log.clone()));
    let mut session = Session::start(s.command(&child));
    let ready = session.wait_until(Duration::from_secs(90), |text| text.contains("synthetic"));
    assert!(ready, "the client drew its composer: {}", session.text());
    std::fs::write(s.dir.join("poke"), "").unwrap();
    let written = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("a library said [REDACTED]")
    };
    let until = Instant::now() + Duration::from_secs(20);
    while !written() && Instant::now() < until {
        session.pump();
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(written(), "the line went to the log, redacted");
    let drawn = session.text();
    let status = session.quit(Duration::from_secs(20));
    session.keep(&s.dir.join("screen.txt"));
    let text = session.text();
    assert!(
        !drawn.contains("a library said"),
        "nothing drew over the client: {drawn}"
    );
    assert!(
        status.is_some_and(|s| s.success()),
        "the client quit with 0: {status:?}: {text}"
    );
    let kept = std::fs::read_to_string(&log).unwrap();
    assert!(!kept.contains(SEEDED), "the key was kept: {kept}");
    assert!(
        !kept.contains("an earlier line"),
        "the log was emptied: {kept}"
    );
    assert!(!text.contains(SEEDED), "the key was shown: {text}");
    let header = format!(
        "atomic: while Codex's terminal client was open, this process wrote {} line(s) to its \
         standard error, kept in {}",
        kept.lines().count(),
        log.display()
    );
    let at = text
        .find(&header)
        .unwrap_or_else(|| panic!("{header:?} in: {text}"));
    assert!(
        text[at..].contains("  a library said [REDACTED]"),
        "said again once the client closed: {text}"
    );
    let mode = std::fs::metadata(&log).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the log is the owner's alone");
}

/// A log that cannot be opened privately refuses the client before it
/// starts, standard error untouched: one in a directory closed to its owner
/// (permission denied), one that is a link to a file elsewhere, which is
/// neither followed nor made, and one that is a link to itself.
#[test]
fn a_log_that_cannot_be_opened_privately_refuses_the_client() {
    use std::os::unix::fs::PermissionsExt;
    let s = Scratch::new("aside-refused");
    let closed = s.dir.join("closed");
    std::fs::create_dir(&closed).unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let looped = s.dir.join("private/looped.log");
    std::os::unix::fs::symlink(&looped, &looped).unwrap();
    let elsewhere = s.dir.join("elsewhere.log");
    let linked = s.dir.join("private/linked.log");
    std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
    for (log, errno) in [
        (closed.join("terminal-client.log"), "(os error 13)"),
        (linked.clone(), "(os error 40)"),
        (looped.clone(), "(os error 40)"),
    ] {
        let mut child = s.child(
            s.codex_home(),
            s.records(),
            None,
            provider_args("http://127.0.0.1:9/v1", &s.dir.join("work")),
        );
        child.stderr_log = Some(log.clone());
        let out = s.run(&child);
        let err = refusal(&out);
        assert!(
            err.starts_with(&format!(
                "set standard error aside in {}: open {}: ",
                log.display(),
                log.display()
            )),
            "{err}"
        );
        assert!(err.ends_with(errno), "{errno}: {err}");
    }
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!closed.join("terminal-client.log").exists());
    assert!(!elsewhere.exists(), "the link was not followed");
}

/// The atomic binary.
const ATOMIC: &str = env!("CARGO_BIN_EXE_atomic");

/// The variable a test build reads the console's default address from.
const TEST_DEFAULT: &str = "ATOMIC_TEST_CONSOLE_DEFAULT_ADDR";

/// A project for bare `atomic`, under Cargo's target tmp (atomic refuses
/// state under `/tmp`): `project`, a git repository holding only a
/// manifest, beside a `home` for the person.
struct Project {
    dir: PathBuf,
}

impl Project {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("codex-client")
            .join(name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        for sub in ["home", "project"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let dir = std::fs::canonicalize(dir).unwrap();
        std::fs::write(dir.join("project/atomic.yaml"), "atomic: 1\nname: notes\n").unwrap();
        let git = Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.join("project"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(git.success());
        Self { dir }
    }

    fn root(&self) -> PathBuf {
        self.dir.join("project")
    }

    /// `atomic <args>` in the project with nothing of the person's: its own
    /// homes, the model at `model`, the console's default address a free
    /// port, and every proxy at a closed port on loopback, for all but
    /// loopback.
    fn atomic(&self, model: &FakeModel, args: &[&str]) -> Command {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = Command::new(ATOMIC);
        c.args(args)
            .current_dir(self.root())
            .env("HOME", self.dir.join("home"))
            .env("ATOMIC_HOME", self.dir.join("atomic-home"))
            .env("XDG_CONFIG_HOME", self.dir.join("home/.config"))
            .env(TEST_DEFAULT, free.local_addr().unwrap().to_string())
            .env("ATOMIC_DETECT_OLLAMA_ADDR", "127.0.0.1:9")
            .env("ATOMIC_MODEL_BASE_URL", model.base_url())
            .env("ATOMIC_MODEL", "synthetic")
            .env("RUST_LOG", "error");
        for gone in [
            "XDG_DATA_HOME",
            "CODEX_HOME",
            "CODEX_SQLITE_HOME",
            "ATOMIC_PROFILE",
            "ATOMIC_DATABASE_URL",
            "ATOMIC_EXECUTOR_ID",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
        ] {
            c.env_remove(gone);
        }
        for proxy in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            c.env(proxy, "http://127.0.0.1:9");
        }
        c.env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost");
        c
    }

    /// The project's state directory, as atomic names it.
    fn state(&self, model: &FakeModel) -> PathBuf {
        let out = self
            .atomic(model, &["debug", "state-dir"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
    }

    /// The project's private state directory.
    fn private(&self, model: &FakeModel) -> PathBuf {
        let state = self.state(model);
        self.dir
            .join("atomic-home/private")
            .join(state.file_name().unwrap())
    }
}

/// Kill the process `pid` if it is still running after `patience`, so that
/// a test reading it line by line cannot wait for ever; disarmed by setting
/// what this returns.
fn watchdog(pid: u32, patience: Duration) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let disarmed = std::sync::Arc::clone(&done);
    std::thread::spawn(move || {
        let until = Instant::now() + patience;
        while Instant::now() < until {
            if disarmed.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if !disarmed.load(std::sync::atomic::Ordering::SeqCst) {
            // SAFETY: signalling a child the test started and has not reaped.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
    });
    done
}

/// Whether some process holds the execution lock at `lock`.
fn lock_held(lock: &Path) -> bool {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock)
        .unwrap();
    match file.try_lock() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(e)) => panic!("lock {}: {e}", lock.display()),
    }
}

/// The directories the threads on the app-server at `link` work in, as a
/// stock client lists them.
fn session_dirs(rt: &tokio::runtime::Runtime, link: &Path) -> Vec<PathBuf> {
    rt.block_on(async {
        let client = atomic_core::testing::stock::StockClient::attach(link).await;
        let listed = client.request("thread/list", serde_json::json!({})).await;
        listed["data"]
            .as_array()
            .expect("a list")
            .iter()
            .filter_map(|t| t["cwd"].as_str().map(PathBuf::from))
            .collect()
    })
}

/// The first turn's request whose input holds `prompt`, as JSON text: not
/// the request Codex's client makes beside it for the session's title.
fn asked(model: &FakeModel, prompt: &str) -> Option<String> {
    model
        .requests()
        .iter()
        .map(|r| r.to_string())
        .find(|r| r.contains(prompt) && !r.contains("Generate a concise, single-line task title"))
}

/// Bare `atomic` on a terminal, in a project nothing else runs, is the
/// all-in-one mode: it takes the execution lock, serves the console, starts
/// the project's app-server and opens Codex's terminal client on it, at the
/// project's link, on a new session in the directory it was started in, here
/// a directory below the project's root.
/// The prompt typed there reaches the model through that server, and the
/// answer is drawn. Closing the client stops the runtime: the process
/// exits 0, the lock is released and the console's record removed.
#[test]
fn bare_atomic_on_a_terminal_opens_codexs_client_on_its_own_app_server() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let p = Project::new("bare");
    let private = p.private(&model);
    let link = p.state(&model).join("app-server.sock");

    let below = p.root().join("src");
    std::fs::create_dir(&below).unwrap();
    let mut command = p.atomic(&model, &[]);
    command.current_dir(&below);
    let mut session = Session::start(command);
    let opening = "atomic: opening Codex's terminal client on this project's app-server; closing \
                   it stops this project's runtime";
    let prompted = session.prompt(opening, "Say hello from bare atomic.");
    let answered =
        prompted && session.wait_until(Duration::from_secs(60), |text| text.contains(ANSWER));
    let dirs = session_dirs(&rt, &link);
    let held = lock_held(&private.join("runtime.lock"));
    let recorded = private.join("console.json").exists();
    let status = if answered {
        session.quit(Duration::from_secs(60))
    } else {
        None
    };
    session.keep(&p.dir.join("screen.txt"));
    let text = session.text();
    assert!(
        text.contains(&format!(
            "atomic serve: Codex clients attach with `codex --remote unix://{}`",
            link.display()
        )),
        "{text}"
    );
    assert!(text.contains("atomic serve: console at http://"), "{text}");
    assert!(
        prompted,
        "the client drew its composer after {opening:?}: {text}"
    );
    assert!(answered, "the fake model's answer was drawn: {text}");
    assert!(
        held && recorded,
        "while it was open, the lock was held and the console recorded"
    );
    let request =
        asked(&model, "Say hello from bare atomic.").expect("the prompt reached the model");
    let request_model: serde_json::Value = serde_json::from_str(&request).unwrap();
    assert_eq!(
        request_model["model"], "synthetic",
        "the session uses the project's model"
    );
    // The session works where atomic was started.
    assert!(
        !dirs.is_empty() && dirs.iter().all(|d| d == &below),
        "the session's directory is {}: {dirs:?}",
        below.display()
    );
    assert!(
        status.is_some_and(|s| s.success()),
        "closing the client stopped atomic with 0: {status:?}: {text}"
    );
    let closed = &text[text.find(ANSWER).unwrap()..];
    assert!(
        closed.contains("atomic: Codex's terminal client closed"),
        "{closed}"
    );
    assert!(closed.contains("atomic serve: stopping;"), "{closed}");
    assert!(
        !lock_held(&private.join("runtime.lock")),
        "the lock was released"
    );
    assert!(
        !private.join("console.json").exists(),
        "the console's record was removed"
    );
}

/// A session in bare `atomic`'s terminal client makes no model call of its
/// own to title itself: atomic's server refuses the hidden thread Codex's
/// client starts for that, so the only model call is the session's turn.
#[test]
fn a_session_makes_no_title_call() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let p = Project::new("bare-no-title");
    let mut session = Session::start(p.atomic(&model, &[]));
    let opening = "atomic: opening Codex's terminal client on this project's app-server";
    let prompted = session.prompt(opening, "Say hello without a title.");
    let answered =
        prompted && session.wait_until(Duration::from_secs(60), |text| text.contains(ANSWER));
    // Long enough for the client to have asked for a title, had it been let.
    session.wait_until(Duration::from_secs(5), |_| false);
    let status = session.quit(Duration::from_secs(60));
    session.keep(&p.dir.join("screen.txt"));
    let text = session.text();
    assert!(answered, "the fake model's answer was drawn: {text}");
    let requests: Vec<String> = model.requests().iter().map(|r| r.to_string()).collect();
    let titles = requests
        .iter()
        .filter(|r| r.contains("Generate a concise, single-line task title"))
        .count();
    assert_eq!(titles, 0, "a title was asked of the model: {requests:?}");
    assert_eq!(
        model.calls(),
        1,
        "the session's turn is the only model call: {requests:?}"
    );
    assert!(status.is_some_and(|s| s.success()), "{status:?}: {text}");
}

/// `/recap` in bare `atomic`'s terminal client makes no model call: atomic's
/// server refuses the hidden thread Codex's client starts to recap the
/// session, as it refuses the one for its title, so the client says it
/// could not make one and the only model call is the session's turn.
#[test]
fn a_sessions_recap_makes_no_model_call() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let p = Project::new("bare-no-recap");
    let mut session = Session::start(p.atomic(&model, &[]));
    let opening = "atomic: opening Codex's terminal client on this project's app-server";
    let prompted = session.prompt(opening, "Say hello before the recap.");
    let answered =
        prompted && session.wait_until(Duration::from_secs(60), |text| text.contains(ANSWER));
    let mut refused = false;
    if answered {
        std::thread::sleep(Duration::from_secs(1));
        session.controller.write_all(b"/recap").unwrap();
        std::thread::sleep(Duration::from_millis(500));
        session.controller.write_all(b"\r").unwrap();
        refused = session.wait_until(Duration::from_secs(30), |text| {
            text.contains("Could not generate a recap")
        });
    }
    let status = session.quit(Duration::from_secs(60));
    session.keep(&p.dir.join("screen.txt"));
    let text = session.text();
    assert!(answered, "the fake model's answer was drawn: {text}");
    assert!(refused, "the client said it could not recap: {text}");
    let requests: Vec<String> = model.requests().iter().map(|r| r.to_string()).collect();
    assert_eq!(
        model.calls(),
        1,
        "the session's turn is the only model call: {requests:?}"
    );
    assert!(status.is_some_and(|s| s.success()), "{status:?}: {text}");
}

/// A second bare `atomic` on a terminal, while a supervised `atomic serve`
/// runs the project, attaches: it opens Codex's terminal client on that
/// serve's app-server, at the project's link, and the prompt typed there is
/// answered through it. Closing the client ends only the second `atomic`:
/// the serve goes on running, holding the lock it took.
#[test]
fn a_second_bare_atomic_opens_codexs_client_on_the_holders_app_server() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let p = Project::new("attach");
    let private = p.private(&model);
    let mut serve = p
        .atomic(&model, &["serve"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let guard = watchdog(serve.id(), Duration::from_secs(300));
    let mut said = std::io::BufReader::new(serve.stderr.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        let n = std::io::BufRead::read_line(&mut said, &mut line).unwrap();
        assert!(n > 0, "atomic serve stopped before it served");
        if line.contains("serving until stopped") {
            break;
        }
    }
    let owner = std::fs::read_to_string(private.join("runtime.lock.owner")).unwrap();
    assert!(
        owner.starts_with(&format!("pid {} ", serve.id())),
        "{owner}"
    );

    let mut session = Session::start(p.atomic(&model, &[]));
    let opening = "atomic: opening Codex's terminal client on that process's app-server; closing \
                   it leaves that process running";
    let prompted = session.prompt(opening, "Say hello from the second atomic.");
    let answered =
        prompted && session.wait_until(Duration::from_secs(60), |text| text.contains(ANSWER));
    let status = if answered {
        session.quit(Duration::from_secs(60))
    } else {
        None
    };
    session.keep(&p.dir.join("screen.txt"));
    let text = session.text();
    let still = serve.try_wait().unwrap();
    // SAFETY: signalling a child this test started and has not reaped.
    unsafe { libc::kill(serve.id() as libc::pid_t, libc::SIGTERM) };
    let _ = serve.wait();
    guard.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        text.contains("atomic: this project's runs are being executed already"),
        "{text}"
    );
    assert!(
        prompted,
        "the client drew its composer after {opening:?}: {text}"
    );
    assert!(answered, "the fake model's answer was drawn: {text}");
    let request =
        asked(&model, "Say hello from the second atomic.").expect("the prompt reached the model");
    let request: serde_json::Value = serde_json::from_str(&request).unwrap();
    assert_eq!(
        request["model"], "synthetic",
        "the session uses the project's model"
    );
    assert!(
        !text.contains("unfinished run(s)") && !text.contains("atomic serve:"),
        "the second atomic started a control plane: {text}"
    );
    assert!(
        status.is_some_and(|s| s.success()),
        "closing the client ended the second atomic with 0: {status:?}: {text}"
    );
    assert!(
        still.is_none(),
        "the serve stopped with the client: {still:?}"
    );
    assert_eq!(
        std::fs::read_to_string(private.join("runtime.lock.owner")).unwrap(),
        owner,
        "the lock stayed the serve's"
    );
}

/// What of a running `atomic`'s app-server is in the project's state
/// directory `state`: the socket the project's link names, which must be
/// there, and the server's own links, `app-server-<pid>-<n>.sock`.
fn app_server_files(state: &Path, pid: u32) -> (PathBuf, Vec<PathBuf>) {
    let socket = std::fs::read_link(state.join("app-server.sock")).expect("the project's link");
    assert!(
        std::fs::symlink_metadata(&socket).is_ok(),
        "the socket {} is there",
        socket.display()
    );
    (socket, own_links(state, pid))
}

/// The links process `pid`'s app-servers keep in `state` by their own names.
fn own_links(state: &Path, pid: u32) -> Vec<PathBuf> {
    let own = format!("app-server-{pid}-");
    std::fs::read_dir(state)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&own))
        })
        .collect()
}

/// `command` with SIGINT and SIGTERM at their defaults, as a terminal gives
/// them: a test run as a background job inherits SIGINT ignored, and atomic
/// keeps ignoring a stop signal it was started ignoring.
fn with_stop_signals(mut command: Command) -> Command {
    // SAFETY: signal is async-signal-safe, and only resets two dispositions
    // in the child before it executes atomic.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            for signal in [libc::SIGINT, libc::SIGTERM] {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    command
}

/// Whether nothing is at `path`, not even a dangling link.
fn gone(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// `atomic serve` and bare `atomic` on a terminal stop on SIGTERM and on
/// SIGINT by atomic's own shutdown, and exit 0: the execution lock released,
/// the console's record removed, and nothing of the app-server left behind,
/// neither its socket nor any link to it.
#[test]
fn serve_and_bare_atomic_stop_their_app_server_on_a_signal() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    for (name, bare, signal) in [
        ("serve-term", false, libc::SIGTERM),
        ("serve-int", false, libc::SIGINT),
        ("bare-term", true, libc::SIGTERM),
        ("bare-int", true, libc::SIGINT),
    ] {
        let p = Project::new(&format!("stop-{name}"));
        let state = p.state(&model);
        let private = p.private(&model);
        let lock = private.join("runtime.lock");
        let record = private.join("console.json");
        let (pid, socket, links, held, recorded, code, said) = if bare {
            let mut session = Session::start(with_stop_signals(p.atomic(&model, &[])));
            let opening = "atomic: opening Codex's terminal client on this project's app-server";
            let ready = session.wait_until(Duration::from_secs(90), |text| {
                text.find(opening).is_some_and(|at| {
                    text[at..].contains("synthetic") || text[at..].contains("To get started")
                })
            });
            session.keep(&p.dir.join("screen.txt"));
            assert!(ready, "{name}: the client opened: {}", session.text());
            let pid = session.process.id();
            let (socket, links) = app_server_files(&state, pid);
            let (held, recorded) = (lock_held(&lock), record.exists());
            // SAFETY: signalling a child this test started and has not reaped.
            assert_eq!(unsafe { libc::kill(pid as libc::pid_t, signal) }, 0);
            session.wait_until(Duration::from_secs(60), |_| false);
            session.keep(&p.dir.join("screen.txt"));
            let code = session.status.and_then(|s| s.code());
            (pid, socket, links, held, recorded, code, session.text())
        } else {
            let mut serve = with_stop_signals(p.atomic(&model, &["serve"]))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let guard = watchdog(serve.id(), Duration::from_secs(120));
            let mut reader = std::io::BufReader::new(serve.stderr.take().unwrap());
            let mut said = String::new();
            while !said.contains("serving until stopped") {
                let mut line = String::new();
                let n = std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
                assert!(
                    n > 0,
                    "{name}: atomic serve stopped before it served: {said}"
                );
                said.push_str(&line);
            }
            let pid = serve.id();
            let (socket, links) = app_server_files(&state, pid);
            let (held, recorded) = (lock_held(&lock), record.exists());
            // SAFETY: signalling a child this test started and has not reaped.
            assert_eq!(unsafe { libc::kill(pid as libc::pid_t, signal) }, 0);
            std::io::Read::read_to_string(&mut reader, &mut said).unwrap();
            let status = serve.wait().unwrap();
            guard.store(true, std::sync::atomic::Ordering::SeqCst);
            (pid, socket, links, held, recorded, status.code(), said)
        };
        assert!(
            held && recorded,
            "{name}: while it ran, the lock was held and the console recorded"
        );
        assert!(!links.is_empty(), "{name}: the server's own link was there");
        assert_eq!(code, Some(0), "{name}: {said}");
        assert!(said.contains("atomic serve: stopping;"), "{name}: {said}");
        assert!(!lock_held(&lock), "{name}: the lock was released");
        assert!(gone(&record), "{name}: the console's record was removed");
        assert!(
            gone(&state.join("app-server.sock")),
            "{name}: the project's link to the app-server is still there"
        );
        assert!(
            gone(&socket),
            "{name}: the socket {} is still there",
            socket.display()
        );
        for link in &links {
            assert!(
                gone(link),
                "{name}: the server's link {} is still there",
                link.display()
            );
        }
        assert!(
            own_links(&state, pid).is_empty(),
            "{name}: {:?}",
            own_links(&state, pid)
        );
    }
}

/// Bare `atomic` whose standard input or output is not a terminal opens no
/// client: it serves the project with the console until stopped, as before.
#[test]
fn bare_atomic_off_a_terminal_serves_without_the_client() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let p = Project::new("headless");
    for (name, stdin_null) in [("stdin", true), ("stdout", false)] {
        let (controller, device) = open_pty(40, 120);
        let mut command = p.atomic(&model, &[]);
        command.stderr(Stdio::from(device.try_clone().unwrap()));
        if stdin_null {
            command
                .stdin(Stdio::null())
                .stdout(Stdio::from(device.try_clone().unwrap()));
        } else {
            command
                .stdin(Stdio::from(device.try_clone().unwrap()))
                .stdout(Stdio::null());
        }
        drop(device);
        let mut process = command.spawn().unwrap();
        drop(command);
        let guard = watchdog(process.id(), Duration::from_secs(120));
        let mut reader = std::io::BufReader::new(controller);
        let mut seen = String::new();
        let mut line = String::new();
        while !seen.contains("serving until stopped") {
            line.clear();
            let n = std::io::BufRead::read_line(&mut reader, &mut line).unwrap_or(0);
            assert!(n > 0, "{name}: atomic stopped before it served: {seen}");
            seen.push_str(&line);
        }
        // SAFETY: signalling a child this test started and has not reaped.
        unsafe { libc::kill(process.id() as libc::pid_t, libc::SIGTERM) };
        let status = process.wait().unwrap();
        guard.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            seen.contains("keeps executing the project's runs until stopped (Ctrl-C stops it)"),
            "{name}: {seen}"
        );
        assert!(
            !seen.contains("opening Codex's terminal client"),
            "{name}: a client opened off a terminal: {seen}"
        );
        assert_eq!(status.code(), Some(0), "{name}: {seen}");
    }
}

/// A second bare `atomic` on a terminal opens no client where nothing
/// answers at the project's link, here a link to itself in place of the
/// holder's: refused the lock, it names the holder's console and exits, as
/// off a terminal.
#[test]
fn a_second_bare_atomic_opens_no_client_where_nothing_answers() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let p = Project::new("attach-nothing");
    let link = p.state(&model).join("app-server.sock");
    let mut serve = p
        .atomic(&model, &["serve"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let guard = watchdog(serve.id(), Duration::from_secs(300));
    let mut said = std::io::BufReader::new(serve.stderr.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        let n = std::io::BufRead::read_line(&mut said, &mut line).unwrap();
        assert!(n > 0, "atomic serve stopped before it served");
        if line.contains("serving until stopped") {
            break;
        }
    }
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&link, &link).unwrap();

    let mut session = Session::start(p.atomic(&model, &[]));
    session.wait_until(Duration::from_secs(60), |_| false);
    session.keep(&p.dir.join("screen.txt"));
    let text = session.text();
    let status = session.status;
    // SAFETY: signalling a child this test started and has not reaped.
    unsafe { libc::kill(serve.id() as libc::pid_t, libc::SIGTERM) };
    let _ = serve.wait();
    guard.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        text.contains("atomic: another atomic process is executing this project's runs"),
        "{text}"
    );
    assert!(
        !text.contains("opening Codex's terminal client"),
        "a client opened on a link nothing answers at: {text}"
    );
    assert_eq!(status.and_then(|s| s.code()), Some(0), "{text}");
}

/// Bare `atomic` started outside the project it names (`--project`) opens
/// the client's session in the project's root, not in the directory it was
/// started in.
#[test]
fn bare_atomic_started_outside_its_project_opens_the_session_in_the_project() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let p = Project::new("bare-outside");
    let root = p.root();
    let mut command = p.atomic(&model, &["--project", root.to_str().unwrap()]);
    command.current_dir(p.dir.join("home"));
    let mut session = Session::start(command);
    let opening = "atomic: opening Codex's terminal client on this project's app-server";
    let prompted = session.prompt(opening, "Say hello from outside.");
    let answered =
        prompted && session.wait_until(Duration::from_secs(60), |text| text.contains(ANSWER));
    let dirs = if answered {
        session_dirs(&rt, &p.state(&model).join("app-server.sock"))
    } else {
        Vec::new()
    };
    let status = if answered {
        session.quit(Duration::from_secs(60))
    } else {
        None
    };
    session.keep(&p.dir.join("screen.txt"));
    let text = session.text();
    assert!(answered, "the fake model's answer was drawn: {text}");
    // The session works in the project's root, not where atomic was started.
    assert!(
        !dirs.is_empty() && dirs.iter().all(|d| d == &root),
        "the session's directory is {}: {dirs:?}",
        root.display()
    );
    assert!(status.is_some_and(|s| s.success()), "{status:?}: {text}");
}

/// A call of the shell tool `request` offers, running `cmd`.
#[cfg(feature = "sandbox-tests")]
fn shell_call(request: &serde_json::Value, cmd: &str) -> Reply {
    let mut names = Vec::new();
    for tool in request["tools"].as_array().into_iter().flatten() {
        if let Some(name) = tool["name"].as_str() {
            names.push(name.to_owned());
        }
    }
    let (name, arguments) = if names.iter().any(|n| n == "exec_command") {
        (
            "exec_command",
            serde_json::json!({ "cmd": cmd, "yield_time_ms": 20000 }),
        )
    } else if names.iter().any(|n| n == "shell_command") {
        ("shell_command", serde_json::json!({ "command": cmd }))
    } else if names.iter().any(|n| n == "shell") {
        (
            "shell",
            serde_json::json!({ "command": ["bash", "-lc", cmd] }),
        )
    } else {
        return Reply::Text(format!("no shell tool among {names:?}"));
    };
    Reply::Tool {
        name: name.into(),
        arguments,
    }
}

/// The person's own session in bare atomic's terminal client is denied
/// what atoms' commands are, under the real sandbox: a command the model
/// runs there cannot read the project's private state nor a credential
/// place in the person's home, while it reads the project.
// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn the_persons_session_in_bare_atomic_is_denied_what_atoms_are() {
    support::require_sandbox();
    const PROMPT: &str = "Read the three files for me.";
    let rt = runtime();
    let commands: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let model = rt
        .block_on(FakeModel::respond({
            let commands = std::sync::Arc::clone(&commands);
            move |request| {
                let text = request.to_string();
                if !text.contains(PROMPT) || text.contains("Generate a concise") {
                    return Reply::Text("A title".into());
                }
                let done = text.matches("\"type\":\"function_call_output\"").count();
                match commands.lock().unwrap().get(done) {
                    Some(cmd) => shell_call(request, cmd),
                    None => Reply::Text("Done reading.".into()),
                }
            }
        }))
        .unwrap();
    let p = Project::new("bare-denied");
    let private = p.private(&model);
    std::fs::create_dir_all(&private).unwrap();
    std::fs::write(private.join("canary.txt"), "PRIVATE-CANARY\n").unwrap();
    let ssh = p.dir.join("home/.ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::write(ssh.join("id_canary"), "SSH-CANARY\n").unwrap();
    std::fs::write(p.root().join("notes.txt"), "PROJECT-READABLE\n").unwrap();
    *commands.lock().unwrap() = vec![
        format!("cat {}", private.join("canary.txt").display()),
        format!("cat {}", ssh.join("id_canary").display()),
        format!("cat {}", p.root().join("notes.txt").display()),
    ];

    let mut session = Session::start(p.atomic(&model, &[]));
    let opening = "atomic: opening Codex's terminal client on this project's app-server";
    let prompted = session.prompt(opening, PROMPT);
    let read = prompted
        && session.wait_until(Duration::from_secs(90), |text| {
            text.contains("Done reading.")
        });
    let status = session.quit(Duration::from_secs(60));
    session.keep(&p.dir.join("screen.txt"));
    let text = session.text();
    assert!(read, "the model's commands ran and it answered: {text}");
    let asked: String = model
        .requests()
        .iter()
        .map(|r| r.to_string())
        .filter(|r| r.contains(PROMPT))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        asked.contains("PROJECT-READABLE"),
        "the session read its project: {asked}"
    );
    assert!(!asked.contains("PRIVATE-CANARY"), "{asked}");
    assert!(!asked.contains("SSH-CANARY"), "{asked}");
    assert!(status.is_some_and(|s| s.success()), "{status:?}: {text}");
}

/// The atomic home's `scratch/`, not there when the person's session
/// starts, is denied to the session's commands all the same: what an atom's
/// workspace puts there while the session runs, its later commands cannot
/// read.
// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn a_session_cannot_read_scratch_made_while_it_runs() {
    support::require_sandbox();
    const PROMPT: &str = "Look at the scratch.";
    let p = Project::new("bare-scratch-later");
    let scratch = p.dir.join("atomic-home/scratch");
    let canary = scratch.join("x/run/a1/canary.txt");
    let read = format!("cat {}; echo scratch=$?", canary.display());
    let planted = canary.clone();
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(move |request| {
            let text = request.to_string();
            if !text.contains(PROMPT) || text.contains("Generate a concise") {
                return Reply::Text("A title".into());
            }
            match text.matches("\"type\":\"function_call_output\"").count() {
                0 => shell_call(request, "echo first"),
                // Between its commands, as an atom's workspace would.
                1 => {
                    std::fs::create_dir_all(planted.parent().unwrap()).unwrap();
                    std::fs::write(&planted, "SCRATCH-CANARY\n").unwrap();
                    shell_call(request, &read)
                }
                _ => Reply::Text("Done looking.".into()),
            }
        }))
        .unwrap();
    let _ = std::fs::remove_dir_all(&scratch);
    let mut session = Session::start(p.atomic(&model, &[]));
    let opening = "atomic: opening Codex's terminal client on this project's app-server";
    let prompted = session.prompt(opening, PROMPT);
    let done = prompted
        && session.wait_until(Duration::from_secs(90), |text| {
            text.contains("Done looking.")
        });
    let status = session.quit(Duration::from_secs(60));
    session.keep(&p.dir.join("screen.txt"));
    let text = session.text();
    assert!(done, "the model's commands ran and it answered: {text}");
    let asked: String = model
        .requests()
        .iter()
        .map(|r| r.to_string())
        .filter(|r| r.contains(PROMPT))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(asked.contains("scratch=1"), "the read was refused: {asked}");
    assert!(!asked.contains("SCRATCH-CANARY"), "{asked}");
    assert!(status.is_some_and(|s| s.success()), "{status:?}: {text}");
}

/// Bare `atomic` on a terminal in a directory with no manifest opens
/// Codex's terminal client there, on a runtime of the directory's own: the
/// session edits a file and runs the directory's tests under session
/// permissions, denied the directory's private state, and closing the
/// client stops the runtime with 0. Off a terminal it still prints help.
// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn bare_atomic_in_a_directory_with_no_manifest_edits_and_tests_there() {
    support::require_sandbox();
    const PROMPT: &str = "Fix the note and run the tests.";
    let rt = runtime();
    let commands: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let model = rt
        .block_on(FakeModel::respond({
            let commands = std::sync::Arc::clone(&commands);
            move |request| {
                let text = request.to_string();
                if !text.contains(PROMPT) || text.contains("Generate a concise") {
                    return Reply::Text("A title".into());
                }
                let done = text.matches("\"type\":\"function_call_output\"").count();
                match commands.lock().unwrap().get(done) {
                    Some(cmd) => shell_call(request, cmd),
                    None => Reply::Text("Fixed and tested.".into()),
                }
            }
        }))
        .unwrap();
    let p = Project::new("bare-no-manifest");
    std::fs::remove_file(p.root().join("atomic.yaml")).unwrap();
    std::fs::write(p.root().join("note.txt"), "broken\n").unwrap();
    std::fs::write(
        p.root().join("test.sh"),
        "#!/bin/sh\nif [ \"$(cat note.txt)\" = fixed ]; then echo TESTS-PASSED; else echo TESTS-FAILED; exit 1; fi\n",
    )
    .unwrap();
    // Off a terminal, a directory with no manifest still gets help, and
    // nothing is served: what still runs after a minute is stopped.
    let off = p
        .atomic(&model, &[])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let guard = watchdog(off.id(), Duration::from_secs(60));
    let help = off.wait_with_output().unwrap();
    guard.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        help.status.success() && String::from_utf8_lossy(&help.stdout).contains("Usage"),
        "{help:?}"
    );
    let private = p.private(&model);
    std::fs::create_dir_all(&private).unwrap();
    std::fs::write(private.join("canary.txt"), "PRIVATE-CANARY\n").unwrap();
    *commands.lock().unwrap() = vec![
        "printf 'fixed\\n' > note.txt && sh test.sh".to_owned(),
        format!(
            "cat {}; echo private=$?",
            private.join("canary.txt").display()
        ),
    ];

    let mut session = Session::start(p.atomic(&model, &[]));
    let opening = "atomic: opening Codex's terminal client on this project's app-server";
    let prompted = session.prompt(opening, PROMPT);
    let done = prompted
        && session.wait_until(Duration::from_secs(90), |text| {
            text.contains("Fixed and tested.")
        });
    let status = session.quit(Duration::from_secs(60));
    session.keep(&p.dir.join("screen.txt"));
    let text = session.text();
    assert!(done, "the model's commands ran and it answered: {text}");
    let asked: String = model
        .requests()
        .iter()
        .map(|r| r.to_string())
        .filter(|r| r.contains(PROMPT))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        std::fs::read_to_string(p.root().join("note.txt")).unwrap(),
        "fixed\n",
        "the session edited the file"
    );
    assert!(asked.contains("TESTS-PASSED"), "the tests ran: {asked}");
    assert!(
        asked.contains("private=1") && !asked.contains("PRIVATE-CANARY"),
        "the private state was denied: {asked}"
    );
    assert!(status.is_some_and(|s| s.success()), "{status:?}: {text}");
    assert!(
        !p.root().join("atomic.yaml").exists() && !p.root().join(".atomic").exists(),
        "nothing of atomic's was written in the directory"
    );
}

/// Bare `atomic` in a project that is in the atomic home, such as an atom's
/// worktree, is refused before it makes any state for it, on a terminal or
/// off one.
#[test]
fn bare_atomic_refuses_a_project_in_the_atomic_home() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let p = Project::new("bare-in-atomic-home");
    let worktree = p.dir.join("atomic-home/projects/p/worktrees/a1");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join("atomic.yaml"), "atomic: 1\nname: notes\n").unwrap();
    let said = format!(
        "{} is too broad to work in: it is in the atomic home, {}, which holds atomic's own state",
        worktree.display(),
        p.dir.join("atomic-home").display()
    );
    let mut command = p.atomic(&model, &[]);
    command.current_dir(&worktree);
    let mut session = Session::start(command);
    session.wait_until(Duration::from_secs(60), |_| false);
    let text = session.text();
    assert!(text.contains(&said), "{said}: {text}");
    assert_eq!(session.status.and_then(|s| s.code()), Some(1), "{text}");
    let off = p
        .atomic(&model, &[])
        .current_dir(&worktree)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(off.status.code(), Some(1), "{off:?}");
    assert!(
        String::from_utf8_lossy(&off.stderr).contains(&said),
        "{off:?}"
    );
    let made: Vec<_> = std::fs::read_dir(p.dir.join("atomic-home/projects"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(made, ["p"], "no state was made for it");
}

/// Bare `atomic` on a terminal outside any project refuses to work in a
/// directory too broad for a session, before it makes any state for it: a
/// filesystem root, the home directory, a link to it, a directory in the
/// atomic home, and a credential place atomic denies.
#[test]
fn bare_atomic_refuses_a_directory_too_broad_to_work_in() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let p = Project::new("bare-too-broad");
    std::fs::remove_file(p.root().join("atomic.yaml")).unwrap();
    let home = p.dir.join("home");
    let link = p.dir.join("home-link");
    std::os::unix::fs::symlink(&home, &link).unwrap();
    let inside = p.dir.join("atomic-home/inside");
    let ssh = home.join(".ssh");
    for dir in [&inside, &ssh] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for (dir, why) in [
        (PathBuf::from("/"), "it is a filesystem root".to_owned()),
        (home.clone(), "it is your home directory".to_owned()),
        (link.clone(), "it is your home directory".to_owned()),
        (
            inside.clone(),
            format!(
                "it is in the atomic home, {}, which holds atomic's own state",
                p.dir.join("atomic-home").display()
            ),
        ),
        (
            ssh.clone(),
            format!(
                "it is in {}, which atomic denies every atom's commands",
                ssh.display()
            ),
        ),
        // The directory above the home and the atomic home.
        (
            p.dir.clone(),
            format!(
                "it holds {}, which a session there could write",
                home.display()
            ),
        ),
    ] {
        let mut command = p.atomic(&model, &[]);
        command.current_dir(&dir);
        let mut session = Session::start(command);
        session.wait_until(Duration::from_secs(60), |_| false);
        let text = session.text();
        // The working directory is the one the link leads to, as the
        // kernel resolves it.
        let said = format!(
            "{} is too broad to work in: {why}",
            std::fs::canonicalize(&dir).unwrap().display()
        );
        assert!(text.contains(&said), "{said}: {text}");
        assert!(text.contains("cd into a project directory"), "{text}");
        assert!(
            !text.contains("opening Codex's terminal client") && !text.contains("atomic serve:"),
            "{text}"
        );
        assert_eq!(session.status.and_then(|s| s.code()), Some(1), "{text}");
    }
    assert!(
        !p.dir.join("atomic-home/projects").exists(),
        "no state was made for a refused directory"
    );
    assert_eq!(model.calls(), 0);
}

/// What Codex's client would fail to start with, here a project
/// configuration of its own that does not parse, is found before the
/// runtime recovers any run, and said on the terminal: bare `atomic` exits 1
/// and serves nothing, rather than end the process from inside the client
/// once the runtime runs.
#[test]
fn a_client_that_would_not_start_is_said_before_the_runtime_runs() {
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(|_| Reply::Text(ANSWER.into())))
        .unwrap();
    let p = Project::new("preflight");
    std::fs::create_dir_all(p.root().join(".codex")).unwrap();
    std::fs::write(p.root().join(".codex/config.toml"), "model = [\n").unwrap();
    // Trusted, as the person's answer to Codex's question saves it, so the
    // client loads the project's own configuration; atoms never do.
    let codex = p.state(&model).join("codex");
    std::fs::create_dir_all(&codex).unwrap();
    std::fs::write(
        codex.join("config.toml"),
        format!(
            "[projects.{:?}]\ntrust_level = \"trusted\"\n",
            p.root().display().to_string()
        ),
    )
    .unwrap();
    let mut session = Session::start(p.atomic(&model, &[]));
    session.wait_until(Duration::from_secs(60), |_| false);
    session.keep(&p.dir.join("screen.txt"));
    let text = session.text();
    assert!(
        text.contains("load the configuration Codex's terminal client starts with"),
        "{text}"
    );
    assert!(
        !text.contains("serving until stopped")
            && !text.contains("opening Codex's terminal client"),
        "{text}"
    );
    assert_eq!(session.status.and_then(|s| s.code()), Some(1), "{text}");
}
