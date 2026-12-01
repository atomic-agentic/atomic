// SPDX-License-Identifier: Apache-2.0
import {
  createElement as h,
  Suspense,
  useLayoutEffect,
} from "atomic-renderer:///npm/react.mjs";
import { FixCI } from "atomic-renderer:///atomal/examples/fix_ci/fix_ci.tsx";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { keyEquals } from "atomic-renderer:///atomal/src/keys.ts";
import { runChaos } from "atomic-renderer:///atomal/src/renderer/chaos.tsx";
import { RESULT } from "atomic-renderer:///atomal/src/renderer/host_config.ts";
import {
  currentRuntime,
  settleKey,
} from "atomic-renderer:///atomal/src/renderer/runtime.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = "renderer-codex";
const rootSettlement = settleKey([{ name: journal }]);
let rendered = null;

function ObserveResult() {
  const { container } = currentRuntime();
  useLayoutEffect(() => {
    const result = container.children.find((child) =>
      child.kind === "request" && child.mounted && !child.hidden &&
      child.current.operation.type === RESULT
    );
    if (result !== undefined) rendered = result.current.operation.args.output;
  }, [container]);
  return h(FixCI);
}

await host.hello({ protocol: 1, worker: "fix-ci-chaos-replay" });
const { entries, issues, remounts, suspensions } = await runChaos({
  host,
  journal,
  epoch: 1,
  element: h(Suspense, { fallback: null }, h(ObserveResult)),
  seed: 7,
  suspendRate: 1,
  remounts: 1,
  settleMs: 2_000,
});
const settled =
  entries.find((entry) =>
    entry.kind === "settle" && keyEquals(entry.key, rootSettlement)
  )?.payload ?? null;
channel.send({
  report: { settled, rendered, issues, remounts, suspensions, entries },
});
