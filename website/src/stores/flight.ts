import { create } from 'zustand';
import type { Lot } from '@/lib/palette';

export interface Save {
  kind: 'save';
  id: number;
  time: string;
  file: string;
  lot: Lot;
}

export interface Commit {
  kind: 'commit';
  id: number;
  lot: Lot;
  subject: string;
  saves: Save[];
}

export type Knot = Save | Commit;

export type Tone = 'prompt' | 'ok' | 'info' | 'dim' | 'plain' | 'err';

export interface LogLine {
  id: number;
  tone: Tone;
  text: string;
}

interface FlightState {
  /** Oldest first, like the tail: the newest knot is the free end. */
  knots: Knot[];
  /** Set while `kt land` waits for a yes or no. */
  plan: Commit[] | null;
  /** The saves behind the last land. Kite keeps one marker, so this holds one land. */
  marker: Save[] | null;
  log: LogLine[];
  /** Counts every command, so the kite can feel a tug on the line. */
  tugs: number;
  run: (input: string) => void;
}

const work: { file: string; lot: Lot }[] = [
  { file: 'src/webhooks/handler.ts', lot: 'flare' },
  { file: 'src/checkout/Modal.tsx', lot: 'marigold' },
  { file: 'src/webhooks/verify.ts', lot: 'flare' },
  { file: 'README.md', lot: 'pink' },
  { file: 'src/checkout/status.ts', lot: 'marigold' },
  { file: 'tests/webhooks.test.ts', lot: 'flare' },
];

const subjects: Record<Lot, string[]> = {
  flare: [
    'feat(webhooks): verify and store Stripe events',
    'feat(webhooks): replay missed events on boot',
    'fix(webhooks): ignore duplicate event ids',
  ],
  marigold: [
    'feat(checkout): show payment status in the modal',
    'fix(checkout): keep the modal open on retry',
    'refactor(checkout): move status text into one place',
  ],
  pink: [
    'docs: explain local webhook testing',
    'docs: list the supported events',
    'docs: add a checkout walkthrough',
  ],
};

const MAX_KNOTS = 16;
const MAX_LOG = 40;

let nextId = 1;
let worked = 0;
let landed = 0;

const isSave = (knot: Knot): knot is Save => knot.kind === 'save';

const clock = (date: Date) => date.toTimeString().slice(0, 8);

function tieSave(date: Date): Save {
  const { file, lot } = work[worked++ % work.length];
  return { kind: 'save', id: nextId++, time: clock(date), file, lot };
}

function planLand(saves: Save[]): Commit[] {
  const groups = Map.groupBy(saves, (save) => save.lot);
  return Array.from(groups, ([lot, group]) => ({
    kind: 'commit',
    id: nextId++,
    lot,
    subject: subjects[lot][landed % subjects[lot].length],
    saves: group,
  }));
}

const count = (n: number, noun: string) => `${n} ${noun}${n === 1 ? '' : 's'}`;

const line = (tone: Tone, text: string): LogLine => ({ id: nextId++, tone, text });

/** Seeds are timed from a fixed instant so the server and the browser render the same page. */
const seedSaves = Array.from({ length: 7 }, (_, i) =>
  tieSave(new Date(2026, 0, 1, 14, 2 + i * 9, (37 + i * 23) % 60)),
);

export const useFlight = create<FlightState>()((set, get) => ({
  knots: seedSaves,
  plan: null,
  marker: null,
  log: [
    line('prompt', 'kt go stripe-webhooks'),
    line('ok', 'Created stripe-webhooks from origin/main'),
    ...seedSaves.slice(-2).flatMap(() => [line('prompt', 'kt'), line('dim', 'saved 1 file')]),
  ],
  tugs: 0,
  run: (input) => {
    const command = input.trim().replace(/\s+/g, ' ');
    const { knots, plan, marker } = get();
    const saves = knots.filter(isSave);

    const finish = (change: Partial<FlightState>, ...lines: LogLine[]) =>
      set((state) => ({
        ...change,
        tugs: state.tugs + 1,
        log: [
          ...state.log,
          plan ? line('info', `Rewrite history? [y/N]: ${command}`) : line('prompt', command),
          ...lines,
        ].slice(-MAX_LOG),
      }));

    const land = (commits: Commit[], ...lines: LogLine[]) => {
      landed++;
      finish(
        {
          knots: [...knots.filter((knot) => !isSave(knot)), ...commits].slice(-MAX_KNOTS),
          marker: saves,
          plan: null,
        },
        ...lines,
      );
    };

    if (plan) {
      if (/^y(es)?$/i.test(command))
        return land(plan, line('ok', 'Landed - review, then kt publish or kt pr'));
      return finish({ plan: null }, line('err', 'Aborted - no history changed'));
    }

    switch (command) {
      case '':
        return;
      case 'kt':
        if (knots.length >= MAX_KNOTS)
          return finish({}, line('info', 'This demo tail is full. Try kt land.'));
        return finish({ knots: [...knots, tieSave(new Date())] }, line('dim', 'saved 1 file'));
      case 'kt land':
      case 'kt land -y':
      case 'kt land --yes': {
        if (saves.length === 0)
          return finish({}, line('dim', 'nothing to land - create saves with `kt` first'));
        const commits = planLand(saves);
        const summary = line(
          'info',
          `Plan: ${count(saves.length, 'save')} → ${count(commits.length, 'commit')}`,
        );
        const steps = commits.map((commit, i) => line('plain', `  ${i + 1}. ${commit.subject}`));
        if (command !== 'kt land')
          return land(commits, summary, ...steps, line('ok', 'Landed - review, then kt publish or kt pr'));
        return finish({ plan: commits }, summary, ...steps);
      }
      case 'kt undo': {
        const top = knots.at(-1);
        if (top && isSave(top))
          return finish(
            { knots: knots.slice(0, -1) },
            line('ok', `Undid [kite] save ${top.time} - your changes are back in the working tree`),
          );
        if (marker)
          return finish(
            {
              knots: [
                ...knots.filter((knot) => isSave(knot) || !knot.saves.some((save) => marker.includes(save))),
                ...marker,
              ],
              marker: null,
            },
            line('ok', 'Restored pre-land saves'),
          );
        return finish({}, line('info', 'Nothing to undo - no quicksave on top and no land recorded'));
      }
      case 'kt publish':
      case 'kt push':
        return finish({}, line('ok', 'Published stripe-webhooks'));
      default:
        return finish({}, line('plain', 'This demo knows kt, kt land, kt undo and kt publish.'));
    }
  },
}));
