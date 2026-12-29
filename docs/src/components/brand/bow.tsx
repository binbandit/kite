import type { SVGProps } from 'react';
import type { Cloth } from '@/lib/sections';

/** A bow from the kite's tail. */
export function Bow({ lot, ...props }: { lot: Cloth } & SVGProps<SVGSVGElement>) {
  return (
    <svg viewBox="0 0 44 28" aria-hidden className="bow" {...props}>
      <path fill={`var(--color-${lot})`} d="M22 11.5 2 2l5.5 12L2 26l20-9.5L42 26l-5.5-12L42 2z" />
      <rect x="19" y="10" width="6" height="8" fill="var(--bow-knot, var(--color-ink))" />
    </svg>
  );
}
