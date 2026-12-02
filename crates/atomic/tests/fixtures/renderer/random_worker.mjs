// SPDX-License-Identifier: Apache-2.0
import React from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import {
  Effect,
  Prompt,
  Result,
} from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { step } from "atomic-renderer:///atomal/src/renderer/reads.ts";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";
import { useAgentState } from "atomic-renderer:///atomal/src/renderer/state.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = process.env.JOURNAL;
const allowed = Number(process.env.ALLOWED);
const total = Number(process.env.TOTAL);
const baseline = process.env.BASELINE === "true";
const h = React.createElement;
const blocked = new Promise(() => {});
const layout = Promise.withResolvers();
let callbacks = 0;
let evaluations = 0;
let proposal;

function Computation({ effects }) {
  let sum = 0;
  for (let id = 1; id <= total; id++) {
    sum += step("value", async () => {
      if (id > allowed) await blocked;
      if (proposal) await proposal;
      evaluations++;
      return id;
    }, { id });
  }
  return effects > 0 ? h(Terminal, { value: { sum, effects } }) : null;
}

function Terminal({ value }) {
  React.useLayoutEffect(() => layout.resolve(), []);
  return h(
    React.Fragment,
    null,
    h(Prompt, null, JSON.stringify(value)),
    h(Result, { value }),
  );
}

function Agent() {
  const [effects, setEffects] = useAgentState("effects", 0);
  return h(
    React.Fragment,
    null,
    effects === 0
      ? h(Effect, {
        name: "ship",
        tool: { name: "sink", binding: "random-worker-fixture" },
        input: "fixture delivery",
        onResult(outcome) {
          if (outcome.status !== "done" || outcome.value !== "accepted") {
            throw new Error("unexpected fixture outcome");
          }
          callbacks++;
          setEffects((prior) => prior + 1);
        },
      })
      : null,
    h(React.Suspense, { fallback: null }, h(Computation, { effects })),
  );
}

await host.hello({ protocol: 1, worker: "random-worker" });
const root = await openRoot(host, journal, Number(process.env.EPOCH), {
  retry: false,
  ...(baseline ? { watchMs: 20 } : {}),
  onUncaughtError: layout.reject,
});
if (baseline) {
  proposal = root.store.waitFor(
    [{ name: journal }, { name: "ship" }],
    "proposal",
  );
}
root.render(h(Agent));
const [settled] = await Promise.all([
  root.store.waitFor(settleKey([{ name: journal }]), "settle"),
  layout.promise,
]);
await root.idle();
const prompt = root.container.children.find((node) => node.kind === "prompt");
const value = JSON.parse(prompt.children[0].text);
root.unmount();
await root.idle();
channel.send({
  report: {
    layout: value,
    settled: settled.payload,
    callbacks,
    evaluations,
    issues: root.issues,
    storeErrors: root.store.errors.map(String),
  },
});
