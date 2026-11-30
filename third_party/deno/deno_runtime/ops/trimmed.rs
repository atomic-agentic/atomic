// Copyright 2018-2026 the Deno authors. MIT license.
//
// atomic trimmed runtime: stand-ins for the extensions this copy of
// deno_runtime leaves out (webgpu, canvas, image, ffi, napi, kv, cron, cache,
// webstorage, http, bundle, desktop, telemetry).
//
// Two kinds of stand-in are needed because the kept extensions still refer to
// pieces of the dropped ones:
//
// - `deno_telemetry`: deno_fetch's 26_fetch.js and deno_node's _http_client,
//   _http_server and http2 polyfills load `ext:deno_telemetry/telemetry.ts`
//   and `ext:deno_telemetry/util.ts`. The stub keeps those specifiers with
//   tracing and metrics permanently off and no ops behind them.
// - `deno_trimmed`: ops that kept JavaScript imports by name from
//   `ext:core/ops` (a missing name there is a link error): deno_node's
//   01_require.js imports `op_napi_open`, and its http address override
//   imports `op_http_serve_address_override` and `op_http_notify_serving`.

use deno_core::op2;
use deno_error::JsErrorBox;

deno_core::extension!(
  deno_telemetry,
  lazy_loaded_js = [dir "js/trimmed", "telemetry.ts", "util.ts"],
);

deno_core::extension!(
  deno_trimmed,
  ops = [
    op_napi_open,
    op_http_serve_address_override,
    op_http_notify_serving,
  ],
);

/// `process.dlopen` and `require("x.node")`: native addons are not available.
#[op2(fast)]
fn op_napi_open() -> Result<(), JsErrorBox> {
  Err(JsErrorBox::generic(
    "atomic: native addons (Node-API) are not available in this runtime",
  ))
}

/// deno_http's version reads DENO_SERVE_ADDRESS; this runtime never overrides
/// a server's address.
#[op2]
fn op_http_serve_address_override() -> (u8, String, u32, bool) {
  (0, String::new(), 0, false)
}

/// deno_http's version wakes the CLI's "serving" notifier; nothing listens.
#[op2(fast)]
fn op_http_notify_serving(#[smi] _kind: u32) {}
