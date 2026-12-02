// SPDX-License-Identifier: Apache-2.0
//! Host-side compilation of captured MDX for the native renderer.
//! Only the bundled compiler runs here. Authored ESM runs later, in the renderer.
use crate::helper_runtime::{self, Captured};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const ENTRY: &str = "atomic-helper:///mdx-compiler.mjs";
const COMPILER: &str = include_str!("../assets/mdx-compiler.mjs");

/// Build the entry for a standalone MDX agent using only packaged dependencies.
pub fn standalone(
    filename: &str,
    source: &str,
) -> anyhow::Result<crate::renderer_child::Bootstrap> {
    let mut url = url::Url::parse("atomic-renderer:///agent/")?;
    url.path_segments_mut()
        .expect("hierarchical renderer URL")
        .pop_if_empty()
        .push(filename);
    let url = url.to_string();
    let bindings = BTreeMap::from([
        (
            "react/jsx-runtime".into(),
            "atomic-renderer:///builtin/jsx.js".into(),
        ),
        (
            "@atomic/tsx".into(),
            "atomic-renderer:///builtin/sdk.js".into(),
        ),
        ("zod".into(), "atomic-renderer:///builtin/zod.js".into()),
    ]);
    let compiled = compile(&url, source, &bindings)?;
    let mut modules: BTreeMap<String, String> =
        serde_json::from_str(include_str!("../assets/mdx-runtime.json"))?;
    // Keep all author data in JSON string literals, including unusual filenames.
    let entry = "atomic-renderer:///main.js".to_owned();
    let main = format!(
        "import Content from {};\nimport {{renderMdx}} from 'atomic-renderer:///builtin/sdk.js';\n\
         const settled = await renderMdx(Content, process.env.JOURNAL, Number(process.env.EPOCH), globalThis.__atomicChannel);\n\
         globalThis.__atomicChannel.send({{settled}});",
        serde_json::to_string(&url)?,
    );
    modules.insert(entry.clone(), main);
    modules.insert(url.clone(), compiled.code);
    Ok(crate::renderer_child::Bootstrap {
        entry,
        modules,
        env: BTreeMap::from([("NODE_ENV".into(), "production".into())]),
        source_maps: BTreeMap::from([(url, serde_json::to_string(&compiled.map)?)]),
    })
}

/// Lower the MDX modules in a captured graph before sending it to the renderer.
/// Other modules already contain JavaScript. Each module has its own resolved
/// import bindings, so two importers may use different versions of a package.
pub fn prepare(
    mut graph: crate::renderer_child::Bootstrap,
    bindings: &BTreeMap<String, BTreeMap<String, String>>,
) -> anyhow::Result<crate::renderer_child::Bootstrap> {
    let empty = BTreeMap::new();
    for (url, source) in &mut graph.modules {
        if url.ends_with(".mdx") {
            let compiled = compile(url, source, bindings.get(url).unwrap_or(&empty))?;
            graph
                .source_maps
                .insert(url.clone(), serde_json::to_string(&compiled.map)?);
            *source = compiled.code;
        }
    }
    Ok(graph)
}

/// An ES module and its original static imports (including the generated JSX
/// runtime). The source map refers to the supplied logical source name.
#[derive(Debug, serde::Deserialize)]
pub struct CompiledMdx {
    /// Emitted JavaScript with host-supplied specifiers substituted.
    pub code: String,
    /// Distinct original static specifiers, in emission order.
    pub imports: Vec<String>,
    /// The version 3 source map for the emitted module.
    pub map: Value,
}

/// Compile captured text in a bounded child. The host can supply resolved
/// specifiers for this particular module. Other imports keep their spelling
/// and are still subject to the renderer's captured-module resolver.
pub fn compile(
    logical_name: &str,
    source: &str,
    bindings: &BTreeMap<String, String>,
) -> anyhow::Result<CompiledMdx> {
    let compiled = helper_runtime::invoke_mdx_compiler(&json!([logical_name, source, bindings]))?;
    Ok(serde_json::from_value(compiled)?)
}

/// The child constructs the trusted compiler graph from its own executable.
pub(crate) fn compiler_module() -> Captured {
    Captured {
        entry: ENTRY.to_owned(),
        modules: BTreeMap::from([(ENTRY.to_owned(), COMPILER.to_owned())]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_imports_reexports_and_jsx_without_evaluating_authored_code() {
        let source = r#"import { Tool } from "@atomic/tsx"
export { observation } from "./data.js"
export const deferred = (() => { throw new Error("must run only in renderer") })()

<Tool />

Check the weather.
"#;
        let bindings = BTreeMap::from([
            (
                "react/jsx-runtime".into(),
                "atomic-renderer:///jsx.mjs".into(),
            ),
            ("@atomic/tsx".into(), "atomic-renderer:///sdk.mjs".into()),
        ]);
        let compiled = compile("weather.mdx", source, &bindings).expect("compile captured MDX");
        assert_eq!(
            compiled.imports,
            ["react/jsx-runtime", "@atomic/tsx", "./data.js"]
        );
        assert!(
            compiled
                .code
                .contains("from \"atomic-renderer:///jsx.mjs\"")
        );
        assert!(
            compiled
                .code
                .contains("from \"atomic-renderer:///sdk.mjs\"")
        );
        assert_eq!(compiled.map["sources"], json!(["weather.mdx"]));
        assert!(
            !compiled.map["mappings"]
                .as_str()
                .expect("source mappings")
                .is_empty()
        );
    }

    #[test]
    fn weather_example_imports_the_sdk_schema_and_jsx_runtime() {
        let source = include_str!("../../../atomal/examples/weather/weather.mdx");
        let weather =
            compile("weather.mdx", source, &BTreeMap::new()).expect("compile weather.mdx");
        assert_eq!(weather.imports, ["react/jsx-runtime", "@atomic/tsx", "zod"]);
        assert_eq!(weather.map["sources"], json!(["weather.mdx"]));
    }

    #[test]
    fn reports_invalid_mdx_at_the_authored_source() {
        let error = compile("broken.mdx", "<Tool>\n", &BTreeMap::new())
            .expect_err("broken MDX should fail compilation")
            .to_string();
        assert!(error.contains("broken.mdx:1:1"), "{error}");
        assert!(error.contains("Expected a closing tag"), "{error}");
    }
}
