// SPDX-License-Identifier: Apache-2.0
import React, { createElement, useLayoutEffect } from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { CodexAgent } from "atomic-renderer:///atomal/src/renderer/codex_agent.tsx";
import { Prompt, Result } from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { Stable, Turn } from "atomic-renderer:///atomal/src/renderer/prompt.tsx";
import { step } from "atomic-renderer:///atomal/src/renderer/reads.ts";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";
import { useAgentState } from "atomic-renderer:///atomal/src/renderer/state.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = "renderer-codex";
const errors = [];
const failed = Promise.withResolvers();
const committed = Promise.withResolvers();
let callbacks = 0;
await host.hello({ protocol: 1, worker: "codex-until" });
const root = await openRoot(host, journal, Number(process.env.EPOCH ?? "1"), {
  retry: false,
  watchMs: 20,
  onUncaughtError(error) {
    errors.push(String(error));
    failed.resolve();
  },
});
function FinishedTurn({ result }) {
  useLayoutEffect(() => {
    committed.resolve();
  }, []);
  return createElement(Prompt, null, JSON.stringify(result));
}

function Agent() {
  const [result, setResult] = useAgentState("completed-repair", null);
  return createElement(
    React.Fragment,
    null,
    createElement(
      CodexAgent,
      {
        name: "coder",
        model: "gpt-5",
        worktree: "until-fixture",
        sandbox: "workspace-write",
        maxTurns: 3,
        until() {
          const result = step("test", async ({ read }) => {
            const response = await read({ connector: "named", name: "fixture.test", args: {} });
            if (response.connector !== "named") throw new Error("expected a named fixture test result");
            return response.value;
          });
          return result.passed || result.failure;
        },
        onDone(result) {
          callbacks++;
          setResult(result);
        },
      },
      createElement(Stable, null, "Keep each repair inside the disposable checkout."),
      createElement(Turn, null, "Repair the failing fixture test."),
    ),
    result === null ? null : createElement(FinishedTurn, { result }),
    result === null ? null : createElement(Result, { value: result }),
  );
}
root.render(createElement(Agent));
const settlement = root.store.waitFor(settleKey([{ name: journal }]), "settle");
let timer;
const settled = await Promise.race([
  Promise.all([settlement, committed.promise]).then(([entry]) => entry),
  failed.promise,
  new Promise((resolve) => timer = setTimeout(resolve, 30_000)),
]);
clearTimeout(timer);
await root.idle();
const prompt = root.container.children.find((child) => child.kind === "prompt" && !child.hidden);
const rendered = prompt?.children?.[0]?.text ?? null;
root.unmount();
await root.idle();
channel.send({
  report: {
    settled: settled?.payload ?? null,
    rendered,
    callbacks,
    errors,
    issues: root.issues,
    storeErrors: root.store.errors.map(String),
  },
});
