import { setTimeout as delay } from "node:timers/promises";
import { openReferenceHost } from "../sqlite_host.ts";

const [path] = Deno.args;
if (!path) throw new Error("Expected a SQLite database path");

const journal = "journal";
const ttlMs = 300;
const host = openReferenceHost({ path });
try {
  const claim = await host.claim({ journal, worker: "child", ttlMs });
  if (claim.status !== "held") throw new Error(`Worker could not claim the journal: ${claim.status}`);

  const { epoch } = claim;
  for (let value = 0;; value++) {
    await host.append({
      journal,
      epoch,
      entries: [{ kind: "state", key: [{ name: journal }, { name: "count" }], payload: { value } }],
    });
    await host.heartbeat({ journal, epoch, ttlMs });
    await delay(20);
  }
} finally {
  host.closeDatabase();
}
