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
import { connectHostObjects, type HostObjectChannel } from "../../../../../atomal/src/channel/host_client.ts";
import type { HostCall, Json, ToolRef } from "../../../../../atomal/src/host.ts";
import { Effect, Result } from "../../../../../atomal/src/renderer/elements.tsx";
import { step } from "../../../../../atomal/src/renderer/reads.ts";
import { openRoot } from "../../../../../atomal/src/renderer/root.ts";
import { settleKey } from "../../../../../atomal/src/renderer/runtime.ts";
import { Scope } from "../../../../../atomal/src/renderer/scope.tsx";
import { useAgentState } from "../../../../../atomal/src/renderer/state.ts";

interface Channel extends HostObjectChannel {
  send(message: HostCall | { report: Json }): void;
}
const channel = (globalThis as unknown as { __atomicChannel: Channel }).__atomicChannel;
const host = connectHostObjects(channel);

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
await host.hello({ protocol: 1, worker: "renderer-child" });
const root = await openRoot(host, journal, 1, { onUncaughtError: (error) => uncaught.push(text(error)) });
root.render(<Agent />);
let timer: ReturnType<typeof setTimeout> | undefined;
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
