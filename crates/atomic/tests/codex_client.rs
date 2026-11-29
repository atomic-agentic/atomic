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

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, unsafe_code)]

use atomic_core::testing::{FakeModel, Reply};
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
}

/// The client's process: run only when a test starts this binary again with
/// [`CHILD`] set. It exits with the client's exit code, or 3 when the client
/// refused to start.
#[test]
#[ignore = "the client's process, started by the tests below"]
fn codex_client_child() {
    let child: Child = serde_json::from_str(&std::env::var(CHILD).unwrap()).unwrap();
    let dispatch_home = child.dispatch_home.clone();
    let result = atomic_core::codex::dispatch(&dispatch_home, move |paths| async move {
        let client = atomic_core::codex_client::TerminalClient {
            args: child.args.into_iter().map(Into::into).collect(),
            remote: child.remote,
            codex_home: child.codex_home,
            records: child.records,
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

    let (mut controller, device) = open_pty(40, 120);
    let mut command = s.command(&child);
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
    let mut process = command.spawn().unwrap();
    drop(command);
    // SAFETY: fcntl on a descriptor this test owns.
    unsafe {
        let fd = controller.as_raw_fd();
        let flags = libc::fcntl(fd, libc::F_GETFL);
        assert!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0);
    }

    let (mut screen, mut buf) = (Vec::new(), [0u8; 65536]);
    let (mut trusted, mut prompted, mut answered) = (false, false, false);
    let mut quit_at: Option<Instant> = None;
    let start = Instant::now();
    let status = loop {
        match controller.read(&mut buf) {
            Ok(n) => {
                answer_queries(&buf[..n], &mut controller);
                screen.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            // The device side has closed: the client is exiting.
            Err(e) if e.raw_os_error() == Some(libc::EIO) => {}
            Err(e) => panic!("read the pseudo-terminal: {e}"),
        }
        let text = plain(&screen);
        // Codex asks once whether to trust a folder it has not seen; take its
        // first choice, as a person would.
        if !trusted && text.contains("Trust this folder?") {
            std::thread::sleep(Duration::from_millis(300));
            controller.write_all(b"\r").unwrap();
            trusted = true;
        }
        if !prompted && text.contains("synthetic") && start.elapsed() > Duration::from_secs(3) {
            controller.write_all(b"Say hello.").unwrap();
            std::thread::sleep(Duration::from_millis(300));
            controller.write_all(b"\r").unwrap();
            prompted = true;
        }
        if prompted && !answered && text.contains(ANSWER) {
            answered = true;
            std::thread::sleep(Duration::from_millis(500));
            // Ctrl-C twice: Codex's client interrupts, then quits.
            controller.write_all(b"\x03").unwrap();
            std::thread::sleep(Duration::from_millis(300));
            controller.write_all(b"\x03").unwrap();
            quit_at = Some(Instant::now());
        }
        if let Some(status) = process.try_wait().unwrap() {
            break Some(status);
        }
        if start.elapsed() > Duration::from_secs(120)
            || quit_at.is_some_and(|t| t.elapsed() > Duration::from_secs(20))
        {
            process.kill().unwrap();
            process.wait().unwrap();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = plain(&screen);
    std::fs::write(s.dir.join("screen.txt"), &screen).unwrap();
    assert!(prompted, "the client drew its composer: {text}");
    assert!(answered, "the fake model's answer was drawn: {text}");
    assert!(
        status.is_some_and(|s| s.success()),
        "the client quit on Ctrl-C with 0: {status:?}: {text}"
    );
    assert!(model.calls() >= 1, "the prompt reached the model");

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
    assert!(
        s.records().join("log/codex-tui.log").is_file(),
        "the client's log is in the records' log/"
    );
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
