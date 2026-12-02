// SPDX-License-Identifier: Apache-2.0

import React from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { CodexAgent } from "atomic-renderer:///atomal/src/renderer/codex_agent.tsx";
import { Effect, Result } from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { Stable, Turn } from "atomic-renderer:///atomal/src/renderer/prompt.tsx";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";
import { useAgentState } from "atomic-renderer:///atomal/src/renderer/state.ts";

const h = React.createElement;
const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = "renderer-codex";
const errors = [];
const failed = Promise.withResolvers();
await host.hello({ protocol: 1, worker: "hosted-turn-crash" });
const root = await openRoot(host, journal, Number(process.env.EPOCH), {
  retry: false,
  watchMs: 20,
  onUncaughtError(error) {
    errors.push(String(error));
    failed.resolve();
  },
});

function Agent() {
  const [turn, setTurn] = useAgentState("completed-turn", null);
  const [delivered, setDelivered] = useAgentState("delivered", null);
  return h(
    React.Fragment,
    null,
    h(
      CodexAgent,
      {
        name: "coder",
        model: "gpt-5",
        worktree: "live-crash-fixture",
        sandbox: "workspace-write",
        maxTurns: 1,
        onDone: setTurn,
      },
      h(Stable, null, "Keep the marker in the disposable checkout."),
      h(Turn, null, "Record the fixture marker once."),
    ),
    turn !== null && delivered === null
      ? h(Effect, {
        name: "record",
        tool: { name: "fixture.record", binding: "live-crash" },
        input: { commit: turn.commit },
        onResult: setDelivered,
      })
      : null,
    delivered === null ? null : h(Result, { value: { turn, delivered } }),
  );
}

root.render(h(Agent));
let timer;
const settled = await Promise.race([
  root.store.waitFor(settleKey([{ name: journal }]), "settle"),
  failed.promise,
  new Promise((resolve) => timer = setTimeout(resolve, 30_000)),
]);
clearTimeout(timer);
await root.idle();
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
