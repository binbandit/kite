import type { Lot } from './palette';
import { docsRoute } from './shared';

export type Cloth = Lot | 'cloud' | 'sky';

/** Each part of the docs is cut from its own cloth. The patches are the other panels of its sail. */
export const sections = {
  start: { cloth: 'flare', patches: ['marigold', 'cloud', 'pink'] },
  commands: { cloth: 'marigold', patches: ['pink', 'flare', 'cloud'] },
  guides: { cloth: 'pink', patches: ['cloud', 'marigold', 'flare'] },
  reference: { cloth: 'sky', patches: ['marigold', 'cloud', 'flare'] },
} satisfies Record<string, { cloth: Cloth; patches: [Cloth, Cloth, Cloth] }>;

export type Section = keyof typeof sections;

/** Pages at the top level belong to the first section; the rest are named by their folder. */
export function sectionOf(url: string): Section {
  const folder = url.slice(docsRoute.length + 1).split('/')[0];
  return folder in sections ? (folder as Section) : 'start';
}
