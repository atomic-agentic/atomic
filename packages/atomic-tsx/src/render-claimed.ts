// Render against a journal that the caller already owns. Both the Node SDK and
// the native child use this path for replay, tool execution and settlement.
import { createElement, type ReactElement, Suspense } from "react";
import { createAtomicRoot, settlementOf } from "./reconciler.ts";
import type { Host, HostEvent, SettlePayload } from "./protocol.ts";

export async function renderClaimed(
  element: ReactElement,
  host: Host,
  journal: string,
  epoch: number,
  signal?: AbortSignal,
  onEvent?: (event: HostEvent) => void,
  onFailure?: (error: unknown) => void,
): Promise<SettlePayload> {
  const done = Promise.withResolvers<SettlePayload>();
  const root = createAtomicRoot(host, journal, epoch, {
    signal, onEvent, onUncaughtError: done.reject,
  });
  const checkSettlement = () => {
    const entry = settlementOf(root.runtime, [{ name: journal }]);
    if (!entry) return;
    const payload = entry.payload as unknown as SettlePayload;
    if (payload.status === "done") done.resolve(payload);
    else done.reject(new Error(typeof payload.output === "string"
      ? payload.output : `Agent ended with status "${payload.status}"`));
  };
  const onAbort = () => done.reject(signal?.reason ?? new Error("Agent run aborted"));
  const unsubscribe = root.store.subscribe(checkSettlement);
  try {
    await root.store.load();
    signal?.throwIfAborted();
    signal?.addEventListener("abort", onAbort, { once: true });
    checkSettlement();
    root.render(createElement(Suspense, { fallback: null }, element));
    const settled = await done.promise;
    await root.idle();
    signal?.throwIfAborted();
    return settled;
  } catch (error) {
    onFailure?.(error);
    throw error;
  } finally {
    signal?.removeEventListener("abort", onAbort);
    unsubscribe();
    root.unmount();
    await root.idle();
  }
}
