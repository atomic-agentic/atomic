// SPDX-License-Identifier: Apache-2.0

//! Renderer history projected from admitted durable workflow operations.
//! The projection uses the journal sequence recorded with each entry.

use crate::{DurableError, Result, StepRecord};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Wire marker for a snapshot of a complete ordered prefix.
pub const SNAPSHOT_FORMAT: &str = "atomal.entries/2";
/// Durable operation that commits renderer and host entries.
pub const APPEND_OPERATION: &str = "renderer-append";
/// Durable operation that stores a host-validated checkpoint watermark.
pub const SNAPSHOT_OPERATION: &str = "renderer-snapshot";
const MAX_PAGE_ENTRIES: usize = 256;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// A fixed fold horizon lets a reader finish a page stream as new entries arrive.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FoldPage {
    /// Pin a continuation to this sequence. An initial fold uses the current head.
    pub through: Option<u64>,
}

#[derive(Deserialize)]
struct Recorded {
    entry: Value,
    existing: bool,
}

#[derive(Deserialize)]
struct Admission {
    entries: Option<Vec<Recorded>>,
    snapshot_up_to: Option<u64>,
}

/// The ordered committed history and its latest host-authored checkpoint.
pub struct Projection {
    journal: String,
    entries: Vec<Value>,
    snapshot_up_to: Option<u64>,
}

/// Whether a committed entry can be sent within a paged fold reply.
/// Use before committing a new entry, after assigning its journal metadata.
pub fn entry_fits_fold(entry: &Value, max_frame_bytes: usize) -> bool {
    entry["journal"].is_string()
        && frame_bytes(&json!({
            "journal": entry["journal"], "epoch": i64::MAX, "head": MAX_SAFE_INTEGER,
            "entries": [entry],
            "page": {"through": MAX_SAFE_INTEGER, "nextAfter": MAX_SAFE_INTEGER, "snapshotUpTo": MAX_SAFE_INTEGER},
        })) <= max_frame_bytes
}

impl Projection {
    /// The journal identity checked against every admitted entry.
    pub fn journal(&self) -> &str {
        &self.journal
    }

    /// Decode admitted entries and checkpoint watermarks from this workflow's durable steps.
    pub fn from_steps(journal: &str, steps: &[StepRecord], append_operation: &str) -> Result<Self> {
        let mut projection = Self {
            journal: journal.into(),
            entries: Vec::new(),
            snapshot_up_to: None,
        };
        for step in steps
            .iter()
            .filter(|step| step.name == append_operation || step.name == SNAPSHOT_OPERATION)
        {
            if let Some(error) = &step.error {
                return Err(DurableError::Engine(format!(
                    "renderer journal operation {} failed: {error}",
                    step.step_id
                )));
            }
            let Some(output) = &step.output else {
                continue;
            };
            let admission: Admission = serde_json::from_value(output.clone()).map_err(|error| {
                DurableError::Engine(format!("decode renderer admission: {error}"))
            })?;
            if step.name == SNAPSHOT_OPERATION && admission.entries.is_some()
                || step.name != SNAPSHOT_OPERATION && admission.snapshot_up_to.is_some()
            {
                return Err(DurableError::Engine(
                    "renderer journal operation returned a different admission kind".into(),
                ));
            }
            for recorded in admission
                .entries
                .into_iter()
                .flatten()
                .filter(|item| !item.existing)
            {
                let entry = recorded.entry;
                let seq = entry["seq"]
                    .as_u64()
                    .filter(|seq| *seq > projection.head() && *seq <= MAX_SAFE_INTEGER);
                if seq.is_none() || entry["journal"].as_str() != Some(journal) {
                    return Err(DurableError::Engine(
                        "renderer admission is outside the ordered journal".into(),
                    ));
                }
                projection.entries.push(entry);
            }
            if let Some(up_to) = admission.snapshot_up_to {
                if up_to > projection.head()
                    || projection.snapshot_up_to.is_some_and(|prev| up_to < prev)
                {
                    return Err(DurableError::Engine(
                        "renderer checkpoint exceeds its committed history".into(),
                    ));
                }
                projection.snapshot_up_to = Some(up_to);
            }
        }
        Ok(projection)
    }

    /// Canonical entries in journal sequence order.
    pub fn entries(&self) -> &[Value] {
        &self.entries
    }

    /// The largest committed journal sequence.
    pub fn head(&self) -> u64 {
        self.entries.last().map(sequence).unwrap_or(0)
    }

    /// The latest committed checkpoint watermark.
    pub fn snapshot_up_to(&self) -> Option<u64> {
        self.snapshot_up_to
    }

    /// Return a legacy fold or a page with a stable continuation cursor.
    /// The frame byte budget includes the reply envelope and terminating newline.
    pub fn fold(
        &self,
        epoch: i64,
        after: Option<u64>,
        page: Option<FoldPage>,
        max_frame_bytes: usize,
    ) -> std::result::Result<Value, (&'static str, &'static str)> {
        let head = self.head();
        let Some(page) = page else {
            if after.is_some_and(|seq| seq > head) {
                return Err((
                    "invalid",
                    "Renderer fold cursor is outside the journal horizon",
                ));
            }
            let snapshot = if after.is_none() {
                self.snapshot_up_to()
            } else {
                None
            };
            let entries = after
                .or(snapshot)
                .map_or(self.entries(), |seq| &self.entries[self.prefix_end(seq)..]);
            let mut reply =
                json!({"journal": self.journal, "epoch": epoch, "head": head, "entries": entries});
            if let Some(up_to) = snapshot {
                reply["snapshot"] = json!({
                    "upTo": up_to,
                    "state": {"format": SNAPSHOT_FORMAT, "entries": &self.entries[..self.prefix_end(up_to)]},
                });
            }
            if frame_bytes(&reply) > max_frame_bytes {
                return Err(("invalid", "Renderer fold exceeds the channel limit"));
            }
            return Ok(reply);
        };

        let after = after.unwrap_or(0);
        let include_checkpoint = after == 0 && page.through.is_none();
        let through = page.through.unwrap_or(head);
        if after > through || through > head {
            return Err((
                "invalid",
                "Renderer fold cursor is outside the journal horizon",
            ));
        }
        let selected = &self.entries[self.prefix_end(after)..self.prefix_end(through)];
        let mut page = json!({"through": through, "nextAfter": MAX_SAFE_INTEGER});
        if let Some(up_to) = self.snapshot_up_to().filter(|_| include_checkpoint) {
            page["snapshotUpTo"] = json!(up_to);
        }
        let mut reply = json!({
            "journal": self.journal, "epoch": epoch, "head": head,
            "entries": [], "page": page,
        });
        // Reserve the longest cursor and request ID that the renderer can represent.
        let mut size = frame_bytes(&reply);
        if size > max_frame_bytes {
            return Err(("invalid", "Renderer fold exceeds the channel limit"));
        }
        let mut count = 0;
        for entry in selected.iter().take(MAX_PAGE_ENTRIES) {
            size += serde_json::to_vec(entry)
                .expect("journal entry is JSON")
                .len()
                + usize::from(count > 0);
            if size > max_frame_bytes {
                break;
            }
            count += 1;
        }
        let next_after = if count == selected.len() {
            through
        } else {
            let Some(last) = selected[..count].last() else {
                return Err((
                    "invalid",
                    "A journal entry exceeds the renderer channel limit",
                ));
            };
            sequence(last)
        };
        reply["entries"] = json!(&selected[..count]);
        reply["page"]["nextAfter"] = json!(next_after);
        Ok(reply)
    }

    fn prefix_end(&self, up_to: u64) -> usize {
        self.entries
            .partition_point(|entry| sequence(entry) <= up_to)
    }
}

fn sequence(entry: &Value) -> u64 {
    entry["seq"]
        .as_u64()
        .expect("sequence verified during projection")
}

fn frame_bytes(result: &Value) -> usize {
    #[derive(Serialize)]
    struct Envelope<'a> {
        id: u64,
        result: &'a Value,
    }

    serde_json::to_vec(&Envelope {
        id: MAX_SAFE_INTEGER,
        result,
    })
    .expect("renderer reply is JSON")
    .len()
        + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOURNAL: &str = "fixture";
    const APPEND: &str = APPEND_OPERATION;
    const MAX_FOLD_FRAME_BYTES: usize = 8 * 1024 * 1024;

    fn step(step_id: i32, name: &str, output: Value) -> StepRecord {
        StepRecord {
            step_id,
            name: name.into(),
            child_workflow_id: None,
            output: Some(output),
            error: None,
            started_at: None,
            completed_at: None,
        }
    }

    fn entry(seq: u64, kind: &str, payload: Value) -> Value {
        json!({"journal": JOURNAL, "seq": seq, "epoch": 1, "kind": kind, "payload": payload})
    }

    fn append(entries: &[Value]) -> Value {
        json!({"entries": entries.iter().map(|entry| json!({
            "entry": entry, "existing": false,
        })).collect::<Vec<_>>()})
    }

    #[test]
    fn fold_preserves_canonical_checkpoint_prefix_and_sparse_positions() {
        let command = entry(
            1,
            "command",
            json!({"command": "pause", "from": "operator"}),
        );
        let outcome = entry(4, "turn", json!({"type": "turn.completed"}));
        let steps = [
            step(1, APPEND, append(&[command.clone(), outcome.clone()])),
            step(
                4,
                SNAPSHOT_OPERATION,
                json!({"snapshot_up_to": 3, "state": {"format": SNAPSHOT_FORMAT, "entries": []}}),
            ),
        ];
        let projection = Projection::from_steps(JOURNAL, &steps, APPEND)
            .expect("project committed fixture steps");
        let legacy = projection
            .fold(2, None, None, MAX_FOLD_FRAME_BYTES)
            .expect("fold the legacy checkpoint and its suffix");
        assert_eq!(legacy["head"], 4);
        assert_eq!(
            legacy["snapshot"],
            json!({"upTo": 3, "state": {"format": SNAPSHOT_FORMAT, "entries": [command]}})
        );
        assert_eq!(legacy["entries"], json!([outcome]));

        let tail = projection
            .fold(
                2,
                Some(1),
                Some(FoldPage { through: Some(3) }),
                MAX_FOLD_FRAME_BYTES,
            )
            .expect("advance a sparse fold to its horizon");
        assert_eq!(tail["head"], 4);
        assert_eq!(tail["entries"], json!([]));
        assert_eq!(tail["page"], json!({"through": 3, "nextAfter": 3}));
        assert!(tail.get("snapshot").is_none());
    }

    #[test]
    fn pages_keep_their_horizon_across_later_appends() {
        let count = MAX_PAGE_ENTRIES as u64;
        let initial: Vec<_> = (1..=count + 1)
            .map(|seq| entry(seq * 2, "read", json!({"value": seq})))
            .collect();
        let mut steps = vec![step(1, APPEND, append(&initial))];
        let projection = Projection::from_steps(JOURNAL, &steps, APPEND)
            .expect("project committed fixture steps");
        let first = projection
            .fold(1, None, Some(FoldPage::default()), MAX_FOLD_FRAME_BYTES)
            .expect("fold the first page at the entry limit");
        assert_eq!(
            first["entries"]
                .as_array()
                .expect("first page entries")
                .len(),
            MAX_PAGE_ENTRIES
        );
        assert_eq!(
            first["page"],
            json!({"through": (count + 1) * 2, "nextAfter": count * 2})
        );

        steps.push(step(
            2,
            APPEND,
            append(&[entry((count + 2) * 2, "read", Value::Null)]),
        ));
        let projection = Projection::from_steps(JOURNAL, &steps, APPEND)
            .expect("project committed fixture steps");
        let final_page = projection
            .fold(
                1,
                Some(count * 2),
                Some(FoldPage {
                    through: Some((count + 1) * 2),
                }),
                MAX_FOLD_FRAME_BYTES,
            )
            .expect("finish the pinned horizon after a later append");
        assert_eq!(final_page["head"], (count + 2) * 2);
        assert_eq!(
            final_page["entries"],
            json!([initial.last().expect("final entry of the first horizon")])
        );
        assert_eq!(
            final_page["page"],
            json!({"through": (count + 1) * 2, "nextAfter": (count + 1) * 2})
        );
    }

    #[test]
    fn pages_bound_encoded_frame_bytes_and_reject_an_oversized_entry() {
        let payload = json!({"value": "é".repeat(1536 * 1024)});
        let big = entry(
            4,
            "read",
            json!({"value": "é".repeat(MAX_FOLD_FRAME_BYTES / 2)}),
        );
        assert!(entry_fits_fold(
            &entry(3, "read", payload.clone()),
            MAX_FOLD_FRAME_BYTES
        ));
        assert!(!entry_fits_fold(&big, MAX_FOLD_FRAME_BYTES));
        let steps = [step(
            1,
            APPEND,
            append(&[
                entry(1, "read", payload.clone()),
                entry(2, "read", payload.clone()),
                entry(3, "read", payload),
                big,
            ]),
        )];
        let projection = Projection::from_steps(JOURNAL, &steps, APPEND)
            .expect("project committed fixture steps");
        let first = projection
            .fold(1, None, Some(FoldPage::default()), MAX_FOLD_FRAME_BYTES)
            .expect("fold the first page within the UTF-8 limit");
        assert_eq!(first["page"], json!({"through": 4, "nextAfter": 2}));
        assert!(frame_bytes(&first) <= MAX_FOLD_FRAME_BYTES);
        let second = projection
            .fold(
                1,
                Some(2),
                Some(FoldPage { through: Some(4) }),
                MAX_FOLD_FRAME_BYTES,
            )
            .expect("fold the remaining representable entry");
        assert_eq!(second["page"], json!({"through": 4, "nextAfter": 3}));
        assert!(frame_bytes(&second) <= MAX_FOLD_FRAME_BYTES);
        let invalid = projection
            .fold(
                1,
                Some(3),
                Some(FoldPage { through: Some(4) }),
                MAX_FOLD_FRAME_BYTES,
            )
            .expect_err("one entry exceeds the entire frame budget");
        assert_eq!(invalid.0, "invalid");
    }
}
