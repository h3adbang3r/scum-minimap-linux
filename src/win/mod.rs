//! Windows backends: layered topmost windows, Win32 clipboard, SendInput for
//! the Copy Location key, a low-level keyboard hook for hotkeys, foreground
//! window polling for focus, SCUM.log in %LOCALAPPDATA%.

mod input;
mod keys;
mod overlay;
pub mod system;
pub use system::screenshot;
mod wheel;

use crate::app::Shared;
use crate::{config, data, game_state};
use anyhow::{Context, Result};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_CHAR};
use windows_sys::Win32::System::Console::{
    AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
};

pub use overlay::request_restart;

/// Whether output reaches a console (started from a terminal, or a debug build).
static CONSOLE: AtomicBool = AtomicBool::new(cfg!(debug_assertions));

/// Release builds are GUI programs without a console; when started from a
/// terminal, print there anyway. Redirected output (a pipe or file) is kept.
pub fn attach_console() {
    if cfg!(debug_assertions) {
        return;
    }
    // SAFETY: queries of this process's standard handle and console.
    unsafe {
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        if !out.is_null() && out != INVALID_HANDLE_VALUE {
            CONSOLE.store(true, Ordering::SeqCst);
        } else if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
            CONSOLE.store(true, Ordering::SeqCst);
        }
    }
}

/// Folder for the log: %LOCALAPPDATA%\scum-minimap.
fn log_dir() -> Result<std::path::PathBuf> {
    let dir = dirs::data_local_dir().context("no local app data folder")?.join("scum-minimap");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Unless it runs in a terminal window, the overlay writes its messages to
/// the log file (also when started by Steam or another program).
fn log_to_file() {
    // SAFETY: queries the type of this process's standard error handle.
    let terminal = CONSOLE.load(Ordering::SeqCst) && unsafe { GetFileType(GetStdHandle(STD_ERROR_HANDLE)) } == FILE_TYPE_CHAR;
    if terminal {
        return;
    }
    let Ok(file) = log_dir().and_then(|d| Ok(std::fs::File::create(d.join("scum-minimap.log"))?)) else { return };
    use std::os::windows::io::IntoRawHandle;
    let handle = file.into_raw_handle();
    // SAFETY: the handle stays open for the rest of the program.
    unsafe {
        SetStdHandle(STD_ERROR_HANDLE, handle as _);
        SetStdHandle(STD_OUTPUT_HANDLE, handle as _);
    }
}

/// The monitors for the settings window.
pub fn monitors() -> Result<Vec<config::Monitor>> {
    Ok(system::monitors())
}

pub fn run(verbose: bool) -> Result<()> {
    // Started again while the minimap runs (double click): open the settings.
    if overlay::running() {
        return crate::settings::run(None);
    }
    log_to_file();
    // Real pixels on every monitor, whatever its scaling.
    // SAFETY: called once at start, before any window exists.
    unsafe {
        windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let config = config::Config::load()?;
    eprintln!("scum-minimap {} (Windows), data: {}", env!("CARGO_PKG_VERSION"), config.data_dir().display());
    let (tx, rx) = std::sync::mpsc::channel();
    let shared = Shared::new();
    system::start_focus_watch(tx.clone(), shared.focused.clone(), config.game_classes.clone(), verbose);
    input::start_copy_loop(&config, &shared, tx.clone())?;
    if let Err(e) = input::start_keyboard_hook(&config, &shared, tx.clone()) {
        eprintln!("hotkeys disabled: {e:#}");
    }
    wheel::start();
    game_state::start(tx.clone(), verbose);
    let restart = overlay::run(config, rx, shared.menu.clone())?;
    if restart {
        restart_self();
    }
    Ok(())
}

/// Starts the (possibly updated) executable again; this process then ends.
fn restart_self() {
    let args: Vec<String> = std::env::args().collect();
    let Ok(exe) = std::env::current_exe() else { return };
    if let Err(e) = Command::new(&exe).args(&args[1..]).spawn() {
        eprintln!("cannot restart {}: {e}", exe.display());
    }
}

/// Steam launch option wrapper: `"C:\…\scum-minimap.exe" launch %command%`.
pub fn launch(command: &[String]) -> Result<()> {
    let (program, rest) = command.split_first().context("usage: scum-minimap launch %command%")?;
    let me = std::env::current_exe()?;
    let mut overlay = Command::new(me).arg("--verbose").spawn().context("cannot start the overlay")?;
    let status = Command::new(program).args(rest).status().with_context(|| format!("cannot start {program}"))?;
    // Steam's launcher may return while SCUM is still running; wait for the game process too.
    while game_state::game_running() {
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
    let _ = overlay.kill();
    let _ = overlay.wait();
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

pub fn clipboard() -> Result<()> {
    let text = input::clipboard_text().context("clipboard empty or not text")?;
    println!("text: {text:?}");
    match data::Position::parse(&text) {
        Some(p) => {
            let (mx, my) = p.map_point();
            println!("position: {p:?}\nmap: {mx:.4} {my:.4} sector {}", data::sector(mx, my));
        }
        None => println!("not a SCUM location"),
    }
    Ok(())
}

pub fn doctor() -> Result<()> {
    let config = config::Config::load()?;
    let ok = |b: bool| if b { "OK  " } else { "FEHLT" };
    println!("Config:  {}", config::Config::path().display());
    let data = config.data_dir();
    for f in ["map-tiles.bin", "scummap.bin", "roads.bin"] {
        println!("[{}] Daten {}", ok(data.join(f).exists()), data.join(f).display());
    }
    for (what, name) in [("Copy-Taste", &config.copy_key), ("Karten-Taste", &config.map_key), ("Ein/Aus-Taste", &config.toggle_key)] {
        match keys::optional(name) {
            Ok(Some(vk)) => println!("[OK  ] {what} {} (VK 0x{vk:02X})", crate::settings::key_label(name)),
            Ok(None) => println!("[INFO] {what}: keine"),
            Err(e) => println!("[FEHLT] {what}: {e}"),
        }
    }
    match scum_window_mode() {
        Some((path, mode)) => {
            let name = match mode.as_str() {
                "0" => "Vollbild: die Minimap ist darüber NICHT sichtbar, bitte \"Randloses Fenster\" wählen",
                "1" => "Randloses Fenster",
                "2" => "Fenster",
                _ => "unbekannt",
            };
            println!("[INFO] SCUM-Anzeigemodus: {name} ({})", path.display());
        }
        None => println!("[INFO] SCUM-Einstellungen nicht gefunden (SCUM einmal starten)"),
    }
    match game_state::game_process() {
        Some(g) => println!("[INFO] SCUM-Prozess: {} (pid {})", g.name, g.pid),
        None => {
            println!("[INFO] SCUM-Prozess: nicht erkannt");
            for p in game_state::scum_like_processes() {
                println!("       Kandidat: {p}");
            }
        }
    }
    let mut watch = game_state::LogWatch::new();
    let scene = watch.poll();
    match watch.path() {
        Some(path) => {
            let state = match scene {
                Some(game_state::Scene::Game) => "im Spiel",
                Some(game_state::Scene::Menu) => "Hauptmenü (Minimap ausgeblendet)",
                None => "unbekannt oder SCUM beendet (Minimap wird normal gezeigt)",
            };
            println!("[INFO] SCUM.log: {}\n       Zustand: {state}", path.display());
        }
        None => println!("[INFO] SCUM.log nicht gefunden: Hauptmenü-Erkennung aus, Minimap wird normal gezeigt"),
    }
    for m in system::monitors() {
        println!("[INFO] Monitor {}: {}×{} bei {},{} ({})", m.name, m.width, m.height, m.x, m.y, m.description);
    }
    if let Ok(dir) = log_dir() {
        println!("[INFO] Protokoll: {}", dir.join("scum-minimap.log").display());
    }
    Ok(())
}

/// Reads `FullscreenMode` from SCUM's GameUserSettings.ini.
fn scum_window_mode() -> Option<(std::path::PathBuf, String)> {
    let config = dirs::data_local_dir()?.join("SCUM/Saved/Config");
    for flavour in ["WindowsNoEditor", "Windows"] {
        let path = config.join(flavour).join("GameUserSettings.ini");
        if let Ok(text) = std::fs::read_to_string(&path) {
            let mode = text.lines().find_map(|l| l.trim().strip_prefix("FullscreenMode=")).map(str::trim)?.to_string();
            return Some((path, mode));
        }
    }
    None
}
