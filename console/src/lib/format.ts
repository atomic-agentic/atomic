// Formatters for the raw values the runtime records. Times are milliseconds.

const grouped = new Intl.NumberFormat('en-US');

/** 96690 -> "96,690" */
export function count(n: number): string {
  return grouped.format(n);
}

/** 1370000 micro-dollars -> "$1.37" */
export function usd(microUsd: number): string {
  return '$' + (microUsd / 1_000_000).toFixed(2);
}

/** A whole-dollar or fractional amount -> "$5.00" */
export function dollars(amount: number): string {
  return '$' + amount.toFixed(2);
}

/** 362000 -> "6:02" */
export function elapsed(ms: number): string {
  const seconds = Math.round(ms / 1000);
  return Math.floor(seconds / 60) + ':' + String(seconds % 60).padStart(2, '0');
}

/** A time of day in UTC, "14:02:11", so a build prints the same text anywhere. */
export function clock(at: number): string {
  return new Date(at).toISOString().slice(11, 19);
}

/** Time left, to the nearest minute: "23h 48m", or "40m" under an hour. */
export function remaining(ms: number): string {
  const minutes = Math.max(0, Math.round(ms / 60_000));
  const hours = Math.floor(minutes / 60);
  return hours > 0 ? `${hours}h ${minutes % 60}m` : `${minutes}m`;
}

/** A share of a whole as a whole percent, clamped to 0..100. */
export function percent(part: number, whole: number): number {
  if (whole <= 0) return 0;
  return Math.min(100, Math.max(0, Math.round((part / whole) * 100)));
}

/** "sha256:4c1d09b7aa…e9a2f310" -> "sha256:4c1d09b7…e9a2f310" for display. */
export function shortDigest(digest: string, head = 8, tail = 8): string {
  const [scheme, hex = ''] = digest.split(':');
  if (hex.length <= head + tail) return digest;
  return `${scheme}:${hex.slice(0, head)}…${hex.slice(-tail)}`;
}
