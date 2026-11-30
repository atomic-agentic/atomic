// A `Host` and `Operator` in another process. It starts the process, writes each call as one line of
// JSON on its stdin (`{id, method, params}`) and matches the lines it writes on stdout (`{id, result}`
// or `{id, error}`) to the calls by `id`, so several calls can be in flight at once. The process is
// any host that speaks this envelope: the reference host (`refhost/stdio_host.ts`) or atomic's own
// (`atomic __atomic-host-spike --db <path>`).

import { type Host, HostError, type HostReply, type Json, type Operator } from "../host.ts";
import { line, lines } from "./wire.ts";

export interface ProcessHost {
  host: Host & Operator;
  /** Closes stdin, waits for the process to answer what is in flight and exit, and returns its stderr. */
  shutdown(): Promise<{ status: Deno.CommandStatus; stderr: string }>;
}

type Pending = { resolve(result: Json): void; reject(error: HostError): void };

/** Starts `command` (the program, then its arguments) and connects to it as a host. */
export function spawnHost(
  command: string[],
  options: { cwd?: string; env?: Record<string, string> } = {},
): ProcessHost {
  const [program, ...args] = command;
  const child = new Deno.Command(program, {
    args,
    cwd: options.cwd,
    env: options.env,
    stdin: "piped",
    stdout: "piped",
    stderr: "piped",
  }).spawn();
  const writer = child.stdin.getWriter();
  const stderr = new Response(child.stderr).text();
  const pending = new Map<number, Pending>();
  let nextId = 1;
  let ended: HostError | undefined;

  function end(error: HostError): void {
    ended ??= error;
    for (const call of pending.values()) call.reject(ended);
    pending.clear();
  }

  const receiving = (async () => {
    try {
      for await (const text of lines(child.stdout)) {
        const reply = JSON.parse(text) as HostReply;
        const call = pending.get(reply.id);
        if (!call) throw new Error(`Unexpected host reply: ${text}`);
        pending.delete(reply.id);
        if ("error" in reply) call.reject(new HostError(reply.error.code, reply.error.message));
        else call.resolve(reply.result);
      }
      end(new HostError("unavailable", "The host process closed its stdout"));
    } catch (error) {
      end(new HostError("protocol", String(error)));
    }
  })();

  function call(method: string) {
    return async (params: unknown): Promise<never> => {
      if (ended) throw ended;
      const id = nextId++;
      const reply = Promise.withResolvers<Json>();
      pending.set(id, reply);
      writer.write(line({ id, method, params } as never)).catch(() =>
        end(new HostError("unavailable", "The host process closed its stdin"))
      );
      return await reply.promise as never;
    };
  }

  const host: Host & Operator = {
    hello: call("hello"),
    append: call("append"),
    fold: call("fold"),
    snapshot: call("snapshot"),
    ready: call("ready"),
    claim: call("claim"),
    heartbeat: call("heartbeat"),
    close: call("close"),
    read: call("read"),
    propose: call("propose"),
    hold: call("hold"),
    ask: call("ask"),
    setTimer: call("setTimer"),
    readSignals: call("readSignals"),
    command: call("command"),
    turn: call("turn"),
    createBead: call("createBead"),
    answer: call("answer"),
    post: call("post"),
    ledger: call("ledger"),
  };
  async function shutdown() {
    await writer.close().catch(() => {});
    const status = await child.status;
    await receiving;
    return { status, stderr: await stderr };
  }
  return { host, shutdown };
}
