import type { Lot } from '@/lib/palette';
import type { Commit, Knot } from '@/stores/flight';

export const SAVE_SIZE = 0.15;
export const COMMIT_SIZE = 0.3;

const LONGEST = 2.3;
const FIRST = 0.36;

interface Spring {
  value: number;
  speed: number;
  target: number;
}

/** One bow on the tail. Saves stay alive inside their commit so `kt undo` can bring them back out. */
export interface Bow {
  id: number;
  lot: Lot;
  phase: number;
  size: number;
  along: Spring;
  scale: Spring;
  /** The commit this save is folding into, if any. */
  into: number | null;
  /** Untied: shrinks away and is then forgotten. */
  gone: boolean;
}

const spring = (value: number, target = value): Spring => ({ value, speed: 0, target });

function settle(s: Spring, dt: number, stiffness: number, damping: number) {
  s.speed += ((s.target - s.value) * stiffness - s.speed * damping) * dt;
  s.value += s.speed * dt;
}

const phaseOf = (id: number) => (id * 0.618034) % 1;

/** Keeps the bows on the tail in step with the history in the store. */
export class Knots {
  readonly bows = new Map<number, Bow>();
  readonly length = spring(1.6);

  constructor(knots: Knot[]) {
    this.sync(knots, null);
    for (const bow of this.bows.values()) {
      bow.along.value = bow.along.target;
      bow.scale.value = bow.scale.target;
    }
    this.length.value = this.length.target;
  }

  sync(knots: Knot[], plan: Commit[] | null) {
    const planned = new Map(plan?.flatMap((commit, i) => commit.saves.map((save) => [save.id, i])));
    // While a plan is on screen its saves sit in their future commits, but nothing is tied together yet.
    const order = plan
      ? [
          ...knots.filter((knot) => !planned.has(knot.id)),
          ...knots
            .filter((knot) => planned.has(knot.id))
            .toSorted((a, b) => (planned.get(a.id) ?? 0) - (planned.get(b.id) ?? 0)),
        ]
      : knots;

    let at = FIRST;
    let last: Knot | undefined;
    const places = order.map((knot) => {
      if (last) {
        const together = planned.has(knot.id) && planned.get(knot.id) === planned.get(last.id);
        const wide = (knot.kind === 'commit' ? 0.3 : 0.135) + (last.kind === 'commit' ? 0.3 : 0.135);
        at += together ? 0.15 : plan ? 0.5 : wide;
      }
      last = knot;
      return at;
    });
    const squeeze = Math.min(1, LONGEST / at);
    this.length.target = Math.max(1.1, at * squeeze + 0.28);

    const alive = new Set<number>();
    order.forEach((knot, i) => {
      const along = places[i] * squeeze;
      alive.add(knot.id);
      this.place(knot.id, knot.lot, along, knot.kind === 'commit' ? COMMIT_SIZE : SAVE_SIZE, null);
      if (knot.kind === 'commit')
        for (const save of knot.saves) {
          alive.add(save.id);
          this.place(save.id, save.lot, along, SAVE_SIZE, knot.id);
        }
    });
    for (const bow of this.bows.values())
      if (!alive.has(bow.id)) {
        bow.gone = true;
        bow.scale.target = 0;
      }
  }

  private place(id: number, lot: Lot, along: number, size: number, into: number | null) {
    const bow = this.bows.get(id);
    if (bow) {
      bow.along.target = along;
      bow.into = into;
      bow.gone = false;
      if (into === null) bow.scale.target = 1;
      return;
    }
    this.bows.set(id, {
      id,
      lot,
      size,
      into,
      phase: phaseOf(id),
      along: spring(along),
      scale: spring(0, into === null ? 1 : 0),
      gone: false,
    });
  }

  update(dt: number) {
    settle(this.length, dt, 60, 13);
    for (const bow of this.bows.values()) {
      settle(bow.along, dt, 70, 13);
      // A save vanishes into its commit when it gets there; the commit waits for its first save.
      if (bow.into !== null && Math.abs(bow.along.value - bow.along.target) < 0.05) bow.scale.target = 0;
      settle(bow.scale, dt, 210, bow.scale.target ? 15 : 30);
      if (bow.gone && bow.scale.value < 0.01) this.bows.delete(bow.id);
    }
  }
}
