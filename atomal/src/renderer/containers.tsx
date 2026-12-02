// `<Sequence>` and `<Parallel limit>`: containers whose children are each a scope and a boundary.
//
// A component cannot read its own React key, but a container can read the keys of the elements it is
// given, so each child's scope is named by its element's `key`. A child with no key, or two children
// with one key, is a `DuplicateKey` error, thrown at render into the boundary above the container.
// The container owns each child element's `onDone` and `onError`: they are taken off the element,
// delivered through the root's delivery function against the child's `settle` or `error` entry, and
// a child's result never passes further up on its own.
//
// Where a container keeps its progress: with a `name` (and optional `id` and `attempt`), a container
// is a scope of its own, and its children are scopes inside it. Without one, it lives in the
// enclosing scope: its children are scopes there, and what it settles is the enclosing scope. Two
// unnamed containers in one scope are refused, as they would share their progress.
//
// Nothing about progress lives in React state. A sequence waits for each child's settlement and
// any associated `onDone` delivery. Which children a parallel admitted are the `admission` entries under
// `admissionKey(scope, key)`. A recovered tree reads both back from the journal and starts where the
// last run stopped.

import {
  cloneElement,
  createElement,
  isValidElement,
  type ReactElement,
  type ReactNode,
  useEffect,
  useRef,
  useState,
} from "react";
import type { AdmissionPayload, ErrorPayload, Json, Key, SettlePayload } from "../host.ts";
import { checkAuthorName, encodeKey } from "../keys.ts";
import {
  admissionKey,
  currentRuntime,
  currentScope,
  DuplicateKey,
  journalVersion,
  NotAllowed,
  ScopeContext,
} from "./runtime.ts";
import { finished, passedOn, ScopeNode, scopeSegment, settle, settlementOf, useFailure } from "./scope.tsx";
import { type Slot, useRegistration } from "./scope_registry.ts";

/** Props every container takes. */
export interface ContainerProps {
  /** Makes the container a scope of its own, so other code can address its children. */
  name?: string;
  id?: string | number;
  /** A retried container takes a new attempt, so it gets a fresh scope. */
  attempt?: number;
  children?: ReactNode;
}

/** The props a container reads off each child element. */
interface ChildCallbacks {
  onDone?: (output: Json) => void;
  onError?: (error: ErrorPayload) => void;
}

interface Child {
  key: string;
  element: ReactElement<ChildCallbacks>;
}

/** The children of a container, in order, each with its scope name. Throws on a missing or repeated key. */
function childrenOf(children: ReactNode, scope: Key, container: string): Child[] {
  const out: Child[] = [];
  const seen = new Set<string>();
  const visit = (node: ReactNode) => {
    if (node === null || node === undefined || typeof node === "boolean") return;
    if (Array.isArray(node)) {
      node.forEach(visit);
      return;
    }
    if (!isValidElement<ChildCallbacks>(node)) {
      throw new TypeError(`<${container}> children must be elements, each with a key`);
    }
    if (node.key === null) {
      throw new DuplicateKey(scope, `a child of <${container}> in ${encodeKey(scope)} has no key`);
    }
    if (seen.has(node.key)) {
      throw new DuplicateKey(
        [...scope, { name: node.key }],
        `two children of <${container}> in ${encodeKey(scope)} have the key "${node.key}"`,
      );
    }
    checkAuthorName(node.key);
    seen.add(node.key);
    out.push({ key: node.key, element: node });
  };
  visit(children);
  return out;
}

function childScope(scope: Key, child: Child): Key {
  return [...scope, { name: child.key }];
}

/** One child of a container: its own scope and boundary, with the element's callbacks taken off it. */
function ContainerChild({ scope, child }: { scope: Key; child: Child }): ReactNode {
  const { onDone, onError } = child.element.props;
  const element = onDone === undefined && onError === undefined
    ? child.element
    : cloneElement(child.element, { onDone: undefined, onError: undefined });
  return createElement(ScopeNode, {
    scope: childScope(scope, child),
    parent: scope,
    onDone,
    onError,
    passUp: false,
  }, element);
}

/** Where a container keeps its progress, and what it registers. */
interface Place {
  /** The container's scope: its own when named, the enclosing one otherwise. */
  scope: Key;
  /** The enclosing scope. */
  parent: Key;
  named: boolean;
}

function placeOf(props: ContainerProps): Place {
  const parent = currentScope();
  if (props.name === undefined) {
    if (props.id !== undefined || props.attempt !== undefined) {
      throw new TypeError("a container takes an id or an attempt only with a name");
    }
    return { scope: parent, parent, named: false };
  }
  return { scope: [...parent, scopeSegment(props.name, props.id, props.attempt)], parent, named: true };
}

function slotsOf(place: Place): Slot[] {
  const container: Slot = { kind: "container", key: place.scope };
  return place.named ? [{ kind: "scope", key: place.scope }, container] : [container];
}

function renderChildren(place: Place, kids: Child[]): ReactNode {
  return createElement(
    ScopeContext.Provider,
    { value: place.scope },
    kids.map((child) => createElement(ContainerChild, { key: child.key, scope: place.scope, child })),
  );
}

// ---------------------------------------------------------------------------------------------------
// <Sequence>

export interface SequenceProps extends ContainerProps {
  /**
   * Delivered once with the last child's output. Needs a `name`: an unnamed sequence settles the
   * enclosing scope, whose result belongs to that scope. Without it, a named sequence passes its
   * result up to the enclosing scope.
   */
  onDone?: (output: Json) => void;
}

/**
 * Renders its keyed children one after another, each in its own scope. A child starts after the
 * previous child's settlement and any `onDone` delivery are recorded. The sequence settles with
 * its last child's settlement once any `onDone` delivery for that child is recorded. Settled
 * children stay mounted and hidden, so what they committed stays in force; on recovery they mount
 * hidden and their content never renders again.
 *
 * A child whose error was delivered to its `onError` has no settlement, so the sequence stays on it
 * until the parent stops rendering the sequence.
 */
export function Sequence(props: SequenceProps): ReactNode {
  const place = placeOf(props);
  if (!place.named && props.onDone !== undefined) {
    throw new NotAllowed(
      "an unnamed <Sequence> settles its enclosing scope; give it a name to take an onDone",
    );
  }
  return createElement(
    SequenceBody,
    { key: encodeKey(place.scope), place, onDone: props.onDone },
    props.children,
  );
}

function SequenceBody(
  { place, onDone, children: given }: { place: Place; onDone?: (output: Json) => void; children?: ReactNode },
): ReactNode {
  const runtime = currentRuntime();
  journalVersion();
  const kids = childrenOf(given, place.scope, "Sequence");
  const registered = useRegistration(slotsOf(place));
  const [fail, rethrow] = useFailure();

  const current = kids.findIndex((child) => {
    const settled = settlementOf(runtime, childScope(place.scope, child));
    return settled === undefined ||
      (child.element.props.onDone !== undefined && runtime.store.deliveryFor(settled.seq) === undefined);
  });
  const last = kids.length > 0 && current === -1
    ? settlementOf(runtime, childScope(place.scope, kids[kids.length - 1]))
    : undefined;
  const own = settlementOf(runtime, place.scope);

  // Every child settled and its callback was delivered if present.
  useEffect(() => {
    if (!registered || last === undefined || own !== undefined) return;
    settle(runtime, place.scope, passedOn(last)).catch(fail);
  }, [registered, last, own]);

  // A named sequence's own settlement: delivered to its onDone, or passed up.
  useEffect(() => {
    if (!registered || !place.named || own === undefined) return;
    if (onDone !== undefined) {
      const output = (own.payload as unknown as SettlePayload).output;
      runtime.deliver(own, () => onDone(output)).catch(fail);
    } else {
      settle(runtime, place.parent, passedOn(own)).catch(fail);
    }
  }, [registered, own, onDone]);

  rethrow();
  if (!registered) return null;
  return renderChildren(place, current === -1 ? kids : kids.slice(0, current + 1));
}

// ---------------------------------------------------------------------------------------------------
// <Parallel>

export interface ParallelProps extends ContainerProps {
  /** At most this many children run at once. Default: no limit. */
  limit?: number;
}

/**
 * Renders at most `limit` children at once, each in its own scope. A child runs once an `admission`
 * entry for it is recorded, and stays admitted; a child that settled, or whose boundary recorded an
 * error, frees its place, and the next child in order is admitted. Admissions are appended from the
 * commit phase and read back from the journal, so a recovered parallel renders exactly the children
 * it had admitted.
 *
 * A parallel has no result of its own: each child's result goes to that child's `onDone`, and the
 * parallel never settles a scope.
 */
export function Parallel(props: ParallelProps): ReactNode {
  const place = placeOf(props);
  const limit = props.limit ?? Infinity;
  if (limit !== Infinity && !(Number.isSafeInteger(limit) && limit >= 1)) {
    throw new TypeError(`<Parallel> limit must be a positive integer, not ${limit}`);
  }
  if ((props as { onDone?: unknown }).onDone !== undefined) {
    throw new NotAllowed("a <Parallel> has no result of its own; put onDone on its children");
  }
  return createElement(ParallelBody, { key: encodeKey(place.scope), place, limit }, props.children);
}

function ParallelBody(
  { place, limit, children: given }: { place: Place; limit: number; children?: ReactNode },
): ReactNode {
  const runtime = currentRuntime();
  journalVersion();
  const kids = childrenOf(given, place.scope, "Parallel");
  const registered = useRegistration(slotsOf(place));
  const [fail, rethrow] = useFailure();
  // Not state: only stops a second append while one is in flight, and asks for a render after it.
  const inFlight = useRef<{ skipped: boolean } | null>(null);
  const [, rerender] = useState(0);

  const admitted = (child: Child) =>
    runtime.store.first(admissionKey(place.scope, child.key), "admission") !== undefined;
  const running = kids.filter((child) =>
    admitted(child) && !finished(runtime, childScope(place.scope, child))
  );
  const free = Math.max(0, limit - running.length);
  const next = kids.filter((child) => !admitted(child)).slice(0, free).map((child) => child.key);
  const nextText = next.join("\n");

  useEffect(() => {
    if (!registered || next.length === 0) return;
    if (inFlight.current !== null) {
      inFlight.current.skipped = true;
      return;
    }
    const flight = { skipped: false };
    inFlight.current = flight;
    const entries = next.map((child) => {
      const payload: AdmissionPayload = { child };
      return { key: admissionKey(place.scope, child), kind: "admission" as const, payload: { ...payload } };
    });
    runtime.store.append(entries).catch(fail).finally(() => {
      inFlight.current = null;
      if (flight.skipped) rerender((n) => n + 1);
    });
  }, [registered, nextText]);

  rethrow();
  if (!registered) return null;
  return renderChildren(place, kids.filter(admitted));
}
