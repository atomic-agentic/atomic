// What every part of the renderer shares: the runtime one root carries, the contexts that carry it
// and the scope path down the tree, the reserved keys the renderer writes under, and the errors it
// throws into boundaries.
//
// Reads and waits are plain functions built on `use()`, so they may sit in conditionals and loops.
// They find their place through `use(ScopeContext)` and `use(RuntimeContext)`, which React allows
// anywhere in render, not only at the top of a component.

import { createContext, createElement, type ReactNode, use, useState } from "react";
import type { Epoch, Host, JournalEntry, JournalId, Key, Segment } from "../host.ts";
import type { Container } from "./host_config.ts";
import type { JournalStore } from "./journal_store.ts";

// ---------------------------------------------------------------------------------------------------
// The runtime of one root

/**
 * Test and chaos hooks the renderer calls at fixed points. Every hook is optional; a missing hook is
 * a no-op. Chaos mode implements these; nothing else may depend on them.
 */
export interface ChaosHooks {
  /**
   * Called by a read or wait before it hands back a value that is already recorded. Returning a
   * promise makes the read suspend on it once, as if the value had not arrived yet.
   */
  beforeRead?(key: Key): Promise<void> | undefined;
}

/**
 * Resolves once a delivery answering `entry.seq` is in the store, now or already recorded.
 * Rejects with the error that stopped its append. Call it from the commit phase only.
 */
export type Deliver = (entry: JournalEntry, callback: () => void) => Promise<void>;

/** One root's runtime: one journal, under the claim epoch the root holds. */
export interface Runtime {
  readonly host: Host;
  readonly journal: JournalId;
  readonly epoch: Epoch;
  /** The folded journal: what the renderer reads results, state and settlements from. */
  readonly store: JournalStore;
  /** The host config's container: request instances and the issues their host calls raised. */
  readonly container: Container;
  readonly deliver: Deliver;
  readonly chaos: ChaosHooks;
}

export const RuntimeContext = createContext<Runtime | null>(null);

/**
 * Changes every time the store applies new entries, so a component that reads it with `use()`
 * re-renders when the journal moves. The update is scheduled at default priority, never in a
 * transition.
 */
export const JournalVersionContext = createContext(0);

/** The scope path above the current component: the journal, then each enclosing scope. */
export const ScopeContext = createContext<Key | null>(null);

/** The runtime of the calling component's root. May be called conditionally. Throws outside a root. */
export function currentRuntime(): Runtime {
  const runtime = use(RuntimeContext);
  if (runtime === null) throw new Error("rendered outside an atomal root");
  return runtime;
}

/** The scope path of the calling component. May be called conditionally. Throws outside a root. */
export function currentScope(): Key {
  const scope = use(ScopeContext);
  if (scope === null) throw new Error("rendered outside an atomal root");
  return scope;
}

/** Subscribes the calling component to the journal, so it re-renders when new entries arrive. */
export function journalVersion(): number {
  return use(JournalVersionContext);
}

/**
 * Adds one segment to the scope path of everything inside it, and nothing else: no boundary, no
 * settlement. The building block of `<Scope>` and the containers, and a test helper.
 */
export function ScopePath({ segment, children }: { segment: Segment; children?: ReactNode }): ReactNode {
  const parent = currentScope();
  return createElement(ScopeContext.Provider, { value: [...parent, segment] }, children);
}

// ---------------------------------------------------------------------------------------------------
// Reserved keys
//
// Names beginning with `$` belong to the renderer. Every entry the renderer writes about a scope
// rather than about one named read or request goes under one of these keys.

/** A scope's settlement (`settle` entry): `<Result>`, or an agent settling. */
export function settleKey(scope: Key): Key {
  return [...scope, { name: "$settle" }];
}

/** A scope's error boundary state (`error` entry). */
export function errorKey(scope: Key): Key {
  return [...scope, { name: "$error" }];
}

/** One `useAgentState` value (`state` entries) in a scope. */
export function stateKey(scope: Key, name: string): Key {
  return [...scope, { name: "$state", id: name }];
}

/** A `<Parallel>` admitting one child (`admission` entry). `child` is the child's scope name. */
export function admissionKey(scope: Key, child: string): Key {
  return [...scope, { name: "$admit", id: child }];
}

/**
 * The marker an `<Advance>` records when it first commits (a `read` entry with a null value), so its
 * delivery has an entry to answer.
 */
export function advanceKey(scope: Key, name: string): Key {
  return [...scope, { name: "$advance", id: name }];
}

/** One Codex turn of the agent whose scope is `agent`. Turns are numbered from 1. */
export function turnKey(agent: Key, turn: number): Key {
  return [...agent, { name: "$turn", id: String(turn) }];
}

/** The key of a named read, wait or request in a scope. */
export function namedKey(
  scope: Key,
  name: string,
  opts: { id?: string | number; attempt?: number } = {},
): Key {
  const segment: Segment = { name };
  if (opts.id !== undefined) segment.id = String(opts.id);
  if (opts.attempt !== undefined) segment.attempt = opts.attempt;
  return [...scope, segment];
}

// ---------------------------------------------------------------------------------------------------
// Errors the renderer throws into boundaries

/** Turns a commit-phase rejection into an error on the caller's next render. */
export function useFailure(): [fail: (error: unknown) => void, rethrow: () => void] {
  const [failure, setFailure] = useState<{ error: unknown } | null>(null);
  const fail = (error: unknown) => setFailure({ error });
  const rethrow = () => {
    if (failure !== null) throw failure.error;
  };
  return [fail, rethrow];
}

/** The host refused a request whose tool, binding or input changed under a key it already recorded. */
export class EffectConflict extends Error {
  override name = "EffectConflict";
  constructor(readonly key: Key, message: string) {
    super(message);
  }
}

/** Two scopes or two requests with the same key under one parent. Never a silent collision. */
export class DuplicateKey extends Error {
  override name = "DuplicateKey";
  constructor(readonly key: Key, message: string) {
    super(message);
  }
}

/** Agent code used something the renderer does not allow (for example `<Activity>`). */
export class NotAllowed extends Error {
  override name = "NotAllowed";
}
