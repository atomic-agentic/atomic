// One pool worker: renders a worker pool (`useWork` mapped to `<Claim>` children, at most `limit`
// at once) against the SQLite reference host, and exits once no open bead is left in the file.
//
// Run as its own process, so a test can kill or pause it at any point:
//
//   deno run --cached-only --allow-env=NODE_ENV --allow-read --allow-write \
//     spike/pool_worker.ts '<PoolArgs as JSON>'
//
// It reports what it does as one JSON object per line on stdout (see `PoolEvent`), and writes
// nothing else there. Several pool workers may run against one file. The host calls go through a
// layer that retries `unavailable` (SQLite busy) with a bounded backoff, and reports every call the
// host refused with `stale-epoch`.
//
// `startPool` (for tests) spawns one and reads its events.

import { createElement } from "react";
import { DatabaseSync } from "node:sqlite";
import { type Host, HostError, type HostMethod, type Json } from "../src/host.ts";
import { openReferenceHost } from "../src/refhost/sqlite_host.ts";
import { createRoot } from "../src/renderer/root.ts";
import { type ClaimEvent, sqliteWorkSource, WorkProvider } from "../src/renderer/work.ts";
import { WorkerPool } from "./agents/pool_dispatcher.tsx";
import { StepBead } from "./agents/pool_steps.tsx";

export interface PoolArgs {
  /** The SQLite file. */
  db: string;
  worker: string;
  /** At most this many claims at once. */
  limit: number;
  ttlMs: number;
  /** How often `useWork` polls. Default 100 ms. */
  pollMs?: number;
  /** Each bead runs `steps` reads of `stepMs` each (see `agents/pool_steps.tsx`). */
  steps: number;
  stepMs: number;
}

export type PoolEvent =
  | ClaimEvent
  | { event: "started"; worker: string }
  | { event: "computing"; bead: string; step: number; epoch: number }
  | { event: "refused"; method: HostMethod; journal: string; epoch: number; message: string }
  | { event: "issue"; issue: Json }
  | { event: "drained" }
  | { event: "error"; message: string };

function emit(event: PoolEvent): void {
  Deno.stdout.writeSync(new TextEncoder().encode(`${JSON.stringify(event)}\n`));
}

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

const methods = [
  "hello",
  "append",
  "fold",
  "snapshot",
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
] as const satisfies readonly HostMethod[];

const RETRIES = 20;

/**
 * Retries a call the host could not serve because SQLite was busy, with a bounded backoff, and
 * reports each call the host refused with `stale-epoch`.
 */
function guarded(host: Host): Host {
  const out: Record<string, unknown> = {};
  for (const method of methods) {
    const call = host[method] as (req: unknown) => Promise<unknown>;
    out[method] = async (req: { journal?: string; epoch?: number }) => {
      for (let attempt = 0;; attempt++) {
        try {
          return await call(req);
        } catch (error) {
          const busy = error instanceof HostError && error.code === "unavailable" &&
            error.message.startsWith("SQLite");
          if (busy && attempt < RETRIES) {
            await sleep(Math.min(200, 5 * 2 ** attempt));
            continue;
          }
          if (error instanceof HostError && error.code === "stale-epoch") {
            emit({
              event: "refused",
              method,
              journal: req.journal ?? "",
              epoch: req.epoch ?? 0,
              message: error.message,
            });
          }
          throw error;
        }
      }
    };
  }
  return out as unknown as Host;
}

async function main(args: PoolArgs): Promise<number> {
  const reference = openReferenceHost({ path: args.db });
  const host = guarded(reference);
  const source = sqliteWorkSource(args.db);
  const open = new DatabaseSync(args.db, { readOnly: true });
  const remaining = open.prepare("SELECT count(*) AS n FROM journals WHERE status = 'open'");
  let fatal: unknown;
  // The pool keeps no journal of its own: nothing in its tree appends, so its root names none.
  const root = createRoot(host, `pool-${args.worker}`, 0, {
    onUncaughtError: (error) => fatal ??= error,
  });
  try {
    root.render(
      createElement(
        WorkProvider,
        {
          value: {
            worker: args.worker,
            source,
            pollMs: args.pollMs ?? 100,
            onClaim: emit,
            root: {
              watchMs: 50,
              onIssue: (issue) => emit({ event: "issue", issue: issue as unknown as Json }),
            },
          },
        },
        createElement(WorkerPool, {
          limit: args.limit,
          ttlMs: args.ttlMs,
          bead: (id: string) =>
            createElement(StepBead, {
              bead: id,
              steps: args.steps,
              stepMs: args.stepMs,
              report: (computing) => emit({ event: "computing", ...computing }),
            }),
        }),
      ),
    );
    emit({ event: "started", worker: args.worker });
    for (;;) {
      await sleep(50);
      if (fatal !== undefined) {
        emit({ event: "error", message: fatal instanceof Error ? fatal.message : String(fatal) });
        return 1;
      }
      if ((remaining.get() as { n: number }).n === 0) {
        emit({ event: "drained" });
        return 0;
      }
    }
  } finally {
    root.unmount();
    source.close();
    open.close();
    reference.closeDatabase();
  }
}

if (import.meta.main) {
  const code = await main(JSON.parse(Deno.args[0]) as PoolArgs);
  Deno.exit(code);
}

// ---------------------------------------------------------------------------------------------------
// Spawning one, for tests

const SCRIPT = new URL("./pool_worker.ts", import.meta.url).pathname;
const CONFIG = new URL("../deno.json", import.meta.url).pathname;

export interface PoolProcess {
  name: string;
  /** Every event so far, in order. */
  readonly events: PoolEvent[];
  /** Resolves with the first event matching `match`, now or later. Rejects if the process exits first. */
  next(match: (event: PoolEvent) => boolean, timeoutMs?: number): Promise<PoolEvent>;
  /** SIGKILL. Resolves once the process has exited. */
  kill(): Promise<Deno.CommandStatus>;
  pause(): void;
  resume(): void;
  exit: Promise<Deno.CommandStatus>;
  /** The worker's stderr, once it has exited. */
  stderr(): Promise<string>;
}

export function startPool(args: PoolArgs): PoolProcess {
  const child = new Deno.Command(Deno.execPath(), {
    args: [
      "run",
      "--cached-only",
      `--config=${CONFIG}`,
      "--allow-env=NODE_ENV",
      "--allow-read",
      "--allow-write",
      SCRIPT,
      JSON.stringify(args),
    ],
    stdin: "null",
    stdout: "piped",
    stderr: "piped",
    env: { NODE_ENV: "production" },
  }).spawn();
  const events: PoolEvent[] = [];
  const waiters: { match: (e: PoolEvent) => boolean; resolve: (e: PoolEvent) => void }[] = [];
  const failures: ((error: Error) => void)[] = [];
  let exited = false;
  const reading = (async () => {
    let buffer = "";
    for await (const chunk of child.stdout.pipeThrough(new TextDecoderStream())) {
      buffer += chunk;
      let newline: number;
      while ((newline = buffer.indexOf("\n")) >= 0) {
        const line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        if (line.trim() === "") continue;
        const event = JSON.parse(line) as PoolEvent;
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
  const signal = (sig: Deno.Signal) => {
    try {
      child.kill(sig);
    } catch (error) {
      if (!(error instanceof TypeError)) throw error; // Already exited.
    }
  };
  return {
    name: args.worker,
    events,
    next(match, timeoutMs = 15_000) {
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
      signal("SIGKILL");
      return await exit;
    },
    pause: () => signal("SIGSTOP"),
    resume: () => signal("SIGCONT"),
    exit,
    stderr: () => stderrText,
  };
}
