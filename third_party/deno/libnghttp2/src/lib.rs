#![allow(bad_style)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(non_upper_case_globals)]

// atomic: bindgen 0.71.1's output for nghttp2 1.68.0 on
// x86_64-unknown-linux-gnu, checked in so the build needs no libclang. It
// uses only fixed-width and pointer-sized types (enums as consts), so it
// serves 64-bit Linux and macOS; Windows needs its own check.
include!("bindings.rs");
