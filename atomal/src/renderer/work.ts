// `useWork(filter)`: the beads this worker can run now, plus the beads it already holds.
//
// The work graph lives on the host. The renderer takes a `WorkSource` from `WorkContext` that
// lists beads for one worker through `Host.ready()`. A claimed bead stays in the list (with
// `held: true`) until it closes, so claiming it keeps its `<Claim>` in the tree. Beads held by
// another worker and closed beads leave the list at the next poll.
//
// The list is a live source on the Idle lane: the hook polls the source from a passive effect and
// applies a changed list as an idle-priority update, so a new poll never delays a commit that
// carries a result. An unchanged poll schedules nothing.
//
// `WorkContext` also carries what every `<Claim>` under it shares: the worker id, the options for
// each bead's child root, and an observer for claim events (for a worker process's log and for
// tests). It is provided by the process that runs the pool, never by agent code.

import { createContext, createElement, type ReactNode, use, useEffect, useState } from "react";
import { IdleEventPriority } from "react-reconciler/constants";
import type { Epoch, Host, JournalId, Json, WorkerId } from "../host.ts";
import { hostConfig } from "./host_config.ts";
import type { RootOptions } from "./root.ts";

// ---------------------------------------------------------------------------------------------------
// The source

/** One bead in a worker's list. */
export interface WorkItem {
  id: JournalId;
  /** True while this worker holds the bead's claim and its lease has not run out. */
  held: boolean;
  type?: string;
}

/** Which beads a pool wants. */
export interface WorkFilter {
  /** Only beads whose id starts with this. */
  prefix?: string;
  /** Only beads created with one of these types. A bead with no type never matches. */
  types?: string[];
}

/**
 * The smallest read `useWork` needs: every open bead that `worker` could claim now (nobody holds
 * it, or its lease has run out), and every open bead `worker` holds, in one consistent read. In a
 * stable order (by id), each bead once.
 */
export interface WorkSource {
  list(worker: WorkerId, filter: WorkFilter): Promise<WorkItem[]>;
}

/** What a `<Claim>` reports as its claim moves on. For logs and tests; render must not depend on it. */
export type ClaimEvent =
  | { event: "claim-busy"; bead: JournalId; holder: WorkerId; leaseUntil: number }
  | { event: "claim-held"; bead: JournalId; epoch: Epoch; head: number }
  | { event: "claim-closed"; bead: JournalId; epoch: Epoch; status: "done" | "failed"; result: Json }
  | { event: "claim-lost"; bead: JournalId; epoch: Epoch; reason: string }
  | { event: "claim-already-closed"; bead: JournalId };

export interface WorkOptions {
  /** The worker that claims and heartbeats. A `<Claim worker>` prop overrides it. */
  worker?: WorkerId;
  /** Required by `useWork`; `<Claim>` does not use it. */
  source?: WorkSource;
  /** How often `useWork` polls the source. Default 250 ms. */
  pollMs?: number;
  /**
   * Options for each held bead's child root. `<Claim>` adds its own uncaught-error handling and
   * calls `onUncaughtError` too. Default `watchMs`: 50.
   */
  root?: RootOptions;
  onClaim?: (event: ClaimEvent) => void;
}

export const WorkContext = createContext<WorkOptions | null>(null);

/** Provides `WorkContext`. */
export function WorkProvider({ value, children }: { value: WorkOptions; children?: ReactNode }): ReactNode {
  return createElement(WorkContext.Provider, { value }, children);
}

// ---------------------------------------------------------------------------------------------------
// The hook

/** After this many polls in a row fail, the error is thrown into the boundary above the caller. */
const MAX_FAILED_POLLS = 20;

/** Applies `update` on the Idle lane. Called outside React's own work, from a timer callback. */
function idle(update: () => void): void {
  const previous = hostConfig.getCurrentUpdatePriority();
  hostConfig.setCurrentUpdatePriority(IdleEventPriority);
  try {
    update();
  } finally {
    hostConfig.setCurrentUpdatePriority(previous);
  }
}

/**
 * Beads that are ready, plus beads this worker holds. Empty until the first poll returns. Needs a
 * `WorkContext` with a `source` and a `worker`.
 */
export function useWork(filter: WorkFilter = {}): WorkItem[] {
  const options = use(WorkContext);
  const source = options?.source;
  const worker = options?.worker;
  if (source === undefined || worker === undefined) {
    throw new TypeError("useWork needs a WorkContext with a source and a worker");
  }
  const pollMs = options?.pollMs ?? 250;
  const filterText = JSON.stringify({ prefix: filter.prefix, types: filter.types });
  const [state, setState] = useState<{ text: string; items: WorkItem[]; error?: unknown }>({
    text: "[]",
    items: [],
  });

  useEffect(() => {
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let failures = 0;
    const query: WorkFilter = JSON.parse(filterText);
    const poll = async () => {
      try {
        const items = await source.list(worker, query);
        failures = 0;
        if (stopped) return;
        const text = JSON.stringify(items);
        idle(() => setState((s) => (s.text === text && s.error === undefined ? s : { text, items })));
      } catch (error) {
        if (stopped) return;
        if (++failures >= MAX_FAILED_POLLS) {
          setState((s) => ({ ...s, error }));
          return;
        }
      }
      if (!stopped) timer = setTimeout(poll, pollMs);
    };
    poll();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [source, worker, filterText, pollMs]);

  if (state.error !== undefined) throw state.error;
  return state.items;
}

// ---------------------------------------------------------------------------------------------------
// The host source

export function hostWorkSource(host: Host): WorkSource {
  return {
    async list(worker, filter) {
      // The hook already sets the polling interval, even when the list is empty.
      const { beads } = await host.ready({ worker, filter, waitMs: 0 });
      return beads.map(({ journal, held, type }) => ({
        id: journal,
        held,
        ...(type === undefined ? {} : { type }),
      }));
    },
  };
}
