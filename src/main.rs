// Release builds on Windows have no console window; see win::attach_console.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod config;
mod data;
mod game_state;
mod mapctl;
mod mapui;
mod nav;
mod render;
mod settings;
mod typing;

// Linux: Wayland layer shell, KWin, evdev/uinput, X11/Wayland clipboard.
#[cfg(target_os = "linux")]
mod focus;
#[cfg(target_os = "linux")]
mod fullmap;
#[cfg(target_os = "linux")]
mod input;
#[cfg(target_os = "linux")]
mod outputs;
#[cfg(target_os = "linux")]
mod overlay;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;

// Windows: layered windows, Win32 clipboard, SendInput, keyboard hook.
#[cfg(windows)]
#[path = "win/mod.rs"]
mod platform;

use anyhow::{Context, Result};
use platform::{clipboard, doctor, launch, run};
use std::process::ExitCode;

#[cfg(target_os = "linux")]
const HELP: &str = "scum-minimap – native SCUM minimap overlay for Linux (KDE Plasma / Wayland)

Usage:
  scum-minimap [--verbose]        start the overlay
  scum-minimap launch %command%   Steam launch option: starts the overlay with SCUM and stops it afterwards
  scum-minimap settings [PAGE]    open the settings window (PAGE: general, minimap, map, keys)
  scum-minimap doctor             check permissions, data and desktop support
  scum-minimap clipboard          show what the clipboard currently holds (debugging)
  scum-minimap render-test POS OUT.png [METRES] [rotate]

Config: ~/.config/scum-minimap/config.toml (created on first start)";

#[cfg(windows)]
const HELP: &str = "scum-minimap – native SCUM minimap overlay for Windows

Usage:
  scum-minimap [--verbose]        start the overlay (ends when SCUM ends)
  scum-minimap launch PROGRAM...  starts the overlay, then PROGRAM, and stops the overlay with SCUM
  scum-minimap settings [PAGE]    open the settings window (PAGE: general, minimap, map, keys)
  scum-minimap doctor             check data and SCUM detection
  scum-minimap clipboard          show what the clipboard currently holds (debugging)
  scum-minimap render-test POS OUT.png [METRES] [rotate]

Config: %APPDATA%\\scum-minimap\\config.toml (created on first start)
Log:    %LOCALAPPDATA%\\scum-minimap\\scum-minimap.log";

fn main() -> ExitCode {
    #[cfg(windows)]
    platform::attach_console();
    let args: Vec<String> = std::env::args().collect();
    let result = match args.get(1).map(String::as_str) {
        None | Some("run") | Some("--verbose") | Some("-v") => run(args.iter().any(|a| a == "--verbose" || a == "-v")),
        Some("launch") => launch(&args[2..]),
        Some("doctor") => doctor(),
        Some("settings") | Some("config") => settings::run(args.get(2).map(String::as_str)),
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

/// `render-test <copy-location-text> <out.png> [view_metres] [rotate]`
fn render_test(args: &[String]) -> Result<()> {
    let config = config::Config::default();
    let pos = data::Position::parse(args.first().context("position text missing")?).context("invalid position")?;
    let mut r = render::Renderer::new(&config.data_dir(), config.size, &config.poi_sections)?;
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
