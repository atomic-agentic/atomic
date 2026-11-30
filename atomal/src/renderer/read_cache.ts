// React matches promises by position when it retries a suspended render. Keep the same promise
// for a key after it settles, and mark a value already in the journal fulfilled from the start.

import type { Key } from "../host.ts";
import { encodeKey } from "../keys.ts";
import type { Runtime } from "./runtime.ts";

type TrackedPromise<T> =
  & Promise<T>
  & (
    | { status: "pending" }
    | { status: "fulfilled"; value: T }
    | { status: "rejected"; reason: unknown }
  );

export function readCache<T>() {
  const runtimes = new WeakMap<Runtime, Map<string, TrackedPromise<T>>>();

  return (runtime: Runtime, key: Key, start: () => T | Promise<T>): TrackedPromise<T> => {
    const encoded = encodeKey(key);
    let cache = runtimes.get(runtime);
    if (!cache) {
      cache = new Map();
      runtimes.set(runtime, cache);
    }
    const existing = cache.get(encoded);
    if (existing) return existing;

    const result = start();
    if (!(result instanceof Promise)) {
      const fulfilled = Object.assign(Promise.resolve(result), {
        status: "fulfilled" as const,
        value: result,
      });
      cache.set(encoded, fulfilled);
      return fulfilled;
    }

    const pending = Object.assign(result, { status: "pending" as const });
    cache.set(encoded, pending);
    void pending.then(
      (value) => {
        Object.assign(pending, { status: "fulfilled", value });
      },
      (reason: unknown) => {
        Object.assign(pending, { status: "rejected", reason });
      },
    );
    return pending;
  };
}
