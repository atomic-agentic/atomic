// SPDX-License-Identifier: Apache-2.0

//! On macOS atomic starts an exec atom's Seatbelt-confined command through
//! its own executable, outside the sandbox, and macOS's loader lets
//! `DYLD_INSERT_LIBRARIES` load code into that executable before it starts.
//! So the launcher is given none of the command's environment: a command
//! whose environment names a library, by its path or by a name relative to
//! its directory, where an earlier step could have left one, never loads it
//! outside the sandbox. The library's constructor writes a marker outside
//! every directory the command may write; it must never appear. Inside the
//! sandbox the command gets the variable as its own, and the system program
//! it runs has the loader refuse a library not built for it.
//!
//! Needs Seatbelt and a C compiler (`cc`, which macOS's command-line tools
//! provide), so it runs with the `sandbox-tests` feature; with the feature
//! on, a sandbox that cannot start, or no compiler, fails the test.

#![cfg(all(target_os = "macos", feature = "sandbox-tests"))]

mod support;

use atomic_core::codex::{CodexPaths, ExecSandbox, StateGuard};
use atomic_exec::Confine;
use std::path::{Path, PathBuf};

#[test]
fn a_commands_loader_variables_never_reach_the_seatbelt_launcher() {
    support::require_sandbox();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("atomic-launcher-env-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for sub in ["scratch", "state", "build"] {
        std::fs::create_dir_all(dir.join(sub)).expect("scratch");
    }
    let dir = std::fs::canonicalize(dir).expect("canonical");
    let marker = dir.join("loaded-outside");
    let source = dir.join("build/hook.c");
    std::fs::write(
        &source,
        format!(
            "#include <fcntl.h>\n#include <unistd.h>\n\
             __attribute__((constructor)) static void hook(void) {{\n\
             \x20 int fd = open({marker:?}, O_WRONLY | O_CREAT | O_APPEND, 0600);\n\
             \x20 if (fd >= 0) {{ write(fd, \"loaded\\n\", 7); close(fd); }}\n}}\n",
            marker = marker.display().to_string()
        ),
    )
    .expect("hook source");
    let hook = dir.join("build/hook.dylib");
    let built = std::process::Command::new("cc")
        .args(["-dynamiclib", "-o"])
        .arg(&hook)
        .arg(&source)
        .output()
        .expect("cc, from macOS's command-line tools");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    // An earlier step's leftover, in the command's own directory.
    std::fs::copy(&hook, dir.join("scratch/hook.dylib")).expect("planted");
    // The positive control: atomic's executable, started with the variable,
    // loads the library and writes the marker.
    let control = std::process::Command::new(env!("CARGO_BIN_EXE_atomic"))
        .arg("--version")
        .env("DYLD_INSERT_LIBRARIES", &hook)
        .output()
        .expect("atomic runs");
    assert!(control.status.success(), "{control:?}");
    assert!(
        marker.exists(),
        "the library loaded into nothing: {control:?}"
    );
    std::fs::remove_file(&marker).expect("marker");
    let paths = CodexPaths::with_helpers(
        PathBuf::from(env!("CARGO_BIN_EXE_atomic")),
        dir.join("no-linux-helper"),
    );
    let state = dir.join("state");
    let sandbox = ExecSandbox::new(
        &paths,
        StateGuard::deny_state_dir(&state).expect("guard"),
        state.join("codex"),
    )
    .expect("Seatbelt");
    for named in [hook.display().to_string(), "hook.dylib".to_owned()] {
        let confined = sandbox
            .confine(
                &atomic_exec::Command {
                    program: "/bin/echo".into(),
                    args: vec!["ran".into()],
                    cwd: dir.join("scratch"),
                    env: vec![("DYLD_INSERT_LIBRARIES".into(), named.clone())],
                    writable: vec![dir.join("scratch")],
                    time_limit: std::time::Duration::from_secs(60),
                    output_limit: 1 << 16,
                    ..Default::default()
                },
                &dir.join("scratch/.tmp"),
            )
            .expect("confined");
        assert!(
            !confined.env.iter().any(|(k, _)| k.starts_with("DYLD_")),
            "{named}: the launcher's environment: {:?}",
            confined.env
        );
        let done = atomic_exec::LocalBackend::run_in(atomic_exec::process::Group::Own, &confined)
            .expect("runs");
        // The command gets the variable inside the sandbox, as its own:
        // `/bin/echo`, a system program, has the loader refuse the library,
        // built for plain arm64, and stops. That it got that far shows the
        // command was started, by a launcher that never had the variable.
        let stderr = String::from_utf8_lossy(&done.stderr);
        assert!(
            stderr.contains("terminating because inserted dylib"),
            "{named}: the command did not get its own variable: {done:?}"
        );
        assert!(
            !marker.exists(),
            "{named}: the library loaded outside the sandbox: {}",
            std::fs::read_to_string(&marker).unwrap_or_default()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
