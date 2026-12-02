// Page-side view of the mixer. The sync worker owns the connections and the
// replicated state; this store renders it. It applies the worker's patches
// leaf by leaf to the Svelte state proxy and forwards the operator's
// writes, touches and releases. A write shows its local value at once; the
// worker holds back server values of a control while a write of it is
// unanswered, and a patch built before the worker saw a write does not
// overwrite that write's value.

import { SvelteMap, SvelteSet } from 'svelte/reactivity';
import { getContext } from 'svelte';
import type { InputHealth, LoudnessHealth, Owner, Owners, PresentSession, Selection, Shape, State } from '../contract/types';
import { MeterStore } from '../meters/store';
import type { Patch, SyncStatus, ToWorker } from '../sync/messages';
import { handleTag } from '../net/handle';
import { getAt, setAt } from './pointer';
import { describePath } from './paths';
import { writesLockReason } from './writes';
import { REQUEST_INTERVAL_MS } from '../contract/protocol';

export interface Port {
  post(msg: ToWorker): void;
}

export interface Notice {
  id: number;
  /** request: another session asks for a control this one holds. */
  kind: 'conflict' | 'error' | 'info' | 'request';
  text: string;
  /** Notices with one key (a control path) are one notice, counted. */
  key?: string;
  /** The control a held-control or a request notice is about. */
  path?: string;
  count: number;
}

export interface PatchStats {
  /** Duration of the last patch application, ms. */
  last: number;
  max: number;
  count: number;
}

export const INITIAL_STATUS: SyncStatus = {
  link: 'Connecting',
  standby: 'Idle',
  session: '',
  handle: '',
  you: null,
  primaryReplica: null,
  primaryEndpoint: null,
  standbyReplica: null,
  pendingKeys: [],
  replicas: [],
  build: null,
  revision: 0,
  outbox: 0,
  failover: null,
  touching: [],
  lastSync: null,
  meterCredits: 0,
  ahead: null,
};

const NOTICE_LIMIT = 5;

export class MixerStore {
  shape = $state.raw<Shape | null>(null);
  state = $state<State | null>(null);
  owners = $state<Owners>({});
  status = $state.raw<SyncStatus>(INITIAL_STATUS);
  counters = $state.raw<Record<string, number>>({});
  /** Each channel's input, from the same reading as the counters. */
  counterInputs = $state.raw<InputHealth[]>([]);
  /** Each bus, aux and mix-minus loudness measurement, from the same reading, by id. */
  loudnessHealth = $state.raw<Record<string, LoudnessHealth>>({});
  countersReplica = $state<string | null>(null);
  meterReplica = $state<string | null>(null);
  notices = $state<Notice[]>([]);
  /** What every session has selected, this one included. */
  selections = $state.raw<Selection[]>([]);
  /**
   * The latest element a control surface signed in as this screen's
   * principal selected with its SELECT key: the screen opens its panel.
   * A new object per selection; a surface dropping or leaving its
   * selection closes nothing.
   */
  surfaceSelect = $state.raw<{ element: string } | null>(null);
  /**
   * The latest element such a surface closed with its SELECT key pressed
   * again: the screen closes its panel if it shows that element. A new
   * object per close.
   */
  surfaceClose = $state.raw<{ element: string } | null>(null);
  /**
   * FOLLOW on this screen: its strips follow the first surface's bank and,
   * while every session is anonymous, its panel follows surfaces' SELECT.
   * Off by default.
   */
  follow = $state(false);
  /** What each such surface had selected or closed, by handle, at the last selections. */
  private surfaces = new Map<string, Selection>();
  /** The sessions connected to the primary's replica, this one included. */
  presence = $state.raw<PresentSession[]>([]);
  /** Page time (Date.now()) when the worker last reported a failover. */
  failoverAt = $state<number | null>(null);
  /** Controls under the pointer or a keyboard adjust. */
  readonly held = new SvelteSet<string>();
  /** Controls whose last write was refused because another session owns them. */
  readonly conflicts = new SvelteMap<string, number>();
  readonly meters = new MeterStore();
  readonly patchStats: PatchStats = { last: 0, max: 0, count: 0 };

  private port: Port | null = null;
  private posted = 0;
  /** The page message that carried the latest command (set, touch or release). */
  private commanded = 0;
  /** The page messages the worker had processed by the last patch. */
  private processed = 0;
  /** Writes by page message number; a patch built before that message does not overwrite them. */
  private readonly localWrites = new Map<string, { input: number; value: unknown }>();
  private noticeId = 0;
  /** Page time of the last control request per control. */
  private readonly requested = new Map<string, number>();

  attach(port: Port): void {
    this.port = port;
  }

  get revision(): number {
    return this.status.revision;
  }

  get endpoint(): string | null {
    return this.status.primaryEndpoint;
  }

  get pendingCount(): number {
    return this.status.outbox;
  }

  /** FINE latch: faders, pans and parameters move at a tenth of their travel, as with Shift held. */
  fine = $state(false);
  /** The operator locked this screen: it shows everything and changes nothing. */
  deskLock = $state(false);
  /** Signed in as a viewer, whose writes the server refuses. */
  viewer = $state(false);
  /** Why write controls are disabled and send nothing (a viewer's console, or the link transmits no commands), or null. */
  readonly lockReason = $derived(this.viewer ? 'signed in as a viewer' : writesLockReason(this.status));
  /** Write controls are disabled and send nothing: for lockReason, or the desk is locked. */
  readonly locked = $derived(this.lockReason !== null || this.deskLock);
  /**
   * The serving replica reports that it cannot commit: audio runs on the
   * last committed state, and what is written now is answered not
   * applied and sent again until a replica commits it or it expires.
   */
  readonly notCommitting = $derived(this.status.replicas.find((r) => r.id === this.status.primaryReplica)?.commitable === false);

  /** A key whose write is not committed while the serving replica cannot commit: it shows its state desaturated. */
  pendingKey(path: string): boolean {
    return this.notCommitting && this.status.pendingKeys.includes(path);
  }

  // ---- reading -----------------------------------------------------------

  value<T>(path: string): T {
    return getAt(this.state, path) as T;
  }

  ownerOf(path: string): Owner | null {
    return this.owners[path] ?? null;
  }

  isMine(owner: Owner | null): boolean {
    const you = this.status.you;
    if (!owner) return false;
    if (you) return owner.principal === you.principal && owner.handle === you.handle;
    return owner.handle === this.status.handle;
  }

  ownedByOther(path: string): boolean {
    const o = this.ownerOf(path);
    return o !== null && !this.isMine(o);
  }

  /**
   * Display name of an owner: "you", a console's name with its principal,
   * or kind and handle tag.
   */
  ownerLabel(owner: Owner | null): string {
    if (!owner) return 'another session';
    if (this.isMine(owner)) return 'you';
    const principal = owner.principal === 'anonymous' ? '' : `${owner.principal} `;
    if (owner.kind === 'console') {
      const c = this.state?.consoles.find((x) => x.handle === owner.handle);
      if (c) return owner.principal === 'anonymous' ? c.name : `${c.name} (${owner.principal})`;
    }
    const kind = owner.kind === 'ui' ? 'web client' : owner.kind;
    return `${principal}${kind} ${handleTag(owner.handle)}`;
  }

  /** Other sessions that have selected an element. */
  selectedBy(id: string): Owner[] {
    return this.selections.filter((s) => s.element === id && !s.closed && !this.isMine(s.session)).map((s) => s.session);
  }

  /** One character for an owner: its principal's initial, or the first of the handle tag other screens show. */
  ownerInitial(owner: Owner): string {
    return owner.principal === 'anonymous' ? handleTag(owner.handle).charAt(0) : owner.principal.charAt(0).toUpperCase();
  }

  /**
   * An owner in a form that fits a small slot: "you", a console's name, or
   * the handle tag other screens show for a session.
   */
  ownerShort(owner: Owner): string {
    if (this.isMine(owner)) return 'you';
    const c = owner.kind === 'console' ? this.state?.consoles.find((x) => x.handle === owner.handle) : undefined;
    return c ? c.name : handleTag(owner.handle);
  }

  // ---- writing -----------------------------------------------------------

  set(path: string, value: unknown): void {
    if (!this.state || this.locked) return;
    setAt(this.state as unknown as Record<string, unknown>, path, value);
    this.post({ type: 'set', path, value });
    this.localWrites.set(path, { input: this.posted, value });
  }

  touch(path: string): void {
    if (this.locked || this.held.has(path)) return;
    this.held.add(path);
    this.post({ type: 'touch', path });
  }

  /**
   * A gesture on a control another session holds: nothing is sent, the
   * control flashes and the notice names the holder, at once rather than
   * after a refused round trip. Returns true when the control is held.
   */
  refuseIfHeld(path: string): boolean {
    const owner = this.ownerOf(path);
    if (owner === null || this.isMine(owner)) return false;
    this.conflicts.set(path, Date.now());
    this.notify('conflict', `${describePath(path, this.shape)} is held by ${this.ownerLabel(owner)}`, path);
    return true;
  }

  /** Notes the change of a surface's selection that `surfaceSelect` or `surfaceClose` carries. */
  private followSurfaces(list: Selection[]): void {
    const you = this.status.you;
    if (!you) return;
    const now = new Map(list.filter((s) => s.session.kind === 'console' && s.session.principal === you.principal).map((s) => [s.session.handle, s]));
    const changed = [...now.values()].find((s) => {
      const was = this.surfaces.get(s.session.handle);
      return !was || was.element !== s.element || !was.closed !== !s.closed;
    });
    this.surfaces = now;
    // While every session is anonymous, everyone in the room is the same user: then only with FOLLOW on.
    if (!changed || !(this.follow || you.principal !== 'anonymous')) return;
    if (changed.closed) this.surfaceClose = { element: changed.element };
    else this.surfaceSelect = { element: changed.element };
  }

  /** Tells other screens what this one has selected; not a write, so sent while locked too. */
  select(element: string | null): void {
    this.post({ type: 'select', element });
  }

  /**
   * Asks the session that holds a control to give it up. At most one
   * request per control every REQUEST_INTERVAL_MS; returns whether it was
   * handed to the worker. The notice that says so comes from the worker,
   * once it has sent the request.
   */
  requestControl(path: string, now: number = Date.now()): boolean {
    const owner = this.ownerOf(path);
    if (owner === null || this.isMine(owner)) return false;
    if (now - (this.requested.get(path) ?? -Infinity) < REQUEST_INTERVAL_MS) return false;
    this.requested.set(path, now);
    this.post({ type: 'request', path });
    return true;
  }

  /**
   * Gives up a control this session holds, as another session asked: a
   * talk or a duck hold is ended (the TALK key drops its latch with it),
   * anything else released. Not a write of a value, so it is sent while locked too.
   * While locked or while nothing commits only the release goes, as in
   * TalkKey.off(): the server ends an interrupt its owner releases, and
   * the screen shows the talk ended only once that commits.
   */
  giveUp(path: string): void {
    if (!this.isMine(this.ownerOf(path))) return;
    if (/^\/mixMinus\/[^/]+\/interrupt\/active$|^\/ducks\/[^/]+\/hold$/.test(path) && !this.locked && !this.notCommitting && this.value<boolean>(path)) this.set(path, false);
    this.held.delete(path);
    this.post({ type: 'release', path });
  }

  /** Sent also while locked: it ends a touch made before, and changes no value. */
  release(path: string): void {
    if (!this.held.delete(path)) return;
    this.post({ type: 'release', path });
  }

  /** Takes the cluster state while this client is ahead of it. */
  adopt(): void {
    this.post({ type: 'adopt' });
  }

  /** Called once per animation frame while the page is visible. */
  tick(): void {
    this.post({ type: 'tick' });
  }

  /** The number of the page message that carried the latest command,
   *  and the number of messages the worker had processed by the last
   *  patch: the worker's status covers that command once the second
   *  reaches the first. The worker answers every command with a patch. */
  get messages(): { commanded: number; processed: number } {
    return { commanded: this.commanded, processed: this.processed };
  }

  private post(msg: ToWorker): void {
    // Numbered as the worker counts them: a message sent before the
    // worker is attached never reaches it.
    if (!this.port) return;
    this.posted++;
    if (msg.type === 'set' || msg.type === 'touch' || msg.type === 'release') this.commanded = this.posted;
    this.port.post(msg);
  }

  // ---- worker patches ------------------------------------------------------

  apply(p: Patch, now: number = performance.now()): void {
    this.processed = p.input;
    performance.mark('faderz:patch-start');
    const fresh = (path: string) => (this.localWrites.get(path)?.input ?? 0) <= p.input;
    if (p.snapshot) {
      this.shape = p.snapshot.shape;
      this.state = p.snapshot.state;
      this.owners = p.snapshot.owners;
      this.meters.setShape(p.snapshot.shape);
      for (const [path, w] of this.localWrites) {
        if (!fresh(path)) setAt(this.state as unknown as Record<string, unknown>, path, w.value);
      }
    }
    const state = this.state as unknown as Record<string, unknown> | null;
    if (state) {
      for (const [path, value] of p.changes) {
        if (!fresh(path) || Object.is(getAt(state, path), value)) continue;
        setAt(state, path, value);
      }
    }
    for (const [path, owner] of p.owners) {
      if (owner === null) delete this.owners[path];
      else this.owners[path] = owner;
    }
    for (const [path, w] of this.localWrites) if (w.input <= p.input) this.localWrites.delete(path);
    if (p.status) {
      if (p.status.failover && p.status.failover.n !== this.status.failover?.n) this.failoverAt = Date.now();
      this.status = p.status;
    }
    if (p.meters) {
      this.meters.ingest(p.meters.replica, p.meters.values, now);
      if (this.meterReplica !== p.meters.replica) this.meterReplica = p.meters.replica;
    }
    if (p.counters) {
      this.counters = p.counters.values;
      this.counterInputs = p.counters.inputs;
      // A replica older than the loudness report sends none, as during a rolling upgrade.
      this.loudnessHealth = Object.fromEntries((p.counters.loudness ?? []).map((l) => [l.id, l]));
      this.countersReplica = p.counters.replica;
    }
    if (p.selections) {
      this.selections = p.selections;
      this.followSurfaces(p.selections);
    }
    if (p.presence) this.presence = p.presence;
    for (const n of p.notices ?? []) {
      if (n.kind === 'request') {
        this.notify('request', `${this.ownerLabel(n.from)} asks for ${describePath(n.path, this.shape)}`, `asked:${n.path}`, n.path);
      } else if (n.kind === 'requested') {
        this.notify('info', `Asked ${this.ownerLabel(n.owner)} for ${describePath(n.path, this.shape)}`, `request:${n.path}`);
      } else if (n.kind === 'conflict') {
        this.conflicts.set(n.path, Date.now());
        this.notify('conflict', `${describePath(n.path, this.shape)} is held by ${this.ownerLabel(n.owner)}`, n.path);
      } else if (n.kind === 'expired') {
        this.notify('info', `Not confirmed in time, not sent again: ${n.paths.map((p) => describePath(p, this.shape)).join(', ')}`);
      } else {
        this.notify('error', n.text);
      }
    }
    performance.clearMeasures('faderz:patch');
    const m = performance.measure('faderz:patch', 'faderz:patch-start');
    performance.clearMarks('faderz:patch-start');
    const s = this.patchStats;
    s.last = m.duration;
    s.max = Math.max(s.max, m.duration);
    s.count++;
  }

  dismiss(id: number): void {
    this.notices = this.notices.filter((n) => n.id !== id);
  }

  /** Adds a notice; one with the key of a shown notice replaces it and counts up. */
  notify(kind: Notice['kind'], text: string, key?: string, path?: string): void {
    const same = key === undefined ? undefined : this.notices.find((n) => n.key === key);
    const rest = this.notices.filter((n) => n !== same).slice(-(NOTICE_LIMIT - 1));
    this.notices = [...rest, { id: ++this.noticeId, kind, text, key, path, count: (same?.count ?? 0) + 1 }];
  }
}

const KEY = Symbol('mixer');

/** Context map that makes `store` available to getMixer() below a mount. */
export function mixerContext(store: MixerStore): Map<symbol, MixerStore> {
  return new Map([[KEY, store]]);
}

export function getMixer(): MixerStore {
  return getContext<MixerStore>(KEY);
}
