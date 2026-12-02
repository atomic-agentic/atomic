// Super-simple `run()` and `stream()` entrypoints for executing Atomic TSX inside Next.js
// Server Actions, Route Handlers, Server Components, or standalone scripts.

import type { ReactElement } from "react";
import type { z } from "zod";
import { type LocalHostOptions, resolveDefaultHost } from "./host-bridge.ts";
import type { Host, HostEvent, JournalId, Json, Usage } from "./protocol.ts";
import { renderClaimed } from "./render-claimed.ts";

export interface RunOptions<T = Json> {
  /** Optional Zod schema for call-site type inference and extra output validation. */
  schema?: z.ZodType<T>;
  /** Resume or pin a specific journal id (for crash recovery / idempotent retries). */
  journalId?: JournalId;
  /** Cancel in-flight model turns and pending tool calls end-to-end. */
  signal?: AbortSignal;
  /** Overall run timeout in milliseconds (default: 120_000). */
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
  const ownsHost = !options.host && Boolean(options.local);
  let host: Host | undefined;
  let journal: JournalId | undefined;
  let epoch: number | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let status: "done" | "failed" = "failed";
  let finalResult: Json = null;

  try {
    if (options.signal) {
      if (options.signal.aborted) controller.abort(options.signal.reason);
      else options.signal.addEventListener("abort", forwardCallerAbort, { once: true });
    }
    const signal = controller.signal;
    signal.throwIfAborted();

    host = options.host ?? (await resolveDefaultHost(options.local));
    journal = options.journalId ?? crypto.randomUUID();
    await host.createJournal({ journal, durable: Boolean(options.journalId) });

    const timeoutMs = options.timeoutMs ?? 120_000;
    const claim = await host.claim({
      journal,
      worker: "atomic-tsx",
      ttlMs: Math.max(60_000, timeoutMs + 10_000),
    });
    if (claim.status !== "held") {
      throw new Error(`Could not claim Atomic journal "${journal}"`);
    }
    epoch = claim.epoch;

    timer = setTimeout(() => controller.abort(new Error(`Agent timed out after ${timeoutMs}ms`)), timeoutMs);

    const settled = await renderClaimed(
      element,
      host,
      journal,
      epoch,
      signal,
      options.onEvent,
      (error) => controller.abort(error),
    );

    const output = options.schema ? options.schema.parse(settled.output) : (settled.output as T);
    finalResult = settled.output;
    status = "done";

    options.onEvent?.({
      type: "run:done",
      journal,
      turn: settled.turns,
      usage: settled.usage,
    });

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
    if (timer !== undefined) clearTimeout(timer);
    if (host && journal !== undefined && epoch !== undefined) {
      await host.close({ journal, epoch, status, result: finalResult }).catch(() => {});
    }
    if (ownsHost && host) {
      await host.shutdown?.().catch(() => {});
    }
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
  const controller = new AbortController();
  const forwardCallerAbort = () => controller.abort(options.signal?.reason);
  if (options.signal) {
    if (options.signal.aborted) controller.abort(options.signal.reason);
    else options.signal.addEventListener("abort", forwardCallerAbort, { once: true });
  }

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
    signal: controller.signal,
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

  try {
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
  } finally {
    if (!finished) {
      controller.abort(new Error("Stream consumer closed early"));
    }
    if (options.signal) options.signal.removeEventListener("abort", forwardCallerAbort);
    await runPromise;
  }
}
