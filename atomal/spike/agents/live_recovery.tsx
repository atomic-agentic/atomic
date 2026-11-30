import { type ReactNode, Suspense, useLayoutEffect } from "react";
import { Advance } from "../../src/renderer/advance.tsx";
import { Prompt } from "../../src/renderer/elements.tsx";
import { step } from "../../src/renderer/reads.ts";
import { useAgentState } from "../../src/renderer/state.ts";

export const TURNS = 1_000;

interface Props {
  onRead: (turn: number) => void;
  onCommit: () => void;
}

function Finished({ turn, first, onCommit }: { turn: number; first: number; onCommit: () => void }) {
  useLayoutEffect(onCommit, [onCommit]);
  return <Prompt>{`completed ${turn} turns, first result ${first}`}</Prompt>;
}

function Turns({ onRead, onCommit }: Props): ReactNode {
  const [turn, setTurn] = useAgentState<number>("turn", 0);
  // The completed tree still uses the oldest read, so recovery needs the prefix as well as the
  // latest state. Each iteration has one step result in place of a model turn.
  const id = turn < TURNS ? turn : 0;
  const value = step("turn", () => {
    onRead(id);
    return Promise.resolve(id + 1);
  }, { id });
  return turn < TURNS
    ? <Advance name="next" id={turn} set={() => setTurn(value)} />
    : <Finished turn={turn} first={value} onCommit={onCommit} />;
}

export function RecoveryAgent(props: Props): ReactNode {
  return (
    <Suspense fallback={null}>
      <Turns {...props} />
    </Suspense>
  );
}
