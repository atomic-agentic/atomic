// SPDX-License-Identifier: Apache-2.0
import React from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import {
  Prompt,
  Result,
} from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { shell } from "atomic-renderer:///atomal/src/renderer/reads.ts";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = process.env.JOURNAL;
const h = React.createElement;
const tree = Promise.withResolvers();
const errors = [];

function Check() {
  const report = shell(["test-suite"], { name: "test-run", timeoutMs: 45_000 });
  React.useLayoutEffect(() => tree.resolve(true), []);
  return h(
    React.Fragment,
    null,
    h(Prompt, null, JSON.stringify(report)),
    h(Result, { value: report }),
  );
}

await host.hello({ protocol: 1, worker: "renderer-long-check" });
const root = await openRoot(host, journal, Number(process.env.EPOCH), {
  retry: false,
  onUncaughtError(error) {
    errors.push(String(error));
    tree.resolve(false);
  },
});
root.render(h(Check));
let timer;
const complete = await Promise.race([
  Promise.all([
    tree.promise,
    root.store.waitFor(settleKey([{ name: journal }]), "settle"),
  ]),
  new Promise((resolve) => {
    timer = setTimeout(resolve, 55_000);
  }),
]);
clearTimeout(timer);
await root.idle();
const prompt = root.container.children.find((child) => child.kind === "prompt");
const text = prompt?.children?.[0]?.text;
root.unmount();
await root.idle();
channel.send({
  report: {
    settled: complete?.[1].payload ?? null,
    committed: complete?.[0] && text ? JSON.parse(text) : null,
    errors,
    storeErrors: root.store.errors.map(String),
  },
});
