mod config;
mod data;
mod focus;
mod game_state;
mod group;
mod fullmap;
mod mapui;
mod nav;
mod input;
mod outputs;
mod overlay;
mod render;
mod settings;
mod typing;

use anyhow::{Context, Result};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const HELP: &str = "scum-minimap – native SCUM minimap overlay for Linux (KDE Plasma / Wayland)

Usage:
  scum-minimap [--verbose]        start the overlay
  scum-minimap launch %command%   Steam launch option: starts the overlay with SCUM and stops it afterwards
  scum-minimap settings [PAGE]    open the settings window (PAGE: general, minimap, map, keys, group)
  scum-minimap doctor             check permissions, data and desktop support
  scum-minimap clipboard          show what the clipboard currently holds (debugging)
  scum-minimap group [CODE] [NAME] [POSITION]
                                  join a group without SCUM and list its members (testing)
  scum-minimap render-test POS OUT.png [METRES] [rotate]

Config: ~/.config/scum-minimap/config.toml (created on first start)";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let result = match args.get(1).map(String::as_str) {
        None | Some("run") | Some("--verbose") | Some("-v") => run(args.iter().any(|a| a == "--verbose" || a == "-v")),
        Some("launch") => launch(&args[2..]),
        Some("doctor") => doctor(),
        Some("settings") | Some("config") => settings::run(args.get(2).map(String::as_str)),
        Some("clipboard") => clipboard(),
        Some("group") => group_cli(&args[2..]),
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
        menu: Arc::new(AtomicBool::new(false)),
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

/// `group [code] [name] [position]`: joins like the overlay does and prints the members.
fn group_cli(args: &[String]) -> Result<()> {
    let config = config::Config::load()?;
    let code = args.first().cloned().unwrap_or_else(|| config.group_code.clone());
    anyhow::ensure!(group::code_valid(&code), "group code missing or shorter than 8 letters/digits");
    let name = args.get(1).cloned().unwrap_or_else(|| if config.group_name.is_empty() { "Test".into() } else { config.group_name.clone() });
    let settings = group::Settings {
        code,
        name,
        color: group::parse_color(&config.group_color),
        relay: config.group_relay.trim().to_string(),
        verbose: true,
    };
    let g = group::Group::start(settings, Arc::new(|| {}));
    if let Some(text) = args.get(2) {
        g.publish(Some(data::Position::parse(text).context("invalid position, expected {X=.. Y=.. Z=..|P=.. Y=.. R=..}")?));
    }
    let mut last = String::new();
    loop {
        let mut out = g.status().label();
        for m in g.members() {
            let place = match m.position {
                Some(p) => {
                    let (mx, my) = p.map_point();
                    format!("{} (X {:.0} Y {:.0})", data::sector(mx, my), p.x / 100.0, p.y / 100.0)
                }
                None => "nicht im Spiel".into(),
            };
            out.push_str(&format!("\n  {} {}{}", m.name, place, if m.stale { " – keine Verbindung" } else { "" }));
        }
        if out != last {
            println!("{out}");
            last = out;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn clipboard() -> Result<()> {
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

/// `render-test <copy-location-text> <out.png> [view_metres] [rotate]`
fn render_test(args: &[String]) -> Result<()> {
    let config = config::Config::default();
    let pos = data::Position::parse(args.first().context("position text missing")?).context("invalid position")?;
    let mut r = render::Renderer::new(&config.data_dir(), config.size, &config.poi_sections)?;
    // Optional group members for screenshots: SCUM_MINIMAP_TEST_GROUP="Name=x,y,yaw;Name2=x,y,yaw" (world units).
    if let Ok(list) = std::env::var("SCUM_MINIMAP_TEST_GROUP") {
        for (i, item) in list.split(';').enumerate() {
            let Some((name, rest)) = item.split_once('=') else { continue };
            let v: Vec<f64> = rest.split(',').filter_map(|n| n.trim().parse().ok()).collect();
            if v.len() < 3 {
                continue;
            }
            r.group.push(group::Member {
                name: name.into(),
                color: group::PALETTE[i % group::PALETTE.len()],
                position: Some(data::Position { x: v[0], y: v[1], z: 0.0, yaw: v[2] }),
                stale: name.ends_with('?'),
            });
        }
        r.group_status = Some(group::Status::Connected(r.group.len()).label());
    }
    let status = render::Status::Tracking;
    // Optional target for screenshots: SCUM_MINIMAP_TEST_TARGET="0.94,0.37".
    let target = std::env::var("SCUM_MINIMAP_TEST_TARGET").ok().and_then(|t| {
        let (x, y) = t.split_once(',')?;
        Some(nav::Target { point: (x.trim().parse().ok()?, y.trim().parse().ok()?), name: "Testziel".into() })
    });
    let route = target.as_ref().map(|t| {
        let (mx, my) = pos.map_point();
        let roads = nav::Roads::load(&config.data_dir()).expect("roads");
        roads.route((mx as f32, my as f32), t.point)
    });
    let nav = match (&target, &route) {
        (Some(target), Some(route)) => Some(render::Nav { target, route }),
        _ => None,
    };
    let frame = render::Frame {
        position: Some(pos),
        status: &status,
        view_metres: args.get(2).and_then(|v| v.parse().ok()).unwrap_or(config.view_metres),
        rotate: args.get(3).is_some_and(|v| v == "rotate"),
        nav,
    };
    let pm = if args.get(3).is_some_and(|v| v == "map") {
        let (mx, my) = pos.map_point();
        let cam = render::MapCamera { mx, my, px_per_map: frame.view_metres };
        let view = mapui::MapView::from_config(&config);
        let mut ui = mapui::UiState::default();
        ui.expanded.insert("Bunkers".into());
        let t = std::time::Instant::now();
        r.draw_full_map(1920, 1080, &cam, Some(pos), &view, &mut ui, "M", nav);
        eprintln!("full map rendered in {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let pm = r.draw_full_map(1920, 1080, &cam, Some(pos), &view, &mut ui, "M", nav);
        eprintln!("again (cached tiles) in {:?}", t.elapsed());
        pm
    } else {
        r.draw(&frame)
    };
    pm.save_png(args.get(1).context("output missing")?)?;
    Ok(())
}
