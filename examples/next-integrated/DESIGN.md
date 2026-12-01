# Architectural Review & Redesign: Next.js + Simple Agent Integration on Atomic 0.4

## 1. Review of `prototypes/next-handoff`

`prototypes/next-handoff` proved one narrow point — that Atomal's reconciler can execute inside a Next.js server request and call Rust's `LiteRuntime` / `CodexRuntime` — but its architecture introduces severe developer friction and undermines Atomic 0.4's core runtime guarantees.

### 1.1 Developer Experience Problems

1. **Imperative state machine instead of declarative TSX (`web/app/pickup.agent.tsx`)**
   - Because `integrated/deno/jsx-agents.patch` bolted `<Agent>` onto `<CodexAgent>` with `maxTurns: 1` and no tool support, a 2-turn inventory-lookup workflow could not be expressed as an `<Agent>` with a read tool.
   - Instead, the developer had to invent a union output schema (`draft | { lookup: "inventory" }`), track two separate `useAgentState<AgentOutput | null>` slots (`first`, `second`), manually inspect `turn.status !== "done"`, manually re-parse `turn.output` (even though `<Output schema>` already parsed it), manually guard `if (lookup && (!mayLookup || second))`, manually call `step("inventory", ...)`, manually key two `<Agent>` instances, manually emit `<Result value={...} />`, and wrap the component in `defineAgent(Pickup, { output: handoff, maxTurns: 2 })`.
   - Even a bare 1-turn agent (`integrated/codex-probe.agent.tsx`) required a Zod `.transform()` just to unwrap `AgentOutput`'s `{ status: "done", output }` envelope.
   - Validation failures (`!note.includes(answer.evidence)`) threw an uncaught error instead of triggering a bounded repair turn.

2. **Invasive Webpack-only compiler hacks (`integrated/next.mjs`)**
   - Forces `next build --webpack`, completely breaking **Turbopack** (Next.js 16's default bundler and dev server).
   - Reaches into private Next.js internals (`next/dist/build/webpack/loaders/...`, `defaultLoaders.babel`, regex-stripping `next-swc-loader`/`next-flight-loader`, injecting a custom Webpack `layer: "atomic"`, and rewriting imports with `NormalModuleReplacementPlugin`).
   - Requires every Next.js app to install **two copies of React** (`react@19.3.1` and `atomic-react: npm:react@19.2.0`), `react-reconciler`, `@noble/hashes`, a custom `renderer-types.d.ts`, and `tsconfig.json` `paths` overrides.
   - Forces a magic `*.agent.tsx` filename convention and forbids authoring `<Agent>` inline in a Server Action or Route Handler.

3. **Non-standard runtime packaging (`integrated/deno/main.rs`, `web/atomic.deno.json`)**
   - Next.js cannot run under standard `next dev` / `next start` (Node.js, Deno, Bun, Docker, Vercel).
   - Instead, it requires an **824 MB concatenated binary** (`ATMCORE2`: debug Deno 2.9.8 + release `atomic` + `libatomic_jsx_host.so`) plus a custom `atomic.deno.json` manifest with `--allow-write=.next/server/route-cache` and `--allow-ffi`.

### 1.2 Runtime Binding Problems (Atomic TSX Runtime ↔ Underlying Atomic 0.4)

1. **Bypasses Atomic 0.4's actual Host, Journal, and Durability (`agent/runtime.tsx`)**
   - Opens Atomal's JS test harness (`openReferenceHost({ path: ":memory:" })`) per request and destroys it in `finally { host.closeDatabase(); }`.
   - Completely bypasses `atomic-durable` (`Durare`, `renderer_journal::Projection`), `atomic-graph` (`renderer_admission`, claims, epochs), `atomic/src/renderer_inspect.rs` (`atomic show` / Console), `Metering`, `Artifacts`, and `atomic.yaml` model/credential resolution.
   - Hardcodes `Metering::none()`, `Artifacts::none()`, and raw `ATOMIC_MODEL_BASE_URL` / `ATOMIC_MODEL` env vars in `jsx-host/src/lib.rs`.

2. **Suboptimal C-ABI `Deno.dlopen` FFI bridge (`agent/model.ts` ↔ `integrated/jsx-host/src/lib.rs`)**
   - **Fixed 1 MiB buffer cap**: `new Uint8Array(1024 * 1024)` — any larger reply returns `0` and fails.
   - **Duplicate Tokio runtime**: spawns a second 4-thread Tokio runtime with 16 MiB stacks (64 MiB stack reservation) inside the `.so` while the host JS runtime already owns an event loop.
   - **Zero HTTP connection pooling**: constructs a brand-new `LiteRuntime` and `reqwest::Client` on every single turn.
   - **Broken cancellation**: JS `AbortSignal` rejects the JS promise, while the Rust future runs detached for up to 40 seconds (`tokio::time::timeout(Duration::from_secs(40), ...)`), leaking tokens and connections.
   - **No streaming / observability**: blocks until the full turn finishes; only emits ad-hoc `node:diagnostics_channel` post-hoc events.
   - **No multi-turn / thread resumption**: rejects `request.after` and passes fake `worktree` / `commit: "read-only"` fields through `CodexAgentSpec`.
   - **Breaks Deno sandboxing**: requires `--allow-ffi`, giving loaded native code full process OS privileges.

---

## 2. Proposed Architecture (`prototypes/next-integrated`)

### 2.1 Why Dual-React Webpack Hacks Are Completely Unnecessary

Why did `next-handoff` collide with Next.js's React?
1. Next.js App Router compiles Server Components and Server Actions under the `react-server` export condition (which omits client hooks like `useState`, `useEffect`, and `__CLIENT_INTERNALS_...`).
2. When Next.js bundled `atomal/src/renderer/*`, `atomal`'s own imports of `react` resolved to Next.js's `react-server` build and crashed.

**Key empirical insight**:
In React 19 (both `react@19.3.1` RSC and `react@19.2.0` client), JSX element descriptors share the **exact same global symbols**:
- `$$typeof === Symbol.for("react.transitional.element")`
- `Fragment === Symbol.for("react.fragment")`
- `Suspense === Symbol.for("react.suspense")`

And per Atomic's own authoring rules (`atomal-design-doc.md`), **agent components never import hooks from `"react"`** — every hook (`useAgentState`, `useBudget`) and read (`step`, `files`, `shell`) comes from `@atomic/tsx`.

Therefore:
1. **`@atomic/tsx` encapsulates its own pinned `react@19.2.0` + `react-reconciler@0.33.0`** internally (so the reconciler and all Atomic components/hooks always share one isolated React instance).
2. **Next.js declares one line in `next.config.mjs`**:
   ```ts
   export default { serverExternalPackages: ["@atomic/tsx"] };
   ```
3. Next.js (Turbopack **or** Webpack) compiles `app/actions.tsx` and `app/agents/pickup.tsx` normally. The JSX expressions produce plain `Symbol.for("react.transitional.element")` descriptors. When `run(<PickupBrief ... />)` hands that tree to `@atomic/tsx`'s isolated Atomal reconciler, every hook, effect, Suspense boundary, and prompt commit runs inside `@atomic/tsx`'s own dispatcher — **zero Webpack plugins, zero dual-React in `package.json`, zero `*.agent.tsx` extension, 100% Turbopack compatible, and inline `<Agent>` works directly inside a Server Action**.
4. Client-bundle protection uses standard `package.json` conditional exports (`"browser"` / `"default"`) rather than a Webpack plugin.

### 2.2 Super-Simple Declarative TSX API (`@atomic/tsx`)

An agent author writes **pure, declarative TSX**:

- `<Agent name model? maxTurns? maxTokens? onDone?>` — First-class multi-turn simple agent backed by `LiteRuntime` (with native tool calling + structured output).
- `<CodexAgent ...>` — Existing coding agent backed by `CodexRuntime` (unchanged semantics).
- `<Stable>`, `<Session>`, `<Turn>`, `<Section title>`, `<Untrusted source>` — Existing cache-tier and cryptographic prompt-fencing primitives from Atomal.
- `<Tool name description schema execute />` — Declarative read-only tool attached to `<Agent>`.
  - Tool schemas are automatically hoisted into the **stable prefix** so they never bust prompt caches.
  - Every tool execution is **journaled as a `read` entry** (`[scope, $tool#<turn>#<callId>]`), guaranteeing crash-safe replay without duplicate side reads.
  - Tool outputs are automatically returned to the model in the next turn (and fenced when untrusted).
- `<Output schema validate? />` — Single source of truth for JSON Schema constrained decoding, Zod parsing, and custom domain validation.
  - If parsing or `validate(output)` fails (returns `false` or a corrective error string), `<Agent>` automatically runs a **bounded repair turn** with the feedback up to `maxTurns`.
- `run(element, options?)` — Mounts the TSX tree on Atomal's reconciler, binds to the optimal Atomic `Host`, awaits root settlement, and returns `{ output, turns, toolCalls, usage, journalId, status }` directly (no `defineAgent`, no `<Result>` boilerplate for single-agent trees, no `AgentOutput` envelope unwrapping).
- `stream(element, options?)` — Same execution, yielding typed `AgentEvent` updates (`start`, `turn:start`, `tool:call`, `tool:result`, `repair`, `turn:done`, `done`) for streaming Next.js UIs.
- **Full scale-up path**: The exact same `run()` and reconciler support `<Sequence>`, `<Parallel>`, `<Scope>`, `useAgentState`, `step`, `<Effect>`, `<Ask>`, and `<CodexAgent>` when a workflow outgrows a single `<Agent>`.

### 2.3 Optimal Binding Between Atomic TSX Runtime and Underlying Atomic 0.4

Instead of bypassing Atomic 0.4 with an in-memory JS refhost + C-ABI FFI, **all runtimes converge on ONE Rust host core (`crates/atomic-host`) speaking ONE canonical `Host` protocol (`atomal/src/host.ts`)**:

```
Next.js / Node.js / Deno / Bun              Standalone CLI (`atomic run`)
         │                                               │
    @atomic/tsx                                   renderer_child (deno_core)
  (Atomal Reconciler)                             (Atomal Reconciler)
         │                                               │
   Host interface (atomal/src/host.ts)                   │
    ├── Default: @atomic/native (napi-rs)                │
    │     • Async Tokio -> JS Promise                    │
    │     • AbortSignal -> CancellationToken             │
    │     • Streaming events via ThreadsafeFunction      │
    │     • Zero buffer size limit                       │
    │     • Works in Node.js, Deno & Bun!                │
    └── Optional: Host IPC client (UDS / stdio) ─────────┘
          • Same framed NDJSON HostCall/HostReply wire
          • Process isolation / shared `atomic serve` daemon
                         │
                         ▼
         crates/atomic-host (Atomic 0.4 Rust Core)
          ├── atomic-core:    Pooled LiteRuntime (+ tool_calls), CodexRuntime,
          │                   Config/ModelEndpoint, Metering, Artifacts
          ├── atomic-durable: Durare (SQLite/Postgres), renderer_journal, Gates
          └── atomic-graph:   Claims, Epochs, renderer_admission, Work Items
```

#### Why `crates/atomic-host` + `crates/atomic-napi` (+ IPC fallback) is Optimal

1. **One canonical `Host` contract — zero split brain**
   - The TSX runtime speaks the exact `Host` RPC interface defined in `atomal/src/host.ts` (`hello`, `append`, `fold`, `snapshot`, `claim`, `heartbeat`, `close`, `read`, `propose`, `hold`, `ask`, `setTimer`, `readSignals`, `command`, `turn`).
   - Every journal entry lands in real `Durare` storage (`atomic-durable/src/renderer_journal.rs`) under real `atomic-graph` claim/epoch fencing, so runs are immediately durable, resumable, metered (`Metering`), and inspectable in `atomic show` and `atomic console` (`renderer_inspect.rs`).
   - Ephemeral mode (`durability: "ephemeral"` or `:memory:` SQLite inside `Durare`) is still available as a config flag for fast request-scoped runs — using the **same** Rust host code path, not a separate JS refhost!

2. **Why `napi-rs` (`crates/atomic-napi`) beats `Deno.dlopen` C-ABI**
   - **Universal JS runtime support**: Node-API (`.node`) works natively in **Node.js, Deno, and Bun** without `--allow-ffi`, without patching Deno's CLI, and without shipping an 824 MB binary.
   - **Zero-copy / unbounded async promises**: `napi-rs` bridges Rust `async fn` directly to JS `Promise`s on a single shared Tokio runtime — no 1 MiB buffer cap, no raw pointer lifetimes, no `unsafe extern "C"`.
   - **True end-to-end cancellation**: Every in-flight call gets a `call_id` mapped to a `tokio_util::sync::CancellationToken`. When Next.js aborts a request (`AbortSignal`), JS calls `nativeHost.cancel(callId)` and Rust cancels the live `reqwest` HTTP stream or Codex subprocess immediately.
   - **Native streaming**: Rust emits `HostEvent`s (turn start/finish, token deltas, usage, journal appends) via a `napi::threadsafe_function::ThreadsafeFunction` without polling `fold()` every 10 ms (`watchMs: 10` in `next-handoff`!).
   - **Single pooled process host**: One `AtomicHost` per Next.js server (persisted on `globalThis` across `next dev` HMR) shares one Tokio runtime, one `reqwest::Client` connection pool, one `Durare` DB pool, and one `Metering` ledger.

3. **Clean protocol evolution for `TurnRequest` (Lite + Codex)**
   - Rather than overloading `CodexAgentSpec` with fake `worktree` / `sandbox` fields, `TurnRequest` uses a discriminated `agent` spec:
     - `{ engine: "lite", model, instructions, tools?, outputSchema? }` + `messages: ChatMessage[]`
     - `{ engine: "codex", model, worktree, sandbox, instructions, allowHosts?, outputSchema? }` + `input: string` + `after?`
   - `crates/atomic-host/src/lite_tools.rs` extends `LiteRuntime` with OpenAI-compatible `tools` / `tool_calls` (Chat Completions) and `function` / `function_call` (Responses API) while keeping all of `LiteRuntime`'s existing proxy safety (`proxied_key`), wire selection (`Wire::for_base_url`), `LimitField`, and `Metering`.

4. **Same `Host` core serves out-of-process / sandboxed deployments too**
   - Setting `ATOMIC_HOST_SOCKET=/run/atomic.sock` (or passing `host: connectHostIpc(...)`) switches `@atomic/tsx` from the in-process N-API binding to the **exact same `crates/atomic-host` service** over Unix domain socket / stdio (`crates/atomic-host/src/ipc.rs`).
   - Zero changes to any Next.js route or agent TSX file.

---

## 3. Concrete Changes Needed Against Atomic 0.4

| Component | Status in 0.4 (`2a718a84`) | Proposed Addition |
|---|---|---|
| `atomal/src/host.ts` | Has `Host`, `TurnRequest` (Codex-only) | Add discriminated `LiteAgentSpec` (`messages`, `tools`, `outputSchema`) + `toolCalls` on `TurnPayload` + optional `cancel` / push notifications |
| `atomal/src/renderer/` | Has `createRoot`, `Scope`, `CodexAgent`, `Prompt`, `reads`, `state`, `containers` | Add first-class `<Agent>`, `<Tool>`, `<Output validate>`, and `run()` / `stream()` wrappers (implemented in `packages/atomic-tsx/`) |
| `crates/atomic-core/src/lite.rs` | Has `LiteRuntime`, `Wire`, `LimitField`, `model_client`, `converse` | Add `converse_messages` with `tools` / `tool_calls` support (prototyped in `crates/atomic-host/src/lite_tools.rs`) |
| `crates/atomic-durable/src/renderer_journal.rs` + `crates/atomic-graph/src/renderer_admission.rs` | Already exists! Projects `Durare` steps into `fold()` pages and fences turn admission | Wire directly into `crates/atomic-host` instead of bypassing it with JS `:memory:` refhost |
| `crates/atomic-host` + `crates/atomic-napi` | Did not exist (spike used throwaway `jsx-host` `.so` + patched Deno) | New workspace crates implementing unified `AtomicHost` + N-API binding + UDS/stdio IPC server |
