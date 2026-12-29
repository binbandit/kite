import type { SVGProps } from 'react';

/** The kite mark. Its seams are the K. */
export function Mark(props: SVGProps<SVGSVGElement>) {
  return (
    <svg viewBox="0 0 78 112.5" aria-hidden {...props}>
      <path fill="var(--color-flare)" d="M36.6 3.6V104L1.4 31.5z" />
      <path fill="var(--color-marigold)" d="M41.4 3.6 61 19.4 41.4 42.4z" />
      <path fill="var(--mark-side, #fff)" d="M64.2 22 76.6 31.5 61.4 72.6 43.6 49.6z" />
      <path fill="var(--color-pink)" d="M41.4 54.4 58.9 77.2 41.4 104z" />
    </svg>
  );
}
