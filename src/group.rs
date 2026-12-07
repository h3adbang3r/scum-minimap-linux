//! Group feature: friends see each other on the minimap and the full map.
//!
//! Serverless: members find each other through the BitTorrent mainline DHT
//! (a pkarr record signed with a key derived from the group code) and connect
//! with iroh (QUIC with hole punching; public relays only when a direct
//! connection is impossible). A self-hosted iroh relay can replace the public
//! ones. Once connected, members tell each other every member they know, so
//! the group becomes a full mesh even if the DHT record lists only some.
//!
//! Platform-neutral: no Wayland, calloop or libc here, so the Windows build
//! can use it unchanged.

use crate::data::Position;
use anyhow::{Context, Result};
use iroh::endpoint::{Connection, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{oneshot, watch};

const ALPN: &[u8] = b"scum-minimap/group/1";
const MAX_MESSAGE: usize = 16 * 1024;
/// Our state is re-sent this often even without movement.
const HEARTBEAT: Duration = Duration::from_secs(5);
/// A member that sent nothing for this long is drawn greyed out.
pub const STALE: Duration = Duration::from_secs(20);
/// A disconnected member disappears after this long.
const FORGET: Duration = Duration::from_secs(120);
/// DHT entries older than this are ignored.
const ENTRY_MAX_AGE: u64 = 15 * 60;
/// Colours handed out by member id when nobody picked one.
pub const PALETTE: [[u8; 3]; 8] = [
    [80, 200, 255],
    [255, 105, 180],
    [120, 230, 110],
    [255, 210, 60],
    [190, 130, 255],
    [255, 140, 70],
    [60, 230, 200],
    [240, 240, 240],
];

/// What the user configured.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub code: String,
    pub name: String,
    /// None: colour picked from the member id.
    pub color: Option<[u8; 3]>,
    /// Self-hosted iroh relay (https://…); empty: public relays.
    pub relay: String,
    pub verbose: bool,
}

/// A point a member shares: their navigation target or their group marker.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SharedPoint {
    /// Normalised map coordinates (0..1).
    pub x: f32,
    pub y: f32,
    pub name: String,
}

impl SharedPoint {
    pub fn new(point: (f32, f32), name: &str) -> SharedPoint {
        SharedPoint { x: point.0, y: point.1, name: name.chars().filter(|c| !c.is_control()).take(48).collect() }
    }

    fn valid(&self) -> bool {
        (0.0..=1.0).contains(&self.x) && (0.0..=1.0).contains(&self.y)
    }
}

/// Another group member as drawn on the map.
#[derive(Clone, Debug)]
pub struct Member {
    pub name: String,
    pub color: [u8; 3],
    pub position: Option<Position>,
    /// Where they are navigating to (if they share it).
    pub target: Option<SharedPoint>,
    /// Their marker for the group.
    pub pin: Option<SharedPoint>,
    /// No update for a while (game closed, connection lost).
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Starting,
    /// Online, waiting for other members.
    Searching,
    /// Connected to this many members.
    Connected(usize),
    Error(String),
}

impl Status {
    pub fn label(&self) -> String {
        match self {
            Status::Starting => "Gruppe: verbinde …".into(),
            Status::Searching => "Gruppe: suche Mitglieder".into(),
            Status::Connected(1) => "Gruppe: 1 Mitglied verbunden".into(),
            Status::Connected(n) => format!("Gruppe: {n} Mitglieder verbunden"),
            Status::Error(e) => format!("Gruppe: Fehler ({e})"),
        }
    }
}

/// Called from the network thread when members or the status changed.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct State {
    name: String,
    color: Option<[u8; 3]>,
    /// x, y, z, yaw as in SCUM's location text.
    pos: Option<[f64; 4]>,
    /// Shared navigation target (older versions do not send it).
    #[serde(default)]
    target: Option<SharedPoint>,
    /// Group marker.
    #[serde(default)]
    pin: Option<SharedPoint>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Message {
    State { state: State },
    Peers { ids: Vec<String> },
}

struct Remote {
    state: Option<State>,
    seen: Instant,
    links: usize,
    was_stale: bool,
}

struct Shared {
    members: HashMap<EndpointId, Remote>,
    status: Status,
}

/// Handle owned by the UI. Dropping it leaves the group.
pub struct Group {
    shared: Arc<Mutex<Shared>>,
    own: watch::Sender<State>,
    stop: Option<oneshot::Sender<()>>,
    pub settings: Settings,
}

impl Group {
    pub fn start(settings: Settings, notify: Notify) -> Group {
        let shared = Arc::new(Mutex::new(Shared { members: HashMap::new(), status: Status::Starting }));
        let state = State { name: settings.name.clone(), color: settings.color, pos: None, target: None, pin: None };
        let (own, own_rx) = watch::channel(state);
        let (stop, stop_rx) = oneshot::channel();
        let thread_shared = shared.clone();
        let thread_settings = settings.clone();
        let spawned = std::thread::Builder::new().name("group".into()).spawn(move || {
            let shared = thread_shared.clone();
            let notify_err = notify.clone();
            if let Err(e) = run(thread_settings, thread_shared, own_rx, stop_rx, notify) {
                eprintln!("group: {e:#}");
                shared.lock().unwrap().status = Status::Error(short_error(&e));
                notify_err();
            }
        });
        if let Err(e) = spawned {
            shared.lock().unwrap().status = Status::Error(e.to_string());
        }
        Group { shared, own, stop: Some(stop), settings }
    }

    /// Shares our position (None: not in game / unknown).
    pub fn publish(&self, position: Option<Position>) {
        let pos = position.map(|p| [p.x, p.y, p.z, p.yaw]);
        self.own.send_if_modified(|s| {
            let changed = s.pos != pos;
            s.pos = pos;
            changed
        });
    }

    /// Shares our navigation target (None: not navigating or not shared).
    pub fn publish_target(&self, target: Option<SharedPoint>) {
        self.own.send_if_modified(|s| {
            let changed = s.target != target;
            s.target = target;
            changed
        });
    }

    /// Sets or removes our group marker.
    pub fn publish_pin(&self, pin: Option<SharedPoint>) {
        self.own.send_if_modified(|s| {
            let changed = s.pin != pin;
            s.pin = pin;
            changed
        });
    }

    pub fn members(&self) -> Vec<Member> {
        let shared = self.shared.lock().unwrap();
        let mut list: Vec<(EndpointId, Member)> = shared
            .members
            .iter()
            .filter_map(|(id, r)| {
                let state = r.state.as_ref()?;
                let position = state.pos.map(|[x, y, z, yaw]| Position { x, y, z, yaw });
                let name = if state.name.trim().is_empty() { id.fmt_short().to_string() } else { state.name.clone() };
                let color = state.color.unwrap_or_else(|| default_color(id));
                let target = state.target.clone().filter(SharedPoint::valid);
                let pin = state.pin.clone().filter(SharedPoint::valid);
                Some((*id, Member { name, color, position, target, pin, stale: r.seen.elapsed() > STALE }))
            })
            .collect();
        list.sort_by(|a, b| a.1.name.to_lowercase().cmp(&b.1.name.to_lowercase()).then(a.0.cmp(&b.0)));
        list.into_iter().map(|(_, m)| m).collect()
    }

    pub fn status(&self) -> Status {
        self.shared.lock().unwrap().status.clone()
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

/// Uppercase letters and digits only, so "abcde-12345" and "ABCDE 12345" are the same group.
pub fn normalize_code(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

/// A code is long enough to be hard to guess.
pub fn code_valid(code: &str) -> bool {
    normalize_code(code).len() >= 8
}

/// New random group code such as "K7QPM-XR4TB" (about 49 bits).
pub fn new_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
    let mut bytes = [0u8; 10];
    getrandom::fill(&mut bytes).expect("random numbers");
    let chars: String = bytes.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect();
    format!("{}-{}", &chars[..5], &chars[5..])
}

/// Colour from a "#rrggbb" setting; empty or invalid: automatic.
pub fn parse_color(text: &str) -> Option<[u8; 3]> {
    let hex = text.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

pub fn format_color(c: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

fn default_color(id: &EndpointId) -> [u8; 3] {
    PALETTE[id.as_bytes()[0] as usize % PALETTE.len()]
}

fn group_key(code: &str) -> [u8; 32] {
    blake3::derive_key("scum-minimap 2026-12 group auth v1", normalize_code(code).as_bytes())
}

fn dht_secret(code: &str) -> [u8; 32] {
    blake3::derive_key("scum-minimap 2026-12 group dht v1", normalize_code(code).as_bytes())
}

/// Proof that `from` knows the group code, bound to this pair of members.
fn proof(key: &[u8; 32], from: &EndpointId, to: &EndpointId) -> blake3::Hash {
    let mut h = blake3::Hasher::new_keyed(key);
    h.update(b"hello");
    h.update(from.as_bytes());
    h.update(to.as_bytes());
    h.finalize()
}

fn short_error(e: &anyhow::Error) -> String {
    let s = e.to_string();
    if s.chars().count() > 60 { format!("{}…", s.chars().take(60).collect::<String>()) } else { s }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

struct Ctx {
    endpoint: Endpoint,
    key: [u8; 32],
    shared: Arc<Mutex<Shared>>,
    own: watch::Receiver<State>,
    /// Every member id we know of, shared with peers.
    known: watch::Sender<Vec<EndpointId>>,
    /// Relay URLs from the DHT record, so dialing works without address lookup.
    relays: Mutex<HashMap<EndpointId, RelayUrl>>,
    /// Last dial attempt per member.
    dialed: Mutex<HashMap<EndpointId, Instant>>,
    notify: Notify,
    verbose: bool,
}

fn run(
    settings: Settings,
    shared: Arc<Mutex<Shared>>,
    own: watch::Receiver<State>,
    stop: oneshot::Receiver<()>,
    notify: Notify,
) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().thread_name("group-net").build()?;
    rt.block_on(async move {
        let mut builder = Endpoint::builder(presets::N0).alpns(vec![ALPN.to_vec()]);
        if !settings.relay.trim().is_empty() {
            let url: RelayUrl = settings.relay.trim().parse().context("invalid relay URL")?;
            builder = builder.relay_mode(RelayMode::custom([url]));
        }
        let endpoint = builder.bind().await.context("cannot open network endpoint")?;
        if settings.verbose {
            eprintln!("group: endpoint {}", endpoint.id());
        }
        let ctx = Arc::new(Ctx {
            endpoint: endpoint.clone(),
            key: group_key(&settings.code),
            shared: shared.clone(),
            own,
            known: watch::channel(Vec::new()).0,
            relays: Mutex::new(HashMap::new()),
            dialed: Mutex::new(HashMap::new()),
            notify: notify.clone(),
            verbose: settings.verbose,
        });
        let result = tokio::select! {
            r = accept_loop(ctx.clone()) => r,
            r = discovery_loop(ctx.clone(), dht_secret(&settings.code)) => r,
            r = housekeeping(ctx.clone()) => r,
            _ = stop => Ok(()),
        };
        endpoint.close().await;
        result
    })
}

async fn accept_loop(ctx: Arc<Ctx>) -> Result<()> {
    while let Some(incoming) = ctx.endpoint.accept().await {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let Ok(accepting) = incoming.accept() else { return };
            match accepting.await {
                Ok(conn) => {
                    if let Err(e) = ctx.clone().serve(conn, false).await {
                        if ctx.verbose {
                            eprintln!("group: incoming link ended: {e:#}");
                        }
                    }
                }
                Err(e) => {
                    if ctx.verbose {
                        eprintln!("group: incoming connection failed: {e}");
                    }
                }
            }
        });
    }
    Ok(())
}

impl Ctx {
    fn me(&self) -> EndpointId {
        self.endpoint.id()
    }

    fn connected(&self, id: &EndpointId) -> bool {
        self.shared.lock().unwrap().members.get(id).is_some_and(|r| r.links > 0)
    }

    fn learn(&self, id: EndpointId) {
        if id == self.me() {
            return;
        }
        self.known.send_if_modified(|ids| {
            if ids.contains(&id) {
                false
            } else {
                ids.push(id);
                true
            }
        });
    }

    fn update_status(&self) {
        let mut shared = self.shared.lock().unwrap();
        let n = shared.members.values().filter(|r| r.links > 0).count();
        let status = if n > 0 { Status::Connected(n) } else { Status::Searching };
        if shared.status != status {
            shared.status = status;
            drop(shared);
            (self.notify)();
        }
    }

    /// Connects to a member unless already connected or tried recently.
    fn dial(self: &Arc<Self>, id: EndpointId) {
        if id == self.me() || self.connected(&id) {
            return;
        }
        {
            let mut dialed = self.dialed.lock().unwrap();
            if dialed.get(&id).is_some_and(|t| t.elapsed() < Duration::from_secs(25)) {
                return;
            }
            dialed.insert(id, Instant::now());
        }
        let ctx = self.clone();
        tokio::spawn(async move {
            let mut addr = EndpointAddr::new(id);
            if let Some(url) = ctx.relays.lock().unwrap().get(&id).cloned() {
                addr = addr.with_relay_url(url);
            }
            match tokio::time::timeout(Duration::from_secs(20), ctx.endpoint.connect(addr, ALPN)).await {
                Ok(Ok(conn)) => {
                    if let Err(e) = ctx.clone().serve(conn, true).await {
                        if ctx.verbose {
                            eprintln!("group: link to {} ended: {e:#}", id.fmt_short());
                        }
                    }
                }
                Ok(Err(e)) => {
                    if ctx.verbose {
                        eprintln!("group: cannot reach {}: {e}", id.fmt_short());
                    }
                }
                Err(_) => {
                    if ctx.verbose {
                        eprintln!("group: cannot reach {}: timeout", id.fmt_short());
                    }
                }
            }
        });
    }

    /// Runs one link: handshake, then exchange states and member lists until it closes.
    async fn serve(self: Arc<Self>, conn: Connection, outgoing: bool) -> Result<()> {
        let remote = conn.remote_id();
        let (mut send, mut recv) = if outgoing {
            conn.open_bi().await.context("open stream")?
        } else {
            tokio::time::timeout(Duration::from_secs(15), conn.accept_bi()).await.context("handshake timeout")?.context("accept stream")?
        };
        send.write_all(proof(&self.key, &self.me(), &remote).as_bytes()).await.context("send hello")?;
        let mut theirs = [0u8; 32];
        tokio::time::timeout(Duration::from_secs(15), recv.read_exact(&mut theirs))
            .await
            .context("handshake timeout")?
            .context("read hello")?;
        if blake3::Hash::from_bytes(theirs) != proof(&self.key, &remote, &self.me()) {
            conn.close(1u32.into(), b"wrong group");
            anyhow::bail!("{} is not in this group", remote.fmt_short());
        }
        if self.verbose {
            eprintln!("group: linked with {} ({})", remote.fmt_short(), if outgoing { "out" } else { "in" });
        }
        self.learn(remote);
        {
            let mut shared = self.shared.lock().unwrap();
            let r = shared.members.entry(remote).or_insert(Remote { state: None, seen: Instant::now(), links: 0, was_stale: false });
            r.links += 1;
            r.seen = Instant::now();
        }
        self.update_status();

        let writer = tokio::spawn(write_loop(send, self.own.clone(), self.known.subscribe(), remote));
        let result = self.read_loop(&mut recv, remote).await;
        writer.abort();
        conn.close(0u32.into(), b"bye");
        {
            let mut shared = self.shared.lock().unwrap();
            if let Some(r) = shared.members.get_mut(&remote) {
                r.links = r.links.saturating_sub(1);
            }
        }
        self.update_status();
        (self.notify)();
        result
    }

    async fn read_loop(self: &Arc<Self>, recv: &mut RecvStream, remote: EndpointId) -> Result<()> {
        loop {
            let mut len = [0u8; 4];
            recv.read_exact(&mut len).await?;
            let len = u32::from_be_bytes(len) as usize;
            anyhow::ensure!(len <= MAX_MESSAGE, "message too large");
            let mut buf = vec![0u8; len];
            recv.read_exact(&mut buf).await?;
            let Ok(message) = serde_json::from_slice::<Message>(&buf) else { continue };
            match message {
                Message::State { mut state } => {
                    state.name = state.name.chars().filter(|c| !c.is_control()).take(24).collect();
                    let mut shared = self.shared.lock().unwrap();
                    if let Some(r) = shared.members.get_mut(&remote) {
                        r.state = Some(state);
                        r.seen = Instant::now();
                        r.was_stale = false;
                    }
                    drop(shared);
                    (self.notify)();
                }
                Message::Peers { ids } => {
                    for id in ids.iter().take(32).filter_map(|s| s.parse::<EndpointId>().ok()) {
                        self.learn(id);
                        self.dial(id);
                    }
                }
            }
        }
    }
}

async fn write_frame(send: &mut SendStream, message: &Message) -> Result<()> {
    let body = serde_json::to_vec(message)?;
    send.write_all(&(body.len() as u32).to_be_bytes()).await?;
    send.write_all(&body).await?;
    Ok(())
}

async fn write_loop(
    mut send: SendStream,
    mut own: watch::Receiver<State>,
    mut known: watch::Receiver<Vec<EndpointId>>,
    remote: EndpointId,
) -> Result<()> {
    let peers = |known: &watch::Receiver<Vec<EndpointId>>| Message::Peers {
        ids: known.borrow().iter().filter(|id| **id != remote).map(|id| id.to_string()).collect(),
    };
    let state = own.borrow_and_update().clone();
    write_frame(&mut send, &Message::State { state }).await?;
    let first = peers(&known);
    known.borrow_and_update();
    write_frame(&mut send, &first).await?;
    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.tick().await;
    loop {
        tokio::select! {
            r = own.changed() => {
                r?;
                let state = own.borrow_and_update().clone();
                write_frame(&mut send, &Message::State { state }).await?;
                heartbeat.reset();
            }
            r = known.changed() => {
                r?;
                let message = peers(&known);
                known.borrow_and_update();
                write_frame(&mut send, &message).await?;
            }
            _ = heartbeat.tick() => {
                let state = own.borrow().clone();
                write_frame(&mut send, &Message::State { state }).await?;
            }
        }
    }
}

/// Greys out silent members, forgets long-gone ones and redials known ones.
async fn housekeeping(ctx: Arc<Ctx>) -> Result<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut redial = Instant::now();
    loop {
        tick.tick().await;
        let mut changed = false;
        {
            let mut shared = ctx.shared.lock().unwrap();
            shared.members.retain(|_, r| {
                let keep = r.links > 0 || r.seen.elapsed() < FORGET;
                changed |= !keep;
                keep
            });
            for r in shared.members.values_mut() {
                let stale = r.seen.elapsed() > STALE;
                if stale != r.was_stale {
                    r.was_stale = stale;
                    changed = true;
                }
            }
        }
        if changed {
            (ctx.notify)();
        }
        if redial.elapsed() > Duration::from_secs(30) {
            redial = Instant::now();
            let ids = ctx.known.borrow().clone();
            for id in ids {
                ctx.dial(id);
            }
        }
    }
}

/// One DHT entry: "<endpoint id> <unix time> [relay url]".
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    id: EndpointId,
    time: u64,
    relay: Option<RelayUrl>,
}

impl Entry {
    fn parse(text: &str) -> Option<Entry> {
        let mut parts = text.split_whitespace();
        let id = parts.next()?.parse().ok()?;
        let time = parts.next()?.parse().ok()?;
        let relay = parts.next().and_then(|r| r.parse().ok());
        Some(Entry { id, time, relay })
    }

    fn format(&self) -> String {
        match &self.relay {
            Some(r) => format!("{} {} {}", self.id, self.time, r),
            None => format!("{} {}", self.id, self.time),
        }
    }
}

fn read_entries(packet: &pkarr::SignedPacket) -> Vec<Entry> {
    packet
        .resource_records("_m")
        .filter_map(|rr| match &rr.rdata {
            pkarr::dns::rdata::RData::TXT(txt) => String::try_from(txt.clone()).ok(),
            _ => None,
        })
        .filter_map(|t| Entry::parse(&t))
        .collect()
}

/// Newest entries first, as many as fit into a DHT record (1000 bytes).
fn build_packet(keypair: &pkarr::Keypair, entries: &[Entry], timestamp: pkarr::Timestamp) -> Option<pkarr::SignedPacket> {
    let texts: Vec<String> = entries.iter().map(Entry::format).collect();
    for n in (1..=texts.len().min(12)).rev() {
        let mut builder = pkarr::SignedPacket::builder().timestamp(timestamp);
        let mut ok = true;
        for text in &texts[..n] {
            match (pkarr::dns::Name::new("_m"), pkarr::dns::rdata::TXT::try_from(text.as_str())) {
                (Ok(name), Ok(txt)) => builder = builder.txt(name, txt, 300),
                _ => ok = false,
            }
        }
        if !ok {
            continue;
        }
        if let Ok(packet) = builder.sign(keypair) {
            return Some(packet);
        }
    }
    None
}

/// Merges what the DHT knows with ourselves: drops old entries and our own old one.
fn merge_entries(found: Vec<Entry>, me: Entry, now: u64) -> Vec<Entry> {
    let mut by_id: HashMap<EndpointId, Entry> = HashMap::new();
    for e in found.into_iter().filter(|e| e.id != me.id && now.saturating_sub(e.time) < ENTRY_MAX_AGE && e.time <= now + 300) {
        match by_id.get(&e.id) {
            Some(old) if old.time >= e.time => {}
            _ => {
                by_id.insert(e.id, e);
            }
        }
    }
    let mut list: Vec<Entry> = by_id.into_values().collect();
    list.sort_by(|a, b| b.time.cmp(&a.time));
    list.insert(0, me);
    list
}

/// Finds members through the DHT record of the group and keeps our entry in it.
async fn discovery_loop(ctx: Arc<Ctx>, secret: [u8; 32]) -> Result<()> {
    let keypair = pkarr::Keypair::from_secret_key(&secret);
    let client = pkarr::Client::builder().build().context("DHT client")?;
    // Wait briefly for a home relay so others can reach us through it.
    let _ = tokio::time::timeout(Duration::from_secs(8), ctx.endpoint.online()).await;
    {
        let mut shared = ctx.shared.lock().unwrap();
        if shared.status == Status::Starting {
            shared.status = Status::Searching;
        }
    }
    (ctx.notify)();
    loop {
        // A member whose clock runs ahead may have stamped the record in our
        // future; ours must still be newer or the DHT rejects it.
        let mut timestamp = pkarr::Timestamp::now();
        let found = match client.resolve(&keypair.public_key(), pkarr::ResolvePolicy::NetworkOnly).await {
            Ok(packet) => {
                if packet.timestamp() >= timestamp {
                    timestamp = packet.timestamp() + 1;
                }
                read_entries(&packet)
            }
            Err(e) => {
                if ctx.verbose {
                    eprintln!("group: DHT lookup: {e}");
                }
                Vec::new()
            }
        };
        let now = now_secs();
        let relay = ctx.endpoint.addr().relay_urls().next().cloned();
        let me = Entry { id: ctx.me(), time: now, relay };
        let entries = merge_entries(found, me, now);
        for e in entries.iter().skip(1) {
            if let Some(url) = &e.relay {
                ctx.relays.lock().unwrap().insert(e.id, url.clone());
            }
            ctx.learn(e.id);
            ctx.dial(e.id);
        }
        if let Some(packet) = build_packet(&keypair, &entries, timestamp) {
            match client.publish(&packet).await {
                Ok(_) => {
                    if ctx.verbose {
                        eprintln!("group: DHT entry published ({} members listed)", entries.len());
                    }
                }
                Err(e) => {
                    if ctx.verbose {
                        eprintln!("group: DHT publish: {e}");
                    }
                }
            }
        }
        let alone = !ctx.shared.lock().unwrap().members.values().any(|r| r.links > 0);
        let mut jitter = [0u8; 1];
        let _ = getrandom::fill(&mut jitter);
        let base = if alone { 20 } else { 150 };
        tokio::time::sleep(Duration::from_secs(base + jitter[0] as u64 % 20)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes() {
        let c = new_code();
        assert_eq!(c.len(), 11);
        assert!(code_valid(&c));
        assert_eq!(normalize_code("ab cd-ef12 34"), "ABCDEF1234");
        assert_eq!(group_key("abcde-fghij"), group_key("ABCDEFGHIJ"));
        assert!(!code_valid("abc"));
    }

    #[test]
    fn colors() {
        assert_eq!(parse_color("#ff8000"), Some([255, 128, 0]));
        assert_eq!(parse_color(""), None);
        assert_eq!(format_color([255, 128, 0]), "#ff8000");
    }

    #[test]
    fn entries_fit_and_merge() {
        let ids: Vec<EndpointId> = (0..15).map(|_| iroh::SecretKey::generate().public()).collect();
        let relay: RelayUrl = "https://euc1-1.relay.n0.iroh-canary.iroh.link./".parse().unwrap();
        let now = 1_000_000;
        let found: Vec<Entry> = ids[1..].iter().enumerate().map(|(i, id)| Entry { id: *id, time: now - i as u64 * 10, relay: Some(relay.clone()) }).collect();
        let mut with_old = found.clone();
        with_old.push(Entry { id: ids[2], time: now - 5000, relay: None });
        with_old.push(Entry { id: ids[0], time: now - 50, relay: None });
        let me = Entry { id: ids[0], time: now, relay: Some(relay.clone()) };
        let merged = merge_entries(with_old, me.clone(), now);
        assert_eq!(merged[0], me);
        assert_eq!(merged.len(), 15);
        assert_eq!(merged.iter().filter(|e| e.id == ids[0]).count(), 1);
        let keypair = pkarr::Keypair::from_secret_key(&dht_secret("TESTGROUP1"));
        let packet = build_packet(&keypair, &merged, pkarr::Timestamp::now()).expect("packet");
        let back = read_entries(&packet);
        assert!(back.len() >= 5, "only {} entries fit", back.len());
        eprintln!("{} of {} entries fit into the DHT record", back.len(), merged.len());
        assert_eq!(back[0], me);
    }

    /// Two members in one process, connected over loopback without DHT or relays.
    #[test]
    fn two_members_exchange_positions() {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let make = |name: &str, code: &str| {
                let name = name.to_string();
                let code = code.to_string();
                async move {
                    let endpoint = Endpoint::builder(presets::Minimal)
                        .relay_mode(RelayMode::Disabled)
                        .alpns(vec![ALPN.to_vec()])
                        .bind()
                        .await
                        .unwrap();
                    let (own_tx, own) = watch::channel(State { name, color: None, pos: None, target: None, pin: None });
                    let notify: Notify = Arc::new(|| {});
                    let ctx = Arc::new(Ctx {
                        endpoint,
                        key: group_key(&code),
                        shared: Arc::new(Mutex::new(Shared { members: HashMap::new(), status: Status::Searching })),
                        own,
                        known: watch::channel(Vec::new()).0,
                        relays: Mutex::new(HashMap::new()),
                        dialed: Mutex::new(HashMap::new()),
                        notify,
                        verbose: true,
                    });
                    tokio::spawn(accept_loop(ctx.clone()));
                    (ctx, own_tx)
                }
            };
            let (a, a_own) = make("Alice", "GROUP-ONE11").await;
            let (b, _b_own) = make("Bob", "GROUP-ONE11").await;
            let (c, _c_own) = make("Mallory", "OTHER-GROUP").await;
            a_own.send_modify(|s| s.pos = Some([1.0, 2.0, 3.0, 90.0]));
            // b dials a directly by address.
            let addr = a.endpoint.addr();
            let conn = b.endpoint.connect(addr.clone(), ALPN).await.unwrap();
            tokio::spawn(b.clone().serve(conn, true));
            let conn = c.endpoint.connect(addr, ALPN).await.unwrap();
            let wrong = tokio::spawn(c.clone().serve(conn, true));
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let got = b.shared.lock().unwrap().members.get(&a.me()).and_then(|r| r.state.clone());
                if got.as_ref().is_some_and(|s| s.pos.is_some()) {
                    assert_eq!(got.unwrap().name, "Alice");
                    break;
                }
                assert!(Instant::now() < deadline, "no state received");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            a_own.send_modify(|s| {
                s.pos = Some([5.0, 6.0, 7.0, 180.0]);
                s.pin = Some(SharedPoint::new((0.25, 0.75), "Treffpunkt"));
            });
            loop {
                let state = b.shared.lock().unwrap().members.get(&a.me()).and_then(|r| r.state.clone());
                if state.as_ref().is_some_and(|s| s.pos == Some([5.0, 6.0, 7.0, 180.0]) && s.pin.as_ref().is_some_and(|p| p.name == "Treffpunkt")) {
                    break;
                }
                assert!(Instant::now() < deadline, "update not received");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(a.shared.lock().unwrap().members.get(&b.me()).is_some_and(|r| r.links == 1));
            // The member with the wrong code is rejected on both sides.
            assert!(wrong.await.unwrap().is_err());
            assert!(a.shared.lock().unwrap().members.get(&c.me()).is_none_or(|r| r.links == 0));
            assert!(c.shared.lock().unwrap().members.get(&a.me()).is_none_or(|r| r.state.is_none()));
        });
    }
}
