// Run-time detection of two scopes that would share a key in one root.
//
// A scope's key is its parent's key plus its own segment, and everything it records (its settlement,
// its boundary's error, its requests and reads) hangs off that key. Two scopes with the same key
// under one parent would silently share all of it, so the renderer refuses the second one.
//
// Registration happens in the commit phase (a layout effect), never in render: React renders
// components that never commit, and StrictMode renders twice and mounts, unmounts and mounts again.
// A component that registers renders nothing below it until its registration succeeds, so a
// duplicate's subtree never commits and never issues a request under the shared key.
//
// Three kinds of slot are registered:
//
// - `scope`: a `<Scope>`, a container's child, or a named container.
// - `boundary`: an error boundary's error key, so two boundaries never share an error entry.
// - `container`: the scope a container keeps its progress in, so two unnamed containers in one
//   scope do not share admissions and settlements.
//
// A retry is also caught here. A scope that finished (it settled, or its boundary recorded an
// error) and then left the tree is retired: mounting the same key again in the same root means a
// retry without a new `attempt`, which would find the old scope's settlement and do nothing. The
// retirement is noted from a passive effect's cleanup, because React keeps passive effects when a
// Suspense boundary hides committed content (it only clears layout effects), and it is checked a
// microtask later, so an unmount and a mount in one commit (a remount, or StrictMode's double
// mount) is not a retry. Retirement is held in memory: it covers one process, and a recovered root
// starts with none.

import { useEffect, useLayoutEffect, useState } from "react";
import type { Key } from "../host.ts";
import { encodeKey } from "../keys.ts";
import { currentRuntime, DuplicateKey, type Runtime } from "./runtime.ts";

export type SlotKind = "scope" | "boundary" | "container";

export interface Slot {
  kind: SlotKind;
  key: Key;
}

function slotText(slot: Slot): string {
  return `${slot.kind} ${encodeKey(slot.key)}`;
}

function describe(slot: Slot): string {
  const what = slot.kind === "scope"
    ? "two scopes"
    : slot.kind === "boundary"
    ? "two error boundaries"
    : "two containers";
  return `${what} with the key ${encodeKey(slot.key)} under one parent`;
}

/** The live and retired slots of one root. */
export class ScopeRegistry {
  readonly #live = new Map<string, object>();
  readonly #retired = new Set<string>();

  /**
   * Registers every slot for `owner`, or none of them. Returns the error to throw when a slot is
   * already held by another owner, or was retired.
   */
  register(slots: readonly Slot[], owner: object): DuplicateKey | undefined {
    for (const slot of slots) {
      const text = slotText(slot);
      const holder = this.#live.get(text);
      if (holder !== undefined && holder !== owner) {
        return new DuplicateKey(slot.key, `${describe(slot)}: give each its own name, id or key`);
      }
      if (this.#retired.has(text)) {
        return new DuplicateKey(
          slot.key,
          `the scope ${encodeKey(slot.key)} already finished and left the tree; a retry needs a new attempt`,
        );
      }
    }
    for (const slot of slots) this.#live.set(slotText(slot), owner);
    return undefined;
  }

  unregister(slots: readonly Slot[], owner: object): void {
    for (const slot of slots) {
      const text = slotText(slot);
      if (this.#live.get(text) === owner) this.#live.delete(text);
    }
  }

  /**
   * A scope left the tree (or may have: StrictMode and remounts also come here). A microtask later,
   * if nothing holds the slot and the scope had finished, the key is retired.
   */
  retire(slot: Slot, finished: () => boolean): void {
    const text = slotText(slot);
    queueMicrotask(() => {
      if (!this.#live.has(text) && finished()) this.#retired.add(text);
    });
  }

  /** True while a component holds the slot. */
  isLive(slot: Slot): boolean {
    return this.#live.has(slotText(slot));
  }

  /** True once the slot was retired. */
  isRetired(slot: Slot): boolean {
    return this.#retired.has(slotText(slot));
  }
}

const registries = new WeakMap<Runtime, ScopeRegistry>();

/** The registry of a root, created on first use. */
export function registryFor(runtime: Runtime): ScopeRegistry {
  let registry = registries.get(runtime);
  if (registry === undefined) {
    registry = new ScopeRegistry();
    registries.set(runtime, registry);
  }
  return registry;
}

/**
 * Registers `slots` from a layout effect and returns true once they are held by this component.
 * Until then the caller renders nothing below it. A slot held by another component, or retired,
 * makes the calling component throw `DuplicateKey` at its next render, so the error reaches the
 * boundary above the caller and the duplicate's subtree never commits.
 */
export function useRegistration(slots: readonly Slot[]): boolean {
  const registry = registryFor(currentRuntime());
  const text = slots.map(slotText).join("\n");
  const [state, setState] = useState<{ text: string; error?: DuplicateKey } | null>(null);
  useLayoutEffect(() => {
    const owner = {};
    const error = registry.register(slots, owner);
    if (error !== undefined) {
      setState({ text, error });
      return;
    }
    setState((s) => (s !== null && s.text === text && s.error === undefined ? s : { text }));
    return () => registry.unregister(slots, owner);
  }, [registry, text]); // `text` stands for `slots`.
  if (state !== null && state.text === text && state.error !== undefined) throw state.error;
  return state !== null && state.text === text;
}

/**
 * Retires `slot` when the calling component leaves the tree, if `finished()` is then true. Pass
 * `undefined` until the slot is registered.
 */
export function useRetirement(slot: Slot | undefined, finished: () => boolean): void {
  const registry = registryFor(currentRuntime());
  const text = slot === undefined ? "" : slotText(slot);
  useEffect(() => {
    if (slot === undefined) return;
    return () => registry.retire(slot, finished);
  }, [registry, text]); // `finished` reads the journal under this same key.
}
