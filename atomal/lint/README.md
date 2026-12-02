# Agent lint

From `atomal/`, run `deno lint --config lint/agents.json spike/agents/smoke.tsx`. Pass agent paths explicitly.
Renderer implementation files use React state internally and belong outside this invocation.

- `atomal/rules-of-hooks` replaces Deno's React hook-order rule for agents. It checks direct calls named `use`
  followed by an uppercase letter and members with those names on `React`, React default imports and namespace
  imports. It checks calls outside components and custom hooks, within conditions, short-circuit expressions,
  loops and try/catch/finally, and after earlier returns in the same function. Calls to `use()` itself are
  exempt, including in conditions and loops. Components and hooks are recognized syntactically by name,
  anonymous default exports and callbacks passed directly to `memo` or `forwardRef`. The rule does not resolve
  shadowed names, aliases or computed member names beyond string literals. Its early-return check looks for
  return statements rather than proving which paths execute.
- `atomal/no-react-state` checks direct calls spelled `useState`, `useReducer`, or `useRef`, including named
  import aliases and calls through the `React` identifier or a default or namespace import from `"react"`. It
  matches names syntactically. It can flag a shadowed name and misses calls through assignments, destructuring
  and dynamic property names.
- `atomal/duplicate-scope-name` compares literal names and literal or omitted IDs and attempts among the
  immediate JSX element children of an element or fragment. Direct children of `Sequence`, `Parallel` and
  `Race` use their literal React keys instead. String and number IDs and keys compare after conversion to
  strings. The rule skips spread props and identities with computed values. It does not trace JSX through
  render expressions, component aliases, intervening wrappers or other components. The renderer checks actual
  keys at registration.
- `atomal/retry-without-attempt` looks for a direct `useAgentState("attempt" | "retry" | "round", ...)` call.
  In the same function it flags `Scope`, `Agent`, `CodexAgent` and explicitly named containers without an
  explicit `attempt` prop, even when some of those scopes never retry. Nested functions are checked
  independently. The rule does not follow aliased hooks, computed state names, retry state in other functions
  or attempts supplied by spreads. It checks for the prop's presence. The renderer checks whether its value
  gives the retry a fresh key.
