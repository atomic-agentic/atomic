// SPDX-License-Identifier: Apache-2.0

use super::{
    CODEX_FIXTURE_JOURNAL as RUN, RENDERER_GRAPH, Run, Scratch, ScriptedHost, hosted_journal,
};
use atomic_app::metering::RunBudget;
use atomic_core::{
    Sandbox,
    budget::{Budget, BudgetSettings, CallBound},
    codex::{CodexPaths, ModelEndpoint, StateGuard, TurnSpec},
    git::{Git, Signature},
    renderer_child::CHANNEL_MESSAGE_LIMIT,
    runtime::{Artifacts, CodexRuntime},
    testing::{FakeModel, Reply, on_codex_runtime, run_hosted_renderer_conversation},
    usage::Metering,
    worktree::Worktrees,
};
use atomic_durable::{
    DurableRuntime, Durare,
    renderer_journal::{FoldPage, Projection},
};
use atomic_exec::{Backend, LocalBackend};
use atomic_graph::renderer_admission::TurnAuthority;
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Arc, time::Duration};
use tokio::sync::{Mutex, mpsc};

const FIXTURE_WORKTREE: &str = "until-fixture";
const MARKER: &str = "repair.txt";
const FAILURE: &str = "fixture test failed: expected repair.txt to contain repaired";
const FIRST: &str = "I have an initial approach.";
const SECOND: &str = "The fixture repair is complete.";

fn renderer(answer: impl FnMut(&Value) -> Result<Value, &'static str> + Send + 'static) -> Run {
    const ENTRY: &str = "atomic-renderer:///codex-until.mjs";
    let graph: Value = serde_json::from_str(RENDERER_GRAPH).expect("captured graph");
    let mut modules = graph["modules"].as_object().expect("modules").clone();
    modules.insert(ENTRY.into(), include_str!("codex_until.mjs").into());
    super::run_graph(ENTRY, modules, answer)
}

fn fold(projection: &Projection, epoch: i64, params: &Value) -> Result<Value, &'static str> {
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
        .fold(epoch, after, page, CHANNEL_MESSAGE_LIMIT)
        .map_err(|(_, reason)| reason)
}

pub(super) fn fixture_worktrees(root: &Path, files: &[(&str, &str)]) -> (Worktrees, String) {
    let git = Git::find().expect("git");
    let source = root.join("base");
    fs::create_dir(&source).expect("fixture repository directory");
    let run_git = |args: &[&str]| {
        let output = std::process::Command::new(git.program())
            .current_dir(&source)
            .args(args)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("bootstrap fixture repository");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run_git(&["init", "--quiet", "--template="]);
    for (path, body) in files {
        let path = source.join(path);
        fs::create_dir_all(path.parent().expect("fixture file parent")).expect("fixture directory");
        fs::write(path, body).expect("fixture file");
    }
    if !files.is_empty() {
        run_git(&["add", "--all"]);
    }
    run_git(&[
        "-c",
        "user.name=Atomic",
        "-c",
        "user.email=atomic@localhost",
        "commit",
        "--allow-empty",
        "--no-gpg-sign",
        "--quiet",
        "-m",
        "Fixture base",
    ]);
    let trees =
        Worktrees::open_at(&source, root.join("worktrees")).expect("open fixture worktrees");
    let base = trees.pin_base(RUN, "HEAD").expect("pin fixture base");
    (trees, base)
}

pub(super) fn run() {
    on_codex_runtime(async {
        let scratch = Scratch(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "atomic-renderer-until-{:016x}",
            getrandom::u64().expect("fixture directory nonce")
        )));
        fs::create_dir(&scratch.0).expect("create fixture root");
        let root = fs::canonicalize(&scratch.0).expect("resolve fixture root");
        fs::create_dir(root.join("bin")).expect("fixture helpers");
        fs::create_dir(root.join("codex")).expect("private Codex home");
        let helper = root.join("bin/codex-linux-sandbox");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_atomic"), &helper).expect("sandbox helper");
        let (trees, base) = fixture_worktrees(&root, &[]);
        let mut worktree = trees
            .prepare(RUN, FIXTURE_WORKTREE, &base)
            .expect("open fixture worktree");
        let model = FakeModel::start(vec![
            Reply::Text(FIRST.into()),
            Reply::Tool {
                name: "exec_command".into(),
                arguments: json!({"cmd": format!("printf 'repaired\\n' > {MARKER}"), "yield_time_ms": 20000}),
            },
            Reply::Text(SECOND.into()),
        ])
        .await
        .expect("scripted Codex endpoint");
        let backend = Backend::connect(LocalBackend::in_dir(root.join("scratch")))
            .expect("local execution backend");
        let mut runtime = CodexRuntime {
            paths: CodexPaths::with_helpers(env!("CARGO_BIN_EXE_atomic").into(), helper),
            codex_home: root.join("codex"),
            cwd: worktree.path.clone(),
            endpoint: ModelEndpoint {
                base_url: model.base_url(),
                model: "gpt-5".into(),
                api_key_env: None,
                sign_in: None,
            },
            defaults: Default::default(),
            artifacts: Artifacts::none(),
            meter: Metering::none(),
            guard: StateGuard::NoProjectState,
            caches: None,
            sessions: None,
        };
        let database = root.join("journal.sqlite");
        let (journal, lease) = hosted_journal::start(&database, None).await;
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
        let (commands, mut requests) = mpsc::channel::<(TurnSpec, Metering)>(1);
        let (completed, mut reports) = mpsc::unbounded_channel();
        let session = tokio::spawn(async move {
            let (first, meter) = requests.recv().await.expect("first renderer turn");
            runtime.meter = meter;
            let requests = Arc::new(Mutex::new(requests));
            run_hosted_renderer_conversation(&runtime, &backend, &first, move |output, report| {
                let receiver = requests.clone();
                let sent = completed.send((output, report));
                async move {
                    sent.ok()?;
                    receiver.lock().await.recv().await
                }
            })
            .await
            .expect("run the hosted renderer conversation")
        });
        let epoch = lease.epoch;
        let recorder = journal.clone();
        let executor = tokio::runtime::Handle::current();
        let child = tokio::task::spawn_blocking(move || {
            let mut previous: Option<Value> = None;
            renderer(move |call| {
                let params = &call["params"];
                let method = call["method"].as_str();
                if method == Some("hello") {
                    return Ok(json!({"protocol": 1, "host": "durare-until-test"}));
                }
                assert_eq!(params["journal"], RUN);
                let (projection, steps) = executor.block_on(hosted_journal::project(&recorder));
                let head = projection.head();
                let mut host = ScriptedHost {
                    entries: projection.entries().to_vec(),
                };
                match method {
                    Some("fold") => return fold(&projection, lease.epoch, params),
                    Some("read") => {
                        assert_eq!(
                            params,
                            &json!({"journal": RUN, "connector": "named", "name": "fixture.test", "args": {}})
                        );
                        let passed = match fs::read_to_string(worktree.path.join(MARKER)) {
                            Ok(value) => value == "repaired\n",
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                            Err(error) => panic!("could not read the fixture test file: {error}"),
                        };
                        let value = if passed {
                            json!({"passed": true})
                        } else {
                            json!({"passed": false, "failure": FAILURE})
                        };
                        return Ok(json!({"connector": "named", "value": value}));
                    }
                    Some("append") => {
                        host.answer(call)?;
                    }
                    Some("turn") => {
                        assert_eq!(params["agent"]["sandbox"], "workspace-write");
                        assert_eq!(params["agent"]["worktree"], FIXTURE_WORKTREE);
                        assert_eq!(params.get("after"), previous.as_ref(), "live checkpoint anchor");
                        let requests = params["key"].as_array().expect("turn key");
                        let position = requests.last().expect("turn position")["id"].clone();
                        assert!(
                            (position == "1" && previous.is_none())
                                || (position == "2" && previous.is_some()),
                            "renderer should need exactly one retry"
                        );
                        let step = hosted_journal::turn_input_step(&steps, &params["key"]);
                        let authority = TurnAuthority::new(lease.clone(), RUN.into(), projection, params.clone())
                            .expect("bind the next turn to the Durare journal and graph lease");
                        let (meter, admitted) =
                            budget.renderer_meter(&step, &atom, authority.clone(), recorder.clone());
                        let spec = TurnSpec {
                            developer_instructions: Some(params["agent"]["instructions"].as_str()
                                .expect("frozen instructions").to_owned()),
                            prompt: params["input"].as_str().expect("frozen input").to_owned(),
                            sandbox: Sandbox::WorkspaceWrite,
                            ..TurnSpec::default()
                        };
                        let (output, report) = executor.block_on(async {
                            commands.send((spec, meter)).await.expect("give Codex the next authorized turn");
                            tokio::time::timeout(Duration::from_secs(25), reports.recv())
                                .await.expect("hosted turn deadline").expect("hosted turn result")
                        });
                        assert_eq!(admitted.decline(), None);
                        assert_eq!(report.turns.to_string(), position.as_str().expect("turn position"));
                        assert_eq!(output, if previous.is_none() { FIRST } else { SECOND });
                        if let Some(anchor) = &previous {
                            assert_eq!(report.thread_id, anchor["threadId"]);
                            assert_ne!(report.last_turn_id.as_deref(), anchor["turnId"].as_str());
                        }
                        let turn_id = report.last_turn_id.expect("completed Codex turn id");
                        let attempt_id = authority.request_id().expect("turn usage request id");
                        let attempts = executor.block_on(recorder.ledger().attempts(RUN))
                            .expect("read settled Codex usage");
                        let attempt = attempts.iter().find(|attempt| attempt.request == attempt_id)
                            .expect("the exact turn's ledger attempt");
                        assert_eq!(attempt.state, "settled");
                        let (input, output_tokens) = attempt.usage.expect("provider usage delta");
                        // The scripted endpoint reports one input and one output token per request.
                        // The second turn makes two requests because it runs the repair tool.
                        let (delta, total) = if previous.is_none() { (1, 1) } else { (2, 3) };
                        assert_eq!((input, output_tokens), (delta, delta));
                        assert_eq!((report.input_tokens, report.output_tokens), (total, total));

                        let commit = trees.commit(&worktree, "Checkpoint renderer turn", &Signature::default())
                            .expect("record actual worktree commit");
                        if previous.is_some() {
                            let entries = trees.repo().entries(&commit.commit).expect("committed repair tree");
                            let [file] = entries.as_slice() else { panic!("expected one repaired file: {entries:?}"); };
                            assert_eq!(file.path, MARKER);
                            let recorded = trees.repo().blob_by_id(&file.id).expect("read the committed repair");
                            assert_eq!(recorded, b"repaired\n");
                            assert_eq!(trees.repo().parents(&commit.commit).expect("repair commit parent").as_slice(), std::slice::from_ref(&commit.base));
                        }
                        host.record(params, json!({
                            "key": params["key"], "kind": "turn",
                            "payload": {"status": "completed", "threadId": report.thread_id, "turnId": turn_id,
                                "baseCommit": commit.base, "commit": commit.commit, "output": output,
                                "usage": {"inputTokens": input, "outputTokens": output_tokens}},
                        }));
                        previous = Some(json!({"threadId": report.thread_id, "turnId": turn_id, "commit": commit.commit}));
                        worktree.base = commit.commit;
                    }
                    _ => return Err("unexpected native until fixture call"),
                }
                let entries = host.entries.split_off(usize::try_from(head).expect("fixture head"));
                let reply = executor.block_on(hosted_journal::append(&recorder, &lease, call, head, entries));
                if method == Some("turn") {
                    Ok(json!({"status": "started"}))
                } else {
                    Ok(reply)
                }
            })
        })
        .await
        .expect("join renderer host");
        assert!(child.status.success(), "{}", child.stderr);
        let (output, report) = session.await.expect("join the completed hosted session");
        assert_eq!(output, SECOND);
        assert_eq!(report.turns, 2);
        let mut rendered = child.report.expect("renderer report");
        assert_eq!(rendered["errors"], json!([]), "{rendered}");
        assert_eq!(rendered["issues"], json!([]), "{rendered}");
        assert_eq!(rendered["storeErrors"], json!([]), "{rendered}");
        assert_eq!(rendered["callbacks"], 1, "{rendered}");
        assert_eq!(rendered["settled"]["status"], "done", "{rendered}");
        assert_eq!(
            rendered["settled"]["output"]["output"], SECOND,
            "{rendered}"
        );
        assert_eq!(
            child
                .calls
                .iter()
                .filter(|call| call["method"] == "read")
                .count(),
            2
        );
        assert_eq!(
            child
                .calls
                .iter()
                .filter(|call| call["method"] == "turn")
                .count(),
            2
        );

        let (projection, ledger) = hosted_journal::reopen_finished(journal, &database).await;
        let turns: Vec<_> = projection
            .entries()
            .iter()
            .filter(|entry| entry["kind"] == "turn")
            .collect();
        let [first, second] = turns.as_slice() else {
            panic!("expected exactly two durable turns: {turns:#?}");
        };
        let (first, second) = (&first["payload"], &second["payload"]);
        assert_eq!(first["baseCommit"], base);
        assert_eq!(first["threadId"], second["threadId"]);
        assert_eq!(first["commit"], second["baseCommit"]);
        assert_eq!(second["turnId"].as_str(), report.last_turn_id.as_deref());
        assert_eq!(second["commit"], rendered["settled"]["output"]["commit"]);
        let tree: Value = serde_json::from_str(
            rendered["rendered"]
                .as_str()
                .expect("committed terminal prompt"),
        )
        .expect("decode the committed terminal prompt");
        assert_eq!(
            tree,
            json!({"status": "done", "output": SECOND, "commit": second["commit"]})
        );
        let attempts = ledger
            .attempts(RUN)
            .await
            .expect("durable Codex turn attempts");
        let [a, b] = attempts.as_slice() else {
            panic!("expected two metered turns: {attempts:#?}");
        };
        assert_ne!(a.request, b.request);
        assert!(attempts.iter().all(|attempt| attempt.state == "settled"));
        let requests = model.requests();
        assert_eq!(
            requests.len(),
            3,
            "two turns, with a tool call in the second"
        );
        assert!(requests[1]["input"].to_string().contains(FAILURE));

        let entries = projection.entries().to_vec();
        let replay = tokio::task::spawn_blocking(move || {
            renderer(move |call| match call["method"].as_str() {
                Some("hello") => Ok(json!({"protocol": 1, "host": "durare-until-replay"})),
                Some("fold") => {
                    let params = &call["params"];
                    assert_eq!(params["journal"], RUN);
                    fold(&projection, epoch, params)
                }
                _ => Err("completed until replay must use the journal only"),
            })
        })
        .await
        .expect("join replacement renderer");
        assert!(replay.status.success(), "{}", replay.stderr);
        let [hello, initial_fold, later @ ..] = replay.calls.as_slice() else {
            panic!(
                "replacement renderer did not open the journal: {:?}",
                replay.calls
            );
        };
        assert_eq!(hello["method"], "hello");
        assert_eq!(initial_fold["method"], "fold");
        assert_eq!(initial_fold["params"]["page"], json!({}));
        assert!(
            later.iter().all(|call| call["method"] == "fold"),
            "{:?}",
            replay.calls
        );
        rendered["callbacks"] = json!(0);
        assert_eq!(replay.report, Some(rendered));

        let reader = Durare::sqlite(&database)
            .await
            .expect("reopen after replay");
        let (after, _) = hosted_journal::project(&reader).await;
        assert_eq!(after.entries(), entries.as_slice());
        assert_eq!(after.snapshot_up_to(), Some(after.head()));
        assert_eq!(
            ledger.attempts(RUN).await.expect("usage after replay"),
            attempts
        );
        assert_eq!(model.requests(), requests, "replay sent no model request");
    });
}
