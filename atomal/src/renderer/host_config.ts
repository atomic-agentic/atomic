// The react-reconciler host config for the atomal renderer (react-reconciler 0.33.0, React 19.2.0).
//
// React creates host instances while it renders, and it throws some renders away: a sibling suspends
// on a first mount, a component throws into an error boundary, StrictMode renders twice. So creating
// an instance, and finalizing its children, issue nothing. A request is issued from `commitMount`,
// which React calls in the layout phase of a commit, once for each new instance that is attached to
// the committed tree. `finalizeInitialChildren` returns true for request elements to ask for it.
//
// What the host config does with a committed request:
//
// - First commit: `propose`. If the host answers that the key is held (its element left the tree
//   and has now come back), `hold({ held: false })`.
// - Removed from the committed tree (directly, or inside a removed subtree): `hold({ held: true })`.
// - Hidden by a Suspense boundary that suspended again: nothing. Hiding is not removal, and React
//   does not run `commitMount` again when the instance is revealed.
// - New props under the same key: `propose` again when the tool or the input changed. The host
//   refuses a changed request with a `conflict` result, which is recorded as an issue.
// - New props that change the key (name, id, attempt or scope): hold the old key, propose the new.
//
// Host calls are asynchronous and are never awaited inside a reconciler callback. They are queued
// per key, so the calls for one key reach the host in the order the commits made them, and every
// failure is recorded on the container, where a caller (and a test) can see it.

import { createContext } from "react";
import { DefaultEventPriority, NoEventPriority } from "react-reconciler/constants";
import type {
  Epoch,
  Host,
  HostErrorCode,
  JournalId,
  Json,
  Key,
  ProposeResult,
  Segment,
  ToolRef,
} from "../host.ts";
import type { Runtime } from "./runtime.ts";

/** A proposed write. Serializes to nothing in the prompt. */
export const EFFECT = "atomal-effect";
/** A neutral container for prompt text: the only element that may hold text. */
export const PROMPT = "atomal-prompt";

export type HostType = typeof EFFECT | typeof PROMPT;

/** The props of an `atomal-effect` element. */
export interface EffectProps {
  name: string;
  tool: ToolRef;
  input: Json;
  /** Distinguishes a name that occurs more than once in a scope. Numbers are stringified. */
  id?: string | number;
  /** Marks work retried on purpose: a second attempt is a new request. */
  attempt?: number;
  /** The scope path above the request, journal first. Omitted: the journal alone. */
  scope?: Key;
}

/** The props of an `atomal-prompt` element. */
export interface PromptProps {
  children?: unknown;
}

// ---------------------------------------------------------------------------------------------------
// Issues: what went wrong with a host call, recorded where a caller can see it.

export type ConflictResult = Extract<ProposeResult, { status: "conflict" }>;

export type Issue =
  /** The host refused a changed request under a key it already recorded. */
  | { kind: "conflict"; key: Key; result: ConflictResult }
  /** A host call rejected. `code` is the `HostError` code, or "error" for anything else. */
  | { kind: "failed"; method: "propose" | "hold"; key: Key; code: HostErrorCode | "error"; message: string };

// ---------------------------------------------------------------------------------------------------
// The container: one per root, and so one per journal.

export class Container {
  /** The instances attached directly to the root, in order. */
  readonly children: Instance[] = [];
  /** Every issue, in the order it happened. */
  readonly issues: Issue[] = [];
  readonly #queues = new Map<string, Promise<void>>();
  readonly #pending = new Set<Promise<void>>();
  /** The runtime of the root this container belongs to. Set by `createRoot` before the first render. */
  runtime?: Runtime;

  constructor(
    readonly host: Host,
    readonly journal: JournalId,
    readonly epoch: Epoch,
    readonly onIssue?: (issue: Issue) => void,
  ) {}

  /** Resolves once every host call queued so far, and any call queued while waiting, has settled. */
  async idle(): Promise<void> {
    while (this.#pending.size > 0) await Promise.allSettled([...this.#pending]);
  }

  /**
   * Runs `op` after every earlier op for the same key. Never throws and never blocks the caller; an
   * op that throws anyway (an `onIssue` callback that throws, say) is recorded as a failure.
   */
  enqueue(method: "propose" | "hold", key: Key, op: () => Promise<void>): void {
    const text = keyText(key);
    const run: Promise<void> = (this.#queues.get(text) ?? Promise.resolve()).then(op).catch((error) => {
      this.issues.push(failure(method, key, error));
    }).finally(() => {
      this.#pending.delete(run);
      if (this.#queues.get(text) === run) this.#queues.delete(text);
    });
    this.#queues.set(text, run);
    this.#pending.add(run);
  }

  report(issue: Issue): void {
    this.issues.push(issue);
    this.onIssue?.(issue);
  }

  /** Calls the host, recording a rejection as a `failed` issue. Resolves with the result, or undefined. */
  async call<T>(method: "propose" | "hold", key: Key, send: () => Promise<T>): Promise<T | undefined> {
    try {
      return await send();
    } catch (error) {
      this.report(failure(method, key, error));
      return undefined;
    }
  }
}

function failure(method: "propose" | "hold", key: Key, error: unknown): Issue {
  const code =
    typeof error === "object" && error !== null && "code" in error && typeof error.code === "string"
      ? error.code as HostErrorCode
      : "error";
  const message = error instanceof Error ? error.message : String(error);
  return { kind: "failed", method, key, code, message };
}

// ---------------------------------------------------------------------------------------------------
// Instances

export interface EffectInstance {
  kind: "effect";
  container: Container;
  props: EffectProps;
  key: Key;
  keyText: string;
  /**
   * Set by `hideInstance`, which React calls only on the topmost host instances of a hidden subtree,
   * so an effect nested in a hidden prompt keeps `false`. Informational: a hidden request stays in force.
   */
  hidden: boolean;
  /** True once `commitMount` proposed it. */
  issued: boolean;
  /** True while it is in the committed tree after being issued. */
  attached: boolean;
}

export interface PromptInstance {
  kind: "prompt";
  container: Container;
  children: Child[];
  hidden: boolean;
}

export interface TextInstance {
  kind: "text";
  text: string;
  hidden: boolean;
}

export type Instance = EffectInstance | PromptInstance;
export type Child = Instance | TextInstance;

export interface HostContext {
  inPrompt: boolean;
}

const OUTSIDE_PROMPT: HostContext = { inPrompt: false };
const INSIDE_PROMPT: HostContext = { inPrompt: true };

// ---------------------------------------------------------------------------------------------------
// Keys and values

/** The request's key: its scope, then a segment from its name, id and attempt. */
export function effectKey(container: Container, props: EffectProps): Key {
  const segment: Segment = { name: props.name };
  if (props.id !== undefined) segment.id = String(props.id);
  if (props.attempt !== undefined) segment.attempt = props.attempt;
  const scope = props.scope ?? [{ name: container.journal }];
  return [...scope.map(copySegment), segment];
}

function copySegment(s: Segment): Segment {
  const out: Segment = { name: s.name };
  if (s.id !== undefined) out.id = s.id;
  if (s.attempt !== undefined) out.attempt = s.attempt;
  return out;
}

/** An internal string form of a key, for queueing. Not the canonical form the host uses. */
export function keyText(key: Key): string {
  return JSON.stringify(key.map((s) => [s.name, s.id ?? null, s.attempt ?? null]));
}

/** JSON with object fields sorted, so two equal values have one form. */
export function canonical(value: Json): string {
  if (value === null || typeof value !== "object") return JSON.stringify(value);
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  const fields = Object.keys(value).sort().map((k) => `${JSON.stringify(k)}:${canonical(value[k])}`);
  return `{${fields.join(",")}}`;
}

function isJson(value: unknown): value is Json {
  if (value === null || typeof value === "string" || typeof value === "boolean") return true;
  if (typeof value === "number") return Number.isFinite(value);
  if (Array.isArray(value)) return value.every(isJson);
  if (typeof value === "object") {
    const proto = Object.getPrototypeOf(value);
    if (proto !== Object.prototype && proto !== null) return false;
    return Object.values(value).every((v) => v !== undefined && isJson(v));
  }
  return false;
}

/** Checked at render, so a malformed request throws into the nearest error boundary. */
function checkEffectProps(props: EffectProps): void {
  if (typeof props.name !== "string" || props.name === "") {
    throw new TypeError(`${EFFECT} needs a name`);
  }
  if (props.name.startsWith("$")) throw new TypeError(`${EFFECT} name "${props.name}" is reserved`);
  const tool = props.tool as unknown;
  if (
    typeof tool !== "object" || tool === null || typeof (tool as ToolRef).name !== "string" ||
    !isJson((tool as ToolRef).binding)
  ) {
    throw new TypeError(`${EFFECT} "${props.name}" needs a tool { name, binding }`);
  }
  if (!isJson(props.input)) throw new TypeError(`${EFFECT} "${props.name}" input is not a JSON value`);
  if (props.id !== undefined && typeof props.id !== "string" && typeof props.id !== "number") {
    throw new TypeError(`${EFFECT} "${props.name}" id must be a string or a number`);
  }
  if (props.attempt !== undefined && !Number.isInteger(props.attempt)) {
    throw new TypeError(`${EFFECT} "${props.name}" attempt must be an integer`);
  }
}

// ---------------------------------------------------------------------------------------------------
// What a committed request does

function propose(inst: EffectInstance): void {
  const c = inst.container;
  const key = inst.key;
  const { tool, input } = inst.props;
  inst.issued = true;
  inst.attached = true;
  c.enqueue("propose", key, async () => {
    const result = await c.call(
      "propose",
      key,
      () => c.host.propose({ journal: c.journal, epoch: c.epoch, key, tool, input }),
    );
    if (result === undefined) return;
    if (result.status === "conflict") {
      c.report({ kind: "conflict", key, result });
    } else if (result.stage === "held" && inst.attached && keyText(inst.key) === keyText(key)) {
      // The element left the tree and came back under the same key.
      await c.call("hold", key, () => c.host.hold({ journal: c.journal, epoch: c.epoch, key, held: false }));
    }
  });
}

function hold(inst: EffectInstance): void {
  if (!inst.issued || !inst.attached) return;
  inst.attached = false;
  const c = inst.container;
  const key = inst.key;
  c.enqueue("hold", key, async () => {
    await c.call("hold", key, () => c.host.hold({ journal: c.journal, epoch: c.epoch, key, held: true }));
  });
}

/** Holds every issued request in a subtree that left the committed tree. */
function holdSubtree(child: Child): void {
  if (child.kind === "effect") hold(child);
  else if (child.kind === "prompt") child.children.forEach(holdSubtree);
}

function updateEffect(inst: EffectInstance, next: EffectProps): void {
  const prev = inst.props;
  inst.props = next;
  if (!inst.issued) {
    // Not committed yet (React calls `commitUpdate` before `commitMount` on a first mount).
    inst.key = effectKey(inst.container, next);
    inst.keyText = keyText(inst.key);
    return;
  }
  const key = effectKey(inst.container, next);
  const text = keyText(key);
  if (text !== inst.keyText) {
    const wasAttached = inst.attached;
    hold(inst);
    inst.key = key;
    inst.keyText = text;
    if (wasAttached) propose(inst);
    return;
  }
  if (
    canonical(prev.tool as unknown as Json) !== canonical(next.tool as unknown as Json) ||
    canonical(prev.input) !== canonical(next.input)
  ) {
    propose(inst);
  }
}

// ---------------------------------------------------------------------------------------------------
// Children

function detach(list: Child[], child: Child): void {
  const i = list.indexOf(child);
  if (i >= 0) list.splice(i, 1);
}

function insert(list: Child[], child: Child, before: Child | null): void {
  detach(list, child);
  const i = before === null ? -1 : list.indexOf(before);
  if (i < 0) list.push(child);
  else list.splice(i, 0, child);
}

function childrenOf(parent: Instance): Child[] {
  if (parent.kind !== "prompt") throw new TypeError(`${EFFECT} takes no children`);
  return parent.children;
}

// ---------------------------------------------------------------------------------------------------
// The host config

let currentUpdatePriority: number = NoEventPriority;

/** The host config methods react-reconciler 0.33.0 calls for a mutation renderer with no hydration. */
export interface AtomalHostConfig {
  supportsMutation: true;
  supportsPersistence: false;
  supportsHydration: false;
  supportsResources: false;
  supportsSingletons: false;
  supportsTestSelectors: false;
  supportsMicrotasks: true;
  isPrimaryRenderer: boolean;
  noTimeout: -1;
  rendererPackageName: string;
  rendererVersion: string;
  extraDevToolsConfig: null;
  NotPendingTransition: null;
  HostTransitionContext: unknown;

  scheduleMicrotask(fn: () => void): void;
  scheduleTimeout(fn: () => void, ms?: number): ReturnType<typeof setTimeout>;
  cancelTimeout(id: ReturnType<typeof setTimeout>): void;

  getRootHostContext(container: Container): HostContext;
  getChildHostContext(parent: HostContext, type: string, container: Container): HostContext;
  getPublicInstance(instance: Child): Child;
  prepareForCommit(container: Container): null;
  resetAfterCommit(container: Container): void;
  preparePortalMount(container: Container): void;

  // Render phase: nothing here may issue a request.
  createInstance(type: string, props: unknown, container: Container, ctx: HostContext): Instance;
  createTextInstance(text: string, container: Container, ctx: HostContext): TextInstance;
  appendInitialChild(parent: Instance, child: Child): void;
  finalizeInitialChildren(instance: Instance, type: string, props: unknown): boolean;
  shouldSetTextContent(type: string, props: unknown): boolean;

  // Commit phase
  commitMount(instance: Instance, type: string, props: unknown): void;
  commitUpdate(instance: Instance, type: string, oldProps: unknown, newProps: unknown): void;
  commitTextUpdate(text: TextInstance, oldText: string, newText: string): void;
  resetTextContent(instance: Instance): void;
  appendChild(parent: Instance, child: Child): void;
  appendChildToContainer(container: Container, child: Child): void;
  insertBefore(parent: Instance, child: Child, before: Child): void;
  insertInContainerBefore(container: Container, child: Child, before: Child): void;
  removeChild(parent: Instance, child: Child): void;
  removeChildFromContainer(container: Container, child: Child): void;
  clearContainer(container: Container): void;
  hideInstance(instance: Instance): void;
  unhideInstance(instance: Instance, props: unknown): void;
  hideTextInstance(text: TextInstance): void;
  unhideTextInstance(text: TextInstance, value: string): void;
  detachDeletedInstance(instance: Child): void;

  // Priorities and scheduling
  setCurrentUpdatePriority(priority: number): void;
  getCurrentUpdatePriority(): number;
  resolveUpdatePriority(): number;
  trackSchedulerEvent(): void;
  resolveEventType(): null;
  resolveEventTimeStamp(): number;
  shouldAttemptEagerTransition(): boolean;

  // Suspensey commits, which this renderer never uses
  maySuspendCommit(type: string, props: unknown): boolean;
  maySuspendCommitOnUpdate(type: string, oldProps: unknown, newProps: unknown): boolean;
  maySuspendCommitInSyncRender(type: string, props: unknown): boolean;
  preloadInstance(instance: Instance, type: string, props: unknown): boolean;
  startSuspendingCommit(): null;
  suspendInstance(): void;
  waitForCommitToBeReady(): null;
  getSuspendedCommitReason(): null;

  // DOM-only hooks, stubbed
  resetFormInstance(): void;
  requestPostPaintCallback(): void;
  getInstanceFromNode(): null;
  beforeActiveInstanceBlur(): void;
  afterActiveInstanceBlur(): void;
  prepareScopeUpdate(): void;
  getInstanceFromScope(): null;
  bindToConsole(method: "log" | "warn" | "error" | "info", args: unknown[], badge: string): () => void;
}

export const hostConfig: AtomalHostConfig = {
  supportsMutation: true,
  supportsPersistence: false,
  supportsHydration: false,
  supportsResources: false,
  supportsSingletons: false,
  supportsTestSelectors: false,
  supportsMicrotasks: true,
  isPrimaryRenderer: true,
  noTimeout: -1,
  rendererPackageName: "atomal",
  rendererVersion: "0.0.0",
  extraDevToolsConfig: null,
  NotPendingTransition: null,
  HostTransitionContext: createContext(null),

  scheduleMicrotask: (fn) => queueMicrotask(fn),
  scheduleTimeout: (fn, ms) => setTimeout(fn, ms),
  cancelTimeout: (id) => clearTimeout(id),

  getRootHostContext: () => OUTSIDE_PROMPT,
  getChildHostContext: (
    parent,
    type,
  ) => (type === PROMPT ? INSIDE_PROMPT : type === EFFECT ? OUTSIDE_PROMPT : parent),
  getPublicInstance: (instance) => instance,
  prepareForCommit: () => null,
  resetAfterCommit() {},
  preparePortalMount() {},

  createInstance(type, props, container) {
    if (type === EFFECT) {
      const p = props as EffectProps;
      checkEffectProps(p);
      const key = effectKey(container, p);
      return {
        kind: "effect",
        container,
        props: p,
        key,
        keyText: keyText(key),
        hidden: false,
        issued: false,
        attached: false,
      };
    }
    if (type === PROMPT) return { kind: "prompt", container, children: [], hidden: false };
    throw new TypeError(`<${type}> is not an atomal host element`);
  },
  createTextInstance(text, _container, ctx) {
    if (!ctx.inPrompt) throw new TypeError(`text "${text}" must be inside <${PROMPT}>`);
    return { kind: "text", text, hidden: false };
  },
  appendInitialChild(parent, child) {
    childrenOf(parent).push(child);
  },
  // Returning true asks React to call `commitMount` for this instance once it commits.
  finalizeInitialChildren: (instance) => instance.kind === "effect",
  shouldSetTextContent: () => false,

  commitMount(instance, _type, props) {
    if (instance.kind !== "effect") return;
    updateEffect(instance, props as EffectProps);
    propose(instance);
  },
  commitUpdate(instance, _type, _oldProps, newProps) {
    // On a first mount React calls this before `commitMount`, with oldProps === newProps; an
    // instance that has not been issued only takes the new props.
    if (instance.kind === "effect") updateEffect(instance, newProps as EffectProps);
  },
  commitTextUpdate(text, _old, next) {
    text.text = next;
  },
  resetTextContent() {},
  appendChild(parent, child) {
    insert(childrenOf(parent), child, null);
  },
  appendChildToContainer(container, child) {
    insert(container.children, child, null);
  },
  insertBefore(parent, child, before) {
    insert(childrenOf(parent), child, before);
  },
  insertInContainerBefore(container, child, before) {
    insert(container.children, child, before);
  },
  removeChild(parent, child) {
    detach(childrenOf(parent), child);
    holdSubtree(child);
  },
  removeChildFromContainer(container, child) {
    detach(container.children, child);
    holdSubtree(child);
  },
  clearContainer(container) {
    for (const child of container.children.splice(0)) holdSubtree(child);
  },
  hideInstance(instance) {
    instance.hidden = true;
  },
  unhideInstance(instance) {
    instance.hidden = false;
  },
  hideTextInstance(text) {
    text.hidden = true;
  },
  unhideTextInstance(text) {
    text.hidden = false;
  },
  detachDeletedInstance() {},

  setCurrentUpdatePriority(priority) {
    currentUpdatePriority = priority;
  },
  getCurrentUpdatePriority: () => currentUpdatePriority,
  resolveUpdatePriority: () => currentUpdatePriority || DefaultEventPriority,
  trackSchedulerEvent() {},
  resolveEventType: () => null,
  resolveEventTimeStamp: () => -1.1,
  shouldAttemptEagerTransition: () => false,

  maySuspendCommit: () => false,
  maySuspendCommitOnUpdate: () => false,
  maySuspendCommitInSyncRender: () => false,
  preloadInstance: () => true,
  startSuspendingCommit: () => null,
  suspendInstance() {},
  waitForCommitToBeReady: () => null,
  getSuspendedCommitReason: () => null,

  resetFormInstance() {},
  requestPostPaintCallback() {},
  getInstanceFromNode: () => null,
  beforeActiveInstanceBlur() {},
  afterActiveInstanceBlur() {},
  prepareScopeUpdate() {},
  getInstanceFromScope: () => null,
  bindToConsole: (method, args) => console[method].bind(console, ...args),
};
