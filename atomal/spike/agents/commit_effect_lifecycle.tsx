import { type ReactNode, Suspense, use, useLayoutEffect } from "react";
import { ErrorBoundary } from "../../src/renderer/error_boundary.tsx";
import { Prompt } from "../../src/renderer/elements.tsx";

export const boundaryFailure = "commit request boundary failure";

export function CommitMarker(
  { children, onCommit }: { children?: ReactNode; onCommit: () => void },
): ReactNode {
  useLayoutEffect(() => {
    onCommit();
  }, [onCommit]);
  return children;
}

function RenderRequest({ render }: { render: () => ReactNode }): ReactNode {
  return render();
}

function Wait(
  { pending, onRender }: { pending?: Promise<void>; onRender?: () => void },
): ReactNode {
  onRender?.();
  if (pending !== undefined) use(pending);
  return null;
}

export function SuspendingRequest(
  { renderRequest, pending, onWaitRender, onVisible, onFallback }: {
    renderRequest: () => ReactNode;
    pending?: Promise<void>;
    onWaitRender?: () => void;
    onVisible: () => void;
    onFallback: () => void;
  },
): ReactNode {
  return (
    <Suspense
      fallback={
        <CommitMarker onCommit={onFallback}>
          <Prompt>waiting</Prompt>
        </CommitMarker>
      }
    >
      <RenderRequest render={renderRequest} />
      <Wait pending={pending} onRender={onWaitRender} />
      <CommitMarker onCommit={onVisible} />
    </Suspense>
  );
}

function Throw({ failed }: { failed: boolean }): null {
  if (failed) throw new Error(boundaryFailure);
  return null;
}

export function BoundedRequest({ children, failed }: { children?: ReactNode; failed: boolean }): ReactNode {
  return (
    <ErrorBoundary fallback={<Prompt>caught</Prompt>}>
      {children}
      <Throw failed={failed} />
    </ErrorBoundary>
  );
}
