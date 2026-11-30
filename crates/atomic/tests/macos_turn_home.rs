// SPDX-License-Identifier: Apache-2.0

//! On macOS a workspace-write turn's command can make and resolve paths in
//! its own home, though the home lies inside the atomic home's `scratch/`,
//! which is denied whole: `mkdir -p "$HOME/.cache"` and `realpath "$HOME"`
//! walk from `/` through the denied directories, which give their metadata
//! and nothing else. What is in them stays out of reach: the command can
//! neither list them nor read another project's scratch beside its own.
//!
//! The turn runs as `atomic run` runs it: the project's state as
//! [`ProjectState`] resolves it, `StateGuard::for_project` and the run
//! backend. Needs Seatbelt, so it runs with the `sandbox-tests` feature;
//! with the feature on, a sandbox that cannot start fails the test.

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
fn a_writing_turn_walks_to_its_own_home_and_no_further() {
    support::require_sandbox();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("atomic-macos-turn-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("person")).unwrap();
    let dir = std::fs::canonicalize(dir).unwrap();
    // SAFETY: the process has one thread here; this is the binary's only
    // test.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("ATOMIC_HOME", dir.join("home"));
        std::env::set_var("HOME", dir.join("person"));
    }
    on_codex_runtime(async move {
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("atomic.yaml"), "atomic: 1\nname: turn-home\n").unwrap();
        let state = ProjectState::resolve(&project).unwrap();
        state.create().unwrap();
        let scratch = state.scratch_home();
        let other = scratch.join("other-project/run/attempt");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("secret"), "canary-other-project").unwrap();
        let command = format!(
            "(mkdir -p \"$HOME/.cache\" && echo cached > \"$HOME/.cache/x\" && cat \"$HOME/.cache/x\") 2>&1; \
             echo \"home=$HOME\"; echo \"real=$(/bin/realpath \"$HOME\" 2>&1)\"; \
             /bin/ls {scratch} >/dev/null 2>&1; echo \"list-scratch=$?\"; \
             /bin/ls {others} >/dev/null 2>&1; echo \"list-other=$?\"; \
             /bin/cat {secret} 2>/dev/null; echo \"read-other=$?\"; \
             /usr/bin/touch {planted} 2>/dev/null; echo \"plant=$?\"",
            scratch = scratch.display(),
            others = other.display(),
            secret = other.join("secret").display(),
            planted = scratch.join("planted").display(),
        );
        let model = FakeModel::start(vec![
            Reply::Tool {
                name: "exec_command".into(),
                arguments: json!({"cmd": command, "workdir": project, "yield_time_ms": 20000}),
            },
            Reply::Text("Done.".into()),
        ])
        .await
        .unwrap();
        let runtime = atomic_core::runtime::CodexRuntime {
            paths: CodexPaths::with_helpers(
                PathBuf::from(env!("CARGO_BIN_EXE_atomic")),
                dir.join("no-linux-helper"),
            ),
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
        let answer = atomic_core::runtime::run_turn(
            &runtime,
            &backend,
            &TurnSpec {
                prompt: "Do the work.".into(),
                sandbox: Sandbox::WorkspaceWrite,
                writable_roots: vec![project.clone()],
                ..TurnSpec::default()
            },
        )
        .await;
        assert_eq!(answer.unwrap(), "Done.");
        let printed = model.requests()[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .map(|item| item["output"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
            .join("\n");
        // Its home is inside the denied scratch directory, and it made
        // and resolved a path there.
        let home = PathBuf::from(value(&printed, "home"));
        assert!(home.starts_with(&scratch), "{printed}");
        assert!(
            printed.lines().any(|l| l.trim() == "cached"),
            "mkdir -p in its home failed: {printed}"
        );
        // Resolved, it is the path it was given: the atomic home is
        // canonical, and nothing between it and the home is a link. (The
        // home is gone once the turn ends, so the command resolves it.)
        assert_eq!(
            value(&printed, "real"),
            home.display().to_string(),
            "{printed}"
        );
        // And reached nothing else there.
        for refused in ["list-scratch", "list-other", "read-other", "plant"] {
            assert_ne!(value(&printed, refused), "0", "{refused}: {printed}");
        }
        assert!(!printed.contains("canary-other-project"), "{printed}");
        assert!(!scratch.join("planted").exists());
        let _ = std::fs::remove_dir_all(&dir);
    });
}
