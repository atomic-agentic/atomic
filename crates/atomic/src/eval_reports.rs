// SPDX-License-Identifier: Apache-2.0

//! The reports `atomic eval` keeps: one record per atom per eval, in the
//! project's private state, by atom and revision. `atomic evals list`
//! reads them back, the newest first, and the console's read API answers
//! the same document at `/api/v0/evals`.
//!
//! A record holds the report as `atomic eval --json` printed it, already
//! redacted, with when it was made, the eval it came from and where its
//! model answers came from. Each is written whole to a file of its own,
//! readable by its owner only, and renamed into place, so a reader sees a
//! record entire or not at all. The newest [`KEPT_PER_ATOM`] of each atom
//! are kept.

use anyhow::Context;
use atomic_core::{eval::Report, state::ProjectState};
use clap::Args;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// How many of an atom's records are kept: an eval that writes one more
/// removes the oldest.
pub(crate) const KEPT_PER_ATOM: usize = 100;

/// How many records `atomic evals list` lists without `--limit`.
pub(crate) const LIST_LIMIT: usize = 100;

/// `atomic evals list`.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// Only this atom's reports.
    #[arg(long)]
    pub atom: Option<String>,
    /// List at most this many reports, the newest first (1 to 1000).
    #[arg(long, default_value_t = LIST_LIMIT)]
    pub limit: usize,
}

/// Where a project's eval records are: its private directory, which every
/// atom's commands are denied, as cases' inputs and outputs can be private.
fn dir(state: &ProjectState) -> PathBuf {
    state.private_dir().join("evals")
}

/// Milliseconds since the epoch.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Keep `reports`, one eval's, answered from `source`: one record each.
pub(crate) fn save(state: &ProjectState, source: &str, reports: &[Report]) -> anyhow::Result<()> {
    if reports.is_empty() {
        return Ok(());
    }
    let dir = dir(state);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let at = now_ms();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let eval = format!(
        "{at}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    for (n, report) in reports.iter().enumerate() {
        let id = format!("{eval}-{n}");
        let record = json!({
            "id": id,
            "eval": eval,
            "at": at,
            "atom": report.atom,
            "revision": report.revision,
            "source": source,
            "passed": report.passed,
            "pass_rate": report.pass_rate,
            "threshold": report.threshold,
            "report": report,
        });
        keep(&dir, &id, &record)
            .with_context(|| format!("keep the eval report of {}", report.atom))?;
    }
    prune(&dir)
}

/// Write `record` to `dir/<id>.json`: whole, to a file of its own readable
/// by its owner only, synced, then renamed into place.
fn keep(dir: &Path, id: &str, record: &Value) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = dir.join(format!(".{id}.tmp"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut f = options.open(&tmp)?;
    f.write_all(serde_json::to_string(record)?.as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, dir.join(format!("{id}.json")))?;
    std::fs::File::open(dir)?.sync_all()
}

/// Each record read, with the file it is in.
type Records = Vec<(PathBuf, Value)>;

/// The records in `dir`, each with its file, and the files that are not
/// records: anything but a regular `.json` file holding a record's fields.
fn read_all(dir: &Path) -> anyhow::Result<(Records, Vec<String>)> {
    let mut records = Vec::new();
    let mut unreadable = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((records, unreadable)),
        Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // A record being written.
        if name.starts_with('.') && name.ends_with(".tmp") {
            continue;
        }
        let path = entry.path();
        let record = std::fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.is_file() && name.ends_with(".json"))
            .and_then(|_| std::fs::read(&path).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .filter(|r| {
                r["id"].is_string()
                    && r["atom"].is_string()
                    && r["at"].is_u64()
                    && r["report"].is_object()
            });
        match record {
            Some(record) => records.push((path, record)),
            None => unreadable.push(name),
        }
    }
    // The newest first; one eval's in the order it ran them.
    records.sort_by(|(_, a), (_, b)| {
        b["at"]
            .as_u64()
            .cmp(&a["at"].as_u64())
            .then_with(|| b["eval"].as_str().cmp(&a["eval"].as_str()))
            .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
    });
    unreadable.sort();
    Ok((records, unreadable))
}

/// Remove all but each atom's newest [`KEPT_PER_ATOM`] records.
fn prune(dir: &Path) -> anyhow::Result<()> {
    let (records, _) = read_all(dir)?;
    let mut seen = std::collections::HashMap::<String, usize>::new();
    for (path, record) in records {
        let count = seen
            .entry(record["atom"].as_str().unwrap_or_default().to_owned())
            .or_default();
        *count += 1;
        if *count > KEPT_PER_ATOM {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                // Another eval pruned it first.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("remove {}", path.display())),
            }
        }
    }
    Ok(())
}

/// Refused unless `limit` is one `atomic evals list` takes.
pub(crate) fn check_limit(limit: usize) -> anyhow::Result<()> {
    if !(1..=1000).contains(&limit) {
        anyhow::bail!("--limit must be between 1 and 1000");
    }
    Ok(())
}

/// The project's kept eval reports, the newest first, `atom`'s only when
/// one is named, at most `limit` of them, and the names of the files in
/// their directory that hold no record.
pub(crate) fn listed(
    state: &ProjectState,
    atom: Option<&str>,
    limit: usize,
) -> anyhow::Result<Value> {
    check_limit(limit)?;
    let (records, unreadable) = read_all(&dir(state))?;
    let reports: Vec<Value> = records
        .into_iter()
        .map(|(_, record)| record)
        .filter(|r| atom.is_none_or(|atom| r["atom"] == atom))
        .take(limit)
        .collect();
    Ok(json!({"reports": reports, "unreadable": unreadable}))
}

/// `atomic evals list`.
pub fn list(args: ListArgs, state: &ProjectState, json: bool) -> anyhow::Result<()> {
    let doc = listed(state, args.atom.as_deref(), args.limit)?;
    if json {
        // Cases' outputs are what models wrote: escaped for the terminal,
        // and still the same JSON.
        println!("{}", crate::shown::pretty(&doc)?);
        return Ok(());
    }
    for r in doc["reports"].as_array().into_iter().flatten() {
        let cases = r["report"]["cases"].as_array().map_or(0, Vec::len);
        let passed = r["report"]["cases"]
            .as_array()
            .map_or(0, |c| c.iter().filter(|c| c["passed"] == true).count());
        println!(
            "{}  {} {}  {passed} of {cases} cases, pass rate {:.3}, threshold {:.3}  {}{}",
            crate::shown::line(r["id"].as_str().unwrap_or_default()),
            if r["passed"] == true { "PASS" } else { "FAIL" },
            crate::shown::line(r["atom"].as_str().unwrap_or_default()),
            r["pass_rate"].as_f64().unwrap_or_default(),
            r["threshold"].as_f64().unwrap_or_default(),
            crate::shown::line(r["source"].as_str().unwrap_or_default()),
            r["revision"]
                .as_str()
                .map(|v| format!(", revision {}", crate::shown::line(v)))
                .unwrap_or_default(),
        );
    }
    for name in doc["unreadable"].as_array().into_iter().flatten() {
        println!(
            "not a report: {}",
            crate::shown::line(name.as_str().unwrap_or_default())
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record of `atom` made at `at`, as `save` writes it.
    fn record(dir: &Path, atom: &str, at: u64) {
        let id = format!("{at}-1-0-0");
        let record = json!({"id": id, "eval": format!("{at}-1-0"), "at": at, "atom": atom,
            "report": {"atom": atom, "cases": []}});
        keep(dir, &id, &record).expect("kept");
    }

    #[test]
    fn each_atom_keeps_its_newest_records_and_no_more() {
        let dir = std::env::temp_dir().join(format!("atomic-eval-reports-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        for at in 1..=(KEPT_PER_ATOM as u64 + 2) {
            record(&dir, "many", at);
        }
        record(&dir, "one", 1);
        prune(&dir).expect("pruned");
        let (records, unreadable) = read_all(&dir).expect("read");
        assert!(unreadable.is_empty(), "{unreadable:?}");
        let ats = |atom: &str| -> Vec<u64> {
            records
                .iter()
                .filter(|(_, r)| r["atom"] == atom)
                .map(|(_, r)| r["at"].as_u64().expect("at"))
                .collect()
        };
        let many = ats("many");
        assert_eq!(many.len(), KEPT_PER_ATOM);
        assert_eq!(many.last(), Some(&3), "the two oldest went: {many:?}");
        assert_eq!(ats("one"), [1], "another atom's oldest stays");
        std::fs::remove_dir_all(&dir).expect("cleaned");
    }
}
