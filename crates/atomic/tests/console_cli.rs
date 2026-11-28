// SPDX-License-Identifier: Apache-2.0

//! The local console at the CLI boundary: the `atomic` binary started in a
//! fixture project, asked over plain HTTP.
//!
//! - `atomic serve` serves the embedded console on loopback, `/` and its
//!   assets, each with the security headers; `/api/v0` answers 404 until the
//!   read API is built;
//! - a request addressed to another host (DNS rebinding), or with no `Host`,
//!   is refused, and so is any method but `GET` and `HEAD`;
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
        let mut out = child.stdout.take().expect("stdout");
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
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
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("timeout");
    let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    for host in hosts {
        head.push_str(&format!("Host: {host}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).expect("send");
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

/// Every response of the console carries the security headers.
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
    assert_eq!(response.header("cache-control"), "no-cache", "{what}");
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
    assert!(html.contains("Sample data"), "{html}");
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

    for missing in [
        "/nothing/",
        "/fleet/",
        "/../Cargo.toml",
        "/runs//",
        "/api/v0/runs",
    ] {
        let response = get(addr, missing);
        assert_eq!(response.status, 404, "{missing}");
        assert_secure(&response, missing);
    }
    assert_eq!(
        String::from_utf8_lossy(&get(addr, "/api/v0/runs").body),
        "no such API endpoint\n"
    );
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
    for method in ["POST", "PUT", "DELETE"] {
        let response = request(addr, method, "/", &[&addr.to_string()]);
        assert_eq!(response.status, 405, "{method}");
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
    assert_eq!(
        ended.said.last().map(String::as_str),
        Some(
            format!(
                "atomic: another atomic process is executing this project's runs: pid {} \
                 (atomic serve); it serves this project's console at http://{default}/",
                holder.child.id()
            )
            .as_str()
        ),
        "{}",
        ended.said.join("\n")
    );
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
