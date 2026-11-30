import { assert, assertEquals, assertRejects } from "@std/assert";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { HostError, type HostErrorCode } from "../../host.ts";
import { openReferenceHost, type ReferenceHost, type ReferenceHostOptions } from "../sqlite_host.ts";

const tmp = fileURLToPath(new URL("../../../.tmp/", import.meta.url));
const worker = fileURLToPath(new URL("event_worker.ts", import.meta.url));

export async function withHost(
  run: (host: ReferenceHost, path: string) => Promise<void>,
  options: Omit<ReferenceHostOptions, "path"> = {},
) {
  await Deno.mkdir(tmp, { recursive: true });
  const dir = await Deno.makeTempDir({ dir: tmp, prefix: "refhost-" });
  const path = `${dir}/journal.db`;
  try {
    const host = openReferenceHost({ ...options, path });
    try {
      await run(host, path);
    } finally {
      host.closeDatabase();
    }
  } finally {
    await Deno.remove(dir, { recursive: true });
  }
}

export async function createClaimedJournal(host: ReferenceHost, journal: string, ttlMs = 100) {
  await host.createBead({ journal, effects: {} });
  const claim = await host.claim({ journal, worker: "first", ttlMs });
  assert(claim.status === "held");
  return claim.epoch;
}

export async function rejects(
  call: () => Promise<unknown>,
  code: HostErrorCode,
  message: string,
) {
  const error = await assertRejects(call, HostError);
  assertEquals([error.code, error.message], [code, message]);
}

export async function withEventWorker(
  args: string[],
  run: (start: () => Promise<void>) => Promise<void>,
) {
  const child = new Deno.Command(Deno.execPath(), {
    args: ["run", "--cached-only", "--allow-read", "--allow-write", worker, ...args],
    stdin: "piped",
    stdout: "piped",
    stderr: "inherit",
  }).spawn();
  const input = child.stdin.getWriter();
  try {
    const output = child.stdout.getReader();
    try {
      assertEquals((await output.read()).value, Uint8Array.of(1), "Worker opened the database");
    } finally {
      output.releaseLock();
    }
    await run(() => input.write(Uint8Array.of(1)));
  } finally {
    try {
      await input.close();
    } finally {
      assertEquals((await child.output()).code, 0, "Worker exited successfully");
    }
  }
}

export async function tickRepeatedly(host: ReferenceHost, count: number) {
  for (let i = 0; i < count; i++) {
    await host.tick();
    await delay(1);
  }
}
