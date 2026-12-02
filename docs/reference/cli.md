# CLI reference

This is a sketch of the proposed CLI, not a command list verified against a
released executable. [Availability](availability.md) identifies the planned stages.
Angle brackets below mean a value you supply, not literal shell syntax.

## Start with the command for your task

| Command | Purpose | Planned stage |
| --- | --- | --- |
| `atomic` | In a project, `atomic serve` with the local console; on a terminal (Linux and macOS), Codex's terminal client too, in a project or in a directory with no manifest that is not too broad to work in; elsewhere, print help | v0.3 console, built; v0.5 interactive CLI |
| `atomic exec "<prompt>"` | Run Codex's non-interactive mode on one prompt in the working directory, under session permissions, with Codex's own flags, output (`--json` for its event stream) and exit codes. See [one prompt with Codex](#one-prompt-with-codex) | v0.3, built (Linux and macOS) |
| `atomic init` | Create a manifest and starter definitions | v0.1, built |
| `atomic run <name-or-file> --input <file.json>` | Run an atom or workflow with typed input, by its name or by the path to its file | v0.1 |
| `atomic curl <name> -d '<json>'` | Send JSON to an atom or workflow on a running runtime and print the typed result | v0.5 |
| `atomic check` | Validate project definitions and references | v0.1 |
| `atomic definitions` | List the project's atoms and workflows as `atomic check` loads them: each atom's kind, description, file, schemas and permissions (environment variable names, not values), each workflow's file and its steps in order, all redacted as atomic redacts what it prints. Writes nothing; `--json` for the document | v0.3, built |
| `atomic eval [<atom>…]` | Evaluate atoms against their cases, from cassettes unless `--live` or `--no-cassettes`; exits non-zero below an atom's threshold. `--case`, `--sample`/`--seed`, `--junit`, `--report`, `--revision`, `--allow-unscored`. See [eval cases](eval-cases.md#cases-golden-fixtures-and-recordings) | v0.1 |
| `atomic evals list` | List the eval reports `atomic eval` kept, the newest first: each atom's, with its revision, pass rate and where its answers came from; `--atom <name>`, `--limit N` (1 to 1000, 100 by default). See [eval cases](eval-cases.md#cases-golden-fixtures-and-recordings) | v0.3, built |
| `atomic config --explain` | Inspect resolved values, sources and detected defaults; `--json` also names the selected profile and the project's profiles (each `atomic.<name>.yaml` beside its manifest) | v0.1, built |
| `atomic runs show <run-id>` | Inspect saved results, metadata and run state | v0.1 |
| `atomic runs list` | List the project's runs, the newest first, `--limit N` of them (1 to 1000, 100 by default) | v0.3, built |
| `atomic runs resume <run-id>` | Continue the same unfinished local run in the foreground | v0.1 |
| `atomic serve` | Run the local runtime, recover eligible unfinished runs and serve the local console on loopback (`--no-console`, `--console-addr`) | v0.1 local; console v0.3, built; team service v0.5 |

The CLI discovers a project from `atomic.yaml` or `.atomic/atomic.yaml`. For
interactive coding, the target entry experience also works in an ordinary
directory without a project manifest.

`atomic run` returns a typed result when successful and provides a run identity
for inspection. `--run-id` names the new run: 1 to 128 characters, each an
ASCII letter, a digit, `.`, `_`, `:` or `-`, starting with a letter or a digit,
since atomic's own lines show a run's id as it is. Any other id is refused
before anything is recorded, and the refusal does not repeat it. An id that is
already in the store is refused, since that run continues only with
`atomic runs resume`. Local workflow gates can wait for your decision in the terminal.
Use `atomic runs resume <run-id>` after an interruption, from the same project
and state store. It uses saved inputs and definitions; there is no replacement
`--input`. If another local runtime owns the project, it reports that owner
and does not start a competing executor. See [recovery](../concepts/durable-execution.md#resume-existing-work)
for gate deadlines, budgets and recovery limits.

`atomic runs show <run-id>` prints what the store recorded about a run: its
workflow, status, input and output; each attempt, which is each time the run
executed, from its start or from its checkpoints; each recorded step with the
attempt that ran it, so after a kill and a resume it shows which steps the
resume found checkpointed and which it ran again, and the model calls, tokens
and dollars of that step's own calls, from the usage ledger, in every
execution, so a step reused from its checkpoint made no call and adds nothing;
the run's model calls and tokens, the sum of its steps', counting what a
Codex turn still running, or stopped before it settled, last recorded having
reported; its gates; and what each published turn recorded,
the step's accepted candidate, whether its author or a repair round made it,
and each of its reviewer's verdicts: the Codex thread that holds a Codex atom's
transcript, or the provider's id for a lite atom's last response, since a lite
atom keeps no transcript. A turn whose atom's kind the
run did not pin, as a workflow written in Rust pins none, is shown only as a
recorded turn. `--json` gives the same as one document, with each step's output
and each recorded turn's atom kind. It reads the store alone, and runs
nothing: it needs no model, does not take the project's execution lock, and
answers while a run holds it.

`atomic runs list` lists the project's own runs, the newest first, each with
the fields `atomic runs show` starts its document with (`run`, `workflow`,
`status`, `error`, `layout`, `executor`) and `started_at`, when its first
execution started (`null` before it has one). On a store several projects
share, another project's runs are not listed. It reads the store alone, as
`atomic runs show` does.

## Choose what to run and what to send

Inside a project directory, name the atom or workflow:

```sh
atomic run classify-note --input note.json
atomic run classify-note --data '{"text": "Export crashes on large files."}'
cat note.json | atomic run classify-note --input -
```

`--input` takes a file, or `-` for standard input. `--data` takes the JSON
itself, which is the quickest way to try an atom.

From anywhere else, point at the atom's file, or name the project:

```sh
atomic run ~/work/note-tools/atoms/classify-note.atom.astro --data '{"text": "…"}'
atomic --project ~/work/note-tools run classify-note --input note.json
atomic --project ~/work/note-tools/atomic.yaml run classify-note --input note.json
```

A path to an `.atom.astro` or `.workflow.yaml` file runs that
definition; Atomic finds its project by walking up from the file. `--project`
takes the manifest's directory or the `atomic.yaml` file itself.

## Send JSON to a running runtime

`atomic run` executes in the process you started. `atomic curl` instead sends
the input to a runtime that is already serving, over the same HTTP API an
application would call. It is planned for v0.5, with that API.

```sh
atomic curl classify-note -d '{"text": "Export crashes on large files."}'
atomic curl classify-note -d @note.json -i
atomic curl classify-note -d @note.json --print
```

| Option | Meaning |
| --- | --- |
| `-d <json>`, `-d @<file>`, `-d @-` | The input: inline, from a file or from standard input, as in curl |
| `-i` | Also show the run ID and status |
| `--print` | Do not send. Print the equivalent plain `curl` command, with the token masked |
| `--remote <url>` | Send to that runtime and not the local `atomic serve` |

The command finds a local `atomic serve` by itself and handles the address and
the token for you, which is what makes it shorter than curl. `--print` is the
bridge to your own code: it shows the request to copy. The result is the
atom's typed output on standard output. If a workflow stops at a gate, the
command reports the run ID and what the run is waiting for. With no runtime
serving, it fails and suggests `atomic run`.

## Coding fixture selection

`--project` selects a project explicitly, by its manifest directory or
manifest file. A workflow that changes code, one with a `worktree: true` step,
also needs its repository named, with the pair `--fixture <repo>` and
`--fixture-rev <revision>`:

```sh
atomic --project /path/to/project run change-request --input request.json \
  --fixture ../seed-repository --fixture-rev main
```

`--fixture` is resolved from the directory you run the command in, so the same
command from an unrelated directory binds the same repository and commit.
When the run is admitted, atomic resolves the revision to its commit, copies
the objects that commit reaches into a snapshot in the project's state
directory, and runs every worktree step in a worktree of that snapshot. The
repository you named and your own checkout are never written to, and a branch
that moves later does not change an admitted run. Nothing is fetched, and
nothing the repository's own configuration names, its hooks, file system
monitor, filter drivers or remotes, ever runs.

`--fixture` names a repository's top, or a bare repository, never a directory
inside one. A revision such as `HEAD` is that checkout's own, so a linked
worktree binds at its own `HEAD`. The atom works at the top of its worktree of
the snapshot, wherever the project itself is. Each worktree step starts from
the bound commit or from a commit an earlier step of the same run made; a
step whose base is anything else, such as a commit another run made on the
same fixture, fails before its turn. Commit fields in the input name commits
of the fixture's history, and one whose schema allows `null` may be `null`.

Before anything runs, atomic refuses, with the kind of failure in `--json`:

| Kind | When |
| --- | --- |
| `fixture.required` | The workflow changes code and no fixture is named. When the project's own directory offers no worktree, the refusal says what was found about it: that git refused it — which it says alike of a directory holding no repository and of a repository it cannot read — or that git never got to answer for it |
| `fixture.path` | git finds no repository at `--fixture`, or it names a directory inside a repository rather than that repository's top |
| `fixture.unreadable` | Nothing was learned about `--fixture`, because git never got to answer for it: it could not be run on that directory, was stopped, or printed what atomic cannot read. The description carries what stopped git, and atomic does not guess whether a repository is there |
| `fixture.revision` | `--fixture-rev` is not a commit, branch or tag of it |
| `fixture.unsupported` | Its commit has submodules or Git LFS content; the repository borrows objects from another (alternates), is shallow or has grafts, is missing objects its commit reaches (as a partial clone may be), or names its objects with SHA-256 |
| `fixture.schema` | The workflow's input types a commit where atomic does not check it, such as under `oneOf` |
| `fixture.input` | An input field typed `format: git-commit` is not in the fixture's history at the revision, or its `base` is not the bound commit |
| `fixture.snapshot` | The snapshot could not be made, or something atomic did not make is where it goes; atomic never removes it |

Lite atoms and workflows that change no code need neither flag. `atomic eval`
takes the same pair when it is built.

## Model access

| Command | Purpose | Planned stage |
| --- | --- | --- |
| `atomic model login` | Sign in with ChatGPT through Codex's login, for Codex atoms; `--device-auth` on a machine with no browser | v0.1 local on Linux, v0.3 on macOS |
| `atomic model status` | Say who is signed in (the email masked), on which plan and where it is kept, never a token; creates nothing; `--json` for scripts | v0.1 local on Linux, v0.3 on macOS |
| `atomic model logout` | Revoke the sign-in where the issuer allows, and forget it in both the keyring and the file store, saying what it found | v0.1 local on Linux, v0.3 on macOS |

With no model endpoint configured, Codex atoms use the sign-in and
`ATOMIC_MODEL`, ahead of a detected `OPENAI_API_KEY` or Ollama.
Lite atoms need an endpoint. See [subscriptions and
authentication](../getting-started/authentication.md).

## Gates and supervision

| Command or surface | Purpose | Planned stage |
| --- | --- | --- |
| `atomic gates enroll` | Enroll your operator credential for the project, from a terminal; `--replace` rotates it or replaces a lost one | v0.1 local on Linux, v0.3 on macOS |
| `atomic gates list` | Inspect durable gates; on a shared store, only the project's runs' gates | v0.1 local |
| `atomic gates approve <gate-id>` | Approve a recorded proposal as the local operator | v0.1 local |
| `atomic gates reject <gate-id>` | Reject a recorded proposal as the local operator | v0.1 local |
| `atomic gates answer <gate-id> <answer>` | Answer a question gate as the local operator | v0.1 local |
| The prompt in `atomic run` and `atomic runs resume` | Decide or answer each gate the run reaches, at the terminal | v0.1 local |
| `atomic parks list` | List the project's runs parked on a budget cap and not yet released; on a shared store, no other project's; global `--json` prints each park as the store records it | v0.1 local |
| `atomic parks release <park-id>` | Release a parked run as the local operator, with your enrolled credential; `--tokens`, `--minutes` and `--cost-usd` raise the refusing allowance first (`--scope` names another of the run's own), `--comment` is recorded, `--command-id` makes a repeat safe | v0.1 local, Linux |
| `atomic workflows show <name>` | Inspect a workflow definition and its steps | v0.5 |
| `atomic graph` | Inspect work items, status and blocking dependencies | v0.5 |
| `atomic graph import <file>` | Import beads JSONL into the local SQLite work graph; `-` reads stdin, `--dry-run` reports without writing, and a repeat leaves existing items unchanged | v0.2, SQLite |
| `atomic graph export` | Write the local work graph as beads JSONL on stdout, one item per line | v0.2, SQLite |
| `atomic graph ready [--limit N]` | List committed items ready to claim without changing the store; global `--json` returns Beads-compatible fields for imported items and Atomic item fields for native items | v0.2, SQLite |
| `atomic graph show <id>` | Inspect one committed item, including imported acceptance criteria, notes, blockers and outgoing edges; global `--json` returns an object | v0.2, SQLite |
| `atomic graph search <phrase-or-id> [--status <status>] [--limit <n>]` | Search committed titles, descriptions and released handoffs, or resolve a punctuated exact ID; supports global `--json` | v0.2, SQLite |
| `atomic graph search-rebuild` | Rebuild the local FTS5 indexes from committed items and handoffs | v0.2, SQLite |
| `atomic graph pin <item>` | Pin an imported open epic with the enrolled operator credential so a graph run can work its children; repeating the command is safe | v0.2, SQLite |
| `atomic graph reconcile-failed <epic> --run <run>` | Release the named terminal failed graph run's epic binding after checking that it holds no item lease; requires the enrolled operator credential | v0.2, SQLite |
| `atomic graph policy set <item> --require commit` | Set an item-specific close rule; `--require verified-commit --branch refs/heads/<name>` binds host-verified evidence to a branch; `policy show` and `policy clear` inspect and remove the rule | v0.2, SQLite |
| `atomic graph criteria set <item> --file <path>` | Replace the item's structured criteria from a JSON list; `--file -` reads stdin, and `criteria show` and `criteria clear` inspect and remove them. Writes require the enrolled operator credential | v0.2, SQLite |
| `atomic graph verify-commit <item> --run <run> --step <step> --attempt <n>` | Check a recorded worktree attempt against the item's authorized branch and store verified commit evidence | v0.2, SQLite |
| `atomic delivery start <source-run> --step <graph-step>` | Open a human gate for a committed coding item with two clean independent reviews, self-review, selected controls and a passing trial merge; the protected project delivery adapter supplies the exact remote target | v0.2, SQLite |
| `atomic delivery resume <delivery-run>` | Continue approved push, pull request and merge queue effects, reconciling an unknown remote outcome before any further action | v0.2, SQLite |
| `atomic delivery observe <delivery-run>` | Read the protected provider's queue state after enqueue and durably record pending, merged, dropped or failed observation for the approved PR head; rerun to refresh a nonterminal result, or let `atomic serve` poll due observations with bounded backoff | v0.2, SQLite |

| Live thread controls | Answer, steer, stop and take over work | v0.5 CLI |
| Workflow and graph inspection commands with `--json` | Use the supervision surface from scripts; import/export already support `--json` | v0.5 |
| Dedicated workflow/graph/gate panes | Navigate larger sets of work in the terminal | v1.0 TUI extensions |

The protected adapter and target file used by the delivery commands are
described in [Delivery adapter](delivery-adapter.md).

A gate decision carries your operator credential, a secret atomic keeps in the
OS keyring (the Secret Service on Linux) and checks against the gate store.
Run `atomic gates enroll` once per project. After upgrading a PostgreSQL
store with username-only enrollments, rerun that command in each project to
register its existing secret under the project. Rotation then applies only
to that project. The local deployment identifies its single operator by
account name within the project. Separate people using the same account name
and project share that role. Gate creation and approval both use `USER`, then
`LOGNAME`. With neither set, Unix services use the effective UID's account
name, or `uid-<number>` if the UID has no account name. For a gate created
by an older service under `local:operator`, enroll and decide with
`USER=operator`. On a
machine with no OS keyring, such as a headless server or a container, atomic
refuses with an error rather than store the secret elsewhere; to keep it in a
directory readable by you only (`$ATOMIC_HOME/credentials`, or
`~/.config/atomic/credentials`), opt in with `ATOMIC_CREDENTIAL_STORE=file`.
Credentialed decisions are available on Linux and macOS (see
[availability](availability.md)); on macOS the keyring is the login keychain.

On macOS the gate commands record decisions in their own process. On Linux,
while a process runs the project's work, `atomic gates approve`, `reject` and
`answer` send the decision, with your credential, to the `atomic-admin`
server that process serves on `admin.sock` in the project's private state,
and that process records it and wakes the run. The credential goes only to
the process holding the project's execution lock; with no such process, or
if the connection fails before the decision is sent, they decide in their
own. Either way it is the same decision, under the same `--command-id`.
A process that stops, because its last run finished or it was signalled
once, still answers every decision sent to it on a connection it holds: it
takes no new connection, serves the open ones while decisions keep coming,
for at most three seconds, then answers one still being carried out that
whether it was recorded is not known (read the gate before deciding again),
and every one sent after that that nothing was done, until half a second
passes with none, two seconds at most. With no connection open it stops at
once. A stop signal while it stops (SIGINT, SIGTERM, SIGHUP or SIGQUIT,
unless the process inherited it as ignored, as under `nohup`; for `atomic
serve`, a second one) stops it at once, answering nothing more. `atomic gates` reads your credential once,
before it connects, so a decision is sent as soon as it has a connection;
told that nothing was done, it makes the decision in its own process, under
the same command id; told that whether it was recorded is not known, it says
so, names the command id to send it again with, and decides nothing.

From Codex's terminal client, in the session opened in the project, type
`!atomic gates approve <gate-id>`: a `!` command runs as you, outside the
sandbox, in the session's directory. From a session whose directory is not
the project, name it: `!atomic --project <root> gates approve <gate-id>`.
Never run it on an atom's thread: a `!` command there runs outside the
sandbox too, but in the atom's working directory and with the atom's
environment, which the atom wrote.

`atomic-admin` is for a person's own commands only: `atomic gates` today, and
the extended terminal client's gates pane later. Never configure it into an
agent or any MCP client a model drives. A call carries your enrolled secret,
so a model given the tool would decide gates with your credential, and what
`gates_list` returns includes text atoms wrote.

Live-thread cancel, pause and take-over command spellings and keyboard shortcuts
remain unspecified. Run recovery uses the v0.1 command above. The
[control guide](../guides/controlling-agents.md) describes live controls without inventing flags.

## Develop reusable tasks

| Command | Purpose | Planned stage |
| --- | --- | --- |
| `atomic dev` | Watch definitions and run affected checks/evals | v0.5 |
| `atomic dev --otel` | Start the optional local observability setup with Jaeger or Langfuse | v0.5 / M44 |
| `atomic eval <atom> --live` | Evaluate with live calls, metered under the atom's budget, and record each answer in the atom's cassettes. A Codex atom is the exception: cassettes do not stand in for its endpoint yet, so `atomic eval` runs it only with `--no-cassettes`, which records nothing. See [eval cases](eval-cases.md#cases-golden-fixtures-and-recordings) | v0.1 |
| `atomic eval <atom> --compare <revision>` | Compare behavior, cost and output across definitions | v0.5 |
| `atomic render <file.atom.astro> --input <file.json>` | Print developer/user prompt parts without a model; optional `--context-settings`, `--profile`, `--run-id`, `--step-id` | Implemented direct invocation |
| `atomic eval <atom> --plan`, `atomic run <workflow> --plan` | Print the expected model calls and a cost range, then exit without calling a model | v0.5 |
| `atomic run <workflow> --effects preview` | Run a workflow in staged mode: external effects are recorded and shown, none is applied | v0.5 |
| `atomic schemas expand <atom>` | Print an atom's input and output contracts as atomic enforces them, compact forms expanded | Implemented |
| `atomic runs replay <run-id> [--from <step>]` | Inspect recorded execution from a chosen point | v0.5 |
| `atomic schemas` | Write JSON Schemas for workflow files and the manifest into the generated directory, with the project's atom names, their input fields and its schema IDs, for editors; see [VS Code](../guides/vs-code.md#workflow-and-manifest-files) | Implemented |
| `atomic types` | Generate editor types without a full check (`atomic check` writes them today) | v0.5 |
| `atomic setup claude`, `atomic setup codex` | Install the `atomic-create-atom` authoring skill for Claude Code or Codex; see [coding agents](../guides/coding-agents.md) | Implemented; more agents and skills later |

Read [testing and evals](../guides/testing-and-evals.md) before treating recording
replay as a live model result.

## Review and maintain a project

| Command | Purpose | Planned stage |
| --- | --- | --- |
| `atomic check --write-lock` | Write `atomic.policy.lock`, the resolved permissions and limits of every atom and workflow | v1.0 |
| `atomic check --fix` | Planned Astro-aware escaping assistance; literal syntax currently uses entities | v0.5 |
| `atomic stale [--as-of <date>]` | List [recorded decisions](manifest.md#recorded-decisions) that need another look: the review date has passed, or the evidence is too old, was produced on a different model or prompt version, or no longer holds | v0.7 |
| `atomic runtimes install [--from <archive>]` | Put the packages the manifest's lockfile pins in atomic's package cache ahead of time, for CI and image builds; `--from` installs them from an archive of their tarballs on a machine with no network, each checked against the lockfile first. See [lock a project's script packages](#lock-a-projects-script-packages) | v0.3, built (Unix, tested on Linux) |
| `atomic runtimes lock` | Write the manifest's lockfile (`runtime.deno.lock`) from the npm packages exec atoms' scripts import, and put them in atomic's package cache. See [lock a project's script packages](#lock-a-projects-script-packages) | v0.3 for `exec.script`, built (Unix, tested on Linux); atom code v0.7 |
| `atomic test` | Run the project's code tests on the embedded Deno runtime, with network access limited to the local machine | v0.7 |
| `atomic import`, `atomic export` | Convert agent and prompt definitions from other tools into atoms; write a lite atom as a Dotprompt or Prompty file | v1.0 |

The [policy lock](../guides/security-and-permissions.md#review-permission-changes-as-a-diff)
makes a change to permissions visible in review. `atomic stale` takes its date
as an argument and is meant to run on a schedule; `atomic check` never reads
the clock. Scripts run on the Deno runtime built into the atomic binary, so
there is no Deno to download, install or call; only their npm packages are
fetched, by `atomic runtimes lock` and `atomic runtimes install`, never by a
run.

### Lock a project's script packages

`atomic runtimes lock` reads every exec atom's `exec.script` in the project
(`--project`, or the one the working directory is in), loading each atom as
`atomic check` does, and walks each script's imports without running it: the
project's own modules, `npm:` packages and `node:` built-ins. A module from a
URL (`https:`, `jsr:`, `data:` or any other scheme) is refused, as it is at
run time. It then resolves the npm packages from the registry the project
root's `.npmrc` names (`registry=<URL>`; the public npm registry when there is
none), and:

- refuses an npm import from any of the project's modules that the
  manifest's `runtime.deno.allow_packages` does not cover, before it fetches
  anything;
- resolves each import to a release published at least
  `runtime.deno.minimum_dependency_age` ago (one day unless set), and refuses
  a release that is younger, or that the registry gives no publish time for,
  among everything the lockfile pins, the packages' own dependencies
  included;
- refuses a lockfile that pins, at its top level, a package
  `allow_packages` does not cover (a pin added by hand, or left from before
  the list), and any package with no `sha512` integrity to check its tarball
  against;
- fetches only from the registry's origin: a tarball a packument or the
  lockfile names on another host is refused, and so is a redirect off it;
- keeps what the lockfile already pins, and writes the lockfile only when
  it changes, so a second lock leaves it byte for byte as it was;
- puts the packages in atomic's package cache, `<atomic home>/deno/npm/`,
  where a script's run loads them, and never runs a package's install
  scripts.

The lockfile is the manifest's `runtime.deno.lock` (`deno.lock` unless set),
taken from the manifest's directory, and must stay inside the project. With
`--json` it prints the lockfile, the scripts and the packages it pins. The
lockfile is written last, so a lock that fails leaves it as it was, and no
release a lock refuses is put in the package cache (the registry's package
metadata it read may be).

`.npmrc` may set only `registry`: a scope's registry, a token or any other
setting is refused rather than ignored, and so is a registry URL with
credentials in it, or one that is not `https` (plain `http` is accepted only
to this machine's loopback). A script's run reads the same `.npmrc`, since the
registry names the packages' folder in the cache. The lock runs on this
machine, outside any sandbox, in a child process of atomic with an empty
`HOME`, so a user `.npmrc` is not read; the proxy variables (`HTTPS_PROXY`,
`NO_PROXY` and the rest) are passed to it.

At run time the lockfile is frozen: an import it does not pin fails the run,
and nothing is downloaded. A locked package missing from the package cache
fails the run too, and the refusal names `atomic runtimes install` and
`atomic runtimes install --from <archive>`.

`atomic runtimes install` puts every package the manifest's lockfile pins in
the package cache without changing the lockfile, so CI and image builds can
fill the cache ahead of time. It fetches them from the registry the
project's `.npmrc` names, and deno_npm_cache checks each tarball against the
lockfile's integrity before it extracts it. With `--from <archive>` it
fetches nothing: the archive is a tar file, gzipped or not, of the packages'
tarballs, each named as `npm pack` names it (`<name>-<version>.tgz`, a
scope's `@` dropped and its `/` made `-`). Different packages with the same tarball name may be
placed in different directories inside the archive. Their locked SHA-512
digests select the right files. Peer variants of the same package can share
one tarball. Every package the lockfile pins
must be in the archive and match the lockfile's `sha512` integrity, or
nothing is installed; files the lockfile does not pin are passed over. With
no lockfile there is nothing to install, and it says so. Like the lock, it
runs no install scripts, and before it caches anything it refuses a lockfile
whose top level pins a package `allow_packages` does not cover, or any
package with no `sha512` integrity. From the registry it also reads each
pinned release's publish time and refuses one newer than
`runtime.deno.minimum_dependency_age`, as the lock does. With `--from` there
is no registry to read ages from, so it trusts the ages the lockfile was
locked with: the lockfile is reviewed source, as the code is.

Later runs trust the extracted files in `<atomic home>/deno/npm/` and
load them without rechecking their contents against the lockfile. Anyone
with write access to that cache can change the code a script imports.
Restrict write access to the trusted accounts that run `atomic runtimes lock`
or `atomic runtimes install` to provision packages.

## Diagrams

| Command | Purpose | Planned stage |
| --- | --- | --- |
| `atomic workflows show <name> --format mermaid` | Print a workflow's steps, gates and dependencies as a Mermaid diagram | v0.5 |
| `atomic graph --format mermaid` | Print work items and their blocking dependencies, with each item's status | v0.5 |
| `atomic runs show <run-id> --format mermaid` | Print a run's steps with their current state | v0.5 |
| `--view risk`, with `workflows show` or `runs show` | Show what each step is allowed to do: sandbox, network access, tools, effect caps and the approvers of each gate | v0.5 |
| `--view cost`, with `workflows show` or `runs show` | Show each step's budget and, for a run, the tokens and spend so far | v0.5 |
| `atomic docs --write` | Refresh generated diagrams that are committed in Markdown files | v0.5 |

```sh
atomic workflows show summarize-and-review --format mermaid > review-flow.mmd
```

A view changes what each node shows, never the source, and no view depends on
color. `atomic graph` has one view. The output is text, so it can be piped, committed or pasted into a pull request.
None of this is built yet, and neither is the guard that would keep a committed
diagram current: `atomic check` checks the project's atoms, workflows, toolset
operations and configuration, and regenerates the editor declarations; it never
compares a diagram committed in a doc with its source. Until the exporters
arrive, keeping a committed diagram current is yours to check. See
[diagrams with Mermaid](../guides/diagrams.md) for examples of each output.

## One prompt with Codex

```sh
atomic exec "Add a test for the parser"
atomic exec --json "Summarise the change" > events.jsonl
atomic exec --sandbox read-only "Explain the build"
```

`atomic exec` is Codex's own non-interactive mode (`codex exec`), linked into
atomic unmodified: everything after `exec` is Codex's command line, so
`--json` there is Codex's JSONL event stream, not atomic's `--json`. Give
`exec` first; with one of atomic's own flags before it, atomic refuses
(`exec.after_flags`). Its output and exit codes are Codex's; a flag or
setting atomic refuses exits 2 with the reason on stderr. At Codex's pinned
revision it runs Codex's app-server inside the command, not attached to a
running atomic's. Windows is refused.

It works in the directory it is run in, or `--cd`, with or without a project
manifest; its state is the project's, or the directory's outside one. Outside
a project it refuses a directory too broad to work in (`exec.too_broad`), and
in one a project in the atomic home, as bare `atomic` does (see [the local
console](#the-local-console)). It runs
under **session permissions**:

- **Writes** go only to the working directory and a temporary directory of the
  session's own, which its commands' `TMPDIR` names and which is removed when
  the session ends (one left by a session Codex stopped early is swept by a
  later atomic command in the project). Inside the working directory `.git`,
  `.codex`, `.agents` and `.aws` are read-only.
  `--sandbox read-only` writes nothing.
- **Reads** reach everything else except what every atom's commands are
  denied: atomic's private state, its credential store and checkpoint keys,
  your own atomic configuration, another atomic home's state, the atomic
  home's `scratch/`, where every project's atoms keep their scratch homes
  and temporary directories, and the places
  in your home directory that hold credentials, shell startup files and
  history, and browser profiles. Codex's home is readable and never writable.
- **No network** for commands, local sockets included, and **no approvals**:
  a command the sandbox refuses fails, and nothing escalates it.
- **Environment**: `PATH`, `SHELL`, `HOME`, `USER`, `LOGNAME`, `LANG`,
  `LC_ALL`, `LC_CTYPE`, `TMPDIR`, `TEMP` and `TMP` from yours, the last three
  replaced in a writable session by its temporary directory; `TZ` and glibc's
  other locale categories (`LC_COLLATE`, `LC_MESSAGES`, `LC_MONETARY`,
  `LC_NUMERIC`, `LC_TIME`, `LC_ADDRESS`, `LC_IDENTIFICATION`,
  `LC_MEASUREMENT`, `LC_NAME`, `LC_PAPER`, `LC_TELEPHONE`) and no other
  `LC_*`; and Codex's own (`TERM=dumb`, `NO_COLOR`, its pagers and its
  `CODEX_*` session variables). Never one whose name holds `KEY`, `SECRET` or
  `TOKEN`, or matches `ATOMIC_*`, `OPENAI_*`, `CODEX_*` (Codex's own aside),
  `AWS_*`, `*_API_KEY`, `PG*` or `DATABASE_URL`. A session whose endpoint key
  is kept in one of the variables commands get (`ATOMIC_MODEL_API_KEY_ENV`)
  is refused.

The model is atomic's configured endpoint and model (`ATOMIC_MODEL_BASE_URL`,
`ATOMIC_MODEL`, `ATOMIC_MODEL_API_KEY_ENV`, or what atomic detects), never a
provider or sign-in of `~/.codex`; a ChatGPT sign-in is refused for now.
Nothing of the session is saved, so there is nothing to resume or fork. Codex
keeps its state databases and logs in the project's private records. Codex's
update check, plugins, hooks, apps and connectors, browser and computer use,
image generation, web search, memories, analytics, feedback and metrics export
are off. Codex reads
the working directory's own instructions (`AGENTS.md`) as it would in
`codex exec`.

Codex's flags taken as they are: the prompt (or `-` for stdin), `review`,
`--json`, `-m`/`--model`, `-C`/`--cd`, `-i`/`--image`, `--output-schema`,
`-o`/`--output-last-message`, `--color`, `--skip-git-repo-check`,
`--ephemeral`, `--ignore-user-config`, `--ignore-rules`, `--strict-config`,
`--thread-source`, `-s`/`--sandbox` `read-only` or `workspace-write`, and `-c`
for `model`, `model_reasoning_effort`, `model_reasoning_summary`,
`model_verbosity`, `hide_agent_reasoning` and `show_raw_agent_reasoning`.
Refused, before anything starts: `--dangerously-bypass-approvals-and-sandbox`
(`--yolo`), `--sandbox danger-full-access`, `--approve-for-me`, `--add-dir`,
`--dangerously-bypass-hook-trust`, `--trust`, `--oss`, `--local-provider`,
`-p`/`--profile`, `--worktree`, `--cyber-access-program`, `resume`, `fork`,
and any other `-c` setting. Before the session starts, atomic also checks the
configuration Codex resolves from every layer it reads, the machine's managed
configuration included, and refuses one whose file access, network,
approvals, command environment, model provider or proxy rules differ from the
above, that turns on a feature Codex does not have on by default or one
atomic turns off (hooks among them), that names an MCP server, a `notify`
program or a telemetry exporter (each runs outside the sandbox), or that keeps
Codex's databases or logs outside the private records. It refuses, too, when
Codex would run the commands on another machine (`CODEX_EXEC_SERVER_URL`, or
an `environments.toml` in Codex's home), when Codex's home holds a sign-in of
its own (`auth.json`), when `--cd` names a directory outside the project (or,
outside a project, outside the directory atomic exec was run in), and when
`PATH` holds a relative entry or one inside the working directory or the
session's temporary directory, as written or as its longest existing part
resolves, since Codex runs `git` from `PATH` outside the
sandbox.

## Serve and attach

```sh
atomic serve
atomic --remote <url>
```

`atomic serve` runs the local runtime in the foreground in **v0.1**. Keep it
running under a supervisor for progress after your terminal exits. It recovers
eligible unfinished runs in the selected project store; approve or reject gates
from a second terminal. It is not a detach command. From **v0.3** it also serves
the local web console, described below.

### Attach a Codex client

In **v0.3** each Codex atom runs as a thread on Codex's app-server, hosted in
the process that runs it. The process that holds the project's execution lock
(`atomic serve`, bare `atomic`, `atomic run` or `atomic runs resume`) names its
server by a link of the same name whichever process it is, in the project's
state directory (`atomic debug state-dir` prints it), on Linux and macOS:

```sh
codex --remote "unix://$(atomic debug state-dir)/app-server.sock"
```

A stock Codex terminal client, or `codex exec --remote`, attached there lists
the atoms' threads under `<step> · <run id>`, reads and follows their
transcripts, and answers their approvals. Whoever takes the execution lock
removes the link the previous holder left, and the link names that holder's
server only while it runs. A holder that stops on a signal, or as bare
`atomic`'s client closes, removes the link, its server's socket and that
server's own link as it stops, as described for the stop signals below; one that is killed
leaves them, and the next holder removes the link. Another process that runs atoms without the lock,
such as `atomic eval`, keeps its server under its own name,
`app-server-<pid>-<n>.sock`, beside it.

Windows has no such link. There each server's socket is `<pid>-<n>.sock` in
the `app-server` directory of the atomic home's `private` directory, which
only the current user can open: atomic makes it owned by that user, with a
protected access list that grants that user alone, as Codex's app-server
requires, and refuses to start a server when a directory already there is
any other way. The whole path to the socket must fit in 107 bytes, so a long
`ATOMIC_HOME` is refused with that reason.

A thread a client starts there itself, without atomic's key, such as the
session bare `atomic` opens in Codex's terminal client or one a stock `codex
--remote` starts, is configured by atomic as it configures an atom's thread,
afresh each time one starts, from the same inputs; atomic decides its policy,
whatever sandbox or approvals the request asks for:

- it works in the directory the request names when that resolves to a
  directory inside the project, and otherwise in the project's root (one
  atomic cannot resolve for a reason other than its not being there, or a
  project root it cannot resolve, refuses the thread);
- its commands run sandboxed with workspace-write on that directory and on a
  temporary directory of its own, with no network (no socket opens), and
  cannot read what atoms' commands cannot: every project's private state under
  the atomic home (the store, the console's links and records, Codex's records
  of threads), atomic's credentials and keys, the credential places in the
  home directory atoms are denied (`~/.ssh`, `~/.aws`, `~/.netrc`, the
  browsers' profiles and the rest), the project's scratch directories, and the
  files in the project's Codex home but its `tmp/`; a working directory a
  denial could be moved out of, or a link a command could point, refuses the
  thread, as for an atom;
- it asks the person for approvals (`on-request`), and atomic decides them
  first as it does an attended atom's: a person answers a command that asks
  for nothing past the sandbox, which then runs in the sandbox; a command
  that asks to run outside the sandbox or for more, a network approval and
  every file change are refused before anyone is asked. Only what the person
  runs themselves with `!` in the client runs outside the sandbox;
- a later request cannot change what atomic gave it: `turn/start`,
  `thread/settings/update` and `turn/settings/update` asking for another
  approval policy, another reviewer of its approvals (Codex's automatic
  reviewer, `approvalsReviewer: "auto_review"`), full access, the network,
  another writable root or another working directory or workspace root are
  refused, for an atom's thread too;
- its commands get atomic's command environment: `HOME` at a path that does
  not exist, no login shell and no shell snapshot;
- from the request atomic takes the model (the project's when it names
  none), its reasoning effort, service tier and personality, its base and
  developer instructions, and whether it is ephemeral; a request naming a
  model provider other than the project's endpoint is refused.

Such threads are refused on Windows. On any other, the server a project's
process hosts builds them so, whichever started it first: `atomic serve` or
bare `atomic`, or an atom's turn, as under `atomic run`, even one that runs in
a step's worktree. The project's root, and the scratch every backend of the
project uses, are always the project's, never the turn's own directory.
`thread/fork` of any thread, and
`thread/resume` of a thread that is not running, are refused on atomic's
server: both would build the thread's configuration from Codex's own files
rather than atomic's. Following a running thread with `thread/resume` works as
before.

A Codex atom's turn asks for approvals only when the atom declares
`approvals: attended` (see [atom files](atom-files.md#configuration)), on
supported platforms listed in [availability](availability.md). Attended covers
commands only. Its thread asks before each command that Codex's own rules do
not allow, and the turn waits until a client following the thread answers:
atomic's own connection leaves those approvals alone. Under Codex's
`untrusted` policy every file change the model makes with Codex's patch tool
asks too, and atomic refuses each one before anyone is asked, inside the
atom's workspace or out: the model is told to make the change with a command,
which is then asked like any other and runs in the sandbox. (Codex applies an
approved patch itself, outside the sandbox: it writes any path the sandbox
does not deny, even outside the workspace, so atomic puts none to a
person.) It waits within the atom's time
limit, or, when the atom's budget sets none, at most an hour, and then fails.
An attended turn runs only on the server the project's link names, so in a
process holding the execution lock (`atomic serve`, `atomic run`, `atomic
runs resume`); elsewhere, as under `atomic eval`, it is refused.

An approval never takes a command out of the atom's sandbox, or gives it more:

- atomic refuses, before anyone is asked, every approval whose call asks to
  run outside the sandbox (`sandbox_permissions` other than `use_default`),
  for extra permissions or for a rule to keep, network access, every file
  change, input to a running command, any call it did not see the model
  make, and every call whose id the model used twice;
- a client may approve the one command it is shown, refuse it or
  cancel the turn; an approval for the rest of the session, a command rule to
  keep or a network rule is taken as a refusal, and nothing is written;
- an approved command runs in the atom's sandbox, which denies atomic's
  private state, so Codex offers no unconfined second run of a command the
  sandbox refused; an attended turn whose sandbox denies nothing is refused.

An unattended atom, the default, never asks. Any process of the same user
that reaches the socket can answer an attended atom's approval: on Linux and
macOS no atom's command can, but your own other processes can. To decide a
workflow gate, use the gate commands with the enrolled operator credential.

### The local console

For a tour of the screens, see
[Supervise runs in the local console](../guides/local-console.md).

`atomic serve` serves the local web console, embedded in the binary, at
`http://127.0.0.1:7357/`, and names that URL once it has started. On a terminal
it also prints a link that opens it, `http://127.0.0.1:7357/open/<token>` (see
[opening the console](#opening-the-console)). Its [read API](#the-read-api)
answers the project's records in the CLI's JSON. In **v0.3** its Decisions
screen (`/decisions/`, `/decisions/history/`), its Overview (`/`) and its Runs
screen (`/runs/`, and one run at `/runs/?run=<id>`, with its executions, its
steps with what each step's calls used, its gates and its recorded turns) and
its Timeline (`/timeline/?run=<id>`: the run's span, each step's and each
turn's from its recorded start to its finish, each execution's start, and the
steps a recovered execution reused from checkpoints, each drawn once, where
the execution that ran it ran it; no link to a trace backend yet), its Work
graph (`/graph/`: the items ready to claim; a search, `/graph/?q=<phrase>`
with `&status=<status>` for one state, through the same search as `atomic
graph search` and with its default limit of 20, of committed titles,
descriptions and released handoffs or an exact id, each item found shown with
its matching excerpt as text and opening at `/graph/?item=<id>`; and one item at
`/graph/?item=<id>` with its body, acceptance criteria, its checks (its close
policy and structured criteria), blockers, edges, handoffs and notes, and who
holds its lease) and its Goals (`/goals/`, one goal
at `/goals/?goal=<name>` with its limits left this period, its measure and
last sample, its wakes, its work items and its feedback), its Atoms and
workflows (`/atoms/`: each workflow's steps in order, at `/atoms/?workflow=<name>`,
and each atom's kind, file, schemas and permissions, the variables it sets by
name only, at `/atoms/?atom=<name>`), its Evals (`/evals/`: each atom's newest
kept report, failing atoms first, and at `/evals/?atom=<name>` its pass rate
against its threshold, where its answers came from and each case's failed
assertions and output) and its Configuration (`/config/`: every resolved
setting with its source, values masked as `atomic config` masks them; picking
another of the project's profiles, `/config/?profile=<name>`, shows its
settings and changes nothing that runs)
show the project's own records; the Decisions screen its gates,
questions and parked runs, read from that API in the tab that opened a link:
for each gate its proposal digest, evidence digests, approvers, tier, deadline
and resolution, all as text.

| Flag | Effect |
| --- | --- |
| `--console-addr <127.0.0.1:port>` | Listen there instead; port `0` picks a free one. An address that is not loopback is refused (`console.addr_not_loopback`), and one another program holds stops `atomic serve` at once (`console.addr_in_use`), before it takes the execution lock |
| `--no-console` | Serve runs only; no console address is taken. It cannot be combined with `--console-addr` |

Without `--console-addr`:

- when another program holds `127.0.0.1:7357`, `atomic serve` says so on
  stderr once it has the execution lock, and runs without the console (refused
  the lock, it says only that);
- on a shared PostgreSQL store (`ATOMIC_DATABASE_URL`, or the setting that
  names it), `atomic serve` serves no console, and says so: give
  `--console-addr` for one.

The console answers only requests addressed to its own address
(`127.0.0.1:<port>` or `localhost:<port>` in the `Host` header), so a page on
another site, even under a name that resolves to this machine, reads nothing;
a request to another address gets 403. It serves `GET` and `HEAD`, and `POST`
under `/api/v0/` only; any other method gets 405. That check is not
authentication: any program on this machine can read the pages, which are the
same in every copy of atomic and hold no record of the project. Everything
that does, under `/api/v0/`, needs a session (below). Every response carries a
Content-Security-Policy that allows the console's own files only (no inline
script or style, `frame-ancestors 'none'`), `X-Content-Type-Options: nosniff`,
`Referrer-Policy: no-referrer`, `X-Frame-Options: DENY`, same-origin
`Cross-Origin-Resource-Policy` and `Cross-Origin-Opener-Policy`, and
`Cache-Control: no-cache`. A path names one embedded file, by plain segments
only; a page's directory named without its trailing slash (`/runs`) is
redirected to it (`/runs/`), and anything else gives 404: no directory is listed
and nothing outside the embedded pages is read. No response carries a CORS
header (`Access-Control-Allow-*`), so another site's page can read none.

#### Opening the console

Opening the console is not a sign-in, and you type nothing. When its standard
error is a terminal, `atomic serve` (and bare `atomic`) prints, after the
console's URL:

```text
atomic serve: open the console with http://127.0.0.1:7357/open/<token> (it opens once, in one browser, within 10 minutes)
```

The token is 64 random hex digits, new each time, and opens one browser
session once, within 10 minutes of being printed: opening the link with `GET`
sets a session cookie (`HttpOnly`, `SameSite=Strict`, named
`atomic-console-<port>`) and redirects to `/#k=<key>`: the session's page key,
64 random hex digits, in the fragment of the address, which a browser sends to
no server. The page moves the key into the tab's session storage, which only
pages of the console's own origin, its port included, can read, and takes it
out of the address bar (`history.replaceState`). The browser has already
recorded the address, key and all, in its history, which `replaceState` does
not change on disk or in a synced history; so the page at once exchanges that
key for a new one, `POST /api/v0/session/key` (with the session's CSRF token,
as every write), and the recorded key opens nothing from then on. Until that
exchange, the key the address carried reads `GET /api/v0/session` and makes
the exchange, and every other request with it gets 401; the page tries the
exchange again before its next request if it failed. The page
sends its key, in `X-Atomic-Key`, with every request to the API, and to no
other address. So the
session lasts in that tab, and in a tab duplicated from it, but a new tab
opened at the console's address has none: open a new link there. Opening the same link
again, a link older than 10 minutes, or any token atomic did not make, gets
403, and so does a link followed from another site's page (`Sec-Fetch-Site`
`cross-site` or `same-site`), which leaves the link unspent. Any other method,
`HEAD` included, gets 405 and leaves the link unspent too. A session ends after
12 hours without a request, or when atomic stops. The token is never written to
a file, the environment or the project by atomic: it keeps only its SHA-256, in
memory, and prints the link only when standard error is a terminal, never to a
pipe or a file. A terminal can still be recorded (`script`, tmux's
`pipe-pane`, a container's log under `docker run -t`), which is why a link
opens once and lapses. Where standard error is no terminal, such as under a
supervisor that writes it to a log, atomic prints instead:

```text
atomic serve: the console's link is printed on a terminal only; run `atomic` in this project from a terminal for one
```

Running bare `atomic` in the project from a terminal then gives a link to that
console (see below).

Every request under `/api/v0/` must carry the session cookie and, in
`X-Atomic-Key`, exactly once, the session's page key, compared in constant
time, or it gets 401 with `{"error": {"kind": "console.no_session", …}}`,
whatever the path: the cookie without the key, as another server on
`127.0.0.1` would receive it, reads nothing, and neither does the key without
the cookie. A
request the browser marks as coming from another site (`Sec-Fetch-Site` other
than `same-origin` or `none`) gets 403 (`console.cross_origin`). A `POST`, which
changes something, must also carry `Origin: http://127.0.0.1:<port>` (or
`http://localhost:<port>`) and no `Sec-Fetch-Site` but `same-origin`, or it
gets 403 (`console.cross_origin`); a missing or `null` `Origin` is refused. It
must carry the session's CSRF token in `X-Atomic-Csrf` too, or it gets 403
(`console.csrf`). The console's page reads the token from
`GET /api/v0/session`, which answers `{"csrf": "<token>"}`, and
`POST /api/v0/session/close` ends the session. Everything under `/api/v0/`,
errors and 304s included, and every answer to `/open/`, carries
`Cache-Control: no-store`, so the browser keeps none of it in its cache; the
pages carry `no-cache`. So a program on this machine that reaches the
console's port without the session reads nothing from the API and changes
nothing. On Linux an atom's commands are kept out further: an exec
atom's command reaches no loopback address at all (see
[network access](atom-files.md#network-access)), and the files that name the
console and its links are in the project's private state, which every atom's
commands are denied.

On macOS a standalone exec command runs under Seatbelt, which denies access
to the project's private state. Windows refuses standalone exec commands
(see [availability](availability.md)). A browser sends a cookie to every port of the host it was set for, so
the session cookie also reaches another server you open in that browser at
`127.0.0.1` on another port; without the page key, which that server never
receives, it reads nothing from the API, but such a server can still learn
that a console session is open. And a browser keeps its cookies on disk, in its
profile. On Linux atoms' commands cannot read the profiles and caches of the
browsers listed under [configuration](atom-files.md#configuration). The
deny list also names default macOS browser directories. A browser or profile
outside the protected directories can expose an open session. A command
that reads the cookie and the page key there (a
browser can keep session storage on disk to restore a tab) and reaches the
port can use them.

#### The read API

With a session, `GET` under `/api/v0/` answers what the project's store holds,
in the JSON the matching `--json` command prints, made by the same code:

| Request | The same as |
| --- | --- |
| `/api/v0/runs`, `?limit=<n>` | `atomic runs list --json`, `--limit <n>` |
| `/api/v0/runs/<run-id>` | `atomic runs show <run-id> --json`, each step's `started_at`, `completed_at` and `usage` included |
| `/api/v0/gates`, `?all=true` | `atomic gates list --json`, `--all` |
| `/api/v0/parks` | `atomic parks list --json` |
| `/api/v0/graph/ready`, `?limit=<n>` | `atomic graph ready --json`, `--limit <n>` |
| `/api/v0/graph/items/<id>` | `atomic graph show <id> --json` |
| `/api/v0/graph/items/<id>/criteria` | `atomic graph criteria show <id> --json` |
| `/api/v0/graph/items/<id>/policy` | `atomic graph policy show <id> --json` |
| `/api/v0/graph/items/<id>/renderer-runs` | Up to 20 renderer run IDs bound to this work item in the current project, sorted by ID |
| `/api/v0/graph/search?q=<phrase>`, `&status=<status>`, `&limit=<n>` | `atomic graph search <phrase> --json`, `--status`, `--limit` |
| `/api/v0/goals` | `atomic goals list --json` |
| `/api/v0/goals/<name>` | `atomic goals show <name> --json` |
| `/api/v0/definitions` | `atomic definitions --json` |
| `/api/v0/evals`, `?atom=<name>`, `&limit=<n>` | `atomic evals list --json`, `--atom <name>`, `--limit <n>` |
| `/api/v0/config`, `?profile=<name>` | `atomic config --json`, with the flags `atomic serve` was started with (bare `atomic` takes none), `--profile <name>` in place of its own: secrets masked and redacted. Showing another profile changes nothing the process runs; one the project does not have is 400 |
| `/api/v0/session` | `{"csrf": "<token>"}`, the session's CSRF token |

For a renderer journal, the run endpoint and `atomic runs show --json`
give the run, workflow and status plus a `renderer` object. It includes the
work item binding, committed sequence, checkpoint watermark, claim changes,
most recent 200 displayable entries, and requests without a recorded outcome.
Timeline lets the operator select one retained entry and inspect its fields.
The display includes known token counts and recorded turns. Raw prompts,
state, effect arguments and results stay in the runtime.

An error the command would report is answered with the document its `--json`
prints, `{"error": {"kind", "description", "action"}}`: status 404 for a run or
a graph item that is not there (its criteria and policy included), 400 for a `limit`, search phrase or status the
command refuses, and 500 for any other. A parameter the endpoint does not take
(`/api/v0/session` takes none), one given twice, a value it cannot read, or a
path segment or parameter that is not percent-encoded UTF-8 gets 400
(`console.bad_request`); a path it does not serve, 404 (`console.no_endpoint`);
and a `POST` to any of them that passes the checks above, 405. Every answer carries an `ETag` of its body,
and a request whose `If-None-Match` names it gets 304 with no body, so a page
can poll. The API reads the store as `atomic runs show` does: it takes no lock
and runs nothing. `/api/v0` is the first version of the HTTP API that `atomic
serve` gets for teams in v0.5, which adds to it.

#### Deciding in the console

While it lasts, a console session is as good as the operator's credential:
whoever holds its cookie and its page key can decide gates and release parks
as the operator, from this process, until the session lapses or atomic stops.
That is why the browser's profile and cache, where it can keep both, are
among the places atoms' commands are denied (see
[configuration](atom-files.md#configuration)): a browser not listed there, or
a profile kept elsewhere, is not covered.

On the Decisions screen the operator approves or rejects a gate, with a
comment, answers a question, and releases a parked run, optionally raising
its token cap. Each goes through the same code as `atomic gates approve`,
`reject` and `answer` and `atomic parks release`: the serving process loads
the operator credential that `atomic gates enroll` kept for the account it
runs as, and the decision is recorded under that operator (`local:<user>`),
as the CLI records it, and wakes the run. The page sends:

| Request | Body |
| --- | --- |
| `POST /api/v0/gates/<id>/approve`, `…/reject` | `command_id`, `proposal`, and optionally `comment` |
| `POST /api/v0/gates/<id>/answer` | `command_id`, `proposal`, `answer`, and optionally `comment` |
| `POST /api/v0/parks/<id>/release` | `command_id`, and optionally `scope`, `tokens`, `minutes`, `cost_usd` and `comment`, as `atomic parks release` takes them |

Each needs the session, its page key, the console's own `Origin` and the
session's CSRF token, as every write does. `proposal` is the digest the page
showed: a gate whose proposal has changed refuses the decision with 409. The
page makes one `command_id` per decision and keeps it while it retries, so a
request sent twice decides once and answers with the same decision; a
different decision under a used command id, or one on a gate already
resolved or a park already released, gets 409. An answer that does not fit
the question, an answer on an approval, an approval of a question, or a field
the request does not take gets 400, and so does a release the command refuses
(an allowance with no cap, a cap below zero, a park that names no allowance
when a cap is given); a park that is not there, 404. A body larger than
80 KiB gets 413, read only once the request has passed the session and write
checks. The screen's panel stays on the item the person opened: one decided
or expired meanwhile is said to be no longer waiting, with no controls, and
the panel never moves to another by itself. An answer
is 200 with `{"decided": <the decision>}`, or for a park
`{"released": …, "command_id": …, "raised_nothing": …}`; a refusal is the
command's error document.

`GET /api/v0/session` also says whether this process can decide:
`{"csrf": …, "decisions": {"available": true}}`, or `available: false` with a
`reason`, where credentialed decisions are not supported (outside Linux and macOS) or no
operator credential is enrolled here; it is found again at most every 30
seconds for the page, and afresh for each decision. Then the screen shows its controls
disabled with that reason, and every decision request gets 403
(`console.decisions_unavailable`) before anything is read.

Bare `atomic`, with no command, in a project is `atomic serve` with the console,
on a shared store too, since it is the operator's own command on this machine
(it says so there). It looks for the running control plane first: whether
Codex's app-server answers, within 5 seconds, at the project's link
`<state>/app-server.sock` (see [attach a Codex client](#attach-a-codex-client)).
The execution lock still decides, and bare `atomic` takes it before the
console's address. Refused it, bare `atomic` starts no control plane of its
own: when the server answered, it says so and how to attach a Codex client,
then goes on as below for a process that holds the lock. Given it, it runs the
project, whatever answered at the link: a link that answers while the lock is
free is no control plane of the project's, and bare `atomic` says so, removes
it and names its own server there. `atomic serve`, and bare `atomic` holding
the lock, start that app-server before recovering any run and print `atomic
serve: Codex clients attach with ...` with the link; one that cannot start is a
warning, and an atom's turn starts it later.
Holding the lock, it first says how many unfinished runs the project has and
that it resumes them, as `atomic serve` does, until Ctrl-C stops it; when
another program holds `127.0.0.1:7357`, it serves the console at a free
loopback port and prints that URL. When another process holds the project's
execution lock, bare `atomic` executes no runs: if that process serves the
project's console, bare `atomic` names it and its URL, and, on a terminal,
prints a link that opens that console once, and exits; otherwise it serves the
console alone, at the default address or a free port, saying so and naming the
process, with a link of its own. `atomic serve` itself is refused then, as
below. Outside a project, bare `atomic` prints help, except on a terminal
where it opens Codex's terminal client (below): in a directory with no
manifest it then serves that directory as it would a project, its state kept
under the atomic home for the directory as `atomic exec`'s is, with no
workflows to run, and opens the client there, whose session works in that
directory under the permissions below. It writes nothing of its own into the
directory. It refuses, before it makes any state, a directory too broad to
work in (`bare.too_broad`), resolved first so a link to one is refused too: a
filesystem root, your home directory itself, the atomic home or anything in
it, anything in a place atomic denies every atom's commands, such as
`~/.ssh`, and a directory that holds your home, the atomic home or such a
place, such as `/home`. In a project it refuses one in the atomic home, such
as an atom's worktree, the same way.

On Linux and macOS, when its standard input and standard output are both a
terminal, bare `atomic` also opens Codex's terminal client, linked into atomic
from Codex unforked, attached to the app-server at the project's link as
`codex --remote unix://<state>/app-server.sock` would be. Anywhere else (piped,
under a supervisor, on Windows) it serves as above, with no client; on a
Windows console it first says `atomic: Codex's terminal client does not open
on Windows yet; serving this project with no client`.

- **All-in-one.** Holding the lock, it opens the client once the runtime runs,
  on its own server, and says `atomic: opening Codex's terminal client on
  this project's app-server; closing it stops this project's runtime`.
  Closing the client stops the runtime as a signal does: no step starts,
  running steps get up to 10 seconds to reach a checkpoint, the console's
  record is removed, and the process exits, which releases the execution
  lock; nothing hands the work to a background process, and unfinished runs
  continue with the next `atomic serve` or `atomic runs resume`. A signal
  stops it the same way, closing the client first. It exits 0 when the
  person quit the client and the steps reached their checkpoints, and 1 when
  the client stopped on an error or could not open (when the app-server did
  not start, it warns and serves with no client). The client and the runtime
  are one process, so suspending the client (Ctrl-Z) suspends the runtime
  too, until it is resumed.
- **Attached.** Refused the lock, it opens the client on the holder's server,
  but only when that server answered at the link, after naming the holder's
  console (or serving the console alone, which closing the client stops).
  Closing the client then ends only this process: the holder, such as a
  supervised `atomic serve`, goes on running its workflows.

The client opens a new session in the directory atomic was started in, or the
project's root when that is outside the project, as `codex` does in a
directory, on the project's model; Codex asks once whether to trust the
folder. The session is configured by atomic, not by the client (see [attach a
Codex client](#attach-a-codex-client)): what it can read and write, and what it
cannot, is what that section lists. The atoms' threads are in the client's
session list (`/resume`), but none is opened for you, and the client does not
steer one: it sends its own working directory, approval policy and sandbox
with every turn, and atomic refuses a turn whose settings are not the ones it
gave the thread, so a turn typed into an atom's thread is refused unless the
client's settings happen to be that atom's own. One that has finished is not
loaded again.

The same holds for the session itself, whose approval policy atomic sets to
`on-request`. Answering "no" when Codex asks whether to trust the folder, or
picking another policy with `/approvals`, makes the client ask for another
policy with every turn, and every turn is then refused with

```text
invalid thread settings override: invalid value for `approval_policy`: `UnlessTrusted` is not in the allowed set [OnRequest], which atomic gives this thread (set by <unspecified>)
```

(naming the policy asked for) until you choose the default preset in
`/approvals`, which asks for `on-request`. A trusted project whose
`.codex/config.toml` sets `approvals_reviewer = "auto_review"` has every turn
refused the same way, naming `approvals_reviewer` and `AutoReview`.
When the client closes it prints the session's token usage, and no hint to
`codex resume`, which does not reach atomic's server.

What the client records, its state databases, is in the project's private
state, `codex-client/`; it writes no log of its own, its tracing being set to
go nowhere. The files you attach or paste, a plan you approve and the
feedback logs it stages go to the app-server's own home, which on atomic's
server is the project's private state too. The rest stays in the project's
Codex home, as any Codex client's there would, since Codex has no setting that
moves it: the prompts you type (`history.jsonl`, readable by you alone; past
1 MiB, or your own `history.max_bytes`, set with `-c` or in the Codex home's
`config.toml`, if that is less, Codex drops the oldest prompts down to four
fifths of it, keeping the newest whatever its size), how often you used each
mention (`mention_usage.json`, and the lock it takes to rewrite it,
`mention_usage.lock`), a marker for each session
the client opens (`tui-thread-reference-capabilities/`), a cache of the model
a session returns to (`tui-luna-reserve/`) and the viewers of inline
visualizations (`visualization-viewers/`). atomic makes each of these, empty
and private, before any atom's thread starts, with `attachments/` and
`sessions/` for a client on an app-server of its own, and atoms' commands are
denied every entry of the Codex home but its `tmp/`, and the temporary files
(`.tmp*`) the client writes there before renaming one over `mention_usage.json`.
On Linux these file denials take effect when each command starts. A command
already running when the client creates a temporary mention-history file can
read the new file, including after the client renames it to `mention_usage.json`. One already there as something else, such as a link, refuses the atom's
turn. A session's transcript is kept by atomic's app-server in memory, never on disk. While the client is open, whatever the process
writes to standard error, atomic's own lines included, goes to
`terminal-client-<pid>.log` in the project's private state, each line
redacted, instead of drawing over the client: a line longer than 64 KiB is
left out whole, and lines the file cannot take in time are left out and
counted. When the client closes, or the process exits while it is open, the
count of those lines and the last 20 of them are printed. A panic is written
through atomic's redaction while the client is open too: Codex's client
installs a panic hook of its own as it starts, and atomic puts its own back
within 50 ms, and every 50 ms after, in one swap, whatever hook has taken its place.
Before the runtime recovers any run, atomic checks what the client starts
with (its arguments and the configuration it loads), so that an error there
is said before anything runs rather than ending the process once it does.

Codex's client makes calls of its own besides the person's turns:

- As it starts it fetches an announcement from `raw.githubusercontent.com`,
  through the machine's proxy settings, which no setting turns off; with no
  network it waits at most two seconds and opens without one.
- To give a session a title it would ask the model on a hidden thread of its
  own. That turn would be a model call on the project's endpoint that no
  budget or usage record of atomic's counts, so atomic's server refuses the
  thread and no title call is made. The session then has no name, and the
  client shows its first prompt in its place; asked to rename it, the client
  suggests none. It asks again with each prompt while the session has no
  name, each time refused before any model is called.
- To recap a session, after a while away and then every few turns, or for
  `/recap`, it would ask the model on another hidden thread. atomic's server
  refuses that thread too, so no recap call is made, and `/recap` says it
  could not make one.

For a link to another process's console, bare `atomic` makes the token and
writes only its SHA-256, with the holder's token for this taking of the lock,
as a file in the project's private state (`console-links/`), with the time it
was made; the holder takes
that file as the link is opened, so it opens once, and refuses one left for an
earlier taking of the lock, one made more than 10 minutes ago or later than
now, one that is not a regular file and one it cannot read or remove. The holder clears the directory when it starts serving and
when it stops. Where no file can be written there, bare `atomic` warns and
prints no link.

Whoever holds the execution lock writes beside it, in the project's private
state, its process and a token new each time the lock is taken; the lock's
holder, when it serves the console, records its URL with that token (a bare
`atomic` serving the console alone records nothing). Bare `atomic` names a
console only from a record whose token is the current holder's and whose URL
is a loopback address, and taking the lock, for any command, removes any
record a previous holder left. Neither file can stop a command: one that
cannot be removed or written is a warning, and then no console is named.

`atomic run`, `atomic runs resume` and `atomic serve` each hold the project's
execution lock while they run. A second one is refused with the process id and
command of the one that holds it, so two processes never execute the same
project's runs. The lock is released only when its process exits.

`atomic serve`, `atomic run` and `atomic runs resume` stop on SIGTERM, SIGINT,
SIGHUP or SIGQUIT, except one they were started ignoring, as under `nohup` or
as a shell's background job, which they keep ignoring. No step starts after the first signal, and running steps get
up to 10 seconds to reach a checkpoint; a second signal ends that wait at
once. A command still running then is killed, with everything it
started, also under `--runner process`, and the process exits without recording
how the command ended. On Linux it exits, freeing the project's execution lock,
only once every process it started has ended, one in another process group or
session, such as a sandboxed command, included; atomic's own git is let finish,
within its ten-minute time limit, rather than killed. A step whose atom ends
while atomic stops records nothing, whatever ended it, a killed command, a
model turn's or a compiler's included, so it stays unfinished too. It names any process still running after ten seconds, and
again every thirty, and goes on waiting: only SIGKILL ends that wait, as it
ends atomic at once. The same holds however the command ends, by an error
included, though not when atomic itself panics. A process that left atomic's
descendants, as one that daemonizes outside its sandbox's process namespace
does, is not found. Elsewhere than Linux, atomic kills each command's process
group and exits without waiting, so a process that left the group may outlive
it and its lock. Before it exits, it stops the Codex app-servers it hosts (see
[attach a Codex client](#attach-a-codex-client)), each with every task it
started, giving each five seconds, and removes their sockets and the links to
them, the project's `app-server.sock` among them; a client attached to one is
disconnected, and a second signal exits without waiting for them. Then it exits: `atomic serve` with status 1, `atomic run` and
`atomic runs resume` with status 130, leaving the run for `atomic runs resume`. Unfinished work stays recorded for the
next `serve` or `runs resume`, and an interrupted command runs again only if it
declares `effects.external` as `read-only` or `idempotent`; any other is parked
as `outcome_unknown`. A step waiting for room on the execution backend gives up
its wait at the first signal. Besides 130, `atomic run` and `atomic runs resume`
stop with 75 when a step found no room within `--backend-wait`, on the
execution backend or on the disk for atomic's own writes (its run's build caches
and its worktree's directory), and with 78 when
the sandbox cannot start; either way the run stays unfinished, with nothing
recorded, for `atomic runs resume`. Each command runs in a process group of its own (under
`--runner process`, its runner's), and on Linux it is killed if atomic dies.
Whatever a command leaves running in its group when it ends is stopped then
(under `--runner process`, when its runner ends). Output that arrives more than
two seconds after a command exits is not its output, so a process that left
its group, such as one started with `setsid`, cannot hold the step open,
though atomic stops it only when it stops itself. A runner
ignores the stop signals a command in its group might send it.

One process recovers a run at most five times at the same step before it fails
it as dead-lettered (a run that gets further counts afresh), so a step whose process keeps dying stops soon; restarting
`atomic serve` does not count against a run. The engine parks a run
(`MAX_RECOVERY_ATTEMPTS_EXCEEDED`) when it stops without finishing more times than
the engine allows, and at once when atomic's own workflow code panics: a panic is
a bug in atomic, and would likely happen again. `atomic run`, `atomic runs resume`
and `atomic serve` (when it happens while serving, and when it starts) name the
cause, with the panic's message redacted; the message is kept in the project's
private state. A parked run goes on with `atomic runs resume`, once the cause is
fixed.

A resumed run goes on a queue of the resuming executor's own: only
`atomic runs resume` and `atomic serve` of that executor run it, and
`atomic run` only ever runs the run it started.

Each run is stamped with the layout of the durable steps atomic records, not
with the build that started it, so a rebuilt or upgraded atomic with the same
layout resumes and recovers it. A run of another layout is refused by
`atomic runs resume` and listed by `atomic serve`, which leaves it as it is.

On a PostgreSQL store several projects share, `atomic serve` lists, takes
and recovers only its own project's runs. Give each project's processes an
executor identity of their own: when an identity, set in user configuration
for example, owns another project's unfinished run that recovery would
take, `atomic serve` refuses to start rather than run that project's run in
this one's code, and says how many such runs there are without naming them.
Atomic refuses to start when the durable engine's own version variable
(`DBOS__APPVERSION`) is set.

| Setting | Meaning |
| --- | --- |
| `ATOMIC_PROFILE` (`--profile` on config, check, run, eval, serve and runs resume) | Select `atomic.<profile>.yaml` beside the resolved project or workspace member's manifest; the flag wins. A missing file is refused. On resume, this selects current process settings and does not replace a finished step's recorded context. See [configuration](configuration.md#the-layers) |
| `ATOMIC_MODEL_BASE_URL`, `ATOMIC_MODEL` (`--model-base-url`, `--model`) | The OpenAI-compatible endpoint and model that model atoms use; `ATOMIC_MODEL_API_KEY_ENV` names the variable holding its key |
| `ATOMIC_DATABASE_URL`, `ATOMIC_DATABASE_SCHEMA` | PostgreSQL instead of the project's local SQLite store; the schema defaults to `atomic` |
| `--owner-stopped` (`runs resume` only) | On PostgreSQL, take over a run another executor owns, asserting that executor has stopped; without it such a resume is refused |
| `ATOMIC_EXECUTOR_ID` (`--executor-id`) | This process's identity as owner of its runs: unique to the process and the same across its restarts, so a restart recovers its own unfinished runs and no one else's. Required on PostgreSQL |
| `ATOMIC_RUNNER` (`--runner`) | `local` (the default) runs exec atoms' commands as child processes; `process` runs each in an `atomic runner` process of its own, which sees only `PATH` from its parent |
| `backend_wait`, `ATOMIC_BACKEND_WAIT` (`--backend-wait`) | How many seconds, a whole number of at least 1, a step waits for room: on the execution backend for its workspace, or on the disk for atomic's own writes (its run's build caches and its worktree's directory), each wait with its own clock; a checkout git cannot finish fails the step instead. Then `atomic run` and `atomic runs resume` stop, the run unfinished with nothing recorded and exit code 75, for `atomic runs resume`; `atomic serve` sets the step aside, says so, and keeps trying at most 30 seconds apart, saying so each time, and the run goes on once there is room. `atomic eval` waits no longer for each case. Without it a step waits for as long as it takes |

`atomic --remote <url>` and shared/team service access arrive in **v0.5**, with
identity and transport controls.

`atomic runner` is the same binary in its other role: it reads one command
request on standard input, runs it, writes the result on standard output and
exits with a code from a fixed set, separated by what the control plane does
about it. It creates no state directory.

| Exit code | Meaning | Control plane |
| --- | --- | --- |
| 0 | Ran the request | Reads the result |
| 64 | Usage error | Fails the attempt, no retry |
| 78 | Configuration or credential error | Fails the attempt, no retry until fixed |
| 75 | Workspace lease held elsewhere | Waits, then tries again a bounded number of times |
| Any other, or a signal | Crash | Never runs the command again: it may have run, so the step's attempt is interrupted, and only a command declared `read-only` or `idempotent` runs again; any other is parked as `outcome_unknown` |

Its stderr is attached to a failure as it is, never parsed. Runners reached over
the network and other execution backends are planned for the platform stage.

See [local and team operation](../operations/running-atomic.md) for roles and storage.

`atomic render` without `--run-id` is an ephemeral preview: each invocation uses
current atom sources, settings and declared environment values. Supply
`--context-settings` for each contextual preview. With an explicit `--run-id`,
Atomic checkpoints public context and restores it on subsequent invocations;
changing the compiled atom requires a new run identity. Checkpoints carry a
keyed authentication tag, checked using a private key in the host state directory.
Unsigned checkpoints from earlier implementations are refused; use a new run id.
The key and checkpoints must remain outside model-accessible paths. Their public
SHA-256 digest alone is a consistency check, not proof of host authorization.
