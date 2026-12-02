// SPDX-License-Identifier: Apache-2.0
import React from "atomic-renderer:///npm/react.mjs";
import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";
import { Advance } from "atomic-renderer:///atomal/src/renderer/advance.tsx";
import { Effect, Prompt, Result } from "atomic-renderer:///atomal/src/renderer/elements.tsx";
import { step } from "atomic-renderer:///atomal/src/renderer/reads.ts";
import { openRoot } from "atomic-renderer:///atomal/src/renderer/root.ts";
import { settleKey } from "atomic-renderer:///atomal/src/renderer/runtime.ts";
import { Scope } from "atomic-renderer:///atomal/src/renderer/scope.tsx";
import { useAgentState } from "atomic-renderer:///atomal/src/renderer/state.ts";

const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);
const journal = process.env.JOURNAL ?? "renderer-recovery";
const recovered = process.env.RECOVER === "true";
const callback = process.env.CALLBACK;
const loadTurns = Number(process.env.LOAD_TURNS ?? 0);
const epoch = Number(process.env.EPOCH);
const evaluations = [];
const callbacks = [];
const errors = [];
const treeCommitted = Promise.withResolvers();
const h = React.createElement;

function Read({ name }) {
  const value = step("value", () => {
    evaluations.push(name);
    return Promise.resolve(name === "a" ? 29 : recovered ? 99 : 11);
  });
  return h(Result, { value });
}

function FinalTree({ values, zDone }) {
  React.useLayoutEffect(() => treeCommitted.resolve(), []);
  return h(Prompt, null, JSON.stringify({ a: values.a, z: values.z, zDone }));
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
      ? h(React.Fragment, null, h(FinalTree, { values, zDone }), h(Result, { value: values }))
      : null,
  );
}

function LoadReplay({ onCommit }) {
  const [turns] = useAgentState("turn", 0);
  const read = (id) =>
    step("turn", async () => {
      evaluations.push(id);
      return -1;
    }, { id });
  const first = read(0);
  const last = read(loadTurns - 1);
  React.useLayoutEffect(() => onCommit({ turns, first, last }), [turns, first, last, onCommit]);
  return h(Prompt, null, `completed ${turns} turns, first result ${first}, last result ${last}`);
}

function Broken() {
  evaluations.push("broken");
  throw new Error("fixture scope failure");
}

function ErrorAgent() {
  const [count, setCount] = useAgentState("error-count", 0);
  return h(
    React.Fragment,
    null,
    h(Scope, {
      name: "broken",
      onError(error) {
        callbacks.push(error);
        setCount((previous) => previous + 1);
      },
    }, h(Broken)),
    count > 0 ? h(Result, { value: count }) : null,
  );
}

function AdvanceAgent() {
  const [count, setCount] = useAgentState("advance-count", 0);
  return h(
    React.Fragment,
    null,
    h(Advance, {
      name: "next",
      set() {
        callbacks.push("advance");
        setCount((previous) => previous + 1);
      },
    }),
    count > 0 ? h(Result, { value: count }) : null,
  );
}

function EffectAgent() {
  const [count, setCount] = useAgentState("result-count", 0);
  return h(
    React.Fragment,
    null,
    h(Effect, {
      name: "ship",
      tool: { name: "sink", binding: "callback-test" },
      input: "already applied",
      onResult(outcome) {
        callbacks.push(outcome);
        setCount((previous) => previous + 1);
      },
    }),
    count > 0 ? h(Result, { value: count }) : null,
  );
}

let resolveError;
const failure = new Promise((resolve) => {
  resolveError = resolve;
});
await host.hello({ protocol: 1, worker: "renderer-recovery" });
const openedAt = performance.now();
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
if (loadTurns > 0) {
  const foldMs = performance.now() - openedAt;
  const commit = Promise.withResolvers();
  const limitMs = Number(process.env.LOAD_RECOVERY_LIMIT_MS);
  root.render(h(LoadReplay, {
    onCommit(state) {
      commit.resolve({ state, elapsedMs: performance.now() - openedAt });
    },
  }));
  let timer;
  const committed = await Promise.race([
    commit.promise,
    failure,
    new Promise((resolve) => {
      timer = setTimeout(resolve, Math.max(0, limitMs - foldMs));
    }),
  ]);
  clearTimeout(timer);
  await root.idle();
  const [prompt] = root.container.children;
  const text = prompt?.children?.[0]?.text ?? null;
  root.unmount();
  await root.idle();
  channel.send({
    report: {
      committed: committed ?? null,
      text,
      foldMs,
      loadedEntries: root.store.all().length,
      snapshotUpTo: root.store.snapshot?.upTo ?? null,
      evaluations,
      errors,
      issues: root.issues,
      storeErrors: root.store.errors.map(String),
    },
  });
} else {
  const SelectedAgent = { "scope-error": ErrorAgent, advance: AdvanceAgent, "effect-result": EffectAgent }[
    callback
  ] ?? Agent;
  root.render(h(SelectedAgent));
  const settlement = root.store.waitFor(settleKey([{ name: journal }]), "settle");
  // The settlement is already in the replay journal before React starts rendering.
  const completed = SelectedAgent === Agent
    ? Promise.all([settlement, treeCommitted.promise]).then(([entry]) => entry)
    : settlement;
  let timer;
  const settled = await Promise.race([
    completed,
    failure,
    new Promise((resolve) => {
      timer = setTimeout(resolve, 20000);
    }),
  ]);
  clearTimeout(timer);
  await root.idle();
  const prompt = root.container.children.find((child) => child.kind === "prompt");
  const tree = prompt?.children?.[0]?.text ?? null;
  root.unmount();
  await root.idle();
  channel.send({
    report: {
      settled: settled?.payload ?? null,
      tree,
      evaluations,
      callbacks,
      errors,
      issues: root.issues,
      storeErrors: root.store.errors.map(String),
    },
  });
}
