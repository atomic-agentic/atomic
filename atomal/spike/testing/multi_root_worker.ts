// The spike's process for cases that need more than one root on the same host connection.
import { assert, assertEquals } from "@std/assert";
import { createElement } from "react";
import type { Host, Json } from "../../src/host.ts";
import { openReferenceHost } from "../../src/refhost/sqlite_host.ts";
import { type AtomalRoot, openRoot } from "../../src/renderer/root.ts";
import { Scope } from "../../src/renderer/scope.tsx";
import { Progress, Waiting } from "../agents/live_liveness.tsx";
import { RecoveryAgent, TURNS } from "../agents/live_recovery.tsx";

type WorkerArgs =
  | { mode: "beads"; db: string }
  | { mode: "recovery"; db: string; limitMs: number };

export async function runMultiRootWorker(args: WorkerArgs, timeoutMs: number): Promise<void> {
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
    signal: AbortSignal.timeout(timeoutMs),
    stdout: "piped",
    stderr: "piped",
  }).output();
  const decoder = new TextDecoder();
  const stdout = decoder.decode(output.stdout).trimEnd();
  if (stdout) console.log(stdout);
  assert(
    output.success,
    `Renderer worker exited (${output.signal ?? output.code})\n${decoder.decode(output.stderr)}`,
  );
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
      // Keep a suffix so the fold must combine both sources. The host accepts opaque JSON
      // state, so preserve the complete prefix, including its recorded reads and deliveries.
      const prefix: Json = JSON.parse(JSON.stringify(entries.filter((entry) => entry.seq <= upTo)));
      await host.snapshot({ journal, epoch, upTo, state: { entries: prefix } });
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
      args.mode === "beads" ? renderBeads(host, open) : recoverHistory(host, open, args.limitMs),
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
