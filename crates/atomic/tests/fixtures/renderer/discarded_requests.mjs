// SPDX-License-Identifier: Apache-2.0
import React from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { Ask, Cancel, Effect, Prompt, Result } from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { ErrorBoundary } from "atomic-renderer:///atomal/src/renderer/error_boundary.tsx";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = "renderer-discarded-requests";
const pending = Promise.withResolvers();
const fallback = Promise.withResolvers();
let visible = Promise.withResolvers();
const h = React.createElement;
const renders = [];
const commits = [];
const uncaught = [];

function Requests({ id }) {
  renders.push("requests");
  React.useLayoutEffect(() => {
    commits.push("requests");
    visible.resolve();
  }, []);
  const tool = { name: "sink", binding: "commit-test" };
  return h(
    React.Fragment,
    null,
    h(Effect, { name: "send", id, tool, input: "discarded" }),
    h(Ask, { name: "confirm", id, question: "Confirm the effect?", about: { tool, input: "discarded" } }),
    h(Cancel, {
      scope: id === undefined ? "cancel-target" : { name: "cancel-target", id },
      reason: "fixture cancel",
    }),
  );
}

function Wait({ blocked }) {
  renders.push("wait");
  if (blocked) React.use(pending.promise);
  return null;
}

function Fallback() {
  React.useLayoutEffect(() => {
    commits.push("fallback");
    fallback.resolve();
  }, []);
  return h(Prompt, null, "waiting");
}

function Fail({ failed }) {
  if (failed) throw new Error("fixture boundary removed the requests");
  return null;
}

await host.hello({ protocol: 1, worker: journal });
const root = await openRoot(host, journal, 1, {
  retry: false,
  onUncaughtError: (error) => uncaught.push(String(error)),
});
function tree(blocked) {
  return h(React.Suspense, { fallback: h(Fallback) }, h(Requests), h(Wait, { blocked }));
}

async function commit(promise, description) {
  let timer;
  try {
    await Promise.race([
      promise,
      new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error(`${description} did not commit`)), 5_000);
      }),
    ]);
    await root.idle();
  } finally {
    clearTimeout(timer);
  }
}

let settled;
const visibility = process.env.REQUEST_VISIBILITY;
if (visibility === "hide-and-reveal") {
  root.render(tree(false));
  await commit(visible.promise, "initial tree");
  visible = Promise.withResolvers();
  root.render(tree(true));
  await commit(fallback.promise, "Suspense fallback");
  pending.resolve();
  await commit(visible.promise, "revealed tree");
  // Mark the end of the visibility transitions before intentionally unmounting.
  await host.hello({ protocol: 1, worker: "fixture-revealed" });
} else if (visibility === "boundary-removal") {
  const boundary = (failed) =>
    h(
      ErrorBoundary,
      { fallback: h(Result, { value: "caught" }) },
      h(Requests),
      h(Fail, { failed }),
    );
  root.render(boundary(false));
  await commit(visible.promise, "initial requests");
  root.render(boundary(true));
  settled = await root.store.waitFor(settleKey([{ name: journal }]), "settle");
} else if (visibility === "new-key") {
  root.render(h(Requests, { key: "first", id: "first" }));
  await commit(visible.promise, "first requests");
  visible = Promise.withResolvers();
  root.render(h(Requests, { key: "second", id: "second" }));
  await commit(visible.promise, "replacement requests");
  await host.hello({ protocol: 1, worker: "fixture-remounted" });
} else {
  root.render(tree(true));
  await commit(fallback.promise, "Suspense fallback");
  root.render(h(Result, { value: "replacement" }));
  settled = await root.store.waitFor(settleKey([{ name: journal }]), "settle");
  pending.resolve();
  await root.idle();
}
root.unmount();
await root.idle();
channel.send({
  report: { renders, commits, settled: settled?.payload ?? null, uncaught, issues: root.issues },
});
