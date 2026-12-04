//! Three faderz replicas of one set on loopback, reaching each other on
//! their peer listeners with mutual TLS, starting from a marker held in
//! memory: a write sent to any replica reaches the clients of every
//! other.

use std::borrow::Borrow;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use faderz::config::Config;
use faderz::server::{Server, SetParts};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

mod common;
use common::*;

const REPLICAS: usize = 3;

fn shape() -> Value {
    json!({
        "sampleRate": 48000,
        "frameRate": { "numerator": 25, "denominator": 1 },
        "channels": [{ "id": "ch1", "name": "Pres 1", "width": 1, "layout": "mono", "altInput": false }],
        "buses": [{ "id": "pgm", "name": "PGM", "kind": "program", "width": 2, "layout": "stereo" }],
        "auxes": [], "mixMinus": [], "vcas": [], "monitorOutputs": [], "outputs": [],
    })
}

async fn start_set(at: &Path, markers: Arc<Memory>) -> Vec<Server> {
    let (members, listeners) = Members::new(at, markers);
    let mut servers = Vec::new();
    for (n, listener) in listeners.into_iter().enumerate() {
        servers.push(members.start(n, listener).await);
    }
    servers
}

/// What every replica of a set starts with, kept so that one can start
/// again where it stopped.
struct Members {
    at: std::path::PathBuf,
    markers: Arc<Memory>,
    tls: Vec<Value>,
    ports: Vec<u16>,
}

impl Members {
    /// The members and their peer listeners, bound before any replica
    /// starts and handed to it: no other test can take a port between.
    fn new(at: &Path, markers: Arc<Memory>) -> (Members, Vec<std::net::TcpListener>) {
        let listeners: Vec<std::net::TcpListener> = (0..REPLICAS)
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        let members = Members {
            at: at.to_path_buf(),
            markers,
            tls: certificates(at, REPLICAS),
            ports: (listeners.iter())
                .map(|l| l.local_addr().unwrap().port())
                .collect(),
        };
        (members, listeners)
    }

    /// Starts replica `n` on its peer `listener`.
    async fn start(&self, n: usize, listener: std::net::TcpListener) -> Server {
        let (config, shape, name, parts) = self.config(n, listener);
        Server::start_with(&config, shape, name, None, Some(parts))
            .await
            .unwrap()
    }

    /// Starts replica `n` on a runtime of its own, as a process of its
    /// own would run, on `listener` or its peer port bound again: its
    /// stop then ends every task it left.
    fn node(&self, n: usize, listener: Option<std::net::TcpListener>) -> Node {
        let listener = listener.unwrap_or_else(|| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                match std::net::TcpListener::bind(("127.0.0.1", self.ports[n])) {
                    Ok(l) => break l,
                    Err(e) => assert!(std::time::Instant::now() < deadline, "rebinding port: {e}"),
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let (config, shape, name, parts) = self.config(n, listener);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime
            .block_on(Server::start_with(&config, shape, name, None, Some(parts)))
            .unwrap();
        Node { runtime, server }
    }

    fn config(
        &self,
        n: usize,
        listener_n: std::net::TcpListener,
    ) -> (Config, faderz::shape::Shape, String, SetParts) {
        let peers: Vec<String> = (self.ports.iter())
            .map(|p| format!("localhost:{p}"))
            .collect();
        let listener = json!({ "bind": "127.0.0.1", "port": 0 });
        let config = json!({
            "listeners": { "api": listener, "ops": listener, "nmos": listener },
            "auth": { "mode": "none" },
            "api": { "allowedOrigins": ["http://faderz.test"] },
            "replica": {
                "name": format!("faderz-{n}"),
                "ordinal": n,
                "dataDir": self.at.join(format!("data-{n}")),
                "replicas": REPLICAS,
                "peers": peers,
                "peer": { "bind": "127.0.0.1", "port": self.ports[n], "tls": self.tls[n] },
                "marker": "memory",
            },
            "shape": shape(),
        });
        let (config, shape, name) = Config::parse(&config.to_string(), || unreachable!()).unwrap();
        let parts = SetParts {
            markers: self.markers.clone(),
            listener: listener_n,
            // Long, for a loaded test host.
            write_timeout: Duration::from_secs(10),
        };
        (config, shape, name, parts)
    }
}

/// A replica on a runtime of its own.
struct Node {
    runtime: tokio::runtime::Runtime,
    server: Server,
}

/// The servers of `nodes`.
fn servers(nodes: &[Node]) -> Vec<&Server> {
    nodes.iter().map(|n| &n.server).collect()
}

impl Node {
    /// Stops the replica as SIGTERM does.
    fn stop(self) {
        let Node { runtime, server } = self;
        runtime.block_on(server.stop());
        runtime.shutdown_timeout(Duration::from_secs(5));
    }
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The status line of `route` on the replica `server`'s ops listener,
/// and the replica its body reports.
async fn ops(server: &Server, route: &str) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut tcp = TcpStream::connect(server.ops).await.unwrap();
    let request = format!("GET {route} HTTP/1.1\r\nHost: faderz\r\nConnection: close\r\n\r\n");
    tcp.write_all(request.as_bytes()).await.unwrap();
    let mut text = String::new();
    tcp.read_to_string(&mut text).await.unwrap();
    let status = text.split(' ').nth(1).expect("a status").parse().unwrap();
    let body = text.split_once("\r\n\r\n").expect("a body").1;
    (
        status,
        serde_json::from_str::<Value>(body).expect("JSON")["replica"].clone(),
    )
}

async fn replica_info(server: &Server) -> Value {
    ops(server, "/readyz").await.1
}

/// Waits until every replica of `servers` is a voter a leader counts and
/// answers `/readyz` with 200: a set runs no engine, so nothing else holds
/// it back.
async fn formed<S: Borrow<Server>>(servers: &[S]) {
    let all = async {
        loop {
            let mut commitable = 0;
            for s in servers {
                let (ready, info) = ops(s.borrow(), "/readyz").await;
                commitable += usize::from(ready == 200 && info["commitable"] == true);
            }
            if commitable == servers.len() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    if tokio::time::timeout(Duration::from_secs(30), all)
        .await
        .is_err()
    {
        let mut infos = Vec::new();
        for s in servers {
            infos.push(replica_info(s.borrow()).await);
        }
        panic!("the set did not form within 30 s: {infos:?}");
    }
}

/// A client of `server` past its hello.
async fn client(server: &Server, session: &str) -> Ws {
    link(server, session, "primary").await
}

/// A connection of `session` to `server` in `mode`, past its hello.
async fn link(server: &Server, session: &str, mode: &str) -> Ws {
    let url = format!("ws://{}/api/v1/ws?session={session}", server.api);
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let hello = json!({ "type": "hello", "session": session, "kind": "ui", "mode": mode });
    ws.send(Message::text(hello.to_string())).await.unwrap();
    ws
}

/// The next message of `kind`, any but a heartbeat for `""`; pings
/// answered.
async fn next_of(ws: &mut Ws, kind: &str) -> Value {
    loop {
        let message = ws.next().await.expect("open").unwrap();
        let Message::Text(text) = message else {
            assert!(!message.is_close(), "closed: {message:?}");
            continue;
        };
        let value: Value = serde_json::from_str(&text).unwrap();
        if value["type"] == "ping" {
            let pong = json!({ "type": "pong", "t": value["t"] });
            ws.send(Message::text(pong.to_string())).await.unwrap();
        }
        let heartbeat = value["type"] == "ping" || value["type"] == "pong";
        if value["type"] == kind || (kind.is_empty() && !heartbeat) {
            return value;
        }
    }
}

/// What answered command `id`: an error, an ack, or the delta naming it
/// among its origins.
async fn answer(ws: &mut Ws, id: &str) -> Value {
    loop {
        let m = next_of(ws, "").await;
        let origins = m["origins"].as_array().into_iter().flatten();
        if m["commandId"] == id || origins.into_iter().any(|o| o["commandId"] == id) {
            return m;
        }
    }
}

/// The set elects a leader and takes the other two in as voters; a fader
/// set on one follower reaches a client of the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_to_one_replica_reaches_the_clients_of_another() {
    let at = scratch("write");
    let servers = start_set(&at.0, Arc::default()).await;
    formed(&servers).await;
    let path = "/channels/ch1/fader";
    // Read throughout, so its pings are answered.
    let mut reader = client(&servers[2], "session-r-0123456789abcdef").await;
    let seen = tokio::spawn(async move {
        loop {
            let m = next_of(&mut reader, "delta").await;
            let changes = m["changes"].as_array().cloned().unwrap_or_default();
            if changes
                .iter()
                .any(|c| c["path"] == path && c["value"] == -6)
            {
                return;
            }
        }
    });
    let mut writer = client(&servers[1], "session-w-0123456789abcdef").await;
    // A leader change while it is ordered answers it not applied: sent
    // again.
    let mut answered = Value::Null;
    for seq in 1..=5 {
        let id = faderz::app::uuid().unwrap();
        let set = json!({ "type": "set", "id": id, "seq": seq, "path": path, "value": -6 });
        writer.send(Message::text(set.to_string())).await.unwrap();
        answered = tokio::time::timeout(Duration::from_secs(15), answer(&mut writer, &id))
            .await
            .expect("an answer within 15 s");
        if answered["type"] == "delta" {
            break;
        }
    }
    assert_eq!(answered["type"], "delta", "{answered}");
    let seen = tokio::time::timeout(Duration::from_secs(10), seen).await;
    assert!(seen.is_ok(), "the other replica's client saw no delta");
    for server in servers {
        server.stop().await;
    }
}

/// Waits for `ws`'s replica to list its own session `own` in presence,
/// and asserts it lists that one alone and never `other`.
async fn alone(ws: &mut Ws, own: String, other: String) {
    loop {
        let m = next_of(ws, "presence").await;
        let handles: Vec<String> = (m["sessions"].as_array().into_iter().flatten())
            .map(|s| s["handle"].as_str().unwrap_or("").to_owned())
            .collect();
        assert!(!handles.contains(&other), "{m}");
        if handles.contains(&own) {
            assert_eq!(handles, [own], "{m}");
            return;
        }
    }
}

/// Presence is not replicated: each replica lists the sessions
/// connected to it alone. A selection made on one replica reaches the
/// connections of every replica, so a screen sees a surface's SELECT
/// whichever replica each is connected to, and goes on every replica
/// with the connection that made it (server-message.schema.json).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn presence_stays_on_its_replica_and_selections_reach_every_one() {
    let at = scratch("presence");
    let servers = start_set(&at.0, Arc::default()).await;
    formed(&servers).await;
    let handle = |s: &str| samplez_service::OwnerHandle::of(s).as_str().to_owned();
    let (sa, sb) = ("session-a-0123456789abcdef", "session-b-0123456789abcdef");
    let mut a = client(&servers[0], sa).await;
    let mut b = client(&servers[1], sb).await;
    let wait = Duration::from_secs(10);
    tokio::time::timeout(wait, alone(&mut a, handle(sa), handle(sb)))
        .await
        .expect("replica 0's presence within 10 s");
    tokio::time::timeout(wait, alone(&mut b, handle(sb), handle(sa)))
        .await
        .expect("replica 1's presence within 10 s");
    // With b connected to replica 1 all along, replica 0's presence after
    // a second client joins lists a and that one and still not b.
    let sc = "session-c-0123456789abcdef";
    let mut a2 = client(&servers[0], sc).await;
    let both = tokio::time::timeout(wait, async {
        loop {
            let m = next_of(&mut a, "presence").await;
            let handles: Vec<String> = (m["sessions"].as_array().into_iter().flatten())
                .map(|s| s["handle"].as_str().unwrap_or("").to_owned())
                .collect();
            if handles.contains(&handle(sc)) {
                return (m, handles);
            }
        }
    })
    .await
    .expect("replica 0's presence with a2 within 10 s");
    assert_eq!(both.1, [handle(sa), handle(sc)], "{}", both.0);
    // a's selection on replica 0 reaches a2 there and b on replica 1.
    let select = json!({ "type": "select", "element": "ch1" });
    let selected = |m: &Value| m["selections"].as_array().is_some_and(|l| !l.is_empty());
    a.send(Message::text(select.to_string())).await.unwrap();
    let on_a2 = tokio::time::timeout(wait, async {
        loop {
            let m = next_of(&mut a2, "selections").await;
            if selected(&m) {
                return m;
            }
        }
    });
    let mut seen = vec![on_a2.await.expect("a's selection on replica 0 within 10 s")];
    let on_b = tokio::time::timeout(wait, async {
        loop {
            let m = next_of(&mut b, "selections").await;
            if selected(&m) {
                return m;
            }
        }
    });
    seen.push(on_b.await.expect("a's selection on replica 1 within 10 s"));
    for m in seen {
        assert_eq!(m["selections"][0]["element"], "ch1", "{m}");
        assert_eq!(m["selections"][0]["session"]["handle"], handle(sa), "{m}");
    }
    // It goes from replica 1 too once a leaves.
    drop(a);
    tokio::time::timeout(wait, async {
        while next_of(&mut b, "selections").await["selections"] != json!([]) {}
    })
    .await
    .expect("a's selection gone from replica 1 within 10 s");
    for server in servers {
        server.stop().await;
    }
}

/// Answers `ws`'s pings, so its session's lease holds, and hands on
/// every `selections` message it gets, until aborted.
fn follow(mut ws: Ws) -> (mpsc::UnboundedReceiver<Value>, tokio::task::JoinHandle<()>) {
    let (to, from) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        loop {
            let m = next_of(&mut ws, "selections").await;
            if to.send(m).is_err() {
                return;
            }
        }
    });
    (from, task)
}

/// Waits up to 15 s for a `selections` message on `from` that lists the
/// selection of `element` by the session `handle`.
async fn lists(from: &mut mpsc::UnboundedReceiver<Value>, handle: &str, element: &str, of: &str) {
    let listed = async {
        loop {
            let m = from.recv().await.expect("following");
            let entries = m["selections"].as_array().into_iter().flatten();
            if (entries.into_iter())
                .any(|e| e["session"]["handle"] == handle && e["element"] == element)
            {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(15), listed)
        .await
        .unwrap_or_else(|_| panic!("{of} lists no selection of {element} within 15 s"));
}

/// A selection outlasts a rolling restart: with the session connected
/// to every replica, as a surface's primary and standby are, each
/// replica stops and starts again in turn, the leader among them, and
/// every replica lists the selection to the session's connections
/// after its restart. A replica that stops orders no deselect for the
/// connections it ends, and one that starts lists what its state keeps,
/// as its snapshot and its log carry it, and not only what it takes
/// from deltas.
#[test]
fn a_selection_outlasts_every_replica_restarting_in_turn() {
    let at = scratch("restart");
    let (members, listeners) = Members::new(&at.0, Arc::default());
    let mut nodes: Vec<Node> = (listeners.into_iter().enumerate())
        .map(|(n, l)| members.node(n, Some(l)))
        .collect();
    let clients = tokio::runtime::Runtime::new().unwrap();
    clients.block_on(formed(&servers(&nodes)));
    let session = "session-s-0123456789abcdef";
    let handle = samplez_service::OwnerHandle::of(session)
        .as_str()
        .to_owned();
    let mode = |n: usize| if n == 0 { "primary" } else { "standby" };
    let mut links = Vec::new();
    for (n, node) in nodes.iter().enumerate() {
        links.push(clients.block_on(async {
            let mut ws = link(&node.server, session, mode(n)).await;
            if n == 0 {
                let select = json!({ "type": "select", "element": "ch1" });
                ws.send(Message::text(select.to_string())).await.unwrap();
            }
            follow(ws)
        }));
    }
    for (n, (from, _)) in links.iter_mut().enumerate() {
        clients.block_on(lists(from, &handle, "ch1", &format!("faderz-{n}")));
    }
    for n in 0..REPLICAS {
        // Stopped first, so its connections end as the replica stops,
        // as a rolling restart ends them, and never as a client closing.
        nodes.remove(n).stop();
        links[n].1.abort();
        nodes.insert(n, members.node(n, None));
        clients.block_on(formed(&servers(&nodes)));
        links[n] =
            clients.block_on(async { follow(link(&nodes[n].server, session, mode(n)).await) });
        let of = format!("faderz-{n} restarted");
        clients.block_on(lists(&mut links[n].0, &handle, "ch1", &of));
    }
    for (n, (from, task)) in links.iter_mut().enumerate() {
        task.abort();
        while let Ok(m) = from.try_recv() {
            let entries = m["selections"].as_array().unwrap().clone();
            assert!(
                entries.iter().any(|e| e["session"]["handle"] == handle),
                "faderz-{n} dropped the selection: {m}"
            );
        }
    }
    for node in nodes {
        node.stop();
    }
}

/// A control request reaches the holder's connection on another replica:
/// the holder touches a control on replica 2, a client of replica 0 asks
/// for it, and the holder's connection on replica 2 gets the request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_control_request_reaches_the_holder_on_another_replica() {
    let at = scratch("request");
    let servers = start_set(&at.0, Arc::default()).await;
    formed(&servers).await;
    let path = "/channels/ch1/fader";
    let mut holder = client(&servers[2], "session-h-0123456789abcdef").await;
    // A leader change while it is ordered answers it not applied: sent
    // again.
    let mut held = false;
    for seq in 1..=5 {
        let id = faderz::app::uuid().unwrap();
        let touch = json!({ "type": "touch", "id": id, "seq": seq, "path": path });
        holder.send(Message::text(touch.to_string())).await.unwrap();
        let answered = tokio::time::timeout(Duration::from_secs(15), answer(&mut holder, &id))
            .await
            .expect("an answer within 15 s");
        if answered["type"] == "delta" {
            held = true;
            break;
        }
    }
    assert!(held, "the touch was not applied");
    let mut asker = client(&servers[0], "session-a-0123456789abcdef").await;
    let asked = tokio::spawn(async move {
        // Read throughout, so its pings are answered.
        loop {
            let m = next_of(&mut asker, "").await;
            assert_ne!(m["type"], "controlRequest", "the asker is not the holder");
        }
    });
    let request = json!({ "type": "request", "path": path });
    // Sent from a client of replica 0; the asker's own connection is read
    // by the task above, so another one of the same session sends it.
    let mut sender = client(&servers[0], "session-s-0123456789abcdef").await;
    sender
        .send(Message::text(request.to_string()))
        .await
        .unwrap();
    let got = tokio::time::timeout(
        Duration::from_secs(10),
        next_of(&mut holder, "controlRequest"),
    )
    .await
    .expect("the request on the holder's replica within 10 s");
    assert_eq!(got["path"], path, "{got}");
    asked.abort();
    for server in servers {
        server.stop().await;
    }
}

/// The `replicas` message of a set lists all three, by the names the
/// pods have, with the leader among them. A set without an engine has
/// raft's view alone: the leader hears a follower that has matched its
/// log, so one stopped is listed down once the log has moved on without
/// it, and the other two still hold the quorum.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_leader_lists_every_replica_and_one_stopped_as_down() {
    let at = scratch("members");
    let mut servers = start_set(&at.0, Arc::default()).await;
    formed(&servers).await;
    let names = |v: &Value| -> Vec<String> {
        (v.as_array().unwrap().iter())
            .map(|r| r["id"].as_str().unwrap().to_owned())
            .collect()
    };
    // The leader is taken from a listing that names it, every replica
    // healthy: leadership can move while the set settles, and only the
    // leader lists a follower by the log it matched; a follower lists the
    // replica it follows and no other as up.
    let mut listed = Value::Null;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let leader = 'found: loop {
        for (n, server) in servers.iter().enumerate() {
            if replica_info_sync(server)["role"] != "leader" {
                continue;
            }
            listed = server.app.replicas();
            let all = listed.as_array().unwrap();
            let healthy = |r: &Value| r["healthy"] == true && r["commitable"] == true;
            let leads = |r: &Value| r["role"] == "leader" && r["id"] == format!("faderz-{n}");
            if all.iter().all(healthy) && all.iter().any(leads) {
                break 'found n;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no leader listing all healthy within 15 s: {listed}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(
        names(&listed),
        ["faderz-0", "faderz-1", "faderz-2"],
        "{listed}"
    );
    let leaders: Vec<&Value> = (listed.as_array().unwrap().iter())
        .filter(|r| r["role"] == "leader")
        .collect();
    assert_eq!(leaders.len(), 1, "{listed}");

    let gone = (leader + 1) % REPLICAS;
    servers.remove(gone).stop().await;
    let leader_now = if gone < leader { leader - 1 } else { leader };
    let name = format!("faderz-{gone}");
    // Raft's view tells a stopped follower from an idle one only once the
    // log moves on without it: writes go on until the leader lists it
    // down. The listing is read from whichever replica leads at the time,
    // and only one in which it leads counts: a follower, or a replica
    // amid an election, lists every replica but the one it follows down.
    let mut writer = client(&servers[leader_now], "session-m-0123456789abcdef").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut seq = 0;
    let mut listed = Value::Null;
    loop {
        let leading = (servers.iter().enumerate())
            .find(|(_, s)| replica_info_sync(s)["role"] == "leader")
            .map(|(n, s)| (if n >= gone { n + 1 } else { n }, s.app.replicas()));
        if let Some((n, now)) = leading {
            let leads = (now.as_array().unwrap().iter())
                .any(|r| r["id"] == format!("faderz-{n}") && r["role"] == "leader");
            // The stopped one down, the others healthy and holding the
            // quorum: what the asserts below check, so a listing amid a
            // move of leadership never reaches them.
            let settled = (now.as_array().unwrap().iter()).all(|r| {
                let up = r["id"] != name.as_str();
                r["healthy"] == up && r["commitable"] == up
            });
            listed = now;
            if leads && settled {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{name} not listed down, the others up, by a leader within 15 s: {listed}"
        );
        seq += 1;
        let id = faderz::app::uuid().unwrap();
        let set = json!({ "type": "set", "id": id, "seq": seq, "path": "/channels/ch1/fader", "value": -(seq % 60) });
        writer.send(Message::text(set.to_string())).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), answer(&mut writer, &id)).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(
        names(&listed),
        ["faderz-0", "faderz-1", "faderz-2"],
        "{listed}"
    );
    for r in listed.as_array().unwrap() {
        let up = r["id"] != name.as_str();
        assert_eq!(r["healthy"], up, "{listed}");
        assert_eq!(
            r["commitable"], up,
            "the quorum holds with two of three: {listed}"
        );
    }
    for server in servers {
        server.stop().await;
    }
}

fn replica_info_sync(server: &Server) -> Value {
    let info = server.app.replica.raft().metrics().borrow().clone();
    let role = if info.current_leader == Some(server.app.replica.id()) {
        "leader"
    } else {
        "follower"
    };
    json!({ "role": role })
}
