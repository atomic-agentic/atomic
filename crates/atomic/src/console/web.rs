// SPDX-License-Identifier: Apache-2.0

//! Embedded React modules. The console uses the capability-free Deno helper
//! process to render its fixed page shells once, without project data.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use atomic_core::helper_runtime::{self, Captured, Clock, Limits};
use deno_ast::{JsxAutomaticOptions, JsxRuntime, MediaType, ParseParams};
use include_dir::{Dir, File};
use tokio::sync::OnceCell;

use super::ASSETS;

const PREFIX: &str = "atomic-helper:///";
const JAVASCRIPT: &str = "text/javascript; charset=utf-8";
const RUNTIME: &str = "modules/vendor/react/jsx-runtime";
const ROUTES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/console/server/routes.json"
));

pub(super) fn routes() -> &'static [String] {
    static PARSED: OnceLock<Vec<String>> = OnceLock::new();
    PARSED.get_or_init(|| serde_json::from_str(ROUTES).expect("packaged console route manifest"))
}

pub(super) fn module_file(name: &str) -> Option<&'static File<'static>> {
    if !name.starts_with("modules/") {
        return None;
    }
    let path = if name == RUNTIME {
        "modules/vendor/react/jsx-runtime.js"
    } else {
        name
    };
    ASSETS.get_file(path)
}

fn compile(name: &str, file: &File<'_>) -> anyhow::Result<String> {
    let source = file
        .contents_utf8()
        .ok_or_else(|| anyhow::anyhow!("{name} is not UTF-8"))?;
    let specifier = url::Url::parse(&format!("{PREFIX}{name}"))?;
    let media_type = MediaType::from_specifier(&specifier);
    if !matches!(media_type, MediaType::TypeScript | MediaType::Tsx) {
        return Ok(source.to_owned());
    }
    let parsed = deno_ast::parse_module(ParseParams {
        specifier,
        text: source.into(),
        media_type,
        capture_tokens: false,
        scope_analysis: false,
        maybe_syntax: None,
    })?;
    Ok(parsed
        .transpile(
            &deno_ast::TranspileOptions {
                jsx: Some(JsxRuntime::Automatic(JsxAutomaticOptions {
                    development: false,
                    import_source: Some("/modules/vendor/react".into()),
                })),
                ..Default::default()
            },
            &deno_ast::TranspileModuleOptions::default(),
            &deno_ast::EmitOptions {
                source_map: deno_ast::SourceMapOption::None,
                ..Default::default()
            },
        )?
        .into_source()
        .text)
}

fn files<'a>(dir: &'a Dir<'a>, out: &mut Vec<&'a File<'a>>) {
    out.extend(dir.files());
    for child in dir.dirs() {
        files(child, out);
    }
}

fn compiled() -> anyhow::Result<&'static BTreeMap<String, String>> {
    static CACHE: OnceLock<Result<BTreeMap<String, String>, String>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let build = || -> anyhow::Result<BTreeMap<String, String>> {
                let mut embedded = Vec::new();
                let dir = ASSETS
                    .get_dir("modules")
                    .ok_or_else(|| anyhow::anyhow!("missing embedded console modules"))?;
                files(dir, &mut embedded);
                let mut modules = BTreeMap::new();
                for file in embedded {
                    let name = file.path().to_str().expect("packaged path in UTF-8");
                    modules.insert(name.to_owned(), compile(name, file)?);
                }
                Ok(modules)
            };
            build().map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error}"))
}

pub(super) async fn browser_module(
    file: &'static File<'static>,
) -> anyhow::Result<(&'static str, &'static str)> {
    let name = file.path().to_str().expect("packaged path in UTF-8");
    let source = tokio::task::spawn_blocking(move || {
        compiled()?
            .get(name)
            .map(String::as_str)
            .ok_or_else(|| anyhow::anyhow!("console module {name} is missing"))
    })
    .await??;
    Ok((source, JAVASCRIPT))
}

fn render() -> anyhow::Result<BTreeMap<String, String>> {
    // The server entry uses the same imports and JSX transform as the browser.
    // Its URL is relative to those modules, but its source is private.
    let entry = "modules/server.tsx";
    let mut modules = BTreeMap::new();
    for (name, source) in compiled()? {
        if matches!(
            name.as_str(),
            "modules/client.tsx"
                | "modules/vendor/react-dom-client.js"
                | "modules/vendor/scheduler.js"
        ) {
            continue;
        }
        let name = name
            .strip_suffix(".js")
            .filter(|prefix| *prefix == RUNTIME)
            .unwrap_or(name);
        modules.insert(format!("{PREFIX}{name}"), source.clone());
    }
    for (name, path) in [
        (entry, "server/server.tsx"),
        ("server/react-dom-server.js", "server/react-dom-server.js"),
    ] {
        let file = ASSETS
            .get_file(path)
            .ok_or_else(|| anyhow::anyhow!("missing embedded console module {path}"))?;
        modules.insert(format!("{PREFIX}{name}"), compile(name, file)?);
    }
    let pages = helper_runtime::invoke(
        &Captured {
            modules,
            entry: format!("{PREFIX}{entry}"),
        },
        "renderPages",
        &serde_json::json!([]),
        Limits::default(),
        Clock {
            now_ms: 0.0,
            seed: [1, 2, 3, 4],
        },
    )?;
    let pages: BTreeMap<String, String> = serde_json::from_value(pages)?;
    anyhow::ensure!(
        pages.len() == routes().len() && routes().iter().all(|route| pages.contains_key(route)),
        "rendered console routes differ from the manifest"
    );
    Ok(pages)
}

pub(super) async fn page(route: &str) -> anyhow::Result<&'static str> {
    static PAGES: OnceCell<BTreeMap<String, String>> = OnceCell::const_new();
    let pages = PAGES
        .get_or_try_init(|| async { tokio::task::spawn_blocking(render).await? })
        .await?;
    pages
        .get(route)
        .map(String::as_str)
        .ok_or_else(|| anyhow::anyhow!("console route {route} is missing"))
}
