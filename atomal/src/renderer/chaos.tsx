/** @jsxImportSource react */

import {
  createContext,
  Fragment,
  type ReactNode,
  useContext,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import type { EntryKind, Epoch, Host, JournalEntry, JournalId, Json } from "../host.ts";
import { encodeKey } from "../keys.ts";
import { canonical, type Issue } from "./host_config.ts";
import { openRoot } from "./root.ts";
import type { ChaosHooks } from "./runtime.ts";

export interface ChaosOptions {
  seed: number;
  /** Probability per recorded key. Defaults to 0.5. */
  suspendRate?: number;
  /** Maximum re-keys per mounted point. Defaults to 1. */
  remounts?: number;
  /** Lower bound for the jittered delay between re-keys. Defaults to 25 ms. */
  remountEveryMs?: number;
}

export interface ChaosRun {
  entries: JournalEntry[];
  issues: readonly Issue[];
  suspensions: number;
  remounts: number;
}

const tick = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** A seeded 32-bit sample in [0, 1), addressed by decision so scheduler order cannot shift the draws. */
function sample(seed: number, decision: string): number {
  let bits = (seed | 0) ^ 0x811c9dc5;
  for (let i = 0; i < decision.length; i++) {
    bits = Math.imul(bits ^ decision.charCodeAt(i), 0x01000193);
  }
  bits = Math.imul(bits ^ (bits >>> 16), 0x85ebca6b);
  bits = Math.imul(bits ^ (bits >>> 13), 0xc2b2ae35);
  return ((bits ^ (bits >>> 16)) >>> 0) / 0x100000000;
}

export function chaosHooks({ seed, suspendRate = 0.5 }: ChaosOptions): ChaosHooks & { suspensions: number } {
  const reads = new Map<string, Promise<void> | undefined>();
  let suspensions = 0;
  return {
    get suspensions() {
      return suspensions;
    },
    beforeRead(key) {
      const text = encodeKey(key);
      if (reads.has(text)) return reads.get(text);

      let pending: Promise<void> | undefined;
      if (sample(seed, `read:${text}`) < suspendRate) {
        suspensions++;
        // All readers of this key share the same promise until the next macrotask.
        pending = tick(0).then(() => {
          reads.set(text, undefined);
        });
      }
      reads.set(text, pending);
      return pending;
    },
  };
}

interface RemountRun {
  seed: number;
  limit: number;
  interval: number;
  active: boolean;
  committed: number;
}

const ChaosContext = createContext<RemountRun | null>(null);
const DepthContext = createContext(0);

/** Marks a subtree that can be remounted independently during a chaos run. */
export function ChaosPoint({ children }: { children?: ReactNode }): ReactNode {
  const run = useContext(ChaosContext);
  return run === null ? children : <RemountPoint run={run}>{children}</RemountPoint>;
}

function RemountPoint({ run, children }: { run: RemountRun; children?: ReactNode }): ReactNode {
  const depth = useContext(DepthContext);
  const [generation, setGeneration] = useState(0);
  const committed = useRef(0);

  useLayoutEffect(() => {
    if (generation !== committed.current) {
      committed.current = generation;
      run.committed++;
    }
    if (!run.active || generation >= run.limit) return;

    const delay = run.interval * (1 + sample(run.seed, `remount:${depth}:${generation}`));
    const timer = setTimeout(() => {
      if (run.active) setGeneration(generation + 1);
    }, delay);
    // StrictMode replays layout effects. Unmounting or replaying cancels the old timer.
    return () => clearTimeout(timer);
  }, [run, depth, generation]);

  return (
    <DepthContext.Provider value={depth + 1}>
      <Fragment key={generation}>{children}</Fragment>
    </DepthContext.Provider>
  );
}

/** Runs the tree with remounts, injected suspensions and StrictMode's development render replay. */
export async function runChaos(
  options: ChaosOptions & {
    host: Host;
    journal: JournalId;
    epoch: Epoch;
    element: ReactNode;
    settleMs: number;
  },
): Promise<ChaosRun> {
  const { host, journal, epoch, element, seed, remounts = 1, remountEveryMs = 25, settleMs } = options;
  const hooks = chaosHooks(options);
  const run: RemountRun = { seed, limit: remounts, interval: remountEveryMs, active: true, committed: 0 };
  const errors: unknown[] = [];
  const root = await openRoot(host, journal, epoch, {
    strict: true,
    chaos: {
      beforeRead: (key) => run.active ? hooks.beforeRead?.(key) : undefined,
    },
    watchMs: 10,
    onUncaughtError: (error) => errors.push(error),
  });
  try {
    root.render(
      <ChaosContext.Provider value={run}>
        <ChaosPoint>{element}</ChaosPoint>
      </ChaosContext.Provider>,
    );
    await tick(settleMs);
    run.active = false;
    await root.idle();
  } finally {
    run.active = false;
    root.unmount();
    await root.idle(); // Unmount can queue holds of its own.
  }

  errors.push(...root.store.errors);
  if (errors.length > 0) throw new AggregateError(errors, "Chaos run failed");
  // An explicit cursor includes entries from before the latest snapshot.
  const { entries } = await host.fold({ journal, after: 0 });
  return { entries, issues: root.issues, suspensions: hooks.suspensions, remounts: run.committed };
}

const allocatedIds: Partial<Record<EntryKind, readonly string[]>> = {
  proposal: ["operationId"],
  ask: ["gateId"],
  outcome: ["outcomeId"],
  turn: ["threadId", "turnId"],
};

function shapePayload(kind: EntryKind, payload: Json): Json {
  const ids = allocatedIds[kind];
  if (!ids || payload === null || typeof payload !== "object" || Array.isArray(payload)) return payload;
  return Object.fromEntries(Object.entries(payload).filter(([key]) => !ids.includes(key)));
}

export function journalShape(entries: readonly JournalEntry[]): string[] {
  // Independent scopes can commit in a different seq order under chaos. Sorting compares the
  // multiset of entries, including duplicates, and gives up checking their relative order.
  return entries.map(({ kind, key, payload }) =>
    canonical([kind, encodeKey(key), shapePayload(kind, payload)])
  )
    .sort();
}
