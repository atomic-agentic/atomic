// SPDX-License-Identifier: Apache-2.0

//! `atomic runtimes`: the embedded Deno runtime's packages.

use clap::Subcommand;
use std::path::Path;

#[derive(Debug, Subcommand)]
pub enum RuntimesCommand {
    /// Write the manifest's lockfile (`runtime.deno.lock`) from the npm
    /// packages exec atoms' scripts import, resolved from the project's
    /// registry under `minimum_dependency_age` and `allow_packages`, and put
    /// the packages in atomic's package cache.
    Lock,
}

/// Run a `runtimes` command for the project `--project` names, or the one
/// the working directory is in.
pub fn run(command: RuntimesCommand, project: Option<&Path>, json: bool) -> anyhow::Result<()> {
    match command {
        RuntimesCommand::Lock => lock(project, json),
    }
}

#[cfg(not(unix))]
fn lock(_project: Option<&Path>, _json: bool) -> anyhow::Result<()> {
    Err(crate::failure::Failure::new(
        "runtimes.unsupported",
        "scripts run on atomic's embedded Deno runtime, which this platform does not have",
        "lock the project's packages on Linux or macOS",
    )
    .into())
}

#[cfg(unix)]
fn lock(project: Option<&Path>, json: bool) -> anyhow::Result<()> {
    use anyhow::Context;
    use atomic_core::{atom, collections};
    let cwd = std::env::current_dir().context("read the working directory")?;
    let project = crate::target::project_for(project, None, &cwd)?;
    let root = std::fs::canonicalize(project.root())
        .with_context(|| format!("resolve the project {}", project.root().display()))?;
    // Every exec atom's script, as `atomic check` loads the atoms: an atom
    // that does not load is not locked around.
    let files = collections::collect(&project)?;
    let mut registry = atomic_schema::registry::Registry::new();
    collections::load_schemas(&project, &mut registry).map_err(anyhow::Error::msg)?;
    let mut entries = Vec::new();
    for source in &files["atoms"] {
        let atom = atom::load(&source.path, &mut registry)?;
        let Some(script) = atom.frontmatter["exec"]
            .get("script")
            .and_then(|script| script.as_str())
        else {
            continue;
        };
        let dir = atom
            .file
            .parent()
            .with_context(|| format!("{} has no directory", atom.file.display()))?;
        let path = std::fs::canonicalize(dir.join(script))
            .with_context(|| format!("find the script {script} of {}", atom.file.display()))?;
        let entry = path
            .strip_prefix(&root)
            .with_context(|| {
                format!(
                    "the script {} is outside the project {}",
                    path.display(),
                    root.display()
                )
            })?
            .to_owned();
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    let lockfile = project.deno_lock().map_err(anyhow::Error::msg)?;
    let npm_registry = atomic_core::deno::project_registry(&root).map_err(anyhow::Error::msg)?;
    // The package cache a script's child reads.
    let packages = atomic_core::deno::package_cache().map_err(anyhow::Error::msg)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("read the clock")?;
    let newest = now
        .checked_sub(project.deno.minimum_dependency_age)
        .context("runtime.deno.minimum_dependency_age reaches before 1970")?;
    let request = atomic_core::deno::LockRequest {
        project: root,
        lockfile,
        packages,
        entries: entries.clone(),
        registry: npm_registry,
        newest: i64::try_from(newest.as_secs()).context("the time is out of range")?,
        allow_packages: project.deno.allow_packages.clone(),
    };
    let locked = atomic_core::deno::lock(&request).map_err(|message| {
        crate::failure::Failure::new(
            "runtimes.lock",
            message,
            "fix what it names, then run `atomic runtimes lock` again",
        )
    })?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "lockfile": locked.lockfile,
                "scripts": entries,
                "packages": locked.packages,
            })
        );
    } else {
        println!(
            "locked {} package{} for {} script{} in {}",
            locked.packages.len(),
            if locked.packages.len() == 1 { "" } else { "s" },
            entries.len(),
            if entries.len() == 1 { "" } else { "s" },
            locked.lockfile.display()
        );
        for package in &locked.packages {
            println!("  npm:{package}");
        }
    }
    Ok(())
}
