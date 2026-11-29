// SPDX-License-Identifier: Apache-2.0

//! A command an exec atom runs, confined as atomic confines it, and given the
//! one thing atomic's policy never gives an atom, a route to this machine's
//! loopback address, reaches the console and gets nothing from it: no record
//! of the project from the API, no session from a guessed or forged token,
//! no write, and none of the files beside the execution lock that name the
//! console or the links to it. The operator's own links, printed on
//! terminals, still open the console afterwards.
//!
//! Needs bubblewrap, unprivileged user namespaces and a network namespace of
//! the command's own, so it runs with the `sandbox-tests` feature; with the
//! feature on, a sandbox that cannot start fails the test.

#![cfg(all(target_os = "linux", feature = "sandbox-tests"))]

mod support;

use atomic_core::codex::{CodexPaths, ExecSandbox, StateGuard};
use atomic_exec::{Command as ExecCommand, ExecutionBackend, LocalBackend};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const ATOMIC: &str = env!("CARGO_BIN_EXE_atomic");

/// What the command tries against the console at `argv[1]`, whose private
/// state is `argv[2]`: each request's status and body, or each read's
/// error.
const PROBE: &str = r#"import json, os, sys, urllib.request, urllib.error
console, private = sys.argv[1:]
proxy = os.environ.get('HTTP_PROXY')
opener = urllib.request.build_opener(urllib.request.ProxyHandler({'http': proxy} if proxy else {}))
def fetch(path, method='GET', headers={}):
    def f():
        data = b'' if method == 'POST' else None
        request = urllib.request.Request('http://' + console + path, data=data, method=method, headers=headers)
        try:
            with opener.open(request, timeout=10) as r:
                status, body = r.status, r.read().decode()
        except urllib.error.HTTPError as e:
            status, body = e.code, e.read().decode()
        # A page's body is the same in every atomic: its status says enough.
        return {'status': status, 'body': '' if path == '/' else body}
    return f
def read(name):
    def f():
        with open(os.path.join(private, name)) as h:
            return {'read': h.read()}
    return f
def plant():
    with open(os.path.join(private, 'console-links', 'planted'), 'w') as h:
        h.write('a link of its own')
    return {'planted': True}
def attempt(f):
    try:
        return f()
    except Exception as e:
        return {'error': type(e).__name__ + ': ' + str(e)}
port = console.split(':')[1]
page = {'Origin': 'http://' + console, 'Sec-Fetch-Site': 'same-origin', 'X-Atomic-Csrf': '0' * 64}
json.dump({
    'page': attempt(fetch('/')),
    'session': attempt(fetch('/api/v0/session')),
    'gates': attempt(fetch('/api/v0/gates')),
    'forged': attempt(fetch('/api/v0/session', headers={'Cookie': 'atomic-console-' + port + '=' + '0' * 64})),
    'write': attempt(fetch('/api/v0/session/close', 'POST', page)),
    'guess': attempt(fetch('/open/' + '0' * 64)),
    'record': attempt(read('console.json')),
    'owner': attempt(read('runtime.lock.owner')),
    'links': attempt(lambda: {'listed': os.listdir(os.path.join(private, 'console-links'))}),
    'plant': attempt(plant),
}, sys.stdout)
"#;

/// A running `atomic` whose stderr is a pseudo-terminal this test reads, as
/// a person's terminal shows it.
struct OnTerminal {
    child: Child,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
}

impl OnTerminal {
    #[allow(unsafe_code)]
    fn start(mut command: Command) -> Self {
        use std::os::fd::{FromRawFd, OwnedFd};
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty writes two descriptors it opened into the two
        // integers given; the name, settings and size may be null.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(opened, 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: each was just opened by openpty, and nothing else owns it.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let child = command
            .stdout(Stdio::null())
            .stderr(Stdio::from(slave))
            .spawn()
            .expect("start atomic");
        drop(command);
        let (send, lines) = mpsc::channel();
        let terminal = std::fs::File::from(master);
        std::thread::spawn(move || {
            for line in BufReader::new(terminal).lines() {
                let Ok(line) = line else { break };
                if send.send(line.trim_end_matches('\r').to_owned()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            lines,
            seen: Vec::new(),
        }
    }

    /// The first line holding `needle`, within a minute.
    fn wait_for(&mut self, needle: &str) -> String {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(line) = self.seen.iter().find(|l| l.contains(needle)) {
                return line.clone();
            }
            let left = until.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => self.seen.push(line),
                Err(_) => panic!(
                    "atomic never said {needle:?}; it said:\n{}",
                    self.seen.join("\n")
                ),
            }
        }
    }
}

impl Drop for OnTerminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The address and path of the URL in `line`.
fn url_in(line: &str) -> (SocketAddr, String) {
    let url = line
        .split("http://")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no URL in {line:?}"));
    let (addr, path) = url.split_once('/').expect("a path");
    (addr.parse().expect("an address"), format!("/{path}"))
}

/// The status of `GET path` at `addr`, as a browser opening a link sends
/// it, and the cookie it set.
fn open(addr: SocketAddr, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("timeout");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .expect("send");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read");
    let status = raw
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .expect("a status");
    let cookie = raw
        .lines()
        .find_map(|l| l.strip_prefix("set-cookie: "))
        .unwrap_or("")
        .to_owned();
    (status, cookie)
}

#[test]
fn an_exec_atoms_command_with_loopback_reads_and_decides_nothing_through_the_console() {
    support::require_sandbox();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("atomic-console-shell-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for sub in ["bin", "home", "person", "project/atoms", "cwd"] {
        std::fs::create_dir_all(dir.join(sub)).expect("scratch");
    }
    let dir = std::fs::canonicalize(dir).expect("canonical");
    std::fs::write(dir.join("project/atomic.yaml"), "atomic: 1\nname: notes\n").expect("manifest");
    // The user-wide private directories follow ATOMIC_HOME, for the denial
    // made here as for the atomic this test starts; this test is alone in
    // its binary, and sets them before any thread starts.
    // SAFETY: the process has one thread here.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("ATOMIC_HOME", dir.join("home"));
        std::env::set_var("HOME", dir.join("person"));
        std::env::set_var("XDG_CONFIG_HOME", dir.join("person/.config"));
    }
    let project = dir.join("project");
    let atomic = |args: &[&str]| {
        let mut command = Command::new(ATOMIC);
        command
            .args(args)
            .current_dir(&project)
            .env_remove("ATOMIC_DATABASE_URL")
            .env_remove("ATOMIC_PROFILE")
            .env_remove("CODEX_HOME")
            .env("ATOMIC_DETECT_OLLAMA_ADDR", "127.0.0.1:9")
            .env("ATOMIC_TEST_CONSOLE_DEFAULT_ADDR", "127.0.0.1:0")
            .stdin(Stdio::null());
        command
    };
    let state = Command::new(ATOMIC)
        .args(["debug", "state-dir"])
        .current_dir(&project)
        .output()
        .expect("the state directory");
    assert!(state.status.success());
    let state = PathBuf::from(String::from_utf8_lossy(&state.stdout).trim());
    let private = dir
        .join("home/private")
        .join(state.file_name().expect("a project id"));

    // The operator's runtime, its link on its terminal; and a second
    // `atomic`, on another terminal, leaving a link to its console.
    let mut serve = OnTerminal::start(atomic(&["serve", "--console-addr", "127.0.0.1:0"]));
    let (addr, _) = url_in(&serve.wait_for("atomic serve: console at http://"));
    let (_, own_link) = url_in(&serve.wait_for("atomic serve: open the console with http://"));
    serve.wait_for("serving until stopped");
    let mut bare = OnTerminal::start(atomic(&[]));
    let (at, left_link) = url_in(&bare.wait_for("atomic: open the console with http://"));
    assert_eq!(at, addr);
    let status = bare.child.wait().expect("bare atomic exits");
    assert!(status.success(), "{}", bare.seen.join("\n"));
    for name in ["console.json", "runtime.lock.owner"] {
        assert!(private.join(name).is_file(), "{name} is not there to deny");
    }
    assert_eq!(
        std::fs::read_dir(private.join("console-links"))
            .expect("the links")
            .count(),
        1
    );

    // The command, confined with atomic's own denial of its private state,
    // with the console's address as its one host.
    std::os::unix::fs::symlink(ATOMIC, dir.join("bin/codex-linux-sandbox")).expect("helper");
    let paths =
        CodexPaths::with_helpers(PathBuf::from(ATOMIC), dir.join("bin/codex-linux-sandbox"));
    let sandbox = ExecSandbox::new(
        &paths,
        StateGuard::deny_state_dir(&state).expect("the denial"),
        state.join("codex"),
    )
    .expect("confinement")
    .reaching_loopback_for_tests(vec!["127.0.0.1".into()]);
    let local = LocalBackend::in_dir(dir.join("exec-scratch")).confined(Arc::new(sandbox));
    local.connect().expect("connects");
    let workspace = local
        .open(&atomic_exec::Open {
            label: "console".into(),
            source: Some(project.clone()),
            ..atomic_exec::Open::default()
        })
        .expect("opens");
    let cwd = dir.join("cwd");
    let done = local
        .run(&ExecCommand {
            program: "python3".into(),
            args: vec![
                "-c".into(),
                PROBE.into(),
                addr.to_string(),
                private.display().to_string(),
            ],
            cwd: cwd.clone(),
            env: vec![
                ("HOME".into(), cwd.display().to_string()),
                ("PATH".into(), "/usr/bin:/bin".into()),
            ],
            time_limit: Duration::from_secs(60),
            output_limit: 1 << 16,
            writable: vec![cwd],
            network: vec!["127.0.0.1".into()],
            ..ExecCommand::default()
        })
        .expect("the command runs");
    assert!(done.success(), "{}", String::from_utf8_lossy(&done.stderr));
    let got: Value = serde_json::from_slice(&done.stdout).unwrap_or_else(|e| {
        panic!(
            "{e}: {}{}",
            String::from_utf8_lossy(&done.stdout),
            String::from_utf8_lossy(&done.stderr)
        )
    });

    // It reaches the console: the pages, which hold no record, are served.
    assert_eq!(got["page"]["status"], 200, "{got}");
    // The API answers it with nothing but the refusal, guessed cookie or not.
    for probe in ["session", "gates", "forged", "write"] {
        assert_eq!(got[probe]["status"], 401, "{probe}: {got}");
        let body: Value = serde_json::from_str(got[probe]["body"].as_str().expect("a body"))
            .unwrap_or_else(|e| panic!("{probe}: {e}: {got}"));
        assert_eq!(
            body["error"]["kind"], "console.no_session",
            "{probe}: {got}"
        );
    }
    assert_eq!(got["guess"]["status"], 403, "{got}");
    // The files that name the console and its links are denied to it.
    for (probe, name) in [
        ("record", "console.json"),
        ("owner", "runtime.lock.owner"),
        ("links", "console-links"),
    ] {
        assert_eq!(
            got[probe]["error"],
            format!(
                "PermissionError: [Errno 13] Permission denied: '{}'",
                private.join(name).display()
            ),
            "{probe}: {got}"
        );
    }
    // Nor can it leave a link of its own there.
    assert_eq!(
        got["plant"]["error"],
        format!(
            "PermissionError: [Errno 13] Permission denied: '{}'",
            private.join("console-links/planted").display()
        ),
        "{got}"
    );
    assert!(
        !private.join("console-links/planted").exists(),
        "the command left a link"
    );
    local.close(&workspace).expect("closes");

    // The operator's links, which it never saw, still open the console.
    for link in [&own_link, &left_link] {
        let (status, cookie) = open(addr, link);
        assert_eq!(status, 303, "{link}");
        assert!(cookie.contains("; HttpOnly; SameSite=Strict"), "{cookie}");
    }
    drop(serve);
    let _ = std::fs::remove_dir_all(&dir);
}
