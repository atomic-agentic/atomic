// SPDX-License-Identifier: Apache-2.0
//
// The entry of the renderer child's test graph. It imports React and the reconciler from the
// graph, records what the child can and cannot reach, renders one component through a small
// host config (so the scheduler's timers run), makes one `hello` call to the host, and sends what
// it saw as its last line, `{"report": ...}`.

import { createReconciler, React, ReconcilerConstants } from "./react.mjs";

const channel = globalThis.__atomicChannel;

async function refusal(operation) {
  try {
    await operation();
    return { refused: false };
  } catch (error) {
    return {
      refused: true,
      class: error?.constructor?.name ?? typeof error,
      message: String(error?.message ?? error),
    };
  }
}

const names = [
  "fetch", "Deno", "require", "__bootstrap", "WebAssembly", "SharedArrayBuffer", "MessageChannel",
  "setTimeout", "clearTimeout", "setImmediate", "clearImmediate", "queueMicrotask", "console",
  "performance", "TextEncoder", "TextDecoder", "process", "__atomicChannel",
];
const globals = Object.fromEntries(names.map((name) => [name, typeof globalThis[name]]));

const attempts = {
  fetch: await refusal(() => fetch("http://127.0.0.1:47/")),
  deno: await refusal(() => Deno.core.ops),
  require: await refusal(() => require("node:fs")),
  // A file the process can read, by a literal and by a computed specifier, and a module of the
  // graph itself: no import outside the static graph is served.
  importFile: await refusal(() => import("file:///etc/hostname")),
  importComputed: await refusal(() => import(["atomic-renderer:", "", "", "outside.mjs"].join("/"))),
  importCaptured: await refusal(() => import("./react.mjs")),
  eval: await refusal(() => (0, eval)("1 + 1")),
  function: await refusal(() => new Function("return 1")),
};

// A text renderer: each <line> holds text, and the container keeps the text of each commit.
const { DefaultEventPriority, NoEventPriority, ConcurrentRoot } = ReconcilerConstants;
let priority = NoEventPriority;
const container = { children: [], commits: [], waiting: null };
const textOf = (node) => node.kind === "text" ? node.text : node.children.map(textOf).join("");
const detach = (list, child) => {
  const at = list.indexOf(child);
  if (at >= 0) list.splice(at, 1);
};
const insert = (list, child, before) => {
  detach(list, child);
  const at = before === null ? -1 : list.indexOf(before);
  if (at < 0) list.push(child);
  else list.splice(at, 0, child);
};
const reconciler = createReconciler({
  supportsMutation: true,
  supportsPersistence: false,
  supportsHydration: false,
  supportsMicrotasks: true,
  isPrimaryRenderer: true,
  noTimeout: -1,
  rendererPackageName: "atomic-renderer-check",
  rendererVersion: "0.0.0",
  NotPendingTransition: null,
  HostTransitionContext: React.createContext(null),
  scheduleMicrotask: (fn) => queueMicrotask(fn),
  scheduleTimeout: (fn, ms) => setTimeout(fn, ms),
  cancelTimeout: (id) => clearTimeout(id),
  getRootHostContext: () => null,
  getChildHostContext: (parent) => parent,
  getPublicInstance: (instance) => instance,
  prepareForCommit: () => null,
  resetAfterCommit(root) {
    root.commits.push(root.children.map(textOf).join("\n"));
    root.waiting?.();
  },
  preparePortalMount() {},
  createInstance: (type) => {
    if (type !== "line") throw new TypeError(`<${type}> is not a host element here`);
    return { kind: "line", children: [] };
  },
  createTextInstance: (text) => ({ kind: "text", text }),
  appendInitialChild: (parent, child) => parent.children.push(child),
  finalizeInitialChildren: () => false,
  shouldSetTextContent: () => false,
  commitUpdate() {},
  commitTextUpdate(text, _old, next) {
    text.text = next;
  },
  resetTextContent() {},
  appendChild: (parent, child) => insert(parent.children, child, null),
  appendChildToContainer: (root, child) => insert(root.children, child, null),
  insertBefore: (parent, child, before) => insert(parent.children, child, before),
  insertInContainerBefore: (root, child, before) => insert(root.children, child, before),
  removeChild: (parent, child) => detach(parent.children, child),
  removeChildFromContainer: (root, child) => detach(root.children, child),
  clearContainer: (root) => void root.children.splice(0),
  hideInstance() {},
  unhideInstance() {},
  hideTextInstance() {},
  unhideTextInstance() {},
  detachDeletedInstance() {},
  setCurrentUpdatePriority(next) {
    priority = next;
  },
  getCurrentUpdatePriority: () => priority,
  resolveUpdatePriority: () => priority || DefaultEventPriority,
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
});

// The first commit shows count 0; its passive effect, run by the scheduler, sets count 1.
function Counter() {
  const [count, setCount] = React.useState(0);
  React.useEffect(() => {
    if (count === 0) setCount(1);
  }, [count]);
  return React.createElement("line", null, `count ${count}`);
}

const errors = [];
const root = reconciler.createContainer(
  container, ConcurrentRoot, null, false, null, "",
  (error) => errors.push(String(error?.stack ?? error)),
  (error) => errors.push(String(error?.stack ?? error)),
  (error) => errors.push(String(error?.stack ?? error)),
  () => {},
);
const rendered = new Promise((resolve) => {
  const limit = setTimeout(resolve, 10_000);
  container.waiting = () => {
    if (container.commits.at(-1) === "count 1") {
      clearTimeout(limit);
      resolve();
    }
  };
});
reconciler.updateContainer(React.createElement(Counter), root, null, null);
await rendered;

channel.send({ id: 1, method: "hello", params: { protocol: 1, worker: "renderer-child" } });
const reply = await channel.receive();

channel.send({
  report: {
    react: React.version,
    reconciler: typeof createReconciler,
    nodeEnv: process.env.NODE_ENV,
    otherEnv: typeof process.env.HOME,
    globals,
    attempts,
    commits: container.commits,
    errors,
    reply,
  },
});
