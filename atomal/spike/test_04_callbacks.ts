import { assert, assertEquals } from "@std/assert";
import { setTimeout as delay } from "node:timers/promises";
import type { EntryKind, FoldResult } from "../src/host.ts";
import { encodeKey } from "../src/keys.ts";
import { stateKey } from "../src/renderer/runtime.ts";
import { openFakeSink } from "../src/refhost/testing/fake_sink.ts";
import { crashEffectTool } from "./agents/crash_effect.tsx";
import { effectResultValue, expectedOutput, observations } from "./agents/crash_work.tsx";
import { settledOutput, spike, startWorker, tempDb } from "./harness.ts";
import type { KillPoint } from "./renderer_worker.ts";

const agents = new URL("./agents/crash_work.tsx", import.meta.url).href;
const journal = "callbacks";
const ttlMs = 500;

const cases = [
  { title: "scope onDone", key: "single/$settle", kind: "settle", name: "scope" },
  { title: "container child onDone", key: "series/load/$settle", kind: "settle", name: "child" },
  { title: "onError", key: "batch/broken/$error", kind: "error", name: "error" },
  { title: "<Advance>", key: "$advance#start", kind: "read", name: "advance" },
  { title: "effect onResult", key: "send", kind: "outcome", name: "result" },
] as const;

function entriesAt(fold: FoldResult, key: string, kind: EntryKind) {
  return fold.entries.filter((entry) => entry.kind === kind && encodeKey(entry.key) === key);
}

for (const { title, key, kind, name } of cases) {
  for (const when of ["before", "after"] as const) {
    spike(4, `${title} takes effect once when SIGKILL lands ${when} its delivery append`, async () => {
      const db = await tempDb();
      const effect = kind === "outcome";
      const expected = effect ? { result: effectResultValue } : expectedOutput;
      const tool = { name: crashEffectTool.name, path: `${db.dir}/sink.sqlite`, dedupesById: false };
      let sink: ReturnType<typeof openFakeSink> | undefined;
      try {
        if (effect) sink = openFakeSink(tool.path, tool);
        await db.host.createBead({ journal, effects: effect ? { [tool.name]: { max: 1 } } : {} });

        const run = async (workerName: string, kill: KillPoint) => {
          const auditPath = `${db.dir}/${workerName}.ndjson`;
          await Deno.writeTextFile(auditPath, "");
          const worker = startWorker({
            db: db.path,
            journal,
            worker: workerName,
            agent: `${agents}#${effect ? "CrashEffectCallback" : "CrashWork"}`,
            tools: effect ? [tool] : undefined,
            props: { auditPath },
            ttlMs,
            kill,
          });
          const clock = new AbortController();
          try {
            const status = await Promise.race([
              worker.exit,
              delay(15_000, undefined, { signal: clock.signal }).then(() => {
                throw new Error(`${workerName} exceeded its deadline`);
              }),
            ]);
            const log = await observations(auditPath, !status.success);
            return { worker, status, log };
          } finally {
            clock.abort();
            await worker.kill();
          }
        };

        const address = `${journal}/${key}`;
        const firstPoint = { when, kind: "delivery", keyPrefix: address } as const;
        const first = await run("first", firstPoint);
        assertEquals(first.status.signal, "SIGKILL", await first.worker.stderr());
        assertEquals(first.worker.events.at(-1), { event: "killing", at: firstPoint });
        assertEquals(first.log.filter((item) => item.kind === "callback" && item.name === name).length, 1);

        const before = await db.host.fold({ journal });
        const sources = entriesAt(before, address, kind);
        assertEquals(sources.length, 1, address);
        const [source] = sources;
        if (sink !== undefined) assertEquals(sink.total(), 1, "the outcome followed a single sink send");
        assertEquals(entriesAt(before, address, "delivery").length, when === "before" ? 0 : 1);

        // Leave the root settlement on disk with the journal still open so the third holder can render.
        const rootKey = `${journal}/$settle`;
        const secondPoint = { when: "after", kind: "settle", keyPrefix: rootKey } as const;
        const second = await run("reclaim", secondPoint);
        assertEquals(second.status.signal, "SIGKILL", await second.worker.stderr());
        assertEquals(second.worker.events.at(-1), { event: "killing", at: secondPoint });
        assertEquals(
          second.log.filter((item) => item.kind === "callback" && item.name === name).length,
          when === "before" ? 1 : 0,
        );

        const resumed = await db.host.fold({ journal });
        const rootSettlements = entriesAt(resumed, rootKey, "settle");
        assertEquals(rootSettlements.length, 1);
        const [settled] = rootSettlements;
        assertEquals(settled.payload, { status: "done", output: expected });
        assert(settled.epoch > before.epoch, "the second worker must settle under a reclaimed epoch");
        assertEquals(entriesAt(resumed, address, kind), [source]);

        const deliveries = entriesAt(resumed, address, "delivery");
        assertEquals(deliveries.length, 1, address);
        const [delivery] = deliveries;
        assertEquals(delivery.answers, source.seq);
        assert(delivery.seq > source.seq, "the callback must answer the earlier source entry");
        assertEquals(delivery.epoch, when === "before" ? resumed.epoch : before.epoch);
        assertEquals<unknown>(delivery.payload, {
          sets: [{
            key: stateKey([{ name: journal }], name),
            value: effect ? effectResultValue : expectedOutput[name],
          }],
        });
        assertEquals(resumed.entries.filter((entry) => entry.kind === "state"), []);

        // Any attempted delivery append, even one the host would deduplicate, kills this worker.
        const third = await run("recover", { when: "before", kind: "delivery" });
        assert(
          third.status.success,
          JSON.stringify(third.worker.events) + "\n" + await third.worker.stderr(),
        );
        const held = third.worker.events.find((event) => event.event === "held");
        assert(
          held && held.epoch > resumed.epoch && held.head === resumed.head,
          "third worker must fold the journal",
        );
        assert(third.worker.events.some(({ event }) => event === "rendered"));
        assertEquals(settledOutput(third.worker), expected);
        assert(third.log.length > 0, "third worker must observe the recovered tree");
        for (const observation of third.log) {
          assertEquals(observation, { kind: "view", output: expected });
        }
        assertEquals((await db.host.fold({ journal })).entries, resumed.entries);
        assertEquals(
          third.worker.events.filter(({ event }) => event === "issue"),
          [],
          "the recovering worker must finish without a host refusal",
        );
        assertEquals(third.worker.events.at(-1), { event: "closed", status: "done" });
        if (sink !== undefined) assertEquals(sink.total(), 1, "recovery never repeats the sink send");
      } finally {
        try {
          sink?.close();
        } finally {
          await db.close();
        }
      }
    });
  }
}
