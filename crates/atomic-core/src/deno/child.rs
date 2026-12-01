// SPDX-License-Identifier: Apache-2.0
//! The child side of the embedded Deno runtime: one script on deno_runtime's
//! `MainWorker`, under the permissions its declaration allows.

#![allow(unsafe_code)]

use super::{Checked, HOME, Request};
use deno_core::{
    FastString, ModuleLoadOptions, ModuleLoadReferrer, ModuleLoadResponse, ModuleLoader,
    ModuleSource, ModuleSourceCode, ModuleSpecifier, ModuleType, RequestedModuleType,
    ResolutionKind,
};
use deno_error::JsErrorBox;
use deno_resolver::factory::{
    ConfigDiscoveryOption, ResolverFactory, ResolverFactoryOptions, WorkspaceFactory,
    WorkspaceFactoryOptions,
};
use deno_runtime::deno_node::{NodeExtInitServices, NodeRequireLoader};
use deno_runtime::deno_permissions as permissions;
use deno_runtime::deno_permissions::{
    OpenAccessKind, PermissionDescriptorParser, Permissions, PermissionsContainer,
    PermissionsOptions, RuntimePermissionDescriptorParser,
};
use deno_runtime::worker::{MainWorker, WorkerOptions, WorkerServiceOptions};
use node_resolver::{InNpmPackageChecker, NodeResolutionKind, ResolutionMode};
use std::borrow::Cow;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use sys_traits::impls::RealSys;
use url::Url;

/// The startup snapshot and the residual lazy sources the build script made
/// (`build/deno_snapshot.rs`).
mod embedded {
    include!(concat!(env!("OUT_DIR"), "/deno_snapshot.rs"));
}

type Sys = RealSys;

/// Why a script ended without finishing.
enum Stop {
    /// Its V8 heap reached its limit.
    Heap,
    /// Its ArrayBuffers asked for more than their budget.
    Buffers,
    /// It was refused, threw, or the runtime failed; the message says which.
    Failed(String),
}

/// Runs the script the request on the command line names and returns the
/// exit status: the script's own (0 when it finishes, or what it passed to
/// `Deno.exit`), [`crate::child_exit::HEAP`] or
/// [`crate::child_exit::BUFFERS`] at its heap limit or ArrayBuffer budget,
/// and 1, with the reason on stderr, when it is refused, throws or the
/// runtime fails.
pub fn serve() -> i32 {
    #[cfg(target_os = "macos")]
    let keep = match crate::worker_lifetime::watch_script_supervisor() {
        Ok(fd) => Some(fd),
        Err(error) => {
            crate::log_line!("atomic: cannot watch the script's supervisor: {error}");
            return 1;
        }
    };
    #[cfg(not(target_os = "macos"))]
    let keep = None;
    let status = match start(keep) {
        Ok(code) => code,
        Err(Stop::Heap) => {
            crate::log_line!("atomic: the script reached its V8 heap limit");
            crate::child_exit::HEAP
        }
        Err(Stop::Buffers) => {
            crate::log_line!("atomic: the script reached its ArrayBuffer budget");
            crate::child_exit::BUFFERS
        }
        Err(Stop::Failed(message)) => {
            crate::log_line!("{message}");
            1
        }
    };
    let _ = std::io::stdout().flush();
    status
}

fn start(keep: Option<std::os::fd::RawFd>) -> Result<i32, Stop> {
    let failed = Stop::Failed;
    if let Err(e) = close_inherited(keep) {
        return Err(failed(format!(
            "atomic: cannot close the descriptors the script's process was started with: {e}"
        )));
    }
    let mut args = std::env::args_os().skip(2);
    let (Some(request), None) = (args.next(), args.next()) else {
        return Err(failed(format!(
            "atomic: {} takes exactly one request",
            super::CHILD_ARG
        )));
    };
    let request = request
        .into_string()
        .map_err(|_| failed("atomic: the script's request is not UTF-8".to_owned()))?;
    let request: Request = serde_json::from_str(&request)
        .map_err(|e| failed(format!("atomic: the script's request is malformed: {e}")))?;
    let checked = check_request(&request).map_err(failed)?;
    limit_self(
        super::memory_limit(super::HEAP_LIMIT.max(request.heap)),
        request.cpu_seconds,
    )
    .map_err(failed)?;
    // Read before the environment is cut to what the script may hold.
    let proxy = runtime_proxy(&checked, |name| std::env::var(name).ok());
    keep_only_declared_env(&checked);
    // Only now, once the environment is set: from here the child has
    // threads.
    end_at_cpu_limit(request.cpu_seconds).map_err(failed)?;
    // Relative paths are the project's, wherever the child was started.
    std::env::set_current_dir(&checked.project).map_err(|e| {
        failed(format!(
            "atomic: cannot enter the project {}: {e}",
            checked.project.display()
        ))
    })?;
    // The graph enables both of rustls's providers (ring through reqwest,
    // aws-lc-rs through Codex and Deno), so one must be chosen before the
    // first TLS connection, as Deno's own executable does.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| failed(format!("atomic: cannot start the script's runtime: {e}")))?;
    tokio.block_on(run(&checked, request.heap, proxy))
}

fn check_request(request: &Request) -> Result<Checked, String> {
    let declaration = &request.declaration;
    let state = &declaration.state;
    // For a confined macOS launch the parent supplies the same canonical path
    // to Seatbelt and the worker. The marker records the launcher's intent;
    // require the OS to actually refuse resolution. Keep checking every grant
    // and its overlap with the denied directory inside the worker.
    if cfg!(target_os = "macos")
        && request.state_masked
        && state.is_absolute()
        && normalize(state).as_os_str() == state.as_os_str()
        && std::fs::canonicalize(state)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
    {
        return declaration.check_with_state(Some(state));
    }
    declaration.check()
}

/// Closes every descriptor this process holds past the standard three but
/// `keep`. Whatever started the child may have left some open without
/// close-on-exec, and a script can take one over by its number, as
/// `new net.Socket({ fd })` does with no permission asked, so none stays
/// open. With `close_range` where the kernel has it (Linux 5.11 and later),
/// and otherwise one at a time, as this process's descriptor directory
/// lists them. An error stops the child before it reads its request.
fn close_inherited(keep: Option<std::os::fd::RawFd>) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    if close_range_around(keep).is_ok() {
        return Ok(());
    }
    close_listed(keep)
}

/// [`close_inherited`] with `close_range`, around `keep`. A descriptor
/// opened for the purpose must be gone after: a `close_range` that reports
/// success and closes nothing, as a seccomp filter answering it with no
/// error would, is an error.
#[cfg(target_os = "linux")]
pub(crate) fn close_range_around(keep: Option<std::os::fd::RawFd>) -> std::io::Result<()> {
    // SAFETY: open reads one NUL-terminated path.
    let probe = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if probe < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let ranges = match keep
        .and_then(|fd| u32::try_from(fd).ok())
        .filter(|fd| *fd >= 3)
    {
        Some(fd) => [(3, fd - 1), (fd.saturating_add(1), u32::MAX)],
        None => [(3, u32::MAX), (1, 0)],
    };
    for (first, last) in ranges.into_iter().filter(|(first, last)| first <= last) {
        // SAFETY: close_range takes integers and touches no memory; what it
        // closes no object here owns.
        if unsafe { libc::syscall(libc::SYS_close_range, first, last, 0) } != 0 {
            let error = std::io::Error::last_os_error();
            // SAFETY: the probe is this function's own.
            unsafe { libc::close(probe) };
            return Err(error);
        }
    }
    // SAFETY: F_GETFD only reads a descriptor's flags.
    if unsafe { libc::fcntl(probe, libc::F_GETFD) } != -1 {
        // SAFETY: as above.
        unsafe { libc::close(probe) };
        return Err(std::io::Error::other(
            "close_range reported success but left a descriptor open",
        ));
    }
    Ok(())
}

/// [`close_inherited`] one descriptor at a time, as this process's
/// descriptor directory lists them; a second listing must then show none
/// past the standard three but `keep` and its own.
pub(crate) fn close_listed(keep: Option<std::os::fd::RawFd>) -> std::io::Result<()> {
    let open = |fd: &std::os::fd::RawFd| *fd >= 3 && Some(*fd) != keep;
    for fd in listed_descriptors()?.into_iter().filter(open) {
        // SAFETY: no object here owns the descriptor; the listing's own is
        // among them and closed already, which is the one EBADF passed
        // over.
        if unsafe { libc::close(fd) } != 0 {
            let error = std::io::Error::last_os_error();
            if !matches!(error.raw_os_error(), Some(libc::EBADF | libc::EINTR)) {
                return Err(error);
            }
        }
    }
    let left = listed_descriptors()?.into_iter().filter(open).count();
    if left > 1 {
        return Err(std::io::Error::other(format!(
            "{} descriptors are still open after they were closed",
            left - 1
        )));
    }
    Ok(())
}

/// The descriptors this process holds, as its descriptor directory lists
/// them, the listing's own included. A name that is not a descriptor is an
/// error.
fn listed_descriptors() -> std::io::Result<Vec<std::os::fd::RawFd>> {
    let dir = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    std::fs::read_dir(dir)?
        .map(|entry| {
            let name = entry?.file_name();
            name.to_str()
                .and_then(|name| name.parse().ok())
                .ok_or_else(|| {
                    std::io::Error::other(format!("{dir} lists {name:?}, which is no descriptor"))
                })
        })
        .collect()
}

/// The environment the script's process holds: the declared variables that
/// are set, and `HOME` at scratch. Whatever started the child may have
/// passed more; it is dropped before any thread starts, so neither Deno's
/// permissions nor anything below them can read it.
fn keep_only_declared_env(checked: &Checked) {
    let names: Vec<std::ffi::OsString> = std::env::vars_os().map(|(name, _)| name).collect();
    for name in undeclared(names.iter().map(|name| name.as_os_str()), checked) {
        // SAFETY: the child is single-threaded here: it runs before the
        // runtime, its tokio runtime and V8 start any thread.
        unsafe { std::env::remove_var(&name) };
    }
    // SAFETY: as above.
    unsafe { std::env::set_var(HOME, &checked.scratch) };
    // The registry the packages were locked from, which names their folder
    // in the package cache. Its variable cannot be declared
    // (`NPM_CONFIG_`), and Deno's permissions keep it from the script.
    use_registry(checked.registry.as_deref());
}

/// Points this process's npm resolver at `registry`, or at the default
/// registry. Only while the process has one thread: a child calls it before
/// it starts its runtime.
pub(crate) fn use_registry(registry: Option<&str>) {
    match registry {
        // SAFETY: the caller is single-threaded (see above).
        Some(registry) => unsafe { std::env::set_var(super::REGISTRY_VARIABLE, registry) },
        // SAFETY: as above.
        None => unsafe { std::env::remove_var(super::REGISTRY_VARIABLE) },
    }
}

/// The variables among `names` to drop: every one the declaration does not
/// name, and `HOME`, which is set afresh to scratch.
pub(crate) fn undeclared<'a>(
    names: impl Iterator<Item = &'a std::ffi::OsStr>,
    checked: &Checked,
) -> Vec<std::ffi::OsString> {
    let mut dropped = Vec::new();
    for name in names {
        let declared = name
            .to_str()
            .is_some_and(|name| checked.env.iter().any(|declared| declared == name));
        // A script that declares hosts reaches them through the proxy its
        // sandbox names in these, which no declaration can name: the
        // runtime's fetch reads them; the script cannot.
        let proxy = !checked.network.is_empty()
            && name
                .to_str()
                .is_some_and(|name| PROXY_VARIABLES.contains(&name));
        let keep = (declared || proxy) && name != HOME;
        if !keep {
            dropped.push(name.to_os_string());
        }
    }
    dropped
}

/// The variables Deno's `fetch` finds a proxy in. `NO_PROXY` is not among
/// them: inside the sandbox there is no route but the proxy.
pub(crate) const PROXY_VARIABLES: [&str; 6] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

/// The proxy `fetch` may connect to: the one address every `http://` proxy
/// variable this process holds names, for a script that declares hosts.
/// `None` where it declares none, where no variable names an `http://`
/// proxy, or where they name more than one; then `fetch` has no proxy it
/// may reach. A `socks5://` value is kept for `fetch`, which refuses SOCKS.
pub(crate) fn runtime_proxy(
    checked: &Checked,
    get: impl Fn(&str) -> Option<String>,
) -> Option<std::net::SocketAddr> {
    if checked.network.is_empty() {
        return None;
    }
    let mut named = PROXY_VARIABLES.iter().filter_map(|name| {
        let value = get(name)?;
        let address = value.strip_prefix("http://")?;
        let address = address.strip_suffix('/').unwrap_or(address);
        Some(address.parse::<std::net::SocketAddr>().ok())
    });
    let first = named.next()??;
    named.all(|other| other == Some(first)).then_some(first)
}

/// Ends this process once it has used `cpu_seconds` of CPU time, counted
/// over all its threads. `RLIMIT_CPU` (see [`limit_self`]) sends `SIGXCPU`
/// at its soft limit, which a script can catch, and Linux kills the process
/// at the hard limit a second later; macOS does not kill at the hard limit,
/// so a script that caught the signal ran on. A thread of the runtime's own,
/// which no script can stop, ends it instead, and the parent names the
/// limit from the CPU time the kernel counted for the child.
fn end_at_cpu_limit(cpu_seconds: u64) -> Result<(), String> {
    let limit = Duration::from_secs(cpu_seconds);
    std::thread::Builder::new()
        .name("atomic-cpu-limit".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(100));
                // SAFETY: `usage` is zeroed plain data that getrusage writes.
                let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
                // SAFETY: a valid pointer to a local that outlives the call.
                if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
                    crate::log_line!(
                        "atomic: cannot read the script's CPU time: {}",
                        std::io::Error::last_os_error()
                    );
                    // SAFETY: _exit ends the process from any thread.
                    unsafe { libc::_exit(1) };
                }
                let time = |t: libc::timeval| {
                    Duration::from_secs(u64::try_from(t.tv_sec).unwrap_or(u64::MAX))
                        + Duration::from_micros(u64::try_from(t.tv_usec).unwrap_or(0))
                };
                if time(usage.ru_utime) + time(usage.ru_stime) >= limit {
                    // SAFETY: as above.
                    unsafe { libc::_exit(1) };
                }
            }
        })
        .map(drop)
        .map_err(|e| format!("atomic: cannot watch the script's CPU time: {e}"))
}

/// Limits this process's writable memory (except on macOS, where the parent
/// holds it), its CPU time, its open files and its core files.
pub(crate) fn limit_self(memory: u64, cpu_seconds: u64) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let _ = memory;
    for (name, resource, value, hard) in [
        #[cfg(not(target_os = "macos"))]
        ("memory", libc::RLIMIT_DATA, memory, 0),
        ("CPU time", libc::RLIMIT_CPU, cpu_seconds, 1),
        ("core files", libc::RLIMIT_CORE, 0, 0),
        ("open files", libc::RLIMIT_NOFILE, 1024, 0),
    ] {
        let limit = libc::rlimit {
            rlim_cur: value as libc::rlim_t,
            rlim_max: value.saturating_add(hard) as libc::rlim_t,
        };
        // SAFETY: `limit` is a valid rlimit that outlives the call; lowering
        // this process's own limits has no other effect on memory safety.
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return Err(format!(
                "atomic: cannot limit the script's {name}: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

/// Deno's permission options for the checked declaration. An empty allow
/// list must become `None`: in Deno an empty list (`--allow-net` with no
/// value) allows everything.
pub(crate) fn permission_options(checked: &Checked) -> PermissionsOptions {
    fn list(items: Vec<String>) -> Option<Vec<String>> {
        if items.is_empty() { None } else { Some(items) }
    }
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let mut read = vec![
        text(&checked.project),
        text(&checked.scratch),
        text(&checked.packages),
    ];
    read.extend(checked.inputs.iter().map(|input| text(input)));
    PermissionsOptions {
        allow_env: list(checked.env.clone()),
        // `Some(vec![])` is Deno's global form: every variable not allowed
        // above reads as unset rather than being refused.
        ignore_env: Some(Vec::new()),
        allow_net: list(checked.network.clone()),
        // A declared name must not resolve into loopback, link-local or
        // private space; Deno checks a resolved address against this list.
        deny_net: list(super::denied_ranges(&checked.network)),
        allow_read: list(read),
        deny_read: Some(vec![text(&checked.state)]),
        allow_write: list(vec![text(&checked.scratch)]),
        deny_write: Some(vec![text(&checked.state)]),
        allow_sys: list(checked.sys.clone()),
        // Never: subprocesses, native code or modules from a URL.
        allow_run: None,
        allow_ffi: None,
        allow_import: None,
        prompt: false,
        ..Default::default()
    }
}

/// Deno's own descriptor parser, except that a path is checked where its
/// links lead. Deno compares the path a script names with its allow and
/// deny lists, then opens it following links, so a link in the project to
/// atomic's state directory (or anywhere else) would read what the lists
/// refuse. Here each path is resolved first: through every link of the part
/// that exists, with the rest, which does not exist yet, kept as named.
/// Anything that cannot be resolved, other than a part that is not there,
/// refuses the access. The refusal still names the path the script gave.
#[derive(Debug)]
pub(crate) struct ResolvingParser(RuntimePermissionDescriptorParser<Sys>);

impl ResolvingParser {
    pub(crate) fn new() -> Self {
        Self(RuntimePermissionDescriptorParser::new(RealSys))
    }
}

/// `path` with `.` and `..` taken lexically, as Deno takes them.
fn normalize(path: &Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path` resolved through every link of its longest existing prefix.
pub(crate) fn resolve_links(path: &Path) -> std::io::Result<std::path::PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(resolved) => Ok(resolved),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) => Ok(resolve_links(parent)?.join(name)),
                _ => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

impl PermissionDescriptorParser for ResolvingParser {
    fn parse_read_descriptor(
        &self,
        text: &str,
    ) -> Result<permissions::ReadDescriptor, permissions::PathResolveError> {
        self.0.parse_read_descriptor(text)
    }

    fn parse_write_descriptor(
        &self,
        text: &str,
    ) -> Result<permissions::WriteDescriptor, permissions::PathResolveError> {
        self.0.parse_write_descriptor(text)
    }

    fn parse_net_descriptor(
        &self,
        text: &str,
    ) -> Result<permissions::NetDescriptor, permissions::NetDescriptorParseError> {
        self.0.parse_net_descriptor(text)
    }

    fn parse_import_descriptor(
        &self,
        text: &str,
    ) -> Result<permissions::ImportDescriptor, permissions::NetDescriptorParseError> {
        self.0.parse_import_descriptor(text)
    }

    fn parse_env_descriptor(
        &self,
        text: &str,
    ) -> Result<permissions::EnvDescriptor, permissions::EnvDescriptorParseError> {
        self.0.parse_env_descriptor(text)
    }

    fn parse_sys_descriptor(
        &self,
        text: &str,
    ) -> Result<permissions::SysDescriptor, permissions::SysDescriptorParseError> {
        self.0.parse_sys_descriptor(text)
    }

    fn parse_allow_run_descriptor(
        &self,
        text: &str,
    ) -> Result<permissions::AllowRunDescriptorParseResult, permissions::RunDescriptorParseError>
    {
        self.0.parse_allow_run_descriptor(text)
    }

    fn parse_deny_run_descriptor(
        &self,
        text: &str,
    ) -> Result<permissions::DenyRunDescriptor, permissions::PathResolveError> {
        self.0.parse_deny_run_descriptor(text)
    }

    fn parse_ffi_descriptor(
        &self,
        text: &str,
    ) -> Result<permissions::FfiDescriptor, permissions::PathResolveError> {
        self.0.parse_ffi_descriptor(text)
    }

    fn parse_path_query<'a>(
        &self,
        path: Cow<'a, Path>,
    ) -> Result<permissions::PathQueryDescriptor<'a>, permissions::PathResolveError> {
        if path.as_os_str().is_empty() {
            return Err(permissions::PathResolveError::EmptyPath);
        }
        let requested = path.to_string_lossy().into_owned();
        let absolute = if path.is_absolute() {
            normalize(&path)
        } else {
            let cwd = std::env::current_dir().map_err(permissions::PathResolveError::CwdResolve)?;
            normalize(&cwd.join(&path))
        };
        let resolved =
            resolve_links(&absolute).map_err(permissions::PathResolveError::Canonicalize)?;
        Ok(
            permissions::PathQueryDescriptor::new_known_absolute(Cow::Owned(resolved))
                .with_requested(requested),
        )
    }

    fn parse_special_file_descriptor<'a>(
        &self,
        path: permissions::PathQueryDescriptor<'a>,
    ) -> Result<permissions::SpecialFilePathQueryDescriptor<'a>, permissions::PathResolveError>
    {
        self.0.parse_special_file_descriptor(path)
    }

    fn parse_net_query(
        &self,
        text: &str,
    ) -> Result<permissions::NetDescriptor, permissions::NetDescriptorParseError> {
        self.0.parse_net_query(text)
    }

    fn parse_run_query<'a>(
        &self,
        requested: &'a str,
    ) -> Result<permissions::RunQueryDescriptor<'a>, permissions::RunDescriptorParseError> {
        self.0.parse_run_query(requested)
    }
}

fn workspace_factory(checked: &Checked) -> Arc<WorkspaceFactory<Sys>> {
    Arc::new(WorkspaceFactory::new(
        RealSys,
        checked.project.clone(),
        WorkspaceFactoryOptions {
            // No deno.json, package.json or .npmrc is read: everything comes
            // from the declaration.
            config_discovery: ConfigDiscoveryOption::Disabled,
            frozen_lockfile: Some(true),
            lock_arg: Some(checked.lockfile.clone()),
            lockfile_skip_write: true,
            maybe_custom_deno_dir_root: Some(checked.packages.clone()),
            node_modules_dir: Some(deno_config::deno_json::NodeModulesDirMode::None),
            ..Default::default()
        },
    ))
}

/// The registry client the npm cache would download with. At run time
/// nothing is downloaded: every request is refused.
#[derive(Debug)]
pub(crate) struct NoDownloads;

#[async_trait::async_trait(?Send)]
impl deno_npm_cache::NpmCacheHttpClient for NoDownloads {
    async fn download_with_retries_on_any_tokio_runtime(
        &self,
        url: Url,
        _maybe_auth: Option<String>,
        _maybe_etag: Option<String>,
        _maybe_registry_config: Option<&deno_npmrc::RegistryConfig>,
    ) -> Result<deno_npm_cache::NpmCacheHttpClientResponse, deno_npm_cache::DownloadError> {
        let refused = deno_npm_cache::DownloadError {
            status_code: None,
            error: JsErrorBox::generic(format!(
                "atomic: scripts download nothing at run time ({url} is not in the package cache)"
            )),
        };
        Err(refused)
    }
}

type InstallerFactory =
    deno_npm_installer::NpmInstallerFactory<NoDownloads, deno_npm_installer::LogReporter, Sys>;

fn installer_factory(rf: Arc<ResolverFactory<Sys>>, project: &Path) -> InstallerFactory {
    deno_npm_installer::NpmInstallerFactory::new(
        rf,
        Arc::new(NoDownloads),
        // Install scripts never run: this executor does nothing, and with no
        // node_modules directory (the global cache) none are considered.
        Arc::new(deno_npm_installer::lifecycle_scripts::NullLifecycleScriptsExecutor),
        deno_npm_installer::LogReporter,
        None,
        deno_npm_installer::NpmInstallerFactoryOptions {
            // The package cache only: a package it lacks fails the load.
            cache_setting: deno_npm_cache::NpmCacheSetting::Only,
            caching_strategy: deno_npm_installer::graph::NpmCachingStrategy::Manual,
            clean_on_install: false,
            dedup_lockfile_peer_variants: false,
            lifecycle_scripts_config: deno_npm_installer::LifecycleScriptsConfig {
                allowed: deno_npm_installer::PackagesAllowedScripts::None,
                denied: Vec::new(),
                initial_cwd: project.to_path_buf(),
                root_dir: project.to_path_buf(),
                explicit_install: false,
            },
            production: true,
            skip_types: true,
            resolve_npm_resolution_snapshot: Box::new(|| Ok(None)),
        },
    )
}

/// The schemes a module may be imported from. Anything else, a URL above
/// all, is refused before it is resolved.
const SCHEMES: [&str; 3] = ["file", "npm", "node"];

/// The packages the package cache may serve: those the frozen lockfile
/// pins. A file in the cache is a package's file only by its folder,
/// `<registry>/<name>/<version>/`, so a path into the cache is mapped back
/// to its package, which the lockfile's npm resolution must hold, however
/// the path was reached: an `npm:` specifier, a `file:` URL, a relative
/// path or `require()` of an absolute one. Callers map the file's real
/// path, where its links lead, so the package checked is the one whose
/// file is loaded.
#[derive(Clone)]
struct Pins {
    rf: Arc<ResolverFactory<Sys>>,
    in_npm: deno_resolver::npm::DenoInNpmPackageChecker,
}

impl Pins {
    /// The package `url` is a file of, when it is under the package cache,
    /// and `None` when it is not. A file of a package the lockfile does not
    /// pin, or in no package's folder, is refused, naming it.
    fn locked(&self, url: &Url) -> Result<Option<deno_semver::package::PackageNv>, JsErrorBox> {
        if !self.in_npm.in_npm_package(url) {
            return Ok(None);
        }
        let refuse = |what: String| {
            JsErrorBox::generic(format!(
                "atomic: {url} is {what}, so scripts cannot load it"
            ))
        };
        let resolver = self.rf.npm_resolver().map_err(|e| {
            JsErrorBox::generic(format!("atomic: cannot read the package cache: {e}"))
        })?;
        let managed = resolver
            .as_managed()
            .ok_or_else(|| refuse("in a package cache this runtime does not manage".into()))?;
        let folder = managed
            .resolve_package_cache_folder_id_from_specifier(url)
            .map_err(|e| {
                JsErrorBox::generic(format!("atomic: cannot read the package cache: {e}"))
            })?
            .ok_or_else(|| refuse("in the package cache but in no package's folder".into()))?;
        let id = managed
            .resolution()
            .resolve_pkg_id_from_pkg_cache_folder_id(&folder)
            .map_err(|_| {
                refuse(format!(
                    "in npm:{}@{}, which the lockfile does not pin",
                    folder.nv.name, folder.nv.version
                ))
            })?;
        Ok(Some(id.nv))
    }
}

/// Loads `file:` modules from the project (TypeScript stripped with
/// deno_ast), npm packages from the package cache as the frozen lockfile
/// pins them (CommonJS translated by deno_resolver) and `node:` built-ins
/// from deno_node. Nothing else: no URL, `jsr:` or `data:` import.
struct Loader {
    rf: Arc<ResolverFactory<Sys>>,
    resolver: deno_resolver::DefaultRawDenoResolverRc<Sys>,
    npm_loader: deno_resolver::loader::DenoNpmModuleLoaderRc<Sys>,
    pins: Pins,
    project: std::path::PathBuf,
    /// The package cache, resolved: npm files load only from inside it.
    packages: std::path::PathBuf,
    /// The manifest's `runtime.deno.allow_packages`, when it sets one.
    allow_packages: Option<Vec<String>>,
    project_url: Url,
}

/// The path a `file:` URL names. A percent-encoded separator or NUL is
/// refused rather than decoded, since decoding `%2F..%2F` makes `../` that
/// no prefix check on the URL saw.
pub(crate) fn url_path(specifier: &Url) -> Result<std::path::PathBuf, JsErrorBox> {
    let raw = specifier.path().to_ascii_lowercase();
    if ["%2f", "%5c", "%00"]
        .iter()
        .any(|hidden| raw.contains(hidden))
    {
        return Err(JsErrorBox::generic(format!(
            "atomic: {specifier} hides a path separator or NUL in percent-encoding, so scripts cannot load it"
        )));
    }
    specifier
        .to_file_path()
        .map_err(|()| JsErrorBox::generic(format!("atomic: not a file path: {specifier}")))
}

/// The `file:` URL of `path`, an absolute path.
fn file_url(path: &Path) -> Result<Url, JsErrorBox> {
    Url::from_file_path(path)
        .map_err(|()| JsErrorBox::generic(format!("atomic: not a file path: {}", path.display())))
}

/// `path` resolved through its links, refused unless it is inside `root`
/// (already resolved). Any failure to resolve refuses.
pub(crate) fn inside(
    path: &Path,
    root: &Path,
    what: &str,
) -> Result<std::path::PathBuf, JsErrorBox> {
    let resolved = path
        .canonicalize()
        .map_err(|e| JsErrorBox::generic(format!("atomic: cannot load {}: {e}", path.display())))?;
    if !resolved.starts_with(root) {
        return Err(JsErrorBox::generic(format!(
            "atomic: {} is outside {what}, so scripts cannot load it",
            resolved.display()
        )));
    }
    Ok(resolved)
}

/// Refuses a specifier whose scheme is not one of [`SCHEMES`].
pub(crate) fn check_scheme(specifier: &str) -> Result<(), JsErrorBox> {
    if let Ok(url) = Url::parse(specifier)
        && !SCHEMES.contains(&url.scheme())
    {
        return Err(JsErrorBox::generic(format!(
            "atomic: scripts cannot import modules from {}: URLs ({specifier})",
            url.scheme()
        )));
    }
    Ok(())
}

impl ModuleLoader for Loader {
    fn resolve(
        &self,
        specifier: &str,
        referrer: &str,
        _kind: ResolutionKind,
    ) -> Result<ModuleSpecifier, JsErrorBox> {
        let referrer = if referrer == "." || referrer.is_empty() {
            self.project_url.clone()
        } else {
            Url::parse(referrer).map_err(JsErrorBox::from_err)?
        };
        check_scheme(specifier)?;
        let resolved = self
            .resolver
            .resolve(
                specifier,
                &referrer,
                ResolutionMode::Import,
                NodeResolutionKind::Execution,
            )
            .map_err(JsErrorBox::from_err)?;
        if resolved.url.scheme() != "npm" {
            // A path into the package cache, reached without `npm:`, loads
            // only a package the lockfile pins, and from the project's own
            // modules only one the manifest allows.
            self.check_cache_path(&resolved.url, &referrer)?;
            return Ok(resolved.url);
        }
        // `npm:` resolves only against the npm resolution read from the
        // frozen lockfile: a requirement the lockfile lacks is an error,
        // never an install.
        let req_ref = deno_semver::npm::NpmPackageReqReference::from_specifier(&resolved.url)
            .map_err(JsErrorBox::from_err)?;
        // The project's own modules import only the packages the manifest
        // allows; what those packages import is theirs.
        let name = req_ref.req().name.as_str();
        if let Some(allowed) = &self.allow_packages
            && referrer.as_str().starts_with(self.project_url.as_str())
            && !allowed
                .iter()
                .any(|pattern| crate::project::package_allowed(pattern, name))
        {
            return Err(JsErrorBox::generic(format!(
                "atomic: the script imports npm:{name}, which the manifest's runtime.deno.allow_packages does not allow"
            )));
        }
        let resolved = self
            .rf
            .npm_req_resolver()
            .map_err(|e| JsErrorBox::generic(e.to_string()))?
            .resolve_req_reference(
                &req_ref,
                &referrer,
                ResolutionMode::Import,
                NodeResolutionKind::Execution,
            )
            .map_err(JsErrorBox::from_err)?;
        resolved.into_url().map_err(JsErrorBox::from_err)
    }

    fn load(
        &self,
        specifier: &ModuleSpecifier,
        maybe_referrer: Option<&ModuleLoadReferrer>,
        options: ModuleLoadOptions,
    ) -> ModuleLoadResponse {
        // Only `file:` URLs get here (`resolve` refuses other schemes, and
        // npm packages resolve to files in the package cache); anything else
        // fails `to_file_path` below.
        let specifier = specifier.clone();
        if self.pins.in_npm.in_npm_package(&specifier) {
            // The checker matches the URL's text against the cache's; the
            // file it names must really be in the cache, since the npm
            // loader reads it with no permission check.
            let specifier = match url_path(&specifier)
                .and_then(|path| inside(&path, &self.packages, "the package cache"))
                .and_then(|path| {
                    Url::from_file_path(&path).map_err(|()| {
                        JsErrorBox::generic(format!("atomic: not a file path: {}", path.display()))
                    })
                }) {
                Ok(specifier) => specifier,
                Err(error) => return ModuleLoadResponse::Sync(Err(error)),
            };
            let npm_loader = self.npm_loader.clone();
            let referrer = maybe_referrer.map(|r| r.specifier.clone());
            let is_json = matches!(options.requested_module_type, RequestedModuleType::Json);
            return ModuleLoadResponse::Async(Box::pin(async move {
                let requested = if is_json {
                    deno_resolver::loader::RequestedModuleType::Json
                } else {
                    deno_resolver::loader::RequestedModuleType::None
                };
                let loaded = npm_loader
                    .load(
                        Cow::Borrowed(&specifier),
                        referrer.as_ref(),
                        &requested,
                        None,
                    )
                    .await
                    .map_err(JsErrorBox::from_err)?;
                let module_type = if is_json {
                    ModuleType::Json
                } else {
                    ModuleType::JavaScript
                };
                let code = match loaded.source {
                    deno_resolver::loader::LoadedModuleSource::String(s) => {
                        ModuleSourceCode::String(s.into_owned().into())
                    }
                    deno_resolver::loader::LoadedModuleSource::ArcStr(s) => {
                        ModuleSourceCode::String(s.to_string().into())
                    }
                    deno_resolver::loader::LoadedModuleSource::Bytes(b) => {
                        ModuleSourceCode::String(String::from_utf8_lossy(&b).into_owned().into())
                    }
                    deno_resolver::loader::LoadedModuleSource::ArcBytes(b) => {
                        ModuleSourceCode::String(String::from_utf8_lossy(&b).into_owned().into())
                    }
                };
                Ok(ModuleSource::new(module_type, code, &specifier, None))
            }));
        }
        ModuleLoadResponse::Sync(self.load_project_module(&specifier))
    }
}

impl Loader {
    /// Refuses `url`, a module the resolver found other than through
    /// `npm:`, when it is a file in the package cache (as the npm loader
    /// would read it) of a package the lockfile does not pin, or, imported
    /// from one of the project's own modules, of one the manifest's
    /// `allow_packages` does not allow. Its path is checked for hidden
    /// separators first, as the load would.
    fn check_cache_path(&self, url: &Url, referrer: &Url) -> Result<(), JsErrorBox> {
        if !self.pins.in_npm.in_npm_package(url) {
            return Ok(());
        }
        let path = url_path(url)?;
        let resolved = path.canonicalize().map_err(|e| {
            JsErrorBox::generic(format!("atomic: cannot load {}: {e}", path.display()))
        })?;
        if !resolved.starts_with(&self.packages) {
            // Not a package's file: the load refuses it (`inside`).
            return Ok(());
        }
        // The file the load reads, where its links lead, is the one whose
        // package is checked.
        let file = file_url(&resolved)?;
        let Some(package) = self.pins.locked(&file)? else {
            return Ok(());
        };
        let name = package.name.as_str();
        if let Some(list) = self.allow_packages.as_ref()
            && referrer.as_str().starts_with(self.project_url.as_str())
            && !list
                .iter()
                .any(|pattern| crate::project::package_allowed(pattern, name))
        {
            return Err(JsErrorBox::generic(format!(
                "atomic: the script imports {url}, a file of npm:{name}, which the manifest's runtime.deno.allow_packages does not allow"
            )));
        }
        Ok(())
    }

    /// A module of the project's own: its real path must be inside the
    /// project, whatever links lead to it.
    fn load_project_module(&self, specifier: &Url) -> Result<ModuleSource, JsErrorBox> {
        let path = url_path(specifier)?;
        let path = path.canonicalize().map_err(|e| {
            JsErrorBox::generic(format!("atomic: cannot load {}: {e}", path.display()))
        })?;
        if !path.starts_with(&self.project) {
            return Err(JsErrorBox::generic(format!(
                "atomic: {} is outside the project, so scripts cannot import it",
                path.display()
            )));
        }
        let text = std::fs::read_to_string(&path).map_err(|e| {
            JsErrorBox::generic(format!("atomic: cannot load {}: {e}", path.display()))
        })?;
        let media_type = deno_ast::MediaType::from_specifier(specifier);
        let (module_type, code) = match media_type {
            deno_ast::MediaType::Json => (ModuleType::Json, text),
            deno_ast::MediaType::JavaScript | deno_ast::MediaType::Mjs => {
                (ModuleType::JavaScript, text)
            }
            deno_ast::MediaType::TypeScript | deno_ast::MediaType::Mts => {
                let parsed = deno_ast::parse_module(deno_ast::ParseParams {
                    specifier: specifier.clone(),
                    text: text.into(),
                    media_type,
                    capture_tokens: false,
                    scope_analysis: false,
                    maybe_syntax: None,
                })
                .map_err(|e| JsErrorBox::generic(e.to_string()))?;
                let out = parsed
                    .transpile(
                        &deno_ast::TranspileOptions::default(),
                        &deno_ast::TranspileModuleOptions::default(),
                        &deno_ast::EmitOptions {
                            source_map: deno_ast::SourceMapOption::None,
                            ..Default::default()
                        },
                    )
                    .map_err(|e| JsErrorBox::generic(e.to_string()))?
                    .into_source();
                (ModuleType::JavaScript, out.text)
            }
            other => {
                return Err(JsErrorBox::generic(format!(
                    "atomic: scripts cannot import {other} modules ({specifier})"
                )));
            }
        };
        Ok(ModuleSource::new(
            module_type,
            ModuleSourceCode::String(code.into()),
            specifier,
            None,
        ))
    }
}

/// `require()` for deno_node: a file really inside the package cache is read
/// as a package; any other file needs Deno's read permission and must be in
/// the project, as an imported module must.
struct RequireLoader {
    cjs_tracker: deno_resolver::cjs::CjsTrackerRc<deno_resolver::npm::DenoInNpmPackageChecker, Sys>,
    pins: Pins,
    project: std::path::PathBuf,
    packages: std::path::PathBuf,
}

impl NodeRequireLoader for RequireLoader {
    fn ensure_read_permission<'a>(
        &self,
        permissions: &mut PermissionsContainer,
        path: Cow<'a, Path>,
    ) -> Result<Cow<'a, Path>, JsErrorBox> {
        if let Ok(url) = Url::from_file_path(&path)
            && self.pins.in_npm.in_npm_package(&url)
            && let Ok(resolved) = path.canonicalize()
            && resolved.starts_with(&self.packages)
        {
            // Only a package the lockfile pins. require() does not say which
            // module asks, so allow_packages, which governs the project's
            // own imports, is not applied here.
            self.pins.locked(&file_url(&resolved)?)?;
            return Ok(Cow::Owned(resolved));
        }
        let checked = permissions
            .check_open(path, OpenAccessKind::Read, Some("require"))
            .map_err(JsErrorBox::from_err)?;
        let path = checked.into_path_with_requested().path;
        let resolved = inside(&path, &self.project, "the project")?;
        Ok(Cow::Owned(resolved))
    }

    fn load_text_file_lossy(&self, path: &Path) -> Result<FastString, JsErrorBox> {
        let bytes = std::fs::read(path).map_err(JsErrorBox::from_err)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned().into())
    }

    fn is_maybe_cjs(
        &self,
        specifier: &Url,
    ) -> Result<bool, node_resolver::errors::PackageJsonLoadError> {
        let media_type = deno_ast::MediaType::from_specifier(specifier);
        self.cjs_tracker.is_maybe_cjs(specifier, media_type)
    }

    fn is_maybe_cjs_from_require(
        &self,
        specifier: &Url,
    ) -> Result<bool, node_resolver::errors::PackageJsonLoadError> {
        let media_type = deno_ast::MediaType::from_specifier(specifier);
        self.cjs_tracker
            .is_maybe_cjs_from_require(specifier, media_type)
    }
}

/// What runs before the script: web workers, which would need a second
/// runtime this child does not build, throw instead.
const PRELUDE: &str = r#"(() => {
  const refuse = class Worker {
    constructor() { throw new Error("atomic: web workers are not available to scripts"); }
  };
  Object.defineProperty(globalThis, "Worker", { value: refuse, writable: true, configurable: true, enumerable: false });
})();"#;

/// An error and each error it was caused by, joined with ": ".
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let next = cause.to_string();
        if !text.ends_with(&next) {
            text.push_str(": ");
            text.push_str(&next);
        }
        source = cause.source();
    }
    text
}

async fn run(
    checked: &Checked,
    heap: usize,
    proxy: Option<std::net::SocketAddr>,
) -> Result<i32, Stop> {
    let failed =
        |what: &str, e: &dyn std::fmt::Display| Stop::Failed(format!("atomic: {what}: {e:#}"));
    let wf = workspace_factory(checked);
    let rf = Arc::new(ResolverFactory::new(wf, ResolverFactoryOptions::default()));
    let inf = installer_factory(rf.clone(), &checked.project);
    // The frozen lockfile and the package cache only: this reads deno.lock
    // into the npm resolution and checks every locked package is cached.
    inf.initialize_npm_resolution_if_managed()
        .await
        .map_err(|e| failed("cannot read the lockfile", &e))?;
    inf.npm_installer()
        .await
        .map_err(|e| failed("cannot read the package cache", &e))?
        .cache_packages(deno_npm_installer::PackageCaching::All)
        .await
        .map_err(|e| {
            Stop::Failed(format!(
                "atomic: cannot load the locked packages: {}; a run fetches nothing, so put them in the package cache with `atomic runtimes install`, or on a machine with no network `atomic runtimes install --from <archive>`",
                chain(&e)
            ))
        })?;
    let pins = Pins {
        rf: rf.clone(),
        in_npm: rf
            .in_npm_package_checker()
            .map_err(|e| failed("cannot read the package cache", &e))?
            .clone(),
    };
    let loader = Rc::new(Loader {
        rf: rf.clone(),
        resolver: rf
            .raw_deno_resolver()
            .await
            .map_err(|e| failed("cannot resolve modules", &e))?
            .clone(),
        npm_loader: rf
            .npm_module_loader()
            .map_err(|e| failed("cannot load npm packages", &e))?
            .clone(),
        pins: pins.clone(),
        project: checked.project.clone(),
        packages: checked.packages.clone(),
        allow_packages: checked.allow_packages.clone(),
        project_url: Url::from_directory_path(&checked.project).map_err(|()| {
            Stop::Failed(format!(
                "atomic: the project {} is not a file URL",
                checked.project.display()
            ))
        })?,
    });
    let parser: Arc<dyn PermissionDescriptorParser> = Arc::new(ResolvingParser::new());
    let permissions = Permissions::from_options(parser.as_ref(), &permission_options(checked))
        .map_err(|e| failed("the script's declaration is refused", &e))?;
    let mut permissions = PermissionsContainer::new(parser, permissions);
    // Every address a name resolves to: inside a guarded range only where
    // the declaration names that address (and port).
    let guarded = super::GUARDED_RANGES
        .iter()
        .map(|range| range.parse::<ipnet::IpNet>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| failed("cannot read the guarded address ranges", &e))?;
    permissions.set_resolved_net_policy(deno_runtime::deno_permissions::ResolvedNetPolicy {
        guarded,
        granted: super::granted_addresses(&checked.network),
        proxy,
    });
    let node_services = NodeExtInitServices {
        node_require_loader: Rc::new(RequireLoader {
            cjs_tracker: rf
                .cjs_tracker()
                .map_err(|e| failed("cannot load npm packages", &e))?
                .clone(),
            pins,
            project: checked.project.clone(),
            packages: checked.packages.clone(),
        }),
        node_resolver: rf
            .node_resolver()
            .map_err(|e| failed("cannot load npm packages", &e))?
            .clone(),
        pkg_json_resolver: rf.pkg_json_resolver().clone(),
        sys: rf.workspace_factory().sys().clone(),
    };
    let main_module = Url::from_file_path(&checked.entry).map_err(|()| {
        Stop::Failed(format!(
            "atomic: the entry module {} is not a file URL",
            checked.entry.display()
        ))
    })?;
    let (allocator, budget) = crate::buffer_budget::bounded(heap);
    let services = WorkerServiceOptions {
        blob_store: deno_runtime::deno_web::BlobStore::default_arc(),
        broadcast_channel: Default::default(),
        feature_checker: Default::default(),
        fs: Arc::new(deno_runtime::deno_fs::RealFs),
        module_loader: loader,
        node_services: Some(node_services),
        npm_process_state_provider: None,
        permissions,
        root_cert_store_provider: None,
        fetch_dns_resolver: Default::default(),
        shared_array_buffer_store: None,
        compiled_wasm_module_store: None,
        v8_code_cache: None,
    };
    let options = WorkerOptions {
        bootstrap: deno_runtime::BootstrapOptions {
            args: Vec::new(),
            ..Default::default()
        },
        startup_snapshot: Some(embedded::SNAPSHOT),
        residual_lazy_js_sources: embedded::RESIDUAL_JS,
        residual_lazy_esm_sources: embedded::RESIDUAL_ESM,
        create_params: Some(
            deno_core::v8::CreateParams::default()
                .heap_limits(0, heap)
                .array_buffer_allocator(allocator),
        ),
        ..Default::default()
    };
    let mut worker = MainWorker::bootstrap_from_options(&main_module, services, options);
    let exhausted = Arc::new(AtomicBool::new(false));
    let handle = worker.js_runtime.v8_isolate().thread_safe_handle();
    let flag = exhausted.clone();
    worker
        .js_runtime
        .add_near_heap_limit_callback(move |current, _initial| {
            flag.store(true, Ordering::Release);
            handle.terminate_execution();
            // Room to unwind; the termination ends the script.
            current.saturating_mul(2)
        });
    let stopped = |error: &dyn std::fmt::Display| {
        if exhausted.load(Ordering::Acquire) {
            Stop::Heap
        } else if budget.refused() {
            Stop::Buffers
        } else {
            Stop::Failed(format!("{error}"))
        }
    };
    worker
        .execute_script("atomic:prelude", FastString::from_static(PRELUDE))
        .map_err(|e| stopped(&e))?;
    worker
        .execute_main_module(&main_module)
        .await
        .map_err(|e| stopped(&e))?;
    worker.dispatch_load_event().map_err(|e| stopped(&e))?;
    worker
        .run_event_loop(false)
        .await
        .map_err(|e| stopped(&e))?;
    worker.dispatch_unload_event().map_err(|e| stopped(&e))?;
    if exhausted.load(Ordering::Acquire) {
        return Err(Stop::Heap);
    }
    Ok(worker.exit_code())
}
