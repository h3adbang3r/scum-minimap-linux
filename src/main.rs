// Release builds on Windows have no console window; see win::attach_console.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod clock;
mod config;
mod data;
mod game_state;
mod group;
mod mapctl;
mod mapui;
mod nav;
mod render;
mod settings;
mod typing;
mod watch;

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
mod screenshot;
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
use std::sync::Arc;

#[cfg(target_os = "linux")]
const HELP: &str = "scum-minimap – native SCUM minimap overlay for Linux (KDE Plasma / Wayland)

Usage:
  scum-minimap [--verbose]        start the overlay
  scum-minimap launch %command%   Steam launch option: starts the overlay with SCUM and stops it afterwards
  scum-minimap settings [PAGE]    open the settings window (PAGE: general, minimap, map, keys, group)
  scum-minimap doctor             check permissions, data and desktop support
  scum-minimap clipboard          show what the clipboard currently holds (debugging)
  scum-minimap group [CODE] [NAME] [POSITION]
                                  join a group without SCUM and list its members (testing)
  scum-minimap render-test POS OUT.png [METRES] [rotate|map|scum]
  scum-minimap watch-test [IMAGE.png]
                                  read SCUM's watch message from a picture, or from the screen for 15 s

Config: ~/.config/scum-minimap/config.toml (created on first start)";

#[cfg(windows)]
const HELP: &str = "scum-minimap – native SCUM minimap overlay for Windows

Usage:
  scum-minimap [--verbose]        start the overlay (ends when SCUM ends)
  scum-minimap launch PROGRAM...  starts the overlay, then PROGRAM, and stops the overlay with SCUM
  scum-minimap settings [PAGE]    open the settings window (PAGE: general, minimap, map, keys, group)
  scum-minimap doctor             check data and SCUM detection
  scum-minimap clipboard          show what the clipboard currently holds (debugging)
  scum-minimap group [CODE] [NAME] [POSITION]
                                  join a group without SCUM and list its members (testing)
  scum-minimap render-test POS OUT.png [METRES] [rotate|map|scum]
  scum-minimap watch-test [IMAGE.png]
                                  read SCUM's watch message from a picture, or from the screen for 15 s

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
        Some("group") => group_cli(&args[2..]),
        Some("render-test") => render_test(&args[2..]),
        Some("watch-test") => watch_test(&args[2..]),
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

/// `group [code] [name] [position]`: joins like the overlay does and prints the members.
fn group_cli(args: &[String]) -> Result<()> {
    let config = config::Config::load()?;
    let code = args.first().cloned().or_else(|| config.groups.iter().find(|g| g.enabled).map(|g| g.code.clone())).unwrap_or_default();
    anyhow::ensure!(group::code_valid(&code), "group code missing or shorter than 8 letters/digits");
    let name = args.get(1).cloned().unwrap_or_else(|| if config.group_name.is_empty() { "Test".into() } else { config.group_name.clone() });
    let settings = group::Settings {
        label: "Gruppe".into(),
        code,
        name,
        color: group::parse_color(&config.group_color),
        relay: config.group_relay.trim().to_string(),
        // Own id per run, so a test next to the running minimap is a second member.
        key_file: None,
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

/// `render-test <copy-location-text> <out.png> [view_metres] [rotate|map|scum]`
/// Reads the watch message from a picture or, without one, from screenshots
/// of every monitor for 15 seconds (look at the watch in SCUM meanwhile).
fn watch_test(args: &[String]) -> Result<()> {
    let mut digits = watch::Digits::load();
    println!("bekannte Ziffern: {}", digits.known());
    let mut check = |img: &watch::Image, name: &str| -> bool {
        let Some(glyphs) = watch::find_time(img) else { return false };
        let time = digits.read(&glyphs, None);
        println!("{name}: Uhrzeit-Meldung gefunden, gelesen: {}", time.map_or("(Ziffern noch unbekannt)".into(), clock::format_hm));
        for (g, hex) in glyphs.iter().zip(watch::describe(&glyphs)) {
            println!("{}{hex}\n", watch::ascii(g));
        }
        true
    };
    if let Some(path) = args.first() {
        let img = image::open(path).with_context(|| format!("cannot read {path}"))?.to_rgba8();
        let img = watch::Image { width: img.width(), height: img.height(), rgba: img.into_raw() };
        if !check(&img, path) {
            println!("{path}: keine Uhrzeit-Meldung gefunden");
        }
        return Ok(());
    }
    let monitors: Vec<String> = platform::monitors()?.into_iter().map(|m| m.name).collect();
    println!("Schau in SCUM jetzt ein paar Mal auf die Uhr (15 Sekunden, Monitore: {}).", monitors.join(", "));
    let start = std::time::Instant::now();
    let mut found = false;
    let mut last_error = String::new();
    while start.elapsed().as_secs() < 15 {
        for name in &monitors {
            match platform::screenshot(name) {
                Ok(img) => {
                    if check(&img, name) {
                        found = true;
                        let out = std::env::temp_dir().join(format!("scum-minimap-watch-{name}.png"));
                        let _ = image::save_buffer(&out, &img.rgba, img.width, img.height, image::ExtendedColorType::Rgba8);
                        println!("Bild gespeichert: {}", out.display());
                    }
                }
                Err(e) => {
                    if e.to_string() != last_error {
                        println!("{name}: {e:#}");
                        last_error = e.to_string();
                    }
                }
            }
        }
        if found {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
    println!("Keine Uhrzeit-Meldung gefunden.");
    Ok(())
}

fn render_test(args: &[String]) -> Result<()> {
    let config = config::Config::default();
    let pos = data::Position::parse(args.first().context("position text missing")?).context("invalid position")?;
    let mut r = render::Renderer::new(&config.data_dir(), config.size, &config.poi_sections)?;
    // Optional group members for screenshots: SCUM_MINIMAP_TEST_GROUP="Name=x,y,yaw[,tx,ty[,px,py]];…" (world units; target/marker as map 0..1).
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
                // Optional 4th/5th value: shared target, 6th/7th: group marker (map 0..1).
                target: (v.len() >= 5).then(|| group::SharedPoint::new((v[3] as f32, v[4] as f32), "Ziel")),
                pin: (v.len() >= 7).then(|| group::SharedPoint::new((v[5] as f32, v[6] as f32), "Treffpunkt")),
                stale: name.ends_with('?'),
            });
        }
        // SCUM_MINIMAP_TEST_GROUPS="Clan,Freunde": members split round-robin into these groups.
        let names: Vec<String> = std::env::var("SCUM_MINIMAP_TEST_GROUPS").map(|g| g.split(',').map(|n| n.trim().to_string()).collect()).unwrap_or_else(|_| vec!["Gruppe".into()]);
        r.group_cards = names
            .iter()
            .enumerate()
            .map(|(g, name)| {
                let members: Vec<usize> = (0..r.group.len()).filter(|i| i % names.len() == g).collect();
                group::GroupCard { status: group::Status::Connected(members.len()).label_for(name), members }
            })
            .collect();
        if let Ok(roads) = nav::Roads::load(&config.data_dir()) {
            for (i, m) in r.group.iter().enumerate() {
                if let (Some(p), Some(t)) = (m.position, &m.target) {
                    let (mx, my) = p.map_point();
                    r.group_routes.push((i, roads.route((mx as f32, my as f32), (t.x, t.y))));
                }
            }
        }
    }
    let status = render::Status::Tracking;
    // Optional target for screenshots: SCUM_MINIMAP_TEST_TARGET="0.94,0.37".
    let target = std::env::var("SCUM_MINIMAP_TEST_TARGET").ok().and_then(|t| {
        let (x, y) = t.split_once(',')?;
        Some(nav::Target { point: (x.trim().parse().ok()?, y.trim().parse().ok()?), name: "Testziel".into() })
    });
    // SCUM_MINIMAP_TEST_PINNED=1: the test target is shared as group marker.
    if let (Some(t), Ok(_)) = (&target, std::env::var("SCUM_MINIMAP_TEST_PINNED")) {
        r.own_pin = Some((group::SharedPoint::new(t.point, &t.name), [255, 181, 71]));
    }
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
        // Preview of the in-game clock: SCUM_MINIMAP_CLOCK=21:40 (n = night).
        clock: std::env::var("SCUM_MINIMAP_CLOCK").ok().map(|c| (c.trim_end_matches('n').to_string(), !c.ends_with('n'))),
    };
    let pm = if args.get(3).is_some_and(|v| v == "scum") {
        // What lies over SCUM's own map (below 1.0×): hint and group members.
        r.draw_scum_hint(1920, 1080)
    } else if args.get(3).is_some_and(|v| v == "map") {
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
