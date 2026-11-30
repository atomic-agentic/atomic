// `<Scope>`: a named part of the journal, and a boundary for suspension and for errors.
//
// A scope is one segment of the scope path (`name`, `id`, `attempt`), its own Suspense boundary and
// its own error boundary. Everything it knows is read from the journal under its key:
//
// - It is settled when a `settle` entry exists under `settleKey(scope)`. A `<Result>` inside it
//   writes that entry, and so does a child scope that passes its result up.
// - Its error state is the `error` entry under `errorKey(scope)` (see `error_boundary.tsx`).
//
// How a result travels: a settled scope with an `onDone` has it delivered once, through the root's
// delivery function, against its `settle` entry, with the entry's `output`. A settled scope without an
// `onDone` passes its result up: it appends the same settlement under the enclosing scope's settle
// key. A container's children are the exception: the container owns their `onDone`, and they never
// pass their result up.
//
// What a settled scope renders afterwards: nothing new. Its content stays in the tree but is hidden,
// as if it had suspended for good, so a request it committed stays in force (hiding is not
// removal), nothing in it renders or starts work again, and a recovered tree mounts it hidden from
// the start without rendering its content once. The parent removes it when it is done with it.
//
// How errors travel: with an `onError`, the scope records the error, delivers it, and renders
// nothing. Without one, it records the error and throws it on to the next boundary up.
//
// A retry is new work and needs a new `attempt`. A finished scope that left the tree and is mounted
// again under the same key is refused (`DuplicateKey`), because it would find the old scope's
// settlement and do nothing.

import { createElement, type ReactNode, Suspense, use, useEffect, useState } from "react";
import type { ErrorPayload, JournalEntry, Json, Key, Segment, SettlePayload } from "../host.ts";
import { checkAuthorName, encodeKey } from "../keys.ts";
import { Boundary } from "./error_boundary.tsx";
import {
  currentRuntime,
  currentScope,
  errorKey,
  journalVersion,
  type Runtime,
  ScopeContext,
  settleKey,
} from "./runtime.ts";
import { type Slot, useRegistration, useRetirement } from "./scope_registry.ts";

export interface ScopeProps {
  name: string;
  id?: string | number;
  attempt?: number;
  /** Delivered once with the settled output. Without it, the result passes up to the enclosing scope. */
  onDone?: (output: Json) => void;
  /** Delivered once with the recorded error. Without it, the error goes to the next boundary up. */
  onError?: (error: ErrorPayload) => void;
  children?: ReactNode;
}

/** A segment from author-written parts. Throws at render on a bad name, id or attempt. */
export function scopeSegment(name: string, id?: string | number, attempt?: number): Segment {
  checkAuthorName(name);
  const segment: Segment = { name };
  if (id !== undefined) segment.id = String(id);
  if (attempt !== undefined) segment.attempt = attempt;
  encodeKey([segment]); // Checks the id and the attempt.
  return segment;
}

/** Names a scope, receives its subtree's result, and is its boundary for suspension and errors. */
export function Scope({ name, id, attempt, onDone, onError, children }: ScopeProps): ReactNode {
  const parent = currentScope();
  const scope = [...parent, scopeSegment(name, id, attempt)];
  // A new key is a new scope: remount, so no React state (an error caught, a registration) carries over.
  return createElement(
    ScopeNode,
    { key: encodeKey(scope), scope, parent, onDone, onError, passUp: onDone === undefined },
    children,
  );
}

// ---------------------------------------------------------------------------------------------------
// The machinery shared with the containers

/** The `settle` entry of a scope, if it settled. */
export function settlementOf(runtime: Runtime, scope: Key): JournalEntry | undefined {
  return runtime.store.first(settleKey(scope), "settle");
}

/** True once a scope settled or its boundary recorded an error. */
export function finished(runtime: Runtime, scope: Key): boolean {
  return settlementOf(runtime, scope) !== undefined ||
    runtime.store.first(errorKey(scope), "error") !== undefined;
}

/** The settlement to record when a result passes on to another scope: the same status, output and commit. */
export function passedOn(entry: JournalEntry): SettlePayload {
  const settled = entry.payload as unknown as SettlePayload;
  const out: SettlePayload = { status: settled.status, output: settled.output };
  if (settled.commit !== undefined) out.commit = settled.commit;
  return out;
}

/** Appends a settlement under `scope`'s settle key. The first one recorded wins. */
export function settle(runtime: Runtime, scope: Key, payload: SettlePayload): Promise<unknown> {
  return runtime.store.append([{ key: settleKey(scope), kind: "settle", payload: { ...payload } }]);
}

/**
 * A failure in the commit phase (an append the host refused), turned into an error at the next
 * render so it reaches the boundary above the calling component. Returns `fail` and a function to
 * call last in render.
 */
export function useFailure(): [fail: (error: unknown) => void, rethrow: () => void] {
  const [failure, setFailure] = useState<{ error: unknown } | null>(null);
  const fail = (error: unknown) => setFailure({ error });
  const rethrow = () => {
    if (failure !== null) throw failure.error;
  };
  return [fail, rethrow];
}

const NEVER: Promise<never> = new Promise<never>(() => {});

/** Suspends for good once the scope has settled, which hides its committed content. */
function SettledGate({ settled, children }: { settled: boolean; children?: ReactNode }): ReactNode {
  if (settled) use(NEVER);
  return children;
}

export interface ScopeNodeProps {
  scope: Key;
  parent: Key;
  onDone?: (output: Json) => void;
  onError?: (error: ErrorPayload) => void;
  /** Without an `onDone`: pass the settlement up to `parent`. False for a container's children. */
  passUp: boolean;
  children?: ReactNode;
}

/** One scope: its path segment, registration, Suspense boundary, error boundary and settlement. */
export function ScopeNode({ scope, parent, onDone, onError, passUp, children }: ScopeNodeProps): ReactNode {
  const runtime = currentRuntime();
  journalVersion();
  const settled = settlementOf(runtime, scope);
  const slots: Slot[] = [{ kind: "scope", key: scope }, { kind: "boundary", key: errorKey(scope) }];
  const registered = useRegistration(slots);
  useRetirement(registered ? slots[0] : undefined, () => finished(runtime, scope));
  const [fail, rethrow] = useFailure();

  useEffect(() => {
    if (!registered || settled === undefined) return;
    if (onDone !== undefined) {
      const output = (settled.payload as unknown as SettlePayload).output;
      runtime.deliver(settled, () => onDone(output));
    } else if (passUp) {
      settle(runtime, parent, passedOn(settled)).catch(fail);
    }
  }, [registered, settled, onDone, passUp]);

  rethrow();
  if (!registered) return null;
  return createElement(
    ScopeContext.Provider,
    { value: scope },
    createElement(
      Suspense,
      { fallback: null },
      createElement(
        Boundary,
        { errorKey: errorKey(scope), onError, handles: onError !== undefined },
        createElement(SettledGate, { settled: settled !== undefined }, children),
      ),
    ),
  );
}
