import { assert, assertEquals, assertRejects, assertStringIncludes } from "@std/assert";
import { settledOutput, startWorker, tempDb } from "../../spike/harness.ts";
import type { HostModule } from "../refhost/context.ts";
import { defaultModules, openReferenceHost, type ReferenceHost } from "../refhost/sqlite_host.ts";
import { type FoldRequest, HOST_PROTOCOL, HostError, type Json, type ReadResult } from "../host.ts";
import { JournalStore, SNAPSHOT_FORMAT } from "../renderer/journal_store.ts";
import { connectHost } from "./host_client.ts";
import { type RendererRun, serveHost, startRenderer } from "./host_server.ts";
import { childFlags, denoDir } from "./parent.ts";
import { MAX_FRAME_BYTES } from "./wire.ts";

type Held = Extract<RendererRun, { status: "held" }>;
const fixture = new URL("./testing/agents.tsx", import.meta.url).href;
const smoke = new URL("../../spike/agents/smoke.tsx", import.meta.url).href;
const journal = "smoke";

function held(run: RendererRun): Held {
  assert(run.status === "held", JSON.stringify(run));
  return run;
}

async function deadline<T>(promise: Promise<T>, message: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      promise,
      new Promise<never>((_, reject) => timer = setTimeout(() => reject(new Error(message)), 10_000)),
    ]);
  } finally {
    clearTimeout(timer);
  }
}

async function finish(run: Held) {
  try {
    return await deadline(run.finished, "Renderer did not finish");
  } finally {
    run.kill();
    await run.finished;
  }
}

function readModule(read: () => ReadResult): HostModule {
  return {
    name: "channel-test-reads",
    open: () => ({
      methods: {
        async read() {
          return read();
        },
      },
    }),
  };
}

function closeRecord(db: Awaited<ReturnType<typeof tempDb>>) {
  const row = db.sql.prepare("SELECT status, close_result FROM journals WHERE id = ?").get(journal);
  assert(row);
  const { status, close_result } = row;
  return { status, result: close_result === null ? null : JSON.parse(String(close_result)) };
}

async function history(host: ReferenceHost) {
  return (await host.fold({ journal })).entries.map((entry) =>
    // The two independent hosts use different times for the timer's deadline.
    entry.kind === "timer" ? { ...entry, payload: { fireAt: "host clock" } } : entry
  );
}

Deno.test("the zero-grant renderer and the in-process renderer record the same smoke journal", async () => {
  const channelDb = await tempDb();
  const directDb = await tempDb();
  try {
    for (const db of [channelDb, directDb]) await db.host.createBead({ journal, effects: {} });
    const props = { pauseMs: 30 };
    const run = await finish(held(
      await startRenderer(channelDb.host, {
        journal,
        worker: "channel",
        agentUrl: smoke,
        agentExport: "Smoke",
        props,
        ttlMs: 2_000,
      }),
    ));
    assertEquals(run.process.code, 0, run.stderr);
    assertEquals(run.result, { status: "done", output: { first: 1, second: 2 } });

    const worker = startWorker({
      db: directDb.path,
      journal,
      worker: "direct",
      agent: smoke + "#Smoke",
      props,
      ttlMs: 2_000,
    });
    try {
      assertEquals((await deadline(worker.exit, "In-process renderer did not finish")).code, 0);
      assertEquals(settledOutput(worker), { first: 1, second: 2 });
    } finally {
      await worker.kill();
      await worker.stderr();
    }

    assertEquals((await history(channelDb.host)).map(({ kind }) => kind), [
      "read",
      "timer",
      "read",
      "settle",
      "settle",
    ]);
    assertEquals(await history(channelDb.host), await history(directDb.host));
    assertEquals(closeRecord(channelDb), closeRecord(directDb));
  } finally {
    await channelDb.close();
    await directDb.close();
  }
});

Deno.test("an agent in the renderer child is refused network, file writes, and subprocesses", async () => {
  const db = await tempDb();
  try {
    await db.host.createBead({ journal, effects: {} });
    const run = await finish(held(
      await startRenderer(db.host, {
        journal,
        worker: "permissions",
        agentUrl: fixture,
        agentExport: "Permissions",
        ttlMs: 2_000,
      }),
    ));
    assertEquals(run.process.code, 0, run.stderr);
    assert(run.result?.status === "done");
    const result = run.result.output as Record<string, { notCapable: boolean; message: string }>;
    for (
      const [name, message] of [
        ["fetch", 'Requires net access to "127.0.0.1:47"'],
        ["write", "Requires write access to"],
        ["run", "Requires run access to"],
      ]
    ) {
      assertEquals(result[name].notCapable, true, result[name].message);
      assertStringIncludes(result[name].message, message);
    }
  } finally {
    await db.close();
  }
});

Deno.test("an uncaught render error is reported over stdout and closes the journal as failed", async () => {
  const db = await tempDb();
  try {
    await db.host.createBead({ journal, effects: {} });
    const run = await finish(held(
      await startRenderer(db.host, {
        journal,
        worker: "broken",
        agentUrl: fixture,
        agentExport: "Broken",
        ttlMs: 2_000,
      }),
    ));
    assertEquals(run.process.code, 1, run.stderr);
    assertStringIncludes(run.stderr, "render diagnostic");
    const message = "Error: uncaught fixture render error";
    assertEquals(run.result, { status: "failed", output: message });
    assertEquals(closeRecord(db), { status: "closed", result: { status: "failed", result: message } });
  } finally {
    await db.close();
  }
});

Deno.test("a killed renderer is reclaimed under a new epoch without running its recorded read", async () => {
  const db = await tempDb();
  let clock = 10_000;
  let firstReads = 0;
  let secondReads = 0;
  const firstHost = openReferenceHost({ path: db.path, now: () => clock }, [
    ...defaultModules,
    readModule(() => ({ connector: "named", value: ++firstReads })),
  ]);
  const secondHost = openReferenceHost({ path: db.path, now: () => clock }, [
    ...defaultModules,
    readModule(() => ({ connector: "named", value: 900 + ++secondReads })),
  ]);
  const pending: Held[] = [];
  try {
    await db.host.createBead({ journal, effects: {} });
    const options = {
      journal,
      agentUrl: fixture,
      agentExport: "Recoverable",
      props: { pauseMs: 60_000 },
      ttlMs: 300,
    };
    const first = held(await startRenderer(firstHost, { ...options, worker: "first" }));
    pending.push(first);
    assertEquals(first.epoch, 1);
    // Advance the clock while the child is suspended. A live parent renews the original lease.
    clock += 100;
    const until = performance.now() + 5_000;
    let fireAt: number;
    let leaseUntil: number;
    for (;;) {
      const timer = db.sql.prepare("SELECT fire_at FROM timers WHERE journal = ? AND fired = 0").get(journal);
      const lease = db.sql.prepare("SELECT lease_until FROM journals WHERE id = ?").get(journal);
      if (
        typeof timer?.fire_at === "number" && typeof lease?.lease_until === "number" &&
        lease.lease_until > 10_300
      ) {
        fireAt = timer.fire_at;
        leaseUntil = lease.lease_until;
        break;
      }
      assert(performance.now() < until, "Child never armed its timer or the parent never renewed the lease");
      await new Promise<void>((resolve) => setTimeout(resolve, 10));
    }
    first.kill();
    const killed = await deadline(first.finished, "Killed renderer did not exit");
    assertEquals(killed.process.signal, "SIGKILL", killed.stderr);
    assertEquals(killed.result, undefined);
    assertEquals(closeRecord(db), { status: "open", result: null });
    assertEquals(firstReads, 1);
    const before = await history(firstHost);
    assertEquals(before.map(({ kind, epoch }) => [kind, epoch]), [["read", 1]]);
    assertEquals(await startRenderer(secondHost, { ...options, worker: "second" }), {
      status: "busy",
      holder: "first",
      leaseUntil,
    });

    clock = leaseUntil + 1;
    const second = held(await startRenderer(secondHost, { ...options, worker: "second" }));
    pending.push(second);
    assertEquals(second.epoch, 2);
    clock = fireAt;
    const completed = await finish(second);
    assertEquals(completed.process.code, 0, completed.stderr);
    assertEquals(completed.result, { status: "done", output: { first: 1, second: 2 } });
    assertEquals(secondReads, 0);
    const after = await history(secondHost);
    assertEquals(after[0], before[0]);
    assertEquals(after.map(({ kind, epoch }) => [kind, epoch]), [
      ["read", 1],
      ["timer", 2],
      ["read", 2],
      ["settle", 2],
      ["settle", 2],
    ]);
    assertEquals(closeRecord(db), {
      status: "closed",
      result: { status: "done", result: { first: 1, second: 2 } },
    });
  } finally {
    for (const run of pending) run.kill();
    await Promise.allSettled(pending.map((run) => run.finished));
    firstHost.closeDatabase();
    secondHost.closeDatabase();
    await db.close();
  }
});

async function probe(host: ReferenceHost, mode: "measure" | "refusals"): Promise<Json> {
  const journal = "probe";
  const worker = "child-probe";
  await host.createBead({ journal, effects: {} });
  const claim = await host.claim({ journal, worker, ttlMs: 30_000 });
  assert(claim.status === "held");
  const child = new Deno.Command(Deno.execPath(), {
    args: [
      "run",
      ...childFlags("shim"),
      new URL("./testing/channel_probe.ts", import.meta.url).pathname,
      mode,
    ],
    clearEnv: true,
    env: { DENO_DIR: await denoDir(), DENO_NO_UPDATE_CHECK: "1", NO_COLOR: "1" },
    stdin: "piped",
    stdout: "piped",
    stderr: "piped",
  }).spawn();
  const finished = Promise.all([
    child.status,
    serveHost(host, child.stdout, child.stdin, { lease: { journal, worker, epoch: claim.epoch } }),
    new Response(child.stderr).text(),
  ]);
  try {
    const [status, result, stderr] = await deadline(finished, "Channel probe did not finish");
    assertEquals(status.code, 0, stderr);
    assert(result?.status === "done", stderr);
    return result.output;
  } finally {
    try {
      child.kill("SIGKILL");
    } catch (error) {
      if (!(error instanceof TypeError)) throw error;
    }
    await child.status;
    await finished;
  }
}

function median(samples: number[]): number {
  return samples.toSorted((a, b) => a - b)[Math.floor(samples.length / 2)];
}

Deno.test("a round-trip append overtakes an in-flight fold on the child pipes", async () => {
  const db = await tempDb();
  try {
    const result = await probe(db.host, "measure") as {
      concurrentMs: number;
      appendCameFirst: boolean;
      appendedSeq: number;
      foldedSeq: number;
      samples: number[];
      rejection: Json;
    };
    assertEquals(result.appendCameFirst, true);
    assertEquals(result.foldedSeq, result.appendedSeq);
    assert(result.concurrentMs < 750, `Append took ${result.concurrentMs} ms during a 1500 ms fold`);
    assertEquals(result.rejection, {
      code: "invalid",
      message: "An append batch must have at least one entry",
    });
    assertEquals(result.samples.length, 20);
    const direct: number[] = [];
    for (let i = 0; i < result.samples.length; i++) {
      const start = performance.now();
      await db.host.append({
        journal: "probe",
        epoch: 1,
        entries: [{ key: [{ name: "probe" }, { name: "sample" }], kind: "state", payload: { value: 1 } }],
      });
      direct.push(performance.now() - start);
    }
    console.log(
      `append median (20): stdio ${median(result.samples).toFixed(3)} ms, direct ${
        median(direct).toFixed(3)
      } ms;` +
        ` append during fold ${result.concurrentMs.toFixed(3)} ms`,
    );
  } finally {
    await db.close();
  }
});

Deno.test("the renderer channel refuses operator calls and parent-owned calls, preserving renderer commands", async () => {
  const db = await tempDb();
  const host = openReferenceHost({ path: db.path }, [
    ...defaultModules,
    readModule(() => {
      throw new Error("internal read error");
    }),
  ]);
  try {
    const replies = await probe(host, "refusals") as Json[];
    assertEquals(
      replies.map((reply) => (reply as { id: number }).id),
      Array.from({ length: 15 }, (_, i) => i + 1),
    );
    assertEquals(replies.map((reply) => (reply as { error?: Json }).error ?? null), [
      { code: "protocol", message: "Renderer must say hello first" },
      { code: "protocol", message: `Expected host protocol ${HOST_PROTOCOL}, received ${HOST_PROTOCOL + 1}` },
      null,
      ...["createBead", "answer", "post", "ledger"].map((method) => ({
        code: "unavailable",
        message: `Renderer may not call ${method}`,
      })),
      { code: "unavailable", message: "Renderer may not send an operator command" },
      null,
      ...["claim", "heartbeat", "close"].map((method) => ({
        code: "unavailable",
        message: `Renderer may not call ${method}`,
      })),
      { code: "unavailable", message: "Host call failed" },
      { code: "invalid", message: "Renderer used the wrong journal" },
      { code: "stale-epoch", message: "Renderer used the wrong epoch" },
    ]);
    assertEquals(
      (await db.host.fold({ journal: "probe" })).entries.map(({ kind, payload }) => ({
        kind,
        payload,
      })),
      [{ kind: "command", payload: { command: "cancel", from: "renderer" } }],
    );
    const missing = await assertRejects(
      () => db.host.fold({ journal: "blocked" }),
      HostError,
      "Unknown journal: blocked",
    );
    assertEquals(missing.code, "not-found");
  } finally {
    host.closeDatabase();
    await db.close();
  }
});

Deno.test("the client rejects all pending calls and subsequent calls when the reply stream closes", async () => {
  let input!: ReadableStreamDefaultController<Uint8Array>;
  const host = connectHost(
    new ReadableStream({ start: (controller) => input = controller }),
    new WritableStream(),
  );
  const accept = (call: Promise<unknown>) => assertRejects(() => call, HostError, "Host channel closed");
  const pending = Promise.all([accept(host.fold({ journal })), accept(host.fold({ journal }))]);
  input.close();
  await host.closed;
  for (const error of await pending) assertEquals(error.code, "unavailable");
  await accept(host.fold({ journal }));
});

Deno.test("NDJSON recovers a large checkpoint in bounded UTF-8 pages and then tails newer entries", async () => {
  const db = await tempDb();
  try {
    const { host } = db;
    const journal = "paged";
    await host.createBead({ journal, effects: {} });
    await host.createBead({ journal: "gap", effects: {} });
    const claim = await host.claim({ journal, worker: "reader", ttlMs: 30_000 });
    assert(claim.status === "held");
    const gap = await host.claim({ journal: "gap", worker: "reader", ttlMs: 30_000 });
    assert(gap.status === "held");
    const { epoch } = claim;
    const large = "🧪".repeat(1_050_000);
    const fromClient = new TransformStream<Uint8Array, Uint8Array>();
    let largestFrame = 0;
    const fromHost = new TransformStream<Uint8Array, Uint8Array>({
      transform(frame, controller) {
        largestFrame = Math.max(largestFrame, frame.byteLength);
        assert(frame.byteLength <= MAX_FRAME_BYTES, "the encoded response must fit in the frame");
        controller.enqueue(frame);
      },
    });
    const folds: FoldRequest[] = [];
    const later = [{ name: journal }, { name: "later" }];
    const laterSeqs: number[] = [];
    let injected = false;
    const serving = serveHost(
      {
        ...host,
        async fold(request) {
          folds.push(request);
          const page = await host.fold(request);
          if (!injected && request.after === undefined && request.page) {
            injected = true;
            for (const key of [[{ name: journal }, { name: "injected" }], later]) {
              const inserted = await host.append({
                journal,
                epoch,
                entries: [{ key, kind: "state", payload: large }],
              });
              laterSeqs.push(inserted.entries[0].entry.seq);
            }
          }
          return page;
        },
      },
      fromClient.readable,
      fromHost.writable,
    );
    const client = connectHost(fromHost.readable, fromClient.writable);
    try {
      await client.hello({ protocol: HOST_PROTOCOL, worker: "reader" });
      const stored = [];
      for (const index of [1, 2, 3]) {
        const appended = await client.append({
          journal,
          epoch,
          entries: [{ key: [{ name: journal }, { name: String(index) }], kind: "state", payload: large }],
        });
        stored.push(appended.entries[0].entry);
        await host.append({
          journal: "gap",
          epoch: gap.epoch,
          entries: [{ key: [{ name: "gap" }], kind: "state", payload: index }],
        });
      }
      const through = stored[2].seq;
      const store = new JournalStore(client, journal, epoch);
      await store.checkpoint(through);
      assertEquals(
        JSON.parse(
          String(db.sql.prepare("SELECT state FROM snapshots WHERE journal = ?").get(journal)?.state),
        ),
        {
          format: SNAPSHOT_FORMAT,
        },
      );

      // Older callers may still construct the full state. The transport sends only its marker.
      await client.snapshot({
        journal,
        epoch,
        upTo: through,
        state: { format: SNAPSHOT_FORMAT, entries: stored } as unknown as Json,
      });

      await store.load();
      assertEquals(store.all(), stored);
      assertEquals(store.snapshot?.upTo, through);
      assertEquals(folds, [
        { journal, page: {} },
        { journal, after: stored[0].seq, page: { through } },
        { journal, after: stored[1].seq, page: { through } },
      ]);
      assert(
        largestFrame > MAX_FRAME_BYTES / 2,
        "byte budget splits the results even though the entry count is small",
      );

      const stop = store.watch(10);
      try {
        assertEquals(
          (await deadline(store.waitFor(later, "state"), "tail must catch the next entry")).payload,
          large,
        );
      } finally {
        stop();
      }
      assertEquals(store.errors, []);
      assertEquals(store.all().map(({ seq }) => seq), [...stored.map(({ seq }) => seq), ...laterSeqs]);
      assertEquals(folds.slice(3, 5), [
        { journal, after: through, page: {}, waitMs: 10 },
        { journal, after: laterSeqs[0], page: { through: laterSeqs[1] } },
      ]);
    } finally {
      await client.finish({ status: "done", output: null });
      await serving;
    }
  } finally {
    await db.close();
  }
});
