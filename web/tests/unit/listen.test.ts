import { describe, expect, it } from 'vitest';
import { listensInPfl } from '../../src/lib/audio/listen';
import type { VcaState } from '../../src/lib/contract/types';

const vca = (solo: VcaState['solo'], members: string[]): VcaState => ({ offset: 0, mute: false, members, solo });

// The cases of `a_channel_in_pfl_reads_its_level_before_the_fader` in
// src/mix/tests.rs, which pins the same rule.
describe('listensInPfl', () => {
  it('is true for the own solo pfl and not for afl or off', () => {
    expect(listensInPfl('ch1', 'pfl', [])).toBe(true);
    expect(listensInPfl('ch1', 'afl', [])).toBe(false);
    expect(listensInPfl('ch1', 'off', [])).toBe(false);
    expect(listensInPfl('ch1', undefined, [])).toBe(false);
  });

  it('is true for the pfl of a VCA the channel is a member of, and only then', () => {
    expect(listensInPfl('ch1', 'off', [vca('pfl', ['ch1'])])).toBe(true);
    expect(listensInPfl('ch1', 'off', [vca('afl', ['ch1'])])).toBe(false);
    expect(listensInPfl('ch1', 'off', [vca('pfl', ['ch2'])])).toBe(false);
    expect(listensInPfl('ch1', 'off', [vca('off', ['ch1']), vca('pfl', ['ch1', 'ch2'])])).toBe(true);
  });
});
