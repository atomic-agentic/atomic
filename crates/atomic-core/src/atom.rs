// SPDX-License-Identifier: Apache-2.0

//! Loading the sole declarative atom format, `*.atom.astro`.
//! Frontmatter is an interpreted literal configuration; atom modules never execute.

use crate::astro::{self, Program};
use crate::budget::Budget;
use atomic_schema::registry::{self, Registry};
use atomic_schema::typescript;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The kinds of atom this version runs.
pub const KINDS: &[&str] = &["codex", "lite", "exec"];

/// The configuration fields this version reads; any other field is refused.
pub const FIELDS: &[&str] = &[
    "atomic",
    "description",
    "name",
    "version",
    "kind",
    "input",
    "output",
    "model",
    "sandbox",
    "network",
    "tools",
    "trust",
    "approvals",
    "budget",
    "retry",
    "validate",
    "evals",
    "exec",
    "effects",
    "env",
    "scorers",
    "examples",
    "context",
    "case",
    "judges",
];

/// Fields of the published format that later versions read; this version
/// refuses them by name.
pub const LATER: &[&str] = &[
    "extends",
    "review",
    "credentials",
    "runtime",
    "codex",
    "skills",
    "remote",
    "auth",
];

/// The typed `AtomConfig` declaration the compiler checks configuration
/// against, generated into each project as `.atomic/types/authoring.d.ts`.
pub const AUTHORING_DECLARATIONS: &str = include_str!("../../../authoring/authoring.d.ts");
/// The ambient declaration for captured local Markdown literals. The authoring
/// module references it so stock Astro tooling sees the same type as atomic.
pub const RAW_IMPORT_DECLARATIONS: &str = include_str!("../../../authoring/raw-imports.d.ts");

/// A loaded, schema-checked Astro atom and its immutable source graph. It
/// serializes whole, sources and contracts included, so a run can carry the
/// atom it started with.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Atom {
    /// The source file.
    pub file: PathBuf,
    /// Explicit name or filename-derived identity.
    pub name: String,
    /// Declaration version, defaulting to one.
    pub version: u64,
    /// Model or execution kind.
    pub kind: String,
    /// Human-readable purpose.
    pub description: String,
    /// Registered full input schema.
    pub input: String,
    /// Registered full output schema.
    pub output: String,
    /// The limits its `budget` block writes; the rest inherit defaults (see
    /// [`crate::budget`]).
    #[serde(default)]
    pub budget: Budget,
    /// Parsed literal configuration and interpreted contract descriptors.
    pub frontmatter: Value,
    /// Immutable entry and component sources.
    pub program: Program,
    /// Full optional runtime context contract.
    pub context: Option<Value>,
    /// Full evaluation case schema.
    pub case: Value,
    /// Full judge input/output contracts keyed by the declared judge.
    pub judges: std::collections::BTreeMap<String, Value>,
    /// Generated declarations checked before model dispatch.
    pub declarations: Value,
}

/// What an exec atom declares about effects atomic cannot observe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum External {
    /// The command only reads.
    ReadOnly,
    /// It writes, and repeating it is safe.
    Idempotent,
}

impl Atom {
    /// The atomic tools its `tools.atomic` declaration chooses, as loading
    /// checked them; `None` when it makes none, and the step is given what
    /// atomic gives a step that makes no declaration.
    pub fn atomic_tools(&self) -> Option<Vec<String>> {
        let names = self.frontmatter.pointer("/tools/atomic")?.as_array()?;
        Some(
            names
                .iter()
                .filter_map(|entry| match entry {
                    Value::String(name) => Some(name.clone()),
                    Value::Object(o) if o.contains_key("workflow_start") => {
                        Some("workflow_start".to_owned())
                    }
                    _ => None,
                })
                .collect(),
        )
    }

    /// The workflows its `tools.atomic` lets it start (`{ workflow_start:
    /// [names] }`), as loading checked them; none when it lists none.
    pub fn startable_workflows(&self) -> Vec<String> {
        self.frontmatter
            .pointer("/tools/atomic")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.get("workflow_start")?.as_array())
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    }

    /// Its `effects.external` declaration, if it makes one.
    pub fn external(&self) -> Option<External> {
        match self.frontmatter.pointer("/effects/external")?.as_str()? {
            "read-only" => Some(External::ReadOnly),
            "idempotent" => Some(External::Idempotent),
            _ => None,
        }
    }
}

/// A file-local loading diagnostic.
#[derive(Debug, PartialEq, Eq)]
pub struct AtomError {
    /// Source file.
    pub file: PathBuf,
    /// One-based source line.
    pub line: usize,
    /// One-based UTF-16 source column when the compiler supplies one.
    pub column: Option<usize>,
    /// Configuration or body path.
    pub path: String,
    /// Diagnostic message.
    pub message: String,
}

impl std::fmt::Display for AtomError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.file.display(), self.line)?;
        if let Some(column) = self.column {
            write!(f, ":{column}")?;
        }
        write!(f, ": {}: {}", self.path, self.message)
    }
}

impl std::error::Error for AtomError {}

/// Check an exec atom's command and environment, and that no other atom
/// declares them. `exec.command` is a literal argument array, run with no
/// shell; `env` is the whole environment the command receives.
/// Check an atom's `tools` block: `tools: { atomic: [names] }`, each name one
/// of the `atomic` server's model-safe tools
/// ([`crate::codex::MODEL_SAFE_TOOLS`]), listed once, for a codex atom.
/// Refused, naming the entry: a name that is not one of them (a human-only
/// action of `atomic-admin`'s said as such), one listed twice, an entry that
/// is not a name, an `atomic` that is not a list, a `tools` that is not a
/// map, any other kind of tools (OpenAPI, MCP), which this version does not
/// offer, and atomic tools on an atom of another kind, which has no thread to
/// offer them to. An empty list, like no `tools` block, asks for none.
fn check_tools(kind: &str, fm: &serde_json::Map<String, Value>) -> Result<(), (String, String)> {
    let tools = match fm.get("tools") {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Array(a)) if a.is_empty() => return Ok(()),
        Some(Value::Object(o)) => o,
        Some(_) => {
            return Err((
                "/tools".into(),
                "`tools` is a map, such as `{ atomic: ['graph_show'] }`".into(),
            ));
        }
    };
    for (key, value) in tools {
        let empty = match value {
            Value::Null => true,
            Value::Array(a) => a.is_empty(),
            _ => false,
        };
        if key != "atomic" {
            // `scripts/controls/atom-tools-other-kinds.row` switches this off.
            if !empty && key != "atomic" {
                return Err((
                    format!("/tools/{key}"),
                    format!(
                        "`tools.{key}`: only atomic's own tools (`tools.atomic`) can be given to \
                         an atom at this version of atomic; OpenAPI and MCP tools are not \
                         supported yet"
                    ),
                ));
            }
            continue;
        }
        let Some(names) = value.as_array() else {
            if empty {
                continue;
            }
            return Err((
                "/tools/atomic".into(),
                "`tools.atomic` is a list of tool names, such as `['graph_show']`".into(),
            ));
        };
        // `scripts/controls/atom-tools-codex-only.row` switches this off.
        if !names.is_empty() && kind != "codex" {
            return Err((
                "/tools/atomic".into(),
                format!(
                    "`tools.atomic` is for codex atoms: a {kind} atom has no thread to offer \
                     atomic's tools to"
                ),
            ));
        }
        let mut seen = Vec::new();
        for (i, entry) in names.iter().enumerate() {
            let pointer = format!("/tools/atomic/{i}");
            let name = match entry {
                Value::String(name) => {
                    // `scripts/controls/atom-tools-start-lists.row` switches this off.
                    if name == "workflow_start" {
                        return Err((
                            pointer,
                            "`tools.atomic` names `workflow_start` without the workflows it may \
                             start: write `{ workflow_start: ['name'] }`"
                                .into(),
                        ));
                    }
                    name.as_str()
                }
                Value::Object(o) if o.len() == 1 && o.contains_key("workflow_start") => {
                    check_startable(&o["workflow_start"], &format!("{pointer}/workflow_start"))?;
                    "workflow_start"
                }
                _ => {
                    return Err((
                        pointer,
                        "`tools.atomic` is a list of tool names, such as `['graph_show']`, and \
                         `{ workflow_start: [workflows] }`"
                            .into(),
                    ));
                }
            };
            // atomic-admin is built on Linux only; elsewhere its names are
            // not atomic's tools at all and are refused just below.
            #[cfg(target_os = "linux")]
            let human_only = crate::admin::TOOLS.iter().any(|t| t.name == name);
            #[cfg(not(target_os = "linux"))]
            let human_only = false;
            // `scripts/controls/atom-tools-admin.row` switches this off.
            if human_only {
                return Err((
                    pointer,
                    format!(
                        "`tools.atomic` names `{name}`, a human-only action of atomic-admin, \
                         which no model is offered"
                    ),
                ));
            }
            // `scripts/controls/atom-tools-model-safe.row` switches this off.
            if !crate::codex::MODEL_SAFE_TOOLS.contains(&name) {
                return Err((
                    pointer,
                    format!(
                        "`tools.atomic` names `{name}`, which is not one of atomic's tools: {}",
                        crate::codex::MODEL_SAFE_TOOLS.join(", ")
                    ),
                ));
            }
            // `scripts/controls/atom-tools-once.row` switches this off.
            if seen.contains(&name) {
                return Err((pointer, format!("`tools.atomic` names `{name}` twice")));
            }
            seen.push(name);
        }
    }
    Ok(())
}

/// Check `workflow_start`'s list at `pointer`: one or more workflow names,
/// each listed once.
fn check_startable(list: &Value, pointer: &str) -> Result<(), (String, String)> {
    let names = match list.as_array() {
        Some(names) if !names.is_empty() => names,
        _ => {
            return Err((
                pointer.to_owned(),
                "`workflow_start` lists the workflows it may start, such as `['triage']`".into(),
            ));
        }
    };
    let mut listed = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let pointer = format!("{pointer}/{i}");
        let Some(name) = name.as_str().filter(|n| !n.is_empty()) else {
            return Err((pointer, "a workflow's name is a non-empty string".into()));
        };
        // `scripts/controls/atom-tools-start-once.row` switches this off.
        if listed.contains(&name) {
            return Err((pointer, format!("`workflow_start` names `{name}` twice")));
        }
        listed.push(name);
    }
    Ok(())
}

fn check_exec(kind: &str, fm: &serde_json::Map<String, Value>) -> Result<(), (String, String)> {
    let refuse = |pointer: &str, message: &str| Err((pointer.to_owned(), message.to_owned()));
    if kind != "exec" {
        // A codex atom's turn runs commands too, so it may declare their
        // environment, such as the tool homes its build needs.
        let keys: &[&str] = if kind == "codex" {
            &["exec", "effects"]
        } else {
            &["exec", "env", "effects"]
        };
        for &key in keys {
            if fm.contains_key(key) {
                return refuse(
                    &format!("/{key}"),
                    &format!("`{key}` is for `kind: 'exec'` atoms"),
                );
            }
        }
        return check_env(kind, fm);
    }
    let Some(Value::Object(exec)) = fm.get("exec") else {
        return refuse(
            "/exec",
            "an exec atom needs `exec: { command: [program, ...args] }` or `exec: { script: 'path/to/script.ts' }`",
        );
    };
    if let Some(key) = exec
        .keys()
        .find(|key| !matches!(key.as_str(), "command" | "script"))
    {
        return refuse(&format!("/exec/{key}"), &format!("unknown field `{key}`"));
    }
    match (exec.get("command"), exec.get("script")) {
        (Some(_), Some(_)) => {
            return refuse(
                "/exec",
                "an exec atom runs `exec.command` or `exec.script`, not both",
            );
        }
        (None, Some(script)) => {
            if let Err(why) = script_path(script) {
                return refuse("/exec/script", &why);
            }
        }
        (Some(Value::Array(args)), None)
            if !args.is_empty()
                && args
                    .iter()
                    .all(|a| a.as_str().is_some_and(|a| !a.is_empty())) => {}
        _ => {
            return refuse(
                "/exec/command",
                "`exec.command` is a nonempty list of nonempty strings: the program, then its arguments; no shell runs it",
            );
        }
    }
    check_env(kind, fm)?;
    match fm.get("effects") {
        None => {}
        Some(Value::Object(effects)) => {
            if let Some(key) = effects.keys().find(|key| *key != "external") {
                return refuse(
                    &format!("/effects/{key}"),
                    &format!(
                        "`effects.{key}` is not supported yet; this version reads only `effects.external`"
                    ),
                );
            }
            if let Some(external) = effects.get("external")
                && !matches!(external.as_str(), Some("read-only" | "idempotent"))
            {
                return refuse(
                    "/effects/external",
                    "`effects.external` is `read-only` (the command only reads) or `idempotent` (it writes, and repeating it is safe)",
                );
            }
        }
        Some(_) => {
            return refuse(
                "/effects",
                "`effects` is a mapping, such as `{ external: 'idempotent' }`",
            );
        }
    }
    Ok(())
}

/// An exec atom's `exec.script`, as written: a path to a TypeScript or
/// JavaScript module, relative to the atom's file, that the embedded Deno
/// runtime runs (see [`crate::deno`]). Where it leads is checked when it
/// runs: inside the project, or it does not run.
pub(crate) fn script_path(script: &Value) -> Result<&str, String> {
    let script = script
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("`exec.script` is the path to the script, relative to the atom's file")?;
    if script.starts_with('/') || script.contains('\\') || script.contains('\0') {
        return Err(
            "`exec.script` is a relative path with `/` between its parts, such as `../tools/fetch.ts`"
                .into(),
        );
    }
    if ![".ts", ".mts", ".js", ".mjs"]
        .iter()
        .any(|ext| script.ends_with(ext))
    {
        return Err("`exec.script` names a `.ts`, `.mts`, `.js` or `.mjs` module".into());
    }
    Ok(script)
}

/// Check an exec atom's script as it loads: it is there, inside the project
/// where its links lead, and, against its manifest's
/// `runtime.deno.allow_packages`, every `npm:` package the
/// script's own file imports must be one the list allows. With no list,
/// any locked package may be imported. This is a first check, on the
/// script's own file; the control is the child, which refuses an import of
/// a package the list does not allow from any of the project's modules
/// when the script runs, however the import is written (a `require()` of a
/// package's file by its path is held to the lockfile only).
fn check_script_packages(file: &Path, root: &Path, script: &Value) -> Result<(), String> {
    let script = script_path(script)?;
    let dir = file
        .parent()
        .ok_or_else(|| format!("{} has no directory", file.display()))?;
    let path = std::fs::canonicalize(dir.join(script))
        .map_err(|e| format!("cannot read the script {script}: {e}"))?;
    if !path.starts_with(root) {
        return Err(format!(
            "the script {} is outside the project {}",
            path.display(),
            root.display()
        ));
    }
    let manifest = crate::project::find_manifest(root).map_err(|e| e.to_string())?;
    let settings = crate::project::load(&manifest)
        .map_err(|e| e.to_string())?
        .deno;
    let Some(allowed) = settings.allow_packages else {
        return Ok(());
    };
    let source = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read the script {}: {e}", path.display()))?;
    for name in npm_imports(&source, Path::new(script))? {
        if !allowed
            .iter()
            .any(|pattern| crate::project::package_allowed(pattern, &name))
        {
            return Err(format!(
                "the script imports npm:{name}, which the manifest's runtime.deno.allow_packages does not allow"
            ));
        }
    }
    Ok(())
}

/// The npm packages imported or re-exported by the entry module, including
/// dynamic imports whose module specifier is a literal.
fn npm_imports(source: &str, path: &Path) -> Result<Vec<String>, String> {
    use oxc_ast::ast::{Expression, ImportExpression};
    use oxc_ast_visit::{Visit, walk};

    #[derive(Default)]
    struct DynamicImports(Vec<String>);

    impl<'a> Visit<'a> for DynamicImports {
        fn visit_import_expression(&mut self, import: &ImportExpression<'a>) {
            let specifier = match import.source.get_inner_expression() {
                Expression::StringLiteral(s) => Some(s.value),
                Expression::TemplateLiteral(t) => t.single_quasi(),
                _ => None,
            };
            if let Some(name) = specifier.and_then(|s| s.as_str().strip_prefix("npm:")) {
                self.0.push(package_name(name));
            }
            walk::walk_import_expression(self, import);
        }
    }

    let arena = oxc_allocator::Allocator::default();
    let kind = oxc_span::SourceType::from_path(path).map_err(|e| e.to_string())?;
    let parsed = oxc_parser::Parser::new(&arena, source, kind).parse();
    if let Some(error) = parsed.errors.first() {
        return Err(format!(
            "cannot parse script {}: {}",
            path.display(),
            error.message
        ));
    }
    let mut imports = DynamicImports::default();
    imports.visit_program(&parsed.program);
    imports.0.extend(
        parsed
            .module_record
            .requested_modules
            .keys()
            .filter_map(|specifier| specifier.strip_prefix("npm:").map(package_name)),
    );
    imports.0.sort();
    imports.0.dedup();
    Ok(imports.0)
}

/// The package an `npm:` specifier's rest names: `@scope/name` or `name`,
/// less its version and subpath. One it cannot read is returned whole, which
/// no `allow_packages` entry matches.
fn package_name(rest: &str) -> String {
    let bare = rest.strip_prefix('/').unwrap_or(rest);
    let name = match bare.strip_prefix('@') {
        Some(scoped) => scoped.split_once('/').and_then(|(scope, after)| {
            let package = after.split(['/', '@']).next()?;
            (!scope.is_empty() && !package.is_empty()).then(|| format!("@{scope}/{package}"))
        }),
        None => bare
            .split(['/', '@'])
            .next()
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
    };
    name.unwrap_or_else(|| rest.to_owned())
}

/// Variables the dynamic loader reads. A codex atom's turn starts Codex's
/// sandbox helper, outside the sandbox, with the environment its commands
/// get, so one of these would load code there. An exec atom's command gets
/// its environment only inside the sandbox; the helper that starts it, or on
/// macOS atomic's Seatbelt launcher, gets none of it. On macOS they are
/// refused for an exec atom too, should that ever change: `sandbox-exec`,
/// which started those commands before, dropped them, so none ever worked
/// there.
fn loads_code(name: &str) -> bool {
    name.starts_with("LD_")
        || name.starts_with("DYLD_")
        || matches!(name, "GCONV_PATH" | "GLIBC_TUNABLES")
}

/// Whether an atom of `kind` may not declare a variable that [`loads_code`]:
/// a codex atom anywhere, an exec atom on macOS (`macos`).
pub(crate) fn refuses_loading_code(kind: &str, macos: bool) -> bool {
    if kind == "codex" {
        return true;
    }
    macos && kind == "exec"
}

/// Whether `name`, in any case, is a variable that names a proxy or the
/// hosts to reach without one: atomic sets these for a command that declares
/// network access.
fn proxy_variable(name: &str) -> bool {
    codex_network_proxy::PROXY_ENV_KEYS
        .iter()
        .chain(codex_network_proxy::NO_PROXY_ENV_KEYS)
        .chain(codex_network_proxy::ALL_PROXY_ENV_KEYS)
        .any(|key| key.eq_ignore_ascii_case(name))
}

/// Variables that make a shell run a file or a command as it starts, or
/// before each prompt. A codex atom's commands run in a shell the model
/// drives, so one of these would have that shell source any file named,
/// such as the person's own startup file, by its absolute path.
fn runs_at_shell_start(name: &str) -> bool {
    // ZDOTDIR is atomic's own, refused before this is asked.
    matches!(
        name,
        "BASH_ENV" | "ENV" | "PROMPT_COMMAND" | "SHELLOPTS" | "PS4"
    )
}

/// Check an atom's `env`: variable names mapped to literal string values,
/// none that atomic sets itself or, for a codex atom, that loads code.
fn check_env(kind: &str, fm: &serde_json::Map<String, Value>) -> Result<(), (String, String)> {
    let refuse = |pointer: &str, message: &str| Err((pointer.to_owned(), message.to_owned()));
    match fm.get("env") {
        None => {}
        Some(Value::Object(env)) => {
            for (name, value) in env {
                let valid = !name.is_empty()
                    && !name.starts_with(|c: char| c.is_ascii_digit())
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
                if !valid {
                    return refuse(
                        &format!("/env/{name}"),
                        "an environment variable name is letters, digits and `_`",
                    );
                }
                let own: &[&str] = if kind == "codex" {
                    &["HOME", "ZDOTDIR", "TMPDIR"]
                } else {
                    &["HOME", "TMPDIR"]
                };
                if own.contains(&name.as_str()) {
                    return refuse(
                        &format!("/env/{name}"),
                        &format!(
                            "`{name}` is set by atomic: a command's HOME and TMPDIR are its \
                             workspace's own directories"
                        ),
                    );
                }
                if name == crate::codex::PLACES {
                    return refuse(
                        &format!("/env/{name}"),
                        &format!(
                            "`{name}` is set by atomic: it carries the places its sandbox denies \
                             to Codex's sandbox helper; an atom cannot declare it"
                        ),
                    );
                }
                if name == crate::codex::RELISTED {
                    return refuse(
                        &format!("/env/{name}"),
                        &format!(
                            "`{name}` is set by atomic: it marks Codex's sandbox helper started \
                             again with more denied; an atom cannot declare it"
                        ),
                    );
                }
                if name == atomic_exec::SECRET_ENV_FD {
                    return refuse(
                        &format!("/env/{name}"),
                        &format!(
                            "`{name}` is set by atomic: it names the socket a sandbox helper \
                             reads its command's proxy token from; an atom cannot declare it"
                        ),
                    );
                }
                if name == crate::codex::TURN_TMPDIR {
                    return refuse(
                        &format!("/env/{name}"),
                        &format!(
                            "`{name}` is set by atomic: it carries a turn's own TMPDIR past \
                             Codex's sandbox helper; an atom cannot declare it"
                        ),
                    );
                }
                if refuses_loading_code(kind, cfg!(target_os = "macos")) && loads_code(name) {
                    return refuse(
                        &format!("/env/{name}"),
                        &format!(
                            "`{name}` would load code into the program that starts the \
                             atom's commands, which runs outside the sandbox; {}",
                            if kind == "codex" {
                                "a codex atom cannot declare it"
                            } else {
                                "an exec atom cannot declare it on macOS"
                            }
                        ),
                    );
                }
                if proxy_variable(name) {
                    return refuse(
                        &format!("/env/{name}"),
                        &format!(
                            "`{name}` names a proxy, which atomic sets for a command that \
                             declares network access and no atom may set"
                        ),
                    );
                }
                if kind == "codex" && runs_at_shell_start(name) {
                    return refuse(
                        &format!("/env/{name}"),
                        &format!(
                            "`{name}` would make the turn's shell run a file or command as it \
                             starts; a codex atom cannot declare it"
                        ),
                    );
                }
                if crate::runtime::EFFECT_VARIABLES.contains(&name.as_str())
                    || crate::runtime::EXCHANGE_VARIABLES.contains(&name.as_str())
                {
                    return refuse(
                        &format!("/env/{name}"),
                        &format!(
                            "`{name}` is set by atomic for every exec step; an atom cannot declare it"
                        ),
                    );
                }
                if !value.is_string() {
                    return refuse(&format!("/env/{name}"), "an environment value is a string");
                }
            }
        }
        Some(_) => return refuse("/env", "`env` maps variable names to string values"),
    }
    Ok(())
}

/// Load and type-check an Astro atom, registering its full schemas.
pub fn load(file: &Path, registry: &mut Registry) -> Result<Atom, AtomError> {
    let fail = |line, path: &str, message: String| AtomError {
        file: file.to_owned(),
        line,
        column: None,
        path: path.to_owned(),
        message,
    };
    if !file.to_string_lossy().ends_with(".atom.astro") {
        return Err(fail(
            1,
            "",
            "declarative atoms use .atom.astro; Markdown and MDX atom files have been replaced"
                .into(),
        ));
    }
    let file = std::fs::canonicalize(file).map_err(|e| fail(1, "", e.to_string()))?;
    let fail = |line, path: &str, message: String| AtomError {
        file: file.clone(),
        line,
        column: None,
        path: path.to_owned(),
        message,
    };
    // A compiler diagnostic keeps the file and line the compiler found.
    let located = |path: &str, error: astro::Diagnostic| {
        let mut message = error.message;
        for detail in error.details.iter().skip(1) {
            message.push('\n');
            message.push_str(detail);
        }
        AtomError {
            file: error.file.map_or_else(|| file.clone(), PathBuf::from),
            line: error.line.unwrap_or(1),
            column: error.column,
            path: path.to_owned(),
            message,
        }
    };
    let root = astro::project_root(&file).map_err(|e| fail(1, "project", e))?;
    let request = json!({
        "action": "load",
        "file": astro::path_text(&file).map_err(|e| fail(1, "", e))?,
        "root": astro::path_text(&root).map_err(|e| fail(1, "project", e))?,
    });
    let parsed = astro::worker_located(request).map_err(|e| located("body", e))?;
    let config = parsed["config"].clone();
    let fm = config
        .as_object()
        .ok_or_else(|| fail(1, "config", "config must be an object".into()))?;
    let source = std::fs::read_to_string(&file).map_err(|e| fail(1, "", e.to_string()))?;
    let line_of = |pointer: &str| {
        let key = pointer
            .trim_start_matches('/')
            .split('/')
            .next()
            .unwrap_or("");
        source
            .lines()
            .position(|line| {
                line.contains(&format!("{key}:")) || line.contains(&format!("\"{key}\":"))
            })
            .map_or(1, |line| line + 1)
    };
    for key in fm.keys() {
        if LATER.contains(&key.as_str()) {
            return Err(fail(
                line_of(key),
                &format!("/{key}"),
                format!("`{key}` is not supported by this version of atomic yet"),
            ));
        }
        if !FIELDS.contains(&key.as_str()) {
            return Err(fail(
                line_of(key),
                &format!("/{key}"),
                format!("unknown field `{key}`"),
            ));
        }
    }
    if fm.get("atomic").and_then(Value::as_u64) != Some(crate::project::FORMAT_VERSION) {
        return Err(fail(1, "/atomic", "unsupported atom format version".into()));
    }
    let name = fm
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail(1, "/name", "name must be nonempty".into()))?
        .to_owned();
    let version = fm
        .get("version")
        .map_or(Some(1), Value::as_u64)
        .filter(|n| *n > 0)
        .ok_or_else(|| fail(1, "/version", "version must be a positive integer".into()))?;
    let kind = fm
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| KINDS.contains(s))
        .ok_or_else(|| {
            let message = if fm.get("kind").and_then(Value::as_str) == Some("a2a") {
                "kind a2a (remote atoms) is not available yet; kind must be codex, lite or exec"
            } else {
                "kind must be codex, lite or exec"
            };
            fail(line_of("/kind"), "/kind", message.into())
        })?
        .to_owned();
    let description = fm
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or(&name)
        .to_owned();
    // Run settings: read-only, no network and no optional tools unless the
    // atom says otherwise, and only what this version can enforce.
    match fm.get("sandbox") {
        None => {}
        Some(Value::String(s)) if s == "read-only" || s == "workspace-write" => {}
        Some(other) => {
            return Err(fail(
                line_of("/sandbox"),
                "/sandbox",
                format!("`sandbox` is read-only or workspace-write, not {other}"),
            ));
        }
    }
    // How trusted its input must be: one of the three origins, exactly, so
    // a misspelt value cannot silently accept anything.
    match fm.get("trust") {
        None => {}
        Some(Value::String(s)) if crate::workflow::TRUST.contains(&s.as_str()) => {}
        Some(other) => {
            return Err(fail(
                line_of("/trust"),
                "/trust",
                format!("`trust` is external, agent or team, not {other}"),
            ));
        }
    }
    // Who answers the approvals a turn's commands and file changes need:
    // nobody (`unattended`, the default) or a person on a client of the
    // app-server (`attended`), which only a Codex atom's turn ever asks.
    // `scripts/controls/atom-approvals-values.row` switches this off.
    match fm.get("approvals") {
        None => {}
        Some(Value::String(s)) if s == "unattended" => {}
        // `scripts/controls/atom-approvals-codex-only.row` switches this off.
        Some(Value::String(s)) if s == "attended" && kind == "codex" => {}
        Some(Value::String(s)) if s == "attended" => {
            return Err(fail(
                line_of("/approvals"),
                "/approvals",
                format!(
                    "`approvals: attended` is for codex atoms, whose turns run commands; a {kind} \
                     atom's never ask for an approval"
                ),
            ));
        }
        Some(other) => {
            return Err(fail(
                line_of("/approvals"),
                "/approvals",
                format!("`approvals` is attended or unattended, not {other}"),
            ));
        }
    }
    // No network unless declared. An exec atom may name the hosts its
    // command reaches, within atomic's policy; other atoms run with none.
    // Every atom's `network` is held to the same shape.
    match fm.get("network") {
        None | Some(Value::Bool(false)) => {}
        Some(Value::Object(n)) => {
            if let Some(key) = n.keys().find(|k| *k != "allow") {
                let pointer = format!("/network/{key}");
                return Err(fail(
                    line_of(&pointer),
                    &pointer,
                    format!("unknown field `{key}`; `network` has only `allow`, a list of hosts"),
                ));
            }
            let hosts: Option<Vec<String>> = match n.get("allow") {
                None => Some(Vec::new()),
                Some(Value::Array(a)) => a.iter().map(|h| h.as_str().map(str::to_owned)).collect(),
                Some(_) => None,
            };
            let Some(hosts) = hosts else {
                return Err(fail(
                    line_of("/network/allow"),
                    "/network/allow",
                    "`network.allow` is a list of host names, such as `['api.example.com']`".into(),
                ));
            };
            if kind != "exec" && !hosts.is_empty() {
                return Err(fail(
                    line_of("/network"),
                    "/network",
                    "network access is for exec atoms' commands at this version of atomic; \
                     this atom runs with no network"
                        .into(),
                ));
            }
            if let Err(why) = crate::network::check_hosts(&hosts) {
                return Err(fail(
                    line_of("/network/allow"),
                    "/network/allow",
                    format!("{why}; an atom may declare only public DNS names"),
                ));
            }
        }
        Some(_) => {
            return Err(fail(
                line_of("/network"),
                "/network",
                "`network` is `false` or `{ allow: [hosts] }`".into(),
            ));
        }
    }
    check_tools(&kind, fm)
        .map_err(|(pointer, message)| fail(line_of(&pointer), &pointer, message))?;
    check_exec(&kind, fm)
        .map_err(|(pointer, message)| fail(line_of(&pointer), &pointer, message))?;
    if let Some(script) = fm.get("exec").and_then(|exec| exec.get("script")) {
        check_script_packages(&file, &root, script)
            .map_err(|message| fail(line_of("/exec/script"), "/exec/script", message))?;
    }

    // A budget limit that is not written inherits the configured default
    // when the atom runs; what is written must be well formed now.
    let budget = match fm.get("budget") {
        None => Budget::default(),
        Some(b) => Budget::parse(b).map_err(|(sub, message)| {
            let pointer = format!("/budget{sub}");
            fail(line_of(&pointer), &pointer, message)
        })?,
    };

    let mut ids = Vec::new();
    for role in ["input", "output"] {
        let pointer = format!("/{role}");
        let id = match fm.get(role) {
            Some(schema) => {
                schema_id(&file, role, schema, registry).map_err(|(sub, message)| {
                    fail(
                        line_of(&format!("{pointer}{sub}")),
                        &format!("{pointer}{sub}"),
                        message,
                    )
                })?
            }
            None => match registry::sidecar(&file, role) {
                Ok(Some(sidecar)) => registry
                    .load_file(&sidecar)
                    .map_err(|e| fail(1, &pointer, e.to_string()))?,
                Ok(None) => {
                    return Err(fail(
                        2,
                        &pointer,
                        format!(
                            "no `{role}` schema: declare one, or add {name}.{role}.schema.yaml beside the atom"
                        ),
                    ));
                }
                Err(e) => return Err(fail(1, &pointer, e.to_string())),
            },
        };
        ids.push(id);
    }
    let (input, output) = (ids.remove(0), ids.remove(0));
    registry.check().map_err(|e| fail(1, "", e.to_string()))?;
    let mut program = Program {
        file: file.clone(),
        root,
        contracts: Value::Null,
        source_paths: serde_json::from_value(parsed["sourcePaths"].clone())
            .map_err(|e| fail(1, "body", e.to_string()))?,
        sources: serde_json::from_value(parsed["sources"].clone())
            .map_err(|e| fail(1, "body", e.to_string()))?,
        helpers: match &parsed["helpers"] {
            Value::Null => Default::default(),
            helpers => serde_json::from_value(helpers.clone())
                .map_err(|e| fail(1, "body", e.to_string()))?,
        },
    };
    program.verify_helpers().map_err(|e| fail(1, "body", e))?;
    let mut schemas = serde_json::Map::new();
    for (key, id) in [("Input", &input), ("Output", &output)] {
        schemas.insert(
            key.into(),
            registry
                .inline(id)
                .map_err(|e| fail(1, key, e.to_string()))?,
        );
    }
    let output_schema = schemas["Output"].clone();
    // Lint: the output must lower to the generation profile, so a schema the
    // model cannot be constrained by fails now, before any tokens are spent.
    if kind != "exec" {
        // A reference to a place in a file is lowered as that place.
        let output_schema = if output_schema.get("$ref").is_some() {
            crate::workflow::inline(&output_schema, Path::new(""), registry, 0)
                .map_err(|m| fail(line_of("/output"), "/output", m))?
        } else {
            output_schema.clone()
        };
        let output_file = registry
            .get(&output)
            .map(|e| e.file.clone())
            .unwrap_or_else(|| file.clone());
        let in_atom = output_file
            .to_string_lossy()
            .starts_with(&*file.to_string_lossy());
        atomic_schema::lower::lower(&output_schema, &atomic_schema::lower::OPENAI_STRICT).map_err(
            |e| AtomError {
                file: if in_atom {
                    file.clone()
                } else {
                    output_file.clone()
                },
                line: if in_atom {
                    line_of(&format!("/output{}", e.path.trim_end_matches('/')))
                } else {
                    1
                },
                column: None,
                path: if in_atom {
                    format!("/output{}", e.path.trim_end_matches('/'))
                } else {
                    e.path.clone()
                },
                message: format!(
                    "the output schema cannot be lowered for generation: {}",
                    e.message
                ),
            },
        )?;
    }

    // The atom's public context contract, from the `context` field it writes or
    // from the sidecar beside it. `context: null` is how the authoring contract
    // spells "none" so that the *presence* of the key still means the sidecar:
    // a schema that declares no properties is a declared context, and asks for
    // a snapshot; no schema at all does not.
    let context = match fm.get("context") {
        Some(schema) if !schema.is_null() => Some(schema.clone()),
        _ => registry::sidecar(&file, "context")
            .map_err(|e| fail(1, "/context", e.to_string()))?
            .map(|path| {
                registry
                    .load_file(&path)
                    .map_err(|e| fail(1, "/context", e.to_string()))
            })
            .transpose()?
            .and_then(|id| registry.get(&id).map(|entry| entry.schema.clone())),
    };
    let context = context
        .map(|schema| {
            crate::workflow::inline(
                &schema,
                file.parent().unwrap_or(Path::new("/")),
                registry,
                0,
            )
            .map_err(|e| fail(1, "/context", e))
        })
        .transpose()?;
    if parsed["needsContext"].as_bool() == Some(true) && context.is_none() {
        return Err(fail(
            1,
            "/context",
            "context binding requires a declared context schema".into(),
        ));
    }
    // The contract is projected with a `Context` type only when the atom
    // declares one: with none, `Props` and `Config` carry `input` alone, so a
    // read of `context` — in the template or in a validator or scorer — is a
    // type error here rather than a callback that sees nothing. A declared
    // schema with no required field still declares one, and still asks for a
    // snapshot.
    if let Some((role, schema)) = context_contract(context.clone()) {
        schemas.insert(role, schema);
    }
    let mut schema_number = 0;
    let mut resolve_schema = |schema: &Value| -> Result<Value, AtomError> {
        schema_number += 1;
        let id = schema_id(
            &file,
            &format!("evaluation-{schema_number}"),
            schema,
            registry,
        )
        .map_err(|(path, message)| fail(1, &path, message))?;
        registry
            .inline(&id)
            .map_err(|e| fail(1, "/case", e.to_string()))
    };
    let case = fm
        .get("case")
        .map(&mut resolve_schema)
        .transpose()?
        .unwrap_or(json!(true));
    let mut judges = std::collections::BTreeMap::new();
    let mut judge_properties = serde_json::Map::new();
    if let Some(declared) = fm.get("judges") {
        for (name, judge) in declared
            .as_object()
            .ok_or_else(|| fail(1, "/judges", "judges must be a mapping".into()))?
        {
            let input = resolve_schema(
                judge
                    .get("input")
                    .ok_or_else(|| fail(1, "/judges", "judge needs input".into()))?,
            )?;
            let output = resolve_schema(
                judge
                    .get("output")
                    .ok_or_else(|| fail(1, "/judges", "judge needs output".into()))?,
            )?;
            judges.insert(name.clone(), json!({"input":input,"output":output}));
            judge_properties.insert(name.clone(), json!({"type":"object","additionalProperties":false,"required":["input","output"],"properties":{"input":input,"output":output}}));
        }
    }
    if let Some(scorers) = fm.get("scorers") {
        for scorer in scorers
            .as_object()
            .ok_or_else(|| fail(1, "/scorers", "scorers must be a mapping".into()))?
            .values()
        {
            let judge = scorer
                .get("judge")
                .and_then(Value::as_str)
                .ok_or_else(|| fail(1, "/scorers", "scorer needs a declared judge".into()))?;
            if !judges.contains_key(judge) {
                return Err(fail(1, "/scorers", format!("undeclared judge {judge}")));
            }
            if scorer
                .get("min_mean")
                .and_then(Value::as_f64)
                .is_none_or(|value| !(0.0..=1.0).contains(&value))
            {
                return Err(fail(
                    1,
                    "/scorers",
                    "min_mean must be between zero and one".into(),
                ));
            }
            // How far the mean may fall below a baseline revision's.
            if scorer
                .get("max_drop")
                .is_some_and(|v| v.as_f64().is_none_or(|d| !(0.0..=1.0).contains(&d)))
            {
                return Err(fail(
                    1,
                    "/scorers",
                    "max_drop must be between zero and one".into(),
                ));
            }
        }
    }
    schemas.insert("Case".into(), case.clone());
    let required: Vec<_> = judge_properties.keys().cloned().collect();
    schemas.insert("Judges".into(), json!({"type":"object","additionalProperties":false,"required":required,"properties":judge_properties}));
    program.contracts = Value::Object(schemas.clone());
    let (generated, dead) = declarations_for(
        &program.root,
        &file,
        &parsed["typeImports"],
        &schemas,
        registry,
    )
    .map_err(|e| fail(1, "types", e))?;
    let declarations = match program.invoke_located("check", json!({ "declarations": generated })) {
        Ok(declarations) => declarations,
        Err(e) => {
            // A shared type whose schema file is gone is the cause, and the
            // type checker's "cannot find module" is its symptom: name the
            // schema files the import needed, because that is what a rename
            // moved or a removal took away.
            let mut error = located("types", e);
            if let Some(cause) = dead_import(&dead) {
                error.message = format!("{cause} {}", error.message);
            }
            return Err(error);
        }
    };
    if let Some(files) = declarations.as_object() {
        for (name, source) in files {
            program.sources.insert(
                name.clone(),
                source
                    .as_str()
                    .ok_or_else(|| fail(1, "types", "invalid declaration".into()))?
                    .to_owned(),
            );
        }
    }
    Ok(Atom {
        file,
        name,
        version,
        kind,
        description,
        input,
        output,
        budget,
        frontmatter: config,
        program,
        context,
        case,
        judges,
        declarations,
    })
}

/// The declarations an atom's sources are checked against: its own contract
/// types, the authoring types, and a module for each project schema file its
/// sources import types from, with the schema files those reference. Sources
/// import `schemas/change.schema.json`'s types from
/// `.atomic/types/schemas/change`. Only imported schemas are included, so
/// editing an unrelated schema leaves the compiled atom unchanged.
///
/// Alongside them come the shared-schema imports with no schema file behind
/// them — an import of a module generated here is never one — which
/// [`dead_import`] turns into the error a schema rename leaves in its place.
fn declarations_for(
    root: &Path,
    file: &Path,
    type_imports: &Value,
    schemas: &serde_json::Map<String, Value>,
    registry: &mut Registry,
) -> Result<(serde_json::Map<String, Value>, Vec<String>), String> {
    let types = root.join(".atomic/types");
    let stem = file
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".atom.astro"))
        .ok_or("atom file name")?;
    let mut out = serde_json::Map::new();
    out.insert(
        astro::path_text(&types.join(format!("{stem}.d.ts")))?.to_owned(),
        json!(typescript::atom_declarations(schemas).map_err(|e| e.to_string())?),
    );
    out.insert(
        astro::path_text(&types.join("authoring.d.ts"))?.to_owned(),
        json!(AUTHORING_DECLARATIONS),
    );
    out.insert(
        astro::path_text(&types.join("raw-imports.d.ts"))?.to_owned(),
        json!(RAW_IMPORT_DECLARATIONS),
    );
    let mut wanted = Vec::new();
    let mut dead = Vec::new();
    for import in type_imports
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let import = import.strip_suffix(".d.ts").unwrap_or(import);
        let Ok(relative) = Path::new(import).strip_prefix(&types) else {
            continue;
        };
        let Some(name) = relative.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // The atom's own contract types and the authoring types are generated
        // here from the atom's contracts, so no schema file is behind them and
        // their import is never a rename. A schema file of one of those names
        // is still looked up below, because it would replace those declarations.
        let own_path = types.join(relative).with_file_name(format!("{name}.d.ts"));
        let own = out.contains_key(astro::path_text(&own_path)?);
        let mut loaded = false;
        for extension in ["json", "yaml"] {
            let schema = root
                .join(relative)
                .with_file_name(format!("{name}.schema.{extension}"));
            if schema.is_file() {
                registry.load_file(&schema).map_err(|e| e.to_string())?;
                wanted.push(std::fs::canonicalize(&schema).map_err(|e| e.to_string())?);
                loaded = true;
                break;
            }
        }
        if !loaded && !own {
            // The module id and the schema file are the same path but for
            // `.schema.<extension>`, which is what a rename moves.
            let module = module_text(relative);
            dead.push(format!(
                "`.atomic/types/{module}` names no schema file of the project: neither \
                 `{module}.schema.json` nor `{module}.schema.yaml` exists, so nothing was \
                 generated for it to import"
            ));
        }
    }
    if wanted.is_empty() {
        return Ok((out, dead));
    }
    for (path, text) in
        typescript::declarations(registry, root, &wanted, true).map_err(|e| e.to_string())?
    {
        let key = astro::path_text(&path)?.to_owned();
        if out.contains_key(&key) {
            return Err(format!(
                "{} would replace the atom's generated {}; rename the schema file",
                path.display(),
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("declarations")
            ));
        }
        out.insert(key, json!(text));
    }
    Ok((out, dead))
}

/// A path below the project root with `/` separators, as a generated
/// declaration import names it in a source file.
fn module_text(relative: &Path) -> String {
    relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// The one thing to say first when a generated-declaration import has no
/// schema file behind it, or `None` when every import resolved. The type
/// checker's own "cannot find module" follows this, so the message names the
/// schema file to write back or the new name to point the import at.
fn dead_import(dead: &[String]) -> Option<String> {
    let first = dead.first()?;
    Some(match dead.len() {
        1 => first.clone(),
        more => format!(
            "{first} And {} more such {}.",
            more - 1,
            if more == 2 { "import" } else { "imports" }
        ),
    })
}

/// The public context's entry in the projected contracts: what the atom
/// declares, or nothing. A synthetic stand-in for an atom that declares no
/// context would make every atom look contextual — a `context` in its `Props`
/// that no run can supply, a callback reading a context that is never there,
/// and no way to tell the atoms that need a snapshot from the ones that must
/// not be given one.
fn context_contract(context: Option<Value>) -> Option<(String, Value)> {
    Some(("Context".to_owned(), context?))
}

/// Register an explicitly declared schema and return its id. Errors carry a
/// pointer below the field and a message.
fn schema_id(
    atom: &Path,
    role: &str,
    schema: &Value,
    registry: &mut Registry,
) -> Result<String, (String, String)> {
    let dir = atom.parent().unwrap_or(Path::new(""));
    // A lone $ref to a file: load that file.
    if let Some(Value::String(r)) = schema.get("$ref")
        && schema.as_object().is_some_and(|o| o.len() == 1)
        && !r.contains(':')
        && !r.starts_with('#')
    {
        let target = dir.join(r.split('#').next().unwrap_or(r));
        if !target.is_file() {
            return Err((
                "/$ref".into(),
                format!(
                    "dangling reference: {r} does not exist ({})",
                    target.display()
                ),
            ));
        }
        let id = registry
            .load_file(&target)
            .map_err(|e| ("/$ref".into(), e.to_string()))?;
        if !r.contains('#') || r.ends_with('#') {
            return Ok(id);
        }
    }
    // An inline schema: registered under the atom's own URI, so relative
    // references resolve beside the atom.
    let uri_file = PathBuf::from(format!("{}?{role}", atom.display()));
    registry
        .register(uri_file, schema.clone())
        .map_err(|e| (String::new(), e.to_string()))
}

#[cfg(test)]
pub(crate) mod tests;
