import { type Host, type HostCall, HostError, type HostMethod, type HostReply, type Json } from "../host.ts";
import { line, lines, type RendererResult } from "./wire.ts";

type Pending = { resolve(result: Json): void; reject(error: HostError): void };

/** Connects to the host. Several calls can be in flight while the host answers them in any order. */
export function connectHost(
  readable: ReadableStream<Uint8Array>,
  writable: WritableStream<Uint8Array>,
): Host & { closed: Promise<void>; finish(result: RendererResult): Promise<void> } {
  const writer = writable.getWriter();
  const stopReading = new AbortController();
  const pending = new Map<number, Pending>();
  const closed = Promise.withResolvers<void>();
  let nextId = 1;
  let ended: HostError | undefined;

  function end(error: HostError): void {
    if (ended) return;
    ended = error;
    for (const call of pending.values()) call.reject(error);
    pending.clear();
  }

  function disconnect(error: HostError): void {
    end(error);
    if (stopReading.signal.aborted) return;
    stopReading.abort();
    void writer.abort(error).catch(() => {}).finally(() => writer.releaseLock());
    closed.resolve();
  }

  async function receive(): Promise<void> {
    try {
      for await (const text of lines(readable, stopReading.signal)) {
        const reply = JSON.parse(text) as HostReply;
        if (
          !reply || !Number.isSafeInteger(reply.id) || ("error" in reply) === ("result" in reply) ||
          ("error" in reply &&
            (typeof reply.error?.code !== "string" || typeof reply.error.message !== "string"))
        ) throw new Error("Invalid host reply");
        if (ended) continue;
        const call = pending.get(reply.id);
        if (!call) throw new Error(`Unexpected host reply id: ${reply.id}`);
        pending.delete(reply.id);
        if ("error" in reply) call.reject(new HostError(reply.error.code, reply.error.message));
        else call.resolve(reply.result);
      }
    } catch (error) {
      disconnect(new HostError("protocol", String(error)));
      return;
    }
    if (!ended) disconnect(new HostError("unavailable", "Host channel closed"));
    else closed.resolve();
  }

  void receive();
  void writer.closed.catch(() => disconnect(new HostError("unavailable", "Host channel write failed")));

  type Result<M extends HostMethod> = Awaited<ReturnType<Host[M]>>;

  function method<M extends HostMethod>(name: M) {
    return async (params: Parameters<Host[M]>[0]): Promise<Result<M>> => {
      if (ended) throw ended;
      const id = nextId++;
      // A method and its parameters stay paired at the typed call site.
      const message = line({ id, method: name, params } as HostCall);
      const reply = Promise.withResolvers<Json>();
      pending.set(id, reply);
      void writer.write(message).catch(() =>
        disconnect(new HostError("unavailable", "Host channel write failed"))
      );
      return await reply.promise as Result<M>;
    };
  }

  const snapshot = method("snapshot");
  const close = method("close");
  return {
    closed: closed.promise,
    async finish(result) {
      if (ended) throw ended;
      const message = line({ settled: result });
      end(new HostError("unavailable", "Renderer finished"));
      try {
        await writer.write(message);
        await writer.close();
        await closed.promise;
      } finally {
        writer.releaseLock();
      }
    },
    hello: method("hello"),
    append: method("append"),
    fold: method("fold"),
    async snapshot(req) {
      await snapshot(req);
    },
    ready: method("ready"),
    claim: method("claim"),
    heartbeat: method("heartbeat"),
    async close(req) {
      await close(req);
    },
    read: method("read"),
    propose: method("propose"),
    hold: method("hold"),
    ask: method("ask"),
    setTimer: method("setTimer"),
    readSignals: method("readSignals"),
    command: method("command"),
    turn: method("turn"),
  };
}
