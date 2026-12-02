// SPDX-License-Identifier: Apache-2.0

import { createElement, useEffect } from "atomic-renderer:///npm/react.mjs";
import { Fragment } from "atomic-renderer:///npm/react/jsx-runtime.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { CodexAgent } from "atomic-renderer:///atomal/src/renderer/codex_agent.tsx";
import { Effect, Prompt, Result } from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { ErrorBoundary } from "atomic-renderer:///atomal/src/renderer/error_boundary.tsx";
import { result } from "atomic-renderer:///atomal/src/renderer/reads.ts";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { currentRuntime, journalVersion, settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";
import { Scope } from "atomic-renderer:///atomal/src/renderer/scope.tsx";
import { useAgentState } from "atomic-renderer:///atomal/src/renderer/state.ts";

const journal = "renderer-scopes";
const tool = { name: "sink", binding: "scope-test" };
const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);

function Duplicate() {
  const [showSibling, revealSibling] = useAgentState("show-sibling", false);
  return createElement(
    Fragment,
    null,
    createElement(
      Scope,
      { name: "shared" },
      createElement(Effect, {
        name: "send",
        tool,
        input: "first",
        onResult: ({ status }) => {
          if (status === "done") revealSibling(true);
        },
      }),
    ),
    showSibling &&
      createElement(
        Scope,
        { name: "shared" },
        createElement(Effect, {
          name: "duplicate-send",
          tool,
          input: "duplicate",
        }),
      ),
  );
}

function DuplicateAgents() {
  const props = { name: "review", model: "fixture-model", maxTurns: 1 };
  return createElement(
    Scope,
    { name: "team" },
    createElement(CodexAgent, props, createElement(Prompt, null, "First review")),
    createElement(CodexAgent, props, createElement(Prompt, null, "Second review")),
  );
}

function SendAndSettle({ input }) {
  const outcome = result("send");
  return outcome?.status === "done"
    ? createElement(Result, { value: outcome.value })
    : createElement(Effect, { name: "send", tool, input });
}

function Retry({ explicit }) {
  const [phase, setPhase] = useAgentState("phase", 1);
  const { store } = currentRuntime();
  journalVersion();
  const first = { name: "triage", ...(explicit ? { attempt: 1 } : {}) };
  const retired = store.first(
    [{ name: journal }, first, { name: "$retired" }],
    "admission",
  );

  useEffect(() => {
    // Retire the finished scope in a separate commit before trying to reuse its name.
    if (phase === 2 && retired !== undefined) setPhase(3);
  }, [phase, retired, setPhase]);

  if (phase === 2) return null;
  const isFirst = phase === 1;
  return createElement(
    Scope,
    {
      name: "triage",
      ...(explicit ? { attempt: isFirst ? 1 : 2 } : {}),
      ...(isFirst ? { onDone: () => setPhase(2) } : {}),
    },
    createElement(SendAndSettle, { input: isFirst ? "first" : "second" }),
  );
}

const uncaught = [];
const text = (error) => String(error?.stack ?? error);
await host.hello({ protocol: 1, worker: journal });
const root = await openRoot(host, journal, 1, {
  watchMs: 5,
  onUncaughtError: (error) => uncaught.push(text(error)),
});
root.render(createElement(
  ErrorBoundary,
  { fallback: createElement(Result, { value: "refused" }) },
  mode === "duplicate"
    ? createElement(Duplicate)
    : mode === "duplicate-agents"
    ? createElement(DuplicateAgents)
    : createElement(Retry, { explicit: mode === "new-attempt" }),
));

let timeout;
const settled = await Promise.race([
  root.store.waitFor(settleKey([{ name: journal }]), "settle"),
  new Promise((resolve) => timeout = setTimeout(resolve, 10_000)),
]);
clearTimeout(timeout);
await root.idle();
root.unmount();
await root.idle();
channel.send({
  report: {
    settled: settled?.payload ?? null,
    issues: root.issues,
    storeErrors: root.store.errors.map(text),
    uncaught,
  },
});
