import type { Id, Solo, VcaState } from '../contract/types';

/**
 * Whether channel `id` listens in PFL: its own solo is `pfl`, or the solo
 * of a VCA it is a member of is. A VCA's solo listens to every member as
 * if the member had it set. Mirrors `listens` in src/mix.rs.
 */
export function listensInPfl(id: Id, own: Solo | undefined, vcas: Iterable<VcaState>): boolean {
  if (own === 'pfl') return true;
  for (const v of vcas) if (v.solo === 'pfl' && v.members.includes(id)) return true;
  return false;
}
