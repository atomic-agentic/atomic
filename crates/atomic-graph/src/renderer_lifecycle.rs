// SPDX-License-Identifier: Apache-2.0

//! Lifecycle eligibility for a renderer turn under the graph's live claim.

use atomic_durable::{DurableError, Result, Tx};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{store::Lease, transactional_claim};

const MAX_SEQUENCE: u64 = 9_007_199_254_740_991;

/// Lifecycle state at the current position of the authoritative journal.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TurnState {
    /// The scope permits turn admission.
    Ready,
    /// Admission must wait for the blocked scope to resume.
    Paused {
        /// Sequence of an effective blocking command on the scope or an ancestor.
        command_seq: u64,
    },
    /// A cancel on the scope or an ancestor has permanently barred admission.
    Cancelled,
}

/// Validate the full graph lease and resolve lifecycle state at a turn's scope.
/// The journal's owner calls this inside the transaction processing the turn
/// request, with the canonical prefix at that request's ordered position.
pub async fn turn_state(
    tx: &mut Tx<'_, '_>,
    lease: &Lease,
    entries: &[Value],
    turn_key: &Value,
) -> Result<TurnState> {
    transactional_claim::validate(tx, lease).await?;
    fold_commands(&lease.item_id, entries, turn_key)
}

fn fold_commands(journal: &str, entries: &[Value], turn_key: &Value) -> Result<TurnState> {
    let invalid_key = || DurableError::Failed("invalid renderer turn key".into());
    let key = turn_key.as_array().ok_or_else(invalid_key)?;
    let (turn, scope) = key.split_last().ok_or_else(invalid_key)?;
    let root = json!({ "name": journal });
    let turn_number = turn["id"].as_str().is_some_and(|id| {
        id.parse::<u64>()
            .is_ok_and(|number| (1..=MAX_SEQUENCE).contains(&number) && number.to_string() == id)
    });
    if turn["name"] != "$turn"
        || !turn_number
        || turn
            .get("attempt")
            .is_some_and(|attempt| attempt.as_u64() == Some(0))
        || scope.len() < 2
        || scope.first() != Some(&root)
        || key.iter().any(|segment| !valid_segment(segment))
    {
        return Err(invalid_key());
    }

    let invalid_command = || DurableError::Failed("invalid recorded renderer command".into());
    let mut last = 0;
    let mut pauses = vec![None; scope.len()];
    let mut cancelled = false;
    for entry in entries.iter().filter(|entry| entry["kind"] == "command") {
        let addressed = entry["key"].as_array().ok_or_else(invalid_command)?;
        if addressed.first() != Some(&root)
            || addressed.iter().any(|segment| !valid_segment(segment))
        {
            return Err(invalid_command());
        }
        let seq = entry["seq"]
            .as_u64()
            .filter(|seq| *seq > last && *seq <= MAX_SEQUENCE)
            .ok_or_else(invalid_command)?;
        last = seq;
        if !scope.starts_with(addressed) {
            continue;
        }
        let pause = &mut pauses[addressed.len() - 1];
        match entry["payload"]["command"].as_str() {
            Some("pause") => *pause = Some(seq),
            Some("resume") => *pause = None,
            Some("cancel") => cancelled = true,
            Some("withdraw" | "release") => (),
            _ => return Err(invalid_command()),
        }
    }

    if cancelled {
        return Ok(TurnState::Cancelled);
    }
    Ok(match pauses.into_iter().flatten().max() {
        Some(command_seq) => TurnState::Paused { command_seq },
        None => TurnState::Ready,
    })
}

fn valid_segment(segment: &Value) -> bool {
    let valid_text = |value: &Value| {
        value
            .as_str()
            .is_some_and(|text| !text.is_empty() && text.encode_utf16().count() <= 256)
    };
    let Some(fields) = segment.as_object() else {
        return false;
    };
    fields.get("name").is_some_and(valid_text)
        && fields.iter().all(|(field, value)| match field.as_str() {
            "name" => true,
            "id" => valid_text(value),
            "attempt" => value.as_u64().is_some_and(|value| value <= MAX_SEQUENCE),
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(seq: u64, key: Value, command: &str) -> Value {
        json!({ "seq": seq, "key": key, "kind": "command", "payload": { "command": command } })
    }

    #[test]
    fn resume_is_scoped_and_cancel_is_terminal() {
        let root = json!([{ "name": "bead" }]);
        let agent = json!([{ "name": "bead" }, { "name": "coder", "id": "a" }]);
        let other = json!([{ "name": "bead" }, { "name": "coder", "id": "b" }]);
        let turn = json!([
            { "name": "bead" }, { "name": "coder", "id": "a" }, { "name": "$turn", "id": "2" }
        ]);
        let mut entries = vec![
            command(2, root.clone(), "pause"),
            command(5, agent.clone(), "pause"),
            command(9, other, "cancel"),
            command(10, agent.clone(), "resume"),
        ];
        assert_eq!(
            fold_commands("bead", &entries, &turn).expect("read effective ancestor pause"),
            TurnState::Paused { command_seq: 2 }
        );
        entries.push(command(11, root.clone(), "resume"));
        assert_eq!(
            fold_commands("bead", &entries, &turn).expect("resume the paused ancestor"),
            TurnState::Ready
        );
        entries.extend([
            command(12, agent.clone(), "cancel"),
            command(15, root, "pause"),
            command(16, agent, "resume"),
        ]);
        assert_eq!(
            fold_commands("bead", &entries, &turn).expect("read terminal cancel"),
            TurnState::Cancelled
        );
    }

    #[test]
    fn corrupt_commands_and_noncanonical_turn_keys_refuse_admission() {
        let root = json!([{ "name": "bead" }]);
        let turn = json!([
            { "name": "bead" }, { "name": "coder" }, { "name": "$turn", "id": "1", "attempt": 1 }
        ]);
        let corrupt = [
            command(2, root.clone(), "pause"),
            command(1, root, "resume"),
        ];
        assert!(matches!(
            fold_commands("bead", &corrupt, &turn),
            Err(DurableError::Failed(message)) if message == "invalid recorded renderer command"
        ));
        let root_cancelled = [command(7, json!([{ "name": "bead" }]), "cancel")];
        for malformed in [
            json!([{ "name": "other" }, { "name": "coder" }, { "name": "$turn", "id": "1" }]),
            json!([{ "name": "bead", "id": "other" }, { "name": "coder" }, { "name": "$turn", "id": "1" }]),
            json!([{ "name": "bead", "attempt": 3 }, { "name": "coder" }, { "name": "$turn", "id": "1" }]),
            json!([{ "name": "bead" }, { "name": "coder" }, { "name": "$turn", "id": "01" }]),
        ] {
            assert!(matches!(
                fold_commands("bead", &root_cancelled, &malformed),
                Err(DurableError::Failed(message)) if message == "invalid renderer turn key"
            ));
        }
        assert_eq!(
            fold_commands("bead", &root_cancelled, &turn).expect("canonical retry root"),
            TurnState::Cancelled
        );
    }
}
