// SPDX-License-Identifier: Apache-2.0

//! An exec atom's `exec.script` runs on the embedded Deno runtime under the
//! exec backend's OS sandbox, with the command line atomic builds from the
//! atom: the script reads its input, answers with its output, sees the
//! variables its atom declares and atomic's own and no other, and is refused
//! a host its atom does not declare, by name. A script outside the project
//! does not run.
//!
//! With `sandbox-tests`, this uses bubblewrap on Linux and Seatbelt on macOS.
//! A sandbox that cannot start fails the test.

#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "sandbox-tests"
))]
#![recursion_limit = "512"]

mod support;

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// The lockfile for left-pad 1.3.0.
const LOCK: &str = r#"{
  "version": "5",
  "specifiers": { "npm:left-pad@1.3.0": "1.3.0" },
  "npm": {
    "left-pad@1.3.0": {
      "integrity": "sha512-XI5MPzVNApjAyhQzphX8BkmKsKUxD4LdyK24iZeQEm4RDyZ8xYrOZ8CrBK8KVYAEJ7SdUf7Om6uWs1JvhBcP3fpA=="
    }
  }
}"#;

const SCRIPT: &str = r#"
import pad from "npm:left-pad@1.3.0";
const attempt = async (f: () => unknown) => {
  try { return String(await f()); } catch (e) { return `${(e as Error).name}: ${(e as Error).message}`; }
};
const input: { n: number } = JSON.parse(await new Response(Deno.stdin.readable).text());
if (input.n === 0) throw new Error("probe received zero");
console.log(JSON.stringify({
  doubled: input.n * 2,
  region: Deno.env.get("REGION") ?? "unset",
  effect: Deno.env.get("ATOMIC_EFFECT_KEY") ? "set" : "unset",
  path: String(Deno.env.get("PATH")),
  fetch: await attempt(() => fetch("https://example.com/")),
  home: Deno.env.get("HOME") ?? "unset",
  padded: pad("x"),
}));
"#;

/// Write an exec atom named `name` whose `exec.script` is `script`.
fn script_atom(project: &Path, name: &str, script: &str) {
    std::fs::write(
        project.join(format!("atoms/{name}.atom.astro")),
        format!(
            "---\nimport type {{ Props, Input, Output }} from '../.atomic/types/{name}';\n\
             import type {{ AtomConfig }} from '../.atomic/types/authoring';\n\
             const {{ input }}: Props = Astro.props;\n\
             export const config: AtomConfig<Input, Output> = {{ description: 'Script.', \
             kind: 'exec', exec: {{ script: '{script}' }}, env: {{ REGION: 'eu' }} }};\n---\n"
        ),
    )
    .expect("atom");
    std::fs::write(
        project.join(format!("atoms/{name}.input.schema.yaml")),
        "type: object\nadditionalProperties: false\nrequired: [n]\nproperties:\n  n: {type: integer}\n",
    )
    .expect("input");
    let field = "{type: string}";
    std::fs::write(
        project.join(format!("atoms/{name}.output.schema.yaml")),
        format!(
            "type: object\nadditionalProperties: false\n\
             required: [doubled, region, effect, path, fetch, home, padded]\n\
             properties:\n  doubled: {{type: integer}}\n  region: {field}\n  effect: {field}\n\
             \x20 path: {field}\n  fetch: {field}\n  home: {field}\n  padded: {field}\n"
        ),
    )
    .expect("output");
}

/// `atomic` with `args`, as a person runs it in `dir/project`, with an
/// atomic home and a home of its own.
fn atomic(dir: &Path, args: &[&str]) -> Output {
    atomic_with_runner(dir, "local", args)
}

fn atomic_with_runner(dir: &Path, runner: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_atomic"))
        .args(args)
        .current_dir(dir.join("project"))
        .env("HOME", dir.join("home"))
        .env("ATOMIC_HOME", dir.join("atomic-home"))
        .env("USER", "dev")
        .env("ATOMIC_RUNNER", runner)
        .env("ATOMIC_MODEL_BASE_URL", "http://127.0.0.1:9/v1")
        .env("ATOMIC_MODEL", "unused")
        .env_remove("ATOMIC_DATABASE_URL")
        .env_remove("ATOMIC_FAILPOINT")
        .stdin(Stdio::null())
        .output()
        .expect("atomic runs")
}

fn text(out: &Output) -> String {
    format!(
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn an_exec_script_runs_on_the_embedded_runtime_under_its_atom() {
    support::require_sandbox();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("atomic-exec-script-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).expect("home");
    let dir = std::fs::canonicalize(&dir).expect("canonical");
    let project = dir.join("project");
    for sub in ["atoms", "tools"] {
        std::fs::create_dir_all(project.join(sub)).expect("project");
    }
    // The lockfile scripts must match, and the one package they may import.
    std::fs::write(
        project.join("atomic.yaml"),
        "atomic: 1\nname: scripts\nruntime:\n  deno:\n    lock: locks/scripts.lock\n    allow_packages: ['npm:left-pad']\n",
    )
    .expect("manifest");
    std::fs::create_dir_all(project.join("locks")).expect("locks");
    std::fs::write(project.join("locks/scripts.lock"), LOCK).expect("lock");
    // The package, as `atomic runtimes lock` leaves it in the cache.
    let package = dir.join("atomic-home/deno/npm/registry.npmjs.org/left-pad/1.3.0");
    std::fs::create_dir_all(&package).expect("package");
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
    std::fs::write(project.join("tools/probe.ts"), SCRIPT).expect("script");
    std::fs::write(dir.join("outside.ts"), SCRIPT).expect("script outside");
    script_atom(&project, "probe", "../tools/probe.ts");
    script_atom(&project, "outside", "../../outside.ts");

    for runner in ["local", "process"] {
        let out = atomic_with_runner(
            &dir,
            runner,
            &["--json", "run", "probe", "--data", r#"{"n": 21}"#],
        );
        assert!(out.status.success(), "{runner}: {}", text(&out));
        let result: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(&out)));
        let output = &result["output"];
        assert_eq!(output["doubled"], 42, "{result}");
        assert_eq!(output["region"], "eu", "{result}");
        // Locked in the manifest's lockfile, cached, and allowed.
        assert_eq!(output["padded"], "padded:x", "{result}");
        assert_eq!(output["effect"], "set", "{result}");
        // atomic's own environment has PATH; the script, which does not
        // declare it, reads it as unset.
        assert_eq!(output["path"], "undefined", "{result}");
        assert_eq!(
            output["fetch"],
            "NotCapable: Requires net access to \"example.com:443\", which the atom does not declare (network.allow)",
            "{result}"
        );
        assert!(
            output["home"].as_str().is_some_and(
                |home| home.starts_with(&dir.join("atomic-home/scratch").display().to_string())
            ),
            "{result}"
        );
        let failed = atomic_with_runner(&dir, runner, &["run", "probe", "--data", r#"{"n": 0}"#]);
        assert!(!failed.status.success(), "{runner}: {}", text(&failed));
        assert!(
            String::from_utf8_lossy(&failed.stderr).contains("probe received zero"),
            "{runner}: {}",
            text(&failed)
        );
    }

    let out = atomic(&dir, &["run", "outside", "--data", r#"{"n": 21}"#]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        // Refused as the atom loads, before anything runs.
        String::from_utf8_lossy(&out.stderr).contains(&format!(
            "/exec/script: the script {} is outside the project {}",
            dir.join("outside.ts").display(),
            project.display()
        )),
        "{}",
        text(&out)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A script that answers with the export of `npm:aged@^1`.
const AGED: &str = r#"
import aged from "npm:aged@^1";
const input: { n: number } = JSON.parse(await new Response(Deno.stdin.readable).text());
console.log(JSON.stringify({
  doubled: input.n * 2, region: "", effect: "", path: "", fetch: "", home: "", padded: aged,
}));
"#;

// `atomic runtimes lock` resolves the script's packages from the registry
// the project's .npmrc names, under the manifest's minimum_dependency_age,
// writes the manifest's lockfile and fills the package cache where the
// script's child reads it: `atomic run` then runs the script on what it
// locked, fetching nothing. Once locked, an import the lockfile lacks fails
// the run.
#[test]
fn runtimes_lock_writes_the_lockfile_a_script_then_runs_on() {
    use atomic_core::testing::npm_registry::{FakeRegistry, Release};
    support::require_sandbox();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("atomic-runtimes-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).expect("home");
    let dir = std::fs::canonicalize(&dir).expect("canonical");
    let project = dir.join("project");
    for sub in ["atoms", "tools"] {
        std::fs::create_dir_all(project.join(sub)).expect("project");
    }
    let now = chrono_now();
    let registry = FakeRegistry::start(std::collections::BTreeMap::from([(
        "aged".to_owned(),
        vec![
            Release::commonjs(
                "aged",
                "1.0.0",
                Some("2020-01-01T00:00:00.000Z"),
                "'aged 1.0.0'",
            ),
            Release::commonjs("aged", "1.1.0", Some(&now), "'aged 1.1.0'"),
        ],
    )]));
    std::fs::write(
        project.join("atomic.yaml"),
        "atomic: 1\nname: scripts\nruntime:\n  deno:\n    lock: locks/scripts.lock\n    minimum_dependency_age: 2d\n    allow_packages: ['npm:aged']\n",
    )
    .expect("manifest");
    std::fs::write(
        project.join(".npmrc"),
        format!("registry={}\n", registry.url()),
    )
    .expect(".npmrc");
    std::fs::create_dir_all(project.join("locks")).expect("locks");
    std::fs::write(project.join("tools/aged.ts"), AGED).expect("script");
    script_atom(&project, "aged", "../tools/aged.ts");

    let out = atomic(&dir, &["--json", "runtimes", "lock"]);
    assert!(out.status.success(), "{}", text(&out));
    let locked: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(&out)));
    assert_eq!(
        locked["packages"],
        serde_json::json!(["aged@1.0.0"]),
        "{locked}"
    );
    assert_eq!(
        locked["scripts"],
        serde_json::json!(["tools/aged.ts"]),
        "{locked}"
    );
    let lockfile = project.join("locks/scripts.lock");
    assert_eq!(
        locked["lockfile"],
        lockfile.display().to_string(),
        "{locked}"
    );
    let text_of_lock = std::fs::read_to_string(&lockfile).expect("the lockfile is written");
    assert!(
        text_of_lock.contains("\"npm:aged@1\": \"1.0.0\""),
        "{text_of_lock}"
    );
    assert!(
        dir.join(format!(
            "atomic-home/deno/npm/{}/aged/1.0.0/index.js",
            registry.cache_folder()
        ))
        .is_file()
    );

    let fetched = registry.requests();
    let out = atomic(&dir, &["--json", "run", "aged", "--data", r#"{"n": 2}"#]);
    assert!(out.status.success(), "{}", text(&out));
    let result: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(&out)));
    assert_eq!(result["output"]["padded"], "aged 1.0.0", "{result}");
    assert_eq!(
        registry.requests(),
        fetched,
        "the run fetched from the registry"
    );

    // `atomic runtimes install` puts what the lockfile pins back in an
    // emptied package cache, and leaves the lockfile as it was.
    std::fs::remove_dir_all(dir.join("atomic-home/deno/npm")).expect("empty the cache");
    let out = atomic(&dir, &["--json", "runtimes", "install"]);
    assert!(out.status.success(), "{}", text(&out));
    let installed: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(&out)));
    assert_eq!(
        installed["packages"],
        serde_json::json!(["aged@1.0.0"]),
        "{installed}"
    );
    assert_eq!(
        std::fs::read_to_string(&lockfile).expect("lockfile"),
        text_of_lock,
        "the install changed the lockfile"
    );
    let out = atomic(&dir, &["--json", "run", "aged", "--data", r#"{"n": 2}"#]);
    assert!(out.status.success(), "{}", text(&out));

    // Not locked: 1.1.0 is younger than two days.
    std::fs::write(
        project.join("tools/aged.ts"),
        AGED.replace("npm:aged@^1", "npm:aged@1.1.0"),
    )
    .expect("script");
    let out = atomic(&dir, &["run", "aged", "--data", r#"{"n": 2}"#]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("Could not find constraint 'aged@1.1.0' in the list of packages."),
        "{}",
        text(&out)
    );
    let out = atomic(&dir, &["runtimes", "lock"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(
            "Could not find npm package 'aged' matching '1.1.0'.\n\nA newer matching version was found, but it was not used because it was newer than the specified minimum dependency date of "
        ),
        "{}",
        text(&out)
    );
    assert_eq!(
        std::fs::read_to_string(&lockfile).expect("lockfile"),
        text_of_lock,
        "a refused lock changed the lockfile"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Now, as a registry writes a release's time.
fn chrono_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    // Days since the epoch to a civil date (Howard Hinnant's algorithm).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}
