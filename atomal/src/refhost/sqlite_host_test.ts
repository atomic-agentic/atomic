import { assert, assertEquals, assertRejects } from "@std/assert";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import {
  type AppendEntry,
  type ClaimResult,
  type FoldResult,
  HOST_PROTOCOL,
  HostError,
  type HostErrorCode,
  type Json,
  type Key,
  MAX_FOLD_PAGE_ENTRIES,
  type RendererKind,
} from "../host.ts";
import { openReferenceHost, type ReferenceHost } from "./sqlite_host.ts";

const journal = "journal";
const key: Key = [{ name: journal }, { name: "scope", id: "a/b" }, { name: "count", attempt: 0 }];
const tmp = fileURLToPath(new URL("../../.tmp/", import.meta.url));

async function withHost(run: (host: ReferenceHost, path: string) => Promise<void>, now?: () => number) {
  await Deno.mkdir(tmp, { recursive: true });
  const dir = await Deno.makeTempDir({ dir: tmp, prefix: "refhost-" });
  const path = `${dir}/journal.db`;
  try {
    const host = openReferenceHost({ path, now });
    try {
      await host.createBead({ journal, effects: {} });
      await run(host, path);
    } finally {
      host.closeDatabase();
    }
  } finally {
    await Deno.remove(dir, { recursive: true });
  }
}

function state(value: Json): AppendEntry {
  return { key, kind: "state", payload: { value } };
}

function append(host: ReferenceHost, epoch: number, ...entries: AppendEntry[]) {
  return host.append({ journal, epoch, entries });
}

function claim(host: ReferenceHost, worker = "first", ttlMs = 100): Promise<ClaimResult> {
  return host.claim({ journal, worker, ttlMs });
}

async function claimEpoch(host: ReferenceHost): Promise<number> {
  const result = await claim(host);
  assert(result.status === "held");
  return result.epoch;
}

async function rejects(
  call: () => Promise<unknown>,
  code: HostErrorCode,
  message: string,
): Promise<void> {
  const error = await assertRejects(call, HostError);
  assertEquals([error.code, error.message], [code, message]);
}

Deno.test("append assigns increasing sequences and fold preserves entries", () =>
  withHost(async (host) => {
    assertEquals(await host.fold({ journal }), { journal, epoch: 0, head: 0, entries: [] });
    const epoch = await claimEpoch(host);
    const payloads = [{ nested: ["a", null, { text: '"quoted"' }] }, [true, 2], null];
    const first = await append(host, epoch, state(payloads[0]), state(payloads[1]));
    const last = await append(host, epoch, state(payloads[2]));
    const appended = [...first.entries, ...last.entries];
    const seqs = appended.map(({ entry }) => entry.seq);
    assert(0 < seqs[0] && seqs[0] < seqs[1] && seqs[1] < seqs[2]);
    assertEquals(
      appended,
      payloads.map((value, index) => ({
        entry: { journal, seq: seqs[index], key, kind: "state", payload: { value }, epoch },
        existing: false,
      })),
    );
    assertEquals(await host.fold({ journal }), {
      journal,
      epoch,
      head: seqs[2],
      entries: appended.map(({ entry }) => entry),
    });
  }));

Deno.test("append refuses stale epochs before and after reclaim", () => {
  let now = 100;
  return withHost(async (host) => {
    const first = await claimEpoch(host);
    await rejects(
      () => append(host, first - 1, state("old")),
      "stale-epoch",
      "Epoch 0 is stale for journal journal",
    );
    assertEquals((await host.fold({ journal })).head, 0);
    const original = (await append(host, first, state("original"))).entries[0].entry;
    now += 101;
    const reclaimed = await claim(host, "second");
    assert(reclaimed.status === "held");
    await rejects(
      () => append(host, first, state("old")),
      "stale-epoch",
      "Epoch 1 is stale for journal journal",
    );
    assertEquals((await host.fold({ journal })).entries, [original]);
    const newEntry = (await append(host, reclaimed.epoch, state("new"))).entries[0].entry;
    assertEquals((await host.fold({ journal })).entries, [original, newEntry]);
  }, () => now);
});

Deno.test("claim is busy for any worker while a lease lives, then increments the epoch", () => {
  let now = 1_000;
  return withHost(async (host) => {
    assertEquals(await claim(host), { status: "held", epoch: 1, leaseUntil: 1_100 });
    now = 1_099;
    const busy: ClaimResult = { status: "busy", holder: "first", leaseUntil: 1_100 };
    assertEquals(await claim(host, "second"), busy);
    assertEquals(await claim(host), busy);
    now = 1_101;
    assertEquals(await claim(host, "second"), { status: "held", epoch: 2, leaseUntil: 1_201 });
  }, () => now);
});

Deno.test("keyed entries and deliveries return the first append while state allows repeats", () =>
  withHost(async (host) => {
    const epoch = await claimEpoch(host);
    const byKind: RendererKind[] = ["read", "settle", "error", "admission", "state"];
    const first = byKind.map((kind) => ({ key, kind, payload: "first" }));
    const repeated = first.map((entry) => ({ ...entry, payload: "repeat" }));
    const result = await append(host, epoch, ...first, ...repeated);
    const originals = result.entries.slice(0, first.length);
    assertEquals(
      originals.map(({ existing, entry }) => [existing, entry.kind]),
      byKind.map((k) => [false, k]),
    );
    for (const [index, duplicate] of result.entries.slice(first.length).entries()) {
      const original = originals[index].entry;
      if (original.kind === "state") {
        assertEquals(duplicate.existing, false);
        assert(duplicate.entry.seq > original.seq);
        assertEquals(duplicate.entry.payload, "repeat");
      } else {
        assertEquals(duplicate, { existing: true, entry: original });
      }
    }

    const answers = originals[0].entry.seq;
    const delivery: AppendEntry = { key, kind: "delivery", payload: { sets: [] }, answers };
    const otherKey = [...key, { name: "other" }];
    const deliveries = await append(
      host,
      epoch,
      delivery,
      { ...delivery, key: otherKey, payload: "repeat" },
      { ...delivery, answers: originals[1].entry.seq },
    );
    assertEquals(deliveries.entries[0].existing, false);
    assertEquals(deliveries.entries[0].entry.answers, answers);
    assertEquals(deliveries.entries[1], { existing: true, entry: deliveries.entries[0].entry });
    assertEquals(deliveries.entries[2].existing, false);

    const newAttempt = [key[0], key[1], { ...key[2], attempt: 1 }];
    const distinct = await append(host, epoch, { ...first[0], key: newAttempt });
    assertEquals(distinct.entries[0].existing, false);
    const replay = await append(host, epoch, repeated[0], { ...delivery, key: otherKey });
    assertEquals(replay.entries, [
      { existing: true, entry: originals[0].entry },
      { existing: true, entry: deliveries.entries[0].entry },
    ]);
    assertEquals((await host.fold({ journal })).entries.length, 9);
  }));

Deno.test("an invalid second entry rolls back the entire batch", () =>
  withHost(async (host) => {
    const epoch = await claimEpoch(host);
    const invalid = { ...state(2), key: [{ name: "another-journal" }] };
    await rejects(
      () => append(host, epoch, state(1), invalid),
      "invalid",
      "An entry key must start with its journal id",
    );
    assertEquals(await host.fold({ journal }), { journal, epoch, head: 0, entries: [] });
  }));

Deno.test("recovery returns the latest snapshot and entries after it", () =>
  withHost(async (host) => {
    const epoch = await claimEpoch(host);
    const { entries } = await append(host, epoch, state(1), state(2), state(3));
    const [first, second, third] = entries.map(({ entry }) => entry);
    await host.snapshot({ journal, epoch, upTo: first.seq, state: { value: 1 } });
    await host.snapshot({ journal, epoch, upTo: second.seq, state: { value: 2 } });
    await rejects(
      () => host.snapshot({ journal, epoch, upTo: third.seq + 1, state: "invalid" }),
      "invalid",
      `Snapshot sequence ${third.seq + 1} is outside the journal range`,
    );
    assertEquals(await host.fold({ journal }), {
      journal,
      epoch,
      head: third.seq,
      snapshot: { upTo: second.seq, state: { value: 2 } },
      entries: [third],
    });
    assertEquals(await host.fold({ journal, after: first.seq }), {
      journal,
      epoch,
      head: third.seq,
      entries: [second, third],
    });
  }));

Deno.test("renderer snapshots persist the authoritative ordered prefix", () =>
  withHost(async (host, path) => {
    const epoch = await claimEpoch(host);
    const { entries: [first] } = await append(host, epoch, state(1));

    // Sequence numbers are global, so a complete prefix can contain gaps.
    const other = "other";
    await host.createBead({ journal: other, effects: {} });
    const held = await host.claim({ journal: other, worker: "other", ttlMs: 100 });
    assert(held.status === "held");
    await host.append({
      journal: other,
      epoch: held.epoch,
      entries: [{ key: [{ name: other }], kind: "state", payload: null }],
    });

    const { gateId } = await host.ask({ journal, epoch, key, question: "Allow the operation?" });
    await host.answer({ gateId, status: "declined", by: "operator" });
    const paused = await host.command({ journal, key: key.slice(0, -1), command: "pause", from: "operator" });
    const { entries } = await host.fold({ journal, after: 0 });
    assertEquals(entries.map((entry) => entry.kind), ["state", "ask", "outcome", "command"]);
    const [, ask, outcome, command] = entries;
    assertEquals(command, paused.entry);
    assert(ask.seq > first.entry.seq + 1);
    const tail = await append(host, epoch, state(2));
    const upTo = command.seq;
    const format = "atomal.entries/2";
    const snapshot = { upTo, state: { format, entries } as unknown as Json };
    const expected = {
      journal,
      epoch,
      head: tail.entries[0].entry.seq,
      snapshot,
      entries: [tail.entries[0].entry],
    };
    const suppliedPrefixes = [
      [first.entry, ask, outcome],
      [command, { ...outcome, payload: { status: "done", outcomeId: "forged" } }, ask, first.entry],
    ];

    const db = new DatabaseSync(path);
    try {
      const storedSnapshot = db.prepare("SELECT state FROM snapshots WHERE journal = ?");
      const overwriteState = db.prepare("UPDATE snapshots SET state = ? WHERE journal = ?");
      for (const supplied of suppliedPrefixes) {
        const suppliedState = { format, entries: supplied } as unknown as Json;
        await host.snapshot({ journal, epoch, upTo, state: suppliedState });
        const row = storedSnapshot.get(journal);
        assert(row && typeof row.state === "string");
        assertEquals(JSON.parse(row.state), snapshot.state);

        // Recreate the invalid state that an older host could persist, then recover from it.
        overwriteState.run(JSON.stringify(suppliedState), journal);
        assertEquals(await host.fold({ journal }), expected);
      }
    } finally {
      db.close();
    }
  }));

Deno.test("fold wakes for appends on another connection and returns empty on timeout", () =>
  withHost(async (host, path) => {
    const epoch = await claimEpoch(host);
    const second = openReferenceHost({ path });
    try {
      const waiting = host.fold({ journal, after: 0, waitMs: 2_000 });
      await delay(50);
      const { entries: [{ entry }] } = await append(second, epoch, state("other connection"));
      assertEquals(await waiting, { journal, epoch, head: entry.seq, entries: [entry] });

      const started = performance.now();
      const waitMs = 60;
      assertEquals(await host.fold({ journal, after: entry.seq, waitMs }), {
        journal,
        epoch,
        head: entry.seq,
        entries: [],
      });
      assert(performance.now() - started >= waitMs);
    } finally {
      second.closeDatabase();
    }
  }));

async function poll<T>(read: () => Promise<T | undefined>, timeoutMessage: string): Promise<T> {
  const deadline = performance.now() + 10_000;
  do {
    const result = await read();
    if (result !== undefined) return result;
    await delay(20);
  } while (performance.now() < deadline);
  throw new Error(timeoutMessage);
}

Deno.test("two processes retain the journal and fence the old epoch after SIGKILL", () =>
  withHost(async (host, path) => {
    const worker = fileURLToPath(new URL("./testing/worker.ts", import.meta.url));
    const child = new Deno.Command(Deno.execPath(), {
      args: ["run", "--cached-only", "--allow-read", "--allow-write", worker, path],
      stderr: "inherit",
    }).spawn();
    let exited = false;
    const exit = child.status.then((status) => {
      exited = true;
      return status;
    });

    let observed: FoldResult;
    let workerStatus: Deno.CommandStatus;
    try {
      observed = await poll(async () => {
        assert(!exited, "Worker exited before producing three entries");
        const fold = await host.fold({ journal });
        return fold.entries.length >= 3 ? fold : undefined;
      }, "Worker did not produce three entries before the deadline");
    } finally {
      try {
        if (!exited) child.kill("SIGKILL");
      } finally {
        workerStatus = await exit;
      }
    }
    assertEquals(workerStatus.signal, "SIGKILL");
    assertEquals(observed.epoch, 1);

    const afterKill = await host.fold({ journal });
    assertEquals(afterKill.entries.slice(0, observed.entries.length), observed.entries);
    assertEquals(
      afterKill.entries.map(({ epoch, payload }) => ({ epoch, payload })),
      Array.from(
        { length: afterKill.entries.length },
        (_, value) => ({ epoch: observed.epoch, payload: { value } }),
      ),
    );

    const newEpoch = await poll(async () => {
      const result = await claim(host, "parent");
      assert(result.status !== "closed", "Worker closed the journal");
      return result.status === "held" ? result.epoch : undefined;
    }, "Worker lease did not expire before the deadline");
    assertEquals(newEpoch, observed.epoch + 1);
    assertEquals(await host.fold({ journal }), { ...afterKill, epoch: newEpoch });

    const written = (await append(host, newEpoch, state("parent"))).entries[0].entry;
    assert(written.seq > afterKill.head);
    await rejects(
      () => append(host, observed.epoch, state("stale")),
      "stale-epoch",
      "Epoch 1 is stale for journal journal",
    );
    assertEquals(await host.fold({ journal, after: afterKill.head }), {
      journal,
      epoch: newEpoch,
      head: written.seq,
      entries: [written],
    });
  }));

Deno.test("a lapsed epoch can heartbeat until another holder reclaims", () => {
  let now = 100;
  return withHost(async (host) => {
    const first = await claimEpoch(host);
    now = 201;
    assertEquals(await host.heartbeat({ journal, epoch: first, ttlMs: 30 }), { leaseUntil: 231 });
    assertEquals(await claim(host, "second"), { status: "busy", holder: "first", leaseUntil: 231 });
    now = 231;
    assertEquals(await claim(host, "second"), { status: "held", epoch: 2, leaseUntil: 331 });
    await rejects(
      () => host.heartbeat({ journal, epoch: first, ttlMs: 30 }),
      "stale-epoch",
      "Epoch 1 is stale for journal journal",
    );
    assertEquals(await claim(host, "third"), { status: "busy", holder: "second", leaseUntil: 331 });
  }, () => now);
});

Deno.test("append refuses host kinds, malformed keys and invalid answers", () =>
  withHost(async (host) => {
    const epoch = await claimEpoch(host);
    const delivery: AppendEntry = { kind: "delivery", key, payload: { sets: [] } };
    await rejects(() => append(host, epoch), "invalid", "An append batch must have at least one entry");
    await rejects(
      () => append(host, epoch, { ...state(1), kind: "outcome" as RendererKind }),
      "invalid",
      "The renderer cannot append kind: outcome",
    );
    await rejects(
      () => append(host, epoch, { ...state(1), key: [] }),
      "invalid",
      "An entry key must have at least one segment",
    );
    await rejects(
      () => append(host, epoch, { ...state(1), key: [{ name: journal, id: 1 as unknown as string }] }),
      "invalid",
      "Invalid entry key segment",
    );
    await rejects(() => append(host, epoch, delivery), "invalid", "A delivery must specify answers");
    const own = (await append(host, epoch, state("own"))).entries[0].entry;
    await rejects(
      () => append(host, epoch, { ...state(1), answers: own.seq }),
      "invalid",
      "Only a delivery may specify answers",
    );

    const other = "other";
    await host.createBead({ journal: other, effects: {} });
    const otherClaim = await host.claim({ journal: other, worker: "first", ttlMs: 100 });
    assert(otherClaim.status === "held");
    const { entries: [{ entry: foreign }] } = await host.append({
      journal: other,
      epoch: otherClaim.epoch,
      entries: [{ ...state("foreign"), key: [{ name: other }] }],
    });
    await rejects(
      () => append(host, epoch, { ...delivery, answers: foreign.seq }),
      "invalid",
      `Delivery answer ${foreign.seq} is missing from journal journal`,
    );
    assertEquals((await host.fold({ journal })).entries, [own]);
  }));

Deno.test("negotiation, missing and duplicate journals, and closure return contract errors", () =>
  withHost(async (host, path) => {
    const worker = "first";
    assertEquals(await host.hello({ protocol: HOST_PROTOCOL, worker }), {
      protocol: HOST_PROTOCOL,
      host: "reference-sqlite",
    });
    await rejects(
      () => host.hello({ protocol: HOST_PROTOCOL + 1, worker }),
      "protocol",
      `Expected host protocol ${HOST_PROTOCOL}, received ${HOST_PROTOCOL + 1}`,
    );
    assertEquals(await host.ledger(journal), []);
    await rejects(
      () => host.claim({ journal: "absent", worker, ttlMs: 100 }),
      "not-found",
      "Unknown journal: absent",
    );
    await rejects(
      () => host.append({ journal: "absent", epoch: 0, entries: [state(1)] }),
      "not-found",
      "Unknown journal: absent",
    );
    await rejects(
      () => host.createBead({ journal, effects: {} }),
      "invalid",
      "Journal already exists: journal",
    );

    const epoch = await claimEpoch(host);
    const stale = "Epoch 0 is stale for journal journal";
    await rejects(() => host.snapshot({ journal, epoch: 0, upTo: 0, state: null }), "stale-epoch", stale);
    await rejects(
      () => host.close({ journal, epoch: 0, status: "failed", result: null }),
      "stale-epoch",
      stale,
    );
    const written = (await append(host, epoch, state("before close"))).entries[0].entry;
    await host.close({ journal, epoch, status: "done", result: { finished: true } });
    const reopened = openReferenceHost({ path });
    try {
      assertEquals(await claim(reopened), { status: "closed" });
      await rejects(
        () => append(reopened, epoch, state("after close")),
        "stale-epoch",
        "Journal is closed: journal",
      );
      assertEquals(await reopened.fold({ journal }), {
        journal,
        epoch,
        head: written.seq,
        entries: [written],
      });
    } finally {
      reopened.closeDatabase();
    }
  }));

Deno.test("SQLite write contention refuses an append and leaves the connection usable", () =>
  withHost(async (host, path) => {
    const epoch = await claimEpoch(host);
    const contender = openReferenceHost({ path, busyTimeoutMs: 0 });
    try {
      const writer = new DatabaseSync(path);
      try {
        assertEquals(writer.prepare("PRAGMA journal_mode").get()?.journal_mode, "wal");
        writer.exec("BEGIN IMMEDIATE");
        await rejects(
          () => append(contender, epoch, state("blocked")),
          "unavailable",
          "SQLite transaction failed: Error: database is locked",
        );
        assertEquals(await contender.fold({ journal }), { journal, epoch, head: 0, entries: [] });
      } finally {
        writer.close();
      }
      const retained = (await append(contender, epoch, state("committed"))).entries[0].entry;
      assertEquals((await host.fold({ journal })).entries, [retained]);
    } finally {
      contender.closeDatabase();
    }
  }));

Deno.test("paged fold bounds entry count and advances a sparse terminal cursor", () =>
  withHost(async (host) => {
    const epoch = await claimEpoch(host);
    const rows = (await append(
      host,
      epoch,
      ...Array.from({ length: MAX_FOLD_PAGE_ENTRIES }, (_, i) => state(i)),
    ))
      .entries.map(({ entry }) => entry);
    await host.createBead({ journal: "gap", effects: {} });
    const gap = await host.claim({ journal: "gap", worker: "gap", ttlMs: 100 });
    assert(gap.status === "held");
    const other = (await host.append({
      journal: "gap",
      epoch: gap.epoch,
      entries: [{ key: [{ name: "gap" }], kind: "state", payload: "gap" }],
    })).entries[0].entry;
    const last = (await append(host, epoch, state("last"))).entries[0].entry;

    const first = await host.fold({ journal, page: {} });
    assertEquals(first.entries, rows);
    assertEquals(first.page, { through: last.seq, nextAfter: rows.at(-1)!.seq });
    const tail = await host.fold({ journal, after: first.page!.nextAfter, page: { through: last.seq } });
    assertEquals(tail.entries, [last]);
    assertEquals(tail.page, { through: last.seq, nextAfter: last.seq });

    const sparse = await host.fold({ journal, after: rows.at(-1)!.seq, page: { through: other.seq } });
    assertEquals(sparse.entries, []);
    assertEquals(sparse.head, last.seq);
    assertEquals(sparse.page, { through: other.seq, nextAfter: other.seq });
  }));

Deno.test("paged fold rejects an oversized single retained entry without a retryable failure", () =>
  withHost(async (host) => {
    const epoch = await claimEpoch(host);
    await append(host, epoch, state("🧪".repeat(2_100_000)));
    await rejects(
      () => host.fold({ journal, page: {} }),
      "invalid",
      "Journal entry exceeds the fold frame limit",
    );
  }));
