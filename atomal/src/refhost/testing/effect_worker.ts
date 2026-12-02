import { setTimeout as delay } from "node:timers/promises";
import { HostError } from "../../host.ts";
import { openReferenceHost } from "../sqlite_host.ts";
import { openFakeSink } from "./fake_sink.ts";

const [path, sinkPath, journal, mode, dedupesById] = Deno.args;
if (!path || !sinkPath || !journal || !mode) throw new Error("Expected paths, journal and worker mode");
const race = mode === "race";
if (!race && mode !== "effect:after-intent" && mode !== "effect:after-send") {
  throw new Error(`Unknown worker mode: ${mode}`);
}

async function retry<T>(run: () => T | Promise<T>): Promise<T> {
  const deadline = performance.now() + 5_000;
  while (true) {
    try {
      return await run();
    } catch (error) {
      if (!(error instanceof HostError && error.code === "unavailable") || performance.now() >= deadline) {
        throw error;
      }
      await delay(5);
    }
  }
}

const sink = openFakeSink(sinkPath, { name: "sink", dedupesById: dedupesById === "true", reconcile: true });
try {
  const host = await retry(() =>
    openReferenceHost({
      path,
      now: () => 100,
      tools: [sink],
      busyTimeoutMs: race ? 0 : undefined,
      failpoint: (name) => {
        if (name === mode) Deno.kill(Deno.pid, "SIGKILL");
      },
    })
  );
  try {
    const claim = await retry(() => host.claim({ journal, worker: "child", ttlMs: 10 }));
    if (claim.status !== "held") throw new Error(`Claim failed: ${claim.status}`);

    if (race) {
      const marker = Uint8Array.of(1);
      await Deno.stdout.write(marker);
      if (await Deno.stdin.read(marker) !== 1 || marker[0] !== 2) throw new Error("Start marker missing");
    }
    const result = await retry(() =>
      host.propose({
        journal,
        epoch: claim.epoch,
        key: [{ name: journal }, { name: "send" }],
        tool: { name: sink.name, binding: "target" },
        input: { journal },
      })
    );
    if (result.status !== "new") throw new Error(`Proposal did not create a request: ${result.status}`);
    await host.drain();
    if (!race) throw new Error(`Failed to hit ${mode}`);
  } finally {
    host.closeDatabase();
  }
} finally {
  sink.close();
}
