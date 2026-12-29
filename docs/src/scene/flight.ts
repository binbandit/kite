import {
  BufferAttribute,
  BufferGeometry,
  Color,
  DoubleSide,
  Group,
  InstancedBufferAttribute,
  InstancedBufferGeometry,
  InstancedMesh,
  Matrix4,
  Mesh,
  PerspectiveCamera,
  PlaneGeometry,
  Scene,
  ShaderMaterial,
  Vector2,
  Vector3,
  WebGLRenderer,
} from 'three';
import { matches, narrow } from '@/lib/media';
import { palette } from '@/lib/palette';
import { useFlight } from '@/stores/flight';
import { Knots } from './knots';
import { mixPose, type Pose, type PoseName, posesFor } from './poses';
import { Rope } from './rope';
import * as shaders from './shaders';

const FRONT_FOV = 34;
const BACK_FOV = 50;
const KITE_DEPTH = 10;
const SAIL_HEIGHT = 2.25;
const LINE_POINTS = 48;
const MAX_BOWS = 96;
const SUN = new Vector3(0.5, 0.9, -0.62).normalize();

const rgb = (hex: string) => {
  // The shaders work in display colours, so skip three's conversion to linear.
  const n = Number.parseInt(hex.slice(1), 16);
  return new Color().setRGB((n >> 16) / 255, ((n >> 8) & 255) / 255, (n & 255) / 255, 'srgb-linear');
};

/** A diamond cut from a grid, with rows on the cross spar so the widest point stays sharp. */
function sailGeometry() {
  const columns = 40;
  const rows = 64;
  const geometry = new PlaneGeometry(2, 1, columns, rows);
  const position = geometry.getAttribute('position');
  const cross = Math.round(rows * 0.3);
  for (let i = 0; i < position.count; i++) {
    const row = Math.floor(i / (columns + 1));
    const y = row <= cross ? 1 - (row / cross) * 0.62 : 0.38 - ((row - cross) / (rows - cross)) * 1.63;
    const half = y > 0.38 ? (0.78 * (1 - y)) / 0.62 : (0.78 * (y + 1.25)) / 1.63;
    position.setXYZ(i, position.getX(i) * half, y, 0);
  }
  return geometry;
}

/** A bow tie: pinched in the middle, notched at the ends. */
function bowGeometry() {
  const geometry = new PlaneGeometry(2, 2, 14, 4);
  const position = geometry.getAttribute('position');
  for (let i = 0; i < position.count; i++) {
    const x = position.getX(i);
    const y = position.getY(i);
    const u = Math.abs(x);
    position.setXYZ(i, x * (1 - 0.24 * u ** 3 * (1 - Math.abs(y))), y * (0.09 + 0.5 * u ** 1.1), 0);
  }
  return geometry;
}

/** Blades over a wedge in front of the camera, thinning out with distance. */
function grassGeometry(count: number, near: number, far: number) {
  const geometry = new InstancedBufferGeometry();
  const w = 0.011;
  // One row per level of the blade.
  // oxfmt-ignore
  geometry.setAttribute('position', new BufferAttribute(new Float32Array([
    -w, 0, 0,          w, 0, 0,
    -w * 0.85, 0.4, 0, w * 0.85, 0.4, 0,
    -w * 0.55, 0.75, 0, w * 0.55, 0.75, 0,
    0, 1, 0,
  ]), 3));
  geometry.setIndex([0, 1, 2, 2, 1, 3, 2, 3, 4, 4, 3, 5, 4, 5, 6]);
  const blades = new Float32Array(count * 4);
  for (let i = 0; i < count; i++) {
    const z = near * (far / near) ** Math.random();
    blades.set(
      [(Math.random() * 2 - 1) * (z * 1.15 + 0.6), -z, 0.2 + 0.2 * Math.random() ** 1.5, Math.random()],
      i * 4,
    );
  }
  geometry.setAttribute('aBlade', new InstancedBufferAttribute(blades, 4));
  return geometry;
}

/** A cord of constant width that always faces the camera. */
class Cord {
  readonly mesh: Mesh<BufferGeometry, ShaderMaterial>;
  private readonly position: BufferAttribute;
  private readonly count: number;

  constructor(count: number, color: Color) {
    this.count = count;
    const geometry = new BufferGeometry();
    this.position = new BufferAttribute(new Float32Array(count * 6), 3);
    geometry.setAttribute('position', this.position);
    geometry.setAttribute(
      'aAlong',
      new BufferAttribute(
        new Float32Array(count * 2).map((_, i) => (i >> 1) / count),
        1,
      ),
    );
    geometry.setIndex(
      Array.from({ length: count - 1 }, (_, i) => [
        i * 2,
        i * 2 + 1,
        i * 2 + 2,
        i * 2 + 2,
        i * 2 + 1,
        i * 2 + 3,
      ]).flat(),
    );
    this.mesh = new Mesh(
      geometry,
      new ShaderMaterial({
        vertexShader: shaders.cord.vertex,
        fragmentShader: shaders.cord.fragment,
        uniforms: { uColor: { value: color }, uAlpha: { value: 1 } },
        side: DoubleSide,
        transparent: true,
        premultipliedAlpha: true,
        depthWrite: false,
      }),
    );
    this.mesh.frustumCulled = false;
  }

  draw(at: (i: number, out: Vector3) => void, width: number) {
    const here = scratch.a;
    const ahead = scratch.b;
    const behind = scratch.c;
    for (let i = 0; i < this.count; i++) {
      at(i, here);
      at(Math.min(i + 1, this.count - 1), ahead);
      at(Math.max(i - 1, 0), behind);
      const dx = ahead.x - behind.x;
      const dy = ahead.y - behind.y;
      const k = width / 2 / (Math.hypot(dx, dy) || 1);
      this.position.setXYZ(i * 2, here.x - dy * k, here.y + dx * k, here.z);
      this.position.setXYZ(i * 2 + 1, here.x + dy * k, here.y - dx * k, here.z);
    }
    this.position.needsUpdate = true;
  }
}

const scratch = { a: new Vector3(), b: new Vector3(), c: new Vector3() };

const lerp = (a: number, b: number, t: number) => a + (b - a) * t;
const clamp01 = (n: number) => Math.min(Math.max(n, 0), 1);

export interface FlightOptions {
  /** Sky and field, behind the page. */
  back: HTMLCanvasElement;
  /** Kite, tail and line, in front of the headline. */
  front: HTMLCanvasElement;
  labels: HTMLElement;
  /** Hold the kite still and draw only when something changes. */
  still: boolean;
}

export function createFlight({ back, front, labels, still }: FlightOptions) {
  const backRenderer = new WebGLRenderer({
    canvas: back,
    antialias: true,
    powerPreference: 'high-performance',
  });
  const frontRenderer = new WebGLRenderer({
    canvas: front,
    antialias: true,
    alpha: true,
    premultipliedAlpha: true,
  });
  frontRenderer.setClearColor(0, 0);

  // Shared by reference, so one write per frame reaches every material.
  const shared = {
    uTime: { value: 4 },
    uWind: { value: 1 },
    uNight: { value: document.documentElement.classList.contains('dark') ? 1 : 0 },
    uInk: { value: rgb(palette.ink) },
  };

  const world = new Scene();
  const worldCamera = new PerspectiveCamera(BACK_FOV, 1, 0.1, 80);
  worldCamera.position.y = 0.52;
  const skyMaterial = new ShaderMaterial({
    vertexShader: shaders.sky.vertex,
    fragmentShader: shaders.sky.fragment,
    uniforms: {
      uTime: shared.uTime,
      uNight: shared.uNight,
      uTan: { value: new Vector2() },
      uPitch: { value: 0 },
      uCloud: { value: 0 },
      uSun: { value: SUN },
    },
    depthTest: false,
    depthWrite: false,
  });
  const dome = new Mesh(new PlaneGeometry(2, 2), skyMaterial);
  dome.frustumCulled = false;
  dome.renderOrder = -1;
  world.add(dome);
  const grassMaterial = new ShaderMaterial({
    vertexShader: shaders.grass.vertex,
    fragmentShader: shaders.grass.fragment,
    uniforms: { uTime: shared.uTime, uWind: shared.uWind, uNight: shared.uNight },
    side: DoubleSide,
  });
  const field = new Mesh(grassGeometry(window.innerWidth < 800 ? 14_000 : 38_000, 1.05, 26), grassMaterial);
  field.frustumCulled = false;
  world.add(field);
  // A few blades close to the camera are drawn over the page, so the content stands in the field.
  const verge = new Scene();
  const nearBlades = new Mesh(grassGeometry(1400, 0.74, 1), grassMaterial);
  nearBlades.frustumCulled = false;
  verge.add(nearBlades);

  const air = new Scene();
  const airCamera = new PerspectiveCamera(FRONT_FOV, 1, 1, 30);
  const kite = new Group();
  const sun = new Vector3();
  const sail = new Mesh(
    sailGeometry(),
    new ShaderMaterial({
      vertexShader: shaders.sail.vertex,
      fragmentShader: shaders.sail.fragment,
      uniforms: {
        ...shared,
        uSun: { value: sun },
        uFlare: { value: rgb(palette.flare) },
        uMarigold: { value: rgb(palette.marigold) },
        uCloudCol: { value: rgb('#eef4ff') },
        uPink: { value: rgb(palette.pink) },
      },
      side: DoubleSide,
      transparent: true,
      premultipliedAlpha: true,
    }),
  );
  sail.frustumCulled = false;
  const lantern = new Mesh(
    new PlaneGeometry(5.2, 5.2),
    new ShaderMaterial({
      vertexShader: shaders.lantern.vertex,
      fragmentShader: shaders.lantern.fragment,
      uniforms: { uNight: shared.uNight },
      transparent: true,
      premultipliedAlpha: true,
      depthWrite: false,
    }),
  );
  lantern.position.set(0.05, 0, -0.5);
  lantern.renderOrder = -1;
  kite.add(lantern, sail);

  const bows = new InstancedMesh(
    bowGeometry(),
    new ShaderMaterial({
      vertexShader: shaders.bow.vertex,
      fragmentShader: shaders.bow.fragment,
      uniforms: { ...shared, uSun: { value: sun } },
      side: DoubleSide,
    }),
    MAX_BOWS,
  );
  bows.frustumCulled = false;
  const bowColor = new InstancedBufferAttribute(new Float32Array(MAX_BOWS * 3), 3);
  const bowState = new InstancedBufferAttribute(new Float32Array(MAX_BOWS * 2), 2);
  bows.geometry.setAttribute('aColor', bowColor);
  bows.geometry.setAttribute('aBow', bowState);

  const cordColor = rgb(palette.cloud);
  const tailCord = new Cord(52, cordColor);
  const line = new Cord(LINE_POINTS, cordColor);
  const bridles = [new Cord(2, cordColor), new Cord(2, cordColor)];
  line.mesh.renderOrder = 3;
  air.add(kite, tailCord.mesh, bows, line.mesh, ...bridles.map((cord) => cord.mesh));

  const lotColor = { flare: rgb(palette.flare), marigold: rgb(palette.marigold), pink: rgb(palette.pink) };
  const { knots: initial } = useFlight.getState();
  const knots = new Knots(initial);
  const rope = new Rope(knots.length.value);

  const view = { width: 1, height: 1, worldWidth: 1, worldHeight: 1 };
  const pointer = { x: 0, y: 0, wind: 0 };
  const sway = { x: 0, y: 0, vx: 0, vy: 0, roll: 0, vr: 0 };
  const root = new Vector3();
  const lastRoot = new Vector3();
  const tow = new Vector3();
  const anchor = new Vector2();
  const drag = new Vector3();
  const matrix = new Matrix4();
  const position = new Vector3();
  const direction = new Vector3();
  const across = new Vector3();
  const facing = new Vector3();
  let entrance = still ? 1 : 0;
  let night = shared.uNight.value;
  let frame = 0;
  let last = performance.now();
  let dirty = true;

  const resize = () => {
    view.width = window.innerWidth;
    view.height = window.innerHeight;
    const aspect = view.width / view.height;
    const ratio = Math.min(window.devicePixelRatio, 2);
    backRenderer.setPixelRatio(Math.min(ratio, 1.5));
    frontRenderer.setPixelRatio(ratio);
    for (const renderer of [backRenderer, frontRenderer]) renderer.setSize(view.width, view.height, false);
    for (const camera of [worldCamera, airCamera]) {
      camera.aspect = aspect;
      camera.updateProjectionMatrix();
    }
    const tan = Math.tan((BACK_FOV * Math.PI) / 360);
    skyMaterial.uniforms.uTan.value.set(tan * aspect, tan);
    view.worldHeight = 2 * KITE_DEPTH * Math.tan((FRONT_FOV * Math.PI) / 360);
    view.worldWidth = view.worldHeight * aspect;
    dirty = true;
  };

  const toWorld = (x: number, y: number, out: Vector3) =>
    out.set(
      (x / view.width - 0.5) * view.worldWidth,
      (0.5 - y / view.height) * view.worldHeight,
      -KITE_DEPTH,
    );

  /** Find the two sections the viewport is between, and where the line is tied in each. */
  const readPage = (): Pose => {
    const poses = posesFor(matches(narrow));
    const middle = view.height * 0.5;
    const stops = Array.from(document.querySelectorAll<HTMLElement>('[data-flight]'), (section) => {
      const box = section.getBoundingClientRect();
      // The still version of a section repeats its tie on every picture. Use the one on screen.
      const [tie] = Array.from(section.querySelectorAll('[data-line-anchor]'), (el) =>
        el.getBoundingClientRect(),
      ).toSorted((a, b) => Math.abs(a.top - middle) - Math.abs(b.top - middle));
      // A tall section holds its pose from the moment it fills the screen until it starts to leave.
      return {
        name: section.dataset.flight as PoseName,
        enter: box.top + Math.min(box.height, view.height) * 0.5,
        leave: box.bottom - Math.min(box.height, view.height) * 0.5,
        x: tie ? tie.left + tie.width / 2 : view.width * 0.5,
        y: tie ? tie.top + tie.height / 2 : view.height * 1.3,
      };
    });
    if (stops.length === 0) return poses.hero;
    const next = stops.findIndex((stop) => stop.enter > middle);
    const from = stops[next === -1 ? stops.length - 1 : Math.max(next - 1, 0)];
    const to = stops[next === -1 ? stops.length - 1 : next];
    const t = to === from ? 0 : clamp01((middle - from.leave) / Math.max(to.enter - from.leave, 1));
    anchor.set(lerp(from.x, to.x, t), lerp(from.y, to.y, t));
    return mixPose(poses[from.name], poses[to.name], t);
  };

  const advance = (dt: number) => {
    const { uTime, uWind, uNight } = shared;
    uTime.value += dt;
    const time = uTime.value;
    pointer.wind *= Math.exp(-dt * 1.6);
    uWind.value =
      1 +
      0.25 * Math.sin(time * 0.7) +
      0.2 * Math.sin(time * 1.9 + 1) +
      Math.min(Math.abs(pointer.wind), 1.4);
    uNight.value = still ? night : lerp(uNight.value, night, 1 - Math.exp(-dt * 3.2));
    entrance = Math.min(entrance + dt / 1.9, 1);

    // The kite leans toward the pointer and is pulled back by its line.
    sway.vx += ((pointer.x * 0.34 - sway.x) * 9 - sway.vx * 3.2) * dt;
    sway.vy += ((pointer.y * 0.2 - sway.y) * 9 - sway.vy * 3.2) * dt;
    sway.vr += ((pointer.wind * 0.16 - sway.vx * 0.16 - sway.roll) * 30 - sway.vr * 5) * dt;
    sway.x += sway.vx * dt;
    sway.y += sway.vy * dt;
    sway.roll += sway.vr * dt;
    knots.update(dt);
  };

  const place = (pose: Pose, dt: number) => {
    const time = shared.uTime.value;
    const settled = 1 - (1 - entrance) ** 3;
    const scale =
      (Math.min(pose.size * view.worldHeight, pose.size * view.worldWidth * 1.15) / SAIL_HEIGHT) *
      lerp(0.35, 1, settled);

    toWorld(pose.x * view.width, pose.y * view.height, kite.position);
    kite.position.x +=
      (sway.x + Math.sin(time * 0.62) * 0.09 + Math.sin(time * 1.13 + 2) * 0.04) * scale +
      (1 - settled) * 1.6;
    kite.position.y +=
      (sway.y + Math.sin(time * 0.81 + 1) * 0.08) * scale - (1 - settled) * view.worldHeight * 0.9;
    kite.rotation.set(
      pose.tilt + Math.sin(time * 0.9) * 0.05 + sway.vy * 0.05,
      pose.yaw + Math.sin(time * 0.7 + 1) * 0.07 + sway.vx * 0.06,
      -pose.roll + Math.sin(time * 0.83) * 0.045 + sway.roll - (1 - settled) * 0.9,
      'ZYX',
    );
    kite.scale.setScalar(scale);
    kite.updateMatrixWorld();

    root.set(0, -1.25, -0.02).applyMatrix4(kite.matrixWorld);
    tow.set(0, 0.12, 0.62).applyMatrix4(kite.matrixWorld);
    drag.subVectors(root, lastRoot).divideScalar(scale);
    lastRoot.copy(root);
    rope.length = Math.max(knots.length.value, 0.6);
    rope.update(dt, time, pose.breeze + pointer.wind * 0.5, shared.uWind.value, drag);

    const pixel = view.worldHeight / view.height;
    tailCord.draw(
      (i, out) => out.copy(rope.points[i]).multiplyScalar(scale).add(root),
      Math.max(0.011 * scale, pixel * 1.1),
    );

    toWorld(anchor.x, anchor.y, position);
    const slack = 0.1 + 0.03 * Math.sin(time * 1.1);
    const sag = Math.hypot(position.x - tow.x, position.y - tow.y) * slack;
    const end = across.copy(position);
    line.draw((i, out) => {
      const t = i / (LINE_POINTS - 1);
      out.lerpVectors(tow, end, t);
      out.y -= 4 * t * (1 - t) * sag;
      out.x += Math.sin(t * 9 - time * 3.4) * 0.012 * Math.sin(t * Math.PI);
    }, pixel * 1.5);
    line.mesh.material.uniforms.uAlpha.value = pose.line * settled;
    line.mesh.visible = pose.line > 0.01;

    [0.72, -0.62].forEach((y, i) => {
      facing.set(0, y, 0.01).applyMatrix4(kite.matrixWorld);
      const tie = facing.clone();
      bridles[i].draw((n, out) => out.copy(n ? tow : tie), pixel * 1.2);
    });

    drawBows(scale, pose);
    return scale;
  };

  const drawBows = (scale: number, pose: Pose) => {
    const time = shared.uTime.value;
    const tags = new Map(
      Array.from(labels.children, (el) => [Number((el as HTMLElement).dataset.knot), el as HTMLElement]),
    );
    let n = 0;
    for (const bow of knots.bows.values()) {
      const size = bow.size * Math.max(bow.scale.value, 0) * scale;
      rope.sample(bow.along.value, position, direction);
      position.multiplyScalar(scale).add(root);
      const tag = tags.get(bow.id);
      if (tag) {
        const x = (position.x / view.worldWidth + 0.5) * view.width;
        const y = (0.5 - position.y / view.worldHeight) * view.height;
        tag.style.transform = `translate3d(${x - (size / view.worldHeight) * view.height - 14}px, ${y}px, 0) translate(-100%, -50%)`;
        tag.style.opacity = String(
          pose.labels * clamp01(bow.scale.value * 1.4 - 0.4) * clamp01(entrance * 3 - 2),
        );
      }
      if (size < 0.001 || n >= MAX_BOWS) continue;
      const twist = Math.sin(time * 1.4 + bow.phase * 20) * 0.5 + (bow.phase - 0.5) * 0.7;
      across.set(-direction.y, direction.x, 0).normalize();
      facing.crossVectors(across, direction).normalize();
      across.multiplyScalar(Math.cos(twist)).addScaledVector(facing, Math.sin(twist)).normalize();
      facing.crossVectors(across, direction).normalize();
      position.z += 0.02 + n * 0.0004;
      matrix.makeBasis(across, direction, facing).scale(scratch.a.setScalar(size)).setPosition(position);
      bows.setMatrixAt(n, matrix);
      const color = lotColor[bow.lot];
      bowColor.setXYZ(n, color.r, color.g, color.b);
      bowState.setXY(n, bow.scale.value, bow.phase);
      n++;
    }
    bows.count = n;
    bows.instanceMatrix.needsUpdate = true;
    bowColor.needsUpdate = true;
    bowState.needsUpdate = true;
  };

  const render = (dt: number) => {
    const pose = readPage();
    skyMaterial.uniforms.uPitch.value = pose.pitch;
    skyMaterial.uniforms.uCloud.value = clamp01((0.7 - pose.pitch) * 2);
    worldCamera.rotation.x = pose.pitch;
    field.visible = pose.pitch < BACK_FOV * 0.5 * (Math.PI / 180) + 0.08;
    sun.copy(SUN).applyAxisAngle(scratch.a.set(1, 0, 0), -pose.pitch);
    // A white line shows against deep sky; an ink one shows against the pale sky near the ground.
    const pale = clamp01((0.5 - pose.pitch) * 3.2) * (1 - shared.uNight.value);
    cordColor.setRGB(lerp(1, 0.03, pale), lerp(1, 0.1, pale), lerp(1, 0.3, pale), 'srgb-linear');
    place(pose, dt);
    backRenderer.render(world, worldCamera);
    frontRenderer.render(air, airCamera);
    if (pose.pitch < 0.3) {
      frontRenderer.autoClear = false;
      frontRenderer.clearDepth();
      frontRenderer.render(verge, worldCamera);
      frontRenderer.autoClear = true;
    }
  };

  const tick = (now: number) => {
    frame = requestAnimationFrame(tick);
    const dt = Math.min((now - last) / 1000, 1 / 20);
    last = now;
    if (still) {
      if (!dirty) return;
      dirty = false;
      // Jump straight to where everything comes to rest.
      for (let i = 0; i < 90; i++) knots.update(1 / 60);
      shared.uNight.value = night;
      render(0);
      return;
    }
    advance(dt);
    render(dt);
  };

  const onMove = (event: PointerEvent) => {
    pointer.wind = Math.max(-1.6, Math.min(1.6, pointer.wind + event.movementX * 0.0032));
    pointer.x = (event.clientX / view.width - 0.5) * 2;
    pointer.y = (0.5 - event.clientY / view.height) * 2;
  };
  const invalidate = () => {
    dirty = true;
  };
  const onVisible = () => {
    cancelAnimationFrame(frame);
    if (document.hidden) return;
    last = performance.now();
    frame = requestAnimationFrame(tick);
  };

  const unsubscribe = useFlight.subscribe((state, before) => {
    knots.sync(state.knots, state.plan);
    if (state.tugs !== before.tugs) {
      sway.vy -= 1.5;
      sway.vr += 1.1;
    }
    dirty = true;
  });
  const theme = new MutationObserver(() => {
    night = document.documentElement.classList.contains('dark') ? 1 : 0;
    dirty = true;
  });
  theme.observe(document.documentElement, { attributeFilter: ['class'] });

  resize();
  // Let the tail find its shape before anyone sees it.
  const first = readPage();
  for (let i = 0; i < 160; i++)
    rope.update(1 / 60, shared.uTime.value + i / 60, first.breeze, 1, drag.set(0, 0, 0));
  window.addEventListener('resize', resize);
  window.addEventListener('scroll', invalidate, { passive: true });
  window.addEventListener('pointermove', onMove, { passive: true });
  document.addEventListener('visibilitychange', onVisible);
  frame = requestAnimationFrame(tick);

  return () => {
    cancelAnimationFrame(frame);
    unsubscribe();
    theme.disconnect();
    window.removeEventListener('resize', resize);
    window.removeEventListener('scroll', invalidate);
    window.removeEventListener('pointermove', onMove);
    document.removeEventListener('visibilitychange', onVisible);
    for (const scene of [world, air, verge])
      scene.traverse((object) => {
        if (!(object instanceof Mesh)) return;
        object.geometry.dispose();
        (object.material as ShaderMaterial).dispose();
      });
    backRenderer.dispose();
    frontRenderer.dispose();
  };
}
