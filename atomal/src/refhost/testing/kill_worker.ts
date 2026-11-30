import { dirname } from "node:path";
import type { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { type Epoch, HostError } from "../../host.ts";
import { defaultModules, openReferenceHost, WriteBusyError } from "../sqlite_host.ts";
import { type Computation, makePlan, runAgent } from "./scripted_agent.ts";

export const computationLog = (dir: string, worker: string) => `${dir}/${worker}.computations`;
export const loadReady = (dir: string, worker: string) => `${dir}/${worker}.ready`;
export const loadResult = (dir: string, worker: string) => `${dir}/${worker}.result`;
export const loadStart = (dir: string) => `${dir}/start`;

function logComputation(file: Deno.FsFile, computation: Computation): void {
  const line = new TextEncoder().encode(`${JSON.stringify(computation)}\n`);
  let written = 0;
  while (written < line.length) {
    const bytes = file.writeSync(line.subarray(written));
    if (bytes === 0) throw new Error("Computation log stopped accepting bytes");
    written += bytes;
  }
  file.syncSync();
}

async function drain(path: string, worker: string, journals: string[], ttlMs: number) {
  using audit = Deno.openSync(computationLog(dirname(path), worker), { write: true, append: true });
  const host = openReferenceHost({ path });
  const open = new Set(journals);
  try {
    while (open.size > 0) {
      let nextExpiry = Infinity;
      for (const journal of open) {
        try {
          const claim = await host.claim({ journal, worker, ttlMs });
          if (claim.status === "busy") {
            nextExpiry = Math.min(nextExpiry, claim.leaseUntil);
            continue;
          }
          if (claim.status === "held") {
            await runAgent(host, journal, claim.epoch, makePlan(journal), {
              ttlMs,
              onCompute: (computation) => logComputation(audit, computation),
            });
          }
          open.delete(journal);
        } catch (error) {
          if (!(error instanceof HostError && error.code === "stale-epoch")) throw error;
          // Another holder took over. Recheck this journal on the next pass.
        }
      }
      if (open.size > 0) await delay(Math.max(10, Math.min(ttlMs, nextExpiry - Date.now())));
    }
  } finally {
    host.closeDatabase();
  }
}

export async function fileExists(path: string): Promise<boolean> {
  try {
    await Deno.stat(path);
    return true;
  } catch (error) {
    if (error instanceof Deno.errors.NotFound) return false;
    throw error;
  }
}

interface WriteTiming {
  lockWaitMs: number;
  transactionMs: number;
  commitMs: number;
}

export interface LoadResult {
  appends: { elapsedMs: number; timing?: WriteTiming }[];
  retries: number;
}

function observeWriteTiming(db: DatabaseSync): () => WriteTiming {
  const exec = db.exec.bind(db);
  let lockStarted: number | undefined;
  let lockAcquired: number | undefined;
  let timing: WriteTiming | undefined;
  // Wrap the worker's connection so the host uses its usual polling, SQL and post-commit pause.
  db.exec = (sql) => {
    if (sql === "BEGIN IMMEDIATE") {
      lockStarted ??= performance.now();
      exec(sql);
      lockAcquired = performance.now();
    } else if (sql === "COMMIT" && lockStarted !== undefined && lockAcquired !== undefined) {
      const commitStarted = performance.now();
      exec(sql);
      const committed = performance.now();
      timing = {
        lockWaitMs: lockAcquired - lockStarted,
        transactionMs: committed - lockAcquired,
        commitMs: committed - commitStarted,
      };
    } else {
      exec(sql);
    }
  };
  return () => {
    if (timing === undefined) throw new Error("Missing BEGIN IMMEDIATE or COMMIT timing for append");
    const measured = timing;
    lockStarted = undefined;
    lockAcquired = undefined;
    timing = undefined;
    return measured;
  };
}

async function load(
  path: string,
  worker: string,
  journal: string,
  count: number,
  mode: "default" | "full" | "full-timed",
  sharedEpoch?: Epoch,
) {
  const dir = dirname(path);
  let timingDb: DatabaseSync | undefined;
  const modules = mode === "full-timed"
    ? [...defaultModules, {
      name: "load-timing",
      open({ db }) {
        timingDb = db;
        return { methods: {} };
      },
    }] satisfies typeof defaultModules
    : defaultModules;
  const host = openReferenceHost({ path, synchronous: mode === "default" ? undefined : "full" }, modules);
  try {
    let epoch = sharedEpoch;
    if (epoch === undefined) {
      const claim = await host.claim({ journal, worker, ttlMs: 60_000 });
      if (claim.status !== "held") throw new Error(`${worker} could not claim ${journal}: ${claim.status}`);
      epoch = claim.epoch;
    }
    await Deno.writeTextFile(loadReady(dir, worker), "");
    while (!await fileExists(loadStart(dir))) await delay(2);

    const takeTiming = timingDb && observeWriteTiming(timingDb);
    const result: LoadResult = { appends: [], retries: 0 };
    for (let index = 0; index < count; index++) {
      const start = performance.now();
      for (let attempt = 0;; attempt++) {
        try {
          await host.append({
            journal,
            epoch,
            entries: [{
              key: [{ name: journal }, { name: worker, id: String(index) }],
              kind: "state",
              payload: { value: index },
            }],
          });
          break;
        } catch (error) {
          if (!(error instanceof WriteBusyError) || attempt === 19) throw error;
          result.retries++;
          await delay(3);
        }
      }
      const elapsedMs = performance.now() - start;
      result.appends.push({ elapsedMs, timing: takeTiming?.() });
    }
    await Deno.writeTextFile(loadResult(dir, worker), JSON.stringify(result));
  } finally {
    host.closeDatabase();
  }
}

export interface Child {
  name: string;
  process: Deno.ChildProcess;
  exit: Promise<Deno.CommandStatus>;
  status?: Deno.CommandStatus;
}

export function kill(child: Child): void {
  if (child.status) return;
  try {
    child.process.kill("SIGKILL");
  } catch (error) {
    // An exit can race with signaling. The caller still reaps and checks the exit status.
    if (!(error instanceof Deno.errors.NotFound)) throw error;
  }
}

interface Fixture {
  dir: string;
  path: string;
  signal: AbortSignal;
  spawn(name: string, args: string[]): Child;
}

export async function waitForExit(children: Child[], signal: AbortSignal): Promise<Deno.CommandStatus[]> {
  signal.throwIfAborted();
  const { promise, reject } = Promise.withResolvers<never>();
  const onAbort = () => reject(signal.reason);
  signal.addEventListener("abort", onAbort, { once: true });
  try {
    return await Promise.race([Promise.all(children.map(({ exit }) => exit)), promise]);
  } finally {
    signal.removeEventListener("abort", onAbort);
  }
}

export async function withWorkers(
  prefix: string,
  timeoutMs: number,
  run: (fixture: Fixture) => Promise<void>,
): Promise<void> {
  const tmp = fileURLToPath(new URL("../../../.tmp/", import.meta.url));
  await Deno.mkdir(tmp, { recursive: true });
  const dir = await Deno.makeTempDir({ dir: tmp, prefix });
  const path = `${dir}/journal.db`;
  const children: Child[] = [];
  const controller = new AbortController();
  const timer = setTimeout(
    () => controller.abort(new Error(`${prefix} exceeded ${timeoutMs} ms`)),
    timeoutMs,
  );
  try {
    await run({
      dir,
      path,
      signal: controller.signal,
      spawn(name, args) {
        controller.signal.throwIfAborted();
        const process = new Deno.Command(Deno.execPath(), {
          args: [
            "run",
            "--cached-only",
            "--allow-read",
            "--allow-write",
            fileURLToPath(import.meta.url),
            ...args,
          ],
          stderr: "inherit",
          stdout: "inherit",
        }).spawn();
        const child: Child = { name, process, exit: process.status };
        child.exit = child.exit.then((status) => child.status = status);
        children.push(child);
        return child;
      },
    });
    controller.signal.throwIfAborted();
  } finally {
    clearTimeout(timer);
    try {
      const exits = await Promise.allSettled(children.map(async (child) => {
        kill(child);
        await child.exit;
      }));
      const failures = exits.filter((exit) => exit.status === "rejected");
      if (failures.length) {
        throw new AggregateError(failures.map(({ reason }) => reason), "Worker cleanup failed");
      }
    } finally {
      await Deno.remove(dir, { recursive: true });
    }
  }
}

if (import.meta.main) {
  if (Deno.args[0] === "--load") {
    const [, path, worker, journal, count, mode, sharedEpoch] = Deno.args;
    if (mode !== "default" && mode !== "full" && mode !== "full-timed") {
      throw new Error(`Invalid load sync mode: ${mode}`);
    }
    await load(
      path,
      worker,
      journal,
      Number(count),
      mode,
      sharedEpoch === undefined ? undefined : Number(sharedEpoch),
    );
  } else {
    const [path, worker, journals, ttl] = Deno.args;
    await drain(path, worker, JSON.parse(journals) as string[], Number(ttl));
  }
}
