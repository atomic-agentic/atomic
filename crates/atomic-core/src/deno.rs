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
//!   every other variable reads as unset;
//! - may connect to exactly the hosts in `network`, read the project, its
//!   inputs, scratch and the package cache, write only scratch, and read
//!   machine facts only as `sys` names them; it may never read or write
//!   atomic's state directory, start a process, load native code or prompt;
//! - loads modules only from the project and npm packages only from the
//!   package cache, as the project's `deno.lock` pins them, which is frozen:
//!   an import the lockfile lacks fails, nothing is downloaded, and a module
//!   from a URL (`https:`, `jsr:`, `data:` or any other scheme) is refused;
//! - runs under limits on its memory, its V8 heap and its CPU time, with no
//!   core files, in a session of its own, and is killed at its time limit.
//!
//! A refusal names what was refused: the host, variable or path.
//!
//! The OS sandbox around the child is the caller's: an exec step runs this
//! command through its execution backend as it runs any other.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

mod child;
#[cfg(test)]
mod tests;

pub use child::serve;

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
        }
    }
}

/// What the child is asked to do: the declaration and its limits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) declaration: Declaration,
    /// The V8 heap limit, in bytes.
    pub(crate) heap: usize,
    /// The CPU seconds the child may use, over all of its threads.
    pub(crate) cpu_seconds: u64,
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

fn directory(what: &str, path: &Path) -> Result<PathBuf, String> {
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
        let project = directory("project", &self.project)?;
        let scratch = directory("scratch directory", &self.scratch)?;
        let state = directory("state directory", &self.state)?;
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
        let inside_project = |what: &str, relative: &Path| -> Result<PathBuf, String> {
            let joined = project.join(relative);
            let parent = joined.parent().ok_or_else(|| {
                format!("the script's {what} {} has no directory", joined.display())
            })?;
            let name = joined
                .file_name()
                .ok_or_else(|| format!("the script's {what} {} names no file", joined.display()))?;
            let placed = resolve(what, parent)?.join(name);
            if !placed.starts_with(&project) {
                return Err(format!(
                    "the script's {what} {} is outside the project {}",
                    relative.display(),
                    project.display()
                ));
            }
            Ok(placed)
        };
        let entry = resolve(
            "entry module",
            &inside_project("entry module", &self.entry)?,
        )?;
        if !entry.starts_with(&project) {
            return Err(format!(
                "the script's entry module {} is outside the project {}",
                self.entry.display(),
                project.display()
            ));
        }
        let lockfile = inside_project("lockfile", &self.lockfile)?;
        // A lockfile that is not there is an empty one; one that is there
        // must resolve inside the project, and anything else refuses.
        let lockfile = match std::fs::symlink_metadata(&lockfile) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => lockfile,
            Err(e) => {
                return Err(format!(
                    "cannot read the script's lockfile {}: {e}",
                    lockfile.display()
                ));
            }
            Ok(_) => {
                let resolved = resolve("lockfile", &lockfile)?;
                if !resolved.starts_with(&project) {
                    return Err(format!(
                        "the script's lockfile {} is outside the project {}",
                        self.lockfile.display(),
                        project.display()
                    ));
                }
                if !std::fs::metadata(&resolved).is_ok_and(|m| m.is_file()) {
                    return Err(format!(
                        "the script's lockfile {} is not a file",
                        self.lockfile.display()
                    ));
                }
                resolved
            }
        };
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
        })
    }
}

/// A host Deno takes literally: a name or address with an optional port.
/// An empty entry, a wildcard or anything with a scheme, path or list
/// separator is refused, since Deno reads some of them as "any host".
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
    Ok(())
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
    Ok(())
}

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
}

/// The command that runs `declaration`'s script on the embedded runtime for
/// at most `time_limit`: this atomic binary with [`CHILD_ARG`] and the
/// request, and an environment of `HOME` (scratch) and every declared
/// variable this process has set. A declared variable that is not set is
/// left out, so the script reads it as unset; one whose value is not UTF-8
/// refuses.
pub fn command(declaration: &Declaration, time_limit: Duration) -> Result<ScriptCommand, String> {
    let checked = declaration.check()?;
    let program = std::env::current_exe()
        .map_err(|e| format!("cannot find the atomic binary to run the script: {e}"))?;
    let request = Request {
        declaration: declaration.clone(),
        heap: HEAP_LIMIT,
        cpu_seconds: cpu_seconds(time_limit),
    };
    let request = serde_json::to_string(&request).map_err(|e| e.to_string())?;
    let mut env = vec![(HOME.to_owned(), path_text(&checked.scratch)?)];
    for name in &declaration.env {
        if name == HOME {
            continue;
        }
        match std::env::var(name) {
            Ok(value) => env.push((name.clone(), value)),
            Err(std::env::VarError::NotPresent) => {}
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(format!(
                    "the environment variable {name} the script declares is not UTF-8"
                ));
            }
        }
    }
    Ok(ScriptCommand {
        program,
        args: vec![CHILD_ARG.to_owned(), request],
        env,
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
    /// Its standard error, at most [`atomic_exec::process::STDERR_LIMIT`]
    /// bytes of it.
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
            && let Err(breach) = watch.check(&mut child)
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
        match child.try_wait() {
            Ok(Some(status)) => break status,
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
    let code = match status.code() {
        Some(crate::child_exit::HEAP | crate::child_exit::BUFFERS) => {
            return Err(with_stderr("the script exceeded its memory limit", &stderr));
        }
        Some(code) => code,
        None => {
            return Err(with_stderr(
                if stopped_by_cpu_limit(&status) {
                    "the script exceeded its CPU time limit"
                } else {
                    "the script was stopped by a signal"
                },
                &stderr,
            ));
        }
    };
    Ok(Finished {
        code,
        stdout,
        stderr,
    })
}

fn with_stderr(message: &str, stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    if stderr.trim().is_empty() {
        message.to_owned()
    } else {
        format!("{message}: {}", stderr.trim())
    }
}

fn stopped_by_cpu_limit(status: &std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.signal() == Some(libc::SIGXCPU)
}
