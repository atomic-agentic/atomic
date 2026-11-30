# atomal: the renderer spike

This directory is a spike, not a product. It tests the model the next Atomic runtime rests on: agents written
as React components and run by a custom React renderer, where each turn of an agent is one render-and-commit
cycle and every result is recorded in a journal, so a run survives its process.

The spike is written in TypeScript and runs under plain `deno`. It has two halves that meet at one interface:

- **The renderer** runs React and agent code. It has no network, file-write or subprocess permission of its
  own. Render is pure; requests (effects, asks, claims, cancels) are issued only from the commit phase, never
  while a render that may be thrown away is in progress.
- **The host** owns everything that touches the world: the journal, claims and leases, the effect ledger,
  timers, signals, read connectors and Codex turns. This directory carries a reference host on SQLite, so the
  behaviour can be tested across real processes. The production host is Rust, and the same tests are meant to
  run against it.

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

Nothing here is promoted into Atomic as it stands. Code from the spike moves into the runtime only where it
meets the repository's own standards; the rest is rebuilt.
