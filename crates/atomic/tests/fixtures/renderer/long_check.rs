// SPDX-License-Identifier: Apache-2.0

use super::{
    INDEPENDENT_RUN, LIVENESS_PROJECT, RUN, Scenario, Scratch, Worker, assert_worker_finished,
    claim, claim_run, project_journal, render, report, running, running_journal, setup, wait_for,
};
use atomic_core::codex::{CodexPaths, ExecSandbox, StateGuard};
use atomic_durable::{DEFAULT_VERSION, Database, DurableRuntime, Durare, RunStatus};
use atomic_exec::{Command, ExecutionBackend, LocalBackend, Open};
use atomic_graph::store::{Actor, Draft, GraphStore};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub(super) const ENTRY: &str = "atomic-renderer:///long-check.mjs";
const CHECK_LIMIT_MS: u64 = 45_000;
const SCRIPT: &str = r#"set -eu
test "$(cat check-input)" = "expected"
mkdir "$CHECK_BARRIER/started"
while [ ! -f "$CHECK_BARRIER/release" ]; do sleep 0.02; done
printf 'tests passed\n'
"#;

pub(super) fn request(journal: &str) -> Value {
    json!({"journal": journal, "connector": "shell", "args": ["test-suite"], "timeoutMs": CHECK_LIMIT_MS})
}

pub(super) fn run(root: &Path) -> Value {
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_atomic"));
    let helper = root.join("codex-linux-sandbox");
    std::os::unix::fs::symlink(&binary, &helper).expect("fixture sandbox helper");
    let sandbox = ExecSandbox::new(
        &CodexPaths::with_helpers(binary, helper),
        StateGuard::NoProjectState,
        root.join("codex"),
    )
    .expect("confine the fixture check");
    let backend = LocalBackend::in_dir(root.join("scratch")).confined(Arc::new(sandbox));
    backend
        .connect()
        .expect("connect the existing execution backend");
    let project = root.join("project");
    let barrier = root.join("barrier");
    let workspace = backend
        .open(&Open {
            label: "renderer-long-check".into(),
            run: RUN.into(),
            step: "test-run".into(),
            attempt: "initial".into(),
            source: Some(project),
            ..Open::default()
        })
        .expect("verify confinement and open the fixture checkout");
    let completed = backend.run(&Command {
        program: "/bin/sh".into(),
        args: vec!["test-suite".into()],
        cwd: workspace.root.clone().expect("fixture checkout path"),
        env: vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("CHECK_BARRIER".into(), barrier.display().to_string()),
        ],
        time_limit: Duration::from_millis(CHECK_LIMIT_MS),
        output_limit: 4096,
        writable: vec![barrier],
        denied: workspace.denied.clone(),
        ..Command::default()
    });
    backend.close(&workspace).expect("close fixture workspace");
    let completed = completed.expect("execute the confined fixture check");
    assert_eq!(completed.code, Some(0), "{completed:?}");
    json!({
        "connector": "shell",
        "code": completed.code,
        "stdout": String::from_utf8(completed.stdout).expect("check stdout"),
        "stderr": String::from_utf8(completed.stderr).expect("check stderr"),
    })
}

pub(super) async fn exercise() {
    let (scratch, graph, _, _) = setup().await;
    let runtime = Arc::new(
        Durare::open(
            &Database::Sqlite(scratch.0.join("bead.sqlite")),
            None,
            DEFAULT_VERSION,
            LIVENESS_PROJECT,
        )
        .await
        .expect("open the shared liveness project"),
    );
    let checkout = Scratch(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "atomic-renderer-long-check-{:016x}",
        getrandom::u64().expect("check directory nonce")
    )));
    fs::create_dir_all(checkout.0.join("project")).expect("fixture checkout");
    fs::write(checkout.0.join("project/check-input"), "expected\n").expect("fixture input");
    fs::write(checkout.0.join("project/test-suite"), SCRIPT).expect("fixture test script");
    fs::create_dir(checkout.0.join("barrier")).expect("fixture barrier");
    let path = fs::canonicalize(&checkout.0).expect("resolve fixture path");

    let lease = claim(&graph, "long-check-fixture").await;
    let worker = Worker::liveness_bead(&scratch.0, RUN, Scenario::Baseline);
    running(&runtime).await;
    graph
        .create_item(
            Actor::agent("fixture"),
            "create-independent".into(),
            Draft::new(INDEPENDENT_RUN, "Independent renderer"),
        )
        .await
        .expect("create independent bead on the same SQLite file");
    let independent_lease = claim_run(&graph, "independent-fixture", INDEPENDENT_RUN).await;
    let independent_worker = Worker::liveness_bead(&scratch.0, INDEPENDENT_RUN, Scenario::Baseline);
    running_journal(&runtime, INDEPENDENT_RUN).await;

    let checking = tokio::spawn(render(
        runtime.clone(),
        lease.clone(),
        Scenario::LongCheck(Some(path.clone())),
        None,
    ));
    wait_for(async || path.join("barrier/started").is_dir().then_some(())).await;
    let sibling =
        report(render(runtime.clone(), independent_lease, Scenario::Baseline, None).await);
    assert_worker_finished(independent_worker.output().await);
    assert_eq!(sibling["errors"], json!([]), "{sibling}");
    assert_eq!(sibling["storeErrors"], json!([]), "{sibling}");
    let sibling_settle = json!({"status": "done", "output": {"a": 29, "z": 11}});
    assert_eq!(sibling["settled"], sibling_settle);
    let sibling_journal = project_journal(&runtime, INDEPENDENT_RUN).await;
    let commit = sibling_journal
        .entries()
        .last()
        .expect("sibling settlement");
    assert_eq!(commit["kind"], "settle");
    assert_eq!(
        commit["key"],
        json!([{"name": INDEPENDENT_RUN}, {"name": "$settle"}])
    );
    assert_eq!(commit["payload"], sibling_settle);
    assert!(!checking.is_finished(), "check returned before release");
    assert_eq!(
        runtime.status(RUN).await.expect("check status"),
        Some(RunStatus::Pending)
    );
    assert!(project_journal(&runtime, RUN).await.entries().is_empty());

    fs::write(path.join("barrier/release"), "").expect("release the check");
    let completed = checking.await.expect("join check renderer");
    let calls: Vec<_> = completed
        .calls
        .iter()
        .filter(|call| call["method"] == "read")
        .collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["params"], request(RUN));
    let committed = report(completed);
    assert_worker_finished(worker.output().await);
    let output = json!({"code": 0, "stdout": "tests passed\n", "stderr": ""});
    assert_eq!(committed["errors"], json!([]), "{committed}");
    assert_eq!(committed["storeErrors"], json!([]), "{committed}");
    assert_eq!(committed["committed"], output);
    assert_eq!(
        committed["settled"],
        json!({"status": "done", "output": output})
    );
    let journal = project_journal(&runtime, RUN).await;
    let read = journal
        .entries()
        .iter()
        .find(|entry| entry["kind"] == "read")
        .expect("check read record");
    assert_eq!(read["key"], json!([{"name": RUN}, {"name": "test-run"}]));
    assert_eq!(read["payload"], json!({"value": output}));

    let replay = render(runtime.clone(), lease, Scenario::LongCheck(None), None).await;
    assert!(
        replay
            .calls
            .iter()
            .all(|call| matches!(call["method"].as_str(), Some("hello" | "fold")))
    );
    assert_eq!(report(replay), committed);
    assert_eq!(
        project_journal(&runtime, RUN).await.entries(),
        journal.entries()
    );
}
