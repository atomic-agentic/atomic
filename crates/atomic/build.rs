// SPDX-License-Identifier: Apache-2.0
//! Rebuild the binary when the embedded console's built assets change:
//! `include_dir!` does not tell Cargo which files it read.
fn main() {
    println!("cargo:rerun-if-changed=assets/console");
}
