import { setTimeout as delay } from "node:timers/promises";
import { openReferenceHost } from "../sqlite_host.ts";
import { tickRepeatedly } from "./fixture.ts";

const [path, action, ...args] = Deno.args;
if (!path) throw new Error("Expected a SQLite database path");

const now = action === "tick" && args[1] !== undefined ? () => Number(args[1]) : undefined;
const channels = action === "post" ? { [args[0]]: { from: [args[1]] } } : undefined;
const host = openReferenceHost({ path, now, channels });
try {
  await Deno.stdout.write(Uint8Array.of(1));
  if (await Deno.stdin.read(new Uint8Array(1)) !== null) {
    if (action === "tick") {
      await tickRepeatedly(host, Number(args[0]));
    } else if (action === "post") {
      const [channel, from, ...messages] = args;
      for (const [i, message] of messages.entries()) {
        await host.post({ channel, from, message: JSON.parse(message) });
        if (i % 8 === 0) await delay(1);
      }
    } else {
      throw new Error(`Unknown worker action: ${action}`);
    }
  }
} finally {
  host.closeDatabase();
}
