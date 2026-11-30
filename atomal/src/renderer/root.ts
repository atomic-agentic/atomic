// One concurrent React root per journal, rendering through the atomal host config.
//
// The scope path that keys are built from travels down through a React context: the root provides
// the journal as the first segment, each `<Scope>` adds one, and `<Effect>` passes the path to its
// host element. This is the simplest form of the path; the full scope and key rules come later.

import { createContext, createElement, type ReactNode, useContext } from "react";
import Reconciler from "react-reconciler";
import { ConcurrentRoot } from "react-reconciler/constants";
import type { Epoch, Host, JournalId, Json, Key, Segment, ToolRef } from "../host.ts";
import { Container, EFFECT, type EffectProps, hostConfig, type Issue, PROMPT } from "./host_config.ts";

/** The part of react-reconciler 0.33.0 this module uses. The package ships no types. */
interface ReconcilerApi {
  createContainer(
    container: Container,
    tag: number,
    hydrationCallbacks: null,
    isStrictMode: boolean,
    concurrentUpdatesByDefaultOverride: null,
    identifierPrefix: string,
    onUncaughtError: (error: unknown) => void,
    onCaughtError: (error: unknown) => void,
    onRecoverableError: (error: unknown) => void,
    onDefaultTransitionIndicator: () => void,
  ): unknown;
  updateContainer(element: ReactNode, root: unknown, parent: null, callback: null): number;
  updateContainerSync(element: ReactNode, root: unknown, parent: null, callback: null): number;
  flushSyncWork(): void;
}

const reconciler = (Reconciler as (config: unknown) => ReconcilerApi)(hostConfig);

// ---------------------------------------------------------------------------------------------------
// Scope

/** The scope path above the current component: the journal, then each enclosing scope. */
export const ScopeContext = createContext<Key | null>(null);

export interface ScopeProps extends Segment {
  children?: ReactNode;
}

/** Adds one segment to the scope path of everything inside it. */
export function Scope({ name, id, attempt, children }: ScopeProps): ReactNode {
  const parent = useScope();
  const segment: Segment = { name };
  if (id !== undefined) segment.id = id;
  if (attempt !== undefined) segment.attempt = attempt;
  return createElement(ScopeContext.Provider, { value: [...parent, segment] }, children);
}

/** The scope path of the calling component. Throws outside an atomal root. */
export function useScope(): Key {
  const scope = useContext(ScopeContext);
  if (scope === null) throw new Error("rendered outside an atomal root");
  return scope;
}

// ---------------------------------------------------------------------------------------------------
// Elements

export interface EffectElementProps {
  name: string;
  tool: ToolRef;
  input: Json;
  id?: string | number;
  attempt?: number;
}

/** A proposed write, issued once its tree commits. Keyed by its scope, name, id and attempt. */
export function Effect(props: EffectElementProps): ReactNode {
  const scope = useScope();
  const hostProps: EffectProps = { ...props, scope };
  return createElement(EFFECT, hostProps);
}

/** Prompt text. */
export function Prompt({ children }: { children?: ReactNode }): ReactNode {
  return createElement(PROMPT, null, children);
}

// ---------------------------------------------------------------------------------------------------
// Roots

export interface RootOptions {
  /** Called for each issue as it is recorded. */
  onIssue?: (issue: Issue) => void;
  /** An error no boundary caught. Default: `console.error`. */
  onUncaughtError?: (error: unknown) => void;
  /** An error a boundary caught. Default: ignored (the boundary handled it). */
  onCaughtError?: (error: unknown) => void;
  /** An error React recovered from by rendering again. Default: ignored. */
  onRecoverableError?: (error: unknown) => void;
}

export interface AtomalRoot {
  /** Schedules a render of `element` at default priority. */
  render(element: ReactNode): void;
  /** Removes the whole tree, synchronously. Every issued request in it is held. */
  unmount(): void;
  /** Resolves once every host call issued so far has settled. */
  idle(): Promise<void>;
  /** Refused proposals and failed host calls, in the order they happened. */
  readonly issues: readonly Issue[];
  readonly container: Container;
}

/** Creates the root for one journal, under the claim epoch the caller holds. */
export function createRoot(
  host: Host,
  journalId: JournalId,
  epoch: Epoch,
  options: RootOptions = {},
): AtomalRoot {
  const container = new Container(host, journalId, epoch, options.onIssue);
  const root = reconciler.createContainer(
    container,
    ConcurrentRoot,
    null,
    false,
    null,
    "",
    options.onUncaughtError ?? ((error) => console.error(error)),
    options.onCaughtError ?? (() => {}),
    options.onRecoverableError ?? (() => {}),
    () => {},
  );
  const scope: Key = [{ name: journalId }];
  return {
    render(element) {
      reconciler.updateContainer(
        createElement(ScopeContext.Provider, { value: scope }, element),
        root,
        null,
        null,
      );
    },
    unmount() {
      reconciler.updateContainerSync(null, root, null, null);
      reconciler.flushSyncWork();
    },
    idle: () => container.idle(),
    get issues() {
      return container.issues;
    },
    container,
  };
}
