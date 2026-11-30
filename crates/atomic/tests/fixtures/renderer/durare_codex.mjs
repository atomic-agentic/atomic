// SPDX-License-Identifier: Apache-2.0
import React from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { CodexAgent } from "atomic-renderer:///atomal/src/renderer/codex_agent.tsx";
import { Stable, Turn } from "atomic-renderer:///atomal/src/renderer/prompt.tsx";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = "renderer-recovery";
const epoch = Number(process.env.EPOCH);
const errors = [];
const failed = Promise.withResolvers();
await host.hello({ protocol: 1, worker: "renderer-codex-recovery" });
const root = await openRoot(host, journal, epoch, {
  retry: false,
  watchMs: 20,
  onUncaughtError(error) {
    errors.push(String(error));
    failed.resolve();
  },
});

// A fresh claimant renders different policy props. The journal's frozen
// thread policy still governs the follow-up turn.
const h = React.createElement;
root.render(h(
  CodexAgent,
  {
    name: "coder",
    model: "changed-model",
    worktree: "changed-worktree",
    sandbox: "workspace-write",
    allowHosts: ["changed.invalid"],
    maxTurns: 2,
    maxTokens: 256,
  },
  h(Stable, null, "Changed policy."),
  h(Turn, null, "Finish after recovery."),
));
let timer;
const settled = await Promise.race([
  root.store.waitFor(settleKey([{ name: journal }]), "settle"),
  failed.promise,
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
