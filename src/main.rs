mod config;
mod data;
mod focus;
mod input;
mod overlay;
mod render;

use anyhow::{Context, Result};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const HELP: &str = "scum-minimap – native SCUM minimap overlay for Linux (KDE Plasma / Wayland)

Usage:
  scum-minimap [--verbose]        start the overlay
  scum-minimap launch %command%   Steam launch option: starts the overlay with SCUM and stops it afterwards
  scum-minimap doctor             check permissions, data and desktop support
  scum-minimap clipboard          show what the clipboard currently holds (debugging)
  scum-minimap render-test POS OUT.png [METRES] [rotate]

Config: ~/.config/scum-minimap/config.toml (created on first start)";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let result = match args.get(1).map(String::as_str) {
        None | Some("run") | Some("--verbose") | Some("-v") => run(args.iter().any(|a| a == "--verbose" || a == "-v")),
        Some("launch") => launch(&args[2..]),
        Some("doctor") => doctor(),
        Some("clipboard") => clipboard(),
        Some("render-test") => render_test(&args[2..]),
        Some("-h") | Some("--help") | Some("help") => {
            println!("{HELP}");
            Ok(())
        }
        Some(other) => Err(anyhow::anyhow!("unknown command {other:?}\n\n{HELP}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("scum-minimap: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(verbose: bool) -> Result<()> {
    let config = config::Config::load()?;
    let (tx, rx) = calloop::channel::channel();
    let shared = input::Shared {
        focused: Arc::new(AtomicBool::new(false)),
        chat: Arc::new(AtomicBool::new(false)),
        enabled: Arc::new(AtomicBool::new(true)),
    };
    let _focus = match focus::FocusWatcher::start(tx.clone(), shared.focused.clone(), &config.game_classes, verbose) {
        Ok(w) => Some(w),
        Err(e) => {
            eprintln!("focus detection unavailable: {e:#}");
            eprintln!("treating SCUM as always focused");
            shared.focused.store(true, Ordering::SeqCst);
            let _ = tx.send(overlay::AppEvent::GameFocused(true));
            None
        }
    };
    input::start_copy_loop(&config, &shared, tx.clone())?;
    match input::start_keyboard_watch(&config, &shared, tx.clone()) {
        Ok(0) => eprintln!("no readable keyboards: hotkeys and chat pause are off (add your user to the 'input' group)"),
        Ok(_) => {}
        Err(e) => eprintln!("hotkeys disabled: {e:#}"),
    }
    overlay::run(config, rx)
}

/// Steam launch option wrapper: `scum-minimap launch %command%`.
fn launch(command: &[String]) -> Result<()> {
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
    while game_running() {
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
    let _ = overlay.kill();
    let _ = overlay.wait();
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

fn game_running() -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten().any(|e| {
        std::fs::read_to_string(e.path().join("comm"))
            .map(|c| c.trim().to_ascii_lowercase().starts_with("scum-win64-ship"))
            .unwrap_or(false)
    })
}

fn clipboard() -> Result<()> {
    let text = input::clipboard_text().context("clipboard empty or not readable")?;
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

fn doctor() -> Result<()> {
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
    if !uinput {
        println!("\n  uinput: Paket neu installieren (udev-Regel) oder: sudo modprobe uinput");
    }
    if readable == 0 {
        println!("\n  Tastaturen: sudo usermod -aG input $USER, danach ab- und wieder anmelden");
    }
    Ok(())
}

/// `render-test <copy-location-text> <out.png> [view_metres] [rotate]`
fn render_test(args: &[String]) -> Result<()> {
    let config = config::Config::default();
    let pos = data::Position::parse(args.first().context("position text missing")?).context("invalid position")?;
    let mut r = render::Renderer::new(&config.data_dir(), config.size, &config.poi_sections)?;
    let status = render::Status::Tracking;
    let frame = render::Frame {
        position: Some(pos),
        status: &status,
        view_metres: args.get(2).and_then(|v| v.parse().ok()).unwrap_or(config.view_metres),
        rotate: args.get(3).is_some_and(|v| v == "rotate"),
    };
    let pm = r.draw(&frame);
    pm.save_png(args.get(1).context("output missing")?)?;
    Ok(())
}
