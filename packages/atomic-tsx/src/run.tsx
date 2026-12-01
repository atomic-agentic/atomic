// Super-simple `run()` and `stream()` entrypoints for executing Atomic TSX inside Next.js
// Server Actions, Route Handlers, Server Components, or standalone scripts.

import { createElement, type ReactElement, Suspense } from "react";
import type { z } from "zod";
import { type LocalHostOptions, resolveDefaultHost } from "./host-bridge.ts";
import type { Host, HostEvent, JournalId, Json, SettlePayload, Usage } from "./protocol.ts";
import { createAtomicRoot, settlementOf } from "./reconciler.ts";

export interface RunOptions<T = Json> {
  /** Optional Zod schema for call-site type inference and extra output validation. */
  schema?: z.ZodType<T>;
  /** Resume or pin a specific journal id (for crash recovery / idempotent retries). */
  journalId?: JournalId;
  /** Cancel in-flight model turns and pending tool calls end-to-end. */
  signal?: AbortSignal;
  /** Overall run timeout in milliseconds (default: 45_000). */
  timeoutMs?: number;
  /** Override the default host transport (N-API, IPC, or LocalDurableHost). */
  host?: Host;
  /** Convenience options when using the embedded local host. */
  local?: LocalHostOptions;
  /** Optional live event callback (turns, tools, repairs, usage). */
  onEvent?: (event: HostEvent) => void;
}

export interface RunResult<T = Json> {
  output: T;
  status: "done";
  turns: number;
  toolCalls: number;
  usage: Usage;
  journalId: JournalId;
  transport: Host["transport"];
}

/**
 * Runs any Atomic TSX element (`<Agent>`, `<PickupBrief />`, `<Sequence>`, `<CodexAgent>`)
 * against the Atomic Host and resolves with its typed output and telemetry.
 */
export async function run<T = Json>(
  element: ReactElement,
  options: RunOptions<T> = {},
): Promise<RunResult<T>> {
  const controller = new AbortController();
  const forwardCallerAbort = () => controller.abort(options.signal?.reason);
  if (options.signal) {
    if (options.signal.aborted) controller.abort(options.signal.reason);
    else options.signal.addEventListener("abort", forwardCallerAbort, { once: true });
  }
  const signal = controller.signal;
  signal.throwIfAborted();

  const host = options.host ?? (await resolveDefaultHost(options.local));
  const journal = options.journalId ?? crypto.randomUUID();
  await host.createJournal({ journal, durable: Boolean(options.journalId) });

  const claim = await host.claim({ journal, worker: "atomic-tsx", ttlMs: 60_000 });
  if (claim.status !== "held") {
    throw new Error(`Could not claim Atomic journal "${journal}"`);
  }
  const { epoch } = claim;

  const settledPromise = Promise.withResolvers<SettlePayload>();
  const root = createAtomicRoot(host, journal, epoch, {
    signal,
    onUncaughtError: settledPromise.reject,
    onEvent: options.onEvent,
  });

  // Fold any pre-existing journal entries so crash recovery replays cleanly before first render.
  await root.store.load();

  const onAbort = () => settledPromise.reject(signal.reason ?? new Error("Agent run aborted"));
  signal.addEventListener("abort", onAbort, { once: true });

  const timeoutMs = options.timeoutMs ?? 120_000;
  const timer = setTimeout(() => controller.abort(new Error(`Agent timed out after ${timeoutMs}ms`)), timeoutMs);

  const checkSettlement = () => {
    const entry = settlementOf(root.runtime, [{ name: journal }]);
    if (!entry) return;
    const payload = entry.payload as unknown as SettlePayload;
    if (payload.status === "done") {
      settledPromise.resolve(payload);
    } else {
      settledPromise.reject(
        new Error(
          typeof payload.output === "string"
            ? payload.output
            : `Agent ended with status "${payload.status}"`,
        ),
      );
    }
  };

  const unsubscribe = root.store.subscribe(checkSettlement);
  let status: "done" | "failed" = "failed";
  let finalResult: Json = null;

  try {
    checkSettlement();
    root.render(createElement(Suspense, { fallback: null }, element));
    const settled = await settledPromise.promise;
    await root.idle();
    signal.throwIfAborted();

    const output = options.schema ? options.schema.parse(settled.output) : (settled.output as T);
    finalResult = settled.output;
    status = "done";

    options.onEvent?.({
      type: "run:done",
      journal,
      turns: settled.turns,
      usage: settled.usage,
    } as HostEvent);

    return {
      output,
      status: "done",
      turns: settled.turns ?? 1,
      toolCalls: settled.toolCalls ?? 0,
      usage: settled.usage ?? { inputTokens: 0, outputTokens: 0 },
      journalId: journal,
      transport: host.transport,
    };
  } catch (error) {
    controller.abort(error);
    throw error;
  } finally {
    if (options.signal) options.signal.removeEventListener("abort", forwardCallerAbort);
    signal.removeEventListener("abort", onAbort);
    unsubscribe();
    clearTimeout(timer);
    root.unmount();
    await root.idle();
    await host.close({ journal, epoch, status, result: finalResult }).catch(() => {});
  }
}

export type StreamItem<T = Json> =
  | { kind: "event"; event: HostEvent }
  | { kind: "result"; result: RunResult<T> };

/**
 * Streams live Atomic host events (turns, tool calls, repairs) followed by the final `RunResult`.
 * Ideal for Next.js Route Handlers (SSE) and streaming Server Actions.
 */
export async function* stream<T = Json>(
  element: ReactElement,
  options: Omit<RunOptions<T>, "onEvent"> = {},
): AsyncGenerator<StreamItem<T>, RunResult<T>, void> {
  const queue: StreamItem<T>[] = [];
  let wake: (() => void) | null = null;
  let finished = false;
  let failure: unknown = null;
  let finalResult: RunResult<T> | undefined;

  const push = (item: StreamItem<T>) => {
    queue.push(item);
    wake?.();
    wake = null;
  };

  const runPromise = run<T>(element, {
    ...options,
    onEvent: (event) => push({ kind: "event", event }),
  })
    .then((result) => {
      finalResult = result;
      push({ kind: "result", result });
    })
    .catch((err) => {
      failure = err;
    })
    .finally(() => {
      finished = true;
      wake?.();
      wake = null;
    });

  while (true) {
    while (queue.length > 0) {
      yield queue.shift()!;
    }
    if (finished) break;
    await new Promise<void>((resolve) => {
      wake = resolve;
    });
  }

  await runPromise;
  if (failure !== null) throw failure;
  return finalResult!;
}
