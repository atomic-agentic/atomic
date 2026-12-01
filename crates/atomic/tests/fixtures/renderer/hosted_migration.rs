// SPDX-License-Identifier: Apache-2.0

//! The three-package migration with native hosted turns. This fixture models read-only checks
//! against its known files and counts merge deliveries to a fake sink.

use super::{
    CODEX_FIXTURE_JOURNAL as RUN, RENDERER_GRAPH, Run, Scratch, ScriptedHost, hosted_journal,
};
use atomic_app::metering::RunBudget;
use atomic_core::{
    Sandbox,
    budget::{Budget, BudgetSettings, CallBound},
    codex::{CodexPaths, ModelEndpoint, StateGuard, TurnSpec},
    git::Signature,
    renderer_child::CHANNEL_MESSAGE_LIMIT,
    runtime::{Artifacts, CodexRuntime, run_turn_with_report},
    testing::{FakeModel, Reply, on_codex_runtime},
    worktree::{StepCommit, Worktrees},
};
use atomic_durable::{
    DurableRuntime,
    renderer_journal::{FoldPage, Projection},
};
use atomic_exec::{Backend, LocalBackend};
use atomic_graph::renderer_admission::TurnAuthority;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

const ENTRY: &str = "atomic-renderer:///migrate.mjs";
const CHAOS_ENTRY: &str = "atomic-renderer:///migrate-chaos.mjs";
const NOTE: &str = "Use Temporal.PlainDate for birthdays, not ZonedDateTime";
const SKIPPED: &str = "@acme/legacy";
const LEGACY_FILE: &str = "packages/legacy/source.ts";
const IMPORT: &str = "import moment from \"moment\";\n";
const MATCH: &str = "from ['\"]moment";
const TIME: Package = Package {
    name: "@acme/time",
    path: "packages/time",
    file: "packages/time/source.ts",
    fixed: "export const today = () => Temporal.Now.plainDateISO();\n",
    reply: "Migrated time to Temporal.",
};
const BILLING: Package = Package {
    name: "@acme/billing",
    path: "packages/billing",
    file: "packages/billing/source.ts",
    fixed: "import { today } from \"../time/source.ts\";\nexport const due = () => today().add({ days: 30 });\n",
    reply: "Migrated billing to Temporal.",
};

#[derive(Clone, Copy)]
struct Package {
    name: &'static str,
    path: &'static str,
    file: &'static str,
    fixed: &'static str,
    reply: &'static str,
}

fn package_key(name: &str, tail: &[&str]) -> Value {
    let mut segments = vec![
        json!({"name": RUN}),
        json!({"name": "packages"}),
        json!({"name": name}),
    ];
    segments.extend(tail.iter().map(|name| json!({"name": name})));
    json!(segments)
}

fn steer_key() -> Value {
    json!([{"name": RUN}, {"name": "steer"}])
}

fn assert_steer_subscription(params: &Value) {
    assert_eq!(
        params,
        &json!({"journal": RUN, "epoch": 1, "key": steer_key(), "channel": "steer"})
    );
}

fn fold(projection: &Projection, params: &Value) -> Result<Value, &'static str> {
    let page: Option<FoldPage> = params
        .get("page")
        .map(|page| serde_json::from_value(page.clone()).expect("fold page"));
    let after = params["after"].as_u64();
    if after == Some(projection.head())
        && let Some(wait_ms) = params["waitMs"].as_u64()
    {
        std::thread::sleep(Duration::from_millis(wait_ms.min(5)));
    }
    projection
        .fold(1, after, page, CHANNEL_MESSAGE_LIMIT)
        .map_err(|(_, reason)| reason)
}

fn renderer(answer: impl FnMut(&Value) -> Result<Value, &'static str> + Send + 'static) -> Run {
    run_renderer(ENTRY, include_str!("migrate.mjs"), answer)
}

fn run_renderer(
    entry: &str,
    source: &str,
    answer: impl FnMut(&Value) -> Result<Value, &'static str> + Send + 'static,
) -> Run {
    let graph: Value = serde_json::from_str(RENDERER_GRAPH).expect("captured graph");
    let mut modules = graph["modules"].as_object().expect("modules").clone();
    modules.insert(entry.into(), source.into());
    super::run_graph(entry, modules, answer)
}

fn replay_host(projection: Arc<Projection>) -> impl FnMut(&Value) -> Result<Value, &'static str> {
    move |call| {
        let params = &call["params"];
        match call["method"].as_str() {
            Some("hello") => Ok(json!({"protocol": 1, "host": "durare-migration-replay"})),
            Some("fold") => fold(&projection, params),
            Some("readSignals") => {
                assert_steer_subscription(params);
                Ok(json!({"recorded": null}))
            }
            _ => Err("replay must not execute a connector, turn, effect, command, or append"),
        }
    }
}

fn assert_read_only_replay(replay: &Run) {
    assert!(
        replay.status.success(),
        "{}\n{:?}",
        replay.stderr,
        replay.calls
    );
    assert_eq!(
        replay
            .calls
            .iter()
            .filter(|call| call["method"] == "readSignals")
            .count(),
        1
    );
    assert!(replay.calls.iter().all(|call| matches!(
        call["method"].as_str(),
        Some("hello" | "fold" | "readSignals")
    )));
}

fn script() -> Vec<Reply> {
    [TIME, BILLING]
        .into_iter()
        .flat_map(|pkg| {
            let cmd = format!("printf '%s' '{}' > '{}'", pkg.fixed, pkg.file);
            [
                Reply::Tool {
                    name: "exec_command".into(),
                    arguments: json!({ "cmd": cmd, "yield_time_ms": 20000 }),
                },
                Reply::Text(pkg.reply.into()),
            ]
        })
        .collect()
}

fn assert_committed_file(trees: &Worktrees, revision: &str, path: &str, expected: &str) {
    let entries = trees.repo().entries(revision).expect("committed files");
    let entry = entries
        .iter()
        .find(|entry| entry.path == path)
        .expect("fixture file");
    let content = trees
        .repo()
        .blob_by_id(&entry.id)
        .expect("committed content");
    assert_eq!(content, expected.as_bytes());
}

fn fixture_read(
    params: &Value,
    trees: &Worktrees,
    base: &str,
    commits: &BTreeMap<&str, StepCommit>,
) -> Value {
    if params["connector"] == "named" {
        assert_eq!(
            params,
            &json!({"journal": RUN, "connector": "named", "name": "workspace.packages", "args": {}})
        );
        return json!({"connector": "named", "value": [
            {"name": BILLING.name, "path": BILLING.path, "hash": "billing-v1", "deps": [TIME.name]},
            {"name": SKIPPED, "path": "packages/legacy", "hash": "legacy-v1", "deps": []},
            {"name": TIME.name, "path": TIME.path, "hash": "time-v1", "deps": []},
        ]});
    }
    for pkg in [TIME, BILLING] {
        if params
            == &json!({"journal": RUN, "connector": "shell", "args": ["rg", "-n", MATCH, pkg.path]})
        {
            assert_committed_file(trees, base, pkg.file, IMPORT);
            return json!({"connector": "shell", "code": 0, "stdout": format!("{}:1:{IMPORT}", pkg.file), "stderr": ""});
        }
        let no_moment = json!({"journal": RUN, "connector": "shell", "args": ["rg", "-l", MATCH, pkg.path], "worktree": pkg.name});
        let tests = json!({"journal": RUN, "connector": "shell", "args": ["deno", "test", "--check", pkg.path], "worktree": pkg.name});
        if params == &no_moment || params == &tests {
            let commit = &commits[pkg.name];
            assert_committed_file(trees, &commit.commit, pkg.file, pkg.fixed);
            return json!({"connector": "shell", "code": i32::from(params == &no_moment), "stdout": "", "stderr": ""});
        }
    }
    panic!("undeclared fixture read: {params}");
}

pub(super) fn run() {
    on_codex_runtime(async {
        let scratch = Scratch(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "atomic-renderer-migration-{:016x}",
            getrandom::u64().expect("fixture directory nonce")
        )));
        fs::create_dir(&scratch.0).expect("create fixture root");
        let root = fs::canonicalize(&scratch.0).expect("resolve fixture root");
        fs::create_dir(root.join("bin")).expect("fixture helpers");
        let helper = root.join("bin/codex-linux-sandbox");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_atomic"), &helper).expect("sandbox helper");
        let (trees, base) = super::hosted_until::fixture_worktrees(
            &root,
            &[
                (TIME.file, IMPORT),
                (BILLING.file, IMPORT),
                (LEGACY_FILE, IMPORT),
            ],
        );
        let model = FakeModel::start(script())
            .await
            .expect("scripted model endpoint");
        let base_url = model.base_url();
        let backend = Backend::connect(LocalBackend::in_dir(root.join("scratch")))
            .expect("local execution backend");
        let database = root.join("journal.sqlite");
        let retirements = [TIME, BILLING]
            .into_iter()
            .flat_map(|pkg| {
                [
                    &["$retired"][..],
                    &["check", "$retired"],
                    &["merge", "$retired"],
                    &["migrate", "$retired"],
                    &["migrate", "migrator", "$retired"],
                ]
                .map(|tail| package_key(pkg.name, tail))
            })
            .collect();
        let (journal, lease) = hosted_journal::start_with_retirements(&database, retirements).await;
        assert_eq!(lease.epoch, 1);
        // Commit the operator input before mounting, so the skipped package never starts.
        let signal = ScriptedHost::default().record(
            &json!({"journal": RUN, "epoch": 1}),
            json!({
                "key": steer_key(), "kind": "signal",
                "payload": {"channel": "steer", "cursor": 2, "messages": [
                    {"kind": "note", "text": NOTE}, {"kind": "skip", "pkg": SKIPPED},
                ]},
            }),
        );
        hosted_journal::append(
            &journal,
            &lease,
            &json!({"id": "fixture-steer"}),
            0,
            vec![signal],
        )
        .await;

        let budget = RunBudget::new(
            journal.ledger(),
            Arc::new(BudgetSettings {
                call: CallBound {
                    input_tokens: 128,
                    output_tokens: 128,
                    minutes: 1.0,
                },
                ..BudgetSettings::default()
            }),
            &Budget::default(),
            &["gpt-5"],
        )
        .expect("host-owned turn budget");
        let atom = budget
            .atom(&Budget::default(), "gpt-5")
            .expect("coder caps");
        let executor = tokio::runtime::Handle::current();
        let recorder = journal.clone();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let deliveries = sink.clone();
        let child = tokio::task::spawn_blocking(move || {
            let mut commits: BTreeMap<&str, StepCommit> = BTreeMap::new();
            renderer(move |call| {
                let params = &call["params"];
                let method = call["method"].as_str();
                if method == Some("hello") {
                    return Ok(json!({"protocol": 1, "host": "durare-migration-test"}));
                }
                assert_eq!(params["journal"], RUN);
                let (projection, steps) = executor.block_on(hosted_journal::project(&recorder));
                let head = projection.head();
                let mut host = ScriptedHost { entries: projection.entries().to_vec() };
                let response = match method {
                    Some("fold") => return fold(&projection, params),
                    Some("readSignals") => {
                        assert_steer_subscription(params);
                        return Ok(json!({"recorded": null}));
                    }
                    Some("read") => return Ok(fixture_read(params, &trees, &base, &commits)),
                    Some("append") => host.answer(call)?,
                    Some("command") => {
                        assert_eq!(params, &json!({"journal": RUN, "epoch": 1,
                            "key": package_key(SKIPPED, &[]), "command": "cancel", "reason": "skipped by an operator"}));
                        let entry = host.record(params, json!({"key": params["key"], "kind": "command",
                            "payload": {"command": "cancel", "reason": params["reason"], "from": "renderer"}}));
                        json!({"entry": entry, "existing": false})
                    }
                    Some("turn") => {
                        let pkg = [TIME, BILLING].get(commits.len()).copied().expect("unexpected extra turn");
                        assert_eq!(params["agent"]["worktree"], pkg.name);
                        assert_eq!(params["agent"]["model"], "gpt-5");
                        assert_eq!(params["agent"]["sandbox"], "workspace-write");
                        assert_eq!(params["agent"].get("allowHosts"), None);
                        assert_eq!(params.get("after"), None);
                        let mut expected = package_key(pkg.name, &["migrate", "migrator", "$turn"]);
                        expected.as_array_mut().expect("package key path").last_mut().expect("turn key segment")["id"] = json!("1");
                        assert_eq!(params["key"], expected);
                        let step = hosted_journal::turn_input_step(&steps, &expected);
                        let authority = TurnAuthority::new(lease.clone(), RUN.into(), projection, params.clone())
                            .expect("bind the turn to its frozen input and the graph lease");
                        let source = if pkg.name == TIME.name {
                            &base
                        } else {
                            let time = &commits[TIME.name].commit;
                            assert_eq!(deliveries.lock().expect("merge delivery log").as_slice(), [(TIME.name, time.clone())]);
                            time
                        };
                        let worktree = trees.prepare(RUN, pkg.name, source).expect("prepare package worktree");
                        let (meter, admitted) = budget.renderer_meter(&step, &atom, authority, recorder.clone());
                        let codex_home = root.join(if pkg.name == TIME.name { "codex-time" } else { "codex-billing" });
                        fs::create_dir(&codex_home).expect("private Codex home");
                        let runtime = CodexRuntime {
                            paths: CodexPaths::with_helpers(env!("CARGO_BIN_EXE_atomic").into(), helper.clone()),
                            codex_home,
                            cwd: worktree.path.clone(),
                            endpoint: ModelEndpoint { base_url: base_url.clone(), model: "gpt-5".into(), api_key_env: None, sign_in: None },
                            defaults: Default::default(),
                            artifacts: Artifacts::none(),
                            meter,
                            guard: StateGuard::NoProjectState,
                            caches: None,
                            sessions: None,
                        };
                        let spec = TurnSpec {
                            developer_instructions: Some(params["agent"]["instructions"].as_str().expect("frozen instructions").to_owned()),
                            prompt: params["input"].as_str().expect("frozen input").to_owned(),
                            sandbox: Sandbox::WorkspaceWrite,
                            ..TurnSpec::default()
                        };
                        let backend = backend.clone();
                        // Run on the dedicated Codex runtime's large worker stacks.
                        let turn = executor.spawn(async move {
                            run_turn_with_report(&runtime, &backend, &spec).await
                        });
                        let output = executor.block_on(turn).expect("join the hosted Codex turn");
                        let (output, report) = output.expect("run the native hosted Codex turn");
                        assert_eq!(admitted.decline(), None);
                        assert_eq!(output, pkg.reply);
                        assert_eq!(report.turns, 1);
                        assert_eq!((report.input_tokens, report.output_tokens), (2, 2));
                        let commit = trees.commit(&worktree, pkg.reply, &Signature::default()).expect("checkpoint package turn");
                        assert_eq!(commit.base, *source);
                        assert_eq!(trees.repo().parents(&commit.commit).expect("package parent").as_slice(), std::slice::from_ref(source));
                        assert_committed_file(&trees, &commit.commit, TIME.file, TIME.fixed);
                        let billing = if pkg.name == BILLING.name { BILLING.fixed } else { IMPORT };
                        assert_committed_file(&trees, &commit.commit, BILLING.file, billing);
                        assert_committed_file(&trees, &commit.commit, LEGACY_FILE, IMPORT);
                        assert!(!report.thread_id.is_empty());
                        let turn_id = report.last_turn_id.filter(|id| !id.is_empty()).expect("hosted turn identity");
                        host.record(params, json!({"key": expected, "kind": "turn", "payload": {
                            "status": "completed", "threadId": report.thread_id, "turnId": turn_id,
                            "baseCommit": commit.base, "commit": commit.commit, "output": output,
                            "usage": {"inputTokens": report.input_tokens, "outputTokens": report.output_tokens},
                        }}));
                        commits.insert(pkg.name, commit);
                        json!({"status": "started"})
                    }
                    Some("propose") => {
                        let mut delivered = deliveries.lock().expect("fake sink");
                        let pkg = [TIME, BILLING].get(delivered.len()).copied().expect("duplicate merge delivery");
                        let input = json!({"worktree": pkg.name});
                        let tool = json!({"name": "git.merge", "binding": {"repo": "monorepo", "into": "main"}});
                        let key = package_key(pkg.name, &["merge", "merge"]);
                        assert_eq!(params, &json!({"journal": RUN, "epoch": 1, "key": key, "tool": tool, "input": input}));
                        let checkpoint = &commits[pkg.name];
                        assert_eq!(trees.repo().ref_target(&checkpoint.reference).expect("resolve committed worktree reference").as_deref(), Some(checkpoint.commit.as_str()));
                        let operation = format!("merge:{}", pkg.name);
                        host.record(params, json!({"key": key, "kind": "proposal", "payload": {
                            "operationId": operation, "tool": tool, "inputHash": format!("sha256:{:x}", Sha256::digest(input.to_string())),
                        }}));
                        delivered.push((pkg.name, checkpoint.commit.clone()));
                        host.record(params, json!({"key": key, "kind": "outcome", "payload": {
                            "outcomeId": format!("outcome:{operation}"), "status": "done", "value": {"commit": checkpoint.commit},
                        }}));
                        json!({"status": "new", "stage": "done", "operationId": operation})
                    }
                    Some("hold") => {
                        assert_eq!(params["held"], true);
                        assert!(host.entries.iter().any(|entry|
                            entry["kind"] == "outcome" && entry["key"] == params["key"]));
                        return Ok(json!({"stage": "done"}));
                    }
                    _ => return Err("unexpected renderer migration call"),
                };
                let entries = host.entries.split_off(usize::try_from(head).expect("fixture journal head"));
                let checkpoint = executor.block_on(hosted_journal::append(&recorder, &lease, call, head, entries));
                if method == Some("append") { Ok(checkpoint) } else { Ok(response) }
            })
        }).await.expect("join the migration renderer");
        let expected = json!({"migrated": [BILLING.name, TIME.name], "skipped": [SKIPPED], "failed": [], "blocked": []});
        let live_report = json!({"settled": {"status": "done", "output": expected}, "rendered": expected,
            "issues": [], "storeErrors": [], "uncaught": []});
        assert!(child.status.success(), "{}", child.stderr);
        assert_eq!(child.report, Some(live_report.clone()));
        assert_eq!(
            child
                .calls
                .iter()
                .filter(|call| call["method"] == "read")
                .count(),
            7
        );
        assert_eq!(
            child
                .calls
                .iter()
                .filter(|call| call["method"] == "command")
                .count(),
            1
        );

        let (projection, ledger) = hosted_journal::reopen_finished(journal, &database).await;
        let turns: Vec<_> = projection
            .entries()
            .iter()
            .filter(|entry| entry["kind"] == "turn")
            .map(|entry| &entry["payload"])
            .collect();
        let [time, billing] = turns.as_slice() else {
            panic!("expected two durable turns: {turns:#?}");
        };
        assert_ne!(time["threadId"], billing["threadId"]);
        assert_eq!(time["commit"], billing["baseCommit"]);
        let expected_deliveries = vec![
            (
                TIME.name,
                time["commit"]
                    .as_str()
                    .expect("time package commit")
                    .to_owned(),
            ),
            (
                BILLING.name,
                billing["commit"]
                    .as_str()
                    .expect("billing package commit")
                    .to_owned(),
            ),
        ];
        assert_eq!(
            *sink.lock().expect("merge delivery log"),
            expected_deliveries
        );
        let attempts = ledger.attempts(RUN).await.expect("durable turn meters");
        assert_eq!(attempts.len(), 2);
        assert!(
            attempts
                .iter()
                .all(|attempt| attempt.state == "settled" && attempt.usage == Some((2, 2)))
        );
        let requests = model.requests();
        assert_eq!(requests.len(), 4);
        for request in [&requests[0], &requests[2]] {
            assert!(request["input"].to_string().contains(NOTE));
        }

        let expected_journal = json!(projection.entries());
        let projection = Arc::new(projection);
        let (replay, chaos) = tokio::task::spawn_blocking(move || {
            let plain = renderer(replay_host(projection.clone()));
            let chaos = run_renderer(
                CHAOS_ENTRY,
                include_str!("migrate_chaos.mjs"),
                replay_host(projection),
            );
            (plain, chaos)
        })
        .await
        .expect("join both migration replays");
        assert_read_only_replay(&replay);
        assert_read_only_replay(&chaos);
        assert_eq!(replay.report, Some(live_report.clone()));
        let final_fold = chaos
            .calls
            .last()
            .expect("fold the complete journal after chaos");
        assert_eq!(final_fold["method"], "fold");
        assert_eq!(final_fold["params"], json!({"journal":RUN,"after":0}));
        let chaos = chaos.report.expect("migration commits under chaos");
        assert_eq!(chaos["settled"], live_report["settled"]);
        let layouts = chaos["rendered"]
            .as_array()
            .expect("committed migration layouts");
        assert!(
            layouts.len() >= 2 && layouts.iter().all(|layout| layout == &expected),
            "{chaos}"
        );
        assert_eq!(chaos["issues"], json!([]));
        assert!(
            chaos["remounts"].as_u64().is_some_and(|count| count >= 2),
            "{chaos}"
        );
        assert!(
            chaos["suspensions"].as_u64().is_some_and(|count| count > 0),
            "{chaos}"
        );
        assert_eq!(chaos["entries"], expected_journal);
        assert_eq!(
            *sink.lock().expect("merge delivery log"),
            expected_deliveries
        );
        assert_eq!(model.requests(), requests);
        assert_eq!(
            ledger
                .attempts(RUN)
                .await
                .expect("usage after both replays"),
            attempts
        );
    });
}
