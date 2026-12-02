# Atomic instructions for coding agents

Atomic is an agent runtime. It is moving to a new model, in which an agent is
a React component in a `.tsx` file. A custom React renderer is to run the
component tree in a child process with no permissions of its own, and the host
in the Rust `atomic` binary is to own the journal, claims and leases, effects,
timers, signals, reads and Codex turns. Each result is journaled, so after a
crash the next claimant folds the journal and renders again to resume the run.

**Status.** The Rust crates implement typed atoms and durable workflows for
v0.3. The v0.4 spike runs the TypeScript renderer from `atomal/` in the binary's
private renderer child through a Rust integration harness. The harness uses
the existing Durare adapter, graph leases and hosted Codex. The SQLite reference
host runs the shared protocol cases while native parity is being established.
Use the bead's scope to select the relevant runtime or fixture.

## Where things are

| What | Where |
| --- | --- |
| The work to do | Beads (`bd ready`) |
| User documentation and implementation status | `docs/` and `docs/reference/availability.md` |
| Rust build and dependency baseline | `docs/reference/reference-build.md` |
| Renderer, reference host and tests | `atomal/`, with the interface in `atomal/src/host.ts` and host design in `atomal/docs/` |
| Example catalog and atom authoring contract | `examples/`, checked by `tools/check_examples.py` in CI |
| Local pointers to design material | `AGENTS.local.md`, if present |

Read `AGENTS.local.md` when it exists. If a bead cites design material you
cannot find, say so before proceeding.

## Work tracking

All work is tracked with `bd` (Beads). Session hooks load `bd prime`, the full
command reference. Run it yourself if that context is missing.

```bash
bd ready                  # work with no open blocker
bd show <id>              # description, acceptance criteria, dependencies
bd update <id> --claim    # claim before starting
bd close <id> --reason "…"
bd list -l M61            # everything in one milestone
bd children <epic-id>     # the tasks under an epic
```

Phase epics contain milestone epics, which contain tasks.

- **v0.3** is the current Rust release line.
- **v0.4** delivers a coding agent that survives a crash on one machine.
  M60 establishes the baseline, M61 runs the spike's ten acceptance tests,
  and M62 through M73 build the release. After the tests pass, the owner
  alone signs the spike gate that blocks M62.
- **v1.0** is delivered in waves after v0.4.

Every bead in this phase carries `v0.4`. Each milestone uses its own label
from `M60` through `M73`.

- `phase` and `milestone` mark epics. `phase-gate` marks an owner sign-off.
- `acceptance` marks the bead whose criteria determine milestone completion.
- `spike` marks work that tests an architectural assumption.
- `decision` marks a choice reserved for the owner.
- `test`, `security`, `docs` and `benchmark` mark verification, security work,
  documentation and performance measurement, respectively.

Every milestone ends in an acceptance bead that states its acceptance test.
The milestone is done when that bead closes. A phase gate blocks the work
behind it. Honor blockers and, if a dependency is wrong, fix it and say why.

### Rules for working a bead

1. Read its acceptance criteria and the design section it cites before
   writing anything.
2. Close it only when the acceptance criteria hold and you have run the check
   that shows it. Before you report a change as ready, go through
   [Before you report a change](#before-you-report-a-change).
3. File what you discover as a new bead under the same parent, linked with
   `--deps discovered-from:<id>`, and keep the current bead to its scope.
4. The owner decides beads marked `decision` and signs phase gates. Gather
   evidence, record it on the bead and stop there.
5. Do not use `bd edit` (it opens an editor). Use `bd update` flags.

## Architecture rules

### v0.4 renderer and host (`atomal/`)

- **Render is pure.** Render describes the prompt and intended requests from
  state. Issue requests only from the commit phase of the attached tree.
- **Keep journal writers distinct.** The renderer appends only what it
  computed. The host appends proposals and events from outside the renderer
  in the same transaction as the related host state.
- **Check the epoch on every append in the write transaction.** Refuse a
  stale renderer claim before acknowledging even a duplicate. For host-owned
  completions, check the persisted work record and read the current epoch
  under the transaction.
- **The host validates every request independently of renderer claims.** Use
  stable request keys to recover recorded outcomes. The separate `Operator`
  interface uses human authority for gate decisions and admin actions.
- **Deny network, file writes, subprocesses and environment access in the
  production renderer child.** Supply bootstrap values explicitly. Keep
  private reads, credentials and I/O on the host. Use short transactions.
- **Treat the spike as a reference.** Nothing in `atomal/` is promoted into
  the binary as it stands. Use its tests to verify the production contract.
  The renderer restores its journal view through the host. Use the existing durable runtime
  for workflow checkpoints and restart, and the existing graph store for claim authority.

### Existing runtime (Rust crates)

- **One Cargo workspace, one binary.** Crates: `atomic-core`, `atomic-durable`,
  `atomic-atoms`, `atomic-graph`, `atomic-schema`, `atomic-exec`, `atomic-host`,
  `atomic-napi` (`cdylib`), `atomic-artifact`, `atomic-compiler`, `atomic-git`,
  `atomic-network`, `atomic-redact` and the `atomic` binary. Their packages are
  named `atomic-agentic-*` (the binary's is `atomic-agentic`); the workspace
  aliases them to the short names used in code, so pass the package name to
  `cargo -p`.
- **Codex only behind `atomic-core`.** Depend on the Codex crates at one pinned
  git rev. Keep Atomic's fork to the small, upstreamable patches documented in
  `deps/README.md`. The workspace copies Codex's `[patch.crates-io]` block.
- **durare only behind the `DurableRuntime` trait** in `atomic-durable`. No
  other crate names durare.
- **Runners only behind `ExecutionBackend`** in `atomic-exec`, even when the
  control plane and the runner share a process.
- **Link one SQLite and one V8 build.** Keep the shared SQLite provider and
  the built V8 version at the pins recorded in the reference build.
- **Steps never nest.** An atom's turn, its reviewers and each repair round
  are sibling steps composed in workflow code.
- **No database transaction stays open across a model turn.** A turn
  checkpoints a private candidate; a short transaction publishes it.
- **Steps run at least once.** Anything outside the step's own checkpoint
  must be idempotent, deduplicated by a stable key, reconcilable, or parked as
  `outcome_unknown`. A gate authorizes an effect; it does not deduplicate it.
- **atomic makes git commits, outside the sandbox.** A worktree an atom wrote
  to is untrusted input: run git there with hooks, drivers, signing and pagers
  off.
- **Declarative atoms interpret frontmatter and templates; only captured
  helper modules execute, one fresh capability-free isolate per call.**
  `.atom.astro` files use the bundled parser and a bounded TypeScript-shaped
  AST interpreter. Helpers run in a capability-free V8 isolate embedded through
  `deno_core`, behind `atomic_core::helper_runtime`, with no host operations,
  Rust-enforced limits and the step's recorded clock. A result is as trusted as
  its least trusted argument. Workflow mappings remain CEL. JSON Schema stays
  the runtime contract.
- **JSON Schema is the contract.** atomic validates every model output and
  tool argument against the full schema itself.
- **Runtime state never lives in the source tree.** It goes in the per-project
  state directory.
- **Gate decisions and admin actions come only from a human credential,**
  never from a model tool call or an atom's shell.

## Build and test

### Rust crates

Build and test inside the development container, through `scripts/dev.sh`. It
runs any command in a pinned image with the toolchain Codex pins (Rust 1.95.0),
under memory, CPU and time limits, and starts a throwaway database for tests.
[docs/development.md](docs/development.md) covers its settings.

```bash
scripts/dev.sh cargo build --workspace --locked
scripts/dev.sh cargo test --workspace --locked --no-fail-fast
scripts/dev.sh cargo test --workspace --locked --features atomic-agentic/postgres-tests
scripts/dev.sh cargo fmt --all --check
scripts/dev.sh cargo clippy --workspace --all-targets --locked -- -D warnings
scripts/dev.sh cargo clippy --workspace --all-targets --locked --features atomic-agentic/postgres-tests,atomic-agentic/sandbox-tests -- -D warnings
scripts/dev.sh cargo test -p atomic-agentic-core --lib --features fake-model   # one crate
```

CI runs the same build, fmt, clippy and tests, plus these checks, on Linux
for every push to main, pull request and merge group. macOS runs on pushes to
main and on manual main runs with the `macos` input. Run everything locally
first. These checks also run locally:

```bash
scripts/codex-pin.sh check     # the [patch] block and toolchain match deps/codex.toml
scripts/forks-check.sh         # each fork in deps/forks.toml resolves at its pinned rev
scripts/lock-check.sh          # crates shared with Codex keep Codex's locked versions
scripts/lock-check-test.sh     # exercise the one-V8 and git-source rules on small lockfiles
scripts/v8-archive-test.sh     # a tampered V8 archive or binding, or an unpinned target, is refused
scripts/deno-vendor-check.sh   # third_party/deno is the pinned crates.io releases plus atomic's patches
scripts/dev.sh scripts/lock-check.sh v8-built   # each V8 version deps/v8.toml lists as unbuilt stays out of the build
scripts/dev.sh scripts/lock-check.sh kept-out   # no crate deps/kept-out.toml lists is in the build graph
scripts/dev.sh scripts/lock-resolves.sh   # a fresh resolution keeps Codex's libsqlite3-sys
scripts/dev.sh cargo deny --locked check bans licenses sources   # deny.toml
scripts/dev.sh scripts/deny-targets-test.sh   # deny.toml checks every release target, Windows-only crates included
scripts/dev.sh scripts/sbom.sh # the SBOM lists every fork at its pin
```

The Codex pin, the forks and the lockfile exceptions are recorded under
`deps/`; change them there and let the checks tell you what else must move.
Release builds and packaging are described in `docs/development.md`.

### Renderer spike

Run from `atomal/` with `DENO_DIR` pointing to a cache containing the locked
dependencies. Both tasks use `--cached-only`. Use the same flag for direct
test invocations and report missing packages when working offline.

```bash
deno task test
deno task check
deno fmt --check src spike
```

## Testing rules

- **A suite that cannot reach its backend fails. It never skips.**
- **Rust durability and repair tests use the scripted fake model** and count
  model calls. Tests need no provider and no network.
- **A control is tested by removing it:** switch the control off once and see
  its test fail.
- **Port a behavioural test before the code it describes,** and confirm it
  passes against the implementation it came from first.
- **Crash tests kill the process** at named failpoints and assert that no
  completed step repeats.

## Before you report a change

Reviews of this repository keep finding the same things. Go through every
item before you say a change is ready, fix what fails, and in your report give
one line per item saying how you checked it. A reviewer reads those lines
first.

1. **Controls bite on the path the runtime uses.** Every new guard has a test
   that fails when the guard is removed. For guards in the shipped runtime,
   add a row in `scripts/controls/<name>.row` (the grammar is in
   [docs/development.md](docs/development.md#controls-are-tested-by-removing-them):
   the name is the file's base name, the switch text appears exactly once in
   its file, and the arguments are what follows `cargo test --locked
   --no-fail-fast`, space-separated and unquoted, with each guarding test
   named after `--`). The test exercises the call production makes, not a
   test-only twin, a hand-built helper or a constructor the real path never
   uses.
2. **Tests fail for the right reason.** Assert the specific error, reason or
   message. Never assert through a fallback that hides a missing value
   (`unwrap_or_default`, an empty-string default, `contains` on text that
   could be absent). A refusal test shows the refusal, not a "not found".
3. **Claims match the code.** Docs, comments, error messages, commit messages
   and the PR description say only what the code does. "Every", "never",
   "any" and "always" are literally true, or the exceptions are named. A
   change covers every path it claims: lite, Codex and exec atoms, plain and
   `--json` output, every call site. When something becomes built, update
   `docs/reference/availability.md`; when an example changes, run the
   example checker as CI's examples job does (its virtualenv and a built atomic
   included).
4. **Fail closed.** No error path, empty set, unknown value or missing
   component ends up allowing, showing or passing what it should refuse.
   Unknown means refused. When narrowing or redacting, compare with main on
   edge inputs: the result is never looser than main's. Redact before you
   escape or transform text. Item 9 is how you show it.
5. **Test-only code stays out of release.** In the Rust crates, hooks, seams
   and fakes sit behind `cfg(test)` or a dev-only feature. In a build without
   that feature no environment variable, configuration file or atom can turn
   them on.
6. **It passes the checks on current main.** Run the relevant checks from
   [Build and test](#build-and-test) with the change merged with current
   `origin/main`. Merge in a scratch worktree
   so your own tree is untouched, and keep that worktree between checks so
   its `target/` stays warm: `git worktree add --detach <scratch> HEAD` once;
   then each time `git -C <scratch> checkout --detach <your HEAD>` and
   `git -C <scratch> merge --no-commit origin/main`. If it conflicts, report
   the files, run `git -C <scratch> merge --abort` and stop. Build and test
   Rust crates there through `scripts/dev.sh` (a linked worktree needs the main
   checkout's `.git` mounted, as docs/development.md describes), then run
   `git -C <scratch> merge --abort` (ignore "no merge to abort"). This checks
   committed work only; if your change is not committed, say so. A clean
   textual merge can still break a call whose signature changed.
7. **Resources and races.** A lock, hold, reservation or temporary directory
   is released on every path, including errors, panics and drops. Anything
   checked before a lock is re-read under it. A step that runs twice is safe.
8. **Rust tests use std and the development image only.** Signal, inspect and
   reap processes with libc or std, not `kill`, `ps` or `pgrep`. Use only
   commands the development image provides (git, sh, coreutils, bwrap). Do
   not depend on the host's paths or path lengths.
9. **Prove every error path fails closed.** List each place on a path that
   decides between allowing and refusing where an error or an absence is
   handled: a `?`, a `match` on an error, `.ok()`, `unwrap_or*`, `is_ok()`,
   `is_file()`, `is_dir()`, `exists()`, a `break` or `continue` on a check.
   For each, say what happens on NotFound, permission denied, a link loop or
   "not a directory", another I/O error, a parse error, a timeout and an
   empty result. Only a true "it is not there" counts as absent; everything
   else refuses. A rule that passes something over because it is "someone
   else's", "out of reach" or "not ours" must hold when the user can make it
   look that way: a uid they can map, a hard link, a link they own, a
   directory they can chmod, a `PATH` entry they can write. Add at least one
   test with an error other than NotFound, such as a mode-000 directory or a
   link to itself, and assert the error took effect, so that under root the
   test fails rather than passing vacuously. Put the list in your report.
10. **Prove every row bites, by running it.** CI's Controls workflow runs
    each row whose row file, switched file or guarding test your pull
    request changes; quote each row's result line from its shard's summary
    ("ok <row>: …"). Check the "Touched controls" summary's "deleted" and
    "not run in CI" lines too, and run a row listed in
    `scripts/controls-local.txt` yourself. Run a row locally only while you
    debug it:
    `ATOMIC_DEV_SANDBOX=on scripts/dev.sh scripts/controls-check.sh <name>`
    (in a linked worktree, mount the main checkout's `.git` as
    docs/development.md describes). Rows run only on committed work; if you
    have not been asked to commit, say which rows are unrun and why. For
    each row, say what the switched-off code then does and which assertion
    fails. A guard with two halves (kill and reap, the terms of a count, a
    check and its message) is switched off one half at a time; a half whose
    removal fails no test gets its own test and row. With any control off, the test
    still needs no network and no real provider: point every endpoint it
    could fall through to at loopback.

## Git

- Commit only when asked. Never push, and never run `bd dolt push`, unless
  asked.
- Use only the repository owner's git identity for commits. Omit
  `Co-Authored-By` trailers and authorship or generation credits.
- Track only Beads setup files under `.beads/`. Keep the bead database out
  of git.

## Licensing

- Atomic is Apache-2.0, matching Codex.
- Beads is MIT. Atomic's work graph is a new implementation of its core,
  credited in `THIRD-PARTY-NOTICES.md`. Do not ship a binary named `bd`.
- **Never read or copy code from `beads_rust`.** Its licence rider restricts
  access by coding agents and those acting on their behalf.
- Third-party code that is vendored or adapted keeps its licence and is
  credited in the third-party notices.
- **Repository content is about Atomic only.** Keep business plans, release
  schedules, competitor analysis and personal details out of tracked files
  and commit messages.
