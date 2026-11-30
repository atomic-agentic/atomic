// The react-reconciler host config for the atomal renderer (react-reconciler 0.33.0, React 19.2.0).
//
// React creates host instances while it renders, and it throws some renders away: a sibling suspends
// on a first mount, a component throws into an error boundary, StrictMode renders twice. So creating
// an instance, and finalizing its children, issue nothing. A request is issued from `commitMount`,
// which React calls in the layout phase of a commit, once for each new instance that is attached to
// the committed tree. `finalizeInitialChildren` returns true for request elements to ask for it.
//
// Proposals and asks are held on removal and reissued when relevant props change. Cancel requests
// a command if the target has no recorded cancellation. Result records a settlement or checks
// the value against the first recorded settlement. Hiding through Suspense leaves a request in force.
//
// Host calls are queued per key and run outside the reconciler callbacks. Conflicts and duplicate
// keys notify the affected wrapper so it can throw into a boundary on its next render.

import { createContext } from "react";
import { DefaultEventPriority, NoEventPriority } from "react-reconciler/constants";
import type {
  AskRequest,
  AskResult,
  CommandPayload,
  CommandRequest,
  Epoch,
  Host,
  HostErrorCode,
  JournalId,
  Json,
  Key,
  ProposeRequest,
  ProposeResult,
  SettlePayload,
  ToolRef,
} from "../host.ts";
import { checkAuthorName, encodeKey } from "../keys.ts";
import { DuplicateKey, EffectConflict, namedKey, NotAllowed, type Runtime, settleKey } from "./runtime.ts";

export const EFFECT = "atomal-effect";
export const ASK = "atomal-ask";
export const CANCEL = "atomal-cancel";
export const RESULT = "atomal-result";
/** A neutral container for prompt text: the only element that may hold text. */
export const PROMPT = "atomal-prompt";

type RequestType = typeof EFFECT | typeof ASK | typeof CANCEL | typeof RESULT;
export type HostType = RequestType | typeof PROMPT;

interface RequestProps {
  scope?: Key;
  /** Distinguishes wrappers subscribed to the same request key. */
  token?: object;
  children?: never;
}

interface NamedProps extends RequestProps {
  name: string;
  id?: string | number;
  attempt?: number;
}

export interface EffectProps extends NamedProps {
  tool: ToolRef;
  input: Json;
}

export interface AskProps extends NamedProps {
  question: Json;
  to?: string;
  timeoutMs?: number;
  about?: AskRequest["about"];
}

export interface CancelProps extends RequestProps {
  target: Key;
  reason?: string;
}

export interface ResultProps extends RequestProps {
  value: Json;
}

export interface PromptProps {
  children?: unknown;
}

// ---------------------------------------------------------------------------------------------------
// Issues: what went wrong with a request, recorded where a caller can see it.

type RequestMethod = "propose" | "hold" | "ask" | "command" | "append";
export type ConflictResult = Extract<ProposeResult | AskResult, { status: "conflict" }>;

export type Issue =
  /** The host refused a changed request under a key it already recorded. */
  | { kind: "conflict"; key: Key; result: ConflictResult }
  | { kind: "duplicate"; key: Key }
  | { kind: "unissued"; key: Key }
  | { kind: "resettled"; key: Key }
  /** A host call rejected. `code` is the `HostError` code, or "error" for anything else. */
  | { kind: "failed"; method: RequestMethod; key: Key; code: HostErrorCode | "error"; message: string };

// ---------------------------------------------------------------------------------------------------
// The container: one per root, and so one per journal.

export class Container {
  /** The instances attached directly to the root, in order. */
  readonly children: Instance[] = [];
  /** Every issue, in the order it happened. */
  readonly issues: Issue[] = [];
  readonly ownedKeys = new Set<string>();
  readonly updates = new Set<RequestInstance>();
  readonly #requestErrors = new WeakMap<object, { text: string; error: Error }>();
  readonly #requestListeners = new Map<string, Set<() => void>>();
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

  subscribeRequest(text: string, listener: () => void): () => void {
    let listeners = this.#requestListeners.get(text);
    if (!listeners) {
      listeners = new Set();
      this.#requestListeners.set(text, listeners);
    }
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
      if (listeners.size === 0) this.#requestListeners.delete(text);
    };
  }

  requestError(text: string, token: object): Error | undefined {
    const fault = this.#requestErrors.get(token);
    return fault?.text === text ? fault.error : undefined;
  }

  clearRequestError(token: object | undefined): void {
    if (token !== undefined) this.#requestErrors.delete(token);
  }

  rejectRequest({ text, token }: PreparedRequest, error: Error): void {
    if (token === undefined) return;
    this.#requestErrors.set(token, { text, error });
    queueMicrotask(() => this.#requestListeners.get(text)?.forEach((listener) => listener()));
  }

  /** Resolves once every host call queued so far, and any call queued while waiting, has settled. */
  async idle(): Promise<void> {
    while (this.#pending.size > 0) await Promise.allSettled([...this.#pending]);
  }

  /**
   * Runs `op` after every earlier op for the same key. Never throws and never blocks the caller; an
   * op that throws anyway (an `onIssue` callback that throws, say) is recorded as a failure.
   */
  enqueue(method: RequestMethod, key: Key, op: () => Promise<void>): void {
    const text = encodeKey(key);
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
  async call<T>(method: RequestMethod, key: Key, send: () => Promise<T>): Promise<T | undefined> {
    try {
      return await send();
    } catch (error) {
      this.report(failure(method, key, error));
      return undefined;
    }
  }
}

function failure(method: RequestMethod, key: Key, error: unknown): Issue {
  const code =
    typeof error === "object" && error !== null && "code" in error && typeof error.code === "string"
      ? error.code as HostErrorCode
      : "error";
  const message = error instanceof Error ? error.message : String(error);
  return { kind: "failed", method, key, code, message };
}

// ---------------------------------------------------------------------------------------------------
// Instances

interface PreparedRequest {
  key: Key;
  text: string;
  signature: string;
  token?: object;
  operation:
    | { type: typeof EFFECT; args: Pick<ProposeRequest, "tool" | "input"> }
    | { type: typeof ASK; args: Omit<AskRequest, "journal" | "epoch" | "key"> }
    | { type: typeof CANCEL; args: Pick<CommandRequest, "command" | "reason"> }
    | { type: typeof RESULT; args: { status: "done"; output: Json } };
}

export interface RequestInstance {
  kind: "request";
  container: Container;
  current: PreparedRequest;
  /** Hiding is informational. React only marks the topmost host instances in a hidden subtree. */
  hidden: boolean;
  /** Commit handled the mount, whether it issued the request or refused it as a duplicate. */
  mounted: boolean;
  unissuedReported: boolean;
  /** Unique to the lifetime of this instance's ownership of the key. */
  claimedKey?: Key;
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

export type Instance = RequestInstance | PromptInstance;
export type Child = Instance | TextInstance;

export interface HostContext {
  inPrompt: boolean;
}

/** The fields read from the internal handle passed by react-reconciler 0.33.0. */
interface Fiber {
  elementType: unknown;
  return: Fiber | null;
}

function isRequestType(type: string): type is RequestType {
  return type === EFFECT || type === ASK || type === CANCEL || type === RESULT;
}

const OUTSIDE_PROMPT: HostContext = { inPrompt: false };
const INSIDE_PROMPT: HostContext = { inPrompt: true };

// ---------------------------------------------------------------------------------------------------
// Keys and values

/** Canonical key string, also used by the test host. */
export { encodeKey as keyText };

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

function isTool(value: unknown): value is ToolRef {
  return typeof value === "object" && value !== null && "name" in value &&
    typeof value.name === "string" && "binding" in value && isJson(value.binding);
}

/** Checked at render for new host instances and in the wrapper on updates. */
function namedRequestKey(scope: Key, props: NamedProps): Key {
  checkAuthorName(props.name);
  if (props.id !== undefined && typeof props.id !== "string" && typeof props.id !== "number") {
    throw new TypeError("request id must be a string or a number");
  }
  return namedKey(scope, props.name, props);
}

export function prepareRequest(
  type: RequestType,
  rawProps: unknown,
  journal: JournalId,
): PreparedRequest {
  const props = rawProps as RequestProps;
  if (props.children !== undefined) throw new TypeError(`<${type}> takes no children`);
  const scope = props.scope ?? [{ name: journal }];
  let key: Key;
  let operation: PreparedRequest["operation"];
  switch (type) {
    case EFFECT: {
      const { tool, input } = rawProps as EffectProps;
      key = namedRequestKey(scope, rawProps as EffectProps);
      if (!isTool(tool)) throw new TypeError(`<${type}> needs a tool { name, binding }`);
      if (!isJson(input)) throw new TypeError(`<${type}> input is not a JSON value`);
      operation = { type, args: { tool: { name: tool.name, binding: tool.binding }, input } };
      break;
    }
    case ASK: {
      const { question, to, timeoutMs, about } = rawProps as AskProps;
      key = namedRequestKey(scope, rawProps as AskProps);
      if (!isJson(question)) throw new TypeError(`<${type}> question is not a JSON value`);
      if (to !== undefined && typeof to !== "string") throw new TypeError(`<${type}> to must be a string`);
      if (timeoutMs !== undefined && (!Number.isFinite(timeoutMs) || timeoutMs < 0)) {
        throw new TypeError(`<${type}> timeoutMs must be a finite non-negative number`);
      }
      if (about !== undefined && (!about || !isTool(about.tool) || !isJson(about.input))) {
        throw new TypeError(`<${type}> about must contain a tool and JSON input`);
      }
      operation = {
        type,
        args: {
          question,
          ...(to === undefined ? {} : { to }),
          ...(timeoutMs === undefined ? {} : { timeoutMs }),
          ...(about === undefined ? {} : {
            about: { tool: { name: about.tool.name, binding: about.tool.binding }, input: about.input },
          }),
        },
      };
      break;
    }
    case CANCEL: {
      const { target, reason } = rawProps as CancelProps;
      key = target;
      if (reason !== undefined && typeof reason !== "string") {
        throw new TypeError(`<${type}> reason must be a string`);
      }
      operation = { type, args: { command: "cancel", ...(reason === undefined ? {} : { reason }) } };
      break;
    }
    case RESULT: {
      const { value } = rawProps as ResultProps;
      key = settleKey(scope);
      if (!isJson(value)) throw new TypeError(`<${type}> value is not a JSON value`);
      const args = { status: "done", output: value } satisfies SettlePayload;
      operation = { type, args };
      break;
    }
  }
  const text = encodeKey(key);
  if (key[0].name !== journal) throw new TypeError(`<${type}> key must belong to journal "${journal}"`);
  return {
    key: key.map((segment) => ({ ...segment })),
    text,
    token: props.token,
    operation,
    signature: operation.type === CANCEL ? "" : canonical(operation.args as Json),
  };
}

// ---------------------------------------------------------------------------------------------------
// What a committed request does

function sendRequest(inst: RequestInstance, mounting: boolean): void {
  const c = inst.container;
  const request = inst.current;
  const { key, operation, text } = request;
  const claim = inst.claimedKey;
  const active = () => inst.claimedKey === claim;
  const address = { journal: c.journal, epoch: c.epoch, key };

  function conflict(result: ConflictResult): void {
    if (active()) c.rejectRequest(request, new EffectConflict(key, `Conflicting request for key "${text}"`));
    c.report({ kind: "conflict", key, result });
  }

  function resume(): Promise<unknown> {
    return c.call("hold", key, () => c.host.hold({ ...address, held: false }));
  }

  switch (operation.type) {
    case EFFECT:
      c.enqueue("propose", key, async () => {
        const result = await c.call("propose", key, () => c.host.propose({ ...address, ...operation.args }));
        if (result?.status === "conflict") conflict(result);
        else if (result?.stage === "held" && active()) await resume();
      });
      break;
    case ASK:
      c.enqueue("ask", key, async () => {
        const result = await c.call("ask", key, () => c.host.ask({ ...address, ...operation.args }));
        if (result?.status === "conflict") conflict(result);
        // AskResult has no stage. Resuming an existing Ask is idempotent.
        else if (result?.status === "existing" && mounting && active()) await resume();
      });
      break;
    case CANCEL:
      c.enqueue("command", key, async () => {
        const commands = c.runtime?.store.entries(key, "command");
        if (
          commands?.some((entry) =>
            (entry.payload as unknown as CommandPayload).command === operation.args.command
          )
        ) return;
        await c.call("command", key, () => c.host.command({ ...address, ...operation.args }));
      });
      break;
    case RESULT:
      c.enqueue("append", key, async () => {
        const recorded = await c.call("append", key, async () => {
          if (!c.runtime) throw new Error("settlement requires an atomal runtime");
          const { store } = c.runtime;
          const entry = store.first(key, "settle") ??
            (await store.append([{ key, kind: "settle", payload: operation.args }]))[0];
          const payload = entry?.payload;
          if (!payload || typeof payload !== "object" || Array.isArray(payload) || !("output" in payload)) {
            throw new TypeError("settlement append did not return an output");
          }
          return payload;
        });
        if (recorded && canonical(recorded.output) !== canonical(operation.args.output)) {
          c.report({ kind: "resettled", key });
        }
      });
      break;
  }
}

function issueRequest(inst: RequestInstance): void {
  const c = inst.container;
  const { key, text } = inst.current;
  if (c.ownedKeys.has(text)) {
    queueMicrotask(() => c.report({ kind: "duplicate", key }));
    c.rejectRequest(inst.current, new DuplicateKey(key, `Duplicate request key "${text}"`));
    return;
  }
  c.ownedKeys.add(text);
  inst.claimedKey = key;
  sendRequest(inst, true);
}

function releaseRequest(inst: RequestInstance): void {
  const c = inst.container;
  c.updates.delete(inst);
  c.clearRequestError(inst.current.token);
  if (!inst.claimedKey) return;
  const { key, text, operation } = inst.current;
  c.ownedKeys.delete(text);
  inst.claimedKey = undefined;
  if (operation.type !== EFFECT && operation.type !== ASK) return;
  c.enqueue("hold", key, async () => {
    await c.call("hold", key, () => c.host.hold({ journal: c.journal, epoch: c.epoch, key, held: true }));
  });
}

/** Includes requests inside a prompt whose top-level instance React removed or hid. */
function* subtreeRequests(child: Child): Iterable<RequestInstance> {
  if (child.kind === "request") yield child;
  else if (child.kind === "prompt") {
    for (const nested of child.children) yield* subtreeRequests(nested);
  }
}

function holdSubtree(child: Child): void {
  for (const inst of subtreeRequests(child)) releaseRequest(inst);
}

function updateRequest(inst: RequestInstance, next: PreparedRequest): void {
  const previous = inst.current;
  const changedKey = previous.text !== next.text;
  if (changedKey) releaseRequest(inst);
  inst.current = next;
  if (!inst.mounted) return;
  if (changedKey || (inst.claimedKey && previous.signature !== next.signature)) {
    inst.container.updates.add(inst);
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
  if (parent.kind !== "prompt") throw new TypeError(`<${parent.current.operation.type}> takes no children`);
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
  createInstance(
    type: string,
    props: unknown,
    container: Container,
    ctx: HostContext,
    handle: Fiber,
  ): Instance;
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
  ) => (type === PROMPT ? INSIDE_PROMPT : isRequestType(type) ? OUTSIDE_PROMPT : parent),
  getPublicInstance: (instance) => instance,
  prepareForCommit: () => null,
  resetAfterCommit(container) {
    // All mutation-phase releases have happened. An update can claim a key freed in this commit.
    for (const inst of container.updates) {
      if (inst.claimedKey) sendRequest(inst, false);
      else issueRequest(inst);
    }
    container.updates.clear();

    // React calls this before the layout phase, where commitMount handles each new request.
    queueMicrotask(() => {
      for (const child of container.children) {
        for (const inst of subtreeRequests(child)) {
          if (inst.mounted || inst.unissuedReported) continue;
          inst.unissuedReported = true;
          container.report({ kind: "unissued", key: inst.current.key });
        }
      }
    });
  },
  preparePortalMount() {},

  createInstance(type, props, container, _ctx, handle) {
    if (isRequestType(type)) {
      for (let fiber = handle.return; fiber !== null; fiber = fiber.return) {
        if (fiber.elementType === Symbol.for("react.activity")) {
          throw new NotAllowed(`<${type}> cannot be rendered inside <Activity>`);
        }
      }
      return {
        kind: "request",
        container,
        current: prepareRequest(type, props, container.journal),
        hidden: false,
        mounted: false,
        unissuedReported: false,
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
  finalizeInitialChildren: (instance) => instance.kind === "request",
  shouldSetTextContent: () => false,

  commitMount(instance) {
    if (instance.kind !== "request" || instance.mounted) return;
    instance.mounted = true;
    issueRequest(instance);
  },
  commitUpdate(instance, type, oldProps, newProps) {
    if (instance.kind === "request" && isRequestType(type) && oldProps !== newProps) {
      updateRequest(instance, prepareRequest(type, newProps, instance.container.journal));
    }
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
