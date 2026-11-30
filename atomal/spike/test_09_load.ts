import { spike, tempDb } from "./harness.ts";
import { runMultiRootWorker } from "./testing/multi_root_worker.ts";

// Budget for openRoot and the first completed render, allowing for scheduling under load.
const RECOVERY_LIMIT_MS = 5_000;
const WORKER_LIMIT_MS = 180_000; // Also covers building the journal through 1,000 live iterations.

spike(9, "recover a 1,000-turn journal with and without a snapshot", async () => {
  const db = await tempDb();
  try {
    await db.host.createBead({ journal: "history", effects: {} });
    console.log(`recovery budget declared before the run: ${RECOVERY_LIMIT_MS} ms`);
    await runMultiRootWorker({ mode: "recovery", db: db.path, limitMs: RECOVERY_LIMIT_MS }, WORKER_LIMIT_MS);
  } finally {
    await db.close();
  }
});

spike(9, "several workers append results under the epoch check", async () => {}, {
  blocked:
    "measured on the host side by refhost/load_test.ts; wired here once the append-rate work is merged",
});
