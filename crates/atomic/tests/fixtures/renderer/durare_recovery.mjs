// SPDX-License-Identifier: Apache-2.0
import React from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { Result } from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { step } from "atomic-renderer:///atomal/src/renderer/reads.ts";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";
import { Scope } from "atomic-renderer:///atomal/src/renderer/scope.tsx";
import { useAgentState } from "atomic-renderer:///atomal/src/renderer/state.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = "renderer-recovery";
const recovered = process.env.RECOVER === "true";
const epoch = Number(process.env.EPOCH);
const evaluations = [];
const callbacks = [];
const errors = [];
const h = React.createElement;

function Read({ name }) {
  const value = step("value", () => {
    evaluations.push(name);
    return Promise.resolve(name === "a" ? 29 : recovered ? 99 : 11);
  });
  return h(Result, { value });
}

function Agent() {
  const [values, setValues] = useAgentState("values", {});
  const [zDone, setZDone] = useAgentState("z-done-count", 0);
  // On the first mount, z gets its durable position before a exists.
  // The replacement tree renders a first, even before z's callback has run.
  const names = recovered || values.z !== undefined ? ["a", "z"] : ["z"];
  return h(
    React.Fragment,
    null,
    ...names.map((name) =>
      h(
        Scope,
        {
          key: name,
          name,
          onDone(value) {
            callbacks.push(name);
            setValues((previous) => ({ ...previous, [name]: value }));
            if (name === "z") setZDone((previous) => previous + 1);
          },
        },
        h(Read, { name }),
      )
    ),
    values.a !== undefined && values.z !== undefined && zDone > 0
      ? h(Result, { value: values })
      : null,
  );
}

let resolveError;
const failure = new Promise((resolve) => {
  resolveError = resolve;
});
await host.hello({ protocol: 1, worker: "renderer-recovery" });
const root = await openRoot(host, journal, epoch, {
  retry: false,
  onIssue(issue) {
    if (issue.kind === "failed") resolveError(undefined);
  },
  onUncaughtError(error) {
    errors.push(String(error));
    resolveError(undefined);
  },
});
root.render(h(Agent));
let timer;
const settled = await Promise.race([
  root.store.waitFor(settleKey([{ name: journal }]), "settle"),
  failure,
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
    evaluations,
    callbacks,
    errors,
    issues: root.issues,
    storeErrors: root.store.errors.map(String),
  },
});
