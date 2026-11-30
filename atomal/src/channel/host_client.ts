import {
  type Host,
  type HostCall,
  HostError,
  type HostMethod,
  type HostReply,
  type Json,
  RENDERER_CHECKPOINT_FORMAT,
} from "../host.ts";
import { line, lines, type RendererResult } from "./wire.ts";

type Pending = { resolve(result: Json): void; reject(error: HostError): void };

interface Transport {
  send(message: HostCall): void | Promise<void>;
  receive(): Promise<IteratorResult<unknown>>;
  abort?(error: HostError): void;
}

function decodeReply(value: unknown): HostReply {
  const reply = value as HostReply;
  if (
    typeof reply !== "object" || reply === null || !Number.isSafeInteger(reply.id) ||
    Object.hasOwn(reply, "error") === Object.hasOwn(reply, "result") ||
    ("error" in reply && (typeof reply.error?.code !== "string" || typeof reply.error.message !== "string"))
  ) throw new Error("Invalid host reply");
  return reply;
}

function connectTransport(transport: Transport, receiveWhenIdle: boolean) {
  const pending = new Map<number, Pending>();
  const closed = Promise.withResolvers<void>();
  let nextId = 1;
  let ended: HostError | undefined;
  let disconnected = false;
  let receiving = false;

  function checkOpen(): void {
    if (ended) throw ended;
  }

  function end(error: HostError): void {
    if (ended) return;
    ended = error;
    for (const call of pending.values()) call.reject(error);
    pending.clear();
  }

  function disconnect(error: HostError): void {
    end(error);
    if (disconnected) return;
    disconnected = true;
    transport.abort?.(error);
    closed.resolve();
  }

  async function receive(): Promise<void> {
    receiving = true;
    try {
      while (!disconnected && (receiveWhenIdle || pending.size > 0)) {
        const message = await transport.receive();
        if (message.done) {
          if (ended) closed.resolve();
          else disconnect(new HostError("unavailable", "Host channel closed"));
          return;
        }
        const reply = decodeReply(message.value);
        if (ended) continue;
        const call = pending.get(reply.id);
        if (!call) throw new Error(`Unexpected host reply id: ${reply.id}`);
        pending.delete(reply.id);
        if ("error" in reply) call.reject(new HostError(reply.error.code, reply.error.message));
        else call.resolve(reply.result);
      }
    } catch (error) {
      disconnect(new HostError("protocol", String(error)));
    } finally {
      receiving = false;
    }
  }

  if (receiveWhenIdle) void receive();

  function writeFailed(): void {
    disconnect(new HostError("unavailable", "Host channel write failed"));
  }

  type Result<M extends HostMethod> = Awaited<ReturnType<Host[M]>>;

  function method<M extends HostMethod>(name: M) {
    return async (params: Parameters<Host[M]>[0]): Promise<Result<M>> => {
      checkOpen();
      const id = nextId++;
      const reply = Promise.withResolvers<Json>();
      pending.set(id, reply);
      try {
        // A method and its parameters stay paired at the typed call site.
        void Promise.resolve(transport.send({ id, method: name, params } as HostCall)).catch(writeFailed);
      } catch (error) {
        if (error instanceof HostError && error.code === "invalid") {
          pending.delete(id);
          reply.reject(error);
        } else writeFailed();
      }
      if (!receiving && !disconnected) void receive();
      return await reply.promise as Result<M>;
    };
  }

  const snapshot = method("snapshot");
  const close = method("close");
  const host: Host = {
    hello: method("hello"),
    append: method("append"),
    fold: method("fold"),
    async snapshot(req) {
      const { state } = req;
      if (
        state !== null && typeof state === "object" && !Array.isArray(state) &&
        state.format === RENDERER_CHECKPOINT_FORMAT
      ) {
        await snapshot({ ...req, state: { format: RENDERER_CHECKPOINT_FORMAT } });
      } else await snapshot(req);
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
  return { host, closed: closed.promise, checkOpen, end, writeFailed };
}

/** The native renderer sends request objects and receives null at EOF. */
export interface HostObjectChannel {
  send(message: HostCall): void | Promise<void>;
  receive(): Promise<unknown>;
}

/** Connects over native object ops. Each pending call keeps the receive loop running. */
export function connectHostObjects(channel: HostObjectChannel): Host & { closed: Promise<void> } {
  const { host, closed } = connectTransport({
    send(message) {
      // The native op reports a generic write error. Apply the same classified
      // frame check as stdio before submitting the object.
      line(message);
      return channel.send(message);
    },
    async receive() {
      const value = await channel.receive();
      return value === null ? { done: true, value: undefined } : { done: false, value };
    },
  }, false);
  return { ...host, closed };
}

/** Connects over stdio, watching for EOF even while the renderer has no pending calls. */
export function connectHost(
  readable: ReadableStream<Uint8Array>,
  writable: WritableStream<Uint8Array>,
): Host & { closed: Promise<void>; finish(result: RendererResult): Promise<void> } {
  const writer = writable.getWriter();
  const stopReading = new AbortController();
  const incoming = lines(readable, stopReading.signal);
  const client = connectTransport({
    send: (message) => writer.write(line(message)),
    async receive() {
      const next = await incoming.next();
      return next.done ? next : { done: false, value: JSON.parse(next.value) };
    },
    abort(error) {
      stopReading.abort();
      void incoming.return(undefined).catch(() => {});
      void writer.abort(error).catch(() => {}).finally(() => writer.releaseLock());
    },
  }, true);
  void writer.closed.catch(client.writeFailed);

  return {
    ...client.host,
    closed: client.closed,
    async finish(result) {
      client.checkOpen();
      const message = line({ settled: result });
      client.end(new HostError("unavailable", "Renderer finished"));
      try {
        await writer.write(message);
        await writer.close();
        await client.closed;
      } finally {
        writer.releaseLock();
      }
    },
  };
}
