import { type ReactNode, Suspense, use } from "react";
import { Cancel, Prompt, Result } from "../../src/renderer/elements.tsx";
import { Scope } from "../../src/renderer/scope.tsx";

function Wait(
  { pending, onRender }: { pending: Promise<void> | undefined; onRender?: () => void },
): ReactNode {
  onRender?.();
  if (pending !== undefined) use(pending);
  return null;
}

interface DiscardProps {
  pending: Promise<void>;
  onRequestsRender: () => void;
  onWaitRender: () => void;
}

function Requests({ onRender }: { onRender: () => void }): ReactNode {
  onRender();
  return (
    <>
      <Cancel scope="discarded" />
      <Result value="discarded" />
    </>
  );
}

export function Discarded({ pending, onRequestsRender, onWaitRender }: DiscardProps): ReactNode {
  return (
    <Suspense fallback={<Prompt>waiting</Prompt>}>
      <Requests onRender={onRequestsRender} />
      <Wait pending={pending} onRender={onWaitRender} />
    </Suspense>
  );
}

export function Hideable({ pending }: { pending?: Promise<void> }): ReactNode {
  return (
    <Scope name="branch">
      <Cancel scope="loser" />
      <Wait pending={pending} />
    </Scope>
  );
}

export function KeyedCancel({ reactKey, scope }: { reactKey: string; scope: string }): ReactNode {
  return <Cancel key={reactKey} scope={scope} reason={reactKey} />;
}
