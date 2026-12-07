// WebGL2 display of decoded frames: the three planes as textures, Y'CbCr to RGB with the
// stream's matrix (BT.709, or BT.601 / SMPTE 170M; without a colour description, by size),
// limited range; for interlaced frames a bob deinterlacer: one field at a time, its lines
// interpolated, at field rate. The chroma is two planes (I420, MPEG-2's) or one plane of Cb
// and Cr pairs (NV12), as an RG texture. A browser decoder's VideoFrame (H.264) is uploaded
// as it is, whatever its format: the browser converts it to R'G'B' (by the frame's colour
// space) into one texture, and the bob picks its field lines from that the same way.

"use strict";

const VS = `#version 300 es
in vec2 pos;
out vec2 uv;
void main() {
  uv = vec2((pos.x + 1.0) * 0.5, (1.0 - pos.y) * 0.5);
  gl_Position = vec4(pos, 0.0, 1.0);
}`;

const FS = `#version 300 es
precision highp float;
precision highp int;
uniform highp sampler2D ty;
uniform highp sampler2D tcb;
uniform highp sampler2D tcr;
uniform vec2 size;        // displayed luma width, height
uniform vec2 csize;       // displayed chroma width, height
uniform int field;        // 0 frame, 1 top field, 2 bottom field
uniform bool nv12;        // tcb holds Cb, Cr pairs (r, g); tcr is not used
uniform bool rgb;         // ty holds R'G'B' (a VideoFrame); tcb and tcr are not used
uniform mat3 m;           // Y'CbCr (limited range, centered) to R'G'B'
in vec2 uv;
out vec4 color;

vec4 tap(highp sampler2D t, vec2 s, vec2 p) {
  // bilinear by hand, in sample units (p: position in samples, centers at .5)
  vec2 q = p - 0.5;
  ivec2 i = ivec2(floor(q));
  vec2 f = q - floor(q);
  ivec2 lim = ivec2(s) - 1;
  vec4 a = texelFetch(t, clamp(i, ivec2(0), lim), 0);
  vec4 b = texelFetch(t, clamp(i + ivec2(1, 0), ivec2(0), lim), 0);
  vec4 c = texelFetch(t, clamp(i + ivec2(0, 1), ivec2(0), lim), 0);
  vec4 d = texelFetch(t, clamp(i + ivec2(1, 1), ivec2(0), lim), 0);
  return mix(mix(a, b, f.x), mix(c, d, f.x), f.y);
}

// one field of a plane: its lines only (parity par), interpolated between them
vec4 fieldTap(highp sampler2D t, vec2 s, vec2 p, int par) {
  vec2 fs = vec2(s.x, floor((s.y - float(par) + 1.0) / 2.0));
  // the field's line k sits at frame line 2k + par
  float fy = (p.y - 0.5 - float(par)) / 2.0 + 0.5;
  vec2 q = vec2(p.x, fy) - 0.5;
  ivec2 i = ivec2(floor(q));
  vec2 f = q - floor(q);
  ivec2 lim = ivec2(fs) - 1;
  ivec2 i0 = clamp(i, ivec2(0), lim);
  ivec2 i1 = clamp(i + ivec2(1, 0), ivec2(0), lim);
  ivec2 i2 = clamp(i + ivec2(0, 1), ivec2(0), lim);
  ivec2 i3 = clamp(i + ivec2(1, 1), ivec2(0), lim);
  vec4 a = texelFetch(t, ivec2(i0.x, 2 * i0.y + par), 0);
  vec4 b = texelFetch(t, ivec2(i1.x, 2 * i1.y + par), 0);
  vec4 c = texelFetch(t, ivec2(i2.x, 2 * i2.y + par), 0);
  vec4 d = texelFetch(t, ivec2(i3.x, 2 * i3.y + par), 0);
  return mix(mix(a, b, f.x), mix(c, d, f.x), f.y);
}

void main() {
  vec2 p = uv * size;
  if (rgb) {
    // (in the texture's own samples: a browser uploads a frame at its visible or its display
    // size, which differ by the sample aspect ratio)
    vec2 ts = vec2(textureSize(ty, 0));
    vec2 q = uv * ts;
    vec4 c = field == 0 ? tap(ty, ts, q) : fieldTap(ty, ts, q, field - 1);
    color = vec4(c.rgb, 1.0);
    return;
  }
  vec2 pc = uv * csize;
  float y, cb, cr;
  if (field == 0) {
    y = tap(ty, size, p).r;
    vec4 c = tap(tcb, csize, pc);
    cb = c.r;
    cr = nv12 ? c.g : tap(tcr, csize, pc).r;
  } else {
    int par = field - 1;
    y = fieldTap(ty, size, p, par).r;
    vec4 c = fieldTap(tcb, csize, pc, par);
    cb = c.r;
    cr = nv12 ? c.g : fieldTap(tcr, csize, pc, par).r;
  }
  vec3 v = vec3((y * 255.0 - 16.0) / 219.0, (cb * 255.0 - 128.0) / 224.0, (cr * 255.0 - 128.0) / 224.0);
  color = vec4(clamp(m * v, 0.0, 1.0), 1.0);
}`;

// columns of the matrices (GLSL mat3 is column-major): R'G'B' = M * (Y', Cb, Cr)
const BT709 = [1, 1, 1, 0, -0.1873, 1.8556, 1.5748, -0.4681, 0];
const BT601 = [1, 1, 1, 0, -0.344136, 1.772, 1.402, -0.714136, 0];

export class Renderer {
  constructor(canvas, capture = false) {
    this.canvas = canvas;
    // capture: keep the drawing for toDataURL (tests)
    const gl = canvas.getContext("webgl2", { antialias: false, alpha: false, preserveDrawingBuffer: capture });
    if (!gl) throw new Error("WebGL2 is not available");
    this.gl = gl;
    const sh = (type, src) => {
      const s = gl.createShader(type);
      gl.shaderSource(s, src);
      gl.compileShader(s);
      if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(s));
      return s;
    };
    const p = gl.createProgram();
    gl.attachShader(p, sh(gl.VERTEX_SHADER, VS));
    gl.attachShader(p, sh(gl.FRAGMENT_SHADER, FS));
    gl.linkProgram(p);
    if (!gl.getProgramParameter(p, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(p));
    this.prog = p;
    gl.useProgram(p);
    const buf = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, buf);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);
    const loc = gl.getAttribLocation(p, "pos");
    gl.enableVertexAttribArray(loc);
    gl.vertexAttribPointer(loc, 2, gl.FLOAT, false, 0, 0);
    this.tex = [0, 1, 2].map((i) => {
      const t = gl.createTexture();
      gl.activeTexture(gl.TEXTURE0 + i);
      gl.bindTexture(gl.TEXTURE_2D, t);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
      return t;
    });
    gl.uniform1i(gl.getUniformLocation(p, "ty"), 0);
    gl.uniform1i(gl.getUniformLocation(p, "tcb"), 1);
    gl.uniform1i(gl.getUniformLocation(p, "tcr"), 2);
    this.u = {
      size: gl.getUniformLocation(p, "size"),
      csize: gl.getUniformLocation(p, "csize"),
      field: gl.getUniformLocation(p, "field"),
      nv12: gl.getUniformLocation(p, "nv12"),
      rgb: gl.getUniformLocation(p, "rgb"),
      m: gl.getUniformLocation(p, "m"),
    };
    this.shown = null;
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
  }

  // uploads a frame's planes, or its VideoFrame (once per frame)
  upload(f) {
    const gl = this.gl;
    if (f.video) {
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, this.tex[0]);
      gl.pixelStorei(gl.UNPACK_ROW_LENGTH, 0);
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, f.video);
      gl.uniform1i(this.u.rgb, 1);
      gl.uniform1i(this.u.nv12, 0);
      gl.uniform2f(this.u.size, f.width, f.height);
      this.size(f);
      this.shown = f;
      return;
    }
    gl.uniform1i(this.u.rgb, 0);
    const cw = f.chroma === 3 ? f.width : Math.ceil(f.width / 2);
    const ch = f.chroma === 1 ? Math.ceil(f.height / 2) : f.height;
    // (NV12: Cb and Cr in one plane, a pair per sample: its row length in pairs)
    const planes = f.nv12
      ? [
          [f.y, f.stride, f.width, f.height, gl.R8, gl.RED],
          [f.cb, f.cstride / 2, cw, ch, gl.RG8, gl.RG],
        ]
      : [
          [f.y, f.stride, f.width, f.height, gl.R8, gl.RED],
          [f.cb, f.cstride, cw, ch, gl.R8, gl.RED],
          [f.cr, f.cstride, cw, ch, gl.R8, gl.RED],
        ];
    planes.forEach(([data, stride, w, h, internal, format], i) => {
      gl.activeTexture(gl.TEXTURE0 + i);
      gl.bindTexture(gl.TEXTURE_2D, this.tex[i]);
      gl.pixelStorei(gl.UNPACK_ROW_LENGTH, stride);
      gl.texImage2D(gl.TEXTURE_2D, 0, internal, w, h, 0, format, gl.UNSIGNED_BYTE, data);
    });
    gl.uniform1i(this.u.nv12, f.nv12 ? 1 : 0);
    gl.pixelStorei(gl.UNPACK_ROW_LENGTH, 0);
    this.size(f);
    gl.uniform2f(this.u.size, f.width, f.height);
    gl.uniform2f(this.u.csize, cw, ch);
    const m = f.matrix === 1 ? BT709 : f.matrix === 5 || f.matrix === 6 ? BT601 : f.height > 576 ? BT709 : BT601;
    gl.uniformMatrix3fv(this.u.m, false, m);
    this.shown = f;
  }

  // the canvas: the picture's samples, shown at its display aspect
  size(f) {
    if (this.canvas.width !== f.width || this.canvas.height !== f.height) {
      this.canvas.width = f.width;
      this.canvas.height = f.height;
    }
    // (the page sizes the canvas by the picture's display aspect, not its samples')
    const dar = f.dar > 0 ? f.dar : f.width / f.height;
    if (this.dar !== dar) {
      this.dar = dar;
      this.canvas.style.setProperty("--dar", String(dar));
    }
  }

  // draws the uploaded frame: field 0 (the frame), 1 (top) or 2 (bottom)
  draw(field) {
    const gl = this.gl;
    gl.viewport(0, 0, this.canvas.width, this.canvas.height);
    gl.uniform1i(this.u.field, field);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
  }
}
