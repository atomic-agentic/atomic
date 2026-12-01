// SPDX-License-Identifier: Apache-2.0

//! `atomic runs show <run-id>`: everything the store recorded about one run,
//! read from the store alone, with no model, no lock and nothing run.
//!
//! Each recorded step is shown with the execution that recorded it (see
//! [`atomic_durable::history`]). A run killed and resumed has two or more
//! executions: a later one found the earlier ones' steps checkpointed and
//! replayed them, and ran the rest itself.

use crate::engine;
use crate::failure::{Failure, Said};
use anyhow::Context;
use atomic_app::pipeline::LAYOUT_VERSION;
use atomic_durable::gate::{self, GateFilter};
use atomic_durable::history;
use atomic_durable::{DurableRuntime, Durare, Param, RunStatus};
use clap::Args;
use serde_json::{Value, json};

/// `atomic runs show`.
#[derive(Debug, Args)]
pub struct ShowArgs {
    /// The run's id, as `atomic run` printed it.
    pub run_id: String,
}

/// `atomic runs list`.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// List at most this many runs, the newest first (1 to 1000).
    #[arg(long, default_value_t = LIST_LIMIT)]
    pub limit: usize,
}

/// How many runs `atomic runs list` lists without `--limit`.
pub(crate) const LIST_LIMIT: usize = 100;

/// Refused unless `limit` is one `atomic runs list` takes.
pub(crate) fn check_list_limit(limit: usize) -> anyhow::Result<()> {
    if !(1..=1000).contains(&limit) {
        anyhow::bail!("--limit must be between 1 and 1000");
    }
    Ok(())
}

/// The workflow a run ran, as `atomic runs show` names it: run_pipeline's
/// input names it, and any other run's record does.
fn workflow_of(record: &atomic_durable::RunRecord, input: &Value) -> String {
    input["pipeline"]["name"]
        .as_str()
        .map_or_else(|| record.workflow.clone(), str::to_owned)
}

/// The project's own runs, the newest first, at most `limit` of them, each
/// with the fields `atomic runs show` puts at the top of its document and
/// when its first execution started: what `atomic runs list --json` prints,
/// and the console's API answers. Another project's runs in a store they
/// share are not listed.
pub(crate) async fn listed(rt: &Durare, limit: usize) -> anyhow::Result<Value> {
    // Picked, ordered and bounded in the store, for this project only.
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let own = rt.own_runs_newest(limit).await?;
    let mut runs = Vec::new();
    for (key, contents) in own {
        let record = &contents.record;
        let executions = history::executions(rt, &key.id).await?;
        let error = match &record.status {
            RunStatus::Failed(why) => Some(why.clone()),
            _ => None,
        };
        runs.push(json!({
            "run": record.id,
            "workflow": workflow_of(record, &contents.input),
            "status": status_word(&record.status),
            "error": error,
            "layout": record.version,
            "executor": record.executor,
            "started_at": executions.first().map(|e| e.started_at),
        }));
    }
    Ok(Value::Array(runs))
}

/// `atomic runs list`.
pub async fn list(
    args: ListArgs,
    project: Option<&std::path::Path>,
    json: bool,
) -> anyhow::Result<()> {
    check_list_limit(args.limit)?;
    let state = crate::runs::state(project)?;
    let rt = open_store(&state).await?;
    let runs = listed(&rt, args.limit).await?;
    if json {
        // What a model or a command wrote is in it: escaped for the
        // terminal, and still the same JSON.
        println!("{}", crate::shown::pretty(&runs)?);
        return Ok(());
    }
    for run in runs.as_array().into_iter().flatten() {
        let started = run["started_at"].as_i64().map(utc).unwrap_or_default();
        println!(
            "{}  {}  {}  {started}",
            field(&run["run"]),
            field(&run["workflow"]),
            field(&run["status"])
        );
    }
    Ok(())
}

/// A run's status as a word.
fn status_word(status: &RunStatus) -> String {
    match status {
        RunStatus::Pending => "unfinished".into(),
        RunStatus::Succeeded => "succeeded".into(),
        RunStatus::Failed(_) => "failed".into(),
        RunStatus::Other(state) => state.to_lowercase(),
    }
}

/// Milliseconds since the Unix epoch as a UTC time, `YYYY-MM-DD HH:MM:SS`.
fn utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// What the ledger charged `attempts`: every model call among them that
/// reported usage, settled, known in part, or a turn still running or whose
/// process died, by what it last recorded, and its tokens; and every
/// attempt's micro-dollars. An exec command's time is metered too, as work,
/// but it is no call.
fn usage_of<'a>(
    attempts: impl Iterator<Item = &'a atomic_durable::usage::Attempt> + Clone,
) -> Value {
    let settled: Vec<_> = attempts
        .clone()
        .filter(|a| a.usage.is_some() && a.model != atomic_core::usage::WORK_MODEL)
        .collect();
    json!({
        "calls": settled.len(),
        "input_tokens": settled.iter().filter_map(|a| a.usage).map(|u| u.0).sum::<i64>(),
        "output_tokens": settled.iter().filter_map(|a| a.usage).map(|u| u.1).sum::<i64>(),
        "micro_usd": attempts.map(|a| a.charged.micro_usd).sum::<i64>(),
    })
}

/// The step position a ledger request of run `run` names: atomic's meter
/// makes each request id `<run>:<step>:<call>`, and a run's id may itself
/// hold colons. An id of any other shape, or of another run, names none.
fn step_of(run: &str, request: &str) -> Option<i32> {
    let mut parts = request.rsplitn(3, ':');
    let (_call, step, of) = (parts.next()?, parts.next()?, parts.next()?);
    if of != run {
        return None;
    }
    step.parse().ok()
}

/// Gather what the store has about `id` as one JSON document: what
/// `atomic runs show --json` prints, and the console's API answers.
pub(crate) async fn gather(rt: &Durare, id: &str) -> anyhow::Result<Option<Value>> {
    let Some(record) = rt.own_run_record(id).await? else {
        return Ok(None);
    };
    let steps = rt.steps(id).await?;
    if let Some(journal) = crate::renderer_inspect::journal(rt, id, &steps).await? {
        return Ok(Some(json!({
            "run": record.id,
            "workflow": workflow_of(&record, &record.input),
            "status": status_word(&record.status),
            "renderer": journal,
        })));
    }
    let executions = history::executions(rt, id).await?;
    let calls = rt.ledger().attempts(id).await?;
    let recorded: Vec<Option<i64>> = steps
        .iter()
        .map(|s| history::recorded_by(s, &executions))
        .collect();
    let attempts: Vec<Value> = executions
        .iter()
        .map(|e| {
            let ran = recorded.iter().filter(|a| **a == Some(e.attempt)).count();
            let replayed = recorded
                .iter()
                .filter(|a| a.is_some_and(|a| a < e.attempt))
                .count();
            json!({
                "attempt": e.attempt,
                "started_at": e.started_at,
                "ran": ran,
                "replayed": replayed,
            })
        })
        .collect();
    let steps: Vec<Value> = steps
        .iter()
        .zip(&recorded)
        .map(|(s, attempt)| {
            json!({
                "position": s.step_id,
                "name": s.name,
                "attempt": attempt,
                "started_at": s.started_at,
                "completed_at": s.completed_at,
                "output": s.output,
                "error": s.error,
                // What the ledger charged the calls this step made, in
                // every execution: a step replayed from its checkpoint made
                // none, and adds nothing.
                "usage": usage_of(calls.iter().filter(|a| step_of(id, &a.request) == Some(s.step_id))),
            })
        })
        .collect();
    let output = match &record.status {
        RunStatus::Succeeded => rt.result::<Value>(id).await.ok(),
        _ => None,
    };
    let error = match &record.status {
        RunStatus::Failed(why) => Some(why.clone()),
        _ => None,
    };
    let usage = usage_of(calls.iter());
    let gates: Vec<Value> = gate::gates(
        rt,
        GateFilter {
            open_only: false,
            run: Some(id.to_owned()),
        },
    )
    .await?
    .into_iter()
    .map(|g| serde_json::to_value(&g).unwrap_or(Value::Null))
    .collect();
    let threads: Vec<Value> = rt
        .threads(id)
        .await?
        .into_iter()
        .map(|t| {
            let kind = atom_kind(&record.input, &t.step);
            json!({"step": t.step, "thread": t.thread_id, "kind": kind})
        })
        .collect();
    // run_pipeline's input names the workflow and holds the run's own input.
    let workflow = workflow_of(&record, &record.input);
    let graph = if let Some(epic) = record.input.get("epic").and_then(Value::as_str) {
        let (epic, run) = (epic.to_owned(), id.to_owned());
        Some(rt.read_transaction(move |mut tx| {
            let (epic, run) = (epic.clone(), run.clone());
            Box::pin(async move {
                let row = tx.query_opt(
                    "SELECT i.status AS epic_status,b.state AS binding_state FROM atomic_graph_items i \
                     LEFT JOIN atomic_graph_epic_runs b ON b.epic_id=i.id AND b.run_id=? WHERE i.id=?",
                    &[Param::Text(run), Param::Text(epic.clone())],
                ).await?;
                Ok(match row {
                    Some(row) => json!({
                        "epic": epic,
                        "epic_status": row.text("epic_status")?,
                        "binding": row.text_opt("binding_state")?.unwrap_or_else(|| "not_bound".into()),
                    }),
                    None => json!({"epic": epic, "epic_status": "missing", "binding": "not_bound"}),
                })
            })
        }).await?)
    } else {
        None
    };
    let mut document = json!({
        "run": record.id,
        "workflow": workflow,
        "status": status_word(&record.status),
        "error": error,
        "layout": record.version,
        "executor": record.executor,
        "input": record.input.get("input").cloned().unwrap_or(record.input.clone()),
        "output": output,
        "attempts": attempts,
        "steps": steps,
        "usage": usage,
        "gates": gates,
        "threads": threads,
    });
    if let Some(graph) = graph {
        document["graph"] = graph;
    }
    Ok(Some(document))
}

/// The kind of the atom whose published checkpoint `checkpoint` is, from the
/// pipeline the run pinned in its `input`: `codex`, `lite` and so on. A turn
/// is recorded only when it is published, as `<turn>.publish`: a step's
/// accepted candidate, `<id>.publish`, which is the step's own atom's whether
/// its author or a repair round made it, and each verdict of its reviewer,
/// `<id>.review.<n>`, numbered from 0. A repair round publishes nothing of
/// its own. None when the run pinned no such step or atom.
fn atom_kind(input: &Value, checkpoint: &str) -> Option<String> {
    let turn = checkpoint
        .rsplit_once('.')
        .map_or(checkpoint, |(turn, _)| turn);
    let pipeline = &input["pipeline"];
    let steps = pipeline["steps"].as_array()?;
    let step = |id: &str| steps.iter().find(|s| s["id"] == id);
    let atom = match step(turn) {
        Some(found) => found["atom"].as_str()?,
        None => {
            let mut parts = turn.rsplitn(3, '.');
            let (round, role, id) = (parts.next()?, parts.next()?, parts.next()?);
            if round.is_empty() || !round.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let found = step(id)?;
            if role != "review" {
                return None;
            }
            found["review"]["reviewer"].as_str()?
        }
    };
    pipeline["atoms"][atom]["kind"].as_str().map(str::to_owned)
}

/// The line that says what the id a step recorded for its turn is: a Codex
/// thread's for a Codex atom, the provider's id for its last response for a
/// lite atom, which keeps no transcript.
fn recorded_turn(t: &Value) -> String {
    let (step, id) = (field(&t["step"]), field(&t["thread"]));
    match t["kind"].as_str() {
        Some("codex") => format!("transcript of {step}: Codex thread {id}"),
        Some("lite") => {
            format!("{step}: model response {id}, from a lite atom, which keeps no transcript")
        }
        _ => format!("{step}: recorded turn {id}"),
    }
}

/// `text` safe to print to a terminal: control characters, which a step's
/// error or a gate's title may carry from a model or a command, and the
/// marks that reorder text, are escaped instead of acted on.
fn plain(text: &str) -> String {
    crate::shown::line(text)
}

/// A string field of `v`, [`plain`].
fn field(v: &Value) -> String {
    plain(v.as_str().unwrap_or(""))
}

/// The document for a person.
fn render(doc: &Value) -> String {
    if let Some(journal) = doc.get("renderer") {
        let mut out = format!(
            "{}  {}  {}\nRenderer journal through sequence {}\n",
            field(&doc["run"]),
            field(&doc["workflow"]),
            field(&doc["status"]),
            journal["through"],
        );
        if let Some(item) = journal["work_item"].as_str() {
            out.push_str(&format!("Work item: {}\n", plain(item)));
        }
        for event in journal["events"].as_array().into_iter().flatten() {
            out.push_str(&format!(
                "  #{}  claim epoch {}  {} {}\n",
                event["sequence"],
                event["epoch"],
                field(&event["kind"]),
                field(&event["status"]),
            ));
        }
        return out;
    }
    let mut out = String::new();
    let attempts = doc["attempts"].as_array().cloned().unwrap_or_default();
    out.push_str(&format!(
        "run {}: workflow {}, {}, {} attempt{}\n",
        field(&doc["run"]),
        field(&doc["workflow"]),
        field(&doc["status"]),
        attempts.len(),
        if attempts.len() == 1 { "" } else { "s" }
    ));
    if let Some(epic) = doc["graph"]["epic"].as_str() {
        let binding = doc["graph"]["binding"].as_str().unwrap_or("not_bound");
        let status = doc["graph"]["epic_status"].as_str().unwrap_or("missing");
        out.push_str(&format!(
            "graph epic {}: run binding {}, epic item {}\n",
            plain(epic),
            plain(binding),
            plain(status)
        ));
    }
    if let Some(why) = doc["error"].as_str() {
        out.push_str(&format!("error: {}\n", plain(why)));
    }
    let compact = |v: &Value| crate::shown::compact(v).unwrap_or_default();
    out.push_str(&format!("input: {}\n", compact(&doc["input"])));
    if !doc["output"].is_null() {
        out.push_str(&format!("output: {}\n", compact(&doc["output"])));
    }
    for a in &attempts {
        let started = a["started_at"].as_i64().map(utc).unwrap_or_default();
        let (ran, replayed) = (
            a["ran"].as_u64().unwrap_or(0),
            a["replayed"].as_u64().unwrap_or(0),
        );
        out.push_str(&format!(
            "attempt {} began {started} UTC: {}ran {ran} step{}\n",
            a["attempt"],
            if replayed > 0 {
                format!(
                    "replayed {replayed} step{} from checkpoints, ",
                    if replayed == 1 { "" } else { "s" }
                )
            } else {
                String::new()
            },
            if ran == 1 { "" } else { "s" }
        ));
    }
    out.push_str("steps:\n");
    for s in doc["steps"].as_array().into_iter().flatten() {
        let by = match s["attempt"].as_i64() {
            Some(a) => format!("attempt {a}"),
            None => "attempt unknown".into(),
        };
        let failed = s["error"]
            .as_str()
            .map(|e| format!("  failed: {}", plain(e)))
            .unwrap_or_default();
        // What its own calls used, when it made any.
        let used = &s["usage"];
        let spent = match used["calls"].as_u64() {
            Some(calls) if calls > 0 => format!(
                "  {calls} call{}, {} input and {} output tokens",
                if calls == 1 { "" } else { "s" },
                used["input_tokens"],
                used["output_tokens"]
            ),
            _ => String::new(),
        };
        out.push_str(&format!(
            "  {:>3}  {:<28}  {by}{spent}{failed}\n",
            s["position"],
            field(&s["name"])
        ));
    }
    let usage = &doc["usage"];
    out.push_str(&format!(
        "usage: {} model call{}, {} input and {} output tokens\n",
        usage["calls"],
        if usage["calls"] == 1 { "" } else { "s" },
        usage["input_tokens"],
        usage["output_tokens"]
    ));
    for g in doc["gates"].as_array().into_iter().flatten() {
        let state = match &g["resolution"] {
            Value::Null => "open".to_owned(),
            r => plain(&r.to_string()),
        };
        out.push_str(&format!(
            "gate {}: {} ({state})\n",
            field(&g["step"]),
            field(&g["title"])
        ));
    }
    for t in doc["threads"].as_array().into_iter().flatten() {
        out.push_str(&recorded_turn(t));
        out.push('\n');
    }
    out
}

/// The project's store, opened to read: no executor, no lock.
pub(crate) async fn open_store(state: &atomic_core::state::ProjectState) -> anyhow::Result<Durare> {
    let database = engine::database(state)?;
    Durare::open(
        &database,
        None,
        LAYOUT_VERSION,
        &crate::engine::store_project(state)?,
    )
    .await
    .with_context(|| format!("open the store at {}", engine::describe(&database)))
}

/// The failure of a run `id` that is not in `state`'s store.
pub(crate) fn not_found(
    state: &atomic_core::state::ProjectState,
    id: &str,
) -> anyhow::Result<Failure> {
    let database = engine::database(state)?;
    Ok(Failure::named(
        "run.not_found",
        Said::new().text("no run ").name(id).text(format!(
            " in this project's store ({})",
            engine::describe(&database)
        )),
        Said::new().text(
            "give the id `atomic run` printed, from the project that ran it (or pass --project)",
        ),
    ))
}

/// `atomic runs show`.
pub async fn show(
    args: ShowArgs,
    project: Option<&std::path::Path>,
    json: bool,
) -> anyhow::Result<()> {
    let state = crate::runs::state(project)?;
    let rt = open_store(&state).await?;
    let Some(doc) = gather(&rt, &args.run_id).await? else {
        return Err(not_found(&state, &args.run_id)?.into());
    };
    if json {
        // What a model or a command wrote is in it: escaped for the
        // terminal, and still the same JSON.
        println!("{}", crate::shown::pretty(&doc)?);
    } else {
        print!("{}", render(&doc));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    #[test]
    fn graph_binding_is_named_without_claiming_the_epic_item_closed() {
        let mut doc = json!({
            "run": "r1", "workflow": "work", "status": "succeeded", "error": null,
            "input": {}, "output": null, "attempts": [], "steps": [],
            "usage": {"calls": 0, "input_tokens": 0, "output_tokens": 0},
            "gates": [], "threads": []
        });
        assert!(
            !super::render(&doc).contains("graph epic"),
            "static display stays unchanged"
        );
        doc["graph"] = json!({"epic": "at-epic", "binding": "done", "epic_status": "pinned"});
        let shown = super::render(&doc);
        assert!(
            shown.contains("graph epic at-epic: run binding done, epic item pinned"),
            "{shown}"
        );
        assert!(!shown.contains("epic item closed"));
    }

    #[test]
    fn what_a_run_recorded_cannot_drive_the_terminal() {
        let doc = json!({
            "run": "r1",
            "workflow": "w\u{1b}]0;owned\u{7}",
            "status": "failed",
            "error": "boom\u{1b}[2J\nrun r2: workflow fake, succeeded",
            "input": {"text": "\u{1b}[31m"},
            "attempts": [],
            "steps": [{"position": 1, "name": "s\u{202e}cod", "attempt": 1, "error": "\r\u{9b}x"}],
            "usage": {"calls": 0, "input_tokens": 0, "output_tokens": 0},
            "gates": [{"step": "g", "title": "t\u{1b}[1A", "resolution": null}],
            "threads": [],
        });
        let said = super::render(&doc);
        assert!(
            !said
                .chars()
                .any(|c| c.is_control() && c != '\n' || c == '\u{202e}'),
            "{said:?}"
        );
        assert_eq!(
            said.lines().filter(|l| l.starts_with("run ")).count(),
            1,
            "{said}"
        );
        assert!(said.contains("\\u{001b}[2J"), "{said}");
    }

    /// A step's recorded turn is named by its atom's kind, as the run pinned
    /// it: a Codex atom's thread, a lite atom's last response.
    #[test]
    fn a_recorded_turn_is_named_by_its_atoms_kind() {
        let input = json!({"pipeline": {
            "steps": [
                {"kind": "atom", "id": "assess", "atom": "assess-order"},
                {"kind": "atom", "id": "fix", "atom": "fix-bug",
                 "review": {"reviewer": "check-fix", "rounds": 2}},
                {"kind": "gate", "id": "accept"},
            ],
            "atoms": {
                "assess-order": {"kind": "lite"},
                "fix-bug": {"kind": "codex"},
                "check-fix": {"kind": "lite"},
            },
        }});
        let kind = |step| super::atom_kind(&input, step);
        assert_eq!(kind("assess.publish").as_deref(), Some("lite"));
        assert_eq!(kind("fix.publish").as_deref(), Some("codex"));
        // A reviewer's verdict is the reviewer's, from the first, numbered 0.
        assert_eq!(kind("fix.review.0.publish").as_deref(), Some("lite"));
        assert_eq!(kind("fix.review.1.publish").as_deref(), Some("lite"));
        // A repair round publishes under the step's own name; anything else
        // under the step is no turn.
        assert_eq!(kind("fix.repair.0.publish"), None);
        assert_eq!(kind("assess.review.1.publish"), None, "no reviewer");
        assert_eq!(kind("fix.review.x.publish"), None);
        assert_eq!(kind("fix.other.1.publish"), None);
        assert_eq!(kind("accept.gate"), None);
        assert_eq!(kind("gone.publish"), None);
        assert_eq!(
            super::atom_kind(&json!({"text": "no pipeline"}), "assess.publish"),
            None
        );

        let line = |kind: Value| {
            super::recorded_turn(
                &json!({"step": "assess.publish", "thread": "chatcmpl-1", "kind": kind}),
            )
        };
        let lite = line(json!("lite"));
        assert!(lite.contains("model response chatcmpl-1"), "{lite}");
        assert!(!lite.contains("Codex"), "{lite}");
        assert_eq!(
            line(json!("codex")),
            "transcript of assess.publish: Codex thread chatcmpl-1"
        );
        let unknown = line(Value::Null);
        assert!(!unknown.contains("Codex"), "{unknown}");
    }

    #[test]
    fn a_ledger_request_names_its_runs_step() {
        assert_eq!(super::step_of("r1", "r1:3:0"), Some(3));
        assert_eq!(super::step_of("a:b", "a:b:12:4"), Some(12));
        for other in ["r2:3:0", "r1:x:0", "r1:3", "3:0", "", "r1:-:0"] {
            assert_eq!(super::step_of("r1", other), None, "{other}");
        }
    }

    #[test]
    fn times_read_as_utc() {
        assert_eq!(super::utc(0), "1970-01-01 00:00:00");
        assert_eq!(super::utc(1_795_046_400_000), "2026-11-19 00:00:00");
        assert_eq!(super::utc(951_782_400_000 + 61_000), "2000-02-29 00:01:01");
    }
}
