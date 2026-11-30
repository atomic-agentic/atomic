import React, { useCallback, useMemo } from "react";
import type { DeliveryPayload, Json, Key, StatePayload } from "../host.ts";
import { keyEquals } from "../keys.ts";
import { currentDelivery } from "./delivery.ts";
import type { JournalStore } from "./journal_store.ts";
import { currentRuntime, currentScope, journalVersion, stateKey } from "./runtime.ts";

type StateValue = { found: false; value?: never } | { found: true; value: Json };

export function stateValue(store: JournalStore, key: Key): StateValue {
  const state = store.last(key, "state");
  const entries = store.all();
  for (let i = entries.length - 1; i >= 0; i--) {
    const entry = entries[i];
    if (state && entry.seq <= state.seq) break;
    if (entry.kind !== "delivery") continue;
    const sets = (entry.payload as unknown as DeliveryPayload).sets;
    const set = sets.findLast((set) => keyEquals(set.key, key));
    if (set) return { found: true, value: set.value };
  }
  return state ? { found: true, value: (state.payload as unknown as StatePayload).value } : { found: false };
}

// The pinned React 19.2 reconciler installs its async dispatcher for the render loop and restores
// it before commit. React exposes no public phase check, including for class renders.
const reactInternals = (React as unknown as {
  __CLIENT_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE: { A: unknown };
}).__CLIENT_INTERNALS_DO_NOT_USE_OR_WARN_USERS_THEY_CANNOT_UPGRADE;

export function useAgentState<T extends Json>(
  name: string,
  init: T,
): [T, (next: T | ((prev: T) => T)) => void] {
  const { store } = currentRuntime();
  const scope = currentScope();
  journalVersion();
  const key = useMemo(() => stateKey(scope, name), [scope, name]);
  const state = stateValue(store, key);
  const set = useCallback((next: T | ((prev: T) => T)) => {
    if (reactInternals.A !== null) throw new Error("useAgentState cannot set state during render");
    const delivery = currentDelivery();
    let value: T;
    if (typeof next === "function") {
      const staged = delivery?.sets.findLast((set) => keyEquals(set.key, key));
      const current = staged ? { found: true, value: staged.value } : stateValue(store, key);
      value = next(current.found ? current.value as T : init);
    } else {
      value = next;
    }
    if (delivery) {
      delivery.sets.push({ key, value });
    } else {
      void store.append([{ key, kind: "state", payload: { value } satisfies StatePayload }]).catch(
        (error) => {
          console.error("Failed to append agent state", error);
        },
      );
    }
  }, [store, key, init]);
  return [state.found ? state.value as T : init, set];
}
