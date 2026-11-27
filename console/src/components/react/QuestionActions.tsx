import { useState } from 'react';
import { recordDecision } from '../../lib/demo-decisions.ts';

interface Props {
  choices: string[];
  defaultChoice?: string;
  canRemember: boolean;
}

export default function QuestionActions({ choices, defaultChoice, canRemember }: Props) {
  const [tone, setTone] = useState(defaultChoice ?? choices[0]);
  const [remember, setRemember] = useState(canRemember);
  return (
    <form className="action-form" onSubmit={(event) => {
      event.preventDefault();
      if (tone !== undefined) {
        recordDecision('question', { outcome: 'Answered', note: `${tone}${remember ? ' · added to sample feedback' : ''}` });
      }
    }}>
      <fieldset className="choices">
        <legend className="form-label">Answer</legend>
        {choices.map((choice) => (
          <label key={choice} className={tone === choice ? 'selected-choice' : 'choice'}>
            <input type="radio" name="tone" className="accent-input" value={choice} checked={tone === choice} onChange={() => setTone(choice)} />
            {choice}
            {choice === defaultChoice && <span className="default-note">Default</span>}
          </label>
        ))}
      </fieldset>
      {canRemember && (
        <label className="remember">
          <input type="checkbox" className="accent-input" checked={remember} onChange={(event) => setRemember(event.target.checked)} />
          Remember this answer
        </label>
      )}
      <div className="actions"><button type="submit" className="action-primary" disabled={tone === undefined}>Send answer</button></div>
    </form>
  );
}
