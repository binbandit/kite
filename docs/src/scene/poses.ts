/**
 * Where the kite is while a section of the page is on screen. Positions and sizes are fractions of
 * the viewport, so a pose holds its composition at any size.
 */
export interface Pose {
  x: number;
  y: number;
  /** Height of the sail. */
  size: number;
  roll: number;
  yaw: number;
  tilt: number;
  /** Camera pitch in radians. High up we look at open sky; at the end we look across the field. */
  pitch: number;
  /** Strength of the breeze across the screen. Positive blows the tail to the right. */
  breeze: number;
  labels: number;
  /** Opacity of the line from the kite to its anchor. */
  line: number;
}

export type PoseName = 'hero' | 'gather' | 'break' | 'ship' | 'ground' | 'lost';

const wide: Record<PoseName, Pose> = {
  hero: {
    x: 0.81,
    y: 0.33,
    size: 0.54,
    roll: 0.3,
    yaw: -0.38,
    tilt: 0.2,
    pitch: 0.76,
    breeze: 0.62,
    labels: 1,
    line: 1,
  },
  gather: {
    x: 0.925,
    y: 0.16,
    size: 0.21,
    roll: 0.3,
    yaw: -0.3,
    tilt: 0.15,
    pitch: 0.52,
    breeze: 0.12,
    labels: 0,
    line: 1,
  },
  break: {
    x: 0.93,
    y: -0.4,
    size: 0.2,
    roll: 0.3,
    yaw: -0.3,
    tilt: 0.1,
    pitch: 0.5,
    breeze: 0.4,
    labels: 0,
    line: 0,
  },
  ship: {
    x: 0.86,
    y: 0.23,
    size: 0.26,
    roll: 0.35,
    yaw: -0.4,
    tilt: 0.1,
    pitch: 0.38,
    breeze: 0.5,
    labels: 0,
    line: 1,
  },
  ground: {
    x: 0.77,
    y: 0.3,
    size: 0.38,
    roll: 0.24,
    yaw: -0.4,
    tilt: 0.12,
    pitch: 0.075,
    breeze: 0.42,
    labels: 0,
    line: 1,
  },
  lost: {
    x: 0.74,
    y: 0.63,
    size: 0.5,
    roll: -2.75,
    yaw: -0.35,
    tilt: 0.1,
    pitch: 0.075,
    breeze: 0.9,
    labels: 0,
    line: 0,
  },
};

// The tail streams to the left on phones, through the gap each section leaves for it.
const narrow: Record<PoseName, Pose> = {
  hero: { ...wide.hero, x: 0.74, y: 0.505, size: 0.25, breeze: -2.6, labels: 0 },
  gather: { ...wide.gather, x: 0.8, y: 0.36, size: 0.24, breeze: -0.9 },
  break: wide.break,
  ship: { ...wide.break, pitch: 0.42 },
  lost: { ...wide.lost, x: 0.5, y: 0.66, size: 0.5, breeze: 1.5 },
  ground: { ...wide.ground, x: 0.72, y: 0.35, size: 0.39, breeze: -2.6 },
};

export const posesFor = (isNarrow: boolean) => (isNarrow ? narrow : wide);

const ease = (t: number) => t * t * (3 - 2 * t);

export function mixPose(from: Pose, to: Pose, t: number): Pose {
  const k = ease(t);
  const mixed = { ...from };
  for (const key of Object.keys(from) as (keyof Pose)[]) mixed[key] = from[key] + (to[key] - from[key]) * k;
  return mixed;
}
