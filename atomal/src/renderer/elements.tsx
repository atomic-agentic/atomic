// Request wrappers pass their scope to the host config and surface commit-phase refusals in render.

import { createElement, type ReactNode, useCallback, useEffect, useState, useSyncExternalStore } from "react";
import type { Json, Key, OutcomePayload, ResultStatus, Segment } from "../host.ts";
import {
  ASK,
  type AskProps,
  CANCEL,
  type CancelProps,
  EFFECT,
  type EffectProps,
  prepareRequest,
  PROMPT,
  RESULT,
  type ResultProps,
} from "./host_config.ts";
import { currentRuntime, currentScope, journalVersion, namedKey } from "./runtime.ts";
import { useFailure } from "./scope.tsx";

export type EffectElementProps = Omit<EffectProps, "scope" | "token"> & {
  onResult?: (outcome: { status: ResultStatus; value?: Json }) => void;
};
export type AskElementProps = Omit<AskProps, "scope" | "token">;
export type ResultElementProps = Omit<ResultProps, "scope" | "token">;

export interface CancelElementProps {
  scope: string | Segment | Segment[];
  /** An absolute key, for containers addressing a sibling scope. */
  target?: Key;
  reason?: string;
  children?: never;
}

function useRequest(
  type: typeof EFFECT | typeof ASK | typeof CANCEL | typeof RESULT,
  props: EffectProps | AskProps | CancelProps | ResultProps,
): ReactNode {
  const { container, journal } = currentRuntime();
  const [token] = useState(() => ({}));
  const { text } = prepareRequest(type, props, journal);
  const subscribe = useCallback((listen: () => void) => container.subscribeRequest(text, listen), [
    container,
    text,
  ]);
  const snapshot = useCallback(() => container.requestError(text, token), [container, text, token]);
  const error = useSyncExternalStore(subscribe, snapshot);
  if (error !== undefined) throw error;
  return createElement(type, { ...props, token });
}

/** A proposed write, keyed by its scope, name, id and attempt. */
export function Effect({ onResult, ...props }: EffectElementProps): ReactNode {
  const runtime = currentRuntime();
  const scope = currentScope();
  if (onResult !== undefined) journalVersion();
  const entry = onResult === undefined ? undefined : runtime.store.first(
    namedKey(scope, props.name, props),
    "outcome",
  );
  const [fail, rethrow] = useFailure();
  const request = useRequest(EFFECT, { ...props, scope });
  useEffect(() => {
    if (entry === undefined || onResult === undefined) return;
    const { status, value } = entry.payload as unknown as OutcomePayload;
    Promise.resolve(runtime.deliver(entry, () =>
      onResult({
        status,
        ...(value === undefined ? {} : { value }),
      }))).catch(fail);
  }, [runtime, entry, onResult]);
  rethrow();
  return request;
}

/** Opens a gate for a person to answer. */
export function Ask(props: AskElementProps): ReactNode {
  return useRequest(ASK, { ...props, scope: currentScope() });
}

/** Records a cancel command for a scope. */
export function Cancel({ scope: relative, target, ...props }: CancelElementProps): ReactNode {
  const scope = currentScope();
  const segments = typeof relative === "string"
    ? [{ name: relative }]
    : Array.isArray(relative)
    ? relative
    : [relative];
  return useRequest(CANCEL, { ...props, scope, target: target ?? [...scope, ...segments] });
}

/** Settles the enclosing scope with the given value. */
export function Result(props: ResultElementProps): ReactNode {
  return useRequest(RESULT, { ...props, scope: currentScope() });
}

/** Prompt text. */
export function Prompt({ children }: { children?: ReactNode }): ReactNode {
  return createElement(PROMPT, null, children);
}
