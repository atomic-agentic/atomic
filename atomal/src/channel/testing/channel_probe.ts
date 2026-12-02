import { HOST_PROTOCOL, HostError, type HostReply } from "../../host.ts";
import { connectHost } from "../host_client.ts";
import { line, lines } from "../wire.ts";

const journal = "probe";
const worker = "child-probe";
const epoch = 1;
const hello = { protocol: HOST_PROTOCOL, worker };

async function measure() {
  const host = connectHost(Deno.stdin.readable, Deno.stdout.writable);
  await host.hello(hello);
  const after = (await host.fold({ journal })).head;
  let foldFinished = false;
  const fold = host.fold({ journal, after, waitMs: 1_500 }).then((reply) => {
    foldFinished = true;
    return reply;
  });
  const append = () =>
    host.append({
      journal,
      epoch,
      entries: [{ key: [{ name: journal }, { name: "sample" }], kind: "state", payload: { value: 1 } }],
    });
  const start = performance.now();
  const appended = await append();
  const concurrentMs = performance.now() - start;
  const appendCameFirst = !foldFinished;
  const folded = await fold;
  const samples = [];
  for (let i = 0; i < 20; i++) {
    const start = performance.now();
    await append();
    samples.push(performance.now() - start);
  }
  const snapshot = await host.snapshot({ journal, epoch, upTo: folded.head, state: null });
  if (snapshot !== undefined) throw new Error("Snapshot did not resolve to void");
  let rejection;
  try {
    await host.append({ journal, epoch, entries: [] });
  } catch (error) {
    if (!(error instanceof HostError)) throw error;
    rejection = { code: error.code, message: error.message };
  }
  await host.finish({
    status: "done",
    output: {
      concurrentMs,
      appendCameFirst,
      appendedSeq: appended.entries[0].entry.seq,
      foldedSeq: folded.entries[0]?.seq ?? null,
      samples,
      rejection: rejection ?? null,
    },
  });
}

async function refusals() {
  const writer = Deno.stdout.writable.getWriter();
  const reader = lines(Deno.stdin.readable);
  let id = 0;
  async function call(method: string, params: unknown): Promise<HostReply> {
    // The operator calls deliberately bypass the typed renderer client.
    const text = JSON.stringify({ id: ++id, method, params });
    await writer.write(new TextEncoder().encode(text + "\n"));
    const reply = await reader.next();
    if (reply.done) throw new Error(`Channel closed before answering ${method}`);
    const parsed = JSON.parse(reply.value) as HostReply;
    if (parsed.id !== id) throw new Error(`Unexpected reply id for ${method}: ${parsed.id}`);
    return parsed;
  }
  const key = [{ name: journal }, { name: "scope" }];
  const replies = [
    await call("fold", { journal }),
    await call("hello", { ...hello, protocol: HOST_PROTOCOL + 1 }),
    await call("hello", hello),
    await call("createBead", { journal: "blocked", effects: {} }),
    await call("answer", { gateId: "missing", status: "done", by: "operator" }),
    await call("post", { channel: "test", message: "test", from: "operator" }),
    await call("ledger", journal),
    await call("command", { journal, key, command: "cancel", from: "operator" }),
    await call("command", { journal, key, command: "cancel", epoch }),
    await call("claim", { journal, worker, ttlMs: 100 }),
    await call("heartbeat", { journal, epoch, ttlMs: 100 }),
    await call("close", { journal, epoch, status: "done", result: null }),
    await call("read", { journal, connector: "named", name: "throw", args: null }),
    await call("fold", { journal: "other" }),
    await call("append", { journal, epoch: epoch + 1, entries: [] }),
  ];
  // The replies have plain JSON envelopes.
  await writer.write(line({ settled: { status: "done", output: JSON.parse(JSON.stringify(replies)) } }));
  await writer.close();
  if (!(await reader.next()).done) throw new Error("Expected the parent to close the channel");
}

await (Deno.args[0] === "measure" ? measure() : refusals());
