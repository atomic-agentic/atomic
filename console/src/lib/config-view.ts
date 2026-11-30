// SPDX-License-Identifier: Apache-2.0
//
// The Configuration screen's records, as the console's read API gives them:
// `GET /api/v0/config` and `?profile=<name>`, in the shape `atomic config
// --json` prints, each value already masked and redacted. The page shows
// them as text and holds nothing else.

export interface Setting {
  setting: string;
  value: unknown;
  source: string;
}

export interface Configuration {
  project: string;
  profile: string | null;
  profiles: string[];
  settings: Setting[];
  notes: string[];
}

/** A value as the page shows it: a string as written, anything else as JSON. */
export function valueText(value: unknown): string {
  if (value === null || value === undefined) return 'not set';
  return typeof value === 'string' ? value : JSON.stringify(value);
}

/** The layer a source names, for its marker. */
export function sourceKind(source: string): 'default' | 'detected' | 'file' | 'profile' | 'env' | 'flag' {
  if (source.startsWith('default')) return 'default';
  if (source.startsWith('detected')) return 'detected';
  if (source.startsWith('environment')) return 'env';
  if (source.startsWith('flag ')) return 'flag';
  if (/(^|\/)atomic\.(?!local\.)[a-z0-9_-]+\.yaml:\d+$/.test(source)) return 'profile';
  return 'file';
}

/** The settings whose name, value or source holds `query`, ignoring case. */
export function matching(settings: Setting[], query: string): Setting[] {
  const q = query.trim().toLowerCase();
  if (q === '') return settings;
  return settings.filter((s) => `${s.setting} ${valueText(s.value)} ${s.source}`.toLowerCase().includes(q));
}

/** The API path for a profile's settings: the process's own with none chosen. */
export function configPath(profile: string | null): string {
  return profile === null ? '/api/v0/config' : `/api/v0/config?profile=${encodeURIComponent(profile)}`;
}
