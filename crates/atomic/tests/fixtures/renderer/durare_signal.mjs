// SPDX-License-Identifier: Apache-2.0
import React from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { Result } from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { signal, sleep } from "atomic-renderer:///atomal/src/renderer/reads.ts";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";
import { Scope } from "atomic-renderer:///atomal/src/renderer/scope.tsx";
import { useAgentState } from "atomic-renderer:///atomal/src/renderer/state.ts";

const channel = globalThis.__atomicChannel;
const wireHost = connectHostObjects(channel);
const subscribed = Promise.withResolvers();
const timerScenario = process.env.DURARE_TIMER === "true";
const offlineSignals = process.env.DURARE_OFFLINE_SIGNALS === "true";
const host = {
  ...wireHost,
  async readSignals(params) {
    const reply = await wireHost.readSignals(params);
    subscribed.resolve();
    return reply;
  },
  async setTimer(params) {
    const reply = await wireHost.setTimer(params);
    subscribed.resolve();
    return reply;
  },
};
const journal = "renderer-recovery";
const epoch = Number(process.env.EPOCH);
const errors = [];
const h = React.createElement;

function WaitForRelease() {
  const messages = signal("renderer-release");
  if (offlineSignals) {
    return messages.length < 2 ? null : h(Result, { value: messages });
  }
  const [release] = messages;
  return release === undefined ? null : h(Result, { value: release });
}

function WaitForTimer() {
  sleep("wait", 600_000);
  return h(Result, { value: "timer fired" });
}

function Fast() {
  // The host acknowledges the durable wait before the sibling can settle.
  React.use(subscribed.promise);
  return h(Result, { value: "fast done" });
}

function Agent() {
  const [values, setValues] = useAgentState("values", {});
  const onDone = (name) => (value) => setValues((prior) => ({ ...prior, [name]: value }));
  return h(
    React.Fragment,
    null,
    h(
      Scope,
      { name: "slow", onDone: onDone("slow") },
      h(timerScenario ? WaitForTimer : WaitForRelease),
    ),
    offlineSignals ? null : h(
      Scope,
      { name: "fast", onDone: onDone("fast") },
      h(Fast),
    ),
    (offlineSignals || values.fast !== undefined) && (timerScenario || values.slow !== undefined)
      ? h(Result, { value: values })
      : null,
  );
}

await host.hello({ protocol: 1, worker: "renderer-signal" });
const root = await openRoot(host, journal, epoch, {
  retry: false,
  watchMs: 20,
  onUncaughtError(error) {
    errors.push(String(error));
  },
});
root.render(h(Agent));
let timer;
const settled = await Promise.race([
  root.store.waitFor(settleKey([{ name: journal }]), "settle"),
  new Promise((resolve) => {
    timer = setTimeout(resolve, 20000);
  }),
]);
clearTimeout(timer);
await root.idle();
root.unmount();
await root.idle();
channel.send({
  report: {
    settled: settled?.payload ?? null,
    errors,
    storeErrors: root.store.errors.map(String),
  },
});
