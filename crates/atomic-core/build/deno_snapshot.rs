// SPDX-License-Identifier: Apache-2.0
//! The embedded Deno runtime's startup snapshot, made at build time.
//!
//! deno_runtime's extensions ship their JavaScript as files that deno_core
//! reads from each crate's source directory when a runtime starts without a
//! snapshot, so a binary without one runs only where it was built. This
//! makes the snapshot with the same deno_runtime the binary links (a build
//! dependency of this crate) and writes `deno_snapshot.rs` into `OUT_DIR`:
//! the snapshot, and the lazily loaded extension sources it did not consume,
//! transpiled where they are TypeScript, so the binary reads no source tree
//! at run time.

use std::fmt::Write as _;
use std::path::Path;

/// Writes `OUT_DIR/deno_snapshot.rs`; any failure fails the build.
pub(crate) fn build(out: &Path) {
    let host = std::env::var("HOST").unwrap_or_default();
    let target = std::env::var("TARGET").unwrap_or_default();
    // A V8 snapshot holds code for the machine that made it, and this one is
    // made by running the build script on the host.
    assert_eq!(
        host, target,
        "the embedded Deno runtime's startup snapshot is made on the build machine, \
         so atomic builds only for that machine's own target ({host}), not {target}"
    );
    let dir = out.join("deno");
    std::fs::create_dir_all(dir.join("residual")).expect("create the snapshot directory");
    let snapshot = dir.join("runtime.snap");
    let made = deno_runtime::snapshot::create_runtime_snapshot(
        snapshot.clone(),
        deno_runtime::ops::bootstrap::SnapshotOptions::default(),
        Vec::new(),
    );
    for file in &made.files_loaded_during_snapshot {
        println!("cargo:rerun-if-changed={}", file.display());
    }
    let consumed: std::collections::HashSet<&str> = made
        .consumed_lazy_specifiers
        .iter()
        .map(String::as_str)
        .collect();
    let (mut js, mut esm) = (String::new(), String::new());
    for (index, file) in made
        .lazy_extension_files
        .iter()
        .filter(|file| !consumed.contains(file.specifier.as_str()))
        .enumerate()
    {
        println!("cargo:rerun-if-changed={}", file.path.display());
        let source = std::fs::read_to_string(&file.path).unwrap_or_else(|e| {
            panic!(
                "cannot read the Deno extension source {}: {e}",
                file.path.display()
            )
        });
        // The runtime takes residual sources as they are, so TypeScript ones
        // are transpiled here, as the snapshot does for the files it consumes.
        let (code, _) = deno_runtime::transpile::maybe_transpile_source(
            deno_core::FastString::from(file.specifier.clone()),
            deno_core::FastString::from(source),
        )
        .unwrap_or_else(|e| panic!("cannot transpile {}: {e}", file.specifier));
        let path = dir.join("residual").join(format!("{index}.js"));
        std::fs::write(&path, code.as_str()).expect("write a residual Deno source");
        let entry = format!("    ({:?}, include_str!({:?})),\n", file.specifier, path);
        match file.kind {
            deno_runtime::snapshot::LazyExtensionFileKind::Js => js.push_str(&entry),
            deno_runtime::snapshot::LazyExtensionFileKind::Esm => esm.push_str(&entry),
        }
    }
    let mut code = String::new();
    writeln!(
        code,
        "/// deno_runtime's startup snapshot, made by the build script.\n\
         pub(crate) static SNAPSHOT: &[u8] = include_bytes!({snapshot:?});"
    )
    .expect("format");
    writeln!(
        code,
        "/// Lazily loaded extension scripts the snapshot did not consume.\n\
         pub(crate) static RESIDUAL_JS: &[(&str, &str)] = &[\n{js}];"
    )
    .expect("format");
    writeln!(
        code,
        "/// Lazily loaded extension modules the snapshot did not consume.\n\
         pub(crate) static RESIDUAL_ESM: &[(&str, &str)] = &[\n{esm}];"
    )
    .expect("format");
    std::fs::write(out.join("deno_snapshot.rs"), code).expect("write deno_snapshot.rs");
}
