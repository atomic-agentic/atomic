import { useState } from 'react';
import { recordDecision } from '../../lib/demo-decisions.ts';

export default function ParkActions({ cap }: { cap: number }) {
  const [tokens, setTokens] = useState(String(Math.ceil(cap * 1.5)));
  const [error, setError] = useState('');
  return (
    <form className="action-form" onSubmit={(event) => {
      event.preventDefault();
      const limit = Number(tokens);
      if (!Number.isSafeInteger(limit) || limit <= cap) {
        setError(`Enter a whole number above ${cap.toLocaleString('en-US')}.`);
        return;
      }
      recordDecision('park', { outcome: 'Released', note: `Raised the token cap to ${limit.toLocaleString('en-US')}.` });
    }}>
      <label className="form-label" htmlFor="token-cap">New token cap</label>
      <input
        id="token-cap"
        className="console-input"
        inputMode="numeric"
        value={tokens}
        aria-invalid={!!error || undefined}
        aria-describedby={error ? 'cap-error' : undefined}
        onChange={(event) => { setTokens(event.target.value); setError(''); }}
      />
      {error && <p id="cap-error" className="form-error" role="alert">{error}</p>}
      <div className="actions"><button type="submit" className="action-primary">Raise cap and release</button></div>
    </form>
  );
}
