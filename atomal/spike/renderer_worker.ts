// One renderer worker: claims a journal on the SQLite reference host, recovers it (fold, then
// render), renders an agent until the journal's root scope settles, then closes the journal.
//
// Run as its own process so a test can kill it at any point:
//
//   deno run --cached-only --allow-env=NODE_ENV --allow-read --allow-write \
//     spike/renderer_worker.ts '<WorkerArgs as JSON>'
//
// It reports what it does as one JSON object per line on stdout (see `WorkerEvent`), and writes
// nothing else there. The reference host is a library, so the worker also runs the host's due work
// (timers, signal delivery) on a short tick, as the host process would.

import { createElement } from "react";
import {
  type AppendRequest,
  type EntryKind,
  type Host,
  HostError,
  type Json,
  type Key,
} from "../src/host.ts";
import { encodeKey } from "../src/keys.ts";
import { openReferenceHost } from "../src/refhost/sqlite_host.ts";
import { createDeliverer } from "../src/renderer/delivery.ts";
import { openRoot } from "../src/renderer/root.ts";

export interface WorkerArgs {
  /** The SQLite file. */
  db: string;
  journal: string;
  worker: string;
  /** A module URL and an export name: `file:///.../agent.tsx#Agent`. */
  agent: string;
  /** Props for the agent component. */
  props?: Record<string, Json>;
  ttlMs: number;
  /** How often to run the host's due work. Default 20 ms. */
  tickMs?: number;
  /** A named kill point: the worker SIGKILLs itself at the first matching append. */
  kill?: KillPoint;
}

/**
 * Kill the worker just before, or just after, the first append that holds an entry of this kind
 * (and, if given, whose encoded key starts with `keyPrefix`). "Before" means the entry was never
 * recorded; "after" means it was recorded and nothing the worker would do next has happened.
 */
export interface KillPoint {
  when: "before" | "after";
  kind: EntryKind;
  keyPrefix?: string;
}

function withKillPoint(host: Host, point: KillPoint | undefined): Host {
  if (point === undefined) return host;
  const matches = (req: AppendRequest) =>
    req.entries.some((e) =>
      e.kind === point.kind && (point.keyPrefix === undefined || encodeKey(e.key).startsWith(point.keyPrefix))
    );
  const die = () => {
    emit({ event: "killing", at: point });
    Deno.kill(Deno.pid, "SIGKILL");
  };
  return {
    ...host,
    async append(req) {
      if (point.when === "before" && matches(req)) die();
      const result = await host.append(req);
      if (point.when === "after" && matches(req)) die();
      return result;
    },
  };
}

export type WorkerEvent =
  | { event: "busy"; holder: string; leaseUntil: number }
  | { event: "held"; epoch: number; head: number }
  | { event: "rendered" }
  | { event: "issue"; issue: Json }
  | { event: "settled"; seq: number; output: Json }
  | { event: "closed"; status: "done" | "failed" }
  | { event: "lost"; reason: string }
  | { event: "already-closed" }
  | { event: "killing"; at: KillPoint };

function emit(event: WorkerEvent): void {
  Deno.stdout.writeSync(new TextEncoder().encode(`${JSON.stringify(event)}\n`));
}

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function main(args: WorkerArgs): Promise<number> {
  const host = openReferenceHost({ path: args.db });
  const tickMs = args.tickMs ?? 20;
  let stopped = false;
  const ticking = (async () => {
    while (!stopped) {
      try {
        await host.tick();
      } catch (error) {
        if (!(error instanceof HostError && error.code === "unavailable")) throw error;
      }
      await sleep(tickMs);
    }
  })();
  try {
    // Claim: wait out another holder's lease.
    let epoch: number;
    for (;;) {
      const claim = await host.claim({ journal: args.journal, worker: args.worker, ttlMs: args.ttlMs });
      if (claim.status === "closed") {
        emit({ event: "already-closed" });
        return 0;
      }
      if (claim.status === "held") {
        epoch = claim.epoch;
        break;
      }
      emit({ event: "busy", holder: claim.holder, leaseUntil: claim.leaseUntil });
      await sleep(Math.max(10, Math.min(args.ttlMs, claim.leaseUntil - Date.now() + 5)));
    }

    let uncaught: unknown;
    const root = await openRoot(withKillPoint(host, args.kill), args.journal, epoch, {
      deliver: createDeliverer,
      watchMs: 50,
      onIssue: (issue) => emit({ event: "issue", issue: issue as unknown as Json }),
      onUncaughtError: (error) => uncaught ??= error,
    });
    emit({ event: "held", epoch, head: root.store.head });

    const [url, name] = args.agent.split("#");
    const module = await import(url);
    const Agent = module[name ?? "default"];
    if (typeof Agent !== "function") throw new Error(`${args.agent} exports no component`);
    root.render(createElement(Agent, args.props ?? {}));
    emit({ event: "rendered" });

    // Heartbeat until the root settles; a refused heartbeat means another holder took over.
    let lost: string | undefined;
    const beating = (async () => {
      while (!stopped && lost === undefined) {
        await sleep(Math.max(10, Math.floor(args.ttlMs / 3)));
        if (stopped) return;
        try {
          await host.heartbeat({ journal: args.journal, epoch, ttlMs: args.ttlMs });
        } catch (error) {
          lost = error instanceof Error ? error.message : String(error);
        }
      }
    })();

    const rootKey: Key = [{ name: args.journal }, { name: "$settle" }];
    const settled = root.store.waitFor(rootKey, "settle");
    for (;;) {
      const done = await Promise.race([settled, sleep(25).then(() => undefined)]);
      if (lost !== undefined) {
        emit({ event: "lost", reason: lost });
        return 3;
      }
      if (root.store.errors.length > 0) {
        const error = root.store.errors[0];
        if (error instanceof HostError && error.code === "stale-epoch") {
          emit({ event: "lost", reason: error.message });
          return 3;
        }
        throw error;
      }
      if (uncaught !== undefined) {
        await host.close({ journal: args.journal, epoch, status: "failed", result: String(uncaught) });
        emit({ event: "closed", status: "failed" });
        return 1;
      }
      if (done !== undefined) {
        const output = (done.payload as { output: Json }).output;
        emit({ event: "settled", seq: done.seq, output });
        await root.idle();
        await host.close({ journal: args.journal, epoch, status: "done", result: output });
        emit({ event: "closed", status: "done" });
        stopped = true;
        await beating;
        root.unmount();
        await root.idle();
        return 0;
      }
    }
  } finally {
    stopped = true;
    await ticking.catch(() => {});
    host.closeDatabase();
  }
}

if (import.meta.main) {
  const code = await main(JSON.parse(Deno.args[0]) as WorkerArgs);
  Deno.exit(code);
}
