// One concurrent React root per journal, rendering through the atomal host config.
//
// A root carries one `Runtime` (the host, the journal and epoch, the folded journal store, the host
// config's container, the delivery function and the chaos hooks) in `RuntimeContext`, the journal as
// the first segment of the scope path in `ScopeContext`, and the store's version in
// `JournalVersionContext`, so reads re-render when new entries arrive. Store changes are applied as
// ordinary default-priority updates, never in a transition.

import { createElement, type ReactNode, useEffect, useState } from "react";
import Reconciler from "react-reconciler";
import { ConcurrentRoot } from "react-reconciler/constants";
import {
  type Epoch,
  type Host,
  HostError,
  type JournalEntry,
  type JournalId,
  type Key,
  type Seq,
} from "../host.ts";
import { createDeliverer } from "./delivery.ts";
import { Container, hostConfig, type Issue } from "./host_config.ts";
import { retryingHost } from "./host_retry.ts";
import { JournalStore } from "./journal_store.ts";
import {
  type ChaosHooks,
  type Deliver,
  JournalVersionContext,
  type Runtime,
  RuntimeContext,
  ScopeContext,
} from "./runtime.ts";
import { registryFor } from "./scope_registry.ts";

/** The part of react-reconciler 0.33.0 this module uses. The package ships no types. */
interface ReconcilerApi {
  createContainer(
    container: Container,
    tag: number,
    hydrationCallbacks: null,
    isStrictMode: boolean,
    concurrentUpdatesByDefaultOverride: null,
    identifierPrefix: string,
    onUncaughtError: (error: unknown) => void,
    onCaughtError: (error: unknown) => void,
    onRecoverableError: (error: unknown) => void,
    onDefaultTransitionIndicator: () => void,
  ): unknown;
  updateContainer(element: ReactNode, root: unknown, parent: null, callback: (() => void) | null): number;
  updateContainerSync(element: ReactNode, root: unknown, parent: null, callback: null): number;
  flushSyncWork(): void;
  flushPassiveEffects(): boolean;
}

const reconciler = (Reconciler as (config: unknown) => ReconcilerApi)(hostConfig);

/**
 * A delivery function that runs each callback once per process and records nothing, so it is not
 * exactly once across recovery. For tests that want callbacks without delivery entries.
 */
export function deliverOncePerProcess(): Deliver {
  const delivered = new Set<Seq>();
  return async (entry: JournalEntry, callback: () => void) => {
    if (delivered.has(entry.seq)) return;
    delivered.add(entry.seq);
    try {
      callback();
    } catch (error) {
      console.error("Agent callback threw", error);
    }
  };
}

/** Re-renders its subtree's readers when the store applies new entries. */
function JournalProvider({ store, children }: { store: JournalStore; children?: ReactNode }): ReactNode {
  const [version, setVersion] = useState(store.version);
  useEffect(() => {
    const update = () => setVersion(store.version);
    const unsubscribe = store.subscribe(update);
    update(); // Entries applied between render and subscribe.
    return unsubscribe;
  }, [store]);
  return createElement(JournalVersionContext.Provider, { value: version }, children);
}

// ---------------------------------------------------------------------------------------------------
// Roots

export interface RootOptions {
  /** Called for each issue as it is recorded. */
  onIssue?: (issue: Issue) => void;
  /** An error no boundary caught. Default: `console.error`. */
  onUncaughtError?: (error: unknown) => void;
  /** An error a boundary caught. Default: ignored (the boundary handled it). */
  onCaughtError?: (error: unknown) => void;
  /** An error React recovered from by rendering again. Default: ignored. */
  onRecoverableError?: (error: unknown) => void;
  /** Builds the root's delivery function. Default: `createDeliverer`, which records a delivery per callback. */
  deliver?: (store: JournalStore) => Deliver;
  /** Default: none. */
  chaos?: ChaosHooks;
  /** Creates the React root in strict mode (double renders and double effects). Default false. */
  strict?: boolean;
  /** Long-poll the host for entries it writes, waiting up to this long per call. Default: no polling. */
  watchMs?: number;
  /** Retry unavailable host calls. Default: true. */
  retry?: boolean;
}

export interface AtomalRoot {
  /** Schedules a render at default priority. The callback runs when the update commits. */
  render(element: ReactNode, onCommit?: () => void): void;
  /** Removes the whole tree, synchronously, and stops watching. Every issued request in it is held. */
  unmount(): void;
  /** Starts long-polling the host for entries it writes (once; later calls do nothing). */
  watch(waitMs: number): void;
  /** Resolves once every host call issued so far has settled. */
  idle(): Promise<void>;
  /** Refused proposals and failed host calls, in the order they happened. */
  readonly issues: readonly Issue[];
  readonly container: Container;
  readonly runtime: Runtime;
  readonly store: JournalStore;
}

/**
 * Creates the root for one journal, under the claim epoch the caller holds, with an empty store.
 * For recovery, use `openRoot`, which folds the journal before the first render.
 */
export function createRoot(
  host: Host,
  journalId: JournalId,
  epoch: Epoch,
  options: RootOptions = {},
): AtomalRoot {
  if (options.retry !== false) host = retryingHost(host);
  const store = new JournalStore(host, journalId, epoch);
  const container = new Container(host, journalId, epoch, options.onIssue);
  const runtime: Runtime = {
    host,
    journal: journalId,
    epoch,
    store,
    container,
    deliver: (options.deliver ?? createDeliverer)(store),
    chaos: options.chaos ?? {},
  };
  container.runtime = runtime;
  const registry = registryFor(runtime);
  const onUncaughtError = options.onUncaughtError ?? ((error: unknown) => console.error(error));
  const root = reconciler.createContainer(
    container,
    ConcurrentRoot,
    null,
    options.strict ?? false,
    null,
    "",
    (error) => {
      registry.setStopping(true);
      onUncaughtError(error);
    },
    (error) => {
      // Renderer boundaries pass host errors up to the root. Their interim fallback has already
      // removed the failed subtree by the time the root's uncaught handler runs.
      if (error instanceof HostError) registry.setStopping(true);
      options.onCaughtError?.(error);
    },
    options.onRecoverableError ?? (() => {}),
    () => {},
  );
  const scope: Key = [{ name: journalId }];
  let stopWatch: (() => void) | undefined;
  const atomalRoot: AtomalRoot = {
    render(element, onCommit) {
      registry.setStopping(false);
      const tree = createElement(
        RuntimeContext.Provider,
        { value: runtime },
        createElement(
          ScopeContext.Provider,
          { value: scope },
          createElement(JournalProvider, { store }, element),
        ),
      );
      reconciler.updateContainer(tree, root, null, onCommit ?? null);
    },
    unmount() {
      stopWatch?.();
      reconciler.flushPassiveEffects();
      registry.setStopping(true);
      reconciler.updateContainerSync(null, root, null, null);
      reconciler.flushSyncWork();
      reconciler.flushPassiveEffects();
    },
    watch(waitMs) {
      stopWatch ??= store.watch(waitMs);
    },
    idle: () => container.idle(),
    get issues() {
      return container.issues;
    },
    container,
    runtime,
    store,
  };
  if (options.watchMs !== undefined) atomalRoot.watch(options.watchMs);
  return atomalRoot;
}

/** Recovery: folds the journal into a new root's store, so the first render finds every recorded result. */
export async function openRoot(
  host: Host,
  journalId: JournalId,
  epoch: Epoch,
  options: RootOptions = {},
): Promise<AtomalRoot> {
  const root = createRoot(host, journalId, epoch, { ...options, watchMs: undefined });
  await root.store.load();
  if (options.watchMs !== undefined) root.watch(options.watchMs);
  return root;
}
