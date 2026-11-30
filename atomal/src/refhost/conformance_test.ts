import { fileURLToPath } from "node:url";
import { hostConformance } from "../conformance/host_conformance.ts";
import type { EffectTool, Json } from "../host.ts";
import { openReferenceHost } from "./sqlite_host.ts";

const tmp = fileURLToPath(new URL("../../.tmp/", import.meta.url));

hostConformance({
  name: "reference-sqlite",
  serves: new Set(["journal", "claims", "timers", "signals", "commands", "effects", "asks"]),
  async create({ channels }) {
    await Deno.mkdir(tmp, { recursive: true });
    const dir = await Deno.makeTempDir({ dir: tmp, prefix: "conformance-" });
    const path = `${dir}/journal.db`;
    const connections = new AsyncDisposableStack();
    let now = 1_000;
    const sends: { operationId: string; input: Json }[] = [];
    const tools: EffectTool[] = ["conformance-tool", "conformance-other-tool"].map((name, index) => {
      const receipts = new Map<string, { input: Json }>();
      return {
        name,
        dedupesById: true,
        send(operationId, _binding, input) {
          if (index === 0) sends.push({ operationId, input });
          // Count every send, even when the tool returns the receipt from its first delivery.
          const receipt = receipts.get(operationId) ?? { input };
          receipts.set(operationId, receipt);
          return Promise.resolve(receipt.input);
        },
      };
    });

    function connect() {
      const host = openReferenceHost({
        path,
        now: () => now,
        tools,
        ...(channels ? { channels } : {}),
      });
      connections.defer(async () => {
        try {
          await host.drain();
        } finally {
          host.closeDatabase();
        }
      });
      return host;
    }

    async function close() {
      try {
        await connections.disposeAsync();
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
        async deliveries() {
          return [...sends];
        },
        close,
      };
    } catch (error) {
      await close();
      throw error;
    }
  },
});
