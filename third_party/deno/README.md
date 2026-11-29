# Deno's crates, carried on Codex's V8

atomic runs its Astro compiler worker and captured helpers on V8 through
`deno_core`, and scripts on Deno's runtime crates, embedded in the atomic
binary. Codex pins one V8, the `v8` crate 152.2.0 from
<https://github.com/openai-oss-forks/rusty_v8> (see the patch block in the
workspace `Cargo.toml`). The latest `deno_core` release reaches V8 through
`deno_v8` 0.5.0, which requires `v8` 150.4.0, so the published crates would
put a second V8 in the build. These directories are crates.io releases with
the changes that move them to `v8` 152.2.0, trim `deno_runtime` to the
extensions atomic uses, and keep every crate on the versions atomic and Codex
already lock.

| Crate | Version | crates.io SHA-256 |
| --- | --- | --- |
| `deno_core` | 0.413.0 | `7ad7d5294f640fd99db08c455e2453c9860b1fa728b76fbdacf0eed3e308d48a` |
| `deno_v8` | 0.5.0 | `3dfb3151dcae150420c2fe784928b0dbce8897c6d8bc4bac7b54a5565e06b288` |
| `deno_runtime` | 0.268.0 | `5502fe4bd9e1c82140b747ea8b9f67a9e2bfdcb82118171f1793a7ba0fbc493e` |
| `deno_node` | 0.198.0 | `6f52b9400885bfe667374419db2d0193909637b7b08262dd4ff9144c45b955a5` |
| `deno_node_sqlite` | 0.30.0 | `0526ace22d741272eb937027879ee5d92e94d6d0136477ee4dd7b69f5b889429` |
| `deno_crypto` | 0.274.0 | `ef31d2df277d7632c37a87bab384330a8395b8bb988666ff3719c9cf41729640` |
| `deno_node_crypto` | 0.30.0 | `9bcee339ac8d25de40d369a34be73543e989a1543464e5f5017a32188092fd6e` |
| `deno_crypto_provider` | 0.54.0 | `d40d7a3f65f5e608523af9c283abfa4f0016457a4a1c798fd220f33aefebeb75` |
| `deno_net` | 0.252.0 | `0e9f25b320adf4f748464b6b6b42d81159df0ac4a9bc77b4c72af0c687e69e25` |
| `deno_fetch` | 0.284.0 | `752387783c99f75ea6962bb88af3735baba9f4a9e66716eacd39586db0e28d99` |
| `deno_websocket` | 0.265.0 | `364d3c2165bd1db60a0a5de1937b2020a92da2b58af3c15d9af7839220aa6745` |
| `deno_inspector_server` | 0.34.0 | `16efb96840c3eb008c223111df2f1496b75434acc22108120ff5267b035829e5` |
| `deno_native_certs` | 0.3.1 | `86bc737e098a45aa5742d51ce694ac7236a1e69fb0d9df8c862e9b4c9583c5f9` |
| `deno_tls` | 0.247.0 | `a33b25abb86a9bd6cfaa9a5895a4607e14ccbb4da98ddd387804be6d40a334cd` |
| `deno_fs` | 0.170.0 | `f502b5a662cdc5a9031482ea7c50d7a16c38a65d2053fe3d73c79bd8a9817487` |
| `deno_io` | 0.170.0 | `f932d685fb9f8824ab8d001cd7a880966a996ee7f1f210089396080bf9fe7fbf` |
| `deno_process` | 0.75.0 | `74c55b2e36c7edbe0b90b9b7f9049f0d2f5aa318bde9637d1eb5767c2f309eaa` |
| `deno_subprocess_windows` | 0.55.0 | `e2955b1cfba9d2c2db3712d6939ab54b1d80867c3de0691c2de6071f7c5dd879` |
| `deno_npm_cache` | 0.79.0 | `06890eb8d717b717bd81c08be433174c0eb1ca7126b63cbe466bc911b0c82b4b` |
| `deno_permissions` | 0.119.0 | `c90594920e898c112a21f2908e7cb57233c663980f96c27837c0548eb330e065` |
| `libnghttp2` | 1.68.0 | `de061ac7dc8893bbb8b212a03444dc19f0f2f28e2be4c80dbc19aa9cc45586e5` |

The Deno crates were published from <https://github.com/denoland/deno>. They
are MIT licensed, Copyright 2018-2026 the Deno authors
([LICENSE.md](LICENSE.md), also added to each Deno crate's directory).
`libnghttp2` is Apache-2.0 (its `LICENSE`) and bundles nghttp2, which is MIT
(`nghttp2/COPYING`).

## The changes

Each change is a patch against the published crate, so `git log -p` on a
patch file shows how it moved:

- [`pr-36665.diff`](pr-36665.diff): `deno_core` and `deno_v8`, the
  `libs/core` and `libs/deno_v8` part of denoland/deno pull request 36665
  (<https://github.com/denoland/deno/pull/36665>), which bumps the `v8` crate
  to 152.2.0 and was not merged when this was vendored. `deno_v8` requires
  `v8` 152.2.0 and adds the two type aliases V8 152 needs
  (`PropertyInterceptorReturnValue`, `OwnedMicrotaskQueue`); `deno_core`
  follows the V8 152 API (`Global::open` becomes `v8::Local::new`, the
  property setter and definer interceptors take
  `PropertyInterceptorReturnValue`) and no longer passes the
  `--no-validate-asm` V8 flag; two of its tests get a 20 MiB heap instead of
  5 MiB. One hand-port: the pull request edits 13 sites in `modules/map.rs`
  that the 0.413.0 release had already moved to `modules/map/dynamic.rs`.
- [`patches/deno_core.diff`](patches/deno_core.diff), applied after
  `pr-36665.diff`: extension sources record where they are on disk only
  with the new `snapshot_sources` feature, which `deno_runtime`'s `snapshot`
  feature turns on and so only atomic-core's build script, which makes the
  startup snapshot, builds with. Every other build records a path starting
  with a NUL, which names no file, so the atomic binary holds no
  build-machine path and reads no extension source from disk.
- [`patches/deno_node.diff`](patches/deno_node.diff): the same pull
  request's `ext/node` hunk (`handle_wrap.rs`, `vm.rs`), and `rand` and
  `zstd` taken by caret rather than exact pins. `node:wasi` is left out
  (its ops and `WasiContext`): its path operations reached the file system
  through its own preopens rather than Deno's permission checks, so a
  script could make a link to anything; constructing a `WASI` throws.
- [`patches/deno_runtime.diff`](patches/deno_runtime.diff): the trim, below.
- [`patches/deno_node_sqlite.diff`](patches/deno_node_sqlite.diff):
  `rusqlite` 0.41.1, which takes the `libsqlite3-sys` 0.39 Codex pins,
  without its `session` feature (that feature runs bindgen, so libclang, at
  build time). `session_stub.rs` makes node:sqlite's `createSession()` and
  `applyChangeset()` fail with an error.
- `deno_crypto`, `deno_node_crypto`, `deno_crypto_provider`,
  `deno_npm_cache`: `aws-lc-rs` 1.18.1 and `aws-lc-sys` 0.45, Codex's, so one
  AWS-LC is built; `deno_crypto` builds WebCrypto's Argon2 on `argon2` 0.5
  (`blake2` 0.10, Codex's); `deno_node_crypto` takes `x509-parser` 0.18 and
  `yoke` 0.8; `rand` and `aes` by caret.
- `deno_net`: `x509-parser` 0.18; QUIC (`Deno.connectQuic`, `Deno.QuicEndpoint`
  and the rest of `03_quic.js`, WebTransport) and the Deno Deploy tunnel
  (`Deno.listen({ transport: "tunnel" })`) are left out with their ops, so
  `quinn` and `deno_tunnel` are not built (`deps/kept-out.toml`); an
  unknown transport now names itself in its error instead of throwing a
  `ReferenceError`.
  `deno_native_certs`:
  `rustls-native-certs` 0.8; any error loading the system's certificates
  still fails the load, as 0.7 did.
- `deno_fetch`, `deno_websocket`, `deno_inspector_server`: `hyper-util`
  0.1.20, Codex's. `deno_fetch` also refuses SOCKS proxies
  (`Deno.createHttpClient` with `socks5:` or `socks5h:`, and the SOCKS
  branch of its proxy connector): a SOCKS proxy resolves the proxy's and the
  destination's names itself, past `check_net_resolved`.
- `deno_tls`: `rustls` by caret (Codex locks 0.23.46, not the exact
  0.23.40). `deno_fs`, `deno_io`, `deno_process`,
  `deno_subprocess_windows`: `rand` and `os_pipe` by caret.
- `deno_npm_cache`: `tar` 0.4.45, Codex's, not the exact 0.4.46.
- [`patches/deno_permissions.diff`](patches/deno_permissions.diff): a
  refusal names the atom's declaration (`network.allow`, `env`,
  `runtime.deno.sys`, ...) instead of a command-line flag no one passes to
  atomic; and `ResolvedNetPolicy`, which an embedder sets on a
  `PermissionsContainer` to hold every address a name resolves to
  (`check_net_resolved`, which Deno's connect, TLS, fetch, WebSocket and
  node:net paths call) to guarded ranges that pass only where the exact
  address, with its port, is granted. The deny list cannot say that: it
  refuses a listed address even where it is granted literally, and cannot
  express IPv6 ranges. The policy judges an IPv6 address that carries an
  IPv4 one (mapped, compatible, NAT64) as that IPv4 address, and a child
  container (`create_child_permissions`) keeps its parent's.
- [`patches/libnghttp2.diff`](patches/libnghttp2.diff): `build.rs` no
  longer runs bindgen; `src/bindings.rs` is bindgen 0.71.1's output for
  nghttp2 1.68.0's `nghttp2/lib/includes/nghttp2/nghttp2.h` (SHA-256
  `d8b76c651ecae5137055ee9d31fc6a2f835e977347db6ca78592752f4439e8a2`) on
  `x86_64-unknown-linux-gnu`, with enums as constants. It uses only C integer,
  character, pointer-sized and `void` types, so it serves 64-bit Linux and
  macOS. Regenerate it whenever nghttp2 changes. Only the files the build
  reads are vendored: [`libnghttp2.keep`](libnghttp2.keep) lists them.

### The trimmed deno_runtime

Left out, with their ops, bootstrap imports and globals: webgpu, canvas,
image, ffi, napi, kv, cron, cache, webstorage, http (`Deno.serve`,
`Deno.serveHttp`, `Deno.upgradeWebSocket`), bundle and the desktop ops, and
QUIC and WebTransport from the kept `deno_net`.
Kept: webidl, web, fetch, websocket, crypto, net, tls, io, fs, os, process,
node, node_crypto, node_sqlite and the runtime's own ops (permissions,
fs_events, tty, worker_host, bootstrap, web_worker).

`worker.rs`, `web_worker.rs`, `snapshot.rs` and `snapshot_info.rs` drop the
left-out extensions from their extension lists, keeping the order of the
rest; `shared.rs` drops them from the runtime extension's dependencies;
`BootstrapOptions` loses its OpenTelemetry configuration. `90_deno_ns.js`,
`98_global_scope_*.js` and `99_main.js` lose the imports, `Deno.*` members
and globals of the left-out extensions, and the QUIC and WebTransport
members `deno_net` no longer has; `Deno.serve` throws "atomic: Deno.serve is
not available in this runtime". `99_main.js`'s path is recorded only in a
snapshot build, as `deno_core.diff` does for the extension sources.

Creating a worker (`new Worker`, `node:worker_threads`) is refused in
`op_create_worker`, since atomic builds no second runtime for one.

Kept code still names pieces of the dropped extensions, so `ops/trimmed.rs`
stands in for them:

- `deno_telemetry`: deno_fetch and deno_node's http, https and http2 load
  `ext:deno_telemetry/telemetry.ts` and `util.ts`. `js/trimmed/` keeps both,
  with tracing and metrics always off and no ops.
- `op_napi_open` (imported by deno_node's `01_require.js`) refuses: native
  addons are not available. `op_http_serve_address_override` and
  `op_http_notify_serving` (deno_node's http address override) do nothing.
- `op_read_line_prompt` (`prompt`, `confirm` and `alert` on a terminal)
  refuses, which keeps rustyline out of the build.

## Checking it

`scripts/deno-vendor-check.sh` rebuilds this directory from the `.crate`
files (their SHA-256 is above): it adds `LICENSE.md` to each Deno crate,
keeps only the paths `libnghttp2.keep` lists, applies `pr-36665.diff` and
then every patch in `patches/` in name order, and fails unless the result is byte for byte
these directories. A directory or patch the table does not pin fails it too.
CI runs it through `scripts/deno-vendor-check-test.sh`. atomic-core's build
script hashes every file of `deno_core` and `deno_v8` into the compiler and
helper runtime identities, so a run recorded on one copy does not resume its
helpers on an edited one.

`deno_core`'s own library tests pass on Codex's V8 with these changes, except
`tests::located_script_name`, which expects the source path
`libs/core/lib.rs` of the Deno repository and sees this directory's layout
instead.

## How it is used

The workspace `Cargo.toml` patches every crate in the table to its directory
in its `[patch.crates-io]` block (scripts/codex-pin.sh writes those lines
after Codex's own, from this table) and excludes `third_party` from the
workspace. scripts/lock-check.sh fails if the lockfile holds more than one
built V8.

## Upkeep

On a Deno release: vendor each crate again as published, re-apply its patch
(each relaxation may disappear when Deno moves to the same versions), and
re-check the trim against the new `deno_runtime`: the extension lists, the
JavaScript imports, the telemetry stub (which must export what
`telemetry.ts` exports at that release) and the op stand-ins (which must
cover every `ext:core/ops` name the kept extensions import; the runtime's
boot tests fail at once on a missing one). The startup snapshot is rebuilt by
atomic-core's build script.

When a `deno_core` release reaches `v8` 152.2.0 (or whatever Codex then
pins) on its own, `pr-36665.diff` and the `deno_node` hunk can go. If Codex
moves to a newer V8 before that, the same change has to be carried again
for the new version.
