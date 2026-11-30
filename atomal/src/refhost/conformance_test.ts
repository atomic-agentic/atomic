import { fileURLToPath } from "node:url";
import { hostConformance } from "../conformance/host_conformance.ts";
import type { EffectTool } from "../host.ts";
import { openReferenceHost } from "./sqlite_host.ts";

const tmp = fileURLToPath(new URL("../../.tmp/", import.meta.url));

hostConformance({
  name: "reference-sqlite",
  serves: new Set(["journal", "claims", "timers", "signals", "commands", "effects", "asks"]),
  async create({ channels }) {
    await Deno.mkdir(tmp, { recursive: true });
    const dir = await Deno.makeTempDir({ dir: tmp, prefix: "conformance-" });
    const path = `${dir}/journal.db`;
    const connections = new DisposableStack();
    let now = 1_000;
    // The suite's effects name this tool. It accepts any input and returns it.
    const tool: EffectTool = {
      name: "conformance-tool",
      dedupesById: true,
      send: (_operationId, _binding, input) => Promise.resolve(input),
    };

    function connect() {
      const host = openReferenceHost({
        path,
        now: () => now,
        tools: [tool],
        ...(channels ? { channels } : {}),
      });
      connections.defer(() => host.closeDatabase());
      return host;
    }

    async function close() {
      try {
        connections.dispose();
      } finally {
        await Deno.remove(dir, { recursive: true });
      }
    }

    try {
      return {
        host: connect(),
        async open() {
          return connect();
        },
        setNow(ms) {
          now = ms;
        },
        close,
      };
    } catch (error) {
      await close();
      throw error;
    }
  },
});
