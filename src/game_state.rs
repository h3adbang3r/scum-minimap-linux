//! Tells whether SCUM is in a running game (single or multiplayer) or in its
//! main menu, by following the Unreal Engine log SCUM writes (`SCUM.log`).
//!
//! The line parsing below is platform independent. Only finding the log
//! (`log_path`) and checking for the game process (`game_running`) differ
//! between Linux (Proton prefix) and a future Windows build.

use crate::overlay::AppEvent;
use calloop::channel::Sender;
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
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileId(u64, u64);

/// Never read more than this of an old log at start (the state is near the end).
const MAX_BACKLOG: u64 = 8 << 20;

impl LogWatch {
    pub fn new() -> LogWatch {
        LogWatch { path: None, id: None, offset: 0, partial: String::new(), scene: None, last_line: String::new(), fresh_since: None, looked: None }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The log line that decided the current state.
    pub fn last_line(&self) -> &str {
        &self.last_line
    }

    /// Reads what SCUM appended and returns the current state
    /// (`None`: unknown, show the minimap as before).
    pub fn poll(&mut self) -> Option<Scene> {
        if self.path.is_none() && self.looked.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
            self.looked = Some(Instant::now());
            self.path = log_path();
        }
        let path = self.path.clone()?;
        let Ok(meta) = std::fs::metadata(&path) else {
            // Removed (SCUM rotates it at start): look again.
            self.path = None;
            self.id = None;
            return self.state();
        };
        let id = file_id(&meta);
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
        }
        self.state()
    }

    fn state(&self) -> Option<Scene> {
        if self.scene.is_some() {
            return self.scene;
        }
        // Started but no map yet: SCUM is still loading into its menu.
        match self.fresh_since {
            Some(t) if t.elapsed() < STARTUP_GRACE && game_running() => Some(Scene::Menu),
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
pub fn start(tx: Sender<AppEvent>, verbose: bool) {
    std::thread::spawn(move || {
        let mut watch = LogWatch::new();
        let mut last: Option<Option<Scene>> = None;
        let mut announced = false;
        loop {
            // Not running: no menu to hide from (the log keeps its last line).
            let state = if game_running() { watch.poll() } else { None };
            if !announced && watch.path().is_some() {
                eprintln!("game state: following {}", watch.path().unwrap().display());
                announced = true;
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
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// SCUM's log in the Proton prefix of any Steam library.
#[cfg(not(windows))]
pub fn log_path() -> Option<PathBuf> {
    let logs = "steamapps/compatdata/513710/pfx/drive_c/users/steamuser/AppData/Local/SCUM/Saved/Logs/SCUM.log";
    steam_libraries().into_iter().map(|l| l.join(logs)).find(|p| p.exists())
}

#[cfg(windows)]
pub fn log_path() -> Option<PathBuf> {
    let p = dirs::data_local_dir()?.join("SCUM/Saved/Logs/SCUM.log");
    p.exists().then_some(p)
}

/// The Steam library folders (the default one and those in libraryfolders.vdf).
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

/// Whether SCUM's game process runs (under Proton its name stays the Windows one).
#[cfg(not(windows))]
pub fn game_running() -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten().any(|e| {
        std::fs::read_to_string(e.path().join("comm"))
            .map(|c| c.trim().to_ascii_lowercase().starts_with("scum-win64-ship"))
            .unwrap_or(false)
    })
}

#[cfg(windows)]
pub fn game_running() -> bool {
    // Windows build: query the process list (not implemented yet).
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_lines() {
        let game = [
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
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
