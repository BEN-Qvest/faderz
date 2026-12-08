// @vitest-environment happy-dom
import { describe, expect, it, vi } from 'vitest';
import { flushSync, mount, unmount } from 'svelte';
import Meter from '../../src/components/Meter.svelte';

// A layer that keeps a slot's grey the way the real one does: a new
// registration replaces the slot, and with it the grey.
const calls: string[] = [];
vi.mock('../../src/lib/meters/layer', () => ({
  meterLayer: () => ({
    register: (_el: HTMLElement, spec: { legs: number }) => {
      calls.push(`register ${spec.legs}`);
      return () => {};
    },
    setMuted: (_el: HTMLElement, muted: boolean) => calls.push(`muted ${muted}`),
    setListening: (_el: HTMLElement, on: boolean) => calls.push(`listening ${on}`),
  }),
}));

describe('Meter muted flag', () => {
  it('is set again after a registration that replaces the slot', () => {
    calls.length = 0;
    const props = $state({ group: 'channels' as const, id: 'ch1', legs: 1, muted: true });
    const target = document.createElement('div');
    document.body.append(target);
    const c = mount(Meter, { target, props });
    flushSync();
    expect(calls).toEqual(['register 1', 'muted true', 'listening false']);
    props.legs = 2;
    flushSync();
    expect(calls.slice(3)).toEqual(['register 2', 'muted true', 'listening false']);
    unmount(c);
  });
});

describe('Meter listening flag', () => {
  it('is set again after a registration that replaces the slot', () => {
    calls.length = 0;
    const props = $state({ group: 'channels' as const, id: 'ch1', legs: 1, listening: true });
    const target = document.createElement('div');
    document.body.append(target);
    const c = mount(Meter, { target, props });
    flushSync();
    expect(calls).toEqual(['register 1', 'muted false', 'listening true']);
    props.legs = 2;
    flushSync();
    expect(calls.slice(3)).toEqual(['register 2', 'muted false', 'listening true']);
    unmount(c);
  });
});
