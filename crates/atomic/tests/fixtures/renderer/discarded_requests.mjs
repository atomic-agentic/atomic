// SPDX-License-Identifier: Apache-2.0
import React from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { Ask, Effect, Prompt, Result } from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = "renderer-discarded-requests";
const pending = Promise.withResolvers();
const fallback = Promise.withResolvers();
const h = React.createElement;
const renders = [];
const commits = [];
const uncaught = [];

function Requests() {
  renders.push("requests");
  React.useLayoutEffect(() => {
    commits.push("requests");
  }, []);
  const tool = { name: "sink", binding: "commit-test" };
  return h(
    React.Fragment,
    null,
    h(Effect, { name: "send", tool, input: "discarded" }),
    h(Ask, { name: "confirm", question: "Confirm the effect?", about: { tool, input: "discarded" } }),
  );
}

function Wait() {
  renders.push("wait");
  React.use(pending.promise);
  return null;
}

function Fallback() {
  React.useLayoutEffect(() => {
    commits.push("fallback");
    fallback.resolve();
  }, []);
  return h(Prompt, null, "waiting");
}

await host.hello({ protocol: 1, worker: journal });
const root = await openRoot(host, journal, 1, {
  retry: false,
  onUncaughtError: (error) => uncaught.push(String(error)),
});
root.render(h(React.Suspense, { fallback: h(Fallback) }, h(Requests), h(Wait)));
let timer;
await Promise.race([
  fallback.promise,
  new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error("Suspense fallback did not commit")), 5_000);
  }),
]);
clearTimeout(timer);
await root.idle();
root.render(h(Result, { value: "replacement" }));
const settled = await root.store.waitFor(settleKey([{ name: journal }]), "settle");
pending.resolve();
await root.idle();
root.unmount();
await root.idle();
channel.send({ report: { renders, commits, settled: settled.payload, uncaught, issues: root.issues } });
