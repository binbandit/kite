import type { CSSProperties } from 'react';
import { useFlight } from '@/stores/flight';

/** Hand-set, so the mess looks like weather and not like a random number generator. */
const weather = [
  [-0.02, 0.03, -7],
  [0.02, -0.06, 5],
  [-0.01, 0.07, -4],
  [0, 0, 0],
  [0.03, -0.05, 8],
  [0.02, 0.06, -6],
  [0, -0.07, 4],
  [0.02, 0.05, 9],
  [0.01, -0.03, -8],
  [0.05, 0.02, 0],
];

/** The first line is loose while there are saves on the tail and straightens once they land. */
export function Headline() {
  const tidy = useFlight((state) => state.knots.every((knot) => knot.kind === 'commit'));
  return (
    <h1 aria-label="Fly messy. Land clean." data-tidy={tidy}>
      <span aria-hidden>
        {[...'Fly messy.'].map((letter, i) => (
          <span
            // biome-ignore lint/suspicious/noArrayIndexKey: the letters never move
            key={i}
            className="loose"
            style={
              {
                '--dx': `${weather[i][0]}em`,
                '--dy': `${weather[i][1]}em`,
                '--r': `${weather[i][2]}deg`,
                '--i': i,
              } as CSSProperties
            }
          >
            {letter === ' ' ? '\u00a0' : letter}
          </span>
        ))}
      </span>
      <span aria-hidden>Land clean.</span>
    </h1>
  );
}
