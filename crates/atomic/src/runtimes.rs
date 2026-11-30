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
    /// Put the packages the manifest's lockfile pins in atomic's package
    /// cache ahead of time, for CI and image builds, without changing the
    /// lockfile: from the registry, or with `--from` from an archive of
    /// their tarballs on a machine with no network, every one checked
    /// against the lockfile before any is installed.
    Install {
        /// A tar archive (gzipped or not) of the packages' tarballs, each
        /// named as `npm pack` names it (`<name>-<version>.tgz`, a scope's
        /// `@` dropped and its `/` made `-`).
        #[arg(long, value_name = "ARCHIVE")]
        from: Option<std::path::PathBuf>,
    },
}

/// Run a `runtimes` command for the project `--project` names, or the one
/// the working directory is in.
pub fn run(command: RuntimesCommand, project: Option<&Path>, json: bool) -> anyhow::Result<()> {
    match command {
        RuntimesCommand::Lock => lock(project, json),
        RuntimesCommand::Install { from } => install(project, from, json),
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

#[cfg(not(unix))]
fn install(
    _project: Option<&Path>,
    _from: Option<std::path::PathBuf>,
    _json: bool,
) -> anyhow::Result<()> {
    lock(None, false)
}

/// The request for `project`'s scripts `entries`, to `action`.
#[cfg(unix)]
fn request(
    project: &atomic_core::project::Project,
    root: std::path::PathBuf,
    entries: Vec<std::path::PathBuf>,
    action: atomic_core::deno::LockAction,
) -> anyhow::Result<atomic_core::deno::LockRequest> {
    use anyhow::Context;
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
    Ok(atomic_core::deno::LockRequest {
        project: root,
        lockfile,
        packages,
        entries,
        registry: npm_registry,
        newest: i64::try_from(newest.as_secs()).context("the time is out of range")?,
        allow_packages: project.deno.allow_packages.clone(),
        action,
    })
}

/// The project `--project` names, or the one the working directory is in,
/// and its root, resolved.
#[cfg(unix)]
fn found(
    project: Option<&Path>,
) -> anyhow::Result<(atomic_core::project::Project, std::path::PathBuf)> {
    use anyhow::Context;
    let cwd = std::env::current_dir().context("read the working directory")?;
    let project = crate::target::project_for(project, None, &cwd)?;
    let root = std::fs::canonicalize(project.root())
        .with_context(|| format!("resolve the project {}", project.root().display()))?;
    Ok((project, root))
}

#[cfg(unix)]
fn install(
    project: Option<&Path>,
    from: Option<std::path::PathBuf>,
    json: bool,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let (project, root) = found(project)?;
    let action = match from {
        Some(archive) => atomic_core::deno::LockAction::InstallFrom(
            std::path::absolute(&archive)
                .with_context(|| format!("resolve the archive {}", archive.display()))?,
        ),
        None => atomic_core::deno::LockAction::Install,
    };
    let request = request(&project, root, Vec::new(), action)?;
    let installed = atomic_core::deno::lock(&request).map_err(|message| {
        crate::failure::Failure::new(
            "runtimes.install",
            message,
            "fix what it names, then run `atomic runtimes install` again",
        )
    })?;
    if json {
        println!(
            "{}",
            serde_json::json!({"lockfile": installed.lockfile, "packages": installed.packages})
        );
    } else {
        println!(
            "installed {} package{} from {}",
            installed.packages.len(),
            if installed.packages.len() == 1 {
                ""
            } else {
                "s"
            },
            installed.lockfile.display()
        );
        for package in &installed.packages {
            println!("  npm:{package}");
        }
    }
    Ok(())
}

#[cfg(unix)]
fn lock(project: Option<&Path>, json: bool) -> anyhow::Result<()> {
    use anyhow::Context;
    use atomic_core::{atom, collections};
    let (project, root) = found(project)?;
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
    let request = request(
        &project,
        root,
        entries.clone(),
        atomic_core::deno::LockAction::Lock,
    )?;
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
