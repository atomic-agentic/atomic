// SPDX-License-Identifier: Apache-2.0

import { createElement } from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { Effect } from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";

// The test host prepends the reviewed target and input to this module.
const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const committed = Promise.withResolvers();
const uncaught = Promise.withResolvers();
await host.hello({ protocol: 1, worker: "delivery-intent" });
const root = await openRoot(host, authored.journal, 1, {
  retry: false,
  onUncaughtError: uncaught.reject,
});
root.render(
  createElement(Effect, {
    name: "push",
    tool: authored.tool,
    input: authored.input,
  }),
  committed.resolve,
);
let timer;
try {
  await Promise.race([
    committed.promise,
    uncaught.promise,
    new Promise((_, reject) => {
      timer = setTimeout(
        () => reject(new Error("the delivery proposal did not commit")),
        5_000,
      );
    }),
  ]);
} finally {
  clearTimeout(timer);
}
await root.idle();
// The proposal stays mounted until this short-lived renderer exits.
channel.send({
  report: { issues: root.issues, storeErrors: root.store.errors.map(String) },
});
