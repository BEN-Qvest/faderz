<script lang="ts">
  import { meterLayer } from '../lib/meters/layer';
  import type { MeterGroup } from '../lib/meters/store';

  interface Props {
    group: MeterGroup;
    id: string;
    legs: number;
    scale?: 'left' | 'right' | null;
    label?: string;
    /** Draw the meter grey: its level is what the element carries once a mute is released. */
    muted?: boolean;
    /** Draw the meter in the PFL colour: its level is the one the channel's PFL plays, before its fader. */
    listening?: boolean;
  }
  let { group, id, legs, scale = null, label = 'meter', muted = false, listening = false }: Props = $props();

  // The view's meter layer draws into this element's box.
  const layer = meterLayer();
  let el: HTMLDivElement | undefined = $state();
  $effect(() => layer.register(el!, { group, id, legs, scale }));
  // Apart from the registration, which a change of muted would restart.
  // A new registration replaces the slot and its grey, so this reruns
  // with it.
  $effect(() => {
    void [group, id, legs, scale];
    layer.setMuted(el!, muted);
  });
  $effect(() => {
    void [group, id, legs, scale];
    layer.setListening(el!, listening);
  });
</script>

<!-- The meter layer writes aria-valuenow and aria-valuetext about once a second. -->
<div class="meter" role="meter" aria-label={label} aria-valuemin={-60} aria-valuemax={0} aria-valuenow={-60} aria-valuetext="no signal" data-meter={`${group}/${id}`} data-muted={muted ? 'true' : undefined} data-listening={listening ? 'true' : undefined} bind:this={el}></div>

<style>
  .meter {
    position: relative;
    width: 100%;
    height: 100%;
    min-height: 0;
    border-radius: 2px;
  }
</style>
