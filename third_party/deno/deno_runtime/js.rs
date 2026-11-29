// Copyright 2018-2026 the Deno authors. MIT license.

// atomic: only a snapshot build reads 99_main.js from disk, so only it
// records where the file is; any other build holds no build-machine path
// (deno_core's `snapshot_sources`).
#[cfg(feature = "snapshot")]
pub static PATH_FOR_99_MAIN_JS: &str =
  concat!(env!("CARGO_MANIFEST_DIR"), "/js/99_main.js");
#[cfg(not(feature = "snapshot"))]
pub static PATH_FOR_99_MAIN_JS: &str = "\0atomic: not on disk/js/99_main.js";
