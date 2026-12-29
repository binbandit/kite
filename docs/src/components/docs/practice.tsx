import { Mark } from '@/components/brand/mark';
import { Prompt } from '@/components/home/prompt';
import { useFlight } from '@/stores/flight';
import { Tail } from './tail';

/** The working model of Kite from the front page, with its tail laid flat. */
export function Practice() {
  const knots = useFlight((state) => state.knots);
  const step = Math.min(0.92 / knots.length, 0.3);

  return (
    <div className="practice not-prose">
      <div className="practice-sky">
        <Mark />
        <Tail
          ties={knots.map((knot, i) => ({
            id: knot.id,
            at: 0.05 + (i + 0.5) * step,
            lot: knot.lot,
            kind: knot.kind,
            label: knot.kind === 'commit' && knots.length <= 4 ? knot.subject : undefined,
          }))}
        />
      </div>
      <Prompt />
    </div>
  );
}
