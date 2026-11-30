// The spike's process for custom renderer workloads on the reference host.
import { assert, assertEquals } from "@std/assert";
import { setTimeout as delay } from "node:timers/promises";
import { createElement } from "react";
import type { Host, Json } from "../../src/host.ts";
import { openReferenceHost } from "../../src/refhost/sqlite_host.ts";
import { snapshotState } from "../../src/renderer/journal_store.ts";
import { type AtomalRoot, openRoot } from "../../src/renderer/root.ts";
import { settleKey } from "../../src/renderer/runtime.ts";
import { Scope } from "../../src/renderer/scope.tsx";
import { Progress, Waiting } from "../agents/live_liveness.tsx";
import { LoadAgent } from "../agents/live_load.tsx";
import { RecoveryAgent, TURNS } from "../agents/live_recovery.tsx";

type MultiRootArgs =
  | { mode: "beads"; db: string }
  | { mode: "recovery"; db: string; limitMs: number };

type LoadArgs = {
  mode: "load";
  db: string;
  journal: string;
  count: number;
  ready: string;
  start: string;
  ttlMs: number;
};

interface LoadReport {
  epoch: number;
  latencies: number[];
}

type WorkerArgs = MultiRootArgs | LoadArgs;

async function workerOutput(args: WorkerArgs, signal: AbortSignal): Promise<string> {
  const worker = new URL(import.meta.url).pathname;
  const config = new URL("../../deno.json", import.meta.url).pathname;
  const output = await new Deno.Command(Deno.execPath(), {
    args: [
      "run",
      "--cached-only",
      `--config=${config}`,
      "--allow-env=NODE_ENV",
      "--allow-read",
      "--allow-write",
      worker,
      JSON.stringify(args),
    ],
    env: { NODE_ENV: "production" },
    signal,
    stdout: "piped",
    stderr: "piped",
  }).output();
  const decoder = new TextDecoder();
  const stdout = decoder.decode(output.stdout).trimEnd();
  if (!output.success) {
    if (stdout) console.log(stdout);
    signal.throwIfAborted();
    const name = args.mode === "load" ? args.journal : args.mode;
    throw new Error(
      `Renderer worker ${name} exited (${output.signal ?? output.code})\n${decoder.decode(output.stderr)}`,
    );
  }
  return stdout;
}

export async function runMultiRootWorker(args: MultiRootArgs, timeoutMs: number): Promise<void> {
  const stdout = await workerOutput(args, AbortSignal.timeout(timeoutMs));
  if (stdout) console.log(stdout);
}

export async function runLoadWorker(args: Omit<LoadArgs, "mode">, signal: AbortSignal): Promise<LoadReport> {
  return JSON.parse(await workerOutput({ mode: "load", ...args }, signal)) as LoadReport;
}

export async function barrierReady(path: string): Promise<boolean> {
  try {
    return (await Deno.stat(path)).isFile;
  } catch (error) {
    if (error instanceof Deno.errors.NotFound) return false;
    throw error;
  }
}

type Open = (journal: string, epoch: number, host?: Host, watchMs?: number) => Promise<AtomalRoot>;

async function renderBeads(host: Host, open: Open): Promise<void> {
  const waiting = await host.claim({ journal: "waiting", worker: "both", ttlMs: 60_000 });
  const working = await host.claim({ journal: "working", worker: "both", ttlMs: 60_000 });
  assert(waiting.status === "held" && working.status === "held");

  const armed = Promise.withResolvers<void>();
  const sleeper = await open("waiting", waiting.epoch, {
    ...host,
    async setTimer(req) {
      const timer = await host.setTimer(req);
      armed.resolve();
      return timer;
    },
  }, 50); // The watch calls fold, which ticks the reference host.
  const progress = await open("working", working.epoch);
  sleeper.render(createElement(Waiting));
  await armed.promise;
  progress.render(createElement(Scope, { name: "working" }, createElement(Progress)));
  const entry = await progress.store.waitFor([{ name: "working" }, { name: "$settle" }], "settle");
  assertEquals(entry.payload, { status: "done", output: 3 });
  await progress.idle();
  await host.close({ journal: "working", epoch: working.epoch, status: "done", result: 3 });
  assertEquals(sleeper.store.errors, []);
}

function committedText(root: AtomalRoot): string {
  const [prompt] = root.container.children;
  assert(root.container.children.length === 1 && prompt?.kind === "prompt" && !prompt.hidden);
  const [text] = prompt.children;
  assert(prompt.children.length === 1 && text?.kind === "text" && !text.hidden);
  return text.text;
}

async function renderHistory(root: AtomalRoot, onRead: (turn: number) => void): Promise<void> {
  const commit = Promise.withResolvers<void>();
  root.render(createElement(RecoveryAgent, { onRead, onCommit: commit.resolve }));
  await commit.promise;
}

async function recoverHistory(host: Host, open: Open, limitMs: number): Promise<void> {
  const journal = "history";
  const claim = await host.claim({ journal, worker: "history", ttlMs: 600_000 });
  assert(claim.status === "held");
  const { epoch } = claim;
  const writer = await open(journal, epoch);
  const originalReads: number[] = [];
  await renderHistory(writer, (turn) => originalReads.push(turn));
  const expectedTree = committedText(writer);
  assertEquals(expectedTree, `completed ${TURNS} turns, first result 1`);
  writer.unmount();
  await writer.idle();
  const { entries, head } = await host.fold({ journal });
  const turns = entries.filter((entry) => entry.kind === "read" && entry.key.at(-1)?.name === "turn");
  assertEquals(
    turns.map((entry) => entry.key.at(-1)?.id),
    Array.from({ length: TURNS }, (_, i) => String(i)),
  );
  assertEquals(originalReads, Array.from({ length: TURNS }, (_, i) => i));

  console.log(
    `recovery limit ${limitMs} ms, ${turns.length} step results, ${entries.length} journal entries`,
  );
  for (const mode of ["without snapshot", "with snapshot"]) {
    const upTo = mode === "with snapshot" ? turns[Math.floor(turns.length / 2)].seq : undefined;
    if (upTo !== undefined) {
      // Keep a suffix so the fold must combine both sources.
      const state = snapshotState(writer.store, upTo) as unknown as Json;
      await host.snapshot({ journal, epoch, upTo, state });
    }
    const reads: number[] = [];
    const start = performance.now();
    const recovered = await open(journal, epoch);
    const folded = performance.now();
    await renderHistory(recovered, (turn) => reads.push(turn));
    const rendered = performance.now();
    const total = rendered - start;
    console.log(
      `${mode}: fold ${(folded - start).toFixed(1)} ms, render ${(rendered - folded).toFixed(1)} ms, ` +
        `total ${total.toFixed(1)} ms, margin ${(limitMs - total).toFixed(1)} ms`,
    );
    assert(total <= limitMs, `${mode}: recovery took ${total.toFixed(1)} ms against ${limitMs} ms limit`);
    assertEquals(recovered.store.snapshot?.upTo, upTo);
    assertEquals(committedText(recovered), expectedTree);
    assertEquals(reads, [], `${mode}: recovery re-executed the recorded step callbacks`);
    assertEquals(
      (await host.fold({ journal, after: head })).entries,
      [],
      `${mode}: recovery appended entries`,
    );
    recovered.unmount();
    await recovered.idle();
  }
}

async function renderLoad(host: Host, open: Open, args: LoadArgs): Promise<void> {
  const { journal, count } = args;
  const claim = await host.claim({ journal, worker: journal, ttlMs: args.ttlMs });
  assert(claim.status === "held", `${journal}: expected a held claim, got ${claim.status}`);
  const { epoch } = claim;
  const latencies: number[] = [];
  const root = await open(journal, epoch, {
    ...host,
    async append(req) {
      const start = performance.now();
      const result = await host.append(req);
      const elapsed = performance.now() - start;
      for (const { entry } of result.entries) {
        if (entry.kind === "read" && entry.key.at(-1)?.name === "result") latencies.push(elapsed);
      }
      return result;
    },
  });
  await Deno.writeTextFile(args.ready, "");
  while (!await barrierReady(args.start)) await delay(2);

  root.render(createElement(LoadAgent, { count }));
  const settled = await root.store.waitFor(settleKey([{ name: journal }]), "settle");
  assertEquals(settled.payload, { status: "done", output: count });
  await root.idle();
  await host.close({ journal, epoch, status: "done", result: count });
  console.log(JSON.stringify({ epoch, latencies } satisfies LoadReport));
}

async function main(args: WorkerArgs): Promise<void> {
  const host = openReferenceHost({ path: args.db });
  const roots: AtomalRoot[] = [];
  const failure = Promise.withResolvers<never>();
  const open: Open = async (journal, epoch, rootHost = host, watchMs) => {
    const root = await openRoot(rootHost, journal, epoch, {
      watchMs,
      onUncaughtError: failure.reject,
      onIssue: (issue) => failure.reject(new Error(`${journal}: ${JSON.stringify(issue)}`)),
    });
    roots.push(root);
    return root;
  };
  try {
    await Promise.race([
      failure.promise,
      args.mode === "beads"
        ? renderBeads(host, open)
        : args.mode === "recovery"
        ? recoverHistory(host, open, args.limitMs)
        : renderLoad(host, open, args),
    ]);
  } finally {
    try {
      for (const root of roots.reverse()) {
        root.unmount();
        await root.idle();
      }
    } finally {
      host.closeDatabase();
    }
  }
}

if (import.meta.main) await main(JSON.parse(Deno.args[0]) as WorkerArgs);
