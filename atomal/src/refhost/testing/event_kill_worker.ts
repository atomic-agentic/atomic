import { setTimeout as delay } from "node:timers/promises";
import { HostError } from "../../host.ts";
import { openReferenceHost, type ReferenceHost } from "../sqlite_host.ts";
import {
  channel,
  channels,
  type EventStep,
  longSleep,
  retryLocked,
  runEventAgent,
  type TimerObservation,
} from "./event_agent.ts";

export function timerLog(dir: string, worker: string): string {
  return `${dir}/${worker}.timers.jsonl`;
}

function logTimer(file: Deno.FsFile, observation: TimerObservation) {
  const line = new TextEncoder().encode(`${JSON.stringify(observation)}\n`);
  let written = 0;
  while (written < line.length) {
    const bytes = file.writeSync(line.subarray(written));
    if (bytes === 0) throw new Error("Timer log stopped accepting bytes");
    written += bytes;
  }
  file.syncSync();
}

async function drain(
  host: ReferenceHost,
  worker: string,
  plans: Map<string, EventStep[]>,
  ttlMs: number,
  stopped: () => boolean,
  onTimer: (observation: TimerObservation) => void,
) {
  while (plans.size > 0 && !stopped()) {
    let nextExpiry = Infinity;
    for (const [journal, plan] of plans) {
      if (stopped()) return;
      try {
        const claim = await retryLocked(() => host.claim({ journal, worker, ttlMs }));
        if (claim.status === "busy") {
          nextExpiry = Math.min(nextExpiry, claim.leaseUntil);
          continue;
        }
        if (claim.status === "held") {
          await runEventAgent(host, journal, claim.epoch, plan, { ttlMs, stopped, onTimer });
        }
      } catch (error) {
        if (!(error instanceof HostError && error.code === "stale-epoch")) throw error;
      }
      plans.delete(journal);
    }
    if (plans.size > 0 && !stopped()) await delay(Math.max(10, Math.min(ttlMs, nextExpiry - Date.now())));
  }
}

async function work(
  host: ReferenceHost,
  worker: string,
  plans: Map<string, EventStep[]>,
  ttlMs: number,
  log: string,
  probe?: string,
) {
  using audit = Deno.openSync(log, { write: true, append: true });
  let finished = false;
  const stopped = () => finished;
  const onTimer = (observation: TimerObservation) => logTimer(audit, observation);
  const running = [
    drain(host, worker, plans, ttlMs, stopped, onTimer).finally(() => finished = true),
  ];
  if (probe !== undefined) {
    running.push(
      drain(host, worker, new Map([[probe, [longSleep(probe)]]]), ttlMs, stopped, onTimer).catch((error) => {
        finished = true;
        throw error;
      }),
    );
  }
  for (const result of await Promise.allSettled(running)) {
    if (result.status === "rejected") throw result.reason;
  }
}

async function post(host: ReferenceHost, count: number) {
  for (let message = 1; message <= count; message++) {
    await retryLocked(() => host.post({ channel, from: "poster", message }));
    if (message < count) await delay(65);
  }
}

if (import.meta.main) {
  const [path, mode, ...args] = Deno.args;
  const host = await retryLocked(() => openReferenceHost({ path, channels, busyTimeoutMs: 20 }));
  try {
    if (mode === "--post") {
      await post(host, Number(args[0]));
    } else if (mode === "--drain") {
      const [worker, plans, ttlMs, log, probe] = args;
      await work(
        host,
        worker,
        new Map(JSON.parse(plans) as [string, EventStep[]][]),
        Number(ttlMs),
        log,
        probe,
      );
    } else {
      throw new Error(`Unknown event kill worker mode: ${mode}`);
    }
  } finally {
    host.closeDatabase();
  }
}
