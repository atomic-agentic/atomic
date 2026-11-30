// The reference host as a process: it opens the SQLite file named by its one argument and serves
// every `Host` and `Operator` method as newline-delimited JSON on stdin and stdout, in the envelope of
// `host.ts` (`{id, method, params}` in, `{id, result}` or `{id, error}` out). Calls run concurrently
// and replies come in the order they finish. It exits when stdin closes and every call is answered.
//
// This is the reference for a host in another process, such as `atomic __atomic-host-spike`: the
// same conformance cases run against both through `channel/process_host.ts`.
//
//   deno run --allow-read --allow-write src/refhost/stdio_host.ts <path>

import { HostError, type HostFailure, type HostReply, type Json } from "../host.ts";
import { line, lines } from "../channel/wire.ts";
import { openReferenceHost, type ReferenceHost } from "./sqlite_host.ts";

const methods = new Set([
  "hello",
  "append",
  "fold",
  "snapshot",
  "ready",
  "claim",
  "heartbeat",
  "close",
  "read",
  "propose",
  "hold",
  "ask",
  "setTimer",
  "readSignals",
  "command",
  "turn",
  "createBead",
  "answer",
  "post",
  "ledger",
]);

function failure(error: unknown): HostFailure {
  if (error instanceof HostError) return { code: error.code, message: error.message };
  return { code: "unavailable", message: `Host call failed: ${error}` };
}

async function answer(host: ReferenceHost, id: number, method: string, params: unknown): Promise<HostReply> {
  try {
    if (!methods.has(method)) throw new HostError("unavailable", `${method} is unavailable on this host`);
    const call = (host as unknown as Record<string, (params: unknown) => Promise<unknown>>)[method];
    const result = await call(params);
    return { id, result: result === undefined ? null : result as Json };
  } catch (error) {
    return { id, error: failure(error) };
  }
}

/** Serves `host` on `readable` and `writable` until `readable` ends. */
export async function serveStdio(
  host: ReferenceHost,
  readable: ReadableStream<Uint8Array>,
  writable: WritableStream<Uint8Array>,
): Promise<void> {
  const writer = writable.getWriter();
  const running = new Set<Promise<void>>();
  try {
    for await (const text of lines(readable)) {
      if (text.trim() === "") continue;
      const call = JSON.parse(text) as { id?: unknown; method?: unknown; params?: unknown };
      if (typeof call.id !== "number" || !Number.isSafeInteger(call.id)) {
        throw new Error("A call must have an integer id");
      }
      const task = answer(host, call.id, String(call.method), call.params).then((reply) =>
        writer.write(line(reply))
      );
      running.add(task);
      void task.finally(() => running.delete(task));
    }
    await Promise.all(running);
  } finally {
    await writer.close().catch(() => {});
    writer.releaseLock();
  }
}

if (import.meta.main) {
  const [path] = Deno.args;
  if (!path) {
    console.error("usage: stdio_host.ts <sqlite path>");
    Deno.exit(2);
  }
  const host = openReferenceHost({ path });
  try {
    await serveStdio(host, Deno.stdin.readable, Deno.stdout.writable);
    await host.drain();
  } finally {
    host.closeDatabase();
  }
}
