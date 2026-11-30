import { assert, assertEquals } from "@std/assert";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import type { SignalPayload } from "../host.ts";
import {
  createClaimedJournal,
  rejects,
  tickRepeatedly,
  withEventWorker,
  withHost,
} from "./testing/fixture.ts";

const channel = "inbox";
const from = "trigger";
const channels = { [channel]: { from: [from] }, other: { from: [from] } };

Deno.test("only a listed poster on a declared channel can enqueue messages", () =>
  withHost(async (host) => {
    const post = { channel, from, message: "refused" };
    await rejects(
      () => host.post({ ...post, channel: "missing" }),
      "invalid",
      "Unknown signal channel: missing",
    );
    await rejects(
      () => host.post({ ...post, channel: "constructor" }),
      "invalid",
      "Unknown signal channel: constructor",
    );
    await rejects(
      () => host.post({ ...post, from: "unlisted" }),
      "invalid",
      "Poster unlisted is not allowed on signal channel inbox",
    );

    const journal = "subscriber";
    const epoch = await createClaimedJournal(host, journal);
    const request = { journal, epoch, key: [{ name: journal }, { name: channel }] };
    assertEquals(await host.readSignals({ ...request, channel }), { recorded: null });
    assertEquals(await host.readSignals({ ...request, channel: "missing", key: [{ name: journal }] }), {
      recorded: null,
    });
    assertEquals((await host.fold({ journal })).entries, []);
  }, { channels }));

Deno.test("a signal reader starts at the beginning and later folds see only new messages", () =>
  withHost(async (host) => {
    const journal = "subscriber";
    const epoch = await createClaimedJournal(host, journal);
    const key = [{ name: journal }, { name: "scope", id: "one" }, { name: channel }];
    const request = { journal, epoch, key, channel };
    const first = { value: "first" };
    await host.post({ channel, from, message: first });
    await host.post({ channel: "other", from, message: "different channel" });
    await host.post({ channel, from, message: null });

    await rejects(
      () => host.readSignals({ ...request, epoch: 0 }),
      "stale-epoch",
      "Epoch 0 is stale for journal subscriber",
    );
    const { recorded } = await host.readSignals(request);
    assert(recorded);
    assertEquals(recorded, {
      journal,
      seq: recorded.seq,
      key,
      kind: "signal",
      epoch,
      payload: { channel, messages: [first, null], cursor: 3 },
    });
    assertEquals(await host.readSignals(request), { recorded: null });
    await rejects(
      () => host.readSignals({ ...request, channel: "other" }),
      "invalid",
      "Signal reader key is already registered for a different channel",
    );
    assertEquals((await host.fold({ journal })).entries, [recorded]);

    await host.post({ channel, from, message: [3, true] });
    await host.post({ channel, from, message: "fourth" });
    const later = await host.fold({ journal, after: recorded.seq });
    assert(later.head > recorded.seq);
    assertEquals(later.entries, [{
      journal,
      seq: later.head,
      key,
      kind: "signal",
      epoch,
      payload: { channel, messages: [[3, true], "fourth"], cursor: 5 },
    }]);
    assertEquals(await host.readSignals(request), { recorded: null });

    const otherKey = [{ name: journal }, { name: "scope", id: "two" }, { name: channel }];
    const independent = await host.readSignals({ ...request, key: otherKey });
    assert(independent.recorded);
    assertEquals(independent.recorded.payload, {
      channel,
      messages: [first, null, [3, true], "fourth"],
      cursor: 5,
    });

    await host.post({ channel, from, message: "pending at close" });
    await host.close({ journal, epoch, status: "done", result: null });
    await rejects(() => host.readSignals(request), "stale-epoch", "Journal is closed: subscriber");
    assertEquals((await host.fold({ journal, after: independent.recorded.seq })).entries, []);
  }, { channels }));

Deno.test("a failed cursor advance rolls back the signal entry and reader registration", () =>
  withHost(async (host, path) => {
    const journal = "subscriber";
    const epoch = await createClaimedJournal(host, journal);
    const key = [{ name: journal }, { name: channel }];
    const request = { journal, epoch, key, channel };
    await host.post({ channel, from, message: "pending" });

    const db = new DatabaseSync(path);
    try {
      db.exec(`
        CREATE TRIGGER refuse_cursor BEFORE UPDATE OF cursor ON signal_readers
        BEGIN SELECT RAISE(ABORT, 'cursor advance rejected'); END
      `);
      await rejects(
        () => host.readSignals(request),
        "unavailable",
        "SQLite transaction failed: Error: cursor advance rejected",
      );
      assertEquals((await host.fold({ journal })).entries, []);
      db.exec("DROP TRIGGER refuse_cursor");
    } finally {
      db.close();
    }

    const { recorded } = await host.readSignals(request);
    assert(recorded);
    assertEquals(recorded.payload, { channel, messages: ["pending"], cursor: 1 });
    assertEquals((await host.fold({ journal })).entries, [recorded]);
  }, { channels }));

Deno.test("two host processes preserve signal order while a third posts 200 messages", () =>
  withHost(async (host, path) => {
    const journal = "subscriber";
    const epoch = await createClaimedJournal(host, journal);
    const key = [{ name: journal }, { name: channel }];
    const messages = Array.from({ length: 200 }, (_, i) => i);
    assertEquals(await host.readSignals({ journal, epoch, key, channel }), { recorded: null });
    await withEventWorker([path, "tick", "100"], async (startTicking) => {
      await withEventWorker([
        path,
        "post",
        channel,
        from,
        ...messages.map((message) => JSON.stringify(message)),
      ], async (startPosting) => {
        await Promise.all([startTicking(), startPosting()]);
        await tickRepeatedly(host, 100);
      });
    });

    const { entries, head } = await host.fold({ journal });
    let cursor = 0;
    const delivered = entries.flatMap((entry) => {
      assertEquals([entry.key, entry.kind, entry.epoch], [key, "signal", epoch]);
      const payload = entry.payload as unknown as SignalPayload;
      assertEquals(payload.channel, channel);
      assert(payload.cursor > cursor);
      assertEquals(payload.cursor, cursor + payload.messages.length);
      cursor = payload.cursor;
      return payload.messages;
    });
    assertEquals(delivered, messages);
    assertEquals(cursor, 200);
    assertEquals((await host.fold({ journal, after: head })).entries, []);
  }, { channels }));

Deno.test("a waiting fold receives a signal posted by a separate process", () =>
  withHost(async (host, path) => {
    const journal = "subscriber";
    const epoch = await createClaimedJournal(host, journal);
    const key = [{ name: journal }, { name: channel }];
    assertEquals(await host.readSignals({ journal, epoch, key, channel }), { recorded: null });
    const message = { value: "from another process" };

    await withEventWorker([path, "post", channel, from, JSON.stringify(message)], async (start) => {
      let settled = false;
      const waiting = host.fold({ journal, after: 0, waitMs: 2_000 }).finally(() => settled = true);
      try {
        await delay(40);
        assertEquals(settled, false, "The fold is waiting before the post");
        await start();
      } finally {
        const result = await waiting;
        assert(result.head > 0, "The fold received an entry before its timeout");
        assertEquals(result.entries, [{
          journal,
          seq: result.head,
          key,
          kind: "signal",
          epoch,
          payload: { channel, messages: [message], cursor: 1 },
        }]);
      }
    });
  }, { channels }));
