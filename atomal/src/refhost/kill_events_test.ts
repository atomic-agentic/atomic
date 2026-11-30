import { assert, assertEquals } from "@std/assert";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import type { FoldResult, JournalEntry, SignalPayload } from "../host.ts";
import { encodeKey } from "../keys.ts";
import { openReferenceHost } from "./sqlite_host.ts";
import {
  channel,
  channels,
  eventKey,
  eventPlan,
  type EventStep,
  foldEventState,
  longSleep,
  type TimerObservation,
} from "./testing/event_agent.ts";
import { timerLog } from "./testing/event_kill_worker.ts";
import { type Child, kill, waitForExit, withWorkers } from "./testing/kill_worker.ts";

const workerPath = fileURLToPath(new URL("./testing/event_kill_worker.ts", import.meta.url));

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
    seed = (seed + 0x6d2b79f5) >>> 0;
    let bits = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    bits ^= bits + Math.imul(bits ^ (bits >>> 7), 61 | bits);
    return ((bits ^ (bits >>> 14)) >>> 0) / 2 ** 32;
  };
}

function observe(db: DatabaseSync) {
  db.exec(`
    CREATE TABLE timer_schedule_audit (journal TEXT, key TEXT, fire_at REAL);
    CREATE TRIGGER audit_timer_schedule AFTER INSERT ON timers
    BEGIN
      INSERT INTO timer_schedule_audit VALUES (NEW.journal, NEW.key, NEW.fire_at);
    END;
    CREATE TABLE host_epoch_audit (seq INTEGER, epoch INTEGER);
    CREATE TRIGGER audit_host_epoch AFTER INSERT ON entries WHEN NEW.kind IN ('timer', 'signal')
    BEGIN
      INSERT INTO host_epoch_audit SELECT NEW.seq, epoch FROM journals WHERE id = NEW.journal;
    END;
    CREATE TABLE reclaim_audit (journal TEXT, previous_worker TEXT, worker TEXT);
    CREATE TRIGGER audit_reclaim AFTER UPDATE OF epoch ON journals WHEN OLD.holder IS NOT NULL
    BEGIN
      INSERT INTO reclaim_audit VALUES (NEW.id, OLD.holder, NEW.holder);
    END;
  `);
}

async function timerObservations(dir: string, workers: Child[]) {
  const observations = new Map<string, TimerObservation[]>();
  for (const { name, status } of workers) {
    assert(status, `Missing exit status for ${name}`);
    const lines = (await Deno.readTextFile(timerLog(dir, name))).split("\n");
    const tail = lines.pop();
    // A killed process can leave a partial final line.
    if (status.signal !== "SIGKILL") assertEquals(tail, "", `Incomplete timer log for ${name}`);
    for (const line of lines) {
      const observation = JSON.parse(line) as TimerObservation;
      const key = encodeKey(observation.key);
      const previous = observations.get(key);
      if (previous) previous.push(observation);
      else observations.set(key, [observation]);
    }
  }
  return observations;
}

function checkEpochs(db: DatabaseSync, { entries, epoch, journal }: FoldResult) {
  const atInsert = db.prepare("SELECT epoch FROM host_epoch_audit WHERE seq = ?");
  let lastSeq = 0;
  let lastEpoch = 0;
  for (const entry of entries) {
    const label = `${journal} ${entry.kind} at seq ${entry.seq}`;
    assert(entry.seq > lastSeq, `${label} follows seq ${lastSeq}`);
    assert(entry.epoch >= lastEpoch && entry.epoch <= epoch, `${label} has epoch ${entry.epoch}`);
    if (entry.kind === "timer" || entry.kind === "signal") {
      assertEquals(atInsert.all(entry.seq), [{ epoch: entry.epoch }], `Epoch in force for ${label}`);
    }
    lastSeq = entry.seq;
    lastEpoch = entry.epoch;
  }
}

function firstDeadline(db: DatabaseSync, step: EventStep, observations: Map<string, TimerObservation[]>) {
  const key = encodeKey(eventKey(step));
  const scheduled = db.prepare("SELECT fire_at FROM timer_schedule_audit WHERE journal = ? AND key = ?")
    .all(step.journal, key);
  assertEquals(scheduled.length, 1, `Timer schedules for ${key}`);
  const fireAt = scheduled[0].fire_at;
  assert(typeof fireAt === "number" && Number.isFinite(fireAt), `Invalid deadline for ${key}`);

  const attempts = observations.get(key) ?? [];
  const first = attempts.filter(({ status }) => status === "new");
  assert(first.length <= 1, `Repeated new timer for ${key}`);
  for (const attempt of attempts) assertEquals(attempt.fireAt, fireAt, `Deadline returned for ${key}`);
  // If SIGKILL interrupted the first caller before it could log, its committed insert holds the deadline.
  return first[0]?.fireAt ?? fireAt;
}

function checkSignals(entries: JournalEntry[], messages: number[], key: string) {
  let cursor = 0;
  const delivered = entries.flatMap(({ payload }) => {
    const signal = payload as unknown as SignalPayload;
    assertEquals(signal.channel, channel, key);
    assert(signal.cursor > cursor, `Cursor ${signal.cursor} did not advance past ${cursor} for ${key}`);
    assertEquals(signal.cursor, cursor + signal.messages.length, key);
    cursor = signal.cursor;
    return signal.messages;
  });
  assertEquals(delivered, messages, key);
  assertEquals(cursor, messages.length, key);
  return delivered.length;
}

Deno.test("random SIGKILLs preserve reference host timer and signal entries", async () => {
  const seed = setting("ATOMAL_KILL_SEED", 0x6576656e, 0, 0xffffffff);
  const targetKills = setting("ATOMAL_KILLS", 25, 1, Number.MAX_SAFE_INTEGER - 30);
  console.log(`random event kill seed=${seed} targetKills=${targetKills}`);
  const next = random(seed);
  const journals = Array.from({ length: 4 }, (_, index) => `event-${index + 1}`);
  // The four workload journals drain while the independent probe remains open.
  const probe = "waiting-event";
  const ttlMs = 500;
  const messageCount = targetKills + 30;
  const plans = journals.map((journal, index) =>
    [journal, eventPlan(journal, messageCount, index === 0)] as const
  );
  const started = performance.now();
  await withWorkers(
    "random-event-kill-",
    targetKills > 25 ? 120_000 : 30_000,
    async ({ dir, path, signal }) => {
      const host = openReferenceHost({ path, channels });
      const children: Child[] = [];
      try {
        using db = new DatabaseSync(path);
        observe(db);
        for (const journal of [...journals, probe]) await host.createBead({ journal, effects: {} });

        // withWorkers' launcher starts the read-only workload, so register event children here.
        function spawn(name: string, args: string[]): Child {
          signal.throwIfAborted();
          const process = new Deno.Command(Deno.execPath(), {
            args: ["run", "--cached-only", "--allow-read", "--allow-write", workerPath, path, ...args],
            stdout: "inherit",
            stderr: "inherit",
          }).spawn();
          const child: Child = { name, process, exit: process.status };
          child.exit = child.exit.then((status) => child.status = status);
          children.push(child);
          return child;
        }

        const workers: Child[] = [];
        function replacement(slot: number) {
          const name = `event-worker-${workers.length + 1}`;
          const offset = workers.length % plans.length;
          const order = [...plans.slice(offset), ...plans.slice(0, offset)];
          const log = timerLog(dir, name);
          Deno.writeTextFileSync(log, "", { createNew: true });
          const worker = spawn(name, [
            "--drain",
            name,
            JSON.stringify(order),
            String(ttlMs),
            log,
            ...(slot === 0 ? [probe] : []),
          ]);
          workers.push(worker);
          return worker;
        }

        const pool = Array.from({ length: 3 }, (_, slot) => replacement(slot));
        const pendingProbe = db.prepare(`
        SELECT journals.status, timers.fired, timers.fire_at FROM journals
        JOIN timers ON timers.journal = journals.id WHERE journals.id = ? AND timers.key = ?
      `);
        const probeKey = encodeKey(eventKey(longSleep(probe)));
        const readerRegistered = db.prepare("SELECT 1 FROM signal_readers WHERE journal = ?");
        while (
          !(await Promise.all(pool.map(({ name }) => Deno.stat(timerLog(dir, name))))).every(({ size }) =>
            size > 0
          ) ||
          !pendingProbe.get(probe, probeKey) ||
          !readerRegistered.get(journals[0])
        ) {
          for (const { name, status } of pool) {
            assert(!status, `${name} exited before the first kill: ${JSON.stringify(status)}`);
          }
          await delay(5, undefined, { signal });
        }

        const poster = spawn("event-poster", ["--post", String(messageCount)]);
        const entryCount = db.prepare("SELECT count(*) AS count FROM entries WHERE kind = ?");
        const timersBefore = entryCount.get("timer")?.count;
        assert(typeof timersBefore === "number");
        const killed = new Set<string>();
        for (let count = 0; count < targetKills; count++) {
          await delay(20 + Math.floor(next() * 46), undefined, { signal });
          if (poster.status) assert(poster.status.success, `Poster failed: ${JSON.stringify(poster.status)}`);
          for (const { name, status } of pool) {
            if (status) {
              assert(
                status.success,
                `${name} failed before kill ${count + 1}: ${JSON.stringify(status)}`,
              );
            }
          }
          const live = pool.filter(({ status }) => status === undefined);
          assert(live.length > 0, `Journals drained before kill ${count + 1} of ${targetKills}`);
          const victim = live[Math.floor(next() * live.length)];
          kill(victim);
          const [status] = await waitForExit([victim], signal);
          assertEquals(status.signal, "SIGKILL", `${victim.name} exit status: ${JSON.stringify(status)}`);
          killed.add(victim.name);
          const slot = pool.indexOf(victim);
          pool[slot] = replacement(slot);
        }
        if (targetKills >= 25) {
          const timersDuring = entryCount.get("timer")?.count;
          const signalsDuring = entryCount.get("signal")?.count;
          assert(
            typeof timersDuring === "number" && timersDuring > timersBefore,
            "No timers fired during kills",
          );
          assert(typeof signalsDuring === "number" && signalsDuring > 0, "No signals delivered during kills");
        }

        await Promise.all([...pool, poster].map(async (child) => {
          const [status] = await waitForExit([child], signal);
          assert(status.success, `${child.name} failed: ${JSON.stringify(status)}`);
        }));

        const observations = await timerObservations(dir, workers);
        const pending = pendingProbe.get(probe, probeKey);
        assert(pending, "The ten-minute timer was never scheduled");
        assertEquals(pending.status, "open", "The probe is still waiting");
        assertEquals(pending.fired, 0, "The ten-minute timer fired");
        assertEquals(pending.fire_at, firstDeadline(db, longSleep(probe), observations));
        assert(typeof pending.fire_at === "number" && pending.fire_at > Date.now(), "Probe deadline passed");
        assertEquals(
          (await host.fold({ journal: probe, after: 0 })).entries,
          [],
          "The probe recorded an entry",
        );

        const reclaims = db.prepare("SELECT journal, previous_worker, worker FROM reclaim_audit").all()
          .filter(({ journal }) => journal !== probe);
        assert(
          reclaims.some(({ previous_worker, worker }) =>
            typeof previous_worker === "string" && killed.has(previous_worker) && worker !== previous_worker
          ),
          "No workload journal was reclaimed by a different worker after SIGKILL",
        );
        const closure = db.prepare("SELECT status, close_result FROM journals WHERE id = ?");
        const posted = Array.from({ length: messageCount }, (_, message) => message + 1);
        let timersFired = 0;
        let messagesDelivered = 0;
        for (const [journal, plan] of plans) {
          signal.throwIfAborted();
          const full = await host.fold({ journal, after: 0 });
          checkEpochs(db, full);
          const expected = Object.fromEntries(plan.map((step) => [
            step.name,
            step.kind === "sleep" ? true : step.kind === "signal" ? posted : step.value,
          ]));
          let checkedEntries = 0;
          for (const step of plan) {
            const key = encodeKey(eventKey(step));
            const entries = full.entries.filter((entry) => encodeKey(entry.key) === key);
            switch (step.kind) {
              case "sleep":
                assertEquals(entries.map(({ kind }) => kind), ["timer"], key);
                assertEquals(entries[0].payload, { fireAt: firstDeadline(db, step, observations) }, key);
                timersFired++;
                break;
              case "signal":
                assert(entries.every(({ kind }) => kind === "signal"), `Unexpected entry kind for ${key}`);
                messagesDelivered += checkSignals(entries, posted, key);
                break;
              case "read": {
                assertEquals(entries.map(({ kind }) => kind), ["read", "delivery"], key);
                const [read, delivery] = entries;
                assertEquals(read.payload, { value: step.value }, key);
                assertEquals(delivery.answers, read.seq, key);
                break;
              }
            }
            checkedEntries += entries.length;
          }
          assertEquals(checkedEntries, full.entries.length, `Unexpected entries for ${journal}`);
          const closed = closure.get(journal);
          assert(closed && typeof closed.close_result === "string", `Missing closing result for ${journal}`);
          assertEquals(closed.status, "closed", journal);
          assertEquals(JSON.parse(closed.close_result), { status: "done", result: expected }, journal);
          assertEquals(foldEventState(plan, full.entries), expected, journal);
        }
        console.log(
          `event kills=${killed.size} reclaims=${reclaims.length} timersFired=${timersFired} ` +
            `messagesDelivered=${messagesDelivered} wallMs=${Math.round(performance.now() - started)}`,
        );
      } finally {
        try {
          const results = await Promise.allSettled(children.map(async (child) => {
            kill(child);
            await child.exit;
          }));
          const failures = results.filter((result) => result.status === "rejected");
          if (failures.length > 0) {
            throw new AggregateError(failures.map(({ reason }) => reason), "Event worker cleanup failed");
          }
        } finally {
          host.closeDatabase();
        }
      }
    },
  );
});
