// SPDX-License-Identifier: Apache-2.0

//! An exec command's OS limits survive the local and runner paths.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use atomic_exec::{Command, ExecError, ExecutionBackend, LocalBackend, runner::ProcessRunner};
use std::{path::PathBuf, time::Duration};

fn backends() -> [Box<dyn ExecutionBackend>; 2] {
    [
        Box::new(LocalBackend::default()),
        Box::new(ProcessRunner::atomic(PathBuf::from(env!(
            "CARGO_BIN_EXE_atomic"
        )))),
    ]
}

fn python(script: &str) -> Command {
    Command {
        program: "/usr/bin/python3".into(),
        args: vec!["-c".into(), script.into()],
        cwd: std::env::temp_dir(),
        time_limit: Duration::from_secs(5),
        output_limit: 1024,
        ..Command::default()
    }
}

#[test]
fn cpu_limit_is_observed_and_exceeded_on_both_backends() {
    let script = "import resource\n\
        soft, hard = resource.getrlimit(resource.RLIMIT_CPU)\n\
        assert soft == 1 and hard <= 2, (soft, hard)\n\
        print('cpu limit observed', flush=True)\n\
        while True: pass\n";
    let backends = backends();
    for (name, backend) in [("local", &backends[0]), ("runner", &backends[1])] {
        let mut command = python(script);
        command.cpu_seconds = Some(1);
        let done = backend
            .run(&command)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            done.code,
            None,
            "{name}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
        assert_eq!(done.stdout, b"cpu limit observed\n", "{name}: {done:?}");
    }
}

// macOS refuses an `RLIMIT_DATA` near any memory a command may hold; there
// atomic holds the limit from outside (the test below).
#[cfg(target_os = "linux")]
#[test]
fn writable_data_limit_is_observed_and_exceeded_on_both_backends() {
    let script = "import resource\n\
        soft, hard = resource.getrlimit(resource.RLIMIT_DATA)\n\
        assert soft == 160 * 1024 * 1024 and hard == soft, (soft, hard)\n\
        print('data limit observed', flush=True)\n\
        try: bytearray(256 * 1024 * 1024)\n\
        except MemoryError: print('data limit hit', flush=True)\n\
        else: raise AssertionError('allocation exceeded the cap')\n";
    let backends = backends();
    for (name, backend) in [("local", &backends[0]), ("runner", &backends[1])] {
        let mut command = python(script);
        command.data_bytes = Some(160 * 1024 * 1024);
        let done = backend
            .run(&command)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            done.code,
            Some(0),
            "{name}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
        assert_eq!(
            done.stdout, b"data limit observed\ndata limit hit\n",
            "{name}: {done:?}"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn writable_data_limit_is_held_from_outside_on_both_backends_on_macos() {
    // Each script writes to its memory, which a footprint counts, and then
    // holds it until it is stopped or its time is up.
    let hold = |mib: u32| {
        format!(
            "import time\n\
             data = b'x' * ({mib} * 1024 * 1024)\n\
             print('wrote', flush=True)\n\
             time.sleep(3)\n\
             print('kept', len(data) >= 1, flush=True)\n"
        )
    };
    let backends = backends();
    for (name, backend) in [("local", &backends[0]), ("runner", &backends[1])] {
        // Within its limit it runs to the end.
        let mut command = python(&hold(16));
        command.data_bytes = Some(160 * 1024 * 1024);
        let done = backend
            .run(&command)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(
            done.code,
            Some(0),
            "{name}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
        assert_eq!(done.stdout, b"wrote\nkept True\n", "{name}: {done:?}");

        // Past it, it is killed before its sleep ends.
        let mut command = python(&hold(256));
        command.data_bytes = Some(160 * 1024 * 1024);
        let done = backend
            .run(&command)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let stderr = String::from_utf8_lossy(&done.stderr);
        assert_eq!(done.code, None, "{name}: {stderr}");
        assert!(
            stderr.contains("more than its memory limit of 167772160"),
            "{name}: {stderr}"
        );
        assert!(
            !String::from_utf8_lossy(&done.stdout).contains("kept"),
            "{name}: {done:?}"
        );
    }
}

/// A process the command starts is held to the limit too, on both
/// backends: one in the command's group, or the runner's, and one that left
/// it for a session of its own. Each writes its pid to a file, then more
/// than the limit, and is killed; the command's own process, which waits on
/// it, is stopped with it, and none is left running.
#[cfg(target_os = "macos")]
#[test]
fn writable_data_limit_holds_what_the_command_starts_on_both_backends_on_macos() {
    let dir = std::env::temp_dir().join(format!("atomic-exec-limits-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    let backends = backends();
    for (name, backend) in [("local", &backends[0]), ("runner", &backends[1])] {
        for leave in [false, true] {
            let what = format!("{name}, leaving its group: {leave}");
            let pid_file = dir.join(format!("{name}-{leave}.pid"));
            let child = format!(
                "import os, time\n\
                 {setsid}\
                 open({pid_file:?}, 'w').write(str(os.getpid()))\n\
                 data = b'x' * (256 * 1024 * 1024)\n\
                 time.sleep(3)\n\
                 print('kept', len(data) >= 1, flush=True)\n",
                setsid = if leave { "os.setsid()\n" } else { "" },
                pid_file = pid_file.display().to_string(),
            );
            let script = format!(
                "import subprocess, sys\n\
                 p = subprocess.run([sys.executable, '-c', {child:?}])\n\
                 print('parent saw', p.returncode, flush=True)\n"
            );
            let mut command = python(&script);
            command.time_limit = Duration::from_secs(20);
            command.data_bytes = Some(160 * 1024 * 1024);
            let done = backend
                .run(&command)
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            let stderr = String::from_utf8_lossy(&done.stderr);
            let started: libc::pid_t = std::fs::read_to_string(&pid_file)
                .unwrap_or_else(|e| panic!("{what}: the child wrote no pid: {e}: {stderr}"))
                .parse()
                .expect("a pid");
            assert_eq!(done.code, None, "{what}: {stderr}");
            assert!(
                stderr.contains(&format!("atomic stopped it: process {started} held "))
                    && stderr.contains("more than its memory limit of 167772160"),
                "{what}: {stderr}"
            );
            assert!(
                !String::from_utf8_lossy(&done.stdout).contains("kept"),
                "{what}: {done:?}"
            );
            // Not left running: gone within a second of the run's end.
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            loop {
                // SAFETY: signal 0 only asks whether the process exists.
                #[allow(unsafe_code)]
                let alive = unsafe { libc::kill(started, 0) } == 0;
                if !alive {
                    assert_eq!(
                        std::io::Error::last_os_error().raw_os_error(),
                        Some(libc::ESRCH),
                        "{what}"
                    );
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{what}: process {started} is still running"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A process the command starts through a parent that ends at once, so no
/// reading finds it as anyone's descendant, is held to the limit too, on
/// both backends: it stays in the command's group, or in the runner's,
/// which the runner leads. It waits, writes its pid to a file, then more
/// than the limit, and is killed, and is not left running.
#[cfg(target_os = "macos")]
#[test]
fn writable_data_limit_holds_an_orphan_in_the_group_on_both_backends_on_macos() {
    let dir = std::env::temp_dir().join(format!("atomic-exec-orphans-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    let backends = backends();
    for (name, backend) in [("local", &backends[0]), ("runner", &backends[1])] {
        let pid_file = dir.join(format!("{name}.pid"));
        let script = format!(
            "import os, time\n\
             if os.fork() == 0:\n\
             \x20   if os.fork() != 0:\n\
             \x20       os._exit(0)\n\
             \x20   time.sleep(0.5)\n\
             \x20   open({pid_file:?}, 'w').write(str(os.getpid()))\n\
             \x20   data = b'x' * (256 * 1024 * 1024)\n\
             \x20   time.sleep(5)\n\
             \x20   os._exit(0)\n\
             os.wait()\n\
             time.sleep(8)\n\
             print('waited', flush=True)\n",
            pid_file = pid_file.display().to_string(),
        );
        let mut command = python(&script);
        command.time_limit = Duration::from_secs(20);
        command.data_bytes = Some(160 * 1024 * 1024);
        let done = backend
            .run(&command)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let stderr = String::from_utf8_lossy(&done.stderr);
        let started: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap_or_else(|e| panic!("{name}: the orphan wrote no pid: {e}: {stderr}"))
            .parse()
            .expect("a pid");
        assert!(
            stderr.contains(&format!("atomic stopped it: process {started} held "))
                && stderr.contains("more than its memory limit of 167772160"),
            "{name}: {stderr}"
        );
        assert!(
            !String::from_utf8_lossy(&done.stdout).contains("waited"),
            "{name}: {done:?}"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            // SAFETY: signal 0 only asks whether the process exists.
            #[allow(unsafe_code)]
            let alive = unsafe { libc::kill(started, 0) } == 0;
            if !alive {
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ESRCH),
                    "{name}"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{name}: process {started} is still running"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_limit_that_means_unlimited_is_refused_on_both_backends() {
    let backends = backends();
    for (name, backend) in [("local", &backends[0]), ("runner", &backends[1])] {
        for field in ["cpu", "data"] {
            let mut command = python("print('must not run')");
            if field == "cpu" {
                command.cpu_seconds = Some(u64::MAX);
            } else {
                command.data_bytes = Some(u64::MAX);
            }
            let error = backend
                .run(&command)
                .expect_err("an unlimited value must be refused");
            assert!(
                matches!(error, ExecError::Start { .. }),
                "{name}/{field}: {error}"
            );
        }
    }
}
