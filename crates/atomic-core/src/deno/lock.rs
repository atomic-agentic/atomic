// SPDX-License-Identifier: Apache-2.0
//! The child side of `atomic runtimes lock`: walks each script's module
//! graph, resolves the npm packages it imports under the manifest's
//! `minimum_dependency_age` and `allow_packages`, fills the package cache
//! and writes the lockfile, all with the resolver stack a script's child
//! loads them with.

use super::{LockRequest, Locked};
use deno_error::JsErrorBox;
use deno_graph::source::{LoadError, LoadFuture, LoadOptions, LoadResponse, Loader, Resolver};
use deno_resolver::factory::{
    ConfigDiscoveryOption, ResolverFactory, ResolverFactoryOptions, WorkspaceFactory,
    WorkspaceFactoryOptions,
};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use sys_traits::impls::RealSys;
use url::Url;

type Sys = RealSys;

/// Locks the packages the request's scripts import and returns the exit
/// status: 0 with what was locked on stdout, as JSON, or 1 with the reason
/// on stderr.
pub fn serve() -> i32 {
    let status = match start() {
        Ok(locked) => match serde_json::to_string(&locked) {
            Ok(text) => {
                println!("{text}");
                0
            }
            Err(e) => {
                crate::log_line!("atomic: cannot report what was locked: {e}");
                1
            }
        },
        Err(message) => {
            crate::log_line!("{message}");
            1
        }
    };
    let _ = std::io::stdout().flush();
    status
}

fn start() -> Result<Locked, String> {
    let mut args = std::env::args_os().skip(2);
    let (Some(request), None) = (args.next(), args.next()) else {
        return Err(format!(
            "atomic: {} takes exactly one request",
            super::LOCK_ARG
        ));
    };
    let request = request
        .into_string()
        .map_err(|_| "atomic: the lock request is not UTF-8".to_owned())?;
    let request: LockRequest = serde_json::from_str(&request)
        .map_err(|e| format!("atomic: the lock request is malformed: {e}"))?;
    let checked = request.check()?;
    // Before any thread starts: the registry the resolver reads, the one a
    // script's child reads its packages from.
    super::child::use_registry(checked.registry.as_deref());
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("atomic: cannot start the lock's runtime: {e}"))?;
    match checked.action.clone() {
        super::LockAction::Lock => tokio.block_on(lock(&checked)),
        super::LockAction::Install => tokio.block_on(install(&checked, None)),
        super::LockAction::InstallFrom(archive) => {
            tokio.block_on(install(&checked, Some(&archive)))
        }
    }
}

/// A lock request whose paths have been resolved and checked.
pub(crate) struct CheckedLock {
    pub(crate) project: PathBuf,
    pub(crate) lockfile: PathBuf,
    pub(crate) packages: PathBuf,
    pub(crate) entries: Vec<PathBuf>,
    pub(crate) registry: Option<String>,
    pub(crate) newest: chrono::DateTime<chrono::Utc>,
    pub(crate) allow_packages: Option<Vec<String>>,
    pub(crate) action: super::LockAction,
}

/// The npm package requirements `graph`'s modules import, in the order
/// first met, refused when a script's module imports anything other than a
/// project module, an `npm:` package or a `node:` built-in, or, with
/// `allow`, a package it does not cover. Every module the graph walks is the
/// project's own: npm packages are not walked into.
pub(crate) fn npm_requirements(
    graph: &deno_graph::ModuleGraph,
    allow: Option<&[String]>,
) -> Result<Vec<deno_semver::package::PackageReq>, String> {
    let mut reqs = Vec::new();
    for module in graph.modules() {
        let deno_graph::Module::External(external) = module else {
            continue;
        };
        let req = deno_semver::npm::NpmPackageReqReference::from_specifier(&external.specifier)
            .map_err(|e| format!("atomic: cannot lock {}: {e}", external.specifier))?
            .into_inner()
            .req;
        if let Some(allow) = allow
            && !allow
                .iter()
                .any(|pattern| crate::project::package_allowed(pattern, &req.name))
        {
            return Err(format!(
                "atomic: a script imports npm:{}, which the manifest's runtime.deno.allow_packages does not allow",
                req.name
            ));
        }
        if !reqs.contains(&req) {
            reqs.push(req);
        }
    }
    Ok(reqs)
}

/// Serves deno_graph the project's own modules and marks `npm:` imports as
/// external, so the graph stops at them; anything else is refused.
struct ProjectLoader {
    project: PathBuf,
}

impl Loader for ProjectLoader {
    fn load(&self, specifier: &Url, _options: LoadOptions) -> LoadFuture {
        let result = self.load_now(specifier);
        Box::pin(async move { result })
    }
}

impl ProjectLoader {
    fn load_now(&self, specifier: &Url) -> Result<Option<LoadResponse>, LoadError> {
        let refuse = |message: String| LoadError::Other(Arc::new(JsErrorBox::generic(message)));
        match specifier.scheme() {
            "npm" => Ok(Some(LoadResponse::External {
                specifier: specifier.clone(),
            })),
            "file" => {
                let path = super::child::url_path(specifier).map_err(|e| refuse(e.to_string()))?;
                let path = super::child::inside(&path, &self.project, "the project")
                    .map_err(|e| refuse(e.to_string()))?;
                let content = std::fs::read(&path)
                    .map_err(|e| refuse(format!("atomic: cannot read {}: {e}", path.display())))?;
                Ok(Some(LoadResponse::Module {
                    content: content.into(),
                    mtime: None,
                    specifier: specifier.clone(),
                    maybe_headers: None,
                }))
            }
            other => Err(refuse(format!(
                "atomic: scripts cannot import modules from {other}: URLs ({specifier})"
            ))),
        }
    }
}

/// Resolves as deno_graph does, refusing a URL whose scheme a script may
/// not import from before it is loaded or fetched.
#[derive(Debug)]
struct ProjectResolver;

impl Resolver for ProjectResolver {
    fn resolve(
        &self,
        specifier_text: &str,
        referrer_range: &deno_graph::Range,
        _kind: deno_graph::source::ResolutionKind,
    ) -> Result<Url, deno_graph::source::ResolveError> {
        super::child::check_scheme(specifier_text)?;
        Ok(deno_graph::resolve_import(
            specifier_text,
            &referrer_range.specifier,
        )?)
    }
}

/// The registry client the npm cache downloads packuments and tarballs
/// with: plain GETs, each response held to [`DOWNLOAD_LIMIT`].
#[derive(Debug)]
pub(crate) struct Downloads {
    client: reqwest::Client,
    /// The registry's origin: every request, and every redirect, must stay
    /// on it.
    registry: url::Origin,
}

/// The registry a lock or install resolves from: the one the request
/// names, else the public npm registry.
pub(crate) fn registry_url(registry: Option<&str>) -> Result<Url, String> {
    let text = registry.unwrap_or("https://registry.npmjs.org/");
    Url::parse(text).map_err(|e| format!("atomic: the registry {text} is not a URL: {e}"))
}

/// The most one packument or tarball may hold, in bytes.
const DOWNLOAD_LIMIT: usize = 256 * 1024 * 1024;

impl Downloads {
    fn new(registry: &Url) -> Result<Self, String> {
        let origin = registry.origin();
        let allowed = origin.clone();
        // A redirect may move within the registry, never off it.
        let redirects = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("too many redirects")
            } else if attempt.url().origin() == allowed {
                attempt.follow()
            } else {
                let to = attempt.url().to_string();
                attempt.error(format!("a redirect to {to}, off the registry"))
            }
        });
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .timeout(std::time::Duration::from_secs(300))
            .redirect(redirects)
            .build()
            .map_err(|e| format!("atomic: cannot start the registry client: {e}"))?;
        Ok(Self {
            client,
            registry: origin,
        })
    }
}

#[async_trait::async_trait(?Send)]
impl deno_npm_cache::NpmCacheHttpClient for Downloads {
    async fn download_with_retries_on_any_tokio_runtime(
        &self,
        url: Url,
        maybe_auth: Option<String>,
        maybe_etag: Option<String>,
        _maybe_registry_config: Option<&deno_npmrc::RegistryConfig>,
    ) -> Result<deno_npm_cache::NpmCacheHttpClientResponse, deno_npm_cache::DownloadError> {
        let failed = |status_code: Option<u16>, message: String| deno_npm_cache::DownloadError {
            status_code,
            error: JsErrorBox::generic(message),
        };
        // A packument's tarball URL, or a lockfile's, names any host it
        // likes: only the registry's is fetched from.
        if url.origin() != self.registry {
            return Err(failed(
                None,
                format!(
                    "atomic: {url} is not on the registry {}, so it is not fetched",
                    self.registry.ascii_serialization()
                ),
            ));
        }
        let mut request = self.client.get(url.clone());
        if let Some(auth) = maybe_auth {
            request = request.header(reqwest::header::AUTHORIZATION, auth);
        }
        if let Some(etag) = maybe_etag {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let mut response = request
            .send()
            .await
            .map_err(|e| failed(None, format!("atomic: cannot fetch {url}: {}", chain(&e))))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(deno_npm_cache::NpmCacheHttpClientResponse::NotFound);
        }
        if status == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(deno_npm_cache::NpmCacheHttpClientResponse::NotModified);
        }
        if !status.is_success() {
            return Err(failed(
                Some(status.as_u16()),
                format!("atomic: {url} answered {status}"),
            ));
        }
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| failed(None, format!("atomic: cannot read {url}: {e}")))?
        {
            if bytes.len() + chunk.len() > DOWNLOAD_LIMIT {
                return Err(failed(
                    None,
                    format!("atomic: {url} is larger than {DOWNLOAD_LIMIT} bytes"),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(deno_npm_cache::NpmCacheHttpClientResponse::Bytes(
            deno_npm_cache::NpmCacheHttpClientBytesResponse { bytes, etag },
        ))
    }
}

type InstallerFactory<C> =
    deno_npm_installer::NpmInstallerFactory<C, deno_npm_installer::LogReporter, Sys>;

/// The resolver stack a script's child loads with (`child::run`), with a
/// registry client `client` that downloads, and no release newer than
/// `newest` resolvable. A lock's lockfile may be written; an install's is
/// frozen, as a run's is, and never written.
fn installer<C: deno_npm_cache::NpmCacheHttpClient>(
    checked: &CheckedLock,
    client: Arc<C>,
) -> Result<(Arc<ResolverFactory<Sys>>, InstallerFactory<C>), String> {
    let frozen = !matches!(checked.action, super::LockAction::Lock);
    let wf = Arc::new(WorkspaceFactory::new(
        RealSys,
        checked.project.clone(),
        WorkspaceFactoryOptions {
            // No deno.json, package.json or .npmrc is read: the registry
            // comes from the request, as the script's child gets it.
            config_discovery: ConfigDiscoveryOption::Disabled,
            frozen_lockfile: Some(frozen),
            lock_arg: Some(checked.lockfile.clone()),
            lockfile_skip_write: frozen,
            maybe_custom_deno_dir_root: Some(checked.packages.clone()),
            node_modules_dir: Some(deno_config::deno_json::NodeModulesDirMode::None),
            ..Default::default()
        },
    ));
    // deno_npm resolves each requirement to a release older than this.
    use deno_config::deno_json::NewestDependencyDate;
    let newest = Some(NewestDependencyDate::Enabled(checked.newest));
    let rf = Arc::new(ResolverFactory::new(
        wf,
        ResolverFactoryOptions {
            newest_dependency_date: newest,
            ..Default::default()
        },
    ));
    let inf = deno_npm_installer::NpmInstallerFactory::new(
        rf.clone(),
        client,
        // Install scripts never run: this executor does nothing, and with no
        // node_modules directory (the global cache) none are considered.
        Arc::new(deno_npm_installer::lifecycle_scripts::NullLifecycleScriptsExecutor),
        deno_npm_installer::LogReporter,
        None,
        deno_npm_installer::NpmInstallerFactoryOptions {
            cache_setting: deno_npm_cache::NpmCacheSetting::Use,
            caching_strategy: deno_npm_installer::graph::NpmCachingStrategy::Manual,
            clean_on_install: false,
            dedup_lockfile_peer_variants: false,
            lifecycle_scripts_config: deno_npm_installer::LifecycleScriptsConfig {
                allowed: deno_npm_installer::PackagesAllowedScripts::None,
                denied: Vec::new(),
                initial_cwd: checked.project.clone(),
                root_dir: checked.project.clone(),
                explicit_install: false,
            },
            production: true,
            skip_types: true,
            resolve_npm_resolution_snapshot: Box::new(|| Ok(None)),
        },
    );
    Ok((rf, inf))
}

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

async fn lock(checked: &CheckedLock) -> Result<Locked, String> {
    // The scripts' modules: every import they make, walked without running
    // them, and the npm packages among them.
    let roots = checked
        .entries
        .iter()
        .map(|entry| {
            Url::from_file_path(entry)
                .map_err(|()| format!("atomic: the script {} is not a file URL", entry.display()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut graph = deno_graph::ModuleGraph::new(deno_graph::GraphKind::CodeOnly);
    let loader = ProjectLoader {
        project: checked.project.clone(),
    };
    graph
        .build(
            roots,
            Vec::new(),
            &loader,
            deno_graph::BuildOptions {
                resolver: Some(&ProjectResolver),
                ..Default::default()
            },
        )
        .await;
    graph
        .valid()
        .map_err(|e| format!("atomic: cannot lock the scripts' imports: {e}"))?;
    let reqs = npm_requirements(&graph, checked.allow_packages.as_deref())?;

    let (rf, inf) = installer(
        checked,
        Arc::new(Downloads::new(&registry_url(checked.registry.as_deref())?)?),
    )?;
    let failed = |what: &str, e: &dyn std::fmt::Display| format!("atomic: {what}: {e:#}");
    // The lockfile as it is: what it pins stays pinned.
    inf.initialize_npm_resolution_if_managed()
        .await
        .map_err(|e| failed("cannot read the lockfile", &e))?;
    let installer = inf
        .npm_installer()
        .await
        .map_err(|e| failed("cannot read the package cache", &e))?;
    // Resolved under the newest date, nothing cached yet.
    installer
        .add_package_reqs_no_cache(&reqs)
        .await
        .map_err(|e| format!("atomic: cannot lock the scripts' packages: {}", chain(&e)))?;
    // Every package the resolution holds, pinned before or now, must have
    // been published before the newest date allowed.
    let registry = inf
        .registry_info_provider()
        .map_err(|e| failed("cannot read the registry", &e))?;
    let snapshot = rf.npm_resolution().snapshot();
    check_pins(&snapshot, checked.allow_packages.as_deref())?;
    let locked = check_ages(registry, &snapshot, checked.newest).await?;
    // Only now into the package cache, as the lockfile pins them.
    installer
        .cache_packages(deno_npm_installer::PackageCaching::All)
        .await
        .map_err(|e| format!("atomic: cannot fill the package cache: {}", chain(&e)))?;
    let lockfile = inf
        .maybe_lockfile()
        .await
        .map_err(|e| failed("cannot read the lockfile", &e))?
        .ok_or_else(|| "atomic: no lockfile was opened".to_owned())?;
    lockfile
        .write_if_changed()
        .map_err(|e| format!("atomic: cannot write the lockfile: {}", chain(&e)))?;
    Ok(Locked {
        lockfile: checked.lockfile.clone(),
        packages: locked,
    })
}

/// Refuses a resolution, the lockfile's pins included, that holds a
/// top-level requirement `allow` does not cover (a pin added by hand, or
/// left from before the list), or a package with no `sha512` integrity to
/// check its tarball against: the vendored cache accepts a weaker one, or
/// none.
pub(crate) fn check_pins(
    snapshot: &deno_npm::resolution::NpmResolutionSnapshot,
    allow: Option<&[String]>,
) -> Result<(), String> {
    if let Some(allow) = allow {
        let mut names: Vec<&str> = snapshot
            .package_reqs()
            .keys()
            .map(|req| req.name.as_str())
            .collect();
        names.sort_unstable();
        for name in names {
            if !allow
                .iter()
                .any(|pattern| crate::project::package_allowed(pattern, name))
            {
                return Err(format!(
                    "atomic: the lockfile pins npm:{name}, which the manifest's runtime.deno.allow_packages does not allow"
                ));
            }
        }
    }
    for package in snapshot.all_packages_for_every_system() {
        let sha512 = package.dist.as_ref().is_some_and(|dist| {
            matches!(
                dist.integrity(),
                deno_npm::registry::NpmPackageVersionDistInfoIntegrity::Integrity {
                    algorithm: "sha512",
                    ..
                }
            )
        });
        if !sha512 {
            return Err(format!(
                "atomic: npm:{}@{} has no sha512 integrity to check its tarball against",
                package.id.nv.name, package.id.nv.version
            ));
        }
    }
    Ok(())
}

/// Every package `snapshot` holds, as `name@version`, sorted, once each
/// has been seen in `registry` published before `newest` ([`check_age`]).
pub(crate) async fn check_ages<C: deno_npm_cache::NpmCacheHttpClient>(
    registry: &deno_npm_cache::RegistryInfoProvider<C, Sys>,
    snapshot: &deno_npm::resolution::NpmResolutionSnapshot,
    newest: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<String>, String> {
    let mut locked: Vec<String> = Vec::new();
    for package in snapshot.all_packages_for_every_system() {
        let nv = &package.id.nv;
        let info = registry
            .maybe_package_info(&nv.name)
            .await
            .map_err(|e| {
                format!(
                    "atomic: cannot read npm:{}'s releases: {}",
                    nv.name,
                    chain(&e)
                )
            })?
            .ok_or_else(|| format!("atomic: the registry does not have npm:{}", nv.name))?;
        check_age(
            &nv.name,
            &nv.version.to_string(),
            info.time.get(&nv.version),
            newest,
        )?;
        locked.push(format!("{}@{}", nv.name, nv.version));
    }
    locked.sort();
    locked.dedup();
    Ok(locked)
}

/// The registry client an install from an archive uses: each tarball URL
/// the lockfile names answered with the archive's file for that package,
/// once every one has been checked against the lockfile's integrity, and
/// any other request refused, so nothing is fetched.
#[derive(Debug, Default)]
pub(crate) struct ArchiveDownloads {
    tarballs: std::sync::Mutex<std::collections::HashMap<String, Arc<Vec<u8>>>>,
}

#[async_trait::async_trait(?Send)]
impl deno_npm_cache::NpmCacheHttpClient for ArchiveDownloads {
    async fn download_with_retries_on_any_tokio_runtime(
        &self,
        url: Url,
        _maybe_auth: Option<String>,
        _maybe_etag: Option<String>,
        _maybe_registry_config: Option<&deno_npmrc::RegistryConfig>,
    ) -> Result<deno_npm_cache::NpmCacheHttpClientResponse, deno_npm_cache::DownloadError> {
        let bytes = self
            .tarballs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(url.as_str())
            .cloned();
        match bytes {
            Some(bytes) => Ok(deno_npm_cache::NpmCacheHttpClientResponse::Bytes(
                deno_npm_cache::NpmCacheHttpClientBytesResponse {
                    bytes: bytes.as_ref().clone(),
                    etag: None,
                },
            )),
            None => Err(deno_npm_cache::DownloadError {
                status_code: None,
                error: JsErrorBox::generic(format!(
                    "atomic: an install from an archive fetches nothing ({url} is not in the archive)"
                )),
            }),
        }
    }
}

/// The most an archive may hold, in bytes, uncompressed.
const ARCHIVE_LIMIT: u64 = 4 * 1024 * 1024 * 1024;

/// Archive members grouped by npm-pack basename and SHA-512 digest. Several
/// peer resolutions can use the same verified bytes, while distinct packages
/// with the same basename can be distinguished by their locked digest.
type ArchiveFiles =
    std::collections::HashMap<String, std::collections::HashMap<String, Arc<Vec<u8>>>>;

pub(crate) fn read_archive(path: &std::path::Path) -> Result<ArchiveFiles, String> {
    use sha2::Digest;
    use std::io::Read;
    let refuse = |why: String| format!("atomic: cannot read the archive {}: {why}", path.display());
    let mut file = std::fs::File::open(path).map_err(|e| refuse(e.to_string()))?;
    let mut magic = [0u8; 2];
    let gzipped =
        file.read(&mut magic).map_err(|e| refuse(e.to_string()))? == 2 && magic == [0x1f, 0x8b];
    let file = std::fs::File::open(path).map_err(|e| refuse(e.to_string()))?;
    let reader: Box<dyn Read> = if gzipped {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut archive = tar::Archive::new(reader.take(ARCHIVE_LIMIT + 1));
    let mut out = ArchiveFiles::new();
    let mut paths = std::collections::HashSet::new();
    let mut total: u64 = 0;
    for entry in archive.entries().map_err(|e| refuse(e.to_string()))? {
        let entry = entry.map_err(|e| refuse(e.to_string()))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| refuse(e.to_string()))?
            .into_owned();
        let name = path.file_name().and_then(|n| n.to_str()).map(str::to_owned);
        let Some(name) = name.filter(|n| n.ends_with(".tgz")) else {
            continue;
        };
        let size = entry.header().size().map_err(|e| refuse(e.to_string()))?;
        total = total.saturating_add(size);
        if size > DOWNLOAD_LIMIT as u64 || total > ARCHIVE_LIMIT {
            return Err(refuse(format!("{name} makes it larger than atomic reads")));
        }
        let mut bytes = Vec::with_capacity(size as usize);
        entry
            .take(size)
            .read_to_end(&mut bytes)
            .map_err(|e| refuse(e.to_string()))?;
        if !paths.insert(path) {
            return Err(refuse(format!("it holds {name} twice at the same path")));
        }
        let digest = base64(&sha2::Sha512::digest(&bytes));
        out.entry(name)
            .or_default()
            .entry(digest)
            .or_insert_with(|| Arc::new(bytes));
    }
    Ok(out)
}

/// The file name `npm pack` gives `name`@`version`'s tarball: a scope's
/// `@` dropped and its `/` made `-`.
pub(crate) fn packed_name(name: &str, version: &str) -> String {
    format!(
        "{}-{version}.tgz",
        name.trim_start_matches('@').replace('/', "-")
    )
}

/// The standard base64 of `bytes`, as a `sha512-` integrity writes it.
fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// Every archive file for the lockfile's packages, by the tarball URL the
/// lockfile gives each, once all of them match its `sha512` integrity. A
/// package the archive lacks, one whose integrity is not `sha512` or
/// missing, or a file that does not match refuses, before anything is put
/// in the package cache.
pub(crate) fn verified_tarballs(
    packages: &[(
        String,
        String,
        Option<deno_npm::registry::NpmPackageVersionDistInfo>,
    )],
    archive: &ArchiveFiles,
) -> Result<std::collections::HashMap<String, Arc<Vec<u8>>>, String> {
    let mut out = std::collections::HashMap::new();
    for (name, version, dist) in packages {
        let dist = dist.as_ref().ok_or_else(|| {
            format!("atomic: the lockfile gives no tarball for npm:{name}@{version}")
        })?;
        let expected = match dist.integrity() {
            deno_npm::registry::NpmPackageVersionDistInfoIntegrity::Integrity {
                algorithm: "sha512",
                base64_hash,
            } => base64_hash.to_owned(),
            _ => {
                return Err(format!(
                    "atomic: the lockfile gives no sha512 integrity for npm:{name}@{version}, so an archive's copy cannot be checked"
                ));
            }
        };
        let file = packed_name(name, version);
        let Some(candidates) = archive.get(&file) else {
            return Err(format!(
                "atomic: the archive has no {file} for npm:{name}@{version}, so nothing was installed"
            ));
        };
        let matching = candidates.get(&expected);
        let bytes = matching.ok_or_else(|| format!(
            "atomic: the archive's {file} does not match the lockfile's integrity for npm:{name}@{version}, so nothing was installed"
        ))?;
        if let Some(prior) = out.insert(dist.tarball.clone(), Arc::clone(bytes))
            && prior != *bytes
        {
            return Err(format!(
                "atomic: the lockfile gives conflicting contents for the tarball of npm:{name}@{version}"
            ));
        }
    }
    Ok(out)
}

/// Put every package the frozen lockfile pins in the package cache: from
/// the registry, or, with `archive`, from that archive alone, every file
/// checked against the lockfile before any is installed. The lockfile is
/// read, never written.
async fn install(
    checked: &CheckedLock,
    archive: Option<&std::path::Path>,
) -> Result<Locked, String> {
    let lockfile = checked.lockfile.clone();
    if !lockfile.is_file() {
        return Err(format!(
            "atomic: there is no lockfile {} to install from; run atomic runtimes lock",
            lockfile.display()
        ));
    }
    let failed = |what: &str, e: &dyn std::fmt::Display| format!("atomic: {what}: {e:#}");
    let archived = match archive {
        Some(path) => Some(read_archive(path)?),
        None => None,
    };
    let from_archive = Arc::new(ArchiveDownloads::default());
    let installed = |rf: &ResolverFactory<Sys>| {
        let mut packages: Vec<String> = rf
            .npm_resolution()
            .snapshot()
            .all_packages_for_every_system()
            .map(|p| format!("{}@{}", p.id.nv.name, p.id.nv.version))
            .collect();
        packages.sort();
        packages.dedup();
        packages
    };
    let packages = if let Some(archived) = archived.as_ref() {
        let (rf, inf) = installer(checked, from_archive.clone())?;
        inf.initialize_npm_resolution_if_managed()
            .await
            .map_err(|e| failed("cannot read the lockfile", &e))?;
        let pinned: Vec<_> = rf
            .npm_resolution()
            .snapshot()
            .all_packages_for_every_system()
            .map(|p| {
                (
                    p.id.nv.name.to_string(),
                    p.id.nv.version.to_string(),
                    p.dist.clone(),
                )
            })
            .collect();
        // Offline there are no packuments to read ages from: the archive's
        // copies are held to the lockfile, whose ages were checked when it
        // was locked, and which is reviewed source.
        let held = rf.npm_resolution().snapshot();
        check_pins(&held, checked.allow_packages.as_deref())?;
        let verified = verified_tarballs(&pinned, archived)?;
        *from_archive
            .tarballs
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = verified;
        inf.npm_installer()
            .await
            .map_err(|e| failed("cannot read the package cache", &e))?
            .cache_packages(deno_npm_installer::PackageCaching::All)
            .await
            .map_err(|e| format!("atomic: cannot fill the package cache: {}", chain(&e)))?;
        installed(&rf)
    } else {
        let (rf, inf) = installer(
            checked,
            Arc::new(Downloads::new(&registry_url(checked.registry.as_deref())?)?),
        )?;
        inf.initialize_npm_resolution_if_managed()
            .await
            .map_err(|e| failed("cannot read the lockfile", &e))?;
        // What the lockfile pins is held to the lock's own rules before
        // anything is cached: a pin edited in by hand gets no pass.
        let snapshot = rf.npm_resolution().snapshot();
        check_pins(&snapshot, checked.allow_packages.as_deref())?;
        let registry = inf
            .registry_info_provider()
            .map_err(|e| failed("cannot read the registry", &e))?;
        check_ages(registry, &snapshot, checked.newest).await?;
        inf.npm_installer()
            .await
            .map_err(|e| failed("cannot read the package cache", &e))?
            .cache_packages(deno_npm_installer::PackageCaching::All)
            .await
            .map_err(|e| format!("atomic: cannot fill the package cache: {}", chain(&e)))?;
        installed(&rf)
    };
    Ok(Locked { lockfile, packages })
}

/// Refuses `name`@`version` unless it was published (`time`) before
/// `newest`. A release the registry gives no time for is refused too: its
/// age cannot be known, and deno_npm's own date filter lets it through.
pub(crate) fn check_age(
    name: &str,
    version: &str,
    time: Option<&chrono::DateTime<chrono::Utc>>,
    newest: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    let too_young = |published: &chrono::DateTime<chrono::Utc>| {
        format!(
            "atomic: npm:{name}@{version} was published at {published}, not before {newest}, so it is newer than runtime.deno.minimum_dependency_age allows"
        )
    };
    let untimed = || {
        format!(
            "atomic: the registry gives no publish time for npm:{name}@{version}, so its age against runtime.deno.minimum_dependency_age cannot be checked"
        )
    };
    match time {
        Some(published) if *published < newest => Ok(()),
        Some(published) => Err(too_young(published)),
        None => Err(untimed()),
    }
}

impl LockRequest {
    /// Resolve and check the request: the project must resolve, the
    /// lockfile and every script must be inside it, and the package cache
    /// must be a directory outside it.
    pub(crate) fn check(&self) -> Result<CheckedLock, String> {
        let project = super::directory("project", &self.project)?;
        let packages = super::directory("package cache", &self.packages)?;
        if super::overlaps(&packages, &project) {
            return Err(format!(
                "the package cache {} overlaps the project {}",
                packages.display(),
                project.display()
            ));
        }
        let lockfile = super::lockfile_in(&project, &self.lockfile)?;
        let entries = self
            .entries
            .iter()
            .map(|entry| {
                let path = std::fs::canonicalize(project.join(entry))
                    .map_err(|e| format!("cannot read the script {}: {e}", entry.display()))?;
                if !path.starts_with(&project) {
                    return Err(format!(
                        "the script {} is outside the project {}",
                        entry.display(),
                        project.display()
                    ));
                }
                Ok(path)
            })
            .collect::<Result<Vec<_>, String>>()?;
        let newest = chrono::DateTime::<chrono::Utc>::from_timestamp(self.newest, 0)
            .ok_or_else(|| format!("the newest release time {} is not a time", self.newest))?;
        Ok(CheckedLock {
            project,
            lockfile,
            packages,
            entries,
            registry: self.registry.clone(),
            newest,
            allow_packages: self.allow_packages.clone(),
            action: self.action.clone(),
        })
    }
}
