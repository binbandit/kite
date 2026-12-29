/** Ripstop colours. CSS mirrors these in `styles/app.css`; the 3D scene reads them from here. */
export const palette = {
  ink: '#08184a',
  cloud: '#ffffff',
  flare: '#ff3b2f',
  marigold: '#ffc400',
  pink: '#ff8ac6',
  sky: '#2f86ee',
} as const;

/**
 * A lot is the commit a save will end up in. Its colour is the same on the kite's tail,
 * in the flag line and in the docs diagrams.
 */
export const lots = ['flare', 'marigold', 'pink'] as const;
export type Lot = (typeof lots)[number];
