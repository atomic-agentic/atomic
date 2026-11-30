import { assert, assertEquals } from "@std/assert";
import type { HostContext, HostModule, ReferenceHostOptions } from "./context.ts";
import { defaultModules, openReferenceHost, type ReferenceHost } from "./sqlite_host.ts";
import { createClaimedJournal, rejects } from "./testing/fixture.ts";
import { withWorkers } from "./testing/kill_worker.ts";

const normal = 1;
const full = 2;

function withSyncObserver(
  run: (fixture: {
    host: ReferenceHost;
    context: HostContext;
    mode: () => unknown;
    checkWrites: (expected: number[], operation: string) => void;
  }) => Promise<void>,
  options: Omit<ReferenceHostOptions, "path"> = {},
) {
  return withWorkers("durability-", 15_000, async ({ path }) => {
    let context: HostContext | undefined;
    const observer: HostModule = {
      name: "observe-sync",
      open(ctx) {
        context = ctx;
        return { methods: {} };
      },
    };
    const host = openReferenceHost({ ...options, path }, [...defaultModules, observer]);
    try {
      assert(context);
      const { db } = context;
      const mode = () => db.prepare("PRAGMA synchronous").get()?.synchronous;
      const modes: unknown[] = [];
      assertEquals(mode(), normal, "Default synchronous mode");
      db.function("record_sync_mode", () => {
        assert(db.isTransaction, "Observed write must be inside a transaction");
        modes.push(mode());
        return null;
      });
      db.exec(`
        CREATE TEMP TRIGGER observe_post AFTER INSERT ON signal_messages
          BEGIN SELECT record_sync_mode(); END;
        CREATE TEMP TRIGGER observe_reader AFTER INSERT ON signal_readers
          BEGIN SELECT record_sync_mode(); END;
        CREATE TEMP TRIGGER observe_entry AFTER INSERT ON entries
          BEGIN SELECT record_sync_mode(); END;
        CREATE TEMP TRIGGER observe_cursor AFTER UPDATE OF cursor ON signal_readers
          BEGIN SELECT record_sync_mode(); END;
      `);
      await run({
        host,
        context,
        mode,
        checkWrites(expected, operation) {
          assertEquals(mode(), normal, `${operation} restores NORMAL`);
          assertEquals(modes.splice(0), expected, `${operation} write modes`);
        },
      });
    } finally {
      host.closeDatabase();
    }
  });
}

Deno.test("operator posts use FULL and signal registration and delivery use NORMAL", () => {
  const channel = "inbox";
  const post = { channel, from: "trigger", message: "posted signal" };
  return withSyncObserver(async ({ host, checkWrites }) => {
    const journal = "subscriber";
    const epoch = await createClaimedJournal(host, journal, 60_000);
    const request = { journal, epoch, key: [{ name: journal }, { name: channel }], channel };

    await rejects(
      () => host.post({ ...post, from: "unlisted" }),
      "invalid",
      "Poster unlisted is not allowed on signal channel inbox",
    );
    checkWrites([], "Refused signal post");

    assertEquals(await host.readSignals(request), { recorded: null });
    checkWrites([normal], "Signal reader registration");

    await host.post(post);
    checkWrites([full], "Operator signal post");
    await host.fold({ journal });
    checkWrites([normal, normal], "Signal delivery and cursor advance during fold");

    await host.post(post);
    checkWrites([full], "Second operator signal post");
    await host.readSignals(request);
    checkWrites([normal, normal], "Signal delivery and cursor advance during readSignals");
  }, { channels: { [channel]: { from: [post.from] } } });
});

Deno.test("operator commands use FULL and renderer commands use NORMAL", () =>
  withSyncObserver(async ({ host, checkWrites }) => {
    const journal = "commanded";
    const epoch = await createClaimedJournal(host, journal, 60_000);
    const key = [{ name: journal }];

    await host.command({ journal, key, command: "cancel", epoch });
    checkWrites([normal], "Renderer command");

    await host.command({ journal, key, command: "pause", from: "operator" });
    checkWrites([full], "Operator command");
  }));

Deno.test("an operator command refused inside its FULL transaction restores NORMAL", () =>
  withSyncObserver(async ({ host, context, mode, checkWrites }) => {
    const journal = "commanded";
    const epoch = await createClaimedJournal(host, journal, 60_000);
    await host.close({ journal, epoch, status: "done", result: null });

    // The closed-journal check precedes the insert, so observe the lookup inside the write.
    const loadJournal = context.journal;
    const lookupModes: unknown[] = [];
    context.journal = (id) => {
      assert(context.db.isTransaction, "Journal lookup must be inside the command transaction");
      lookupModes.push(mode());
      return loadJournal(id);
    };
    await rejects(
      () => host.command({ journal, key: [{ name: journal }], command: "pause", from: "operator" }),
      "invalid",
      "Journal is closed: commanded",
    );
    checkWrites([], "Refused operator command");
    assertEquals(lookupModes, [full], "Refused operator command transaction mode");
  }));
