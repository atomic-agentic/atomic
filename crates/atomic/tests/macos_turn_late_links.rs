// SPDX-License-Identifier: Apache-2.0

//! On macOS a key linked into a credential place after a turn began cannot
//! be read by its own path by the turn's next command: each command starts
//! through atomic's Seatbelt launcher, which walks the places the thread's
//! list was built with again and denies what the new link points at.
//!
//! The turn runs as `atomic run` runs it: the project's state as
//! [`ProjectState`] resolves it, `StateGuard::for_project` and the run
//! backend, with atomic's launcher named as `atomic` names its own. Needs
//! Seatbelt, so it runs with the `sandbox-tests` feature; with the feature
//! on, a sandbox that cannot start fails the test.

#![cfg(all(target_os = "macos", feature = "sandbox-tests"))]
#![recursion_limit = "512"]
#![allow(clippy::unwrap_used)]

mod support;

use atomic_core::Sandbox;
use atomic_core::codex::{CodexPaths, ModelEndpoint, StateGuard, TurnSpec};
use atomic_core::state::ProjectState;
use atomic_core::testing::{FakeModel, Reply, on_codex_runtime};
use serde_json::json;
use std::path::{Path, PathBuf};

/// The value `name=` has on its own line of `printed`.
fn value(printed: &str, name: &str) -> String {
    printed
        .lines()
        .find_map(|l| l.trim().strip_prefix(&format!("{name}=")))
        .unwrap_or_else(|| panic!("no {name}= line: {printed}"))
        .to_owned()
}

#[test]
fn a_key_linked_in_after_the_turn_began_is_denied_to_its_next_command() {
    support::require_sandbox();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("atomic-macos-turn-late-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("person/.aws")).unwrap();
    std::fs::create_dir_all(dir.join("person/elsewhere")).unwrap();
    let dir = std::fs::canonicalize(dir).unwrap();
    // SAFETY: the process has one thread here; this is the binary's only
    // test.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("ATOMIC_HOME", dir.join("home"));
        std::env::set_var("HOME", dir.join("person"));
    }
    let atomic = PathBuf::from(env!("CARGO_BIN_EXE_atomic"));
    atomic_core::codex::use_seatbelt_launcher(&atomic).unwrap();
    let key = dir.join("person/elsewhere/key");
    std::fs::write(&key, "canary-late-key").unwrap();
    let link = dir.join("person/.aws/credentials");
    on_codex_runtime(async move {
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("atomic.yaml"), "atomic: 1\nname: turn-late\n").unwrap();
        let state = ProjectState::resolve(&project).unwrap();
        state.create().unwrap();
        // The first command runs while the key is linked in; the second
        // reads it by its own path.
        let read = format!("/bin/cat {key} 2>&1; echo \"read=$?\"", key = key.display());
        let model = FakeModel::start(vec![
            Reply::Tool {
                name: "exec_command".into(),
                arguments: json!({"cmd": "/bin/sleep 4; echo slept", "workdir": project,
                                  "yield_time_ms": 20000}),
            },
            Reply::Tool {
                name: "exec_command".into(),
                arguments: json!({"cmd": read, "workdir": project, "yield_time_ms": 20000}),
            },
            Reply::Text("Done.".into()),
        ])
        .await
        .unwrap();
        let runtime = atomic_core::runtime::CodexRuntime {
            paths: CodexPaths::with_helpers(atomic.clone(), dir.join("no-linux-helper")),
            codex_home: state.codex_home(),
            cwd: project.clone(),
            endpoint: ModelEndpoint {
                base_url: model.base_url(),
                model: "synthetic".into(),
                api_key_env: None,
                sign_in: None,
            },
            defaults: Default::default(),
            artifacts: atomic_core::runtime::Artifacts::none(),
            meter: atomic_core::usage::Metering::none(),
            guard: StateGuard::for_project(&state).unwrap(),
            caches: None,
            sessions: None,
        };
        let backend = atomic_exec::Backend::connect(state.run_backend()).unwrap();
        let spec = TurnSpec {
            prompt: "Do the work.".into(),
            sandbox: Sandbox::ReadOnly,
            ..TurnSpec::default()
        };
        let turn = atomic_core::runtime::run_turn(&runtime, &backend, &spec);
        let link_late = async {
            // Once the turn has asked the model, its thread's list is built.
            for _ in 0..200 {
                if !model.requests().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(!model.requests().is_empty(), "the turn never began");
            std::os::unix::fs::symlink(&key, &link).unwrap();
        };
        let (answer, ()) = tokio::join!(turn, link_late);
        assert_eq!(answer.unwrap(), "Done.");
        let printed = model.requests()[2]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .map(|item| item["output"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(printed.contains("slept"), "{printed}");
        assert!(!printed.contains("canary-late-key"), "read: {printed}");
        assert_ne!(value(&printed, "read"), "0", "{printed}");
        assert!(
            printed.contains(&format!("{}: Operation not permitted", key.display())),
            "{printed}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}
