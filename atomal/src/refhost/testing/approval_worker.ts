import { openReferenceHost } from "../sqlite_host.ts";
import { openFakeSink } from "./fake_sink.ts";

const [path, sinkPath, journal] = Deno.args;
if (!path || !sinkPath || !journal) throw new Error("Expected database paths and journal");

const sink = openFakeSink(sinkPath, { name: "sink", dedupesById: false });
try {
  const host = openReferenceHost({ path, now: () => 100, tools: [sink], policy: () => "allow" });
  try {
    const claim = await host.claim({ journal, worker: "child", ttlMs: 10 });
    if (claim.status !== "held") throw new Error(`Claim failed: ${claim.status}`);

    const marker = Uint8Array.of(1);
    await Deno.stdout.write(marker);
    if (await Deno.stdin.read(marker) !== 1 || marker[0] !== 2) throw new Error("Start marker missing");

    const result = await host.propose({
      journal,
      epoch: claim.epoch,
      key: [{ name: journal }, { name: "send" }],
      tool: { name: sink.name, binding: "target" },
      input: { amountCents: 20 },
    });
    if (result.status !== "new") throw new Error(`Proposal did not create a request: ${result.status}`);
    await host.drain();
  } finally {
    host.closeDatabase();
  }
} finally {
  sink.close();
}
