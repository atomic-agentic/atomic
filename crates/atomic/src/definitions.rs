// SPDX-License-Identifier: Apache-2.0

//! `atomic definitions`: the project's atoms and workflows, loaded as
//! `atomic check` loads them, frontmatter interpreted and schemas compiled,
//! but with nothing written: no editor declaration, no snapshot, no state.
//! No module executes. What `--json` prints, redacted, is what the console's
//! read API answers at `/api/v0/definitions`.

use anyhow::Context;
use atomic_core::{atom, collections, project, workflow};
use serde_json::{Value, json};
use std::path::Path;

/// What an atom is allowed to do, from its frontmatter: its sandbox and
/// approvals, the hosts it reaches, the effects it declares, its command,
/// and the names of the variables it sets, never their values.
fn permissions(frontmatter: &Value) -> Value {
    let env: Vec<&String> = frontmatter["env"]
        .as_object()
        .map(|vars| vars.keys().collect())
        .unwrap_or_default();
    json!({
        "sandbox": frontmatter.get("sandbox"),
        "approvals": frontmatter.get("approvals"),
        "network": frontmatter["network"].get("allow"),
        "effects": frontmatter.get("effects"),
        "command": frontmatter["exec"].get("command"),
        "env": env,
    })
}

/// What [`listed`] reads, as each file's path, length and modification
/// time: the project's manifest and every file its collections hold. Two
/// equal fingerprints list the same definitions, so the console can keep a
/// listing until one changes rather than load every atom at each poll.
pub(crate) type Fingerprint = Vec<(std::path::PathBuf, u64, Option<std::time::SystemTime>)>;

/// The fingerprint of the project at `root`'s definitions.
pub(crate) fn fingerprint(root: &Path) -> anyhow::Result<Fingerprint> {
    let project = project::discover(root)?;
    let files = collections::collect(&project)?;
    let mut print = Vec::new();
    for path in std::iter::once(&project.manifest).chain(files.values().flatten().map(|f| &f.path))
    {
        let meta = std::fs::metadata(path).with_context(|| format!("read {}", path.display()))?;
        print.push((path.clone(), meta.len(), meta.modified().ok()));
    }
    print.sort();
    Ok(print)
}

/// The project at `root`'s atoms and workflows, by name: each atom's kind,
/// description, file (relative to the project), version, input and output
/// schema ids and permissions; each workflow's file, version and steps, in
/// the order their `after` gives, each as written.
pub(crate) fn listed(root: &Path) -> anyhow::Result<Value> {
    let project = project::discover(root)?;
    let files = collections::collect(&project)?;
    let mut registry = atomic_schema::registry::Registry::new();
    collections::load_schemas(&project, &mut registry).map_err(anyhow::Error::msg)?;
    let base = std::fs::canonicalize(&project.dir).context("the project's directory")?;
    let relative = |file: &Path| -> String {
        file.strip_prefix(&base)
            .unwrap_or(file)
            .display()
            .to_string()
    };
    let mut atoms = std::collections::BTreeMap::new();
    for source in &files["atoms"] {
        let loaded = atom::load(&source.path, &mut registry)?;
        let name = loaded.name.clone();
        anyhow::ensure!(
            atoms.insert(name.clone(), loaded).is_none(),
            "duplicate atom name {name}"
        );
    }
    let mut workflows = Vec::new();
    for source in &files["workflows"] {
        let loaded = workflow::load(&source.path, &atoms, &mut registry)?;
        let steps: Vec<Value> = loaded
            .order
            .iter()
            .map(|id| json!({"id": id, "definition": loaded.definition["steps"][id]}))
            .collect();
        workflows.push(json!({
            "name": loaded.name,
            "file": relative(&loaded.file),
            "version": loaded.version,
            "steps": steps,
        }));
    }
    workflows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let atoms: Vec<Value> = atoms
        .values()
        .map(|a| {
            json!({
                "name": a.name,
                "kind": a.kind,
                "description": a.description,
                "file": relative(&std::fs::canonicalize(&a.file).unwrap_or_else(|_| a.file.clone())),
                "version": a.version,
                "input": a.input,
                "output": a.output,
                "permissions": permissions(&a.frontmatter),
            })
        })
        .collect();
    let mut doc = json!({"atoms": atoms, "workflows": workflows});
    // What an author wrote can hold a secret: a token in a command's
    // arguments, a password in a URL a step passes. Redacted, as everything
    // atomic prints, before the CLI prints it or the API answers it.
    atomic_core::redact::value(&mut doc);
    Ok(doc)
}

/// `atomic definitions`.
pub fn command(root: &Path, json: bool) -> anyhow::Result<()> {
    let listed = listed(root)?;
    if json {
        // What an author wrote is in it: escaped for the terminal, and still
        // the same JSON.
        println!("{}", crate::shown::pretty(&listed)?);
        return Ok(());
    }
    for a in listed["atoms"].as_array().into_iter().flatten() {
        println!(
            "atom {}  {}  {}",
            crate::shown::line(a["name"].as_str().unwrap_or_default()),
            crate::shown::line(a["kind"].as_str().unwrap_or_default()),
            crate::shown::line(a["file"].as_str().unwrap_or_default())
        );
    }
    for w in listed["workflows"].as_array().into_iter().flatten() {
        let steps: Vec<&str> = w["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["id"].as_str())
            .collect();
        println!(
            "workflow {}  {}  steps: {}",
            crate::shown::line(w["name"].as_str().unwrap_or_default()),
            crate::shown::line(w["file"].as_str().unwrap_or_default()),
            crate::shown::line(&steps.join(", "))
        );
    }
    Ok(())
}
