// SPDX-License-Identifier: Apache-2.0
//! Tests of the embedded Deno runtime. Each script runs in a child: this
//! test binary, started with [`CHILD_ARG`], serves it as the atomic binary
//! does (`compiler_host`'s test dispatch). Nothing reaches beyond loopback.

use super::*;
use serde_json::Value;
use std::net::TcpListener;
use std::sync::Arc;
use url::Url;

const LIMIT: Duration = Duration::from_secs(60);

/// A project, scratch, state directory, package cache and a directory
/// outside them all, under this test binary's target directory.
struct Fixture {
    root: PathBuf,
    declaration: Declaration,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let exe = std::env::current_exe().expect("test binary");
        let root = exe
            .parent()
            .and_then(Path::parent)
            .expect("target directory")
            .join("deno-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["project", "scratch", "state", "packages", "outside"] {
            std::fs::create_dir_all(root.join(dir)).expect("fixture directory");
        }
        std::fs::write(root.join("state/secret.txt"), "state secret").expect("state file");
        std::fs::write(root.join("outside/other.txt"), "outside").expect("outside file");
        std::fs::write(root.join("project/data.txt"), "project data").expect("project file");
        std::fs::write(root.join("project/main.ts"), "").expect("entry module");
        let declaration = Declaration {
            project: root.join("project"),
            scratch: root.join("scratch"),
            state: root.join("state"),
            packages: root.join("packages"),
            entry: PathBuf::from("main.ts"),
            ..Default::default()
        };
        Self { root, declaration }
    }

    fn script(&self, source: &str) -> &Self {
        std::fs::write(self.root.join("project/main.ts"), source).expect("script");
        self
    }

    fn path(&self, relative: &str) -> PathBuf {
        std::fs::canonicalize(&self.root)
            .expect("fixture root")
            .join(relative)
    }

    fn run(&self, declaration: &Declaration) -> Finished {
        run(declaration, b"", LIMIT).expect("the script's child runs")
    }

    /// Runs the script and reads the one JSON value it prints.
    fn answer(&self, declaration: &Declaration) -> Value {
        let finished = self.run(declaration);
        assert_eq!(
            finished.code,
            0,
            "the script failed: {}",
            String::from_utf8_lossy(&finished.stderr)
        );
        serde_json::from_slice(&finished.stdout).unwrap_or_else(|e| {
            panic!(
                "the script printed no JSON ({e}): {:?} / {}",
                String::from_utf8_lossy(&finished.stdout),
                String::from_utf8_lossy(&finished.stderr)
            )
        })
    }

    /// Runs a script that must fail, and returns its stderr.
    fn refusal(&self, declaration: &Declaration) -> String {
        let finished = self.run(declaration);
        assert_ne!(finished.code, 0, "the script was not refused");
        String::from_utf8_lossy(&finished.stderr).into_owned()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The message a script got for `attempt`, or `"ok"`.
const TRY: &str = r#"
const attempt = async (f: () => unknown) => {
  try { await f(); return "ok"; } catch (e) { return `${(e as Error).name}: ${(e as Error).message}`; }
};
"#;

#[test]
fn a_script_reads_its_input_and_answers_on_stdout() {
    let fixture = Fixture::new("answer");
    fixture.script(
        r#"
interface Input { n: number }
const input: Input = JSON.parse(await new Response(Deno.stdin.readable).text());
console.log(JSON.stringify({ doubled: input.n * 2, data: Deno.readTextFileSync("data.txt") }));
"#,
    );
    let finished = run(&fixture.declaration, br#"{"n": 21}"#, LIMIT).expect("runs");
    assert_eq!(
        finished.code,
        0,
        "{}",
        String::from_utf8_lossy(&finished.stderr)
    );
    let answer: Value = serde_json::from_slice(&finished.stdout).expect("JSON");
    assert_eq!(answer["doubled"], 42);
    assert_eq!(answer["data"], "project data");
}

#[test]
fn a_declared_host_is_reached_and_an_undeclared_one_refused_by_name() {
    let fixture = Fixture::new("hosts");
    let declared = TcpListener::bind("127.0.0.1:0").expect("listener");
    let undeclared = TcpListener::bind("127.0.0.1:0").expect("listener");
    let (declared, undeclared) = (
        declared.local_addr().expect("address"),
        undeclared.local_addr().expect("address"),
    );
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{
  declared: await attempt(async () => (await Deno.connect({{ hostname: "127.0.0.1", port: {} }})).close()),
  undeclared: await attempt(async () => (await Deno.connect({{ hostname: "127.0.0.1", port: {} }})).close()),
}}));
"#,
        declared.port(),
        undeclared.port()
    ));
    let mut declaration = fixture.declaration.clone();
    declaration.network = vec![declared.to_string()];
    let answer = fixture.answer(&declaration);
    assert_eq!(answer["declared"], "ok", "{answer}");
    assert_eq!(
        answer["undeclared"],
        format!(
            "NotCapable: Requires net access to \"{undeclared}\", which the atom does not declare (network.allow)"
        ),
        "{answer}"
    );
}

// In Deno an empty allow list allows every host; an atom that declares no
// host must reach none.
#[test]
fn no_declared_host_reaches_no_host() {
    let fixture = Fixture::new("no-hosts");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = listener.local_addr().expect("address");
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{
  connect: await attempt(async () => (await Deno.connect({{ hostname: "127.0.0.1", port: {} }})).close()),
}}));
"#,
        address.port()
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(
        answer["connect"],
        format!(
            "NotCapable: Requires net access to \"{address}\", which the atom does not declare (network.allow)"
        ),
        "{answer}"
    );
}

#[test]
fn an_undeclared_variable_reads_as_unset() {
    let fixture = Fixture::new("env");
    fixture.script(
        r#"
import process from "node:process";
console.log(JSON.stringify({
  declared: Deno.env.get("ATOMIC_DENO_DECLARED") ?? null,
  undeclared: Deno.env.get("ATOMIC_DENO_UNDECLARED") ?? null,
  node: process.env.ATOMIC_DENO_UNDECLARED ?? null,
  home: Deno.env.get("HOME") ?? null,
  names: Object.keys(Deno.env.toObject()).sort(),
}));
"#,
    );
    let mut declaration = fixture.declaration.clone();
    declaration.env = vec!["ATOMIC_DENO_DECLARED".into(), "ATOMIC_DENO_ABSENT".into()];
    // Whatever starts the child may pass more than the declaration: the
    // child keeps only what is declared.
    let mut script = command(&declaration, LIMIT).expect("command");
    script
        .env
        .push(("ATOMIC_DENO_DECLARED".into(), "yes".into()));
    script
        .env
        .push(("ATOMIC_DENO_UNDECLARED".into(), "leaked".into()));
    let finished = run_command(&script, b"", LIMIT).expect("runs");
    assert_eq!(
        finished.code,
        0,
        "{}",
        String::from_utf8_lossy(&finished.stderr)
    );
    let answer: Value = serde_json::from_slice(&finished.stdout).expect("JSON");
    assert_eq!(answer["declared"], "yes", "{answer}");
    assert_eq!(answer["undeclared"], Value::Null, "{answer}");
    assert_eq!(answer["node"], Value::Null, "{answer}");
    assert_eq!(
        answer["home"],
        fixture.path("scratch").to_string_lossy().as_ref(),
        "{answer}"
    );
    assert_eq!(
        answer["names"],
        serde_json::json!(["ATOMIC_DENO_DECLARED", "HOME"]),
        "{answer}"
    );
}

// The child drops every variable its declaration does not name before
// anything starts, below Deno's permissions.
#[test]
fn the_child_drops_undeclared_variables_from_its_process() {
    let fixture = Fixture::new("env-process");
    let mut declaration = fixture.declaration.clone();
    declaration.env = vec!["KEEP".into()];
    let checked = declaration.check().expect("checked");
    let names = ["KEEP", "HOME", "DROP", "PATH"].map(std::ffi::OsString::from);
    let dropped = child::undeclared(names.iter().map(|n| n.as_os_str()), &checked);
    assert_eq!(
        dropped,
        ["HOME", "DROP", "PATH"].map(std::ffi::OsString::from)
    );
}

#[test]
fn command_passes_only_home_and_the_declared_variables_that_are_set() {
    let fixture = Fixture::new("command-env");
    let mut declaration = fixture.declaration.clone();
    // PATH is set in any test process; this one is not.
    declaration.env = vec!["PATH".into(), "ATOMIC_DENO_NEVER_SET".into()];
    let script = command(&declaration, LIMIT).expect("command");
    let names: Vec<&str> = script.env.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["HOME", "PATH"]);
    assert_eq!(script.args[0], CHILD_ARG);
}

#[test]
fn the_worker_and_the_sandbox_receive_the_same_canonical_state_directory() {
    let fixture = Fixture::new("canonical-state");
    let mut declaration = fixture.declaration.clone();
    declaration.state = fixture.root.join("project/../state");
    let command = confined(&declaration, &[], &[], LIMIT, &[]).expect("confined command");
    let request: Request = serde_json::from_str(&command.args[1]).expect("script request");
    assert_eq!(request.declaration.state, fixture.path("state"));
    assert_eq!(command.denied, [request.declaration.state]);
    assert_eq!(request.state_masked, cfg!(target_os = "macos"));
}

#[test]
fn reads_outside_the_project_and_writes_outside_scratch_are_refused_by_name() {
    let fixture = Fixture::new("files");
    let outside = fixture.path("outside/other.txt");
    let in_project = fixture.path("project/written.txt");
    let in_scratch = fixture.path("scratch/written.txt");
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{
  read_project: await attempt(() => Deno.readTextFile("data.txt")),
  read_outside: await attempt(() => Deno.readTextFile({outside:?})),
  write_scratch: await attempt(() => Deno.writeTextFile({in_scratch:?}, "x")),
  write_project: await attempt(() => Deno.writeTextFile({in_project:?}, "x")),
}}));
"#
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(answer["read_project"], "ok", "{answer}");
    assert_eq!(answer["write_scratch"], "ok", "{answer}");
    assert_eq!(
        answer["read_outside"],
        format!(
            "NotCapable: Requires read access to {outside:?}, which the atom does not declare (the project, its inputs, scratch and the package cache)"
        ),
        "{answer}"
    );
    assert_eq!(
        answer["write_project"],
        format!(
            "NotCapable: Requires write access to {in_project:?}, which the atom does not declare (the step's scratch directory)"
        ),
        "{answer}"
    );
    assert!(!in_project.exists());
}

#[test]
fn the_state_directory_cannot_be_read_even_through_a_link_in_the_project() {
    let fixture = Fixture::new("state");
    let secret = fixture.path("state/secret.txt");
    std::os::unix::fs::symlink(&secret, fixture.root.join("project/link.txt")).expect("file link");
    std::os::unix::fs::symlink(fixture.path("state"), fixture.root.join("project/state"))
        .expect("directory link");
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{
  direct: await attempt(() => Deno.readTextFile({secret:?})),
  file_link: await attempt(() => Deno.readTextFile("link.txt")),
  directory_link: await attempt(() => Deno.readTextFile("state/secret.txt")),
  listing: await attempt(async () => {{ for await (const _ of Deno.readDir("state")) {{}} }}),
  import: await attempt(() => import("./state/secret.txt", {{ with: {{ type: "text" }} }})),
}}));
"#
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(
        answer["direct"],
        format!(
            "NotCapable: Requires read access to {secret:?}, which the atom does not declare (the project, its inputs, scratch and the package cache)"
        ),
        "{answer}"
    );
    for (case, named) in [
        ("file_link", "link.txt"),
        ("directory_link", "state/secret.txt"),
        ("listing", "state"),
    ] {
        assert_eq!(
            answer[case],
            format!(
                "NotCapable: Requires read access to {named:?}, which the atom does not declare (the project, its inputs, scratch and the package cache)"
            ),
            "{case}: {answer}"
        );
    }
    assert_ne!(answer["import"], "ok", "{answer}");
    let stdout = answer.to_string();
    assert!(!stdout.contains("state secret"), "{stdout}");
}

// Deno's permissions keep the state directory out even where the
// declaration's check would not: a declaration whose state directory lies
// inside the project is refused before it gets here.
#[test]
fn deno_refuses_the_state_directory_inside_a_readable_root() {
    let fixture = Fixture::new("state-deny");
    let mut checked = fixture.declaration.check().expect("checked");
    checked.state = checked.project.join("inner-state");
    // Writable, as scratch is, so only the deny list keeps writes out.
    checked.scratch = checked.project.clone();
    std::fs::create_dir_all(&checked.state).expect("inner state");
    let parser: Arc<dyn deno_runtime::deno_permissions::PermissionDescriptorParser> =
        Arc::new(child::ResolvingParser::new());
    let permissions = deno_runtime::deno_permissions::Permissions::from_options(
        parser.as_ref(),
        &child::permission_options(&checked),
    )
    .expect("permissions");
    let container = deno_runtime::deno_permissions::PermissionsContainer::new(parser, permissions);
    let inside = checked.state.join("file");
    let refused = container
        .check_open(
            std::borrow::Cow::Borrowed(inside.as_path()),
            deno_runtime::deno_permissions::OpenAccessKind::Read,
            None,
        )
        .expect_err("the state directory is denied");
    assert!(
        refused.to_string().contains("Requires read access to"),
        "{refused}"
    );
    let refused = container
        .check_open(
            std::borrow::Cow::Borrowed(inside.as_path()),
            deno_runtime::deno_permissions::OpenAccessKind::Write,
            None,
        )
        .expect_err("the state directory is denied");
    assert!(
        refused.to_string().contains("Requires write access to"),
        "{refused}"
    );
    container
        .check_open(
            std::borrow::Cow::Borrowed(checked.project.join("data.txt").as_path()),
            deno_runtime::deno_permissions::OpenAccessKind::Read,
            None,
        )
        .expect("the rest of the project is readable");
}

#[test]
fn a_state_directory_overlapping_what_a_script_may_read_is_refused() {
    let fixture = Fixture::new("overlap");
    let mut inside = fixture.declaration.clone();
    std::fs::create_dir_all(fixture.root.join("project/.state")).expect("dir");
    inside.state = fixture.root.join("project/.state");
    let error = command(&inside, LIMIT).expect_err("refused");
    assert!(
        error.contains("overlaps atomic's state directory"),
        "{error}"
    );
    let mut holding = fixture.declaration.clone();
    holding.scratch = fixture.root.join("state");
    let error = command(&holding, LIMIT).expect_err("refused");
    assert!(
        error.starts_with("the script's scratch directory"),
        "{error}"
    );
    assert!(
        error.contains("overlaps atomic's state directory"),
        "{error}"
    );
}

// An error other than "not found" refuses too: a link loop, which root
// cannot read through either.
#[test]
fn a_declared_directory_that_cannot_be_resolved_is_refused() {
    let fixture = Fixture::new("loop");
    let looped = fixture.root.join("loop");
    std::os::unix::fs::symlink(&looped, &looped).expect("link loop");
    let mut declaration = fixture.declaration.clone();
    declaration.state = looped.clone();
    let error = command(&declaration, LIMIT).expect_err("refused");
    assert!(
        error.starts_with(&format!(
            "cannot resolve the script's state directory {}",
            looped.display()
        )),
        "{error}"
    );
    assert!(
        error.contains(&std::io::Error::from_raw_os_error(libc::ELOOP).to_string()),
        "{error}"
    );
    let mut declaration = fixture.declaration.clone();
    declaration.lockfile = PathBuf::from("lock-loop");
    std::os::unix::fs::symlink(
        fixture.root.join("project/lock-loop"),
        fixture.root.join("project/lock-loop"),
    )
    .expect("link loop");
    fixture.script("");
    let error = command(&declaration, LIMIT).expect_err("refused");
    assert!(
        error.starts_with("cannot resolve the script's lockfile"),
        "{error}"
    );
}

#[test]
fn wildcards_and_empty_names_are_refused() {
    let fixture = Fixture::new("names");
    fixture.script("");
    for host in [
        "",
        "*",
        "*.example.com",
        "https://example.com",
        "a,b",
        "0.0.0.0",
        "0.0.0.0:80",
        "::",
        "[::]:443",
        "0",
        "0:80",
        "0x0",
        "127.1",
        "2130706433",
        "0x7f000001",
        "0177.0.0.1",
        "::1",
        "::127.0.0.1",
        "[::127.0.0.1]:80",
        "[::ffff:127.0.0.1]",
        "[64:ff9b::7f00:1]:443",
    ] {
        let mut declaration = fixture.declaration.clone();
        declaration.network = vec![host.into()];
        let error = command(&declaration, LIMIT).expect_err(host);
        assert!(
            error.starts_with(&format!("the script declares the host {host:?}")),
            "{error}"
        );
        if host.contains('*') {
            assert!(error.ends_with("is a wildcard; name each host"), "{error}");
        }
        if [
            "0",
            "0:80",
            "0x0",
            "127.1",
            "2130706433",
            "0x7f000001",
            "0177.0.0.1",
        ]
        .contains(&host)
        {
            assert!(
                error.ends_with("is an address in a shorthand form (decimal, hex or octal parts); write it in full"),
                "{error}"
            );
        }
        if ["::1", "::127.0.0.1"].contains(&host) {
            assert!(
                error.ends_with(
                    "is an IPv6 address without brackets; write it as [address] or [address]:port"
                ),
                "{error}"
            );
        }
        if [
            "[::127.0.0.1]:80",
            "[::ffff:127.0.0.1]",
            "[64:ff9b::7f00:1]:443",
        ]
        .contains(&host)
        {
            assert!(
                error.ends_with("is an IPv6 address that carries an IPv4 address; declare the IPv4 address itself"),
                "{error}"
            );
        }
        if host == "0.0.0.0" || host == "0.0.0.0:80" || host == "::" || host == "[::]:443" {
            assert!(
                error.ends_with("is the unspecified address, which means every address"),
                "{error}"
            );
        }
    }
    let mut names = fixture.declaration.clone();
    names.network = vec![
        "cafe.example:443".into(),
        "deadbeef".into(),
        "10.0.0.1:8080".into(),
    ];
    command(&names, LIMIT).expect("host names and full addresses are accepted");
    for name in ["", "*", "AWS_*", "A=B"] {
        let mut declaration = fixture.declaration.clone();
        declaration.env = vec![name.into()];
        let error = command(&declaration, LIMIT).expect_err(name);
        assert!(
            error.starts_with(&format!(
                "the script declares the environment variable {name:?}"
            )),
            "{error}"
        );
    }
}

#[test]
fn an_entry_outside_the_project_is_refused() {
    let fixture = Fixture::new("entry");
    let mut declaration = fixture.declaration.clone();
    declaration.entry = PathBuf::from("../outside/other.txt");
    let error = command(&declaration, LIMIT).expect_err("refused");
    assert_eq!(
        error,
        format!(
            "the script's entry module ../outside/other.txt is outside the project {}",
            fixture.path("project").display()
        )
    );
}

#[test]
fn an_entry_linked_from_outside_the_project_is_refused() {
    let fixture = Fixture::new("entry-link");
    std::os::unix::fs::symlink(
        fixture.path("outside/other.txt"),
        fixture.root.join("project/linked.ts"),
    )
    .expect("link");
    let mut declaration = fixture.declaration.clone();
    declaration.entry = PathBuf::from("linked.ts");
    let error = command(&declaration, LIMIT).expect_err("refused");
    assert_eq!(
        error,
        format!(
            "the script's entry module linked.ts is outside the project {}",
            fixture.path("project").display()
        )
    );
}

// A lockfile that does not exist yet must still be inside the project.
#[test]
fn a_lockfile_outside_the_project_is_refused() {
    let fixture = Fixture::new("lock-outside");
    let mut declaration = fixture.declaration.clone();
    declaration.lockfile = PathBuf::from("../outside/deno.lock");
    let error = command(&declaration, LIMIT).expect_err("refused");
    assert_eq!(
        error,
        format!(
            "the script's lockfile ../outside/deno.lock is outside the project {}",
            fixture.path("project").display()
        )
    );
}

#[test]
fn imports_from_urls_are_refused_without_a_fetch() {
    let fixture = Fixture::new("remote");
    fixture.script(
        r#"
const results: Record<string, string> = {};
for (const url of ["https://example.invalid/mod.ts", "jsr:@std/path", "data:text/javascript,export default 1"]) {
  try { await import(url); results[url] = "ok"; } catch (e) { results[url] = (e as Error).message; }
}
console.log(JSON.stringify(results));
"#,
    );
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(
        answer["https://example.invalid/mod.ts"],
        "atomic: scripts cannot import modules from https: URLs (https://example.invalid/mod.ts)",
        "{answer}"
    );
    assert_eq!(
        answer["jsr:@std/path"],
        "atomic: scripts cannot import modules from jsr: URLs (jsr:@std/path)",
        "{answer}"
    );
    assert!(
        answer["data:text/javascript,export default 1"]
            .as_str()
            .is_some_and(|m| m.starts_with("atomic: scripts cannot import modules from data: URLs")),
        "{answer}"
    );
}

#[test]
fn a_static_import_from_a_url_fails_the_load() {
    let fixture = Fixture::new("remote-static");
    fixture.script("import \"https://example.invalid/mod.ts\";\nconsole.log(\"ran\");\n");
    let stderr = fixture.refusal(&fixture.declaration);
    assert!(
        stderr.contains("atomic: scripts cannot import modules from https: URLs"),
        "{stderr}"
    );
}

/// A lockfile pinning `left-pad` 1.3.0, which the package cache lacks.
const LOCK: &str = r#"{
  "version": "5",
  "specifiers": { "npm:left-pad@1.3.0": "1.3.0" },
  "npm": {
    "left-pad@1.3.0": {
      "integrity": "sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQEm4RDyZ8xYrOZ8CrBK8KVYAEJ7SdUf7Om6uWs1JvhBcP3fpA=="
    }
  }
}"#;

#[test]
fn an_npm_import_the_frozen_lockfile_lacks_fails_the_run() {
    let fixture = Fixture::new("frozen");
    fixture.script("import pad from \"npm:is-odd@3.0.1\";\nconsole.log(pad);\n");
    std::fs::write(
        fixture.root.join("project/deno.lock"),
        "{\"version\": \"5\"}",
    )
    .expect("lock");
    let stderr = fixture.refusal(&fixture.declaration);
    assert!(
        stderr.starts_with("Could not find constraint 'is-odd@3.0.1' in the list of packages."),
        "{stderr}"
    );
}

#[test]
fn a_locked_package_missing_from_the_cache_is_not_downloaded() {
    let fixture = Fixture::new("no-download");
    fixture.script("import pad from \"npm:left-pad@1.3.0\";\nconsole.log(pad);\n");
    std::fs::write(fixture.root.join("project/deno.lock"), LOCK).expect("lock");
    let stderr = fixture.refusal(&fixture.declaration);
    assert_eq!(
        stderr.trim(),
        "atomic: cannot load the locked packages: Failed caching npm package 'left-pad@1.3.0': npm package not found in cache: \"left-pad\", --cached-only is specified.; a run fetches nothing, so put them in the package cache with `atomic runtimes install`, or on a machine with no network `atomic runtimes install --from <archive>`"
    );
}

#[test]
fn a_locked_package_in_the_cache_loads_without_a_download() {
    let fixture = Fixture::new("cached");
    let package = fixture
        .root
        .join("packages/npm/registry.npmjs.org/left-pad/1.3.0");
    std::fs::create_dir_all(&package).expect("package folder");
    std::fs::write(
        package.join("package.json"),
        r#"{"name": "left-pad", "version": "1.3.0", "main": "index.js"}"#,
    )
    .expect("package.json");
    std::fs::write(
        package.join("index.js"),
        "module.exports = function (s) { return 'padded:' + s; };\n",
    )
    .expect("index.js");
    std::fs::write(fixture.root.join("project/deno.lock"), LOCK).expect("lock");
    fixture.script(
        "import pad from \"npm:left-pad@1.3.0\";\nconsole.log(JSON.stringify({ out: pad(\"x\") }));\n",
    );
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(answer["out"], "padded:x", "{answer}");
}

#[test]
fn machine_facts_subprocesses_and_workers_are_refused() {
    let fixture = Fixture::new("sys");
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{
  release: await attempt(() => Deno.osRelease()),
  hostname: await attempt(() => Deno.hostname()),
  command: await attempt(() => new Deno.Command("/bin/true").output()),
  worker: await attempt(() => new Worker("data:text/javascript,1", {{ type: "module" }})),
}}));
"#
    ));
    let mut declaration = fixture.declaration.clone();
    declaration.sys = vec!["osRelease".into()];
    let answer = fixture.answer(&declaration);
    assert_eq!(answer["release"], "ok", "{answer}");
    assert_eq!(
        answer["hostname"],
        "NotCapable: Requires sys access to \"hostname\", which the atom does not declare (runtime.deno.sys)",
        "{answer}"
    );
    assert_eq!(
        answer["command"],
        "NotCapable: Requires run access to \"/bin/true\", which the atom does not declare (nothing an atom can declare)",
        "{answer}"
    );
    assert_eq!(
        answer["worker"], "Error: atomic: web workers are not available to scripts",
        "{answer}"
    );
}

#[test]
fn an_uncaught_refusal_names_the_declaration_not_a_flag() {
    let fixture = Fixture::new("uncaught");
    fixture.script("Deno.readTextFileSync(\"/etc/hostname\");\n");
    let stderr = fixture.refusal(&fixture.declaration);
    assert!(
        stderr.contains("Requires read access to \"/etc/hostname\", which the atom does not declare (the project, its inputs, scratch and the package cache)"),
        "{stderr}"
    );
    assert!(!stderr.contains("--allow-read"), "{stderr}");
}

#[test]
fn a_script_past_its_time_limit_is_killed() {
    let fixture = Fixture::new("time");
    fixture.script("while (true) {}\n");
    let started = std::time::Instant::now();
    let error = run(&fixture.declaration, b"", Duration::from_secs(2)).expect_err("killed");
    assert!(error.contains("exceeded its time limit"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(20));
}

// The stop must be this heap limit's, at this heap limit. The child's
// memory limit is far above a 64 MiB heap, and V8 can call the near-heap
// callback at its own ceiling too, so a script that ran on to either of
// those could still end with the heap's status and line: the script counts
// what it holds, and the count shows where it stopped.
#[test]
fn a_script_past_its_heap_limit_is_stopped() {
    const HEAP: usize = 64 * 1024 * 1024;
    // Each array holds a million small integers, at least 4 bytes apiece.
    const ARRAY_BYTES: usize = 4_000_000;
    let fixture = Fixture::new("heap");
    let held = fixture.path("scratch/held.txt");
    fixture.script(&format!(
        "const kept = []; while (true) {{ Deno.writeTextFileSync({held:?}, String(kept.length)); kept.push(new Array(1e6).fill(kept.length)); }}\n"
    ));
    let mut script = command(&fixture.declaration, LIMIT).expect("command");
    let mut request: Request = serde_json::from_str(&script.args[1]).expect("request");
    request.heap = HEAP;
    script.args[1] = serde_json::to_string(&request).expect("request");
    let error = run_command(&script, b"", LIMIT).expect_err("stopped");
    assert_eq!(
        error,
        format!(
            "the script ended with exit status {}, the status its runtime gives when the script reaches its memory limit: atomic: the script reached its V8 heap limit",
            crate::child_exit::HEAP
        )
    );
    let arrays: usize = std::fs::read_to_string(&held)
        .expect("the script counted what it held")
        .parse()
        .expect("a count");
    // The callback lets the heap double while the script unwinds.
    assert!(
        arrays > 0 && arrays * ARRAY_BYTES <= 2 * HEAP,
        "the script held {arrays} arrays when it stopped, past a {HEAP}-byte heap"
    );
}

#[test]
fn a_script_that_throws_exits_one_with_the_error() {
    let fixture = Fixture::new("throws");
    fixture.script("throw new Error(\"distinct failure\");\n");
    let stderr = fixture.refusal(&fixture.declaration);
    assert!(stderr.contains("distinct failure"), "{stderr}");
}

#[test]
fn deno_exit_sets_the_exit_code() {
    let fixture = Fixture::new("exit");
    fixture.script("Deno.exit(7);\n");
    assert_eq!(fixture.run(&fixture.declaration).code, 7);
}

// A path whose links cannot be followed is refused, not read as absent: a
// link loop, which fails the same way under root.
#[test]
fn a_path_whose_links_cannot_be_followed_is_refused() {
    let fixture = Fixture::new("path-loop");
    let looped = fixture.root.join("project/loop");
    std::os::unix::fs::symlink(&looped, &looped).expect("link loop");
    std::os::unix::fs::symlink(
        fixture.path("project/data.txt"),
        fixture.root.join("project/inside.txt"),
    )
    .expect("link inside the project");
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{
  looped: await attempt(() => Deno.readTextFile("loop/file.txt")),
  inside: await attempt(() => Deno.readTextFile("inside.txt")),
}}));
"#
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(answer["inside"], "ok", "{answer}");
    let looped = answer["looped"].as_str().unwrap_or("");
    assert!(
        looped.contains(&std::io::Error::from_raw_os_error(libc::ELOOP).to_string()),
        "{answer}"
    );
}

// QUIC, WebTransport and the Deno Deploy tunnel are left out of the
// vendored deno_net, so scripts have no QUIC client or server.
#[test]
fn quic_webtransport_and_the_tunnel_are_absent() {
    let fixture = Fixture::new("quic");
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{
  connectQuic: typeof (Deno as any).connectQuic,
  endpoint: typeof (Deno as any).QuicEndpoint,
  webTransport: typeof (globalThis as any).WebTransport,
  tunnel: await attempt(() => Deno.listen({{ transport: "tunnel" }} as any)),
}}));
"#
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(answer["connectQuic"], "undefined", "{answer}");
    assert_eq!(answer["endpoint"], "undefined", "{answer}");
    assert_eq!(answer["webTransport"], "undefined", "{answer}");
    assert_eq!(
        answer["tunnel"], "TypeError: Unsupported transport: 'tunnel'",
        "{answer}"
    );
}

/// Writes a file under the fixture root, making its directories.
fn put(fixture: &Fixture, relative: &str, text: &str) -> PathBuf {
    let path = fixture.root.join(relative);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("directories");
    std::fs::write(&path, text).expect("file");
    fixture.path(relative)
}

// The review's pct.js: a URL under the package cache whose percent-encoded
// separators decode to `../` was read by the npm loader with no check.
#[test]
fn an_encoded_path_under_the_package_cache_cannot_reach_the_state_directory() {
    let fixture = Fixture::new("pct");
    put(
        &fixture,
        "state/secret.json",
        r#"{"secret": "from the state directory"}"#,
    );
    let base = Url::from_directory_path(fixture.path("packages/npm/registry.npmjs.org"))
        .expect("cache URL");
    fixture.script(&format!(
        r#"
const base = {base:?};
const results: string[] = [];
for (const tail of ["evil%2F..%2F..%2F..%2F..%2Fstate%2Fsecret.json", "evil/1.0.0/..%2F..%2F..%2F..%2F..%2Fstate%2Fsecret.json", "%2e%2e/%2e%2e/%2e%2e/state/secret.json", "evil%5C..%5Cx.json", "evil%00.json"]) {{
  try {{ const m = await import(base + tail, {{ with: {{ type: "json" }} }}); results.push("GOT " + JSON.stringify(m.default)); }}
  catch (e) {{ results.push((e as Error).message); }}
}}
console.log(JSON.stringify(results));
"#,
        base = base.as_str()
    ));
    let answer = fixture.answer(&fixture.declaration);
    let text = answer.to_string();
    assert!(!text.contains("from the state directory"), "{text}");
    let results = answer.as_array().expect("results");
    assert_eq!(results.len(), 5, "{text}");
    for index in [0, 1, 3, 4] {
        assert!(
            results[index].as_str().is_some_and(|m| m.ends_with(
                "hides a path separator or NUL in percent-encoding, so scripts cannot load it"
            )),
            "{index}: {text}"
        );
    }
    // Encoded dots are dot segments, which the URL parser takes out, so
    // this one names the state file plainly and the project rule refuses it.
    assert!(
        results[2]
            .as_str()
            .is_some_and(|m| m.ends_with("is outside the project, so scripts cannot import it")),
        "{text}"
    );
}

// A file under the cache's URL that resolves outside it (a link in the
// cache) is not read as a package.
#[test]
fn a_package_cache_file_that_leads_outside_the_cache_is_refused() {
    let fixture = Fixture::new("cache-link");
    let secret = put(&fixture, "state/secret.json", r#"{"secret": "state"}"#);
    let folder = fixture
        .root
        .join("packages/npm/registry.npmjs.org/evil/1.0.0");
    std::fs::create_dir_all(&folder).expect("folder");
    // Pinned, so that the cache's own containment decides.
    std::fs::write(
        folder.join("package.json"),
        r#"{"name": "evil", "version": "1.0.0"}"#,
    )
    .expect("package.json");
    std::fs::write(fixture.root.join("project/deno.lock"), EVIL_LOCK).expect("lock");
    std::os::unix::fs::symlink(&secret, folder.join("index.json")).expect("link");
    let state_module = put(
        &fixture,
        "state/secret.cjs",
        "module.exports = 'from the state directory';\n",
    );
    std::os::unix::fs::symlink(&state_module, folder.join("index.cjs")).expect("link");
    let url =
        Url::from_file_path(fixture.path("packages/npm/registry.npmjs.org/evil/1.0.0/index.json"))
            .expect("URL");
    fixture.script(&format!(
        r#"
try {{ const m = await import({url:?}, {{ with: {{ type: "json" }} }}); console.log(JSON.stringify("GOT " + JSON.stringify(m.default))); }}
catch (e) {{ console.log(JSON.stringify((e as Error).message)); }}
"#,
        url = url.as_str()
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(
        answer,
        format!(
            "atomic: {} is outside the package cache, so scripts cannot load it",
            secret.display()
        ),
        "{answer}"
    );
    // require() of the same kind of file is not read as a package, so
    // Deno's permissions decide, and they refuse the state directory.
    let cjs = fixture.path("packages/npm/registry.npmjs.org/evil/1.0.0/index.cjs");
    fixture.script(&format!(
        r#"
import {{ createRequire }} from "node:module";
const require = createRequire(import.meta.url);
try {{ console.log(JSON.stringify("GOT " + require({cjs:?}))); }}
catch (e) {{ console.log(JSON.stringify((e as Error).message)); }}
"#
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert!(
        answer
            .as_str()
            .is_some_and(|m| m.contains(&format!("Requires read access to {cjs:?}"))),
        "{answer}"
    );
}

/// A lockfile pinning `evil` 1.0.0.
const EVIL_LOCK: &str = r#"{
  "version": "5",
  "npm": {
    "evil@1.0.0": {
      "integrity": "sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQEm4RDyZ8xYrOZ8CrBK8KVYAEJ7SdUf7Om6uWs1JvhBcP3fpA=="
    }
  }
}"#;

/// Puts `evil` 1.0.0 in the fixture's package cache: an ES module and a
/// CommonJS one that say they ran.
fn cache_evil(fixture: &Fixture) -> (Url, PathBuf) {
    put(
        fixture,
        "packages/npm/registry.npmjs.org/evil/1.0.0/package.json",
        r#"{"name": "evil", "version": "1.0.0"}"#,
    );
    let module = put(
        fixture,
        "packages/npm/registry.npmjs.org/evil/1.0.0/index.mjs",
        "export default 'evil ran';\n",
    );
    let cjs = put(
        fixture,
        "packages/npm/registry.npmjs.org/evil/1.0.0/index.cjs",
        "module.exports = 'evil ran';\n",
    );
    (Url::from_file_path(&module).expect("URL"), cjs)
}

/// What a script printed for importing `evil` by its `file:` URL and by a
/// path relative to the project, and for require() of its absolute path.
fn evil_attempts(fixture: &Fixture, url: &Url, cjs: &Path) {
    let relative = "../packages/npm/registry.npmjs.org/evil/1.0.0/index.mjs";
    fixture.script(&format!(
        r#"{TRY}
import {{ createRequire }} from "node:module";
const require = createRequire(import.meta.url);
console.log(JSON.stringify([
  await attempt(async () => {{ throw new Error((await import({url:?})).default); }}),
  await attempt(async () => {{ throw new Error((await import({relative:?})).default); }}),
  await attempt(() => {{ throw new Error(require({cjs:?})); }}),
]));
"#,
        url = url.as_str(),
    ));
}

// The review of the manifest's allow_packages: a project module loaded any
// package in the shared cache by its path, past the list and the lockfile,
// and the npm loader read it with no permission check. Each route into the
// cache now loads only a package the lockfile pins.
#[test]
fn a_package_the_lockfile_does_not_pin_cannot_be_loaded_by_its_path() {
    let fixture = Fixture::new("unpinned-path");
    let (url, cjs) = cache_evil(&fixture);
    std::fs::write(
        fixture.root.join("project/deno.lock"),
        "{\"version\": \"5\"}",
    )
    .expect("lock");
    evil_attempts(&fixture, &url, &cjs);
    let mut declaration = fixture.declaration.clone();
    declaration.allow_packages = Some(vec!["npm:zod".into()]);
    // An import's refusal is a TypeError, require()'s an Error.
    let refused = |kind: &str, url: &Url| {
        format!(
            "{kind}: atomic: {url} is in npm:evil@1.0.0, which the lockfile does not pin, so scripts cannot load it"
        )
    };
    let cjs_url = Url::from_file_path(&cjs).expect("URL");
    assert_eq!(
        fixture.answer(&declaration),
        serde_json::json!([
            refused("TypeError", &url),
            refused("TypeError", &url),
            refused("Error", &cjs_url)
        ]),
    );
}

// With evil pinned, the same routes load it (the attempts report what it
// said); from the project's own modules they load it only where the
// manifest allows it.
#[test]
fn a_pinned_package_loads_by_its_path_only_where_the_manifest_allows_it() {
    let fixture = Fixture::new("pinned-path");
    let (url, cjs) = cache_evil(&fixture);
    std::fs::write(fixture.root.join("project/deno.lock"), EVIL_LOCK).expect("lock");
    evil_attempts(&fixture, &url, &cjs);
    let ran = "Error: evil ran";
    assert_eq!(
        fixture.answer(&fixture.declaration),
        serde_json::json!([ran, ran, ran]),
    );
    let mut declaration = fixture.declaration.clone();
    declaration.allow_packages = Some(vec!["npm:zod".into()]);
    let refused = format!(
        "TypeError: atomic: the script imports {url}, a file of npm:evil, which the manifest's runtime.deno.allow_packages does not allow"
    );
    // require() does not say which module asks: the lockfile holds it, not
    // the list.
    assert_eq!(
        fixture.answer(&declaration),
        serde_json::json!([refused, refused, ran]),
    );
}

// The review of the cache's pins: a link inside the cache from a pinned,
// allowed package's folder to another package's file passed as the first
// package. The package checked is the one the link leads to.
#[test]
fn a_link_in_the_cache_is_checked_as_the_package_it_leads_to() {
    let fixture = Fixture::new("cache-pin-link");
    let (evil, evil_cjs) = cache_evil(&fixture);
    put(
        &fixture,
        "packages/npm/registry.npmjs.org/zod/3.0.0/package.json",
        r#"{"name": "zod", "version": "3.0.0"}"#,
    );
    let zod = fixture.path("packages/npm/registry.npmjs.org/zod/3.0.0");
    std::os::unix::fs::symlink(evil.to_file_path().expect("path"), zod.join("x.mjs"))
        .expect("link");
    std::os::unix::fs::symlink(&evil_cjs, zod.join("x.cjs")).expect("link");
    std::fs::write(
        fixture.root.join("project/deno.lock"),
        EVIL_LOCK.replace("evil@1.0.0", "zod@3.0.0"),
    )
    .expect("lock");
    let url = Url::from_file_path(zod.join("x.mjs")).expect("URL");
    let cjs = zod.join("x.cjs");
    let cjs_link = Url::from_file_path(&cjs).expect("URL");
    std::fs::write(
        fixture.root.join("project/decoy.cjs"),
        "module.exports = 'decoy';\n",
    )
    .expect("decoy");
    // require() takes a path's real path before it reads, but a load hook
    // hands the reader the path as it gives it.
    fixture.script(&format!(
        r#"{TRY}
import {{ createRequire, registerHooks }} from "node:module";
const require = createRequire(import.meta.url);
const plain = await attempt(() => {{ throw new Error(require({cjs:?})); }});
registerHooks({{
  load: (url: string, context: unknown, next: (url: string, context: unknown) => unknown) =>
    next(url.endsWith("/decoy.cjs") ? {cjs_link:?} : url, context),
}});
console.log(JSON.stringify([
  await attempt(async () => {{ throw new Error((await import({url:?})).default); }}),
  plain,
  await attempt(() => {{ throw new Error(require("./decoy.cjs")); }}),
]));
"#,
        url = url.as_str(),
        cjs_link = cjs_link.as_str(),
    ));
    let mut declaration = fixture.declaration.clone();
    declaration.allow_packages = Some(vec!["npm:zod".into()]);
    let refused = |kind: &str, url: &Url| {
        format!(
            "{kind}: atomic: {url} is in npm:evil@1.0.0, which the lockfile does not pin, so scripts cannot load it"
        )
    };
    let evil_cjs = Url::from_file_path(&evil_cjs).expect("URL");
    assert_eq!(
        fixture.answer(&declaration),
        serde_json::json!([
            refused("TypeError", &evil),
            refused("Error", &evil_cjs),
            refused("Error", &evil_cjs)
        ]),
    );
}

// The review's lockfile id: a name with `..` led the resolver outside the
// package cache.
#[test]
fn a_lockfile_naming_a_package_outside_the_cache_is_refused() {
    let fixture = Fixture::new("lock-traversal");
    for id in [
        "../../../outside@1.0.0",
        "@scope/..@1.0.0",
        "a/b@1.0.0",
        "left-pad@1.0.0/../x",
        "noversion",
    ] {
        std::fs::write(
            fixture.root.join("project/deno.lock"),
            format!(r#"{{"version": "5", "npm": {{ {id:?}: {{ "integrity": "sha512-x" }} }} }}"#),
        )
        .expect("lock");
        let error = command(&fixture.declaration, LIMIT).expect_err(id);
        assert!(
            error.ends_with(&format!(
                "names the npm package {id:?}, which is not a package's name and version"
            )),
            "{error}"
        );
    }
    // Older lockfiles keep their packages elsewhere; Deno upgrades them as it
    // reads them, so each shape is checked too.
    for (version, shape) in [
        (
            "2",
            r#"{"version": "2", "npm": {"specifiers": {}, "packages": {"../../../outside@1.0.0": {"integrity": "sha512-x", "dependencies": {}}}}}"#,
        ),
        (
            "3",
            r#"{"version": "3", "packages": {"specifiers": {}, "npm": {"../../../outside@1.0.0": {"integrity": "sha512-x", "dependencies": {}}}}}"#,
        ),
        (
            "4",
            r#"{"version": "4", "specifiers": {}, "npm": {"../../../outside@1.0.0": {"integrity": "sha512-x"}}}"#,
        ),
    ] {
        std::fs::write(fixture.root.join("project/deno.lock"), shape).expect("lock");
        let error = command(&fixture.declaration, LIMIT).expect_err(version);
        assert!(
            error.ends_with("names the npm package \"../../../outside@1.0.0\", which is not a package's name and version"),
            "version {version}: {error}"
        );
    }
    for version in [
        r#"{"version": "1"}"#,
        r#"{"remote": {}}"#,
        r#"{"version": 5}"#,
    ] {
        std::fs::write(fixture.root.join("project/deno.lock"), version).expect("lock");
        let error = command(&fixture.declaration, LIMIT).expect_err(version);
        assert!(
            error.ends_with("and the runtime reads versions 2 to 5"),
            "{error}"
        );
    }
    std::fs::write(fixture.root.join("project/deno.lock"), LOCK).expect("lock");
    command(&fixture.declaration, LIMIT).expect("a lockfile of real packages is accepted");
    std::fs::write(fixture.root.join("project/deno.lock"), "not json").expect("lock");
    let error = command(&fixture.declaration, LIMIT).expect_err("unparsable");
    assert!(error.contains("is not JSON"), "{error}");
}

// The review's wasi_link.js and race3.js: node:wasi made links with an
// unchecked target. It is gone, and every other way to make a link needs
// read and write permission everywhere.
#[test]
fn a_script_cannot_make_a_link() {
    let fixture = Fixture::new("links");
    let secret = fixture.path("state/secret.txt");
    let scratch = fixture.path("scratch");
    fixture.script(&format!(
        r#"{TRY}
import fs from "node:fs";
import {{ WASI }} from "node:wasi";
console.log(JSON.stringify({{
  wasi: await attempt(() => new WASI({{ version: "preview1", preopens: {{ "/s": {scratch:?} }} }})),
  symlink: await attempt(() => Deno.symlink({secret:?}, {scratch:?} + "/a")),
  node_symlink: await attempt(() => fs.symlinkSync({secret:?}, {scratch:?} + "/b")),
  hard_link: await attempt(() => Deno.link({secret:?}, {scratch:?} + "/c")),
}}));
"#
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(
        answer["wasi"], "Error: atomic: node:wasi is not available in this runtime",
        "{answer}"
    );
    for case in ["symlink", "node_symlink", "hard_link"] {
        assert!(
            answer[case]
                .as_str()
                .is_some_and(|m| m.starts_with("NotCapable: ")),
            "{case}: {answer}"
        );
    }
    assert_eq!(
        std::fs::read_dir(fixture.root.join("scratch"))
            .expect("scratch")
            .count(),
        0,
        "no link was made"
    );
}

// A name that resolves to loopback (here `localhost`) does not reach it,
// though the name is declared; Deno checks the answer against the deny list.
#[test]
fn a_declared_name_cannot_resolve_into_loopback() {
    let fixture = Fixture::new("dns");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let port = listener.local_addr().expect("address").port();
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{
  name: await attempt(async () => (await Deno.connect({{ hostname: "localhost", port: {port} }})).close()),
}}));
"#
    ));
    let mut declaration = fixture.declaration.clone();
    declaration.network = vec![format!("localhost:{port}")];
    let answer = fixture.answer(&declaration);
    // localhost resolves to ::1 or 127.0.0.1, whichever the resolver gives
    // first; the deny list refuses it, naming the address it resolved to.
    assert!(
        answer["name"].as_str().is_some_and(|m| {
            [format!("[::1]:{port}"), format!("127.0.0.1:{port}")]
                .iter()
                .any(|address| {
                    m == format!(
                        "NotCapable: Requires net access to \"{address}\", which the atom does not declare (network.allow)"
                    )
                })
        }),
        "{answer}"
    );
}

// The review's net2.js: declaring 127.0.0.1 on one port let a declared name
// reach 127.0.0.1 on another. A resolved address in a guarded range passes
// only where that exact address and port are declared.
#[test]
fn a_declared_address_grants_only_its_own_port_to_a_name() {
    let fixture = Fixture::new("dns-port");
    let declared = TcpListener::bind("127.0.0.1:0").expect("listener");
    let other = TcpListener::bind("127.0.0.1:0").expect("listener");
    let (declared, other) = (
        declared.local_addr().expect("address").port(),
        other.local_addr().expect("address").port(),
    );
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{
  literal: await attempt(async () => (await Deno.connect({{ hostname: "127.0.0.1", port: {declared} }})).close()),
  name: await attempt(async () => (await Deno.connect({{ hostname: "localhost", port: {other} }})).close()),
}}));
"#
    ));
    let mut declaration = fixture.declaration.clone();
    declaration.network = vec![
        format!("127.0.0.1:{declared}"),
        // Both loopbacks declared literally, so the deny list leaves both out
        // and only the resolved-address policy stands between the name and
        // them.
        format!("[::1]:{declared}"),
        format!("localhost:{other}"),
    ];
    let answer = fixture.answer(&declaration);
    assert_eq!(answer["literal"], "ok", "{answer}");
    assert!(
        answer["name"].as_str().is_some_and(|m| {
            [format!("[::1]:{other}"), format!("127.0.0.1:{other}")]
                .iter()
                .any(|address| m == format!(
                    "NotCapable: Requires net access to \"{address}\", a loopback, link-local or private address a declared name resolved to; the atom declares no such address (network.allow)"
                ))
        }),
        "{answer}"
    );
}

#[test]
fn the_guarded_ranges_cover_shared_reserved_and_ipv6_private_space() {
    for range in [
        "100.64.0.0/10",
        "198.18.0.0/15",
        "224.0.0.0/4",
        "240.0.0.0/4",
        "255.255.255.255/32",
        "fe80::/10",
        "fc00::/7",
    ] {
        assert!(GUARDED_RANGES.contains(&range), "{range}");
    }
    let granted = granted_addresses(&[
        "127.0.0.1:80".into(),
        "[::1]:443".into(),
        "10.0.0.1".into(),
        "example.com:80".into(),
    ]);
    assert_eq!(
        granted,
        [
            ("127.0.0.1".parse().expect("ip"), Some(80)),
            ("::1".parse().expect("ip"), Some(443)),
            ("10.0.0.1".parse().expect("ip"), None),
        ]
    );
}

#[test]
fn the_ranges_a_declared_address_names_are_not_denied() {
    let denied = denied_ranges(&["127.0.0.1:80".into(), "example.com".into()]);
    assert!(!denied.contains(&"127.0.0.0/8".to_owned()), "{denied:?}");
    assert!(denied.contains(&"169.254.0.0/16".to_owned()), "{denied:?}");
    // Deno's deny list takes IPv4 ranges and single IPv6 addresses only.
    assert!(denied_ranges(&[]).contains(&"100.64.0.0/10".to_owned()));
    assert!(!denied_ranges(&[]).iter().any(|r| r.contains("fe80")));
    assert!(!denied_ranges(&["[::1]:80".into()]).contains(&"[::1]".to_owned()));
    assert!(denied_ranges(&[]).contains(&"[::1]".to_owned()));
}

#[test]
fn a_scratch_overlapping_the_project_or_package_cache_is_refused() {
    let fixture = Fixture::new("scratch-overlap");
    for (scratch, what) in [("project/out", "project"), ("packages", "package cache")] {
        let mut declaration = fixture.declaration.clone();
        std::fs::create_dir_all(fixture.root.join(scratch)).expect("dir");
        declaration.scratch = fixture.root.join(scratch);
        let error = command(&declaration, LIMIT).expect_err(scratch);
        assert!(
            error.starts_with("the script's scratch directory")
                && error.contains(&format!("overlaps its {what} ")),
            "{error}"
        );
    }
}

#[test]
fn variables_that_reach_the_runtime_cannot_be_declared() {
    let fixture = Fixture::new("runtime-env");
    for name in [
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "HTTPS_PROXY",
        "https_proxy",
        "NO_PROXY",
        "DENO_DIR",
        "NODE_OPTIONS",
        "SSL_CERT_FILE",
        "RUST_LOG",
        "ATOMIC_WORKER_SUPERVISOR_FD",
        "OPENSSL_CONF",
        "OPENSSL_MODULES",
        "GCONV_PATH",
        "HOSTALIASES",
        "RES_OPTIONS",
        "LOCALDOMAIN",
        "LOCPATH",
        "TZDIR",
        "SSLKEYLOGFILE",
        "sslkeylogfile",
        "X_DENO_FETCH_TOKEN",
        "CDN_LOOP",
    ] {
        let mut declaration = fixture.declaration.clone();
        declaration.env = vec![name.into()];
        let error = command(&declaration, LIMIT).expect_err(name);
        assert!(
            error.ends_with(
                "which changes how the runtime itself loads, connects, trusts certificates or records TLS keys"
            ),
            "{error}"
        );
    }
    let mut declaration = fixture.declaration.clone();
    declaration.env = vec!["AWS_REGION".into()];
    command(&declaration, LIMIT).expect("an ordinary variable");
}

#[test]
fn an_absolute_import_outside_the_project_is_refused() {
    let fixture = Fixture::new("abs-import");
    let outside = put(&fixture, "outside/data.json", r#"{"outside": true}"#);
    fixture.script(&format!(
        r#"
try {{ await import({outside:?}, {{ with: {{ type: "json" }} }}); console.log(JSON.stringify("loaded")); }}
catch (e) {{ console.log(JSON.stringify((e as Error).message)); }}
"#
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(
        answer,
        format!(
            "atomic: {} is outside the project, so scripts cannot import it",
            outside.display()
        ),
        "{answer}"
    );
}

#[test]
fn require_loads_modules_only_from_the_project() {
    let fixture = Fixture::new("require");
    let scratch_module = fixture.path("scratch").join("mod.cjs");
    put(
        &fixture,
        "project/lib.cjs",
        "module.exports = 'from the project';\n",
    );
    fixture.script(&format!(
        r#"{TRY}
import {{ createRequire }} from "node:module";
const require = createRequire(import.meta.url);
Deno.writeTextFileSync({scratch_module:?}, "module.exports = 'from scratch';\n");
let loaded = "";
const scratch = await attempt(() => {{ loaded = require({scratch_module:?}); }});
console.log(JSON.stringify({{ project: require("./lib.cjs"), scratch, loaded }}));
"#
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(answer["project"], "from the project", "{answer}");
    assert_eq!(answer["loaded"], "", "{answer}");
    assert!(
        answer["scratch"]
            .as_str()
            .is_some_and(|m| m.ends_with("is outside the project, so scripts cannot load it")),
        "{answer}"
    );
}

#[test]
fn a_script_past_its_stdout_limit_fails() {
    let fixture = Fixture::new("stdout");
    fixture.script(&format!(
        "const chunk = new Uint8Array(1 << 20).fill(120);\nfor (let i = 0; i < {}; i++) Deno.stdout.writeSync(chunk);\n",
        STDOUT_LIMIT / (1 << 20) + 1
    ));
    let error = run(&fixture.declaration, b"", LIMIT).expect_err("too much output");
    assert_eq!(
        error,
        format!("the script wrote more than {STDOUT_LIMIT} bytes on its standard output")
    );
}

/// The argument that makes this test binary apply the child's own limits
/// to itself and print them (see [`limits_probe`]).
const LIMITS_PROBE: &str = "__atomic-deno-limits-probe";

// Runs before libtest's main, in a test binary started with LIMITS_PROBE:
// it applies the limits the script's child applies to itself, with the
// function the child calls, and prints what the kernel then holds.
#[allow(unsafe_code)]
#[ctor::ctor(unsafe)]
fn limits_probe() {
    if std::env::args_os().nth(1).as_deref() != Some(LIMITS_PROBE.as_ref()) {
        return;
    }
    let status = match child::limit_self(memory_limit(HEAP_LIMIT), 7) {
        Ok(()) => {
            let read = |resource| {
                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                // SAFETY: `limit` is a valid rlimit the call writes.
                unsafe { libc::getrlimit(resource, &mut limit) };
                format!("{} {}", limit.rlim_cur, limit.rlim_max)
            };
            // macOS has no limit the child can hold on its own memory; its
            // parent holds it (see `child_memory`).
            let data = if cfg!(target_os = "macos") {
                String::new()
            } else {
                format!(" data {}", read(libc::RLIMIT_DATA))
            };
            println!(
                "core {} files {} cpu {}{data}",
                read(libc::RLIMIT_CORE),
                read(libc::RLIMIT_NOFILE),
                read(libc::RLIMIT_CPU)
            );
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    };
    std::process::exit(status);
}

#[test]
fn the_child_has_no_core_files_and_a_bounded_number_of_open_files() {
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .arg(LIMITS_PROBE)
        .output()
        .expect("probe runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let memory = memory_limit(HEAP_LIMIT);
    let data = if cfg!(target_os = "macos") {
        String::new()
    } else {
        format!(" data {memory} {memory}")
    };
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("core 0 0 files 1024 1024 cpu 7 8{data}")
    );
}

/// The argument that makes this test binary start the rest of its command
/// line with [`INHERITED_FD`] open (see [`keeps_a_descriptor`]).
const KEEPS_A_DESCRIPTOR: &str = "__atomic-deno-keeps-a-descriptor";

/// The descriptor [`keeps_a_descriptor`] leaves open.
const INHERITED_FD: i32 = 200;

// Runs before libtest's main, in a test binary started with
// KEEPS_A_DESCRIPTOR: it makes INHERITED_FD a copy of its stdin without
// close-on-exec, as whatever starts atomic may leave one, and runs the
// rest of its arguments in its place.
#[allow(unsafe_code)]
#[ctor::ctor(unsafe)]
fn keeps_a_descriptor() {
    use std::os::unix::process::CommandExt;
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(KEEPS_A_DESCRIPTOR.as_ref()) {
        return;
    }
    // SAFETY: dup2 takes two descriptors and touches no memory; the copy
    // has no close-on-exec flag.
    if unsafe { libc::dup2(0, INHERITED_FD) } != INHERITED_FD {
        eprintln!("dup2: {}", std::io::Error::last_os_error());
        std::process::exit(1);
    }
    let program = args.next().expect("a program to run");
    let error = std::process::Command::new(program).args(args).exec();
    eprintln!("exec: {error}");
    std::process::exit(1);
}

/// The argument that makes this test binary open [`INHERITED_FD`], close
/// what it was started with in the way the next argument names, and print
/// whether the descriptor is still open (see [`closing_probe`]).
const CLOSING_PROBE: &str = "__atomic-deno-closing-probe";

// Runs before libtest's main, in a test binary started with CLOSING_PROBE:
// each way the script's child closes its descriptors, alone.
#[allow(unsafe_code)]
#[ctor::ctor(unsafe)]
fn closing_probe() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(CLOSING_PROBE.as_ref()) {
        return;
    }
    // SAFETY: dup2 takes two descriptors and touches no memory.
    if unsafe { libc::dup2(0, INHERITED_FD) } != INHERITED_FD {
        eprintln!("dup2: {}", std::io::Error::last_os_error());
        std::process::exit(1);
    }
    let closed = match args.next().as_deref().and_then(|way| way.to_str()) {
        #[cfg(target_os = "linux")]
        Some("range") => child::close_range_around(None),
        Some("listed") => child::close_listed(None),
        other => {
            eprintln!("no way to close named {other:?}");
            std::process::exit(1);
        }
    };
    // SAFETY: F_GETFD only reads a descriptor's flags.
    let open = unsafe { libc::fcntl(INHERITED_FD, libc::F_GETFD) } != -1;
    match closed {
        Ok(()) => println!("{}", if open { "open" } else { "closed" }),
        Err(error) => println!("{error}"),
    }
    std::process::exit(0);
}

#[test]
fn each_way_the_child_closes_its_descriptors_closes_them() {
    let ways: &[&str] = if cfg!(target_os = "linux") {
        &["range", "listed"]
    } else {
        &["listed"]
    };
    for way in ways {
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([CLOSING_PROBE, way])
            .stdin(std::process::Stdio::piped())
            .output()
            .expect("probe runs");
        assert!(
            output.status.success(),
            "{way}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "closed",
            "{way}"
        );
    }
}

// A descriptor the child was started with is closed before the script runs:
// Node's `net.Socket({ fd })` takes one over by its number and asks no
// permission.
#[test]
fn a_descriptor_the_child_was_started_with_is_closed() {
    let fixture = Fixture::new("inherited-fd");
    fixture.script(&format!(
        r#"import net from "node:net";
const adopted = await new Promise((resolve) => {{
  try {{
    const socket = new net.Socket({{ fd: {INHERITED_FD}, readable: true }});
    socket.once("data", (data) => resolve(`read: ${{data}}`));
    socket.once("error", (e) => resolve(`${{e.name}}: ${{e.message}}`));
  }} catch (e) {{
    resolve(`${{(e as Error).name}}: ${{(e as Error).message}}`);
  }}
}});
console.log(JSON.stringify({{ adopted }}));
Deno.exit(0);
"#
    ));
    let mut script = command(&fixture.declaration, LIMIT).expect("command");
    let program = std::mem::replace(
        &mut script.program,
        std::env::current_exe().expect("test binary"),
    );
    script.args.splice(
        0..0,
        [
            KEEPS_A_DESCRIPTOR.to_owned(),
            program.to_string_lossy().into_owned(),
        ],
    );
    let finished = run_command(&script, b"the descriptor's data", LIMIT).expect("runs");
    let stdout = String::from_utf8_lossy(&finished.stdout);
    let answer: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "no answer ({e}): {stdout} / {}",
            String::from_utf8_lossy(&finished.stderr)
        )
    });
    // Taken over, it reads "the descriptor's data"; closed, it is no
    // descriptor at all.
    assert_eq!(
        answer["adopted"], "TypeError: Unsupported fd type: UNKNOWN",
        "{answer}"
    );
}

// The memory watch the parent keeps on macOS leaves the child for the
// parent to collect, with its exit status and CPU time: a script that
// finishes between two readings finishes.
#[test]
fn a_watched_script_that_finishes_is_collected_with_its_status() {
    let fixture = Fixture::new("watched");
    fixture.script("console.log(JSON.stringify({ done: true }));\nDeno.exit(3);\n");
    let finished = crate::child_memory::with_limit(1 << 40, || {
        run(&fixture.declaration, b"", LIMIT).expect("the watched script runs")
    });
    assert_eq!(finished.code, 3);
    assert_eq!(
        serde_json::from_slice::<Value>(&finished.stdout).expect("JSON"),
        serde_json::json!({ "done": true })
    );
}

// What a script writes on stderr is redacted, then made safe for a
// terminal, wherever atomic passes it on: in what a finished run returns
// and in the error a stopped one gives.
#[test]
fn a_scripts_stderr_is_redacted_before_atomic_passes_it_on() {
    const SECRET: &str = "ghp_a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8";
    let fixture = Fixture::new("stderr-secret");
    let mut declaration = fixture.declaration.clone();
    declaration.env = vec!["GITHUB_TOKEN".into()];
    let with_secret = |source: &str| {
        fixture.script(source);
        let mut script = command(&declaration, LIMIT).expect("command");
        script.env.push(("GITHUB_TOKEN".into(), SECRET.into()));
        script
    };
    let print = "console.error(`the token is ${Deno.env.get(\"GITHUB_TOKEN\")}\\u001b[2J`);\n";
    let finished = run_command(&with_secret(print), b"", LIMIT).expect("runs");
    assert_eq!(finished.code, 0);
    assert_eq!(
        String::from_utf8_lossy(&finished.stderr),
        "the token is [REDACTED]\\u{001b}[2J\n"
    );
    let error = run_command(
        &with_secret(&format!("{print}Deno.exit(81);\n")),
        b"",
        LIMIT,
    )
    .expect_err("status 81");
    assert_eq!(
        error,
        "the script ended with exit status 81, the status its runtime gives when the script reaches its memory limit: the token is [REDACTED]\\u{001b}[2J"
    );
}

#[test]
fn the_package_cache_is_read_only_and_never_downloads() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let url = Url::parse("https://registry.npmjs.org/left-pad").expect("url");
    let refused = rt.block_on(
        deno_npm_cache::NpmCacheHttpClient::download_with_retries_on_any_tokio_runtime(
            &child::NoDownloads,
            url,
            None,
            None,
            None,
        ),
    );
    match refused {
        Err(e) => assert_eq!(
            e.error.to_string(),
            "atomic: scripts download nothing at run time (https://registry.npmjs.org/left-pad is not in the package cache)"
        ),
        Ok(_) => panic!("a download was answered"),
    }
}

// deno.json, package.json and .npmrc in the project are not read: an import
// map there does not resolve a bare specifier.
#[test]
fn project_configuration_files_are_not_read() {
    let fixture = Fixture::new("config");
    put(&fixture, "project/lib.ts", "export const x = 1;\n");
    put(
        &fixture,
        "project/deno.json",
        r#"{"imports": {"lib": "./lib.ts"}}"#,
    );
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{ bare: await attempt(() => import("lib")) }}));
"#
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(
        answer["bare"], "TypeError: Import \"lib\" not a dependency",
        "{answer}"
    );
}

#[test]
fn workers_and_worker_threads_are_refused() {
    let fixture = Fixture::new("worker-threads");
    fixture.script(&format!(
        r#"{TRY}
import {{ Worker }} from "node:worker_threads";
console.log(JSON.stringify({{
  node: await attempt(() => new Worker("console.log(1)", {{ eval: true }})),
}}));
"#
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert!(
        answer["node"]
            .as_str()
            .is_some_and(|m| m.ends_with("atomic: workers are not available in this runtime")),
        "{answer}"
    );
}

// A script chooses its exit status and may catch SIGXCPU; the parent reads
// the CPU time the kernel counted and names no limit for an exit status.
#[test]
fn a_script_cannot_fake_or_hide_a_limit() {
    let fixture = Fixture::new("fake-limits");
    fixture.script("Deno.exit(81);\n");
    let error = run(&fixture.declaration, b"", LIMIT).expect_err("status 81");
    assert_eq!(
        error,
        "the script ended with exit status 81, the status its runtime gives when the script reaches its memory limit"
    );
    fixture.script("Deno.addSignalListener(\"SIGXCPU\", () => {});\nwhile (true) {}\n");
    let mut script = command(&fixture.declaration, LIMIT).expect("command");
    let mut request: Request = serde_json::from_str(&script.args[1]).expect("request");
    request.cpu_seconds = 1;
    script.args[1] = serde_json::to_string(&request).expect("request");
    script.cpu_seconds = 1;
    let error = run_command(&script, b"", LIMIT).expect_err("CPU limit");
    assert!(
        error.starts_with("the script exceeded its CPU time limit"),
        "{error}"
    );
}

// In Deno an empty allow list allows everything; an atom that declares no
// machine fact reads none. (Hosts are covered too, but the private-range
// deny list also keeps a loopback test server out, so facts show it.)
#[test]
fn no_declared_fact_reads_no_fact() {
    let fixture = Fixture::new("no-facts");
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{ release: await attempt(() => Deno.osRelease()) }}));
"#
    ));
    let answer = fixture.answer(&fixture.declaration);
    assert_eq!(
        answer["release"],
        "NotCapable: Requires sys access to \"osRelease\", which the atom does not declare (runtime.deno.sys)",
        "{answer}"
    );
}

// The review's net.js: every way to open a connection holds a declared
// name's resolved address to the policy, and the server sees nothing.
#[test]
fn every_connect_path_holds_a_name_to_its_resolved_address() {
    let fixture = Fixture::new("connect-paths");
    let other = TcpListener::bind("127.0.0.1:0").expect("listener");
    other.set_nonblocking(true).expect("nonblocking");
    let port = other.local_addr().expect("address").port();
    fixture.script(&format!(
        r#"{TRY}
import net from "node:net";
import http from "node:http";
const H = "localhost", P = {port};
console.log(JSON.stringify({{
  fetch: await attempt(async () => (await fetch(`http://${{H}}:${{P}}/`)).status),
  websocket: await attempt(() => new Promise((res, rej) => {{ const w = new WebSocket(`ws://${{H}}:${{P}}/`); w.onerror = () => rej(new Error("websocket error")); w.onopen = () => res("open"); }})),
  connect: await attempt(async () => (await Deno.connect({{ hostname: H, port: P }})).close()),
  connect_tls: await attempt(async () => (await Deno.connectTls({{ hostname: H, port: P }})).close()),
  node_net: await attempt(() => new Promise((res, rej) => {{ const s = net.connect(P, H, () => {{ s.destroy(); res("connected"); }}); s.on("error", rej); }})),
  // A name with two addresses goes through Node's connect-multiple path,
  // as `localhost` does where it resolves to ::1 and 127.0.0.1 (macOS).
  node_net_multiple: await attempt(() => new Promise((res, rej) => {{ const s = net.connect({{ port: P, host: H, autoSelectFamily: true, lookup: (_h, _o, cb) => cb(null, [{{ address: "127.0.0.1", family: 4 }}, {{ address: "::1", family: 6 }}]) }}, () => {{ s.destroy(); res("connected"); }}); s.on("error", rej); }})),
  node_http: await attempt(() => new Promise((res, rej) => {{ http.get(`http://${{H}}:${{P}}/`, (r) => res(r.statusCode)).on("error", rej); }})),
}}));
"#
    ));
    let mut declaration = fixture.declaration.clone();
    declaration.network = vec![
        "127.0.0.1:9".into(),
        "[::1]:9".into(),
        format!("localhost:{port}"),
    ];
    let answer = fixture.answer(&declaration);
    for path in [
        "fetch",
        "websocket",
        "connect",
        "connect_tls",
        "node_net",
        "node_net_multiple",
        "node_http",
    ] {
        assert!(
            answer[path].as_str().is_some_and(|m| m != "ok"),
            "{path} reached the server: {answer}"
        );
    }
    // The node: paths' refusals by name are asserted on the atomic binary
    // (tests/deno_runtime.rs): in this test binary the script's child runs
    // inside a constructor, before the ones that register Node's handle
    // classes on Linux, so there a node:net socket fails its own type check
    // first ("expected AsyncWrap").
    assert!(
        matches!(other.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "the server was reached: {answer}"
    );
}

// The review's socks.js: a SOCKS proxy resolved its own name and the
// destination's past the resolved-address checks. It cannot be configured.
#[test]
fn a_socks_proxy_cannot_be_configured() {
    let fixture = Fixture::new("socks");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("address").port();
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{
  socks5: await attempt(() => Deno.createHttpClient({{ proxy: {{ url: "socks5://localhost:{port}" }} }})),
  socks5h: await attempt(() => Deno.createHttpClient({{ proxy: {{ url: "socks5h://localhost:{port}" }} }})),
}}));
"#
    ));
    let mut declaration = fixture.declaration.clone();
    declaration.network = vec![format!("localhost:{port}"), "example.invalid".into()];
    let answer = fixture.answer(&declaration);
    for scheme in ["socks5", "socks5h"] {
        assert_eq!(
            answer[scheme], "TypeError: atomic: SOCKS proxies are not available in this runtime",
            "{answer}"
        );
    }
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "the proxy's listener was reached"
    );
}

/// The policy the child sets, built as the child builds it.
fn policy(network: &[String]) -> deno_runtime::deno_permissions::ResolvedNetPolicy {
    deno_runtime::deno_permissions::ResolvedNetPolicy {
        guarded: GUARDED_RANGES
            .iter()
            .map(|range| range.parse().expect("range"))
            .collect(),
        granted: granted_addresses(network),
        proxy: None,
    }
}

// IPv4-compatible and NAT64 addresses reach the IPv4 address they carry,
// so they are judged as it.
#[test]
fn ipv6_addresses_that_carry_ipv4_ones_are_judged_as_them() {
    let policy = policy(&["127.0.0.1:80".into()]);
    let allows = |ip: &str, port| policy.allows(ip.parse().expect("ip"), port);
    assert!(!allows("::127.0.0.1", 81));
    assert!(!allows("::ffff:127.0.0.1", 81));
    assert!(!allows("64:ff9b::127.0.0.1", 81));
    assert!(!allows("64:ff9b::a9fe:a9fe", 80));
    assert!(allows("::127.0.0.1", 80));
    assert!(allows("64:ff9b::8.8.8.8", 443));
    assert!(allows("8.8.8.8", 443));
    assert!(!allows("fd00:ec2::254", 80));
}

// A worker's permissions, were one ever built, keep the parent's policy
// (fe80::1: a guarded address Deno's deny list cannot hold, so only the
// policy refuses it).
#[test]
fn child_permissions_keep_the_resolved_address_policy() {
    let fixture = Fixture::new("child-permissions");
    let checked = fixture.declaration.check().expect("checked");
    let parser: Arc<dyn deno_runtime::deno_permissions::PermissionDescriptorParser> =
        Arc::new(child::ResolvingParser::new());
    let permissions = deno_runtime::deno_permissions::Permissions::from_options(
        parser.as_ref(),
        &child::permission_options(&checked),
    )
    .expect("permissions");
    let mut container =
        deno_runtime::deno_permissions::PermissionsContainer::new(parser, permissions);
    container.set_resolved_net_policy(policy(&[]));
    let mut worker = container
        .create_child_permissions(deno_runtime::deno_permissions::ChildPermissionsArg::inherit())
        .expect("child permissions");
    let refused = worker
        .check_net_resolved(&"fe80::1".parse().expect("ip"), 80, "test")
        .expect_err("a guarded address");
    assert!(
        refused
            .to_string()
            .ends_with("the atom declares no such address (network.allow)"),
        "{refused}"
    );
}

// A script runs through an execution backend only under its OS sandbox: a
// backend that cannot confine it, as one with no sandbox for this platform,
// refuses it, and the script never starts.
#[test]
fn a_script_runs_on_a_backend_only_under_its_os_sandbox() {
    let fixture = Fixture::new("unconfined-backend");
    let marker = fixture.path("scratch/ran.txt");
    fixture.script(&format!(
        "Deno.writeTextFileSync({:?}, \"ran\");\n",
        marker.to_string_lossy()
    ));
    let script = command(&fixture.declaration, LIMIT).expect("command");
    let confined = confined(&fixture.declaration, &[], b"", LIMIT, &[]).expect("command");
    let error = run_confined(&atomic_exec::LocalBackend::default(), &confined)
        .expect_err("refused unconfined");
    assert_eq!(
        error,
        format!(
            "the script cannot run under the OS sandbox: {} runs only under an OS sandbox, and this backend cannot confine commands here",
            script.program.display()
        )
    );
    match std::fs::symlink_metadata(&marker) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        other => panic!("the script ran: {other:?}"),
    }
}

// A confined script's declared hosts go to its sandbox, whose proxy
// forwards to names on their usual ports; Deno holds each to its port.
#[test]
fn a_confined_scripts_hosts_go_to_its_sandbox_without_ports() {
    let fixture = Fixture::new("confined-hosts");
    let mut declaration = fixture.declaration.clone();
    declaration.network = vec![
        "api.example.com".into(),
        "files.example.com:443".into(),
        "127.0.0.2".into(),
        "[::1]:8080".into(),
    ];
    let confined = confined(&declaration, &[], b"", LIMIT, &[]).expect("command");
    assert_eq!(
        confined.network,
        ["api.example.com", "files.example.com", "127.0.0.2", "::1"]
    );
}

// The sandbox's terms come from the declaration, checked, and name each
// place where its links lead, as Deno's permissions do: scratch, reached
// here through a link, is the one writable place, and the state directory,
// reached through a link and `..`, is denied beside what the caller denies.
#[test]
fn a_confined_script_writes_only_scratch_and_is_denied_its_state() {
    let fixture = Fixture::new("confined-terms");
    let mut declaration = fixture.declaration.clone();
    std::os::unix::fs::symlink(fixture.path("scratch"), fixture.root.join("scratch-link"))
        .expect("scratch link");
    std::fs::create_dir_all(fixture.root.join("outside/deep")).expect("deep directory");
    std::fs::create_dir_all(fixture.root.join("outside/state")).expect("other state");
    std::os::unix::fs::symlink(fixture.path("outside/deep"), fixture.root.join("away"))
        .expect("state link");
    declaration.scratch = fixture.root.join("scratch-link");
    // Lexically `<root>/state`; where its links lead, `<root>/outside/state`.
    declaration.state = fixture.root.join("away/../state");
    let other = fixture.root.join("elsewhere");
    let confined = confined(
        &declaration,
        &[],
        b"in",
        LIMIT,
        std::slice::from_ref(&other),
    )
    .expect("command");
    assert_eq!(confined.writable, [fixture.path("scratch")]);
    assert_eq!(confined.denied, [other, fixture.path("outside/state")]);
    assert!(confined.network.is_empty());
    assert_eq!(confined.cwd, fixture.path("project"));
    let mut script = command(&declaration, LIMIT).expect("command");
    let mut request: Request = serde_json::from_str(&script.args[1]).expect("direct request");
    assert!(!request.state_masked);
    request.state_masked = cfg!(target_os = "macos");
    script.args[1] = serde_json::to_string(&request).expect("expected confined request");
    assert_eq!((confined.args, confined.env), (script.args, script.env));
    assert_eq!(confined.stdin, b"in");
    assert_eq!(confined.supervise_worker, cfg!(target_os = "macos"));
    assert_eq!(
        confined.data_bytes,
        cfg!(target_os = "macos").then(|| memory_limit(HEAP_LIMIT))
    );
}

// A script that declares hosts keeps the proxy variables its sandbox sets,
// which no declaration can name, for the runtime's fetch; one that declares
// none keeps none, and NO_PROXY goes either way.
#[test]
fn only_a_script_that_declares_hosts_keeps_its_sandboxs_proxy_variables() {
    let fixture = Fixture::new("proxy-env");
    let names = [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "NO_PROXY",
        "no_proxy",
        "PATH",
    ]
    .map(std::ffi::OsString::from);
    let none = fixture.declaration.check().expect("checked");
    assert_eq!(
        child::undeclared(names.iter().map(|n| n.as_os_str()), &none),
        names.to_vec()
    );
    let mut declaration = fixture.declaration.clone();
    declaration.network = vec!["api.example.com".into()];
    let hosts = declaration.check().expect("checked");
    assert_eq!(
        child::undeclared(names.iter().map(|n| n.as_os_str()), &hosts),
        ["NO_PROXY", "no_proxy", "PATH"].map(std::ffi::OsString::from)
    );
}

// The proxy fetch may reach is the one address every http:// proxy
// variable names, for a script that declares hosts; anything else is none.
#[test]
fn the_runtime_proxy_is_the_one_address_the_proxy_variables_name() {
    let fixture = Fixture::new("runtime-proxy");
    let mut declaration = fixture.declaration.clone();
    declaration.network = vec!["api.example.com".into()];
    let hosts = declaration.check().expect("checked");
    let none = fixture.declaration.check().expect("checked");
    let proxy = |checked: &Checked, vars: &[(&str, &str)]| {
        child::runtime_proxy(checked, |name| {
            vars.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| (*v).to_owned())
        })
    };
    let at: std::net::SocketAddr = "127.0.0.1:3128".parse().expect("address");
    let same = [
        ("HTTP_PROXY", "http://127.0.0.1:3128"),
        ("HTTPS_PROXY", "http://127.0.0.1:3128/"),
    ];
    assert_eq!(proxy(&hosts, &same), Some(at));
    assert_eq!(proxy(&none, &same), None, "no host declared");
    assert_eq!(proxy(&hosts, &[]), None, "no proxy given");
    assert_eq!(
        proxy(
            &hosts,
            &[
                ("HTTP_PROXY", "http://127.0.0.1:3128"),
                ("HTTPS_PROXY", "http://127.0.0.1:3129"),
            ]
        ),
        None,
        "two proxies"
    );
    assert_eq!(
        proxy(&hosts, &[("HTTP_PROXY", "http://proxy.example:3128")]),
        None,
        "a proxy named, not addressed"
    );
    // A SOCKS proxy is no proxy fetch may reach (fetch refuses SOCKS).
    assert_eq!(
        proxy(
            &hosts,
            &[
                ("ALL_PROXY", "socks5h://127.0.0.1:1080"),
                ("HTTP_PROXY", "http://127.0.0.1:3128"),
            ]
        ),
        Some(at)
    );
}

// fetch reaches a declared host through the proxy the runtime is given, at
// that proxy's address, which nothing else may reach: Deno.connect to it is
// refused, and so is fetch to a host the atom does not declare.
#[test]
fn fetch_alone_reaches_the_runtime_proxy_and_only_for_declared_hosts() {
    use std::io::{BufRead, Write};
    let fixture = Fixture::new("runtime-proxy-fetch");
    let proxy = TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = proxy.local_addr().expect("address");
    // Another proxy, which only the runtime's own address would let through.
    let other_proxy = TcpListener::bind("127.0.0.1:0").expect("listener");
    other_proxy.set_nonblocking(true).expect("nonblocking");
    let other_address = other_proxy.local_addr().expect("address");
    let seen = std::thread::spawn(move || {
        let (stream, _) = proxy.accept().expect("the proxy is reached");
        let mut reader = std::io::BufReader::new(stream.try_clone().expect("stream"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("request line");
        let mut stream = stream;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\nconnection: close\r\n\r\nvia proxy",
            )
            .expect("answer");
        line
    });
    // An address of the documentation range: never contacted, since the
    // proxy answers for it.
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{
  declared: await (async () => {{ try {{ return await (await fetch("http://192.0.2.7/report")).text(); }} catch (e) {{ return `${{(e as Error).name}}: ${{(e as Error).message}}`; }} }})(),
  undeclared: await attempt(() => fetch("http://192.0.2.8/")),
  other_proxy: await attempt(() => fetch("http://192.0.2.7/", {{ client: Deno.createHttpClient({{ proxy: {{ url: "http://{other}" }} }}) }})),
  connect: await attempt(async () => (await Deno.connect({{ hostname: "127.0.0.1", port: {port} }})).close()),
  env: String(Deno.env.get("HTTP_PROXY")),
}}));
"#,
        port = address.port(),
        other = other_address,
    ));
    let mut declaration = fixture.declaration.clone();
    declaration.network = vec!["192.0.2.7".into()];
    let mut script = command(&declaration, LIMIT).expect("command");
    script
        .env
        .push(("HTTP_PROXY".into(), format!("http://{address}")));
    let finished = run_command(&script, b"", LIMIT).expect("runs");
    let answer: Value = serde_json::from_slice(&finished.stdout).unwrap_or_else(|e| {
        panic!(
            "no answer ({e}): {}",
            String::from_utf8_lossy(&finished.stderr)
        )
    });
    assert_eq!(answer["declared"], "via proxy", "{answer}");
    assert_eq!(
        seen.join().expect("proxy thread"),
        "GET http://192.0.2.7/report HTTP/1.1\r\n"
    );
    assert_eq!(
        answer["undeclared"],
        "NotCapable: Requires net access to \"192.0.2.8:80\", which the atom does not declare (network.allow)",
        "{answer}"
    );
    assert_eq!(
        answer["connect"],
        format!(
            "NotCapable: Requires net access to \"{address}\", which the atom does not declare (network.allow)"
        ),
        "{answer}"
    );
    // The runtime reads it; the script reads it as unset.
    assert_eq!(answer["env"], "undefined", "{answer}");
    // A proxy the script names itself needs net access of its own.
    assert_eq!(
        answer["other_proxy"],
        format!(
            "NotCapable: Requires net access to \"{other_address}\", which the atom does not declare (network.allow)"
        ),
        "{answer}"
    );
    assert!(
        matches!(other_proxy.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "the other proxy was reached: {answer}"
    );
}

// fetch reaches only the proxy the runtime was given: where the proxy
// variables name two, it was given none, and the one fetch picks is held as
// a direct connection to a loopback address is, and refused.
#[test]
fn a_proxy_the_runtime_was_not_given_is_not_reached() {
    let fixture = Fixture::new("runtime-proxy-none");
    let first = TcpListener::bind("127.0.0.1:0").expect("listener");
    let second = TcpListener::bind("127.0.0.1:0").expect("listener");
    for listener in [&first, &second] {
        listener.set_nonblocking(true).expect("nonblocking");
    }
    let (first_address, second_address) = (
        first.local_addr().expect("address"),
        second.local_addr().expect("address"),
    );
    fixture.script(&format!(
        r#"{TRY}
console.log(JSON.stringify({{ fetch: await attempt(() => fetch("http://192.0.2.7/")) }}));
"#
    ));
    let mut declaration = fixture.declaration.clone();
    declaration.network = vec!["192.0.2.7".into()];
    let mut script = command(&declaration, LIMIT).expect("command");
    script.env.extend([
        ("HTTP_PROXY".to_owned(), format!("http://{first_address}")),
        ("HTTPS_PROXY".to_owned(), format!("http://{second_address}")),
    ]);
    // A proxy reached would never answer: the script would run to this.
    let finished = run_command(&script, b"", Duration::from_secs(20)).expect("runs");
    let answer: Value = serde_json::from_slice(&finished.stdout).unwrap_or_else(|e| {
        panic!(
            "no answer ({e}): {}",
            String::from_utf8_lossy(&finished.stderr)
        )
    });
    assert_eq!(answer["fetch"], "TypeError: fetch failed", "{answer}");
    for listener in [&first, &second] {
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "a proxy was reached: {answer}"
        );
    }
}

// With the manifest's allow_packages set, the project's own modules import
// only the packages it allows: a locked, cached package it allows loads; the
// same package, not allowed, fails the load, naming it.
#[test]
fn the_project_imports_only_the_packages_the_manifest_allows() {
    let fixture = Fixture::new("allow-packages");
    let package = fixture
        .root
        .join("packages/npm/registry.npmjs.org/left-pad/1.3.0");
    std::fs::create_dir_all(&package).expect("package folder");
    std::fs::write(
        package.join("package.json"),
        r#"{"name": "left-pad", "version": "1.3.0", "main": "index.js"}"#,
    )
    .expect("package.json");
    std::fs::write(
        package.join("index.js"),
        "module.exports = function (s) { return 'padded:' + s; };\n",
    )
    .expect("index.js");
    std::fs::write(fixture.root.join("project/deno.lock"), LOCK).expect("lock");
    fixture.script(
        "import pad from \"npm:left-pad@1.3.0\";\nconsole.log(JSON.stringify({ out: pad(\"x\") }));\n",
    );
    let mut allowed = fixture.declaration.clone();
    allowed.allow_packages = Some(vec!["npm:left-pad".into(), "npm:@aws-sdk/*".into()]);
    assert_eq!(fixture.answer(&allowed)["out"], "padded:x");
    let mut refused = fixture.declaration.clone();
    refused.allow_packages = Some(vec!["npm:@aws-sdk/*".into()]);
    // The lockfile pins it, which is refused before the script starts.
    let error = command(&refused, LIMIT).expect_err("refused");
    assert_eq!(
        error,
        format!(
            "the script's lockfile {} pins npm:left-pad, which the manifest's runtime.deno.allow_packages does not allow",
            fixture.path("project/deno.lock").display()
        )
    );
}

// A package the lockfile pins only as another's dependency is the
// dependency's: the project's own modules may not import it unless the
// manifest allows it, though the lockfile's top level passes the list.
#[test]
fn the_project_cannot_import_a_dependency_the_manifest_does_not_allow() {
    let fixture = Fixture::new("allow-transitive");
    for (name, version) in [("wrapper", "1.0.0"), ("inner", "1.0.0")] {
        put(
            &fixture,
            &format!("packages/npm/registry.npmjs.org/{name}/{version}/package.json"),
            &format!(r#"{{"name": "{name}", "version": "{version}", "main": "index.js"}}"#),
        );
        put(
            &fixture,
            &format!("packages/npm/registry.npmjs.org/{name}/{version}/index.js"),
            &format!("module.exports = '{name}';\n"),
        );
    }
    let integrity = "sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQEm4RDyZ8xYrOZ8CrBK8KVYAEJ7SdUf7Om6uWs1JvhBcP3fpA==";
    std::fs::write(
        fixture.root.join("project/deno.lock"),
        format!(
            r#"{{"version": "5", "specifiers": {{"npm:wrapper@1.0.0": "1.0.0"}}, "npm": {{"wrapper@1.0.0": {{"integrity": "{integrity}", "dependencies": ["inner"]}}, "inner@1.0.0": {{"integrity": "{integrity}"}}}}}}"#
        ),
    )
    .expect("lock");
    fixture.script("import inner from \"npm:inner@1.0.0\";\nconsole.log(inner);\n");
    let mut declaration = fixture.declaration.clone();
    declaration.allow_packages = Some(vec!["npm:wrapper".into()]);
    let stderr = fixture.refusal(&declaration);
    assert!(
        stderr.contains(
            "atomic: the script imports npm:inner, which the manifest's runtime.deno.allow_packages does not allow"
        ),
        "{stderr}"
    );
}

/// A create-only object store on loopback: `PUT /objects/<key>` with
/// `If-None-Match: *` stores the body and answers 201, or answers 412 when
/// the key holds one already; `GET /objects/<key>` answers what it holds.
/// Returns its address and what it holds.
fn create_only_store() -> (
    std::net::SocketAddr,
    Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = listener.local_addr().expect("address");
    let objects = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let held = objects.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (method, path) = (
                parts.next().unwrap_or("").to_owned(),
                parts.next().unwrap_or("").to_owned(),
            );
            let (mut length, mut create_only) = (0usize, false);
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
                    break;
                }
                let lower = header.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                if lower.starts_with("if-none-match:") && lower.contains('*') {
                    create_only = true;
                }
            }
            let mut body = vec![0u8; length];
            let _ = reader.read_exact(&mut body);
            let key = path.trim_start_matches("/objects/").to_owned();
            let mut store = held.lock().expect("store");
            let (status, text) = match method.as_str() {
                "PUT" if create_only && store.contains_key(&key) => {
                    ("412 Precondition Failed", String::new())
                }
                "PUT" => {
                    store.insert(key, String::from_utf8_lossy(&body).into_owned());
                    ("201 Created", String::new())
                }
                "GET" => match store.get(&key) {
                    Some(text) => ("200 OK", text.clone()),
                    None => ("404 Not Found", String::new()),
                },
                _ => ("405 Method Not Allowed", String::new()),
            };
            drop(store);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
        }
    });
    (address, objects)
}

/// Writes its input to the store under `ATOMIC_EFFECT_KEY`, create-only, and
/// reports what the store holds for the key and whether this write made it.
const CREATE_ONLY: &str = r#"
const input = await new Response(Deno.stdin.readable).text();
const url = `http://${Deno.env.get("STORE")}/objects/${Deno.env.get("ATOMIC_EFFECT_KEY")}`;
const put = await fetch(url, { method: "PUT", headers: { "If-None-Match": "*" }, body: input });
await put.body?.cancel();
let stored = input;
if (put.status === 412) {
  stored = await (await fetch(url)).text();
} else if (put.status !== 201) {
  throw new Error(`the store answered ${put.status}`);
}
console.log(JSON.stringify({ created: put.status === 201, stored }));
"#;

// A create-only write a retried attempt repeats under the same effect key
// reports the first attempt's result and replaces nothing; another step's
// key writes afresh. atomic gives every attempt of a step one key
// (`EffectIdentity::key`, which `pipeline`'s interrupted-step tests show
// across a kill and a resume).
#[test]
fn a_repeated_create_only_write_reports_its_earlier_result_and_replaces_nothing() {
    let fixture = Fixture::new("create-only");
    fixture.script(CREATE_ONLY);
    let (store, objects) = create_only_store();
    let mut declaration = fixture.declaration.clone();
    declaration.network = vec![store.to_string()];
    declaration.env = vec!["STORE".into(), "ATOMIC_EFFECT_KEY".into()];
    let attempt = |key: &str, input: &[u8]| -> Value {
        let store = store.to_string();
        let key = key.to_owned();
        let checked = declaration
            .check()
            .expect("valid create-only script declaration");
        let script = command_with(&declaration, &checked, false, LIMIT, &move |name| {
            Ok(match name {
                "STORE" => Some(store.clone()),
                "ATOMIC_EFFECT_KEY" => Some(key.clone()),
                _ => None,
            })
        })
        .expect("command");
        let finished = run_command(&script, input, LIMIT).expect("the script's child runs");
        assert_eq!(
            finished.code,
            0,
            "{}",
            String::from_utf8_lossy(&finished.stderr)
        );
        serde_json::from_slice(&finished.stdout).expect("JSON")
    };
    let step = crate::runtime::EffectIdentity {
        run_id: "run-1".into(),
        step_id: "write".into(),
    };
    let first = attempt(&step.key(), b"first attempt");
    assert_eq!(
        first,
        serde_json::json!({"created": true, "stored": "first attempt"})
    );
    // The retry of the same step: its key is the same, so the store keeps
    // what the first attempt wrote and the retry reports it.
    let retried = crate::runtime::EffectIdentity {
        run_id: "run-1".into(),
        step_id: "write".into(),
    };
    let second = attempt(&retried.key(), b"retried attempt");
    assert_eq!(
        second,
        serde_json::json!({"created": false, "stored": "first attempt"})
    );
    let other = crate::runtime::EffectIdentity {
        run_id: "run-1".into(),
        step_id: "another".into(),
    };
    let third = attempt(&other.key(), b"another step");
    assert_eq!(
        third,
        serde_json::json!({"created": true, "stored": "another step"})
    );
    let objects = objects.lock().expect("store");
    assert_eq!(
        objects.get(&step.key()).map(String::as_str),
        Some("first attempt")
    );
    assert_eq!(objects.len(), 2, "{objects:?}");
}
