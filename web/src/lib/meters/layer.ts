// One canvas that draws every meter of a view. Each meter is an element
// in the page that only reserves the space and carries the meter's
// accessible name; the layer draws into those rectangles. A single
// canvas is one composited layer, redrawn only on a frame with a new
// meter reading, a layout change, or bars still falling after the
// readings went stale. One canvas per meter was one layer each, all
// redrawn on every animation frame.

import { getContext, setContext } from 'svelte';
import { METER_FLOOR_DB, meterMarks, meterPosition, newLeg, stepLeg, type LegBallistics } from './ballistics';
import { onAnimationFrame, type MeterGroup, type MeterStore } from './store';
import { slotKey } from './flat';

export const STALE_MS = 500;
/**
 * After a PFL change the meter frames still carry the old level for the
 * round trip of the command and one meter window (100 ms), and name no
 * revision. The bars follow the readings without ballistics for this long,
 * so they show the old level as measured, then jump to the new one.
 */
const SNAP_MS = 500;
/** Period of the meters' accessible values, ms. */
const ARIA_MS = 1000;
/** Meter colour boundaries, dBFS (State.metering.zones). */
export interface MeterZones {
  alignment: number;
  permittedMax: number;
  /** True peak above which a meter latches its over lamp, dBTP. */
  truePeakMax: number;
}
/** Width of the momentary loudness bar of a channel meter, px. */
const LOUD_W = 3;
/** Height of the true-peak over lamp at the top of a meter, px, and the gap below it. */
const LAMP_H = 3;
const LAMP_GAP = 1;
/** Canvas beyond the meters' boxes on every side, px. */
const MARGIN = 1;

export interface MeterSpec {
  group: MeterGroup;
  id: string;
  legs: number;
  /** dBFS labels: left of the bars (masters, every mark) or right of them (channels, the main marks). */
  scale: 'left' | 'right' | null;
}
/** Width of a label column, px. */
const SCALE_W = 17;
const SCALE_FONT = '10px "IBM Plex Sans Condensed", "Arial Narrow", sans-serif';

interface Rect {
  x: number;
  y: number;
  w: number;
  h: number;
}

interface Slot {
  spec: MeterSpec;
  /** Slot key in the meter store, group/id. */
  key: string;
  el: HTMLElement;
  /** Nearest ancestor below the host that clips its content, or null; undefined until measured. */
  clipper: HTMLElement | null | undefined;
  peak: LegBallistics[];
  /** True peak of the bus or channel, a channel's at its meter tap. Drawn as its hold marker. */
  tp: LegBallistics[];
  /** Bus RMS legs; empty for channels. */
  rms: LegBallistics[];
  /** Channel momentary loudness at the meter tap; null for buses. */
  loud: LegBallistics | null;
  rect: Rect;
  clip: Rect | null;
  /** In the viewport, by an IntersectionObserver: only these are measured and drawn. */
  visible: boolean;
  /** Drawn grey: the level is what the channel carries once its mute is released. */
  muted: boolean;
  /** Drawn in the PFL colour: the level is what the channel's PFL listen plays, before its fader. */
  listening: boolean;
  /** A PFL change is pending for the next step, which opens the snap window. */
  snapPending: boolean;
  /** Until this frame time (ms) the bars follow the readings without ballistics. */
  snapUntil: number;
}

interface Colors {
  low: string;
  mid: string;
  high: string;
  well: string;
  line: string;
  text: string;
  loud: string;
  tp: string;
  listen: string;
}

export class MeterLayer {
  private readonly slots = new Map<HTMLElement, Slot>();
  private host: HTMLElement | null = null;
  private canvas: HTMLCanvasElement | null = null;
  private ctx: CanvasRenderingContext2D | null = null;
  private readonly ro = new ResizeObserver(() => this.relayout());
  private readonly mo = new MutationObserver(() => {
    this.readColors();
    this.relayout();
  });
  private stop: (() => void) | null = null;
  /** Reading the box of a meter in a skipped (content-visibility) strip would force its layout. */
  private readonly io = new IntersectionObserver((entries) => {
    for (const e of entries) {
      const s = this.slots.get(e.target as HTMLElement);
      if (s) s.visible = e.isIntersecting;
    }
    this.relayout();
  });
  private layoutDirty = true;
  private drawn = false;
  private lastReceived = -1;
  private lastDraw = 0;
  private dpr = 1;
  private w = 0;
  private h = 0;
  /** The canvas box relative to its place without its transform, px. */
  private box: Rect = { x: 0, y: 0, w: 0, h: 0 };
  private zones: MeterZones = { alignment: -18, permittedMax: -9, truePeakMax: -1 };
  /** Loudness target, LUFS: marked on the momentary loudness bar of channel meters. */
  private target = -23;
  /** Last time levels were written to the meters' accessible values. */
  private lastAria = 0;
  /** Scratch legs for the maxima of the frames since the last draw. */
  private readonly peakIn: number[] = [];
  private readonly tpIn: number[] = [];
  /** Latched overs drawn last, to redraw when one latches or clears. */
  private oversDrawn = 0;
  private marks: number[] = meterMarks(this.zones);
  /** Labels of a narrow channel meter: full scale, the zone boundaries and -40. */
  private mainMarks: number[] = this.channelMarks();
  private colors: Colors = { low: '', mid: '', high: '', well: '', line: '', text: '', loud: '', tp: '', listen: '' };

  constructor(private readonly meters: MeterStore) {}

  /**
   * Starts drawing into `canvas`, anchored at the top left corner of
   * `host`; the layer sets its size and moves it over the visible meters.
   * Meters register before or after.
   */
  attach(host: HTMLElement, canvas: HTMLCanvasElement): void {
    this.host = host;
    this.canvas = canvas;
    this.ctx = canvas.getContext('2d')!;
    this.readColors();
    this.ro.observe(host);
    this.mo.observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme'] });
    host.addEventListener('scroll', this.relayout, { capture: true, passive: true });
    window.addEventListener('resize', this.relayout);
    this.stop = onAnimationFrame((now) => this.frame(now));
  }

  /** Colour boundaries and marked levels follow the shared metering settings. */
  setZones(zones: MeterZones): void {
    if (zones.alignment === this.zones.alignment && zones.permittedMax === this.zones.permittedMax && zones.truePeakMax === this.zones.truePeakMax) return;
    this.zones = { alignment: zones.alignment, permittedMax: zones.permittedMax, truePeakMax: zones.truePeakMax };
    this.marks = meterMarks(this.zones);
    this.mainMarks = this.channelMarks();
    this.relayout();
  }

  setLoudnessTarget(target: number): void {
    if (target === this.target) return;
    this.target = target;
    this.relayout();
  }

  private channelMarks(): number[] {
    return [...new Set([0, this.zones.permittedMax, this.zones.alignment, -40])].sort((a, b) => b - a);
  }

  register(el: HTMLElement, spec: MeterSpec): () => void {
    const legs = (n: number) => Array.from({ length: n }, newLeg);
    const channel = spec.group === 'channels';
    this.slots.set(el, {
      spec,
      key: slotKey(spec.group, spec.id),
      el,
      clipper: undefined,
      peak: legs(spec.legs),
      tp: legs(spec.legs),
      rms: channel ? [] : legs(spec.legs),
      loud: channel ? newLeg() : null,
      rect: { x: 0, y: 0, w: 0, h: 0 },
      clip: null,
      visible: false,
      muted: false,
      listening: false,
      snapPending: false,
      snapUntil: 0,
    });
    this.ro.observe(el);
    this.io.observe(el);
    this.relayout();
    return () => {
      this.slots.delete(el);
      this.ro.unobserve(el);
      this.io.unobserve(el);
      this.relayout();
    };
  }

  /** Draws the meter of `el` in the PFL colour, else in grey while muted, else in its zone colours. */
  setTint(el: HTMLElement, tint: { muted: boolean; listening: boolean }): void {
    const s = this.slots.get(el);
    if (!s || (s.muted === tint.muted && s.listening === tint.listening)) return;
    if (s.listening !== tint.listening) s.snapPending = true;
    s.muted = tint.muted;
    s.listening = tint.listening;
    this.relayout();
  }

  destroy(): void {
    this.stop?.();
    this.ro.disconnect();
    this.io.disconnect();
    this.mo.disconnect();
    this.host?.removeEventListener('scroll', this.relayout, { capture: true });
    window.removeEventListener('resize', this.relayout);
  }

  private clipperOf(el: HTMLElement): HTMLElement | null {
    for (let p = el.parentElement; p && p !== this.host; p = p.parentElement) {
      const o = getComputedStyle(p);
      if (o.overflowX !== 'visible' || o.overflowY !== 'visible') return p;
    }
    return null;
  }

  private readonly relayout = (): void => {
    this.layoutDirty = true;
  };

  private readColors(): void {
    const style = getComputedStyle(document.documentElement);
    const v = (name: string) => style.getPropertyValue(name).trim();
    this.colors = {
      low: v('--meter-low'),
      mid: v('--meter-mid'),
      high: v('--meter-high'),
      well: v('--well'),
      line: v('--line-strong'),
      text: v('--text-dim'),
      loud: v('--meter-loud'),
      tp: v('--meter-tp'),
      listen: v('--listen'),
    };
  }

  /**
   * Reads every rectangle once after a layout change, and fits the canvas
   * to the visible meters: each frame drawn copies every pixel of the
   * canvas, so a canvas the size of the view cost the main thread a few
   * ms a frame for pixels no meter uses. The canvas keeps its layout
   * position, at the corner of the host, and moves by a transform only,
   * which is no layout shift.
   */
  private measure(): void {
    this.layoutDirty = false;
    const canvas = this.canvas!;
    const c = canvas.getBoundingClientRect();
    // Rectangles relative to the canvas's place without its transform.
    const ox = c.left - this.box.x;
    const oy = c.top - this.box.y;
    const rel = (r: DOMRect): Rect => ({ x: r.left - ox, y: r.top - oy, w: r.width, h: r.height });
    const clips = new Map<HTMLElement, Rect>();
    let x0 = Infinity;
    let y0 = Infinity;
    let x1 = -Infinity;
    let y1 = -Infinity;
    for (const s of this.slots.values()) {
      if (!s.visible) continue;
      s.rect = rel(s.el.getBoundingClientRect());
      if (s.clipper === undefined) s.clipper = this.clipperOf(s.el);
      let clip: Rect | null = null;
      if (s.clipper) {
        clip = clips.get(s.clipper) ?? null;
        if (!clip) {
          clip = rel(s.clipper.getBoundingClientRect());
          clips.set(s.clipper, clip);
        }
      }
      s.clip = clip;
      const r = s.rect;
      const left = clip ? Math.max(r.x, clip.x) : r.x;
      const top = clip ? Math.max(r.y, clip.y) : r.y;
      const right = clip ? Math.min(r.x + r.w, clip.x + clip.w) : r.x + r.w;
      const bottom = clip ? Math.min(r.y + r.h, clip.y + clip.h) : r.y + r.h;
      if (right <= left || bottom <= top) continue;
      x0 = Math.min(x0, left);
      y0 = Math.min(y0, top);
      x1 = Math.max(x1, right);
      y1 = Math.max(y1, bottom);
    }
    // One pixel of margin takes the floor mark, drawn on the row below a
    // meter's box. Edges fall on whole device pixels, so the backing
    // store maps one to one onto the screen at any devicePixelRatio.
    const dpr = window.devicePixelRatio || 1;
    let box: Rect = { x: 0, y: 0, w: 0, h: 0 };
    let bw = 1;
    let bh = 1;
    if (x1 > x0 && y1 > y0) {
      const dx0 = Math.floor((x0 - MARGIN) * dpr);
      const dy0 = Math.floor((y0 - MARGIN) * dpr);
      const dx1 = Math.ceil((x1 + MARGIN) * dpr);
      const dy1 = Math.ceil((y1 + MARGIN) * dpr);
      box = { x: dx0 / dpr, y: dy0 / dpr, w: (dx1 - dx0) / dpr, h: (dy1 - dy0) / dpr };
      bw = dx1 - dx0;
      bh = dy1 - dy0;
    }
    if (box.w !== this.w || box.h !== this.h || dpr !== this.dpr) {
      this.w = box.w;
      this.h = box.h;
      this.dpr = dpr;
      canvas.style.width = `${box.w}px`;
      canvas.style.height = `${box.h}px`;
      // Each assignment clears and reallocates the backing store.
      if (canvas.width !== bw) canvas.width = bw;
      if (canvas.height !== bh) canvas.height = bh;
    }
    if (box.x !== this.box.x || box.y !== this.box.y) canvas.style.transform = `translate(${box.x}px, ${box.y}px)`;
    this.box = box;
    for (const s of this.slots.values()) {
      if (!s.visible) continue;
      s.rect.x -= box.x;
      s.rect.y -= box.y;
    }
    for (const clip of clips.values()) {
      clip.x -= box.x;
      clip.y -= box.y;
    }
  }

  private frame(now: number): void {
    const relayout = this.layoutDirty;
    if (relayout) this.measure();
    if (this.w === 0 || this.h === 0) return;
    const received = this.meters.receivedAt;
    const fresh = received > 0 && now - received < STALE_MS;
    const arrived = received !== this.lastReceived;
    const overs = this.meters.overs.size;
    if (!arrived && !relayout && overs === this.oversDrawn && (fresh || !this.falling())) return;
    // Every frame that arrived since the last draw counts, not only the latest.
    const since = arrived ? this.lastReceived : received - 1e-3;
    this.lastReceived = received;
    this.oversDrawn = overs;
    const dt = this.drawn ? now - this.lastDraw : 0;
    this.lastDraw = now;
    this.drawn = true;
    for (const s of this.slots.values()) this.step(s, fresh, since, now, dt);
    this.draw();
    // The last draw before the layer goes idle is described too, so the
    // accessible values end where the bars do.
    if (now - this.lastAria >= ARIA_MS || (!fresh && !this.falling())) {
      this.lastAria = now;
      this.describe();
    }
  }

  /**
   * Writes each visible meter's held peak to its accessible value, at most
   * once per ARIA_MS and only when the whole dB changes: attributes only,
   * no layout.
   */
  private describe(): void {
    for (const s of this.slots.values()) {
      if (!s.visible) continue;
      const peak = Math.round(Math.max(...s.peak.map((l) => l.hold)));
      const over = s.spec.group !== 'monitor' && this.meters.overs.has(s.key);
      const text = peak <= METER_FLOOR_DB ? 'no signal' : `peak ${peak} dBFS${over ? ', true-peak over' : ''}`;
      if (s.el.getAttribute('aria-valuetext') === text) continue;
      s.el.setAttribute('aria-valuenow', String(Math.max(METER_FLOOR_DB, peak)));
      s.el.setAttribute('aria-valuetext', text);
    }
  }

  /** Some bar or peak hold is still above the floor. */
  private falling(): boolean {
    for (const s of this.slots.values()) {
      for (const l of s.peak) if (l.bar > METER_FLOOR_DB || l.hold > METER_FLOOR_DB) return true;
      for (const l of s.tp) if (l.hold > METER_FLOOR_DB) return true;
      for (const l of s.rms) if (l.bar > METER_FLOOR_DB) return true;
      if (s.loud && s.loud.bar > METER_FLOOR_DB) return true;
    }
    return false;
  }

  private step(s: Slot, fresh: boolean, since: number, now: number, dt: number): void {
    const { group, id } = s.spec;
    if (s.snapPending) {
      s.snapPending = false;
      s.snapUntil = now + SNAP_MS;
    }
    const snap = now < s.snapUntil;
    const reading = fresh ? this.meters.get(group, id) : undefined;
    const peak = fresh && this.meters.maxSince(group, id, 'peak', since, this.peakIn);
    const tp = fresh && this.meters.maxSince(group, id, 'truePeak', since, this.tpIn);
    for (let i = 0; i < s.spec.legs; i++) {
      stepLeg(s.peak[i]!, peak ? this.peakIn[i]! : METER_FLOOR_DB, now, dt, snap && peak);
      stepLeg(s.tp[i]!, tp ? this.tpIn[i]! : METER_FLOOR_DB, now, dt, snap && tp);
      if (s.rms[i]) stepLeg(s.rms[i]!, reading?.rms?.[i] ?? METER_FLOOR_DB, now, dt, snap && !!reading);
    }
    if (s.loud) stepLeg(s.loud, reading?.momentary ?? METER_FLOOR_DB, now, dt, snap && !!reading);
  }

  private draw(): void {
    const ctx = this.ctx!;
    ctx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    ctx.clearRect(0, 0, this.w, this.h);
    for (const s of this.slots.values()) {
      if (!s.visible) continue;
      const r = s.rect;
      const c = s.clip ?? { x: 0, y: 0, w: this.w, h: this.h };
      const left = Math.max(r.x, c.x);
      const right = Math.min(r.x + r.w, c.x + c.w);
      const top = Math.max(r.y, c.y);
      const bottom = Math.min(r.y + r.h, c.y + c.h);
      if (right <= left || bottom <= top) continue;
      const partial = left > r.x || right < r.x + r.w || top > r.y || bottom < r.y + r.h;
      if (partial) {
        ctx.save();
        ctx.beginPath();
        ctx.rect(left, top, right - left, bottom - top);
        ctx.clip();
      }
      this.drawMeter(s);
      if (partial) ctx.restore();
    }
  }

  private drawMeter(s: Slot): void {
    const ctx = this.ctx!;
    // A muted meter keeps its well, marks and labels and draws every bar,
    // hold, lamp and target in the label grey; one that listens in PFL
    // draws them in the PFL colour, which wins over the grey: it shows
    // what is heard.
    const tint = (c: string) => ({ ...this.colors, low: c, mid: c, high: c, loud: c, tp: c });
    const colors = s.listening ? tint(this.colors.listen) : s.muted ? tint(this.colors.text) : this.colors;
    const { x: x0, y: top, w, h: full } = s.rect;
    const { legs, scale } = s.spec;
    // The over lamp takes the top of the box; the scale runs below it.
    const y0 = top + LAMP_H + LAMP_GAP;
    const h = full - LAMP_H - LAMP_GAP;
    const scaleL = scale === 'left' ? SCALE_W : 0;
    const scaleR = scale === 'right' ? SCALE_W : 0;
    const pos = (db: number) => y0 + h - meterPosition(db) * h;
    const bar = (x: number, bw: number, fromDb: number, toDb: number, color: string, alpha: number) => {
      const yFrom = pos(fromDb);
      const yTo = pos(toDb);
      if (yFrom - yTo <= 0) return;
      ctx.globalAlpha = alpha;
      ctx.fillStyle = color;
      ctx.fillRect(x, yTo, bw, yFrom - yTo);
    };
    const MID = this.zones.alignment;
    const HIGH = this.zones.permittedMax;
    const zoned = (x: number, bw: number, value: number, alpha: number) => {
      bar(x, bw, METER_FLOOR_DB, Math.min(value, MID), colors.low, alpha);
      if (value > MID) bar(x, bw, MID, Math.min(value, HIGH), colors.mid, alpha);
      if (value > HIGH) bar(x, bw, HIGH, value, colors.high, alpha);
    };
    const zoneColor = (v: number) => (v > HIGH ? colors.high : v > MID ? colors.mid : colors.low);

    ctx.globalAlpha = 1;
    ctx.fillStyle = colors.well;
    ctx.fillRect(x0 + scaleL, top, w - scaleL - scaleR, full);
    // A monitor meter, and a channel without a direct out, shows no true
    // peak, so no lamp; its space stays.
    if (this.meters.hasTruePeak(s.spec.group, s.spec.id)) {
      const over = this.meters.overs.has(s.key);
      ctx.globalAlpha = over ? 1 : 0.5;
      ctx.fillStyle = over ? colors.high : colors.line;
      ctx.fillRect(x0 + scaleL, top, w - scaleL - scaleR, LAMP_H);
      ctx.globalAlpha = 1;
    }
    // A channel meter gives its rightmost LOUD_W pixels to one momentary
    // loudness bar; the legs share the rest.
    const loudW = s.loud ? LOUD_W : 0;
    const inner = w - scaleL - scaleR;
    const legsW = inner - (loudW ? loudW + 1 : 0);
    const gap = legs > 1 ? 1 : 0;
    const bw = Math.max(1, (legsW - gap * (legs - 1)) / legs);
    if (s.loud && s.loud.bar > METER_FLOOR_DB) {
      bar(x0 + scaleL + inner - loudW, loudW, METER_FLOOR_DB, s.loud.bar, colors.loud, 1);
    }
    if (s.loud) {
      // The loudness target on the loudness bar, read in LUFS.
      ctx.globalAlpha = 1;
      ctx.fillStyle = colors.loud;
      ctx.fillRect(x0 + scaleL + inner - loudW - 2, Math.round(pos(this.target)) - 0.5, loudW + 2, 1);
    }
    for (let i = 0; i < legs; i++) {
      const x = x0 + scaleL + i * (bw + gap);
      if (s.rms[i]) {
        zoned(x, bw, s.peak[i]!.bar, 0.45);
        zoned(x, bw, s.rms[i]!.bar, 1);
      } else {
        zoned(x, bw, s.peak[i]!.bar, 1);
      }
      const hold = s.peak[i]!.hold;
      if (hold > METER_FLOOR_DB) {
        ctx.globalAlpha = 1;
        ctx.fillStyle = zoneColor(hold);
        ctx.fillRect(x, pos(hold) - 1, bw, 2);
      }
      const tp = s.tp[i]!.hold;
      if (tp > METER_FLOOR_DB) {
        ctx.globalAlpha = 1;
        ctx.fillStyle = tp > this.zones.truePeakMax ? colors.high : colors.tp;
        ctx.fillRect(x, Math.round(pos(Math.min(tp, 0))) - 0.5, bw, 1);
      }
    }
    ctx.globalAlpha = 1;
    ctx.fillStyle = colors.line;
    for (const mark of this.marks) {
      const y = Math.round(pos(mark)) + 0.5;
      // The alignment level is the thick line.
      ctx.fillRect(x0 + scaleL, mark === MID ? y - 1 : y, inner, mark === MID ? 2 : 0.5);
    }
    if (scale) {
      ctx.fillStyle = colors.text;
      ctx.font = SCALE_FONT;
      ctx.textBaseline = 'middle';
      ctx.textAlign = scale === 'left' ? 'right' : 'left';
      const x = scale === 'left' ? x0 + scaleL - 2 : x0 + w - scaleR + 2;
      for (const mark of scale === 'left' ? this.marks : this.mainMarks) {
        const y = Math.min(y0 + h - 5, Math.max(y0 + 5, pos(mark)));
        ctx.fillText(String(mark), x, y);
      }
    }
  }
}

const KEY = Symbol('meter-layer');

/** Makes `layer` the one that draws every Meter below the calling component. */
export function provideMeterLayer(layer: MeterLayer): MeterLayer {
  return setContext(KEY, layer);
}

export function meterLayer(): MeterLayer {
  const layer = getContext<MeterLayer | undefined>(KEY);
  if (!layer) throw new Error('Meter outside a meter layer');
  return layer;
}
