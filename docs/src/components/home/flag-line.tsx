import { type CSSProperties, type ReactNode, type Ref, useRef, useState } from 'react';
import { narrow, reducedMotion, useMedia } from '@/lib/media';
import { type Lot, lots } from '@/lib/palette';
import { useProgress } from '@/lib/use-progress';

const saves: { time: string; file: string; lot: Lot }[] = [
  { time: '14:02:37', file: 'handler.ts', lot: 'flare' },
  { time: '14:09:12', file: 'Modal.tsx', lot: 'marigold' },
  { time: '14:11:50', file: 'verify.ts', lot: 'flare' },
  { time: '14:26:04', file: 'README.md', lot: 'pink' },
  { time: '14:31:41', file: 'status.ts', lot: 'marigold' },
  { time: '14:33:19', file: 'handler.ts', lot: 'flare' },
  { time: '14:48:55', file: '014_events.sql', lot: 'flare' },
  { time: '15:01:26', file: 'Modal.tsx', lot: 'marigold' },
  { time: '15:07:08', file: 'webhooks.test.ts', lot: 'flare' },
  { time: '15:20:33', file: 'README.md', lot: 'pink' },
  { time: '15:24:47', file: 'status.ts', lot: 'marigold' },
];

const commits: { lot: Lot; subject: string; files: [folder: string, file: string][] }[] = [
  {
    lot: 'flare',
    subject: 'feat(webhooks): verify and store Stripe events',
    files: [
      ['src/webhooks/', 'handler.ts'],
      ['src/webhooks/', 'verify.ts'],
      ['migrations/', '014_events.sql'],
      ['tests/', 'webhooks.test.ts'],
    ],
  },
  {
    lot: 'marigold',
    subject: 'feat(checkout): show payment status in the modal',
    files: [
      ['src/checkout/', 'Modal.tsx'],
      ['src/checkout/', 'status.ts'],
    ],
  },
  { lot: 'pink', subject: 'docs: explain local webhook testing', files: [['', 'README.md']] },
];

const steps: { title: string; body: ReactNode }[] = [
  {
    title: 'You save, a lot.',
    body: (
      <>
        Run <code>kt</code> whenever you like. It takes everything you changed, skips your commit hooks and
        asks you nothing.
      </>
    ),
  },
  {
    title: 'Kite sorts it out.',
    body: (
      <>
        <code>kt land</code> reads what the saves changed and proposes commits. Files are never split, so your
        hooks and linters always see whole ones.
      </>
    ),
  },
  {
    title: 'You say yes.',
    body: 'Only then does Kite rewrite anything. Eleven saves become three commits, and the files end up exactly as you saved them.',
  },
];

const clamp01 = (n: number) => Math.min(Math.max(n, 0), 1);
const between = (p: number, from: number, to: number) => {
  const t = clamp01((p - from) / (to - from));
  return t * t * (3 - 2 * t);
};
const mix = (a: number, b: number, t: number) => a + (b - a) * t;

interface Line {
  /** Heights as percentages of the stage: where the line comes in, how far it sags, where it ends. */
  start: number;
  sag: number;
  finish: number;
  /** How far across the stage it ends, where the kite takes it over. */
  end: number;
}

const lines = {
  wide: { start: 46, sag: 14, finish: 33, end: 0.88 },
  narrow: { start: 52, sag: 6, finish: 49, end: 0.96 },
} satisfies Record<string, Line>;

const heightAt = ({ start, sag, finish, end }: Line, x: number) => {
  const u = x / end;
  return mix(start, finish, u) + 4 * u * (1 - u) * sag;
};

const path = (line: Line) =>
  Array.from({ length: 41 }, (_, i) => {
    const x = (i / 40) * line.end;
    return `${i ? 'L' : 'M'}${x * 100} ${heightAt(line, x)}`;
  }).join('');

const BANNER = { left: 0.045, step: 0.279, width: 0.257 };

/** Cut the top edge of a banner to follow the line it hangs from. */
function hang(index: number) {
  const left = BANNER.left + index * BANNER.step;
  const heights = Array.from({ length: 9 }, (_, i) => heightAt(lines.wide, left + (i / 8) * BANNER.width));
  const top = Math.min(...heights);
  const edge = heights.map((height, i) => `${(i / 8) * 100}% ${(height - top).toFixed(2)}svh`);
  return {
    left: `${left * 100}%`,
    top: `${top}%`,
    width: `${BANNER.width * 100}%`,
    minHeight: `${92 - index * 5 - top}%`,
    paddingTop: `calc(1.4rem + ${(Math.max(...heights) - top).toFixed(2)}svh)`,
    clipPath: `polygon(${edge.join(', ')}, 100% 100%, 50% calc(100% - 2.2rem), 0 100%)`,
  };
}

const lotIndex = (lot: Lot) => lots.indexOf(lot);
const placeInLot = saves.map((save, i) => saves.slice(0, i).filter((other) => other.lot === save.lot).length);

/** Put everything on the stage where it belongs at one point of the story, from 0 to 1. */
function arrange(stage: HTMLElement, line: Line, p: number) {
  const tie = between(p, 0.7, 0.82);
  stage.querySelectorAll<HTMLElement>('.flag').forEach((flag, i) => {
    const lot = lotIndex(saves[i].lot);
    const hung = between(p, i * 0.018 - 0.06, i * 0.018 + 0.03);
    const gather = between(p, 0.44 + (i % 4) * 0.015, 0.62 + (i % 4) * 0.015);
    const u = mix(
      0.045 + i * (line.end - 0.13) * 0.1,
      0.06 + lot * BANNER.step + placeInLot[i] * 0.034,
      gather,
    );
    flag.style.left = `${u * 100}%`;
    flag.style.top = `${heightAt(line, u)}%`;
    flag.style.setProperty('--dye', `${between(p, 0.3 + i * 0.008, 0.38 + i * 0.008) * 100}%`);
    flag.style.setProperty('--sway', `${mix(((i * 37) % 9) - 4, 0, gather)}deg`);
    flag.style.scale = `1 ${hung * (1 - tie * 0.25)}`;
    flag.style.opacity = String(hung * (1 - between(p, 0.74, 0.8)));
  });
  stage.querySelectorAll<HTMLElement>('.banner').forEach((banner, i) => {
    const open = between(p, 0.72 + i * 0.03, 0.82 + i * 0.03);
    banner.style.setProperty('--open', String(open));
    banner.style.visibility = open > 0.001 ? 'visible' : 'hidden';
  });
}

interface StageProps {
  ref: Ref<HTMLDivElement>;
  step: number;
  line: Line;
}

function Stage({ ref, step, line }: StageProps) {
  return (
    <div ref={ref} className="gather-stage">
      <ol className="gather-steps">
        {steps.map(({ title, body }, i) => (
          <li key={title} data-active={i === step}>
            <h3>{title}</h3>
            <p>{body}</p>
          </li>
        ))}
      </ol>
      <div className="gather-line" aria-hidden>
        <svg viewBox="0 0 100 100" preserveAspectRatio="none">
          <title>The kite's line</title>
          <path d={path(line)} />
        </svg>
        <span
          data-line-anchor
          className="gather-end"
          style={{ left: `${line.end * 100}%`, top: `${line.finish}%` }}
        />
        {saves.map((save) => (
          <div
            key={save.time}
            className="flag"
            style={{ '--lot': `var(--color-${save.lot})` } as CSSProperties}
          >
            <span>{save.file}</span>
            <time>{save.time}</time>
          </div>
        ))}
      </div>
      <div className="banners">
        {commits.map(({ lot, subject, files }, i) => (
          <div
            key={lot}
            className="banner ripstop"
            style={
              {
                '--lot': `var(--color-${lot})`,
                ...(line === lines.wide ? hang(i) : undefined),
              } as CSSProperties
            }
          >
            <p>{subject}</p>
            <ul>
              {files.map(([folder, file]) => (
                <li key={file}>
                  <span>{folder}</span>
                  {file}
                </li>
              ))}
            </ul>
          </div>
        ))}
      </div>
    </div>
  );
}

/** One point in each step where nothing is halfway: saves hung, saves sorted, commits tied. */
const stills = [0.28, 0.68, 1];

/** Saves hung on the kite's line. Scrolling dyes them by commit, gathers them and ties them together. */
export function FlagLine() {
  const section = useRef<HTMLElement>(null);
  const stage = useRef<HTMLDivElement>(null);
  const [step, setStep] = useState(0);
  const line = useMedia(narrow) ? lines.narrow : lines.wide;
  const isStill = useMedia(reducedMotion);

  useProgress(section, (p) => {
    if (!stage.current) return;
    setStep(p < 0.32 ? 0 : p < 0.7 ? 1 : 2);
    arrange(stage.current, line, p);
  });

  return (
    <section
      ref={section}
      data-flight="gather"
      data-still={isStill}
      className="gather"
      aria-labelledby="gather-title"
    >
      <h2 id="gather-title" className="sr-only">
        How saves become commits
      </h2>
      {isStill ? (
        stills.map((p, i) => (
          <Stage key={p} ref={(el) => void (el && arrange(el, line, p))} step={i} line={line} />
        ))
      ) : (
        <Stage ref={stage} step={step} line={line} />
      )}
    </section>
  );
}
