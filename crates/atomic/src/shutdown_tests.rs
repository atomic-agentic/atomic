// SPDX-License-Identifier: Apache-2.0

#![allow(clippy::unwrap_used)]

use atomic_exec::SecretEnv;
use atomic_exec::process::{Group, Limits, run_in_reporting, stop_all};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);
const CASE: &str = "ATOMIC_TEST_CLI_SHUTDOWN_CASE";

#[test]
fn exits_when_a_worker_reaches_startup_after_shutdown() {
    check_exit("before registration");
}

#[test]
fn exits_when_a_reaped_command_has_left_the_registry() {
    check_exit("after deregistration");
}

fn check_exit(case: &str) {
    // Stopping is irreversible in this process. Run each case in its own
    // copy of the test executable and bound the wait from outside its runtime.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "shutdown_tests::shutdown_fixture"])
        .env(CASE, case)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "shutdown fixture {case} failed: {status}");
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait().unwrap();
            panic!("shutdown fixture {case} did not exit");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
#[ignore = "run in an isolated subprocess"]
async fn shutdown_fixture() {
    let case = std::env::var(CASE).unwrap();
    let late = match case.as_str() {
        "before registration" => {
            assert_eq!(stop_all(&mut |_| {}), 0);
            true
        }
        "after deregistration" => false,
        _ => panic!("unexpected shutdown fixture {case}"),
    };

    let (entered, ready) = mpsc::channel();
    let (report, reports) = mpsc::channel();
    let _worker = tokio::task::spawn_blocking(move || {
        entered.send(()).unwrap();
        run_in_reporting(
            Group::Own,
            Path::new("/bin/sleep"),
            &["300".into()],
            None,
            &[],
            &SecretEnv::default(),
            b"",
            Limits {
                time: Duration::from_secs(600),
                stdout: 1024,
                stderr: 1024,
                cpu_seconds: None,
                data_bytes: None,
                supervise_worker: false,
            },
            &|pid, started| report.send((pid, started)).unwrap(),
        )
    });
    ready.recv_timeout(TIMEOUT).unwrap();
    if late {
        assert_eq!(
            reports.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "shutdown must refuse to start the late command"
        );
    } else {
        let (pid, started) = reports.recv_timeout(TIMEOUT).unwrap();
        assert!(started);
        assert_eq!(stop_all(&mut |_| {}), 1);
        assert_eq!(reports.recv_timeout(TIMEOUT).unwrap(), (pid, false));
        let deadline = Instant::now() + TIMEOUT;
        while stop_all(&mut |_| {}) != 0 {
            assert!(Instant::now() < deadline, "the group stayed registered");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    super::finish_successful_command();
}
