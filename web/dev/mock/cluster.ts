// Dev-only mock of a faderz replica set: one replicated state with a
// global revision, several replicas serving primary and standby
// connections, heartbeats, session leases for touch ownership, commands
// batched per block into log entries, idempotent command ids, scenes, AFV
// tally and console clients. Every message it sends or receives is
// checked against the committed contract.

import { readFileSync } from 'node:fs';
import type {
  AckMessage,
  InputHealth,
  AfvBinding,
  Build,
  Change,
  ClientMessage,
  CommandMessage,
  ConsoleMessage,
  CommandResult,
  Conflict,
  Epoch,
  DeltaMessage,
  ErrorMessage,
  LinkMode,
  Origin,
  Owner,
  OwnershipChange,
  PresentSession,
  RecallGroup,
  ReplicaRef,
  ReplicaRole,
  ReplicaStatus,
  Scene,
  Selection,
  ServerMessage,
  Shape,
  State,
  TallyState,
} from '../../src/lib/contract/types.ts';
import { LOUDNESS_PRESETS } from '../../src/lib/contract/types.ts';
import { decodeMeterFrame, deriveMeterLayout, encodeMeterFrame, type MeterLayout } from '../../src/lib/contract/meterFrame.ts';
import {
  COMMAND_EXPIRY_MS,
  DEAD_MS,
  HEARTBEAT_MS,
  LEASE_MS,
  METER_CREDIT_CAP,
  METER_PERIOD_MS,
  REQUEST_INTERVAL_MS,
  SELECTIONS_INTERVAL_MS,
} from '../../src/lib/contract/protocol.ts';
import { getAt, parsePointer, pointer, setAt } from '../../src/lib/state/pointer.ts';
import counterSchema from '../../../api/ws/counters.schema.json' with { type: 'json' };
import { Contract, ContractViolation } from './contract.ts';
import { handleOf } from './handle.ts';
import { CONSOLE_SESSIONS, exampleShape, initialState } from './shape.ts';
import { ReplicaMeters, SourceModel } from './signals.ts';

/**
 * What the replicas say they were built from: what a binary built from
 * this checkout says (build.rs), the faderz version of Cargo.toml and the
 * tag of the samplez entry in Cargo.lock.
 */
export const BUILD: Build = (() => {
  const read = (file: string) => readFileSync(new URL(`../../../${file}`, import.meta.url), 'utf8');
  const faderz = /^version = "([^"]+)"\r?$/m.exec(read('Cargo.toml'))?.[1];
  // As build.rs reads it: the tag without its v, a commit as version+sha7, else the version.
  const entry = read('Cargo.lock')
    .split('[[package]]')
    .find((p) => /^name = "samplez"\r?$/m.test(p));
  const field = (key: string) => entry && new RegExp(`^${key} = "([^"]*)"\\r?$`, 'm').exec(entry)?.[1];
  const version = field('version');
  const [url, commit] = field('source')?.split('#') ?? [];
  const tag = url?.split('?')[1]?.split('&').find((p) => p.startsWith('tag='))?.slice(4);
  const samplez = commit === undefined ? version : tag ? tag.replace(/^v/, '') : `${version}+${commit.slice(0, 7)}`;
  if (!faderz || !samplez) throw new Error('no faderz version in Cargo.toml or samplez entry in Cargo.lock');
  return { faderz, samplez };
})();

/** The faderz changelog of this checkout, as a binary built from it embeds it. */
export const CHANGELOG: string = readFileSync(new URL('../../../CHANGELOG.md', import.meta.url), 'utf8');

/** Commands arriving within one block share a log entry. */
export const BLOCK_MS = 5;
const LOG_LIMIT = 1000;
/** A command id is remembered this long after it was applied (deduplication retention). */
export const DEDUP_RETENTION_MS = 10_000;
/**
 * The last seq per session and control is kept this long past the end of
 * the session's lifetime: the dedup retention plus the client's failover
 * bound, within which it may still send a copy.
 */
export const SEQ_RETENTION_MS = DEDUP_RETENTION_MS + COMMAND_EXPIRY_MS;
/** Entries the command logs of /__mock/audit and /__mock/commands keep. */
const AUDIT_LIMIT = 10_000;
/** Longest a replica holds a hello or resync for its read index before it answers stale. */
export const READ_INDEX_HOLD_MS = 2000;
const SAMPLES_PER_MS = 48;
/** Scheduling margin between accepting a change and the sample it applies at. */
const APPLY_MARGIN_SAMPLES = 480;

type LogEntry = Omit<DeltaMessage, 'type' | 'replica'>;

/** Traffic counters of one connection, reset by resetStats(). */
export interface ConnStats {
  meterFramesSent: number;
  /** Meter periods in which this primary connection held no credit. */
  metersSkippedNoCredit: number;
  messagesIn: number;
  messagesOut: number;
}

export interface Conn {
  id: string;
  /** ?session= of the WebSocket upgrade. */
  session: string;
  replica: Replica;
  owner: Owner | null;
  mode: LinkMode;
  synced: boolean;
  /** Outstanding meter credits, 0 to METER_CREDIT_CAP. */
  credit: number;
  /** Date.now() of the last message received on the connection. */
  lastSeen: number;
  /** lastRevision of the promote: later commands wait until the replica applied it. */
  floor: number;
  openedAt: number;
  stats: ConnStats;
  send(data: string | Uint8Array): void;
  close(): void;
}

export interface Replica {
  id: string;
  role: ReplicaRole;
  healthy: boolean;
  /** none: serving; drop: hung, ignores input; apply: hung after replicating input. */
  frozen: 'none' | 'drop' | 'apply';
  /** Cut off from the quorum: serves reads and heartbeats but cannot commit. */
  partitioned: boolean;
  /** Log entries reach this replica lagMs late; 0 applies them at once. */
  lagMs: number;
  /** Revision this replica has applied. */
  applied: number;
  /** State and owners at `applied` while lagging; null when they are the cluster's. */
  view: { state: State; owners: Record<string, Owner> } | null;
  /** Answers and commands held until `applied` reaches their floor (read index). */
  waiting: Array<{ floor: number; run: () => void }>;
  conns: Set<Conn>;
  meters: ReplicaMeters;
  /** Meter period counter, uint32, sent as the frame sequence. */
  meterSequence: number;
  counters: Record<string, number>;
  /** Each channel's input as this replica's engine reads it. */
  inputs: InputHealth[];
  /** Each bus, aux and mix-minus loudness measurement: its gaps and lost slices, its start (ms since the epoch) and whether it restarted. */
  loudness: Map<string, { gaps: number; lost: number; since: number; restarted: boolean }>;
}

/** One command applied to the state, as GET /__mock/audit lists it. */
export interface AppliedCommand {
  owner: Owner;
  commandId: string;
  type: CommandMessage['type'];
  seq: number;
  path: string;
  /** Value of a set; null for touch and release. */
  value: unknown;
  revision: number;
  replica: string;
}

export interface AuditEntry {
  commandId: string;
  owner: Owner | null;
  type: CommandMessage['type'] | 'rest';
  path: string | null;
  result: 'applied' | 'duplicate' | 'stale' | 'noop' | 'conflict';
  revision: number;
  replica: string;
}

export class CommandError extends Error {
  readonly code: 400 | 404 | 409;
  readonly conflicts: Conflict[];

  constructor(code: 400 | 404 | 409, message: string, conflicts: Conflict[] = []) {
    super(message);
    this.code = code;
    this.conflicts = conflicts;
  }
}

export const sessionKey = (o: Pick<Owner, 'principal' | 'handle'>) => `${o.principal}\n${o.handle}`;

/** Appends to a command log, dropping its oldest entry beyond AUDIT_LIMIT. */
function capped<T>(list: T[], entry: T): void {
  list.push(entry);
  if (list.length > AUDIT_LIMIT) list.shift();
}

function equal(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

/**
 * Leaves of a state subtree. Arrays of strings (id sets, recall groups)
 * count as one leaf; per-leg arrays split into one leaf per leg.
 */
function leaves(value: unknown, base: string, out: Change[] = []): Change[] {
  if (Array.isArray(value) && value.every((v) => typeof v === 'string')) {
    out.push({ path: base, value });
  } else if (value !== null && typeof value === 'object') {
    for (const [k, v] of Object.entries(value)) leaves(v, `${base}${pointer(k)}`, out);
  } else {
    out.push({ path: base, value });
  }
  return out;
}

/** Recall-safe group a state leaf belongs to; null for leaves scenes never touch. */
export function recallGroup(path: string): RecallGroup | null {
  const [group, , key] = parsePointer(path);
  if (group === 'afv') return key === 'open' ? null : 'afv';
  if (group === 'mixMinus' && (key === 'exclude' || key === 'interrupt')) return key === 'exclude' ? 'routing' : null;
  if (group === 'vcas') return key === 'offset' ? 'fader' : key === 'members' ? 'routing' : key === 'solo' ? null : 'mute';
  if (group === 'ducks') return duckRecallGroup(parsePointer(path).slice(2));
  switch (key) {
    case 'input': case 'trim': case 'legTrim': case 'polarity': case 'hpf': case 'delay': return 'input';
    case 'eq': return 'eq';
    case 'gate': case 'comp': case 'dynamicsBeforeEq': case 'limiter': return 'dynamics';
    case 'pan': case 'image': return 'pan';
    case 'sends': return 'sends';
    case 'routes': case 'directOut': return 'routing';
    case 'fader': return 'fader';
    case 'mute': return 'mute';
    default: return null;
  }
}

/**
 * Recall-safe group of a duck group's leaf, by its tokens below the
 * group id (src/duck.rs recall_group): triggers, targets and destinations
 * under routing, key tap, detector and depths under dynamics, mode and
 * hold never recalled.
 */
function duckRecallGroup(key: string[]): RecallGroup | null {
  if (key[0] === 'mode' || key[0] === 'hold') return null;
  if (key[0] === 'destinations') return 'routing';
  if (key[0] === 'channels') return key[2] === 'depth' ? 'dynamics' : 'routing';
  return 'dynamics';
}

/** A duck group's momentary hold (src/duck.rs is_hold). */
const DUCK_HOLD = /^\/ducks\/[^/]+\/hold$/;
/** A duck group takes at most this many triggers (src/duck.rs MAX_TRIGGERS). */
const MAX_DUCK_TRIGGERS = 8;

interface StoredScene {
  scene: Scene;
  data: Pick<State, 'channels' | 'buses' | 'auxes' | 'mixMinus' | 'vcas' | 'ducks'> & { afv: Record<string, Omit<AfvBinding, 'open'>> };
}

export interface ClusterOptions {
  replicas?: number;
  /** Scripted tally cuts and console activity; off for deterministic tests. */
  automation?: boolean;
  /** Input channels of the generated shape. */
  channels?: number;
  /**
   * The channel whose input delivers nothing, pruned on every replica and
   * counting silenced blocks; null for none. FAULTY_INPUT by default.
   */
  faultyInput?: string | null;
}

/** The input the mock prunes by default: VT 2, whose clip server is gone. */
export const FAULTY_INPUT = 'st3';
/** The faulty input's engine error: its flow is not found. */
export const FAULTY_ERROR = 'flow 5f0c2a9e-3b7d-4e1a-9c48-d2a6b1e07f35 not found';
/** 10 ms slices per second: each is a gap of every measurement the faulty input feeds. */
const SLICES_PER_S = 100;
/** Blocks per second the faulty input has silenced. */
const SILENCED_PER_S = 200;

interface Batch {
  revision: number;
  atIndex?: number;
  changes: Change[];
  owners: OwnershipChange[];
  origins: Origin[];
}

const CONSOLE_OWNER: Owner = { principal: 'bridge', handle: handleOf(CONSOLE_SESSIONS['mcu-1']!), kind: 'console', connection: 'bridge-mcu-1' };

const emptyStats = (): ConnStats => ({ meterFramesSent: 0, metersSkippedNoCredit: 0, messagesIn: 0, messagesOut: 0 });

/** A new epoch: 64 random bits in decimal. */
function newEpoch(): Epoch {
  const [hi, lo] = crypto.getRandomValues(new Uint32Array(2));
  return ((BigInt(hi!) << 32n) | BigInt(lo!)).toString();
}

export class Cluster {
  readonly contract = new Contract();
  readonly shape: Shape;
  state: State;
  owners: Record<string, Owner> = {};
  /** The state starts empty here, so every cluster starts a new history. */
  epoch: Epoch = newEpoch();
  revision = 0;
  readonly replicas: Replica[];
  readonly audit: AuditEntry[] = [];
  /** Every command applied to the state, in apply order. */
  readonly applies: AppliedCommand[] = [];
  /** Counters over every connection since start or resetStats(). */
  readonly totals: ConnStats = emptyStats();
  readonly meterLayout: MeterLayout;
  private log: LogEntry[] = [];
  private logStart = 1;
  private batch: Batch | null = null;
  private batchTimer: ReturnType<typeof setTimeout> | null = null;
  /** Blocks end only on flush(), a hello, a resync or a REST request: dev control for batching tests. */
  private holdBlocks = false;
  private lagTimers = new Set<ReturnType<typeof setTimeout>>();
  /** Command id -> revision it was applied at and when, in apply order. */
  private applied = new Map<string, { revision: number; at: number }>();
  private lastSeq = new Map<string, number>();
  private leases = new Map<string, number>();
  /** The session key of each console a console message registered. */
  private registered = new Map<string, string>();
  /** What each session has selected, by session key (client-message.schema.json Select). */
  private selections = new Map<string, Selection>();
  /** When the latest selections went out, and the timer of the coalesced next one. */
  private selectionsSentAt = -Infinity;
  private selectionsTimer: ReturnType<typeof setTimeout> | null = null;
  /** When each session last sent a command, a selection or a control request, by session key. */
  private activity = new Map<string, number>();
  /** When the latest presence went out, and the timer of the coalesced next one. */
  private presenceSentAt = -Infinity;
  private presenceTimer: ReturnType<typeof setTimeout> | null = null;
  /** When a request was last forwarded, by asking session and control. */
  private forwarded = new Map<string, number>();
  private scenes = new Map<string, StoredScene>();
  private sceneCounter = 0;
  private connCounter = 0;
  private timers: Array<ReturnType<typeof setInterval>> = [];
  private readonly sources: SourceModel;
  private readonly automation: boolean;
  /** The console's duck key script (scriptDucks), and the seq of its commands. */
  private duckTimer: ReturnType<typeof setInterval> | null = null;
  private duckSeq = Date.now();

  constructor(options: ClusterOptions = {}) {
    this.shape = exampleShape(options.channels);
    this.meterLayout = deriveMeterLayout(this.shape);
    this.state = initialState(this.shape);
    this.sources = new SourceModel(this.shape);
    this.automation = options.automation ?? true;
    const faulty = options.faultyInput === undefined ? FAULTY_INPUT : options.faultyInput;
    const n = options.replicas ?? 3;
    this.replicas = Array.from({ length: n }, (_, i) => ({
      id: `r${i + 1}`,
      role: i === 0 ? 'leader' : 'follower',
      healthy: true,
      frozen: 'none',
      partitioned: false,
      lagMs: 0,
      applied: 0,
      view: null,
      waiting: [],
      conns: new Set<Conn>(),
      // With automation the duck groups key from their triggers' speech;
      // without it from a steady key below threshold, so tests see a duck
      // only where they hold or latch one.
      meters: new ReplicaMeters(this.shape, this.automation ? 'triggers' : 'steady'),
      meterSequence: 0,
      counters: Object.fromEntries(Object.keys(counterSchema.properties).map((n) => [n, 0])),
      inputs: this.shape.channels.map((c) => ({
        channel: c.id,
        state: c.id === faulty ? 'pruned' : 'attached',
        up: true,
        lateBlocks: 0,
        tooLateBlocks: 0,
        error: c.id === faulty ? FAULTY_ERROR : null,
      })),
      // No reset yet: each measures from the engine's start, and none restarted.
      loudness: new Map(
        [...this.shape.buses, ...this.shape.auxes, ...this.shape.mixMinus].map((e) => [e.id, { gaps: 0, lost: 0, since: Date.now(), restarted: false }]),
      ),
    }));
    this.storeScene('Opening', null);
    this.storeScene('Interview', null);
    this.flush();
  }

  // ---- lifecycle ----------------------------------------------------------

  start(): void {
    this.timers.push(setInterval(() => this.meterTick(), METER_PERIOD_MS));
    this.timers.push(setInterval(() => this.counterTick(), 1000));
    this.timers.push(setInterval(() => this.heartbeatTick(), HEARTBEAT_MS));
    if (this.automation) {
      let cam = 1;
      this.timers.push(
        setInterval(() => {
          cam = (cam % 4) + 1;
          const next = (cam % 4) + 1;
          const sources: Record<string, TallyState> = { CAM1: 'off', CAM2: 'off', CAM3: 'off', CAM4: 'off' };
          sources[`CAM${cam}`] = 'program';
          sources[`CAM${next}`] = 'preview';
          this.applyTally(sources, null);
        }, 8000),
      );
      this.timers.push(setInterval(() => this.consoleBank(), 30000));
      this.timers.push(setInterval(() => this.consoleMotion(), 25000));
      this.scriptDucks(4000);
    }
  }

  stop(): void {
    for (const t of this.timers) clearInterval(t);
    this.timers = [];
    if (this.duckTimer) clearInterval(this.duckTimer);
    this.duckTimer = null;
    if (this.selectionsTimer) clearTimeout(this.selectionsTimer);
    if (this.presenceTimer) clearTimeout(this.presenceTimer);
    if (this.batchTimer) clearTimeout(this.batchTimer);
    for (const t of this.lagTimers) clearTimeout(t);
    for (const r of this.replicas) for (const c of r.conns) c.close();
  }

  ref(r: Replica): ReplicaRef {
    return { id: r.id, role: r.role };
  }

  private ready(r: Replica): boolean {
    return r.healthy && r.frozen === 'none';
  }

  /** A majority of the replicas is ready and not partitioned. */
  quorum(): boolean {
    return this.replicas.filter((x) => this.ready(x) && !x.partitioned).length > this.replicas.length / 2;
  }

  /** A ready replica that is not partitioned, while there is a quorum: it can commit. */
  commitable(r: Replica): boolean {
    return this.ready(r) && !r.partitioned && this.quorum();
  }

  replicaStatus(): ReplicaStatus[] {
    return this.replicas.map((r) => ({
      id: r.id,
      role: r.role,
      healthy: this.ready(r),
      commitable: this.commitable(r),
    }));
  }

  /** Replica a service endpoint routes a new connection to: any ready one. */
  route(): Replica | null {
    const ready = this.replicas.filter((r) => this.ready(r) && !r.partitioned);
    if (ready.length === 0) return null;
    return ready[Math.floor(Math.random() * ready.length)]!;
  }

  replica(id: string): Replica | undefined {
    return this.replicas.find((r) => r.id === id);
  }

  kill(id: string): boolean {
    const r = this.replica(id);
    if (!r) return false;
    r.healthy = false;
    r.frozen = 'none';
    for (const c of [...r.conns]) c.close();
    this.elect();
    this.broadcastReplicas();
    return true;
  }

  freeze(id: string, mode: 'drop' | 'apply'): boolean {
    const r = this.replica(id);
    if (!r || !r.healthy) return false;
    r.frozen = mode;
    this.elect();
    this.broadcastReplicas();
    return true;
  }

  /** A hung replica resumes on its open connections; what it skipped stays skipped. */
  unfreeze(id: string): boolean {
    const r = this.replica(id);
    if (!r || !r.healthy) return false;
    r.frozen = 'none';
    this.elect();
    this.broadcastReplicas();
    return true;
  }

  partition(id: string): boolean {
    const r = this.replica(id);
    if (!r || !r.healthy) return false;
    r.partitioned = true;
    this.elect();
    this.broadcastReplicas();
    return true;
  }

  heal(id: string): boolean {
    const r = this.replica(id);
    if (!r) return false;
    r.partitioned = false;
    this.elect();
    this.broadcastReplicas();
    return true;
  }

  /** Back to serving: restarts a killed replica, closes the connections of a hung one, heals a partition. */
  restore(id: string): boolean {
    const r = this.replica(id);
    if (!r) return false;
    for (const c of [...r.conns]) if (r.frozen !== 'none') c.close();
    if (!r.healthy) {
      r.meterSequence = 0;
      // Its process started again: each measurement starts with it, not at
      // the last reset, and restarted where the state counts one.
      const now = Date.now();
      for (const id of r.loudness.keys()) {
        r.loudness.set(id, { gaps: 0, lost: 0, since: now, restarted: (this.state.loudness[id]?.resets ?? 0) > 0 });
      }
    }
    r.healthy = true;
    r.frozen = 'none';
    r.partitioned = false;
    this.lag(id, 0);
    this.elect();
    this.broadcastReplicas();
    return true;
  }

  private elect(): void {
    const ok = (r: Replica) => this.ready(r) && !r.partitioned;
    const leader = this.replicas.find((r) => r.role === 'leader');
    if (leader && ok(leader)) return;
    const next = this.replicas.find(ok);
    if (!next) return;
    for (const r of this.replicas) r.role = r === next ? 'leader' : 'follower';
  }

  // ---- connections --------------------------------------------------------

  connect(replica: Replica, session: string, send: (data: string | Uint8Array) => void, close: () => void): Conn {
    const now = Date.now();
    const conn: Conn = {
      id: `c${++this.connCounter}`,
      session,
      replica,
      owner: null,
      mode: 'primary',
      synced: false,
      credit: 0,
      lastSeen: now,
      floor: 0,
      openedAt: now,
      stats: emptyStats(),
      send,
      close,
    };
    replica.conns.add(conn);
    return conn;
  }

  /** The session's lease runs on; nothing is released when one connection goes. */
  disconnect(conn: Conn): void {
    conn.replica.conns.delete(conn);
    if (conn.owner) this.broadcastPresence();
  }

  emit(conn: Conn, msg: ServerMessage): void {
    if (!this.ready(conn.replica)) return;
    this.contract.assertServerMessage(msg);
    this.count(conn, 'messagesOut');
    conn.send(JSON.stringify(msg));
  }

  private count(conn: Conn, key: keyof ConnStats): void {
    conn.stats[key]++;
    this.totals[key]++;
  }

  /** Zero the counters of every connection and the totals. */
  resetStats(): void {
    for (const r of this.replicas) for (const c of r.conns) c.stats = emptyStats();
    Object.assign(this.totals, emptyStats());
  }

  /** Clear the command logs of GET /__mock/commands and /__mock/audit. */
  resetAudit(): void {
    this.audit.length = 0;
    this.applies.length = 0;
  }

  connections(): Conn[] {
    return this.replicas.flatMap((r) => [...r.conns]);
  }

  private renew(owner: Owner, replica: Replica): void {
    if (replica.partitioned) return;
    this.leases.set(sessionKey(owner), Date.now());
  }

  /** A message from a client; binary messages are not part of the contract. */
  receive(conn: Conn, text: string, binary = false): void {
    const r = conn.replica;
    this.count(conn, 'messagesIn');
    // Input a hung replica has not read yet still shows the peer alive once it resumes.
    conn.lastSeen = Date.now();
    if (!r.healthy || r.frozen === 'drop') return;
    if (binary) {
      return this.emit(conn, { type: 'error', replica: this.ref(r), code: 400, message: 'binary messages are not accepted' });
    }
    let msg: ClientMessage;
    try {
      msg = JSON.parse(text) as ClientMessage;
    } catch {
      return this.emit(conn, { type: 'error', replica: this.ref(r), code: 400, message: 'not JSON' });
    }
    const problem = this.contract.checkClientMessage(msg);
    if (problem) {
      const commandId = (msg as { id?: unknown }).id;
      return this.emit(conn, {
        type: 'error',
        replica: this.ref(r),
        code: 400,
        message: `invalid message: ${problem}`,
        ...(typeof commandId === 'string' && /^[0-9a-f-]{36}$/i.test(commandId) ? { commandId } : {}),
      });
    }
    if (msg.type === 'hello') {
      if (msg.session !== conn.session) {
        return this.emit(conn, { type: 'error', replica: this.ref(r), code: 400, message: 'hello session differs from ?session=' });
      }
      conn.owner = { principal: 'anonymous', handle: handleOf(msg.session), kind: msg.kind, connection: conn.id };
      conn.mode = msg.mode;
      this.broadcastPresence();
      this.renew(conn.owner, r);
      this.emit(conn, { type: 'replicas', replica: this.ref(r), build: this.buildOf(conn), replicas: this.replicaStatus() });
      return this.sync(conn, this.ownEpoch(msg.epoch, msg.lastRevision));
    }
    if (!conn.owner) {
      return this.emit(conn, { type: 'error', replica: this.ref(r), code: 400, message: 'hello first' });
    }
    this.renew(conn.owner, r);
    if (msg.type === 'select' || msg.type === 'request' || msg.type === 'set' || msg.type === 'touch' || msg.type === 'release') this.active(conn.owner);
    switch (msg.type) {
      case 'ping':
        return this.emit(conn, { type: 'pong', replica: this.ref(r), t: msg.t });
      case 'pong':
        return;
      case 'promote':
        conn.mode = 'primary';
        conn.floor = this.ownEpoch(msg.epoch, msg.lastRevision) ?? 0;
        return;
      case 'credit':
        conn.credit = Math.min(METER_CREDIT_CAP, conn.credit + msg.n);
        return;
      case 'resync':
        return this.sync(conn, this.ownEpoch(msg.epoch, msg.lastRevision), msg.full === true);
      case 'request':
        return this.requestControl(conn.owner, msg.path);
      case 'select':
        return this.select(conn, msg.element, msg.closes);
      case 'console':
        return this.registerConsole(conn, r, msg);
    }
    // A replica cut off from the quorum, partitioned or left without one,
    // answers every command not applied. A hung one that still applies
    // (freeze mode apply) commits what it reads.
    if (r.partitioned || !this.quorum()) {
      return this.emit(conn, { type: 'error', replica: this.ref(r), code: 503, commandId: msg.id, path: msg.path, message: 'not applied: no quorum' });
    }
    const owner = conn.owner;
    const run = () => {
      const reply = this.command(owner, msg, r.id);
      if (reply) this.emit(conn, { ...reply, replica: this.ref(r) } as ServerMessage);
    };
    if (r.applied < conn.floor || r.waiting.length > 0) r.waiting.push({ floor: conn.floor, run });
    else run();
  }

  /**
   * lastRevision when it is of this cluster's epoch; undefined otherwise,
   * since a revision of another history says nothing about this one.
   */
  private ownEpoch(epoch: Epoch | undefined, lastRevision: number | undefined): number | undefined {
    return epoch === this.epoch ? lastRevision : undefined;
  }

  /**
   * Answers hello and resync with the replica's own applied state, held
   * until it has applied lastRevision (read index), for at most
   * READ_INDEX_HOLD_MS, after which it answers stale. A partitioned
   * replica cannot confirm its state and answers stale at once. A
   * lastRevision above the cluster's revision is answered at once with
   * ahead; one of another epoch arrives here as undefined and gets a
   * snapshot.
   */
  private sync(conn: Conn, lastRevision: number | undefined, full = false, late = false): void {
    this.flush();
    const r = conn.replica;
    const floor = lastRevision !== undefined && lastRevision <= this.revision ? lastRevision : 0;
    if (r.applied < floor && !r.partitioned && !late) {
      const timer = setTimeout(() => {
        this.lagTimers.delete(timer);
        const i = r.waiting.indexOf(held);
        if (i === -1) return;
        r.waiting.splice(i, 1);
        this.sync(conn, lastRevision, full, true);
      }, READ_INDEX_HOLD_MS);
      this.lagTimers.add(timer);
      const held = {
        floor,
        run: () => {
          clearTimeout(timer);
          this.lagTimers.delete(timer);
          this.sync(conn, lastRevision, full);
        },
      };
      r.waiting.push(held);
      return;
    }
    const stale = r.partitioned || r.applied < floor ? { stale: true as const } : {};
    const replica = this.ref(r);
    if (lastRevision !== undefined && lastRevision > this.revision) {
      // The client holds a revision this cluster never committed.
      conn.synced = false;
      return this.emit(conn, { type: 'ahead', replica, epoch: this.epoch, revision: this.revision, lastRevision });
    }
    const you = conn.owner!;
    const revision = r.applied;
    conn.synced = true;
    if (!full && lastRevision !== undefined && lastRevision <= revision && lastRevision + 1 >= this.logStart) {
      const deltas = this.log
        .filter((e) => e.revision > lastRevision && e.revision <= revision)
        .map((e): DeltaMessage => ({ type: 'delta', replica, ...e }));
      this.emit(conn, { type: 'resume', you, replica, epoch: this.epoch, revision, deltas, ...stale });
      this.emitSelections(conn);
      this.emitPresence(conn);
      return this.emitCounters(conn);
    }
    this.emit(conn, {
      type: 'snapshot',
      you,
      replica,
      epoch: this.epoch,
      revision,
      shape: this.shape,
      state: r.view?.state ?? this.state,
      owners: r.view?.owners ?? this.owners,
      ...stale,
    });
    this.emitSelections(conn);
    this.emitPresence(conn);
    this.emitCounters(conn);
  }

  private emitCounters(conn: Conn): void {
    const r = conn.replica;
    const loudness = [...r.loudness].map(([id, l]) => ({ id, gaps: l.gaps, lost: l.lost, since: new Date(l.since).toISOString(), restarted: l.restarted }));
    this.emit(conn, { type: 'counters', replica: this.ref(r), values: { ...r.counters }, inputs: r.inputs.map((i) => ({ ...i })), loudness });
  }

  /**
   * The sessions connected to replica `r` that have sent a hello, each
   * once however many connections it has there, in the order they
   * connected. The mock has no sign-in: every session is anonymous.
   */
  presence(r: Replica): PresentSession[] {
    const by = new Map<string, { owner: Owner; since: number }>();
    for (const c of r.conns) {
      if (!c.owner) continue;
      const key = sessionKey(c.owner);
      const seen = by.get(key);
      if (!seen) by.set(key, { owner: c.owner, since: c.openedAt });
      else seen.since = Math.min(seen.since, c.openedAt);
    }
    return [...by.entries()]
      .sort((a, b) => a[1].since - b[1].since)
      .map(([key, { owner, since }]) => ({
        handle: owner.handle,
        kind: owner.kind === 'console' ? 'console' : 'ui',
        user: 'anonymous',
        role: 'operator',
        since: new Date(since).toISOString(),
        active: new Date(Math.max(since, this.activity.get(key) ?? 0)).toISOString(),
      }));
  }

  private emitPresence(conn: Conn): void {
    this.emit(conn, { type: 'presence', replica: this.ref(conn.replica), sessions: this.presence(conn.replica) });
  }

  /**
   * Sends every connection the presence of its replica, at most once per
   * SELECTIONS_INTERVAL_MS: changes within that time go out together in
   * the next message.
   */
  private broadcastPresence(): void {
    if (this.presenceTimer) return;
    const wait = this.presenceSentAt + SELECTIONS_INTERVAL_MS - Date.now();
    if (wait > 0) {
      this.presenceTimer = setTimeout(() => {
        this.presenceTimer = null;
        this.broadcastPresence();
      }, wait);
      return;
    }
    this.presenceSentAt = Date.now();
    for (const r of this.replicas) for (const c of r.conns) if (c.synced) this.emitPresence(c);
  }

  /** Activity of a session: presence carries it to the second. */
  private active(owner: Owner): void {
    const key = sessionKey(owner);
    const now = Date.now();
    const before = this.activity.get(key) ?? 0;
    this.activity.set(key, now);
    if (Math.floor(now / 1000) !== Math.floor(before / 1000)) this.broadcastPresence();
  }

  private emitSelections(conn: Conn): void {
    this.emit(conn, { type: 'selections', replica: this.ref(conn.replica), selections: [...this.selections.values()] });
  }

  /**
   * Sends the selections to every connection, at most once per
   * SELECTIONS_INTERVAL_MS: changes within that time go out together in
   * the next message.
   */
  private broadcastSelections(): void {
    if (this.selectionsTimer) return;
    const wait = this.selectionsSentAt + SELECTIONS_INTERVAL_MS - Date.now();
    if (wait > 0) {
      this.selectionsTimer = setTimeout(() => {
        this.selectionsTimer = null;
        this.broadcastSelections();
      }, wait);
      return;
    }
    this.selectionsSentAt = Date.now();
    for (const r of this.replicas) for (const c of r.conns) if (c.synced) this.emitSelections(c);
  }

  /**
   * A session's selection, or the element it closed (closes, with no
   * element) kept as a closed entry; one of an unknown element is
   * ignored, as nothing answers a select.
   */
  private select(conn: Conn, element: string | null, closes?: string): void {
    const s = this.shape;
    const target = element ?? closes;
    if (target !== undefined && ![...s.channels, ...s.buses, ...s.auxes, ...s.mixMinus].some((e) => e.id === target)) return;
    const key = sessionKey(conn.owner!);
    const was = this.selections.get(key);
    const closed = element === null && closes !== undefined;
    if ((was?.element ?? null) === (target ?? null) && (was?.closed ?? false) === closed) return;
    if (target === undefined) this.selections.delete(key);
    else this.selections.set(key, closed ? { session: conn.owner!, element: target, closed: true } : { session: conn.owner!, element: target });
    this.broadcastSelections();
  }

  /**
   * Registers a console as the connection's session's, or updates it,
   * refused while it is connected to another session. The consoles the
   * mock starts with keep their names, as declared ones do.
   */
  private registerConsole(conn: Conn, r: Replica, msg: ConsoleMessage): void {
    const handle = conn.owner!.handle;
    const consoles = structuredClone(this.state.consoles);
    const known = consoles.find((c) => c.id === msg.id);
    if (known?.connected && known.handle !== handle) {
      return this.emit(conn, { type: 'error', replica: this.ref(r), code: 409, message: `console ${msg.id} is connected to another session` });
    }
    const { protocol, transport, strips, bankOffset } = msg;
    const next = { id: msg.id, name: known?.name ?? msg.name, handle, protocol, transport, connected: true, bankOffset, strips };
    if (known) Object.assign(known, next);
    else consoles.push(next);
    this.registered.set(msg.id, sessionKey(conn.owner!));
    if (JSON.stringify(consoles) !== JSON.stringify(this.state.consoles)) this.stage({ changes: [{ path: '/consoles', value: consoles }] });
  }

  /**
   * Hands a control request to the primary connections of the session
   * that owns the control, at most one per asking session and control in
   * REQUEST_INTERVAL_MS; the others are dropped.
   */
  private requestControl(from: Owner, path: string): void {
    const owner = this.owners[path];
    if (!owner || sessionKey(owner) === sessionKey(from)) return;
    const now = Date.now();
    for (const [k, at] of this.forwarded) if (now - at >= REQUEST_INTERVAL_MS) this.forwarded.delete(k);
    const key = `${sessionKey(from)}\n${path}`;
    if (this.forwarded.has(key)) return;
    this.forwarded.set(key, now);
    for (const r of this.replicas) {
      for (const c of r.conns) {
        if (c.synced && c.mode === 'primary' && c.owner && sessionKey(c.owner) === sessionKey(owner)) {
          this.emit(c, { type: 'controlRequest', replica: this.ref(r), path, from });
        }
      }
    }
  }

  /**
   * Log entries reach the replica `ms` late from now on; 0 catches it up at
   * once. Dev control for read-index tests.
   */
  lag(id: string, ms: number): boolean {
    const r = this.replica(id);
    if (!r) return false;
    this.flush();
    if (ms > 0 && r.lagMs === 0) r.view = structuredClone({ state: this.state, owners: this.owners });
    r.lagMs = ms;
    if (ms === 0) {
      for (const e of this.log) if (e.revision > r.applied) this.deliver(r, e);
      r.applied = this.revision;
      r.view = null;
      this.drain(r);
    }
    return true;
  }

  /** One log entry reaches a replica: it applies it and sends it to its synced connections. */
  private deliver(r: Replica, e: LogEntry): void {
    if (e.revision <= r.applied) return;
    if (r.view) {
      for (const c of e.changes ?? []) setAt(r.view.state as unknown as Record<string, unknown>, c.path, structuredClone(c.value));
      for (const o of e.owners ?? []) {
        if (o.owner === null) delete r.view.owners[o.path];
        else r.view.owners[o.path] = o.owner;
      }
    }
    r.applied = e.revision;
    if (!r.partitioned) for (const c of r.conns) if (c.synced) this.emit(c, { type: 'delta', replica: this.ref(r), ...e });
    this.drain(r);
  }

  private drain(r: Replica): void {
    while (r.waiting.length > 0 && r.waiting[0]!.floor <= r.applied) r.waiting.shift()!.run();
  }

  // ---- commands -----------------------------------------------------------

  /**
   * Apply one WebSocket command. Returns the ack or error to send back
   * (without replica), or null when the delta carrying it answers it.
   */
  command(owner: Owner, msg: CommandMessage, replica: string): Omit<AckMessage, 'replica'> | Omit<ErrorMessage, 'replica'> | null {
    const audit = (result: AuditEntry['result'], revision: number) => {
      capped(this.audit, { commandId: msg.id, owner, type: msg.type, path: msg.path, result, revision, replica });
      if (result !== 'applied') return;
      const set = msg.type === 'set';
      capped(this.applies, {
        owner,
        commandId: msg.id,
        type: msg.type,
        seq: msg.seq,
        path: msg.path,
        value: set ? msg.value : null,
        revision,
        replica,
      });
    };
    const prior = this.applied.get(msg.id)?.revision;
    if (prior !== undefined) {
      audit('duplicate', prior);
      return { type: 'ack', commandId: msg.id, result: 'duplicate', revision: prior };
    }
    const key = sessionKey(owner);
    const holder = this.owners[msg.path];
    const current = getAt(this.state, msg.path);
    if (msg.type !== 'release' && holder !== undefined && sessionKey(holder) !== key) {
      audit('conflict', this.revision);
      return {
        type: 'error',
        code: 409,
        commandId: msg.id,
        path: msg.path,
        current: current ?? null,
        owner: holder,
        message: `owned by ${holder.principal}/${holder.handle}`,
      };
    }
    const fail = (code: 400 | 404, message: string) => ({ type: 'error' as const, code, commandId: msg.id, path: msg.path, message });
    const known = this.checkPath(msg.path);
    if (known) return fail(404, known);
    const done = (result: 'noop' | 'stale') => {
      this.remember(msg.id, this.revision);
      audit(result, this.revision);
      return { type: 'ack' as const, commandId: msg.id, result, revision: this.revision };
    };
    // Set, touch and release of a control share one seq counter per session.
    const seqKey = `${key}\n${msg.path}`;
    if (msg.seq <= (this.lastSeq.get(seqKey) ?? 0)) return done('stale');
    const origin: Origin = { owner, commandId: msg.id, seq: msg.seq };
    if (msg.type === 'touch') {
      this.lastSeq.set(seqKey, msg.seq);
      if (holder !== undefined) return done('noop');
      audit('applied', this.stage({ owners: [{ path: msg.path, owner }], origins: [origin] }).revision);
      return null;
    }
    if (msg.type === 'release') {
      this.lastSeq.set(seqKey, msg.seq);
      if (holder === undefined || sessionKey(holder) !== key) return done('noop');
      audit('applied', this.stage({ changes: this.momentaryOff([msg.path]), owners: [{ path: msg.path, owner: null }], origins: [origin] }).revision);
      return null;
    }
    const invalid = this.checkValue(msg.path, msg.value);
    if (invalid) return fail(400, invalid);
    // Held by nobody, a hold set true would outlast its client.
    if (DUCK_HOLD.test(msg.path) && msg.value === true && holder === undefined) return fail(400, `${msg.path} is momentary: touch it before setting it true`);
    const broken = this.brokenDuck([{ path: msg.path, value: msg.value }]);
    if (broken) return fail(400, broken);
    this.lastSeq.set(seqKey, msg.seq);
    if (equal(current, msg.value)) return done('noop');
    const staged = this.stage({ changes: this.withSideEffects([{ path: msg.path, value: msg.value }]), origins: [origin] });
    audit('applied', staged.revision);
    return null;
  }

  /** REST PATCH /state: all changes in one revision, or none. */
  patch(commandId: string, changes: Change[]): CommandResult {
    const prior = this.applied.get(commandId)?.revision;
    if (prior !== undefined) return { commandId, result: 'duplicate', revision: prior };
    const conflicts: Conflict[] = changes
      .filter((c) => this.owners[c.path] !== undefined)
      .map((c) => ({ path: c.path, current: getAt(this.state, c.path) ?? null, owner: this.owners[c.path]! }));
    if (conflicts.length > 0) throw new CommandError(409, 'controls are owned by other sessions', conflicts);
    for (const c of changes) {
      const known = this.checkPath(c.path);
      if (known) throw new CommandError(404, known);
      const invalid = this.checkValue(c.path, c.value);
      if (invalid) throw new CommandError(400, invalid);
      // No session holds a patch's controls to release them.
      if (DUCK_HOLD.test(c.path) && c.value === true) throw new CommandError(400, `${c.path} is momentary: set it on the WebSocket`);
    }
    const broken = this.brokenDuck(changes);
    if (broken) throw new CommandError(400, broken);
    const effective = changes.filter((c) => !equal(getAt(this.state, c.path), c.value));
    if (effective.length === 0) {
      this.markApplied(commandId, 'noop');
      return { commandId, result: 'noop', revision: this.revision };
    }
    const staged = this.stage({ changes: this.withSideEffects(effective) });
    this.markApplied(commandId, 'applied', staged.revision);
    return { commandId, result: 'applied', revision: staged.revision, atIndex: staged.atIndex };
  }

  private checkPath(path: string): string | null {
    const [group, id] = parsePointer(path);
    if (group === 'recallSafe') return this.elementIds().has(id!) ? null : `unknown element ${id}`;
    if (group === 'monitor' || group === 'metering' || group === 'tone') return getAt(this.state, path) === undefined ? `unknown control ${path}` : null;
    return getAt(this.state, path) === undefined ? `unknown control ${path}` : null;
  }

  private checkValue(path: string, value: unknown): string | null {
    const channelIds = new Set(this.shape.channels.map((c) => c.id));
    if (/\/(exclude|members)$/.test(path)) {
      const bad = (value as string[]).find((id) => !channelIds.has(id));
      return bad ? `unknown channel ${bad}` : null;
    }
    const input = /^\/channels\/([^/]+)\/input$/.exec(path);
    if (input && value === 'b' && !this.shape.channels.find((c) => c.id === input[1])?.altInput) {
      return `channel ${input[1]} has no B input`;
    }
    const delay = /^\/(channels|buses|auxes)\/([^/]+)\/delay$/.exec(path);
    if (delay && typeof value === 'number' && value > 0) {
      const kind = { channels: 'channel', buses: 'bus', auxes: 'aux' }[delay[1] as 'channels' | 'buses' | 'auxes'];
      const line = (this.shape[delay[1] as 'channels' | 'buses' | 'auxes'] as Array<{ id: string; maxDelay?: number }>).find((e) => e.id === delay[2])?.maxDelay;
      if (line === undefined) return `${kind} ${delay[2]} has no delay line`;
      if (value > line) return `${kind} ${delay[2]} delays at most ${line} samples, its delay line`;
    }
    if (path === '/tone/targets') {
      const outputs = new Set([...this.shape.buses, ...this.shape.auxes, ...this.shape.mixMinus].map((e) => e.id));
      const bad = (value as string[]).find((id) => !outputs.has(id));
      return bad ? `unknown output ${bad}` : null;
    }
    if (path === '/monitor/source') {
      const sources = new Set([...this.shape.buses, ...this.shape.auxes, ...this.shape.mixMinus].map((e) => e.id));
      return sources.has(value as string) ? null : `unknown monitor source ${String(value)}`;
    }
    return null;
  }

  private elementIds(): Set<string> {
    const s = this.shape;
    return new Set([...s.channels, ...s.buses, ...s.auxes, ...s.mixMinus, ...s.vcas, ...(s.ducks ?? [])].map((e) => e.id));
  }

  /**
   * The rule a duck group the changes write breaks on the state they
   * leave, or null (src/duck.rs check): no channel triggers and targets
   * one group, which would duck it under itself, and a group has at most
   * MAX_DUCK_TRIGGERS triggers.
   */
  private brokenDuck(changes: Change[]): string | null {
    const ids = new Set(changes.map((c) => parsePointer(c.path)).filter((p) => p[0] === 'ducks' && p[2] === 'channels').map((p) => p[1]!));
    if (ids.size === 0) return null;
    const next = structuredClone(this.state);
    for (const c of changes) setAt(next as unknown as Record<string, unknown>, c.path, structuredClone(c.value));
    for (const id of ids) {
      const members = Object.entries(next.ducks[id]?.channels ?? {});
      const both = members.find(([, m]) => m.trigger && m.target);
      if (both) return `channel ${both[0]} cannot trigger and target duck ${id}`;
      if (members.filter(([, m]) => m.trigger).length > MAX_DUCK_TRIGGERS) return `duck ${id} takes at most ${MAX_DUCK_TRIGGERS} triggers`;
    }
    return null;
  }

  /**
   * Adds the changes that follow from the written ones: AFV stages from
   * binding or tally changes, loudness target and tolerance from a preset,
   * and preset custom from a written target or tolerance.
   */
  private withSideEffects(written: Change[]): Change[] {
    const changes = [...written];
    for (const c of written) {
      if (c.path === '/metering/loudness/preset' && c.value !== 'custom') {
        const p = LOUDNESS_PRESETS[c.value as 'ebu' | 'atsc'];
        changes.push({ path: '/metering/loudness/target', value: p.target }, { path: '/metering/loudness/tolerance', value: p.tolerance });
      }
      if ((c.path === '/metering/loudness/target' || c.path === '/metering/loudness/tolerance') && !written.some((w) => w.path === '/metering/loudness/preset')) {
        changes.push({ path: '/metering/loudness/preset', value: 'custom' });
      }
    }
    const next = structuredClone(this.state);
    for (const c of changes) setAt(next as unknown as Record<string, unknown>, c.path, c.value);
    const out = [...new Map(changes.map((c) => [c.path, c])).values()];
    for (const c of this.shape.channels) {
      const b = next.afv[c.id]!;
      let open = b.open;
      if (!b.enabled) open = true;
      else if (b.source !== null && next.tally[b.source] !== undefined) open = next.tally[b.source] === 'program';
      if (open !== this.state.afv[c.id]!.open) out.push({ path: pointer('afv', c.id, 'open'), value: open });
    }
    return out;
  }

  /**
   * Apply changes to the state now and add them to the log entry of the
   * current block, which is committed and fanned out BLOCK_MS later.
   */
  stage(entry: { changes?: Change[]; owners?: OwnershipChange[]; origins?: Origin[] }, atIndex?: number): { revision: number; atIndex?: number } {
    if (!this.batch) {
      this.batch = { revision: this.revision + 1, changes: [], owners: [], origins: [] };
      if (!this.holdBlocks) this.batchTimer = setTimeout(() => this.flush(), BLOCK_MS);
    }
    const b = this.batch;
    for (const c of entry.changes ?? []) {
      setAt(this.state as unknown as Record<string, unknown>, c.path, c.value);
      b.changes = b.changes.filter((x) => x.path !== c.path);
      b.changes.push(c);
    }
    if (entry.changes?.length) b.atIndex ??= atIndex ?? Math.floor(Date.now() * SAMPLES_PER_MS) + APPLY_MARGIN_SAMPLES;
    for (const o of entry.owners ?? []) {
      if (o.owner === null) delete this.owners[o.path];
      else this.owners[o.path] = o.owner;
      b.owners = b.owners.filter((x) => x.path !== o.path);
      b.owners.push(o);
    }
    for (const o of entry.origins ?? []) {
      b.origins.push(o);
      this.remember(o.commandId, b.revision);
    }
    return { revision: b.revision, atIndex: b.atIndex };
  }

  /** Commit the open log entry and send it to every synced connection. */
  flush(): void {
    const b = this.batch;
    if (!b) return;
    if (this.batchTimer) clearTimeout(this.batchTimer);
    this.batch = null;
    this.batchTimer = null;
    this.revision = b.revision;
    const e: LogEntry = { revision: b.revision };
    if (b.changes.length > 0) {
      e.atIndex = b.atIndex;
      e.changes = b.changes;
    }
    if (b.owners.length > 0) e.owners = b.owners;
    if (b.origins.length > 0) e.origins = b.origins;
    if (!e.changes && !e.owners) e.owners = [];
    if (e.owners?.length === 0) {
      // Every change in the block was undone within it; the revision still
      // advances so the command ids stay answered.
      e.changes = [{ path: '/scenes', value: this.state.scenes }];
      e.atIndex = b.atIndex ?? Math.floor(Date.now() * SAMPLES_PER_MS) + APPLY_MARGIN_SAMPLES;
      delete e.owners;
    }
    this.log.push(e);
    if (this.log.length > LOG_LIMIT) {
      this.log.shift();
      this.logStart++;
    }
    for (const r of this.replicas) {
      if (r.lagMs === 0) {
        this.deliver(r, e);
        continue;
      }
      const t = setTimeout(() => {
        this.lagTimers.delete(t);
        if (r.lagMs > 0) this.deliver(r, e);
      }, r.lagMs);
      this.lagTimers.add(t);
    }
  }

  /** true holds every processing block open; false ends the hold and flushes the open block. */
  holdBlock(hold: boolean): void {
    this.holdBlocks = hold;
    if (!hold) this.flush();
  }

  /** Advance the revision without telling clients; dev control for gap tests. */
  /**
   * Rolls the cluster back by `by` revisions, as a restore from an older
   * backup would: a new epoch, and every connection closed. Clients that
   * held state reconnect with the old epoch and get a snapshot.
   */
  rewind(by: number): void {
    this.flush();
    this.epoch = newEpoch();
    this.revision = Math.max(0, this.revision - by);
    for (const r of this.replicas) r.applied = Math.min(r.applied, this.revision);
    this.log = this.log.filter((e) => e.revision <= this.revision);
    this.logStart = Math.min(this.logStart, this.revision + 1);
    for (const c of this.connections()) c.close();
  }

  skipRevision(): void {
    this.flush();
    this.revision++;
    for (const r of this.replicas) {
      r.applied = this.revision;
      this.drain(r);
    }
    this.log = [];
    this.logStart = this.revision + 1;
  }

  // ---- scenes -------------------------------------------------------------

  private sceneData(): StoredScene['data'] {
    const s = structuredClone(this.state);
    return {
      channels: s.channels,
      buses: s.buses,
      auxes: s.auxes,
      mixMinus: s.mixMinus,
      vcas: s.vcas,
      // Mode and hold are operated live and never recalled.
      ducks: Object.fromEntries(Object.entries(s.ducks).map(([id, { mode: _mode, hold: _hold, ...d }]) => [id, d as State['ducks'][string]])),
      afv: Object.fromEntries(Object.entries(s.afv).map(([id, { open: _open, ...b }]) => [id, b])),
    };
  }

  private publishScenes(): void {
    this.stage({ changes: [{ path: '/scenes', value: [...this.scenes.values()].map((s) => s.scene) }] });
  }

  storeScene(name: string, id: string | null): Scene {
    const sceneId = id ?? `scene-${++this.sceneCounter}`;
    const scene: Scene = { id: sceneId, name, storedAt: new Date().toISOString() };
    this.scenes.set(sceneId, { scene, data: this.sceneData() });
    this.publishScenes();
    return scene;
  }

  hasScene(id: string): boolean {
    return this.scenes.has(id);
  }

  sceneName(id: string): string {
    return this.scenes.get(id)!.scene.name;
  }

  deleteScene(id: string): void {
    this.scenes.delete(id);
    this.publishScenes();
    if (this.state.sceneRecalled?.id === id) this.stage({ changes: [{ path: '/sceneRecalled', value: null }] });
  }

  /** Changes that recalling a scene makes, skipping recall-safe groups. */
  recallChanges(id: string): Change[] {
    const stored = this.scenes.get(id)!;
    const changes: Change[] = [];
    for (const [group, map] of Object.entries(stored.data)) {
      for (const [elementId, value] of Object.entries(map as Record<string, unknown>)) {
        for (const leaf of leaves(value, pointer(group, elementId))) {
          const g = recallGroup(leaf.path);
          if (g === null) continue;
          if (this.state.recallSafe[elementId]?.includes(g)) continue;
          if (!equal(getAt(this.state, leaf.path), leaf.value)) changes.push(leaf);
        }
      }
    }
    return changes;
  }

  recallScene(id: string): { revision: number; atIndex?: number; changed: boolean } {
    const changes = this.recallChanges(id);
    const recalled: Change = { path: '/sceneRecalled', value: { id, at: new Date().toISOString() } };
    if (changes.length === 0) {
      this.stage({ changes: [recalled] });
      return { revision: this.revision, changed: false };
    }
    return { ...this.stage({ changes: [...this.withSideEffects(changes), recalled] }), changed: true };
  }

  private remember(commandId: string, revision: number): void {
    this.applied.delete(commandId);
    this.applied.set(commandId, { revision, at: Date.now() });
  }

  /** Record a REST command id as answered. */
  markApplied(commandId: string, result: 'applied' | 'noop' = 'applied', revision = this.batch?.revision ?? this.revision): void {
    this.remember(commandId, revision);
    capped(this.audit, { commandId, owner: null, type: 'rest', path: null, result, revision, replica: 'rest' });
  }

  appliedAt(commandId: string): number | undefined {
    return this.applied.get(commandId)?.revision;
  }

  /** Global revision a REST response reports: the open block's, if any. */
  get pendingRevision(): number {
    return this.batch?.revision ?? this.revision;
  }

  // ---- tally --------------------------------------------------------------

  applyTally(sources: Record<string, TallyState>, atIndex: number | null): number | undefined {
    const changes: Change[] = Object.entries(sources)
      .filter(([name, st]) => this.state.tally[name] !== st)
      .map(([name, st]) => ({ path: pointer('tally', name), value: st }));
    if (changes.length === 0) return undefined;
    return this.stage({ changes: this.withSideEffects(changes) }, atIndex ?? undefined).atIndex;
  }

  replaceTally(sources: Record<string, TallyState>): number | undefined {
    const all: Record<string, TallyState> = { ...sources };
    for (const name of Object.keys(this.state.tally)) if (!(name in all)) all[name] = 'off';
    return this.applyTally(all, null);
  }

  // ---- telemetry and heartbeats ----------------------------------------------

  private primaries(r: Replica): Conn[] {
    return [...r.conns].filter((c) => c.synced && c.mode === 'primary');
  }

  /**
   * One meter period: every serving replica counts it and sends its frame
   * to each synced primary connection holding a credit, consuming one.
   * A connection without credit misses the frame; nothing is queued.
   */
  private meterTick(): void {
    this.sources.advance();
    for (const r of this.replicas) {
      if (!this.ready(r)) continue;
      const sequence = r.meterSequence;
      r.meterSequence = (r.meterSequence + 1) >>> 0;
      const conns = this.primaries(r);
      if (conns.length === 0) continue;
      const values = r.meters.frame(this.state, this.sources);
      const receivers = conns.filter((c) => c.credit > 0);
      for (const c of conns) if (c.credit === 0) this.count(c, 'metersSkippedNoCredit');
      if (receivers.length === 0) continue;
      const bytes = encodeMeterFrame(this.meterLayout, { sequence, replica: r.id }, values);
      this.assertMeterFrame(bytes, sequence, r.id);
      for (const c of receivers) {
        c.credit--;
        this.count(c, 'meterFramesSent');
        this.count(c, 'messagesOut');
        c.send(bytes);
      }
    }
  }

  /** Decodes a frame about to be sent and validates its values against model.schema.json. */
  private assertMeterFrame(bytes: Uint8Array, sequence: number, replica: string): void {
    const frame = decodeMeterFrame(this.meterLayout, bytes);
    if (frame.sequence !== sequence || frame.replica !== replica) {
      throw new ContractViolation(`meter frame decodes to ${frame.replica}/${frame.sequence}, sent as ${replica}/${sequence}`);
    }
    this.contract.assertMeterValues(frame);
  }

  private counterTick(): void {
    for (const r of this.replicas) {
      if (!this.ready(r)) continue;
      for (const i of r.inputs) if (i.state === 'pruned') r.counters['input_silenced_blocks_total']! += SILENCED_PER_S;
      for (const id of this.fedByFaulty(r)) r.loudness.get(id)!.gaps += SLICES_PER_S;
      // With automation, now and then a late block on an input that is
      // read, as a jittery source gives, a late output block or a late change.
      const read = r.inputs.filter((i) => i.state === 'attached');
      if (this.automation && read.length > 0 && Math.random() < 0.05) {
        read[Math.floor(Math.random() * read.length)]!.lateBlocks += 1;
        r.counters['input_late_blocks_total']! += 1;
      }
      if (this.automation && Math.random() < 0.02) r.counters['deadline_miss_total']! += 1;
      if (this.automation && Math.random() < 0.03) r.counters['command_late_total']! += 1;
      // Standby connections too, so a promoted standby has them at once.
      for (const c of r.conns) if (c.synced) this.emitCounters(c);
    }
  }

  /** Pings every connection after hello and closes those silent for DEAD_MS. */
  private heartbeatTick(): void {
    const t = Date.now();
    for (const r of this.replicas) {
      if (!this.ready(r)) continue;
      for (const c of [...r.conns]) {
        if (t - c.lastSeen > DEAD_MS) {
          c.close();
          continue;
        }
        if (c.owner) this.emit(c, { type: 'ping', replica: this.ref(r), t });
      }
    }
    this.expireLeases(t);
    this.prune(t);
  }

  /**
   * Forgets command ids older than the dedup retention, and the seqs and
   * lease of a session SEQ_RETENTION_MS after its lease expired.
   */
  prune(now = Date.now()): void {
    for (const [id, e] of this.applied) {
      if (now - e.at <= DEDUP_RETENTION_MS) break;
      this.applied.delete(id);
    }
    const gone = (session: string) => now - (this.leases.get(session) ?? 0) > LEASE_MS + SEQ_RETENTION_MS;
    for (const key of this.lastSeq.keys()) if (gone(key.slice(0, key.lastIndexOf('\n')))) this.lastSeq.delete(key);
    for (const session of this.leases.keys()) {
      if (!gone(session)) continue;
      this.leases.delete(session);
      this.activity.delete(session);
    }
  }

  /** Release every control and drop the selection of a session whose lease ran out. */
  expireLeases(now = Date.now()): void {
    const lapsed = (key: string) => now - (this.leases.get(key) ?? 0) > LEASE_MS;
    const released: OwnershipChange[] = Object.entries(this.owners)
      .filter(([, o]) => lapsed(sessionKey(o)))
      .map(([path]) => ({ path, owner: null }));
    if (released.length > 0) this.stage({ changes: this.momentaryOff(released.map((r) => r.path)), owners: released });
    const consoles = structuredClone(this.state.consoles);
    const dropped = consoles.filter((c) => {
      const key = this.registered.get(c.id);
      return c.connected && key !== undefined && lapsed(key);
    });
    for (const c of dropped) c.connected = false;
    if (dropped.length > 0) this.stage({ changes: [{ path: '/consoles', value: consoles }] });
    const gone = [...this.selections.keys()].filter(lapsed);
    for (const key of gone) this.selections.delete(key);
    if (gone.length > 0) this.broadcastSelections();
  }

  /** Momentary controls (IFB interrupt, duck hold) among released paths go back to false. */
  private momentaryOff(paths: string[]): Change[] {
    return paths
      .filter((p) => (/^\/mixMinus\/[^/]+\/interrupt\/active$/.test(p) || DUCK_HOLD.test(p)) && getAt(this.state, p) === true)
      .map((path) => ({ path, value: false }));
  }

  /** Counts a reset of each of `ids` in the state, as the server does, and starts each measurement on every replica. */
  resetLoudness(ids: string[]): void {
    this.stage({ changes: [...new Set(ids)].map((id) => ({ path: `/loudness/${id}/resets`, value: (this.state.loudness[id]?.resets ?? 0) + 1 })) });
    const now = Date.now();
    for (const r of this.replicas) {
      r.meters.resetLoudness(ids);
      for (const id of ids) r.loudness.set(id, { gaps: 0, lost: 0, since: now, restarted: false });
    }
  }

  /** The buses, auxes and mix-minus outputs a pruned input of `r` feeds: its slices are gaps of their measurements. */
  private fedByFaulty(r: Replica): string[] {
    const pruned = r.inputs.filter((i) => i.state === 'pruned').map((i) => this.state.channels[i.channel]!);
    if (pruned.length === 0) return [];
    return [
      ...this.shape.buses.filter((b) => pruned.some((c) => c.routes[b.id])).map((b) => b.id),
      ...this.shape.auxes.filter((a) => pruned.some((c) => c.sends[a.id]?.on)).map((a) => a.id),
      ...this.shape.mixMinus.filter((mm) => pruned.some((c) => c.routes[mm.bus])).map((mm) => mm.id),
    ];
  }

  /** The faderz version replicas report to a session, by /__mock/build. */
  private builds = new Map<string, string>();

  /** The build replicas report to the session of `conn`. */
  private buildOf(conn: Conn): Build {
    const faderz = this.builds.get(conn.session);
    return faderz ? { ...BUILD, faderz } : BUILD;
  }

  /**
   * Every replica now reports `faderz` as its version to `session`, as
   * after a roll; to that session only, so a test leaves the others it
   * shares the mock with alone.
   */
  setBuildVersion(session: string, faderz: string): void {
    this.builds.set(session, faderz);
    this.broadcastReplicas();
  }

  private broadcastReplicas(): void {
    const replicas = this.replicaStatus();
    for (const r of this.replicas) {
      for (const c of r.conns) if (c.synced) this.emit(c, { type: 'replicas', replica: this.ref(r), build: this.buildOf(c), replicas });
    }
  }

  // ---- console simulation --------------------------------------------------

  private consoleBank(): void {
    const consoles = structuredClone(this.state.consoles);
    const mcu = consoles.find((c) => c.id === 'mcu-1')!;
    const ext = consoles.find((c) => c.id === 'ext-1')!;
    mcu.bankOffset = (mcu.bankOffset + 8) % Math.max(8, this.shape.channels.length - 8);
    ext.bankOffset = mcu.bankOffset + 8;
    const osc = consoles.find((c) => c.id === 'osc-1')!;
    osc.connected = !osc.connected;
    this.stage({ changes: [{ path: '/consoles', value: consoles }] });
  }

  /** Moves one console's bank to `offset`, as banking on the surface does. Returns false for an unknown console. */
  bankConsole(id: string, offset: number): boolean {
    const consoles = structuredClone(this.state.consoles);
    const c = consoles.find((x) => x.id === id);
    if (!c) return false;
    c.bankOffset = offset;
    this.stage({ changes: [{ path: '/consoles', value: consoles }] });
    return true;
  }

  /**
   * A console operator works the duck keys, as the function keys of a
   * surface do: every `ms` the hold of every duck group flips, held by the
   * console session, whose lease the script keeps. 0 or less stops and
   * releases what the script holds.
   */
  scriptDucks(ms: number): void {
    if (this.duckTimer) clearInterval(this.duckTimer);
    this.duckTimer = null;
    const owner = CONSOLE_OWNER;
    const paths = (this.shape.ducks ?? []).map((d) => pointer('ducks', d.id, 'hold'));
    const mine = (path: string) => this.owners[path] !== undefined && sessionKey(this.owners[path]) === sessionKey(owner);
    const send = (type: 'touch' | 'set' | 'release', path: string) =>
      this.command(owner, type === 'set' ? { type, id: crypto.randomUUID(), seq: ++this.duckSeq, path, value: true } : { type, id: crypto.randomUUID(), seq: ++this.duckSeq, path }, 'console');
    const release = () => {
      for (const path of paths) if (mine(path)) send('release', path);
    };
    if (ms <= 0) {
      release();
      return;
    }
    const start = Date.now();
    this.duckTimer = setInterval(() => {
      this.leases.set(sessionKey(owner), Date.now());
      if (Math.floor((Date.now() - start) / ms) % 2 === 0) return release();
      for (const path of paths) {
        if (this.owners[path] !== undefined) continue;
        send('touch', path);
        send('set', path);
      }
    }, HEARTBEAT_MS);
  }

  /** A console operator rides a fader on the surface's second strip. */
  private consoleMotion(): void {
    const mcu = this.state.consoles.find((c) => c.id === 'mcu-1')!;
    const channel = this.shape.channels[mcu.bankOffset + 1];
    if (!channel) return;
    const path = pointer('channels', channel.id, 'fader');
    if (this.owners[path] !== undefined) return;
    const owner = CONSOLE_OWNER;
    const id = () => crypto.randomUUID();
    let seq = Date.now();
    this.leases.set(sessionKey(owner), Date.now());
    if (this.command(owner, { type: 'touch', id: id(), seq: ++seq, path }, 'console')?.type === 'error') return;
    const start = this.state.channels[channel.id]!.fader;
    const base = start <= -60 ? -20 : start;
    let step = 0;
    const timer = setInterval(() => {
      step++;
      this.leases.set(sessionKey(owner), Date.now());
      const value = Math.round((base + 4 * Math.sin((step / 20) * Math.PI)) * 10) / 10;
      this.command(owner, { type: 'set', id: id(), seq: ++seq, path, value }, 'console');
      if (step >= 20) {
        clearInterval(timer);
        this.timers.splice(this.timers.indexOf(timer), 1);
        this.command(owner, { type: 'set', id: id(), seq: ++seq, path, value: start }, 'console');
        this.command(owner, { type: 'release', id: id(), seq: ++seq, path }, 'console');
      }
    }, 100);
    this.timers.push(timer);
  }
}
