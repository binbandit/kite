import { useEffect, useRef, useState } from 'react';
import { matches, reducedMotion } from '@/lib/media';
import { useFlight } from '@/stores/flight';

/**
 * The sky behind the page and the kite in front of it. The 3D code loads after the page is readable;
 * until then, or without WebGL, the CSS sky underneath stands in.
 */
export function FlightCanvas() {
  const back = useRef<HTMLCanvasElement>(null);
  const front = useRef<HTMLCanvasElement>(null);
  const labels = useRef<HTMLDivElement>(null);
  const [ready, setReady] = useState(false);
  const knots = useFlight((state) => state.knots);
  const newest = knots.at(-1);

  useEffect(() => {
    let dispose: (() => void) | undefined;
    let cancelled = false;
    void import('./flight').then(({ createFlight }) => {
      if (cancelled || !back.current || !front.current || !labels.current) return;
      try {
        dispose = createFlight({
          back: back.current,
          front: front.current,
          labels: labels.current,
          still: matches(reducedMotion),
        });
        setReady(true);
      } catch {
        // No WebGL. The page is complete without the scene.
      }
    });
    return () => {
      cancelled = true;
      dispose?.();
    };
  }, []);

  return (
    <div aria-hidden className="contents" data-ready={ready}>
      <canvas ref={back} className="flight-back" />
      <canvas ref={front} className="flight-front" />
      <div ref={labels} className="flight-labels">
        {knots.map((knot) => (
          <span
            key={knot.id}
            data-knot={knot.id}
            data-kind={knot.kind}
            data-newest={knot === newest}
            style={{ opacity: 0 }}
          >
            {knot.kind === 'commit' ? knot.subject : `[kite] save ${knot.time}`}
          </span>
        ))}
      </div>
    </div>
  );
}
