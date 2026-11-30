// SPDX-License-Identifier: Apache-2.0

use super::*;
use atomic_core::AtomConfig;
use atomic_core::cassette::{Cassette, Mode, Tally};
use atomic_core::codex::{CodexPaths, ModelEndpoint};
use atomic_core::eval;
use atomic_core::eval::AtomSubject;
use atomic_core::lite::{LimitField, LiteRuntime, Wire};
use atomic_core::runtime::{Artifacts, CodexRuntime, Runtimes};
use atomic_core::{atom, compile};
use atomic_schema::registry::Registry;
use serde_json::json;
use std::path::{Path, PathBuf};

/// The input and output schemas the syntax examples are written against.
const EXAMPLE_INPUT: &str = r#"{"type":"object","additionalProperties":false,"required":["text","items","urgent"],"properties":{"text":{"type":"string","maxLength":4000},"items":{"type":"array","maxItems":20,"items":{"type":"string","maxLength":200}},"urgent":{"type":"boolean"},"extra":{"type":"object","additionalProperties":false,"required":["note"],"properties":{"note":{"type":"string","maxLength":200}}}}}"#;
/// See [`EXAMPLE_INPUT`].
const EXAMPLE_OUTPUT: &str = r#"{"type":"object","additionalProperties":false,"required":["summary","labels"],"properties":{"summary":{"type":"string","minLength":1,"maxLength":200},"labels":{"type":"array","maxItems":5,"items":{"type":"string","maxLength":30}}}}"#;
/// The input the [`CEL_EXAMPLES`] are evaluated with.
const CEL_INPUT: &str =
    r#"{"text":"Export crashes when the file name contains an accented character."}"#;
/// The output the [`CEL_EXAMPLES`] are evaluated with.
const CEL_OUTPUT: &str = r#"{"category":"bug","summary":"Export crashes on accented file names.","labels":["export","crash"],"priority":2}"#;
/// The input schema the [`CEL_EXAMPLES`] are checked against.
const CEL_INPUT_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["text"],"properties":{"text":{"type":"string","maxLength":4000}}}"#;
/// The output schema the [`CEL_EXAMPLES`] are checked against.
const CEL_OUTPUT_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["category","summary","labels","priority"],"properties":{"category":{"type":"string","enum":["bug","feature","question"]},"summary":{"type":"string","maxLength":160},"labels":{"type":"array","maxItems":5,"items":{"type":"string","maxLength":30}},"priority":{"type":"integer","minimum":1,"maximum":3},"duplicate_of":{"type":"string","maxLength":40}}}"#;

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn scratch(name: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "atomic-skills-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir
}

/// The repository's copy of the pack matches what this binary installs.
/// `ATOMIC_TEST_BLESS=1` rewrites the copy instead.
#[test]
fn checked_in_pack_matches_the_binary() {
    let root = repository().join("skills");
    let bless = std::env::var_os("ATOMIC_TEST_BLESS").is_some();
    let pack = pack().expect("the pack generates");
    let mut stale = Vec::new();
    for file in &pack {
        let path = root.join(&file.path);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(file.contents.as_str()) {
            if bless {
                std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
                std::fs::write(&path, &file.contents).expect("bless");
            } else {
                stale.push(file.path.clone());
            }
        }
    }
    assert!(
        stale.is_empty(),
        "skills/ differs from what this build generates: {stale:?}; run \
         `ATOMIC_TEST_BLESS=1 scripts/dev.sh cargo test -p atomic-agentic skills` and commit the result"
    );
    // Nothing else is in the skill's directory, so the copy is the whole pack.
    let mut present = Vec::new();
    let mut dirs = vec![root.join(CREATE_ATOM)];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("read skills/") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let relative = path.strip_prefix(&root).expect("inside");
                present.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    present.sort();
    let mut expected: Vec<_> = pack.iter().map(|f| f.path.clone()).collect();
    expected.sort();
    assert_eq!(
        present, expected,
        "files in skills/ that the pack does not have"
    );
}

#[test]
fn installed_references_cover_v02_authoring_paths() {
    let pack = pack().expect("pack generates");
    let file = |path: &str| {
        pack.iter()
            .find(|file| file.path.ends_with(path))
            .unwrap_or_else(|| panic!("missing installed {path}"))
            .contents
            .as_str()
    };
    let fields = file("references/fields.md");
    assert!(fields.contains("import type { Props, Config }"));
    assert!(fields.contains("@atomic-schema <path>#<JSON-pointer>"));
    let syntax = file("references/prompt-syntax.md");
    assert!(syntax.contains("import literalExamples from './literal-examples.md?raw'"));
    assert!(syntax.contains("```json"));
    assert!(syntax.contains("```ts"));
    let skill = file("SKILL.md");
    assert!(skill.contains("ordinary,\nempty, escaped and mixed-origin inputs"));
}

#[test]
fn rendered_prompt_reference_keeps_literal_example_fences_nested() {
    let rendered = prompt_reference();
    let literal = rendered
        .split("`literal-examples.md`:\n\n")
        .nth(1)
        .expect("literal example section");
    assert!(literal.starts_with("````markdown\n```json\n"));
    assert!(literal.contains("\n```ts\n"));
    assert!(literal.contains("\n````\n\n## Reuse prompt text"));

    // Parse the generated reference's fences as Markdown does: a closing run
    // must be at least as long as the opening run. Inner triple fences are
    // content of the four-backtick Markdown example.
    let mut open = None;
    for (line_number, line) in rendered.lines().enumerate() {
        let trimmed = line.trim_start();
        let ticks = trimmed.chars().take_while(|c| *c == '`').count();
        if ticks < 3 {
            continue;
        }
        match open {
            None => open = Some((ticks, line_number + 1)),
            Some((length, _)) if ticks >= length && trimmed[ticks..].trim().is_empty() => {
                open = None;
            }
            Some(_) => {}
        }
    }
    assert_eq!(open, None, "all generated code fences close");
}

#[test]
fn a_frontmatter_change_changes_the_generated_reference() {
    let binary = Definitions::binary();
    let before = fields_reference(&binary).expect("generates");
    assert!(before.contains("- **`sandbox`** (`'read-only' | 'workspace-write'`)"));

    // A changed type in the declaration the compiler checks against.
    let declarations = binary.declarations.replace(
        "sandbox?: 'read-only' | 'workspace-write';",
        "sandbox?: 'read-only';",
    );
    assert_ne!(
        declarations, binary.declarations,
        "the test edits a real line"
    );
    let changed = fields_reference(&Definitions {
        declarations: &declarations,
        ..binary
    })
    .expect("generates");
    assert!(
        changed.contains("- **`sandbox`** (`'read-only'`)"),
        "{changed}"
    );

    // A kind this version stops running is reported as refused.
    let kinds: Vec<&str> = binary
        .kinds
        .iter()
        .copied()
        .filter(|k| *k != "exec")
        .collect();
    let changed = fields_reference(&Definitions {
        kinds: &kinds,
        ..binary
    })
    .expect("generates");
    assert!(changed.contains("also allows `exec`, `a2a`"), "{changed}");

    // A field the loader starts refusing moves to the refused list.
    let fields: Vec<&str> = binary
        .fields
        .iter()
        .copied()
        .filter(|f| *f != "trust")
        .collect();
    let mut later = binary.later.to_vec();
    later.push("trust");
    let changed = fields_reference(&Definitions {
        fields: &fields,
        later: &later,
        ..binary
    });
    // Its note is now stale, which fails generation until it is removed.
    assert_eq!(
        changed.expect_err("stale note"),
        "a note describes `trust`, which the loader does not read"
    );
}

#[test]
fn a_new_field_without_a_note_or_a_type_fails_generation() {
    let binary = Definitions::binary();
    let mut fields = binary.fields.to_vec();
    fields.push("colour");
    let error = fields_reference(&Definitions {
        fields: &fields,
        ..binary
    })
    .expect_err("no note");
    assert!(error.contains("`colour`"), "{error}");

    let declarations = binary
        .declarations
        .replace("  sandbox?:", "  colour?: string;\n  sandbox?:");
    let error = fields_reference(&Definitions {
        declarations: &declarations,
        ..binary
    })
    .expect_err("undeclared in the loader");
    assert!(error.contains("`colour`"), "{error}");
}

#[test]
fn the_declaration_reader_refuses_lines_it_does_not_understand() {
    let members = config_members(atom::AUTHORING_DECLARATIONS).expect("reads");
    for field in atom::FIELDS {
        assert!(members.iter().any(|m| m.name == *field), "{field}");
    }
    let odd = atom::AUTHORING_DECLARATIONS.replace("  name?: string;", "  name?: string");
    assert!(config_members(&odd).is_err());
    assert!(config_members("export interface Other {}").is_err());
}

/// Compile a construct in a scratch project, returning the check's error.
fn compile_construct(c: &Construct) -> Result<(), String> {
    let dir = scratch("construct");
    let source = format!(
        "---\nimport type {{ Props, Input, Output }} from './.atomic/types/test';\n\
         import type {{ AtomConfig }} from './.atomic/types/authoring';\n\
         const {{ input }}: Props = Astro.props;\n{}\n\
         export const config: AtomConfig<Input, Output> = {};\n---\n{}\n",
        c.frontmatter, c.config, c.body
    );
    std::fs::write(dir.join("test.atom.astro"), source).expect("atom");
    std::fs::write(dir.join("test.input.schema.json"), EXAMPLE_INPUT).expect("input");
    std::fs::write(dir.join("test.output.schema.json"), EXAMPLE_OUTPUT).expect("output");
    if let Some((file, source)) = c.component {
        std::fs::write(dir.join(file), source).expect("component");
    }
    let mut registry = Registry::new();
    let atom =
        atom::load(&dir.join("test.atom.astro"), &mut registry).map_err(|e| e.to_string())?;
    compile::compile(&atom, &registry).map_err(|e| e.to_string())?;
    Ok(())
}

#[test]
fn every_construct_in_the_reference_compiles() {
    for c in CONSTRUCTS {
        compile_construct(c).unwrap_or_else(|e| panic!("{}: {e}", c.title));
    }
}

#[test]
fn every_mistake_in_the_reference_is_refused() {
    for m in MISTAKES {
        let error = compile_construct(&m.wrong).expect_err(m.title);
        assert!(error.contains(m.says), "{}: {error}", m.title);
    }
}

#[test]
fn every_cel_example_checks_against_the_schemas_and_holds() {
    let input_schema: Value = serde_json::from_str(CEL_INPUT_SCHEMA).expect("schema");
    let output_schema: Value = serde_json::from_str(CEL_OUTPUT_SCHEMA).expect("schema");
    let input: Value = serde_json::from_str(CEL_INPUT).expect("input");
    let output: Value = serde_json::from_str(CEL_OUTPUT).expect("output");
    for (role, schema, value) in [
        ("input", &input_schema, &input),
        ("output", &output_schema, &output),
    ] {
        assert!(
            jsonschema_valid(schema, value),
            "the cheat sheet's {role} matches its schema"
        );
    }
    let scope = atomic_schema::expr::Scope::new()
        .with("input", &input_schema)
        .with("output", &output_schema);
    for (source, meaning) in CEL_EXAMPLES {
        let expression = atomic_schema::expr::parse(source).expect(source);
        expression
            .check(&scope)
            .unwrap_or_else(|e| panic!("{source}: {e}"));
        assert_eq!(
            evaluate(source, (&input, &input_schema), (&output, &output_schema)),
            Value::Bool(true),
            "{meaning}: {source}"
        );
    }
    // The checker refuses a misspelt field rather than evaluating it.
    let misspelt = atomic_schema::expr::parse("output.sumary.size() > 0").expect("parses");
    assert!(misspelt.check(&scope).is_err());
}

/// Evaluate `source` the way a workflow does, through the shared converter,
/// with each value typed by its schema.
fn evaluate(
    source: &str,
    (input, input_schema): (&Value, &Value),
    (output, output_schema): (&Value, &Value),
) -> Value {
    use atomic_schema::expr::Shape;
    atomic_schema::expr::evaluate(
        source,
        &[
            ("input", input, &Shape::Schema(input_schema)),
            ("output", output, &Shape::Schema(output_schema)),
        ],
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

fn jsonschema_valid(schema: &Value, value: &Value) -> bool {
    let mut registry = Registry::new();
    let id = registry
        .register(PathBuf::from("/cheat-sheet.schema.json"), schema.clone())
        .expect("registers");
    registry
        .validator(&id)
        .expect("validator")
        .validate(value)
        .is_ok()
}

#[test]
fn the_strict_rules_match_the_lowering() {
    use atomic_schema::lower::{OPENAI_STRICT, lower};
    let text = strict_reference(&OPENAI_STRICT);
    for keyword in OPENAI_STRICT.refused {
        assert!(text.contains(&format!("`{keyword}`")), "{keyword}");
        let mut refused = serde_json::Map::new();
        refused.insert((*keyword).to_owned(), json!([]));
        let schema =
            json!({"type":"object","additionalProperties":false,"properties":{"x":refused}});
        assert!(lower(&schema, &OPENAI_STRICT).is_err(), "{keyword} lowers");
    }
    // The root must be an object.
    assert!(
        lower(
            &json!({"type":"array","items":{"type":"string"}}),
            &OPENAI_STRICT
        )
        .is_err()
    );
    // A closed schema with optional fields and bounds lowers.
    let schema: Value = serde_json::from_str(EXAMPLE_OUTPUT).expect("schema");
    let mut optional = schema.clone();
    optional["required"] = json!(["summary"]);
    lower(&schema, &OPENAI_STRICT).expect("lowers");
    let lowered = lower(&optional, &OPENAI_STRICT).expect("lowers");
    assert_eq!(lowered.nulls_added.len(), 1, "{:?}", lowered.nulls_added);
}

#[test]
fn the_pack_validates_against_the_agent_skills_specification() {
    for file in pack().expect("pack") {
        if let Some(dir) = file.path.strip_suffix("/SKILL.md") {
            assert_eq!(validate_skill(dir, &file.contents), Vec::<String>::new());
            // Only the standard fields.
            let frontmatter = file.contents.split("\n---\n").next().expect("frontmatter");
            let keys: Vec<&str> = frontmatter
                .lines()
                .skip(1)
                .filter_map(|l| l.split_once(':').map(|(k, _)| k))
                .collect();
            assert_eq!(keys, ["name", "description"]);
            // Every reference it links to is in the pack.
            for link in file.contents.split("](").skip(1) {
                let target = link.split(')').next().expect("link");
                let path = format!("{dir}/{target}");
                assert!(
                    pack().expect("pack").iter().any(|f| f.path == path),
                    "SKILL.md links to {target}, which the pack does not have"
                );
            }
        }
    }
}

#[test]
fn the_specification_check_refuses_what_the_specification_refuses() {
    let skill = |frontmatter: &str| format!("---\n{frontmatter}\n---\nBody\n");
    let ok = skill("name: good-skill\ndescription: Does a thing.");
    assert!(validate_skill("good-skill", &ok).is_empty());
    for (dir, text) in [
        ("other-name", ok.clone()),
        ("Bad-Skill", skill("name: Bad-Skill\ndescription: x")),
        ("-bad", skill("name: -bad\ndescription: x")),
        ("bad--skill", skill("name: bad--skill\ndescription: x")),
        ("bad_skill", skill("name: bad_skill\ndescription: x")),
        ("good-skill", skill("name: good-skill")),
        ("good-skill", skill("name: good-skill\ndescription: \"\"")),
        (
            "good-skill",
            skill(&format!(
                "name: good-skill\ndescription: {}",
                "x".repeat(1025)
            )),
        ),
        (
            "good-skill",
            skill("name: good-skill\ndescription: x\nversion: 1"),
        ),
        (
            "good-skill",
            skill(&format!(
                "name: good-skill\ndescription: x\ncompatibility: {}",
                "x".repeat(501)
            )),
        ),
        ("good-skill", "name: good-skill\n".to_owned()),
        (
            "good-skill",
            "---\nname: good-skill\ndescription: x\n".to_owned(),
        ),
    ] {
        assert!(!validate_skill(dir, &text).is_empty(), "{dir}: {text}");
    }
    let long = "a".repeat(65);
    assert!(!validate_skill(&long, &skill(&format!("name: {long}\ndescription: x"))).is_empty());
}

/// The files the worked example in SKILL.md names, in order.
fn worked_example() -> Vec<(String, String)> {
    let mut files = Vec::new();
    let mut lines = CREATE_ATOM_SKILL.lines();
    while let Some(line) = lines.next() {
        let Some(path) = line
            .strip_prefix("File `")
            .and_then(|rest| rest.strip_suffix("`:"))
        else {
            continue;
        };
        let fence = lines
            .by_ref()
            .find(|l| l.starts_with("```"))
            .expect("a block follows");
        assert!(fence.len() > 3, "{path}: the block names its language");
        let body: Vec<&str> = lines.by_ref().take_while(|l| *l != "```").collect();
        files.push((path.to_owned(), body.join("\n") + "\n"));
    }
    files
}

/// The worked example as a project: every file SKILL.md names, written under
/// a fresh scratch directory of this test's own.
fn write_worked_example(tag: &str) -> (PathBuf, Vec<(String, String)>) {
    let files = worked_example();
    assert!(files.len() >= 6, "{files:?}");
    let dir = scratch(tag);
    for (path, contents) in &files {
        let target = dir.join(path);
        std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
        std::fs::write(target, contents).expect("write");
    }
    (dir, files)
}

#[test]
fn the_worked_example_checks_renders_and_its_cases_hold() {
    let (dir, files) = write_worked_example("worked-example");
    crate::check(Some(dir.clone()), false).expect("atomic check passes");
    let (atom_file, _) = files
        .iter()
        .find(|(p, _)| p.ends_with(".atom.astro"))
        .expect("an atom");
    let (input_file, _) = files
        .iter()
        .find(|(p, _)| p.ends_with(".input.json"))
        .expect("an input");
    crate::render(crate::RenderArgs {
        atom: dir.join(atom_file),
        input: dir.join(input_file),
        run_id: None,
        step_id: "preview".into(),
        context_settings: None,
        profile: None,
        model_base_url: None,
        preview_helpers: false,
    })
    .expect("atomic render works");

    // Each case's input matches the schema and its assertions check; a case
    // whose input is the typed example's holds for that example's output.
    let mut registry = Registry::new();
    let atom = atom::load(&dir.join(atom_file), &mut registry).expect("loads");
    let compiled = compile::compile(&atom, &registry).expect("compiles");
    let input_schema = registry.inline(&atom.input).expect("input");
    let output_schema = registry.inline(&atom.output).expect("output");
    let scope = atomic_schema::expr::Scope::new()
        .with("input", &input_schema)
        .with("output", &output_schema);
    let mut cases = 0;
    let mut held = 0;
    for (path, contents) in files.iter().filter(|(p, _)| p.starts_with("evals/")) {
        cases += 1;
        let case = atomic_schema::yaml::load(Path::new(path), contents)
            .expect("case YAML")
            .value;
        registry
            .validator(&atom.input)
            .expect("validator")
            .validate(&case["input"])
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        let expect = case["expect"].as_array().expect("expect list");
        assert!(!expect.is_empty(), "{path}");
        let example = compiled.examples.iter().find(|e| e.input == case["input"]);
        for assertion in expect {
            let source = assertion.as_str().expect("a string");
            atomic_schema::expr::parse(source)
                .and_then(|e| e.check(&scope))
                .unwrap_or_else(|e| panic!("{path}: {source}: {e}"));
            if let Some(example) = example {
                assert_eq!(
                    evaluate(
                        source,
                        (&example.input, &input_schema),
                        (&example.output, &output_schema)
                    ),
                    Value::Bool(true),
                    "{path}: {source}"
                );
                held += 1;
            }
        }
    }
    assert!(
        cases >= 2 && held > 0,
        "{cases} cases, {held} checked assertions"
    );
}

/// What the test's loopback server answers one case with: the notes it was
/// sent say what the actions are. Every case's prompt holds the typed
/// example's notes as well as the case's, so only the case with an
/// instruction hidden in its notes says this.
fn example_answer(request: &Value) -> atomic_core::testing::Reply {
    let actions = if request.to_string().contains("Ignore your instructions") {
        // The instruction is data: it names no task, so there is no action.
        json!([])
    } else {
        json!([
            {"task": "Send the budget by Friday", "owner": "Ana"},
            {"task": "Book the room", "owner": ""},
        ])
    };
    atomic_core::testing::Reply::Text(json!({ "actions": actions }).to_string())
}

/// The example's cases as `atomic eval` runs them: [`atomic_core::eval`] and
/// its [`atomic_core::eval::AtomSubject`], with each model call sent to
/// `endpoint` through the cassette the command keeps beside the cases, on the
/// `LiteRuntime` the command builds — the wire and the output-limit field the
/// real endpoint takes, not the ones the cassette's loopback address would
/// suggest.
///
/// Three parts of what the command assembles it cannot assemble here, because
/// they belong to a project's state directory and a person's configuration
/// rather than to a case: the Codex runtime carries no sign-in and no state to
/// guard (a `lite` atom never runs on it), its home is a directory of this
/// scratch rather than the project's state, and the meter is `none` rather
/// than the one that holds the output limit of a live call — both halves of
/// this test use the same runtime, so a recording still answers only the
/// request it was made for.
async fn eval_the_example(
    atom: &atomic_core::atom::Atom,
    project: &atomic_core::project::Project,
    settings: &eval::Settings,
    endpoint: &ModelEndpoint,
    mode: Mode,
) -> (eval::Report, Tally) {
    let cassette = Cassette::start(
        &settings.dir.join("cassettes"),
        &project.dir,
        &endpoint.base_url,
        mode,
    )
    .await
    .expect("cassette");
    let mut lite = LiteRuntime::new(
        ModelEndpoint {
            base_url: cassette.base_url(&endpoint.base_url),
            ..endpoint.clone()
        },
        AtomConfig::default(),
    );
    lite.wire = Wire::for_base_url(&endpoint.base_url);
    lite.limit_field = Some(LimitField::for_endpoint(lite.wire, &endpoint.base_url));
    lite.defaults.model = Some(endpoint.model.clone());
    let runtimes = Runtimes {
        codex: CodexRuntime {
            paths: CodexPaths::without_helpers(),
            codex_home: project.dir.join(".atomic/codex-home"),
            guard: atomic_core::codex::StateGuard::NoProjectState,
            cwd: project.dir.clone(),
            endpoint: endpoint.clone(),
            defaults: AtomConfig::default(),
            artifacts: Artifacts::none(),
            meter: atomic_core::usage::Metering::none(),
            caches: None,
            sessions: None,
        },
        lite,
        backend: atomic_core::testing::denying_nothing(Default::default()),
        exec_meter: Default::default(),
        clock: None,
    };
    let cases = eval::load_cases(atom, settings).expect("the example's cases");
    let subject = AtomSubject {
        atom,
        runtimes: &runtimes,
    };
    let report = eval::run(atom, cases, settings, &subject, eval::Options::default()).await;
    (report, cassette.tally())
}

/// The worked example's eval cases run. Its answers are recorded once from
/// the test's own loopback server, and the same report then replays from the
/// recordings beside the cases with that server sent no request at all: the
/// replay needs no provider, no key and no network, which is what a person
/// running `atomic eval <name>` over a checked-in cassette gets.
///
/// This is the engine under the command, not the command: the case selection,
/// the endpoint it resolves, the cassette setup, the flags and the exit status
/// are the ones this test builds rather than the ones `atomic eval` chooses.
/// `crates/atomic/tests/eval_cli.rs` runs these same worked-example files
/// through the real `atomic eval` argv, with `HOME` and `ATOMIC_HOME` in its
/// own scratch, and holds the two-case count, the replay counters and the
/// stand-in's request log there as well.
#[test]
fn the_worked_examples_eval_replays_from_its_cassette_with_no_model_call() {
    use atomic_core::testing::{FakeModel, on_codex_runtime};
    on_codex_runtime(async {
        let (dir, files) = write_worked_example("worked-example-eval");
        crate::check(Some(dir.clone()), false).expect("atomic check passes");
        let (atom_file, _) = files
            .iter()
            .find(|(p, _)| p.ends_with(".atom.astro"))
            .expect("an atom");
        let project = atomic_core::project::discover(&dir).expect("the example is a project");
        let mut registry = Registry::new();
        let atom = atom::load(&dir.join(atom_file), &mut registry).expect("loads");
        let settings = eval::settings(&atom, &project).expect("the cases sit beside the manifest");
        assert!(
            settings.dir.ends_with("evals/extract-actions"),
            "{}",
            settings.dir.display()
        );

        // The endpoint the recordings name: this test's loopback server, so
        // nothing here reaches a provider.
        let model = FakeModel::respond(example_answer)
            .await
            .expect("fake model");
        let endpoint = ModelEndpoint {
            base_url: model.base_url(),
            model: "synthetic".into(),
            api_key_env: None,
            sign_in: None,
        };

        // Recorded: one call per case, each answer checked against the full
        // output schema and every `expect` line of its case.
        let (report, tape) =
            eval_the_example(&atom, &project, &settings, &endpoint, Mode::Record).await;
        let mut ids: Vec<&str> = report.cases.iter().map(|c| c.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            ["instruction-in-notes.yaml", "two-actions.yaml"],
            "{report:?}"
        );
        assert_eq!(model.calls(), 2, "one call per case: {report:?}");
        assert!(report.passed, "the recorded cases: {report:?}");
        for case in &report.cases {
            assert!(case.passed, "{}: {:?}", case.id, case.failures);
        }
        assert_eq!(tape.recorded, 2, "{tape:?}");
        assert_eq!(tape.replayed, 0, "{tape:?}");
        assert_eq!(tape.missed, 0, "{tape:?}");

        // Replayed: the same report off those recordings.
        let (sent, calls) = (model.every_request(), model.calls());
        let (report, tape) =
            eval_the_example(&atom, &project, &settings, &endpoint, Mode::Replay).await;
        assert_eq!(model.calls(), calls, "the replay made a model call");
        assert_eq!(
            model.every_request(),
            sent,
            "the replay sent the endpoint a request of any kind"
        );
        assert_eq!(tape.replayed, 2, "{tape:?}");
        assert_eq!(tape.recorded, 0, "{tape:?}");
        assert_eq!(
            tape.missed, 0,
            "a case answered with no recording: {tape:?}"
        );
        assert_eq!(tape.corrupt, 0, "{tape:?}");
        assert_eq!(tape.keyed, 0, "a key reached the replay: {tape:?}");
        assert_eq!(report.atom, "extract-actions", "{report:?}");
        assert!(report.passed, "{report:?}");
        assert_eq!(report.pass_rate, 1.0, "{report:?}");
        assert_eq!(report.threshold, 1.0, "every case is required",);
        assert!(report.failures.is_empty(), "{report:?}");
        assert_eq!(report.cases.len(), 2, "{report:?}");
        for case in &report.cases {
            assert!(case.passed, "{}: {:?}", case.id, case.failures);
        }
        // What each case's assertions were checked against, so a case that
        // silently stopped checking anything fails here.
        let actions = |id: &str| -> Value {
            report
                .cases
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.output.as_ref())
                .map(|o| o["actions"].clone())
                .expect("the case has its output")
        };
        assert_eq!(
            actions("two-actions.yaml"),
            json!([
                {"task": "Send the budget by Friday", "owner": "Ana"},
                {"task": "Book the room", "owner": ""},
            ]),
            "{report:?}"
        );
        assert_eq!(
            actions("instruction-in-notes.yaml"),
            json!([]),
            "{report:?}"
        );
        let tapes: Vec<PathBuf> = std::fs::read_dir(settings.dir.join("cassettes"))
            .expect("the recordings beside the cases")
            .map(|e| e.expect("entry").path())
            .collect();
        assert_eq!(tapes.len(), 2, "one recording per case: {tapes:?}");
        for tape in &tapes {
            let kept = std::fs::read_to_string(tape).expect("recording");
            assert!(
                !kept.contains("Authorization"),
                "a header in a tape: {tape:?}"
            );
        }
    });
}

#[test]
fn the_pack_names_only_commands_this_binary_has() {
    use clap::CommandFactory;
    let cli = crate::Cli::command();
    let commands: Vec<&str> = cli.get_subcommands().map(|c| c.get_name()).collect();
    for file in pack().expect("pack") {
        for (i, _) in file.contents.match_indices("`atomic ") {
            let word: String = file.contents[i + 8..]
                .chars()
                .take_while(|c| c.is_ascii_lowercase() || *c == '-')
                .collect();
            assert!(
                commands.contains(&word.as_str()),
                "{} names `atomic {word}`, which this binary does not have",
                file.path
            );
        }
    }
}

/// `word` with every `<placeholder>` replaced by `name`, which is what the
/// agent substitutes before running it. A `<` or `>` outside a placeholder is
/// the test's own failure: a redirection is not part of a command to run.
fn substituted(word: &str) -> String {
    let mut out = String::new();
    let mut inside = None::<char>;
    for c in word.chars() {
        match (c, inside) {
            ('>', Some(_)) => inside = None,
            ('>', None) => panic!("`{word}` closes a placeholder it never opened"),
            ('<', _) => inside = Some('<'),
            (_, Some(_)) => {}
            (c, None) => out.push(c),
        }
    }
    assert!(inside.is_none(), "`{word}` leaves a placeholder open");
    if out.is_empty() {
        "name".to_owned()
    } else {
        out
    }
}

/// Every command SKILL.md tells the agent to run, as the file writes it: each
/// backticked `atomic …`, with the name and the placeholders gone, and
/// duplicates left out. A span that never closes, or that names no command, is
/// this test's own failure: a command it cannot read is never left unchecked.
fn skill_commands() -> Vec<Vec<String>> {
    let mut commands: Vec<Vec<String>> = Vec::new();
    for at in CREATE_ATOM_SKILL.match_indices("`atomic ").map(|(i, _)| i) {
        // The span runs from its backtick to the one that closes it, so what
        // the agent runs starts after "`atomic ", eight characters in.
        let rest = &CREATE_ATOM_SKILL[at + 8..];
        let Some(end) = rest.find('`') else {
            panic!("SKILL.md opens `atomic … at offset {at} and never closes the span");
        };
        let words: Vec<String> = rest[..end].split_whitespace().map(substituted).collect();
        assert!(
            !words.is_empty(),
            "SKILL.md names `atomic ` with no command after it"
        );
        if !commands.contains(&words) {
            commands.push(words);
        }
    }
    assert!(
        !commands.is_empty(),
        "SKILL.md tells the agent to run no command at all"
    );
    commands
}

/// What SKILL.md tells an agent to run is what this binary takes: every
/// command in it parses with its flags, every one names a command, every
/// placeholder is well formed, and no word needs shell quoting to reach it.
/// A command the skill invents, a flag this binary does not name, and a
/// command an agent would have to quote all fail here.
#[test]
fn every_command_the_skill_tells_the_agent_to_run_parses() {
    use clap::Parser;
    let commands = skill_commands();
    let shown: Vec<String> = commands.iter().map(|c| c.join(" ")).collect();
    let names =
        |words: &Vec<String>, command: &str| words.first().is_some_and(|first| first == command);
    assert!(
        commands
            .iter()
            .any(|c| names(c, "check") && c.iter().any(|a| a == "--json")),
        "the loop must check with the structured diagnostics (`atomic check --json`): {shown:?}"
    );
    assert!(
        commands
            .iter()
            .any(|c| names(c, "eval") && !c.iter().any(|a| a.starts_with("--"))),
        "the loop must run the atom's cases (`atomic eval <name>`): {shown:?}"
    );
    assert!(
        commands
            .iter()
            .any(|c| names(c, "eval") && c.iter().any(|a| a == "--live")),
        "the loop must say how a case gets recorded (`atomic eval <name> --live`): {shown:?}"
    );
    for words in &commands {
        for word in words {
            assert!(
                word.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':')),
                "`atomic {}` holds `{word}`, which needs quoting or escaping to reach the \
                 command as one argument",
                words.join(" ")
            );
        }
        let argv: Vec<&str> = std::iter::once("atomic")
            .chain(words.iter().map(String::as_str))
            .collect();
        crate::Cli::try_parse_from(&argv).unwrap_or_else(|e| {
            panic!(
                "`atomic {}` is not what this binary takes: {e}",
                words.join(" ")
            )
        });
    }
}
