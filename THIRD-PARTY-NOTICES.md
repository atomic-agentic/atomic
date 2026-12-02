# Third-party notices

atomic is licensed under the Apache License, Version 2.0. It depends on, links
or reimplements the projects below. Each keeps its own licence. Where a project
is used from a fork, both the upstream and the fork are listed, with the
revision atomic pins.

This file covers the projects atomic is built around. The complete list of
crates in a release binary, with their licences, is in that release's software
bill of materials.

## OpenAI Codex

- Upstream: <https://github.com/openai/codex>
- Licence: Apache License 2.0
- Copyright 2025 OpenAI
- Use: atomic depends on Codex's Rust crates (`codex-rs`) at the revision in
  [`deps/codex.toml`](deps/codex.toml), and links them into the `atomic`
  binary. Codex's NOTICE is reproduced in this repository's [NOTICE](NOTICE).
  Codex's NOTICE credits code derived from Ratatui (MIT, Copyright (c)
  2016-2022 Florian Dehau, Copyright (c) 2023-2025 The Ratatui Developers).

## atomic's fork of Codex

- Fork: <https://github.com/atomic-agentic/codex>
- Licence: Apache License 2.0, unchanged from upstream
- Use: the upstream release tag in [`deps/codex.toml`](deps/codex.toml) plus
  changes to process handling, the app-server, networking and platform
  sandboxes. The fork changes are recorded in [`deps/README.md`](deps/README.md)
  and [`deps/forks.toml`](deps/forks.toml).

## durare

- Upstream: <https://github.com/SamuelXing/durare>
- Licence: MIT OR Apache-2.0
- Copyright (c) 2026 durare contributors
- Use: atomic's durable-execution engine, linked into the `atomic` binary.

## atomic's fork of durare

- Fork: <https://github.com/atomic-agentic/durare>
- Licence: MIT OR Apache-2.0, unchanged from upstream
- Use: durare ported to sqlx 0.9 so that it links with Codex's SQLite stack.
  On SQLite a transactional step that may write begins `IMMEDIATE`, so its
  body runs once; a body's lock conflicts are capped at ten in a row; and
  conflict retries are logged.
  The upstream revision the fork starts from is recorded in the fork's README.

## sqlx, and the fork Codex uses

- Upstream: <https://github.com/launchbadge/sqlx>
- Fork: <https://github.com/transact-rs/sqlx>, the source Codex patches in for
  `sqlx-core` and `sqlx-sqlite` (revision in [`deps/README.md`](deps/README.md))
- Licence: MIT OR Apache-2.0
- Use: database access for durare and atomic. atomic uses the same fork, at the
  same revision, for `sqlx-postgres`.

## beads

- Upstream: <https://github.com/gastownhall/beads>
- Licence: MIT
- Copyright (c) 2025 Beads Contributors
- Use: atomic's work graph is a new implementation, in Rust, of the core of
  beads' design: items, dependencies, claims and the ready queue. It contains
  no beads source code. atomic does not ship a program named `bd`.

## rig-core

- Upstream: <https://github.com/0xPlaygrounds/rig> (crate `rig-core`, 0.46)
- Licence: MIT
- Copyright (c) 2024, Playgrounds Analytics Inc.
- Use: part of atomic's redaction module,
  [`crates/atomic-redact/src/redact.rs`](crates/atomic-redact/src/redact.rs), is
  adapted from rig-core's `src/redact.rs`: the finder for secrets of a known
  format, that is its table of provider key prefixes (in its order, which
  atomic extends), its JSON Web Token scan, its AWS access key ID check, its
  private key block finder and its rule for where a token may start. Some of
  the fixtures in atomic's redaction tests come from rig-core's tests.
  atomic does not depend on rig-core.

## Deno's runtime crates

- Upstream: <https://github.com/denoland/deno> (`libs/core`, `libs/deno_v8`,
  `runtime` and `ext/*`, published as the crates `deno_core` 0.413.0,
  `deno_v8` 0.5.0, `deno_runtime` 0.268.0 and the extension crates of the
  same release)
- Licence: MIT
- Copyright 2018-2026 the Deno authors
- Use: atomic embeds V8 through `deno_core`, and runs scripts on
  `deno_runtime` and its extensions, all linked into the `atomic` binary.
  Twenty-one crates are vendored in [`third_party/deno`](third_party/deno/README.md)
  with atomic's changes: the `libs/core`, `libs/deno_v8` and `ext/node`
  changes of denoland/deno pull request 36665, which move them to the V8
  Codex pins; a `deno_runtime` trimmed to the extensions atomic uses; and
  dependency versions moved to those atomic and Codex lock; and
  `deno_permissions` with refusals that name the atom's declaration and a
  policy for resolved addresses. That README lists
  each crate's crates.io checksum and change. `serde_v8`, `deno_ops`,
  `deno_resolver`, the npm crates and the other Deno
  crates they use come unmodified from crates.io.

## libnghttp2 and nghttp2

- Upstream: <https://github.com/denoland/deno> (`libs/libnghttp2`, the crate
  `libnghttp2` 1.68.0), which bundles nghttp2 1.68.0
  (<https://github.com/nghttp2/nghttp2>)
- Licence: the crate is Apache License 2.0; nghttp2 is MIT, Copyright (c)
  2012, 2014, 2015, 2016 Tatsuhiro Tsujikawa and Copyright (c) 2012, 2014,
  2015, 2016 nghttp2 contributors
- Use: the HTTP/2 library behind `node:http2` in the embedded Deno runtime,
  linked into the `atomic` binary. Vendored in
  [`third_party/deno`](third_party/deno/README.md) with only the files its
  build reads and its bindings checked in, so the build needs no libclang.

## rusty_v8, and the fork Codex uses

- Upstream: <https://github.com/denoland/rusty_v8> (crate `v8`, 152.2.0)
- Fork: <https://github.com/openai-oss-forks/rusty_v8>, the source Codex
  patches in (revision in [`deps/forks.toml`](deps/forks.toml))
- Licence: MIT; V8 itself is BSD-3-Clause
- Use: the V8 JavaScript engine, linked into the `atomic` binary as the
  prebuilt static library [`deps/v8.toml`](deps/v8.toml) pins.

## Codex's WebSocket dependencies

Codex uses [tokio-tungstenite](https://github.com/snapview/tokio-tungstenite)
0.28.0 for asynchronous WebSocket connections. The
[fork](https://github.com/openai-oss-forks/tokio-tungstenite) is licensed
under MIT. Copyright (c) 2017 Daniel Abramov and Alexey Galakhov.

Its protocol implementation is
[tungstenite](https://github.com/snapview/tungstenite-rs) 0.27.0. The
[fork](https://github.com/openai-oss-forks/tungstenite-rs) is licensed
under MIT or Apache-2.0. The MIT notice credits Alexey Galakhov, 2017,
and Jason Housley, 2016.
Both fork revisions are recorded in [the fork manifest](deps/forks.toml).

## Codex's terminal client

- Upstream: <https://github.com/openai/codex> (`codex-rs/tui`, the crate
  `codex-tui`), from the same revision as the rest of Codex (see above)
- Licence: Apache License 2.0
- Use: atomic links Codex's terminal client into the `atomic` binary,
  unmodified. It is Codex's own client and shows Codex's name. The projects
  below come with it; the SBOM lists every crate it adds, with its licence.

### crossterm, and the fork Codex uses

- Upstream: <https://github.com/crossterm-rs/crossterm> (crate `crossterm`,
  0.29.0)
- Fork: <https://github.com/openai-oss-forks/crossterm>, the source Codex
  patches in (revision in [`deps/forks.toml`](deps/forks.toml))
- Licence: MIT
- Copyright (c) 2019 Timon
- Use: the terminal client's terminal input and output.

### Ratatui

- Upstream: <https://github.com/ratatui/ratatui>
- Licence: MIT
- Copyright (c) 2016-2022 Florian Dehau, Copyright (c) 2023-2025 The Ratatui
  Developers
- Use: the terminal client's widgets and layout.

### syntect and two-face, with bat's syntaxes and themes

- Upstream: <https://github.com/trishume/syntect> (MIT, Copyright (c) 2017
  Tristan Hume, Keith Hall, Google Inc and other contributors) and
  <https://github.com/CosmicHorrorDev/two-face> (MIT OR Apache-2.0)
- Use: syntax highlighting in the terminal client. two-face embeds the
  syntax definitions and themes curated by
  [bat](https://github.com/sharkdp/bat), each under its own licence. Those
  licences, as two-face lists them, are in
  [`crates/atomic-core/assets/TWO-FACE-SYNTAXES-AND-THEMES-LICENSES.md`](crates/atomic-core/assets/TWO-FACE-SYNTAXES-AND-THEMES-LICENSES.md),
  which release archives include under `licenses/`.
- bat's NOTICE: Copyright (c) 2018-2021 bat-developers
  (https://github.com/sharkdp/bat). bat is made available under the terms of
  either the MIT License or the Apache License 2.0, at your option.

### Oniguruma

- Upstream: <https://github.com/kkos/oniguruma>, built from the copy the
  crate `onig_sys` (69.9.1) carries; the Rust bindings `onig` and `onig_sys`
  (<https://github.com/iwillspeak/rust-onig>) are MIT, Copyright (c) 2015
  Will Speak, Ivan Ivashchenko
- Licence: BSD-2-Clause
- Copyright (c) 2002-2021 K.Kosako
- Use: the regular-expression engine syntect runs, compiled into the
  `atomic` binary. Its licence is in
  [`crates/atomic-core/assets/ONIGURUMA-LICENSE.txt`](crates/atomic-core/assets/ONIGURUMA-LICENSE.txt),
  which release archives include under `licenses/`.

### Clipboard

- arboard (<https://github.com/1Password/arboard>, MIT OR Apache-2.0), and on
  Linux wl-clipboard-rs (MIT OR Apache-2.0), x11rb (MIT OR Apache-2.0) and
  wayland-rs (MIT, Copyright (c) 2015 Elinor Berger)
- Use: the terminal client's copy and paste.

The MIT License, as it applies to the projects above that use it:

> Permission is hereby granted, free of charge, to any person obtaining a copy
> of this software and associated documentation files (the "Software"), to deal
> in the Software without restriction, including without limitation the rights
> to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
> copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in
> all copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
> IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
> FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
> AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
> LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
> OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
> SOFTWARE.

## Codex's non-interactive mode

- Upstream: <https://github.com/openai/codex> (`codex-rs/exec`, the crate
  `codex-exec`), from the same revision as the rest of Codex (see above)
- Licence: Apache License 2.0
- Use: atomic links Codex's non-interactive mode into the `atomic` binary,
  unmodified, as `atomic exec`. It brings no crate the build did not already
  hold.

## Bundled Astro authoring compiler

The binary links the native Astro parser and TSX converter. The tsz checker checks the generated TypeScript against the TypeScript ES2022 library declarations. A trusted worker processes captured helper source maps.

| Package | Version | License | Upstream |
| --- | --- | --- | --- |
| TypeScript | 5.9.3 | Apache-2.0 | https://github.com/microsoft/TypeScript |
| source-map-js | 1.2.2 | BSD-3-Clause | https://github.com/7rulnik/source-map-js |

Original licenses and generated bundle notices are retained under
`crates/atomic-core/assets` and included in release archives under `licenses/`.
Compiler dependency versions and payload hashes are included in the SBOM.
The authoring worker and captured helper modules run on V8 through `deno_core` (see above). The native semantic checker is tsz 0.1.75 (Apache-2.0). Contributor-only npm dependencies are pinned in the
authoring package lockfile.

## Astro’s fork of Oxc

atomic links the Astro parser from [withastro/oxc](https://github.com/withastro/oxc)
at `e5e100abf1afb9a79ae22f97de32befe4b925d5d`, the revision used by
Astro compiler-rs v0.5.3. Oxc and the Astro fork are MIT licensed.

The native TSX converter comes from [withastro/compiler-rs](https://github.com/withastro/compiler-rs)
at `c9bf179f77439e427a98751569d2af42ff85d78c` (MIT). Its HTML and JavaScript
parsers come from [Biome](https://github.com/biomejs/biome) at
`4eadd575d6890a785998279193ceeff9d3098850` (MIT or Apache-2.0).

## Local console

The binary embeds the local console's React modules and fonts from `console/`.
Embedded Deno renders the initial page and the browser hydrates it with the
packaged React modules.

| Package or font | Version | License | Upstream |
| --- | --- | --- | --- |
| react (including the JSX runtime) | 19.3.1 | MIT | https://github.com/facebook/react |
| react-dom (including the server renderer) | 19.3.1 | MIT | https://github.com/facebook/react |
| scheduler | 0.28.0 | MIT | https://github.com/facebook/react |
| Funnel Display (@fontsource-variable/funnel-display) | 5.3.0 | OFL-1.1 | https://github.com/Dicotype/Funnel |
| Funnel Sans (@fontsource-variable/funnel-sans) | 5.3.0 | OFL-1.1 | https://github.com/Dicotype/Funnel |
| JetBrains Mono (@fontsource-variable/jetbrains-mono) | 5.3.0 | OFL-1.1 | https://github.com/JetBrains/JetBrainsMono |
| Inter (bundled Latin WOFF2) | 4.001 | OFL-1.1 | https://github.com/rsms/inter |

Licence files are kept under `crates/atomic/assets/console-licenses` and
included in release archives under `licenses/console/`. The SBOM records the
packaged npm versions and hashes of the built files. The Deno packaging task
uses `console/deno.lock` to pin its npm dependencies.

## Renderer test fixtures

The captured renderer graph and the fixture bundle under
`crates/atomic/tests/fixtures/renderer/` include these npm packages.
Their versions are pinned in `atomal/deno.lock`.

| Package | Version | License | Upstream |
| --- | --- | --- | --- |
| react (including the JSX runtime) | 19.2.0 | MIT | https://github.com/facebook/react |
| react-reconciler | 0.33.0 | MIT | https://github.com/facebook/react |
| scheduler | 0.27.0 | MIT | https://github.com/facebook/react |
| zod | 4.1.12 | MIT | https://github.com/colinhacks/zod |
| @noble/hashes | 2.0.1 | MIT | https://github.com/paulmillr/noble-hashes |

React, react-reconciler and scheduler are copyright (c) Meta Platforms, Inc.
and affiliates. Zod is copyright (c) 2025 Colin McDonnell. Noble Hashes is
copyright (c) 2022 Paul Miller. The MIT License text above applies to these
packages. The fixtures retain the upstream license notices in the captured
sources.

The native MDX path bundles `@mdx-js/mdx` and its dependencies along with
React, react-reconciler, scheduler, Zod and Noble Hashes for the renderer.
The authoring lockfile pins their versions. Their licence texts ship in
[MDX-LICENSES.txt](crates/atomic-core/assets/MDX-LICENSES.txt).
