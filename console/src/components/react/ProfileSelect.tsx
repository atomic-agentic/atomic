import { useEffect, useState } from 'react';
import { profiles, type Profile } from '../../data/config.ts';

/**
 * Chooses which profile's resolved settings the page shows. The page renders
 * every profile's rows as static HTML, each marked `data-profile`; this shows
 * the chosen one and hides the others.
 */
export default function ProfileSelect() {
  const [profile, setProfile] = useState<Profile>('dev');
  useEffect(() => {
    document.querySelectorAll<HTMLElement>('[data-profile]').forEach((element) => {
      element.hidden = element.dataset.profile !== profile;
    });
  }, [profile]);
  return (
    <label className="profile-label">
      Profile
      <select
        className="profile-select"
        value={profile}
        onChange={(event) => setProfile(event.target.value as Profile)}
      >
        {profiles.map((name) => (
          <option key={name}>{name}</option>
        ))}
      </select>
    </label>
  );
}
