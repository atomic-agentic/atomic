// SPDX-License-Identifier: Apache-2.0

//! Test-only approval workflow and a counting sink for Fix CI's local landing.

use super::{CODEX_FIXTURE_JOURNAL as RUN, ScriptedHost, hosted_journal};
use atomic_core::{
    git::{Repo, Signature},
    testing::Reply,
    worktree::{StepCommit, Worktree, Worktrees},
};
use atomic_durable::{
    DurableRuntime, Durare, DurareContext, RunStatus,
    gate::{
        self, DecideError, DecisionCommand, Deployment, Gate, GateSpec, HumanCredential, OnTimeout,
        Principal, Resolution, Tier, Verdict,
    },
    renderer_journal::Projection,
};
use atomic_graph::store::Lease;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const WORKFLOW: &str = "fix-ci-fixture-landing";
const LANDING_RUN: &str = "renderer-codex-land";
const STEP: &str = "land";
const TITLE: &str = "Land the reviewed Fix CI tree";
const OPERATION: &str = "renderer-codex/land";
const OPERATOR: &str = "fix-ci-operator";
const SECRET: &str = "fixture-only credential";
const FILE: &str = "src/fixture.ts";
const BROKEN: &str = "export const value = 1;\n";
const FIXED: &str = "export const value = 2;\n";
const TEST: &str = "the fixture value is two";
const TEST_OUTPUT: &str = "expected fixture value 2";
pub(super) const WORKTREE: &str = "value-r0";
pub(super) const REPAIR_REPLY: &str = "Fixed the fixture value.";

async fn approve(ctx: DurareContext, show: Value) -> atomic_durable::Result<Resolution> {
    gate::gate(
        &ctx,
        STEP,
        GateSpec {
            workflow: WORKFLOW.into(),
            title: TITLE.into(),
            show,
            evidence: Vec::new(),
            approvers: gate::resolve(
                STEP,
                None,
                &Deployment::Local {
                    operator: Principal::local(OPERATOR),
                },
            )
            .expect("resolve fixture operator"),
            tier: Tier::High,
            timeout: Some(Duration::from_secs(20)),
            on_timeout: OnTimeout::Reject,
            question: None,
        },
    )
    .await
}

pub(super) fn register(runtime: &mut Durare) {
    runtime.register(WORKFLOW, approve);
}

#[derive(Clone)]
pub(super) struct Landing {
    reviewed: Arc<OnceLock<Reviewed>>,
    calls: Arc<AtomicUsize>,
}

#[derive(Debug)]
struct Reviewed {
    commit: String,
    tree: String,
    diff: String,
}

impl Landing {
    pub(super) fn pending() -> Self {
        Self {
            reviewed: Arc::new(OnceLock::new()),
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(super) fn fixture(root: &Path) -> Self {
        let (trees, base) = super::hosted_until::fixture_worktrees(root, &[(FILE, BROKEN)]);
        let work = trees
            .prepare(RUN, "reviewed-integration", &base)
            .expect("prepare reviewed integration");
        std::fs::write(work.path.join(FILE), FIXED).expect("write the fixture change");
        let checkpoint = trees
            .commit(&work, "Fixture change", &Signature::default())
            .expect("commit fixture change");
        let landing = Self::pending();
        landing.set_reviewed(trees.repo(), &base, &checkpoint.commit);
        landing
    }

    fn set_reviewed(&self, repo: &Repo, base: &str, commit: &str) {
        self.reviewed
            .set(Reviewed {
                tree: repo.tree_of(commit).expect("reviewed tree"),
                diff: repo
                    .review_diff(base, commit)
                    .expect("diff of the reviewed commit"),
                commit: commit.to_owned(),
            })
            .expect("record one integration commit for review");
    }

    fn reviewed(&self) -> &Reviewed {
        self.reviewed.get().expect("merged fixture before review")
    }

    pub(super) fn diff(&self) -> &str {
        &self.reviewed().diff
    }

    pub(super) fn tree(&self) -> &str {
        &self.reviewed().tree
    }

    fn key() -> Value {
        json!([{"name": RUN}, {"name": STEP}])
    }

    fn tool() -> Value {
        json!({"name": "git.land", "binding": {"repo": "workspace", "into": "main"}})
    }

    fn input(&self) -> Value {
        json!({"message": "fix: failing tests", "skipped": [], "tree": self.tree(), "unresolved": []})
    }

    fn show(&self) -> Value {
        json!({"journal": RUN, "key": Self::key(), "tool": Self::tool(), "input": self.input(),
               "reviewedCommit": self.reviewed().commit})
    }

    pub(super) fn assert_landed_once(&self) {
        assert_eq!(self.calls.load(Ordering::Relaxed), 1);
    }

    pub(super) fn result(&self) -> Value {
        json!({"status": "committed", "sha": self.reviewed().commit})
    }

    pub(super) async fn drive_operator(&self, runtime: &Durare) {
        let credential = HumanCredential::new(Principal::local(OPERATOR), SECRET);
        gate::enroll(runtime, &credential)
            .await
            .expect("enroll the fixture human operator");
        let gate_id = gate::gate_id(LANDING_RUN, STEP);
        let opened = tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                if let Some(gate) = gate::find(runtime, &gate_id)
                    .await
                    .expect("read landing gate")
                {
                    break gate;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the renderer opened a landing gate after review");
        assert_eq!(opened.title, TITLE);
        assert_eq!(
            opened.show,
            self.show(),
            "operator sees the exact frozen landing"
        );
        assert_eq!(
            opened.proposal,
            gate::proposal_digest(TITLE, &self.show(), &[])
        );
        assert!(opened.resolution.is_none());
        assert_eq!(
            self.calls.load(Ordering::Relaxed),
            0,
            "the sink waits for approval"
        );

        let command = DecisionCommand {
            command_id: "approve-renderer-fix-ci".into(),
            gate: gate_id,
            verdict: Verdict::Approve,
            comment: None,
            proposal: opened.proposal,
            answer: None,
        };
        for (which, drift) in self.changed_proposals() {
            let mismatched = DecisionCommand {
                command_id: format!("reject-stale-fix-ci-{which}"),
                proposal: gate::proposal_digest(TITLE, &drift, &[]),
                ..command.clone()
            };
            assert!(
                matches!(
                    gate::decide(runtime, &credential, mismatched).await,
                    Err(DecideError::ProposalChanged { .. })
                ),
                "a decision cannot approve changed {which}"
            );
            assert_eq!(self.calls.load(Ordering::Relaxed), 0);
        }
        let decided = gate::decide(runtime, &credential, command)
            .await
            .expect("the enrolled operator approves the frozen proposal");
        assert_eq!(decided.by, Principal::local(OPERATOR));
        assert_eq!(decided.verdict, Verdict::Approve);
    }

    pub(super) async fn propose(
        &self,
        runtime: &Durare,
        lease: &Lease,
        projection: &Projection,
        call: &Value,
    ) -> Value {
        let params = &call["params"];
        assert_eq!(
            params,
            &json!({"journal": RUN, "epoch": lease.epoch, "key": Self::key(), "tool": Self::tool(), "input": self.input()}),
            "renderer proposed a different operation from the reviewed tree"
        );
        assert!(
            !projection
                .entries()
                .iter()
                .any(|entry| entry["kind"] == "proposal" && entry["key"] == Self::key())
        );
        let entry = ScriptedHost {
            entries: projection.entries().to_vec(),
        }
        .record(
            params,
            json!({
                "key": Self::key(), "kind": "proposal", "payload": self.proposal_payload(),
            }),
        );
        hosted_journal::append(runtime, lease, call, projection.head(), vec![entry]).await;
        runtime
            .start(WORKFLOW, LANDING_RUN, self.show())
            .await
            .expect("start the registered gate workflow");
        json!({"status": "new", "stage": "gated", "operationId": OPERATION, "gateId": gate::gate_id(LANDING_RUN, STEP)})
    }

    fn proposal_payload(&self) -> Value {
        let input: std::collections::BTreeMap<String, Value> =
            serde_json::from_value(self.input()).expect("landing input object");
        let canonical = serde_json::to_vec(&input).expect("canonical landing input");
        json!({"tool": Self::tool(), "inputHash": format!("sha256:{:x}", Sha256::digest(canonical)),
               "operationId": OPERATION})
    }

    fn changed_proposals(&self) -> [(&'static str, Value); 2] {
        let mut input = self.show();
        input["input"]["tree"] = json!("replacement-tree");
        let mut binding = self.show();
        binding["tool"]["binding"]["into"] = json!("other-branch");
        [("input", input), ("binding", binding)]
    }

    fn deliver(&self, gate: &Gate, show: &Value) -> Result<(), &'static str> {
        if !gate.resolution.as_ref().is_some_and(Resolution::approved) || gate.show != *show {
            return Err("landing does not match the approved tool and input");
        }
        assert_eq!(
            self.calls.fetch_add(1, Ordering::Relaxed),
            0,
            "duplicate landing"
        );
        Ok(())
    }

    pub(super) async fn publish_outcome(
        &self,
        runtime: &Durare,
        lease: &Lease,
        projection: &Projection,
    ) -> bool {
        let entries = projection.entries();
        let Some(proposal) = entries
            .iter()
            .find(|entry| entry["kind"] == "proposal" && entry["key"] == Self::key())
        else {
            return false;
        };
        if entries
            .iter()
            .any(|entry| entry["kind"] == "outcome" && entry["key"] == Self::key())
            || runtime
                .status(LANDING_RUN)
                .await
                .expect("gate workflow status")
                != Some(RunStatus::Succeeded)
        {
            return false;
        }
        assert_eq!(proposal["payload"], self.proposal_payload());
        let resolution = runtime
            .result::<Resolution>(LANDING_RUN)
            .await
            .expect("receive the actual workflow decision");
        let gate_id = gate::gate_id(LANDING_RUN, STEP);
        let opened = gate::find(runtime, &gate_id)
            .await
            .expect("read the approved gate")
            .expect("gate remains durable");
        assert_eq!(opened.resolution.as_ref(), Some(&resolution));

        for (_, changed) in self.changed_proposals() {
            assert_eq!(
                self.deliver(&opened, &changed),
                Err("landing does not match the approved tool and input")
            );
        }
        assert_eq!(self.calls.load(Ordering::Relaxed), 0);
        self.deliver(&opened, &self.show())
            .expect("dispatch the exact approved operation");

        let params = json!({"journal": RUN, "epoch": lease.epoch});
        let entry = ScriptedHost { entries: entries.to_vec() }.record(&params, json!({
            "key": Self::key(), "kind": "outcome",
            "payload": {"status": "done", "outcomeId": "renderer-codex-land-complete", "value": {"sha": self.reviewed().commit}}
        }));
        hosted_journal::append(
            runtime,
            lease,
            &json!({"id": "fix-ci-landing-outcome"}),
            projection.head(),
            vec![entry],
        )
        .await;
        true
    }

    pub(super) fn hold(&self, params: &Value, projection: &Projection) -> Value {
        assert_eq!(params["key"], Self::key());
        assert_eq!(params["held"], true);
        assert!(
            projection
                .entries()
                .iter()
                .any(|entry| entry["kind"] == "outcome" && entry["key"] == Self::key())
        );
        json!({"stage":"done"})
    }
}

fn committed_fixture(repo: &Repo, commit: &str) -> String {
    let entries = repo.entries(commit).expect("committed fixture files");
    let [file] = entries.as_slice() else {
        panic!("expected only the fixture file: {entries:?}");
    };
    assert_eq!(file.path, FILE);
    String::from_utf8(
        repo.blob_by_id(&file.id)
            .expect("committed fixture contents"),
    )
    .expect("UTF-8 fixture")
}

pub(super) struct Repair {
    trees: Worktrees,
    base: String,
    checkpoint: Option<StepCommit>,
    merged: bool,
}

impl Repair {
    pub(super) fn fixture(root: &Path) -> Self {
        let (trees, base) = super::hosted_until::fixture_worktrees(root, &[(FILE, BROKEN)]);
        Self {
            trees,
            base,
            checkpoint: None,
            merged: false,
        }
    }

    pub(super) fn script() -> Vec<Reply> {
        vec![
            Reply::Tool {
                name: "exec_command".into(),
                arguments: json!({
                    "cmd": format!("printf '%s' '{}' > '{}'", FIXED, FILE),
                    "yield_time_ms": 20000,
                }),
            },
            Reply::Text(REPAIR_REPLY.into()),
        ]
    }

    pub(super) fn turn_key() -> Value {
        json!([{"name": RUN}, {"name": "coders", "attempt": 0}, {"name": WORKTREE}, {"name": "coder"},
            {"name": "$turn", "id": "1"}])
    }

    fn merge_key() -> Value {
        json!([{"name": RUN}, {"name": "merge", "attempt": 0}])
    }

    pub(super) fn prepare(&self, params: &Value) -> Worktree {
        assert_eq!(params["key"], Self::turn_key());
        assert_eq!(params["agent"]["worktree"], WORKTREE);
        assert!(params.get("after").is_none());
        assert!(self.checkpoint.is_none());
        self.trees
            .prepare(RUN, WORKTREE, &self.base)
            .expect("prepare repair worktree")
    }

    pub(super) fn checkpoint(&mut self, worktree: &Worktree) -> &StepCommit {
        assert!(self.checkpoint.is_none());
        let checkpoint = self
            .trees
            .commit(worktree, REPAIR_REPLY, &Signature::default())
            .expect("checkpoint the real Codex repair");
        assert_eq!(checkpoint.base, self.base);
        assert_eq!(
            self.trees
                .repo()
                .parents(&checkpoint.commit)
                .expect("parents of the repair commit")
                .as_slice(),
            std::slice::from_ref(&self.base)
        );
        assert_eq!(
            committed_fixture(self.trees.repo(), &checkpoint.commit),
            FIXED
        );
        self.checkpoint.insert(checkpoint)
    }

    pub(super) fn read(&self, params: &Value) -> Option<Value> {
        if *params
            == json!({"journal": RUN, "connector": "named", "name": "ci.junit-failures",
                            "args": {"command": ["deno", "test", "--reporter=junit"]}})
        {
            let value = if self.merged {
                assert_eq!(self.fixed_contents(), FIXED);
                json!([])
            } else {
                assert!(self.checkpoint.is_none());
                assert_eq!(committed_fixture(self.trees.repo(), &self.base), BROKEN);
                json!([{"id": "value", "name": TEST, "output": TEST_OUTPUT, "relatedPaths": [FILE]}])
            };
            return Some(json!({"connector": "named", "value": value}));
        }
        if *params == json!({"journal": RUN, "connector": "files", "paths": [FILE]}) {
            let content = committed_fixture(self.trees.repo(), &self.base);
            assert_eq!(content, BROKEN);
            return Some(
                json!({"connector": "files", "files": [{"path": FILE, "content": content}]}),
            );
        }
        if *params
            == json!({"journal": RUN, "connector": "shell",
                            "args": ["deno", "test", "--filter", TEST], "worktree": WORKTREE})
        {
            assert!(!self.merged);
            assert_eq!(self.fixed_contents(), FIXED);
            return Some(json!({"connector": "shell", "code": 0, "stdout": "", "stderr": ""}));
        }
        None
    }

    fn fixed_contents(&self) -> String {
        let commit = &self
            .checkpoint
            .as_ref()
            .expect("repair was checkpointed")
            .commit;
        committed_fixture(self.trees.repo(), commit)
    }

    pub(super) async fn merge(
        &mut self,
        landing: &Landing,
        runtime: &Durare,
        lease: &Lease,
        projection: &Projection,
        call: &Value,
    ) -> Value {
        let checkpoint = self.checkpoint.as_ref().expect("repair before merge");
        let tool =
            json!({"name": "git.merge", "binding": {"repo": "workspace", "into": "integration"}});
        let input = json!({"commits": [checkpoint.commit]});
        let params = &call["params"];
        assert_eq!(
            params,
            &json!({"journal": RUN, "epoch": lease.epoch,
                                  "key": Self::merge_key(), "tool": tool, "input": input})
        );
        assert!(!self.merged, "merge only the one repair commit");
        assert!(
            projection
                .entries()
                .iter()
                .any(|entry| entry["kind"] == "turn"
                    && entry["key"] == Self::turn_key()
                    && entry["payload"]["commit"] == checkpoint.commit)
        );
        assert_eq!(self.fixed_contents(), FIXED);
        let operation = "renderer-codex/merge";
        let mut host = ScriptedHost {
            entries: projection.entries().to_vec(),
        };
        // The input is one field with one exact commit, so its JSON is canonical.
        let input_hash = format!("sha256:{:x}", Sha256::digest(input.to_string()));
        let proposal = host.record(
            params,
            json!({"key": Self::merge_key(), "kind": "proposal",
            "payload": {"tool": tool, "inputHash": input_hash, "operationId": operation}}),
        );
        let outcome = host.record(params, json!({"key": Self::merge_key(), "kind": "outcome",
            "payload": {"status": "done", "outcomeId": operation, "value": {"commit": checkpoint.commit}}}));
        hosted_journal::append(
            runtime,
            lease,
            call,
            projection.head(),
            vec![proposal, outcome],
        )
        .await;
        landing.set_reviewed(self.trees.repo(), &self.base, &checkpoint.commit);
        self.merged = true;
        json!({"status": "new", "stage": "done", "operationId": operation})
    }

    pub(super) fn merge_hold(params: &Value, projection: &Projection) -> Option<Value> {
        if params["key"] != Self::merge_key() {
            return None;
        }
        assert_eq!(params["held"], true);
        assert!(
            projection
                .entries()
                .iter()
                .any(|entry| entry["kind"] == "outcome" && entry["key"] == Self::merge_key())
        );
        Some(json!({"stage": "done"}))
    }
}
