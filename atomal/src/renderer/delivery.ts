import type { DeliveryPayload, Host, JournalEntry, Json } from "../host.ts";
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
const pendingByHost = new WeakMap<Host, Map<string, Set<JournalStore>>>();

export function createDeliverer(store: JournalStore): Deliver {
  const pending = pendingByHost.get(store.host) ?? new Map<string, Set<JournalStore>>();
  pendingByHost.set(store.host, pending);

  return (entry: JournalEntry, callback: () => void) => {
    if (store.deliveryFor(entry.seq)) return;
    const id = JSON.stringify([store.journal, store.epoch, entry.seq]);
    const waiting = pending.get(id);
    if (waiting) {
      waiting.add(store);
      return;
    }

    const followers = new Set<JournalStore>();
    pending.set(id, followers);
    void (async () => {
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
    })().finally(() => {
      pending.delete(id);
    }).catch((error) => {
      console.error("Failed to append callback delivery", error);
    });
  };
}
