// SPDX-License-Identifier: Apache-2.0
//! Tests of the embedded Deno runtime. Each script runs in a child: this
//! test binary, started with [`CHILD_ARG`], serves it as the atomic binary
//! does (`compiler_host`'s test dispatch). Nothing reaches beyond loopback.

use super::*;
use serde_json::Value;
use std::net::TcpListener;
use std::sync::Arc;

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
            "NotCapable: Requires net access to \"{undeclared}\", run again with the --allow-net flag"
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
            "NotCapable: Requires net access to \"{address}\", run again with the --allow-net flag"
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
            "NotCapable: Requires read access to {outside:?}, run again with the --allow-read flag"
        ),
        "{answer}"
    );
    assert_eq!(
        answer["write_project"],
        format!(
            "NotCapable: Requires write access to {in_project:?}, run again with the --allow-write flag"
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
            "NotCapable: Requires read access to {secret:?}, run again with the --allow-read flag"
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
                "NotCapable: Requires read access to {named:?}, run again with the --allow-read flag"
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
    for host in ["", "*", "*.example.com", "https://example.com", "a,b"] {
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
    }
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
    assert!(
        stderr.starts_with(
            "atomic: cannot load the locked packages: Failed caching npm package 'left-pad@1.3.0'"
        ),
        "{stderr}"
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
        "NotCapable: Requires sys access to \"hostname\", run again with the --allow-sys flag",
        "{answer}"
    );
    assert_eq!(
        answer["command"],
        "NotCapable: Requires run access to \"/bin/true\", run again with the --allow-run flag",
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
        stderr.contains("Requires read access to \"/etc/hostname\", which the atom does not declare (the project and the step's inputs)"),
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

#[test]
fn a_script_past_its_heap_limit_is_stopped() {
    let fixture = Fixture::new("heap");
    fixture
        .script("const kept = []; while (true) { kept.push(new Array(1e6).fill(kept.length)); }\n");
    let mut script = command(&fixture.declaration, LIMIT).expect("command");
    let mut request: Request = serde_json::from_str(&script.args[1]).expect("request");
    request.heap = 64 * 1024 * 1024;
    script.args[1] = serde_json::to_string(&request).expect("request");
    let error = run_command(&script, b"", LIMIT).expect_err("stopped");
    assert_eq!(
        error,
        "the script exceeded its memory limit: atomic: the script reached its V8 heap limit"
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

#[test]
fn deno_advice_is_rewritten_to_name_the_declaration() {
    assert_eq!(
        child::explain_refusal(
            "NotCapable: Requires net access to \"a:1\", run again with the --allow-net flag\n    at x"
        ),
        "NotCapable: Requires net access to \"a:1\", which the atom does not declare (network.allow)\n    at x"
    );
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
