// SPDX-License-Identifier: Apache-2.0

//! On macOS a confined exec command reaches only the hosts it is given,
//! through a bridge atomic runs for it in front of the proxy, on the local
//! backend and through a runner process. Two HTTP servers run on this
//! machine, one on 127.0.0.1 and one on ::1: the command is given the
//! first, so it fetches from it and is refused the other, and it can open
//! no connection of its own, to either, nor a Unix socket. It holds no
//! proxy token. While it runs, a connection to its bridge from this test,
//! a process outside the command's process group, is closed unanswered.
//!
//! Needs macOS's Seatbelt, so it runs with the `sandbox-tests` feature;
//! with the feature on, a sandbox that cannot start fails the test.

#![cfg(all(target_os = "macos", feature = "sandbox-tests"))]

mod support;

use atomic_core::codex::{CodexPaths, ExecSandbox, StateGuard};
use atomic_exec::{Command, ExecutionBackend, LocalBackend};
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What the command tries, each reported as what it got or the error. It
/// first writes its proxy variable to `proxy` and waits, a minute at most,
/// for `go` to appear, while the test tries the bridge itself.
const PROBE: &str = r#"import json, os, socket, subprocess, sys, time, urllib.request
allowed, other, path, proxy_file, go, tls, ca = sys.argv[1:]
def attempt(f):
    try:
        return f()
    except urllib.error.HTTPError as e:
        return 'HTTP ' + str(e.code)
    except Exception as e:
        return type(e).__name__ + ': ' + str(e)
proxy = os.environ.get('HTTP_PROXY')
with open(proxy_file, 'w') as f:
    f.write(proxy or '')
until = time.time() + 60
while proxy and not os.path.exists(go) and time.time() < until:
    time.sleep(0.05)
opener = urllib.request.build_opener(urllib.request.ProxyHandler({'http': proxy} if proxy else {}))
def fetch(url):
    return lambda: opener.open(url, timeout=10).read().decode()
def direct(host, port):
    def connect():
        family = socket.AF_INET6 if ':' in host else socket.AF_INET
        s = socket.socket(family, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect((host, int(port)))
        s.close()
        return 'connected'
    return connect
def unix():
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(path)
    return 'connected'
def bridge_v6():
    # The bridge's port on ::1, which the policy's `localhost` also allows.
    port = int(proxy.rsplit(':', 1)[1])
    s = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
    s.settimeout(10)
    s.connect(('::1', port))
    # The listener closes the connection with the request unread, which
    # macOS answers with a reset, before or after the request is sent: no
    # byte back, a reset or an empty read, is nothing passed.
    try:
        s.sendall(('GET http://' + allowed + '/ HTTP/1.1\r\nHost: x\r\n\r\n').encode())
        got = s.recv(4096)
    except (ConnectionResetError, BrokenPipeError):
        got = b''
    return 'nothing' if got == b'' else 'got ' + got.decode(errors='replace')
def https():
    # TLS verified against the test's CA by the system's curl, through the
    # proxy with CONNECT.
    out = subprocess.run(['/usr/bin/curl', '-sS', '--max-time', '20', '--proxy', proxy or '',
                          '--cacert', ca, 'https://' + tls + '/'],
                         capture_output=True, timeout=30)
    if out.returncode != 0:
        return 'curl ' + str(out.returncode) + ': ' + out.stderr.decode(errors='replace').strip()
    return out.stdout.decode()
host, port = allowed.rsplit(':', 1)
ohost, oport = other.rsplit(':', 1)
json.dump({
    'proxied': proxy is not None,
    'proxy': proxy or '',
    'token': 'CODEX_NETWORK_PROXY_ATTRIBUTION' in os.environ,
    'allowed': attempt(fetch('http://' + allowed + '/')),
    'other': attempt(fetch('http://' + other + '/')),
    'direct_allowed': attempt(direct(host, port)),
    'direct_other': attempt(direct(ohost.strip('[]'), oport)),
    'unix': attempt(unix),
    'bridge_v6': attempt(bridge_v6) if proxy else '',
    'https': attempt(https),
}, sys.stdout)
"#;

/// An HTTP server on `addr` that answers every request with `body`, and
/// the address it listens on, as a URL's authority.
fn serve(addr: &str, body: &'static str) -> String {
    let listener = std::net::TcpListener::bind(addr).expect("listener");
    let local = listener.local_addr().expect("address");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    match local {
        std::net::SocketAddr::V4(v4) => v4.to_string(),
        std::net::SocketAddr::V6(v6) => format!("[{}]:{}", v6.ip(), v6.port()),
    }
}

/// A TLS server, outside any sandbox, on 127.0.0.1 with a certificate for
/// that address that the test's own CA, at `ca`, signs, answering every
/// request with `body`; and where it listens. The certificate is
/// self-signed, so it is its own CA.
fn serve_tls(dir: &Path, body: &str) -> (std::process::Child, String, PathBuf) {
    let (key, ca) = (dir.join("tls-key.pem"), dir.join("tls-ca.pem"));
    let made = std::process::Command::new("/usr/bin/openssl")
        .args([
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
        ])
        .args([
            "-subj",
            "/CN=127.0.0.1",
            "-addext",
            "subjectAltName=IP:127.0.0.1",
        ])
        .arg("-keyout")
        .arg(&key)
        .arg("-out")
        .arg(&ca)
        .output()
        .expect("openssl");
    assert!(
        made.status.success(),
        "make the test's certificate: {}",
        String::from_utf8_lossy(&made.stderr)
    );
    let server = format!(
        "import socket, ssl, sys\n\
         ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)\n\
         ctx.load_cert_chain(sys.argv[1], sys.argv[2])\n\
         s = socket.socket()\n\
         s.bind(('127.0.0.1', 0))\n\
         s.listen(8)\n\
         print(s.getsockname()[1], flush=True)\n\
         body = b'{body}'\n\
         while True:\n\
         \x20   c, _ = s.accept()\n\
         \x20   try:\n\
         \x20       t = ctx.wrap_socket(c, server_side=True)\n\
         \x20       t.recv(4096)\n\
         \x20       t.sendall(b'HTTP/1.1 200 OK\\r\\nContent-Length: %d\\r\\nConnection: close\\r\\n\\r\\n' % len(body) + body)\n\
         \x20       t.close()\n\
         \x20   except Exception:\n\
         \x20       c.close()\n"
    );
    let mut child = std::process::Command::new("python3")
        .args(["-c", &server])
        .arg(&ca)
        .arg(&key)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("python3");
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(child.stdout.take().expect("stdout")),
        &mut line,
    )
    .expect("the TLS server's port");
    let port: u16 = line.trim().parse().expect("a port");
    (child, format!("127.0.0.1:{port}"), ca)
}

/// What a request for `url` sent to the bridge at `bridge` by this test,
/// outside the command's process group, gets: the bytes before the bridge
/// closed the connection.
fn from_outside(bridge: &str, url: &str) -> Vec<u8> {
    let mut stream = std::net::TcpStream::connect(bridge).expect("the bridge listens");
    write!(stream, "GET {url} HTTP/1.1\r\nHost: x\r\n\r\n").expect("send");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("timeout");
    let mut got = Vec::new();
    let _ = stream.read_to_end(&mut got);
    got
}

#[test]
fn a_confined_command_reaches_only_its_hosts_through_a_bridge_of_its_own() {
    support::require_sandbox();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("atomic-exec-network-macos-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("project")).expect("project");
    let dir = std::fs::canonicalize(dir).expect("canonical");
    let paths = CodexPaths::with_helpers(
        PathBuf::from(env!("CARGO_BIN_EXE_atomic")),
        PathBuf::from("/nonexistent/codex-linux-sandbox"),
    );
    // The proxy reaches 127.0.0.1 because this test says so: atomic's policy
    // refuses any address.
    let sandbox = ExecSandbox::new(&paths, StateGuard::NoProjectState, dir.join("codex"))
        .expect("confinement")
        .reaching_loopback_for_tests(vec!["127.0.0.1".into()]);
    let local = LocalBackend::in_dir(dir.join("scratch")).confined(Arc::new(sandbox));
    local.connect().expect("connects");
    let workspace = local
        .open(&atomic_exec::Open {
            label: "network".into(),
            source: Some(dir.join("project")),
            ..atomic_exec::Open::default()
        })
        .expect("opens");
    let backends: [(&str, Arc<dyn ExecutionBackend>); 2] = [
        ("the local backend", Arc::new(local.clone())),
        (
            "a runner process",
            Arc::new(atomic_exec::runner::ProcessRunner {
                workspaces: local.clone(),
                ..atomic_exec::runner::ProcessRunner::atomic(PathBuf::from(env!(
                    "CARGO_BIN_EXE_atomic"
                )))
            }),
        ),
    ];

    let allowed = serve("127.0.0.1:0", "from the allowed server");
    let other = serve("[::1]:0", "from the other server");
    // A Unix socket a confined command must not reach. It answers outside
    // the sandbox, so the refusal the command meets is the sandbox's.
    let socket = dir.join("bus.sock");
    let _bus = std::os::unix::net::UnixListener::bind(&socket).expect("unix socket");
    let _reached = std::os::unix::net::UnixStream::connect(&socket).expect("the socket answers");
    let allowed_host = allowed.split(':').next().expect("host").to_owned();

    let scratch = dir.join("cwd");
    std::fs::create_dir_all(&scratch).expect("cwd");
    let (mut tls_server, tls, ca) = serve_tls(&scratch, "from the tls server");
    let (proxy_file, go) = (scratch.join("proxy"), scratch.join("go"));
    let command = |network: Vec<String>| -> Command {
        Command {
            program: "python3".into(),
            args: vec![
                "-c".into(),
                PROBE.into(),
                allowed.clone(),
                other.clone(),
                socket.display().to_string(),
                proxy_file.display().to_string(),
                go.display().to_string(),
                tls.clone(),
                ca.display().to_string(),
            ],
            cwd: scratch.clone(),
            env: vec![
                ("HOME".into(), scratch.display().to_string()),
                ("PATH".into(), "/usr/bin:/bin".into()),
            ],
            time_limit: Duration::from_secs(120),
            output_limit: 1 << 16,
            writable: vec![scratch.clone()],
            network,
            ..Command::default()
        }
    };
    let parse = |done: atomic_exec::Completed| -> Value {
        assert!(done.success(), "{}", String::from_utf8_lossy(&done.stderr));
        serde_json::from_slice(&done.stdout).unwrap_or_else(|e| {
            panic!(
                "{e}: {}{}",
                String::from_utf8_lossy(&done.stdout),
                String::from_utf8_lossy(&done.stderr)
            )
        })
    };
    let refused = |v: &Value| v.as_str().is_some_and(|s| s.contains("Error"));
    const SOCKET_REFUSED: &str = "PermissionError: [Errno 1] Operation not permitted";

    for (what, backend) in backends {
        let _ = std::fs::remove_file(&proxy_file);
        let _ = std::fs::remove_file(&go);
        let given = std::thread::scope(|scope| {
            let running = scope.spawn(|| backend.run(&command(vec![allowed_host.clone()])));
            // The command names its bridge; this test, outside its group,
            // is refused there, before the command fetches anything.
            let until = Instant::now() + Duration::from_secs(60);
            let proxy = loop {
                if let Ok(proxy) = std::fs::read_to_string(&proxy_file)
                    && !proxy.is_empty()
                {
                    break proxy;
                }
                assert!(
                    Instant::now() < until,
                    "{what}: the command never named its proxy"
                );
                assert!(!running.is_finished(), "{what}: the command ended first");
                std::thread::sleep(Duration::from_millis(50));
            };
            let bridge = proxy
                .strip_prefix("http://")
                .unwrap_or_else(|| panic!("{what}: {proxy}"))
                .to_owned();
            assert_eq!(
                from_outside(&bridge, &format!("http://{allowed}/")),
                Vec::<u8>::new(),
                "{what}: the bridge answered a process outside the command's group"
            );
            std::fs::write(&go, "").expect("go");
            running
                .join()
                .expect("the command's thread")
                .expect("the command runs")
        });
        let given = parse(given);
        assert_eq!(given["proxied"], true, "{what}: {given}");
        assert_eq!(
            given["token"], false,
            "{what}: the command holds a token: {given}"
        );
        assert_eq!(
            given["allowed"], "from the allowed server",
            "{what}: {given}"
        );
        assert_eq!(given["other"], "HTTP 403", "{what}: {given}");
        for probe in ["direct_allowed", "direct_other"] {
            assert!(refused(&given[probe]), "{what}: {probe}: {given}");
        }
        assert_eq!(given["unix"], SOCKET_REFUSED, "{what}: {given}");
        // Its bridge's port on ::1 is held, and passes nothing.
        assert_eq!(given["bridge_v6"], "nothing", "{what}: {given}");
        // TLS verifies with the security server denied.
        assert_eq!(given["https"], "from the tls server", "{what}: {given}");
        // Its bridge is gone with it.
        let bridge = given["proxy"]
            .as_str()
            .and_then(|p| p.strip_prefix("http://"))
            .expect("the bridge")
            .to_owned();
        let until = Instant::now() + Duration::from_secs(5);
        while std::net::TcpStream::connect(&bridge).is_ok() {
            assert!(
                Instant::now() < until,
                "{what}: the command's bridge outlived it"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        // Given none, it has no network at all.
        let none = parse(backend.run(&command(Vec::new())).expect("the command runs"));
        assert_eq!(none["proxied"], false, "{what}: {none}");
        for probe in ["allowed", "other", "direct_allowed", "direct_other"] {
            assert!(refused(&none[probe]), "{what}: {probe}: {none}");
        }
        assert!(
            none["https"]
                .as_str()
                .is_some_and(|s| s.starts_with("curl ")),
            "{what}: {none}"
        );
        assert_eq!(none["unix"], SOCKET_REFUSED, "{what}: {none}");
    }

    // A command naming an address the test did not allow, or any host
    // atomic's policy refuses, does not start.
    for host in ["127.0.0.2", "localhost", "printer.local"] {
        let error = local.run(&command(vec![host.into()])).expect_err("refused");
        assert!(error.to_string().contains("its network"), "{host}: {error}");
    }
    let _ = tls_server.kill();
    let _ = tls_server.wait();
    local.close(&workspace).expect("closes");
    let _ = std::fs::remove_dir_all(&dir);
}
