//! Three faderz replicas of one set with engines, in one process: each
//! runs on a runtime of its own, so killing one ends every task it ran
//! and drops its engine. They read the same input flows, each writes its
//! own member flow, and what they write agrees, through a busy command
//! sequence with a duck group keying and releasing, and a replica killed
//! and started again.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use common::*;
use faderz::audio::Audio;
use faderz::config::Config;
use faderz::server::{Server, SetParts};
use samplez::blocks::{Kind, Range};
use samplez_mxl::input::{Generation, GroupWait, InputConfig, Outcome, SlotState, Timing};
use samplez_mxl::time;
use samplez_replica::state::ReplicaState;
use serde_json::{Value, json};
use tokio::runtime::Runtime;

const REPLICAS: usize = 3;

fn shape() -> Value {
    json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "ch1", "name": "Pres 1", "width": 1, "layout": "mono", "altInput": false },
            { "id": "ch2", "name": "Pres 2", "width": 1, "layout": "mono", "altInput": true },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "vcas": [{ "id": "vca1", "name": "Music" }],
        "mixMinus": [{ "id": "mm1", "name": "N-1", "bus": "pgm", "width": 2, "layout": "stereo" }],
        "monitorOutputs": [{ "id": "mon", "name": "Monitor", "width": 2, "layout": "stereo" }],
        "ducks": [{ "id": "talk", "name": "Talk" }],
        "outputs": [
            { "id": "out-pgm", "name": "PGM out", "source": "pgm", "width": 2, "layout": "stereo" },
            { "id": "out-mm", "name": "N-1 out", "source": "mm1", "width": 2, "layout": "stereo" },
        ],
    })
}

/// ch2's AFV stage, which the tallies of [`step`] close to -20 dB and
/// open again.
fn afv() -> Vec<(&'static str, Value)> {
    vec![
        ("/afv/ch2/enabled", json!(true)),
        ("/afv/ch2/offLevel", json!(-20)),
        ("/afv/ch2/source", json!("cam1")),
    ]
}

/// Command `i` of the session, through the running replica `first`
/// names: every 13th a tally of cam1, preview and program in turn, which
/// closes and opens ch2's AFV stage ([`tallied`]); the others
/// [`command`].
fn step(nodes: &[Option<Node>], first: usize, i: usize) {
    if i % 13 == 12 {
        let preview = (i / 13).is_multiple_of(2);
        let state = if preview { "preview" } else { "program" };
        post_tally(nodes, first, "cam1", state);
        for n in (0..REPLICAS).filter(|&n| nodes[n].is_some()) {
            tallied(node(nodes, n), n, !preview);
        }
    } else {
        write(nodes, first, &command(i));
    }
}

/// Tallies whose closed stage [`tallied`] saw lower ch2 on the
/// programme: ch2 open on it, not muted or routed off at the time.
static AFV_CLOSED: AtomicUsize = AtomicUsize::new(0);

/// Waits until replica `n` holds ch2's AFV stage `open`, then asserts the
/// gain it derives for ch2 on the programme is the open one, or that
/// lowered by the stage's off level, -20 dB, when closed.
fn tallied(node: &Node, n: usize, open: bool) {
    let read = || {
        faderz::app::with_state(&node.server.app.replica, |sm| {
            let product = &sm.product;
            let targets = samplez_replica::state_machine::Product::targets(product);
            let mut state = product.state().clone();
            let held = state["afv"]["ch2"]["open"] == json!(open);
            state["afv"]["ch2"]["open"] = json!(true);
            let reference = faderz::mix::matrix(product.shape(), &state);
            // ch2 is row 1; out-pgm's two legs are columns 0 and 1.
            let gains = targets.map(|t| [t.gains[1][0], t.gains[1][1]]);
            (held, gains, [reference[1][0], reference[1][1]])
        })
    };
    let mut last = read();
    let held = until(10, || {
        last = read();
        last.0
    });
    assert!(held, "replica {n}: /afv/ch2/open not {open} within 10 s");
    let (_, gains, reference) = last;
    let gains = gains.expect("targets");
    let scale = if open { 1.0 } else { 10f32.powf(-20.0 / 20.0) };
    for (leg, (got, of)) in gains.iter().zip(reference).enumerate() {
        let want = of * scale;
        assert!(
            (got - want).abs() <= 1e-6 * want.abs().max(1e-3),
            "replica {n}, leg {leg}, AFV open {open}: gain {got}, wanted {want}"
        );
    }
    if !open && reference.iter().all(|&g| g > 0.0) {
        AFV_CLOSED.fetch_add(1, Ordering::Relaxed);
    }
}

/// The duck group: ch1 keys it after its fader, so the faders of
/// [`command`] trigger and release it (ch1's sine at -6 dBFS reaches the
/// threshold with its fader above -14 dB), and it lowers ch2 in the
/// programme. Short times, so it moves between commands.
fn ducking() -> Vec<(&'static str, Value)> {
    vec![
        ("/ducks/talk/channels/ch1/trigger", json!(true)),
        ("/ducks/talk/channels/ch2/target", json!(true)),
        ("/ducks/talk/channels/ch2/depth", json!(12)),
        ("/ducks/talk/keyTap", json!("postFader")),
        ("/ducks/talk/threshold", json!(-20)),
        ("/ducks/talk/attackMs", json!(10)),
        ("/ducks/talk/holdMs", json!(50)),
        ("/ducks/talk/releaseMs", json!(100)),
    ]
}

/// What every replica of the set shares, and what each one keeps across
/// a restart: its data directory and peer port.
struct Set {
    at: Dir,
    domain: Dir,
    /// The sources, in the order the set was given them; dropping one
    /// stops its flow.
    sources: Vec<Source>,
    inputs: Value,
    outputs: Value,
    shape: Value,
    ports: Vec<u16>,
    tls: Vec<Value>,
    markers: Arc<Memory>,
    /// Each replica's member flow of the programme output.
    members: Vec<String>,
    /// Each replica's member flow of the mix-minus output.
    mm_members: Vec<String>,
    /// Per replica, by ordinal, its own copy of the input flows, in a
    /// domain only it reads as `in`; empty when every replica reads the
    /// inputs from `domain`.
    locals: Vec<Local>,
}

/// One replica's copy of the input flows: the same samples at the same
/// indices as every other replica's, in a domain of its own, so that one
/// replica can lose an input alone.
struct Local {
    dir: Dir,
    /// By input, in the order the set was given them; `None` once
    /// stopped, which deletes the flow.
    sources: Vec<Option<Source>>,
}

/// A replica on its own runtime.
struct Node {
    runtime: Runtime,
    server: Server,
}

impl Set {
    fn new(name: &str) -> (Set, Vec<std::net::TcpListener>) {
        Set::with(name, shape(), &["out-pgm", "out-mm"], |domain| {
            let (ch1, ch2, ch2b) = (new_id(), new_id(), new_id());
            let sources = vec![
                Source::sine(domain, &ch1, 0.5, 440),
                Source::sine(domain, &ch2, 0.25, 1000),
                Source::sine(domain, &ch2b, 0.3, 220),
            ];
            let inputs = json!({ "ch1": { "flow": ch1 }, "ch2": { "flow": ch2, "altFlow": ch2b } });
            (sources, inputs)
        })
    }

    /// A set of `shape`, each of `outputs` written by every replica to a
    /// flow of its own, reading the `inputs` `sources` writes into the
    /// domain it is given.
    fn with(
        name: &str,
        shape: Value,
        outputs: &[&str],
        sources: impl FnOnce(&Path) -> (Vec<Source>, Value),
    ) -> (Set, Vec<std::net::TcpListener>) {
        // The volumes on tmpfs: a test host's disk, shared with builds,
        // can take longer to sync an append than the apply lead allows.
        let at = domain(&format!("set-volumes-{name}"));
        let domain = domain(&format!("set-{name}"));
        let (sources, inputs) = sources(&domain.0);
        let listeners: Vec<std::net::TcpListener> = (0..REPLICAS)
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let ports = (listeners.iter())
            .map(|l| l.local_addr().unwrap().port())
            .collect();
        // The first output asked for, whatever order the map keeps.
        let first = outputs[0];
        let flows = |_: &&str| -> Vec<String> { (0..REPLICAS).map(|_| new_id()).collect() };
        let outputs: serde_json::Map<String, Value> = (outputs.iter())
            .map(|id| ((*id).to_owned(), json!({ "flows": flows(id) })))
            .collect();
        let flows_of = |output: &Value| -> Vec<String> {
            (output["flows"].as_array().unwrap().iter())
                .map(|f| f.as_str().unwrap().to_owned())
                .collect()
        };
        let members = flows_of(&outputs[first]);
        let mm_members = outputs.get("out-mm").map(flows_of).unwrap_or_default();
        let set = Set {
            tls: certificates(&at.0, REPLICAS),
            at,
            domain,
            sources,
            inputs,
            outputs: Value::Object(outputs),
            shape,
            members,
            mm_members,
            ports,
            markers: Arc::default(),
            locals: Vec::new(),
        };
        (set, listeners)
    }

    /// A set of [`shape`] whose replicas each read the sines `signals`
    /// (flow id, amplitude, frequency) from a domain of their own: ch1
    /// reads the first, ch2 the second as input a and the third as input
    /// b.
    fn local(name: &str, signals: &[(String, f32, u64)]) -> (Set, Vec<std::net::TcpListener>) {
        let inputs = json!({
            "ch1": { "flow": signals[0].0, "domain": "in" },
            "ch2": { "flow": signals[1].0, "altFlow": signals[2].0, "domain": "in" },
        });
        let (mut set, listeners) = Set::with(name, shape(), &["out-pgm", "out-mm"], |_| {
            (Vec::new(), inputs)
        });
        set.locals = (0..REPLICAS)
            .map(|n| {
                let dir = domain(&format!("set-{name}-in-{n}"));
                let sources = (signals.iter())
                    .map(|(id, amp, freq)| Some(Source::sine(&dir.0, id, *amp, *freq)))
                    .collect();
                Local { dir, sources }
            })
            .collect();
        (set, listeners)
    }

    /// Starts replica `n` on a runtime of its own, on `listener` or its
    /// peer port bound again.
    fn start(&self, n: usize, listener: Option<std::net::TcpListener>) -> Node {
        let listener = listener.unwrap_or_else(|| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match std::net::TcpListener::bind(("127.0.0.1", self.ports[n])) {
                    Ok(l) => break l,
                    Err(e) => assert!(Instant::now() < deadline, "rebinding port: {e}"),
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let peers: Vec<String> = (self.ports.iter())
            .map(|p| format!("localhost:{p}"))
            .collect();
        let api = json!({ "bind": "127.0.0.1", "port": 0 });
        let mut domains = vec![json!({ "name": "d", "path": self.domain.0 })];
        let mut outputs = self.outputs.clone();
        if let Some(local) = self.locals.get(n) {
            domains.push(json!({ "name": "in", "path": local.dir.0 }));
            for output in outputs.as_object_mut().unwrap().values_mut() {
                output["domain"] = json!("d");
            }
        }
        let config = json!({
            "listeners": { "api": api, "ops": api, "nmos": api },
            "auth": { "mode": "none" },
            "api": { "allowedOrigins": ["http://faderz.test"] },
            "replica": {
                "name": format!("faderz-{n}"),
                "ordinal": n,
                "dataDir": self.at.0.join(format!("data-{n}")),
                "replicas": REPLICAS,
                "peers": peers,
                "peer": { "bind": "127.0.0.1", "port": self.ports[n], "tls": self.tls[n] },
                "marker": "memory",
                // A loaded test host applies late more often than a node.
                "maxApplyLeadMs": 120,
            },
            "shape": self.shape,
            "mxl": {
                "libraryPath": libmxl(),
                "domains": domains,
                "inputs": self.inputs,
                "outputs": outputs,
            },
            "rt": { "rtCpu": "none" },
        });
        let (config, shape, name) = Config::parse(&config.to_string(), || unreachable!()).unwrap();
        let parts = SetParts {
            markers: self.markers.clone(),
            listener,
            write_timeout: Duration::from_secs(10),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime
            .block_on(Server::start_with(&config, shape, name, None, Some(parts)))
            .unwrap();
        Node { runtime, server }
    }
}

impl Node {
    fn engine(&self) -> Weak<Audio> {
        Arc::downgrade(self.server.audio.as_ref().expect("an engine"))
    }

    /// The replica's state as its contact keeps it.
    fn state(&self) -> Option<ReplicaState> {
        let metrics = self.server.app.replica.contact_metrics()?;
        metrics.replica?.state
    }

    fn ops(&self, route: &str) -> (u16, Value) {
        let (status, body) = self.runtime.block_on(get(self.server.ops, route));
        (status, serde_json::from_str(&body).unwrap())
    }

    /// Ends every task of the replica and drops its engine, as a killed
    /// process would: nothing is quiesced or stopped first.
    fn kill(self) {
        let Node { runtime, server } = self;
        drop(server);
        runtime.shutdown_timeout(Duration::from_secs(5));
    }
}

/// What each replica committed to its member flow of the programme
/// output, read 80 ms behind libmxl's clock every 20 ms: per block index,
/// an XXH3 of the block's samples and their sum of squares, for every
/// block its engine reports committed whole. A block it withheld is never written, so the flow
/// holds an older lap's samples there. A replica's flow is gone while it
/// is down, and read again once it is back.
struct Outputs {
    blocks: Mutex<Vec<BTreeMap<u64, (u64, f64)>>>,
    engines: Mutex<Vec<Weak<Audio>>>,
    stop: AtomicBool,
}

impl Outputs {
    fn read(
        domain: PathBuf,
        flows: Vec<String>,
        engines: Vec<Weak<Audio>>,
    ) -> (Arc<Outputs>, std::thread::JoinHandle<()>) {
        Outputs::read_wide(domain, flows, engines, 2)
    }

    /// [`Outputs::read`] of flows of `channels` legs.
    fn read_wide(
        domain: PathBuf,
        flows: Vec<String>,
        engines: Vec<Weak<Audio>>,
        channels: u32,
    ) -> (Arc<Outputs>, std::thread::JoinHandle<()>) {
        let outputs = Arc::new(Outputs {
            blocks: Mutex::new(vec![BTreeMap::new(); flows.len()]),
            engines: Mutex::new(engines),
            stop: AtomicBool::new(false),
        });
        let out = outputs.clone();
        let thread = std::thread::spawn(move || {
            let mut readers: Vec<Option<(Generation, SlotState)>> =
                flows.iter().map(|_| None).collect();
            let mut next = vec![0u64; flows.len()];
            let mut buf = vec![0.0f32; channels as usize * B as usize];
            while !out.stop.load(Ordering::Relaxed) {
                let last = Outputs::now();
                for (n, flow) in flows.iter().enumerate() {
                    if readers[n].is_none() {
                        readers[n] =
                            attach_wide(&domain, flow, channels).map(|g| (g, SlotState::default()));
                    }
                    let Some((generation, state)) = readers[n].as_mut() else {
                        continue;
                    };
                    let input = generation.input(0).unwrap();
                    let engine = out.engines.lock().unwrap()[n].upgrade();
                    let from = next[n].max(last.saturating_sub(800));
                    let mut copied = false;
                    for k in from..=last {
                        let committed = engine
                            .as_ref()
                            .and_then(|e| e.engine().block_status(0, k))
                            .is_some_and(|s| s.kind == Kind::Committed && s.range == Range::Whole);
                        let read =
                            input.read(state, k, &GroupWait::Skipped, &mut buf) == Outcome::Copy;
                        if read && committed {
                            let bytes: Vec<u8> =
                                buf.iter().flat_map(|v| v.to_bits().to_le_bytes()).collect();
                            let hash = xxhash_rust::xxh3::xxh3_64(&bytes);
                            let energy = buf.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
                            out.blocks.lock().unwrap()[n].insert(k, (hash, energy));
                            copied = true;
                        }
                    }
                    next[n] = last + 1;
                    // A flow deleted and created again is read anew.
                    if !copied {
                        readers[n] = None;
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        (outputs, thread)
    }

    /// Blocks replicas `a` and `b` both wrote at or after block `from`:
    /// how many, the indices where they differ, how many distinct blocks
    /// there were, and the levels `a` wrote ([`levels`]).
    fn compare(&self, a: usize, b: usize, from: u64) -> Comparison {
        let blocks = self.blocks.lock().unwrap();
        let mut c = Comparison {
            levels: levels(&blocks[a], from),
            ..Comparison::default()
        };
        for (k, (ha, _)) in blocks[a].range(from..) {
            let Some((hb, _)) = blocks[b].get(k) else {
                continue;
            };
            c.compared += 1;
            if ha != hb {
                c.differing.push(*k);
            }
            c.distinct.insert(*ha);
        }
        c
    }

    /// Replica `n` runs `engine` from now on.
    fn restarted(&self, n: usize, engine: Weak<Audio>) {
        self.engines.lock().unwrap()[n] = engine;
        self.blocks.lock().unwrap()[n].clear();
    }

    /// The block 80 ms behind libmxl's clock: the newest one read.
    fn now() -> u64 {
        let api = api();
        time::timestamp_to_index(&api, time::now(&api)) / B - 80
    }
}

/// A reader of the stereo flow `flow`, once it exists.
fn attach(domain: &Path, flow: &str) -> Option<Generation> {
    attach_wide(domain, flow, 2)
}

/// A reader of the flow `flow` of `channels` legs, once it exists.
fn attach_wide(domain: &Path, flow: &str, channels: u32) -> Option<Generation> {
    let mut generation = Generation::new(&api(), domain, 1).ok()?;
    let cfg = InputConfig {
        flow_id: flow,
        channels,
        flow_channels: None,
        offset: 0,
    };
    let timing = Timing {
        block: B,
        margin: 0,
        max_catchup_blocks: 0,
        resync_budget: 0,
    };
    generation.attach(0, &cfg, &timing).ok()?;
    Some(generation)
}

#[derive(Default, Debug)]
struct Comparison {
    compared: usize,
    differing: Vec<u64>,
    distinct: BTreeSet<u64>,
    levels: BTreeSet<i64>,
}

/// Blocks per window of [`levels`]: 50 ms, a whole number of periods of
/// every source sine, so a window's energy is the same while no command
/// changes the mix.
const WINDOW: u64 = 50;

/// The levels of the whole windows of `blocks` at or after block `from`:
/// each window's energy in thousandths of a decade, `i64::MIN` for a
/// silent one. One level is a mix no command changed.
fn levels(blocks: &BTreeMap<u64, (u64, f64)>, from: u64) -> BTreeSet<i64> {
    let mut windows: BTreeMap<u64, (u64, f64)> = BTreeMap::new();
    for (k, (_, energy)) in blocks.range(from..) {
        let w = windows.entry(k / WINDOW).or_default();
        *w = (w.0 + 1, w.1 + energy);
    }
    (windows.values())
        .filter(|(count, _)| *count == WINDOW)
        .map(|&(_, energy)| {
            if energy > 1e-9 {
                (energy.log10() * 1000.0).round() as i64
            } else {
                i64::MIN
            }
        })
        .collect()
}

/// A mix no command changed has one level, silence included; commands
/// that change gains add others.
#[test]
fn a_mix_no_command_changed_has_one_level() {
    let window = |from: u64, energy: f64| (from..from + WINDOW).map(move |k| (k, (k, energy)));
    let steady: BTreeMap<u64, (u64, f64)> = (0..4).flat_map(|w| window(w * WINDOW, 0.01)).collect();
    assert_eq!(levels(&steady, 0).len(), 1);
    let silent: BTreeMap<u64, (u64, f64)> = (0..4).flat_map(|w| window(w * WINDOW, 0.0)).collect();
    assert_eq!(levels(&silent, 0), BTreeSet::from([i64::MIN]));
    let mixed: BTreeMap<u64, (u64, f64)> = (0..4)
        .flat_map(|w| window(w * WINDOW, 0.01 / (1 + w) as f64))
        .collect();
    assert_eq!(levels(&mixed, 0).len(), 4);
    // A partial window counts for nothing.
    assert_eq!(levels(&mixed, 10).len(), 3);
}

fn until(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !f() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Writes `changes` in one PATCH through the running replica `first`
/// names, or the next one, while the set answers otherwise than applied,
/// as a client fails over.
fn write(nodes: &[Option<Node>], first: usize, changes: &[(&str, Value)]) {
    let changes: Vec<Value> = (changes.iter())
        .map(|(p, v)| json!({ "path": p, "value": v }))
        .collect();
    let mut answers = Vec::new();
    let running: Vec<&Node> = (0..REPLICAS)
        .map(|n| (first + n) % REPLICAS)
        .filter_map(|n| nodes[n].as_ref())
        .collect();
    for attempt in 0..30 {
        let node = running[attempt % running.len()];
        let body =
            json!({ "commandId": faderz::app::uuid().unwrap(), "changes": &changes }).to_string();
        let answer = node.runtime.block_on(request(node.server.api, &body));
        if answer.starts_with("HTTP/1.1 200") {
            return;
        }
        answers.push(answer.split_once("\r\n\r\n").map_or("", |b| b.1).to_owned());
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{changes:?} not applied: {answers:?}{}", states(nodes));
}

async fn request(api: std::net::SocketAddr, body: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut tcp = tokio::net::TcpStream::connect(api).await.unwrap();
    let request = format!(
        "PATCH /api/v1/state HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
         X-Samplez-Request: 1\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    tcp.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    tcp.read_to_string(&mut answer).await.unwrap();
    answer
}

/// The `i`th command of a console session: faders, trims, mutes and
/// routes, and every seventh switches ch2 between its inputs a and b,
/// once together with a fader; every eleventh latches the duck group on
/// or back to auto.
fn command(i: usize) -> Vec<(&'static str, Value)> {
    let db = |k: usize| json!(-((k * 7 % 40) as i64));
    if i % 11 == 10 {
        let mode = if i % 22 == 10 { "on" } else { "auto" };
        return vec![("/ducks/talk/mode", json!(mode))];
    }
    match i % 7 {
        0 if i.is_multiple_of(14) => vec![("/channels/ch2/input", json!("b"))],
        0 => vec![
            ("/channels/ch2/input", json!("a")),
            ("/channels/ch1/fader", db(i + 3)),
        ],
        1 => vec![("/channels/ch1/fader", db(i))],
        2 => vec![("/channels/ch2/fader", db(i))],
        3 => vec![("/channels/ch1/trim", json!((i % 13) as i64 - 6))],
        4 => vec![("/channels/ch2/mute", json!(i.is_multiple_of(2)))],
        5 => vec![("/channels/ch1/routes/pgm", json!(!i.is_multiple_of(3)))],
        _ => vec![
            ("/channels/ch1/fader", db(i + 1)),
            ("/channels/ch2/fader", db(i + 2)),
        ],
    }
}

fn node(nodes: &[Option<Node>], n: usize) -> &Node {
    nodes[n].as_ref().expect("running")
}

fn committing(node: &Node) -> bool {
    node.state() == Some(ReplicaState::Committing)
}

/// Compares every pair of the running replicas from block `from` on
/// until each pair committed at least `least` blocks alike, within 60 s:
/// no block differs, they are not all alike, and the commands sent since
/// `from` changed the mix, which is not silent.
fn agree(nodes: &[Option<Node>], outputs: &Outputs, from: u64, least: usize) {
    let running: Vec<usize> = (0..REPLICAS).filter(|&n| nodes[n].is_some()).collect();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mut short = None;
        for (i, &a) in running.iter().enumerate() {
            for &b in &running[i + 1..] {
                let c = outputs.compare(a, b, from);
                assert!(c.differing.is_empty(), "replicas {a} and {b}: {c:?}");
                if c.compared < least {
                    short = Some((a, b, c));
                    continue;
                }
                // The sines repeat every 50 ms; gains and routes add more.
                assert!(c.distinct.len() > 20, "a constant output: {c:?}");
                assert!(c.levels.len() >= 4, "no command changed the mix: {c:?}");
                assert!(
                    c.levels.last().is_some_and(|&l| l > -3_000),
                    "a silent mix: {c:?}"
                );
            }
        }
        let Some((a, b, c)) = short else {
            return;
        };
        assert!(
            Instant::now() < deadline,
            "replicas {a} and {b} committed {} blocks alike, not {least}: {}",
            c.compared,
            states(nodes)
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Waits until replica `n` has been committing and ready for a second:
/// an engine started or rebuilt is withdrawn until its pages match the
/// others'.
fn steady(nodes: &[Option<Node>], n: usize) {
    let mut since: Option<Instant> = None;
    let steady = until(60, || {
        let node = node(nodes, n);
        if committing(node) && node.ops("/readyz").0 == 200 {
            since.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(1)
        } else {
            since = None;
            false
        }
    });
    assert!(steady, "replica {n} did not commit: {}", states(nodes));
}

/// Where in the meter frame's values ch1's peak and the monitor's left
/// leg are, as the shape lays the frame out.
const CH1: usize = 0;
fn mon() -> usize {
    let shape = faderz::shape::Shape::parse(&shape()).unwrap();
    faderz::meters::Layout::of(&shape).offset("mon").unwrap()
}

/// Held by each test that runs a set: two sets of three engines at once
/// miss their deadlines on a CI host, so they run one after the other.
static ONE_SET: Mutex<()> = Mutex::new(());

/// Value `index` of the meter frame the replica `node` sends a client
/// after the first `skip`: [`CH1`] or [`mon()`], a peak in centi-dB.
fn peak(node: &Node, skip: usize, index: usize) -> i16 {
    values(node, skip)[index]
}

/// The values of the meter frame the replica `node` sends a client after
/// the first `skip`.
fn values(node: &Node, skip: usize) -> Vec<i16> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    node.runtime.block_on(async {
        let session = "session-m-0123456789abcdef";
        let url = format!("ws://{}/api/v1/ws?session={session}", node.server.api);
        let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let hello = json!({ "type": "hello", "session": session, "kind": "ui", "mode": "primary" });
        ws.send(Message::text(hello.to_string())).await.unwrap();
        let credit = json!({ "type": "credit", "n": 16 });
        ws.send(Message::text(credit.to_string())).await.unwrap();
        let mut frames = 0;
        loop {
            let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .expect("a message within 5 s")
                .unwrap()
                .unwrap();
            if let Message::Binary(f) = m {
                frames += 1;
                if frames <= skip {
                    continue;
                }
                assert_eq!(f[..2], [0x4d, 4], "magic and version");
                // After the 12-byte header and the replica's name, padded
                // to an even length.
                let name = usize::from(f[2]);
                return f[12 + name + name % 2..]
                    .chunks_exact(2)
                    .map(|v| i16::from_le_bytes([v[0], v[1]]))
                    .collect();
            }
        }
    })
}

/// Each replica of a set meters its channels at their taps on the
/// replicated state, as a single replica does: ch1 meters after its fader
/// by default, so on every replica it reads its -6 dBFS sine once its
/// fader opens, digital silence once it closes, 10 dB less at -10, and
/// its level at the fader once muted, silence if the fader is then
/// closed; in PFL it reads its level before the fader and the mute.
/// The faders start closed, so a replica metering at the gains it
/// started with reads silence throughout. The monitor meter follows a
/// PFL alike, and reads the monitor before its dim and cut on every
/// replica: its source through both, and ch1's PFL while cut.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replicas_meters_follow_the_faders() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    /// A level of digital silence, -120 dB.
    const FLOOR: i16 = -12_000;
    let (set, listeners) = Set::new("taps");
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let steps = [
        (
            ("/channels/ch1/fader", json!(0)),
            -602,
            "with its fader open",
        ),
        (
            ("/channels/ch1/fader", json!(-90)),
            FLOOR,
            "with its fader closed",
        ),
        (
            ("/channels/ch1/fader", json!(-10)),
            -1602,
            "with its fader at -10 dB",
        ),
        (
            ("/channels/ch1/mute", json!(true)),
            -1602,
            "muted, at its fader",
        ),
        (
            ("/channels/ch1/fader", json!(-90)),
            FLOOR,
            "muted, with its fader closed",
        ),
        (
            ("/channels/ch1/solo", json!("pfl")),
            -602,
            "in PFL, muted with its fader closed",
        ),
        (
            ("/channels/ch1/solo", json!("off")),
            FLOOR,
            "out of PFL, muted with its fader closed",
        ),
    ];
    // The monitor meters what it plays before its dim and cut: the
    // programme, ch2's -12 dBFS sine centred at -3 dB, dimmed and cut
    // alike, until ch1's PFL takes its place, centred at -3 dB before its
    // closed fader and mute, and the programme again once every solo is
    // off; then, undimmed and uncut, a VCA's AFL of ch2, which the
    // programme no longer carries, plays it at its fader.
    let monitor = [
        (("/monitor/level", json!(0)), FLOOR, "on its silent source"),
        (("/channels/ch2/fader", json!(0)), -1505, "on its source"),
        (("/channels/ch1/fader", json!(-90)), -1505, "on its source"),
        (
            ("/monitor/dim", json!(true)),
            -1505,
            "dimmed, on its source",
        ),
        (("/monitor/cut", json!(true)), -1505, "cut, on its source"),
        (
            ("/channels/ch1/solo", json!("pfl")),
            -903,
            "cut, on ch1's PFL",
        ),
        (
            ("/channels/ch1/solo", json!("off")),
            -1505,
            "cut, on its source again",
        ),
        (
            ("/monitor/cut", json!(false)),
            -1505,
            "dimmed, on its source",
        ),
        (("/monitor/dim", json!(false)), -1505, "on its source"),
        // ch2 off the programme leaves the source silent; its VCA's AFL
        // plays it after its fader again.
        (
            ("/channels/ch2/routes/pgm", json!(false)),
            FLOOR,
            "on its silent source",
        ),
        (
            ("/vcas/vca1/members", json!(["ch2"])),
            FLOOR,
            "on its silent source",
        ),
        (("/vcas/vca1/solo", json!("afl")), -1505, "on its VCA's AFL"),
        (
            ("/vcas/vca1/solo", json!("off")),
            FLOOR,
            "on its silent source again",
        ),
    ];
    let steps =
        (steps.into_iter().map(|s| (CH1, s))).chain(monitor.into_iter().map(|s| (mon(), s)));
    for (index, ((path, value), want, what)) in steps {
        write(&nodes, 0, &[(path, value)]);
        for n in 0..REPLICAS {
            let mut last = 0;
            let read = until(10, || {
                // The meters cover a 100 ms window: the first frames are
                // skipped.
                last = peak(node(&nodes, n), 3, index);
                (last - want).abs() <= 10
            });
            let meter = if index == mon() { "monitor" } else { "ch1" };
            assert!(
                read,
                "replica {n}'s {meter} meter {what}: {last}, not {want}: {}",
                states(&nodes)
            );
        }
    }
}

/// A reset of an output's loudness posted to one replica restarts the
/// measurement on every replica: the highest momentary loudness since
/// the last reset falls on each to the level the output has then, and
/// the replicas agree on that highest momentary loudness.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn a_loudness_reset_restarts_every_replicas_measurement() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let (set, listeners) = Set::new("loud");
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let shape = faderz::shape::Shape::parse(&shape()).unwrap();
    // pgm: peak, true peak and RMS of two legs, then momentary,
    // short-term, integrated, range, and the highest momentary.
    let at = faderz::meters::Layout::of(&shape).offset("pgm").unwrap();
    let (momentary, max_momentary) = (at + 6, at + 10);
    let null = i16::MIN;
    let read = |n: usize, index: usize| peak(node(&nodes, n), 1, index);
    write(&nodes, 0, &[("/channels/ch1/fader", json!(0))]);
    for n in 0..REPLICAS {
        let measured = until(60, || read(n, max_momentary) != null);
        assert!(measured, "replica {n} measures: {}", states(&nodes));
    }
    // A steady tone: the maximum is settled when the momentary loudness
    // has reached it.
    for n in 0..REPLICAS {
        let settled = until(60, || {
            let (now, max) = (read(n, momentary), read(n, max_momentary));
            now != null && max != null && max - now <= 30
        });
        assert!(settled, "replica {n}'s maximum settles: {}", states(&nodes));
    }
    let loud = (0..REPLICAS).map(|n| read(n, max_momentary)).max().unwrap();
    // 20 dB down: every maximum holds, the momentary levels follow.
    write(&nodes, 0, &[("/channels/ch1/fader", json!(-20))]);
    for n in 0..REPLICAS {
        let lower = until(30, || {
            let now = read(n, momentary);
            now != null && now <= loud - 1800
        });
        assert!(lower, "replica {n} is 20 dB down: {}", states(&nodes));
        assert!(read(n, max_momentary) >= loud - 100, "the maximum holds");
    }
    // Posted to a replica that need not lead.
    let api = node(&nodes, 1).server.api;
    let (status, body) =
        node(&nodes, 1)
            .runtime
            .block_on(post(api, "/loudness/reset", &json!({ "ids": ["pgm"] })));
    assert_eq!(status, 204, "{body}");
    for n in 0..REPLICAS {
        let reset = until(30, || {
            let max = read(n, max_momentary);
            max != null && max <= loud - 1500
        });
        assert!(reset, "replica {n} restarted: {}", states(&nodes));
    }
    // A steady tone: the replicas agree.
    let mut each = Vec::new();
    let agree = until(30, || {
        each = (0..REPLICAS).map(|n| read(n, max_momentary)).collect();
        let spread = each.iter().max().unwrap() - each.iter().min().unwrap();
        !each.contains(&null) && spread <= 5
    });
    assert!(agree, "highest momentary loudness {each:?} centi-LU");
}

/// A measurement paused through one replica (`/loudness/<id>/running`
/// false) holds on every replica: the integrated loudness does not move
/// while the output gets 6 dB louder, and moves on each once it runs
/// again, the replicas agreeing on it.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn a_paused_loudness_measurement_holds_on_every_replica_until_it_runs_again() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let (set, listeners) = Set::new("pause");
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let shape = faderz::shape::Shape::parse(&shape()).unwrap();
    // pgm: peak, true peak and RMS of two legs, then momentary,
    // short-term and integrated.
    let at = faderz::meters::Layout::of(&shape).offset("pgm").unwrap();
    let (momentary, integrated) = (at + 6, at + 8);
    let null = i16::MIN;
    let read = |n: usize, index: usize| peak(node(&nodes, n), 1, index);
    write(&nodes, 0, &[("/channels/ch1/fader", json!(-6))]);
    let mut quiet = Vec::new();
    for n in 0..REPLICAS {
        let measured = until(60, || {
            read(n, integrated) != null && read(n, momentary) != null
        });
        assert!(measured, "replica {n} measures: {}", states(&nodes));
        quiet.push(read(n, momentary));
    }
    // Paused through a replica that need not lead, then 6 dB louder.
    write(&nodes, 1, &[("/loudness/pgm/running", json!(false))]);
    write(&nodes, 0, &[("/channels/ch1/fader", json!(0))]);
    let mut held = Vec::new();
    for (n, &quiet) in quiet.iter().enumerate() {
        let louder = until(30, || {
            let now = read(n, momentary);
            now != null && now >= quiet + 550
        });
        assert!(louder, "replica {n} is 6 dB louder: {}", states(&nodes));
        held.push(read(n, integrated));
    }
    for _ in 0..25 {
        for (n, &held) in held.iter().enumerate() {
            assert_eq!(read(n, integrated), held, "replica {n} paused");
        }
    }
    write(&nodes, 2, &[("/loudness/pgm/running", json!(true))]);
    for (n, &held) in held.iter().enumerate() {
        let moved = until(60, || read(n, integrated) >= held + 100);
        assert!(moved, "replica {n} runs again: {}", states(&nodes));
    }
    let mut each = Vec::new();
    let agree = until(30, || {
        each = (0..REPLICAS).map(|n| read(n, integrated)).collect();
        let spread = each.iter().max().unwrap() - each.iter().min().unwrap();
        !each.contains(&null) && spread <= 5
    });
    assert!(agree, "integrated loudness {each:?} centi-LU");
}

/// Replica `n`'s loudness measurement of `id` as its `counters` message
/// carries it.
fn loudness(nodes: &[Option<Node>], n: usize, id: &str) -> Value {
    let audio = node(nodes, n).server.audio.clone().expect("an engine");
    let (counters, _) = audio.readings();
    let all = counters["loudness"].as_array().unwrap().clone();
    all.into_iter().find(|l| l["id"] == id).expect("measured")
}

/// Without a reset in the state no replica reports its measurement
/// restarted. A reset starts every replica's at its index, so none does
/// then; a replica restarted after it measures from its own start and
/// reports so, while the others do not. An input that
/// stops while it feeds the programme is taken down by the log on every
/// replica: each counts its slices as gaps, alike on those that lost
/// none, and keeps its integrated loudness.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn a_restarted_replica_reports_its_measurement_restarted_and_every_one_counts_gaps() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let (mut set, listeners) = Set::new("gaps");
    let mut nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    write(
        &nodes,
        0,
        &[
            ("/channels/ch1/fader", json!(0)),
            ("/channels/ch2/mute", json!(true)),
        ],
    );
    for n in 0..REPLICAS {
        let measures = until(30, || !loudness(&nodes, n, "pgm")["since"].is_null());
        assert!(measures, "replica {n} measures: {}", states(&nodes));
        let l = loudness(&nodes, n, "pgm");
        assert_eq!(
            l["restarted"], false,
            "no reset in the state, replica {n}: {l}"
        );
    }
    let api = node(&nodes, 1).server.api;
    let (status, body) =
        node(&nodes, 1)
            .runtime
            .block_on(post(api, "/loudness/reset", &json!({ "ids": ["pgm"] })));
    assert_eq!(status, 204, "{body}");
    std::thread::sleep(Duration::from_secs(3));
    for n in 0..REPLICAS {
        let started = until(30, || loudness(&nodes, n, "pgm")["restarted"] == false);
        assert!(
            started,
            "replica {n}: {}: {}",
            loudness(&nodes, n, "pgm"),
            states(&nodes)
        );
    }

    // A follower killed and started again after the reset.
    let leader = node(&nodes, 0).ops("/readyz").1["replica"]["leader"].clone();
    let again = (0..REPLICAS)
        .find(|&n| node(&nodes, n).ops("/readyz").1["replica"]["id"] != leader)
        .unwrap();
    nodes[again].take().unwrap().kill();
    nodes[again] = Some(set.start(again, None));
    steady(&nodes, again);
    let measures = until(30, || !loudness(&nodes, again, "pgm")["since"].is_null());
    assert!(
        measures,
        "the restarted replica measures: {}",
        states(&nodes)
    );
    for n in 0..REPLICAS {
        let l = loudness(&nodes, n, "pgm");
        assert_eq!(l["restarted"], n == again, "replica {n}: {l}");
    }

    // ch1 stops: every replica counts the programme's slices as gaps
    // while the log holds it down and its fader is open.
    let before: Vec<u64> = (0..REPLICAS)
        .map(|n| loudness(&nodes, n, "pgm")["gaps"].as_u64().unwrap())
        .collect();
    drop(set.sources.remove(0));
    for (n, before) in before.iter().enumerate() {
        let counted = until(30, || {
            loudness(&nodes, n, "pgm")["gaps"].as_u64().unwrap() > before + 10
        });
        assert!(
            counted,
            "replica {n} counts no gaps: {}: {}",
            loudness(&nodes, n, "pgm"),
            states(&nodes)
        );
    }
    // Closed, ch1 feeds the programme nothing: the counts hold.
    write(&nodes, 0, &[("/channels/ch1/fader", json!(-90))]);
    let mut last = Vec::new();
    let held = until(30, || {
        let now: Vec<Value> = (0..REPLICAS).map(|n| loudness(&nodes, n, "pgm")).collect();
        let same = now == last;
        last = now;
        std::thread::sleep(Duration::from_millis(1500));
        same
    });
    assert!(held, "the gap counts do not settle: {last:?}");
    let whole: Vec<&Value> = last.iter().filter(|l| l["lost"] == 0).collect();
    assert!(
        whole.windows(2).all(|w| w[0]["gaps"] == w[1]["gaps"]),
        "replicas that lost no slice count other gaps: {last:?}"
    );
    for n in 0..REPLICAS {
        let audio = node(&nodes, n).server.audio.clone().unwrap();
        let status = audio.engine().status();
        assert!(
            status.outputs[0].meters.integrated.is_some(),
            "replica {n} dropped its integrated loudness: {:?}",
            status.outputs[0].meters
        );
    }
    for node in nodes.into_iter().flatten() {
        node.kill();
    }
}

/// Every replica of a set with engines lists all three in its `replicas`
/// message, as clients show the set, healthy and able to commit; one
/// killed, the other two each list it down within a few report windows,
/// and themselves still able to commit with two of three.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_lists_the_set_and_a_killed_one_as_down() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let (set, listeners) = Set::new("members");
    let mut nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let names: Vec<String> = (0..REPLICAS).map(|n| format!("faderz-{n}")).collect();
    let ids = |v: &Value| -> Vec<String> {
        (v.as_array().unwrap().iter())
            .map(|r| r["id"].as_str().unwrap().to_owned())
            .collect()
    };
    for n in 0..REPLICAS {
        let mut last = Value::Null;
        let all = until(10, || {
            last = node(&nodes, n).server.app.replicas();
            last.as_array()
                .unwrap()
                .iter()
                .all(|r| r["healthy"] == true && r["commitable"] == true)
                && ids(&last) == names
        });
        assert!(all, "replica {n} lists {last}: {}", states(&nodes));
        let leaders = (last.as_array().unwrap().iter())
            .filter(|r| r["role"] == "leader")
            .count();
        assert_eq!(leaders, 1, "replica {n} lists {last}");
    }
    nodes[2].take().unwrap().kill();
    for n in 0..2 {
        let mut last = Value::Null;
        let down = until(20, || {
            last = node(&nodes, n).server.app.replicas();
            let listed = last.as_array().unwrap();
            ids(&last) == names
                && listed.iter().all(|r| {
                    let up = r["id"] != "faderz-2";
                    r["healthy"] == up && r["commitable"] == up
                })
        });
        assert!(down, "replica {n} lists {last}: {}", states(&nodes));
    }
}

/// Once the two survivors of a killed leader list it down, neither lists
/// it healthy or able to commit again, polled every millisecond or two
/// for five seconds. A regression guard: a survivor regaining contact in
/// that time holds no peer silent for one contact window, and a listing
/// that followed silence alone showed the killed leader up again for a
/// second. It fails only if a survivor regains contact during the run;
/// `a_stopped_peer_stays_down_when_contact_is_regained` in `src/app.rs`
/// is the deterministic proof.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn a_killed_leader_is_never_listed_up_again() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let (set, listeners) = Set::new("killed-leader");
    let mut nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let killed = leader(&nodes);
    let name = format!("faderz-{killed}");
    nodes[killed].take().unwrap().kill();
    let survivors: Vec<usize> = (0..REPLICAS).filter(|&n| n != killed).collect();
    // Whether survivor `n` lists the killed leader healthy or commitable,
    // and its listing.
    let listed_up = |n: usize| -> (bool, Value) {
        let listed = node(&nodes, n).server.app.replicas();
        let up = (listed.as_array().unwrap().iter())
            .any(|r| r["id"] == name.as_str() && (r["healthy"] == true || r["commitable"] == true));
        (up, listed)
    };
    for &n in &survivors {
        let mut last = Value::Null;
        let down = until(20, || {
            let (up, listed) = listed_up(n);
            last = listed;
            !up
        });
        assert!(down, "replica {n} lists {last}: {}", states(&nodes));
    }
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        for &n in &survivors {
            let (up, listed) = listed_up(n);
            assert!(
                !up,
                "replica {n} lists the killed leader {name} up again: {listed}: {}",
                states(&nodes)
            );
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The replica that leads the set, as the first running one names it.
fn leader(nodes: &[Option<Node>]) -> usize {
    let first = nodes.iter().flatten().next().expect("a running replica");
    let leader = first.ops("/readyz").1["replica"]["leader"].clone();
    (0..REPLICAS)
        .find(|&n| {
            (nodes[n].as_ref()).is_some_and(|node| node.ops("/readyz").1["replica"]["id"] == leader)
        })
        .expect("a leader")
}

/// Whether replica `node`'s engine holds input `slot` up, as the log has
/// it.
fn input_up(node: &Node, slot: usize) -> bool {
    let audio = node.server.audio.as_ref().unwrap();
    audio.engine().status().inputs[slot].up
}

/// An input goes down only once a majority of the set's replicas cannot
/// read it. The leader alone losing ch1 takes it down nowhere: the other
/// two keep playing it alike, and the leader, reading silence, falls out
/// of step and withholds. The two followers losing ch2 take it down on
/// every replica, the leader that still reads it included. Fails with the
/// leader appending its own engine's prune and readable reports in place
/// of the set's decision: ch1 goes down everywhere at once, and ch2,
/// which the leader's engine still reads, never does.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn an_input_goes_down_only_once_a_majority_loses_it() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let signals = [
        (new_id(), 0.5, 440),
        (new_id(), 0.25, 1000),
        (new_id(), 0.3, 220),
    ];
    let (mut set, listeners) = Set::local("liveness", &signals);
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let engines = (0..REPLICAS).map(|n| node(&nodes, n).engine()).collect();
    let (outputs, reader) = Outputs::read(set.domain.0.clone(), set.members.clone(), engines);
    // ch1 alone on the programme, heard on every replica.
    let opened = Outputs::now() + 1;
    write(&nodes, 0, &[("/channels/ch1/fader", json!(0))]);
    for n in 0..REPLICAS {
        let heard = until(30, || {
            (outputs.compare(n, n, opened).levels.last()).is_some_and(|&l| l > -3_000)
        });
        assert!(heard, "replica {n} does not play ch1: {}", states(&nodes));
    }

    let led = leader(&nodes);
    let others: Vec<usize> = (0..REPLICAS).filter(|&n| n != led).collect();
    set.locals[led].sources[0] = None;
    let from = Outputs::now() + 1;
    let withheld = until(30, || !committing(node(&nodes, led)));
    assert!(
        withheld,
        "the leader reading silence commits on: {}",
        states(&nodes)
    );
    // Two seconds of the followers' programme after the leader lost ch1:
    // alike, and ch1 in every window.
    let deadline = Instant::now() + Duration::from_secs(30);
    let c = loop {
        let c = outputs.compare(others[0], others[1], from);
        if c.compared >= 2_000 || Instant::now() >= deadline {
            break c;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(
        c.compared >= 2_000 && c.differing.is_empty(),
        "the followers {others:?} did not write alike: {c:?}: {}",
        states(&nodes)
    );
    assert!(
        !c.levels.is_empty() && c.levels.iter().all(|&l| l > -3_000),
        "the followers {others:?} lost ch1 with the leader: {c:?}"
    );
    for n in 0..REPLICAS {
        assert!(
            input_up(node(&nodes, n), 0),
            "replica {n} holds ch1 down, which only the leader {led} lost: {}",
            states(&nodes)
        );
    }

    // The leader reads ch1 again and comes back.
    let (id, amp, freq) = &signals[0];
    set.locals[led].sources[0] = Some(Source::sine(&set.locals[led].dir.0, id, *amp, *freq));
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }

    // Both followers lose ch2's input a.
    let led = leader(&nodes);
    let lost: Vec<usize> = (0..REPLICAS).filter(|&n| n != led).collect();
    for &n in &lost {
        set.locals[n].sources[1] = None;
    }
    for n in 0..REPLICAS {
        let down = until(30, || !input_up(node(&nodes, n), 1));
        assert!(
            down,
            "replica {n} holds ch2 up, which replicas {lost:?} lost: {}",
            states(&nodes)
        );
    }
    outputs.stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    for node in nodes.into_iter().flatten() {
        node.kill();
    }
}

/// Contact runs from each replica's start. The set forms with the first
/// replica alone and grows by two voters at once: with two of the three
/// running the first commits alone and the second stays a learner, and
/// once the third starts all three are voters and commit. Every replica
/// of the set then writes the same audio through a session of faders,
/// trims, mutes, routes, input switches and tallies closing and opening
/// an AFV stage, with a duck group keyed by one channel's fader lowering
/// the other. A follower killed meanwhile misses
/// commands, input switches among them; started again on its volume it
/// catches up, commits again and writes what the others write. The leader
/// killed, the other two elect another and go on writing alike; it comes
/// back the same way.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn replicas_write_equal_audio_and_a_restarted_one_catches_up() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::WARN)
        .try_init();
    let (set, listeners) = Set::new("audio");
    let mut listeners: Vec<Option<std::net::TcpListener>> =
        listeners.into_iter().map(Some).collect();
    let mut nodes: Vec<Option<Node>> = (0..REPLICAS).map(|_| None).collect();
    for n in 0..2 {
        nodes[n] = Some(set.start(n, listeners[n].take()));
    }
    let membership = |nodes: &[Option<Node>]| {
        let raft = node(nodes, 0)
            .server
            .app
            .replica
            .raft()
            .metrics()
            .borrow()
            .clone();
        let m = raft.membership_config.membership().clone();
        (m.voter_ids().count(), m.learner_ids().count())
    };
    // The set forms with the first replica alone, and grows by two
    // voters at once, never to an even count: with two of three running,
    // the first commits as a set of one and the second stays a learner.
    steady(&nodes, 0);
    let learner = until(30, || membership(&nodes) == (1, 1));
    assert!(
        learner,
        "the second replica is no learner: {}",
        states(&nodes)
    );
    // Contact runs on the learner too, which reports to be promoted, and
    // a learner is never ready; the first replica, alone a voter, is.
    let contact = until(10, || {
        node(&nodes, 1)
            .server
            .app
            .replica
            .contact_metrics()
            .is_some()
    });
    assert!(
        contact,
        "the learner's contact does not run: {}",
        states(&nodes)
    );
    for _ in 0..10 {
        assert_eq!(membership(&nodes), (1, 1), "{}", states(&nodes));
        assert_eq!(node(&nodes, 1).ops("/readyz").0, 503, "{}", states(&nodes));
        assert_eq!(node(&nodes, 0).ops("/readyz").0, 200, "{}", states(&nodes));
        std::thread::sleep(Duration::from_millis(100));
    }
    nodes[2] = Some(set.start(2, listeners[2].take()));
    let engines = (0..REPLICAS).map(|n| node(&nodes, n).engine()).collect();
    let (outputs, reader) = Outputs::read(set.domain.0.clone(), set.members.clone(), engines);
    let three = until(60, || membership(&nodes) == (REPLICAS, 0));
    assert!(
        three,
        "the set did not grow to three voters: {}",
        states(&nodes)
    );
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    // Each replica's status: committing, a leader or a follower, its
    // leader named by node id as it names itself.
    let mut leaders = std::collections::BTreeSet::new();
    let mut nodes_ids = std::collections::BTreeSet::new();
    for n in 0..REPLICAS {
        let node = node(&nodes, n);
        let (code, body) = node
            .runtime
            .block_on(get(node.server.api, "/api/v1/status"));
        assert_eq!(code, 200, "{body}");
        let status: Value = serde_json::from_str(&body).unwrap();
        let r = &status["replica"];
        assert_eq!(r["state"], "committing", "{status}");
        assert!(
            ["leader", "follower"].contains(&r["role"].as_str().unwrap()),
            "{status}"
        );
        nodes_ids.insert(r["node"].as_str().unwrap().to_owned());
        leaders.insert(r["leader"].as_str().unwrap().to_owned());
    }
    assert_eq!(leaders.len(), 1, "one leader: {leaders:?}");
    assert!(nodes_ids.is_superset(&leaders), "{nodes_ids:?} {leaders:?}");

    write(&nodes, 0, &ducking());
    write(&nodes, 0, &afv());
    let from = Outputs::now() + 1;
    // The largest envelope the duck group reached on a replica while in
    // auto, from three commands (120 ms, past the release) after it was
    // last latched on: keyed by ch1's fader alone.
    let latched = |i: usize| {
        (0..=i)
            .rev()
            .find(|k| k % 11 == 10)
            .is_some_and(|k| k % 22 == 10)
    };
    let mut keyed = 0.0f32;
    for i in 0..42 {
        step(&nodes, i, i);
        std::thread::sleep(Duration::from_millis(40));
        if (i.saturating_sub(3)..=i).any(latched) {
            continue;
        }
        let engine = node(&nodes, i % REPLICAS).server.audio.clone().unwrap();
        let status = engine.engine().status();
        keyed = (status.ducks.iter()).fold(keyed, |e, d| e.max(d.envelope));
    }
    assert!(
        keyed > 0.5,
        "ch1's fader never keyed the duck group: {keyed}"
    );
    std::thread::sleep(Duration::from_millis(500));
    agree(&nodes, &outputs, from, 500);

    // A follower is killed; the other two go on through input switches.
    let leader = node(&nodes, 0).ops("/readyz").1["replica"]["leader"].clone();
    let killed = (0..REPLICAS)
        .find(|&n| node(&nodes, n).ops("/readyz").1["replica"]["id"] != leader)
        .unwrap();
    let alive: Vec<usize> = (0..REPLICAS).filter(|&n| n != killed).collect();
    nodes[killed].take().unwrap().kill();
    let flow = set
        .domain
        .0
        .join(format!("{}.mxl-flow", set.members[killed]));
    let gone = until(10, || !flow.exists());
    assert!(gone, "the killed replica's engine still holds its flow");
    for i in 42..70 {
        step(&nodes, alive[i % 2], i);
        std::thread::sleep(Duration::from_millis(40));
    }
    nodes[killed] = Some(set.start(killed, None));
    outputs.restarted(killed, node(&nodes, killed).engine());
    // Back once it applied the log it missed and commits again.
    steady(&nodes, killed);
    let from = Outputs::now() + 1;
    for i in 70..98 {
        step(&nodes, i, i);
        std::thread::sleep(Duration::from_millis(40));
    }
    std::thread::sleep(Duration::from_millis(500));
    agree(&nodes, &outputs, from, 300);

    // The leader is killed; the other two elect another and go on.
    let leader = node(&nodes, 0).ops("/readyz").1["replica"]["leader"].clone();
    let killed = (0..REPLICAS)
        .find(|&n| node(&nodes, n).ops("/readyz").1["replica"]["id"] == leader)
        .expect("a leader");
    nodes[killed].take().unwrap().kill();
    let from = Outputs::now() + 1;
    for i in 98..126 {
        step(&nodes, i, i);
        std::thread::sleep(Duration::from_millis(40));
    }
    std::thread::sleep(Duration::from_millis(500));
    agree(&nodes, &outputs, from, 300);
    nodes[killed] = Some(set.start(killed, None));
    outputs.restarted(killed, node(&nodes, killed).engine());
    steady(&nodes, killed);
    let from = Outputs::now() + 1;
    for i in 126..154 {
        step(&nodes, i, i);
        std::thread::sleep(Duration::from_millis(40));
    }
    std::thread::sleep(Duration::from_millis(500));
    agree(&nodes, &outputs, from, 300);

    assert!(
        AFV_CLOSED.load(Ordering::Relaxed) > 0,
        "no tally closed ch2's AFV stage while ch2 was on the programme"
    );
    outputs.stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    for node in nodes.into_iter().flatten() {
        node.kill();
    }
}

/// Each running replica's state and contact, for a failure message.
fn states(nodes: &[Option<Node>]) -> String {
    let mut out = String::new();
    for (n, node) in nodes.iter().enumerate() {
        let Some(node) = node else {
            continue;
        };
        let replica = &node.server.app.replica;
        let raft = replica.raft().metrics().borrow().clone();
        let engine = node.server.audio.as_ref().unwrap().engine();
        let k = Outputs::now() + 40;
        out += &format!(
            "\nreplica {n}: outputs {:?} block {k}: {:?}",
            engine.status().outputs,
            engine.block_status(0, k)
        );
        out += &format!(
            "\nreplica {n}: {:?} {:?} {:?} applied {:?} status {:?}\n  {:?}",
            node.state(),
            raft.state,
            raft.membership_config.membership(),
            raft.last_applied,
            replica.status(),
            replica.contact_metrics(),
        );
    }
    out
}

/// The legs of the latest block of `flow` 80 ms behind libmxl's clock,
/// planar, once it reads.
fn legs_of(domain: &Path, flow: &str, channels: u32) -> Option<Vec<Vec<f32>>> {
    let generation = attach_wide(domain, flow, channels)?;
    let n = B as usize;
    let mut buf = vec![0.0f32; channels as usize * n];
    let input = generation.input(0).unwrap();
    let k = Outputs::now();
    let o = input.read(&mut SlotState::default(), k, &GroupWait::Skipped, &mut buf);
    (o == Outcome::Copy).then(|| buf.chunks(n).map(|leg| leg.to_vec()).collect())
}

/// Every replica of a set with a 5.1 channel on a 5.1 bus writes the 6-leg
/// output as it mixes it and the stereo output as BS.775 Lo/Ro of the
/// bus, the same on all three, and each follows a bus fader written to
/// the set.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_writes_the_fold_down_of_a_surround_bus() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "sur", "name": "Surround", "width": 6, "layout": "5.1", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 6, "layout": "5.1" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-51", "name": "PGM 5.1", "source": "pgm", "width": 6, "layout": "5.1" },
            { "id": "out-lr", "name": "PGM", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    // L R C LFE Ls Rs, each a distinct power of two.
    let legs = [0.5f32, 0.25, 0.125, 0.0625, 0.03125, 0.015625];
    let (set, listeners) = Set::with("fold", shape, &["out-51", "out-lr"], |domain| {
        let src = new_id();
        (
            vec![Source::start(domain, &src, legs.to_vec())],
            json!({ "sur": { "flow": src } }),
        )
    });
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let flows = |output: &str| -> Vec<String> {
        (set.outputs[output]["flows"].as_array().unwrap().iter())
            .map(|f| f.as_str().unwrap().to_owned())
            .collect()
    };
    let (wide, lr) = (flows("out-51"), flows("out-lr"));
    let h = std::f32::consts::FRAC_1_SQRT_2;
    let (lo, ro) = (
        legs[0] + h * legs[2] + h * legs[4],
        legs[1] + h * legs[2] + h * legs[5],
    );
    let near = |leg: &[f32], want: f32| leg.iter().all(|v| (v - want).abs() <= 1e-6);
    write(
        &nodes,
        0,
        &[
            ("/channels/sur/fader", json!(0)),
            ("/channels/sur/routes/pgm", json!(true)),
        ],
    );
    for (bus, g) in [(0.0, 1.0f32), (-6.0, 10f32.powf(-6.0 / 20.0))] {
        write(&nodes, 1, &[("/buses/pgm/fader", json!(bus))]);
        for n in 0..REPLICAS {
            let mut last = None;
            let read = until(20, || {
                let (Some(w), Some(s)) = (
                    legs_of(&set.domain.0, &wide[n], 6),
                    legs_of(&set.domain.0, &lr[n], 2),
                ) else {
                    return false;
                };
                last = Some((w.iter().map(|l| l[0]).collect::<Vec<_>>(), s[0][0], s[1][0]));
                w.iter().zip(legs).all(|(leg, want)| near(leg, want * g))
                    && near(&s[0], lo * g)
                    && near(&s[1], ro * g)
            });
            assert!(
                read,
                "replica {n} at bus fader {bus}: wanted {legs:?} * {g}, Lo {lo}, Ro {ro}; read {last:?}: {}",
                states(&nodes)
            );
        }
    }
}

/// A bus's limiter is replicated state: with it written on, every replica
/// holds the true peak of a tone driven over the ceiling at the ceiling,
/// and with it off passes the tone, the three writing the same bits.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_applies_a_bus_limiter_alike() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "st", "name": "Music", "width": 2, "layout": "stereo", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    let amp = 0.9f32;
    let (set, listeners) = Set::with("limiter", shape, &["out-pgm"], |domain| {
        let src = new_id();
        (
            vec![Source::off_crest(domain, &src, 2, amp)],
            json!({ "st": { "flow": src } }),
        )
    });
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let flows: Vec<String> = (set.outputs["out-pgm"]["flows"].as_array().unwrap().iter())
        .map(|f| f.as_str().unwrap().to_owned())
        .collect();
    let ceiling_db = -6.0f32;
    let ceiling = 10f32.powf(ceiling_db / 20.0);
    write(
        &nodes,
        0,
        &[
            ("/channels/st/fader", json!(0)),
            ("/channels/st/routes/pgm", json!(true)),
            ("/buses/pgm/limiter/ceiling", json!(ceiling_db)),
        ],
    );
    // Block `k` of every replica's output, both legs planar, once all read.
    let blocks = |k: u64| -> Option<Vec<Vec<f32>>> {
        (flows.iter())
            .map(|f| {
                let generation = attach(&set.domain.0, f)?;
                let mut buf = vec![0.0f32; 2 * B as usize];
                let input = generation.input(0).unwrap();
                let o = input.read(&mut SlotState::default(), k, &GroupWait::Skipped, &mut buf);
                (o == Outcome::Copy).then_some(buf)
            })
            .collect()
    };
    let bits = |b: &[f32]| b.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
    for enabled in [false, true, false] {
        write(&nodes, 1, &[("/buses/pgm/limiter/enabled", json!(enabled))]);
        let mut last = None;
        // The output is the tone scaled, so its true peak is its sample
        // peak times sqrt(2); a block holds every phase of it.
        let read = until(20, || {
            let Some(b) = blocks(Outputs::now()) else {
                return false;
            };
            let tp = b[0].iter().fold(0.0f32, |p, v| p.max(v.abs())) * std::f32::consts::SQRT_2;
            let alike = b.iter().all(|r| bits(r) == bits(&b[0]));
            last = Some((tp, alike));
            alike && limited(enabled, tp, amp, ceiling)
        });
        assert!(
            read,
            "limiter enabled {enabled}: tone {amp}, ceiling {ceiling}, read (true peak, alike) {last:?}: {}",
            states(&nodes)
        );
    }
}

/// A bus's and a mix-minus output's EQ and dynamics are replicated
/// state: through writes sent to each replica in turn, each moves the
/// level of the outputs carrying that element alone, and every replica
/// writes the same bits to each. A replica killed and started again on
/// its volume, its strips rebuilt with no filter history, writes its
/// peers' bits again.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_applies_a_bus_strip_alike() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "st", "name": "Music", "width": 2, "layout": "stereo", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [],
        "mixMinus": [{ "id": "mm1", "name": "N-1", "bus": "pgm", "width": 2, "layout": "stereo" }],
        "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM", "source": "pgm", "width": 2, "layout": "stereo" },
            { "id": "out-mm", "name": "N-1", "source": "mm1", "width": 2, "layout": "stereo" },
        ],
    });
    // A quarter-rate sine, 12 kHz at 48 kHz: every sample is 0.25 in
    // magnitude.
    let amp = 0.25 * std::f32::consts::SQRT_2;
    let (set, listeners) = Set::with("busstrip", shape, &["out-pgm", "out-mm"], |domain| {
        let src = new_id();
        (
            vec![Source::off_crest(domain, &src, 2, amp)],
            json!({ "st": { "flow": src } }),
        )
    });
    let mut nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let flows = |output: &str| -> Vec<String> {
        (set.outputs[output]["flows"].as_array().unwrap().iter())
            .map(|f| f.as_str().unwrap().to_owned())
            .collect()
    };
    let (pgm, mm) = (flows("out-pgm"), flows("out-mm"));
    write(&nodes, 0, &[("/channels/st/fader", json!(0))]);
    // Block `k` of every replica's member flow of an output, both legs
    // planar, once all read.
    let blocks = |flows: &[String], k: u64| -> Option<Vec<Vec<f32>>> {
        (flows.iter())
            .map(|f| {
                let generation = attach(&set.domain.0, f)?;
                let mut buf = vec![0.0f32; 2 * B as usize];
                let input = generation.input(0).unwrap();
                let o = input.read(&mut SlotState::default(), k, &GroupWait::Skipped, &mut buf);
                (o == Outcome::Copy).then_some(buf)
            })
            .collect()
    };
    let bits = |b: &[f32]| b.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
    let peak = |b: &[f32]| b.iter().fold(0.0f32, |p, v| p.max(v.abs()));
    // Until every replica writes the same bits to both outputs and their
    // sample peaks are `want`, within `tol`.
    let alike = |nodes: &[Option<Node>], want: (f32, f32), tol: f32, what: &str| {
        let mut last = None;
        let read = until(20, || {
            let k = Outputs::now();
            let (Some(p), Some(m)) = (blocks(&pgm, k), blocks(&mm, k)) else {
                return false;
            };
            let same = |b: &[Vec<f32>]| b.iter().all(|r| bits(r) == bits(&b[0]));
            let peaks = (peak(&p[0]), peak(&m[0]));
            last = Some((peaks, same(&p), same(&m)));
            same(&p)
                && same(&m)
                && (peaks.0 - want.0).abs() <= tol
                && (peaks.1 - want.1).abs() <= tol
        });
        assert!(
            read,
            "{what}: wanted peaks {want:?}, read ((pgm, mm), pgm alike, mm alike) {last:?}: {}",
            states(nodes)
        );
    };
    let s = 0.25f32;
    alike(&nodes, (s, s), 1e-4, "processing off");
    // A bell has no phase shift at its centre: the samples scale by its
    // gain.
    let bell = |e: &str, band: usize, db: i32| -> Vec<(String, Value)> {
        vec![
            (format!("/{e}/eq/enabled"), json!(true)),
            (format!("/{e}/eq/bands/{band}/type"), json!("peak")),
            (format!("/{e}/eq/bands/{band}/freq"), json!(12_000)),
            (format!("/{e}/eq/bands/{band}/gain"), json!(db)),
            (format!("/{e}/eq/bands/{band}/q"), json!(1)),
        ]
    };
    let send = |nodes: &[Option<Node>], n: usize, changes: Vec<(String, Value)>| {
        let changes: Vec<(&str, Value)> = (changes.iter())
            .map(|(p, v)| (p.as_str(), v.clone()))
            .collect();
        write(nodes, n, &changes);
    };
    let db = |d: f32| 10f32.powf(d / 20.0);
    send(&nodes, 0, bell("buses/pgm", 1, 6));
    alike(&nodes, (s * db(6.0), s), 1e-3, "a +6 dB bus bell");
    send(&nodes, 1, bell("mixMinus/mm1", 2, -6));
    alike(
        &nodes,
        (s * db(6.0), s * db(-6.0)),
        1e-3,
        "a -6 dB mix-minus bell",
    );
    // A compressor far over its threshold takes the bus down by more
    // than 20 dB.
    send(
        &nodes,
        2,
        vec![
            ("/buses/pgm/comp/enabled".into(), json!(true)),
            ("/buses/pgm/comp/threshold".into(), json!(-40)),
            ("/buses/pgm/comp/ratio".into(), json!(20)),
            ("/buses/pgm/comp/attack".into(), json!(0.1)),
            ("/buses/pgm/comp/release".into(), json!(50)),
        ],
    );
    let squeezed = until(20, || {
        blocks(&pgm, Outputs::now()).is_some_and(|p| peak(&p[0]) < s * db(-20.0))
    });
    assert!(squeezed, "the bus compressor: {}", states(&nodes));
    // Settled, every replica writes the same bits again.
    let settled = |nodes: &[Option<Node>], what: &str| {
        let mut last = None;
        let read = until(30, || {
            let k = Outputs::now();
            let (Some(p), Some(m)) = (blocks(&pgm, k), blocks(&mm, k)) else {
                return false;
            };
            let same = |b: &[Vec<f32>]| b.iter().all(|r| bits(r) == bits(&b[0]));
            last = Some((peak(&p[0]), peak(&m[0]), same(&p), same(&m)));
            same(&p) && same(&m) && (peak(&m[0]) - s * db(-6.0)).abs() <= 1e-3
        });
        assert!(
            read,
            "{what}: read (pgm, mm, pgm alike, mm alike) {last:?}: {}",
            states(nodes)
        );
    };
    settled(&nodes, "the bus compressor");
    let leader = node(&nodes, 0).ops("/readyz").1["replica"]["leader"].clone();
    let killed = (0..REPLICAS)
        .find(|&n| node(&nodes, n).ops("/readyz").1["replica"]["id"] != leader)
        .unwrap();
    nodes[killed].take().unwrap().kill();
    nodes[killed] = Some(set.start(killed, None));
    steady(&nodes, killed);
    settled(&nodes, "after a replica restarted");
}

/// A compressor's mix is replicated state: a bus compressor far over its
/// threshold, its mix written to each replica in turn, and a mix-minus
/// output's at half, and every block all replicas commit whole is the
/// same bits on each, through each mix ramp and settled, at the level of the input
/// and the compressed signal mixed, `|x| (1 - m + m g)`: a quarter-rate
/// sine is `|x|` = 0.25 at every sample, so the compressor's gain `g`,
/// makeup included, is the static curve's.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_mixes_a_compressor_alike() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "st", "name": "Music", "width": 2, "layout": "stereo", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [],
        "mixMinus": [{ "id": "mm1", "name": "N-1", "bus": "pgm", "width": 2, "layout": "stereo" }],
        "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM", "source": "pgm", "width": 2, "layout": "stereo" },
            { "id": "out-mm", "name": "N-1", "source": "mm1", "width": 2, "layout": "stereo" },
        ],
    });
    let amp = 0.25 * std::f32::consts::SQRT_2;
    let (set, listeners) = Set::with("compmix", shape, &["out-pgm", "out-mm"], |domain| {
        let src = new_id();
        (
            vec![Source::off_crest(domain, &src, 2, amp)],
            json!({ "st": { "flow": src } }),
        )
    });
    let nodes = run(&set, listeners);
    let flows = |output: &str| -> Vec<String> {
        (set.outputs[output]["flows"].as_array().unwrap().iter())
            .map(|f| f.as_str().unwrap().to_owned())
            .collect()
    };
    let engines =
        || -> Vec<Weak<Audio>> { (0..REPLICAS).map(|n| node(&nodes, n).engine()).collect() };
    let read = |output: &str| Outputs::read(set.domain.0.clone(), flows(output), engines());
    let outputs = [read("out-pgm"), read("out-mm")];
    // The sample peak of replica 0's newest committed block of output
    // `o`: every sample of the quarter-rate sine has the same magnitude,
    // under any gain the compressor holds, so it is the block's RMS.
    let newest = |o: usize| -> Option<f32> {
        let blocks = outputs[o].0.blocks.lock().unwrap();
        let (_, &(_, energy)) = blocks[0].last_key_value()?;
        Some((energy / f64::from(2 * B as u32)).sqrt() as f32)
    };
    // Every block from `from` on that every pair of replicas committed
    // whole is the same bits on both outputs, at least 100 of them, and
    // each output's newest block reads `want` within `tol`. Each check
    // reads what the outputs' readers collected, so it ends in time
    // however far behind the clock the host runs.
    let alike = |from: u64, want: (f32, f32), tol: f32, what: &str| {
        let mut last = None;
        let read = until(20, || {
            let mut compared = usize::MAX;
            for (outputs, _) in &outputs {
                for a in 0..REPLICAS {
                    for b in a + 1..REPLICAS {
                        let c = outputs.compare(a, b, from);
                        assert!(
                            c.differing.is_empty(),
                            "{what}: replicas {a} and {b}: {c:?}"
                        );
                        compared = compared.min(c.compared);
                    }
                }
            }
            let levels = (newest(0), newest(1));
            last = Some((levels, compared));
            let near = |l: Option<f32>, w: f32| l.is_some_and(|l| (l - w).abs() <= tol);
            compared >= 100 && near(levels.0, want.0) && near(levels.1, want.1)
        });
        assert!(
            read,
            "{what}: wanted peaks {want:?}, read ((pgm, mm), blocks compared) {last:?}: {}",
            states(&nodes)
        );
    };
    let x = 0.25f32;
    write(&nodes, 0, &[("/channels/st/fader", json!(0))]);
    alike(Outputs::now(), (x, x), 1e-4, "compressors off");
    // 27.96 dB over -40 dBFS at 20:1 and 12 dB of makeup.
    let g = 10f32.powf(((20.0 * x.log10() + 40.0) * (1.0 / 20.0 - 1.0) + 12.0) / 20.0);
    let mixed = |m: f32| x * (1.0 - m + m * g);
    let comp = |e: &str| -> Vec<(String, Value)> {
        vec![
            (format!("/{e}/comp/enabled"), json!(true)),
            (format!("/{e}/comp/threshold"), json!(-40)),
            (format!("/{e}/comp/ratio"), json!(20)),
            (format!("/{e}/comp/attack"), json!(0.1)),
            (format!("/{e}/comp/release"), json!(50)),
            (format!("/{e}/comp/makeup"), json!(12)),
        ]
    };
    let send = |n: usize, changes: Vec<(String, Value)>| {
        let changes: Vec<(&str, Value)> = (changes.iter())
            .map(|(p, v)| (p.as_str(), v.clone()))
            .collect();
        write(&nodes, n, &changes);
    };
    let from = Outputs::now();
    send(0, comp("buses/pgm"));
    alike(
        from,
        (mixed(1.0), x),
        1e-4,
        "the bus compressor at full mix",
    );
    let mut mm = comp("mixMinus/mm1");
    mm.push(("/mixMinus/mm1/comp/mix".into(), json!(50)));
    let from = Outputs::now();
    send(1, mm);
    alike(
        from,
        (mixed(1.0), mixed(0.5)),
        1e-4,
        "the mix-minus compressor at half mix",
    );
    for (i, mix) in [50, 0, 25, 100].into_iter().enumerate() {
        let from = Outputs::now();
        send(
            i % REPLICAS,
            vec![("/buses/pgm/comp/mix".into(), json!(mix))],
        );
        let m = mix as f32 / 100.0;
        alike(
            from,
            (mixed(m), mixed(0.5)),
            1e-4,
            &format!("the bus compressor at {mix} %"),
        );
    }
    for (outputs, reader) in outputs {
        outputs.stop.store(true, Ordering::Relaxed);
        reader.join().unwrap();
    }
}

/// A tone channel's generator is replicated state: through level,
/// frequency and ident writes sent to each replica in turn, every replica
/// writes the same bits, and each write moves the programme's level.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_plays_a_tone_channel_alike() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "tn", "name": "Tone", "width": 2, "layout": "stereo", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    let inputs = json!({ "tn": { "tone": { "frequency": 1000, "level": -12 } } });
    let (set, listeners) = Set::with("tone", shape, &["out-pgm"], |_| (Vec::new(), inputs));
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let engines = (0..REPLICAS).map(|n| node(&nodes, n).engine()).collect();
    let (outputs, reader) = Outputs::read(set.domain.0.clone(), set.members.clone(), engines);
    let from = Outputs::now() + 1;
    write(
        &nodes,
        0,
        &[
            ("/buses/pgm/fader", json!(0)),
            ("/channels/tn/fader", json!(0)),
            ("/channels/tn/routes/pgm", json!(true)),
        ],
    );
    let writes = [
        ("/channels/tn/tone/level", json!(-6)),
        ("/channels/tn/tone/frequency", json!(440)),
        ("/channels/tn/tone/ident", json!(true)),
        ("/channels/tn/tone/level", json!(-20.5)),
        ("/channels/tn/tone/ident", json!(false)),
        ("/channels/tn/tone/frequency", json!(1500)),
    ];
    for (i, (path, value)) in writes.into_iter().enumerate() {
        // Long enough for every replica to play each setting a while.
        std::thread::sleep(Duration::from_millis(400));
        write(&nodes, i % REPLICAS, &[(path, value)]);
    }
    std::thread::sleep(Duration::from_millis(500));
    for a in 0..REPLICAS {
        for b in a + 1..REPLICAS {
            let deadline = Instant::now() + Duration::from_secs(30);
            let c = loop {
                let c = outputs.compare(a, b, from);
                if c.compared >= 2_500 || Instant::now() >= deadline {
                    break c;
                }
                std::thread::sleep(Duration::from_millis(200));
            };
            assert!(
                c.compared >= 2_500 && c.differing.is_empty(),
                "replicas {a} and {b}: {c:?}: {}",
                states(&nodes)
            );
            // Silence before the fader opens, then the tone at three
            // levels, half of it while a leg is cut.
            assert!(c.levels.len() >= 5, "the writes moved nothing: {c:?}");
            assert!(
                c.levels.last().is_some_and(|&l| l > -3_000),
                "no tone: {c:?}"
            );
        }
    }
    outputs.stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    for node in nodes.into_iter().flatten() {
        node.kill();
    }
}

/// The line-up tone is replicated state: through `/tone` writes, a fader
/// move and a monitor source sent to each replica in turn, the
/// programme, mix-minus, 5.1 clean feed and monitor outputs of every
/// replica carry the same bits, with the ident of the stereo and the 5.1
/// generators and the monitor on a target, and the tone is heard at its
/// level on the programme, the mix-minus and the monitor playing the
/// programme.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_plays_the_line_up_tone_alike() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "ch", "name": "Pres", "width": 1, "layout": "mono", "altInput": false },
        ],
        "buses": [
            { "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" },
            { "id": "s51", "name": "Clean 5.1", "kind": "cleanFeed", "width": 6, "layout": "5.1" },
        ],
        "auxes": [], "vcas": [],
        "monitorOutputs": [{ "id": "mon", "name": "Monitor", "width": 2, "layout": "stereo" }],
        "mixMinus": [{ "id": "mm1", "name": "N-1", "bus": "pgm", "width": 2, "layout": "stereo" }],
        "outputs": [
            { "id": "out-pgm", "name": "PGM", "source": "pgm", "width": 2, "layout": "stereo" },
            { "id": "out-mm", "name": "N-1", "source": "mm1", "width": 2, "layout": "stereo" },
            { "id": "out-51", "name": "Clean 5.1", "source": "s51", "width": 6, "layout": "5.1" },
            { "id": "out-mon", "name": "Mon", "source": "mon", "width": 2, "layout": "stereo" },
        ],
    });
    let outputs = ["out-pgm", "out-mm", "out-51", "out-mon"];
    let (set, listeners) = Set::with("line-up", shape, &outputs, |domain| {
        let src = new_id();
        let sources = vec![Source::sine(domain, &src, 0.5, 440)];
        (sources, json!({ "ch": { "flow": src } }))
    });
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let engines =
        || -> Vec<Weak<Audio>> { (0..REPLICAS).map(|n| node(&nodes, n).engine()).collect() };
    let flows = |output: &str| -> Vec<String> {
        (set.outputs[output]["flows"].as_array().unwrap().iter())
            .map(|f| f.as_str().unwrap().to_owned())
            .collect()
    };
    let read = |output: &str, legs: u32| {
        Outputs::read_wide(set.domain.0.clone(), flows(output), engines(), legs)
    };
    let read = [
        ("programme", read("out-pgm", 2)),
        ("mix-minus", read("out-mm", 2)),
        ("5.1 clean feed", read("out-51", 6)),
        ("monitor", read("out-mon", 2)),
    ];
    let from = Outputs::now() + 1;
    write(
        &nodes,
        0,
        &[
            ("/channels/ch/fader", json!(0)),
            ("/channels/ch/routes/pgm", json!(true)),
            ("/channels/ch/routes/s51", json!(true)),
            ("/buses/s51/fader", json!(0)),
            ("/monitor/level", json!(0)),
            ("/monitor/source", json!("pgm")),
        ],
    );
    let level = -12.0;
    let writes = [
        ("/tone/targets", json!(["pgm", "mm1", "s51"])),
        ("/tone/on", json!(true)),
        ("/tone/level", json!(level)),
        ("/tone/ident", json!(true)),
        ("/buses/pgm/fader", json!(-10)),
        ("/tone/ident", json!(false)),
        ("/monitor/source", json!("s51")),
        ("/tone/targets", json!(["pgm"])),
        ("/tone/on", json!(false)),
    ];
    for (i, (path, value)) in writes.into_iter().enumerate() {
        // Long enough for every replica to play each setting a while,
        // the 5.1 ident's cycle of 1.75 s across two of them.
        std::thread::sleep(Duration::from_millis(400));
        write(&nodes, i % REPLICAS, &[(path, value)]);
    }
    std::thread::sleep(Duration::from_millis(500));
    // A window of the tone on both legs: its energy is the window's
    // samples times the square of the sample peak, two legs of half that.
    let peak = 10f64.powf(level / 20.0);
    let tone = ((WINDOW * B) as f64 * peak * peak).log10() * 1000.0;
    for (what, (outputs, _)) in &read {
        for a in 0..REPLICAS {
            for b in a + 1..REPLICAS {
                let deadline = Instant::now() + Duration::from_secs(30);
                let c = loop {
                    let c = outputs.compare(a, b, from);
                    if c.compared >= 2_500 || Instant::now() >= deadline {
                        break c;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                };
                assert!(
                    c.compared >= 2_500 && c.differing.is_empty(),
                    "{what}: replicas {a} and {b}: {c:?}: {}",
                    states(&nodes)
                );
                assert!(
                    c.levels.len() >= 4,
                    "{what}: the writes moved nothing: {c:?}"
                );
                // The monitor at 0 dB on the programme: its tone.
                if *what != "5.1 clean feed" {
                    assert!(
                        (c.levels.iter()).any(|&l| (l as f64 - tone).abs() <= 2.0),
                        "{what}: no tone at {level} dBFS ({tone:.0}): {c:?}"
                    );
                }
            }
        }
    }
    for (_, (outputs, _)) in &read {
        outputs.stop.store(true, Ordering::Relaxed);
    }
    for (_, (_, reader)) in read {
        reader.join().unwrap();
    }
    for node in nodes.into_iter().flatten() {
        node.kill();
    }
}

/// A channel's delay is replicated state: every replica plays a pulse on
/// the input exactly that many samples late, and at 0 not late at all,
/// the three writing the same bits. Only a pulse every replica committed
/// whole is judged: on a starved host a replica withholds blocks, which
/// leaves its flow an older lap's samples there.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_delays_a_channel_alike() {
    use std::sync::atomic::AtomicU64;
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let rate: u64 = 48000;
    let shape = json!({
        "sampleRate": rate,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "ch", "name": "Pres", "width": 1, "layout": "mono", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    let pulse = Arc::new([AtomicU64::new(u64::MAX), AtomicU64::new(u64::MAX)]);
    let at = pulse.clone();
    let (set, listeners) = Set::with("delay", shape, &["out-pgm"], |domain| {
        // The pulses are read back from the outputs' history.
        std::fs::write(
            domain.join("options.json"),
            r#"{"urn:x-mxl:option:history_duration/v1.0": 4000000000}"#,
        )
        .unwrap();
        let src = new_id();
        let source = Source::signal(domain, &src, 1, move |_, idx| {
            let on = (at[0].load(Ordering::Relaxed)..at[1].load(Ordering::Relaxed)).contains(&idx);
            if on { 0.5 } else { 0.0 }
        });
        (
            vec![source],
            json!({ "ch": { "flow": src, "maxDelayMs": 20 } }),
        )
    });
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let flows: Vec<String> = (set.outputs["out-pgm"]["flows"].as_array().unwrap().iter())
        .map(|f| f.as_str().unwrap().to_owned())
        .collect();
    let engines: Vec<Weak<Audio>> = (0..REPLICAS).map(|n| node(&nodes, n).engine()).collect();
    let (outputs, reader) = Outputs::read(set.domain.0.clone(), flows.clone(), engines);
    write(
        &nodes,
        0,
        &[
            ("/buses/pgm/fader", json!(0)),
            ("/channels/ch/fader", json!(0)),
            ("/channels/ch/routes/pgm", json!(true)),
        ],
    );
    // The left leg of samples [from, to) of every replica's output, once
    // all are written.
    let spans = |from: u64, to: u64| -> Option<Vec<Vec<f32>>> {
        (flows.iter())
            .map(|f| {
                let generation = attach(&set.domain.0, f)?;
                let input = generation.input(0).unwrap();
                let mut buf = vec![0.0f32; 2 * B as usize];
                let mut left = Vec::new();
                for k in from / B..=to / B {
                    let o = input.read(&mut SlotState::default(), k, &GroupWait::Skipped, &mut buf);
                    if o != Outcome::Copy {
                        return None;
                    }
                    left.extend_from_slice(&buf[..B as usize]);
                }
                let skip = (from % B) as usize;
                Some(left[skip..skip + (to - from) as usize].to_vec())
            })
            .collect()
    };
    let line = rate / 50;
    let late = samplez_dsp::LIMITER_DELAY as u64;
    // Whether every replica committed every block of [from, to) whole: a
    // block a replica withheld is never written, and its flow holds an
    // older lap's samples there, which compare as other bits. The reader
    // records a block once it is final, a few blocks after it is written.
    let committed = |from: u64, to: u64| {
        until(2, || {
            let blocks = outputs.blocks.lock().unwrap();
            (from / B..to.div_ceil(B)).all(|k| blocks.iter().all(|b| b.contains_key(&k)))
        })
    };
    // 0, a delay off the block grid, the full line, and 0 again.
    for (n, delay) in [0, rate / 100 + 7, line, 0].into_iter().enumerate() {
        write(
            &nodes,
            n % REPLICAS,
            &[("/channels/ch/delay", json!(delay))],
        );
        // A pulse of 100 ms from 0.5 s on, off the block grid: the delay
        // has applied on every replica and its crossfade ended long before.
        // A pulse whose window a replica did not commit whole, which its
        // engine's block statuses show, is played again, four times at
        // most.
        let mut attempts = 0;
        let (start, end, from, read) = loop {
            attempts += 1;
            let start = (Outputs::now() + 80) * B + rate / 2 + 7;
            let end = start + rate / 10;
            pulse[1].store(end, Ordering::Relaxed);
            pulse[0].store(start, Ordering::Relaxed);
            let (from, to) = (start - rate / 10, end + line + late + rate / 10);
            let mut read = None;
            let written = until(20, || {
                read = spans(from, to);
                read.is_some() && Outputs::now() * B > to
            });
            pulse[0].store(u64::MAX, Ordering::Relaxed);
            assert!(
                written,
                "delay {delay}: [{from}, {to}) never written: {}",
                states(&nodes)
            );
            if committed(from, to) {
                break (start, end, from, read.unwrap());
            }
            // What each replica's engine counted, so a replay leaves
            // evidence of whether a divergence was resynced away.
            let counts: Vec<String> = (0..REPLICAS)
                .map(|n| {
                    let m = node(&nodes, n).server.app.replica.contact_metrics();
                    let divergences = m.as_ref().and_then(|m| m.replica).map(|r| r.divergences);
                    let handovers = m.map(|m| m.resync.handovers);
                    format!(
                        "replica {n}: divergences {divergences:?}, resync hand-overs {handovers:?}"
                    )
                })
                .collect();
            eprintln!(
                "delay {delay}: [{from}, {to}) not committed whole on every replica, again; {}",
                counts.join("; ")
            );
            assert!(
                attempts < 4,
                "delay {delay}: no pulse of four committed whole on every replica: {}",
                states(&nodes)
            );
        };
        let bits = |b: &[f32]| b.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        assert!(
            read.iter().all(|r| bits(r) == bits(&read[0])),
            "delay {delay}: the replicas write other bits"
        );
        let heard: Vec<u64> = (read[0].iter().enumerate())
            .filter(|(_, v)| v.abs() > 0.1)
            .map(|(i, _)| from + i as u64)
            .collect();
        let (first, last) = (heard.first().copied(), heard.last().copied());
        assert_eq!(
            (first, last, heard.len() as u64),
            (
                Some(start + late + delay),
                Some(end - 1 + late + delay),
                end - start
            ),
            "delay {delay}: the pulse [{start}, {end}) is heard from {first:?} to {last:?}"
        );
    }
    outputs.stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
}

/// A direct out's input tap is replicated state: every replica's direct
/// out at the input tap carries the channel's input after its delay and
/// before its strip, and at preFader after it ([`direct::check`]), the
/// three writing the same bits.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_takes_a_direct_out_at_the_input_tap_alike() {
    use std::sync::atomic::AtomicU64;
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let rate = direct::RATE;
    let pulse = Arc::new([AtomicU64::new(u64::MAX), AtomicU64::new(u64::MAX)]);
    let at = pulse.clone();
    let (set, listeners) = Set::with(
        "direct-input",
        direct::shape(),
        &direct::OUTPUTS,
        |domain| {
            // The pulses are read back from the outputs' history.
            std::fs::write(
                domain.join("options.json"),
                r#"{"urn:x-mxl:option:history_duration/v1.0": 4000000000}"#,
            )
            .unwrap();
            let src = new_id();
            let source = Source::signal(domain, &src, 1, move |_, idx| {
                let on =
                    (at[0].load(Ordering::Relaxed)..at[1].load(Ordering::Relaxed)).contains(&idx);
                if on { direct::PULSE } else { 0.0 }
            });
            (vec![source], direct::inputs(&src))
        },
    );
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    // Per output, each replica's member flow.
    let flows: Vec<Vec<String>> = (direct::OUTPUTS.iter())
        .map(|o| {
            (set.outputs[*o]["flows"].as_array().unwrap().iter())
                .map(|f| f.as_str().unwrap().to_owned())
                .collect()
        })
        .collect();
    write(&nodes, 1, &direct::changes());
    // Samples [from, to) of every replica's member flow of each output,
    // once all are written.
    let spans = |from: u64, to: u64| -> Option<Vec<Vec<Vec<f32>>>> {
        (flows.iter())
            .map(|members| {
                (members.iter())
                    .map(|f| {
                        let generation = attach_wide(&set.domain.0, f, 1)?;
                        let input = generation.input(0).unwrap();
                        let mut buf = vec![0.0f32; B as usize];
                        let mut legs = Vec::new();
                        for k in from / B..=to / B {
                            let o = input.read(
                                &mut SlotState::default(),
                                k,
                                &GroupWait::Skipped,
                                &mut buf,
                            );
                            if o != Outcome::Copy {
                                return None;
                            }
                            legs.extend_from_slice(&buf);
                        }
                        let skip = (from % B) as usize;
                        Some(legs[skip..skip + (to - from) as usize].to_vec())
                    })
                    .collect()
            })
            .collect()
    };
    // A pulse of 100 ms from 0.5 s on, off the block grid: the changes
    // have applied on every replica and the delay's crossfade ended long
    // before.
    let start = (Outputs::now() + 80) * B + rate / 2 + 7;
    let end = start + rate / 10;
    pulse[1].store(end, Ordering::Relaxed);
    pulse[0].store(start, Ordering::Relaxed);
    let (from, to) = (start - rate / 10, end + direct::DELAY + rate / 10);
    let mut read = None;
    let written = until(20, || {
        read = spans(from, to);
        read.is_some()
    });
    pulse[0].store(u64::MAX, Ordering::Relaxed);
    assert!(written, "[{from}, {to}) never written: {}", states(&nodes));
    let read = read.unwrap();
    let bits = |b: &[f32]| b.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
    for (output, members) in direct::OUTPUTS.iter().zip(&read) {
        assert!(
            members.iter().all(|r| bits(r) == bits(&members[0])),
            "{output}: the replicas write other bits"
        );
    }
    direct::check(&read[0][0], &read[1][0], from, start, end);
}

/// A bus's delay is replicated state, on a delay line of each output
/// carrying the bus: every replica plays a pulse exactly that many
/// samples late, and at 0 not late at all, the three writing the same
/// bits. A follower killed and started again takes the stored delay from
/// the state it loads, with no write, and writes its peers' bits again.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_delays_a_bus_alike() {
    use std::sync::atomic::AtomicU64;
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let rate: u64 = 48000;
    let shape = json!({
        "sampleRate": rate,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "ch", "name": "Pres", "width": 1, "layout": "mono", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    let pulse = Arc::new([AtomicU64::new(u64::MAX), AtomicU64::new(u64::MAX)]);
    let at = pulse.clone();
    let (mut set, listeners) = Set::with("busdelay", shape, &["out-pgm"], |domain| {
        // The pulses are read back from the outputs' history.
        std::fs::write(
            domain.join("options.json"),
            r#"{"urn:x-mxl:option:history_duration/v1.0": 4000000000}"#,
        )
        .unwrap();
        let src = new_id();
        let source = Source::signal(domain, &src, 1, move |_, idx| {
            let on = (at[0].load(Ordering::Relaxed)..at[1].load(Ordering::Relaxed)).contains(&idx);
            if on { 0.5 } else { 0.0 }
        });
        (vec![source], json!({ "ch": { "flow": src } }))
    });
    set.outputs["out-pgm"]["maxDelayMs"] = json!(20);
    let mut nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let flows: Vec<String> = (set.outputs["out-pgm"]["flows"].as_array().unwrap().iter())
        .map(|f| f.as_str().unwrap().to_owned())
        .collect();
    write(
        &nodes,
        0,
        &[
            ("/buses/pgm/fader", json!(0)),
            ("/channels/ch/fader", json!(0)),
            ("/channels/ch/routes/pgm", json!(true)),
        ],
    );
    // The left leg of samples [from, to) of every replica's output, once
    // all are written.
    let spans = |from: u64, to: u64| -> Option<Vec<Vec<f32>>> {
        (flows.iter())
            .map(|f| {
                let generation = attach(&set.domain.0, f)?;
                let input = generation.input(0).unwrap();
                let mut buf = vec![0.0f32; 2 * B as usize];
                let mut left = Vec::new();
                for k in from / B..=to / B {
                    let o = input.read(&mut SlotState::default(), k, &GroupWait::Skipped, &mut buf);
                    if o != Outcome::Copy {
                        return None;
                    }
                    left.extend_from_slice(&buf[..B as usize]);
                }
                let skip = (from % B) as usize;
                Some(left[skip..skip + (to - from) as usize].to_vec())
            })
            .collect()
    };
    let line = rate / 50;
    let late = samplez_dsp::LIMITER_DELAY as u64;
    // A pulse heard `delay` samples late on every replica, alike, after
    // the delay is written to replica `to` if one is given.
    let round = |nodes: &[Option<Node>], writer: Option<usize>, delay: u64| {
        if let Some(n) = writer {
            write(nodes, n, &[("/buses/pgm/delay", json!(delay))]);
        }
        // A pulse of 100 ms from 0.5 s on, off the block grid: the delay
        // has applied on every replica and its crossfade ended long before.
        let start = (Outputs::now() + 80) * B + rate / 2 + 7;
        let end = start + rate / 10;
        pulse[1].store(end, Ordering::Relaxed);
        pulse[0].store(start, Ordering::Relaxed);
        let (from, to) = (start - rate / 10, end + line + late + rate / 10);
        let mut read = None;
        let written = until(20, || {
            read = spans(from, to);
            read.is_some()
        });
        pulse[0].store(u64::MAX, Ordering::Relaxed);
        assert!(
            written,
            "delay {delay}: [{from}, {to}) never written: {}",
            states(nodes)
        );
        let read = read.unwrap();
        let bits = |b: &[f32]| b.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        assert!(
            read.iter().all(|r| bits(r) == bits(&read[0])),
            "delay {delay}: the replicas write other bits"
        );
        let heard: Vec<u64> = (read[0].iter().enumerate())
            .filter(|(_, v)| v.abs() > 0.1)
            .map(|(i, _)| from + i as u64)
            .collect();
        let (first, last) = (heard.first().copied(), heard.last().copied());
        assert_eq!(
            (first, last, heard.len() as u64),
            (
                Some(start + late + delay),
                Some(end - 1 + late + delay),
                end - start
            ),
            "delay {delay}: the pulse [{start}, {end}) is heard from {first:?} to {last:?}"
        );
    };
    // 0, a delay off the block grid, the full line, and 0 again, each
    // written to another replica.
    for (n, delay) in [0, rate / 100 + 7, line, 0].into_iter().enumerate() {
        round(&nodes, Some(n % REPLICAS), delay);
    }
    let held = rate / 100 + 7;
    round(&nodes, Some(1), held);
    let leader = node(&nodes, 0).ops("/readyz").1["replica"]["leader"].clone();
    let killed = (0..REPLICAS)
        .find(|&n| node(&nodes, n).ops("/readyz").1["replica"]["id"] != leader)
        .unwrap();
    nodes[killed].take().unwrap().kill();
    nodes[killed] = Some(set.start(killed, None));
    steady(&nodes, killed);
    round(&nodes, None, held);
    // A write to the restarted follower moves every replica again.
    round(&nodes, Some(killed), line);
}

/// A stereo channel's image and balance are replicated state: every
/// replica writes the legs it feeds both, or swapped, and the opposite
/// leg lowered by its pan.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_applies_a_stereo_channels_image_and_balance() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "st", "name": "Music", "width": 2, "layout": "stereo", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM out", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    let legs = [0.5f32, 0.25];
    let (set, listeners) = Set::with("image", shape, &["out-pgm"], |domain| {
        let src = new_id();
        (
            vec![Source::start(domain, &src, legs.to_vec())],
            json!({ "st": { "flow": src } }),
        )
    });
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let near = |leg: &[f32], want: f32| leg.iter().all(|v| (v - want).abs() <= 1e-6);
    write(
        &nodes,
        0,
        &[
            ("/channels/st/fader", json!(0)),
            ("/channels/st/routes/pgm", json!(true)),
        ],
    );
    // The image, the pan and the legs every replica writes.
    let steps: [(&str, f64, [f32; 2]); 5] = [
        ("normal", 0.0, [0.5, 0.25]),
        ("swap", 0.0, [0.25, 0.5]),
        ("leftToBoth", 0.0, [0.5, 0.5]),
        ("normal", -1.0, [0.5, 0.0]),
        ("normal", 0.5, [0.25, 0.25]),
    ];
    for (image, pan, want) in steps {
        write(
            &nodes,
            1,
            &[
                ("/channels/st/image", json!(image)),
                ("/channels/st/pan/lr", json!(pan)),
            ],
        );
        for n in 0..REPLICAS {
            let mut last = None;
            let read = until(20, || {
                let Some(out) = legs_of(&set.domain.0, &set.members[n], 2) else {
                    return false;
                };
                last = Some((out[0][0], out[1][0]));
                near(&out[0], want[0]) && near(&out[1], want[1])
            });
            assert!(
                read,
                "replica {n} with image {image}, pan {pan}: wanted {want:?}, read {last:?}: {}",
                states(&nodes)
            );
        }
    }
}

/// A mono channel's surround pan and LFE send are replicated state:
/// every replica writes the legs of the same place in the 5.1 field.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_places_a_mono_channel_in_the_surround_field() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "m", "name": "Mic", "width": 1, "layout": "mono", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 6, "layout": "5.1" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-51", "name": "PGM 5.1", "source": "pgm", "width": 6, "layout": "5.1" },
        ],
    });
    let (set, listeners) = Set::with("surpan", shape, &["out-51"], |domain| {
        let src = new_id();
        (
            vec![Source::start(domain, &src, vec![0.5])],
            json!({ "m": { "flow": src } }),
        )
    });
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let h = std::f32::consts::FRAC_1_SQRT_2;
    let near = |leg: &[f32], want: f32| leg.iter().all(|v| (v - want).abs() <= 1e-6);
    write(
        &nodes,
        0,
        &[
            ("/channels/m/fader", json!(0)),
            ("/channels/m/routes/pgm", json!(true)),
        ],
    );
    // fr, lr and the legs L R C LFE Ls Rs every replica writes.
    // A new mono channel is the L/R pair; no spread puts it in C.
    write(&nodes, 0, &[("/channels/m/pan/spread", json!(0))]);
    // The LFE send is a gain of its own, -90 for none.
    let lfe = 0.5 * 10f32.powf(-6.0 / 20.0);
    let steps: [(f64, f64, f64, [f32; 6]); 5] = [
        (-1.0, 0.0, -90.0, [0.0, 0.0, 0.5, 0.0, 0.0, 0.0]),
        (-1.0, -1.0, -90.0, [0.5, 0.0, 0.0, 0.0, 0.0, 0.0]),
        (1.0, 0.0, -90.0, [0.0, 0.0, 0.0, 0.0, 0.5 * h, 0.5 * h]),
        (0.0, 0.0, -90.0, [0.0, 0.0, 0.5 * h, 0.0, 0.25, 0.25]),
        (-1.0, 0.0, -6.0, [0.0, 0.0, 0.5, lfe, 0.0, 0.0]),
    ];
    for (fr, lr, send, want) in steps {
        write(
            &nodes,
            1,
            &[
                ("/channels/m/pan/frontRear", json!(fr)),
                ("/channels/m/pan/lr", json!(lr)),
                ("/channels/m/pan/lfeSend", json!(send)),
            ],
        );
        for n in 0..REPLICAS {
            let mut last = None;
            let read = until(20, || {
                let Some(out) = legs_of(&set.domain.0, &set.members[n], 6) else {
                    return false;
                };
                last = Some(out.iter().map(|l| l[0]).collect::<Vec<_>>());
                out.iter().zip(want).all(|(leg, w)| near(leg, w))
            });
            assert!(
                read,
                "replica {n} at fr {fr}, lr {lr}, LFE send {send}: wanted {want:?}, read {last:?}: {}",
                states(&nodes)
            );
        }
    }
}

/// Each replica reports its own engine: `/status` lists every channel's
/// input in shape order, attached to its flow and copying blocks, and
/// every output enabled and realised, and the WebSocket's `counters`
/// message, sent under that replica's id, carries the same inputs and
/// the engine's counters. A channel reading a flow nobody writes is not
/// attached on any of them.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_reports_its_engine_and_counters() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "live", "name": "Live", "width": 1, "layout": "mono", "altInput": false },
            { "id": "dark", "name": "Dark", "width": 1, "layout": "mono", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    let (dark, live) = (new_id(), new_id());
    let (set, listeners) = Set::with("counters", shape, &["out-pgm"], |domain| {
        (
            vec![Source::start(domain, &live, vec![0.5])],
            json!({ "live": { "flow": live }, "dark": { "flow": dark } }),
        )
    });
    let nodes = run(&set, listeners);
    for n in 0..REPLICAS {
        let node = node(&nodes, n);
        // /status: copying blocks, read twice so the count moves.
        let status = |node: &Node| -> Value {
            let (code, body) = node
                .runtime
                .block_on(get(node.server.api, "/api/v1/status"));
            assert_eq!(code, 200, "replica {n}: {body}");
            serde_json::from_str(&body).unwrap()
        };
        let first = status(node);
        // The replica's name, which the counters carry as their sender.
        let id = first["replica"]["id"].clone();
        let mut copied = None;
        let moved = until(10, || {
            let now = status(node);
            copied = Some(now["engine"]["inputs"][0]["copiedBlocks"].clone());
            now["engine"]["inputs"][0]["copiedBlocks"].as_u64()
                > first["engine"]["inputs"][0]["copiedBlocks"].as_u64()
        });
        assert!(
            moved,
            "replica {n}: live copies no blocks: {first} then {copied:?}"
        );
        let inputs = first["engine"]["inputs"].as_array().unwrap();
        let read: Vec<(&str, &str, &str)> = (inputs.iter())
            .map(|i| {
                (
                    i["channel"].as_str().unwrap(),
                    i["state"].as_str().unwrap(),
                    i["flowId"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(read[0], ("live", "attached", live.as_str()), "replica {n}");
        assert_eq!(read[1].0, "dark", "replica {n}");
        assert_ne!(
            read[1].1, "attached",
            "replica {n}: dark reads a flow nobody writes"
        );
        let outputs = first["engine"]["outputs"].as_array().unwrap();
        assert_eq!(outputs.len(), 1, "replica {n}: {outputs:?}");
        assert_eq!(
            (
                &outputs[0]["output"],
                &outputs[0]["enabled"],
                &outputs[0]["realised"]
            ),
            (&json!("out-pgm"), &json!(true), &json!(true)),
            "replica {n}"
        );
        // The WebSocket's counters, under this replica's id.
        let session = format!("session-counters-{n}-0123456789abcdef");
        let url = format!("ws://{}/api/v1/ws?session={session}", node.server.api);
        let counters = node.runtime.block_on(async {
            let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            let hello =
                json!({ "type": "hello", "session": session, "kind": "ui", "mode": "primary" });
            ws.send(Message::text(hello.to_string())).await.unwrap();
            loop {
                let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
                    .await
                    .unwrap_or_else(|_| panic!("replica {n}: a counters message within 5 s"))
                    .expect("open until a counters message")
                    .unwrap();
                let Message::Text(t) = m else { continue };
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "ping" {
                    let pong = json!({ "type": "pong", "t": v["t"] });
                    ws.send(Message::text(pong.to_string())).await.unwrap();
                } else if v["type"] == "counters" {
                    break v;
                }
            }
        });
        assert_eq!(counters["replica"]["id"], id, "replica {n}: {counters}");
        let ws_inputs: Vec<(&str, &str)> = (counters["inputs"].as_array().unwrap().iter())
            .map(|i| (i["channel"].as_str().unwrap(), i["state"].as_str().unwrap()))
            .collect();
        assert_eq!(
            ws_inputs[0],
            ("live", "attached"),
            "replica {n}: {counters}"
        );
        assert_eq!(ws_inputs[1].0, "dark", "replica {n}: {counters}");
        assert_ne!(ws_inputs[1].1, "attached", "replica {n}: {counters}");
        let values = counters["values"].as_object().unwrap();
        for name in [
            "deadline_miss_total",
            "input_late_blocks_total",
            "resends_total",
        ] {
            assert!(values[name].is_u64(), "replica {n}: {name} in {values:?}");
        }
    }
}

/// A replica that joins late replays the whole log from its first entry
/// onto the initial state of the shape, as its peers' states began: the
/// entries wrote a mono channel's left-right pan on a 5.1 bus and nothing
/// of the rest of its pan, and every replica writes the same legs, the
/// L/R pair the pan was before the field.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn a_replica_replaying_the_whole_log_writes_what_its_peers_write() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "m", "name": "Mic", "width": 1, "layout": "mono", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 6, "layout": "5.1" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-51", "name": "PGM 5.1", "source": "pgm", "width": 6, "layout": "5.1" },
        ],
    });
    let (set, listeners) = Set::with("replay", shape, &["out-51"], |domain| {
        let src = new_id();
        (
            vec![Source::start(domain, &src, vec![0.5])],
            json!({ "m": { "flow": src } }),
        )
    });
    let mut listeners: Vec<Option<std::net::TcpListener>> =
        listeners.into_iter().map(Some).collect();
    let mut nodes: Vec<Option<Node>> = (0..REPLICAS).map(|_| None).collect();
    // The set forms on the first replica, the second a learner it grows
    // by once a third has joined.
    for n in 0..2 {
        nodes[n] = Some(set.start(n, listeners[n].take()));
    }
    steady(&nodes, 0);
    // Entries that wrote the left-right position alone.
    write(
        &nodes,
        0,
        &[
            ("/channels/m/fader", json!(0)),
            ("/channels/m/routes/pgm", json!(true)),
            ("/channels/m/pan/lr", json!(0.3)),
        ],
    );
    nodes[2] = Some(set.start(2, listeners[2].take()));
    let voters = |nodes: &[Option<Node>]| {
        let raft = node(nodes, 0)
            .server
            .app
            .replica
            .raft()
            .metrics()
            .borrow()
            .clone();
        raft.membership_config.membership().voter_ids().count()
    };
    let grown = until(60, || voters(&nodes) == REPLICAS);
    assert!(grown, "the set did not grow to three: {}", states(&nodes));
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let theta = 1.3 * std::f32::consts::FRAC_PI_4;
    let want = [theta.cos(), theta.sin(), 0.0, 0.0, 0.0, 0.0].map(|g| g * 0.5);
    for n in 0..REPLICAS {
        let mut last = None;
        let read = until(30, || {
            let Some(out) = legs_of(&set.domain.0, &set.members[n], 6) else {
                return false;
            };
            last = Some(out.iter().map(|l| l[0]).collect::<Vec<_>>());
            out.iter()
                .zip(want)
                .all(|(leg, w)| leg.iter().all(|v| (v - w).abs() <= 1e-6))
        });
        assert!(
            read,
            "replica {n}: wanted {want:?}, read {last:?}: {}",
            states(&nodes)
        );
    }
}

/// Posts a tally of `source` through the running replica `first` names,
/// or the next one, while the set answers otherwise than applied, as
/// [`write`] does.
fn post_tally(nodes: &[Option<Node>], first: usize, source: &str, state: &str) {
    let body = json!({ "source": source, "state": state });
    let running: Vec<&Node> = (0..REPLICAS)
        .map(|n| (first + n) % REPLICAS)
        .filter_map(|n| nodes[n].as_ref())
        .collect();
    let mut answers = Vec::new();
    for attempt in 0..30 {
        let node = running[attempt % running.len()];
        let (status, answer) = node
            .runtime
            .block_on(post(node.server.api, "/afv/tally", &body));
        if status == 200 {
            return;
        }
        answers.push(answer);
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{body} not applied: {answers:?}{}", states(nodes));
}

/// Direct outs, mix-minus exclusions, bus, aux and mix-minus masters,
/// aux sends, VCAs and the AFV stage a tally drives are replicated
/// state: through every step of [`routing::steps`], written to one
/// replica after another, every replica writes the legs the step gives
/// to its member flow of each output.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_routes_alike() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let ids: Vec<&str> = routing::OUTPUTS.iter().map(|(id, _)| *id).collect();
    let (set, listeners) = Set::with("routing", routing::shape(), &ids, |domain| {
        let (ch1, ch2) = (new_id(), new_id());
        (
            vec![
                Source::start(domain, &ch1, vec![routing::CH1]),
                Source::start(domain, &ch2, vec![routing::CH2]),
            ],
            json!({ "ch1": { "flow": ch1 }, "ch2": { "flow": ch2 } }),
        )
    });
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    // Each output's member flows, by replica.
    let flows: Vec<Vec<String>> = (ids.iter())
        .map(|id| {
            (set.outputs[id]["flows"].as_array().unwrap().iter())
                .map(|f| f.as_str().unwrap().to_owned())
                .collect()
        })
        .collect();
    let near = |leg: &[f32], want: f32| leg.iter().all(|v| (v - want).abs() <= 1e-6);
    for (i, step) in routing::steps().iter().enumerate() {
        match &step.change {
            routing::Change::Patch(changes) => write(&nodes, i, changes),
            routing::Change::Tally(source, state) => post_tally(&nodes, i, source, state),
        }
        std::thread::sleep(routing::SETTLE);
        for n in 0..REPLICAS {
            let mut last = Vec::new();
            // Twice in a row, so a block written while a ramp was still
            // moving does not pass a step.
            let mut held = 0;
            let read = until(20, || {
                last.clear();
                let mut all = true;
                let outputs = (flows.iter()).zip(routing::OUTPUTS);
                for ((flow, (_, width)), want) in outputs.zip(step.legs.each()) {
                    let Some(legs) = legs_of(&set.domain.0, &flow[n], width) else {
                        all = false;
                        continue;
                    };
                    all &= legs.iter().zip(want).all(|(leg, w)| near(leg, *w));
                    last.push(legs.iter().map(|leg| leg[0]).collect::<Vec<_>>());
                }
                held = if all { held + 1 } else { 0 };
                held == 2
            });
            assert!(
                read,
                "replica {n}, {}: wanted {:?}, read {last:?}: {}",
                step.what,
                step.legs,
                states(&nodes)
            );
        }
    }
}

/// An interrupt of the mix-minus output is one replicated command: every
/// replica's member flow of it carries the talkback channel alone, at
/// its level (ch1 is 6 dB above ch2) before its closed fader, in place of the mix, alike on all
/// of them, and the mix again once released.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn an_interrupt_changes_every_replicas_mix_minus_alike() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let (set, listeners) = Set::new("talk");
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let engines = (0..REPLICAS).map(|n| node(&nodes, n).engine()).collect();
    let (outputs, reader) = Outputs::read(set.domain.0.clone(), set.mm_members.clone(), engines);
    // The mix is ch2 alone: ch1's fader stays closed.
    write(
        &nodes,
        0,
        &[
            ("/channels/ch2/fader", json!(0)),
            ("/mixMinus/mm1/interrupt/source", json!("ch1")),
        ],
    );
    // The level every replica's output holds, alike, once the engine's
    // ramp after the last write is over.
    let settled = |what: &str| -> i64 {
        std::thread::sleep(Duration::from_millis(1500));
        let from = Outputs::now();
        let mut level = None;
        let alike = until(30, || {
            std::thread::sleep(Duration::from_millis(500));
            let each: Vec<BTreeSet<i64>> = (0..REPLICAS)
                .map(|n| levels(&outputs.blocks.lock().unwrap()[n], from))
                .collect();
            let one = each[0].len() == 1 && each.iter().all(|l| *l == each[0]);
            level = each[0].first().copied();
            one
        });
        assert!(
            alike,
            "{what}: no one level on every replica: {}",
            states(&nodes)
        );
        level.unwrap()
    };
    let mix = settled("the mix");
    assert!(mix > i64::MIN, "the mix is silent");
    write(
        &nodes,
        1,
        &[("/mixMinus/mm1/interrupt/active", json!(true))],
    );
    let talk = settled("the interrupt");
    assert!(
        talk > mix + 500,
        "the talkback ({talk}) is not 6 dB above the mix ({mix})"
    );
    write(
        &nodes,
        2,
        &[("/mixMinus/mm1/interrupt/active", json!(false))],
    );
    assert_eq!(settled("the release"), mix);
    outputs.stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
}

/// GET `route` on `api` over a plain socket; `None` when it does not
/// answer within 5 s.
fn get_within(api: std::net::SocketAddr, route: &str) -> Option<u16> {
    use std::io::{Read, Write};
    let mut tcp = std::net::TcpStream::connect(api).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let request = format!("GET {route} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    tcp.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    tcp.read_to_string(&mut answer).ok()?;
    answer.get(9..12)?.parse().ok()
}

/// The routes that read the replica beside its state keep answering on
/// every replica while the set commits writes and each replica's contact
/// loop runs: one that took samplez's contact lock under the log store's
/// lock deadlocked against that loop, which takes them the other way
/// round, and hung the replica for good. Afterwards every replica's
/// `/metrics` carries samplez's counts of that loop and of its reports to
/// each peer, above zero.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_answers_its_state_routes_while_the_set_commits() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let (set, listeners) = Set::new("routes");
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    let until = Instant::now() + Duration::from_secs(10);
    let readers: Vec<_> = (0..REPLICAS)
        .map(|n| {
            let api = node(&nodes, n).server.api;
            std::thread::spawn(move || {
                let mut answered = 0;
                while Instant::now() < until {
                    for route in ["/api/v1/state", "/api/v1/replicas", "/api/v1/status"] {
                        let status = get_within(api, route);
                        assert_eq!(status, Some(200), "{route} on replica {n}");
                        answered += 1;
                    }
                }
                answered
            })
        })
        .collect();
    let mut i = 0;
    // Ends with a reader that failed: a write to a hung replica would not.
    while Instant::now() < until && readers.iter().all(|r| !r.is_finished()) {
        write(
            &nodes,
            i,
            &[("/channels/ch1/fader", json!(-((i % 40) as i64)))],
        );
        i += 1;
    }
    for reader in readers {
        assert!(reader.join().expect("a route hung or failed") > 0);
    }
    // samplez's counts of the contact loop and of the reports to each peer
    // reach every replica's /metrics, and count the reports the set sent.
    let total = |metrics: &str, series: &str| -> f64 {
        (metrics.lines())
            .filter(|l| l.starts_with(series) && !l.starts_with('#'))
            .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
            .sum()
    };
    for n in 0..REPLICAS {
        let node = node(&nodes, n);
        let (status, metrics) = node.runtime.block_on(get(node.server.ops, "/metrics"));
        assert_eq!(status, 200, "/metrics on replica {n}");
        for series in [
            "samplez_replica_contact_ticks_total",
            "samplez_replica_contact_cpu_seconds_total",
            "samplez_replica_peer_reports_sent_total",
            "samplez_replica_peer_report_bytes_total",
            "samplez_replica_peer_report_encode_cpu_seconds_total",
            "samplez_replica_peer_reports_answered_total",
            "samplez_replica_peer_report_round_trip_seconds_total",
        ] {
            let v = total(&metrics, series);
            assert!(v > 0.0, "replica {n}: {series} is {v}");
        }
    }
}

/// Starts every replica of `set` and waits until each commits.
fn run(set: &Set, listeners: Vec<std::net::TcpListener>) -> Vec<Option<Node>> {
    let nodes: Vec<Option<Node>> = (listeners.into_iter().enumerate())
        .map(|(n, l)| Some(set.start(n, Some(l))))
        .collect();
    for n in 0..REPLICAS {
        steady(&nodes, n);
    }
    nodes
}

/// Waits until every replica's member flow of the output whose member
/// flows are `flows` reads `want` on each leg, within the rounding of an
/// f32 gain or `tol`.
fn every_replica_writes(
    set: &Set,
    nodes: &[Option<Node>],
    flows: &[String],
    want: &[f32],
    tol: f32,
    what: &str,
) {
    for (n, flow) in flows.iter().enumerate() {
        let mut last = None;
        let read = until(20, || {
            let Some(out) = legs_of(&set.domain.0, flow, want.len() as u32) else {
                return false;
            };
            last = Some(out.iter().map(|leg| leg[0]).collect::<Vec<_>>());
            (out.iter().zip(want)).all(|(leg, w)| leg.iter().all(|v| (v - w).abs() <= tol))
        });
        assert!(
            read,
            "replica {n}, {what}: wanted {want:?}, read {last:?}: {}",
            states(nodes)
        );
    }
}

/// The monitor is replicated state: through every step of
/// [`monitor::steps`], written to one replica after another, every
/// replica's monitor output plays the legs the step gives.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_plays_the_monitor_alike() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let (set, listeners) = Set::with("monitor", monitor::shape(), &["out-mon"], |domain| {
        let (st, sur) = (new_id(), new_id());
        (
            vec![
                Source::start(domain, &st, monitor::ST.to_vec()),
                Source::start(domain, &sur, monitor::SUR.to_vec()),
            ],
            json!({ "st": { "flow": st }, "sur": { "flow": sur } }),
        )
    });
    let nodes = run(&set, listeners);
    // Each step changes what the monitor plays: the block that reads it
    // is after the change.
    for (i, step) in monitor::steps().iter().enumerate() {
        write(&nodes, i, &step.changes);
        every_replica_writes(&set, &nodes, &set.members, &step.legs, 1e-6, step.what);
    }
}

/// Each replica of a set runs each stage of a channel's strip as the
/// replicated state sets it, on constant inputs, one channel at a time
/// hard left: the high-pass takes out a constant, a low shelf lifts it
/// by its gain, the compressor reduces it after the shelf and not before
/// it, the gate closes it by its range and the compressor by its ratio,
/// and a stereo channel's leg trim lowers one leg and its polarity
/// inverts the other.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_runs_each_strip_stage() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let mono =
        |id: &str| json!({ "id": id, "name": id, "width": 1, "layout": "mono", "altInput": false });
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            mono("hpf"), mono("eq"), mono("gate"), mono("comp"),
            { "id": "st", "name": "Music", "width": 2, "layout": "stereo", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM out", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    let (set, listeners) = Set::with("strip", shape, &["out-pgm"], |domain| {
        let ids: Vec<String> = (0..5).map(|_| new_id()).collect();
        let values = [
            vec![0.5],
            vec![0.05],
            vec![0.01],
            vec![0.5],
            vec![0.5, 0.25],
        ];
        let sources = (ids.iter().zip(values))
            .map(|(id, v)| Source::start(domain, id, v))
            .collect();
        let inputs = json!({
            "hpf": { "flow": ids[0] },
            "eq": { "flow": ids[1] },
            "gate": { "flow": ids[2] },
            "comp": { "flow": ids[3] },
            "st": { "flow": ids[4] },
        });
        (sources, inputs)
    });
    let nodes = run(&set, listeners);
    let g = |db: f32| 10f32.powf(db / 20.0);
    // A hard-knee compressor's output for a constant `x` above its
    // threshold `t` at `ratio`.
    let compressed = |x: f32, t: f32, ratio: f32| {
        let over = 20.0 * x.log10() - t;
        x * g(over * (1.0 / ratio - 1.0))
    };
    let lifted = 0.05 * g(12.0);
    // What each step writes, the legs every replica then writes and their
    // tolerance.
    type Step = (&'static str, Vec<(&'static str, Value)>, [f32; 2], f32);
    let steps: Vec<Step> = vec![
        (
            "a constant, high-pass off",
            vec![
                ("/channels/hpf/fader", json!(0)),
                ("/channels/hpf/pan/lr", json!(-1)),
                ("/channels/st/routes/pgm", json!(false)),
            ],
            [0.5, 0.0],
            1e-6,
        ),
        (
            "a constant under a high-pass",
            vec![("/channels/hpf/hpf/enabled", json!(true))],
            [0.0, 0.0],
            1e-4,
        ),
        (
            "a constant, EQ off",
            vec![
                ("/channels/hpf/fader", json!(-90)),
                ("/channels/eq/fader", json!(0)),
                ("/channels/eq/pan/lr", json!(-1)),
            ],
            [0.05, 0.0],
            1e-6,
        ),
        // A shelf's gain at 0 Hz is its whole gain.
        (
            "a constant under a +12 dB low shelf",
            vec![
                ("/channels/eq/eq/enabled", json!(true)),
                ("/channels/eq/eq/bands/0/gain", json!(12)),
            ],
            [lifted, 0.0],
            1e-4,
        ),
        (
            "the compressor after the shelf",
            vec![
                ("/channels/eq/comp/enabled", json!(true)),
                ("/channels/eq/comp/threshold", json!(-20)),
                ("/channels/eq/comp/ratio", json!(20)),
                ("/channels/eq/comp/attack", json!(1)),
                ("/channels/eq/comp/release", json!(50)),
            ],
            [compressed(lifted, -20.0, 20.0), 0.0],
            1e-4,
        ),
        // Before the shelf the constant stays under the threshold.
        (
            "the compressor before the shelf",
            vec![("/channels/eq/dynamicsBeforeEq", json!(true))],
            [lifted, 0.0],
            1e-4,
        ),
        (
            "-40 dBFS, gate off",
            vec![
                ("/channels/eq/fader", json!(-90)),
                ("/channels/gate/fader", json!(0)),
                ("/channels/gate/pan/lr", json!(-1)),
            ],
            [0.01, 0.0],
            1e-6,
        ),
        (
            "-40 dBFS under a -30 dBFS gate, 20 dB range",
            vec![
                ("/channels/gate/gate/enabled", json!(true)),
                ("/channels/gate/gate/threshold", json!(-30)),
                ("/channels/gate/gate/range", json!(20)),
                ("/channels/gate/gate/attack", json!(1)),
                ("/channels/gate/gate/release", json!(50)),
            ],
            [0.001, 0.0],
            1e-6,
        ),
        (
            "-6 dBFS, compressor off",
            vec![
                ("/channels/gate/fader", json!(-90)),
                ("/channels/comp/fader", json!(0)),
                ("/channels/comp/pan/lr", json!(-1)),
            ],
            [0.5, 0.0],
            1e-6,
        ),
        (
            "-6 dBFS into 4:1 from -20 dBFS",
            vec![
                ("/channels/comp/comp/enabled", json!(true)),
                ("/channels/comp/comp/threshold", json!(-20)),
                ("/channels/comp/comp/ratio", json!(4)),
                ("/channels/comp/comp/attack", json!(1)),
                ("/channels/comp/comp/release", json!(50)),
            ],
            [compressed(0.5, -20.0, 4.0), 0.0],
            1e-4,
        ),
        (
            "a stereo channel as it is",
            vec![
                ("/channels/comp/fader", json!(-90)),
                ("/channels/st/routes/pgm", json!(true)),
                ("/channels/st/fader", json!(0)),
            ],
            [0.5, 0.25],
            1e-6,
        ),
        (
            "its right leg trimmed",
            vec![("/channels/st/legTrim/1", json!(-6))],
            [0.5, 0.25 * g(-6.0)],
            1e-6,
        ),
        (
            "its left leg inverted",
            vec![("/channels/st/polarity/0", json!(true))],
            [-0.5, 0.25 * g(-6.0)],
            1e-6,
        ),
    ];
    for (i, (what, changes, want, tol)) in steps.iter().enumerate() {
        write(&nodes, i, changes);
        every_replica_writes(&set, &nodes, &set.members, want, *tol, what);
    }
}

/// A scene stored through one replica and recalled through others
/// brings the stored mix back on every replica, and a fader made
/// recall-safe keeps its value on every one.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn a_scene_recall_brings_every_replicas_mix_back() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "ch1", "name": "Pres 1", "width": 1, "layout": "mono", "altInput": false },
            { "id": "ch2", "name": "Pres 2", "width": 1, "layout": "mono", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM out", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    let (a, b) = (0.5f32, 0.125f32);
    let (set, listeners) = Set::with("scene", shape, &["out-pgm"], |domain| {
        let (ch1, ch2) = (new_id(), new_id());
        (
            vec![
                Source::start(domain, &ch1, vec![a]),
                Source::start(domain, &ch2, vec![b]),
            ],
            json!({ "ch1": { "flow": ch1 }, "ch2": { "flow": ch2 } }),
        )
    });
    let nodes = run(&set, listeners);
    let low = 10f32.powf(-20.0 / 20.0);
    let faders = |db: i32| {
        [
            ("/channels/ch1/fader", json!(db)),
            ("/channels/ch2/fader", json!(db)),
        ]
    };
    // ch1 hard left, ch2 hard right.
    write(
        &nodes,
        0,
        &[
            ("/channels/ch1/pan/lr", json!(-1)),
            ("/channels/ch2/pan/lr", json!(1)),
        ],
    );
    write(&nodes, 1, &faders(0));
    every_replica_writes(&set, &nodes, &set.members, &[a, b], 1e-6, "the mix stored");
    // One command id for every attempt: a retry is the same command.
    let id = faderz::app::uuid().unwrap();
    let stored = post_any(
        &nodes,
        2,
        "/scenes",
        &json!({ "commandId": id, "name": "Show" }),
    );
    let scene: Value = serde_json::from_str(&stored).unwrap();
    let path = format!("/scenes/{}/recall", scene["scene"]["id"].as_str().unwrap());
    let recall = |first: usize| {
        let body = json!({ "commandId": faderz::app::uuid().unwrap(), "crossfadeMs": 0 });
        post_any(&nodes, first, &path, &body);
    };
    write(&nodes, 0, &faders(-20));
    every_replica_writes(
        &set,
        &nodes,
        &set.members,
        &[a * low, b * low],
        1e-6,
        "faders down",
    );
    recall(1);
    every_replica_writes(
        &set,
        &nodes,
        &set.members,
        &[a, b],
        1e-6,
        "the mix recalled",
    );
    write(&nodes, 2, &faders(-20));
    write(&nodes, 0, &[("/recallSafe/ch2", json!(["fader"]))]);
    every_replica_writes(
        &set,
        &nodes,
        &set.members,
        &[a * low, b * low],
        1e-6,
        "faders down again",
    );
    recall(2);
    every_replica_writes(
        &set,
        &nodes,
        &set.members,
        &[a, b * low],
        1e-6,
        "ch2's fader kept",
    );
}

/// A recall with a crossfade takes every replica's programme through the
/// levels between the two mixes, rising throughout, bit for bit alike on
/// every replica, and reaches the recalled mix within the crossfade time;
/// one without a crossfade is a cut, within the engine's ramp length.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn a_scene_recall_crossfades_alike_on_every_replica() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "ch1", "name": "Pres 1", "width": 1, "layout": "mono", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM out", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    let rate = shape["sampleRate"].as_u64().unwrap();
    // samplez's default rampSamples: a gain change without a fade ramps
    // over it.
    let ramp = 480;
    let a = 0.5f32;
    let (set, listeners) = Set::with("xfade", shape, &["out-pgm"], |domain| {
        let ch1 = new_id();
        (
            vec![Source::start(domain, &ch1, vec![a])],
            json!({ "ch1": { "flow": ch1 } }),
        )
    });
    let nodes = run(&set, listeners);
    let engines = (0..REPLICAS).map(|n| node(&nodes, n).engine()).collect();
    let (outputs, reader) = Outputs::read(set.domain.0.clone(), set.members.clone(), engines);
    let low = 10f32.powf(-20.0 / 20.0);
    write(
        &nodes,
        0,
        &[
            ("/channels/ch1/pan/lr", json!(-1)),
            ("/channels/ch1/fader", json!(0)),
        ],
    );
    every_replica_writes(
        &set,
        &nodes,
        &set.members,
        &[a, 0.0],
        1e-6,
        "the mix stored",
    );
    let id = faderz::app::uuid().unwrap();
    let stored = post_any(
        &nodes,
        2,
        "/scenes",
        &json!({ "commandId": id, "name": "Show" }),
    );
    let scene: Value = serde_json::from_str(&stored).unwrap();
    let path = format!("/scenes/{}/recall", scene["scene"]["id"].as_str().unwrap());
    // A block's energy: the left leg alone carries ch1, constant.
    let energy = |g: f32| f64::from(B as f32 * (a * g) * (a * g));
    let (high, quiet) = (energy(1.0), energy(low));
    for ms in [400u64, 0] {
        write(&nodes, 0, &[("/channels/ch1/fader", json!(-20))]);
        every_replica_writes(
            &set,
            &nodes,
            &set.members,
            &[a * low, 0.0],
            1e-6,
            "fader down",
        );
        let from = Outputs::now();
        let body = json!({ "commandId": faderz::app::uuid().unwrap(), "crossfadeMs": ms });
        post_any(&nodes, 1, &path, &body);
        every_replica_writes(
            &set,
            &nodes,
            &set.members,
            &[a, 0.0],
            1e-6,
            "the mix recalled",
        );
        // Every replica's blocks up to the recalled mix, read.
        let to = Outputs::now();
        let read = until(10, || {
            let blocks = outputs.blocks.lock().unwrap();
            blocks.iter().all(|b| b.range(to..).next().is_some())
        });
        assert!(
            read,
            "crossfade {ms} ms: the outputs not read: {}",
            states(&nodes)
        );
        for (x, y) in [(0, 1), (0, 2), (1, 2)] {
            let c = outputs.compare(x, y, from);
            assert!(
                c.differing.is_empty(),
                "crossfade {ms} ms, replicas {x} and {y}: {c:?}"
            );
        }
        let blocks = outputs.blocks.lock().unwrap();
        let ramped: Vec<u64> = (blocks[0].range(from..to))
            .filter(|(_, (_, e))| *e > quiet * (1.0 + 1e-4) && *e < high * (1.0 - 1e-4))
            .map(|(k, _)| *k)
            .collect();
        let energies: Vec<f64> = blocks[0].range(from..to).map(|(_, (_, e))| *e).collect();
        let rising = energies.windows(2).all(|w| w[1] >= w[0] * (1.0 - 1e-4));
        assert!(
            rising,
            "crossfade {ms} ms: the level falls on its way up: {energies:?}"
        );
        // The fade compared on every replica: a block one withheld is
        // not written, so it cannot be compared.
        let alike = (ramped.iter())
            .filter(|k| blocks.iter().all(|b| b.contains_key(k)))
            .count();
        assert!(
            ms == 0 || alike * 2 >= ramped.len(),
            "crossfade {ms} ms: {alike} of {} blocks committed by every replica",
            ramped.len()
        );
        let len = ms * rate / 1000;
        let spanned = ramped.len() as u64 * B;
        if ms == 0 {
            assert!(
                spanned <= ramp + B,
                "a cut: {spanned} samples between the mixes"
            );
            continue;
        }
        assert!(
            (len / 2..=len + B).contains(&spanned),
            "crossfade {ms} ms, {len} samples: {spanned} samples between the mixes"
        );
    }
    outputs.stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
}

/// A tally's AFV transition fades every replica's programme bit for bit
/// alike, from the index the replica taking it logged, its receipt plus
/// the lead or its atIndex: one closing ch1's stage holds for holdMs and
/// falls over fallMs, one opening it rises over riseMs, and transitionMs
/// takes the place of both lengths. A replica fading from its own clock
/// would start elsewhere and write other blocks than its peers.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn an_afv_transition_fades_alike_on_every_replica() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "ch1", "name": "Pres 1", "width": 1, "layout": "mono", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM out", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    let rate = shape["sampleRate"].as_u64().unwrap();
    let samples = |ms: u64| ms * rate / 1000;
    let a = 0.5f32;
    let (set, listeners) = Set::with("afv", shape, &["out-pgm"], |domain| {
        let ch1 = new_id();
        (
            vec![Source::start(domain, &ch1, vec![a])],
            json!({ "ch1": { "flow": ch1 } }),
        )
    });
    let nodes = run(&set, listeners);
    let engines = (0..REPLICAS).map(|n| node(&nodes, n).engine()).collect();
    let (outputs, reader) = Outputs::read(set.domain.0.clone(), set.members.clone(), engines);
    let low = 10f32.powf(-20.0 / 20.0);
    let (rise, hold, fall, transition) = (100, 200, 300, 50);
    write(
        &nodes,
        0,
        &[
            ("/channels/ch1/pan/lr", json!(-1)),
            ("/channels/ch1/fader", json!(0)),
            ("/afv/ch1/enabled", json!(true)),
            ("/afv/ch1/source", json!("cam1")),
            ("/afv/ch1/offLevel", json!(-20)),
            ("/afv/ch1/riseMs", json!(rise)),
            ("/afv/ch1/holdMs", json!(hold)),
            ("/afv/ch1/fallMs", json!(fall)),
        ],
    );
    every_replica_writes(&set, &nodes, &set.members, &[a, 0.0], 1e-6, "ch1 open");
    // A block's energy: the left leg alone carries ch1, constant.
    let energy = |g: f32| f64::from(B as f32 * (a * g) * (a * g));
    let at_level = |e: f64, g: f32| (e - energy(g)).abs() <= energy(g) * 1e-4;
    // The programme output carries the bus's limiter, late by its
    // look-ahead.
    let late = samplez_dsp::LIMITER_DELAY as u64;
    let api = api();
    // The tally, its transitionMs, whether it names its index, and the
    // hold and length its gain moves over.
    let transitions = [
        ("preview", None, false, hold, fall),
        ("program", None, true, 0, rise),
        ("preview", Some(transition), true, hold, transition),
        ("program", Some(transition), false, 0, transition),
    ];
    for (n, (state, transition_ms, ahead, wait, len)) in transitions.into_iter().enumerate() {
        let what = format!("{state}, transitionMs {transition_ms:?}, atIndex {ahead}");
        let (from_gain, to_gain) = if state == "program" {
            (low, 1.0)
        } else {
            (1.0, low)
        };
        let from = Outputs::now();
        let mut body = json!({ "source": "cam1", "state": state });
        // Half a second ahead, off the block grid.
        let at = ahead.then(|| time::timestamp_to_index(&api, time::now(&api)) + samples(500) + 7);
        if let Some(at) = at {
            body["atIndex"] = json!(at);
        }
        if let Some(t) = transition_ms {
            body["transitionMs"] = json!(t);
        }
        post_any(&nodes, n % REPLICAS, "/afv/tally", &body);
        every_replica_writes(&set, &nodes, &set.members, &[a * to_gain, 0.0], 1e-6, &what);
        // Every replica's blocks up to the transition's end, read.
        let to = Outputs::now();
        let read = until(10, || {
            let blocks = outputs.blocks.lock().unwrap();
            blocks.iter().all(|b| b.range(to..).next().is_some())
        });
        assert!(read, "{what}: the outputs not read: {}", states(&nodes));
        for (x, y) in [(0, 1), (0, 2), (1, 2)] {
            let c = outputs.compare(x, y, from);
            assert!(
                c.differing.is_empty(),
                "{what}, replicas {x} and {y}: {c:?}"
            );
        }
        let blocks = outputs.blocks.lock().unwrap();
        let ramped: Vec<u64> = (blocks[0].range(from..to))
            .filter(|(_, (_, e))| !at_level(*e, from_gain) && !at_level(*e, to_gain))
            .map(|(k, _)| *k)
            .collect();
        // The transition compared on every replica: a block one withheld
        // is not written, so it cannot be compared.
        let alike = (ramped.iter())
            .filter(|k| blocks.iter().all(|b| b.contains_key(k)))
            .count();
        assert!(
            alike * 2 >= ramped.len(),
            "{what}: {alike} of {} blocks committed by every replica",
            ramped.len()
        );
        let len = samples(len);
        let spanned = ramped.len() as u64 * B;
        assert!(
            (len / 2..=len + B).contains(&spanned),
            "{what}, {len} samples: {spanned} samples between the levels"
        );
        // With atIndex, the level holds to the edge and is the new one
        // from the end on, as the output carries them.
        if let Some(at) = at {
            let edge = at + samples(wait) + late;
            for (&k, &(_, e)) in blocks[0].range(from..to) {
                if (k + 1) * B <= edge + 1 {
                    assert!(
                        at_level(e, from_gain),
                        "{what}: block {k} before the edge {edge}: {e}"
                    );
                }
                if k * B >= edge + len {
                    assert!(at_level(e, to_gain), "{what}: block {k} past the end: {e}");
                }
            }
        }
    }
    outputs.stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
}

/// A replica rebuilt from a peer's snapshot in the middle of a crossfade
/// takes the running fades with the state and writes, bit for bit, what
/// its peers write for the rest of the fade.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn a_replica_rebuilt_mid_crossfade_writes_what_its_peers_write() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let shape = json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [
            { "id": "ch1", "name": "Pres 1", "width": 1, "layout": "mono", "altInput": false },
        ],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [],
        "outputs": [
            { "id": "out-pgm", "name": "PGM out", "source": "pgm", "width": 2, "layout": "stereo" },
        ],
    });
    let a = 0.5f32;
    let (set, listeners) = Set::with("xfade-rebuild", shape, &["out-pgm"], |domain| {
        let ch1 = new_id();
        (
            vec![Source::start(domain, &ch1, vec![a])],
            json!({ "ch1": { "flow": ch1 } }),
        )
    });
    let mut nodes = run(&set, listeners);
    let engines = (0..REPLICAS).map(|n| node(&nodes, n).engine()).collect();
    let (outputs, reader) = Outputs::read(set.domain.0.clone(), set.members.clone(), engines);
    let low = 10f32.powf(-20.0 / 20.0);
    write(
        &nodes,
        0,
        &[
            ("/channels/ch1/pan/lr", json!(-1)),
            ("/channels/ch1/fader", json!(0)),
        ],
    );
    every_replica_writes(
        &set,
        &nodes,
        &set.members,
        &[a, 0.0],
        1e-6,
        "the mix stored",
    );
    let stored = post_any(
        &nodes,
        2,
        "/scenes",
        &json!({ "commandId": faderz::app::uuid().unwrap(), "name": "Show" }),
    );
    let scene: Value = serde_json::from_str(&stored).unwrap();
    let path = format!("/scenes/{}/recall", scene["scene"]["id"].as_str().unwrap());
    write(&nodes, 0, &[("/channels/ch1/fader", json!(-20))]);
    every_replica_writes(
        &set,
        &nodes,
        &set.members,
        &[a * low, 0.0],
        1e-6,
        "fader down",
    );
    let stored = post_any(
        &nodes,
        2,
        "/scenes",
        &json!({ "commandId": faderz::app::uuid().unwrap(), "name": "Quiet" }),
    );
    let quiet_scene: Value = serde_json::from_str(&stored).unwrap();
    let back = format!(
        "/scenes/{}/recall",
        quiet_scene["scene"]["id"].as_str().unwrap()
    );
    // Long enough to outlast a restart and the catch-up after it.
    let body = json!({ "commandId": faderz::app::uuid().unwrap(), "crossfadeMs": 20_000 });
    post_any(&nodes, 1, &path, &body);
    std::thread::sleep(Duration::from_millis(500));
    let leader = node(&nodes, 0).ops("/readyz").1["replica"]["leader"].clone();
    let killed = (0..REPLICAS)
        .find(|&n| node(&nodes, n).ops("/readyz").1["replica"]["id"] != leader)
        .unwrap();
    nodes[killed].take().unwrap().kill();
    // Its volume gone, it takes the state, fades included, from a peer's
    // snapshot rather than replaying the recall from its own log.
    std::fs::remove_dir_all(set.at.0.join(format!("data-{killed}"))).unwrap();
    // Every live replica snapshots the state mid-fade and purges its log
    // up to it, so the rebuilt one installs that snapshot ([`Mixer::load`])
    // instead of replaying the recall.
    for n in (0..REPLICAS).filter(|&n| n != killed) {
        let node = node(&nodes, n);
        let raft = node.server.app.replica.raft().clone();
        let applied = raft.metrics().borrow().last_applied.map(|l| l.index);
        node.runtime
            .block_on(raft.trigger().snapshot())
            .expect("a snapshot triggered");
        let taken = until(10, || {
            raft.metrics().borrow().snapshot.map(|l| l.index) >= applied
        });
        assert!(taken, "replica {n} took no snapshot past the recall");
        let upto = raft.metrics().borrow().snapshot.unwrap().index;
        node.runtime
            .block_on(raft.trigger().purge_log(upto))
            .expect("a purge triggered");
        let purged = until(10, || {
            raft.metrics()
                .borrow()
                .purged
                .is_some_and(|l| l.index >= upto)
        });
        assert!(purged, "replica {n} kept its log up to {upto}");
    }
    std::thread::sleep(Duration::from_millis(500));
    nodes[killed] = Some(set.start(killed, None));
    outputs.restarted(killed, node(&nodes, killed).engine());
    steady(&nodes, killed);
    let from = Outputs::now() + 1;
    // A recall back mid-fade fades each gain from where the running fade
    // has got to: on the rebuilt replica too only if the fades came with
    // the snapshot, as its engine core copied from a peer carries the
    // running fade either way.
    let body = json!({ "commandId": faderz::app::uuid().unwrap(), "crossfadeMs": 1_000 });
    post_any(&nodes, 0, &back, &body);
    std::thread::sleep(Duration::from_millis(1500));
    let energy = |g: f32| f64::from(B as f32 * (a * g) * (a * g));
    let (high, quiet) = (energy(1.0), energy(low));
    {
        let blocks = outputs.blocks.lock().unwrap();
        let fading = (blocks[killed].range(from..))
            .filter(|(_, (_, e))| *e > quiet * (1.0 + 1e-4) && *e < high * (1.0 - 1e-4))
            .count();
        assert!(
            fading > 0,
            "the fade ended before replica {killed} was back"
        );
    }
    for other in (0..REPLICAS).filter(|&n| n != killed) {
        let c = outputs.compare(killed, other, from);
        // A replica whose pages differ withholds them, so the comparison
        // counts only what both committed: most of the window must be.
        let window = 1500 * 48 / B as usize;
        assert!(
            c.compared * 2 >= window,
            "replicas {killed} and {other}: {} of {window} blocks committed by both",
            c.compared
        );
        assert!(
            c.differing.is_empty(),
            "replicas {killed} and {other} mid-crossfade: {c:?}"
        );
    }
    outputs.stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    for node in nodes.into_iter().flatten() {
        node.kill();
    }
}

/// POSTs `body` to `path` through the running replica `first` names, or
/// the next one, while the set answers otherwise than with success, as
/// [`write`] does: the body answered.
fn post_any(nodes: &[Option<Node>], first: usize, path: &str, body: &Value) -> String {
    let running: Vec<&Node> = (0..REPLICAS)
        .map(|n| (first + n) % REPLICAS)
        .filter_map(|n| nodes[n].as_ref())
        .collect();
    let mut answers = Vec::new();
    for attempt in 0..30 {
        let node = running[attempt % running.len()];
        let (status, answer) = node.runtime.block_on(post(node.server.api, path, body));
        if (200..300).contains(&status) {
            return answer;
        }
        answers.push(answer);
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{path} {body} not applied: {answers:?}{}", states(nodes));
}

/// Each replica of a set meters a bus, its mix-minus and an aux on the
/// tone and constant they carry, their correlations, the channels' true
/// peaks and a duck group on its key, through every step of
/// [`metered::steps`], each written to the next replica. Meters enter no
/// page, so metering them leaves every replica's programme the same.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "three debug-build engines miss their deadlines on a shared host; CI runs it in release"
)]
fn every_replica_meters_its_elements_and_duck_groups() {
    let _one = ONE_SET.lock().unwrap_or_else(|e| e.into_inner());
    let outputs = ["out-pgm", "out-mm"];
    let (set, listeners) = Set::with("metered", metered::shape(), &outputs, |domain| {
        let (tone, dc, key, bed) = (new_id(), new_id(), new_id(), new_id());
        (
            vec![
                Source::sine(domain, &tone, metered::TONE.0, metered::TONE.1),
                Source::start(domain, &dc, vec![metered::DC]),
                Source::start(domain, &key, vec![metered::KEY]),
            ],
            // bed reads a flow nobody writes: silent.
            json!({
                "tone": { "flow": tone },
                "dc": { "flow": dc },
                "key": { "flow": key },
                "bed": { "flow": bed },
            }),
        )
    });
    let nodes = run(&set, listeners);
    let engines = (0..REPLICAS).map(|n| node(&nodes, n).engine()).collect();
    let (outputs, reader) = Outputs::read(set.domain.0.clone(), set.members.clone(), engines);
    let from = Outputs::now() + 1;
    for (i, step) in metered::steps().iter().enumerate() {
        if !step.changes.is_empty() {
            write(&nodes, i, &step.changes);
        }
        if !step.resets.is_empty() {
            // Every short-term window then holds the signal alone.
            std::thread::sleep(Duration::from_millis(3500));
            post_any(&nodes, i, "/loudness/reset", &json!({ "ids": step.resets }));
        }
        for n in 0..REPLICAS {
            let mut wrong = Vec::new();
            // A momentary loudness takes 400 ms to measure.
            let read = until(30, || {
                let v = values(node(&nodes, n), 1);
                wrong = (step.values.iter())
                    .filter(|&&(i, want, tol)| {
                        (i32::from(v[i]) - i32::from(want)).abs() > i32::from(tol)
                    })
                    .map(|&(i, want, _)| (i, want, v[i]))
                    .collect();
                wrong.is_empty()
            });
            assert!(
                read,
                "replica {n}, {}: (index, wanted, read) {wrong:?}: {}",
                step.what,
                states(&nodes)
            );
            let audio = node(&nodes, n).engine().upgrade().unwrap();
            assert!(
                until(10, || metered::pre_strip_runs(
                    &audio.engine().status(),
                    step
                )),
                "replica {n}, {}: the pre-strip meters running are not {:?}",
                step.what,
                step.pre_strip
            );
        }
    }
    for a in 0..REPLICAS {
        for b in a + 1..REPLICAS {
            let c = outputs.compare(a, b, from);
            assert!(
                c.compared >= 2_500 && c.differing.is_empty(),
                "replicas {a} and {b}: {c:?}: {}",
                states(&nodes)
            );
        }
    }
    outputs.stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
}
