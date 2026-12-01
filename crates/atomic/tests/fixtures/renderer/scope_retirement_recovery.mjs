// SPDX-License-Identifier: Apache-2.0

import { createElement as h } from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import {
  Effect,
  Result,
} from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { ErrorBoundary } from "atomic-renderer:///atomal/src/renderer/error_boundary.tsx";
import { result } from "atomic-renderer:///atomal/src/renderer/reads.ts";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import {
  currentRuntime,
  journalVersion,
  settleKey,
} from "atomic-renderer:///atomal/src/renderer/runtime.ts";
import { Scope } from "atomic-renderer:///atomal/src/renderer/scope.tsx";
import { useAgentState } from "atomic-renderer:///atomal/src/renderer/state.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = process.env.JOURNAL;
const epoch = Number(process.env.EPOCH);
const explicit = process.env.SCOPE_RETRY_ATTEMPT === "true";
const recovering = process.env.SCOPE_RETRY_RECOVERING === "true";
const tool = { name: "sink", binding: "retirement-fixture" };
const first = { name: "triage", ...(explicit ? { attempt: 1 } : {}) };
const retired = [{ name: journal }, first, { name: "$retired" }];

function SendAndSettle({ input }) {
  const outcome = result("send");
  return outcome?.status === "done"
    ? h(Result, { value: outcome.value })
    : h(Effect, { name: "send", tool, input });
}

function Retry() {
  const { store } = currentRuntime();
  const [finished, setFinished] = useAgentState("first-finished", false);
  journalVersion();
  if (!finished) {
    return h(
      Scope,
      { ...first, onDone: () => setFinished(true) },
      h(SendAndSettle, { input: "first" }),
    );
  }
  // The first process removes the finished scope. A fresh process can mount
  // the retry only once its fold has observed the exact retirement record.
  if (!recovering || store.first(retired, "admission") === undefined) {
    return null;
  }
  return h(
    Scope,
    { name: "triage", ...(explicit ? { attempt: 2 } : {}) },
    h(SendAndSettle, { input: "second" }),
  );
}

const failed = Promise.withResolvers();
const errors = [];
await host.hello({ protocol: 1, worker: "scope-retirement" });
const root = await openRoot(host, journal, epoch, {
  retry: false,
  watchMs: 5,
  onIssue(issue) {
    if (issue.kind === "failed") failed.resolve();
  },
  onUncaughtError(error) {
    errors.push(String(error));
    failed.resolve();
  },
});
root.render(
  h(ErrorBoundary, { fallback: h(Result, { value: "refused" }) }, h(Retry)),
);
let timer;
const settled = await Promise.race([
  root.store.waitFor(settleKey([{ name: journal }]), "settle"),
  failed.promise,
  new Promise((resolve) => timer = setTimeout(resolve, 15_000)),
]);
clearTimeout(timer);
root.unmount();
await root.idle();
channel.send({
  report: {
    settled: settled?.payload ?? null,
    errors,
    issues: root.issues,
    storeErrors: root.store.errors.map(String),
  },
});
