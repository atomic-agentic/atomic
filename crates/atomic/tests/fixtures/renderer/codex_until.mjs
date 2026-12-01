// SPDX-License-Identifier: Apache-2.0
import { createElement } from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { CodexAgent } from "atomic-renderer:///atomal/src/renderer/codex_agent.tsx";
import { Stable, Turn } from "atomic-renderer:///atomal/src/renderer/prompt.tsx";
import { step } from "atomic-renderer:///atomal/src/renderer/reads.ts";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = "renderer-codex";
const errors = [];
const failed = Promise.withResolvers();
await host.hello({ protocol: 1, worker: "codex-until" });
const root = await openRoot(host, journal, 1, {
  retry: false,
  watchMs: 20,
  onUncaughtError(error) {
    errors.push(String(error));
    failed.resolve();
  },
});
root.render(createElement(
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
  },
  createElement(Stable, null, "Keep each repair inside the disposable checkout."),
  createElement(Turn, null, "Repair the failing fixture test."),
));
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
channel.send({ report: { settled: settled?.payload ?? null, errors, issues: root.issues } });
