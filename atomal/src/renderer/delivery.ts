import type { DeliveryPayload, Host, JournalEntry, Json } from "../host.ts";
import { hostIdentity } from "./host_retry.ts";
import type { JournalStore } from "./journal_store.ts";
import type { Deliver } from "./runtime.ts";

let activeDelivery: DeliveryPayload | undefined;

export function currentDelivery(): DeliveryPayload | undefined {
  return activeDelivery;
}

function collectSets(callback: () => void): DeliveryPayload["sets"] {
  const previous = activeDelivery;
  const delivery: DeliveryPayload = { sets: [] };
  try {
    activeDelivery = delivery;
    callback();
    return delivery.sets;
  } finally {
    activeDelivery = previous;
  }
}

// Roots using the same host and claim can share a delivery in flight. Different claims must be able
// to make progress independently of an old holder. The host enforces uniqueness across holders.
interface PendingDelivery {
  promise: Promise<void>;
  followers: Set<JournalStore>;
}

const pendingByHost = new WeakMap<Host, Map<string, PendingDelivery>>();

export function createDeliverer(store: JournalStore): Deliver {
  const host = hostIdentity(store.host);
  const pending = pendingByHost.get(host) ?? new Map<string, PendingDelivery>();
  pendingByHost.set(host, pending);
  // A root computes the next state update from this store's committed delivery.
  let tail: Promise<void> | undefined;

  return (entry: JournalEntry, callback: () => void) => {
    if (store.deliveryFor(entry.seq)) return Promise.resolve();
    const id = JSON.stringify([store.journal, store.epoch, entry.seq]);
    const waiting = pending.get(id);
    if (waiting) {
      waiting.followers.add(store);
      return waiting.promise;
    }

    const { promise, resolve, reject } = Promise.withResolvers<void>();
    const followers = new Set<JournalStore>();
    pending.set(id, { promise, followers });
    const previous = tail;
    tail = promise;
    async function record() {
      try {
        if (previous) await previous;
        const existing = store.deliveryFor(entry.seq);
        if (existing) {
          for (const follower of followers) follower.apply([existing]);
          return;
        }

        let sets: DeliveryPayload["sets"];
        try {
          sets = collectSets(callback);
        } catch (error) {
          sets = [];
          console.error("Agent callback threw", error);
        }

        // JournalStore applies the host's recorded entry, even when our payload lost a race.
        const recorded = await store.append([{
          key: entry.key,
          kind: "delivery",
          payload: { sets } as unknown as Json,
          answers: entry.seq,
        }]);
        for (const follower of followers) follower.apply(recorded);
      } finally {
        if (tail === promise) tail = undefined;
        pending.delete(id);
      }
    }
    void record().then(resolve, reject);
    return promise;
  };
}
