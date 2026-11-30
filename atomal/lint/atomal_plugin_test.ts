import { assertEquals, assertThrows } from "@std/assert";
import plugin from "./atomal_plugin.ts";
import { assertNoSuppressions } from "./lint_agents.ts";

function diagnostics(source: string): string[] {
  return Deno.lint.runPlugin(plugin, "agent.tsx", source).map(({ id }) => id);
}

Deno.test("no-react-state catches bare hooks, React methods and import aliases", () => {
  const rule = "atomal/no-react-state";
  assertEquals(
    diagnostics(`
      import { useRef as ref } from "react";
      import ReactAlias from "react";
      import * as UI from "react";
      useState(0);
      React.useReducer(reduce, 0);
      ref(null);
      ReactAlias["useState"](0);
      UI.useRef(null);
    `),
    [rule, rule, rule, rule, rule],
  );
  assertEquals(
    diagnostics(`
    import { useRef as ref } from "./elsewhere.ts";
    useAgentState("phase", "work");
    React.useMemo(() => ref(), []);
  `),
    [],
  );
});

Deno.test("duplicate-scope-name compares literal sibling identities and container keys", () => {
  const rule = "atomal/duplicate-scope-name";
  assertEquals(diagnostics(`<><Scope name="loop" /><CodexAgent name={"loop"} /></>`), [rule]);
  assertEquals(
    diagnostics(`<Parent><Agent name="loop" id={2} /><Scope name="loop" id="2" /></Parent>`),
    [rule],
  );
  assertEquals(diagnostics(`<Parallel><One key="1" /><Two key={1} /></Parallel>`), [rule]);
  assertEquals(
    diagnostics(`
    <>
      <Scope name="loop" id="one" />
      <Scope name="loop" id="two" />
      <Scope name="loop" attempt={1} />
      <Scope name="loop" attempt={2} />
      <Scope name="loop" attempt={unknown} />
      <Scope name="loop" id={computed} />
      <Scope name="loop" {...props} />
      <Parallel name="parallel"><Scope key="1" name="loop" /><Scope key="2" name="loop" /></Parallel>
      <Sequence name="sequence"><One key="1" /></Sequence>
    </>
  `),
    [],
  );
});

Deno.test("retry-without-attempt checks only JSX in the function with retry state", () => {
  const rule = "atomal/retry-without-attempt";
  assertEquals(
    diagnostics(`
    function Retry() {
      const [round] = useAgentState("round", 1);
      return <Race name="try"><CodexAgent key="first" attempt={round} /></Race>;
    }
    const Again = () => {
      const tree = <Agent name="again" />;
      useAgentState("retry", 1);
      return tree;
    };
  `),
    [rule, rule],
  );
  assertEquals(
    diagnostics(`
    function Retry() {
      const [attempt] = useAgentState("attempt", 1);
      const SeparateChild = () => <Agent name="child" />;
      return <Scope name="triage" attempt={attempt}><SeparateChild /></Scope>;
    }
    function Ordinary() {
      useAgentState("phase", 0);
      return <Scope name="ordinary" />;
    }
  `),
    [],
  );
});

Deno.test("agent lint audit finds both suppression directives in comments", () => {
  assertNoSuppressions("agent.tsx", 'const value = "// deno-lint-ignore";');
  for (const directive of ["deno-lint-ignore-file", "deno-lint-ignore atomal/no-react-state"]) {
    assertThrows(
      () => assertNoSuppressions("agent.tsx", `// ${directive}\nconst value = 1;`),
      Error,
      `agent.tsx has lint suppressions: ${directive}`,
    );
  }
});
