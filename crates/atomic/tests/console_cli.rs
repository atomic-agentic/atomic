// SPDX-License-Identifier: Apache-2.0

//! The local console at the CLI boundary: the `atomic` binary started in a
//! fixture project, asked over plain HTTP.
//!
//! - `atomic serve` serves the embedded console on loopback, `/` and its
//!   assets, each with the security headers; `/api/v0` answers nothing
//!   without a session;
//! - a request addressed to another host (DNS rebinding), or with no `Host`,
//!   is refused, and so is any method but `GET` and `HEAD`, and `POST` to the
//!   API;
//! - on a terminal, atomic prints a link that opens one session once, and off
//!   one prints none; a link reused, guessed or followed from another site
//!   opens nothing; a write needs the session, the console's own origin and
//!   the session's CSRF token; no response carries a CORS header;
//! - bare `atomic` on a terminal gives a link to the console another process
//!   serves, leaving only its SHA-256 for that process, which takes it once
//!   and refuses one left for another taking of the lock, or that is not a
//!   file, or that it cannot read or remove;
//! - `--no-console` serves nothing, and binds no console address;
//! - a `--console-addr` another program holds stops `atomic serve` with a
//!   clear error before it opens the project's store, and an address that
//!   is not loopback is refused;
//! - the default address taken by another program leaves `atomic serve`
//!   running without the console, saying so, and bare `atomic` serving it at
//!   a free port; on a shared store `atomic serve` serves no console unless
//!   asked;
//! - bare `atomic` in a project serves it with the console at the default
//!   address, saying first that it resumes the project's unfinished runs;
//!   outside a project it prints help;
//! - while another process holds the execution lock, bare `atomic` names the
//!   console that process serves, or else serves the console alone and says
//!   so, while `atomic serve` still refuses, and a bare `atomic` that fails
//!   for another reason fails as it did.
//!
//! No test takes the real default address, 127.0.0.1:7357, which a person's
//! own atomic may hold: a test build reads its default from
//! `ATOMIC_TEST_CONSOLE_DEFAULT_ADDR`, and each test gives its own free port.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const ATOMIC: &str = env!("CARGO_BIN_EXE_atomic");

/// The variable a test build reads the console's default address from.
const TEST_DEFAULT: &str = "ATOMIC_TEST_CONSOLE_DEFAULT_ADDR";

/// What the console's responses all carry.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self'; \
                   font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; \
                   form-action 'self'; frame-ancestors 'none'";

/// How long a command that should refuse may take to do so.
const REFUSES_WITHIN: Duration = Duration::from_secs(30);

/// A loopback address no program listened on a moment ago.
fn free_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    listener.local_addr().expect("its address")
}

/// A throwaway directory under the target directory (atomic refuses state
/// under `/tmp`), with a `home` for the operator and a `project` holding only
/// a manifest.
fn scratch(tag: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "atomic-console-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for sub in ["home", "project/atoms", "elsewhere"] {
        std::fs::create_dir_all(dir.join(sub)).expect("scratch");
    }
    std::fs::write(dir.join("project/atomic.yaml"), "atomic: 1\nname: notes\n").expect("manifest");
    std::fs::canonicalize(&dir).expect("the scratch directory")
}

/// `atomic <args>` in `cwd`, with the throwaway home, no model endpoint on
/// this machine, and a free port of its own as the console's default
/// address.
fn command(dir: &Path, cwd: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(ATOMIC);
    command
        .args(args)
        .current_dir(cwd)
        .env("HOME", dir.join("home"))
        .env("ATOMIC_HOME", dir.join("atomic-home"))
        .env("XDG_CONFIG_HOME", dir.join("home/.config"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("CODEX_HOME")
        .env_remove("ATOMIC_PROFILE")
        .env_remove("ATOMIC_DATABASE_URL")
        .env_remove("ATOMIC_EXECUTOR_ID")
        .env(TEST_DEFAULT, free_addr().to_string())
        .env("ATOMIC_DETECT_OLLAMA_ADDR", "127.0.0.1:9")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_BASE_URL")
        .stdin(Stdio::null());
    command
}

/// `command` with the console's default address `addr`.
fn with_default(mut command: Command, addr: SocketAddr) -> Command {
    command.env(TEST_DEFAULT, addr.to_string());
    command
}

/// A command run to its end within a minute.
fn finished(mut command: Command) -> Output {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start atomic");
    let until = Instant::now() + Duration::from_secs(60);
    while child.try_wait().expect("atomic").is_none() {
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("atomic was still running after a minute");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().expect("what atomic printed")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// How a command that should refuse ended: its exit code, its stderr lines
/// and its stdout.
struct Ended {
    code: Option<i32>,
    said: Vec<String>,
    stdout: String,
}

impl Ended {
    /// The JSON error it printed with `--json`.
    fn error(&self) -> serde_json::Value {
        let doc: serde_json::Value = serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}\n{}", self.stdout, self.said.join("\n")));
        doc["error"].clone()
    }
}

/// A running `atomic`, its stderr read line by line and its stdout kept.
struct Running {
    child: Child,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
    stdout: std::thread::JoinHandle<String>,
}

impl Running {
    fn start(mut command: Command) -> Self {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start atomic");
        let stderr = child.stderr.take().expect("stderr");
        Self::reading(child, stderr)
    }

    /// `command` started with its stderr on a terminal of its own, a
    /// pseudo-terminal this test reads, as a person's terminal would show
    /// it.
    #[cfg(unix)]
    #[allow(unsafe_code)]
    fn on_a_terminal(mut command: Command) -> Self {
        use std::os::fd::{FromRawFd, OwnedFd};
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty writes two descriptors it opened into the two
        // integers given; the name, settings and size may be null.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0, "openpty: {}", std::io::Error::last_os_error());
        for fd in [master, slave] {
            // SAFETY: setting close-on-exec on a descriptor this test owns.
            assert_ne!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                -1
            );
        }
        // SAFETY: each was just opened by openpty, and nothing else owns it.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::from(slave))
            .spawn()
            .expect("start atomic");
        // The child's copy of the terminal is its own: dropping the command
        // closes this process's, so the reader ends when the child does.
        drop(command);
        Self::reading(child, std::fs::File::from(master))
    }

    /// `child`, whose stderr is read from `stderr`, line by line.
    fn reading(mut child: Child, stderr: impl Read + Send + 'static) -> Self {
        let mut out = child.stdout.take().expect("stdout");
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                // A terminal ends each line with a carriage return too.
                let Ok(line) = line else { break };
                if send.send(line.trim_end_matches('\r').to_owned()).is_err() {
                    break;
                }
            }
        });
        let stdout = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = out.read_to_string(&mut text);
            text
        });
        Self {
            child,
            lines,
            seen: Vec::new(),
            stdout,
        }
    }

    /// The first line holding `needle`, within a minute; a panic with
    /// everything seen if the process ends or the minute passes first.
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

    /// The first line holding any of `needles`, within a minute.
    fn wait_for_any(&mut self, needles: &[&str]) -> String {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(line) = self
                .seen
                .iter()
                .find(|l| needles.iter().any(|n| l.contains(n)))
            {
                return line.clone();
            }
            let left = until.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => self.seen.push(line),
                Err(_) => panic!(
                    "atomic never said any of {needles:?}; it said:\n{}",
                    self.seen.join("\n")
                ),
            }
        }
    }

    /// The console's address, from the line naming it.
    fn console(&mut self, needle: &str) -> SocketAddr {
        let line = self.wait_for(needle);
        url_in(&line)
    }

    /// Its end, within [`REFUSES_WITHIN`], failing at once if it says a line
    /// holding `forbidden`, as it would if it went on serving.
    fn ends_without(mut self, forbidden: &str) -> Ended {
        let until = Instant::now() + REFUSES_WITHIN;
        loop {
            while let Ok(line) = self.lines.try_recv() {
                assert!(
                    !line.contains(forbidden),
                    "atomic said {forbidden:?} rather than stopping: {line}\n{}",
                    self.seen.join("\n")
                );
                self.seen.push(line);
            }
            if let Some(status) = self.child.try_wait().expect("atomic") {
                while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(2)) {
                    assert!(
                        !line.contains(forbidden),
                        "atomic said {forbidden:?}: {line}"
                    );
                    self.seen.push(line);
                }
                let stdout = std::mem::replace(&mut self.stdout, std::thread::spawn(String::new));
                return Ended {
                    code: status.code(),
                    said: std::mem::take(&mut self.seen),
                    stdout: stdout.join().expect("stdout"),
                };
            }
            assert!(
                Instant::now() < until,
                "atomic was still running after {REFUSES_WITHIN:?}:\n{}",
                self.seen.join("\n")
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stop it with SIGTERM and wait for it to exit.
    #[allow(unsafe_code)]
    fn stop(mut self) -> Vec<String> {
        let pid = libc::pid_t::try_from(self.child.id()).expect("a pid");
        // SAFETY: signalling a child this test started and has not reaped.
        assert_eq!(
            unsafe { libc::kill(pid, libc::SIGTERM) },
            0,
            "signal atomic"
        );
        let status = self.child.wait().expect("atomic exits");
        while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(5)) {
            self.seen.push(line);
        }
        assert!(status.code().is_some(), "atomic did not exit: {status:?}");
        std::mem::take(&mut self.seen)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The address of the `http://<addr>/` URL in `line`.
fn url_in(line: &str) -> SocketAddr {
    let url = line
        .split("http://")
        .nth(1)
        .unwrap_or_else(|| panic!("no URL in {line:?}"));
    url.trim_end_matches('/')
        .parse()
        .unwrap_or_else(|e| panic!("{url:?} is no address: {e}"))
}

/// `make()`'s command started with a free port as the console's default,
/// until it takes that port: another test may take a port between this
/// one's release of it and atomic's bind, and then atomic says it is in use.
fn start_on_default(make: impl Fn() -> Command) -> (Running, SocketAddr) {
    for _ in 0..5 {
        let default = free_addr();
        let mut running = Running::start(with_default(make(), default));
        let line = running.wait_for_any(&["console at http://", "in use by another program"]);
        if line.contains("console at http://") && url_in(&line) == default {
            return (running, default);
        }
    }
    panic!("atomic never took a free default address in five tries");
}

/// The pid and token the holder of the project's execution lock wrote
/// beside it.
fn lock_holder(dir: &Path, project: &Path) -> (u32, String) {
    let text = std::fs::read_to_string(private_dir(dir, project).join("runtime.lock.owner"))
        .expect("the holder's words beside the lock");
    let mut lines = text.lines();
    let pid = lines
        .next()
        .and_then(|l| l.strip_prefix("pid "))
        .and_then(|l| l.split_whitespace().next())
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no pid in {text:?}"));
    let token = lines
        .next()
        .and_then(|l| l.strip_prefix("token "))
        .unwrap_or_else(|| panic!("no token in {text:?}"))
        .to_owned();
    (pid, token)
}

/// The private state directory of the project at `project`.
fn private_dir(dir: &Path, project: &Path) -> PathBuf {
    let out = finished(command(dir, project, &["debug", "state-dir"]));
    assert!(out.status.success(), "{}", text(&out));
    let state = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let id = state.file_name().expect("a project id");
    dir.join("atomic-home/private").join(id)
}

/// One HTTP/1.1 response: its status code, headers (names lowercased) and
/// body.
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> &str {
        let found: Vec<&str> = self
            .headers
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(found.len(), 1, "{name}: {:?}", self.headers);
        found[0]
    }
}

/// `method path` sent to `addr` with these `Host` headers (none for an empty
/// list).
fn request(addr: SocketAddr, method: &str, path: &str, hosts: &[&str]) -> Response {
    let headers: Vec<(&str, &str)> = hosts.iter().map(|h| ("Host", *h)).collect();
    request_with(addr, method, path, &headers)
}

/// `method path` sent to `addr` with exactly these headers, `Host` among
/// them or not, and no body.
fn request_with(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)]) -> Response {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("timeout");
    let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if method == "POST" {
        head.push_str("Content-Length: 0\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).expect("send");
    read_response(stream)
}

/// The response `stream` carries, read to its end.
fn read_response(mut stream: TcpStream) -> Response {
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a response head");
    let head = String::from_utf8(raw[..split].to_vec()).expect("a text head");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("no status in {head:?}"));
    let headers = lines
        .map(|l| {
            let (n, v) = l.split_once(':').expect("a header line");
            (n.trim().to_ascii_lowercase(), v.trim().to_owned())
        })
        .collect();
    Response {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

fn get(addr: SocketAddr, path: &str) -> Response {
    request(addr, "GET", path, &[&addr.to_string()])
}

/// Every response of the console carries the security headers; what the API
/// or a link answers, `what` naming its path, the browser must not store.
fn assert_secure(response: &Response, what: &str) {
    assert_eq!(response.header("content-security-policy"), CSP, "{what}");
    assert_eq!(
        response.header("x-content-type-options"),
        "nosniff",
        "{what}"
    );
    assert_eq!(response.header("referrer-policy"), "no-referrer", "{what}");
    assert_eq!(response.header("x-frame-options"), "DENY", "{what}");
    assert_eq!(
        response.header("cross-origin-resource-policy"),
        "same-origin",
        "{what}"
    );
    assert_eq!(
        response.header("cross-origin-opener-policy"),
        "same-origin",
        "{what}"
    );
    let kept = if what.starts_with("/api/v0") || what.starts_with("/open/") {
        "no-store"
    } else {
        "no-cache"
    };
    assert_eq!(response.header("cache-control"), kept, "{what}");
}

/// A script the overview page loads, by its path.
fn a_script_of(page: &Response) -> String {
    let html = String::from_utf8_lossy(&page.body);
    let at = html
        .find("<script type=\"module\" src=\"")
        .expect("the page loads a module script");
    let rest = &html[at + "<script type=\"module\" src=\"".len()..];
    rest[..rest.find('"').expect("a closed attribute")].to_owned()
}

#[test]
fn serve_serves_the_console_with_its_security_headers() {
    let dir = scratch("serve");
    let mut serve = Running::start(command(
        &dir,
        &dir.join("project"),
        &["serve", "--console-addr", "127.0.0.1:0"],
    ));
    let addr = serve.console("atomic serve: console at http://");
    serve.wait_for("serving until stopped");

    let page = get(addr, "/");
    assert_eq!(page.status, 200);
    assert_eq!(page.header("content-type"), "text/html; charset=utf-8");
    assert_secure(&page, "/");
    let html = String::from_utf8_lossy(&page.body);
    assert!(html.contains("<title>Overview · Atomic</title>"), "{html}");
    // Every screen shows the project's own records: none says it shows
    // samples.
    for path in [
        "/",
        "/runs/",
        "/decisions/",
        "/decisions/history/",
        "/graph/",
        "/goals/",
        "/atoms/",
        "/evals/",
        "/config/",
        "/timeline/",
    ] {
        let shown = get(addr, path);
        assert_eq!(shown.status, 200, "{path}");
        let body = String::from_utf8_lossy(&shown.body);
        assert!(!body.contains("Sample data"), "{path}: {body}");
    }
    assert!(!html.contains("href=\"/fleet/\""), "{html}");

    let script = a_script_of(&page);
    let asset = get(addr, &script);
    assert_eq!(asset.status, 200, "{script}");
    assert_eq!(
        asset.header("content-type"),
        "text/javascript; charset=utf-8"
    );
    assert_secure(&asset, &script);
    assert!(!asset.body.is_empty());

    let icon = request(
        addr,
        "HEAD",
        "/favicon.svg",
        &[&format!("localhost:{}", addr.port())],
    );
    assert_eq!(icon.status, 200);
    assert_eq!(icon.header("content-type"), "image/svg+xml");
    assert!(icon.body.is_empty(), "HEAD sent a body");

    let runs = get(addr, "/runs");
    assert_eq!(runs.status, 308);
    assert_eq!(runs.header("location"), "/runs/");

    for missing in ["/nothing/", "/fleet/", "/../Cargo.toml", "/runs//"] {
        let response = get(addr, missing);
        assert_eq!(response.status, 404, "{missing}");
        assert_secure(&response, missing);
    }
    // The API answers nothing, not even which endpoints there are, to a
    // request with no session.
    for path in [
        "/api/v0/session",
        "/api/v0/gates",
        "/api/v0/nothing",
        "/api/v0",
        "/api/v0/",
    ] {
        let response = get(addr, path);
        assert_eq!(response.status, 401, "{path}");
        assert_eq!(error_kind(&response), "console.no_session", "{path}");
        assert_secure(&response, path);
    }
    serve.stop();
}

#[test]
fn a_request_for_another_host_or_with_another_method_is_refused() {
    let dir = scratch("host");
    let mut serve = Running::start(command(
        &dir,
        &dir.join("project"),
        &["serve", "--console-addr", "127.0.0.1:0"],
    ));
    let addr = serve.console("atomic serve: console at http://");
    let refused =
        "refused: the console answers only requests addressed to its own loopback address\n";
    let other_port = format!("127.0.0.1:{}", addr.port().wrapping_add(1).max(1));
    let rebound = format!("attacker.example:{}", addr.port());
    for hosts in [
        vec![rebound.as_str()],
        vec![other_port.as_str()],
        vec!["127.0.0.1"],
        vec![],
    ] {
        let response = request(addr, "GET", "/", &hosts);
        assert_eq!(response.status, 403, "{hosts:?}");
        assert_eq!(
            String::from_utf8_lossy(&response.body),
            refused,
            "{hosts:?}"
        );
        assert_secure(&response, "a refused host");
    }
    for (method, path) in [
        ("POST", "/"),
        ("PUT", "/"),
        ("DELETE", "/"),
        ("PUT", "/api/v0/session"),
        ("DELETE", "/api/v0/session"),
        ("OPTIONS", "/api/v0/session"),
        ("POST", "/open/0"),
    ] {
        let response = request(addr, method, path, &[&addr.to_string()]);
        assert_eq!(response.status, 405, "{method} {path}");
        assert_eq!(response.header("allow"), "GET, HEAD");
    }
    serve.stop();
}

#[test]
fn no_console_serves_no_console() {
    let dir = scratch("no-console");
    // The default address is held: atomic serve would warn about it, and
    // with --no-console does not try it.
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let default = held.local_addr().expect("its address");
    let serve = command(&dir, &dir.join("project"), &["serve", "--no-console"]);
    let mut serve = Running::start(with_default(serve, default));
    serve.wait_for("serving until stopped");
    let said = serve.stop();
    assert!(
        !said
            .iter()
            .any(|l| l.contains("console at") || l.contains("in use")),
        "{}",
        said.join("\n")
    );
    drop(held);

    let both = finished(command(
        &dir,
        &dir.join("project"),
        &["serve", "--no-console", "--console-addr", "127.0.0.1:0"],
    ));
    assert_eq!(both.status.code(), Some(2), "{}", text(&both));
    assert!(
        text(&both).contains("cannot be used with"),
        "{}",
        text(&both)
    );
}

#[test]
fn a_given_console_address_that_is_busy_or_outside_stops_serve_clearly() {
    let dir = scratch("busy");
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let addr = held.local_addr().expect("its address");
    let ended = Running::start(command(
        &dir,
        &dir.join("project"),
        &["--json", "serve", "--console-addr", &addr.to_string()],
    ))
    .ends_without("serving until stopped");
    assert_eq!(ended.code, Some(1), "{}", ended.said.join("\n"));
    let error = ended.error();
    assert_eq!(error["kind"], "console.addr_in_use", "{error}");
    assert_eq!(
        error["description"],
        format!("the console address {addr} is in use by another program")
    );
    assert!(
        error["action"]
            .as_str()
            .is_some_and(|a| a.contains("--console-addr") && a.contains("--no-console")),
        "{error}"
    );
    // It stopped before it opened the project's store and runtime.
    assert!(
        !ended
            .said
            .iter()
            .any(|l| l.contains("atomic serve: project")),
        "{}",
        ended.said.join("\n")
    );
    drop(held);

    // 192.0.2.1 first: with the loopback check off, it is the one address
    // this machine refuses to listen on, quickly, as another kind.
    for outside in ["192.0.2.1:7357", "0.0.0.0:0", "[::]:0"] {
        let ended = Running::start(command(
            &dir,
            &dir.join("project"),
            &["--json", "serve", "--console-addr", outside],
        ))
        .ends_without("serving until stopped");
        assert_eq!(ended.code, Some(1), "{outside}: {}", ended.said.join("\n"));
        let error = ended.error();
        assert_eq!(
            error["kind"], "console.addr_not_loopback",
            "{outside}: {error}"
        );
    }
}

#[test]
fn a_busy_default_address_leaves_serve_running_without_the_console() {
    let dir = scratch("default-busy");
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let default = held.local_addr().expect("its address");
    let serve = command(&dir, &dir.join("project"), &["serve"]);
    let mut serve = Running::start(with_default(serve, default));
    let warning = serve.wait_for("in use");
    assert_eq!(
        warning,
        format!(
            "atomic serve: warning: the console's default address {default} is in use by \
             another program, so atomic serve runs without the console; give --console-addr \
             127.0.0.1:<port> to serve it elsewhere"
        )
    );
    serve.wait_for("serving until stopped");
    let said = serve.stop();
    assert!(
        !said.iter().any(|l| l.contains("console at")),
        "{}",
        said.join("\n")
    );
    drop(held);
}

#[test]
fn a_shared_store_serves_no_console_unless_asked() {
    let dir = scratch("shared");
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let default = held.local_addr().expect("its address");
    let mut serve = command(&dir, &dir.join("project"), &["--json", "serve"]);
    // A PostgreSQL store, which is shared; with no executor identity atomic
    // stops before it connects.
    serve.env(
        "ATOMIC_DATABASE_URL",
        "postgres://atomic@127.0.0.1:9/atomic",
    );
    let ended = Running::start(with_default(serve, default)).ends_without("serving until stopped");
    assert_eq!(ended.code, Some(1), "{}", ended.said.join("\n"));
    assert_eq!(ended.error()["kind"], "config.executor_id");
    assert!(
        ended.said.iter().any(|l| l
            == "atomic serve: the store is shared (PostgreSQL), so no console is served unless \
                --console-addr names its address"),
        "{}",
        ended.said.join("\n")
    );
    // The default address, held here, was never tried.
    assert!(
        !ended.said.iter().any(|l| l.contains("in use")),
        "{}",
        ended.said.join("\n")
    );
    drop(held);
}

#[test]
fn bare_atomic_serves_the_project_with_the_console_and_prints_help_elsewhere() {
    let dir = scratch("bare");
    let out = finished(command(&dir, &dir.join("elsewhere"), &[]));
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Usage: atomic [OPTIONS] [COMMAND]"),
        "{stdout}"
    );
    assert!(stdout.contains("serve"), "{stdout}");

    let (mut bare, addr) = start_on_default(|| command(&dir, &dir.join("project"), &[]));
    bare.wait_for("serving until stopped");
    // Said before it recovered anything.
    let resuming = "atomic: this project has 0 unfinished run(s); atomic resumes those it can \
                    now, as `atomic serve` does, and keeps executing the project's runs until \
                    stopped (Ctrl-C stops it)";
    let at = |needle: &str| bare.seen.iter().position(|l| l.contains(needle));
    let (Some(told), Some(recovered)) = (at(resuming), at("recovered 0 unfinished run(s)")) else {
        panic!(
            "bare atomic did not say both lines:\n{}",
            bare.seen.join("\n")
        );
    };
    assert!(told < recovered, "{}", bare.seen.join("\n"));
    let page = get(addr, "/decisions/");
    assert_eq!(page.status, 200);
    assert_secure(&page, "/decisions/");
    // The Decisions screen shows the project's own records, read in the
    // browser from the API, and says nothing of sample data.
    let html = String::from_utf8_lossy(&page.body);
    assert!(!html.contains("Sample data"), "{html}");
    assert!(html.contains("src=\"/modules/client.tsx\""), "{html}");
    // So do the Overview, the Runs screen and the step timeline, which
    // takes the place of the sample Traces screen.
    assert_eq!(get(addr, "/traces/").status, 404);
    for path in ["/", "/runs/", "/timeline/", "/graph/", "/goals/"] {
        let page = get(addr, path);
        assert_eq!(page.status, 200, "{path}");
        let html = String::from_utf8_lossy(&page.body);
        assert!(!html.contains("Sample data"), "{path}: {html}");
        assert!(
            html.contains("src=\"/modules/client.tsx\""),
            "{path}: {html}"
        );
    }
    bare.stop();
}

#[test]
fn bare_atomic_takes_a_free_port_when_the_default_is_busy() {
    let dir = scratch("bare-busy");
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let default = held.local_addr().expect("its address");
    let mut bare = Running::start(with_default(
        command(&dir, &dir.join("project"), &[]),
        default,
    ));
    let line = bare.wait_for("in use");
    assert_eq!(
        line,
        format!(
            "atomic: the console's default address {default} is in use by another program, so \
             the console takes a free port"
        )
    );
    let addr = bare.console("atomic serve: console at http://");
    assert_ne!(addr, default);
    assert!(addr.ip().is_loopback(), "{addr}");
    let page = get(addr, "/");
    assert_eq!(page.status, 200);
    bare.stop();
    drop(held);
}

#[test]
fn with_the_execution_lock_held_bare_atomic_serves_the_console_alone() {
    let dir = scratch("held");
    let project = dir.join("project");
    let mut holder = Running::start(command(&dir, &project, &["serve", "--no-console"]));
    holder.wait_for("serving until stopped");

    // `atomic serve` itself still refuses, naming the holder.
    let ended = Running::start(command(
        &dir,
        &project,
        &["--json", "serve", "--console-addr", "127.0.0.1:0"],
    ))
    .ends_without("serving the console only");
    assert_eq!(ended.code, Some(1), "{}", ended.said.join("\n"));
    assert_eq!(ended.error()["kind"], "runtime.busy");

    let mut bare = Running::start(command(&dir, &project, &[]));
    let line = bare.wait_for("serving the console only");
    let (start, url) = line.split_at(line.find("http://").expect("a URL"));
    assert_eq!(
        start,
        format!(
            "atomic: another atomic process is executing this project's runs: pid {} (atomic \
             serve); serving the console only, without executing runs, at ",
            holder.child.id()
        )
    );
    let addr = url_in(url);
    assert!(addr.ip().is_loopback(), "{addr}");
    let page = get(addr, "/");
    assert_eq!(page.status, 200);
    assert_secure(&page, "/");
    let said = bare.stop();
    assert!(
        !said.iter().any(|l| l.contains("unfinished run(s)")),
        "the console-only atomic recovered runs: {}",
        said.join("\n")
    );
    holder.stop();
}

#[test]
fn bare_atomic_names_the_console_a_running_serve_already_serves() {
    let dir = scratch("held-console");
    let project = dir.join("project");
    // The holder is a plain `atomic serve`, on the default address.
    let (mut holder, default) = start_on_default(|| command(&dir, &project, &["serve"]));
    holder.wait_for("serving until stopped");

    let ended = Running::start(with_default(command(&dir, &project, &[]), default))
        .ends_without("serving the console only");
    assert_eq!(ended.code, Some(0), "{}", ended.said.join("\n"));
    // Not on a terminal, it names the console and says how to get a link,
    // and leaves none.
    let said: Vec<&str> = ended.said.iter().map(String::as_str).collect();
    let named = format!(
        "atomic: another atomic process is executing this project's runs: pid {} (atomic \
         serve); it serves this project's console at http://{default}/",
        holder.child.id()
    );
    assert_eq!(
        said[said.len().saturating_sub(2)..],
        [named.as_str(), NO_LINK_BARE],
        "{}",
        ended.said.join("\n")
    );
    assert!(
        !private_dir(&dir, &project).join("console-links").exists(),
        "a link was left with none printed"
    );
    holder.stop();
}

/// The state directory of the project at `project`.
fn state_dir(dir: &Path, project: &Path) -> PathBuf {
    let out = finished(command(dir, project, &["debug", "state-dir"]));
    assert!(out.status.success(), "{}", text(&out));
    PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
}

/// What bare `atomic` says when it attaches to the control plane whose
/// app-server answers at `link`.
fn attached_line(link: &Path) -> String {
    format!(
        "atomic: this project's runs are being executed already, and that process's app-server \
         answers at {l}; attach a Codex client with `codex --remote unix://{l}`",
        l = link.display()
    )
}

/// A second `atomic` in the project finds the running control plane by its
/// app-server, at the project's link, and attaches to it instead of starting
/// its own: it names the running serve's console and exits, having executed
/// and recovered nothing, and the execution lock is still the first one's,
/// taken once.
#[test]
fn a_second_atomic_attaches_to_the_running_control_plane_by_its_app_server() {
    let dir = scratch("attach");
    let project = dir.join("project");
    let link = state_dir(&dir, &project).join("app-server.sock");
    let (mut holder, default) = start_on_default(|| command(&dir, &project, &["serve"]));
    assert_eq!(
        holder.wait_for("Codex clients attach"),
        format!(
            "atomic serve: Codex clients attach with `codex --remote unix://{}`",
            link.display()
        )
    );
    holder.wait_for("serving until stopped");
    let taken = lock_holder(&dir, &project);
    assert_eq!(taken.0, holder.child.id());

    let ended = Running::start(with_default(command(&dir, &project, &[]), default))
        .ends_without("serving the console only");
    assert_eq!(ended.code, Some(0), "{}", ended.said.join("\n"));
    assert!(
        ended.said.contains(&attached_line(&link)),
        "{}",
        ended.said.join("\n")
    );
    let named = format!(
        "atomic: another atomic process is executing this project's runs: pid {} (atomic \
         serve); it serves this project's console at http://{default}/",
        holder.child.id()
    );
    assert!(ended.said.contains(&named), "{}", ended.said.join("\n"));
    assert!(
        !ended
            .said
            .iter()
            .any(|l| l.contains("unfinished run(s)") || l.contains("atomic serve:")),
        "the second atomic started a control plane: {}",
        ended.said.join("\n")
    );
    assert_eq!(lock_holder(&dir, &project), taken);
    holder.stop();
}

/// With nothing answering at the project's link, the execution lock
/// decides: a link to nothing that an earlier process left does not stop a
/// bare `atomic` from becoming the control plane, which names its own server
/// there; and with a link that loops on itself in its place, a second bare
/// `atomic` attaches to nothing and, refused the lock, names the first one's
/// console.
#[cfg(unix)]
#[test]
fn with_nothing_answering_at_the_link_the_execution_lock_decides() {
    let dir = scratch("attach-stale");
    let project = dir.join("project");
    let state = state_dir(&dir, &project);
    std::fs::create_dir_all(&state).expect("the state directory");
    let link = state.join("app-server.sock");
    let gone = dir.join("gone.sock");
    std::os::unix::fs::symlink(&gone, &link).expect("a left link");
    let (mut first, _) = start_on_default(|| command(&dir, &project, &[]));
    first.wait_for("Codex clients attach");
    first.wait_for("unfinished run(s)");
    assert!(
        !first.seen.contains(&attached_line(&link)),
        "{}",
        first.seen.join("\n")
    );
    assert_ne!(std::fs::read_link(&link).expect("its own link"), gone);

    std::fs::remove_file(&link).expect("remove its link");
    std::os::unix::fs::symlink(&link, &link).expect("a link to itself");
    let ended = Running::start(command(&dir, &project, &[])).ends_without("unfinished run(s)");
    assert_eq!(ended.code, Some(0), "{}", ended.said.join("\n"));
    // Refused the lock, it names the holder's console, as it always has.
    let named = format!(
        "atomic: another atomic process is executing this project's runs: pid {} (atomic \
         serve); it serves this project's console at http://",
        first.child.id()
    );
    assert!(
        ended.said.iter().any(|l| l.starts_with(&named)),
        "{}",
        ended.said.join("\n")
    );
    assert!(
        !ended.said.contains(&attached_line(&link)),
        "attached to a link nothing answers at: {}",
        ended.said.join("\n")
    );
    first.stop();
}

/// A link that answers while the project's execution lock is free is no
/// control plane of the project's, even one that leads to another
/// project's running server: bare `atomic` takes the lock, runs the project,
/// says what it found, and names its own server there instead.
#[cfg(unix)]
#[test]
fn an_answering_link_with_the_lock_free_leaves_bare_atomic_to_run_the_project() {
    let dir = scratch("attach-planted");
    let other = dir.join("elsewhere");
    std::fs::write(other.join("atomic.yaml"), "atomic: 1\nname: other\n").expect("manifest");
    let mut holder = Running::start(command(&dir, &other, &["serve", "--no-console"]));
    holder.wait_for("serving until stopped");
    let real = std::fs::read_link(state_dir(&dir, &other).join("app-server.sock"))
        .expect("the other project's link");
    let project = dir.join("project");
    let state = state_dir(&dir, &project);
    std::fs::create_dir_all(&state).expect("the state directory");
    let link = state.join("app-server.sock");
    std::os::unix::fs::symlink(&real, &link).expect("a planted link");

    let (mut bare, _) = start_on_default(|| command(&dir, &project, &[]));
    bare.wait_for("Codex clients attach");
    bare.wait_for("unfinished run(s)");
    let warned = format!(
        "atomic: warning: an app-server answered at {} while no process held this project's \
         execution lock: it was no control plane of this project's, and this process now runs \
         the project",
        link.display()
    );
    assert!(bare.seen.contains(&warned), "{}", bare.seen.join("\n"));
    assert!(
        !bare.seen.contains(&attached_line(&link)),
        "{}",
        bare.seen.join("\n")
    );
    assert_ne!(std::fs::read_link(&link).expect("its own link"), real);
    bare.stop();
    holder.stop();
}

/// Write the console record `record` for the project at `project`, as a
/// holder would.
fn write_record(dir: &Path, project: &Path, record: &serde_json::Value) {
    std::fs::write(
        private_dir(dir, project).join("console.json"),
        record.to_string(),
    )
    .expect("a console record");
}

#[test]
fn a_console_record_of_a_previous_holder_is_not_believed() {
    let dir = scratch("stale-record");
    let project = dir.join("project");
    let mut holder = Running::start(command(&dir, &project, &["serve", "--no-console"]));
    holder.wait_for("serving until stopped");
    // A record of another taking of the lock: this holder's pid, as a later
    // holder reusing a pid would have, and another token, at an address
    // nothing serves.
    let (pid, token) = lock_holder(&dir, &project);
    assert_eq!(pid, holder.child.id());
    let stale = free_addr();
    let other = "0".repeat(32);
    assert_ne!(token, other);
    write_record(
        &dir,
        &project,
        &serde_json::json!({"pid": pid, "token": other, "url": format!("http://{stale}/")}),
    );

    let mut bare = Running::start(command(&dir, &project, &[]));
    let line = bare.wait_for("another atomic process");
    assert!(
        line.contains("; serving the console only, without executing runs, at http://")
            && !line.contains(&stale.to_string()),
        "{line}"
    );
    bare.stop();
    holder.stop();
}

#[test]
fn a_record_naming_an_outside_or_malformed_url_is_not_believed() {
    let dir = scratch("outside-record");
    let project = dir.join("project");
    let mut holder = Running::start(command(&dir, &project, &["serve", "--no-console"]));
    holder.wait_for("serving until stopped");
    let (pid, token) = lock_holder(&dir, &project);
    for url in ["http://192.0.2.1:80/", "javascript:alert(1)"] {
        // The holder's own pid and token, and a URL that is not a loopback
        // console URL.
        write_record(
            &dir,
            &project,
            &serde_json::json!({"pid": pid, "token": token, "url": url}),
        );
        let mut bare = Running::start(command(&dir, &project, &[]));
        let line = bare.wait_for("another atomic process");
        assert!(
            line.contains("; serving the console only, without executing runs, at http://127."),
            "{url}: {line}"
        );
        let said = bare.stop();
        assert!(
            !said.iter().any(|l| l.contains(url)),
            "{url} was named: {}",
            said.join("\n")
        );
    }
    holder.stop();
}

#[test]
fn with_the_holder_and_the_default_address_busy_bare_atomic_serves_alone_at_a_free_port() {
    let dir = scratch("held-busy");
    let project = dir.join("project");
    let mut holder = Running::start(command(&dir, &project, &["serve", "--no-console"]));
    holder.wait_for("serving until stopped");
    // The default address, held: by a program that is not this project's
    // atomic, so there is no record of it to believe.
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let default = held.local_addr().expect("its address");
    let mut bare = Running::start(with_default(command(&dir, &project, &[]), default));
    assert_eq!(
        bare.wait_for("in use"),
        format!(
            "atomic: the console's default address {default} is in use by another program, so \
             the console takes a free port"
        )
    );
    let line = bare.wait_for("serving the console only");
    let addr = url_in(&line);
    assert_ne!(addr, default);
    assert!(addr.ip().is_loopback(), "{addr}");
    assert_eq!(get(addr, "/").status, 200);
    bare.stop();
    holder.stop();
    drop(held);
}

#[test]
fn a_holder_of_any_command_starts_with_no_console_record() {
    let dir = scratch("record-cleared");
    let project = dir.join("project");
    // A record an earlier holder left, as one killed outright does.
    let private = private_dir(&dir, &project);
    std::fs::create_dir_all(&private).expect("private");
    write_record(
        &dir,
        &project,
        &serde_json::json!({"pid": 1, "token": "0".repeat(32), "url": "http://127.0.0.1:7357/"}),
    );
    let out = finished(command(
        &dir,
        &project,
        &["--json", "runs", "resume", "no-such-run"],
    ));
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        !private.join("console.json").exists(),
        "`atomic runs resume` took the lock and left the record: {}",
        text(&out)
    );
}

#[test]
fn bare_atomic_on_a_shared_store_serves_its_console_and_says_so() {
    let dir = scratch("bare-shared");
    let project = dir.join("project");
    let mut bare = command(&dir, &project, &["--json"]);
    // With no executor identity it stops once it has taken the lock.
    bare.env(
        "ATOMIC_DATABASE_URL",
        "postgres://atomic@127.0.0.1:9/atomic",
    );
    let ended = Running::start(bare).ends_without("serving until stopped");
    assert_eq!(ended.code, Some(1), "{}", ended.said.join("\n"));
    assert_eq!(ended.error()["kind"], "config.executor_id");
    assert!(
        ended.said.iter().any(|l| l
            == "atomic: the store is shared (PostgreSQL); bare atomic serves its console on this \
                machine's loopback address only, as on a local store"),
        "{}",
        ended.said.join("\n")
    );
    assert!(
        !ended.said.iter().any(|l| l.contains("--console-addr")),
        "{}",
        ended.said.join("\n")
    );
}

/// A plain `atomic serve` refused the execution lock says nothing of the
/// console's address: the refusal is all it says.
#[test]
fn a_refused_serve_says_nothing_of_a_busy_default_address() {
    let dir = scratch("refused-busy");
    let project = dir.join("project");
    let mut holder = Running::start(command(&dir, &project, &["serve", "--no-console"]));
    holder.wait_for("serving until stopped");
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let default = held.local_addr().expect("its address");
    let ended = Running::start(with_default(
        command(&dir, &project, &["--json", "serve"]),
        default,
    ))
    .ends_without("serving until stopped");
    assert_eq!(ended.code, Some(1), "{}", ended.said.join("\n"));
    assert_eq!(ended.error()["kind"], "runtime.busy");
    assert!(
        !ended.said.iter().any(|l| l.contains("in use")),
        "{}",
        ended.said.join("\n")
    );
    holder.stop();
    drop(held);
}

#[test]
fn a_bare_atomic_that_fails_otherwise_fails_as_before() {
    let dir = scratch("bare-broken");
    let project = dir.join("project");
    std::fs::write(
        project.join("atomic.nightly.yaml"),
        "runner: unrecognized\n",
    )
    .expect("profile");
    let mut bare = command(&dir, &project, &["--json"]);
    bare.env("ATOMIC_PROFILE", "nightly");
    let ended = Running::start(bare).ends_without("serving the console only");
    assert_eq!(ended.code, Some(1), "{}", ended.said.join("\n"));
    assert_eq!(ended.error()["kind"], "config.invalid");

    // A failure once the lock is taken, as opening a shared store with no
    // executor identity is, is no reason to serve the console alone either.
    let mut bare = command(&dir, &project, &["--json"]);
    bare.env(
        "ATOMIC_DATABASE_URL",
        "postgres://atomic@127.0.0.1:9/atomic",
    );
    let ended = Running::start(bare).ends_without("serving the console only");
    assert_eq!(ended.code, Some(1), "{}", ended.said.join("\n"));
    assert_eq!(ended.error()["kind"], "config.executor_id");
}

/// A lock that cannot be taken for any reason but another process holding
/// it is no reason to serve the console alone: bare `atomic` refuses, with
/// the lock's own error. Under root the mode-000 lock file opens, and this
/// fails rather than passing vacuously.
#[cfg(unix)]
#[test]
fn a_lock_that_cannot_be_opened_is_refused_not_served_around() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("lock-io");
    let project = dir.join("project");
    let lock = private_dir(&dir, &project).join("runtime.lock");
    std::fs::create_dir_all(lock.parent().expect("the private directory")).expect("private");
    std::fs::write(&lock, "").expect("the lock file");
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o000)).expect("mode 000");

    let ended = Running::start(command(&dir, &project, &["--json"]))
        .ends_without("serving the console only");
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).expect("mode 600");
    assert_eq!(ended.code, Some(1), "{}", ended.said.join("\n"));
    assert_eq!(ended.error()["kind"], "runtime.lock");
}

#[test]
fn serve_removes_its_console_record_when_it_stops() {
    let dir = scratch("unrecord");
    let project = dir.join("project");
    let mut serve = Running::start(command(
        &dir,
        &project,
        &["serve", "--console-addr", "127.0.0.1:0"],
    ));
    let addr = serve.console("atomic serve: console at http://");
    serve.wait_for("serving until stopped");
    let record = private_dir(&dir, &project).join("console.json");
    let text = std::fs::read_to_string(&record).expect("serve recorded its console");
    let recorded: serde_json::Value = serde_json::from_str(&text).expect("a JSON record");
    assert_eq!(recorded["url"], format!("http://{addr}/"));
    assert_eq!(recorded["token"], lock_holder(&dir, &project).1);
    serve.stop();
    assert!(
        !record.exists(),
        "the record outlived the serve that wrote it"
    );
}

#[test]
fn a_console_record_that_cannot_be_removed_refuses_no_command() {
    let dir = scratch("record-dir");
    let project = dir.join("project");
    // A console record that is a directory: it cannot be removed as a file,
    // and no record can be renamed over it.
    let record = private_dir(&dir, &project).join("console.json");
    std::fs::create_dir_all(record.join("inside")).expect("a directory");
    let out = finished(command(
        &dir,
        &project,
        &["--json", "runs", "resume", "no-such-run"],
    ));
    assert!(
        text(&out).contains("warning: cannot remove the console record"),
        "{}",
        text(&out)
    );
    assert!(
        !text(&out).contains("cannot take the execution lock"),
        "{}",
        text(&out)
    );

    let mut serve = Running::start(command(
        &dir,
        &project,
        &["serve", "--console-addr", "127.0.0.1:0"],
    ));
    serve.wait_for("warning: cannot remove the console record");
    serve.wait_for("warning: cannot record where the console is");
    serve.wait_for("serving until stopped");
    assert!(
        !record.with_extension("json.partial").exists(),
        "a partial record was left"
    );
    let mut bare = Running::start(command(&dir, &project, &[]));
    let line = bare.wait_for("another atomic process");
    assert!(
        line.contains("; serving the console only, without executing runs, at http://"),
        "{line}"
    );
    bare.stop();
    serve.stop();
}

#[test]
fn words_beside_the_lock_that_cannot_be_written_refuse_no_command() {
    let dir = scratch("owner-dir");
    let project = dir.join("project");
    // Where the holder writes who it is: a directory, which a rename cannot
    // replace nor a removal remove.
    let beside = private_dir(&dir, &project).join("runtime.lock.owner");
    std::fs::create_dir_all(beside.join("inside")).expect("a directory");
    let mut serve = Running::start(command(
        &dir,
        &project,
        &["serve", "--console-addr", "127.0.0.1:0"],
    ));
    serve.wait_for("warning: cannot write who holds the execution lock");
    serve.console("atomic serve: console at http://");
    serve.wait_for("serving until stopped");
    // With no token it records no console, and bare atomic names none.
    let private = private_dir(&dir, &project);
    assert!(!private.join("console.json").exists());
    let mut bare = Running::start(command(&dir, &project, &[]));
    let line = bare.wait_for("another atomic process");
    assert!(
        line.contains("; serving the console only, without executing runs, at http://"),
        "{line}"
    );
    bare.stop();
    serve.stop();
}

#[test]
fn a_dead_holders_words_and_record_are_not_believed() {
    let dir = scratch("dead-pair");
    let project = dir.join("project");
    let mut holder = Running::start(command(&dir, &project, &["serve", "--no-console"]));
    holder.wait_for("serving until stopped");
    // What a holder that died left, as if the new holder had not yet written:
    // its words beside the lock, of a process that is gone, and its record
    // with the same token, at an address nothing serves.
    let private = private_dir(&dir, &project);
    let token = "ab".repeat(16);
    std::fs::write(
        private.join("runtime.lock.owner"),
        format!("pid 2147483000 (atomic serve)\ntoken {token}\n"),
    )
    .expect("a dead holder's words");
    let stale = free_addr();
    write_record(
        &dir,
        &project,
        &serde_json::json!({"pid": 2147483000u32, "token": token, "url": format!("http://{stale}/")}),
    );
    let mut bare = Running::start(command(&dir, &project, &[]));
    let line = bare.wait_for("another atomic process");
    assert!(
        line.starts_with(&format!(
            "atomic: another atomic process is executing this project's runs: pid {} (atomic serve)",
            holder.child.id()
        )) && line.contains("; serving the console only, without executing runs, at http://")
            && !line.contains(&stale.to_string()),
        "{line}"
    );
    bare.stop();
    holder.stop();
}

/// What `atomic serve` says, off a terminal, instead of printing a link.
const NO_LINK_SERVE: &str = "atomic serve: the console's link is printed on a terminal only; run \
                             `atomic` in this project from a terminal for one";

/// What bare `atomic` says, off a terminal, instead of printing a link.
const NO_LINK_BARE: &str = "atomic: the console's link is printed on a terminal only; run \
                            `atomic` in this project from a terminal for one";

/// The `kind` of the JSON error `response` carries.
fn error_kind(response: &Response) -> String {
    let doc: serde_json::Value = serde_json::from_slice(&response.body).unwrap_or_else(|e| {
        panic!(
            "{e}: {} {}",
            response.status,
            String::from_utf8_lossy(&response.body)
        )
    });
    doc["error"]["kind"]
        .as_str()
        .unwrap_or_else(|| panic!("no error kind in {doc}"))
        .to_owned()
}

/// No response of the console carries a CORS header.
fn assert_no_cors(response: &Response, what: &str) {
    let cors: Vec<_> = response
        .headers
        .iter()
        .filter(|(name, _)| name.starts_with("access-control-"))
        .collect();
    assert!(cors.is_empty(), "{what}: {cors:?}");
}

/// The address and path of the link in a line atomic printed:
/// `http://<addr>/open/<token>`.
fn link_in(line: &str) -> (SocketAddr, String) {
    let url = line
        .split("http://")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no URL in {line:?}"));
    let (addr, path) = url
        .split_once('/')
        .unwrap_or_else(|| panic!("no path in {url:?}"));
    let path = format!("/{path}");
    assert!(path.starts_with("/open/"), "{line}");
    (
        addr.parse()
            .unwrap_or_else(|e| panic!("{addr:?} is no address: {e}")),
        path,
    )
}

/// The link the line holding `needle` prints, waited for.
fn wait_for_link(running: &mut Running, needle: &str) -> (SocketAddr, String) {
    link_in(&running.wait_for(needle))
}

/// A browser holding a console session: its cookie, as it sends it, and the
/// session's CSRF token.
struct Browser {
    addr: SocketAddr,
    cookie: String,
    /// The page key the link's redirect gave, in its address's fragment.
    key: String,
    csrf: String,
}

impl Browser {
    /// Open the link `path` at `addr`, as a browser does from a terminal.
    fn open(addr: SocketAddr, path: &str) -> Self {
        let opened = request_with(
            addr,
            "GET",
            path,
            &[("Host", &addr.to_string()), ("Sec-Fetch-Site", "none")],
        );
        assert_eq!(
            opened.status,
            303,
            "{}",
            String::from_utf8_lossy(&opened.body)
        );
        // The page key comes in the fragment of the address it redirects to.
        let location = opened.header("location").to_owned();
        let key = location
            .strip_prefix("/#k=")
            .filter(|k| k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit()))
            .unwrap_or_else(|| panic!("no page key in {location:?}"))
            .to_owned();
        assert_secure(&opened, path);
        assert_no_cors(&opened, "an opened link");
        let set = opened.header("set-cookie").to_owned();
        let mut attributes = set.split("; ");
        let cookie = attributes.next().expect("a cookie").to_owned();
        assert_eq!(
            attributes.collect::<Vec<_>>(),
            ["HttpOnly", "SameSite=Strict", "Path=/"],
            "{set}"
        );
        assert!(
            cookie.starts_with(&format!("atomic-console-{}=", addr.port())),
            "{set}"
        );
        let session = request_with(
            addr,
            "GET",
            "/api/v0/session",
            &[
                ("Host", &addr.to_string()),
                ("Cookie", &cookie),
                ("X-Atomic-Key", &key),
            ],
        );
        assert_eq!(
            session.status,
            200,
            "{}",
            String::from_utf8_lossy(&session.body)
        );
        let doc: serde_json::Value = serde_json::from_slice(&session.body).expect("JSON");
        let csrf = doc["csrf"].as_str().expect("a CSRF token").to_owned();
        // As the page does at once: the key the address carried, which the
        // browser recorded with it, is exchanged for a new one, and opens
        // nothing from then on.
        let mut browser = Self {
            addr,
            cookie,
            key,
            csrf,
        };
        // Until it is exchanged, the key the address carried reads the
        // session and exchanges itself, and nothing else.
        for path in ["/api/v0/gates", "/api/v0/parks", "/api/v0/config"] {
            let unrotated = browser.get(path, &[]);
            assert_eq!(
                unrotated.status, 401,
                "{path} answered a key not yet exchanged"
            );
            assert_eq!(error_kind(&unrotated), "console.no_session", "{path}");
        }
        let [origin, site, csrf] = browser.own_page();
        let rotated = browser.post(
            "/api/v0/session/key",
            &[
                (origin.0, origin.1.as_str()),
                (site.0, site.1.as_str()),
                (csrf.0, csrf.1.as_str()),
            ],
        );
        assert_eq!(
            rotated.status,
            200,
            "{}",
            String::from_utf8_lossy(&rotated.body)
        );
        assert_secure(&rotated, "/api/v0/session/key");
        let doc: serde_json::Value = serde_json::from_slice(&rotated.body).expect("JSON");
        let fresh = doc["key"].as_str().expect("a new page key").to_owned();
        assert_ne!(fresh, browser.key);
        let recorded = browser.get("/api/v0/session", &[]);
        assert_eq!(
            recorded.status, 401,
            "the recorded page key still opened the session"
        );
        browser.key = fresh;
        assert_eq!(browser.get("/api/v0/session", &[]).status, 200);
        assert_eq!(browser.get("/api/v0/gates", &[]).status, 200);
        browser
    }

    fn host(&self) -> String {
        self.addr.to_string()
    }

    /// `GET path` with the session, and `extra` headers.
    fn get(&self, path: &str, extra: &[(&str, &str)]) -> Response {
        let host = self.host();
        let mut headers = vec![
            ("Host", host.as_str()),
            ("Cookie", self.cookie.as_str()),
            ("X-Atomic-Key", self.key.as_str()),
        ];
        headers.extend_from_slice(extra);
        request_with(self.addr, "GET", path, &headers)
    }

    /// `POST path` with the session and exactly `extra` headers besides.
    fn post(&self, path: &str, extra: &[(&str, &str)]) -> Response {
        let host = self.host();
        let mut headers = vec![
            ("Host", host.as_str()),
            ("Cookie", self.cookie.as_str()),
            ("X-Atomic-Key", self.key.as_str()),
        ];
        headers.extend_from_slice(extra);
        request_with(self.addr, "POST", path, &headers)
    }

    /// `POST path` with the session, exactly `extra` headers besides, and
    /// `body` as JSON.
    fn post_json(&self, path: &str, extra: &[(&str, &str)], body: &serde_json::Value) -> Response {
        let host = self.host();
        let text = body.to_string();
        let mut stream =
            TcpStream::connect_timeout(&self.addr, Duration::from_secs(10)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .expect("timeout");
        let mut head = format!(
            "POST {path} HTTP/1.1\r\nConnection: close\r\nHost: {host}\r\nCookie: {}\r\n\
             X-Atomic-Key: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            self.cookie,
            self.key,
            text.len()
        );
        for (name, value) in extra {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        head.push_str(&text);
        stream.write_all(head.as_bytes()).expect("send");
        read_response(stream)
    }

    /// The headers the console's own page sends with a write.
    fn own_page(&self) -> [(&'static str, String); 3] {
        [
            ("Origin", format!("http://{}", self.addr)),
            ("Sec-Fetch-Site", "same-origin".to_owned()),
            ("X-Atomic-Csrf", self.csrf.clone()),
        ]
    }
}

/// The path of a link whose token is `token`.
fn open_path(token: &str) -> String {
    format!("/open/{token}")
}

/// Every file under `dir` whose contents hold `needle`.
fn files_holding(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut todo = vec![dir.to_owned()];
    while let Some(dir) = todo.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => todo.push(path),
                Ok(kind)
                    if kind.is_file()
                        && std::fs::read(&path).is_ok_and(|bytes| {
                            bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
                        }) =>
                {
                    found.push(path)
                }
                _ => {}
            }
        }
    }
    found
}

#[cfg(unix)]
#[test]
fn serve_on_a_terminal_prints_a_link_that_opens_one_session_once() {
    let dir = scratch("link");
    let mut serve = Running::on_a_terminal(command(
        &dir,
        &dir.join("project"),
        &["serve", "--console-addr", "127.0.0.1:0"],
    ));
    let addr = serve.console("atomic serve: console at http://");
    let (at, link) = wait_for_link(&mut serve, "atomic serve: open the console with http://");
    assert_eq!(at, addr);
    serve.wait_for("serving until stopped");
    let token = link.strip_prefix("/open/").expect("a token").to_owned();
    // The token is on the terminal only: in no file atomic keeps.
    assert_eq!(files_holding(&dir, &token), Vec::<PathBuf>::new());

    // Followed from another site's page, the link is refused, and is not
    // spent.
    for site in ["cross-site", "same-site"] {
        let refused = request_with(
            addr,
            "GET",
            &link,
            &[("Host", &addr.to_string()), ("Sec-Fetch-Site", site)],
        );
        assert_eq!(refused.status, 403, "{site}");
        assert!(
            String::from_utf8_lossy(&refused.body).contains("not from another site"),
            "{site}"
        );
    }
    // Asked with HEAD, the link answers nothing and is not spent.
    let asked = request(addr, "HEAD", &link, &[&addr.to_string()]);
    assert_eq!(asked.status, 405, "HEAD spent or answered the link");
    assert_eq!(asked.header("allow"), "GET");
    assert_secure(&asked, &link);
    let browser = Browser::open(addr, &link);

    // A link opens once; a token atomic never made opens nothing.
    let mut changed = token.clone();
    changed.replace_range(..1, if token.starts_with('0') { "1" } else { "0" });
    for refused in [
        link.clone(),
        open_path(&changed),
        open_path(&"0".repeat(64)),
        open_path(&token.to_uppercase()),
        open_path(&token[..63]),
        open_path("x"),
    ] {
        let response = get(addr, &refused);
        assert_eq!(response.status, 403, "{refused}");
        assert!(
            String::from_utf8_lossy(&response.body)
                .contains("opened before, or atomic did not make it"),
            "{refused}"
        );
        assert_no_cors(&response, &refused);
        assert_secure(&response, &refused);
    }

    // The session reads the API; a cookie this console did not set, or two
    // of its cookies at once, read nothing.
    let host = addr.to_string();
    let other = format!("atomic-console-{}={}", addr.port(), "0".repeat(64));
    let twice = format!("{}; {}", browser.cookie, browser.cookie);
    for cookie in [other.as_str(), twice.as_str(), "atomic-console-1=x"] {
        let response = request_with(
            addr,
            "GET",
            "/api/v0/session",
            &[
                ("Host", &host),
                ("Cookie", cookie),
                ("X-Atomic-Key", &browser.key),
            ],
        );
        assert_eq!(response.status, 401, "{cookie}");
        assert_eq!(error_kind(&response), "console.no_session");
    }
    // The cookie alone, as a server on another port of this host receives
    // it, reads nothing; nor does the page key alone, a wrong one, or two.
    let wrong = "0".repeat(64);
    let without: [&[(&str, &str)]; 4] = [
        &[("Host", &host), ("Cookie", &browser.cookie)],
        &[("Host", &host), ("X-Atomic-Key", &browser.key)],
        &[
            ("Host", &host),
            ("Cookie", &browser.cookie),
            ("X-Atomic-Key", &wrong),
        ],
        &[
            ("Host", &host),
            ("Cookie", &browser.cookie),
            ("X-Atomic-Key", &browser.key),
            ("X-Atomic-Key", &browser.key),
        ],
    ];
    for headers in without {
        let response = request_with(addr, "GET", "/api/v0/session", headers);
        assert_eq!(response.status, 401, "{headers:?}");
        assert_eq!(error_kind(&response), "console.no_session", "{headers:?}");
    }
    let response = browser.get("/api/v0/session", &[("Sec-Fetch-Site", "same-origin")]);
    assert_eq!(response.status, 200);
    assert_no_cors(&response, "the session");
    // Another app's cookie on the same host, of any bytes, does not stand in
    // the way.
    let beside = format!("other=caf\u{e9}; {}; more=\u{2603}", browser.cookie);
    let response = request_with(
        addr,
        "GET",
        "/api/v0/session",
        &[
            ("Host", &host),
            ("Cookie", &beside),
            ("X-Atomic-Key", &browser.key),
        ],
    );
    assert_eq!(
        response.status,
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    // Another site's page reads nothing, even with the session.
    let response = browser.get("/api/v0/session", &[("Sec-Fetch-Site", "cross-site")]);
    assert_eq!(response.status, 403);
    assert_eq!(error_kind(&response), "console.cross_origin");
    // A preflight from another site gets no CORS answer.
    let response = browser.post("/api/v0/session/close", &[]);
    assert_no_cors(&response, "a write");
    let preflight = request_with(
        addr,
        "OPTIONS",
        "/api/v0/session/close",
        &[
            ("Host", &host),
            ("Origin", "http://attacker.example"),
            ("Access-Control-Request-Method", "POST"),
        ],
    );
    assert_eq!(preflight.status, 405);
    assert_no_cors(&preflight, "a preflight");
    serve.stop();
}

#[cfg(unix)]
#[test]
fn a_write_needs_its_session_its_own_origin_and_its_csrf_token() {
    let dir = scratch("write");
    let mut serve = Running::on_a_terminal(command(
        &dir,
        &dir.join("project"),
        &["serve", "--console-addr", "127.0.0.1:0"],
    ));
    let (addr, link) = wait_for_link(&mut serve, "atomic serve: open the console with http://");
    let browser = Browser::open(addr, &link);
    let close = "/api/v0/session/close";
    let [origin, site, csrf] = browser.own_page();
    let (origin, site, csrf) = (
        (origin.0, origin.1.as_str()),
        (site.0, site.1.as_str()),
        (csrf.0, csrf.1.as_str()),
    );
    let localhost = format!("http://localhost:{}", addr.port());
    let other_port = format!("http://127.0.0.1:{}", addr.port().wrapping_add(1).max(1));
    let refused: Vec<(Vec<(&str, &str)>, &str)> = vec![
        (vec![site, csrf], "console.cross_origin"),
        (
            vec![("Origin", "http://attacker.example"), site, csrf],
            "console.cross_origin",
        ),
        (vec![("Origin", "null"), site, csrf], "console.cross_origin"),
        (
            vec![("Origin", other_port.as_str()), site, csrf],
            "console.cross_origin",
        ),
        (vec![origin, origin, site, csrf], "console.cross_origin"),
        (
            vec![origin, ("Sec-Fetch-Site", "cross-site"), csrf],
            "console.cross_origin",
        ),
        (
            vec![origin, ("Sec-Fetch-Site", "same-site"), csrf],
            "console.cross_origin",
        ),
        (
            vec![origin, ("Sec-Fetch-Site", "none"), csrf],
            "console.cross_origin",
        ),
        (vec![origin, site], "console.csrf"),
        (
            vec![origin, site, ("X-Atomic-Csrf", &browser.cookie)],
            "console.csrf",
        ),
        (vec![origin, site, ("X-Atomic-Csrf", "0")], "console.csrf"),
    ];
    for (headers, kind) in &refused {
        let response = browser.post(close, headers);
        assert_eq!(response.status, 403, "{headers:?}");
        assert_eq!(error_kind(&response), *kind, "{headers:?}");
        assert_no_cors(&response, "a refused write");
    }
    // Without the session, nothing the page sends besides counts.
    let host = addr.to_string();
    let response = request_with(addr, "POST", close, &[("Host", &host), origin, site, csrf]);
    assert_eq!(response.status, 401);
    assert_eq!(error_kind(&response), "console.no_session");
    // Each refusal left the session open; the page's own write, from either
    // of the console's names, goes through, and then the session is gone.
    assert_eq!(browser.get("/api/v0/session", &[]).status, 200);
    let closed = browser.post(close, &[("Origin", &localhost), site, csrf]);
    assert_eq!(
        closed.status,
        200,
        "{}",
        String::from_utf8_lossy(&closed.body)
    );
    assert!(
        closed.header("set-cookie").ends_with("; Max-Age=0"),
        "{}",
        closed.header("set-cookie")
    );
    let response = browser.get("/api/v0/session", &[]);
    assert_eq!(response.status, 401);
    assert_eq!(error_kind(&response), "console.no_session");
    serve.stop();
}

#[test]
fn serve_off_a_terminal_prints_no_link() {
    let dir = scratch("no-link");
    let mut serve = Running::start(command(
        &dir,
        &dir.join("project"),
        &["serve", "--console-addr", "127.0.0.1:0"],
    ));
    serve.console("atomic serve: console at http://");
    serve.wait_for("serving until stopped");
    let said = serve.stop();
    assert!(
        said.iter().any(|l| l == NO_LINK_SERVE),
        "{}",
        said.join("\n")
    );
    assert!(
        !said.iter().any(|l| l.contains("/open/")),
        "{}",
        said.join("\n")
    );
}

/// The time now, in milliseconds since the Unix epoch.
fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock")
        .as_millis()
}

/// What a link file left for the holder whose lock token is `holder` holds,
/// made at `made`.
fn link_file(holder: &str, made: u128) -> String {
    format!("{holder}\n{made}\n")
}

/// The SHA-256 of `token`, as the name of the file a link is left in.
fn link_file_name(token: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(unix)]
#[test]
fn bare_atomic_on_a_terminal_gives_a_link_to_the_console_a_running_serve_serves() {
    let dir = scratch("held-link");
    let project = dir.join("project");
    // A link an earlier holder's console was left goes as this one starts.
    let links = private_dir(&dir, &project).join("console-links");
    std::fs::create_dir_all(&links).expect("the links");
    std::fs::write(links.join("left-before"), "an earlier holder's link").expect("a link");
    let (mut holder, default) = start_on_default(|| command(&dir, &project, &["serve"]));
    holder.wait_for("serving until stopped");
    assert!(
        !links.join("left-before").exists(),
        "an earlier holder's link outlived the start"
    );
    let (_, holder_token) = lock_holder(&dir, &project);

    let mut bare = Running::on_a_terminal(with_default(command(&dir, &project, &[]), default));
    let (at, link) = wait_for_link(&mut bare, "atomic: open the console with http://");
    let ended = bare.ends_without("serving the console only");
    assert_eq!(ended.code, Some(0), "{}", ended.said.join("\n"));
    assert_eq!(at, default, "the link opens the holder's console");
    let token = link.strip_prefix("/open/").expect("a token");
    // Only the token's SHA-256 is on disk, with the holder's token for this
    // taking of the lock.
    let left = links.join(link_file_name(token));
    let said = std::fs::read_to_string(&left).expect("the link left");
    let mut lines = said.lines();
    assert_eq!(lines.next(), Some(holder_token.as_str()), "{said:?}");
    let made: u128 = lines
        .next()
        .and_then(|m| m.parse().ok())
        .unwrap_or_else(|| panic!("no time of making in {said:?}"));
    let now = now_millis();
    assert!(made <= now && now - made < 60_000, "{said:?}");
    assert_eq!(lines.next(), None, "{said:?}");
    assert_eq!(
        files_holding(&dir, token),
        Vec::<PathBuf>::new(),
        "the token itself is on disk"
    );

    let browser = Browser::open(default, &link);
    assert!(!left.exists(), "an opened link stays");
    assert_eq!(get(default, &link).status, 403, "a link opens once");
    assert_eq!(browser.get("/api/v0/session", &[]).status, 200);

    // A link left for another taking of the lock opens nothing, and goes.
    use std::os::unix::fs::PermissionsExt;
    let now = now_millis();
    let stale = "1".repeat(64);
    std::fs::write(
        links.join(link_file_name(&stale)),
        link_file("a previous holder's token", now),
    )
    .expect("a stale link");
    assert_eq!(get(default, &open_path(&stale)).status, 403);
    assert!(!links.join(link_file_name(&stale)).exists());
    // Nor does one made more than ten minutes ago, or not yet made.
    for (token, made) in [
        ("5".repeat(64), now - 11 * 60 * 1000),
        ("6".repeat(64), now + 60 * 1000),
    ] {
        std::fs::write(
            links.join(link_file_name(&token)),
            link_file(&holder_token, made),
        )
        .expect("a link");
        assert_eq!(get(default, &open_path(&token)).status, 403, "made {made}");
    }
    // Nor does a link to the holder's words: only a file is a link.
    let linked = "2".repeat(64);
    let words = dir.join("words");
    std::fs::write(&words, link_file(&holder_token, now)).expect("the holder's token");
    std::os::unix::fs::symlink(&words, links.join(link_file_name(&linked))).expect("a link");
    assert_eq!(get(default, &open_path(&linked)).status, 403);
    // One that cannot be read, in a directory that cannot be searched or
    // as a file of mode 000, opens nothing and is not spent: the same link
    // opens once it can be read.
    let unread = "3".repeat(64);
    let file = links.join(link_file_name(&unread));
    std::fs::write(&file, link_file(&holder_token, now)).expect("a link");
    std::fs::set_permissions(&links, std::fs::Permissions::from_mode(0o000)).expect("mode 000");
    let refused = get(default, &open_path(&unread));
    std::fs::set_permissions(&links, std::fs::Permissions::from_mode(0o700)).expect("mode 700");
    assert_eq!(
        refused.status, 403,
        "a link read through a mode-000 directory"
    );
    assert!(file.exists(), "a link that could not be read was spent");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).expect("mode 000");
    let refused = get(default, &open_path(&unread));
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).expect("mode 600");
    assert_eq!(refused.status, 403, "a link of mode 000");
    assert!(file.exists(), "a link that could not be read was spent");
    Browser::open(default, &open_path(&unread));
    // One that cannot be removed opens nothing, since it could open again.
    let kept = "4".repeat(64);
    let file = links.join(link_file_name(&kept));
    std::fs::write(&file, link_file(&holder_token, now)).expect("a link");
    std::fs::set_permissions(&links, std::fs::Permissions::from_mode(0o500)).expect("mode 500");
    let refused = get(default, &open_path(&kept));
    std::fs::set_permissions(&links, std::fs::Permissions::from_mode(0o700)).expect("mode 700");
    assert_eq!(refused.status, 403, "a link that cannot be removed");
    assert!(file.exists(), "a link in a mode-500 directory went");
    Browser::open(default, &open_path(&kept));

    holder.stop();
    assert!(!links.exists(), "the links outlive the console");
}

#[cfg(unix)]
#[test]
fn bare_atomic_that_cannot_leave_a_link_prints_none() {
    let dir = scratch("no-link-left");
    let project = dir.join("project");
    let (mut holder, default) = start_on_default(|| command(&dir, &project, &["serve"]));
    holder.wait_for("serving until stopped");
    // Something that is no directory where the links go.
    let links = private_dir(&dir, &project).join("console-links");
    std::fs::write(&links, "").expect("a file in the way");
    let ended = Running::on_a_terminal(with_default(command(&dir, &project, &[]), default))
        .ends_without("open the console with");
    assert_eq!(ended.code, Some(0), "{}", ended.said.join("\n"));
    assert!(
        ended.said.last().is_some_and(|l| l
            .starts_with("atomic: warning: cannot leave a link to that console: ")
            && l.ends_with("console-links is not a directory")),
        "{}",
        ended.said.join("\n")
    );
    holder.stop();
}

#[cfg(unix)]
#[test]
fn bare_atomic_serving_the_console_alone_gives_its_own_link() {
    let dir = scratch("alone-link");
    let project = dir.join("project");
    let mut holder = Running::start(command(&dir, &project, &["serve", "--no-console"]));
    holder.wait_for("serving until stopped");
    let mut bare = Running::on_a_terminal(command(&dir, &project, &[]));
    let addr = bare.console("serving the console only, without executing runs, at http://");
    let (at, link) = wait_for_link(&mut bare, "atomic: open the console with http://");
    assert_eq!(at, addr);
    let browser = Browser::open(addr, &link);
    assert_eq!(browser.get("/api/v0/session", &[]).status, 200);
    assert!(
        !private_dir(&dir, &project).join("console-links").exists(),
        "a console serving alone takes no link from another process"
    );
    bare.stop();
    holder.stop();
}

/// A secret in the environment the configuration names: never in what
/// `atomic config --json` prints, nor in what the API answers.
const API_KEY: &str = "sk-consoleapitest0123456789abcdefSECRET";

/// A password in the model endpoint's URL.
const URL_PASSWORD: &str = "consoleapitestpassword";

/// The account the API tests' operator runs as.
const OPERATOR: &str = "console-api-test";

/// `command` as the API tests' operator: credentials in the file store,
/// and a model endpoint and key configured whose secrets must not show.
fn as_operator(mut command: Command) -> Command {
    command
        .env("ATOMIC_CREDENTIAL_STORE", "file")
        .env("USER", OPERATOR)
        .env_remove("LOGNAME")
        .env(
            "ATOMIC_MODEL_BASE_URL",
            format!("http://user:{URL_PASSWORD}@127.0.0.1:9/v1"),
        )
        .env("ATOMIC_MODEL", "fixture-model")
        .env("ATOMIC_MODEL_API_KEY_ENV", "CONSOLE_API_TEST_KEY")
        .env("CONSOLE_API_TEST_KEY", API_KEY);
    command
}

/// What `atomic --json <args>` printed on stdout, and whether it succeeded.
/// `gates list` takes a `--json` of its own, given after it; every other
/// command the global one.
fn cli_json(dir: &Path, project: &Path, args: &[&str]) -> (bool, serde_json::Value) {
    let mut all = Vec::new();
    if args.starts_with(&["gates"]) {
        all.extend_from_slice(args);
        all.push("--json");
    } else {
        all.push("--json");
        all.extend_from_slice(args);
    }
    let out = finished(as_operator(command(dir, project, &all)));
    let doc = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("atomic {args:?}: {e}: {}", text(&out)));
    (out.status.success(), doc)
}

/// The project's store, with what the API tests read: a run waiting at a
/// gate, a run parked, graph items, a goal, and the operator enrolled.
fn api_fixture(dir: &Path, project: &Path) {
    write_definitions(project);
    // A profile the configuration screen can show instead.
    std::fs::write(
        project.join("atomic.ci.yaml"),
        "exec:\n  connections_per_command: 3\n",
    )
    .expect("a profile");
    // A checkout's own file, which no profile names.
    std::fs::write(project.join("atomic.local.yaml"), "{}\n").expect("a local file");
    std::fs::create_dir_all(project.join("goals")).expect("goals");
    std::fs::write(
        project.join("goals/review.goal.yaml"),
        "title: Review regressions\ndescription: Keep new failures visible\nmeasure:\n  kind: cel\n  \
         expr: '1 + 1'\nbudget:\n  period: day\n  tokens: 100\n  runs: 3\n",
    )
    .expect("a goal");
    let private = private_dir(dir, project);
    // Two evals' reports of one atom, as `atomic eval` keeps them.
    std::fs::create_dir_all(private.join("evals")).expect("evals");
    for (at, revision) in [(1_000_u64, "r1"), (2_000, "r2")] {
        let id = format!("{at}-1-0-0");
        let report = serde_json::json!({
            "atom": "classify-note", "revision": revision,
            "cases": [{"id": "evals/classify-note/cases.jsonl:1", "passed": true, "failures": [], "output": {"category": "bug"}}],
            "pass_rate": 1.0, "threshold": 1.0, "scorers": [], "not_scored": [],
            "passed": true, "failures": [],
        });
        let record = serde_json::json!({
            "id": id, "eval": format!("{at}-1-0"), "at": at, "atom": "classify-note",
            "revision": revision, "source": "recorded", "passed": true,
            "pass_rate": 1.0, "threshold": 1.0, "report": report,
        });
        std::fs::write(private.join(format!("evals/{id}.json")), record.to_string())
            .expect("a kept report");
    }
    let state_id = private
        .file_name()
        .expect("a project id")
        .to_string_lossy()
        .into_owned();
    // The operator's credential, in the file store and the gate store, as
    // `atomic gates enroll` leaves it.
    let secret = "console API operator secret";
    let secrets =
        atomic_core::credential::FileSecrets::open(&dir.join("atomic-home/credentials"), project)
            .expect("the credential store");
    atomic_core::credential::SecretStore::save(
        &secrets,
        &format!("operator:{OPERATOR}@{state_id}"),
        secret,
    )
    .expect("the credential");
    std::fs::create_dir_all(&private).expect("the private state");
    let database = private.join("atomic.db");
    atomic_core::testing::on_codex_runtime(async move {
        use atomic_durable::gate::{self, Deployment, GateSpec, OnTimeout, Principal, Tier};
        use atomic_durable::{DurableRuntime, Durare, DurareContext};
        let mut rt = Durare::sqlite(&database).await.expect("the store");
        gate::enroll(
            &rt,
            &gate::HumanCredential::new(Principal::local(OPERATOR), secret),
        )
        .await
        .expect("enrolled");
        rt.register("gated", |ctx: DurareContext, (): ()| async move {
            let spec = GateSpec {
                workflow: "gated".into(),
                title: "Ship <script>alert(1)</script>".into(),
                show: serde_json::json!({"version": "1.2.3"}),
                evidence: Vec::new(),
                approvers: gate::resolve(
                    "ship",
                    None,
                    &Deployment::Local {
                        operator: Principal::local(OPERATOR),
                    },
                )
                .map_err(|e| atomic_durable::DurableError::Failed(e.to_string()))?,
                tier: Tier::High,
                timeout: None,
                on_timeout: OnTimeout::Reject,
                question: None,
            };
            gate::gate(&ctx, "ship", spec).await.map(|_| ())
        });
        rt.register("parked", |ctx: DurareContext, (): ()| async move {
            atomic_durable::publication::park_graph_pending(&ctx, "wait.turn", "bd-epic", 0)
                .await
                .map_err(|e| atomic_durable::DurableError::Failed(e.to_string()))
        });
        rt.launch().await.expect("launched");
        rt.start("gated", "api-gated", ()).await.expect("started");
        rt.start("parked", "api-parked", ()).await.expect("started");
        let gate = gate::gate_id("api-gated", "ship");
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let gated = gate::find(&rt, &gate).await.expect("the gate").is_some();
            let parked = !atomic_durable::publication::parks(&rt, "api-parked")
                .await
                .expect("the parks")
                .is_empty();
            if gated && parked {
                break;
            }
            assert!(Instant::now() < until, "no gate and park within a minute");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        rt.shutdown(Duration::from_secs(5)).await.expect("stopped");
        // Another project's run in the same store, which this project's
        // lists never show. This project's store, opened first, takes in
        // the runs recorded for no project, as atomic's own first open does.
        Durare::open(
            &atomic_durable::Database::Sqlite(database.clone()),
            None,
            atomic_app::pipeline::LAYOUT_VERSION,
            &format!("notes/{state_id}"),
        )
        .await
        .expect("this project's store");
        let mut other = Durare::open(
            &atomic_durable::Database::Sqlite(database.clone()),
            None,
            atomic_app::pipeline::LAYOUT_VERSION,
            "other/elsewhere",
        )
        .await
        .expect("another project's store");
        other.register("other", |_ctx: DurareContext, (): ()| async move {
            Ok("done".to_owned())
        });
        other.launch().await.expect("launched");
        other
            .start("other", "elsewhere-1", ())
            .await
            .expect("started");
        let done: String = other.result("elsewhere-1").await.expect("its result");
        assert_eq!(done, "done");
        other
            .shutdown(Duration::from_secs(5))
            .await
            .expect("stopped");
    });
    let jsonl = dir.join("items.jsonl");
    std::fs::write(
        &jsonl,
        [
            r#"{"_type":"issue","id":"bd-epic","title":"One epic","description":"Parent","status":"open","priority":1,"issue_type":"epic","created_at":"2026-01-01T00:00:00Z","labels":["v0.2"]}"#,
            r#"{"id":"bd-open","title":"Clear blocker","description":"First body","status":"open","priority":1,"issue_type":"task","created_at":"2026-01-01T00:00:00Z"}"#,
            r#"{"id":"bd-blocked","title":"Held item","description":"Implementation body","acceptance_criteria":"Acceptance text","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T00:00:00Z","dependencies":[{"issue_id":"bd-blocked","depends_on_id":"bd-open","type":"blocks"}]}"#,
            r#"{"id":"bd-done","title":"Finished <b>work</b>","description":"Closed body","status":"closed","priority":3,"issue_type":"task","created_at":"2026-01-01T00:00:00Z","closed_at":"2026-01-02T00:00:00Z"}"#,
        ]
        .join("\n")
            + "\n",
    )
    .expect("the items");
    for args in [
        vec!["graph", "import", jsonl.to_str().expect("a path")],
        vec!["goals", "add", "review"],
    ] {
        let (ok, doc) = cli_json(dir, project, &args);
        assert!(ok, "{args:?}: {doc}");
    }
    // The closed item's committed handoff, as a release records it, whose
    // phrase is in no item's title or description.
    let database = private_dir(dir, project).join("atomic.db");
    atomic_core::testing::on_codex_runtime(async move {
        use sqlx::Connection;
        let mut conn = sqlx::SqliteConnection::connect(&format!("sqlite://{}", database.display()))
            .await
            .expect("the store");
        let record = serde_json::json!({
            "attempted": HANDOFF_ATTEMPTED,
            "failed": HANDOFF_FAILED,
            "learned": HANDOFF_LEARNED,
            "files": [],
        })
        .to_string();
        sqlx::query(
            "INSERT INTO atomic_graph_handoffs (item_id,release_epoch,record_json) VALUES ('bd-done',1,?)",
        )
        .bind(record)
        .execute(&mut conn)
        .await
        .expect("the closed item's handoff");
        conn.close().await.expect("closed");
    });
}

/// What the closed item `bd-done`'s handoff says: a phrase nothing else in
/// the fixture says, and markup a page must show as text.
const HANDOFF_ATTEMPTED: &str = "Traced the quartz lantern regression";
const HANDOFF_FAILED: &str = "<img src=x onerror=alert(1)> broke the <b>preview</b>";
const HANDOFF_LEARNED: &str = "Escape & keep";

/// `GET path` with `browser`'s session, as its page asks: its status, its
/// `ETag` and its JSON.
fn api_get(browser: &Browser, path: &str) -> (u16, Option<String>, serde_json::Value) {
    let response = browser.get(path, &[("Sec-Fetch-Site", "same-origin")]);
    assert_secure(&response, path);
    assert_no_cors(&response, path);
    assert_eq!(
        response.header("content-type"),
        "application/json",
        "{path}"
    );
    let etag = response
        .headers
        .iter()
        .find(|(n, _)| n == "etag")
        .map(|(_, v)| v.clone());
    let doc = serde_json::from_slice(&response.body).unwrap_or_else(|e| {
        panic!(
            "{path}: {e}: {} {}",
            response.status,
            String::from_utf8_lossy(&response.body)
        )
    });
    (response.status, etag, doc)
}

#[cfg(unix)]
#[test]
fn the_read_api_answers_what_each_json_command_prints_on_the_same_store() {
    let dir = scratch("api");
    let project = dir.join("project");
    api_fixture(&dir, &project);
    // The store as one process would hold it while the console reads it:
    // this test holds the execution lock, so bare `atomic` executes
    // nothing and serves the console alone, and nothing changes the store
    // between what the API answers and what the commands print.
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(private_dir(&dir, &project).join("runtime.lock"))
        .expect("the lock file");
    lock.try_lock().expect("the execution lock");
    let mut bare = Running::on_a_terminal(as_operator(command(&dir, &project, &[])));
    let addr = bare.console("serving the console only, without executing runs, at http://");
    let (_, link) = wait_for_link(&mut bare, "atomic: open the console with http://");
    let browser = Browser::open(addr, &link);

    let gate = "api-gated";
    let pairs: Vec<(String, Vec<&str>)> = vec![
        ("/api/v0/runs".into(), vec!["runs", "list"]),
        (
            "/api/v0/runs?limit=1".into(),
            vec!["runs", "list", "--limit", "1"],
        ),
        (format!("/api/v0/runs/{gate}"), vec!["runs", "show", gate]),
        (
            "/api/v0/runs/api-parked".into(),
            vec!["runs", "show", "api-parked"],
        ),
        ("/api/v0/gates".into(), vec!["gates", "list"]),
        (
            "/api/v0/gates?all=true".into(),
            vec!["gates", "list", "--all"],
        ),
        ("/api/v0/gates?all=false".into(), vec!["gates", "list"]),
        ("/api/v0/parks".into(), vec!["parks", "list"]),
        ("/api/v0/graph/ready".into(), vec!["graph", "ready"]),
        (
            "/api/v0/graph/ready?limit=1".into(),
            vec!["graph", "ready", "--limit", "1"],
        ),
        (
            "/api/v0/graph/items/bd-blocked".into(),
            vec!["graph", "show", "bd-blocked"],
        ),
        (
            "/api/v0/graph/search?q=Held+item".into(),
            vec!["graph", "search", "Held item"],
        ),
        (
            "/api/v0/graph/items/bd-blocked/criteria".into(),
            vec!["graph", "criteria", "show", "bd-blocked"],
        ),
        (
            "/api/v0/graph/items/bd-blocked/policy".into(),
            vec!["graph", "policy", "show", "bd-blocked"],
        ),
        (
            "/api/v0/graph/search?q=item&status=open&limit=1".into(),
            vec![
                "graph", "search", "item", "--status", "open", "--limit", "1",
            ],
        ),
        ("/api/v0/goals".into(), vec!["goals", "list"]),
        (
            "/api/v0/goals/review".into(),
            vec!["goals", "show", "review"],
        ),
        ("/api/v0/config".into(), vec!["config"]),
        (
            "/api/v0/config?profile=ci".into(),
            vec!["config", "--profile", "ci"],
        ),
        ("/api/v0/definitions".into(), vec!["definitions"]),
        ("/api/v0/evals".into(), vec!["evals", "list"]),
        (
            "/api/v0/evals?atom=classify-note&limit=1".into(),
            vec!["evals", "list", "--atom", "classify-note", "--limit", "1"],
        ),
    ];
    for (path, args) in &pairs {
        let (ok, printed) = cli_json(&dir, &project, args);
        assert!(ok, "{args:?}: {printed}");
        let (status, etag, answered) = api_get(&browser, path);
        assert_eq!(status, 200, "{path}: {answered}");
        assert_eq!(answered, printed, "{path} and atomic {args:?}");
        // Asked again with what the page has, nothing is sent.
        let etag = etag.unwrap_or_else(|| panic!("{path} has no ETag"));
        let again = browser.get(path, &[("If-None-Match", &etag)]);
        assert_eq!(again.status, 304, "{path}");
        assert_secure(&again, path);
        assert!(again.body.is_empty(), "{path}");
        assert_eq!(again.header("etag"), etag, "{path}");
    }
    // The documents hold what the fixture made, so the comparison above is
    // of something.
    let (_, _, config) = api_get(&browser, "/api/v0/config");
    assert_eq!(config["profiles"], serde_json::json!(["ci"]), "{config}");
    assert_eq!(config["profile"], serde_json::Value::Null, "{config}");
    let (_, _, ci) = api_get(&browser, "/api/v0/config?profile=ci");
    assert_eq!(ci["profile"], "ci", "{ci}");
    let connections = ci["settings"]
        .as_array()
        .expect("settings")
        .iter()
        .find(|s| s["setting"] == "exec.connections_per_command")
        .unwrap_or_else(|| panic!("no exec.connections_per_command: {ci}"));
    assert_eq!(connections["value"], 3, "{ci}");
    let (_, _, evals) = api_get(&browser, "/api/v0/evals?atom=classify-note&limit=1");
    assert_eq!(evals["reports"][0]["revision"], "r2", "the newest: {evals}");
    assert_eq!(
        evals["reports"].as_array().map(Vec::len),
        Some(1),
        "{evals}"
    );
    let (_, _, run) = api_get(&browser, &format!("/api/v0/runs/{gate}"));
    assert_eq!(run["status"], "unfinished", "{run}");
    assert!(!run["steps"].as_array().expect("steps").is_empty(), "{run}");
    assert!(run["steps"][0]["started_at"].is_i64(), "{run}");
    // The project's own runs, the newest first, each with the fields its
    // own document starts with; another project's run is not one.
    let (_, _, runs) = api_get(&browser, "/api/v0/runs");
    let listed: Vec<&str> = runs
        .as_array()
        .expect("a list")
        .iter()
        .map(|r| r["run"].as_str().expect("a run id"))
        .collect();
    assert_eq!(listed, ["api-parked", "api-gated"], "{runs}");
    for run in runs.as_array().expect("a list") {
        let (_, _, shown) = api_get(
            &browser,
            &format!("/api/v0/runs/{}", run["run"].as_str().expect("an id")),
        );
        for field in ["run", "workflow", "status", "error", "layout", "executor"] {
            assert_eq!(run[field], shown[field], "{field}: {run} {shown}");
        }
        assert_eq!(
            run["started_at"], shown["attempts"][0]["started_at"],
            "{run}"
        );
    }
    let (_, _, gates) = api_get(&browser, "/api/v0/gates");
    assert_eq!(
        gates[0]["title"], "Ship <script>alert(1)</script>",
        "{gates}"
    );
    let (_, _, parks) = api_get(&browser, "/api/v0/parks");
    assert_eq!(parks[0]["run"], "api-parked", "{parks}");
    let (_, _, ready) = api_get(&browser, "/api/v0/graph/ready");
    assert!(
        ready.as_array().is_some_and(|items| !items.is_empty()),
        "{ready}"
    );
    let (_, _, goals) = api_get(&browser, "/api/v0/goals");
    assert_eq!(goals[0]["id"], "goal-review", "{goals}");
    // The Work graph and Goals screens' tests read records of these shapes
    // (console/tests/fixtures/graph.json and goals.json): each has every
    // field a real one has, and no other.
    let keys = |v: &serde_json::Value| -> Vec<String> {
        let mut keys: Vec<String> = v
            .as_object()
            .unwrap_or_else(|| panic!("not an object: {v}"))
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    };
    let graph: serde_json::Value =
        serde_json::from_str(include_str!("../../../console/tests/fixtures/graph.json"))
            .expect("the console's graph records");
    let goal_records: serde_json::Value =
        serde_json::from_str(include_str!("../../../console/tests/fixtures/goals.json"))
            .expect("the console's goal records");
    let (_, _, item) = api_get(&browser, "/api/v0/graph/items/bd-blocked");
    let (_, _, found) = api_get(&browser, "/api/v0/graph/search?q=Held+item");
    let (_, _, brief) = api_get(&browser, "/api/v0/goals/review");
    let (_, _, criteria) = api_get(&browser, "/api/v0/graph/items/bd-blocked/criteria");
    let (_, _, policy) = api_get(&browser, "/api/v0/graph/items/bd-blocked/policy");
    for (what, real, theirs) in [
        ("criteria", &criteria, &graph["criteria"]),
        ("policy", &policy, &graph["policy"]),
        ("item", &item, &graph["item"]),
        ("edge", &item["edges"][0], &graph["item"]["edges"][0]),
        ("hit", &found["results"][0], &graph["search"]["results"][0]),
        ("goal", &goals[0], &goal_records["goals"][0]),
        ("brief", &brief, &goal_records["brief"]),
        (
            "definition",
            &brief["definition"],
            &goal_records["brief"]["definition"],
        ),
        (
            "budget",
            &brief["definition"]["budget"],
            &goal_records["brief"]["definition"]["budget"],
        ),
    ] {
        assert_eq!(keys(real), keys(theirs), "{what}: {real}");
    }
    // And the Atoms and workflows and Configuration screens' records
    // (definitions.json and config.json), as the API answers them.
    let definition_records: serde_json::Value = serde_json::from_str(include_str!(
        "../../../console/tests/fixtures/definitions.json"
    ))
    .expect("the console's definition records");
    let config_records: serde_json::Value =
        serde_json::from_str(include_str!("../../../console/tests/fixtures/config.json"))
            .expect("the console's configuration records");
    let (_, _, definitions) = api_get(&browser, "/api/v0/definitions");
    // What an author wrote is answered redacted, as the CLI prints it.
    for secret in [COMMAND_TOKEN, STEP_PASSWORD] {
        assert!(
            !definitions.to_string().contains(secret),
            "/api/v0/definitions answers {secret}: {definitions}"
        );
    }
    assert!(
        definitions.to_string().contains("notes.example.test"),
        "{definitions}"
    );
    let (_, _, configured) = api_get(&browser, "/api/v0/config?profile=ci");
    let exec_atom = |doc: &serde_json::Value| {
        doc["atoms"]
            .as_array()
            .expect("atoms")
            .iter()
            .find(|a| a["kind"] == "exec")
            .cloned()
            .unwrap_or_else(|| panic!("no exec atom: {doc}"))
    };
    let (real_exec, their_exec) = (exec_atom(&definitions), exec_atom(&definition_records));
    for (what, real, theirs) in [
        ("definitions", &definitions, &definition_records),
        (
            "atom",
            &definitions["atoms"][0],
            &definition_records["atoms"][0],
        ),
        ("exec atom", &real_exec, &their_exec),
        (
            "permissions",
            &real_exec["permissions"],
            &their_exec["permissions"],
        ),
        (
            "workflow",
            &definitions["workflows"][0],
            &definition_records["workflows"][0],
        ),
        (
            "step",
            &definitions["workflows"][0]["steps"][0],
            &definition_records["workflows"][0]["steps"][0],
        ),
        ("config", &configured, &config_records),
        (
            "setting",
            &configured["settings"][0],
            &config_records["settings"][0],
        ),
    ] {
        assert_eq!(keys(real), keys(theirs), "{what}: {real}");
    }

    // An error is the one its command prints, with a status of its own.
    let long_phrase = "x".repeat(257);
    let long_search = format!("/api/v0/graph/search?q={long_phrase}");
    for (path, args, status) in [
        ("/api/v0/runs/nothing", vec!["runs", "show", "nothing"], 404),
        (
            "/api/v0/graph/items/bd-nothing",
            vec!["graph", "show", "bd-nothing"],
            404,
        ),
        (
            "/api/v0/graph/items/bd-nothing/criteria",
            vec!["graph", "criteria", "show", "bd-nothing"],
            404,
        ),
        (
            "/api/v0/graph/items/bd-nothing/policy",
            vec!["graph", "policy", "show", "bd-nothing"],
            404,
        ),
        (
            "/api/v0/goals/nothing",
            vec!["goals", "show", "nothing"],
            500,
        ),
        (
            "/api/v0/graph/ready?limit=0",
            vec!["graph", "ready", "--limit", "0"],
            400,
        ),
        (
            "/api/v0/runs?limit=0",
            vec!["runs", "list", "--limit", "0"],
            400,
        ),
        (
            "/api/v0/evals?limit=0",
            vec!["evals", "list", "--limit", "0"],
            400,
        ),
        (
            "/api/v0/config?profile=nothing",
            vec!["config", "--profile", "nothing"],
            400,
        ),
        (
            "/api/v0/config?profile=Not+A+Name",
            vec!["config", "--profile", "Not A Name"],
            400,
        ),
        (
            "/api/v0/graph/search?q=item&limit=0",
            vec!["graph", "search", "item", "--limit", "0"],
            400,
        ),
        (
            "/api/v0/graph/search?q=item&limit=101",
            vec!["graph", "search", "item", "--limit", "101"],
            400,
        ),
        (
            "/api/v0/graph/search?q=item&status=bogus",
            vec!["graph", "search", "item", "--status", "bogus"],
            400,
        ),
        (
            long_search.as_str(),
            vec!["graph", "search", long_phrase.as_str()],
            400,
        ),
    ] {
        let (ok, printed) = cli_json(&dir, &project, &args);
        assert!(!ok, "{args:?}: {printed}");
        let (got, _, answered) = api_get(&browser, path);
        assert_eq!(got, status, "{path}: {answered}");
        assert_eq!(answered, printed, "{path} and atomic {args:?}");
    }
    // What the API cannot read is refused, as is a path it does not serve.
    for (path, status, kind) in [
        ("/api/v0/gates?all=yes", 400, "console.bad_request"),
        ("/api/v0/gates?every=true", 400, "console.bad_request"),
        (
            "/api/v0/gates?all=true&all=true",
            400,
            "console.bad_request",
        ),
        ("/api/v0/parks?all=true", 400, "console.bad_request"),
        ("/api/v0/graph/search", 400, "console.bad_request"),
        ("/api/v0/graph/ready?limit=x", 400, "console.bad_request"),
        ("/api/v0/runs/%ff", 400, "console.bad_request"),
        ("/api/v0/graph/search?q=%FF", 400, "console.bad_request"),
        ("/api/v0/graph/search?q=%", 400, "console.bad_request"),
        ("/api/v0/graph/search?q%C3=x", 400, "console.bad_request"),
        ("/api/v0/session?anything=1", 400, "console.bad_request"),
        ("/api/v0/", 404, "console.no_endpoint"),
        ("/api/v0", 404, "console.no_endpoint"),
        ("/api/v0/runs/", 404, "console.no_endpoint"),
    ] {
        let (got, _, answered) = api_get(&browser, path);
        assert_eq!(got, status, "{path}: {answered}");
        assert_eq!(answered["error"]["kind"], kind, "{path}: {answered}");
    }
    // A write to a read endpoint is no read.
    let [origin, site, csrf] = browser.own_page();
    let refused = browser.post(
        "/api/v0/gates",
        &[
            (origin.0, origin.1.as_str()),
            (site.0, site.1.as_str()),
            (csrf.0, csrf.1.as_str()),
        ],
    );
    assert_eq!(refused.status, 405);

    // No credential the configuration names is in its answer, whichever
    // profile it shows.
    for path in ["/api/v0/config", "/api/v0/config?profile=ci"] {
        let config = browser.get(path, &[]);
        let body = String::from_utf8_lossy(&config.body);
        for secret in [API_KEY, URL_PASSWORD] {
            assert!(!body.contains(secret), "{path} shows {secret}: {body}");
        }
        assert!(body.contains("CONSOLE_API_TEST_KEY"), "{path}: {body}");
    }

    // Without the session, every endpoint answers only the refusal.
    let host = addr.to_string();
    for (path, _) in &pairs {
        let response = request_with(addr, "GET", path, &[("Host", &host)]);
        assert_eq!(response.status, 401, "{path}");
        assert_eq!(error_kind(&response), "console.no_session", "{path}");
    }

    // The definitions and eval reports the API keeps between polls are
    // read again once their files change.
    let atom = project.join("atoms/classify-note.atom.astro");
    let source = std::fs::read_to_string(&atom).expect("the atom");
    std::fs::write(
        &atom,
        source.replace(
            "Classify one team-curated engineering note.",
            "Classify one note, as changed since the last poll.",
        ),
    )
    .expect("an edited atom");
    let (_, _, definitions) = api_get(&browser, "/api/v0/definitions");
    assert_eq!(
        definitions["atoms"][0]["description"],
        "Classify one note, as changed since the last poll.",
        "{definitions}"
    );
    let report = serde_json::json!({
        "atom": "classify-note", "revision": "r3", "cases": [], "pass_rate": 1.0,
        "threshold": 1.0, "scorers": [], "not_scored": [], "passed": true, "failures": [],
    });
    std::fs::write(
        private_dir(&dir, &project).join("evals/3000-1-0-0.json"),
        serde_json::json!({
            "id": "3000-1-0-0", "eval": "3000-1-0", "at": 3000, "atom": "classify-note",
            "revision": "r3", "source": "recorded", "passed": true, "pass_rate": 1.0,
            "threshold": 1.0, "report": report,
        })
        .to_string(),
    )
    .expect("a third report");
    let (_, _, evals) = api_get(&browser, "/api/v0/evals?atom=classify-note&limit=1");
    assert_eq!(evals["reports"][0]["revision"], "r3", "{evals}");
    // A listing kept for one question does not answer another: another
    // atom, or another limit, of the same records.
    let (_, _, all) = api_get(&browser, "/api/v0/evals");
    assert_eq!(all["reports"].as_array().map(Vec::len), Some(3), "{all}");
    let (_, _, theirs) = api_get(&browser, "/api/v0/evals?atom=send-note");
    assert_eq!(theirs["reports"], serde_json::json!([]), "{theirs}");
    let (_, _, all) = api_get(&browser, "/api/v0/evals");
    assert_eq!(all["reports"].as_array().map(Vec::len), Some(3), "{all}");
    let (_, _, one) = api_get(&browser, "/api/v0/evals?limit=1");
    assert_eq!(one["reports"].as_array().map(Vec::len), Some(1), "{one}");

    // A store that cannot say whether an item is there is the process's
    // error, not a missing item: its criteria and policy answer 500.
    let database = private_dir(&dir, &project).join("atomic.db");
    tokio::runtime::Runtime::new()
        .expect("a runtime")
        .block_on(async {
            let db = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display()))
                .await
                .expect("the store");
            sqlx::query("ALTER TABLE atomic_graph_notes RENAME TO atomic_graph_notes_gone")
                .execute(&db)
                .await
                .expect("a table taken away");
            db.close().await;
        });
    for path in [
        "/api/v0/graph/items/bd-blocked/criteria",
        "/api/v0/graph/items/bd-blocked/policy",
    ] {
        let (status, _, answered) = api_get(&browser, path);
        assert_eq!(status, 500, "{path}: {answered}");
    }
    bare.stop();
    drop(lock);
}

// Its fixture enrolls an operator, whose credential store only Linux opens.
#[cfg(target_os = "linux")]
#[test]
fn the_console_finds_a_closed_item_by_its_handoff_and_its_state_filter_hides_it() {
    let dir = scratch("api-search");
    let project = dir.join("project");
    api_fixture(&dir, &project);
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(private_dir(&dir, &project).join("runtime.lock"))
        .expect("the lock file");
    lock.try_lock().expect("the execution lock");
    let mut bare = Running::on_a_terminal(as_operator(command(&dir, &project, &[])));
    let addr = bare.console("serving the console only, without executing runs, at http://");
    let (_, link) = wait_for_link(&mut bare, "atomic: open the console with http://");
    let browser = Browser::open(addr, &link);

    // The list the Work graph screen loads first does not hold the item.
    let (status, _, ready) = api_get(&browser, "/api/v0/graph/ready");
    assert_eq!(status, 200, "{ready}");
    let listed: Vec<&str> = ready
        .as_array()
        .expect("a list")
        .iter()
        .map(|r| r["id"].as_str().expect("an id"))
        .collect();
    assert!(!listed.is_empty(), "{ready}");
    assert!(!listed.contains(&"bd-done"), "{ready}");

    // A phrase only its handoff says finds it, with an excerpt that is the
    // handoff's own text: the markup in it as characters, none added. The
    // console's tests read this record (console/tests/fixtures/graph.json).
    let excerpt = format!("{HANDOFF_ATTEMPTED} {HANDOFF_FAILED} {HANDOFF_LEARNED}");
    let hit = serde_json::json!({
        "id": "bd-done",
        "title": "Finished <b>work</b>",
        "status": "closed",
        "excerpt": excerpt,
    });
    let graph: serde_json::Value =
        serde_json::from_str(include_str!("../../../console/tests/fixtures/graph.json"))
            .expect("the console's graph records");
    assert_eq!(graph["search"]["results"][1], hit, "the console's record");
    for path in [
        "/api/v0/graph/search?q=quartz+lantern",
        "/api/v0/graph/search?q=quartz+lantern&status=closed",
    ] {
        let (status, _, found) = api_get(&browser, path);
        assert_eq!(status, 200, "{path}: {found}");
        assert_eq!(found, serde_json::json!({"results": [hit]}), "{path}");
    }
    // As the CLI finds it, on the same store.
    let (ok, printed) = cli_json(&dir, &project, &["graph", "search", "quartz lantern"]);
    assert!(ok, "{printed}");
    assert_eq!(printed, serde_json::json!({"results": [hit]}));
    // Its body is that JSON, as JSON a browser does not sniff as a page.
    let raw = browser.get(
        "/api/v0/graph/search?q=quartz+lantern",
        &[("Sec-Fetch-Site", "same-origin")],
    );
    assert_eq!(raw.header("content-type"), "application/json");
    assert_eq!(raw.header("x-content-type-options"), "nosniff");
    let body = String::from_utf8(raw.body).expect("UTF-8");
    assert!(
        body.contains(r#"<img src=x onerror=alert(1)> broke the <b>preview</b>"#),
        "{body}"
    );

    // The result opens that item.
    let (status, _, item) = api_get(&browser, "/api/v0/graph/items/bd-done");
    assert_eq!(status, 200, "{item}");
    assert_eq!(item["id"], "bd-done", "{item}");
    assert_eq!(item["status"], "closed", "{item}");

    // Open only, it is not found, as the CLI does not find it.
    let (status, _, open) = api_get(
        &browser,
        "/api/v0/graph/search?q=quartz+lantern&status=open",
    );
    assert_eq!(status, 200, "{open}");
    assert_eq!(open, serde_json::json!({"results": []}));
    let (ok, printed) = cli_json(
        &dir,
        &project,
        &["graph", "search", "quartz lantern", "--status", "open"],
    );
    assert!(ok, "{printed}");
    assert_eq!(printed, open);
    bare.stop();
    drop(lock);
}

// Its fixture enrolls an operator, whose credential store only Linux opens.
#[cfg(target_os = "linux")]
#[test]
fn the_console_finds_a_closed_item_by_id_or_description_only_in_its_state() {
    let dir = scratch("api-search-state");
    let project = dir.join("project");
    api_fixture(&dir, &project);
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(private_dir(&dir, &project).join("runtime.lock"))
        .expect("the lock file");
    lock.try_lock().expect("the execution lock");
    let mut bare = Running::on_a_terminal(as_operator(command(&dir, &project, &[])));
    let addr = bare.console("serving the console only, without executing runs, at http://");
    let (_, link) = wait_for_link(&mut bare, "atomic: open the console with http://");
    let browser = Browser::open(addr, &link);

    // The closed item by its exact id, whose excerpt is its description, and
    // by a phrase only its description says, whose excerpt is the matching
    // text with nothing added.
    let hit = serde_json::json!({
        "id": "bd-done",
        "title": "Finished <b>work</b>",
        "status": "closed",
        "excerpt": "Closed body",
    });
    for (asked, args) in [
        ("q=bd-done", vec!["graph", "search", "bd-done"]),
        ("q=Closed+body", vec!["graph", "search", "Closed body"]),
    ] {
        for state in ["", "&status=closed"] {
            let path = format!("/api/v0/graph/search?{asked}{state}");
            let (status, _, found) = api_get(&browser, &path);
            assert_eq!(status, 200, "{path}: {found}");
            assert_eq!(found, serde_json::json!({"results": [hit]}), "{path}");
        }
        let (ok, printed) = cli_json(&dir, &project, &args);
        assert!(ok, "{printed}");
        assert_eq!(printed, serde_json::json!({"results": [hit]}), "{args:?}");
        // Open only, neither finds it, in the console or the CLI.
        let path = format!("/api/v0/graph/search?{asked}&status=open");
        let (status, _, open) = api_get(&browser, &path);
        assert_eq!(status, 200, "{path}: {open}");
        assert_eq!(open, serde_json::json!({"results": []}), "{path}");
        let mut args = args.clone();
        args.extend(["--status", "open"]);
        let (ok, printed) = cli_json(&dir, &project, &args);
        assert!(ok, "{printed}");
        assert_eq!(printed, open, "{args:?}");
    }
    bare.stop();
    drop(lock);
}

/// `atomic serve` on a terminal with its console at a free port, and a
/// browser holding the session its link opened.
#[cfg(unix)]
fn serving_with_a_session(command: Command) -> (Running, Browser) {
    let mut serve = Running::on_a_terminal(command);
    let (addr, link) = wait_for_link(&mut serve, "atomic serve: open the console with http://");
    serve.wait_for("serving until stopped");
    (serve, Browser::open(addr, &link))
}

/// The `setting`'s row in a configuration document.
fn setting<'a>(config: &'a serde_json::Value, setting: &str) -> &'a serde_json::Value {
    config["settings"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["setting"] == setting))
        .unwrap_or_else(|| panic!("no {setting} in {config}"))
}

#[cfg(unix)]
#[test]
fn a_link_and_an_idle_session_lapse() {
    let dir = scratch("lapse");
    let project = dir.join("project");
    let mut serve_command = command(&dir, &project, &["serve", "--console-addr", "127.0.0.1:0"]);
    serve_command
        .env("ATOMIC_TEST_CONSOLE_LINK_SECS", "3")
        .env("ATOMIC_TEST_CONSOLE_IDLE_SECS", "3");
    let mut serve = Running::on_a_terminal(serve_command);
    let (addr, printed) = wait_for_link(&mut serve, "atomic serve: open the console with http://");
    serve.wait_for("serving until stopped");
    // A link bare `atomic` leaves, opened at once, opens a session.
    let mut bare = Running::on_a_terminal(command(&dir, &project, &[]));
    let (_, left) = wait_for_link(&mut bare, "atomic: open the console with http://");
    let browser = Browser::open(addr, &left);
    assert_eq!(browser.get("/api/v0/session", &[]).status, 200);
    // Past their lifetime, the printed link and one left opens nothing.
    let mut bare = Running::on_a_terminal(command(&dir, &project, &[]));
    let (_, late) = wait_for_link(&mut bare, "atomic: open the console with http://");
    std::thread::sleep(Duration::from_secs(4));
    for link in [&printed, &late] {
        let refused = get(addr, link);
        assert_eq!(refused.status, 403, "{link} opened after its lifetime");
        assert!(
            String::from_utf8_lossy(&refused.body)
                .contains("opened before, or atomic did not make it"),
            "{link}"
        );
    }
    // And a session idle past its limit is gone.
    let response = browser.get("/api/v0/session", &[]);
    assert_eq!(response.status, 401, "an idle session lasted");
    assert_eq!(error_kind(&response), "console.no_session");
    serve.stop();
}

#[cfg(unix)]
#[test]
fn the_configurations_answer_shows_the_model_endpoint_masked() {
    let dir = scratch("config-mask");
    let project = dir.join("project");
    let url = format!("http://user:{URL_PASSWORD}@127.0.0.1:9/v1");
    let with = |mut command: Command| {
        command
            .env("ATOMIC_MODEL_BASE_URL", &url)
            .env("ATOMIC_MODEL", "fixture-model");
        command
    };
    let (serve, browser) = serving_with_a_session(with(command(
        &dir,
        &project,
        &["serve", "--console-addr", "127.0.0.1:0"],
    )));
    let (status, _, answered) = api_get(&browser, "/api/v0/config");
    assert_eq!(status, 200, "{answered}");
    assert_eq!(
        setting(&answered, "model.base_url")["value"],
        "http://***@127.0.0.1:9/v1",
        "{answered}"
    );
    let printed = finished(with(command(&dir, &project, &["--json", "config"])));
    let printed: serde_json::Value = serde_json::from_slice(&printed.stdout).expect("JSON");
    assert_eq!(answered, printed);
    serve.stop();
}

#[cfg(unix)]
#[test]
fn the_configurations_answer_is_redacted() {
    let dir = scratch("config-redact");
    let project = dir.join("project");
    // A value no masking touches, which only redaction hides.
    let token = concat!("ghp_", "SAMPLE0123456789", "abcdefghijklmnopqrstuv");
    let with = |mut command: Command| {
        command.env("ATOMIC_MODEL", token);
        command
    };
    let (serve, browser) = serving_with_a_session(with(command(
        &dir,
        &project,
        &["serve", "--console-addr", "127.0.0.1:0"],
    )));
    let response = browser.get("/api/v0/config", &[]);
    assert_eq!(response.status, 200);
    let body = String::from_utf8_lossy(&response.body).into_owned();
    assert!(
        !body.contains("SAMPLE0123456789"),
        "the token showed: {body}"
    );
    let answered: serde_json::Value = serde_json::from_str(&body).expect("JSON");
    let name = setting(&answered, "model.name")["value"]
        .as_str()
        .unwrap_or_else(|| panic!("no model name in {answered}"))
        .to_owned();
    assert!(name.contains("[REDACTED]"), "{name}");
    let printed = finished(with(command(&dir, &project, &["--json", "config"])));
    let printed: serde_json::Value = serde_json::from_slice(&printed.stdout).expect("JSON");
    assert_eq!(answered, printed);
    serve.stop();
}

/// Enroll the API tests' operator in the file store and in the gate store
/// at `database`, as `atomic gates enroll` leaves them.
#[cfg(target_os = "linux")]
fn enroll_operator(dir: &Path, project: &Path, rt: &tokio::runtime::Runtime, database: &Path) {
    let private = private_dir(dir, project);
    let state_id = private
        .file_name()
        .expect("a project id")
        .to_string_lossy()
        .into_owned();
    let secret = "console decisions operator secret";
    let secrets =
        atomic_core::credential::FileSecrets::open(&dir.join("atomic-home/credentials"), project)
            .expect("the credential store");
    atomic_core::credential::SecretStore::save(
        &secrets,
        &format!("operator:{OPERATOR}@{state_id}"),
        secret,
    )
    .expect("the credential");
    rt.block_on(async {
        let store = atomic_durable::Durare::sqlite(database)
            .await
            .expect("the store");
        atomic_durable::gate::enroll(
            &store,
            &atomic_durable::gate::HumanCredential::new(
                atomic_durable::gate::Principal::local(OPERATOR),
                secret,
            ),
        )
        .await
        .expect("enrolled");
    });
}

/// The record of gate `id` in `atomic gates list --json --all`.
#[cfg(target_os = "linux")]
fn listed_gate(dir: &Path, project: &Path, id: &str) -> serde_json::Value {
    let (ok, gates) = cli_json(dir, project, &["gates", "list", "--all"]);
    assert!(ok, "{gates}");
    gates
        .as_array()
        .and_then(|gates| gates.iter().find(|g| g["id"] == id))
        .cloned()
        .unwrap_or_else(|| panic!("no gate {id} in {gates}"))
}

#[cfg(target_os = "linux")]
#[test]
fn the_console_decides_and_releases_as_the_cli_does() {
    use atomic_durable::gate::{self, Deployment, GateSpec, OnTimeout, Principal, Question, Tier};
    use atomic_durable::usage::{Caps, Charge, Request, Scope};
    use atomic_durable::{DurableRuntime, Durare, DurareContext};

    let dir = scratch("decide");
    let project = dir.join("project");
    let private = private_dir(&dir, &project);
    std::fs::create_dir_all(&private).expect("the private state");
    let database = private.join("atomic.db");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(16 * 1024 * 1024)
        .enable_all()
        .build()
        .expect("a runtime");
    enroll_operator(&dir, &project, &runtime, &database);
    // The runs, waiting in this process, at gates and parked, as a holder
    // of the project would run them.
    let spec = |question: Option<Question>| -> Result<GateSpec, atomic_durable::DurableError> {
        Ok(GateSpec {
            workflow: "decided".into(),
            title: "Ship it".into(),
            show: serde_json::json!({"version": "1.2.3"}),
            evidence: vec![format!("sha256:{}", "1".repeat(64))],
            approvers: gate::resolve(
                "ship",
                None,
                &Deployment::Local {
                    operator: Principal::local(OPERATOR),
                },
            )
            .map_err(|e| atomic_durable::DurableError::Failed(e.to_string()))?,
            tier: Tier::High,
            timeout: None,
            on_timeout: OnTimeout::Reject,
            question,
        })
    };
    let store = runtime.block_on(async {
        let mut store = Durare::sqlite(&database).await.expect("the store");
        store.register("gated", move |ctx: DurareContext, (): ()| async move {
            gate::gate(&ctx, "ship", spec(None)?).await
        });
        store.register("asked", move |ctx: DurareContext, (): ()| async move {
            let question = Question {
                answer: serde_json::json!({"enum": ["warm", "plain"]}),
                remember: false,
                default: None,
            };
            gate::gate(&ctx, "ship", spec(Some(question))?).await
        });
        store.register("parked", |ctx: DurareContext, (): ()| async move {
            atomic_durable::publication::park_graph_pending(&ctx, "wait.turn", "bd-epic", 0)
                .await
                .map_err(|e| atomic_durable::DurableError::Failed(e.to_string()))?;
            Ok("released".to_owned())
        });
        // Each parked run's own allowance, which a release raises.
        for run in ["console-park", "cli-park"] {
            store
                .ledger()
                .admit(Request {
                    id: format!("{run}:0:0"),
                    run: run.into(),
                    model: "fixture-model".into(),
                    chain: vec![Scope::run(
                        run,
                        Caps {
                            tokens: 1000,
                            millis: 600_000,
                            micro_usd: None,
                        },
                    )],
                    reserve: Charge {
                        tokens: 10,
                        millis: 1,
                        micro_usd: 0,
                    },
                    maximum: Charge {
                        tokens: 10,
                        millis: 1,
                        micro_usd: 0,
                    },
                    turn: false,
                    longest: None,
                })
                .await
                .expect("admitted");
        }
        store.launch().await.expect("launched");
        for (workflow, run) in [
            ("gated", "console-ship"),
            ("gated", "cli-ship"),
            ("asked", "console-ask"),
            ("parked", "console-park"),
            ("parked", "cli-park"),
        ] {
            store.start(workflow, run, ()).await.expect("started");
        }
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let mut ready = true;
            for run in ["console-ship", "cli-ship", "console-ask"] {
                ready &= gate::find(&store, &gate::gate_id(run, "ship"))
                    .await
                    .expect("the gate")
                    .is_some();
            }
            for run in ["console-park", "cli-park"] {
                ready &= !atomic_durable::publication::parks(&store, run)
                    .await
                    .expect("the parks")
                    .is_empty();
            }
            if ready {
                break;
            }
            assert!(
                Instant::now() < until,
                "the runs did not wait within a minute"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        store
    });
    // This test holds the execution lock, as the runs' process would, so
    // bare `atomic` serves the console alone.
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(private.join("runtime.lock"))
        .expect("the lock file");
    lock.try_lock().expect("the execution lock");
    let mut bare = Running::on_a_terminal(as_operator(command(&dir, &project, &[])));
    let addr = bare.console("serving the console only, without executing runs, at http://");
    let (_, link) = wait_for_link(&mut bare, "atomic: open the console with http://");
    let browser = Browser::open(addr, &link);
    let (status, _, session) = api_get(&browser, "/api/v0/session");
    assert_eq!(status, 200);
    assert_eq!(session["decisions"], serde_json::json!({"available": true}));
    let page = browser.own_page();
    let headers: Vec<(&str, &str)> = page.iter().map(|(n, v)| (*n, v.as_str())).collect();
    let post = |path: &str, body: serde_json::Value| -> (u16, serde_json::Value) {
        let response = browser.post_json(path, &headers, &body);
        assert_secure(&response, path);
        assert_no_cors(&response, path);
        let doc = serde_json::from_slice(&response.body)
            .unwrap_or_else(|e| panic!("{path}: {e}: {}", String::from_utf8_lossy(&response.body)));
        (response.status, doc)
    };

    // A gate approved in the browser, with the proposal the page showed.
    let ship = gate::gate_id("console-ship", "ship");
    let proposal = listed_gate(&dir, &project, &ship)["proposal"].clone();
    let decide = format!("/api/v0/gates/{ship}/approve");
    let body =
        serde_json::json!({"command_id": "console-1", "proposal": proposal, "comment": "go"});
    let (status, first) = post(&decide, body.clone());
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["decided"]["by"], format!("local:{OPERATOR}"));
    assert_eq!(first["decided"]["verdict"], "approve");
    assert_eq!(first["decided"]["command"], "console-1");
    // The same request again decides nothing more: the same decision.
    let (status, again) = post(&decide, body);
    assert_eq!(status, 200, "{again}");
    assert_eq!(again, first);
    // The run waiting at the gate goes on.
    let resolved: gate::Resolution = runtime
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(30), store.result("console-ship")).await
        })
        .expect("the run went on within 30 seconds")
        .expect("its result");
    assert!(resolved.approved(), "{resolved:?}");

    // A stale proposal, or a different decision under a used command id,
    // changes nothing.
    let other = gate::gate_id("cli-ship", "ship");
    let stale = format!("sha256:{}", "0".repeat(64));
    let (status, refused) = post(
        &format!("/api/v0/gates/{other}/approve"),
        serde_json::json!({"command_id": "console-2", "proposal": stale}),
    );
    assert_eq!(status, 409, "{refused}");
    assert!(
        refused["error"]["description"]
            .as_str()
            .is_some_and(|d| d.contains("look at it again")),
        "{refused}"
    );
    assert_eq!(
        listed_gate(&dir, &project, &other)["resolution"],
        serde_json::Value::Null
    );
    let (status, refused) = post(
        &format!("/api/v0/gates/{ship}/reject"),
        serde_json::json!({"command_id": "console-1", "proposal": proposal}),
    );
    assert_eq!(status, 409, "{refused}");
    // A decision that misses any of the page's own checks decides nothing:
    // no CSRF token, no page key, another site, another origin.
    let approve_other = format!("/api/v0/gates/{other}/approve");
    let fair = serde_json::json!({"command_id": "console-9", "proposal": proposal});
    let [origin, site, csrf] = browser.own_page();
    let (origin, site, csrf) = (
        (origin.0, origin.1.as_str()),
        (site.0, site.1.as_str()),
        (csrf.0, csrf.1.as_str()),
    );
    for (checks, status, kind) in [
        (vec![origin, site], 403, "console.csrf"),
        (
            vec![origin, ("Sec-Fetch-Site", "same-site"), csrf],
            403,
            "console.cross_origin",
        ),
        (
            vec![("Origin", "http://attacker.example"), site, csrf],
            403,
            "console.cross_origin",
        ),
    ] {
        let response = browser.post_json(&approve_other, &checks, &fair);
        assert_eq!(response.status, status, "{checks:?}");
        assert_eq!(error_kind(&response), kind, "{checks:?}");
    }
    let keyless = Browser {
        addr: browser.addr,
        cookie: browser.cookie.clone(),
        key: "0".repeat(64),
        csrf: browser.csrf.clone(),
    };
    let response = keyless.post_json(&approve_other, &headers, &fair);
    assert_eq!(response.status, 401);
    assert_eq!(error_kind(&response), "console.no_session");
    // Without the session, a body of any size is refused unread.
    let response = keyless.post_json(
        &approve_other,
        &headers,
        &serde_json::json!({"comment": "x".repeat(100 * 1024)}),
    );
    assert_eq!(
        response.status, 401,
        "a body was read before the session was checked"
    );
    assert_eq!(
        listed_gate(&dir, &project, &other)["resolution"],
        serde_json::Value::Null,
        "a refused request decided the gate"
    );
    bare.wait_for(&format!(
        "atomic: the console's operator decided gate {ship}: approve"
    ));

    // The CLI's decision on the other gate is recorded alike.
    let cli = finished(as_operator(command(
        &dir,
        &project,
        &[
            "gates",
            "approve",
            &other,
            "--comment",
            "go",
            "--command-id",
            "cli-1",
        ],
    )));
    assert!(cli.status.success(), "{}", text(&cli));
    let by_console = &listed_gate(&dir, &project, &ship)["resolution"]["decided"];
    let by_cli = &listed_gate(&dir, &project, &other)["resolution"]["decided"];
    for field in ["verdict", "by", "comment"] {
        assert_eq!(by_console[field], by_cli[field], "{field}");
    }
    assert_eq!(by_console["command"], "console-1");

    // A question answered in the browser.
    let ask = gate::gate_id("console-ask", "ship");
    let asked = listed_gate(&dir, &project, &ask)["proposal"].clone();
    let answer = format!("/api/v0/gates/{ask}/answer");
    let (status, refused) = post(
        &answer,
        serde_json::json!({"command_id": "console-3", "proposal": asked, "answer": "loud"}),
    );
    assert_eq!(status, 400, "an answer outside the choices: {refused}");
    let (status, refused) = post(
        &format!("/api/v0/gates/{ask}/approve"),
        serde_json::json!({"command_id": "console-4", "proposal": asked, "answer": "warm"}),
    );
    assert_eq!(status, 400, "an approval with an answer: {refused}");
    let (status, refused) = post(
        &format!("/api/v0/gates/{ask}/approve"),
        serde_json::json!({"command_id": "console-8", "proposal": asked}),
    );
    assert_eq!(status, 400, "an approval of a question: {refused}");
    let (status, answered) = post(
        &answer,
        serde_json::json!({"command_id": "console-5", "proposal": asked, "answer": "warm"}),
    );
    assert_eq!(status, 200, "{answered}");
    assert_eq!(answered["decided"]["answer"], "warm");
    let resolved: gate::Resolution = runtime
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(30), store.result("console-ask")).await
        })
        .expect("the run went on within 30 seconds")
        .expect("its result");
    assert!(resolved.approved(), "{resolved:?}");

    // A park released in the browser, its run's allowance raised, as the
    // CLI releases another.
    // Each park's id, as the workflow names it: the store this test opened
    // for no project no longer lists them once the console's store, opened
    // for the project, has taken its runs in.
    let park = |run: &str| format!("{run}:graph-pending:bd-epic:0");
    let (console_park, cli_park) = (park("console-park"), park("cli-park"));
    let release = format!("/api/v0/parks/{console_park}/release");
    let body =
        serde_json::json!({"command_id": "console-6", "scope": "run:console-park", "tokens": 5000});
    let (status, released) = post(&release, body.clone());
    assert_eq!(status, 200, "{released}");
    assert_eq!(released["command_id"], "console-6");
    assert_eq!(released["released"]["by"], format!("local:{OPERATOR}"));
    let (status, again) = post(&release, body);
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["released"], released["released"]);
    let (status, refused) = post(&release, serde_json::json!({"command_id": "console-7"}));
    assert_eq!(status, 409, "{refused}");
    // A release the command itself refuses is the request's fault: 400,
    // worded for the page as for the CLI.
    let (status, refused) = post(
        &format!("/api/v0/parks/{cli_park}/release"),
        serde_json::json!({"command_id": "console-10", "scope": "run:cli-park"}),
    );
    assert_eq!(status, 400, "{refused}");
    assert!(
        refused["error"]["description"]
            .as_str()
            .is_some_and(|d| d.contains("`tokens`, `minutes`, `cost_usd`")),
        "{refused}"
    );
    let (status, refused) = post(
        "/api/v0/parks/no-such-run:1/release",
        serde_json::json!({"command_id": "console-11"}),
    );
    assert_eq!(status, 404, "{refused}");
    let cli = finished(as_operator(command(
        &dir,
        &project,
        &[
            "parks",
            "release",
            &cli_park,
            "--scope",
            "run:cli-park",
            "--tokens",
            "5000",
            "--command-id",
            "cli-2",
        ],
    )));
    assert!(cli.status.success(), "{}", text(&cli));
    let caps = |scope: &str| {
        runtime
            .block_on(store.ledger().allowance(scope))
            .expect("the ledger")
            .unwrap_or_else(|| panic!("no allowance {scope}"))
            .caps
    };
    assert_eq!(caps("run:console-park"), caps("run:cli-park"));
    bare.wait_for(&format!(
        "atomic: the console's operator released park {console_park} by local:{OPERATOR} (console-6)"
    ));
    assert_eq!(caps("run:console-park").tokens, 5000);
    let went_on: String = runtime
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(30), store.result("console-park")).await
        })
        .expect("the run went on within 30 seconds")
        .expect("its result");
    assert_eq!(went_on, "released");

    // What takes no decision is refused before anything is decided.
    let (status, refused) = post(
        &decide,
        serde_json::json!({"command_id": "x", "proposal": proposal, "extra": 1}),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["kind"], "console.bad_request");
    let (status, refused) = post(
        "/api/v0/gates/nothing:here/approve",
        serde_json::json!({"command_id": "x", "proposal": proposal}),
    );
    assert_eq!(status, 404, "{refused}");
    let (status, refused) = post(
        &release,
        serde_json::json!({"command_id": "x", "tokens": 1, "raise": "all"}),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["error"]["kind"], "console.bad_request");
    // Nothing past what a decision takes is read.
    let big = "x".repeat(200 * 1024);
    let response = browser.post_json(
        &decide,
        &headers,
        &serde_json::json!({"command_id": "y", "proposal": proposal, "comment": big}),
    );
    assert_eq!(
        response.status,
        413,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    bare.stop();
    drop(lock);
    runtime.block_on(async {
        let _ = store.shutdown(Duration::from_secs(5)).await;
    });
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
#[test]
fn the_console_shows_decisions_unavailable_where_credentials_are_not_kept() {
    let dir = scratch("no-decide");
    let project = dir.join("project");
    let (serve, browser) = serving_with_a_session(as_operator(command(
        &dir,
        &project,
        &["serve", "--console-addr", "127.0.0.1:0"],
    )));
    let (status, _, session) = api_get(&browser, "/api/v0/session");
    assert_eq!(status, 200);
    assert_eq!(session["decisions"]["available"], false, "{session}");
    assert!(
        session["decisions"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("operator credentials are kept only on Linux and macOS")),
        "{session}"
    );
    let page = browser.own_page();
    let headers: Vec<(&str, &str)> = page.iter().map(|(n, v)| (*n, v.as_str())).collect();
    let refused = browser.post_json(
        "/api/v0/gates/run:ship/approve",
        &headers,
        &serde_json::json!({"command_id": "x", "proposal": "sha256:0"}),
    );
    assert_eq!(refused.status, 403);
    assert_eq!(error_kind(&refused), "console.decisions_unavailable");
    serve.stop();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_console_without_an_enrolled_operator_decides_nothing() {
    let dir = scratch("unenrolled");
    let project = dir.join("project");
    let (serve, browser) = serving_with_a_session(as_operator(command(
        &dir,
        &project,
        &["serve", "--console-addr", "127.0.0.1:0"],
    )));
    let (status, _, session) = api_get(&browser, "/api/v0/session");
    assert_eq!(status, 200);
    assert_eq!(session["decisions"]["available"], false, "{session}");
    assert!(
        session["decisions"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("has no operator credential here; run atomic gates enroll")),
        "{session}"
    );
    let page = browser.own_page();
    let headers: Vec<(&str, &str)> = page.iter().map(|(n, v)| (*n, v.as_str())).collect();
    for path in [
        "/api/v0/gates/run:ship/approve",
        "/api/v0/parks/run:1/release",
    ] {
        let refused = browser.post_json(
            path,
            &headers,
            &serde_json::json!({"command_id": "x", "proposal": "sha256:0"}),
        );
        assert_eq!(refused.status, 403, "{path}");
        assert_eq!(
            error_kind(&refused),
            "console.decisions_unavailable",
            "{path}"
        );
    }
    serve.stop();
}

/// One lite atom, the catalog's classify-note, and a one-step workflow over
/// it, in `project`.
fn write_definitions(project: &Path) {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/01-classify/atoms");
    std::fs::create_dir_all(project.join("atoms")).expect("atoms");
    std::fs::create_dir_all(project.join("workflows")).expect("workflows");
    for name in [
        "classify-note.atom.astro",
        "classify-note.input.schema.yaml",
        "classify-note.output.schema.yaml",
    ] {
        std::fs::copy(example.join(name), project.join("atoms").join(name))
            .expect("an example file");
    }
    // An exec atom that sets a variable: the listing names it, never its value.
    for role in ["input", "output"] {
        std::fs::copy(
            example.join(format!("classify-note.{role}.schema.yaml")),
            project.join(format!("atoms/send-note.{role}.schema.yaml")),
        )
        .expect("a schema");
    }
    std::fs::write(
        project.join("atoms/send-note.atom.astro"),
        format!(
            "---\nexport const config = {{ description: 'Send the note.', kind: 'exec', exec: \
             {{ command: ['python3', 'tools/send.py', '--token', '{COMMAND_TOKEN}'] }}, env: \
             {{ NOTE_TOKEN: '{DEFINED_VALUE}' }} }};\n---\n"
        ),
    )
    .expect("an exec atom");
    // A step that passes a URL with a password in it, as written.
    std::fs::write(
        project.join("workflows/triage.workflow.yaml"),
        format!(
            "atomic: 1\ninput:\n  $ref: ../atoms/classify-note.input.schema.yaml\noutput:\n  $ref: \
             ../atoms/classify-note.output.schema.yaml\nsteps:\n  classify:\n    atom: classify-note\n    \
             with:\n      text: \"input.text + ' https://bot:{STEP_PASSWORD}@notes.example.test/'\"\n\
             returns: steps.classify.output\n"
        ),
    )
    .expect("a workflow");
}

/// The value `send-note` sets `NOTE_TOKEN` to, which no listing shows.
const DEFINED_VALUE: &str = "value-set-in-the-atom-file";

/// A token `send-note`'s command passes as an argument, which every listing
/// redacts.
const COMMAND_TOKEN: &str = concat!("ghp_", "definitionscommandtoken0123456789ab");

/// The password in a URL the `triage` workflow's step passes, which every
/// listing redacts.
const STEP_PASSWORD: &str = "definitionssteppassword";

/// Every file under `dir`, with what it holds.
fn tree(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut todo = vec![dir.to_owned()];
    while let Some(at) = todo.pop() {
        for entry in std::fs::read_dir(&at).expect("a directory").flatten() {
            let path = entry.path();
            if entry.file_type().expect("a kind").is_dir() {
                todo.push(path);
            } else {
                out.insert(path.clone(), std::fs::read(&path).expect("a file"));
            }
        }
    }
    out
}

#[test]
fn definitions_lists_the_projects_atoms_and_workflows_and_writes_nothing() {
    let dir = scratch("definitions");
    let project = dir.join("project");
    write_definitions(&project);
    let before = tree(&project);
    let out = finished(command(&dir, &project, &["--json", "definitions"]));
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        tree(&project),
        before,
        "atomic definitions wrote to the project"
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
    let atom = &doc["atoms"][0];
    assert_eq!(atom["name"], "classify-note", "{doc}");
    assert_eq!(atom["file"], "atoms/classify-note.atom.astro", "{doc}");
    assert_eq!(
        atom["description"],
        "Classify one team-curated engineering note."
    );
    assert!(
        atom["input"].as_str().is_some_and(|id| !id.is_empty()),
        "{doc}"
    );
    assert_eq!(atom["permissions"]["env"], serde_json::json!([]), "{doc}");
    let exec = &doc["atoms"][1];
    assert_eq!(exec["name"], "send-note", "{doc}");
    assert_eq!(exec["kind"], "exec", "{doc}");
    let argv = exec["permissions"]["command"]
        .as_array()
        .expect("a command");
    assert_eq!(argv.len(), 4, "{doc}");
    assert_eq!(
        argv[..3],
        [
            serde_json::json!("python3"),
            serde_json::json!("tools/send.py"),
            serde_json::json!("--token")
        ],
        "{doc}"
    );
    assert_eq!(
        exec["permissions"]["env"],
        serde_json::json!(["NOTE_TOKEN"]),
        "{doc}"
    );
    let plain = finished(command(&dir, &project, &["definitions"]));
    assert!(plain.status.success(), "{}", text(&plain));
    for (what, shown) in [
        ("--json", String::from_utf8_lossy(&out.stdout)),
        ("plain", String::from_utf8_lossy(&plain.stdout)),
    ] {
        assert!(
            !shown.contains(DEFINED_VALUE),
            "{what}: a variable's value was listed: {shown}"
        );
        for secret in [COMMAND_TOKEN, STEP_PASSWORD] {
            assert!(
                !shown.contains(secret),
                "{what}: {secret} was listed: {shown}"
            );
        }
    }
    let workflow = &doc["workflows"][0];
    assert_eq!(workflow["name"], "triage", "{doc}");
    assert_eq!(workflow["file"], "workflows/triage.workflow.yaml", "{doc}");
    assert_eq!(workflow["steps"][0]["id"], "classify", "{doc}");
    assert_eq!(
        workflow["steps"][0]["definition"]["atom"], "classify-note",
        "{doc}"
    );
    // `atomic check` on the same project writes its editor declarations;
    // `definitions` did not.
    assert!(!project.join(".atomic/types").exists());
}

/// The variables that tell [`resumed_run_child`] where the store is and
/// what to do there.
const CHILD_STORE: &str = "ATOMIC_TEST_CONSOLE_CHILD_STORE";

/// The run a process is killed in, and its first step's model call, as
/// atomic's meter names a call: `<run>:<step position>:<call>`.
const RESUMED: &str = "console-resumed";

/// A workflow of two steps, each execution of it recorded as atomic's own
/// workflows record theirs; the first step makes one metered model call,
/// which a replay of its checkpoint does not make again.
fn resumed_workflow(rt: &mut atomic_durable::Durare) {
    use atomic_durable::usage::{Caps, Charge, Request, Scope, Settlement};
    use atomic_durable::{DurableRuntime, DurareContext, WorkflowContext};
    let ledger = rt.ledger();
    rt.register("resumed", move |ctx: DurareContext, (): ()| {
        let ledger = ledger.clone();
        async move {
            // As atomic's own workflows do, each execution says it began.
            atomic_durable::history::begin(&ctx).await?;
            let one: i64 = ctx
                .step("one", move |_| async move {
                    let bound = Charge {
                        tokens: 100,
                        millis: 1000,
                        micro_usd: 0,
                    };
                    let admitted = ledger
                        .admit(Request {
                            id: format!("{RESUMED}:0:0"),
                            run: RESUMED.into(),
                            model: "fixture-model".into(),
                            chain: vec![Scope::run(
                                RESUMED,
                                Caps {
                                    tokens: 1000,
                                    millis: 600_000,
                                    micro_usd: None,
                                },
                            )],
                            reserve: bound,
                            maximum: bound,
                            turn: false,
                            longest: None,
                        })
                        .await
                        .map_err(|e| atomic_durable::DurableError::Failed(e.to_string()))?;
                    let atomic_durable::usage::Admission::Admitted {
                        request, attempt, ..
                    } = admitted
                    else {
                        panic!("the call was refused: {admitted:?}");
                    };
                    ledger
                        .settle(
                            &request,
                            attempt,
                            Settlement::Reported {
                                input_tokens: 12,
                                output_tokens: 5,
                                millis: 3,
                                micro_usd: 0,
                            },
                        )
                        .await
                        .map_err(|e| atomic_durable::DurableError::Failed(e.to_string()))?;
                    Ok(1)
                })
                .await?;
            let two: i64 = ctx.step("two", |_| async { Ok(2) }).await?;
            Ok(serde_json::json!([one, two]))
        }
    });
}

/// Not a test on its own: a process [`a_killed_and_resumed_run_shows_in_the_console_as_runs_show_prints_it`]
/// starts the run in and kills at a failpoint.
#[test]
#[ignore = "run by a console test in a child process"]
fn resumed_run_child() {
    let Ok(store) = std::env::var(CHILD_STORE) else {
        return;
    };
    atomic_core::testing::on_codex_runtime(async move {
        use atomic_durable::{DurableRuntime, Durare};
        let mut rt = Durare::sqlite(Path::new(&store)).await.expect("the store");
        resumed_workflow(&mut rt);
        rt.launch().await.expect("launched");
        rt.start("resumed", RESUMED, ()).await.expect("started");
        let _: serde_json::Value = rt.result(RESUMED).await.expect("its result");
        panic!("the failpoint did not kill this process");
    });
}

// The console is opened from a terminal, which only Unix gives here.
#[cfg(unix)]
#[test]
fn a_killed_and_resumed_run_shows_in_the_console_as_runs_show_prints_it() {
    let dir = scratch("resumed");
    let project = dir.join("project");
    let private = private_dir(&dir, &project);
    std::fs::create_dir_all(&private).expect("the private state");
    let database = private.join("atomic.db");
    // A process that runs the first step, checkpoints it and is killed.
    let killed = Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", "resumed_run_child", "--ignored", "--nocapture"])
        .env(CHILD_STORE, &database)
        .env("ATOMIC_FAILPOINT", "checkpoint:after:one")
        .stdin(Stdio::null())
        .output()
        .expect("the child");
    assert!(
        !killed.status.success(),
        "the child was not killed: {}",
        String::from_utf8_lossy(&killed.stderr)
    );
    // Another process recovers it: the first step from its checkpoint, the
    // second run anew.
    let state_id = private
        .file_name()
        .expect("a project id")
        .to_string_lossy()
        .into_owned();
    let store = database.clone();
    atomic_core::testing::on_codex_runtime(async move {
        use atomic_durable::{DurableRuntime, Durare};
        let database = store;
        let mut rt = Durare::sqlite(&database).await.expect("the store");
        resumed_workflow(&mut rt);
        rt.launch().await.expect("launched");
        rt.recover().await.expect("recovered");
        let done: serde_json::Value = rt.result(RESUMED).await.expect("its result");
        assert_eq!(done, serde_json::json!([1, 2]));
        rt.shutdown(Duration::from_secs(5)).await.expect("stopped");
        // This project's store takes in the runs recorded for no project,
        // as atomic's own first open does.
        Durare::open(
            &atomic_durable::Database::Sqlite(database.clone()),
            None,
            atomic_app::pipeline::LAYOUT_VERSION,
            &format!("notes/{state_id}"),
        )
        .await
        .expect("this project's store");
    });
    let printed = finished(command(
        &dir,
        &project,
        &["--json", "runs", "show", RESUMED],
    ));
    assert!(printed.status.success(), "{}", text(&printed));
    let printed: serde_json::Value = serde_json::from_slice(&printed.stdout).expect("JSON");

    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(private.join("runtime.lock"))
        .expect("the lock file");
    lock.try_lock().expect("the execution lock");
    let mut bare = Running::on_a_terminal(command(&dir, &project, &[]));
    let addr = bare.console("serving the console only, without executing runs, at http://");
    let (_, link) = wait_for_link(&mut bare, "atomic: open the console with http://");
    let browser = Browser::open(addr, &link);
    let (status, _, shown) = api_get(&browser, &format!("/api/v0/runs/{RESUMED}"));
    assert_eq!(status, 200, "{shown}");
    assert_eq!(shown, printed, "the console and atomic runs show --json");
    bare.stop();
    drop(lock);

    // What they both show: two executions, the first step from the killed
    // one's checkpoint and the second from the resume, and the first step's
    // call, made once.
    let attempts = shown["attempts"].as_array().expect("executions");
    assert_eq!(attempts.len(), 2, "{shown}");
    assert_eq!(attempts[0]["ran"], 1, "{shown}");
    assert_eq!(attempts[1]["replayed"], 1, "{shown}");
    assert_eq!(attempts[1]["ran"], 1, "{shown}");
    let steps: Vec<(&str, i64)> = shown["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .map(|s| {
            (
                s["name"].as_str().expect("a name"),
                s["attempt"].as_i64().expect("an execution"),
            )
        })
        .collect();
    assert_eq!(steps, [("one", 1), ("two", 2)], "{shown}");
    assert_eq!(
        shown["steps"][0]["usage"],
        serde_json::json!({"calls": 1, "input_tokens": 12, "output_tokens": 5, "micro_usd": 0}),
        "{shown}"
    );
    assert_eq!(shown["usage"], shown["steps"][0]["usage"], "{shown}");
    assert_eq!(shown["steps"][1]["usage"]["calls"], 0, "{shown}");
}

/// The local resources a rendered page or emitted module names.
fn named_paths(text: &str, kind: &str) -> Vec<String> {
    if kind == "js" {
        return text
            .lines()
            .filter_map(|line| line.trim().strip_prefix("import "))
            .filter_map(|import| {
                let specifier = import
                    .rsplit_once(" from ")
                    .map_or(import, |(_, last)| last);
                let specifier = specifier.trim();
                let quote = specifier.chars().next()?;
                matches!(quote, '\'' | '"').then(|| {
                    specifier[1..]
                        .split(quote)
                        .next()
                        .unwrap_or_default()
                        .to_owned()
                })
            })
            .collect();
    }
    let names: &[&str] = if kind == "css" {
        &["url("]
    } else {
        &["src=\"", "href=\""]
    };
    names
        .iter()
        .flat_map(|name| {
            text.split(name).skip(1).filter_map(|after| {
                let after = after.trim_start_matches(['\'', '"']);
                let target = after.split(['"', ')', '\'', '#', '?']).next()?;
                (!target.is_empty()).then(|| target.to_owned())
            })
        })
        .collect()
}

/// The pages rendered by the embedded worker and every module they load
/// come from the binary, under its same-origin policy.
#[test]
fn every_console_page_and_what_it_loads_comes_from_the_binary() {
    let dir = scratch("pages");
    let mut serve = Running::start(command(
        &dir,
        &dir.join("project"),
        &["serve", "--console-addr", "127.0.0.1:0"],
    ));
    let addr = serve.console("atomic serve: console at http://");
    serve.wait_for("serving until stopped");

    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../assets/console-manifest.json"))
            .expect("the console's manifest");
    let built = manifest["assets"].as_object().expect("the packaged files");
    let routes: Vec<String> =
        serde_json::from_str(include_str!("../assets/console/server/routes.json"))
            .expect("the console's routes");
    assert_eq!(routes.len(), 10);
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/console");
    let jsx = "/modules/vendor/react/jsx-runtime";
    let mut served = routes
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    served.extend(
        built
            .keys()
            .filter(|name| !name.starts_with("server/"))
            .map(|name| format!("/{name}")),
    );
    served.insert(jsx.to_owned());
    let mut named_by: std::collections::BTreeMap<&str, usize> = Default::default();

    for path in &served {
        let response = get(addr, path);
        assert_eq!(
            response.status,
            200,
            "{path}: {}",
            String::from_utf8_lossy(&response.body)
        );
        assert_secure(&response, path);
        let kind = if routes.contains(path) {
            let html = String::from_utf8_lossy(&response.body);
            assert!(html.contains(&format!("data-route=\"{path}\"")), "{path}");
            assert!(html.contains("Reading the project"), "{path}");
            assert!(html.contains("src=\"/modules/client.tsx\""), "{path}");
            assert!(
                !html.contains("<script>") && !html.contains(" style=") && !html.contains("<style"),
                "{path}"
            );
            "html"
        } else if path.starts_with("/modules/") {
            assert_eq!(
                response.header("content-type"),
                "text/javascript; charset=utf-8"
            );
            if path == "/modules/client.tsx" {
                let js = String::from_utf8_lossy(&response.body);
                assert!(js.contains(jsx) && js.contains("hydrateRoot"), "{js}");
                assert!(!js.contains("<App"), "{js}");
            }
            "js"
        } else {
            let on_disk =
                std::fs::read(root.join(path.trim_start_matches('/'))).expect("an embedded asset");
            assert!(
                response.body == on_disk,
                "{path} differs from the packaged asset"
            );
            path.rsplit('.').next().unwrap_or("")
        };
        if matches!(kind, "html" | "css" | "js") {
            let names = named_paths(&String::from_utf8_lossy(&response.body), kind);
            *named_by.entry(kind).or_default() += names.len();
            let base = url::Url::parse(&format!("http://{addr}{path}")).expect("a local asset");
            for named in names {
                let target = base
                    .join(&named)
                    .unwrap_or_else(|_| panic!("{path} names {named}"));
                assert_eq!(target.origin(), base.origin(), "{path} names {named}");
                assert!(
                    served.contains(target.path()),
                    "{path} names {named}, which atomic does not serve"
                );
            }
        }
    }
    for name in built.keys().filter(|name| name.starts_with("server/")) {
        assert_eq!(get(addr, &format!("/{name}")).status, 404, "{name}");
    }
    for kind in ["html", "css", "js"] {
        assert!(named_by.get(kind).is_some_and(|n| *n > 0), "{named_by:?}");
    }
    serve.stop();
}

#[cfg(unix)]
#[test]
fn the_console_shows_only_the_projects_committed_renderer_records() {
    use atomic_durable::renderer_journal::APPEND_OPERATION;
    use atomic_durable::{Database, DurableRuntime, Durare, DurareContext, Param, WorkflowContext};
    use atomic_graph::sqlite::SqliteStore;
    use atomic_graph::store::{Actor, Draft, GraphStore};
    use serde_json::{Value, json};

    const RUN: &str = "fix-ci-run";
    const FOREIGN: &str = "other-project-run";
    const ITEM: &str = "fix-ci-bead";
    const PRIVATE: &str = "test-secret-raw-payload";

    async fn recorded(ctx: DurareContext, _: ()) -> Result<Value, atomic_durable::DurableError> {
        let run = ctx.workflow_id().to_owned();
        let turn = json!({
            "journal": run, "seq": 1, "epoch": 1, "kind": "turn",
            "key": [{"name":run},{"name":"repair"},{"name":"$turn","id":"1"}],
            "payload": {"status":"completed","threadId":"thread-1","turnId":"turn-1","output":PRIVATE,
                "usage":{"inputTokens":901,"outputTokens":60}}
        });
        let first = turn.clone();
        let id = run.clone();
        ctx.transaction(APPEND_OPERATION, move |mut tx| {
            let (id, first) = (id.clone(), first.clone());
            Box::pin(async move {
                tx.execute("INSERT INTO atomic_renderer_journal_heads (run_id,item_id,head) VALUES (?,?,1)",
                    &[Param::Text(id), Param::Text(ITEM.into())]).await?;
                Ok(json!({"entries":[{"entry":first,"existing":false}]}))
            })
        }).await?;
        ctx.transaction(APPEND_OPERATION, move |mut tx| {
            let (run, turn) = (run.clone(), turn.clone());
            Box::pin(async move {
                tx.execute("UPDATE atomic_renderer_journal_heads SET head=3 WHERE run_id=?",
                    &[Param::Text(run.clone())]).await?;
                Ok(json!({"entries":[
                    {"entry":turn,"existing":true},
                    {"entry":{"journal":run,"seq":2,"epoch":2,"kind":"ask",
                        "key":[{"name":run},{"name":"review"}],"payload":{"question":PRIVATE,
                            "gateId":"an-unrelated-gate"}},"existing":false},
                    {"entry":{"journal":run,"seq":3,"epoch":2,"kind":"state",
                        "key":[{"name":run},{"name":"state"}],"payload":{"value":PRIVATE}},"existing":false}
                ]}))
            })
        }).await?;
        Ok(json!({"raw": PRIVATE}))
    }

    let dir = scratch("renderer-console");
    let project = dir.join("project");
    let private = private_dir(&dir, &project);
    std::fs::create_dir_all(&private).expect("the private state");
    let path = private.join("atomic.db");
    let owner = format!(
        "notes/{}",
        private.file_name().expect("project id").display()
    );
    let runtime = tokio::runtime::Runtime::new().expect("a test runtime");
    let (owned, foreign) = runtime.block_on(async {
        let graph = SqliteStore::open(&path, std::time::SystemTime::now).expect("the work graph");
        graph
            .create_item(
                Actor::agent("fixture"),
                "create".into(),
                Draft::new(ITEM, "Fix CI"),
            )
            .await
            .expect("a work item");
        let database = Database::Sqlite(path);
        async fn seed(database: &Database, project: &str, run: &str) -> Durare {
            let mut store = Durare::open(
                database,
                Some(run),
                atomic_durable::runtime::DEFAULT_VERSION,
                project,
            )
            .await
            .expect("the durable store");
            store.register("renderer-fixture", recorded);
            store.launch().await.expect("the fixture runtime");
            store
                .start("renderer-fixture", run, ())
                .await
                .expect("a renderer run");
            let result = store
                .result::<Value>(run)
                .await
                .expect("the committed journal");
            assert_eq!(result["raw"], PRIVATE);
            store
        }
        let owned = seed(&database, &owner, RUN).await;
        let foreign = seed(&database, "another/project", FOREIGN).await;
        (owned, foreign)
    });
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(private.join("runtime.lock"))
        .expect("the lock file");
    lock.try_lock().expect("the execution lock");
    let mut bare = Running::on_a_terminal(command(&dir, &project, &[]));
    let addr = bare.console("serving the console only, without executing runs, at http://");
    let (_, link) = wait_for_link(&mut bare, "atomic: open the console with http://");
    let browser = Browser::open(addr, &link);
    let (status, _, doc) = api_get(&browser, &format!("/api/v0/runs/{RUN}"));
    assert_eq!(status, 200, "{doc}");
    assert_eq!(doc["renderer"]["work_item"], ITEM);
    assert_eq!(doc["renderer"]["through"], 3);
    assert_eq!(doc["renderer"]["claim_changes"], 1);
    let events = doc["renderer"]["events"]
        .as_array()
        .expect("the journal events");
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["sequence"], 1);
    assert_eq!(events[0]["epoch"], 1);
    assert_eq!(events[0]["turn"], "turn-1");
    assert_eq!(events[0]["input_tokens"], 901);
    assert_eq!(events[1]["epoch"], 2);
    assert_eq!(events[1]["kind"], "ask");
    assert_eq!(events[1]["gate"], Value::Null);
    assert_eq!(doc["renderer"]["pending"], json!([events[1]]));
    assert!(!doc.to_string().contains(PRIVATE), "{doc}");
    assert_eq!(doc.get("steps"), None);
    let (ok, cli) = cli_json(&dir, &project, &["runs", "show", RUN]);
    assert!(ok, "{cli}");
    assert_eq!(cli, doc);

    let (status, _, linked) = api_get(
        &browser,
        &format!("/api/v0/graph/items/{ITEM}/renderer-runs"),
    );
    assert_eq!(status, 200, "{linked}");
    assert_eq!(linked, json!([RUN]));
    let (status, _, hidden) = api_get(&browser, &format!("/api/v0/runs/{FOREIGN}"));
    assert_eq!(status, 404, "{hidden}");
    bare.stop();
    drop((owned, foreign));
}
