// SPDX-License-Identifier: Apache-2.0
import { createElement } from "atomic-renderer:///npm/react.mjs";
import { Migration } from "atomic-renderer:///atomal/examples/migrate/migrate_temporal.tsx";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { RESULT } from "atomic-renderer:///atomal/src/renderer/host_config.ts";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = "renderer-codex";
const rootKey = [{ name: journal }];
const committed = Promise.withResolvers();
const failed = Promise.withResolvers();
const uncaught = [];
await host.hello({ protocol: 1, worker: "migration" });
const root = await openRoot(host, journal, 1, {
  retry: false,
  watchMs: 20,
  onUncaughtError(error) {
    uncaught.push(String(error));
    failed.resolve();
  },
});
root.render(createElement(Migration), committed.resolve);
const retirements = ["@acme/time", "@acme/billing"].flatMap((name) =>
  [[], ["check"], ["merge"], ["migrate"], ["migrate", "migrator"]].map((
    suffix,
  ) =>
    root.store.waitFor([
      ...rootKey,
      { name: "packages" },
      { name },
      ...suffix.map((name) => ({ name })),
      { name: "$retired" },
    ], "admission")
  )
);
let timer;
const settled = await Promise.race([
  Promise.all([
    root.store.waitFor(settleKey(rootKey), "settle"),
    committed.promise,
    ...retirements,
  ]).then(([entry]) => entry),
  failed.promise,
  new Promise((resolve) => timer = setTimeout(resolve, 45_000)),
]);
clearTimeout(timer);
await root.idle();
const rendered = root.container.children
  .find((child) =>
    child.kind === "request" && child.mounted && !child.hidden &&
    child.current.operation.type === RESULT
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
