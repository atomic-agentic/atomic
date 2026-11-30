// SPDX-License-Identifier: Apache-2.0
//
// The entry of the renderer child's second test graph: the renderer package, unchanged, running a
// small agent against the host on the other end of the channel.
//
// It speaks the host interface over the child's channel (one `{id, method, params}` line per call,
// replies matched by id), negotiates with `hello`, opens a root (which folds the journal), and
// renders one agent: a `<Scope>` holding an `<Effect>` and a component that reads with `step`.
// The read suspends the scope, so the effect commits, and is proposed, only once the read's result
// is appended. The scope settles with the read's value plus one, its `onDone` callback records the
// value in agent state, and the agent then settles the journal with it. The child's last line is
// `{"report": ...}`.

/** @jsxImportSource react */

import type { ReactNode } from "react";
import { type Host, HostError, type Json, type ToolRef } from "../../../../../atomal/src/host.ts";
import { Effect, Result } from "../../../../../atomal/src/renderer/elements.tsx";
import { step } from "../../../../../atomal/src/renderer/reads.ts";
import { openRoot } from "../../../../../atomal/src/renderer/root.ts";
import { settleKey } from "../../../../../atomal/src/renderer/runtime.ts";
import { Scope } from "../../../../../atomal/src/renderer/scope.tsx";
import { useAgentState } from "../../../../../atomal/src/renderer/state.ts";

interface Channel {
  send(message: Json): void;
  receive(): Promise<{ id: number; result?: Json; error?: { code: string; message: string } } | null>;
}
const channel = (globalThis as unknown as { __atomicChannel: Channel }).__atomicChannel;

// The host interface over the channel. Calls may overlap; one receive loop runs while any call
// is waiting, so the child holds nothing open once every call has its reply.
const waiting = new Map<number, { resolve: (value: Json) => void; reject: (error: Error) => void }>();
let nextId = 1;
let receiving = false;

async function receiveReplies(): Promise<void> {
  receiving = true;
  while (waiting.size > 0) {
    const reply = await channel.receive();
    if (reply === null) {
      for (const call of waiting.values()) call.reject(new HostError("unavailable", "the host closed the channel"));
      waiting.clear();
      break;
    }
    const call = waiting.get(reply.id);
    if (call === undefined) throw new Error(`a reply to no call: ${reply.id}`);
    waiting.delete(reply.id);
    if (reply.error) call.reject(new HostError(reply.error.code as never, reply.error.message));
    else call.resolve(reply.result ?? null);
  }
  receiving = false;
}

function call(method: string, params: unknown): Promise<Json> {
  const id = nextId++;
  const reply = new Promise<Json>((resolve, reject) => waiting.set(id, { resolve, reject }));
  channel.send({ id, method, params: params as Json });
  if (!receiving) void receiveReplies();
  return reply;
}

const host = new Proxy({}, {
  get: (_, method) => typeof method === "string" ? (params: unknown) => call(method, params) : undefined,
}) as Host;

// The agent.
const journal = "renderer-child";
const sink: ToolRef = { name: "sink", binding: { channel: "renderer-child" } };

function Load(): ReactNode {
  const n = step("load", () => Promise.resolve(41));
  return <Result value={n + 1} />;
}

function Agent(): ReactNode {
  const [loaded, setLoaded] = useAgentState<number | null>("loaded", null);
  return (
    <>
      <Scope name="work" onDone={(output) => setLoaded(output as number)}>
        <Effect name="send" tool={sink} input={{ value: 1 }} />
        <Load />
      </Scope>
      {loaded !== null && <Result value={{ loaded }} />}
    </>
  );
}

const uncaught: string[] = [];
const text = (error: unknown) => String((error as Error)?.stack ?? error);
await call("hello", { protocol: 1, worker: "renderer-child" });
const root = await openRoot(host, journal, 1, { onUncaughtError: (error) => uncaught.push(text(error)) });
root.render(<Agent />);
let timer: number | undefined;
const settled = await Promise.race([
  root.store.waitFor(settleKey([{ name: journal }]), "settle"),
  new Promise<undefined>((resolve) => timer = setTimeout(() => resolve(undefined), 10_000)),
]);
clearTimeout(timer);
await root.idle();
root.unmount();
await root.idle();

channel.send({
  report: {
    settled: settled?.payload ?? null,
    issues: root.issues as unknown as Json,
    storeErrors: root.store.errors.map(text),
    uncaught,
  },
});
