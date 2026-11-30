// The journaled error boundary.
//
// React keeps a boundary's error in component state, which a recovered tree does not have: it would
// render the failed subtree again, run its reads again and deliver `onError` a second time. Here the
// error state is an `error` entry `{name, message}` under the boundary's error key, appended from the
// commit phase (`componentDidCatch`) and read at render. A boundary that finds its entry renders its
// fallback and never renders its children, live or on recovery.
//
// A boundary handles an error when it has an `onError` or a `fallback`. One with neither records the
// error and then throws it on to the next boundary up, as a `RecordedError` with the same name and
// message, so each boundary on the way records the same payload. On recovery the outermost boundary
// that handled it finds its own entry first and renders its fallback without rendering the inner
// boundaries at all.
//
// Host errors pass through to the root without being recorded or delivered.
//
// The error key is `errorKey(scope)` of the scope the boundary sits in, so a scope holds one boundary.
// A second boundary in the same scope takes an `id`, which goes on the key's last segment; two
// boundaries with one key are refused at run time.

import { Component, createElement, type ReactNode, useEffect } from "react";
import { type ErrorPayload, HostError, type Key } from "../host.ts";
import type { JournalStore } from "./journal_store.ts";
import { currentRuntime, currentScope, errorKey, journalVersion, useFailure } from "./runtime.ts";
import { useRegistration } from "./scope_registry.ts";

/** An error a boundary recorded and passed up because it had no `onError` and no `fallback`. */
export class RecordedError extends Error {
  /** The error key of the boundary that recorded it. */
  readonly key: Key;
  constructor(key: Key, payload: ErrorPayload) {
    super(payload.message);
    this.name = payload.name;
    this.key = key;
  }
}

/** What a boundary records for a thrown value. */
export function errorPayload(error: unknown): ErrorPayload {
  if (error instanceof Error) return { name: error.name, message: error.message };
  return { name: "Error", message: String(error) };
}

/** A boundary's error key: `errorKey(scope)`, with `id` on the last segment when given. */
export function boundaryKey(scope: Key, id?: string | number): Key {
  const key = errorKey(scope);
  if (id === undefined) return key;
  const last = { ...key[key.length - 1], id: String(id) };
  return [...key.slice(0, -1), last];
}

export interface ErrorBoundaryProps {
  /** Rendered once the error is recorded: a node, or a function of the recorded error. */
  fallback?: ReactNode | ((error: ErrorPayload) => ReactNode);
  /** Delivered once, through the root's delivery function, against the error entry. */
  onError?: (error: ErrorPayload) => void;
  /** Distinguishes a second boundary in the same scope. */
  id?: string | number;
  children?: ReactNode;
}

/**
 * Catches agent errors from its subtree and records them in the journal. With an `onError` or a
 * `fallback`, it renders the fallback (default: nothing) from then on, also after recovery. With
 * neither, it records the error and passes it to the next boundary up.
 */
export function ErrorBoundary({ fallback, onError, id, children }: ErrorBoundaryProps): ReactNode {
  const key = boundaryKey(currentScope(), id);
  const registered = useRegistration([{ kind: "boundary", key }]);
  if (!registered) return null;
  return createElement(
    Boundary,
    { errorKey: key, fallback, onError, handles: onError !== undefined || fallback !== undefined },
    children,
  );
}

export interface BoundaryProps {
  errorKey: Key;
  fallback?: ReactNode | ((error: ErrorPayload) => ReactNode);
  onError?: (error: ErrorPayload) => void;
  /** False: record the error, then throw it on to the next boundary up. */
  handles: boolean;
  children?: ReactNode;
}

/**
 * The boundary without registration, for callers that register its key themselves (`<Scope>` and
 * container children register their scope and boundary keys together).
 */
export function Boundary({ errorKey: key, fallback, onError, handles, children }: BoundaryProps): ReactNode {
  const runtime = currentRuntime();
  journalVersion();
  const [fail, rethrow] = useFailure();
  const recorded = runtime.store.first(key, "error");
  useEffect(() => {
    if (recorded === undefined || onError === undefined) return;
    const payload = recorded.payload as unknown as ErrorPayload;
    runtime.deliver(recorded, () => onError(payload)).catch(fail);
  }, [runtime, recorded, onError]);
  rethrow();
  if (recorded !== undefined) {
    const payload = recorded.payload as unknown as ErrorPayload;
    if (!handles) throw new RecordedError(key, payload);
    return typeof fallback === "function" ? fallback(payload) : (fallback ?? null);
  }
  return createElement(Catcher, { errorKey: key, store: runtime.store }, children);
}

interface CatcherProps {
  errorKey: Key;
  store: JournalStore;
  children?: ReactNode;
}

interface CatcherState {
  caught: boolean;
  failed: { error: unknown } | null;
}

/**
 * React's half of the boundary. It renders nothing from the moment it catches until the error
 * entry is in the store, at which point `Boundary` replaces it with the fallback. Only the entry is
 * the boundary's state: a fresh mount of this class over a recorded error never happens.
 */
class Catcher extends Component<CatcherProps, CatcherState> {
  override state: CatcherState = { caught: false, failed: null };

  static getDerivedStateFromError(): Partial<CatcherState> {
    return { caught: true };
  }

  override componentDidCatch(error: unknown): void {
    if (error instanceof HostError) {
      this.setState({ failed: { error } });
      return;
    }
    // One `error` per key: a second catch before the first entry lands gets the first one back.
    this.props.store.append([{
      key: this.props.errorKey,
      kind: "error",
      payload: { ...errorPayload(error) },
    }])
      .catch((failure) => this.setState({ failed: { error: failure } }));
  }

  override render(): ReactNode {
    // Pass host errors and failures to record an error to the next boundary.
    if (this.state.failed !== null) throw this.state.failed.error;
    return this.state.caught ? null : this.props.children;
  }
}
