import type { CSSProperties } from 'react';
import { Bow } from '@/components/brand/bow';
import type { Lot } from '@/lib/palette';

export interface Tie {
  id: string | number;
  /** Position along the tail, from 0 to 1. */
  at: number;
  lot: Lot;
  kind: 'save' | 'commit';
  label?: string;
}

const wave = (at: number) => 26 + Math.sin(at * 11 + 0.6) * 7;

const cord = Array.from(
  { length: 61 },
  (_, i) => `${i ? 'L' : 'M'}${(i / 60) * 100} ${wave(i / 60).toFixed(2)}`,
).join('');

/** A stretch of the kite's tail: small bows are saves, large ones are commits. */
export function Tail({ ties }: { ties: Tie[] }) {
  return (
    <div className="tail">
      <svg viewBox="0 0 100 52" preserveAspectRatio="none" aria-hidden>
        <path d={cord} />
      </svg>
      <ol>
        {ties.map(({ id, at, lot, kind, label }, i) => (
          <li
            key={id}
            data-kind={kind}
            style={
              { left: `${at * 100}%`, top: wave(at), '--tilt': `${((i * 47) % 24) - 12}deg` } as CSSProperties
            }
          >
            <Bow lot={lot} />
            {label ? <span>{label}</span> : <span className="sr-only">{kind}</span>}
          </li>
        ))}
      </ol>
    </div>
  );
}
