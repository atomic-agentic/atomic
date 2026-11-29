// SPDX-License-Identifier: Apache-2.0

//! A command an atom runs cannot reach the app-server its turn runs on.
//!
//! atomic hosts Codex's app-server on a Unix socket: a link in the project's
//! state directory, to the real socket in `codex-daemon-<uid>/` in the
//! temporary directory, which
//! Codex's sandbox masks. A command in that sandbox, which could otherwise
//! start or steer threads as any same-user client can, connects to neither.
//! Needs Codex's Linux sandbox (the `sandbox-tests` feature, under
//! `scripts/dev.sh` with `ATOMIC_DEV_SANDBOX=on`).

#![cfg(all(target_os = "linux", feature = "sandbox-tests"))]
#![allow(clippy::unwrap_used)]

mod support;

use atomic_core::Sandbox;
use atomic_core::codex::{CodexPaths, ModelEndpoint, PrivateState, StateGuard, TurnSpec};
use atomic_core::testing::{FakeModel, Reply, on_codex_runtime};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Tries each path given and says, per path, whether it connected. Each is
/// reached from its own directory, so that no path is too long for a socket
/// address.
const PROBE: &str = "import os, socket, sys
for path in sys.argv[1:]:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        os.chdir(os.path.dirname(path))
        s.connect(os.path.basename(path))
        print('connected', path)
    except OSError as e:
        print('refused', path, e.errno)
";

#[test]
fn a_sandboxed_command_cannot_connect_to_the_app_server_socket() {
    support::require_sandbox();
    on_codex_runtime(async {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("atomic-app-server-socket-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["project", "state/codex", "state/private", "bin"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let dir = std::fs::canonicalize(dir).unwrap();
        std::os::unix::fs::symlink(
            env!("CARGO_BIN_EXE_atomic"),
            dir.join("bin/codex-linux-sandbox"),
        )
        .unwrap();
        let project = dir.join("project");
        std::fs::write(project.join("probe.py"), PROBE).unwrap();
        let seen = project.join("seen.txt");
        // The command, once the paths are known; until then, a plain answer.
        let command: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let model = FakeModel::respond({
            let command = Arc::clone(&command);
            move |request| {
                let asked = request.to_string();
                match command.lock().unwrap().clone() {
                    Some(_) if asked.contains("function_call_output") => {
                        Reply::Text("Done.".into())
                    }
                    Some(cmd) => Reply::Tool {
                        name: "exec_command".into(),
                        arguments: json!({"cmd": cmd, "yield_time_ms": 20000}),
                    },
                    None => Reply::Text("Ready.".into()),
                }
            }
        })
        .await
        .unwrap();
        let state = dir.join("state");
        let runtime = atomic_core::runtime::CodexRuntime {
            paths: CodexPaths::with_helpers(
                PathBuf::from(env!("CARGO_BIN_EXE_atomic")),
                dir.join("bin/codex-linux-sandbox"),
            ),
            codex_home: state.join("codex"),
            cwd: project.clone(),
            endpoint: ModelEndpoint {
                base_url: model.base_url(),
                model: "synthetic".into(),
                api_key_env: None,
                sign_in: None,
            },
            defaults: Default::default(),
            artifacts: atomic_core::runtime::Artifacts::none(),
            caches: None,
            meter: atomic_core::usage::Metering::none(),
            guard: StateGuard::Deny(PrivateState {
                state_dir: state.clone(),
                private: state.join("private"),
                also: Vec::new(),
            }),
        };
        let exec = atomic_exec::Backend::connect(atomic_exec::LocalBackend::in_dir(
            dir.join("scratch-root"),
        ))
        .unwrap();
        let turn = |prompt: &str| TurnSpec {
            prompt: prompt.into(),
            sandbox: Sandbox::WorkspaceWrite,
            ..TurnSpec::default()
        };
        // The first turn starts the server.
        let answer = atomic_core::runtime::run_turn(&runtime, &exec, &turn("Start."))
            .await
            .unwrap();
        assert_eq!(answer, "Ready.");
        let advertised: Vec<PathBuf> = std::fs::read_dir(&state)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("app-server-") && n.ends_with(".sock"))
            })
            .collect();
        assert_eq!(advertised.len(), 1, "{advertised:?}");
        let advertised = advertised[0].clone();
        let real = state.join(std::fs::read_link(&advertised).unwrap());
        assert!(
            real.starts_with(std::env::temp_dir().join(format!("codex-daemon-{}", own_uid()))),
            "{}",
            real.display()
        );
        // Outside the sandbox the socket leads to the server.
        std::os::unix::net::UnixStream::connect(&real)
            .unwrap_or_else(|e| panic!("{} outside the sandbox: {e}", real.display()));
        *command.lock().unwrap() = Some(format!(
            "python3 probe.py {} {} > {} 2>&1",
            advertised.display(),
            real.display(),
            seen.display()
        ));
        let answer = atomic_core::runtime::run_turn(&runtime, &exec, &turn("Probe."))
            .await
            .unwrap();
        assert_eq!(answer, "Done.");
        let output = std::fs::read_to_string(&seen).expect("the command ran");
        for path in [&advertised, &real] {
            assert!(
                output.contains(&format!("refused {}", path.display())),
                "{} from inside the sandbox: {output}",
                path.display()
            );
        }
        assert!(!output.contains("connected"), "{output}");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// This process's uid, from the owner of a file it just made.
fn own_uid() -> u32 {
    let probe = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("uid-{}", std::process::id()));
    std::fs::write(&probe, "").unwrap();
    let uid = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&probe).unwrap());
    let _ = std::fs::remove_file(&probe);
    uid
}
