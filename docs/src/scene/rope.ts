import { Vector3 } from 'three';

const STEP = 1 / 120;
const NODES = 52;

/**
 * The kite's tail, as a chain of points held a fixed distance apart (Verlet integration).
 * Points are stored relative to where the tail is tied on, in sail units, so resizing the kite
 * while the page scrolls does not whip the tail around.
 */
export class Rope {
  readonly points = Array.from({ length: NODES }, () => new Vector3());
  length = 1;
  private readonly previous = Array.from({ length: NODES }, () => new Vector3());
  private readonly velocity = new Vector3();
  private readonly link = new Vector3();
  private debt = 0;

  constructor(length: number) {
    this.length = length;
    this.points.forEach((point, i) => {
      const along = (i / (NODES - 1)) * length;
      point.set(along * 0.55, -along * 0.8, 0);
    });
    this.points.forEach((point, i) => {
      this.previous[i].copy(point);
    });
  }

  /** Advance the simulation. `drag` is how far the tie point moved, `breeze` blows across the screen. */
  update(dt: number, time: number, breeze: number, gust: number, drag: Vector3) {
    this.debt = Math.min(this.debt + dt, STEP * 6);
    const steps = Math.floor(this.debt / STEP);
    if (steps === 0) return;
    this.debt -= steps * STEP;
    drag.clampLength(0, 0.12 * steps).divideScalar(steps);
    for (let i = 0; i < steps; i++) this.step(time + i * STEP, breeze, gust, drag);
  }

  private step(time: number, breeze: number, gust: number, drag: Vector3) {
    const rest = this.length / (NODES - 1);
    for (let i = 1; i < NODES; i++) {
      const point = this.points[i];
      const last = this.previous[i];
      const along = i / NODES;
      this.velocity.subVectors(point, last).multiplyScalar(0.982);
      last.copy(point);
      const wave = Math.sin(time * 2.1 - along * 7.5) + 0.55 * Math.sin(time * 3.7 - along * 13 + 1.3);
      point.add(this.velocity).sub(drag);
      point.x += (breeze * 7 + wave * 2.3 * gust) * STEP * STEP;
      point.y += (-7.4 + Math.sin(time * 1.6 - along * 6 + 2) * 2.6 * gust) * STEP * STEP;
      point.z += Math.sin(time * 1.3 - along * 5) * 1.6 * gust * STEP * STEP;
      last.sub(drag);
    }
    for (let pass = 0; pass < 14; pass++) {
      for (let i = 1; i < NODES; i++) {
        const a = this.points[i - 1];
        const b = this.points[i];
        this.link.subVectors(b, a);
        const distance = this.link.length() || 1e-4;
        const correction = (distance - rest) / distance;
        if (i === 1) b.addScaledVector(this.link, -correction);
        else {
          a.addScaledVector(this.link, correction * 0.5);
          b.addScaledVector(this.link, -correction * 0.5);
        }
      }
    }
  }

  /** Position and direction at a distance along the tail. */
  sample(distance: number, position: Vector3, direction: Vector3) {
    const at = Math.min(Math.max(distance / this.length, 0), 0.9999) * (NODES - 1);
    const i = Math.floor(at);
    position.lerpVectors(this.points[i], this.points[i + 1], at - i);
    direction
      .subVectors(this.points[Math.min(i + 2, NODES - 1)], this.points[Math.max(i - 1, 0)])
      .normalize();
  }
}
