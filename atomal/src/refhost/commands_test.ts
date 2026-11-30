import { assert, assertEquals } from "@std/assert";
import type { CommandRequest, LifecycleCommand, OperatorCommandRequest } from "../host.ts";
import { openReferenceHost } from "./sqlite_host.ts";
import { createClaimedJournal, rejects, withHost } from "./testing/fixture.ts";

Deno.test("renderer commands check the claim and return the first entry across a reclaim", () => {
  let now = 1_000;
  return withHost(async (host, path) => {
    const journal = "commanded";
    const epoch = await createClaimedJournal(host, journal);
    const key = [{ name: journal }, { name: "scope", id: "branch/a" }];
    const request: CommandRequest = { journal, epoch, key, command: "cancel", reason: "finished elsewhere" };
    await rejects(
      () => host.command({ ...request, epoch: 0 }),
      "stale-epoch",
      "Epoch 0 is stale for journal commanded",
    );
    await rejects(
      () => host.command({ ...request, key: [{ name: "other" }] }),
      "invalid",
      "An entry key must start with its journal id",
    );

    const first = await host.command(request);
    assertEquals(first, {
      existing: false,
      entry: {
        journal,
        seq: first.entry.seq,
        key,
        kind: "command",
        epoch,
        payload: { command: "cancel", reason: "finished elsewhere", from: "renderer" },
      },
    });
    assertEquals(await host.command({ ...request, reason: "different reason" }), {
      existing: true,
      entry: first.entry,
    });
    const distinct = await host.command({ ...request, command: "pause", reason: undefined });
    assertEquals(distinct.existing, false);
    assertEquals(distinct.entry.payload, { command: "pause", from: "renderer" });

    now += 100;
    const second = openReferenceHost({ path, now: () => now });
    try {
      const claim = await second.claim({ journal, worker: "second", ttlMs: 100 });
      assert(claim.status === "held");
      assertEquals(claim.epoch, epoch + 1);
      await rejects(() => second.command(request), "stale-epoch", "Epoch 1 is stale for journal commanded");
      assertEquals(await second.command({ ...request, epoch: claim.epoch }), {
        existing: true,
        entry: first.entry,
      });
      assertEquals((await second.fold({ journal })).entries, [first.entry, distinct.entry]);
    } finally {
      second.closeDatabase();
    }
  }, { now: () => now });
});

Deno.test("operator commands need no epoch and repeated actions produce distinct entries", () =>
  withHost(async (host) => {
    const journal = "commanded";
    await host.createBead({ journal, effects: {} });
    const key = [{ name: journal }];
    const actions: LifecycleCommand[] = ["pause", "resume", "pause"];
    const entries = [];
    for (const command of actions) {
      const result = await host.command({ journal, key, command, from: "operator" });
      assertEquals(result.existing, false);
      const { entry } = result;
      assertEquals(entry, {
        journal,
        seq: entry.seq,
        key,
        kind: "command",
        epoch: 0,
        payload: { command, from: "operator" },
      });
      assert(entry.seq > (entries.at(-1)?.seq ?? 0));
      entries.push(entry);
    }

    // The sender label has no effect on renderer deduplication.
    const operator = await host.command({ journal, key, command: "cancel", from: "renderer" });
    const claim = await host.claim({ journal, worker: "first", ttlMs: 100 });
    assert(claim.status === "held");
    const renderer = await host.command({ journal, key, command: "cancel", epoch: claim.epoch });
    assertEquals(renderer.existing, false);
    assert(renderer.entry.seq > operator.entry.seq);
    assertEquals((await host.fold({ journal })).entries, [...entries, operator.entry, renderer.entry]);
  }));

Deno.test("operator commands refuse unknown and closed journals, invalid keys and missing senders", () =>
  withHost(async (host) => {
    const journal = "commanded";
    const request: OperatorCommandRequest = {
      journal,
      key: [{ name: journal }],
      command: "release",
      from: "operator",
    };
    await rejects(() => host.command(request), "not-found", "Unknown journal: commanded");
    const epoch = await createClaimedJournal(host, journal);
    await rejects(
      () => host.command({ ...request, key: [{ name: "different" }] }),
      "invalid",
      "An entry key must start with its journal id",
    );
    const { from: _from, ...missingSender } = request;
    await rejects(
      () => host.command(missingSender as OperatorCommandRequest),
      "invalid",
      "Operator command requires a sender",
    );
    await host.close({ journal, epoch, status: "done", result: null });
    await rejects(() => host.command(request), "invalid", "Journal is closed: commanded");
    assertEquals((await host.fold({ journal })).entries, []);
  }));
