import { useRef, useState } from 'react';
import { recordDecision } from '../../lib/demo-decisions.ts';

export default function GateActions() {
  const [comment, setComment] = useState('');
  const [error, setError] = useState('');
  const field = useRef<HTMLTextAreaElement>(null);

  function reject() {
    if (comment.trim()) {
      recordDecision('approval', { outcome: 'Rejected', note: comment.trim() });
    } else {
      setError('Enter a reason to reject this proposal.');
      field.current?.focus();
    }
  }

  return (
    <div className="decision-controls">
      <label htmlFor="gate-comment" className="form-label">Comment</label>
      <textarea
        ref={field}
        id="gate-comment"
        className="comment-field"
        rows={1}
        value={comment}
        placeholder="Optional for approval. Required for rejection."
        aria-invalid={!!error || undefined}
        aria-describedby={error ? 'gate-error' : undefined}
        onChange={(event) => { setComment(event.target.value); setError(''); }}
      />
      {error && <p id="gate-error" className="form-error" role="alert">{error}</p>}
      <div className="actions">
        <button type="button" className="action-primary" onClick={() => recordDecision('approval', { outcome: 'Approved', note: comment.trim() })}>Approve</button>
        <button type="button" className="action-secondary" onClick={reject}>Reject</button>
      </div>
    </div>
  );
}
