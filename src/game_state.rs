//! Tells whether SCUM is in a running game (single or multiplayer) or in its
//! main menu, by following the Unreal Engine log SCUM writes (`SCUM.log`).
//!
//! The line parsing below is platform independent. Only finding the log
//! (`log_path`) and checking for the game process (`game_running`) differ
//! between Linux (Proton prefix) and a future Windows build.

use crate::app::{AppEvent, EventSender};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Where SCUM is, as far as its log tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scene {
    /// Main menu (or the loading screen before it).
    Menu,
    /// A map is loaded: single player or on a server.
    Game,
}

/// A fresh log without any map line yet counts as "menu" this long; after
/// that the state is unknown, so a SCUM that logs no map loads at all still
/// gets its minimap (shown as before this feature).
const STARTUP_GRACE: Duration = Duration::from_secs(180);

/// Map names that are not the game world.
const MENU_WORDS: [&str; 6] = ["menu", "entry", "frontend", "lobby", "startup", "splash"];

/// Reads one log line. `Some` when the line says which map (or game mode)
/// is now loaded, with the name that decided it.
pub fn classify(line: &str) -> Option<(Scene, String)> {
    let lower = line.to_ascii_lowercase();
    // Back to the default map after leaving a server or a failed connection.
    if lower.contains("browse:") && (lower.contains("?closed") || lower.contains("?failed")) {
        return Some((Scene::Menu, "Verbindung beendet".into()));
    }
    let url = after(&lower, "loadmap:")
        .or_else(|| after(&lower, "loadmap("))
        .or_else(|| after(&lower, "bringing world "))
        .or_else(|| after(&lower, "browse:"))?;
    let name = map_name(url)?;
    // Seamless travel passes through a transition map: says nothing.
    if name.contains("transition") {
        return None;
    }
    let scene = if MENU_WORDS.iter().any(|w| name.contains(w)) { Scene::Menu } else { Scene::Game };
    Some((scene, name))
}

fn after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    text.find(marker).map(|i| text[i + marker.len()..].trim_start())
}

/// `/Game/ConZ_Files/Maps/ConZ/ConZ?Name=x` or `1.2.3.4:7777//Game/Maps/MainMenu`
/// or `/Game/Maps/MainMenu.MainMenu up for play` → the map's own name.
fn map_name(url: &str) -> Option<String> {
    let url = url.split([' ', '?', ')', '"', '\'']).next()?;
    // Only paths into the game's content are maps (not "Browse: 1.2.3.4").
    if !url.contains("/game/") && !url.contains("/maps/") {
        return None;
    }
    let last = url.rsplit('/').next()?;
    let name = last.split('.').next()?.trim();
    if name.is_empty() { None } else { Some(name.to_string()) }
}

/// Follows the log file as SCUM writes it.
pub struct LogWatch {
    path: Option<PathBuf>,
    id: Option<FileId>,
    offset: u64,
    partial: String,
    scene: Option<Scene>,
    last_line: String,
    /// When the current log began without a map line so far.
    fresh_since: Option<Instant>,
    looked: Option<Instant>,
    /// Time settings named in the log (kept across SCUM starts).
    time: crate::clock::TimeSettings,
    /// SCUM logged the line that comes with a look at the watch.
    glance: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileId(u64, u64);

/// Never read more than this of an old log at start (the state is near the end).
const MAX_BACKLOG: u64 = 8 << 20;

impl LogWatch {
    pub fn new() -> LogWatch {
        LogWatch { path: None, id: None, offset: 0, partial: String::new(), scene: None, last_line: String::new(), fresh_since: None, looked: None, time: Default::default(), glance: false }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Time speed, sunrise and sunset as far as the log named them.
    pub fn time(&self) -> crate::clock::TimeSettings {
        self.time
    }

    /// Whether the player looked at the watch since the last call.
    pub fn take_glance(&mut self) -> bool {
        std::mem::take(&mut self.glance)
    }

    /// The log line that decided the current state.
    pub fn last_line(&self) -> &str {
        &self.last_line
    }

    /// Reads what SCUM appended and returns the current state
    /// (`None`: unknown, show the minimap as before).
    pub fn poll(&mut self) -> Option<Scene> {
        if self.looked.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
            self.looked = Some(Instant::now());
            // The running game's own prefix wins; it can change between starts.
            if let Some(found) = log_path() {
                if self.path.as_ref() != Some(&found) {
                    self.path = Some(found);
                    self.id = None;
                }
            }
        }
        let path = self.path.clone()?;
        let Ok(meta) = std::fs::metadata(&path) else {
            // Removed (SCUM rotates it at start): look again.
            self.path = None;
            self.id = None;
            self.looked = None;
            return self.state();
        };
        let id = file_id(&meta);
        let backlog = self.id.is_none();
        if Some(id) != self.id || meta.len() < self.offset {
            // A new SCUM start wrote a new log.
            let first = self.id.is_none();
            self.id = Some(id);
            self.scene = None;
            self.last_line.clear();
            self.partial.clear();
            self.offset = if first { meta.len().saturating_sub(MAX_BACKLOG) } else { 0 };
            let created = meta.created().ok().and_then(|c| SystemTime::now().duration_since(c).ok());
            self.fresh_since = match (first, created) {
                (false, _) => Some(Instant::now()),
                (true, Some(age)) if age < STARTUP_GRACE => Instant::now().checked_sub(age),
                _ => None,
            };
        }
        if meta.len() > self.offset {
            self.read_new(&path, meta.len());
            if backlog {
                // Old looks at the watch are long over.
                self.glance = false;
            }
        }
        self.state()
    }

    fn state(&self) -> Option<Scene> {
        if self.scene.is_some() {
            return self.scene;
        }
        // Started but no map yet: SCUM is still loading into its menu.
        match self.fresh_since {
            Some(t) if t.elapsed() < STARTUP_GRACE => Some(Scene::Menu),
            _ => None,
        }
    }

    fn read_new(&mut self, path: &Path, len: u64) {
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut file) = std::fs::File::open(path) else { return };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut bytes = Vec::with_capacity((len - self.offset) as usize);
        let Ok(n) = file.take(len - self.offset).read_to_end(&mut bytes) else { return };
        self.offset += n as u64;
        // UE writes UTF-8 (sometimes UTF-16 with a BOM): drop NULs so both read.
        bytes.retain(|&b| b != 0);
        self.partial.push_str(&String::from_utf8_lossy(&bytes));
        let Some(end) = self.partial.rfind('\n') else { return };
        let complete: String = self.partial.drain(..=end).collect();
        for line in complete.lines() {
            if crate::watch::is_glance_line(line) {
                self.glance = true;
                continue;
            }
            if line.contains("[[scum.") {
                self.time.apply_line(line);
                continue;
            }
            // SCUM quit: its last line says nothing about a running game.
            if line.to_ascii_lowercase().contains("log file closed") {
                self.scene = None;
                self.fresh_since = None;
                self.last_line = line.trim().chars().take(200).collect();
                continue;
            }
            if let Some((scene, _)) = classify(line) {
                self.scene = Some(scene);
                self.last_line = line.trim().chars().take(200).collect();
            }
        }
    }
}

#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> FileId {
    use std::os::unix::fs::MetadataExt;
    FileId(meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_id(meta: &std::fs::Metadata) -> FileId {
    let created = meta.created().ok().and_then(|c| c.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as u64);
    FileId(created, 0)
}

/// Watches the log in its own thread and reports every change of state.
pub fn start(tx: EventSender, verbose: bool) {
    std::thread::spawn(move || {
        let mut watch = LogWatch::new();
        let mut last: Option<Option<Scene>> = None;
        let mut time = crate::clock::TimeSettings::default();
        let mut announced = false;
        loop {
            // Decided by the log alone: under Proton the game process is not
            // always recognisable (h3adbang3r's test of 0.3.12). After SCUM
            // quits, its "Log file closed" line makes the state unknown.
            let state = watch.poll();
            if !announced && watch.path().is_some() {
                eprintln!("game state: following {}", watch.path().unwrap().display());
                announced = true;
            }
            if watch.take_glance() {
                crate::watch::glance(&tx);
            }
            if watch.time() != time {
                time = watch.time();
                if verbose {
                    eprintln!("game state: time settings {time:?}");
                }
                if tx.send(AppEvent::TimeSettings(time)).is_err() {
                    return;
                }
            }
            if last != Some(state) {
                if verbose || last.is_some() {
                    let what = match state {
                        Some(Scene::Game) => "in game",
                        Some(Scene::Menu) => "main menu",
                        None => "unknown (minimap shown as usual)",
                    };
                    eprintln!("game state: {what} {}", if watch.last_line().is_empty() { String::new() } else { format!("({})", watch.last_line()) });
                }
                last = Some(state);
                if tx.send(AppEvent::Scene(state)).is_err() {
                    return;
                }
            }
            // Often enough to catch the watch message while it shows.
            std::thread::sleep(Duration::from_millis(250));
        }
    });
}

#[cfg(not(windows))]
const LOG_IN_PREFIX: &str = "drive_c/users/steamuser/AppData/Local/SCUM/Saved/Logs/SCUM.log";

/// SCUM's log: in the prefix of the running game (STEAM_COMPAT_DATA_PATH
/// may point anywhere, e.g. a custom compatdata folder), otherwise the most
/// recently written one in any Steam library.
#[cfg(not(windows))]
pub fn log_path() -> Option<PathBuf> {
    if let Some(p) = game_process().and_then(|g| g.prefix).map(|pfx| pfx.join(LOG_IN_PREFIX)).filter(|p| p.exists()) {
        return Some(p);
    }
    steam_libraries()
        .into_iter()
        .map(|l| l.join("steamapps/compatdata/513710/pfx").join(LOG_IN_PREFIX))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .max_by_key(|(m, _)| *m)
        .map(|(_, p)| p)
}

#[cfg(windows)]
pub fn log_path() -> Option<PathBuf> {
    let p = dirs::data_local_dir()?.join("SCUM/Saved/Logs/SCUM.log");
    p.exists().then_some(p)
}

/// The Steam library folders (the default one and those in libraryfolders.vdf).
#[cfg(not(windows))]
pub fn steam_libraries() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else { return Vec::new() };
    let mut libraries = vec![home.join(".local/share/Steam"), home.join(".steam/steam")];
    for root in libraries.clone() {
        if let Ok(vdf) = std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) {
            for line in vdf.lines() {
                let parts: Vec<&str> = line.split('"').collect();
                if parts.len() >= 4 && parts[1] == "path" {
                    libraries.push(parts[3].replace("\\\\", "/").into());
                }
            }
        }
    }
    libraries
}

/// The running SCUM game process.
#[derive(Debug)]
pub struct GameProcess {
    pub pid: u32,
    pub name: String,
    /// Its Wine prefix (`.../pfx`), from STEAM_COMPAT_DATA_PATH or WINEPREFIX.
    #[cfg_attr(windows, allow(dead_code))]
    pub prefix: Option<PathBuf>,
}

/// Whether SCUM's game process runs.
#[cfg(not(windows))]
pub fn game_running() -> bool {
    use std::sync::Mutex;
    // Checking the last pid is cheap; scan /proc only when it is gone.
    static LAST: Mutex<Option<u32>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pid) = *last {
        if is_game(pid).is_some() {
            return true;
        }
    }
    *last = game_process().map(|g| g.pid);
    last.is_some()
}

#[cfg(not(windows))]
pub fn game_process() -> Option<GameProcess> {
    let me = std::process::id();
    let dir = std::fs::read_dir("/proc").ok()?;
    let mut found: Option<GameProcess> = None;
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        if pid == me {
            continue;
        }
        let Some((name, by_comm)) = is_game(pid) else { continue };
        let prefix = wine_prefix(pid);
        let better = match &found {
            None => true,
            // Prefer the game's own process (matched by name) with a known prefix.
            Some(f) => (by_comm, prefix.is_some()) > (f.name.to_ascii_lowercase().starts_with("scum-win64-shi"), f.prefix.is_some()),
        };
        if better {
            found = Some(GameProcess { pid, name, prefix });
        }
    }
    found
}

/// Processes that look like SCUM by name or command line (doctor output).
#[cfg(not(windows))]
pub fn scum_like_processes() -> Vec<String> {
    let me = std::process::id();
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    let mut out = Vec::new();
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        if pid == me {
            continue;
        }
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
        let both = format!("{} {}", comm.trim(), cmd).to_ascii_lowercase();
        if both.contains("scum") && !comm.trim().to_ascii_lowercase().starts_with("scum-minimap") {
            out.push(format!("{pid} {} | {}", comm.trim(), cmd.trim().chars().take(160).collect::<String>()));
        }
    }
    out
}

#[cfg(windows)]
pub fn scum_like_processes() -> Vec<String> {
    crate::platform::system::scum_like_processes()
}

/// `Some((name, matched by process name))` when `pid` is SCUM. Under Proton
/// the process name is the truncated Windows one ("SCUM-Win64-Ship");
/// otherwise the command line names SCUM-Win64-Shipping.exe.
#[cfg(not(windows))]
fn is_game(pid: u32) -> Option<(String, bool)> {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let comm = comm.trim().to_string();
    let lower = comm.to_ascii_lowercase();
    if lower.starts_with("scum-minimap") {
        return None;
    }
    if lower.starts_with("scum-win64-shi") {
        return Some((comm, true));
    }
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let first = cmdline.split(|&b| b == 0).next().unwrap_or_default();
    let first = String::from_utf8_lossy(first).to_ascii_lowercase();
    // Only the program itself, not a wrapper that has it as an argument.
    first.replace('\\', "/").rsplit('/').next().is_some_and(|exe| exe.starts_with("scum-win64-shipping")).then_some((comm, false))
}

#[cfg(not(windows))]
fn wine_prefix(pid: u32) -> Option<PathBuf> {
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let mut compat = None;
    let mut wine = None;
    for var in env.split(|&b| b == 0) {
        let var = String::from_utf8_lossy(var);
        if let Some(v) = var.strip_prefix("STEAM_COMPAT_DATA_PATH=") {
            compat = Some(PathBuf::from(v).join("pfx"));
        } else if let Some(v) = var.strip_prefix("WINEPREFIX=") {
            wine = Some(PathBuf::from(v));
        }
    }
    wine.or(compat).filter(|p| p.join("drive_c").exists())
}

#[cfg(windows)]
pub fn game_process() -> Option<GameProcess> {
    crate::platform::system::game_process().map(|(pid, name)| GameProcess { pid, name, prefix: None })
}

#[cfg(windows)]
pub fn game_running() -> bool {
    game_process().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_lines() {
        let game = [
            // h3adbang3r's SCUM.log in game (2026-11-29).
            "[2026.11.29-18.18.15:125][872]LogLoad: Took 2.404274 seconds to LoadMap(/Game/ConZ_Files/Maps/The_Island/The_Island)",
            "[2026.11.29-18.00.00:000][  0]LogLoad: LoadMap: /Game/ConZ_Files/Maps/ConZ/ConZ?Name=Player?listen",
            "[2026.11.29-18.00.00:000][  0]LogWorld: Bringing World /Game/ConZ_Files/Maps/ConZ/ConZ.ConZ up for play (max tick rate 0) at 2026.11.29-18.00.00",
            "LogNet: Browse: 1.2.3.4:7777//Game/ConZ_Files/Maps/ConZ/ConZ",
            "LogLoad: Took 12.3 seconds to LoadMap(/Game/ConZ_Files/Maps/ConZ/ConZ)",
        ];
        for l in game {
            assert_eq!(classify(l).map(|c| c.0), Some(Scene::Game), "{l}");
        }
        let menu = [
            "LogLoad: LoadMap: /Game/ConZ_Files/Maps/MainMenu/MainMenu?closed",
            "LogWorld: Bringing World /Game/Maps/Entry.Entry up for play",
            "LogNet: Browse: /Game/ConZ_Files/Maps/ConZ/ConZ?closed",
            "LogLoad: Took 0.5 seconds to LoadMap(/Game/UI/Frontend/FrontendMap)",
            // From h3adbang3r's SCUM.log (2026-11-29).
            "[2026.11.29-18.04.06:089][344]LogLoad: Took 2.778160 seconds to LoadMap(/Game/ConZ_Files/Maps/Menus/MainMenu_Halloween_2026/MainMenu_Halloween_2026)",
        ];
        for l in menu {
            assert_eq!(classify(l).map(|c| c.0), Some(Scene::Menu), "{l}");
        }
        for l in ["LogNet: Browse: 1.2.3.4:7777", "LogInit: Display: Starting Game.", "LogLoad: LoadMap: /Game/Maps/Transition"] {
            assert_eq!(classify(l), None, "{l}");
        }
    }

    #[test]
    fn follows_appended_log() {
        let dir = std::env::temp_dir().join(format!("scum-minimap-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SCUM.log");
        std::fs::write(&path, "LogLoad: LoadMap: /Game/Maps/MainMenu\n").unwrap();
        let mut w = LogWatch::new();
        w.path = Some(path.clone());
        w.looked = Some(Instant::now());
        assert_eq!(w.poll(), Some(Scene::Menu));
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        write!(f, "LogLoad: LoadMap: /Game/ConZ_Files/Maps/ConZ/Co").unwrap();
        f.flush().unwrap();
        assert_eq!(w.poll(), Some(Scene::Menu), "half a line changes nothing");
        writeln!(f, "nZ?Name=x").unwrap();
        f.flush().unwrap();
        assert_eq!(w.poll(), Some(Scene::Game));
        writeln!(f, "Log file closed, 11/29/26 18:30:00").unwrap();
        f.flush().unwrap();
        assert_eq!(w.poll(), None, "SCUM quit");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
