// SPDX-License-Identifier: Apache-2.0
//! Tests of `atomic runtimes lock`'s resolution: each lock runs in a child
//! (this test binary, started with [`LOCK_ARG`]) against a fake npm registry
//! on loopback. Nothing reaches beyond it.

use super::*;
use crate::testing::npm_registry::{FakeRegistry, Release};
use std::collections::BTreeMap;

/// A release long before any minimum age.
const OLD: &str = "2020-01-01T00:00:00.000Z";

/// Now, as the registry writes a time: a release too young to lock.
fn now() -> String {
    chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// A project with a script, a package cache and a scratch, state and home
/// directory for running it, under this test binary's target directory.
struct Project {
    root: PathBuf,
}

impl Project {
    fn new(name: &str) -> Self {
        let exe = std::env::current_exe().expect("test binary");
        let root = exe
            .parent()
            .and_then(Path::parent)
            .expect("target directory")
            .join("deno-lock-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["project", "packages", "scratch", "state"] {
            std::fs::create_dir_all(root.join(dir)).expect("fixture directory");
        }
        let root = std::fs::canonicalize(&root).expect("canonical root");
        Self { root }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directories");
        std::fs::write(path, text).expect("file");
    }

    /// The request `atomic runtimes lock` makes for `project/main.ts`, from
    /// `registry`, with a day's minimum age.
    fn request(&self, registry: &FakeRegistry) -> LockRequest {
        let day = Duration::from_secs(24 * 60 * 60);
        let newest = std::time::SystemTime::now()
            .checked_sub(day)
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .expect("a time");
        LockRequest {
            project: self.path("project"),
            lockfile: PathBuf::from("deno.lock"),
            packages: self.path("packages"),
            entries: vec![PathBuf::from("main.ts")],
            registry: Some(registry.url()),
            newest: i64::try_from(newest.as_secs()).expect("in range"),
            allow_packages: None,
            action: LockAction::Lock,
        }
    }

    /// [`Self::request`] for an install, from `archive` when given.
    fn install(&self, registry: &FakeRegistry, archive: Option<PathBuf>) -> LockRequest {
        LockRequest {
            entries: Vec::new(),
            action: match archive {
                Some(archive) => LockAction::InstallFrom(archive),
                None => LockAction::Install,
            },
            ..self.request(registry)
        }
    }

    /// The declaration a run of `project/main.ts` gets, reading what the
    /// lock wrote.
    fn declaration(&self, registry: &FakeRegistry) -> Declaration {
        Declaration {
            project: self.path("project"),
            scratch: self.path("scratch"),
            state: self.path("state"),
            packages: self.path("packages"),
            entry: PathBuf::from("main.ts"),
            registry: Some(registry.url()),
            ..Default::default()
        }
    }

    fn lockfile(&self) -> Option<String> {
        std::fs::read_to_string(self.path("project/deno.lock")).ok()
    }

    fn cached(&self, registry: &FakeRegistry, package: &str) -> bool {
        self.path(&format!(
            "packages/npm/{}/{package}/package.json",
            registry.cache_folder()
        ))
        .is_file()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// `aged`: 1.0.0, released long ago, and 1.1.0, released now.
fn aged_registry() -> FakeRegistry {
    FakeRegistry::start(BTreeMap::from([(
        "aged".to_owned(),
        vec![
            Release::commonjs("aged", "1.0.0", Some(OLD), "'aged 1.0.0'"),
            Release::commonjs("aged", "1.1.0", Some(&now()), "'aged 1.1.0'"),
        ],
    )]))
}

// The lock's acceptance: a release newer than minimum_dependency_age cannot
// be locked. deno_npm refuses it, naming the package and the date, and
// nothing is written or cached.
#[test]
fn a_release_younger_than_the_minimum_age_is_not_locked() {
    let registry = aged_registry();
    let project = Project::new("young");
    project.write(
        "project/main.ts",
        "import aged from \"npm:aged@1.1.0\";\nconsole.log(aged);\n",
    );
    let error = lock(&project.request(&registry)).expect_err("a young release is refused");
    assert!(
        error.starts_with(
            "atomic: cannot lock the scripts' packages: Could not find npm package 'aged' matching '1.1.0'.\n\nA newer matching version was found, but it was not used because it was newer than the specified minimum dependency date of "
        ),
        "{error}"
    );
    assert_eq!(project.lockfile(), None);
    assert!(!project.cached(&registry, "aged/1.1.0"));
}

// An older release that meets the range is locked and cached where a
// script's child reads it, and the script then runs on it with nothing
// fetched. A second lock leaves the lockfile byte for byte as it was.
#[test]
fn an_older_release_is_locked_cached_and_run() {
    let registry = aged_registry();
    let project = Project::new("old");
    project.write(
        "project/main.ts",
        "import aged from \"npm:aged@^1\";\nconsole.log(JSON.stringify({ out: aged }));\n",
    );
    let locked = lock(&project.request(&registry)).expect("an old release is locked");
    assert_eq!(locked.packages, ["aged@1.0.0"]);
    assert_eq!(locked.lockfile, project.path("project/deno.lock"));
    let text = project.lockfile().expect("the lockfile is written");
    let written: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(written["specifiers"]["npm:aged@1"], "1.0.0", "{text}");
    assert!(
        written["npm"]["aged@1.0.0"]["integrity"]
            .as_str()
            .is_some_and(|i| i.starts_with("sha512-")),
        "{text}"
    );
    assert!(project.cached(&registry, "aged/1.0.0"));
    assert!(!project.cached(&registry, "aged/1.1.0"));

    let fetched = registry.requests();
    let finished = run(
        &project.declaration(&registry),
        b"",
        Duration::from_secs(60),
    )
    .expect("the script's child runs");
    assert_eq!(
        finished.code,
        0,
        "{}",
        String::from_utf8_lossy(&finished.stderr)
    );
    let answer: serde_json::Value = serde_json::from_slice(&finished.stdout).expect("JSON");
    assert_eq!(answer["out"], "aged 1.0.0");
    assert_eq!(
        registry.requests(),
        fetched,
        "the run fetched from the registry"
    );

    lock(&project.request(&registry)).expect("locks again");
    assert_eq!(project.lockfile().as_deref(), Some(text.as_str()));
}

// The frozen lockfile at run time: once locked, an import the lockfile does
// not pin fails the run, and nothing is fetched.
#[test]
fn an_import_missing_from_the_lockfile_fails_the_run() {
    let registry = aged_registry();
    let project = Project::new("missing");
    project.write(
        "project/main.ts",
        "import aged from \"npm:aged@^1\";\nconsole.log(aged);\n",
    );
    lock(&project.request(&registry)).expect("locks");
    project.write(
        "project/main.ts",
        "import aged from \"npm:aged@1.1.0\";\nconsole.log(aged);\n",
    );
    let fetched = registry.requests();
    let finished = run(
        &project.declaration(&registry),
        b"",
        Duration::from_secs(60),
    )
    .expect("the script's child runs");
    assert_ne!(finished.code, 0);
    let stderr = String::from_utf8_lossy(&finished.stderr);
    assert!(
        stderr.starts_with("Could not find constraint 'aged@1.1.0' in the list of packages."),
        "{stderr}"
    );
    assert_eq!(registry.requests(), fetched);
}

// A lockfile that already pins a release too young (written by hand, or by
// an older lock) is not locked again: deno_npm keeps a pin without asking
// its date, so atomic checks every pinned release's publish time itself.
#[test]
fn a_pinned_release_younger_than_the_minimum_age_is_refused() {
    let registry = aged_registry();
    let project = Project::new("pinned-young");
    project.write(
        "project/main.ts",
        "import aged from \"npm:aged@^1\";\nconsole.log(aged);\n",
    );
    let young = Release::commonjs("aged", "1.1.0", None, "'aged 1.1.0'");
    let pinned = format!(
        r#"{{
  "version": "5",
  "specifiers": {{ "npm:aged@1": "1.1.0" }},
  "npm": {{ "aged@1.1.0": {{ "integrity": "{}" }} }}
}}
"#,
        crate::testing::npm_registry::integrity(&young)
    );
    project.write("project/deno.lock", &pinned);
    let error = lock(&project.request(&registry)).expect_err("a young pin is refused");
    assert!(
        error.starts_with("atomic: npm:aged@1.1.0 was published at ")
            && error.contains(", not before ")
            && error.ends_with(", so it is newer than runtime.deno.minimum_dependency_age allows"),
        "{error}"
    );
    assert_eq!(project.lockfile().as_deref(), Some(pinned.as_str()));
    assert!(!project.cached(&registry, "aged/1.1.0"));
}

// deno_npm lets a release with no publish time through its date filter;
// atomic refuses it, since its age cannot be known.
#[test]
fn a_release_with_no_publish_time_is_refused() {
    let registry = FakeRegistry::start(BTreeMap::from([(
        "untimed".to_owned(),
        vec![Release::commonjs("untimed", "1.0.0", None, "'untimed'")],
    )]));
    let project = Project::new("untimed");
    project.write(
        "project/main.ts",
        "import untimed from \"npm:untimed@1.0.0\";\nconsole.log(untimed);\n",
    );
    let error = lock(&project.request(&registry)).expect_err("no publish time is refused");
    assert_eq!(
        error,
        "atomic: the registry gives no publish time for npm:untimed@1.0.0, so its age against runtime.deno.minimum_dependency_age cannot be checked"
    );
    assert_eq!(project.lockfile(), None);
    assert!(!project.cached(&registry, "untimed/1.0.0"));
}

// allow_packages at lock time: an npm import from any of the project's
// modules, not only the script's own file (which an atom's load checks
// first), is refused before anything is fetched.
#[test]
fn a_package_outside_allow_packages_is_refused_at_lock() {
    let registry = aged_registry();
    let project = Project::new("unallowed");
    project.write("project/main.ts", "import \"./helper.ts\";\n");
    project.write(
        "project/helper.ts",
        "import aged from \"npm:aged@^1\";\nexport default aged;\n",
    );
    let mut request = project.request(&registry);
    request.allow_packages = Some(vec!["npm:@aws-sdk/*".into()]);
    let error = lock(&request).expect_err("an unallowed package is refused");
    assert_eq!(
        error,
        "atomic: a script imports npm:aged, which the manifest's runtime.deno.allow_packages does not allow"
    );
    assert_eq!(registry.requests(), 0, "the lock fetched from the registry");
    assert_eq!(project.lockfile(), None);
    request.allow_packages = Some(vec!["npm:aged".into()]);
    assert_eq!(lock(&request).expect("allowed").packages, ["aged@1.0.0"]);
}

// A module from a URL is refused before it is fetched, as at run time.
#[test]
fn a_remote_import_is_refused_at_lock() {
    let registry = aged_registry();
    let project = Project::new("remote");
    project.write(
        "project/main.ts",
        &format!(
            "import x from \"{}remote.js\";\nconsole.log(x);\n",
            registry.url()
        ),
    );
    let error = lock(&project.request(&registry)).expect_err("a URL import is refused");
    assert!(
        error.contains(&format!(
            "atomic: scripts cannot import modules from http: URLs ({}remote.js)",
            registry.url()
        )),
        "{error}"
    );
    // `jsr:` is refused by name, before deno_graph asks jsr.io for it.
    project.write(
        "project/main.ts",
        "import { join } from \"jsr:@std/path\";\nconsole.log(join);\n",
    );
    let error = lock(&project.request(&registry)).expect_err("a jsr: import is refused");
    assert!(
        error.contains("atomic: scripts cannot import modules from jsr: URLs (jsr:@std/path)"),
        "{error}"
    );
    assert_eq!(registry.requests(), 0);
}

// The project's own modules load only from inside the project, where their
// links lead, as they do at run time.
#[test]
fn a_module_that_leads_outside_the_project_is_refused_at_lock() {
    let registry = aged_registry();
    let project = Project::new("module-link");
    project.write("project/main.ts", "import \"./helper.ts\";\n");
    project.write("state/helper.ts", "import aged from \"npm:aged@^1\";\n");
    std::os::unix::fs::symlink(
        project.path("state/helper.ts"),
        project.path("project/helper.ts"),
    )
    .expect("link");
    let error = lock(&project.request(&registry)).expect_err("refused");
    assert!(
        error.contains(&format!(
            "atomic: {} is outside the project, so scripts cannot load it",
            project.path("state/helper.ts").display()
        )),
        "{error}"
    );
    assert_eq!(registry.requests(), 0);
}

// A script must be inside the project, and the package cache outside it.
#[test]
fn a_lock_request_outside_its_project_is_refused() {
    let registry = aged_registry();
    let project = Project::new("request");
    project.write("state/main.ts", "import aged from \"npm:aged@^1\";\n");
    std::os::unix::fs::symlink(
        project.path("state/main.ts"),
        project.path("project/main.ts"),
    )
    .expect("link");
    let error = lock(&project.request(&registry)).expect_err("refused");
    assert_eq!(
        error,
        format!(
            "the script main.ts is outside the project {}",
            project.path("project").display()
        )
    );
    project.write("project/cache/.keep", "");
    let mut request = project.request(&registry);
    request.entries = Vec::new();
    request.packages = project.path("project/cache");
    let error = lock(&request).expect_err("refused");
    assert_eq!(
        error,
        format!(
            "the package cache {} overlaps the project {}",
            project.path("project/cache").display(),
            project.path("project").display()
        )
    );
    assert_eq!(registry.requests(), 0);
}

// The lockfile is written only inside the project, where its links lead.
#[test]
fn a_lockfile_that_leads_outside_the_project_is_refused() {
    let registry = aged_registry();
    let project = Project::new("lock-link");
    project.write("project/main.ts", "import aged from \"npm:aged@^1\";\n");
    project.write("state/outside.lock", "{\"version\": \"5\"}");
    std::os::unix::fs::symlink(
        project.path("state/outside.lock"),
        project.path("project/deno.lock"),
    )
    .expect("link");
    let error = lock(&project.request(&registry)).expect_err("refused");
    assert_eq!(
        error,
        format!(
            "the script's lockfile deno.lock is outside the project {}",
            project.path("project").display()
        )
    );
    assert_eq!(registry.requests(), 0);
}

// The project's .npmrc names the registry; anything else it could say is
// refused rather than ignored, and one that cannot be read refuses.
#[test]
fn the_project_registry_is_read_from_its_npmrc() {
    let project = Project::new("npmrc");
    let dir = project.path("project");
    assert_eq!(project_registry(&dir), Ok(None));
    project.write(
        "project/.npmrc",
        "# mirror\n\nregistry = http://127.0.0.1:4873\n",
    );
    assert_eq!(
        project_registry(&dir),
        Ok(Some("http://127.0.0.1:4873/".to_owned()))
    );
    for (text, problem) in [
        (
            "@acme:registry=https://npm.acme.test/",
            "atomic reads only `registry` from .npmrc, not `@acme:registry`",
        ),
        (
            "//registry.npmjs.org/:_authToken=x",
            "atomic reads only `registry` from .npmrc, not `//registry.npmjs.org/:_authToken`",
        ),
        (
            "registry=http://npm.example.com/",
            "is not an https URL (or http to this machine) with a host and no credentials",
        ),
        (
            "registry=file:///tmp/x",
            "is not an https URL (or http to this machine) with a host and no credentials",
        ),
        (
            "registry=https://user:pass@npm.acme.test/",
            "is not an https URL (or http to this machine) with a host and no credentials",
        ),
        ("always-auth", "not a `key=value` setting"),
    ] {
        project.write("project/.npmrc", text);
        let error = project_registry(&dir).expect_err(text);
        assert!(error.contains(problem), "{text}: {error}");
        assert!(
            error.starts_with(&format!("{}:1: ", dir.join(".npmrc").display())),
            "{error}"
        );
    }
    // Not "not there": a directory, and a link to itself.
    std::fs::remove_file(dir.join(".npmrc")).expect("remove");
    std::fs::create_dir(dir.join(".npmrc")).expect("directory");
    let error = project_registry(&dir).expect_err("a directory refuses");
    assert!(
        error.starts_with(&format!("cannot read {}: ", dir.join(".npmrc").display())),
        "{error}"
    );
    std::fs::remove_dir(dir.join(".npmrc")).expect("remove");
    std::os::unix::fs::symlink(".npmrc", dir.join(".npmrc")).expect("link");
    let error = project_registry(&dir).expect_err("a link loop refuses");
    assert!(
        error.contains("Too many levels of symbolic links"),
        "{error}"
    );
}

// A lockfile pin the manifest's allow_packages does not cover, added by hand
// or left from before the list, is refused at lock, though no script
// imports it now.
#[test]
fn a_lockfile_pin_outside_allow_packages_is_refused_at_lock() {
    let registry = aged_registry();
    let project = Project::new("pin-unallowed");
    project.write("project/main.ts", "import aged from \"npm:aged@^1\";\n");
    lock(&project.request(&registry)).expect("locks");
    project.write("project/main.ts", "console.log(1);\n");
    let mut request = project.request(&registry);
    request.allow_packages = Some(vec!["npm:zod".into()]);
    let error = lock(&request).expect_err("refused");
    assert_eq!(
        error,
        "atomic: the lockfile pins npm:aged, which the manifest's runtime.deno.allow_packages does not allow"
    );
}

// A pin with no sha512 integrity, which the vendored cache would accept, is
// refused at lock.
#[test]
fn a_pin_without_a_sha512_integrity_is_refused_at_lock() {
    let registry = aged_registry();
    let project = Project::new("pin-sha1");
    project.write("project/main.ts", "import aged from \"npm:aged@^1\";\n");
    lock(&project.request(&registry)).expect("locks");
    let text = project.lockfile().expect("lockfile");
    let written: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    let sha512 = written["npm"]["aged@1.0.0"]["integrity"]
        .as_str()
        .expect("integrity")
        .to_owned();
    project.write(
        "project/deno.lock",
        &text.replace(&sha512, "sha1-2jmj7l5rSw0yVb/vlWAYkK/YBwk="),
    );
    std::fs::remove_dir_all(project.path("packages/npm")).expect("empty the cache");
    let error = lock(&project.request(&registry)).expect_err("refused");
    assert_eq!(
        error,
        "atomic: npm:aged@1.0.0 has no sha512 integrity to check its tarball against"
    );
    assert!(!project.cached(&registry, "aged/1.0.0"));
}

// Only the registry is fetched from: a packument naming a tarball on
// another host is refused, and so is a redirect off the registry.
#[test]
fn fetches_stay_on_the_registry() {
    let registry = aged_registry();
    let project = Project::new("off-registry");
    project.write("project/main.ts", "import aged from \"npm:aged@^1\";\n");
    registry.tarball_host("localhost");
    let error = lock(&project.request(&registry)).expect_err("refused");
    assert!(
        error.contains(&format!(
            "atomic: http://localhost:{}/aged/-/aged-1.0.0.tgz is not on the registry http://127.0.0.1:{}, so it is not fetched",
            registry.cache_folder(),
            registry.cache_folder()
        )),
        "{error}"
    );
    assert!(!project.cached(&registry, "aged/1.0.0"));
    let project = Project::new("redirected");
    project.write("project/main.ts", "import aged from \"npm:aged@^1\";\n");
    let registry = aged_registry();
    registry.redirect(
        "/aged",
        &format!("http://localhost:{}/aged", registry.cache_folder()),
    );
    let error = lock(&project.request(&registry)).expect_err("refused");
    assert!(
        error.contains(&format!(
            "a redirect to http://localhost:{}/aged, off the registry",
            registry.cache_folder()
        )),
        "{error}"
    );
}

/// `aged` 1.0.0 locked and cached by a lock against `registry`, then taken
/// out of the package cache again.
fn locked_then_uncached(project: &Project, registry: &FakeRegistry) -> String {
    project.write(
        "project/main.ts",
        "import aged from \"npm:aged@^1\";\nconsole.log(JSON.stringify({ out: aged }));\n",
    );
    lock(&project.request(registry)).expect("locks");
    let text = project.lockfile().expect("the lockfile");
    std::fs::remove_dir_all(project.path("packages/npm")).expect("empty the cache");
    text
}

/// `aged` 1.0.0's tarball as the registry served it.
fn aged_tarball() -> Vec<u8> {
    crate::testing::npm_registry::tarball(&Release::commonjs(
        "aged",
        "1.0.0",
        Some(OLD),
        "'aged 1.0.0'",
    ))
}

// atomic runtimes install puts what the lockfile pins in the package cache
// from the registry, and leaves the lockfile byte for byte as it was.
#[test]
fn install_fills_the_cache_from_the_registry_and_keeps_the_lockfile() {
    let registry = aged_registry();
    let project = Project::new("install");
    let text = locked_then_uncached(&project, &registry);
    let installed = lock(&project.install(&registry, None)).expect("installs");
    assert_eq!(installed.packages, ["aged@1.0.0"]);
    assert!(project.cached(&registry, "aged/1.0.0"));
    assert_eq!(project.lockfile().as_deref(), Some(text.as_str()));
}

// With no network, an archive of the tarballs, each checked against the
// lockfile's integrity, fills the cache, and the script then runs on it.
#[test]
fn install_from_an_archive_fetches_nothing_and_the_script_runs() {
    let registry = aged_registry();
    let project = Project::new("install-from");
    locked_then_uncached(&project, &registry);
    let archive = project.path("packages.tar.gz");
    std::fs::write(
        &archive,
        crate::testing::npm_registry::gzip(&crate::testing::npm_registry::tar(&[(
            "aged-1.0.0.tgz".to_owned(),
            aged_tarball(),
        )])),
    )
    .expect("archive");
    let fetched = registry.requests();
    let installed = lock(&project.install(&registry, Some(archive))).expect("installs");
    assert_eq!(installed.packages, ["aged@1.0.0"]);
    assert_eq!(
        registry.requests(),
        fetched,
        "the install fetched from the registry"
    );
    assert!(project.cached(&registry, "aged/1.0.0"));
    let finished = run(
        &project.declaration(&registry),
        b"",
        Duration::from_secs(60),
    )
    .expect("the script's child runs");
    assert_eq!(
        finished.code,
        0,
        "{}",
        String::from_utf8_lossy(&finished.stderr)
    );
    let answer: serde_json::Value = serde_json::from_slice(&finished.stdout).expect("JSON");
    assert_eq!(answer["out"], "aged 1.0.0");
}

#[test]
fn offline_install_shares_peer_tarballs_and_distinguishes_matching_basenames() {
    use crate::testing::npm_registry::{integrity, tar, tarball};
    let registry = FakeRegistry::start(BTreeMap::new());
    let project = Project::new("install-peer-variants");
    let plugin = Release::commonjs("team-tool", "1.0.0", Some(OLD), "'plugin'");
    let scoped = Release::commonjs("@team/tool", "1.0.0", Some(OLD), "'scoped'");
    let first = Release::commonjs("peer", "1.0.0", Some(OLD), "'first'");
    let second = Release::commonjs("peer", "2.0.0", Some(OLD), "'second'");
    let lockfile = serde_json::json!({
        "version": "5",
        "specifiers": {
            "npm:team-tool@1": "1.0.0_peer@1.0.0",
            "npm:team-tool@1.0.0": "1.0.0_peer@2.0.0",
            "npm:@team/tool@1": "1.0.0"
        },
        "npm": {
            "team-tool@1.0.0_peer@1.0.0": {"integrity": integrity(&plugin), "dependencies": ["peer@1.0.0"]},
            "team-tool@1.0.0_peer@2.0.0": {"integrity": integrity(&plugin), "dependencies": ["peer@2.0.0"]},
            "@team/tool@1.0.0": {"integrity": integrity(&scoped)},
            "peer@1.0.0": {"integrity": integrity(&first)},
            "peer@2.0.0": {"integrity": integrity(&second)}
        }
    });
    project.write("project/deno.lock", &lockfile.to_string());
    let archive = project.path("packages.tar");
    std::fs::write(
        &archive,
        tar(&[
            ("first/team-tool-1.0.0.tgz".into(), tarball(&plugin)),
            ("second/team-tool-1.0.0.tgz".into(), tarball(&scoped)),
            ("peer-1.0.0.tgz".into(), tarball(&first)),
            ("peer-2.0.0.tgz".into(), tarball(&second)),
        ]),
    )
    .expect("archive");
    let installed = lock(&project.install(&registry, Some(archive))).expect("offline install");
    assert_eq!(
        installed.packages,
        [
            "@team/tool@1.0.0",
            "peer@1.0.0",
            "peer@2.0.0",
            "team-tool@1.0.0"
        ]
    );
    assert_eq!(registry.requests(), 0);
    for name in [
        "@team/tool/1.0.0",
        "team-tool/1.0.0",
        "peer/1.0.0",
        "peer/2.0.0",
    ] {
        assert!(project.cached(&registry, name), "{name}");
    }
}

// An archive whose copy of a package differs from the lockfile's integrity,
// or that lacks a package, installs nothing.
#[test]
fn an_archive_that_differs_from_the_lockfile_installs_nothing() {
    let registry = aged_registry();
    let project = Project::new("install-altered");
    locked_then_uncached(&project, &registry);
    let altered = crate::testing::npm_registry::tarball(&Release::commonjs(
        "aged",
        "1.0.0",
        Some(OLD),
        "'altered'",
    ));
    let archive = project.path("altered.tar");
    std::fs::write(
        &archive,
        crate::testing::npm_registry::tar(&[("aged-1.0.0.tgz".to_owned(), altered)]),
    )
    .expect("archive");
    let error = lock(&project.install(&registry, Some(archive))).expect_err("refused");
    assert_eq!(
        error,
        "atomic: the archive's aged-1.0.0.tgz does not match the lockfile's integrity for npm:aged@1.0.0, so nothing was installed"
    );
    assert!(!project.cached(&registry, "aged/1.0.0"));
    let empty = project.path("empty.tar");
    std::fs::write(&empty, crate::testing::npm_registry::tar(&[])).expect("archive");
    let error = lock(&project.install(&registry, Some(empty))).expect_err("refused");
    assert_eq!(
        error,
        "atomic: the archive has no aged-1.0.0.tgz for npm:aged@1.0.0, so nothing was installed"
    );
    assert!(!project.cached(&registry, "aged/1.0.0"));
}

// A locked package missing from the cache fails the run, which fetches
// nothing and names how to install it, with --from for a machine with no
// network.
#[test]
fn a_run_missing_a_locked_package_names_atomic_runtimes_install() {
    let registry = aged_registry();
    let project = Project::new("install-hint");
    locked_then_uncached(&project, &registry);
    let fetched = registry.requests();
    let finished = run(
        &project.declaration(&registry),
        b"",
        Duration::from_secs(60),
    )
    .expect("the script's child runs");
    assert_ne!(finished.code, 0);
    let stderr = String::from_utf8_lossy(&finished.stderr);
    assert!(
        stderr.contains("a run fetches nothing, so put them in the package cache with `atomic runtimes install`, or on a machine with no network `atomic runtimes install --from <archive>`"),
        "{stderr}"
    );
    assert_eq!(registry.requests(), fetched);
}

// Only a sha512 integrity can be checked against an archive's copy; a
// lockfile that gives another refuses the install from the archive.
#[test]
fn an_archive_install_needs_the_lockfiles_sha512_integrity() {
    let registry = aged_registry();
    let project = Project::new("install-sha1");
    let text = locked_then_uncached(&project, &registry);
    let lockfile: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    let sha512 = lockfile["npm"]["aged@1.0.0"]["integrity"]
        .as_str()
        .expect("an integrity")
        .to_owned();
    let hash = sha512.strip_prefix("sha512-").expect("sha512");
    project.write(
        "project/deno.lock",
        &text.replace(&sha512, &format!("sha1-{hash}")),
    );
    let archive = project.path("packages.tar");
    std::fs::write(
        &archive,
        crate::testing::npm_registry::tar(&[("aged-1.0.0.tgz".to_owned(), aged_tarball())]),
    )
    .expect("archive");
    let error = lock(&project.install(&registry, Some(archive))).expect_err("refused");
    assert_eq!(
        error,
        "atomic: npm:aged@1.0.0 has no sha512 integrity to check its tarball against"
    );
    assert!(!project.cached(&registry, "aged/1.0.0"));
}

// A lockfile pin edited in by hand to a release newer than the minimum age
// is refused by an install from the registry, with nothing cached.
#[test]
fn install_refuses_a_pin_younger_than_the_minimum_age() {
    let registry = aged_registry();
    let project = Project::new("install-young");
    let young = Release::commonjs("aged", "1.1.0", None, "'aged 1.1.0'");
    project.write(
        "project/deno.lock",
        &format!(
            r#"{{"version": "5", "specifiers": {{"npm:aged@1": "1.1.0"}}, "npm": {{"aged@1.1.0": {{"integrity": "{}"}}}}}}"#,
            crate::testing::npm_registry::integrity(&young)
        ),
    );
    let error = lock(&project.install(&registry, None)).expect_err("refused");
    assert!(
        error.starts_with("atomic: npm:aged@1.1.0 was published at ")
            && error.ends_with(", so it is newer than runtime.deno.minimum_dependency_age allows"),
        "{error}"
    );
    assert!(!project.cached(&registry, "aged/1.1.0"));
}

// A lockfile pin outside allow_packages is refused by both kinds of
// install, with nothing cached.
#[test]
fn install_refuses_a_pin_outside_allow_packages() {
    let registry = aged_registry();
    let project = Project::new("install-unallowed");
    locked_then_uncached(&project, &registry);
    let archive = project.path("packages.tar");
    std::fs::write(
        &archive,
        crate::testing::npm_registry::tar(&[("aged-1.0.0.tgz".to_owned(), aged_tarball())]),
    )
    .expect("archive");
    for from in [None, Some(archive)] {
        let mut request = project.install(&registry, from);
        request.allow_packages = Some(vec!["npm:zod".into()]);
        let error = lock(&request).expect_err("refused");
        assert_eq!(
            error,
            "atomic: the lockfile pins npm:aged, which the manifest's runtime.deno.allow_packages does not allow"
        );
        assert!(!project.cached(&registry, "aged/1.0.0"));
    }
}
