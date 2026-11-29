function layer(n: string, name: string, where: string, selected = false) {
  return { n, name, where, selected };
}
type SourceKind = 'default' | 'detected' | 'file' | 'profile' | 'env';
function setting(key: string, value: string, kind: SourceKind, source: string, why: string, secret = false) {
  return { key, value, kind, source, why, secret };
}

export const layers = [
  layer('1', 'defaults', 'built into the binary'),
  layer('2', 'detected', 'this machine'),
  layer('3', 'manifest', 'atomic.yaml'),
  layer('4', 'profile', 'atomic.dev.yaml', true),
  layer('5', 'environment', 'ATOMIC_* variables'),
  layer('6', 'flags', 'this command'),
] as const;

export const settings = [
  setting(
    'model.base_url',
    'http://127.0.0.1:11434/v1',
    'detected',
    'detected',
    'A local Ollama answered and no endpoint was configured.',
  ),
  setting(
    'model.id',
    '[MODEL ID]',
    'env',
    'ATOMIC_MODEL',
    'Set in the environment, which overrides the profile.',
  ),
  setting(
    'model.api_key',
    '•••••••• (masked)',
    'env',
    'OPENAI_API_KEY',
    'Named by the profile. The value is never shown.',
    true,
  ),
  setting('database', 'sqlite, private state', 'default', 'default', 'No ATOMIC_DATABASE_URL is set.'),
  setting(
    'budget.cost_usd',
    '5.00',
    'profile',
    'atomic.dev.yaml:7',
    'The dev profile lowers the manifest value of 25.00.',
  ),
  setting('budget.tokens', '400000', 'file', 'atomic.yaml:12', 'Set in the manifest.'),
  setting('exec.runner', 'local', 'default', 'default', 'Exec commands run in this process.'),
  setting(
    'exec.connections_per_command',
    '64',
    'default',
    'default',
    'The built-in limit for a command that declares hosts.',
  ),
  setting(
    'backend_wait',
    '120',
    'env',
    'ATOMIC_BACKEND_WAIT',
    'A step waits at most two minutes for room, then the run stops unfinished.',
  ),
  setting(
    'credential_store',
    'keyring',
    'detected',
    'detected',
    'The Secret Service is available, so the operator credential stays in the OS keyring.',
  ),
] as const;

export const profiles = ['dev', 'test', 'prod'] as const;
export type Profile = (typeof profiles)[number];
type Setting = ReturnType<typeof setting>;

/** What each profile's file changes, over the dev sample above. */
const overrides: Record<Profile, Record<string, Partial<Setting>>> = {
  dev: {},
  test: {
    'budget.cost_usd': {
      value: '1.00',
      source: 'atomic.test.yaml:4',
      why: 'The test profile lowers the manifest value of 25.00.',
    },
  },
  prod: {
    'budget.cost_usd': {
      value: '25.00',
      kind: 'file',
      source: 'atomic.yaml:11',
      why: 'Set in the manifest. The prod profile does not change it.',
    },
    database: {
      value: 'postgres, URL masked',
      kind: 'env',
      source: 'ATOMIC_DATABASE_URL',
      why: 'Set in the environment for the shared server. A profile cannot choose the database.',
    },
  },
};

/** The resolved settings as `atomic config --explain --profile <name>` would list them. */
export function settingsFor(profile: Profile): Setting[] {
  return settings.map((entry) => ({ ...entry, ...overrides[profile][entry.key] }));
}

/** The file a profile's layer reads. */
export const profileFile = (profile: Profile) => `atomic.${profile}.yaml`;

export const conditions = [
  {
    state: 'Detected',
    title: 'Sandbox can start',
    note: 'bubblewrap and unprivileged user namespaces are available.',
  },
  {
    state: 'Detected',
    title: 'Operator credential enrolled',
    note: 'Gate decisions from this account will be accepted.',
  },
  {
    state: 'Not detected',
    title: 'No span exporter',
    note: 'OTEL_EXPORTER_OTLP_ENDPOINT is unset for this profile.',
  },
] as const;
