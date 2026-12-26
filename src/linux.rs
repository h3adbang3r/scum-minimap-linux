//! Linux backends: Wayland layer-shell overlay, KWin focus script over D-Bus,
//! evdev/uinput/XTest keys, X11 and Wayland clipboards, Proton paths.

use crate::app::{AppEvent, Shared};
use crate::{config, data, focus, game_state, input, overlay};
use anyhow::{Context, Result};
use std::process::Command;
use std::sync::atomic::Ordering;

pub use crate::focus::request_restart;
pub use crate::screenshot::screenshot;

/// The monitors for the settings window.
pub fn monitors() -> Result<Vec<config::Monitor>> {
    crate::outputs::list()
}

pub fn run(verbose: bool) -> Result<()> {
    let config = config::Config::load()?;
    let (tx, rx) = calloop::channel::channel();
    let shared = Shared::new();
    let _focus = match focus::FocusWatcher::start(tx.clone(), shared.focused.clone(), &config.game_classes, verbose) {
        Ok(w) => Some(w),
        Err(e) => {
            eprintln!("focus detection unavailable: {e:#}");
            eprintln!("treating SCUM as always focused");
            shared.focused.store(true, Ordering::SeqCst);
            let _ = tx.send(AppEvent::GameFocused(true));
            None
        }
    };
    input::start_copy_loop(&config, &shared, tx.clone())?;
    match input::start_keyboard_watch(&config, &shared, tx.clone()) {
        Ok(0) => eprintln!("no readable keyboards: hotkeys and chat pause are off (add your user to the 'input' group)"),
        Ok(_) => {}
        Err(e) => eprintln!("hotkeys disabled: {e:#}"),
    }
    input::start_wheel_watch(tx.clone());
    game_state::start(tx.clone(), verbose);
    let restart = overlay::run(config, rx, shared.menu.clone())?;
    // Unloads the KWin script and frees the D-Bus name before the new process takes them.
    drop(_focus);
    if restart {
        restart_self();
    }
    Ok(())
}

/// Replaces this process with a fresh start of the (possibly updated) executable.
/// The pid stays the same, so the Steam launch wrapper keeps tracking it.
fn restart_self() {
    use std::os::unix::process::CommandExt;
    let args: Vec<String> = std::env::args().collect();
    let exe = std::env::current_exe()
        .ok()
        .map(|p| {
            // After an update /proc/self/exe reads ".../scum-minimap (deleted)".
            let s = p.to_string_lossy().trim_end_matches(" (deleted)").to_string();
            std::path::PathBuf::from(s)
        })
        .unwrap_or_else(|| args[0].clone().into());
    let err = Command::new(&exe).args(&args[1..]).exec();
    eprintln!("cannot restart {}: {err}", exe.display());
}

/// Steam launch option wrapper: `scum-minimap launch %command%`.
pub fn launch(command: &[String]) -> Result<()> {
    let (program, rest) = command.split_first().context("usage: scum-minimap launch %command%")?;
    let me = std::env::current_exe()?;
    let log = dirs::state_dir()
        .or_else(dirs::cache_dir)
        .map(|d| d.join("scum-minimap"))
        .context("no state directory")?;
    std::fs::create_dir_all(&log)?;
    let out = std::fs::File::create(log.join("scum-minimap.log"))?;
    let mut overlay = Command::new(me)
        .arg("--verbose")
        // Steam's overlay and runtime libraries are meant for the game, not for us.
        .env_remove("LD_PRELOAD")
        .env_remove("LD_LIBRARY_PATH")
        .stdout(out.try_clone()?)
        .stderr(out)
        .spawn()
        .context("cannot start the overlay")?;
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
    let mut clipboard = input::Clipboard::new();
    let found = clipboard.location_text();
    println!("X11 clipboard: {}\nWayland clipboard: {}", clipboard.x11_seen, clipboard.wayland_seen);
    let text = found.context("clipboard empty or not readable")?;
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
    for f in ["map-tiles.bin", "scummap.bin"] {
        println!("[{}] Daten {}", ok(data.join(f).exists()), data.join(f).display());
    }
    let wayland = std::env::var("WAYLAND_DISPLAY").is_ok();
    println!("[{}] Wayland-Sitzung", ok(wayland));
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    println!("[{}] KDE Plasma (für Fokus-Erkennung): {desktop}", ok(desktop.to_ascii_uppercase().contains("KDE")));
    let uinput = std::fs::OpenOptions::new().write(true).open("/dev/uinput").is_ok();
    println!("[{}] /dev/uinput beschreibbar (Copy-Taste drücken)", ok(uinput));
    let mut readable = 0;
    for (_, d) in evdev::enumerate() {
        if d.supported_keys().is_some_and(|k| k.contains(evdev::KeyCode::KEY_A)) {
            readable += 1;
        }
    }
    println!("[{}] Tastaturen lesbar: {readable} (Hotkeys, Chat-Pause)", ok(readable > 0));
    match input::key(&config.copy_key) {
        Ok(k) => println!("[OK  ] Copy-Taste {k:?}"),
        Err(e) => println!("[FEHLT] {e}"),
    }
    match scum_window_mode() {
        Some((path, mode)) => {
            let name = match mode.as_str() { "0" => "Vollbild", "1" => "Randloses Fenster", "2" => "Fenster", _ => "unbekannt" };
            println!("[INFO] SCUM-Anzeigemodus: {name} ({})", path.display());
        }
        None => println!("[INFO] SCUM-Einstellungen nicht gefunden (SCUM einmal starten)"),
    }
    let game = game_state::game_process();
    match &game {
        Some(g) => println!(
            "[INFO] SCUM-Prozess: {} (pid {}), Prefix: {}",
            g.name,
            g.pid,
            g.prefix.as_ref().map_or("unbekannt".into(), |p| p.display().to_string())
        ),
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
            if !watch.last_line().is_empty() {
                println!("       letzte Kartenzeile: {}", watch.last_line());
            }
        }
        None => println!("[INFO] SCUM.log nicht gefunden: Hauptmenü-Erkennung aus, Minimap wird normal gezeigt"),
    }
    if !uinput {
        println!("\n  uinput: Paket neu installieren (udev-Regel) oder: sudo modprobe uinput");
    }
    if readable == 0 {
        println!("\n  Tastaturen: sudo usermod -aG input $USER, danach ab- und wieder anmelden");
    }
    Ok(())
}

/// Reads `FullscreenMode` from SCUM's GameUserSettings.ini in every Steam library's Proton prefix.
fn scum_window_mode() -> Option<(std::path::PathBuf, String)> {
    let libraries = game_state::steam_libraries();
    let local = "steamapps/compatdata/513710/pfx/drive_c/users/steamuser/AppData/Local/SCUM/Saved/Config";
    for lib in libraries {
        for flavour in ["WindowsNoEditor", "Windows"] {
            let path = lib.join(local).join(flavour).join("GameUserSettings.ini");
            if let Ok(text) = std::fs::read_to_string(&path) {
                let mode = text.lines().find_map(|l| l.trim().strip_prefix("FullscreenMode=")).map(str::trim)?.to_string();
                return Some((path, mode));
            }
        }
    }
    None
}
