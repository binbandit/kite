type Point = [x: number, y: number];

const joint: Point = [34, 168];

/** The panels beside the main cloth, in the order of a section's patches. */
export const panels = ['M74-20 34 168 380-72V-20z', 'M34 168 380-72v444z', 'm34 168 346 204H-9z'];

/** Zigzag stitching along a seam. */
function stitches([x1, y1]: Point, [x2, y2]: Point) {
  const length = Math.hypot(x2 - x1, y2 - y1);
  const [ux, uy] = [(x2 - x1) / length, (y2 - y1) / length];
  return Array.from({ length: Math.floor(length / 7) }, (_, i) => {
    const side = i % 2 ? 3.6 : -3.6;
    return `${(x1 + ux * i * 7 - uy * side).toFixed(1)},${(y1 + uy * i * 7 + ux * side).toFixed(1)}`;
  }).join(' ');
}

/** Where the panels are sewn together, bottom layer first. */
export const seams = (
  [
    [joint, [380, 372]],
    [joint, [380, -72]],
    [
      [74, -20],
      [-2, 340],
    ],
  ] satisfies [Point, Point][]
).map(([from, to]) => ({ line: `M${from}L${to}`, stitches: stitches(from, to) }));
