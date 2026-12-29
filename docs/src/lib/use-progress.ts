import { type RefObject, useEffect, useEffectEvent } from 'react';

const clamp01 = (n: number) => Math.min(Math.max(n, 0), 1);

/**
 * Report how far a section has scrolled, once per frame while it moves. Tall sections go from 0 when
 * their top reaches the top of the screen to 1 when their bottom reaches the bottom. Others go from 0
 * when they come into view to 1 when they are centred.
 */
export function useProgress(ref: RefObject<HTMLElement | null>, onChange: (progress: number) => void) {
  const report = useEffectEvent(onChange);

  useEffect(() => {
    let frame = 0;
    const measure = () => {
      frame = 0;
      const box = ref.current?.getBoundingClientRect();
      if (!box) return;
      const spare = box.height - innerHeight;
      report(
        spare > innerHeight * 0.5
          ? clamp01(-box.top / spare)
          : clamp01((innerHeight - box.top) / (innerHeight / 2 + box.height / 2)),
      );
    };
    const queue = () => {
      frame ||= requestAnimationFrame(measure);
    };
    measure();
    addEventListener('scroll', queue, { passive: true });
    addEventListener('resize', queue);
    return () => {
      cancelAnimationFrame(frame);
      removeEventListener('scroll', queue);
      removeEventListener('resize', queue);
    };
  }, [ref]);
}
