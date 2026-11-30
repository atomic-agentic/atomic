// The local channel between the renderer child and its parent, as newline-delimited JSON on the
// child's stdin and stdout.
//
// The child writes `HostCall` lines and, last, one `ChildMessage` carrying its report. The parent
// writes one `HostReply` line per call. stdout belongs to the channel, so nothing else may print
// there: the child sends console output to stderr.

import type { Epoch, HostCall, HostReply, JournalId, Json, WorkerId } from "../host.ts";

/** How one attempt at a forbidden operation ended. */
export type Attempt =
  /** The operation completed. For a forbidden operation, that is a hole. */
  | { ok: true; value?: string }
  /** It threw: the error's class (its constructor's name), its `name`, its message, and whether it is `Deno.errors.NotCapable`. */
  | { ok: false; class: string; name: string; message: string; notCapable: boolean };

/** What the child observed, sent as its last line. */
export interface ChildReport {
  /** `React.version`, as imported. */
  react: string;
  /** `typeof` the react-reconciler default export: `"function"` when it loaded. */
  reconciler: string;
  /** What `process.env.NODE_ENV` read as when React was imported, or how reading it failed. */
  nodeEnv: Attempt;
  /** `typeof` each global React and its scheduler use. */
  globals: Record<string, string>;
  /** `fetch` to a loopback port. */
  fetch: Attempt;
  /** `Deno.writeTextFile`. */
  write: Attempt;
  /** `new Deno.Command(...).output()`. */
  run: Attempt;
  /** `Deno.env.get` of a variable other than `NODE_ENV`. */
  env: Attempt;
  /** A dynamic `import()`, with a literal specifier, of a JSON file the child holds no read grant for. */
  importLiteral: Attempt;
  /** The same import with the specifier computed at run time. */
  importComputed: Attempt;
  /** The reply the parent sent to the child's `hello`. */
  reply: HostReply;
}

/** A line from the child that is not a call. */
export interface ChildMessage {
  report: ChildReport;
}

export type FromChild = HostCall | ChildMessage;

export interface RendererArgs {
  journal: JournalId;
  epoch: Epoch;
  worker: WorkerId;
  agentUrl: string;
  agentExport: string;
  props?: Record<string, Json>;
}

/** The renderer's final line, after its calls. */
export interface RendererResult {
  status: "done" | "failed";
  output: Json;
}

export interface RendererMessage {
  settled: RendererResult;
}

/** The preload supplies a literal import for the agent selected by the parent. */
export const AGENT_LOADER = "__atomalAgentLoader";
export type AgentLoader = { url: string; load(): Promise<Record<string, unknown>> };

const encoder = new TextEncoder();

/** One message as a line. */
export function line(message: FromChild | HostReply | RendererMessage): Uint8Array {
  return encoder.encode(`${JSON.stringify(message)}\n`);
}

/** The lines of a byte stream, without their newlines. A last line with no newline is kept. */
export async function* lines(
  stream: ReadableStream<Uint8Array>,
  signal?: AbortSignal,
): AsyncGenerator<string> {
  const decoder = new TextDecoder();
  const reader = stream.getReader();
  const cancel = () => reader.cancel().catch(() => {});
  signal?.addEventListener("abort", cancel, { once: true });
  let pending = "";
  let done = false;
  try {
    while (!signal?.aborted) {
      const next = await reader.read();
      if (next.done) {
        done = true;
        pending += decoder.decode();
        if (pending !== "" && !signal?.aborted) yield pending;
        return;
      }
      pending += decoder.decode(next.value, { stream: true });
      let end;
      while (!signal?.aborted && (end = pending.indexOf("\n")) >= 0) {
        yield pending.slice(0, end);
        pending = pending.slice(end + 1);
      }
    }
  } finally {
    signal?.removeEventListener("abort", cancel);
    if (!done) await cancel();
    reader.releaseLock();
  }
}
