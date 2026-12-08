// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { MeterLayer } from '../../src/lib/meters/layer';
import { deriveMeterLayout } from '../../src/lib/contract/meterFrame';
import { MeterStore } from '../../src/lib/meters/store';
import { exampleShape } from '../../dev/mock/shape';

interface Box {
  x: number;
  y: number;
  w: number;
  h: number;
}

/** The page box of `el`; a canvas adds its translate, as layout does. */
function place(el: HTMLElement, box: Box): void {
  el.getBoundingClientRect = () => {
    const t = /translate\((-?[\d.]+)px, (-?[\d.]+)px\)/.exec(el.style.transform);
    const x = box.x + (t ? Number(t[1]) : 0);
    const y = box.y + (t ? Number(t[2]) : 0);
    return { x, y, left: x, top: y, width: box.w, height: box.h, right: x + box.w, bottom: y + box.h, toJSON: () => ({}) } as DOMRect;
  };
}

let frames: FrameRequestCallback[] = [];
const layers: MeterLayer[] = [];
let visibility: ((entries: Array<{ target: Element; isIntersecting: boolean }>) => void) | null = null;
const fills: Box[] = [];
/** fillStyle of each fill, in step with `fills`. */
const styles: string[] = [];
/** Clip rectangles of the meters a scroller cuts. */
const clips: Box[] = [];

beforeEach(() => {
  fills.length = 0;
  styles.length = 0;
  clips.length = 0;
  document.documentElement.style.setProperty('--meter-loud', '#00f');
  document.documentElement.style.setProperty('--text-dim', '#888');
  document.documentElement.style.setProperty('--listen', '#ffb000');
  vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => frames.push(cb));
  vi.stubGlobal(
    'IntersectionObserver',
    class {
      constructor(cb: typeof visibility) {
        visibility = cb;
      }
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  );
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  );
});
afterEach(() => {
  // The animation-frame loop is shared: it stops once no layer is left.
  for (const l of layers.splice(0)) l.destroy();
  frame(0);
  vi.unstubAllGlobals();
});

function frame(now: number): void {
  const due = frames;
  frames = [];
  for (const cb of due) cb(now);
}

function context(): CanvasRenderingContext2D {
  const ctx: Record<string, unknown> = {
    fillRect: (x: number, y: number, w: number, h: number) => {
      fills.push({ x, y, w, h });
      styles.push(String(ctx.fillStyle));
    },
    fillText() {},
    clearRect() {},
    setTransform() {},
    save() {},
    restore() {},
    beginPath() {},
    rect: (x: number, y: number, w: number, h: number) => clips.push({ x, y, w, h }),
    clip() {},
  };
  return ctx as unknown as CanvasRenderingContext2D;
}

/** A 1600x932 view with a meter layer over it, as the mixer has. */
function view() {
  const host = document.createElement('div');
  const canvas = document.createElement('canvas');
  host.append(canvas);
  document.body.append(host);
  place(host, { x: 0, y: 44, w: 1600, h: 932 });
  place(canvas, { x: 0, y: 44, w: 1600, h: 932 });
  canvas.getContext = (() => context()) as unknown as HTMLCanvasElement['getContext'];
  const layer = new MeterLayer(new MeterStore());
  layer.attach(host, canvas);
  layers.push(layer);
  const meter = (parent: HTMLElement, box: Box, id: string) => {
    const el = document.createElement('div');
    parent.append(el);
    place(el, box);
    layer.register(el, { group: 'channels', id, legs: 1, scale: null });
    return el;
  };
  return { host, canvas, layer, meter };
}

/** Every fill lies on the canvas, whose CSS box is `w` by `h`. */
function inside(w: number, h: number): boolean {
  return fills.every((f) => f.x >= 0 && f.y >= 0 && f.x + f.w <= w && f.y + f.h <= h);
}

describe('muted meter', () => {
  it('draws the loudness target in the label grey while muted, and in its colour again once released', () => {
    const { host, layer, meter } = view();
    const a = meter(host, { x: 60, y: 320, w: 30, h: 580 }, 'ch1');
    visibility!([{ target: a, isIntersecting: true }]);
    // The target line is the one 1 px fill of a channel's loudness bar.
    const target = () => styles[fills.findIndex((f) => f.h === 1)];
    frame(16);
    expect(target()).toBe('#00f');
    layer.setTint(a, { muted: true, listening: false });
    fills.length = styles.length = 0;
    frame(32);
    expect(target()).toBe('#888');
    layer.setTint(a, { muted: false, listening: false });
    fills.length = styles.length = 0;
    frame(48);
    expect(target()).toBe('#00f');
  });
});

describe('meter listening in PFL', () => {
  it('draws the loudness target in the PFL colour, over the muted grey, and in its colour again once released', () => {
    const { host, layer, meter } = view();
    const a = meter(host, { x: 60, y: 320, w: 30, h: 580 }, 'ch1');
    visibility!([{ target: a, isIntersecting: true }]);
    const target = () => styles[fills.findIndex((f) => f.h === 1)];
    const draw = (t: number) => {
      fills.length = styles.length = 0;
      frame(t);
    };
    draw(16);
    expect(target()).toBe('#00f');
    layer.setTint(a, { muted: false, listening: true });
    draw(32);
    expect(target()).toBe('#ffb000');
    layer.setTint(a, { muted: true, listening: true });
    draw(48);
    expect(target()).toBe('#ffb000');
    layer.setTint(a, { muted: true, listening: false });
    draw(64);
    expect(target()).toBe('#888');
    layer.setTint(a, { muted: false, listening: false });
    draw(80);
    expect(target()).toBe('#00f');
  });
});

describe('meter bars on a PFL change', () => {
  const shape = exampleShape();
  const layout = deriveMeterLayout(shape);
  const level = (db: number) => new Float32Array(layout.valueCount).fill(db);
  const barOf = (layer: MeterLayer, el: HTMLElement) =>
    (layer as unknown as { slots: Map<HTMLElement, { peak: Array<{ bar: number }> }> }).slots.get(el)!.peak[0]!.bar;

  /** A layer fed by `store`, with one visible channel meter ch1. */
  function fed() {
    const { host, layer, meter } = view();
    const store = (layer as unknown as { meters: MeterStore }).meters;
    store.setShape(shape);
    const a = meter(host, { x: 60, y: 320, w: 30, h: 580 }, 'ch1');
    visibility!([{ target: a, isIntersecting: true }]);
    return { layer, store, a };
  }

  it('jump to the new level when PFL switches, also after frames of the old level arrived late', () => {
    const { layer, store, a } = fed();
    store.ingest('r1', level(-6), 10);
    frame(20);
    expect(barOf(layer, a)).toBe(-6);
    layer.setTint(a, { muted: false, listening: true });
    // Frames from before the engine applied the new tap: the bar shows them as they are.
    store.ingest('r1', level(-6), 40);
    frame(50);
    expect(barOf(layer, a)).toBe(-6);
    // The first frame at the new, lower level: no slide down from the old one.
    store.ingest('r1', level(-30), 80);
    frame(90);
    expect(barOf(layer, a)).toBe(-30);
    // The same on switching PFL off, to a higher level.
    layer.setTint(a, { muted: false, listening: false });
    store.ingest('r1', level(-30), 120);
    frame(130);
    store.ingest('r1', level(-6), 160);
    frame(170);
    expect(barOf(layer, a)).toBe(-6);
  });

  it('fall at the display ballistics again once the snap window has passed, and on a mute change', () => {
    const { layer, store, a } = fed();
    store.ingest('r1', level(-6), 10);
    frame(20);
    layer.setTint(a, { muted: true, listening: false });
    store.ingest('r1', level(-30), 40);
    frame(60);
    expect(barOf(layer, a)).toBeGreaterThan(-8);
    layer.setTint(a, { muted: true, listening: true });
    frame(70);
    store.ingest('r1', level(-6), 80);
    frame(90);
    store.ingest('r1', level(-30), 1000);
    frame(1010);
    expect(barOf(layer, a)).toBeGreaterThan(-30);
  });
});

describe('meter layer canvas', () => {
  it('covers the visible meters only, not the whole view', () => {
    const { host, canvas, meter } = view();
    const a = meter(host, { x: 60, y: 320, w: 30, h: 580 }, 'ch1');
    const b = meter(host, { x: 146, y: 320, w: 30, h: 580 }, 'ch2');
    const hidden = meter(host, { x: 1400, y: 100, w: 30, h: 580 }, 'ch3');
    visibility!([
      { target: a, isIntersecting: true },
      { target: b, isIntersecting: true },
      { target: hidden, isIntersecting: false },
    ]);
    frame(16);
    // Each frame drawn copies every pixel of the canvas: a 1600x932
    // backing store is 13x the 118x582 the two meters and the margin use.
    expect([canvas.width, canvas.height]).toEqual([118, 582]);
    expect([canvas.style.width, canvas.style.height]).toEqual(['118px', '582px']);
    expect(canvas.style.transform).toBe('translate(59px, 275px)');
    // The wells are drawn where the meters are on the page.
    expect(fills[0]).toEqual({ x: 1, y: 1, w: 30, h: 580 });
    expect(fills.some((f) => f.x === 87 && f.y === 1 && f.w === 30 && f.h === 580)).toBe(true);
  });

  it('keeps the floor mark, on the row below a meter, on the canvas', () => {
    const { host, canvas, meter } = view();
    const a = meter(host, { x: 60, y: 320, w: 30, h: 580 }, 'ch1');
    visibility!([{ target: a, isIntersecting: true }]);
    frame(16);
    // The floor mark: a hairline at the meter's bottom edge plus half a pixel.
    expect(fills.some((f) => f.y === 581.5 && f.h === 0.5)).toBe(true);
    expect(inside(32, 582)).toBe(true);
    expect([canvas.style.width, canvas.style.height]).toEqual(['32px', '582px']);
  });

  it('follows the meters after a layout change, measured from its place before the transform', () => {
    const { host, canvas, layer, meter } = view();
    const a = meter(host, { x: 60, y: 320, w: 30, h: 580 }, 'ch1');
    visibility!([{ target: a, isIntersecting: true }]);
    frame(16);
    expect(canvas.style.transform).toBe('translate(59px, 275px)');
    place(a, { x: 200, y: 300, w: 30, h: 600 });
    (layer as unknown as { relayout: () => void }).relayout();
    fills.length = 0;
    frame(32);
    expect([canvas.width, canvas.height]).toEqual([32, 602]);
    expect(canvas.style.transform).toBe('translate(199px, 255px)');
    expect(fills[0]).toEqual({ x: 1, y: 1, w: 30, h: 600 });
  });

  it('leaves out the part of a meter its scroller clips, and clips that meter in canvas coordinates', () => {
    const { host, canvas, meter } = view();
    const scroller = document.createElement('div');
    scroller.style.overflowX = 'auto';
    host.append(scroller);
    place(scroller, { x: 0, y: 75, w: 822, h: 900 });
    const a = meter(scroller, { x: 740, y: 320, w: 30, h: 580 }, 'ch9');
    const cut = meter(scroller, { x: 812, y: 320, w: 30, h: 580 }, 'ch10');
    visibility!([
      { target: a, isIntersecting: true },
      { target: cut, isIntersecting: true },
    ]);
    frame(16);
    expect([canvas.width, canvas.height]).toEqual([84, 582]);
    expect(canvas.style.transform).toBe('translate(739px, 275px)');
    // The scroller's right edge, x 822 on the page, is x 83 on the canvas:
    // only the 10 px of the cut meter left of it are drawn.
    expect(clips).toEqual([{ x: 73, y: 1, w: 10, h: 580 }]);
  });

  it('gives the backing store a device pixel per device pixel at devicePixelRatio 2', () => {
    vi.stubGlobal('devicePixelRatio', 2);
    const { host, canvas, meter } = view();
    const a = meter(host, { x: 60, y: 320, w: 30, h: 580 }, 'ch1');
    visibility!([{ target: a, isIntersecting: true }]);
    frame(16);
    expect([canvas.style.width, canvas.style.height]).toEqual(['32px', '582px']);
    expect([canvas.width, canvas.height]).toEqual([64, 1164]);
  });

  it('puts the canvas edges on whole device pixels at devicePixelRatio 1.25', () => {
    vi.stubGlobal('devicePixelRatio', 1.25);
    const { host, canvas, meter } = view();
    const a = meter(host, { x: 60, y: 320, w: 30, h: 580 }, 'ch1');
    visibility!([{ target: a, isIntersecting: true }]);
    frame(16);
    // At 59 CSS px a canvas edge would sit at device pixel 73.75 and the
    // backing store would be resampled; it starts at device pixel 73.
    expect(canvas.style.transform).toBe('translate(58.4px, 274.4px)');
    expect([canvas.style.width, canvas.style.height]).toEqual(['32.8px', '583.2px']);
    expect([canvas.width, canvas.height]).toEqual([41, 729]);
    expect(inside(32.8, 583.2)).toBe(true);
  });

  it('shrinks to nothing, and draws nothing, once no meter is visible', () => {
    const { host, canvas, meter } = view();
    const a = meter(host, { x: 60, y: 320, w: 30, h: 580 }, 'ch1');
    visibility!([{ target: a, isIntersecting: true }]);
    frame(16);
    visibility!([{ target: a, isIntersecting: false }]);
    fills.length = 0;
    frame(32);
    expect([canvas.width, canvas.height]).toEqual([1, 1]);
    expect([canvas.style.width, canvas.style.height]).toEqual(['0px', '0px']);
    expect(fills).toEqual([]);
  });
});
