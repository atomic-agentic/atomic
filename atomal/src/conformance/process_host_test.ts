// The conformance cases for the journal and claims, run against a host in another process over the
// newline-delimited JSON channel (`channel/process_host.ts`).
//
// With `ATOMIC_HOST_BIN` set to an `atomic` binary, the host is `atomic __atomic-host-spike --db
// <path>`. Otherwise it is the reference host run as a process (`refhost/stdio_host.ts`), which
// checks the adapter and the cases themselves with no Rust build.
//
//   ATOMIC_HOST_BIN=target/debug/atomic deno test --allow-run --allow-read --allow-write \
//     --allow-env src/conformance/process_host_test.ts

import { fileURLToPath } from "node:url";
import { spawnHost } from "../channel/process_host.ts";
import type { Host, Operator } from "../host.ts";
import { hostConformance } from "./host_conformance.ts";

const tmp = fileURLToPath(new URL("../../.tmp/", import.meta.url));
const config = fileURLToPath(new URL("../../deno.json", import.meta.url));
const stdioHost = fileURLToPath(new URL("../refhost/stdio_host.ts", import.meta.url));
const binary = Deno.env.get("ATOMIC_HOST_BIN");

/** Cases of the served groups that this host is known to fail, by behavior, with the reason. */
const skip: Record<string, string> = {};

function command(path: string): string[] {
  if (binary) return [binary, "__atomic-host-spike", "--db", path];
  const cached = Deno.env.get("DENO_DIR") ? ["--cached-only"] : [];
  return [
    Deno.execPath(),
    "run",
    ...cached,
    "--config",
    config,
    "--allow-read",
    "--allow-write",
    stdioHost,
    path,
  ];
}

hostConformance({
  name: binary ? "atomic-sqlite-process" : "reference-sqlite-process",
  serves: new Set(["journal", "claims"]),
  skip: new Set(Object.keys(skip)),
  async create() {
    await Deno.mkdir(tmp, { recursive: true });
    const dir = await Deno.makeTempDir({ dir: tmp, prefix: "process-conformance-" });
    const path = `${dir}/journal.db`;
    const processes: ReturnType<typeof spawnHost>[] = [];

    function connect(): Host & Operator {
      const process = spawnHost(command(path));
      processes.push(process);
      return process.host;
    }

    async function close() {
      try {
        const results = await Promise.all(processes.map((process) => process.shutdown()));
        for (const { status, stderr } of results) {
          if (!status.success) throw new Error(`The host process failed (${status.code}): ${stderr}`);
        }
      } finally {
        await Deno.remove(dir, { recursive: true });
      }
    }

    return {
      host: connect(),
      open() {
        return Promise.resolve(connect());
      },
      close,
    };
  },
});
