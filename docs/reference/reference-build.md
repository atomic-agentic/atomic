# Reference build

The v0.4 integration branch started from the v0.3 release merge
`48fbdf81e9526d80cc25d0bc251c598c3a0da693` and includes the source commit
tagged [v0.3.0](https://github.com/atomic-agentic/atomic/releases/tag/v0.3.0),
`ed7b23a446e011e3459d685cff30e62d082f73e8`. The published tag includes the
final PTY exit-output fix. Both commits have the same workspace dependency
pins. The native renderer and recovery tests use the Codex, durare, SQLite,
and V8 pins below.

## Toolchain and forks

| Pin | Reference build | Source |
| --- | --- | --- |
| Rust | `1.95.0` with `clippy`, `rustfmt`, and `rust-src` | [rust-toolchain.toml](../../rust-toolchain.toml), [deps/codex.toml](../../deps/codex.toml) |
| Codex | `https://github.com/atomic-agentic/codex`, branch `atomic`, rev `6934354454146b75681717b01b9f2ab1e31f8c7f`, based on upstream tag `rust-v0.169.0` at `d32063f96c2dff1dc96af839b3952abb6acfeda4` | [deps/codex.toml](../../deps/codex.toml), [deps/forks.toml](../../deps/forks.toml), [Cargo.toml](../../Cargo.toml) |
| durare | `https://github.com/atomic-agentic/durare`, branch `atomic`, rev `51e19b5068f1ececcc9599d8bfc2a04157ff7f10`, based on upstream rev `0994da0d6425c575ad4192353399c0eb8085b68a` | [deps/forks.toml](../../deps/forks.toml), [Cargo.toml](../../Cargo.toml), [Cargo.lock](../../Cargo.lock) |

| Other fork | Repository | Revision | Source |
| --- | --- | --- | --- |
| sqlx | `https://github.com/transact-rs/sqlx` | `10462fa4414c6c7f1ed1d39bb31678e3b726878c` | [deps/forks.toml](../../deps/forks.toml) |
| astro-oxc | `https://github.com/withastro/oxc` | `e5e100abf1afb9a79ae22f97de32befe4b925d5d` | [deps/forks.toml](../../deps/forks.toml) |
| rusty_v8 | `https://github.com/openai-oss-forks/rusty_v8.git` | `90a65f887a0c0f048f3784afbcb320b373c8a2e0` | [deps/forks.toml](../../deps/forks.toml) |
| crossterm | `https://github.com/openai-oss-forks/crossterm` | `ed1cdab335221515706178d68495bba2aed1924f` | [deps/forks.toml](../../deps/forks.toml) |
| tokio-tungstenite | `https://github.com/openai-oss-forks/tokio-tungstenite` | `7447c427513cfe685f236e1ac0513c4ea3dd9c0b` | [Cargo.toml](../../Cargo.toml), [Cargo.lock](../../Cargo.lock) |
| tungstenite | `https://github.com/openai-oss-forks/tungstenite-rs` | `bc589d684755a8c02da0fc7e58d0861cbfc306f1` | [Cargo.toml](../../Cargo.toml), [Cargo.lock](../../Cargo.lock) |

## V8

Atomic links one V8 build through the `v8` crate at `152.2.0` from the
rusty_v8 fork above. It links the corresponding upstream prebuilt library.
The archive and generated bindings have pinned hashes for each supported
target in the V8 manifest. That manifest records `v8x` `149.4.0-rc.4` as a
locked but unbuilt alternative behind the disabled `quickjs` feature.
[Cargo.toml](../../Cargo.toml), [Cargo.lock](../../Cargo.lock),
[deps/v8.toml](../../deps/v8.toml), [deps/README.md](../../deps/README.md#one-v8).

The Astro compiler worker and captured helpers use `deno_core` `0.413.0`
through the vendored `deno_v8` `0.5.0` binding layer. Atomic carries both
crates under `third_party/deno` with the changes that move them onto
`v8` `152.2.0`. The compiler and helper isolates omit Deno's runtime I/O
extensions. On Unix, `exec.script` uses the embedded, permission-checked
`deno_runtime` `0.268.0` on the same V8.
[Cargo.toml](../../Cargo.toml), [Cargo.lock](../../Cargo.lock),
[third_party/deno/README.md](../../third_party/deno/README.md).

The v0.4 native renderer uses a separate `deno_core` isolate with Atomic's
host channel. The React console renders its page shells through the
existing captured helper.
[Renderer child](../../crates/atomic-core/src/renderer_child.rs),
[Console pages](../../crates/atomic/src/console/web.rs).

## SQLite

`libsqlite3-sys` `0.39.1` from crates.io compiles the bundled SQLite C
library. The workspace enables `sqlite-bundled` on SQLx. The `sqlx` facade
resolves to `0.9.0` from crates.io, and its patched `sqlx-sqlite` driver
resolves to `0.9.0` from the SQLx fork above. The driver depends on the
single locked `libsqlite3-sys`.
[Cargo.toml](../../Cargo.toml), [Cargo.lock](../../Cargo.lock),
[deps/README.md](../../deps/README.md).

| SQLite consumer | Path to the shared library | Source |
| --- | --- | --- |
| SQLx | `sqlx` → `sqlx-sqlite` → `libsqlite3-sys` | [Cargo.lock](../../Cargo.lock) |
| Codex state store | `codex-state` uses the SQLx SQLite driver and also depends directly on the same `libsqlite3-sys` | [Cargo.lock](../../Cargo.lock) |
| Atomic work graph | `atomic-agentic-graph` opens its SQLite store through SQLx | [crates/atomic-graph/Cargo.toml](../../crates/atomic-graph/Cargo.toml), [crates/atomic-graph/src/sqlite.rs](../../crates/atomic-graph/src/sqlite.rs) |
| Durable execution | `atomic-agentic-durable` uses the SQLite-enabled durare fork, which uses the same SQLx driver | [crates/atomic-durable/Cargo.toml](../../crates/atomic-durable/Cargo.toml), [Cargo.toml](../../Cargo.toml), [Cargo.lock](../../Cargo.lock) |

Run `scripts/lock-check.sh sqlite` to check that the workspace lockfile
resolves one native SQLite provider, `libsqlite3-sys`. The lockfile also
records rusqlite's target-specific `sqlite-wasm-rs` dependency for WebAssembly.
Run `scripts/lock-check.sh v8` to check
the V8 entries against the manifest.
[scripts/lock-check.sh](../../scripts/lock-check.sh), [deps/v8.toml](../../deps/v8.toml).
