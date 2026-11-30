import { setTimeout as delay } from "node:timers/promises";
import {
  type Host,
  HostError,
  type HostFailure,
  type HostMethod,
  type HostReply,
  type Json,
} from "../host.ts";
import type { ReferenceHost } from "../refhost/sqlite_host.ts";
import { childFlags, denoDir } from "./parent.ts";
import { AGENT_LOADER, line, lines, type RendererArgs, type RendererResult } from "./wire.ts";

const rendererMethods = {
  hello: true,
  append: true,
  fold: true,
  snapshot: true,
  ready: false,
  claim: false,
  heartbeat: false,
  close: false,
  read: true,
  propose: true,
  hold: true,
  ask: true,
  setTimer: true,
  readSignals: true,
  command: true,
  turn: true,
} satisfies Record<HostMethod, boolean>;

type ServeOptions = { lease?: Pick<RendererArgs, "journal" | "epoch" | "worker"> };
type IncomingCall = { id: number; method: string; params?: unknown };

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function failure(error: unknown): HostFailure {
  if (error instanceof HostError) return { code: error.code, message: error.message };
  return { code: "unavailable", message: "Host call failed" };
}

async function answer(
  host: Host,
  call: IncomingCall,
  ready: boolean,
  opts: ServeOptions,
): Promise<HostReply> {
  const { id, method, params } = call;
  try {
    if (!ready && method !== "hello") throw new HostError("protocol", "Renderer must say hello first");
    if (ready && method === "hello") throw new HostError("protocol", "Renderer already said hello");
    if (!Object.hasOwn(rendererMethods, method) || !rendererMethods[method as HostMethod]) {
      throw new HostError("unavailable", `Renderer may not call ${method}`);
    }
    if (!isObject(params)) throw new HostError("invalid", `Expected an object for ${method} parameters`);
    if (method === "command" && (!Number.isSafeInteger(params.epoch) || Object.hasOwn(params, "from"))) {
      throw new HostError("unavailable", "Renderer may not send an operator command");
    }
    const lease = opts.lease;
    if (lease && method === "hello" && params.worker !== lease.worker) {
      throw new HostError("invalid", "Renderer sent the wrong worker in hello");
    }
    if (lease && method !== "hello") {
      if (params.journal !== lease.journal) throw new HostError("invalid", "Renderer used the wrong journal");
      if (method !== "fold" && method !== "read" && params.epoch !== lease.epoch) {
        throw new HostError("stale-epoch", "Renderer used the wrong epoch");
      }
    }
    if (
      method === "fold" && Object.hasOwn(params, "waitMs") &&
      (typeof params.waitMs !== "number" || !Number.isFinite(params.waitMs) || params.waitMs < 0)
    ) throw new HostError("invalid", "Fold waitMs must be a finite nonnegative number");

    // The method name has passed the allowlist. The host owns each method's request semantics.
    const result = await host[method as HostMethod](params as never);
    return { id, result: result === undefined ? null : result as Json };
  } catch (error) {
    return { id, error: failure(error) };
  }
}

/** Serves the renderer's calls over NDJSON, returning its final message if one arrived. */
export async function serveHost(
  host: Host,
  readable: ReadableStream<Uint8Array>,
  writable: WritableStream<Uint8Array>,
  opts: ServeOptions = {},
): Promise<RendererResult | undefined> {
  const writer = writable.getWriter();
  const stop = new AbortController();
  const running = new Set<Promise<void>>();
  let ready = false;
  let result: RendererResult | undefined;
  let writeFailure: unknown;
  let pipeClosed = false;
  void writer.closed.catch(() => {});

  async function send(reply: HostReply) {
    if (pipeClosed || result) return;
    try {
      let bytes: Uint8Array;
      try {
        bytes = line(reply);
      } catch (error) {
        bytes = line({ id: reply.id, error: failure(error) });
      }
      await writer.write(bytes);
    } catch (error) {
      pipeClosed = true;
      // The child may have been killed with a reply in flight. Its stdout still has the last word.
      if (error instanceof Deno.errors.BrokenPipe || error instanceof Deno.errors.BadResource) return;
      writeFailure = error;
      stop.abort();
    }
  }

  try {
    for await (const text of lines(readable, stop.signal)) {
      const message: unknown = JSON.parse(text);
      if (!isObject(message)) throw new HostError("protocol", "Invalid renderer message");
      if (Object.hasOwn(message, "settled")) {
        const settled = message.settled;
        if (
          !ready || Object.hasOwn(message, "method") || !isObject(settled) ||
          (settled.status !== "done" && settled.status !== "failed") || !Object.hasOwn(settled, "output")
        ) throw new HostError("protocol", "Invalid renderer result");
        result = settled as unknown as RendererResult;
        break;
      }
      const { id, method, params } = message;
      if (typeof id !== "number" || !Number.isSafeInteger(id) || typeof method !== "string") {
        throw new HostError("protocol", "Invalid renderer call");
      }
      if (!ready) {
        const reply = await answer(host, { id, method, params }, false, opts);
        ready = method === "hello" && "result" in reply;
        await send(reply);
      } else {
        const task = answer(host, { id, method, params }, true, opts).then(send);
        running.add(task);
        void task.then(() => running.delete(task));
      }
    }
    if (!result) await Promise.all(running);
    if (stop.signal.aborted) throw writeFailure;
    return result;
  } finally {
    pipeClosed = true;
    await writer.close().catch(() => {});
    writer.releaseLock();
    // Finish calls already handed to the host before the caller can dispose of it.
    await Promise.all(running);
  }
}

type StartOptions = Omit<RendererArgs, "epoch"> & { ttlMs: number; tickMs?: number };

export type RendererRun =
  | { status: "closed" }
  | { status: "busy"; holder: string; leaseUntil: number }
  | {
    status: "held";
    epoch: number;
    kill(): void;
    finished: Promise<{ process: Deno.CommandStatus; result?: RendererResult; stderr: string }>;
  };

const ROOT = new URL("../../", import.meta.url);
const CHILD = new URL("./renderer_child.ts", import.meta.url);

/** Claims once and, if held, starts a zero-grant child. The caller owns the reference host. */
export async function startRenderer(host: ReferenceHost, options: StartOptions): Promise<RendererRun> {
  const { ttlMs, tickMs = 20, ...args } = options;
  const { journal, worker } = args;
  if (!Number.isFinite(tickMs) || tickMs <= 0) {
    throw new HostError("invalid", "Tick interval must be positive");
  }
  const url = new URL(args.agentUrl);
  if (url.protocol !== "file:") throw new HostError("invalid", "Renderer agent URL must be a file URL");
  args.agentUrl = url.href;

  // A computed import needs read permission. Putting a literal in the preload adds the agent to
  // the initial module graph and lets the entry evaluate it after hello and console setup.
  const module = JSON.stringify(args.agentUrl);
  const source = `globalThis[${
    JSON.stringify(AGENT_LOADER)
  }] = {url: ${module}, load: () => import(${module})};`;
  const preload = `data:text/javascript,${encodeURIComponent(source)}`;
  const cache = await denoDir();
  const claim = await host.claim({ journal, worker, ttlMs });
  if (claim.status !== "held") return claim;
  const { epoch } = claim;
  const child = new Deno.Command(Deno.execPath(), {
    args: [
      "run",
      ...childFlags("shim"),
      `--preload=${preload}`,
      CHILD.pathname,
      JSON.stringify({ ...args, epoch }),
    ],
    cwd: ROOT.pathname,
    clearEnv: true,
    env: { DENO_DIR: cache, DENO_NO_UPDATE_CHECK: "1", NO_COLOR: "1" },
    stdin: "piped",
    stdout: "piped",
    stderr: "piped",
  }).spawn();

  const lifetime = new AbortController();
  function kill() {
    try {
      child.kill("SIGKILL");
    } catch (error) {
      if (!(error instanceof TypeError)) throw error; // The process has already exited.
    }
  }
  const status = child.status.finally(() => lifetime.abort());
  const stderr = new Response(child.stderr).text();
  const channel = serveHost(host, child.stdout, child.stdin, { lease: { journal, epoch, worker } });

  async function repeat(interval: number, task: () => Promise<unknown>) {
    while (!lifetime.signal.aborted) {
      try {
        await delay(interval, undefined, { signal: lifetime.signal });
      } catch (error) {
        if (lifetime.signal.aborted) return;
        throw error;
      }
      if (!lifetime.signal.aborted) await task();
    }
  }

  const tick = repeat(tickMs, async () => {
    try {
      await host.tick();
    } catch (error) {
      if (!(error instanceof HostError && error.code === "unavailable")) throw error;
    }
  });
  const heartbeat = repeat(
    Math.max(1, Math.floor(ttlMs / 3)),
    () => host.heartbeat({ journal, epoch, ttlMs }),
  );
  const finished = (async () => {
    try {
      const [process, result, diagnostics] = await Promise.all([status, channel, stderr, tick, heartbeat]);
      if (result && process.signal === null && process.code === (result.status === "done" ? 0 : 1)) {
        await host.close({ journal, epoch, status: result.status, result: result.output });
      }
      return { process, result, stderr: diagnostics };
    } catch (error) {
      lifetime.abort();
      kill();
      await Promise.allSettled([status, channel, stderr, tick, heartbeat]);
      throw error;
    }
  })();
  return { status: "held", epoch, finished, kill };
}
