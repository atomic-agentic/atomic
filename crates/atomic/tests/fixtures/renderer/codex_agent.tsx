// SPDX-License-Identifier: Apache-2.0
//
// The native renderer runs a CodexAgent over the usual Host channel. The host
// scripts a completed turn, so the fixture needs neither Codex nor a model.

/** @jsxImportSource react */

import type { ReactNode } from "react";
import { z } from "zod";
import { connectHostObjects, type HostObjectChannel } from "../../../../../atomal/src/channel/host_client.ts";
import type { HostCall, Json } from "../../../../../atomal/src/host.ts";
import { type AgentOutput, CodexAgent } from "../../../../../atomal/src/renderer/codex_agent.tsx";
import { createDeliverer } from "../../../../../atomal/src/renderer/delivery.ts";
import { Result } from "../../../../../atomal/src/renderer/elements.tsx";
import { Output, Session, Stable, Turn, Untrusted } from "../../../../../atomal/src/renderer/prompt.tsx";
import { openRoot } from "../../../../../atomal/src/renderer/root.ts";
import { settleKey } from "../../../../../atomal/src/renderer/runtime.ts";
import { useAgentState } from "../../../../../atomal/src/renderer/state.ts";

interface Channel extends HostObjectChannel {
  send(message: HostCall | { report: Json }): void;
}

const channel = (globalThis as unknown as { __atomicChannel: Channel }).__atomicChannel;
const host = connectHostObjects(channel);
const journal = "renderer-codex";
const verdict = z.object({ okay: z.boolean(), files: z.number() });
let callbacks = 0;

function Agent(): ReactNode {
  const [done, setDone] = useAgentState<AgentOutput | null>("done", null);
  return (
    <>
      <CodexAgent
        name="coder"
        model="gpt-5"
        worktree="review-fixture"
        sandbox="read-only"
        maxTurns={2}
        maxTokens={256}
        onDone={(output) => {
          callbacks++;
          setDone(output);
        }}
      >
        <Stable>Keep the patch minimal.</Stable>
        <Session>
          Review one fixture.
          <Untrusted source="résumé 🧪">café — 日本語 🧪</Untrusted>
        </Session>
        <Turn>Report the result.</Turn>
        <Output schema={verdict} />
      </CodexAgent>
      {done !== null && <Result value={done} />}
    </>
  );
}

const uncaught: string[] = [];
const text = (error: unknown) => String((error as Error)?.stack ?? error);
await host.hello({ protocol: 1, worker: "renderer-codex" });
const failed = Promise.withResolvers<undefined>();
const deliveryChecked = Promise.withResolvers<void>();
const root = await openRoot(host, journal, 1, {
  retry: false,
  watchMs: 20,
  deliver(store) {
    const deliver = createDeliverer(store);
    return async (entry, callback) => {
      await deliver(entry, callback);
      deliveryChecked.resolve();
    };
  },
  onUncaughtError(error) {
    uncaught.push(text(error));
    failed.resolve(undefined);
  },
});
root.render(<Agent />);
let timer: ReturnType<typeof setTimeout> | undefined;
const settled = await Promise.race([
  // The recovered settlement is already in the store when render is queued.
  // Wait until the mounted scope has checked delivery before accepting it.
  Promise.all([
    root.store.waitFor(settleKey([{ name: journal }]), "settle"),
    deliveryChecked.promise,
  ]).then(([entry]) => entry),
  failed.promise,
  // Allow time for the existing hosted Codex server to start on the first turn.
  new Promise<undefined>((resolve) => timer = setTimeout(() => resolve(undefined), 30_000)),
]);
clearTimeout(timer);
await root.idle();
root.unmount();
await root.idle();

channel.send({
  report: {
    settled: settled?.payload ?? null,
    callbacks,
    issues: root.issues as unknown as Json,
    storeErrors: root.store.errors.map(text),
    uncaught,
  },
});
