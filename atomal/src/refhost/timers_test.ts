import { assert, assertEquals } from "@std/assert";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import {
  createClaimedJournal,
  rejects,
  tickRepeatedly,
  withEventWorker,
  withHost,
} from "./testing/fixture.ts";

Deno.test("a durable timer keeps its deadline and fires under the epoch in force", () => {
  let now = 1_000;
  return withHost(async (host) => {
    const journal = "timed";
    const epoch = await createClaimedJournal(host, journal);
    const key = [{ name: journal }, { name: "sleep", attempt: 1 }];
    const request = { journal, epoch, key, durationMs: 200 };
    assertEquals(await host.setTimer(request), { status: "new", fireAt: 1_200 });

    now = 1_099;
    assertEquals(await host.setTimer({ ...request, durationMs: 0 }), { status: "existing", fireAt: 1_200 });
    assertEquals((await host.fold({ journal })).entries, []);
    now = 1_100;
    const reclaimed = await host.claim({ journal, worker: "second", ttlMs: 100 });
    assert(reclaimed.status === "held");
    assertEquals(reclaimed.epoch, epoch + 1);
    await rejects(() => host.setTimer(request), "stale-epoch", "Epoch 1 is stale for journal timed");
    assertEquals(await host.setTimer({ ...request, epoch: reclaimed.epoch, durationMs: 500 }), {
      status: "existing",
      fireAt: 1_200,
    });
    now = 1_199;
    assertEquals((await host.fold({ journal })).entries, []);

    // The second lease has expired when the timer fires.
    now = 1_201;
    const fired = await host.fold({ journal, after: 0 });
    assert(fired.head > 0);
    assertEquals(fired.entries, [{
      journal,
      seq: fired.head,
      key,
      kind: "timer",
      epoch: reclaimed.epoch,
      payload: { fireAt: 1_200 },
    }]);
    assertEquals((await host.fold({ journal, after: fired.head })).entries, []);
    assertEquals(await host.setTimer({ ...request, epoch: reclaimed.epoch }), {
      status: "existing",
      fireAt: 1_200,
    });
  }, { now: () => now });
});

Deno.test("timer scheduling refuses invalid durations and deadlines", () =>
  withHost(async (host) => {
    const journal = "timed";
    const epoch = await createClaimedJournal(host, journal, 1);
    const key = [{ name: journal }];
    const request = { journal, epoch, key };
    for (const durationMs of [-1, NaN, Infinity, -Infinity]) {
      await rejects(
        () => host.setTimer({ ...request, durationMs }),
        "invalid",
        "Timer duration must be a finite nonnegative number",
      );
    }
    await rejects(
      () => host.setTimer({ ...request, durationMs: Number.MAX_VALUE }),
      "invalid",
      "Timer deadline must be finite",
    );
    assertEquals(await host.setTimer({ ...request, durationMs: 0 }), {
      status: "new",
      fireAt: Number.MAX_VALUE,
    });
  }, { now: () => Number.MAX_VALUE }));

Deno.test("a failed timer append leaves the timer due for retry", () =>
  withHost(async (host, path) => {
    const journal = "timed";
    const epoch = await createClaimedJournal(host, journal);
    const key = [{ name: journal }];
    await host.setTimer({ journal, epoch, key, durationMs: 0 });
    const db = new DatabaseSync(path);
    try {
      db.exec(`
        CREATE TRIGGER refuse_timer BEFORE INSERT ON entries WHEN NEW.kind = 'timer'
        BEGIN SELECT RAISE(ABORT, 'timer append rejected'); END
      `);
      await rejects(
        () => host.fold({ journal }),
        "unavailable",
        "SQLite transaction failed: Error: timer append rejected",
      );
      db.exec("DROP TRIGGER refuse_timer");
    } finally {
      db.close();
    }

    const { entries, head } = await host.fold({ journal });
    assert(head > 0);
    assertEquals(entries, [{ journal, seq: head, key, kind: "timer", epoch, payload: { fireAt: 1_000 } }]);
    assertEquals((await host.fold({ journal, after: head })).entries, []);
  }, { now: () => 1_000 }));

Deno.test("two host processes each tick a hundred times without duplicating due timers", () => {
  let now = 1_000;
  return withHost(async (host, path) => {
    const journal = "timed";
    const epoch = await createClaimedJournal(host, journal);
    const ids = Array.from({ length: 256 }, (_, i) => i.toString().padStart(3, "0"));
    for (const id of ids) {
      await host.setTimer({
        journal,
        epoch,
        key: [{ name: journal }, { name: "pending", id }],
        durationMs: 30,
      });
    }
    await withEventWorker([path, "tick", "100", "1030"], async (start) => {
      now = 1_030;
      await start();
      await tickRepeatedly(host, 100);
    });

    const { entries } = await host.fold({ journal });
    assertEquals(
      entries.map(({ key, kind, payload }) => ({ key, kind, payload })),
      ids.map((id) => ({
        key: [{ name: journal }, { name: "pending", id }],
        kind: "timer" as const,
        payload: { fireAt: 1_030 },
      })),
    );
  }, { now: () => now });
});

Deno.test("a ten-minute timer and a waiting fold do not delay another journal", () => {
  let now = 1_000;
  return withHost(async (host) => {
    const a = "journal-a";
    const b = "journal-b";
    const epochA = await createClaimedJournal(host, a);
    const epochB = await createClaimedJournal(host, b);
    await host.setTimer({ journal: a, epoch: epochA, key: [{ name: a }], durationMs: 600_000 });

    let settled = false;
    const waiting = host.fold({ journal: a, after: 0, waitMs: 2_000 }).finally(() => settled = true);
    try {
      await delay(30);
      assertEquals(settled, false, "Journal A is still waiting");
      const started = performance.now();
      const appended = await host.append({
        journal: b,
        epoch: epochB,
        entries: [{ key: [{ name: b }], kind: "state", payload: { value: "ready" } }],
      });
      const folded = await host.fold({ journal: b, after: 0 });
      const elapsed = performance.now() - started;
      assert(elapsed < 100, `Journal B's round trip took ${elapsed} ms`);
      assertEquals(folded.entries, [appended.entries[0].entry]);
      assertEquals(settled, false, "Journal A is still waiting after journal B completed");
    } finally {
      now += 600_000;
      const { entries } = await waiting;
      assertEquals(entries.map(({ kind, payload }) => ({ kind, payload })), [
        { kind: "timer", payload: { fireAt: now } },
      ]);
    }
  }, { now: () => now });
});
