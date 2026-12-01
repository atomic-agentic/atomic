// Sizes and offsets as class names, not style attributes: the console is
// served under a Content-Security-Policy without 'unsafe-inline', which
// blocks every style attribute. src/styles/geometry.css holds one rule for
// each whole percent and each nesting depth these return.

/** A share, clamped to 0..100 and rounded to a whole percent. */
function whole(value: number): number {
  return Number.isFinite(value) ? Math.min(100, Math.max(0, Math.round(value))) : 0;
}

/** The deepest nesting geometry.css indents for. */
export const MAX_DEPTH = 8;

/** A bar placed `start`% from the left and `width`% wide. */
export function placed(start: number, width: number): string {
  return `at-${whole(start)} wide-${whole(width)}`;
}

/** A bar `height`% tall. */
export function tall(height: number): string {
  return `tall-${whole(height)}`;
}

/** A meter `used`% full. */
export function used(share: number): string {
  return `used-${whole(share)}`;
}

/** An indent of `depth` levels, from 0 to MAX_DEPTH. */
export function depth(level: number): string {
  return `depth-${Number.isFinite(level) ? Math.min(MAX_DEPTH, Math.max(0, Math.round(level))) : 0}`;
}
