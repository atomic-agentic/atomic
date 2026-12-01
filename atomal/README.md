# atomal: the renderer spike

This directory holds the v0.4 renderer spike. Agents are written as React components and run by a custom
renderer. Each turn is one render-and-commit cycle. The host records results in a journal so a run can
resume after a process exits.

The TypeScript renderer and its fixtures can run under plain `deno`. The renderer and host meet at one interface.

- **The renderer** runs React and agent code. It has no network, file-write or subprocess permission of its
  own. Render is pure; requests (effects, asks, claims, cancels) are issued only from the commit phase, never
  while a render that may be thrown away is in progress.
- **The host** owns everything that touches the world: the journal, claims and leases, the effect ledger,
  timers, signals, read connectors and Codex turns. The SQLite reference host is a conformance fixture
  for testing the shared protocol across processes.

`src/host.ts` is that interface. Every argument and result is a JSON value, so the same calls run in one
process or over a local channel between two. Read it before anything else here.

## Running

The dependencies are pinned exactly in `deno.json` and locked in `deno.lock`: `react` 19.2.0 and
`react-reconciler` 0.33.0 (which has no stable API, so its version is part of what is tested), `zod` and
`@std/assert`.

```sh
deno task test      # the unit, reference-host and example tests under src/, spike/, lint/ and examples/
deno task spike     # the ten spike tests, spike/test_NN_*.ts, with real worker processes (slow)
deno task check     # type-check src/, spike/, lint/ and examples/
```

The spike tests are named `test_NN_*.ts`, which Deno's default test pattern does not match, so
`deno task test` never runs them and they run only through `deno task spike` (or by naming a file). A part
that cannot run yet is registered as blocked: it is ignored and its reason is printed in its name.
`ATOMAL_KILLS` and `ATOMAL_KILL_SEED` change the number of kills and the seed of spike test 1.

Both run with `--cached-only`, so the packages must already be in the Deno cache (`deno install` once, with
the network, fills it).

React reads `NODE_ENV` when it is imported, so a process that imports React needs `--allow-env=NODE_ENV` or a
shim that defines it. A renderer child started with no permissions at all cannot import React as published.

## Status

The [native renderer tests](../crates/atomic/tests/renderer_child.rs) run the renderer in Atomic's embedded
Deno child. The [native recovery tests](../crates/atomic/tests/renderer_durare_recovery.rs) use the existing
Durare adapter and graph leases to exercise journal recovery. The Rust integration harness drives these
tests. Wiring the renderer into the production host is separate work.
