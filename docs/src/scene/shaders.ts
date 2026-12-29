/** Value noise shared by the sky, the cloth and the grass, so they all feel the same wind. */
const noise = /* glsl */ `
float hash(vec2 p) {
  vec3 q = fract(vec3(p.xyx) * 0.1031);
  q += dot(q, q.yzx + 33.33);
  return fract((q.x + q.y) * q.z);
}
float noise(vec2 p) {
  vec2 i = floor(p), f = fract(p);
  vec2 u = f * f * (3.0 - 2.0 * f);
  return mix(mix(hash(i), hash(i + vec2(1, 0)), u.x),
             mix(hash(i + vec2(0, 1)), hash(i + vec2(1, 1)), u.x), u.y);
}
float fbm(vec2 p) {
  float sum = 0.0, amp = 0.5;
  for (int i = 0; i < 5; i++) {
    sum += amp * noise(p);
    p = mat2(1.6, 1.2, -1.2, 1.6) * p;
    amp *= 0.5;
  }
  return sum;
}
float gust(vec2 p, float t) {
  return noise(p * 0.22 + vec2(t * 0.55, t * 0.12)) * 0.65 + noise(p * 0.7 + vec2(t * 1.3, 0.0)) * 0.35;
}
`;

export const sky = {
  vertex: /* glsl */ `
varying vec2 vNdc;
void main() {
  vNdc = position.xy;
  gl_Position = vec4(position.xy, 1.0, 1.0);
}`,
  fragment: /* glsl */ `
varying vec2 vNdc;
uniform vec2 uTan;
uniform float uPitch, uTime, uNight, uCloud;
uniform vec3 uSun;
${noise}

vec3 daySky(float e) {
  vec3 col = mix(vec3(0.86, 0.95, 0.985), vec3(0.42, 0.72, 0.97), smoothstep(-0.02, 0.24, e));
  col = mix(col, vec3(0.115, 0.44, 0.905), smoothstep(0.16, 0.56, e));
  return mix(col, vec3(0.03, 0.255, 0.735), smoothstep(0.5, 0.98, e));
}
vec3 nightSky(float e) {
  vec3 col = mix(vec3(0.27, 0.29, 0.56), vec3(0.09, 0.13, 0.37), smoothstep(-0.02, 0.3, e));
  return mix(col, vec3(0.025, 0.04, 0.165), smoothstep(0.24, 0.85, e));
}
float ridge(float az, float scale, float seed) {
  return noise(vec2(az * scale + seed, seed)) * 0.7 + noise(vec2(az * scale * 2.7 + seed, seed * 2.0)) * 0.3;
}

void main() {
  vec3 ray = normalize(vec3(vNdc * uTan, -1.0));
  float c = cos(uPitch), s = sin(uPitch);
  ray.yz = vec2(c * ray.y - s * ray.z, s * ray.y + c * ray.z);
  float e = ray.y;

  // The air pales on the way down, so ink reads against it.
  float haze = smoothstep(0.5, 0.4, uPitch) * smoothstep(0.1, 0.3, uPitch);
  vec3 col = mix(daySky(e * mix(1.0, 0.45, haze)), nightSky(e), uNight);

  float sun = max(dot(ray, uSun), 0.0);
  vec3 glow = mix(vec3(1.0, 0.95, 0.82), vec3(0.62, 0.7, 1.0), uNight);
  col += glow * (pow(sun, 24.0) * mix(0.16, 0.07, uNight) + pow(sun, 5.0) * mix(0.1, 0.05, uNight));

  if (uNight > 0.01 && e > 0.02) {
    vec2 cell = ray.xz / (abs(ray.y) + 0.55) * 95.0;
    vec2 id = floor(cell);
    float r = hash(id);
    float d = length(fract(cell) - 0.5 - (vec2(hash(id + 7.0), hash(id + 13.0)) - 0.5) * 0.6);
    float star = smoothstep(0.09, 0.0, d) * step(0.93, r) * (0.55 + 0.45 * sin(uTime * (1.0 + r * 2.0) + r * 90.0));
    col += star * uNight * smoothstep(0.02, 0.3, e);
  }

  if (e > 0.005) {
    vec2 uv = ray.xz / (e + 0.16) * 0.95 + vec2(uTime * 0.01, 4.0);
    vec2 warp = vec2(fbm(uv * 1.7 + 9.0), fbm(uv * 1.7 + 21.0)) - 0.48;
    vec2 q = uv * 1.15 + warp * 0.55;
    float body = fbm(q) + 0.17 * (fbm(q * 6.0) - 0.48);
    float cover = mix(0.575, 0.53, uCloud) + 0.05 * smoothstep(0.55, 0.95, e);
    float dens = smoothstep(cover, cover + 0.115, body);
    if (dens > 0.001) {
      float toward = fbm(q + uSun.xz * 0.2) + 0.1 * (fbm(q * 6.0 + uSun.xz * 0.5) - 0.48);
      float lit = clamp((body - toward) * 3.4 + 0.66 - 0.55 * smoothstep(cover + 0.05, cover + 0.3, body), 0.0, 1.0);
      vec3 day = mix(vec3(0.6, 0.76, 0.945), vec3(1.0, 0.995, 0.98), smoothstep(0.0, 0.75, lit));
      vec3 dark = mix(vec3(0.085, 0.115, 0.31), vec3(0.33, 0.37, 0.64), lit);
      col = mix(col, mix(day, dark, uNight), dens * smoothstep(0.005, 0.1, e) * mix(0.96, 0.65, uNight));
    }
  }

  col += glow * (pow(sun, 1400.0) * mix(0.9, 0.75, uNight) + pow(sun, 160.0) * mix(0.32, 0.12, uNight));

  float az = ray.x / max(-ray.z, 0.05);
  float far = 0.012 + 0.052 * ridge(az, 2.1, 4.0);
  float near = -0.004 + 0.034 * ridge(az, 3.4, 11.0);
  float aa = fwidth(e) * 1.2;
  col = mix(col, mix(vec3(0.5, 0.73, 0.86), vec3(0.13, 0.17, 0.4), uNight), smoothstep(aa, -aa, e - far));
  col = mix(col, mix(vec3(0.29, 0.6, 0.55), vec3(0.075, 0.13, 0.29), uNight), smoothstep(aa, -aa, e - near));
  if (e < 0.0) {
    vec3 field = mix(vec3(0.33, 0.66, 0.34), vec3(0.1, 0.4, 0.23), smoothstep(0.0, -0.3, e));
    col = mix(col, mix(field, field * vec3(0.16, 0.25, 0.5), uNight), smoothstep(0.0, -0.012, e));
  }

  gl_FragColor = vec4(col, 1.0);
}`,
};

export const grass = {
  vertex: /* glsl */ `
attribute vec4 aBlade; // x, z, height, random
uniform float uTime, uWind;
varying float vUp, vRand, vDepth, vGust;
${noise}
void main() {
  float up = position.y;
  float h = aBlade.z;
  float a = aBlade.w * 6.2831;
  float g = gust(aBlade.xy, uTime);
  float bend = (0.05 + (aBlade.w - 0.4) * 0.22 + g * 0.42 * uWind) * up * up;
  vec3 p = vec3(aBlade.x + cos(a) * position.x, h * up * (1.0 - bend * 0.28), aBlade.y + sin(a) * position.x);
  p.x += bend * h;
  p.z += sin(a * 3.0 + uTime * 1.7) * 0.05 * up * up * h;
  vUp = up;
  vRand = aBlade.w;
  vGust = g;
  vec4 mv = modelViewMatrix * vec4(p, 1.0);
  vDepth = -mv.z;
  gl_Position = projectionMatrix * mv;
}`,
  fragment: /* glsl */ `
uniform float uNight;
varying float vUp, vRand, vDepth, vGust;
void main() {
  vec3 col = mix(vec3(0.02, 0.17, 0.14), vec3(0.13, 0.46, 0.22), smoothstep(0.0, 0.7, vUp));
  col = mix(col, vec3(0.66, 0.8, 0.3), smoothstep(0.35, 1.0, vUp) * (0.18 + 0.75 * vGust * vGust));
  col = mix(col, vec3(0.83, 0.77, 0.42), smoothstep(0.55, 1.0, vUp) * step(0.86, vRand) * 0.7);
  col *= 0.8 + 0.34 * fract(vRand * 7.0);
  col = mix(col, vec3(0.34, 0.62, 0.38), smoothstep(5.0, 32.0, vDepth) * 0.85);
  col = mix(col, col * vec3(0.16, 0.25, 0.5) + vec3(0.0, 0.01, 0.03), uNight);
  gl_FragColor = vec4(col, 1.0);
}`,
};

/**
 * The sail. `position.xy` is the flat pattern the kite is cut from; the vertex shader fills it with
 * wind and the fragment shader sews it together. The seams make a K: the spine is its stem.
 */
export const sail = {
  vertex: /* glsl */ `
uniform float uTime, uWind;
varying vec2 vFlat;
varying vec3 vNormal, vView;
${noise}
const float CROSS = 0.38;
float halfWidth(float y) {
  return y > CROSS ? 0.78 * (1.0 - y) / (1.0 - CROSS) : 0.78 * (y + 1.25) / (CROSS + 1.25);
}
float depth(vec2 p) {
  float w = max(halfWidth(p.y), 0.001);
  float s = clamp(abs(p.x) / w, 0.0, 1.0);
  float belly = s * (1.0 - s) * 4.0;
  float spar = smoothstep(0.0, 0.42, abs(p.y - CROSS));
  float sweep = -0.34 * pow(abs(p.x), 1.35);
  float fill = -belly * w * (0.16 + 0.3 * spar) * (0.75 + 0.25 * uWind);
  float loose = belly * smoothstep(0.35, -0.9, p.y) + 0.35 * belly;
  float ripple = sin(p.y * 13.0 + abs(p.x) * 7.0 + uTime * 8.5) * 0.5 + (noise(p * 6.0 + vec2(0.0, uTime * 3.2)) - 0.5);
  // Tension folds fan out from the wing tips, where the cloth is tied to the spar.
  vec2 tip = vec2(0.78 - abs(p.x), p.y - CROSS);
  float reach = length(tip);
  float folds = sin(atan(tip.y, tip.x) * 15.0) * smoothstep(0.0, 0.14, reach) * smoothstep(0.85, 0.12, reach);
  return sweep + fill + folds * 0.011 * belly + ripple * 0.026 * loose * uWind;
}
void main() {
  vec2 p = position.xy;
  float d = depth(p), k = 0.012;
  vec3 n = normalize(vec3(-(depth(p + vec2(k, 0.0)) - depth(p - vec2(k, 0.0))) / (2.0 * k),
                          -(depth(p + vec2(0.0, k)) - depth(p - vec2(0.0, k))) / (2.0 * k), 1.0));
  vFlat = p;
  vNormal = normalize(normalMatrix * n);
  vec4 mv = modelViewMatrix * vec4(p, d, 1.0);
  vView = -mv.xyz;
  gl_Position = projectionMatrix * mv;
}`,
  fragment: /* glsl */ `
uniform vec3 uFlare, uMarigold, uCloudCol, uPink, uInk, uSun;
uniform float uNight, uTime;
varying vec2 vFlat;
varying vec3 vNormal, vView;

const vec2 TOP = vec2(0.0, 1.0), RIGHT = vec2(0.78, 0.38), BOTTOM = vec2(0.0, -1.25);
const vec2 JOIN = vec2(0.0, 0.02), ARM = vec2(0.45, 0.642), LEG = vec2(0.42, -0.498);

float segment(vec2 p, vec2 a, vec2 b, out float along) {
  vec2 pa = p - a, ba = b - a;
  float h = clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0);
  along = h * length(ba);
  return length(pa - ba * h);
}
float side(vec2 p, vec2 a, vec2 b) {
  return (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
}
/** A zigzag, as real sails are sewn. px is the size of one screen pixel on the cloth. */
float stitch(float d, float along, float px) {
  float zig = (abs(fract(along * 13.0) - 0.5) * 4.0 - 1.0) * 0.015;
  return smoothstep(0.0026 + px * 0.9, 0.0016, abs(d - zig) * 0.74);
}

void main() {
  vec2 p = vFlat;
  vec2 m = vec2(abs(p.x), p.y);

  vec3 base = uFlare;
  if (p.x > 0.0) {
    if (side(p, JOIN, ARM) > 0.0) base = uMarigold;
    else if (side(p, JOIN, LEG) > 0.0) base = uCloudCol;
    else base = uPink;
  }

  // Ripstop: a fine weave with a heavier thread every few millimetres. It fades out before it can alias.
  vec2 cell = p * 25.0;
  vec2 fw = fwidth(cell);
  vec2 grid = smoothstep(vec2(0.07) + fw, vec2(0.03), abs(fract(cell) - 0.5));
  float weave = max(grid.x, grid.y) * (1.0 - smoothstep(0.12, 0.5, max(fw.x, fw.y)));

  float a0, a1, a2, a3, a4;
  float stem = segment(p, TOP, BOTTOM, a0);
  float arm = segment(p, JOIN, ARM, a1);
  float leg = segment(p, JOIN, LEG, a2);
  float hemTop = segment(m, TOP, RIGHT, a3);
  float hemLow = segment(m, RIGHT, BOTTOM, a4);

  float d = min(stem, min(arm, leg));
  bool onStem = stem < arm && stem < leg;
  float along = onStem ? a0 : (arm < leg ? a1 : a2);
  // Signed, so one zigzag runs down the middle of the tape.
  float offset = onStem ? p.x : (arm < leg ? arm * sign(side(p, JOIN, ARM)) : leg * sign(side(p, JOIN, LEG)));
  float hem = min(hemTop, hemLow);
  float px = length(fwidth(p)) * 0.7;
  float tape = smoothstep(0.029 + px, 0.029, d);
  float edge = smoothstep(0.036 + px, 0.036, hem);

  vec3 n = normalize(vNormal);
  vec3 v = normalize(vView);
  if (!gl_FrontFacing) n = -n;

  // The sun is behind the cloth, so most of the light we see came through it. Where the sail turns
  // away from the sun it falls into its own shade, which is what makes the belly read as round.
  float through = smoothstep(0.3, 0.98, dot(-n, uSun));
  float front = 0.5 + 0.5 * dot(n, normalize(vec3(-0.45, -0.25, 0.86)));
  float halo = pow(max(dot(-v, uSun), 0.0), 7.0);
  float sheen = pow(1.0 - abs(dot(n, v)), 2.5);

  float light = 0.34 * front + 0.66 * through;
  vec3 shade = base * mix(vec3(0.62, 0.52, 0.66), vec3(1.0), smoothstep(0.08, 0.78, light));
  vec3 col = mix(shade * base, shade, 0.5 + 0.5 * light) * (0.78 + 0.25 * light);
  col += base * halo * 0.1;
  col *= 1.0 - weave * 0.1;

  // The spars are behind the sail and show as soft shadows.
  float spar = smoothstep(0.034, 0.008, abs(p.y - 0.38 + 0.05 * p.x * p.x));
  col *= 1.0 - spar * 0.24 * (1.0 - edge);

  // Doubled cloth at the hem lets less light through.
  col = mix(col, col * base * 0.9, edge * 0.75);

  col = mix(col, uInk * (0.75 + 0.9 * through) + vec3(0.02, 0.03, 0.05), tape);
  float dash = step(0.42, fract((hemTop < hemLow ? a3 : a4) * 30.0));
  float thread = max(stitch(offset, along, px) * tape, smoothstep(px * 1.2, 0.0, abs(hem - 0.03)) * dash * 0.7);
  col = mix(col, vec3(1.0, 0.985, 0.94) * (0.7 + 0.3 * through), thread);
  col += sheen * vec3(0.16, 0.22, 0.32) * 0.55;

  vec3 lamp = (base * (0.74 + 0.5 * exp(-length(p - vec2(0.05, 0.1)) * 1.5)) + vec3(0.26, 0.15, 0.07) * exp(-length(p - vec2(0.05, 0.1)) * 2.4)) * (1.0 - weave * 0.12) * (0.88 + 0.2 * light);
  lamp = mix(lamp, uInk * 0.7, tape);
  lamp = mix(lamp, vec3(1.0, 0.95, 0.85), thread * 0.6);
  col = mix(col, lamp * (1.0 - spar * 0.25), uNight);

  float alpha = mix(0.95, 1.0, max(max(tape, edge), thread));
  gl_FragColor = vec4(col * alpha, alpha);
}`,
};

/** Bows on the tail. `aBow` holds how far it is tied (0 to 1) and a phase for its flutter. */
export const bow = {
  vertex: /* glsl */ `
attribute vec3 aColor;
attribute vec2 aBow;
uniform float uTime, uWind;
varying vec3 vColor, vPos;
varying vec2 vFlat;
void main() {
  vec3 p = position;
  float u = abs(p.x);
  float t = uTime * 7.0 + aBow.y * 6.2831;
  p.z += sin(u * 3.4 - t) * 0.17 * u * uWind + cos(p.y * 17.0) * 0.045 * (1.0 - u);
  p.y += sin(u * 2.2 - t * 0.8) * 0.08 * u * uWind;
  vColor = aColor;
  vFlat = position.xy;
  vec4 mv = modelViewMatrix * instanceMatrix * vec4(p, 1.0);
  vPos = mv.xyz;
  gl_Position = projectionMatrix * mv;
}`,
  fragment: /* glsl */ `
uniform vec3 uSun, uInk;
uniform float uNight;
varying vec3 vColor, vPos;
varying vec2 vFlat;
void main() {
  vec3 n = normalize(cross(dFdx(vPos), dFdy(vPos)));
  if (n.z < 0.0) n = -n;
  float through = pow(clamp(dot(-n, uSun) * 0.6 + 0.52, 0.0, 1.0), 1.4);
  float u = abs(vFlat.x);
  vec3 col = vColor * (0.42 + 0.2 * n.y + 0.72 * through);
  col = mix(col, vColor * (0.7 + 0.35 * u), uNight);
  float px = fwidth(u);
  float hem = step(0.5, fract(vFlat.y * 9.0)) * smoothstep(px * 1.5, 0.0, abs(u - 0.88));
  col = mix(col, vec3(1.0), hem * 0.65);
  col = mix(col, uInk, smoothstep(0.1 + px, 0.1, u));
  gl_FragColor = vec4(col, 1.0);
}`,
};

/** Light spilling from the lit sail into the night air. */
export const lantern = {
  vertex: /* glsl */ `
varying vec2 vUv;
void main() {
  vUv = uv * 2.0 - 1.0;
  gl_Position = projectionMatrix * modelViewMatrix * vec4(position, 1.0);
}`,
  fragment: /* glsl */ `
uniform float uNight;
varying vec2 vUv;
void main() {
  float r = length(vUv);
  float glow = pow(max(1.0 - r, 0.0), 2.2) * 0.5 * uNight;
  gl_FragColor = vec4(mix(vec3(1.0, 0.36, 0.3), vec3(1.0, 0.72, 0.42), 1.0 - r) * glow, 0.0);
}`,
};

export const cord = {
  vertex: /* glsl */ `
varying float vAlong;
attribute float aAlong;
void main() {
  vAlong = aAlong;
  gl_Position = projectionMatrix * modelViewMatrix * vec4(position, 1.0);
}`,
  fragment: /* glsl */ `
uniform vec3 uColor;
uniform float uAlpha;
varying float vAlong;
void main() {
  gl_FragColor = vec4(uColor * uAlpha, uAlpha);
}`,
};
