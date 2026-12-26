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
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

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
/// Seconds between DHT lookups while alone: quick at first, then steady.
const ALONE_DELAYS: [u64; 4] = [5, 10, 20, 30];
/// Seconds between DHT lookups while connected (others find us through our peers too).
const CONNECTED_DELAY: u64 = 150;
/// Known members are redialed this often (each at most every DIAL_COOLDOWN).
const REDIAL: Duration = Duration::from_secs(10);
const DIAL_COOLDOWN: Duration = Duration::from_secs(25);
/// A member id that was neither connected nor seen in the DHT for this long is dropped.
const PRUNE: Duration = Duration::from_secs(10 * 60);
/// Waits after a failed network start: 5 s, doubling up to a minute.
const RESTART_MIN: u64 = 5;
const RESTART_MAX: u64 = 60;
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
    /// How we call this group in our own status lines ("Gruppe", "Clan", …).
    pub label: String,
    pub name: String,
    /// None: colour picked from the member id.
    pub color: Option<[u8; 3]>,
    /// Self-hosted iroh relay (https://…); empty: public relays.
    pub relay: String,
    /// Where our network key is kept, so we keep the same member id across
    /// restarts and the others reconnect without the DHT. None: new id each start.
    pub key_file: Option<PathBuf>,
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
    /// Online, waiting for other members; Some: what is going wrong meanwhile.
    Searching(Option<String>),
    /// Connected to this many members.
    Connected(usize),
    Error(String),
}

impl Status {
    pub fn label(&self) -> String {
        self.label_for("Gruppe")
    }

    /// Status line for the group we call `group`.
    pub fn label_for(&self, group: &str) -> String {
        match self {
            Status::Starting => format!("{group}: verbinde …"),
            Status::Searching(None) => format!("{group}: suche Mitglieder"),
            Status::Searching(Some(why)) => format!("{group}: suche Mitglieder ({why})"),
            Status::Connected(1) => format!("{group}: 1 Mitglied verbunden"),
            Status::Connected(n) => format!("{group}: {n} Mitglieder verbunden"),
            Status::Error(e) => format!("{group}: Fehler ({e})"),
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
    stop: watch::Sender<bool>,
    pub settings: Settings,
}

impl Group {
    pub fn start(settings: Settings, notify: Notify) -> Group {
        let shared = Arc::new(Mutex::new(Shared { members: HashMap::new(), status: Status::Starting }));
        let state = State { name: settings.name.clone(), color: settings.color, pos: None, target: None, pin: None };
        let (own, own_rx) = watch::channel(state);
        let (stop, stop_rx) = watch::channel(false);
        let thread_shared = shared.clone();
        let thread_settings = settings.clone();
        let spawned = std::thread::Builder::new().name("group".into()).spawn(move || {
            let shared = thread_shared.clone();
            let notify_err = notify.clone();
            if let Err(e) = supervise(thread_settings, thread_shared, own_rx, stop_rx, notify) {
                eprintln!("group: {e:#}");
                shared.lock().unwrap().status = Status::Error(short_error(&e));
                notify_err();
            }
        });
        if let Err(e) = spawned {
            shared.lock().unwrap().status = Status::Error(e.to_string());
        }
        Group { shared, own, stop, settings }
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
        let _ = self.stop.send(true);
    }
}

/// One group in the members card of the full map.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupCard {
    /// "Clan: 2 Mitglieder verbunden".
    pub status: String,
    /// Indices into the merged member list.
    pub members: Vec<usize>,
}

/// Merges the members of all our groups into one list to draw and one card per
/// group. Someone who is in two of our groups shows up once on the map (same
/// name and same position, or one copy greyed out) but in both cards.
pub fn merge_groups(groups: Vec<(String, Vec<Member>)>) -> (Vec<Member>, Vec<GroupCard>) {
    let mut all: Vec<Member> = Vec::new();
    let mut cards = Vec::new();
    for (status, members) in groups {
        let mut indices = Vec::new();
        for m in members {
            // Two members of the same group are two people, even with the same name.
            let same = all.iter().enumerate().position(|(i, o)| {
                !indices.contains(&i) && o.name.to_lowercase() == m.name.to_lowercase() && (o.position == m.position || o.stale || m.stale)
            });
            let i = match same {
                Some(i) => {
                    if all[i].stale && !m.stale {
                        all[i] = m;
                    }
                    i
                }
                _ => {
                    all.push(m);
                    all.len() - 1
                }
            };
            indices.push(i);
        }
        cards.push(GroupCard { status, members: indices });
    }
    (all, cards)
}

/// Uppercase letters and digits only, so "abcde-12345" and "ABCDE 12345" are the same group.
pub fn normalize_code(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

/// Where our network key for the group with `code` is kept: one key per group,
/// because each group runs its own endpoint and an id must not be online twice.
pub fn key_file(config_dir: &Path, code: &str) -> PathBuf {
    let hash = blake3::derive_key("scum-minimap 2026-12 group key file v1", normalize_code(code).as_bytes());
    let name: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
    config_dir.join("group-keys").join(name)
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
    /// When each known id was last connected or seen in the DHT (for pruning).
    alive: Mutex<HashMap<EndpointId, Instant>>,
    /// Relay URLs from the DHT record, so dialing works without address lookup.
    relays: Mutex<HashMap<EndpointId, RelayUrl>>,
    /// Last dial attempt per member.
    dialed: Mutex<HashMap<EndpointId, Instant>>,
    /// Wakes the DHT loop at once, e.g. when the last link dropped.
    rediscover: tokio::sync::Notify,
    /// Why the DHT lookup or publish failed last time (None: it worked).
    dht_problem: Mutex<Option<String>>,
    notify: Notify,
    verbose: bool,
}

impl Ctx {
    fn new(endpoint: Endpoint, key: [u8; 32], shared: Arc<Mutex<Shared>>, own: watch::Receiver<State>, notify: Notify, verbose: bool) -> Ctx {
        Ctx {
            endpoint,
            key,
            shared,
            own,
            known: watch::channel(Vec::new()).0,
            alive: Mutex::new(HashMap::new()),
            relays: Mutex::new(HashMap::new()),
            dialed: Mutex::new(HashMap::new()),
            rediscover: tokio::sync::Notify::new(),
            dht_problem: Mutex::new(None),
            notify,
            verbose,
        }
    }
}

/// Our network key from `path`, created on first use. Any problem: a new key for this run.
fn load_or_create_key(path: &Path, verbose: bool) -> iroh::SecretKey {
    if let Ok(text) = std::fs::read_to_string(path) {
        let hex = text.trim();
        if hex.len() == 64 {
            let mut bytes = [0u8; 32];
            if hex
                .as_bytes()
                .chunks(2)
                .zip(bytes.iter_mut())
                .all(|(pair, b)| std::str::from_utf8(pair).ok().and_then(|p| u8::from_str_radix(p, 16).ok()).map(|v| *b = v).is_some())
            {
                return iroh::SecretKey::from_bytes(&bytes);
            }
        }
        eprintln!("group: ignoring unreadable key file {}", path.display());
    }
    let key = iroh::SecretKey::generate();
    let hex: String = key.to_bytes().iter().map(|b| format!("{b:02x}")).collect();
    if let Err(e) = write_private(path, &hex) {
        eprintln!("group: cannot save key to {}: {e}", path.display());
    } else if verbose {
        eprintln!("group: new member key saved to {}", path.display());
    }
    key
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(text.as_bytes())
}

/// Runs the group until it is left; restarts the network after failures.
fn supervise(settings: Settings, shared: Arc<Mutex<Shared>>, own: watch::Receiver<State>, mut stop: watch::Receiver<bool>, notify: Notify) -> Result<()> {
    // A broken relay URL does not heal by retrying.
    let relay: Option<RelayUrl> = if settings.relay.trim().is_empty() { None } else { Some(settings.relay.trim().parse().context("invalid relay URL")?) };
    let secret = settings.key_file.as_deref().map(|p| load_or_create_key(p, settings.verbose));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().thread_name("group-net").build()?;
    rt.block_on(async move {
        let mut wait = RESTART_MIN;
        loop {
            let started = Instant::now();
            let result = run(&settings, relay.clone(), secret.clone(), shared.clone(), own.clone(), stop.clone(), notify.clone()).await;
            if *stop.borrow() {
                return Ok(());
            }
            let e = result.err().unwrap_or_else(|| anyhow::anyhow!("network stopped"));
            eprintln!("group: {e:#}; retrying in {wait} s");
            {
                let mut shared = shared.lock().unwrap();
                shared.members.clear();
                shared.status = Status::Error(format!("{}, neuer Versuch in {wait} s", short_error(&e)));
            }
            notify();
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                _ = stop.wait_for(|s| *s) => return Ok(()),
            }
            // A run that lasted a while was a fresh failure, not the same one again.
            wait = if started.elapsed() > Duration::from_secs(300) { RESTART_MIN } else { (wait * 2).min(RESTART_MAX) };
            shared.lock().unwrap().status = Status::Starting;
            notify();
        }
    })
}

/// One network session; returns only on failure or when `stop` is set.
async fn run(
    settings: &Settings,
    relay: Option<RelayUrl>,
    secret: Option<iroh::SecretKey>,
    shared: Arc<Mutex<Shared>>,
    own: watch::Receiver<State>,
    mut stop: watch::Receiver<bool>,
    notify: Notify,
) -> Result<()> {
    let mut builder = Endpoint::builder(presets::N0).alpns(vec![ALPN.to_vec()]);
    if let Some(url) = relay {
        builder = builder.relay_mode(RelayMode::custom([url]));
    }
    if let Some(secret) = secret {
        builder = builder.secret_key(secret);
    }
    let endpoint = builder.bind().await.context("cannot open network endpoint")?;
    if settings.verbose {
        eprintln!("group: endpoint {}", endpoint.id());
    }
    let ctx = Arc::new(Ctx::new(endpoint.clone(), group_key(&settings.code), shared, own, notify, settings.verbose));
    let result = tokio::select! {
        r = accept_loop(ctx.clone()) => r,
        r = discovery_loop(ctx.clone(), dht_secret(&settings.code)) => r,
        r = housekeeping(ctx.clone()) => r,
        _ = stop.wait_for(|s| *s) => Ok(()),
    };
    endpoint.close().await;
    result
}

async fn accept_loop(ctx: Arc<Ctx>) -> Result<()> {
    while let Some(incoming) = ctx.endpoint.accept().await {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let Ok(accepting) = incoming.accept() else {
                return;
            };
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

    fn alone(&self) -> bool {
        !self.shared.lock().unwrap().members.values().any(|r| r.links > 0)
    }

    /// Remembers a member id. `fresh`: it is alive now (DHT entry or link), which
    /// keeps it from being pruned; ids passed on by peers only count when new.
    fn learn(&self, id: EndpointId, fresh: bool) {
        if id == self.me() {
            return;
        }
        {
            let mut alive = self.alive.lock().unwrap();
            if fresh || !alive.contains_key(&id) {
                alive.insert(id, Instant::now());
            }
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
        let status = if n > 0 { Status::Connected(n) } else { Status::Searching(self.dht_problem.lock().unwrap().clone()) };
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
            if dialed.get(&id).is_some_and(|t| t.elapsed() < DIAL_COOLDOWN) {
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
        self.learn(remote, true);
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
        // Redial soon (a restarted member keeps its id) and look in the DHT at
        // once if we are alone now (it may have come back with a new id).
        self.alive.lock().unwrap().insert(remote, Instant::now());
        self.dialed.lock().unwrap().remove(&remote);
        if self.alone() {
            self.rediscover.notify_one();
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
            let Ok(message) = serde_json::from_slice::<Message>(&buf) else {
                continue;
            };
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
                        self.learn(id, false);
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
        if redial.elapsed() >= REDIAL {
            redial = Instant::now();
            prune(&ctx);
            let ids = ctx.known.borrow().clone();
            for id in ids {
                ctx.dial(id);
            }
        }
    }
}

/// Drops member ids that are gone for good (old sessions, members who left).
fn prune(ctx: &Ctx) {
    let dead: Vec<EndpointId> = {
        let alive = ctx.alive.lock().unwrap();
        ctx.known.borrow().iter().filter(|id| !ctx.connected(id) && alive.get(*id).is_none_or(|t| t.elapsed() > PRUNE)).copied().collect()
    };
    if dead.is_empty() {
        return;
    }
    if ctx.verbose {
        eprintln!("group: forgetting {} silent member id(s)", dead.len());
    }
    ctx.known.send_if_modified(|ids| {
        let before = ids.len();
        ids.retain(|id| !dead.contains(id));
        ids.len() != before
    });
    for id in &dead {
        ctx.alive.lock().unwrap().remove(id);
        ctx.dialed.lock().unwrap().remove(id);
        ctx.relays.lock().unwrap().remove(id);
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
    for e in found.into_iter().filter(|e| e.id != me.id && now.saturating_sub(e.time) < ENTRY_MAX_AGE && e.time <= now + ENTRY_MAX_AGE) {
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
            shared.status = Status::Searching(None);
        }
    }
    (ctx.notify)();
    let mut round = 0usize;
    loop {
        let problem = discover_once(&ctx, &client, &keypair).await;
        if let (Some((_, detail)), true) = (&problem, ctx.verbose) {
            eprintln!("group: {detail}");
        }
        *ctx.dht_problem.lock().unwrap() = problem.map(|(label, _)| label.to_string());
        ctx.update_status();
        (ctx.notify)();
        let mut jitter = [0u8; 1];
        let _ = getrandom::fill(&mut jitter);
        let delay = if ctx.alone() {
            let d = ALONE_DELAYS[round.min(ALONE_DELAYS.len() - 1)];
            round += 1;
            Duration::from_millis(d * 1000 + jitter[0] as u64 * 20)
        } else {
            Duration::from_secs(CONNECTED_DELAY + jitter[0] as u64 % 20)
        };
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = ctx.rediscover.notified() => {
                if ctx.verbose {
                    eprintln!("group: alone now, searching again");
                }
                round = 0;
            }
        }
    }
}

/// One DHT round: read the group record, dial everyone in it, add ourselves.
/// Returns what went wrong, if anything: (status text, log detail).
async fn discover_once(ctx: &Arc<Ctx>, client: &pkarr::Client, keypair: &pkarr::Keypair) -> Option<(&'static str, String)> {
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
        // Nobody has written the record yet (or it expired): start it.
        Err(pkarr::errors::ResolveError::NotFound) => Vec::new(),
        // Lookup failed: writing now would replace the record with only us,
        // hiding everyone in it. Try again soon instead.
        Err(e) => return Some(("DHT nicht erreichbar", format!("DHT lookup failed: {e}"))),
    };
    let now = now_secs();
    let relay = ctx.endpoint.addr().relay_urls().next().cloned();
    let me = Entry { id: ctx.me(), time: now, relay };
    let entries = merge_entries(found, me, now);
    for e in entries.iter().skip(1) {
        if let Some(url) = &e.relay {
            ctx.relays.lock().unwrap().insert(e.id, url.clone());
        }
        ctx.learn(e.id, true);
        ctx.dial(e.id);
    }
    let packet = build_packet(keypair, &entries, timestamp)?;
    match client.publish(&packet).await {
        Ok(_) => {
            if ctx.verbose {
                eprintln!("group: DHT entry published ({} members listed)", entries.len());
            }
            None
        }
        Err(e) => Some(("DHT-Eintrag fehlgeschlagen", format!("DHT publish failed: {e}"))),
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
        let dir = Path::new("/cfg");
        assert_eq!(key_file(dir, "abcde-fghij"), key_file(dir, "ABCDEFGHIJ"));
        assert_ne!(key_file(dir, "ABCDEFGHIJ"), key_file(dir, "ABCDEFGHIK"));
    }

    #[test]
    fn key_survives_restart() {
        let dir = std::env::temp_dir().join(format!("scum-minimap-key-test-{}", std::process::id()));
        let path = dir.join("sub/group-key");
        let first = load_or_create_key(&path, false);
        let second = load_or_create_key(&path, false);
        assert_eq!(first.public(), second.public());
        std::fs::write(&path, "garbage").unwrap();
        let third = load_or_create_key(&path, false);
        assert_ne!(first.public(), third.public());
        assert_eq!(load_or_create_key(&path, false).public(), third.public());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_person_in_two_groups_drawn_once() {
        let m = |name: &str, x: f64, stale: bool| Member {
            name: name.into(),
            color: PALETTE[0],
            position: Some(Position { x, y: 0.0, z: 0.0, yaw: 0.0 }),
            target: None,
            pin: None,
            stale,
        };
        let (all, cards) = merge_groups(vec![
            ("Clan".into(), vec![m("Anna", 1.0, false), m("Bob", 2.0, false), m("Bob", 3.0, false)]),
            ("Freunde".into(), vec![m("anna", 1.0, false), m("Bob", 9.0, true), m("Carl", 4.0, false)]),
        ]);
        // Anna in both groups, the stale Bob copy joins a Bob, Carl is new.
        assert_eq!(all.len(), 4);
        assert_eq!(cards[0].members, [0, 1, 2]);
        assert_eq!(cards[1].members, [0, 1, 3]);
        assert!(!all[1].stale);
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
                    let shared = Arc::new(Mutex::new(Shared { members: HashMap::new(), status: Status::Searching(None) }));
                    let ctx = Arc::new(Ctx::new(endpoint, group_key(&code), shared, own, notify, true));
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
