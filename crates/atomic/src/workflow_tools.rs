// SPDX-License-Identifier: Apache-2.0

//! `workflow_start` and `workflow_status`: the atomic server's workflow
//! tools, which a codex atom's turn is given only when its file lists them in
//! `tools.atomic`.
//!
//! `workflow_start` starts nothing itself. It checks the workflow against
//! the ones the calling atom's file lists, and the input against the
//! workflow's full input schema, and records a start in the attempt's own
//! list, which is checkpointed with the attempt's candidate. The run that
//! holds the step starts each recorded workflow only once the step's result
//! is accepted, after its review and any repair round, under the id the tool
//! returned: `<run>+start.<step>.<attempt>.<n>`. So a replayed step starts
//! nothing twice, a rejected or failed attempt starts nothing, and a run that
//! stops first starts nothing. The started run's input is the workflow's
//! input, `external` data as every workflow's input is, never `team`; its
//! model calls and its commands' time are charged to the starting run's
//! budget as well as its own, so it cannot spend more than the starting run
//! has left. The same workflow and input asked again in one attempt is the
//! start already recorded.
//!
//! `workflow_status` reads where the calling run is, and where each run it
//! started is, by id. No other run: an id outside the calling run's own
//! `+start.` ids is refused, and a person's `--run-id` can never hold `+`.
//! A started run's failure is shown redacted and bounded.

use atomic_core::codex::{NativeToolHost, NativeToolSpec};
use atomic_durable::{RunReader, RunStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// The most workflows one attempt may record to start.
pub const MAX_STARTS: usize = 8;

/// Where a run's started runs' ids begin, after the run's own id.
pub const STARTED: &str = "+start.";

/// The most characters of a started run's failure `workflow_status` shows.
pub const MAX_ERROR_CHARS: usize = 2000;

/// One workflow an attempt asked to start.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StartIntent {
    /// The id the run gets.
    pub id: String,
    /// The workflow to start.
    pub workflow: String,
    /// Its input, checked against the workflow's input schema.
    pub input: Value,
}

/// One attempt's workflow tools.
pub struct WorkflowTools {
    /// The calling run.
    run: String,
    /// The calling step, and its attempt's position.
    step: String,
    attempt: u32,
    /// The workflows the calling atom lists, with each one's input schema,
    /// as the run pinned them; `None` for a listed workflow the run did not
    /// pin, which is refused.
    startable: BTreeMap<String, Option<Value>>,
    /// Whether the atom lists `workflow_status`.
    status: bool,
    /// Whether it lists `workflow_start`.
    start: bool,
    runs: Option<RunReader>,
    intents: Mutex<Vec<StartIntent>>,
}

impl std::fmt::Debug for WorkflowTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowTools")
            .field("run", &self.run)
            .field("step", &self.step)
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

impl WorkflowTools {
    /// The workflow tools `declared` names (`workflow_start`,
    /// `workflow_status`), for attempt `attempt` of step `step` in run `run`:
    /// `listed` are the workflows the atom may start, each with its input
    /// schema from `pinned`, the workflows the run pinned. `None` when
    /// `declared` names neither.
    pub fn new(
        run: &str,
        step: &str,
        attempt: u32,
        declared: &[String],
        listed: &[String],
        pinned: &BTreeMap<String, Value>,
        runs: Option<RunReader>,
    ) -> Option<Self> {
        let start = declared.iter().any(|d| d == "workflow_start");
        let status = declared.iter().any(|d| d == "workflow_status");
        if !start && !status {
            return None;
        }
        Some(Self {
            run: run.to_owned(),
            step: step.to_owned(),
            attempt,
            // Only the workflows this atom lists, not every one the run
            // pinned for its atoms.
            // `scripts/controls/workflow-start-listed.row` switches this off.
            startable: listed
                .iter()
                .map(|name| (name.clone(), pinned.get(name).cloned()))
                .collect(),
            status,
            start,
            runs,
            intents: Mutex::default(),
        })
    }

    /// What the attempt asked to start, in order: checkpointed with its
    /// candidate.
    pub fn intents(&self) -> Vec<StartIntent> {
        self.intents.lock().map(|i| i.clone()).unwrap_or_default()
    }

    fn workflow_start(&self, arguments: Value) -> Result<Value, String> {
        let object = arguments
            .as_object()
            .ok_or("workflow_start's argument is an object")?;
        if object.keys().any(|k| k != "workflow" && k != "input") {
            return Err("workflow_start takes `workflow` and `input`".into());
        }
        let workflow = object
            .get("workflow")
            .and_then(Value::as_str)
            .ok_or("`workflow` is the name of a workflow")?;
        let input = object.get("input").cloned().unwrap_or(Value::Null);
        let Some(pinned) = self.startable.get(workflow) else {
            let mut names: Vec<&str> = self.startable.keys().map(String::as_str).collect();
            names.sort_unstable();
            return Err(format!(
                "`{workflow}` is not a workflow this atom may start; it may start {}",
                names.join(", ")
            ));
        };
        let Some(schema) = pinned else {
            return Err(format!(
                "`{workflow}` was not pinned when this run started, so it cannot be started"
            ));
        };
        let validator = jsonschema::validator_for(schema)
            .map_err(|e| format!("`{workflow}`'s input schema: {e}"))?;
        // `scripts/controls/workflow-start-input.row` switches this off.
        if let Some(error) = validator.iter_errors(&input).next() {
            return Err(format!(
                "the input does not fit `{workflow}`'s input schema: {error} at {}",
                error.instance_path()
            ));
        }
        let mut intents = self
            .intents
            .lock()
            .map_err(|_| "the attempt's starts are not readable".to_owned())?;
        // The same start asked again, as a contract-repair turn of the same
        // attempt may, is the one already recorded.
        let again = intents
            .iter()
            .find(|i| i.workflow == workflow && i.input == input);
        // `scripts/controls/workflow-start-once.row` switches this off.
        if let Some(again) = again {
            return Ok(json!({
                "run_id": again.id,
                "started": false,
                "starts": "when this step's result is accepted",
            }));
        }
        // `scripts/controls/workflow-start-limit.row` switches this off.
        if intents.len() >= MAX_STARTS {
            return Err(format!(
                "an attempt may start at most {MAX_STARTS} workflows"
            ));
        }
        let id = format!(
            "{}{STARTED}{}.{}.{}",
            self.run,
            self.step,
            self.attempt,
            intents.len()
        );
        intents.push(StartIntent {
            id: id.clone(),
            workflow: workflow.to_owned(),
            input,
        });
        Ok(json!({
            "run_id": id,
            "started": false,
            "starts": "when this step's result is accepted",
        }))
    }

    async fn workflow_status(&self, arguments: Value) -> Result<Value, String> {
        let object = arguments
            .as_object()
            .ok_or("workflow_status's argument is an object")?;
        if object.keys().any(|k| k != "run_id") {
            return Err("workflow_status takes `run_id`".into());
        }
        let id = object
            .get("run_id")
            .and_then(Value::as_str)
            .ok_or("`run_id` is a run's id")?;
        if id == self.run {
            return Ok(json!({"run_id": id, "status": "running"}));
        }
        let own = id
            .strip_prefix(&self.run)
            .is_some_and(|rest| rest.starts_with(STARTED));
        // `scripts/controls/workflow-status-own.row` switches this off.
        if !own {
            return Err("workflow_status reads only this run and the runs it started".to_owned());
        }
        let runs = self
            .runs
            .as_ref()
            .ok_or("this run cannot read where runs are")?;
        let status = runs.status(id).await.map_err(|e| e.to_string())?;
        let (status, error) = match status {
            None => ("not started", None),
            Some(RunStatus::Pending) => ("running", None),
            Some(RunStatus::Succeeded) => ("succeeded", None),
            Some(RunStatus::Failed(error)) => ("failed", Some(error)),
            Some(RunStatus::Other(_)) => ("stopped", None),
        };
        let mut answer = json!({"run_id": id, "status": status});
        if let Some(error) = error {
            // A failure can quote what the run read: redacted, and bounded.
            // `scripts/controls/workflow-status-error-redacted.row` switches this off.
            let shown = atomic_core::redact::excerpt(&error, MAX_ERROR_CHARS);
            answer["error"] = Value::String(shown);
        }
        Ok(answer)
    }
}

impl NativeToolHost for WorkflowTools {
    fn specs(&self) -> Vec<NativeToolSpec> {
        let mut specs = Vec::new();
        if self.start {
            let mut names: Vec<&str> = self.startable.keys().map(String::as_str).collect();
            names.sort_unstable();
            specs.push(NativeToolSpec {
                name: "workflow_start",
                description: "Ask to start one of the workflows this atom may start. It starts \
                              once this step's result is accepted; the answer names its run.",
                parameters: json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["workflow", "input"],
                    "properties": {
                        "workflow": {"type": "string", "enum": names},
                        "input": {},
                    },
                }),
            });
        }
        if self.status {
            specs.push(NativeToolSpec {
                name: "workflow_status",
                description: "Where this run, or a run it started, is.",
                parameters: json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["run_id"],
                    "properties": {"run_id": {"type": "string", "minLength": 1, "maxLength": 512}},
                }),
            });
        }
        specs
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        arguments: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        Box::pin(async move {
            match name {
                // `scripts/controls/workflow-tools-declared-only.row` switches this off.
                "workflow_start" if self.start => self.workflow_start(arguments),
                "workflow_status" if self.status => self.workflow_status(arguments).await,
                _ => Err(format!("`{name}` is not one of this atom's tools")),
            }
        })
    }
}

/// Several hosts' tools as one host's: each tool is answered by the host
/// that lists it.
#[derive(Debug)]
pub struct Tools(pub Vec<Arc<dyn NativeToolHost>>);

impl NativeToolHost for Tools {
    fn specs(&self) -> Vec<NativeToolSpec> {
        self.0.iter().flat_map(|h| h.specs()).collect()
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        arguments: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        match self
            .0
            .iter()
            .find(|h| h.specs().iter().any(|s| s.name == name))
        {
            Some(host) => host.call(name, arguments),
            None => Box::pin(std::future::ready(Err(format!(
                "`{name}` is not one of this atom's tools"
            )))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(declared: &[&str]) -> WorkflowTools {
        // `deploy` is pinned for another atom of the run, and not listed.
        let pinned = BTreeMap::from([
            (
                "triage".to_owned(),
                json!({"type": "object", "required": ["item"], "additionalProperties": false,
                    "properties": {"item": {"type": "string"}}}),
            ),
            ("deploy".to_owned(), json!({})),
        ]);
        WorkflowTools::new(
            "run-1",
            "plan",
            3,
            &declared.iter().map(|d| (*d).to_owned()).collect::<Vec<_>>(),
            &["triage".to_owned(), "unpinned".to_owned()],
            &pinned,
            None,
        )
        .expect("declared")
    }

    #[tokio::test]
    async fn workflow_start_records_a_listed_workflow_with_fitting_input() {
        let t = tools(&["workflow_start"]);
        let first = t
            .call(
                "workflow_start",
                json!({"workflow": "triage", "input": {"item": "a"}}),
            )
            .await
            .expect("recorded");
        assert_eq!(first["run_id"], "run-1+start.plan.3.0");
        assert_eq!(first["started"], false);
        let second = t
            .call(
                "workflow_start",
                json!({"workflow": "triage", "input": {"item": "b"}}),
            )
            .await
            .expect("recorded");
        assert_eq!(second["run_id"], "run-1+start.plan.3.1");
        assert_eq!(
            t.intents(),
            [
                StartIntent {
                    id: "run-1+start.plan.3.0".into(),
                    workflow: "triage".into(),
                    input: json!({"item": "a"}),
                },
                StartIntent {
                    id: "run-1+start.plan.3.1".into(),
                    workflow: "triage".into(),
                    input: json!({"item": "b"}),
                },
            ]
        );
    }

    #[tokio::test]
    async fn workflow_start_refuses_an_unlisted_workflow_and_input_that_does_not_fit() {
        let t = tools(&["workflow_start"]);
        assert_eq!(
            t.call("workflow_start", json!({"workflow": "deploy", "input": {}}))
                .await,
            Err(
                "`deploy` is not a workflow this atom may start; it may start triage, unpinned"
                    .into()
            )
        );
        let err = t
            .call(
                "workflow_start",
                json!({"workflow": "triage", "input": {"item": 3}}),
            )
            .await
            .expect_err("refused");
        assert!(
            err.starts_with("the input does not fit `triage`'s input schema: "),
            "{err}"
        );
        assert_eq!(
            t.call(
                "workflow_start",
                json!({"workflow": "unpinned", "input": {}})
            )
            .await,
            Err("`unpinned` was not pinned when this run started, so it cannot be started".into())
        );
        assert_eq!(t.intents(), [], "nothing was recorded");
    }

    #[tokio::test]
    async fn workflow_start_records_at_most_its_limit() {
        let t = tools(&["workflow_start"]);
        for n in 0..MAX_STARTS {
            t.call(
                "workflow_start",
                json!({"workflow": "triage", "input": {"item": n.to_string()}}),
            )
            .await
            .expect("recorded");
        }
        assert_eq!(
            t.call(
                "workflow_start",
                json!({"workflow": "triage", "input": {"item": "more"}})
            )
            .await,
            Err(format!(
                "an attempt may start at most {MAX_STARTS} workflows"
            ))
        );
    }

    /// The same start asked twice in one attempt, as a contract-repair turn
    /// may ask it again, is recorded once, under the first id.
    #[tokio::test]
    async fn the_same_start_asked_again_is_recorded_once() {
        let t = tools(&["workflow_start"]);
        let ask = |item: &str| {
            t.call(
                "workflow_start",
                json!({"workflow": "triage", "input": {"item": item}}),
            )
        };
        let first = ask("a").await.expect("recorded");
        let again = ask("a").await.expect("recorded");
        assert_eq!(first, again);
        let other = ask("b").await.expect("recorded");
        assert_eq!(other["run_id"], "run-1+start.plan.3.1");
        assert_eq!(
            t.intents()
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            ["run-1+start.plan.3.0", "run-1+start.plan.3.1"]
        );
    }

    /// A started run's failure is shown redacted and bounded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workflow_status_shows_a_failure_redacted_and_bounded() {
        use atomic_durable::{DurableError, DurableRuntime, Durare};
        let path = std::env::temp_dir().join(format!(
            "atomic-workflow-status-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let mut rt = Durare::sqlite(&path).await.expect("engine");
        let secret = "ghp_0123456789abcdefghijABCDEFGHIJ012345";
        let error = format!("the token {secret} was refused: {}", "x".repeat(10_000));
        let said = error.clone();
        rt.register("fails", move |_ctx, (): ()| {
            let said = said.clone();
            async move { Err::<(), _>(DurableError::Failed(said)) }
        });
        rt.launch().await.expect("launch");
        let child = "run-1+start.plan.3.0";
        rt.start("fails", child, ()).await.expect("start");
        assert!(rt.result::<()>(child).await.is_err());
        let t = WorkflowTools::new(
            "run-1",
            "plan",
            3,
            &["workflow_status".to_owned()],
            &[],
            &BTreeMap::new(),
            Some(rt.runs()),
        )
        .expect("declared");
        let answer = t
            .call("workflow_status", json!({"run_id": child}))
            .await
            .expect("answered");
        assert_eq!(answer["status"], "failed");
        let shown = answer["error"].as_str().expect("an error");
        assert!(!shown.contains(secret), "{shown}");
        assert!(shown.starts_with("the token "), "{shown}");
        assert!(
            shown.chars().count() <= MAX_ERROR_CHARS + 1,
            "{}",
            shown.len()
        );
        assert!(shown.ends_with('…'), "{shown}");
        rt.shutdown(std::time::Duration::from_secs(5))
            .await
            .expect("shutdown");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn workflow_status_reads_only_its_run_and_the_runs_it_started() {
        let t = tools(&["workflow_status"]);
        assert_eq!(
            t.call("workflow_status", json!({"run_id": "run-1"})).await,
            Ok(json!({"run_id": "run-1", "status": "running"}))
        );
        for other in [
            "run-2",
            "run-10+start.plan.3.0",
            "run-1x",
            "run-1.start.plan.3.0",
        ] {
            assert_eq!(
                t.call("workflow_status", json!({"run_id": other})).await,
                Err("workflow_status reads only this run and the runs it started".into()),
                "{other}"
            );
        }
    }

    #[tokio::test]
    async fn an_undeclared_workflow_tool_is_neither_listed_nor_answered() {
        let t = tools(&["workflow_status"]);
        let names: Vec<&str> = t.specs().iter().map(|s| s.name).collect();
        assert_eq!(names, ["workflow_status"]);
        assert_eq!(
            t.call(
                "workflow_start",
                json!({"workflow": "triage", "input": {"item": "a"}})
            )
            .await,
            Err("`workflow_start` is not one of this atom's tools".into())
        );
        assert!(WorkflowTools::new("r", "s", 1, &[], &[], &BTreeMap::new(), None).is_none());
    }
}
