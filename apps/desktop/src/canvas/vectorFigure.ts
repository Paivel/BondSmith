/**
 * Vector copy of a 2D canvas drawing. `VectorRecorder` stands in for a `CanvasRenderingContext2D`:
 * the spectrum is drawn into it by the same code that draws the screen, and the recorded shapes are
 * written as SVG or PDF, so the figure cannot drift away from what the user sees.
 */
import monoFontUrl from "@fonts/jetbrains-mono/JetBrainsMono-Medium.ttf?url";
import sansFontUrl from "@fonts/inter/Inter-SemiBold.ttf?url";

type Matrix = readonly [number, number, number, number, number, number];
type Segment =
  | readonly ["M" | "L", number, number]
  | readonly ["C", number, number, number, number, number, number]
  | readonly ["Z"];

interface Paint {
  /** `#rrggbb` */
  readonly color: string;
  readonly alpha: number;
}

interface PathOp {
  readonly kind: "fill" | "stroke";
  readonly path: readonly Segment[];
  readonly paint: Paint;
  readonly width: number;
  readonly dash: readonly number[];
  readonly join: CanvasLineJoin;
  readonly cap: CanvasLineCap;
  readonly clips: readonly (readonly Segment[])[];
}

interface TextOp {
  readonly kind: "text";
  readonly text: string;
  /** Left end of the alphabetic baseline. */
  readonly x: number;
  readonly y: number;
  readonly angle: number;
  readonly size: number;
  readonly weight: number;
  readonly family: string;
  readonly paint: Paint;
  readonly clips: readonly (readonly Segment[])[];
}

interface State {
  m: Matrix;
  fillStyle: string;
  strokeStyle: string;
  globalAlpha: number;
  lineWidth: number;
  lineJoin: CanvasLineJoin;
  lineCap: CanvasLineCap;
  dash: number[];
  font: string;
  textAlign: CanvasTextAlign;
  textBaseline: CanvasTextBaseline;
  clips: (readonly Segment[])[];
}

export class VectorRecorder {
  readonly ops: (PathOp | TextOp)[] = [];
  private readonly probe: CanvasRenderingContext2D;
  private readonly stack: State[] = [];
  private path: Segment[] = [];
  private s: State = {
    m: [1, 0, 0, 1, 0, 0],
    fillStyle: "#000000",
    strokeStyle: "#000000",
    globalAlpha: 1,
    lineWidth: 1,
    lineJoin: "miter",
    lineCap: "butt",
    dash: [],
    font: "10px sans-serif",
    textAlign: "start",
    textBaseline: "alphabetic",
    clips: [],
  };

  constructor(
    readonly width: number,
    readonly height: number,
  ) {
    const ctx = document.createElement("canvas").getContext("2d");
    if (!ctx) throw new Error("2D canvas is unavailable");
    this.probe = ctx;
  }

  get fillStyle(): string { return this.s.fillStyle; }
  set fillStyle(v: string) { this.s.fillStyle = v; }
  get strokeStyle(): string { return this.s.strokeStyle; }
  set strokeStyle(v: string) { this.s.strokeStyle = v; }
  get globalAlpha(): number { return this.s.globalAlpha; }
  set globalAlpha(v: number) { this.s.globalAlpha = v; }
  get lineWidth(): number { return this.s.lineWidth; }
  set lineWidth(v: number) { this.s.lineWidth = v; }
  get lineJoin(): CanvasLineJoin { return this.s.lineJoin; }
  set lineJoin(v: CanvasLineJoin) { this.s.lineJoin = v; }
  get lineCap(): CanvasLineCap { return this.s.lineCap; }
  set lineCap(v: CanvasLineCap) { this.s.lineCap = v; }
  get font(): string { return this.s.font; }
  set font(v: string) { this.s.font = v; }
  get textAlign(): CanvasTextAlign { return this.s.textAlign; }
  set textAlign(v: CanvasTextAlign) { this.s.textAlign = v; }
  get textBaseline(): CanvasTextBaseline { return this.s.textBaseline; }
  set textBaseline(v: CanvasTextBaseline) { this.s.textBaseline = v; }

  save(): void {
    this.stack.push({ ...this.s, dash: [...this.s.dash], clips: [...this.s.clips] });
  }
  restore(): void {
    const prev = this.stack.pop();
    if (prev) this.s = prev;
  }
  setTransform(a: number, b: number, c: number, d: number, e: number, f: number): void {
    this.s.m = [a, b, c, d, e, f];
  }
  /** Reports a high resolution, because vector output has no device pixels to round to. */
  getTransform(): { readonly a: number } {
    return { a: 100 };
  }
  translate(x: number, y: number): void {
    const [a, b, c, d, e, f] = this.s.m;
    this.s.m = [a, b, c, d, a * x + c * y + e, b * x + d * y + f];
  }
  rotate(t: number): void {
    const [a, b, c, d, e, f] = this.s.m;
    const cos = Math.cos(t);
    const sin = Math.sin(t);
    this.s.m = [a * cos + c * sin, b * cos + d * sin, c * cos - a * sin, d * cos - b * sin, e, f];
  }
  setLineDash(d: number[]): void {
    this.s.dash = d;
  }

  private pt(x: number, y: number): [number, number] {
    const [a, b, c, d, e, f] = this.s.m;
    return [a * x + c * y + e, b * x + d * y + f];
  }
  beginPath(): void {
    this.path = [];
  }
  moveTo(x: number, y: number): void {
    this.path.push(["M", ...this.pt(x, y)]);
  }
  lineTo(x: number, y: number): void {
    this.path.push([this.path.length > 0 ? "L" : "M", ...this.pt(x, y)]);
  }
  bezierCurveTo(x1: number, y1: number, x2: number, y2: number, x: number, y: number): void {
    this.path.push(["C", ...this.pt(x1, y1), ...this.pt(x2, y2), ...this.pt(x, y)]);
  }
  closePath(): void {
    this.path.push(["Z"]);
  }
  rect(x: number, y: number, w: number, h: number): void {
    this.moveTo(x, y);
    this.lineTo(x + w, y);
    this.lineTo(x + w, y + h);
    this.lineTo(x, y + h);
    this.closePath();
  }
  arc(cx: number, cy: number, r: number, from: number, to: number): void {
    const n = Math.max(1, Math.ceil(Math.abs(to - from) / (Math.PI / 2)));
    const step = (to - from) / n;
    const k = (4 / 3) * Math.tan(step / 4) * r;
    this.lineTo(cx + r * Math.cos(from), cy + r * Math.sin(from));
    for (let i = 0; i < n; i++) {
      const a = from + i * step;
      const b = a + step;
      this.bezierCurveTo(
        cx + r * Math.cos(a) - k * Math.sin(a),
        cy + r * Math.sin(a) + k * Math.cos(a),
        cx + r * Math.cos(b) + k * Math.sin(b),
        cy + r * Math.sin(b) - k * Math.cos(b),
        cx + r * Math.cos(b),
        cy + r * Math.sin(b),
      );
    }
  }
  /** Only used for the rounded corners of axis-aligned boxes, where the tangent length is `r`. */
  arcTo(x1: number, y1: number, x2: number, y2: number, r: number): void {
    const last = this.path[this.path.length - 1];
    if (!last || last[0] === "Z") {
      this.moveTo(x1, y1);
      return;
    }
    const [a, b, c, d, e, f] = this.s.m;
    const det = a * d - b * c;
    const px = last[last.length - 2] as number;
    const py = last[last.length - 1] as number;
    const x0 = (d * (px - e) - c * (py - f)) / det;
    const y0 = (a * (py - f) - b * (px - e)) / det;
    const inLen = Math.hypot(x0 - x1, y0 - y1) || 1;
    const outLen = Math.hypot(x2 - x1, y2 - y1) || 1;
    const sx = x1 + ((x0 - x1) / inLen) * r;
    const sy = y1 + ((y0 - y1) / inLen) * r;
    const ex = x1 + ((x2 - x1) / outLen) * r;
    const ey = y1 + ((y2 - y1) / outLen) * r;
    const k = 0.5523;
    this.lineTo(sx, sy);
    this.bezierCurveTo(sx + (x1 - sx) * k, sy + (y1 - sy) * k, ex + (x1 - ex) * k, ey + (y1 - ey) * k, ex, ey);
  }
  clip(): void {
    this.s.clips.push([...this.path]);
  }

  private paint(style: string): Paint {
    this.probe.fillStyle = "#000000";
    this.probe.fillStyle = style;
    const norm = String(this.probe.fillStyle);
    const rgba = /^rgba?\(([^)]+)\)$/.exec(norm);
    if (!rgba) return { color: norm, alpha: this.s.globalAlpha };
    const [r = 0, g = 0, b = 0, a = 1] = rgba[1]!.split(",").map(Number);
    const hex = [r, g, b].map((v) => Math.round(v).toString(16).padStart(2, "0")).join("");
    return { color: `#${hex}`, alpha: a * this.s.globalAlpha };
  }
  private pushPath(kind: "fill" | "stroke", path: readonly Segment[]): void {
    const paint = this.paint(kind === "fill" ? this.s.fillStyle : this.s.strokeStyle);
    if (path.length === 0 || paint.alpha <= 0) return;
    const [a, b] = this.s.m;
    const scale = Math.hypot(a, b);
    this.ops.push({
      kind,
      path,
      paint,
      width: this.s.lineWidth * scale,
      dash: this.s.dash.map((v) => v * scale),
      join: this.s.lineJoin,
      cap: this.s.lineCap,
      clips: [...this.s.clips],
    });
  }
  fill(): void {
    this.pushPath("fill", [...this.path]);
  }
  stroke(): void {
    this.pushPath("stroke", [...this.path]);
  }
  private box(kind: "fill" | "stroke", x: number, y: number, w: number, h: number): void {
    const keep = this.path;
    this.path = [];
    this.rect(x, y, w, h);
    this.pushPath(kind, this.path);
    this.path = keep;
  }
  fillRect(x: number, y: number, w: number, h: number): void {
    this.box("fill", x, y, w, h);
  }
  strokeRect(x: number, y: number, w: number, h: number): void {
    this.box("stroke", x, y, w, h);
  }

  measureText(text: string): TextMetrics {
    this.probe.font = this.s.font;
    this.probe.textBaseline = "alphabetic";
    return this.probe.measureText(text);
  }
  fillText(text: string, x: number, y: number): void {
    const paint = this.paint(this.s.fillStyle);
    if (!text || paint.alpha <= 0) return;
    const base = this.measureText(text);
    this.probe.textBaseline = this.s.textBaseline;
    const own = this.probe.measureText(text);
    const dy = base.fontBoundingBoxAscent - own.fontBoundingBoxAscent;
    const align = this.s.textAlign;
    const dx = align === "center" ? -base.width / 2 : align === "right" || align === "end" ? -base.width : 0;
    const [px, py] = this.pt(x + dx, y + dy);
    const font = /^(?:(\d+)\s+)?([\d.]+)px\s+(.+)$/.exec(this.s.font);
    const [a, b] = this.s.m;
    this.ops.push({
      kind: "text",
      text,
      x: px,
      y: py,
      angle: Math.atan2(b, a),
      size: Number(font?.[2] ?? 10) * Math.hypot(a, b),
      weight: Number(font?.[1] ?? 400),
      family: font?.[3] ?? "sans-serif",
      paint,
      clips: [...this.s.clips],
    });
  }
}

const n2 = (v: number): string => String(Math.round(v * 100) / 100);

// ---------------------------------------------------------------------------------------------
// SVG
// ---------------------------------------------------------------------------------------------

const xml = (v: string): string =>
  v
    // eslint-disable-next-line no-control-regex
    .replace(/[\u0000-\u0008\u000b\u000c\u000e-\u001f]/g, "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");

const svgPath = (path: readonly Segment[]): string =>
  path.map(([op, ...v]) => op + (v as number[]).map(n2).join(" ")).join("");

export function toSvg(rec: VectorRecorder): string {
  const defs: string[] = [];
  const clipIds = new Map<string, string>();
  const clipAttr = (clips: readonly (readonly Segment[])[]): string => {
    let id = "";
    let key = "";
    for (const clip of clips) {
      const d = svgPath(clip);
      key += `|${d}`;
      let next = clipIds.get(key);
      if (!next) {
        next = `clip${clipIds.size + 1}`;
        clipIds.set(key, next);
        defs.push(`<clipPath id="${next}"${id ? ` clip-path="url(#${id})"` : ""}><path d="${d}"/></clipPath>`);
      }
      id = next;
    }
    return id ? ` clip-path="url(#${id})"` : "";
  };
  const body = rec.ops.map((op) => {
    const clip = clipAttr(op.clips);
    const alpha = op.paint.alpha < 1 ? n2(op.paint.alpha) : "";
    if (op.kind === "text") {
      const turn = op.angle ? ` transform="rotate(${n2((op.angle * 180) / Math.PI)} ${n2(op.x)} ${n2(op.y)})"` : "";
      return `<text x="${n2(op.x)}" y="${n2(op.y)}"${turn} font-family="${xml(op.family.replace(/"/g, "'"))}" font-size="${n2(op.size)}" font-weight="${op.weight}" fill="${op.paint.color}"${alpha && ` fill-opacity="${alpha}"`}${clip}>${xml(op.text)}</text>`;
    }
    const d = svgPath(op.path);
    if (op.kind === "fill") {
      return `<path d="${d}" fill="${op.paint.color}"${alpha && ` fill-opacity="${alpha}"`}${clip}/>`;
    }
    const dash = op.dash.length > 0 ? ` stroke-dasharray="${op.dash.map(n2).join(" ")}"` : "";
    return `<path d="${d}" fill="none" stroke="${op.paint.color}"${alpha && ` stroke-opacity="${alpha}"`} stroke-width="${n2(op.width)}" stroke-linejoin="${op.join}" stroke-linecap="${op.cap}"${dash}${clip}/>`;
  });
  const w = n2(rec.width);
  const h = n2(rec.height);
  return [
    `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">`,
    defs.length > 0 ? `<defs>${defs.join("")}</defs>` : "",
    ...body,
    "</svg>",
  ].join("\n");
}

// ---------------------------------------------------------------------------------------------
// PDF (fonts embedded, so labels look the same on every computer)
// ---------------------------------------------------------------------------------------------

/** The few TrueType tables a PDF needs: glyph ids, advance widths and vertical metrics. */
class TrueTypeFont {
  private readonly view: DataView;
  private readonly tables = new Map<string, number>();
  private readonly unitsPerEm: number;
  private readonly hMetrics: number;
  private readonly cmap: number;
  readonly used = new Map<number, string>();

  constructor(readonly bytes: Uint8Array) {
    this.view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const count = this.view.getUint16(4);
    for (let i = 0; i < count; i++) {
      const at = 12 + i * 16;
      this.tables.set(String.fromCharCode(...bytes.subarray(at, at + 4)), this.view.getUint32(at + 8));
    }
    this.unitsPerEm = this.view.getUint16(this.table("head") + 18);
    this.hMetrics = this.view.getUint16(this.table("hhea") + 34);
    const cmap = this.table("cmap");
    let found = 0;
    for (let i = 0; i < this.view.getUint16(cmap + 2); i++) {
      const sub = cmap + this.view.getUint32(cmap + 4 + i * 8 + 4);
      if (this.view.getUint16(sub) === 4) found = sub;
    }
    if (!found) throw new Error("font has no usable character map");
    this.cmap = found;
  }
  private table(tag: string): number {
    const at = this.tables.get(tag);
    if (at === undefined) throw new Error(`font table ${tag} is missing`);
    return at;
  }
  glyph(code: number): number {
    const v = this.view;
    const at = this.cmap;
    const seg = v.getUint16(at + 6);
    for (let i = 0; i < seg; i += 2) {
      if (v.getUint16(at + 14 + i) < code) continue;
      const start = v.getUint16(at + 16 + seg + i);
      if (start > code) return 0;
      const delta = v.getUint16(at + 16 + 2 * seg + i);
      const rangeAt = at + 16 + 3 * seg + i;
      const range = v.getUint16(rangeAt);
      if (range === 0) return (code + delta) & 0xffff;
      const g = v.getUint16(rangeAt + range + 2 * (code - start));
      return g === 0 ? 0 : (g + delta) & 0xffff;
    }
    return 0;
  }
  width(glyph: number): number {
    return this.scaled(this.view.getUint16(this.table("hmtx") + 4 * Math.min(glyph, this.hMetrics - 1)));
  }
  private scaled(v: number): number {
    return Math.round((v * 1000) / this.unitsPerEm);
  }
  ascent(): number {
    return this.scaled(this.view.getInt16(this.table("hhea") + 4));
  }
  descent(): number {
    return this.scaled(this.view.getInt16(this.table("hhea") + 6));
  }
  bbox(): string {
    const head = this.table("head");
    return [36, 38, 40, 42].map((o) => this.scaled(this.view.getInt16(head + o))).join(" ");
  }
  /** Glyph ids as a PDF hex string; remembers them for the width table and copyable text. */
  encode(text: string): string {
    let out = "";
    for (const ch of text) {
      const g = this.glyph(ch.codePointAt(0) ?? 0);
      this.used.set(g, ch);
      out += g.toString(16).padStart(4, "0");
    }
    return out;
  }
}

async function deflate(data: Uint8Array): Promise<Uint8Array> {
  const stream = new Blob([data as BlobPart]).stream().pipeThrough(new CompressionStream("deflate"));
  return new Uint8Array(await new Response(stream).arrayBuffer());
}

export async function toPdf(rec: VectorRecorder): Promise<Uint8Array> {
  const fonts = new Map<string, TrueTypeFont>();
  const fontFor = async (family: string): Promise<[string, TrueTypeFont]> => {
    const name = /mono/i.test(family) ? "JetBrainsMono" : "Inter";
    let font = fonts.get(name);
    if (!font) {
      const res = await fetch(name === "Inter" ? sansFontUrl : monoFontUrl);
      if (!res.ok) throw new Error("could not load the figure font");
      font = new TrueTypeFont(new Uint8Array(await res.arrayBuffer()));
      fonts.set(name, font);
    }
    return [name, font];
  };

  const alphas = new Map<string, string>();
  const rgb = (hex: string): string =>
    [1, 3, 5].map((i) => (parseInt(hex.slice(i, i + 2), 16) / 255).toFixed(3)).join(" ");
  const ops = (path: readonly Segment[]): string =>
    path
      .map(([op, ...v]) => `${(v as number[]).map(n2).join(" ")} ${{ M: "m", L: "l", C: "c", Z: "h" }[op]}`)
      .join("\n");

  // Points at 96 px per inch, y axis flipped to match the canvas.
  const content: string[] = [`0.75 0 0 -0.75 0 ${n2(rec.height * 0.75)} cm`];
  for (const op of rec.ops) {
    const alpha = op.paint.alpha.toFixed(3);
    if (!alphas.has(alpha)) alphas.set(alpha, `A${alphas.size}`);
    content.push("q", ...op.clips.map((c) => `${ops(c)} W n`), `/${alphas.get(alpha)} gs`);
    if (op.kind === "text") {
      const [name, font] = await fontFor(op.family);
      const cos = Math.cos(op.angle);
      const sin = Math.sin(op.angle);
      // The screen thickens the medium face for semibold labels; a thin outline does the same.
      const bold = name === "JetBrainsMono" && op.weight >= 600;
      const color = rgb(op.paint.color);
      content.push(
        `BT ${color} rg ${color} RG ${bold ? `2 Tr ${n2(op.size * 0.03)} w` : "0 Tr"} /${name} ${n2(op.size)} Tf`,
        // The page is flipped to match the canvas, so glyphs are flipped back here.
        `${[cos, sin, sin, -cos].map((v) => v.toFixed(4)).join(" ")} ${n2(op.x)} ${n2(op.y)} Tm`,
        `<${font.encode(op.text)}> Tj ET`,
      );
    } else if (op.kind === "fill") {
      content.push(`${rgb(op.paint.color)} rg`, ops(op.path), "f");
    } else {
      content.push(
        `${rgb(op.paint.color)} RG ${n2(op.width)} w ${{ miter: 0, round: 1, bevel: 2 }[op.join]} j ${{ butt: 0, round: 1, square: 2 }[op.cap]} J [${op.dash.map(n2).join(" ")}] 0 d`,
        ops(op.path),
        "S",
      );
    }
    content.push("Q");
  }

  const enc = new TextEncoder();
  const chunks: Uint8Array[] = [];
  const offsets: number[] = [];
  let length = 0;
  const put = (part: string | Uint8Array): void => {
    const bytes = typeof part === "string" ? enc.encode(part) : part;
    chunks.push(bytes);
    length += bytes.length;
  };
  let nextId = 5;
  const write = (id: number, dict: string, stream?: Uint8Array): void => {
    offsets[id] = length;
    put(`${id} 0 obj\n${stream ? dict.replace(/>>$/, `/Filter /FlateDecode /Length ${stream.length}>>`) : dict}\n`);
    if (stream) {
      put("stream\n");
      put(stream);
      put("\nendstream\n");
    }
    put("endobj\n");
  };

  put("%PDF-1.5\n");
  write(1, "<</Type /Catalog /Pages 2 0 R>>");
  write(2, "<</Type /Pages /Kids [3 0 R] /Count 1>>");
  write(4, "<<>>", await deflate(enc.encode(content.join("\n"))));
  const fontRefs: string[] = [];
  for (const [name, font] of fonts) {
    const [type0, cid, desc, file, uni] = [nextId++, nextId++, nextId++, nextId++, nextId++] as const;
    fontRefs.push(`/${name} ${type0} 0 R`);
    const glyphs = [...font.used.keys()].sort((a, b) => a - b);
    write(type0, `<</Type /Font /Subtype /Type0 /BaseFont /${name} /Encoding /Identity-H /DescendantFonts [${cid} 0 R] /ToUnicode ${uni} 0 R>>`);
    write(cid, `<</Type /Font /Subtype /CIDFontType2 /BaseFont /${name} /CIDSystemInfo <</Registry (Adobe) /Ordering (Identity) /Supplement 0>> /FontDescriptor ${desc} 0 R /CIDToGIDMap /Identity /W [${glyphs.map((g) => `${g} [${font.width(g)}]`).join(" ")}]>>`);
    write(desc, `<</Type /FontDescriptor /FontName /${name} /Flags 4 /FontBBox [${font.bbox()}] /ItalicAngle 0 /Ascent ${font.ascent()} /Descent ${font.descent()} /CapHeight 730 /StemV 90 /FontFile2 ${file} 0 R>>`);
    write(file, `<</Length1 ${font.bytes.length}>>`, await deflate(font.bytes));
    const hex4 = (v: number): string => v.toString(16).padStart(4, "0");
    const map = glyphs.map((g) => `<${hex4(g)}> <${[...(font.used.get(g) ?? "")].map((c) => hex4(c.charCodeAt(0))).join("")}>`);
    write(
      uni,
      "<<>>",
      await deflate(
        enc.encode(
          `/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /U def /CMapType 2 def\n1 begincodespacerange <0000> <ffff> endcodespacerange\n${map.map((line) => `1 beginbfchar ${line} endbfchar`).join("\n")}\nendcmap end end`,
        ),
      ),
    );
  }
  const states = [...alphas].map(([a, name]) => `/${name} <</ca ${a} /CA ${a}>>`).join(" ");
  write(
    3,
    `<</Type /Page /Parent 2 0 R /MediaBox [0 0 ${n2(rec.width * 0.75)} ${n2(rec.height * 0.75)}] /Contents 4 0 R /Resources <</Font <<${fontRefs.join(" ")}>> /ExtGState <<${states}>>>>>>`,
  );
  const xref = length;
  put(`xref\n0 ${nextId}\n0000000000 65535 f \n`);
  for (let id = 1; id < nextId; id++) put(`${String(offsets[id]).padStart(10, "0")} 00000 n \n`);
  put(`trailer\n<</Size ${nextId} /Root 1 0 R>>\nstartxref\n${xref}\n%%EOF\n`);

  const out = new Uint8Array(length);
  let at = 0;
  for (const chunk of chunks) {
    out.set(chunk, at);
    at += chunk.length;
  }
  return out;
}
