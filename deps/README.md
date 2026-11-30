# Pinned upstreams

atomic builds against exact revisions of the projects it depends on from git.
Each pin lives in one file here, and the build checks the rest of the workspace
against it.

| File | Upstream |
| --- | --- |
| [`codex.toml`](codex.toml) | [openai/codex](https://github.com/openai/codex), the `codex-rs` workspace, built from atomic's fork [atomic-agentic/codex](https://github.com/atomic-agentic/codex) |
| [`lock-exceptions.toml`](lock-exceptions.toml) | Where `Cargo.lock` differs from Codex's lockfile at the pinned revision, each with its reason. `Cargo.lock` starts from Codex's, and `scripts/lock-check.sh` fails on any unlisted difference |
| [`v8.toml`](v8.toml) | The prebuilt V8 archives atomic links, pinned by SHA-256 per target (`scripts/v8-archive.sh` verifies them), and V8 versions `Cargo.lock` holds but never builds, each with its reason. `scripts/lock-check.sh` fails when more than one other V8 version is locked; see [one V8](#one-v8) |
| [`forks.toml`](forks.toml) | Every fork the build uses, with its pinned revision: atomic's Codex and durare forks, and the forks Codex uses (sqlx, rusty_v8, crossterm) or Astro's compiler uses (Oxc). `scripts/forks-check.sh` checks it against `Cargo.lock`, and `scripts/lock-check.sh` checks that every crate Codex's lockfile takes from git resolves to Codex's version and source |

## Codex

atomic pins a Codex release tag rather than a commit on `main`, so that a bump
moves between releases upstream has published.

### atomic's Codex fork

atomic builds that tag from its fork,
[atomic-agentic/codex](https://github.com/atomic-agentic/codex), whose `atomic`
branch is the tag plus atomic's own commits. Every Codex git dependency points
at the fork, at the commit `rev` in `codex.toml` names; `tag` and
`upstream_rev` record the release the branch starts from. The checks read
Codex's files from the fork at that commit.

| Commit | Change | Why | Upstream |
| --- | --- | --- | --- |
| `a4b0cac` | `utils/pty`: the parent-death signal is best effort where `prctl` is refused (`EPERM`, `EACCES`, `ENOSYS`) | AWS Lambda's seccomp policy refuses every `prctl` call, so no command could start there in any sandbox mode. Found in atomic-deploy's AWS spikes | To offer |
| `f8e52f3` | `utils/pty`: skip the parent-PID check when no parent-death signal was armed; `EINVAL` is also "unavailable" | On iSH (openai/codex#40454) `prctl` answers `EINVAL` and the check then kills every child; the check only closes the race for an armed signal | To offer, with the commit above |
| `36233c0` | `app-server`: a test's model provider names `reject_redirects` | The field came with the redirect rejection commit and the crate's tests did not compile without it | With that commit |
| `6e25704` | `app-server`: an embedding host (`AppServerRuntimeOptions::host`) may supply the server's configuration, authentication and command environments, the threads' extension registry and global instructions, and each thread's configuration, and sees every thread event in-process; without a host nothing changes | atomic hosts the app-server its atoms run on and must keep each thread as it builds it: its whole configuration, no host skills or instruction files, its own native tools, and usage read from the thread's own events, not from notifications | To offer |
| `3ea8941` | `app-server`: the host is handed each thread `thread/start` starts (`on_thread_started`), and may keep its own logging (`installs_tracing`), so the server installs no subscriber, log database or feedback buffer; without a host nothing changes | atomic interrupts and shuts down a thread it stops waiting for, as it did before the server, and keeps the server's logs out of its own output and off disk | To offer, with the commit above |
| `1c7fc87` | `app-server`: the host may decide an approval a thread waits on before any client is asked (`decide_approval`), and narrow the decision a client sends for a command, a file change or a command's network access (`client_decision`); without a host nothing changes | atomic refuses an attended atom's approvals that would take a command out of its sandbox or give it more, and takes from a client only an approval of that one command or change, a refusal or a cancellation, so no client keeps a rule or a session-wide approval | To offer |
| `2b81582` | `app-server`: unit tests of the host's approval decisions | The commit above, tested | With that commit |
| `0bf42c8` | `app-server`: the host may refuse `thread/fork`, and `thread/resume` of a thread that is not running (`thread_reload_refused`), which build a thread's configuration without `thread_config`; without a host nothing changes | atomic builds every thread's configuration on its server itself, the person's own sessions included, so that each is denied what atoms' commands are; a fork or a reload would get one atomic never built | To offer |
| `5760a33` | `app-server`: the host may refuse a request that moves a thread's environments (`thread_environment_refused`): `turn/start`, `thread/settings/update` and `turn/settings/update` naming a working directory, workspace roots or environments; without a host nothing changes | atomic keeps every thread on its server where it started, since a new working directory moves what its sandbox lets it write without the checks atomic made when it built the thread | To offer |
| `fa9eaa5` | `app-server`: unit tests of both refusals, at each call site; the host's refusal of a resume comes before the stored thread is looked up, and only for a thread that is not running | The two commits above, tested | With those commits |
| `782a2fb` | `sandboxing`: on macOS, each directory from an unreadable root down to a writable root inside it gives its metadata alone (`file-read-metadata` on the literal path), so the writable root can be looked up from `/`; what is in those directories stays unreadable | atomic denies its whole `scratch/` and gives a turn its home inside it: without this, `mkdir -p "$HOME/.cache"` and `realpath "$HOME"` fail in a workspace-write turn on macOS, where Linux's sandbox reopens the path | To offer |
| `b132923` | `sandboxing`: a host may name the program that starts Seatbelt-confined commands (`set_seatbelt_launcher`), given exactly the arguments `sandbox-exec` would be, after leading arguments of its own; unset, nothing changes | atomic does not set it yet, so nothing changes; it is in the fork for atomic's own Seatbelt launcher | To offer |
| `b9760f8` | `windows-sandbox`: a root-only directory ACL update (`ensure_allow_mask_aces_with_inheritance` with zero inheritance) opens the directory for `READ_CONTROL \| WRITE_DAC` and writes the DACL with `SetKernelObjectSecurity`, in place of a `MAXIMUM_ALLOWED` open and `SetSecurityInfo`; children still gain nothing | `MAXIMUM_ALLOWED` includes delete access for the owner, so a handle on the directory without delete sharing, such as a process's current directory or the setup's background read-ACL helper, refused atomic's grant of traversal on the worktree's profile parents with a sharing violation (os error 32); share modes do not govern ACL access | To offer |
| `5e5de89` | `app-server`: the host may refuse a request that writes the server's configuration or applies it to its threads (`config_write_refused`): value and batch writes, experimental feature enablement, model-provider and skills configuration, extra skill roots, plugin and marketplace changes, external agent configuration import and the MCP server reload; without a host nothing changes | atomic sets the configuration of every thread on its server; a client's batch write with `reloadUserConfig`, or a feature enablement, would replace a running atom thread's MCP servers with what the client wrote into atomic's Codex home | To offer |
| `8c42fba` | `app-server`: the host may keep a loaded thread out of a refresh of threads' configuration (`thread_config_refresh_refused`), which a user-configuration reload and an MCP reload ask about each thread; without a host nothing changes | A sign-in or sign-out through the account requests reloads every thread's MCP servers from the server's files, which would drop an atom thread's `atomic` server | To offer |
| `04e8111` | `app-server`: while the host refuses configuration writes, the server's own writes of its `config.toml` are refused too, whatever request or task makes them (the configuration manager's writes, a skill's enablement, a thread's inferred project trust, kept in memory instead); the host may refuse a request that signs the server in or out (`account_change_refused`: login, gateway OAuth login, logout, Bedrock and GCP setup); an MCP reload's final sweep and a failed user-configuration reload ask `thread_config_refresh_refused` too; without a host nothing changes | A Bedrock or GCP setup, a sign-out's provider clearing and a plugin's background hook trust wrote atomic's Codex home outside the refused requests; a person's sign-out in Codex's client signed later atom turns out; the two sweeps disabled enterprise MCP authentication on threads atomic built | To offer |

Keep the branch small and each commit something upstream could take: when a
release includes a commit's change, drop the commit at the next bump, and when
none are left, point `codex.toml` back at openai/codex and remove the fork from
`forks.toml`.

A bump with the fork: rebase the `atomic` branch onto the new tag, push it, then
run `scripts/codex-bump.sh <tag> <fork commit>`, which looks the tag up upstream
and pins the fork commit. The facts below are re-checked against the fork's
commit, which differs from the tag only in the commits above.

These are the facts atomic depends on at the pinned revision, with the file
each one is read from (paths are relative to `codex-rs/`). Re-check every one
when the pin moves.

| Fact | Value at `rust-v0.169.0` | Read from |
| --- | --- | --- |
| Rust toolchain | `1.95.0`, with clippy, rustfmt and rust-src | `rust-toolchain.toml` |
| Edition | `2024` | `Cargo.toml` `[workspace.package]` |
| sqlx | `=0.9.0`, with `sqlx-core` and `sqlx-sqlite` patched to `transact-rs/sqlx` rev `10462fa4` | `Cargo.toml` |
| libsqlite3-sys | `0.39.1`, so no other crate in the graph may link a different `sqlite3` | `Cargo.toml` |
| schemars | `0.8.22` | `Cargo.toml` |
| rmcp | `=3.5.1` from `modelcontextprotocol/rust-sdk` rev `98a54789` | `Cargo.toml` |
| Patch sections | `[patch.crates-io]` (crossterm, sqlx-core, sqlx-sqlite, tokio-tungstenite, tungstenite, v8) and `[patch."ssh://git@github.com/openai-oss-forks/tungstenite-rs.git"]`, which redirects an SSH source to HTTPS. atomic copies both verbatim | `Cargo.toml` |
| `.git` is read-only under `workspace-write` | Added as a default read-only subpath of each project root, with `.agents`, `.codex` and `.aws` | `protocol/src/permissions.rs` |
| V8 stays out of the core path | Only `code-mode-runtime` depends on `v8`, and only `code-mode-host` depends on it. `core`, `app-server` and `tools` depend on `codex-code-mode`, which does not | the crates' `Cargo.toml` files |
| Crates atomic uses exist | `core-api`, `ext/extension-api`, `app-server`, `arg0`, `thread-manager-sample` | directory listing |
| The terminal client's entry point | `codex_tui::run_main(Cli, Arg0DispatchPaths, LoaderOverrides, Option<RemoteAppServerEndpoint>)`, `codex_tui::resolve_remote_addr`, and `Cli::no_daemon`, which keeps the client off Codex's shared background daemon; `sqlite_home` and `log_dir` move its state databases and logs out of the Codex home | `tui/src/lib.rs`, `tui/src/cli.rs`, `core/src/config/mod.rs` |
| The non-interactive mode's entry point | `codex_exec::run_main(Cli, Arg0DispatchPaths)`, which always starts Codex's app-server in the process (no remote mode); its `Cli` with `-c` overrides flattened beside it, as Codex's `codex-exec` binary parses it; `ConfigBuilder` with `ConfigOverrides` and `LoaderOverrides` as `run_main` builds them; named permission profiles in settings (`default_permissions`, `permissions.<name>.filesystem` with `:root`, `:minimal`, `:workspace_roots`, `:tmpdir`, `:slash_tmp`); `FileSystemSandboxPolicy::is_semantically_equivalent_to`; `EnvironmentManager::prepare_from_codex_home` and `prepare_from_env`; and the removed features (`realtime_conversation`, `remote_control`, `plugin_hooks`, `plugin_discovery_prefetch`) that read no setting | `exec/src/lib.rs`, `exec/src/cli.rs`, `core/src/config/mod.rs`, `core/src/config/permissions.rs`, `protocol/src/permissions.rs`, `exec-server/src/environment.rs`, `features/src/lib.rs` |
| The sample uses one Codex crate | `thread-manager-sample` depends only on `codex-core-api` | `thread-manager-sample/Cargo.toml` |

### Adding a Codex crate

A Codex crate atomic has not used before can bring dependencies `Cargo.lock`
does not hold yet, and cargo resolves them to their newest releases rather
than to Codex's. `scripts/lock-check.sh` lists each one ("is not in Codex's
lockfile"); pin it to Codex's version with
`cargo update -p <crate>@<version> --precise <Codex's version>`, dependents
first where one requires the other's newer release. A bump needs none of
this: `scripts/codex-bump.sh` reseeds `Cargo.lock` from Codex's lockfile,
which already holds every crate Codex builds.

## One V8

Two V8 builds cannot be linked into one binary, so atomic builds at most one
V8: one version of one V8 binding crate (`v8`, or deno_v8's alternative `v8x`).
`scripts/lock-check.sh` fails when `Cargo.lock` holds a second version that
[`v8.toml`](v8.toml) does not list as locked but unbuilt, and
`scripts/dev.sh scripts/lock-check.sh v8-built` proves with `cargo tree`
that each listed version stays out of the graph for every workspace feature
and target.

The one V8 is Codex's: its patch block points `v8` at Codex's rusty_v8 fork,
152.2.0 plus one Rust-only commit. atomic's Astro compiler worker and
captured helpers run on it through `deno_core`. The latest `deno_core`
release (0.413.0) requires `v8` 150.4.0 through `deno_v8` 0.5.0, so atomic
carries those two releases in [`third_party/deno`](../third_party/deno/README.md)
with the upstream change that moves them to 152.2.0 (denoland/deno pull
request 36665), and `scripts/codex-pin.sh` patches them in after Codex's
entries. When Codex moves to another V8, that change has to be carried for
the new version too, unless a `deno_core` release already reaches it; until
then the bump fails `scripts/lock-check.sh`.

The V8 that is built comes as a prebuilt static library from rusty_v8's
releases; Codex's fork changes only Rust code, so upstream's archives for the
same version link with it. Each target's archive and generated bindings are
pinned in [`v8.toml`](v8.toml); moving to another V8 means pinning that
version's archives here, for every release target and for the development
container's Linux targets. [Developing atomic](../docs/development.md#the-prebuilt-v8)
describes how builds read them.

## durare

atomic uses a fork of durare, ported to sqlx 0.9 so that it shares Codex's
sqlx and `libsqlite3-sys` versions. On SQLite, the fork also begins a
transactional step that may write `IMMEDIATE`, through the provider and
through a data source, so that another connection's commit cannot make the
step's body run again; fails a step whose body returns a lock conflict ten
times in a row, as a body waiting on its own step's lock does; and logs its
conflict retries. The fork's changes live on its `atomic`
branch and are kept small enough to rebase on upstream. A durare dependency
only resolves inside a workspace whose `[patch.crates-io]` patches
`sqlx-core`, `sqlx-sqlite` and `sqlx-postgres` to the same sqlx fork revision,
which atomic's Codex patch block does.
