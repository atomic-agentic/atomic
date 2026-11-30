// SPDX-License-Identifier: Apache-2.0
//! The embedded Deno runtime: scripts run on Deno's runtime crates, linked
//! into the atomic binary, in a child process with Deno's permissions built
//! from the atom's declaration.
//!
//! No Deno executable is involved, at build time or at run time. atomic
//! starts itself with [`CHILD_ARG`] and one argument, the request (see
//! [`command`]), much as it starts its Astro compiler. The child:
//!
//! - gets a cleared environment holding only the variables the atom declares
//!   that are set, and `HOME`, pointed at scratch; in Deno's permissions
//!   every other variable reads as unset; a variable that changes the
//!   runtime itself (the loader's, TLS trust, proxies, Rust's, Deno's,
//!   Node's) cannot be declared;
//! - may connect to exactly the hosts in `network`; a declared name may not
//!   resolve into loopback, link-local, private, shared, multicast or
//!   reserved space ([`GUARDED_RANGES`]) unless the declaration names that
//!   exact address and port, and the refusal names the address it resolved
//!   to (except through `fetch`, whose error says only "fetch failed"), so a
//!   script learns where a declared name points. The grant is by address,
//!   not by name: a literal declared without a port grants every port of
//!   that address to every declared name that resolves to it. IPv6
//!   addresses that carry an IPv4 one (mapped, compatible, NAT64) are
//!   judged as it; SOCKS proxies, which resolve names past these checks,
//!   cannot be configured.
//!   `Deno.resolveDns` needs net access to the system resolver, which is
//!   usually such an address and undeclared, so it is refused;
//! - may read the project, its inputs, scratch and the package cache, write
//!   only scratch, and read or change machine facts only as `sys` names
//!   them (`setPriority` changes one); Deno's permissions refuse atomic's
//!   state directory, and each path is checked where its links lead;
//! - may not start a process, load native code, start a worker, make a
//!   symbolic link (Deno asks for read and write permission everywhere),
//!   use `node:wasi` or prompt; a hard link needs read and write permission
//!   on its target and write permission where it goes;
//! - loads modules (`import` and `require()`) only from the project, and
//!   npm packages only from inside the package cache, as the project's
//!   `deno.lock` pins them, which is frozen: an import the lockfile lacks
//!   fails, nothing is downloaded, and a module from a URL (`https:`,
//!   `jsr:`, `data:` or any other scheme) is refused. Cached packages are
//!   not checked again against the lockfile's integrity hashes when they
//!   load: whoever can write the package cache decides what they hold;
//! - runs under limits on its memory, its V8 heap, its CPU time and its
//!   open files, with no core files, in a session of its own, and is killed
//!   at its time limit. The parent names the time limit, the memory limit
//!   where it holds it (macOS) and the CPU limit from what it saw itself:
//!   its own kill, its memory readings, the CPU time the kernel counted. The heap limit and the
//!   ArrayBuffer budget come from the child's exit status instead (see
//!   [`crate::child_exit`]), which a script can give with `Deno.exit` too:
//!   the error then names the status and what the runtime means by it, not
//!   a limit the parent saw reached.
//!
//! A refusal names what was refused: the host, variable or path.
//!
//! These checks run in the child's own process, between a path's check and
//! its use. They are not a boundary against a link another process makes
//! while the script runs, or against a hard link to a state file placed in
//! the project beforehand: the OS sandbox around the child is. [`confined`]
//! and [`run_confined`] run the child through an execution backend's
//! sandbox (Codex's Linux sandbox, on the local backend), which keeps it out
//! of atomic's private state, the declaration's state directory and the
//! places the caller denies, lets it write only scratch and gives it no
//! network, whatever Deno's permissions allow. A backend that cannot confine
//! it, as on a platform atomic has no sandbox for, refuses to run it.
//! `run` and `run_command` start the child unconfined, for the suites that
//! test the runtime itself: only a build with the `deno-unconfined-tests`
//! feature, which nothing that runs atoms enables, has them.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

mod child;
mod lock;
#[cfg(test)]
mod lock_tests;
#[cfg(test)]
mod tests;

pub use child::serve;
pub use lock::serve as serve_lock;

/// The argument that makes the atomic binary run one script on the embedded
/// Deno runtime.
pub const CHILD_ARG: &str = "__atomic-deno";

/// The V8 heap a script may use; its ArrayBuffers may hold as much again.
pub(crate) const HEAP_LIMIT: usize = 1024 * 1024 * 1024;

/// The writable memory a script's child may hold: its heap, its buffers and
/// the runtime's own threads and data.
pub(crate) fn memory_limit(heap: usize) -> u64 {
    crate::compiler_host::limits::OUTSIDE_HEAP + 2 * heap as u64
}

/// The most a script may write on stdout, in bytes; more fails the run.
pub const STDOUT_LIMIT: usize = 8 * 1024 * 1024;

/// What a script may do, from its atom's declaration and the attempt's
/// directories. Paths are absolute.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declaration {
    /// The project: readable, the root modules load from, and where the
    /// lockfile is.
    pub project: PathBuf,
    /// Further readable files or directories (the attempt's inputs).
    #[serde(default)]
    pub inputs: Vec<PathBuf>,
    /// The attempt's scratch directory: the only writable one, and `HOME`.
    pub scratch: PathBuf,
    /// atomic's state directory, which the script may neither read nor
    /// write, and which may not overlap anything it may.
    pub state: PathBuf,
    /// The package cache npm packages are read from; read-only.
    pub packages: PathBuf,
    /// The lockfile, relative to the project unless absolute; it must be
    /// inside the project. A lockfile that does not exist is an empty one.
    #[serde(default = "default_lockfile")]
    pub lockfile: PathBuf,
    /// The module to run, relative to the project.
    pub entry: PathBuf,
    /// The hosts (`host` or `host:port`) the script may connect to.
    #[serde(default)]
    pub network: Vec<String>,
    /// The environment variables the script may read.
    #[serde(default)]
    pub env: Vec<String>,
    /// The machine facts (Deno's `sys` names, `osRelease` say) it may read.
    #[serde(default)]
    pub sys: Vec<String>,
    /// When set, the only npm packages the project's own modules may import
    /// (the manifest's `runtime.deno.allow_packages`); packages those
    /// import are theirs.
    #[serde(default)]
    pub allow_packages: Option<Vec<String>>,
    /// The npm registry packages were locked from (the project's `.npmrc`
    /// `registry`), which names their folder in the package cache; the
    /// default registry when `None`.
    #[serde(default)]
    pub registry: Option<String>,
}

fn default_lockfile() -> PathBuf {
    PathBuf::from("deno.lock")
}

impl Default for Declaration {
    /// Nothing declared, and the lockfile at `deno.lock`.
    fn default() -> Self {
        Self {
            project: PathBuf::new(),
            inputs: Vec::new(),
            scratch: PathBuf::new(),
            state: PathBuf::new(),
            packages: PathBuf::new(),
            lockfile: default_lockfile(),
            entry: PathBuf::new(),
            network: Vec::new(),
            env: Vec::new(),
            sys: Vec::new(),
            allow_packages: None,
            registry: None,
        }
    }
}

/// What the child is asked to do: the declaration and its limits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) declaration: Declaration,
    /// The parent has resolved this declaration's state directory and put that
    /// exact path on the OS deny list. Seatbelt blocks even its metadata.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    state_masked: bool,
    /// The V8 heap limit, in bytes.
    pub(crate) heap: usize,
    /// The CPU seconds the child may use, over all of its threads.
    pub(crate) cpu_seconds: u64,
}

/// The argument that makes the atomic binary lock a project's scripts'
/// packages (`atomic runtimes lock`).
pub const LOCK_ARG: &str = "__atomic-deno-lock";

/// What `atomic runtimes lock` asks of its child: the scripts whose imports
/// to lock, and where. Paths are absolute but `lockfile` and `entries`,
/// which are relative to the project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockRequest {
    /// The project root the scripts and the lockfile are inside.
    pub project: PathBuf,
    /// The lockfile to write, inside the project.
    pub lockfile: PathBuf,
    /// The package cache to fill, as a script's child reads it.
    pub packages: PathBuf,
    /// Each script's module, relative to the project.
    pub entries: Vec<PathBuf>,
    /// The registry to resolve from (the project's `.npmrc` `registry`);
    /// the default registry when `None`.
    pub registry: Option<String>,
    /// No release published at or after this time, in seconds since the
    /// Unix epoch, may be locked.
    pub newest: i64,
    /// When set, the only npm packages the scripts may import.
    pub allow_packages: Option<Vec<String>>,
    /// What to do: lock the scripts' imports, or install what the lockfile
    /// pins.
    #[serde(default)]
    pub action: LockAction,
}

/// What a [`LockRequest`] asks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LockAction {
    /// Resolve the scripts' imports and write the lockfile
    /// (`atomic runtimes lock`).
    #[default]
    Lock,
    /// Put what the frozen lockfile pins in the package cache, from the
    /// registry (`atomic runtimes install`).
    Install,
    /// The same from an archive of the packages' tarballs, fetching nothing
    /// (`atomic runtimes install --from`).
    InstallFrom(PathBuf),
}

/// What a lock wrote: the lockfile and the packages it pins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Locked {
    /// The lockfile, resolved.
    pub lockfile: PathBuf,
    /// Each package the lockfile pins, as `name@version`, sorted.
    pub packages: Vec<String>,
}

/// The variable Deno's resolver reads the npm registry from.
pub(crate) const REGISTRY_VARIABLE: &str = "NPM_CONFIG_REGISTRY";

/// The npm registry the project at `dir` names in its `.npmrc`, `None` when
/// it has no `.npmrc` or names none. Only `registry=<http or https URL>`
/// is read; any other setting (a scope's registry, a token) is refused
/// rather than ignored, since
/// locking and running would not honour it. Comments and blank lines are
/// passed over. An `.npmrc` that is there but cannot be read refuses.
pub fn project_registry(dir: &Path) -> Result<Option<String>, String> {
    let path = dir.join(".npmrc");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let mut registry = None;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let refuse = |why: &str| format!("{}:{}: {why}", path.display(), index + 1);
        let Some((key, value)) = line.split_once('=') else {
            return Err(refuse("not a `key=value` setting"));
        };
        if key.trim() != "registry" {
            return Err(refuse(&format!(
                "atomic reads only `registry` from .npmrc, not `{}`",
                key.trim()
            )));
        }
        let value = value.trim();
        let url = url::Url::parse(value)
            .map_err(|e| refuse(&format!("the registry {value:?} is not a URL: {e}")))?;
        if !web_registry(&url) {
            return Err(refuse(&format!(
                "the registry {value:?} is not an https URL (or http to this machine) with a host and no credentials"
            )));
        }
        let mut text = url.to_string();
        if !text.ends_with('/') {
            text.push('/');
        }
        registry = Some(text);
    }
    Ok(registry)
}

/// The package cache scripts load npm packages from and
/// `atomic runtimes lock` fills: `<atomic home>/deno`, laid out as Deno lays
/// out a cache (npm packages under `npm/<registry>/`), made private if it is
/// missing.
pub fn package_cache() -> Result<PathBuf, String> {
    let packages = crate::state::base_dir()
        .map_err(|e| e.to_string())?
        .join("deno");
    crate::state::private_dir(&packages).map_err(|e| e.to_string())?;
    Ok(packages)
}

/// Whether `url` can name a registry: `https`, or `http` to this machine's
/// loopback only, with a host, and no credentials, query or fragment.
fn web_registry(url: &url::Url) -> bool {
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(name)) => name == "localhost",
        None => false,
    };
    let secure = match url.scheme() {
        "https" => true,
        "http" => loopback,
        _ => false,
    };
    secure
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// How long a lock may take before its child is killed.
const LOCK_TIME_LIMIT: Duration = Duration::from_secs(600);

/// Lock `request`'s scripts' packages, in a child of this atomic binary
/// ([`LOCK_ARG`]) with an environment of its own: `HOME` an empty
/// directory, so no user `.npmrc` is read, the proxy variables this
/// process has, and nothing else. The child resolves from the request's
/// registry, refuses what the manifest's settings refuse, fills the package
/// cache and writes the lockfile.
pub fn lock(request: &LockRequest) -> Result<Locked, String> {
    request.check()?;
    let home = tempfile::tempdir_in(&request.packages)
        .map_err(|e| format!("cannot make the lock's home directory: {e}"))?;
    let program = std::env::current_exe()
        .map_err(|e| format!("cannot find the atomic binary to lock with: {e}"))?;
    let text = serde_json::to_string(request).map_err(|e| e.to_string())?;
    let mut command = std::process::Command::new(program);
    command
        .arg(LOCK_ARG)
        .arg(text)
        .env_clear()
        .env(HOME, home.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for name in child::PROXY_VARIABLES
        .iter()
        .copied()
        .chain(["NO_PROXY", "no_proxy"])
    {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start the lock: {e}"))?;
    let read = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = std::io::Read::read_to_end(&mut pipe, &mut bytes);
            }
            bytes
        })
    };
    let stdout = read(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = read(child.stderr.take().map(|p| Box::new(p) as _));
    let deadline = std::time::Instant::now() + LOCK_TIME_LIMIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!(
                    "the lock did not finish within {} seconds",
                    LOCK_TIME_LIMIT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("cannot wait for the lock: {e}"));
            }
        }
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    drop(home);
    let status = status?;
    let stderr = crate::redact::text(String::from_utf8_lossy(&stderr).trim()).into_owned();
    if !status.success() {
        return Err(if stderr.is_empty() {
            format!("the lock failed ({status})")
        } else {
            stderr
        });
    }
    serde_json::from_slice(&stdout)
        .map_err(|e| format!("the lock reported nothing it locked ({e}): {stderr}"))
}

/// A declaration whose paths have been resolved and checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Checked {
    pub(crate) project: PathBuf,
    pub(crate) inputs: Vec<PathBuf>,
    pub(crate) scratch: PathBuf,
    pub(crate) state: PathBuf,
    pub(crate) packages: PathBuf,
    /// Inside the project; it may not exist, which reads as empty.
    pub(crate) lockfile: PathBuf,
    pub(crate) entry: PathBuf,
    pub(crate) network: Vec<String>,
    pub(crate) env: Vec<String>,
    pub(crate) sys: Vec<String>,
    pub(crate) allow_packages: Option<Vec<String>>,
    pub(crate) registry: Option<String>,
}

/// The variable that always points at scratch.
const HOME: &str = "HOME";

/// Resolve `path` through its links. Any failure refuses, naming the path:
/// a declared directory that is missing, unreadable or a link loop cannot
/// be confined.
fn resolve(what: &str, path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!(
            "the script's {what} {} is not an absolute path",
            path.display()
        ));
    }
    std::fs::canonicalize(path)
        .map_err(|e| format!("cannot resolve the script's {what} {}: {e}", path.display()))
}

pub(crate) fn directory(what: &str, path: &Path) -> Result<PathBuf, String> {
    let resolved = resolve(what, path)?;
    let metadata = std::fs::metadata(&resolved)
        .map_err(|e| format!("cannot read the script's {what} {}: {e}", path.display()))?;
    if !metadata.is_dir() {
        return Err(format!(
            "the script's {what} {} is not a directory",
            path.display()
        ));
    }
    Ok(resolved)
}

/// Whether `a` and `b` overlap: one is `b`, or inside it, or holds it.
fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

impl Declaration {
    /// Resolve and check the declaration: every path must resolve, the
    /// state directory may overlap nothing the script may read or write,
    /// the entry and the lockfile must be inside the project, and each
    /// name must be one Deno takes literally (no wildcard, no empty name).
    pub(crate) fn check(&self) -> Result<Checked, String> {
        self.check_with_state(None)
    }

    fn check_with_state(&self, masked_state: Option<&Path>) -> Result<Checked, String> {
        let project = directory("project", &self.project)?;
        let scratch = directory("scratch directory", &self.scratch)?;
        let state = match masked_state {
            Some(path) => path.to_owned(),
            None => directory("state directory", &self.state)?,
        };
        let packages = directory("package cache", &self.packages)?;
        let inputs = self
            .inputs
            .iter()
            .map(|input| resolve("input", input))
            .collect::<Result<Vec<_>, _>>()?;
        for (what, path) in [
            ("project", &project),
            ("scratch directory", &scratch),
            ("package cache", &packages),
        ]
        .into_iter()
        .chain(inputs.iter().map(|input| ("input", input)))
        {
            if overlaps(path, &state) {
                return Err(format!(
                    "the script's {what} {} overlaps atomic's state directory {}, which scripts may not read",
                    path.display(),
                    state.display()
                ));
            }
        }
        let entry = resolve(
            "entry module",
            &inside_project(&project, "entry module", &self.entry)?,
        )?;
        if !entry.starts_with(&project) {
            return Err(format!(
                "the script's entry module {} is outside the project {}",
                self.entry.display(),
                project.display()
            ));
        }
        let lockfile = lockfile_in(&project, &self.lockfile)?;
        if let Some(allow) = &self.allow_packages {
            check_lockfile_allowed(&lockfile, allow)?;
        }
        // Scratch is writable, so it may not hold, or be held by, anything
        // read as code or data the script did not write.
        for (what, path) in [("project", &project), ("package cache", &packages)]
            .into_iter()
            .chain(inputs.iter().map(|input| ("input", input)))
        {
            if overlaps(&scratch, path) {
                return Err(format!(
                    "the script's scratch directory {} overlaps its {what} {}",
                    scratch.display(),
                    path.display()
                ));
            }
        }
        for host in &self.network {
            check_host(host)?;
        }
        for name in &self.env {
            check_env_name(name)?;
        }
        for fact in &self.sys {
            if fact.is_empty() || !fact.chars().all(|c| c.is_ascii_alphabetic()) {
                return Err(format!(
                    "the script declares the machine fact {fact:?}, which is not a fact's name"
                ));
            }
        }
        let mut env = self.env.clone();
        env.push(HOME.to_owned());
        env.sort();
        env.dedup();
        Ok(Checked {
            project,
            inputs,
            scratch,
            state,
            packages,
            lockfile,
            entry,
            network: self.network.clone(),
            env,
            sys: self.sys.clone(),
            allow_packages: self.allow_packages.clone(),
            registry: self.registry.clone(),
        })
    }
}

/// `relative`, joined to `project` (already resolved), with its directory
/// resolved through its links, refused unless that is inside the project.
fn inside_project(project: &Path, what: &str, relative: &Path) -> Result<PathBuf, String> {
    let joined = project.join(relative);
    let parent = joined
        .parent()
        .ok_or_else(|| format!("the script's {what} {} has no directory", joined.display()))?;
    let name = joined
        .file_name()
        .ok_or_else(|| format!("the script's {what} {} names no file", joined.display()))?;
    let placed = resolve(what, parent)?.join(name);
    if !placed.starts_with(project) {
        return Err(format!(
            "the script's {what} {} is outside the project {}",
            relative.display(),
            project.display()
        ));
    }
    Ok(placed)
}

/// The lockfile at `relative` in `project` (already resolved): inside the
/// project where its links lead. A lockfile that is not there is an empty
/// one; one that is there must be a file whose npm packages stay inside the
/// package cache ([`check_lockfile`]), and anything else refuses.
pub(crate) fn lockfile_in(project: &Path, relative: &Path) -> Result<PathBuf, String> {
    let lockfile = inside_project(project, "lockfile", relative)?;
    match std::fs::symlink_metadata(&lockfile) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(lockfile),
        Err(e) => Err(format!(
            "cannot read the script's lockfile {}: {e}",
            lockfile.display()
        )),
        Ok(_) => {
            let resolved = resolve("lockfile", &lockfile)?;
            if !resolved.starts_with(project) {
                return Err(format!(
                    "the script's lockfile {} is outside the project {}",
                    relative.display(),
                    project.display()
                ));
            }
            if !std::fs::metadata(&resolved).is_ok_and(|m| m.is_file()) {
                return Err(format!(
                    "the script's lockfile {} is not a file",
                    relative.display()
                ));
            }
            check_lockfile(&resolved)?;
            Ok(resolved)
        }
    }
}

/// The npm packages a lockfile names must be ones whose cache folder stays
/// inside the package cache: the folder is built from the name, so a name
/// with a `..` or a separator in it would lead the resolver outside. Each
/// lockfile version keeps its packages in its own place (2: `npm.packages`;
/// 3: `packages.npm`; 4 and 5: `npm`), and Deno upgrades an older one as it
/// reads it, reading each package's metadata from the cache as it goes, so
/// every version is checked before Deno sees it. A version other than 2 to
/// 5, or a lockfile that cannot be read or parsed, refuses.
fn check_lockfile(path: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the script's lockfile {}: {e}", path.display()))?;
    let lock: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("the script's lockfile {} is not JSON: {e}", path.display()))?;
    let version = lock.get("version").and_then(serde_json::Value::as_str);
    let packages = match version {
        Some("4" | "5") => lock.get("npm"),
        Some("3") => lock.get("packages").and_then(|p| p.get("npm")),
        Some("2") => lock.get("npm").and_then(|n| n.get("packages")),
        _ => return Err(unknown_lockfile_version(path, version)),
    };
    let Some(packages) = packages else {
        return Ok(());
    };
    let packages = packages.as_object().ok_or_else(|| {
        format!(
            "the script's lockfile {} has npm packages that are not an object",
            path.display()
        )
    })?;
    for id in packages.keys() {
        if !npm_package_id(id) {
            return Err(format!(
                "the script's lockfile {} names the npm package {id:?}, which is not a package's name and version",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Refuses a lockfile, when there is one, whose top-level npm specifiers
/// name a package `allow` does not cover: a pin added by hand, or left from
/// before the list, would otherwise be in the package cache and loadable.
fn check_lockfile_allowed(path: &Path, allow: &[String]) -> Result<(), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "cannot read the script's lockfile {}: {e}",
                path.display()
            ));
        }
    };
    let doc: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("the script's lockfile {} is not JSON: {e}", path.display()))?;
    let specifiers = match doc.get("version").and_then(serde_json::Value::as_str) {
        Some("4" | "5") => doc.get("specifiers"),
        Some("3") => doc.get("packages").and_then(|p| p.get("specifiers")),
        Some("2") => doc.get("npm").and_then(|n| n.get("specifiers")),
        version => return Err(unknown_lockfile_version(path, version)),
    };
    let Some(specifiers) = specifiers else {
        return Ok(());
    };
    let specifiers = specifiers.as_object().ok_or_else(|| {
        format!(
            "the script's lockfile {} has specifiers that are not an object",
            path.display()
        )
    })?;
    for specifier in specifiers.keys() {
        let Some(rest) = specifier.strip_prefix("npm:") else {
            continue;
        };
        let name = match rest.strip_prefix('@') {
            Some(scoped) => scoped.split_once('@').map(|(name, _)| format!("@{name}")),
            None => rest.split_once('@').map(|(name, _)| name.to_owned()),
        }
        .unwrap_or_else(|| rest.to_owned());
        if !allow
            .iter()
            .any(|pattern| crate::project::package_allowed(pattern, &name))
        {
            return Err(format!(
                "the script's lockfile {} pins npm:{name}, which the manifest's runtime.deno.allow_packages does not allow",
                path.display()
            ));
        }
    }
    Ok(())
}

/// The refusal of a lockfile version the runtime does not read.
fn unknown_lockfile_version(path: &Path, version: Option<&str>) -> String {
    format!(
        "the script's lockfile {} has version {}, and the runtime reads versions 2 to 5",
        path.display(),
        version.map_or_else(|| "none".to_owned(), |v| format!("{v:?}"))
    )
}

/// `name@version`, with an optional `@scope/` and peer suffix: each part of
/// the name made only of the characters npm allows and never `.` or `..`,
/// and a version with no separator.
fn npm_package_id(id: &str) -> bool {
    let part = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '-'))
    };
    // A scoped name starts with `@`, so its version follows the second one.
    let (name, version) = match id.strip_prefix('@') {
        Some(scoped) => match scoped.split_once('@') {
            Some((name, version)) => (Some(name), version),
            None => (None, ""),
        },
        None => match id.split_once('@') {
            Some((name, version)) => (Some(name), version),
            None => (None, ""),
        },
    };
    let name_ok = match (id.starts_with('@'), name) {
        (true, Some(name)) => name
            .split_once('/')
            .is_some_and(|(scope, bare)| part(scope) && part(bare)),
        (false, Some(name)) => part(name),
        (_, None) => false,
    };
    name_ok && !version.is_empty() && !version.contains(['/', '\\', '\0'])
}

/// A host Deno takes literally: a name or address with an optional port.
/// An empty entry, a wildcard or anything with a scheme, path or list
/// separator is refused, since Deno reads some of them as "any host", and
/// so is the unspecified address (`0.0.0.0`, `::`).
fn check_host(host: &str) -> Result<(), String> {
    let refused = |why: &str| {
        Err(format!(
            "the script declares the host {host:?}, which {why}"
        ))
    };
    if host.is_empty() {
        return refused("is empty");
    }
    if host.contains('*') {
        return refused("is a wildcard; name each host");
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']' | '_'))
    {
        return refused("is not a host name or address with an optional port");
    }
    if literal_ip(host).is_some_and(|ip| ip.is_unspecified()) {
        return refused("is the unspecified address, which means every address");
    }
    if !host.starts_with('[') && host.matches(':').count() > 1 {
        return refused(
            "is an IPv6 address without brackets; write it as [address] or [address]:port",
        );
    }
    if let Some(std::net::IpAddr::V6(v6)) = literal_ip(host)
        && (v6.to_ipv4_mapped().is_some() || embeds_ipv4(v6))
    {
        return refused(
            "is an IPv6 address that carries an IPv4 address; declare the IPv4 address itself",
        );
    }
    let bare = host_part(host);
    if literal_ip(host).is_none() && numeric_shorthand(bare) {
        return refused(
            "is an address in a shorthand form (decimal, hex or octal parts); write it in full",
        );
    }
    Ok(())
}

/// Whether `v6` is an IPv4-compatible (`::a.b.c.d`, other than `::` and
/// `::1`) or NAT64 (`64:ff9b::a.b.c.d`) address, which reaches an IPv4 one.
fn embeds_ipv4(v6: std::net::Ipv6Addr) -> bool {
    let segments = v6.segments();
    let low = (u32::from(segments[6]) << 16) | u32::from(segments[7]);
    (segments[..6].iter().all(|s| *s == 0) && low > 1)
        || segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0]
}

/// A host entry without its port.
fn host_part(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split_once(']').map_or(rest, |(ip, _)| ip);
    }
    match host.matches(':').count() {
        1 => host.split_once(':').map_or(host, |(name, _)| name),
        _ => host,
    }
}

/// Whether `host` is made only of decimal or `0x` hex parts: a form the
/// system resolver reads as an IPv4 address (`0`, `127.1`, `0x7f000001`,
/// `2130706433`, `0177.0.0.1`) that is not written in full.
fn numeric_shorthand(host: &str) -> bool {
    !host.is_empty()
        && host.split('.').all(|part| {
            !part.is_empty()
                && (part.chars().all(|c| c.is_ascii_digit())
                    || part
                        .strip_prefix("0x")
                        .or_else(|| part.strip_prefix("0X"))
                        .is_some_and(|hex| hex.chars().all(|c| c.is_ascii_hexdigit())))
        })
}

/// The address a host entry names literally, without its port: `1.2.3.4`,
/// `1.2.3.4:80`, `::1` or `[::1]:80`.
pub(crate) fn literal_ip(host: &str) -> Option<std::net::IpAddr> {
    if let Ok(ip) = host.parse() {
        return Some(ip);
    }
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split_once(']').and_then(|(ip, _)| ip.parse().ok());
    }
    host.rsplit_once(':').and_then(|(ip, _)| ip.parse().ok())
}

/// The address ranges a name may not resolve into unless the declaration
/// names the exact address (and port) itself: loopback, link-local (cloud
/// metadata at 169.254.169.254 among them), private and shared (CGNAT,
/// which holds Alibaba's metadata address and Tailscale's), benchmarking,
/// multicast, reserved, broadcast and this-network IPv4 space, and IPv6
/// loopback, unspecified, link-local and unique-local space. IPv4-mapped
/// IPv6 answers are compared as IPv4. The host's own public address is not
/// among them: only the OS sandbox can keep a script from it.
pub(crate) const GUARDED_RANGES: [&str; 16] = [
    "127.0.0.0/8",
    "169.254.0.0/16",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "198.18.0.0/15",
    "224.0.0.0/4",
    "240.0.0.0/4",
    "255.255.255.255/32",
    "0.0.0.0/8",
    "::1/128",
    "::/128",
    "fe80::/10",
    "fc00::/7",
    "ff00::/8",
];

/// The guarded ranges in the form Deno's deny list takes (IPv4 ranges and
/// single IPv6 addresses; it takes no IPv6 ranges), less those holding an
/// address the declaration names. The deny list is the first check of a
/// resolved address; [`granted_addresses`] and the resolved-address policy
/// the child sets hold every guarded range exactly.
pub(crate) fn denied_ranges(network: &[String]) -> Vec<String> {
    let declared: Vec<std::net::IpAddr> = network.iter().filter_map(|h| literal_ip(h)).collect();
    GUARDED_RANGES
        .iter()
        .filter_map(|range| {
            let (base, bits) = range.split_once('/')?;
            let (base, bits) = (
                base.parse::<std::net::IpAddr>().ok()?,
                bits.parse::<u32>().ok()?,
            );
            if declared.iter().any(|ip| in_range(*ip, base, bits)) {
                return None;
            }
            match base {
                std::net::IpAddr::V4(_) => Some((*range).to_owned()),
                std::net::IpAddr::V6(v6) if bits == 128 => Some(format!("[{v6}]")),
                std::net::IpAddr::V6(_) => None,
            }
        })
        .collect()
}

/// The addresses the declaration names literally, each with its port or
/// with none for any port.
pub(crate) fn granted_addresses(network: &[String]) -> Vec<(std::net::IpAddr, Option<u16>)> {
    network
        .iter()
        .filter_map(|host| {
            let ip = literal_ip(host)?;
            let port = if let Some(rest) = host.strip_prefix('[') {
                rest.split_once("]:")
                    .and_then(|(_, port)| port.parse().ok())
            } else if host.parse::<std::net::IpAddr>().is_ok() {
                None
            } else {
                host.rsplit_once(':')
                    .and_then(|(_, port)| port.parse().ok())
            };
            Some((ip, port))
        })
        .collect()
}

fn in_range(ip: std::net::IpAddr, base: std::net::IpAddr, bits: u32) -> bool {
    use std::net::IpAddr;
    match (ip, base) {
        (IpAddr::V4(ip), IpAddr::V4(base)) => {
            let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
            u32::from(ip) & mask == u32::from(base) & mask
        }
        (IpAddr::V6(ip), IpAddr::V6(base)) => {
            let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
            u128::from(ip) & mask == u128::from(base) & mask
        }
        _ => false,
    }
}

/// A variable's name, literally: no wildcard, `=` or NUL, and not empty.
fn check_env_name(name: &str) -> Result<(), String> {
    let refused = || {
        Err(format!(
            "the script declares the environment variable {name:?}, which is not a variable's name"
        ))
    };
    if name.is_empty() {
        return refused();
    }
    if name.contains(['=', '\0', '*']) {
        return refused();
    }
    let upper = name.to_ascii_uppercase();
    if RUNTIME_ENV_PREFIXES
        .iter()
        .any(|prefix| upper.starts_with(prefix))
        || RUNTIME_ENV_NAMES.contains(&upper.as_str())
        || upper.ends_with("_PROXY")
    {
        return Err(format!(
            "the script declares the environment variable {name}, which changes how the runtime itself loads, connects, trusts certificates or records TLS keys"
        ));
    }
    Ok(())
}

/// Variables that reach the runtime itself, not just the script: the
/// dynamic loader, the allocator, Rust and Deno settings, TLS trust, TLS
/// key logging, proxies and the headers Deno adds to every fetch. The child process holds every declared variable, so none of
/// these may be declared.
const RUNTIME_ENV_PREFIXES: [&str; 11] = [
    "LD_",
    "DYLD_",
    "MALLOC_",
    "GLIBC_",
    "RUST_",
    "DENO_",
    "NODE_",
    "NPM_CONFIG_",
    "SSL_",
    "OPENSSL_",
    "ATOMIC_WORKER_",
];

/// Single variables of the same kind ([`RUNTIME_ENV_PREFIXES`]).
const RUNTIME_ENV_NAMES: [&str; 12] = [
    "NO_PROXY",
    // Where Deno's TLS writes every connection's keys, outside its own
    // write permission.
    "SSLKEYLOGFILE",
    // Headers Deno's fetch adds to every request.
    "X_DENO_FETCH_TOKEN",
    "CDN_LOOP",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "GCONV_PATH",
    "HOSTALIASES",
    "RES_OPTIONS",
    "LOCALDOMAIN",
    "LOCPATH",
    "TZDIR",
];

/// How the parent starts a script's child: the atomic binary, its
/// arguments, and its whole environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptCommand {
    /// The atomic binary.
    pub program: PathBuf,
    /// [`CHILD_ARG`] and the request.
    pub args: Vec<String>,
    /// `HOME` at scratch, and each declared variable this process has.
    pub env: Vec<(String, String)>,
    /// The CPU seconds the request gives the child, which the parent
    /// checks against the child's own CPU use when it ends.
    pub cpu_seconds: u64,
}

/// The command that runs `declaration`'s script on the embedded runtime for
/// at most `time_limit`: this atomic binary with [`CHILD_ARG`] and the
/// request, and an environment of `HOME` (scratch) and every declared
/// variable this process has set. A declared variable that is not set is
/// left out, so the script reads it as unset; one whose value is not UTF-8
/// refuses.
pub fn command(declaration: &Declaration, time_limit: Duration) -> Result<ScriptCommand, String> {
    command_with(
        declaration,
        &declaration.check()?,
        false,
        time_limit,
        &|name| match std::env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(format!(
                "the environment variable {name} the script declares is not UTF-8"
            )),
        },
    )
}

/// [`command`], with each declared variable's value from `value`: `None`
/// for one that is not set.
fn command_with(
    declaration: &Declaration,
    checked: &Checked,
    state_masked: bool,
    time_limit: Duration,
    value: &dyn Fn(&str) -> Result<Option<String>, String>,
) -> Result<ScriptCommand, String> {
    let program = std::env::current_exe()
        .map_err(|e| format!("cannot find the atomic binary to run the script: {e}"))?;
    let request = Request {
        declaration: Declaration {
            state: checked.state.clone(),
            ..declaration.clone()
        },
        state_masked,
        heap: HEAP_LIMIT,
        cpu_seconds: cpu_seconds(time_limit),
    };
    let request = serde_json::to_string(&request).map_err(|e| e.to_string())?;
    let mut env = vec![(HOME.to_owned(), path_text(&checked.scratch)?)];
    for name in &declaration.env {
        if name == HOME {
            continue;
        }
        if let Some(value) = value(name)? {
            env.push((name.clone(), value));
        }
    }
    Ok(ScriptCommand {
        program,
        args: vec![CHILD_ARG.to_owned(), request],
        env,
        cpu_seconds: cpu_seconds(time_limit),
    })
}

fn path_text(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("the path {} is not UTF-8", path.display()))
}

/// The CPU time a script with `time_limit` may use: the wall-clock limit
/// and two seconds more, as the compiler's limit exceeds its deadline.
fn cpu_seconds(time_limit: Duration) -> u64 {
    time_limit.as_secs().saturating_add(2).max(3)
}

/// How a script's child ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finished {
    /// Its exit status: 0 when the script finished, the script's own code
    /// from `Deno.exit`, or 1 when it threw or was refused at load.
    pub code: i32,
    /// Its standard output.
    pub stdout: Vec<u8>,
    /// Its standard error: the first [`atomic_exec::process::STDERR_LIMIT`]
    /// bytes it wrote, as UTF-8 (anything else replaced), of which the last
    /// [`crate::redact::MAX_TEXT`] characters are kept, redacted and made
    /// safe for a terminal, with its lines and tabs.
    pub stderr: Vec<u8>,
}

/// Run `declaration`'s script with `stdin` on its standard input, and wait
/// at most `time_limit` for it.
///
/// The child is killed at the time limit, at its memory limit (which it
/// holds itself where the operating system can, and its parent holds where
/// it cannot, see `child_memory`) or when it writes more than
/// [`STDOUT_LIMIT`]; each of those is an error, as is a child stopped by a
/// signal. A child that exits has finished, whatever its code.
#[cfg(any(test, feature = "deno-unconfined-tests"))]
pub fn run(
    declaration: &Declaration,
    stdin: &[u8],
    time_limit: Duration,
) -> Result<Finished, String> {
    let script = command(declaration, time_limit)?;
    run_command(&script, stdin, time_limit)
}

/// Run `script`, a command [`command`] made, as [`run`] does: for a caller
/// that starts another atomic binary than this one.
#[cfg(any(test, feature = "deno-unconfined-tests"))]
pub fn run_command(
    script: &ScriptCommand,
    stdin: &[u8],
    time_limit: Duration,
) -> Result<Finished, String> {
    use crate::child_memory::{Breach, INTERVAL, Watch};
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    let mut command = Command::new(&script.program);
    command
        .args(&script.args)
        .env_clear()
        .envs(script.env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::compiler_process::new_session(&mut command);
    #[cfg(target_os = "macos")]
    let mut supervisor = crate::worker_lifetime::Supervisor::prepare(&mut command)
        .map_err(|e| format!("cannot start the script: {e}"))?;
    let mut child = command.spawn().map_err(|e| {
        format!(
            "cannot start the script with {}: {e}",
            script.program.display()
        )
    })?;
    #[cfg(target_os = "macos")]
    supervisor.child_spawned();
    let kill = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    let (Some(mut input), Some(mut output), Some(mut errors)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        kill(&mut child);
        return Err("the script's standard streams are missing".to_owned());
    };
    let stdin = stdin.to_vec();
    // A child that stops reading cannot hold the parent on a blocked write.
    std::thread::spawn(move || {
        let _ = input.write_all(&stdin);
    });
    let (finished_output, outputs) = std::sync::mpsc::channel::<Result<Vec<u8>, String>>();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = (&mut output)
            .take(STDOUT_LIMIT as u64 + 1)
            .read_to_end(&mut bytes);
        let _ = finished_output.send(match read {
            Ok(_) if bytes.len() > STDOUT_LIMIT => Err(format!(
                "the script wrote more than {STDOUT_LIMIT} bytes on its standard output"
            )),
            Ok(_) => Ok(bytes),
            Err(e) => Err(format!("reading the script's output: {e}")),
        });
    });
    let stderr = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = (&mut errors)
            .take(atomic_exec::process::STDERR_LIMIT as u64)
            .read_to_end(&mut bytes);
        let _ = std::io::copy(&mut errors, &mut std::io::sink());
        bytes
    });
    let mut memory = Watch::for_child(memory_limit(HEAP_LIMIT));
    let started = std::time::Instant::now();
    let mut stdout = None;
    let status = loop {
        if let Some(watch) = memory.as_mut()
            // `reap` collects the child, with its CPU time; a watch that
            // collected it first would leave `reap` nothing to wait for.
            && let Err(breach) = watch.check_uncollected(child.id())
        {
            kill(&mut child);
            return Err(match breach {
                Breach::Exceeded => "the script exceeded its memory limit".to_owned(),
                Breach::Unread(e) => format!("cannot read the script's memory to limit it: {e}"),
            });
        }
        if stdout.is_none() {
            match outputs.try_recv() {
                Ok(Ok(bytes)) => stdout = Some(bytes),
                Ok(Err(message)) => {
                    kill(&mut child);
                    return Err(message);
                }
                Err(_) => {}
            }
        }
        match reap(&child) {
            Ok(Some(ended)) => break ended,
            Ok(None) => {}
            Err(e) => {
                kill(&mut child);
                return Err(format!("waiting for the script: {e}"));
            }
        }
        if started.elapsed() >= time_limit {
            kill(&mut child);
            return Err(format!(
                "the script exceeded its time limit of {} seconds",
                time_limit.as_secs_f64()
            ));
        }
        std::thread::sleep(if memory.is_some() {
            INTERVAL
        } else {
            Duration::from_millis(5)
        });
    };
    // The child has exited; its output ends once anything it started that
    // still holds the pipe has gone too, which the time limit bounds.
    let stdout = match stdout {
        Some(bytes) => bytes,
        None => match outputs.recv_timeout(time_limit.saturating_sub(started.elapsed())) {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(message)) => return Err(message),
            Err(_) => {
                return Err(format!(
                    "the script exceeded its time limit of {} seconds",
                    time_limit.as_secs_f64()
                ));
            }
        },
    };
    let stderr = stderr
        .join()
        .map_err(|_| "the script's stderr reader panicked".to_owned())?;
    let (status, cpu) = status;
    // The parent's own reading decides: a script can choose its exit code
    // and catch SIGXCPU, but not the CPU time the kernel counted for it.
    if cpu >= Duration::from_secs(script.cpu_seconds) {
        return Err(with_stderr(
            "the script exceeded its CPU time limit",
            &stderr,
        ));
    }
    finished(status.code(), stdout, &stderr)
}

/// What a script's child that ended with exit code `code` (`None` for a
/// signal) returns: a [`Finished`] unless it reported a limit or was stopped.
fn finished(code: Option<i32>, stdout: Vec<u8>, stderr: &[u8]) -> Result<Finished, String> {
    let code = match code {
        Some(code @ (crate::child_exit::HEAP | crate::child_exit::BUFFERS)) => {
            return Err(with_stderr(
                &format!(
                    "the script ended with exit status {code}, the status its runtime gives when the script reaches its memory limit"
                ),
                stderr,
            ));
        }
        Some(code) => code,
        None => {
            return Err(with_stderr("the script was stopped by a signal", stderr));
        }
    };
    Ok(Finished {
        code,
        stdout,
        stderr: passed_on(&String::from_utf8_lossy(stderr)).into_bytes(),
    })
}

/// The command that runs `declaration`'s script through an execution
/// backend's OS sandbox ([`run_confined`]): this atomic binary with the
/// request [`command`] makes, each declared variable set as `env` gives it
/// (one `env` does not name is unset), in the project, writing only scratch, kept out
/// of `denied` (the workspace's, such as other attempts' scratch) and the
/// declaration's state directory. It reaches the network only through the
/// sandbox's proxy, which forwards a request only to a declared host, and
/// with no host declared it has no network at all. The sandbox's terms and
/// the request come from the one declaration, checked first, and name each
/// place where its links lead, as Deno's permissions do.
///
/// The child limits its CPU time and open files. On macOS the backend holds
/// the memory budget and supervises the child's lifetime; elsewhere the
/// child applies its memory limit itself. As for an ordinary exec command,
/// a child stopped at its CPU limit is reported as stopped by a signal.
///
/// Inside the sandbox only `fetch` has a route, through the proxy (Deno's
/// permissions let `fetch` alone reach the proxy's own address):
/// `Deno.connect`, `node:net`, `node:http` and `WebSocket` open connections
/// of their own, which reach nothing.
pub fn confined(
    declaration: &Declaration,
    env: &[(String, String)],
    stdin: &[u8],
    time_limit: Duration,
    denied: &[PathBuf],
) -> Result<atomic_exec::Command, String> {
    let checked = declaration.check()?;
    // The sandbox's proxy takes names (and, for tests, loopback addresses)
    // without ports; Deno's permissions hold each to its declared port.
    let network = checked.network.iter().map(|host| host_of(host)).collect();
    let script = command_with(
        declaration,
        &checked,
        cfg!(target_os = "macos"),
        time_limit,
        &|name| {
            Ok(env
                .iter()
                .find(|(declared, _)| declared == name)
                .map(|(_, value)| value.clone()))
        },
    )?;
    let mut denied = denied.to_vec();
    denied.push(checked.state.clone());
    Ok(atomic_exec::Command {
        program: path_text(&script.program)?,
        args: script.args,
        cwd: checked.project,
        env: script.env,
        stdin: stdin.to_vec(),
        time_limit,
        output_limit: STDOUT_LIMIT,
        #[cfg(target_os = "macos")]
        data_bytes: Some(memory_limit(HEAP_LIMIT)),
        supervise_worker: cfg!(target_os = "macos"),
        writable: vec![checked.scratch],
        network,
        denied,
        ..Default::default()
    })
}

/// `host` from a declared `host`, `host:port`, `[v6]` or `[v6]:port`.
fn host_of(host: &str) -> String {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split_once(']').map_or(rest, |(v6, _)| v6).to_owned();
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return host.to_owned();
    }
    host.rsplit_once(':')
        .map_or(host, |(name, _)| name)
        .to_owned()
}

/// Run `command`, which [`confined`] made, on `backend`, only under its OS
/// sandbox: a backend that cannot confine it here, such as one on a
/// platform atomic has no sandbox for, refuses it and nothing runs (see
/// [`atomic_exec::ExecutionBackend::run_confined`]). Its outcome is read as
/// [`run`] reads one.
pub fn run_confined(
    backend: &dyn atomic_exec::ExecutionBackend,
    command: &atomic_exec::Command,
) -> Result<Finished, String> {
    let done = backend.run_confined(command);
    let done = done.map_err(|e| match e {
        atomic_exec::ExecError::TooLarge { .. } => {
            format!("the script wrote more than {STDOUT_LIMIT} bytes on its standard output")
        }
        atomic_exec::ExecError::TimedOut { seconds, .. } => {
            format!("the script exceeded its time limit of {seconds} seconds")
        }
        other => format!("the script cannot run under the OS sandbox: {other}"),
    })?;
    finished(done.code, done.stdout, &done.stderr)
}

fn with_stderr(message: &str, stderr: &[u8]) -> String {
    let stderr = passed_on(String::from_utf8_lossy(stderr).trim());
    if stderr.is_empty() {
        message.to_owned()
    } else {
        format!("{message}: {stderr}")
    }
}

/// What atomic passes on of a script's stderr, in an error or in
/// [`Finished`]: its end, at most [`crate::redact::MAX_TEXT`] characters,
/// redacted and then made safe for a terminal, its lines and tabs kept.
fn passed_on(stderr: &str) -> String {
    crate::terminal::block(&crate::redact::tail(stderr, crate::redact::MAX_TEXT))
}

/// The child's exit status and the CPU time it used, once it has ended;
/// `None` while it runs. It is reaped here, with its resource use, so the
/// `Child` is not waited on again.
#[cfg(any(test, feature = "deno-unconfined-tests"))]
#[allow(unsafe_code)]
fn reap(
    child: &std::process::Child,
) -> std::io::Result<Option<(std::process::ExitStatus, Duration)>> {
    use std::os::unix::process::ExitStatusExt;
    let pid = libc::pid_t::try_from(child.id()).map_err(std::io::Error::other)?;
    let mut status: libc::c_int = 0;
    // SAFETY: `usage` is zeroed plain data; wait4 writes it and `status`.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointers to locals that outlive the call.
    let reaped = unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, &mut usage) };
    match reaped {
        0 => Ok(None),
        -1 => Err(std::io::Error::last_os_error()),
        _ => {
            let time = |t: libc::timeval| {
                Duration::from_secs(u64::try_from(t.tv_sec).unwrap_or(u64::MAX))
                    + Duration::from_micros(u64::try_from(t.tv_usec).unwrap_or(0))
            };
            Ok(Some((
                std::process::ExitStatus::from_raw(status),
                time(usage.ru_utime) + time(usage.ru_stime),
            )))
        }
    }
}
