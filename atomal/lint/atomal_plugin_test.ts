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
      function Agent() {
        useState(0);
        React.useReducer(reduce, 0);
        ref(null);
        ReactAlias["useState"](0);
        UI.useRef(null);
      }
    `),
    [rule, rule, rule, rule, rule],
  );
  assertEquals(
    diagnostics(`
    import { useRef as ref } from "./elsewhere.ts";
    function Agent() {
      useAgentState("phase", "work");
      React.useMemo(() => ref(), []);
    }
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

function hookDiagnostics(source: string): string[][] {
  return Deno.lint.runPlugin(plugin, "agent.tsx", source)
    .filter(({ id }) => id === "atomal/rules-of-hooks")
    .map(({ message, range }) => [source.slice(...range), message]);
}

Deno.test("rules-of-hooks reports conditional, repeated and guarded hook calls", () => {
  const conditional = "Hook called conditionally.";
  const loop = "Hook called inside a loop.";
  const afterReturn = "Hook called after an early return.";
  const guarded = "Hook called inside try, catch or finally.";
  for (
    const [body, message, call] of [
      ['if (ready) useAgentState("phase", 0);', conditional, 'useAgentState("phase", 0)'],
      ["if (useValue()) doWork();", conditional, "useValue()"],
      ["if (ready) doWork(); else React.useValue();", conditional, "React.useValue()"],
      ["switch (state) { case 1: Tools.useValue(); }", conditional, "Tools.useValue()"],
      ['if (ready) React["useValue"]();', conditional, 'React["useValue"]()'],
      ["ready && useValue();", conditional, "useValue()"],
      ["ready || useValue();", conditional, "useValue()"],
      ["ready ?? useValue();", conditional, "useValue()"],
      ["ready ? useValue() : other;", conditional, "useValue()"],
      ["ready ? other : useValue();", conditional, "useValue()"],
      ["for (const item of items) useValue(item);", loop, "useValue(item)"],
      ["for (const key in items) useValue(key);", loop, "useValue(key)"],
      ["for (let i = 0; i < 2; i++) useValue(i);", loop, "useValue(i)"],
      ["while (ready) useValue();", loop, "useValue()"],
      ["do useValue(); while (ready);", loop, "useValue()"],
      ["if (ready) { return null; } useValue();", afterReturn, "useValue()"],
      ["{ if (ready) return; } { useValue(); }", afterReturn, "useValue()"],
      ["switch (state) { case 1: return; } useValue();", afterReturn, "useValue()"],
      ["for (const item of items) { if (item) return; } useValue();", afterReturn, "useValue()"],
      ["try { doWork(); } catch { return; } useValue();", afterReturn, "useValue()"],
      ["try { useValue(); } catch { recover(); }", guarded, "useValue()"],
      ["try { doWork(); } catch { useValue(); }", guarded, "useValue()"],
      ["try { doWork(); } finally { useValue(); }", guarded, "useValue()"],
    ]
  ) {
    assertEquals(
      hookDiagnostics(`import * as Tools from "./tools.ts"; function Agent() { ${body} }`),
      [[call, message]],
      body,
    );
  }
});

Deno.test("rules-of-hooks requires a component or custom hook", () => {
  const message = "Call hooks inside a component or custom hook.";
  for (
    const [source, call] of [
      ["useValue();", "useValue()"],
      ["function helper() { useValue(); }", "useValue()"],
      ["function Agent() { function helper() { useValue(); } }", "useValue()"],
      ["function Agent() { items.map(() => useValue()); }", "useValue()"],
      ["function Agent() { items.map(function () { useValue(); }); }", "useValue()"],
      ['import UI from "react"; class Agent { render() { UI.useValue(); } }', "UI.useValue()"],
    ]
  ) {
    assertEquals(hookDiagnostics(source), [[call, message]], source);
  }
});

Deno.test("rules-of-hooks allows unconditional hooks and gives nested components their own scope", () => {
  assertEquals(
    hookDiagnostics(`
      import * as UI from "react";
      export default function () { useValue(); }
      const Memo = UI.memo(() => UI.useValue());
      const Forwarded = React.forwardRef(() => React.useValue());
      const Agent = () => {
        function helper() { if (ready) return null; }
        items.map((item) => { if (item) return item; });
        useValue();
        if (ready) return null;
        function Child() { return useValue(); }
        const OtherChild = () => useValue();
        const useCustom = function () { return useValue(); };
        return <Child />;
      };
      function useCustom() { return useValue(); }
    `),
    [],
  );
});

Deno.test("rules-of-hooks exempts use and only recognizes hook names on supported callees", () => {
  assertEquals(
    hookDiagnostics(`
      import * as UI from "react";
      use(promise);
      function Agent() {
        if (ready) use(promise);
        for (const promise of promises) use(promise);
        if (ready) React.use(promise);
        promises.map((promise) => use(promise));
        ready && UI.use(promise);
        try { use(promise); } catch { use(other); }
        if (ready) return null;
        use(promise);
        useagent(promise);
        user(promise);
        object.useValue();
        UI[method]();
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
