// Shared harness for the spike tests: naming, blocked tests, a temporary database, and renderer
// worker processes that a test can kill.
//
// A spike test that cannot pass yet, because something it needs does not exist (the Rust host, a
// real Codex turn, a host module the reference host does not serve yet), is registered with
// `blocked`: it is ignored, and the reason is part of its name, so every test run prints it.
// It is never made to pass by testing something weaker.

import { assert } from "@std/assert";
import { DatabaseSync } from "node:sqlite";
import type { Json } from "../src/host.ts";
import { openReferenceHost, type ReferenceHost } from "../src/refhost/sqlite_host.ts";
import type { WorkerArgs, WorkerEvent } from "./renderer_worker.ts";

export interface SpikeOptions {
  /** Why this test cannot pass yet. The test is ignored and the reason printed in its name. */
  blocked?: string;
  /** Run only this test file's `only` tests. */
  only?: boolean;
}

/** Registers spike test `n` (1 to 10) or one part of it. */
export function spike(n: number, title: string, fn: () => Promise<void>, opts: SpikeOptions = {}): void {
  assert(Number.isInteger(n) && n >= 1 && n <= 10, `spike test number ${n}`);
  const label = `spike ${String(n).padStart(2, "0")}: ${title}`;
  if (opts.blocked !== undefined) {
    Deno.test({ name: `${label} [blocked: ${opts.blocked}]`, ignore: true, fn });
    return;
  }
  // Worker processes and their pipes outlive single awaits; each test cleans up its own.
  Deno.test({ name: label, fn, only: opts.only, sanitizeOps: false, sanitizeResources: false });
}

// ---------------------------------------------------------------------------------------------------
// A database for one test

export interface TestDb {
  dir: string;
  path: string;
  /** A reference host on the file, in this process. Closed by `close()`. */
  host: ReferenceHost;
  /** Raw SQL access for assertions. Closed by `close()`. */
  sql: DatabaseSync;
  close(): Promise<void>;
}

export async function tempDb(): Promise<TestDb> {
  const dir = await Deno.makeTempDir({ prefix: "atomal-spike-" });
  const path = `${dir}/host.sqlite`;
  const host = openReferenceHost({ path });
  const sql = new DatabaseSync(path);
  return {
    dir,
    path,
    host,
    sql,
    async close() {
      sql.close();
      host.closeDatabase();
      await Deno.remove(dir, { recursive: true });
    },
  };
}

// ---------------------------------------------------------------------------------------------------
// Renderer workers

const WORKER = new URL("./renderer_worker.ts", import.meta.url).pathname;
const CONFIG = new URL("../deno.json", import.meta.url).pathname;

export interface Worker {
  name: string;
  /** Every event so far, in order. */
  readonly events: WorkerEvent[];
  /** Resolves with the first event matching `match`, now or later. Rejects if the process exits first. */
  next(match: (event: WorkerEvent) => boolean, timeoutMs?: number): Promise<WorkerEvent>;
  /** SIGKILL. Resolves once the process has exited. */
  kill(): Promise<Deno.CommandStatus>;
  /** SIGSTOP and SIGCONT, for a holder paused while its lease runs out. */
  pause(): void;
  resume(): void;
  exit: Promise<Deno.CommandStatus>;
  /** The worker's stderr, once it has exited. */
  stderr(): Promise<string>;
}

/** Starts a renderer worker process. `agent` is `new URL("./agents/x.tsx", import.meta.url).href + "#X"`. */
export function startWorker(args: WorkerArgs): Worker {
  const child = new Deno.Command(Deno.execPath(), {
    args: [
      "run",
      "--cached-only",
      `--config=${CONFIG}`,
      "--allow-env=NODE_ENV",
      "--allow-read",
      "--allow-write",
      WORKER,
      JSON.stringify(args),
    ],
    stdin: "null",
    stdout: "piped",
    stderr: "piped",
    env: { NODE_ENV: "production" },
  }).spawn();
  const events: WorkerEvent[] = [];
  const waiters: { match: (e: WorkerEvent) => boolean; resolve: (e: WorkerEvent) => void }[] = [];
  let exited = false;
  const failures: ((error: Error) => void)[] = [];
  const reading = (async () => {
    let buffer = "";
    for await (const chunk of child.stdout.pipeThrough(new TextDecoderStream())) {
      buffer += chunk;
      let newline: number;
      while ((newline = buffer.indexOf("\n")) >= 0) {
        const line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        if (line.trim() === "") continue;
        const event = JSON.parse(line) as WorkerEvent;
        events.push(event);
        for (const waiter of [...waiters]) {
          if (waiter.match(event)) {
            waiters.splice(waiters.indexOf(waiter), 1);
            waiter.resolve(event);
          }
        }
      }
    }
  })();
  const stderrText = new Response(child.stderr).text();
  const exit = child.status.then(async (status) => {
    await reading.catch(() => {});
    exited = true;
    for (const fail of failures) fail(new Error(`${args.worker} exited (${status.code}) first`));
    return status;
  });
  return {
    name: args.worker,
    events,
    next(match, timeoutMs = 10_000) {
      const found = events.find(match);
      if (found) return Promise.resolve(found);
      if (exited) return Promise.reject(new Error(`${args.worker} already exited`));
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(`${args.worker}: timed out`)), timeoutMs);
        waiters.push({
          match,
          resolve: (e) => {
            clearTimeout(timer);
            resolve(e);
          },
        });
        failures.push((error) => {
          clearTimeout(timer);
          reject(error);
        });
      });
    },
    async kill() {
      try {
        child.kill("SIGKILL");
      } catch (error) {
        if (!(error instanceof TypeError)) throw error; // Already exited.
      }
      return await exit;
    },
    pause: () => child.kill("SIGSTOP"),
    resume: () => child.kill("SIGCONT"),
    exit,
    stderr: () => stderrText,
  };
}

/** A worker's settled output, from its `settled` event. */
export function settledOutput(worker: Worker): Json | undefined {
  const event = worker.events.find((e) => e.event === "settled");
  return event?.event === "settled" ? event.output : undefined;
}
