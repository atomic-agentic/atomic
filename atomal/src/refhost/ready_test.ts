import { assert, assertEquals } from "@std/assert";
import { withHost } from "./testing/fixture.ts";

Deno.test("ready lists free, expired and own beads, by id, and hides other holders and closed beads", async () => {
  let clock = 1_000;
  await withHost(async (host) => {
    for (const journal of ["d-free", "a-mine", "c-theirs", "b-expired", "e-closed"]) {
      await host.createBead({ journal, effects: {} });
    }
    const mine = await host.claim({ journal: "a-mine", worker: "w1", ttlMs: 500 });
    assert(mine.status === "held");
    assert((await host.claim({ journal: "c-theirs", worker: "w2", ttlMs: 500 })).status === "held");
    assert((await host.claim({ journal: "b-expired", worker: "w2", ttlMs: 100 })).status === "held");
    const closed = await host.claim({ journal: "e-closed", worker: "w1", ttlMs: 500 });
    assert(closed.status === "held");
    await host.close({ journal: "e-closed", epoch: closed.epoch, status: "done", result: null });
    clock += 200;

    assertEquals(await host.ready({ worker: "w1" }), {
      beads: [
        { journal: "a-mine", held: true, leaseUntil: 1_500 },
        { journal: "b-expired", held: false },
        { journal: "d-free", held: false },
      ],
    });
    assertEquals((await host.ready({ worker: "w2" })).beads.map(({ journal, held }) => [journal, held]), [
      ["b-expired", false],
      ["c-theirs", true],
      ["d-free", false],
    ]);
  }, { now: () => clock });
});

Deno.test("ready filters by bead type and id prefix", async () => {
  await withHost(async (host) => {
    await host.createBead({ journal: "fix-1", type: "fix-ci", effects: {} });
    await host.createBead({ journal: "fix-2", effects: {} });
    await host.createBead({ journal: "mig-1", type: "migrate", effects: {} });
    assertEquals((await host.ready({ worker: "w", filter: { types: ["fix-ci", "other"] } })).beads, [
      { journal: "fix-1", type: "fix-ci", held: false },
    ]);
    assertEquals(
      (await host.ready({ worker: "w", filter: { prefix: "fix-" } })).beads.map(({ journal }) => journal),
      ["fix-1", "fix-2"],
    );
    assertEquals((await host.ready({ worker: "w", filter: { types: [] } })).beads, []);
  });
});

Deno.test("ready with waitMs answers once a bead becomes ready, and empty at the deadline", async () => {
  await withHost(async (host) => {
    const started = performance.now();
    assertEquals(await host.ready({ worker: "w", waitMs: 60 }), { beads: [] });
    assert(performance.now() - started >= 60);
    const waiting = host.ready({ worker: "w", waitMs: 2_000 });
    await host.createBead({ journal: "late", effects: {} });
    assertEquals(await waiting, { beads: [{ journal: "late", held: false }] });
  });
});
