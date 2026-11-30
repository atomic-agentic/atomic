// The request and prompt elements agent code renders. Each is a thin component over a host element
// in `host_config.ts`: it reads the scope path from context and passes it down as a prop, because
// the host config cannot read React context.

import { createElement, type ReactNode } from "react";
import type { Json, ToolRef } from "../host.ts";
import { EFFECT, type EffectProps, PROMPT } from "./host_config.ts";
import { currentScope } from "./runtime.ts";

export interface EffectElementProps {
  name: string;
  tool: ToolRef;
  input: Json;
  id?: string | number;
  attempt?: number;
}

/** A proposed write, issued once its tree commits. Keyed by its scope, name, id and attempt. */
export function Effect(props: EffectElementProps): ReactNode {
  const scope = currentScope();
  const hostProps: EffectProps = { ...props, scope };
  return createElement(EFFECT, hostProps);
}

/** Prompt text. */
export function Prompt({ children }: { children?: ReactNode }): ReactNode {
  return createElement(PROMPT, null, children);
}
