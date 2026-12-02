// SPDX-License-Identifier: Apache-2.0
import { createElement } from "atomic-renderer:///npm/react.mjs";
import { FixCI } from "atomic-renderer:///atomal/examples/fix_ci/fix_ci.tsx";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { RESULT } from "atomic-renderer:///atomal/src/renderer/host_config.ts";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = "renderer-codex";
const rootKey = [{ name: journal }];
const reviewKey = [...rootKey, { name: "review", attempt: reviewRound }];
const committed = Promise.withResolvers();
const failed = Promise.withResolvers();
const uncaught = [];
await host.hello({ protocol: 1, worker: "fix-ci-review" });
const root = await openRoot(host, journal, 1, {
  retry: false,
  watchMs: 20,
  onUncaughtError(error) {
    uncaught.push(String(error));
    failed.resolve();
  },
});
root.render(createElement(FixCI), committed.resolve);
let timer;
const settled = await Promise.race([
  // The review and reviewer scopes retire when the verdict leaves the review phase.
  Promise.all([
    root.store.waitFor(settleKey(rootKey), "settle"),
    root.store.waitFor([...reviewKey, { name: "$retired" }], "admission"),
    root.store.waitFor([...reviewKey, { name: "reviewer" }, { name: "$retired" }], "admission"),
    committed.promise,
  ]).then(([entry]) => entry),
  failed.promise,
  new Promise((resolve) => timer = setTimeout(resolve, 30_000)),
]);
clearTimeout(timer);
await root.idle();
const rendered = root.container.children
  .find((child) =>
    child.kind === "request" && child.mounted && !child.hidden && child.current.operation.type === RESULT
  )
  ?.current.operation.args.output ?? null;
root.unmount();
await root.idle();
channel.send({
  report: {
    settled: settled?.payload ?? null,
    rendered,
    issues: root.issues,
    storeErrors: root.store.errors.map(String),
    uncaught,
  },
});
