import { Result } from "../../src/renderer/elements.tsx";
import { Scope } from "../../src/renderer/scope.tsx";
import { useAgentState } from "../../src/renderer/state.ts";

export function ExplicitAttempts() {
  const [attempt, setAttempt] = useAgentState<1 | 2>("attempt", 1);
  return attempt === 1
    ? (
      <Scope name="triage" attempt={attempt} onDone={() => setAttempt(2)}>
        <Result value="first" />
      </Scope>
    )
    : (
      <Scope name="triage" attempt={attempt}>
        <Result value="second" />
      </Scope>
    );
}
