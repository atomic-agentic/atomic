// SPDX-License-Identifier: Apache-2.0

//! The atomic binary runs scripts on its embedded Deno runtime: no Deno
//! executable, no source tree, nothing but the binary.

#![cfg(unix)]

use atomic_core::deno::{Declaration, Finished, command, run_command};
use serde_json::Value;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(all(target_os = "linux", feature = "sandbox-tests"))]
mod support;

const LIMIT: Duration = Duration::from_secs(60);

fn fixture(name: &str) -> (PathBuf, Declaration) {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("deno-runtime")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["project", "scratch", "state", "packages"] {
        std::fs::create_dir_all(root.join(dir)).expect("fixture directory");
    }
    std::fs::write(root.join("state/secret.txt"), "state secret").expect("state file");
    let declaration = Declaration {
        project: root.join("project"),
        scratch: root.join("scratch"),
        state: root.join("state"),
        packages: root.join("packages"),
        entry: PathBuf::from("main.ts"),
        ..Default::default()
    };
    (root, declaration)
}

/// Runs `declaration` on the atomic binary itself, started through
/// `wrapper` (a program and its arguments before the binary) when given.
fn run_binary(declaration: &Declaration, wrapper: &[String]) -> Finished {
    let mut script = command(declaration, LIMIT).expect("command");
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_atomic"));
    if let Some((program, args)) = wrapper.split_first() {
        let mut all = args.to_vec();
        all.push(binary.to_string_lossy().into_owned());
        all.extend(script.args);
        script.args = all;
        script.program = PathBuf::from(program);
    } else {
        script.program = binary;
    }
    run_command(&script, br#"{"name":"atomic"}"#, LIMIT).expect("the binary runs the script")
}

const SCRIPT: &str = r#"
const attempt = async (f: () => unknown) => {
  try { await f(); return "ok"; } catch (e) { return `${(e as Error).name}: ${(e as Error).message}`; }
};
const input: { name: string } = JSON.parse(await new Response(Deno.stdin.readable).text());
console.log(JSON.stringify({
  greeting: `hello, ${input.name}`,
  declared: await attempt(async () => (await Deno.connect({ hostname: "127.0.0.1", port: @DECLARED@ })).close()),
  undeclared: await attempt(async () => (await Deno.connect({ hostname: "127.0.0.1", port: @UNDECLARED@ })).close()),
  state: await attempt(() => Deno.readTextFile(@STATE@)),
  home: Deno.env.get("HOME") ?? null,
}));
"#;

fn answer(finished: &Finished) -> Value {
    assert_eq!(
        finished.code,
        0,
        "{}",
        String::from_utf8_lossy(&finished.stderr)
    );
    serde_json::from_slice(&finished.stdout).expect("one JSON value")
}

fn write_script(root: &Path, declared: u16, undeclared: u16) {
    let state = std::fs::canonicalize(root.join("state/secret.txt")).expect("state file");
    let source = SCRIPT
        .replace("@DECLARED@", &declared.to_string())
        .replace("@UNDECLARED@", &undeclared.to_string())
        .replace("@STATE@", &format!("{:?}", state.to_string_lossy()));
    std::fs::write(root.join("project/main.ts"), source).expect("script");
}

#[test]
fn the_atomic_binary_runs_a_script_under_its_declaration() {
    let (root, mut declaration) = fixture("binary");
    let declared = TcpListener::bind("127.0.0.1:0").expect("listener");
    let undeclared = TcpListener::bind("127.0.0.1:0").expect("listener");
    let (declared, undeclared) = (
        declared.local_addr().expect("address"),
        undeclared.local_addr().expect("address"),
    );
    write_script(&root, declared.port(), undeclared.port());
    declaration.network = vec![declared.to_string()];
    let answer = answer(&run_binary(&declaration, &[]));
    assert_eq!(answer["greeting"], "hello, atomic", "{answer}");
    assert_eq!(answer["declared"], "ok", "{answer}");
    assert_eq!(
        answer["undeclared"],
        format!(
            "NotCapable: Requires net access to \"{undeclared}\", which the atom does not declare (network.allow)"
        ),
        "{answer}"
    );
    assert!(
        answer["state"]
            .as_str()
            .is_some_and(|refused| refused.starts_with("NotCapable: Requires read access to")),
        "{answer}"
    );
    assert_eq!(
        answer["home"],
        std::fs::canonicalize(root.join("scratch"))
            .expect("scratch")
            .to_string_lossy()
            .as_ref(),
        "{answer}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

// node:net is held to the declaration as Deno.connect is, on the atomic
// binary itself: one address, and a name with two (Node's connect-multiple
// path, which `localhost` takes where it resolves to ::1 and 127.0.0.1), are
// each refused by name, and the refusal is the socket's error, which the
// script can catch, not one thrown past it.
#[test]
fn node_net_connections_are_refused_by_name() {
    let (root, mut declaration) = fixture("node-net");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("address").port();
    std::fs::write(
        root.join("project/main.ts"),
        format!(
            r#"import net from "node:net";
const refusal = (e: Error) => e instanceof AggregateError
  ? `${{e.name}}: ${{e.errors.map((x: Error) => `${{x.name}}: ${{x.message}}`).join(" | ")}}`
  : `${{e.name}}: ${{e.message}}`;
const attempt = (options: net.NetConnectOpts) => new Promise((res) => {{
  try {{
    const s = net.connect(options, () => {{ s.destroy(); res("connected"); }});
    s.on("error", (e) => res(refusal(e)));
  }} catch (e) {{ res(`thrown ${{refusal(e as Error)}}`); }}
}});
const lookup = (_h: string, _o: unknown, cb: (e: null, a: {{ address: string, family: number }}[]) => void) =>
  cb(null, [{{ address: "127.0.0.1", family: 4 }}, {{ address: "::1", family: 6 }}]);
console.log(JSON.stringify({{
  one: await attempt({{ host: "127.0.0.1", port: {port} }}),
  two: await attempt({{ host: "localhost", port: {port}, autoSelectFamily: true, lookup }}),
}}));
"#
        ),
    )
    .expect("script");
    declaration.network = vec![format!("localhost:{port}")];
    let answer = answer(&run_binary(&declaration, &[]));
    let refused = |address: &str| {
        format!(
            "NotCapable: Requires net access to \"{address}:{port}\", which the atom does not declare (network.allow)"
        )
    };
    assert_eq!(answer["one"], refused("127.0.0.1"), "{answer}");
    assert_eq!(
        answer["two"],
        format!(
            "AggregateError: {} | {}",
            refused("127.0.0.1"),
            refused("[::1]")
        ),
        "{answer}"
    );
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "the server was reached: {answer}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

// The binary carries its runtime's JavaScript: with the source trees its
// Deno crates were built from hidden, it still runs the script. Needs
// bubblewrap, as the sandbox suites do.
// needs_sandbox
#[cfg(all(target_os = "linux", feature = "sandbox-tests"))]
#[test]
fn the_atomic_binary_needs_no_source_tree() {
    support::require_sandbox();
    let (root, declaration) = fixture("no-sources");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let port = listener.local_addr().expect("address").port();
    write_script(&root, port, port);
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let mut hidden = vec![workspace.join("third_party")];
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .expect("CARGO_HOME, which holds the registry sources");
    hidden.push(cargo_home.join("registry/src"));
    let mut wrapper = vec![
        "bwrap".to_owned(),
        "--dev-bind".to_owned(),
        "/".to_owned(),
        "/".to_owned(),
    ];
    for dir in &hidden {
        assert!(dir.is_dir(), "{} holds the Deno sources", dir.display());
        wrapper.extend(["--tmpfs".to_owned(), dir.to_string_lossy().into_owned()]);
    }
    wrapper.push("--".to_owned());
    let answer = answer(&run_binary(&declaration, &wrapper));
    assert_eq!(answer["greeting"], "hello, atomic", "{answer}");
    let _ = std::fs::remove_dir_all(&root);
}
