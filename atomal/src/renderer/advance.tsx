import { useLayoutEffect, useMemo } from "react";
import { encodeKey } from "../keys.ts";
import type { JournalStore } from "./journal_store.ts";
import { advanceKey, currentRuntime, currentScope } from "./runtime.ts";

export interface AdvanceProps {
  name: string;
  set: () => void;
  id?: string | number;
  attempt?: number;
}

const marking = new WeakMap<JournalStore, Set<string>>();

/** Records a marker on commit and delivers its state changes through the journal. */
export function Advance({ name, set, id, attempt }: AdvanceProps): null {
  const runtime = currentRuntime();
  const scope = currentScope();
  const { key, text } = useMemo(() => {
    const key = advanceKey(scope, name);
    const segment = id === undefined ? key[key.length - 1] : { name: "$id", id: String(id) };
    if (id !== undefined) key.push(segment);
    if (attempt !== undefined) segment.attempt = attempt;
    return { key, text: encodeKey(key) };
  }, [scope, name, id, attempt]);

  useLayoutEffect(() => {
    const { store, deliver } = runtime;
    const recorded = store.first(key, "read");
    if (recorded) {
      deliver(recorded, set);
      return;
    }

    const pending = marking.get(store) ?? new Set<string>();
    if (pending.has(text)) return;
    pending.add(text);
    marking.set(store, pending);
    void store.append([{ key, kind: "read", payload: { value: null } }]).then(([marker]) => {
      deliver(marker, set);
    }).finally(() => {
      pending.delete(text);
    }).catch((error) => {
      console.error("Failed to advance agent state", error);
    });
  }, [runtime, key, text, set]);
  return null;
}
