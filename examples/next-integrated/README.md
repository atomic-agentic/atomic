# Atomic TSX + Next.js — Integrated Architecture Proposal

This directory (`prototypes/next-integrated`) is a ground-up redesign of the `prototypes/next-handoff` spike against Atomic 0.4.

It solves two core problems in `next-handoff`:
1. **Developer Experience (DX)**: Turning a brittle, 41-line state-machine + Webpack-hacked setup into a **super-simple, declarative TSX implementation** that works natively with standard Next.js 16 (Turbopack or Webpack).
2. **Runtime Bindings**: Replacing the 824 MB patched-Deno binary, discarded `:memory:` refhost, and 1 MiB C-ABI `Deno.dlopen` FFI shim with an **optimal binding between the Atomic TSX runtime (`atomal`) and underlying Atomic 0.4 (`atomic-core`, `atomic-durable`, `atomic-graph`)**.

---

## Quick Comparison: `next-handoff` vs `next-integrated`

| Area | `prototypes/next-handoff` (Current Spike) | `prototypes/next-integrated` (Proposed) |
|---|---|---|
| **Agent authoring** | 41 lines in `pickup.agent.tsx`: two `useAgentState` hooks, manual union schema (`draft \| { lookup: "inventory" }`), manual `AgentOutput` unwrapping, manual `step()`, `<Result>`, `defineAgent()` | ~25 lines in `agents/pickup.tsx` (or inline in `actions.tsx`): `<Agent>`, `<Stable>`, `<Session>`, `<Untrusted>`, `<Tool>`, `<Output schema validate>` |
| **Next.js config** | `withAtomic()` (64 lines of private Webpack loader/layer/NormalModuleReplacementPlugin hacks) + forced `next build --webpack` (breaks Turbopack) | **1 line**: `serverExternalPackages: ["@atomic/tsx", "@atomic/native"]` in `next.config.mjs` — works with **Turbopack** & Webpack |
| **Dependencies** | Dual React (`react@19.3.1` + `atomic-react: npm:react@19.2.0`), `react-reconciler`, `@noble/hashes`, `renderer-types.d.ts`, `tsconfig.json` path hacks | Standard Next.js deps + `@atomic/tsx` |
| **File conventions** | Mandatory `*.agent.tsx` extension; cannot inline `<Agent>` in a Server Action | Any `.tsx` file — or inline directly inside a Server Action / Route Handler |
| **Runtime launcher** | 824 MB concatenated binary (`ATMCORE2`: patched Deno 2.9.8 + `atomic` + `.so`) + custom `atomic.deno.json` + `atomic deno run` | Standard `next dev` / `next build` / `next start` on Node.js, Deno, or Bun |
| **Atomic 0.4 binding** | In-memory JS refhost (discarded per request) + `Deno.dlopen` C-ABI with 1 MiB fixed buffer, new Tokio RT & `reqwest::Client` per turn, no cancel, no streaming, `Metering::none()` | Unified `crates/atomic-host` (real `Durare`, `LiteRuntime` + tools, `CodexRuntime`, `Metering`, pooled HTTP, `CancellationToken`) exposed via **`crates/atomic-napi`** (Node/Deno/Bun N-API) + **IPC/UDS fallback** over the canonical `Host` protocol |
| **Multi-turn & repair** | Hacked `engine: "lite"` on `CodexAgentSpec` with `maxTurns: 1`; validation failure crashes request | First-class multi-turn `<Agent>` with journaled `<Tool>` reads + automatic `<Output validate>` repair turns |

---

## Layout (in `atomic` `release/v0.4.0`)

```
crates/atomic-host/                    # Canonical Rust Host service on atomic-durable (Durare) + `atomic host` CLI
crates/atomic-napi/                    # In-process napi-rs binding (`atomic-agentic-napi`) for Node.js, Deno, and Bun
packages/atomic-tsx/                   # `@atomic/tsx` runtime SDK + canonical Host bridge + tests
examples/next-integrated/
├── README.md                          # This overview
├── DESIGN.md                          # Architecture & binding design
├── deno.json                          # Deno 2 tasks (test, test:durare, build, dev, start)
└── web/                               # Clean Next.js 16 App Router app (Turbopack-ready)
```

---

## Developer View

### 1. Define an agent in plain TSX (`web/app/agents/pickup.tsx`)

```tsx
import { z } from "zod";
import { Agent, Output, Session, Stable, Tool, Untrusted } from "@atomic/tsx";
import { needsSecondPick, type Order } from "../../lib/pickupOrder";

export const ShiftBrief = z.object({
  draft: z.string().trim().min(1).max(600),
  evidence: z.string().min(1).max(240),
}).strict();

export function PickupBrief({ order, note }: { order: Order; note: string }) {
  return (
    <Agent name="pickup-brief" maxTurns={3}>
      <Stable>
        Write a shift brief for the incoming pickup desk associate.
        Quote the associate note verbatim in `evidence`, and never mark a pickup ready.
      </Stable>

      <Session>
        <Untrusted source="pickup">
          {{ orderId: order.id, ordered: order.ordered, picked: order.picked, note }}
        </Untrusted>
      </Session>

      {needsSecondPick(order) && (
        <Tool
          name="check_inventory"
          description="Check on-hand stock count for this order's item"
          schema={z.object({})}
          execute={async () => ({ onHand: 3 })}
        />
      )}

      <Output
        schema={ShiftBrief}
        validate={(out) =>
          note.includes(out.evidence) || "Evidence must quote the associate note verbatim."
        }
      />
    </Agent>
  );
}
```

### 2. Run it from a Next.js Server Action (`web/app/actions.tsx`)

```tsx
"use server";

import { run } from "@atomic/tsx";
import { PickupBrief, ShiftBrief } from "./agents/pickup";

const { output, turns, toolCalls } = await run(
  <PickupBrief order={input.order} note={input.note} />,
  { schema: ShiftBrief },
);
```

### 3. Configure Next.js (`web/next.config.mjs`)

```js
/** @type {import("next").NextConfig} */
const nextConfig = {
  serverExternalPackages: ["@atomic/tsx", "@atomic/native"],
};

export default nextConfig;
```

---

## Run & Verify (Deno 2)

From `examples/next-integrated/`:

```sh
# 1. Run all unit & integration tests (with strict type-checking)
deno task test

# 2. Install web dependencies & build with Next.js 16 Turbopack
(cd web && deno install)
deno task build

# 3. Start production server with scoped Deno permissions (no -A)
ATOMIC_MODEL_BASE_URL=https://api.openai.com/v1 \
ATOMIC_MODEL=gpt-4o-mini \
ATOMIC_MODEL_API_KEY=... \
deno task start --hostname 127.0.0.1 --port 48376

# Or run the dev server:
deno task dev
```

See [DESIGN.md](./DESIGN.md) for the complete architectural review, binding analysis, and 0.4 integration plan.
