// Isolated Atomal React reconciler, JournalStore, durable hooks, and scope/container primitives.
//
// Encapsulated inside `@atomic/tsx` (listed in Next.js `serverExternalPackages`) so that
// Next.js's React 19 RSC compiler and Atomal's React reconciler never collide — zero Webpack
// hacks, zero `atomic-react` aliases, and full Turbopack compatibility.

import React, {
  createContext,
  createElement,
  type ReactNode,
  Suspense,
  use,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import Reconciler from "react-reconciler";
import ReconcilerConstants from "react-reconciler/constants.js";
const { ConcurrentRoot, DefaultEventPriority, NoEventPriority } = ReconcilerConstants as {
  ConcurrentRoot: number;
  DefaultEventPriority: number;
  NoEventPriority: number;
};
import {
  type AppendEntry,
  encodeKey,
  type EntryKind,
  type Epoch,
  type Host,
  type HostEvent,
  type JournalEntry,
  type JournalId,
  type Json,
  type Key,
  type Segment,
  type Seq,
  type SettlePayload,
} from "./protocol.ts";

// ---------------------------------------------------------------------------------------------------
// Host Elements & Commit Container

export const PROMPT = "atomic-prompt";
export const RESULT = "atomic-result";

export interface PromptInstance {
  kind: "prompt";
  children: InstanceChild[];
  hidden: boolean;
}

export interface TextInstance {
  kind: "text";
  text: string;
  hidden: boolean;
}

export interface ResultInstance {
  kind: "result";
  scope: Key;
  value: Json;
  hidden: boolean;
}

export type InstanceChild = PromptInstance | TextInstance | ResultInstance;

export class Container {
  readonly children: InstanceChild[] = [];
  readonly #pending = new Set<Promise<void>>();
  runtime?: Runtime;

  constructor(
    readonly host: Host,
    readonly journal: JournalId,
    readonly epoch: Epoch,
    readonly signal?: AbortSignal,
    readonly emit?: (event: HostEvent) => void,
  ) {}

  track<T>(task: Promise<T>): Promise<T> {
    const settled = task.then(() => {}, () => {});
    this.#pending.add(settled);
    void settled.then(() => this.#pending.delete(settled));
    return task;
  }

  async idle(): Promise<void> {
    while (this.#pending.size > 0) {
      await Promise.all([...this.#pending]);
    }
  }
}

const reconciler = (Reconciler as (config: unknown) => {
  createContainer: (...args: unknown[]) => unknown;
  updateContainer: (el: ReactNode, root: unknown, parent: null, cb: (() => void) | null) => void;
  updateContainerSync: (el: ReactNode, root: unknown, parent: null, cb: null) => void;
  flushSyncWork: () => void;
  flushPassiveEffects: () => void;
})({
  supportsMutation: true,
  isPrimaryRenderer: false,
  getRootHostContext: () => ({}),
  getChildHostContext: (parent: unknown) => parent,
  shouldSetTextContent: () => false,
  createInstance(type: string, props: Record<string, unknown>): InstanceChild {
    if (type === PROMPT) return { kind: "prompt", children: [], hidden: false };
    if (type === RESULT) {
      return { kind: "result", scope: props.scope as Key, value: props.value as Json, hidden: false };
    }
    throw new Error(`Unsupported Atomic host element <${type}>. Use Atomic TSX components inside run().`);
  },
  createTextInstance(text: string): TextInstance {
    return { kind: "text", text, hidden: false };
  },
  appendInitialChild(parent: PromptInstance, child: InstanceChild) {
    parent.children.push(child);
  },
  appendChild(parent: PromptInstance, child: InstanceChild) {
    parent.children.push(child);
  },
  appendChildToContainer(container: Container, child: InstanceChild) {
    container.children.push(child);
  },
  removeChild(parent: PromptInstance, child: InstanceChild) {
    const idx = parent.children.indexOf(child);
    if (idx !== -1) parent.children.splice(idx, 1);
  },
  removeChildFromContainer(container: Container, child: InstanceChild) {
    const idx = container.children.indexOf(child);
    if (idx !== -1) container.children.splice(idx, 1);
  },
  insertBefore(parent: PromptInstance, child: InstanceChild, before: InstanceChild) {
    const idx = parent.children.indexOf(before);
    if (idx === -1) parent.children.push(child);
    else parent.children.splice(idx, 0, child);
  },
  insertInContainerBefore(container: Container, child: InstanceChild, before: InstanceChild) {
    const idx = container.children.indexOf(before);
    if (idx === -1) container.children.push(child);
    else container.children.splice(idx, 0, child);
  },
  finalizeInitialChildren(instance: InstanceChild): boolean {
    return instance.kind === "result";
  },
  commitMount(instance: InstanceChild, _type: string, _props: unknown, _fiber: unknown) {
    // Commit-only settlement: `<Result>` settles its scope only after the tree commits.
    if (instance.kind === "result") {
      // Handled via layout effect in `<Result>` wrapper so runtime is cleanly accessible.
    }
  },
  prepareForCommit: () => null,
  resetAfterCommit: () => {},
  clearContainer(container: Container) {
    container.children.length = 0;
  },
  detachDeletedInstance() {},
  resetTextContent() {},
  commitTextUpdate(instance: TextInstance, _oldText: string, newText: string) {
    instance.text = newText;
  },
  commitUpdate() {},
  hideInstance(instance: InstanceChild) {
    instance.hidden = true;
  },
  hideTextInstance(instance: TextInstance) {
    instance.hidden = true;
  },
  unhideInstance(instance: InstanceChild) {
    instance.hidden = false;
  },
  unhideTextInstance(instance: TextInstance) {
    instance.hidden = false;
  },
  getPublicInstance: (instance: InstanceChild) => instance,
  preparePortalMount: () => {},
  scheduleTimeout: setTimeout,
  cancelTimeout: clearTimeout,
  noTimeout: -1,
  getCurrentUpdatePriority: () => DefaultEventPriority,
  resolveUpdatePriority: () => DefaultEventPriority,
  setCurrentUpdatePriority: () => {},
  maySuspendCommit: () => false,
  preloadInstance: () => true,
  startSuspendingCommit: () => {},
  suspendInstance: () => {},
  waitForCommitToBeReady: () => null,
  NotPendingTransition: null,
  HostTransitionContext: createContext(null),
  resetFormInstance: () => {},
  requestPostPaintCallback: () => {},
  shouldAttemptEagerTransition: () => false,
  trackSchedulerEvent: () => {},
  resolveEventType: () => null,
  resolveEventTimeStamp: () => -1.1,
  NoEventPriority,
});

// ---------------------------------------------------------------------------------------------------
// JournalStore (push-driven via `host.subscribe`, with fold fallback)

export class JournalStore {
  readonly #entries: JournalEntry[] = [];
  readonly #bySeq = new Map<Seq, JournalEntry>();
  readonly #bySlot = new Map<string, JournalEntry[]>();
  readonly #listeners = new Set<() => void>();
  #cursor: Seq = 0;
  #version = 0;
  #folding: Promise<void> | null = null;
  #dirty = false;

  constructor(
    readonly host: Host,
    readonly journal: JournalId,
    readonly epoch: Epoch,
  ) {}

  get version(): number {
    return this.#version;
  }

  subscribe(listener: () => void): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  #apply(entries: JournalEntry[]): boolean {
    let changed = false;
    for (const entry of entries) {
      if (this.#bySeq.has(entry.seq)) continue;
      this.#bySeq.set(entry.seq, entry);
      this.#entries.push(entry);
      const slot = `${entry.kind} ${encodeKey(entry.key)}`;
      let list = this.#bySlot.get(slot);
      if (!list) {
        list = [];
        this.#bySlot.set(slot, list);
      }
      // Keep per-slot lists ordered by seq even when append() and fold() race.
      let pos = list.length;
      while (pos > 0 && list[pos - 1].seq > entry.seq) pos--;
      list.splice(pos, 0, entry);
      changed = true;
    }
    if (changed) {
      this.#entries.sort((a, b) => a.seq - b.seq);
      this.#version++;
      for (const listener of this.#listeners) listener();
    }
    return changed;
  }

  async load(): Promise<void> {
    if (this.#folding) {
      this.#dirty = true;
      return this.#folding;
    }
    this.#folding = (async () => {
      do {
        this.#dirty = false;
        const folded = await this.host.fold({ journal: this.journal, epoch: this.epoch, after: this.#cursor });
        this.#cursor = Math.max(this.#cursor, folded.head);
        this.#apply(folded.entries);
      } while (this.#dirty);
    })().finally(() => {
      this.#folding = null;
    });
    return this.#folding;
  }

  async append(entries: AppendEntry[]): Promise<JournalEntry[]> {
    const res = await this.host.append({ journal: this.journal, epoch: this.epoch, entries });
    const saved = res.entries.map((item) => item.entry);
    this.#apply(saved);
    return saved;
  }

  first(key: Key, kind: EntryKind): JournalEntry | undefined {
    return this.#bySlot.get(`${kind} ${encodeKey(key)}`)?.[0];
  }

  last(key: Key, kind: EntryKind): JournalEntry | undefined {
    const list = this.#bySlot.get(`${kind} ${encodeKey(key)}`);
    return list?.[list.length - 1];
  }

  within(prefix: Key, kind: EntryKind): JournalEntry[] {
    const prefixText = encodeKey(prefix);
    return this.#entries.filter(
      (e) =>
        e.kind === kind &&
        e.key.length === prefix.length + 1 &&
        encodeKey(e.key.slice(0, -1)) === prefixText,
    );
  }

  all(): readonly JournalEntry[] {
    return this.#entries;
  }
}

// ---------------------------------------------------------------------------------------------------
// Runtime Context & Durable Primitives

export interface Runtime {
  readonly host: Host;
  readonly journal: JournalId;
  readonly epoch: Epoch;
  readonly store: JournalStore;
  readonly container: Container;
  readonly readPromises: Map<string, Promise<JournalEntry> | JournalEntry>;
}

export const RuntimeContext = createContext<Runtime | null>(null);
export const ScopeContext = createContext<Key>([]);
export const JournalVersionContext = createContext<number>(0);

export function currentRuntime(): Runtime {
  const rt = use(RuntimeContext);
  if (!rt) throw new Error("Atomic TSX hooks and components must render inside run() or stream()");
  return rt;
}

export function currentScope(): Key {
  return use(ScopeContext);
}

export function journalVersion(): number {
  return use(JournalVersionContext);
}

export function settleKey(scope: Key): Key {
  return [...scope, { name: "$settle" }];
}

export function stateKey(scope: Key, name: string): Key {
  return [...scope, { name: "$state", id: name }];
}

export function settlementOf(runtime: Runtime, scope: Key): JournalEntry | undefined {
  return runtime.store.first(settleKey(scope), "settle");
}

export function settle(runtime: Runtime, scope: Key, payload: SettlePayload): Promise<JournalEntry[]> {
  return runtime.store.append([{ key: settleKey(scope), kind: "settle", payload: payload as unknown as Record<string, Json> }]);
}

/** Durable state hook backed by the Atomic journal (survives crashes and replays). */
export function useAgentState<T extends Json>(
  name: string,
  init: T,
): [T, (next: T | ((prev: T) => T)) => void] {
  const { store, container } = currentRuntime();
  const scope = currentScope();
  journalVersion();
  const key = useMemo(() => stateKey(scope, name), [scope, name]);
  const entry = store.last(key, "state");
  const current = entry ? (entry.payload.value as T) : init;
  const pendingValue = useRef<{ has: boolean; value: T }>({ has: false, value: current });
  const writeChain = useRef<Promise<unknown>>(Promise.resolve());
  const [asyncError, setAsyncError] = useState<unknown>(null);

  if (asyncError !== null) throw asyncError;

  const set = useCallback(
    (next: T | ((prev: T) => T)) => {
      const latest = store.last(key, "state");
      const base = pendingValue.current.has
        ? pendingValue.current.value
        : latest
        ? (latest.payload.value as T)
        : init;
      const value = typeof next === "function" ? (next as (prev: T) => T)(base) : next;
      pendingValue.current = { has: true, value };
      const write = writeChain.current
        .catch(() => {})
        .then(() => store.append([{ key, kind: "state", payload: { value } }]))
        .then(() => {
          if (pendingValue.current.value === value) {
            pendingValue.current.has = false;
          }
        });
      writeChain.current = write;
      void container.track(write).catch(setAsyncError);
    },
    [store, container, key, init],
  );
  return [current, set];
}

/** Journaled read: runs `fn` once per key and replays the recorded result on re-renders and recovery. */
export function step<T extends Json>(
  name: string,
  fn: (ctx: { signal?: AbortSignal }) => Promise<T>,
  opts?: { id?: string | number; attempt?: number },
): T {
  const runtime = currentRuntime();
  const scope = currentScope();
  const seg: Segment = {
    name,
    ...(opts?.id !== undefined ? { id: String(opts.id) } : {}),
    ...(opts?.attempt !== undefined ? { attempt: opts.attempt } : {}),
  };
  const key: Key = [...scope, seg];
  const slot = encodeKey(key);

  let record = runtime.readPromises.get(slot);
  if (!record) {
    const existingRead = runtime.store.first(key, "read");
    const existingErr = runtime.store.first(key, "error");
    if (existingErr && (!existingRead || existingErr.seq < existingRead.seq)) {
      record = existingErr;
    } else if (existingRead) {
      record = existingRead;
    } else {
      const { signal } = runtime.container;
      record = runtime.container.track(
        (async (): Promise<JournalEntry> => {
          signal?.throwIfAborted();
          try {
            const value = await fn({ signal });
            signal?.throwIfAborted();
            const [saved] = await runtime.store.append([{ key, kind: "read", payload: { value } }]);
            return saved;
          } catch (thrown) {
            signal?.throwIfAborted();
            const err = thrown instanceof Error ? thrown : new Error(String(thrown));
            const [saved] = await runtime.store.append([
              { key, kind: "read", payload: { ok: false, error: { name: err.name, message: err.message } } },
            ]);
            return saved;
          }
        })(),
      );
    }
    runtime.readPromises.set(slot, record);
  }

  const entry = record instanceof Promise ? use(record) : record;
  if (entry.kind === "error") {
    throw Object.assign(new Error(String(entry.payload.message)), { name: String(entry.payload.name) });
  }
  if (entry.payload.ok === false && typeof entry.payload.error === "object" && entry.payload.error !== null) {
    const err = entry.payload.error as Record<string, Json>;
    throw Object.assign(new Error(String(err.message ?? "step failed")), { name: String(err.name ?? "Error") });
  }
  return entry.payload.value as T;
}

/** Explicitly settles the enclosing scope with `value`. (Optional for single-agent trees.) */
export function Result({ value }: { value: Json }): ReactNode {
  const runtime = currentRuntime();
  const scope = currentScope();
  useLayoutEffect(() => {
    if (settlementOf(runtime, scope)) return;
    void runtime.container.track(settle(runtime, scope, { status: "done", output: value }));
  }, [runtime, scope, value]);
  return createElement(RESULT, { scope, value });
}

const NEVER = new Promise<never>(() => {});

function SettledGate({ settled, children }: { settled: boolean; children?: ReactNode }): ReactNode {
  if (settled) use(NEVER);
  return children;
}

/** Named scope boundary with automatic result pass-up or `onDone` delivery. */
export function Scope({
  name,
  id,
  attempt,
  onDone,
  children,
}: {
  name: string;
  id?: string | number;
  attempt?: number;
  onDone?: (output: Json) => void;
  children?: ReactNode;
}): ReactNode {
  const runtime = currentRuntime();
  const parent = currentScope();
  journalVersion();
  const scope = useMemo<Key>(
    () => [
      ...parent,
      {
        name,
        ...(id !== undefined ? { id: String(id) } : {}),
        ...(attempt !== undefined ? { attempt } : {}),
      },
    ],
    [parent, name, id, attempt],
  );
  const settled = settlementOf(runtime, scope);
  const deliveredSeqs = useRef<Set<Seq>>(new Set());
  const propagated = useRef(false);
  const [asyncError, setAsyncError] = useState<unknown>(null);

  if (asyncError !== null) throw asyncError;

  useEffect(() => {
    if (!settled) return;
    const payload = settled.payload as unknown as SettlePayload;
    if (onDone && payload.status === "done") {
      // Exactly-once callback delivery recorded in journal.
      const delivered =
        deliveredSeqs.current.has(settled.seq) ||
        runtime.store.all().some((e) => e.kind === "delivery" && e.answers === settled.seq);
      if (!delivered) {
        deliveredSeqs.current.add(settled.seq);
        onDone(payload.output);
        void runtime.container
          .track(
            runtime.store.append([
              {
                key: [...scope, { name: "$delivery", id: String(settled.seq) }],
                kind: "delivery",
                answers: settled.seq,
                payload: {},
              },
            ]),
          )
          .catch((err) => {
            deliveredSeqs.current.delete(settled.seq);
            setAsyncError(err);
          });
      }
    } else if (!settlementOf(runtime, parent) && !propagated.current) {
      propagated.current = true;
      void runtime.container
        .track(settle(runtime, parent, payload))
        .catch((err) => {
          propagated.current = false;
          setAsyncError(err);
        });
    }
  }, [runtime, scope, parent, settled, onDone]);

  return createElement(
    ScopeContext.Provider,
    { value: scope },
    createElement(
      Suspense,
      { fallback: null },
      createElement(SettledGate, { settled: settled !== undefined }, children),
    ),
  );
}

/** Runs keyed child scopes one after another, settling with the last child's output. */
export function Sequence({ children }: { children?: ReactNode }): ReactNode {
  const runtime = currentRuntime();
  const scope = currentScope();
  journalVersion();
  const items = React.Children.toArray(children).filter((c): c is React.ReactElement =>
    React.isValidElement(c)
  );
  const keyFor = (child: React.ReactElement) => String(child.key).replace(/^\.\$/, "");
  const failedIdx = items.findIndex((child) => {
    const entry = settlementOf(runtime, [...scope, { name: keyFor(child) }]);
    return entry !== undefined && (entry.payload as unknown as SettlePayload).status !== "done";
  });
  const activeIdx = failedIdx !== -1
    ? failedIdx
    : items.findIndex((child) => !settlementOf(runtime, [...scope, { name: keyFor(child) }]));
  const visible = activeIdx === -1 ? items : items.slice(0, activeIdx + 1);
  return createElement(
    React.Fragment,
    null,
    visible.map((child, idx) => {
      const keyName = keyFor(child);
      const isLast = idx === items.length - 1;
      return createElement(
        Scope,
        {
          key: keyName,
          name: keyName,
          ...(isLast ? {} : { onDone: () => {} }),
        },
        child,
      );
    }),
  );
}

// ---------------------------------------------------------------------------------------------------
// Root Mount Lifecycle

function JournalProvider({ store, children }: { store: JournalStore; children?: ReactNode }): ReactNode {
  const [version, setVersion] = useState(store.version);
  useEffect(() => {
    const update = () => setVersion(store.version);
    const unsub = store.subscribe(update);
    update();
    return unsub;
  }, [store]);
  return createElement(JournalVersionContext.Provider, { value: version }, children);
}

export interface MountedRoot {
  render(element: ReactNode): void;
  unmount(): void;
  idle(): Promise<void>;
  readonly runtime: Runtime;
  readonly store: JournalStore;
}

export function createAtomicRoot(
  host: Host,
  journal: JournalId,
  epoch: Epoch,
  options: {
    signal?: AbortSignal;
    onUncaughtError?: (error: unknown) => void;
    onEvent?: (event: HostEvent) => void;
  } = {},
): MountedRoot {
  const store = new JournalStore(host, journal, epoch);
  const container = new Container(host, journal, epoch, options.signal, options.onEvent);
  const runtime: Runtime = {
    host,
    journal,
    epoch,
    store,
    container,
    readPromises: new Map(),
  };
  container.runtime = runtime;

  // Push-driven fold when the host supports subscribe() — zero 10ms polling!
  let stopPush: (() => void) | undefined;
  const reportUncaught = options.onUncaughtError ?? ((err: unknown) => console.error(err));
  if (host.subscribe) {
    stopPush = host.subscribe(journal, (event) => {
      options.onEvent?.(event);
      if (event.type === "journal:append") {
        void store.load().catch(reportUncaught);
      }
    });
  }

  const root = reconciler.createContainer(
    container,
    ConcurrentRoot,
    null,
    false,
    null,
    "",
    reportUncaught,
    () => {},
    () => {},
    () => {},
  );

  const rootScope: Key = [{ name: journal }];

  return {
    render(element: ReactNode) {
      const tree = createElement(
        RuntimeContext.Provider,
        { value: runtime },
        createElement(
          ScopeContext.Provider,
          { value: rootScope },
          createElement(JournalProvider, { store }, element),
        ),
      );
      reconciler.updateContainer(tree, root, null, null);
    },
    unmount() {
      stopPush?.();
      reconciler.flushPassiveEffects();
      reconciler.updateContainerSync(null, root, null, null);
      reconciler.flushSyncWork();
      reconciler.flushPassiveEffects();
    },
    idle: () => container.idle(),
    runtime,
    store,
  };
}
