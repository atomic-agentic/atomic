import { assert, assertEquals } from "@std/assert";
import { setTimeout as delay } from "node:timers/promises";
import { createElement } from "react";
import type { AppendEntry, EntryKind, FoldResult } from "../src/host.ts";
import { encodeKey } from "../src/keys.ts";
import { openRoot } from "../src/renderer/root.ts";
import { stateKey } from "../src/renderer/runtime.ts";
import { CrashWork, expectedOutput, type Observation, observations } from "./agents/crash_work.tsx";
import { settledOutput, spike, startWorker, tempDb, type TestDb, type Worker } from "./harness.ts";
import type { WorkerArgs } from "./renderer_worker.ts";

const agent = new URL("./agents/crash_work.tsx", import.meta.url).href + "#CrashWork";
const ttlMs = 500;
const journal = "crashes";

const callbackSources = [
  { key: "single/$settle", kind: "settle", name: "scope" },
  { key: "series/load/$settle", kind: "settle", name: "child" },
  { key: "series/$settle", kind: "settle", name: "sequence" },
  { key: "batch/work/$settle", kind: "settle", name: "work" },
  { key: "batch/broken/$error", kind: "error", name: "error" },
  { key: "batch/tail/$settle", kind: "settle", name: "tail" },
  { key: "$advance#start", kind: "read", name: "advance" },
  { key: "finish/$settle", kind: "settle", name: "total" },
] as const;

function setting(variable: string, fallback: number, min: number, max: number): number {
  if (Deno.permissions.querySync({ name: "env", variable }).state !== "granted") return fallback;
  const raw = Deno.env.get(variable);
  if (raw === undefined) return fallback;
  const value = Number(raw);
  assert(
    raw.trim() !== "" && Number.isInteger(value) && value >= min && value <= max,
    `Invalid ${variable}: ${raw}`,
  );
  return value;
}

function random(seed: number): () => number {
  return () => {
    seed = (Math.imul(seed, 1_664_525) + 1_013_904_223) >>> 0;
    return seed / 2 ** 32;
  };
}

function entry(fold: FoldResult, key: string, kind: EntryKind) {
  const matches = fold.entries.filter((item) => item.kind === kind && encodeKey(item.key) === key);
  assertEquals(matches.length, 1, `expected one ${kind} at ${key}`);
  return matches[0];
}

function checkJournal(fold: FoldResult, output: typeof expectedOutput): void {
  assertEquals(entry(fold, `${journal}/$settle`, "settle").payload, { status: "done", output });
  const reads = fold.entries.filter((entry) => entry.kind === "read");
  const work = ["single", "series/load", "series/derive", "batch/work", "batch/tail"];
  const keys = [
    ...work.flatMap((path) => [`${path}/double`, `${path}/increment`]),
    "batch/broken/double",
    "finish/total",
    "$advance#start",
  ];
  assertEquals(
    reads.map((entry) => encodeKey(entry.key)).sort(),
    keys.map((key) => `${journal}/${key}`).sort(),
  );
  let previousEpoch = 0;
  for (const { seq, epoch } of fold.entries) {
    assert(
      epoch >= previousEpoch && epoch <= fold.epoch,
      `unexpected epoch ${epoch} after ${previousEpoch} at ${seq}`,
    );
    previousEpoch = epoch;
  }

  const deliveries = fold.entries.filter((entry) => entry.kind === "delivery");
  assertEquals(deliveries.length, callbackSources.length);
  for (const { key, kind, name } of callbackSources) {
    const source = entry(fold, `${journal}/${key}`, kind);
    const delivered = entry(fold, `${journal}/${key}`, "delivery");
    assertEquals(delivered.answers, source.seq, key);
    assert(delivered.seq > source.seq, `delivery preceded its source at ${key}`);
    assertEquals<unknown>(delivered.payload, {
      sets: [{ key: stateKey([{ name: journal }], name), value: output[name] }],
    });
  }
  assertEquals(
    fold.entries.filter((item) => item.kind === "state"),
    [],
    "state changes belong in deliveries",
  );
}

interface Attempt {
  worker: Worker;
  status: Deno.CommandStatus;
  log: Observation[];
}

async function runAttempt(
  db: TestDb,
  args: Omit<WorkerArgs, "db" | "agent">,
  killAfterMs?: number,
): Promise<Attempt> {
  const auditPath = `${db.dir}/${args.worker}.ndjson`;
  await Deno.writeTextFile(auditPath, "");
  const worker = startWorker({ ...args, db: db.path, agent, props: { ...args.props, auditPath } });
  const clock = new AbortController();
  try {
    const wait = killAfterMs === undefined ? worker.exit : Promise.race([
      worker.exit,
      worker.next((event) => event.event === "rendered", 15_000).then(async () => {
        await delay(killAfterMs, undefined, { signal: clock.signal });
        return await worker.kill();
      }, () => worker.exit),
    ]);
    const status = await Promise.race([
      wait,
      delay(15_000, undefined, { signal: clock.signal }).then(() => {
        throw new Error(`${worker.name} exceeded the attempt deadline`);
      }),
    ]);
    return { worker, status, log: await observations(auditPath, !status.success) };
  } finally {
    clock.abort();
    await worker.kill();
  }
}

async function assertCompleted({ worker, status, log }: Attempt): Promise<void> {
  assert(status.success, `${worker.name} exited ${JSON.stringify(status)}: ${await worker.stderr()}`);
  assertEquals(settledOutput(worker), expectedOutput);
  assertEquals(worker.events.at(-1), { event: "closed", status: "done" });
  assertEquals(worker.events.filter(({ event }) => event === "issue"), []);
  assertEquals(log.filter(({ kind }) => kind === "view").at(-1), { kind: "view", output: expectedOutput });
}

function measureInterruptedComputes(fold: FoldResult, attempts: Attempt[]): number {
  const recorded = new Set<string>();
  let interruptedKills = 0;
  for (const { worker, status, log } of attempts) {
    const held = worker.events.find((event) => event.event === "held");
    const computed = log.filter((observation) => observation.kind === "compute");
    const keys = new Set<string>();
    let interrupted = false;
    for (const { key, value } of computed) {
      assert(held, `${worker.name} computed ${key} without a claim`);
      assert(!keys.has(key), `${worker.name} recomputed ${key} in one epoch`);
      keys.add(key);
      const read = entry(fold, key, "read");
      assertEquals(read.payload, { value }, key);
      assert(
        held.head < read.seq && held.epoch <= read.epoch,
        `${worker.name} recomputed recorded read ${key}`,
      );
      if (held.epoch === read.epoch) recorded.add(key);
      else {
        assert(!status.success, `${worker.name} lost an unrecorded computation of ${key} without a crash`);
        interrupted = true;
      }
    }
    if (interrupted && status.signal === "SIGKILL") interruptedKills++;
  }
  assertEquals(
    [...recorded].sort(),
    fold.entries.filter(({ kind }) => kind === "read").map(({ key }) => encodeKey(key))
      .filter((key) => key !== `${journal}/$advance#start`).sort(),
    "each step append must have a matching computation in that epoch",
  );
  return interruptedKills;
}

async function checkReplay(db: TestDb, fold: FoldResult, finished: Attempt): Promise<void> {
  const appends: AppendEntry[][] = [];
  const errors: unknown[] = [];
  const root = await openRoot(
    {
      ...db.host,
      append(request) {
        appends.push(request.entries);
        return db.host.append(request);
      },
    },
    journal,
    fold.epoch,
    { onUncaughtError: (error) => errors.push(error) },
  );
  try {
    let rendered: string | undefined;
    root.render(createElement(CrashWork, {
      observe() {
        const prompt = root.container.children.find((child) => child.kind === "prompt");
        if (prompt) {
          rendered = prompt.children.flatMap((child) => child.kind === "text" ? [child.text] : []).join("");
        }
      },
    }));
    const deadline = performance.now() + 3_000;
    while (rendered === undefined && errors.length === 0 && performance.now() < deadline) await delay(5);
    await root.idle();
    assert(
      rendered !== undefined,
      `replay did not render the final prompt: ${errors.map(String).join(", ")}`,
    );
    const view = finished.log.filter(({ kind }) => kind === "view").at(-1);
    assert(view?.kind === "view", "the final worker did not observe the rendered output");
    assertEquals(JSON.parse(rendered), view.output);
    assertEquals(appends, [], "replaying the final tree must make zero append calls");
    assertEquals(errors, []);
    assertEquals(root.issues, []);
    assertEquals(await db.host.fold({ journal }), fold);
  } finally {
    root.unmount();
    await root.idle();
  }
}

spike(1, "random SIGKILLs preserve the journal and reproduce the final tree on replay", async () => {
  const target = setting("ATOMAL_KILLS", 100, 1, Number.MAX_SAFE_INTEGER);
  const seed = setting("ATOMAL_KILL_SEED", 0x6b696c6c, 0, 0xffffffff);
  const next = random(seed);
  const started = performance.now();
  const db = await tempDb();
  let kills = 0;
  let unavailable = 0;
  let interruptedKills: number | undefined;
  console.log(`seed=${seed} targetKills=${target}`);
  try {
    await db.host.createBead({ journal: "baseline", effects: {} });
    await db.host.createBead({ journal, effects: {} });
    const attempts: Attempt[] = [];

    async function recover(attemptJournal: string, killAfterMs?: number): Promise<Attempt> {
      for (let retry = 0; retry < 5; retry++) {
        const attempt = await runAttempt(db, {
          journal: attemptJournal,
          worker: `${attemptJournal}-${attempts.length + 1}`,
          ttlMs,
          // The last computation stays in flight until the kill campaign ends.
          props: killAfterMs === undefined ? {} : { readDelayMs: 115, finishDelayMs: 5_000 },
        }, killAfterMs);
        attempts.push(attempt);
        const { worker, status } = attempt;
        const stderr = await worker.stderr();
        const lost = worker.events.find(({ event }) => event === "lost");
        if (
          !status.success && /database is locked/.test(lost?.event === "lost" ? lost.reason + stderr : stderr)
        ) {
          unavailable++;
          if (status.signal !== "SIGKILL") continue;
        }
        return attempt;
      }
      throw new Error(`five consecutive SQLite lock failures on ${attemptJournal}`);
    }

    const baseline = await recover("baseline");
    await assertCompleted(baseline);
    const stressStart = attempts.length;
    while (kills < target) {
      // Most workers are cut off before a read append. A longer draw lets some reads complete.
      const waitMs = next() < 0.15 ? 145 + Math.floor(next() * 30) : 20 + Math.floor(next() * 85);
      const { status, worker } = await recover(journal, waitMs);
      assertEquals(status.signal, "SIGKILL", `${worker.name}: ${await worker.stderr()}`);
      kills++;
    }

    const finished = await recover(journal);
    await assertCompleted(finished);
    assertEquals(settledOutput(finished.worker), settledOutput(baseline.worker));
    const fold = await db.host.fold({ journal });
    checkJournal(fold, expectedOutput);
    interruptedKills = measureInterruptedComputes(fold, attempts.slice(stressStart));
    assert(fold.epoch > 1, "expected the final worker to have reclaimed the journal");
    await checkReplay(db, fold, finished);
  } finally {
    console.log(
      `seed=${seed} kills=${kills} computeBeforeAppendKills=${interruptedKills ?? "unmeasured"} ` +
        `databaseLockedWorkers=${unavailable} wallMs=${(performance.now() - started).toFixed(0)}`,
    );
    await db.close();
  }
});

spike(1, "SIGKILL between a child settlement and its callback changes state once on reclaim", async () => {
  const db = await tempDb();
  const key = `${journal}/series/load/$settle`;
  const kill = { when: "after", kind: "settle", keyPrefix: key } as const;
  try {
    await db.host.createBead({ journal, effects: {} });
    const first = await runAttempt(db, { journal, worker: "first", ttlMs, kill });
    assertEquals(first.status.signal, "SIGKILL", await first.worker.stderr());
    assertEquals(first.worker.events.at(-1), { event: "killing", at: kill });
    const before = await db.host.fold({ journal });
    const source = entry(before, key, "settle");
    assertEquals(source.payload, { status: "done", output: expectedOutput.child });
    assertEquals(before.entries.filter((item) => item.answers === source.seq), []);
    assertEquals(first.log.filter((item) => item.kind === "callback" && item.name === "child"), []);

    const recovered = await runAttempt(db, { journal, worker: "recovered", ttlMs });
    await assertCompleted(recovered);
    assertEquals(recovered.log.filter((item) => item.kind === "callback" && item.name === "child").length, 1);
    const after = await db.host.fold({ journal });
    checkJournal(after, expectedOutput);
    const delivered = entry(after, key, "delivery");
    assert(delivered.epoch > source.epoch, "reclaim must record the delivery in a newer epoch");
  } finally {
    await db.close();
  }
});

spike(1, "SIGKILL after an effect intent row", async () => {}, {
  blocked: "requires the reference host effect ledger and a host-side failpoint after intent",
});
spike(1, "SIGKILL after an effect send and before its outcome", async () => {}, {
  blocked: "requires the reference host effect ledger and a host-side failpoint after send",
});
spike(1, "no effect is delivered twice across crashes", async () => {}, {
  blocked: "requires the reference host effect ledger and a sink that counts effect deliveries",
});
