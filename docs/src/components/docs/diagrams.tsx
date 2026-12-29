import type { ReactNode } from 'react';
import type { Lot } from '@/lib/palette';
import { Tail, type Tie } from './tail';

const work: [at: number, lot: Lot][] = [
  [0.05, 'flare'],
  [0.15, 'marigold'],
  [0.25, 'flare'],
  [0.35, 'pink'],
  [0.45, 'marigold'],
  [0.65, 'flare'],
  [0.75, 'marigold'],
  [0.85, 'marigold'],
  [0.95, 'flare'],
];

const tie = (kind: Tie['kind'], pieces: [at: number, lot: Lot][]): Tie[] =>
  pieces.map(([at, lot]) => ({ id: at, at, lot, kind }));
const commits = (...ties: [at: number, lot: Lot, label: string][]): Tie[] =>
  ties.map(([at, lot, label]) => ({ id: at, at, lot, kind: 'commit', label }));

const landed = commits(
  [0.15, 'flare', 'feat(webhooks): verify and store events'],
  [0.5, 'marigold', 'feat(checkout): show payment status'],
  [0.85, 'pink', 'docs: explain local testing'],
);

/** Two topics over two sittings, so every commit has room for its message. */
const sittings: typeof work = work.map(([at, lot]) => [at, lot === 'pink' ? 'flare' : lot]);

const coarse = commits(
  [0.25, 'flare', 'feat(webhooks): verify and store events'],
  [0.75, 'marigold', 'feat(checkout): show payment status'],
);

const fine = commits(
  [0.12, 'flare', 'feat(webhooks): verify events'],
  [0.38, 'marigold', 'feat(checkout): add status modal'],
  [0.65, 'flare', 'feat(webhooks): store events'],
  [0.89, 'marigold', 'fix(checkout): keep modal open'],
);

function Diagram({
  caption,
  rows,
}: {
  caption: string;
  rows: [title: ReactNode, note: string, ties: Tie[]][];
}) {
  return (
    <figure className="diagram not-prose">
      <dl>
        {rows.map(([title, note, ties]) => (
          <div key={note}>
            <dt>
              <b>{title}</b>
              {note}
            </dt>
            <dd>
              <Tail ties={ties} />
            </dd>
          </div>
        ))}
      </dl>
      <figcaption>{caption}</figcaption>
    </figure>
  );
}

export const LandDiagram = () => (
  <Diagram
    caption="A colour is one piece of work. Landing turns nine saves into three commits, one per piece."
    rows={[
      ['While you work', 'Nine saves', tie('save', work)],
      [
        <>
          After <code>kt land</code>
        </>,
        'Three commits',
        landed,
      ],
    ]}
  />
);

export const GranularityDiagram = () => (
  <Diagram
    caption="The same nine saves, with a long pause after the fifth. Only coarse ignores the pause."
    rows={[
      ['Your saves', 'Two sittings', tie('save', sittings)],
      ['coarse', 'By topic, fewest commits', coarse],
      ['fine', 'By topic, within each sitting', fine],
      ['per-save', 'Every save, with a real message', tie('commit', sittings)],
    ]}
  />
);
