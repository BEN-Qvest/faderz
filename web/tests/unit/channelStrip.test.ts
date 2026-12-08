// @vitest-environment happy-dom
import { describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import ChannelStrip from '../../src/components/ChannelStrip.svelte';
import { INITIAL_STATUS, MixerStore, mixerContext } from '../../src/lib/state/mixer.svelte';
import type { ToWorker } from '../../src/lib/sync/messages';
import { exampleShape, initialState } from '../../dev/mock/shape';

// The strip's meter draws on a view's meter layer; none is needed here.
vi.mock('../../src/lib/meters/layer', () => ({ meterLayer: () => ({ register: () => () => {}, setMuted: (el: HTMLElement, muted: boolean) => el.dataset.layerMuted = String(muted), setListening: (el: HTMLElement, on: boolean) => el.dataset.layerListening = String(on) }) }));

const TAP = '/channels/ch1/meterTap';
const LIVE = { ...INITIAL_STATUS, link: 'Live' as const };

function strip(viewer = false) {
  const s = new MixerStore();
  const posted: ToWorker[] = [];
  s.attach({ post: (m) => posted.push(m) });
  const shape = exampleShape();
  s.apply({ type: 'patch', input: 0, snapshot: { shape, state: initialState(shape), owners: {} }, changes: [], owners: [], status: LIVE });
  s.viewer = viewer;
  const target = document.createElement('div');
  document.body.append(target);
  const channel = shape.channels.find((c) => c.id === 'ch1')!;
  const c = mount(ChannelStrip, { target, props: { channel, index: 0, selected: false, onselect: () => {} }, context: mixerContext(s) });
  flushSync();
  const key = () => target.querySelector<HTMLButtonElement>('[data-testid="tap-key-ch1"]')!;
  const shown = () => target.querySelector('[data-testid="tap-ch1"]')!.textContent;
  const sets = () => posted.filter((m) => m.type === 'set');
  return { s, c, key, shown, sets, target };
}

describe('channel strip meter tap key', () => {
  it('shows the tap and switches a post-fader meter to pre-fader and back through the control path', () => {
    const { c, key, shown, sets, target } = strip();
    expect(shown()).toBe('POST');
    expect(key().getAttribute('aria-label')).toBe('Pres 1 meter tap, post-fader: switch to pre-fader');
    key().click();
    flushSync();
    expect(sets()).toEqual([{ type: 'set', path: TAP, value: 'preFader' }]);
    expect(shown()).toBe(' PRE');
    expect(target.querySelector('[role="meter"]')!.getAttribute('aria-label')).toBe('Pres 1 meter, pre-fader');
    key().click();
    flushSync();
    expect(sets().at(-1)).toEqual({ type: 'set', path: TAP, value: 'postFader' });
    unmount(c);
  });

  it('takes an input tap, set in the processing panel, to post-fader', () => {
    const { s, c, key, shown, sets } = strip();
    s.apply({ type: 'patch', input: 0, changes: [[TAP, 'input']], owners: [] });
    flushSync();
    expect(shown()).toBe('  IN');
    key().click();
    expect(sets()).toEqual([{ type: 'set', path: TAP, value: 'postFader' }]);
    unmount(c);
  });

  it('shows a viewer the tap and sends nothing when pressed', () => {
    const { c, key, shown, sets } = strip(true);
    expect(shown()).toBe('POST');
    expect(key().getAttribute('aria-disabled')).toBe('true');
    key().click();
    flushSync();
    expect(sets()).toEqual([]);
    expect(shown()).toBe('POST');
    unmount(c);
  });
});

describe('channel strip meter while muted', () => {
  const greyed = (target: HTMLElement) => target.querySelector<HTMLElement>('[role="meter"]')!;

  it('greys a post-fader meter for a channel mute and for a VCA mute alike, and not otherwise', () => {
    const { s, c, target } = strip();
    const state = (changes: Array<[string, unknown]>) => {
      s.apply({ type: 'patch', input: 0, changes, owners: [] });
      flushSync();
    };
    expect(greyed(target).dataset.muted).toBeUndefined();
    state([['/channels/ch1/mute', true]]);
    expect(greyed(target).dataset.muted).toBe('true');
    expect(greyed(target).dataset.layerMuted).toBe('true');
    expect(greyed(target).getAttribute('aria-label')).toBe('Pres 1 meter, post-fader, muted');
    // The MUTE key keeps its look: filled for the channel's own mute.
    const mute = target.querySelector('[data-path="/channels/ch1/mute"]')!;
    expect(mute.getAttribute('aria-pressed')).toBe('true');
    expect(mute.classList.contains('vca-muted')).toBe(false);
    state([['/channels/ch1/mute', false]]);
    expect(greyed(target).dataset.muted).toBeUndefined();
    state([['/vcas/vca1/mute', true]]);
    expect(greyed(target).dataset.muted).toBe('true');
    expect(mute.getAttribute('aria-pressed')).toBe('false');
    expect(mute.classList.contains('vca-muted')).toBe(true);
    // Pre-fader, the meter never went silent: nothing to grey.
    state([[TAP, 'preFader']]);
    expect(greyed(target).dataset.muted).toBeUndefined();
    state([[TAP, 'postFader'], ['/vcas/vca1/mute', false]]);
    expect(greyed(target).dataset.muted).toBeUndefined();
    unmount(c);
  });
});

describe('channel strip effective gain', () => {
  it('draws the floor of a VCA-lowered gain as the minus-infinity sign, and other levels as text', () => {
    const { s, c, target } = strip();
    const eff = () => target.querySelector('.vca .eff')!;
    s.apply({ type: 'patch', input: 0, changes: [['/channels/ch1/fader', -10], ['/vcas/vca1/offset', -3]], owners: [] });
    flushSync();
    expect(eff().querySelector('svg')).toBeNull();
    expect(eff().textContent!.trim()).toBe('-13.0');
    s.apply({ type: 'patch', input: 0, changes: [['/vcas/vca1/offset', -90]], owners: [] });
    flushSync();
    expect(eff().querySelector('svg')).not.toBeNull();
    expect(eff().textContent!.trim()).toBe('');
    unmount(c);
  });
});

describe('channel strip meter while listening in PFL', () => {
  const meter = (target: HTMLElement) => target.querySelector<HTMLElement>('[role="meter"]')!;
  const patch = (s: MixerStore, changes: Array<[string, unknown]>) => {
    s.apply({ type: 'patch', input: 0, changes, owners: [] });
    flushSync();
  };

  it('draws the meter in the PFL colour for the own solo and for a VCA\'s, not for AFL', () => {
    const { s, c, target } = strip();
    expect(meter(target).dataset.listening).toBeUndefined();
    patch(s, [['/channels/ch1/solo', 'afl']]);
    expect(meter(target).dataset.listening).toBeUndefined();
    patch(s, [['/channels/ch1/solo', 'pfl']]);
    expect(meter(target).dataset.listening).toBe('true');
    expect(meter(target).dataset.layerListening).toBe('true');
    expect(meter(target).getAttribute('aria-label')).toBe('Pres 1 meter, post-fader, PFL');
    patch(s, [['/channels/ch1/solo', 'off']]);
    expect(meter(target).dataset.listening).toBeUndefined();
    expect(meter(target).dataset.layerListening).toBe('false');
    patch(s, [['/vcas/vca1/solo', 'afl']]);
    expect(meter(target).dataset.listening).toBeUndefined();
    patch(s, [['/vcas/vca1/solo', 'pfl']]);
    expect(meter(target).dataset.listening).toBe('true');
    patch(s, [['/vcas/vca1/solo', 'off']]);
    expect(meter(target).dataset.listening).toBeUndefined();
    unmount(c);
  });

  it('wins over the muted grey, at every tap, and the grey returns with PFL off', () => {
    const { s, c, target } = strip();
    patch(s, [['/channels/ch1/mute', true], ['/vcas/vca1/mute', true]]);
    expect(meter(target).dataset.muted).toBe('true');
    patch(s, [['/channels/ch1/solo', 'pfl']]);
    expect(meter(target).dataset.muted).toBeUndefined();
    expect(meter(target).dataset.listening).toBe('true');
    expect(meter(target).getAttribute('aria-label')).toBe('Pres 1 meter, post-fader, PFL');
    patch(s, [[TAP, 'input']]);
    expect(meter(target).dataset.listening).toBe('true');
    expect(meter(target).getAttribute('aria-label')).toMatch(/, PFL$/);
    patch(s, [[TAP, 'postFader'], ['/channels/ch1/solo', 'off']]);
    expect(meter(target).dataset.listening).toBeUndefined();
    expect(meter(target).dataset.muted).toBe('true');
    unmount(c);
  });
});
