//! The minimap's behaviour, independent of the window system: what the
//! worker threads report, position animation, navigation, main-menu hiding,
//! config reloads and when to draw what. The platform's overlay (Wayland
//! layer surfaces on Linux, layered windows on Windows) owns an [`App`],
//! feeds it events and pointer input, carries out its [`Request`]s and shows
//! the pictures it draws.

use crate::config::Config;
use crate::data::Position;
use crate::game_state::Scene;
use crate::mapctl::{MapCommand, MapCtl, PointerInput};
use crate::mapui::MapView;
use crate::nav::{Roads, Route, Target};
use crate::render::{Frame, Nav, Renderer, Status};
use crate::settings::key_label;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tiny_skia::Pixmap;

/// Messages from the worker threads to the overlay.
#[derive(Debug)]
pub enum AppEvent {
    GameFocused(bool),
    Position(Position),
    ChatPaused(bool),
    Toggle,
    Zoom(i32),
    Error(String),
    /// Monitor SCUM is on (Wayland output name, Windows display device name).
    GameOutput(String),
    /// Map key pressed in SCUM: open or close the full map.
    ToggleMap,
    /// Escape pressed in SCUM: close the full map.
    CloseMap,
    /// A mouse wheel turned (read from the device, any window; Linux only).
    #[cfg_attr(windows, allow(dead_code))]
    Wheel,
    /// The settings window asked for a restart.
    Restart,
    /// Copy Location has not reached the clipboard for a while (Linux only).
    #[cfg_attr(windows, allow(dead_code))]
    Stuck,
    /// SCUM's log says main menu or game (`None`: unknown).
    Scene(Option<Scene>),
    /// Time speed, sunrise and sunset from SCUM's log.
    TimeSettings(crate::clock::TimeSettings),
    /// The four digits of SCUM's watch message and when the screenshot was taken.
    WatchGlyphs(Box<[crate::watch::Glyph; 4]>, f64),
}

/// How worker threads reach the overlay's event loop.
#[cfg(target_os = "linux")]
pub type EventSender = calloop::channel::Sender<AppEvent>;
#[cfg(windows)]
pub type EventSender = std::sync::mpsc::Sender<AppEvent>;

/// Flags shared between the overlay and the input threads.
#[derive(Clone)]
pub struct Shared {
    pub focused: Arc<AtomicBool>,
    pub chat: Arc<AtomicBool>,
    pub enabled: Arc<AtomicBool>,
    /// SCUM sits in its main menu and the minimap is hidden there: no key presses.
    pub menu: Arc<AtomicBool>,
}

impl Shared {
    pub fn new() -> Shared {
        Shared {
            focused: Arc::new(AtomicBool::new(false)),
            chat: Arc::new(AtomicBool::new(false)),
            enabled: Arc::new(AtomicBool::new(true)),
            menu: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Things only the platform's overlay can do.
#[derive(Debug, PartialEq)]
pub enum Request {
    /// (Re)create the minimap window on this monitor ("" = the system's
    /// choice), with size, corner and margins from the config.
    PlaceMinimap(String),
    /// Open the big map window on this monitor; then call [`App::map_configured`].
    OpenMap(String),
    CloseMap,
    /// Briefly take the pointer from SCUM with an invisible window (Linux:
    /// revives SCUM's clipboard after it stopped updating it).
    Kick(String),
}

struct Animation {
    from: Position,
    to: Position,
    start: Instant,
    duration: Duration,
}

pub struct App {
    pub config: Config,
    config_mtime: Option<std::time::SystemTime>,
    ticks: u32,
    pub renderer: Renderer,
    roads: Option<Roads>,
    target: Option<Target>,
    route: Option<Route>,
    /// Latest reported position (not the animated one).
    player: Option<Position>,
    pub map: Option<MapCtl>,
    pub game_focused: bool,
    enabled: bool,
    status: Status,
    pub shown: Option<Position>,
    animation: Option<Animation>,
    view_metres: f64,
    /// The minimap needs a new picture.
    pub dirty: bool,
    /// Whether the last minimap picture handed to the platform was visible.
    drawn_visible: bool,
    pub exit: bool,
    /// Set when the overlay should start again (new version or settings button).
    pub restart: bool,
    /// Our executable and its mtime at start, to notice a new installed version.
    exe: Option<(std::path::PathBuf, Option<std::time::SystemTime>)>,
    /// mtime of a changed executable, restart once it stays the same for a second.
    exe_pending: Option<std::time::SystemTime>,
    /// A kick window is up right now (the platform clears it).
    pub kicking: bool,
    last_kick: Option<Instant>,
    /// What SCUM's log says, and the flag the copy loop and hotkeys read.
    scene: Option<Scene>,
    menu_flag: Arc<AtomicBool>,
    /// Monitor the minimap window is on ("" = the system's choice); set by the platform.
    pub output: String,
    /// Positions received since the platform last asked (for its log).
    pub positions: u32,
    requests: Vec<Request>,
    /// Position sharing, one connection per group we are in (empty: off).
    groups: Vec<crate::group::Group>,
    /// Set by a group's network thread when members changed.
    group_changed: Arc<AtomicBool>,
    /// Our marker for the group (kept when the group restarts).
    pin: Option<Target>,
    /// Time settings from SCUM's log, for the in-game clock.
    time: crate::clock::TimeSettings,
    /// Clock text last drawn (redraw when the minute changes).
    clock_drawn: Option<String>,
    /// Digits of SCUM's watch message learned so far.
    digits: crate::watch::Digits,
}

const KICK_EVERY: Duration = Duration::from_secs(5);

impl App {
    pub fn new(config: Config, menu_flag: Arc<AtomicBool>) -> Result<App> {
        let renderer = Renderer::new(&config.data_dir(), config.size, &config.poi_sections)?;
        let roads = match Roads::load(&config.data_dir()) {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!("navigation without roads: {e:#}");
                None
            }
        };
        let mut app = App {
            config_mtime: Config::modified(),
            ticks: 0,
            renderer,
            roads,
            target: None,
            route: None,
            player: None,
            map: None,
            view_metres: config.view_metres,
            config,
            game_focused: false,
            enabled: true,
            status: Status::Waiting,
            shown: None,
            animation: None,
            dirty: true,
            drawn_visible: false,
            exit: false,
            restart: false,
            exe: std::env::current_exe().ok().map(|p| {
                let m = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
                (p, m)
            }),
            exe_pending: None,
            kicking: false,
            last_kick: None,
            scene: None,
            menu_flag,
            output: String::new(),
            positions: 0,
            requests: Vec::new(),
            groups: Vec::new(),
            group_changed: Arc::new(AtomicBool::new(false)),
            pin: None,
            time: Default::default(),
            clock_drawn: None,
            digits: crate::watch::Digits::load(),
        };
        app.update_group();
        Ok(app)
    }

    /// What the platform has to do now.
    pub fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }

    /// The monitor windows should go to: the configured one, else where the minimap is.
    pub fn wanted_output(&self) -> String {
        if self.config.output.is_empty() { self.output.clone() } else { self.config.output.clone() }
    }

    pub fn handle(&mut self, event: AppEvent) {
        match event {
            AppEvent::GameFocused(f) => {
                self.game_focused = f;
                // Alt-Tab away from SCUM: the map must not stay over the desktop.
                if !f {
                    self.close_map();
                }
            }
            AppEvent::Position(p) => {
                self.positions += 1;
                match self.shown {
                    Some(from) if distance(&from, &p) < 30_000.0 => {
                        let duration = Duration::from_millis((self.config.interval_ms * 9 / 10).clamp(100, 1500));
                        self.animation = Some(Animation { from, to: p, start: Instant::now(), duration });
                    }
                    _ => {
                        self.animation = None;
                        self.shown = Some(p);
                    }
                }
                if self.status != Status::ChatPaused {
                    self.status = Status::Tracking;
                }
                self.player = Some(p);
                for g in &self.groups {
                    g.publish(Some(p));
                }
                self.update_route();
            }
            AppEvent::ChatPaused(true) => self.status = Status::ChatPaused,
            AppEvent::ChatPaused(false) => {
                self.status = if self.shown.is_some() { Status::Tracking } else { Status::Waiting }
            }
            AppEvent::Toggle => self.enabled = !self.enabled,
            AppEvent::Zoom(d) => {
                let f = if d > 0 { 1.0 / 1.25 } else { 1.25 };
                self.view_metres = (self.view_metres * f).clamp(100.0, 8000.0);
            }
            AppEvent::Error(e) => self.status = Status::Error(e),
            AppEvent::ToggleMap => {
                if self.map.is_some() {
                    self.close_map();
                } else {
                    self.open_map();
                }
            }
            AppEvent::CloseMap => self.close_map(),
            AppEvent::WatchGlyphs(glyphs, at) => self.watch_read(&glyphs, at),
            AppEvent::TimeSettings(time) => {
                self.time = time;
                self.dirty = true;
            }
            AppEvent::Scene(scene) => {
                let was = self.in_menu();
                self.scene = scene;
                self.update_menu();
                if self.in_menu() && !was {
                    // Next game may be another server: forget the old position.
                    self.close_map();
                    self.kicking = false;
                    self.animation = None;
                    self.shown = None;
                    self.player = None;
                    self.route = None;
                    for g in &self.groups {
                        g.publish(None);
                    }
                    if self.status == Status::Tracking {
                        self.status = Status::Waiting;
                    }
                }
            }
            AppEvent::Stuck => {
                self.kick_scum();
                return;
            }
            AppEvent::Restart => {
                eprintln!("restart requested from the settings window");
                self.restart = true;
                self.exit = true;
                return;
            }
            AppEvent::Wheel => {
                if let Some(m) = &mut self.map {
                    m.device_wheel();
                }
                return;
            }
            AppEvent::GameOutput(name) => {
                // A fixed monitor in the config wins; otherwise follow SCUM.
                if self.config.output.is_empty() && !name.is_empty() && name != self.output {
                    eprintln!("SCUM is on output {name}, moving the minimap there");
                    self.requests.push(Request::PlaceMinimap(name));
                    self.dirty = true;
                    return;
                }
            }
        }
        self.dirty = true;
    }

    /// Sets or clears the navigation target and routes to it.
    fn set_target(&mut self, target: Option<Target>) {
        match &target {
            Some(t) => eprintln!("navigating to {} ({:.4}, {:.4})", t.name, t.point.0, t.point.1),
            None => eprintln!("navigation cleared"),
        }
        self.target = target;
        self.route = None;
        self.update_route();
        self.publish_group_points();
        self.dirty = true;
        if let Some(m) = &mut self.map {
            m.dirty = true;
        }
    }

    /// Recomputes the route from the latest position (about a millisecond on the road graph).
    fn update_route(&mut self) {
        let (Some(target), Some(p)) = (&self.target, self.player) else {
            self.route = None;
            return;
        };
        let (mx, my) = p.map_point();
        let from = (mx as f32, my as f32);
        if crate::nav::metres(from, target.point) < 25.0 {
            eprintln!("target reached: {}", target.name);
            self.target = None;
            self.route = None;
            self.publish_group_points();
        } else {
            self.route = Some(match &self.roads {
                Some(roads) => roads.route(from, target.point),
                None => crate::nav::Route::straight(from, target.point),
            });
        }
        if let Some(m) = &mut self.map {
            m.dirty = true;
        }
    }

    fn open_map(&mut self) {
        if self.in_menu() {
            return;
        }
        self.map = Some(MapCtl::new(MapView::from_config(&self.config)));
        self.requests.push(Request::OpenMap(self.wanted_output()));
        eprintln!("full map opened");
    }

    pub fn close_map(&mut self) {
        if self.map.take().is_some() {
            self.requests.push(Request::CloseMap);
            eprintln!("full map closed");
        }
    }

    /// The platform's map window has its size.
    pub fn map_configured(&mut self, width: u32, height: u32) {
        if let Some(m) = &mut self.map {
            m.configure(width, height);
        }
    }

    /// Mouse input on the map window.
    pub fn map_pointer(&mut self, events: &[PointerInput]) {
        let Some(map) = &mut self.map else { return };
        let commands = map.pointer_events(events, self.shown, &self.renderer, self.target.as_ref());
        for command in commands {
            match command {
                MapCommand::SetTarget(t) => self.set_target(Some(t)),
                MapCommand::ClearTarget => self.set_target(None),
                MapCommand::TogglePin => {
                    let same = matches!((&self.pin, &self.target), (Some(p), Some(t)) if p.point == t.point);
                    self.pin = if same { None } else { self.target.clone() };
                    eprintln!("group marker {}", if self.pin.is_some() { "set" } else { "removed" });
                    self.publish_group_points();
                }
                MapCommand::Save => {
                    let Some(map) = &self.map else { continue };
                    map.view.store(&mut self.config);
                    match self.config.save() {
                        Ok(()) => self.config_mtime = Config::modified(),
                        Err(e) => eprintln!("cannot save the config: {e:#}"),
                    }
                }
                MapCommand::OpenSettings => open_settings(),
            }
        }
    }

    /// A new big-map picture when something changed.
    pub fn draw_map(&mut self) -> Option<Pixmap> {
        let map_key = key_label(&self.config.map_key);
        let nav = match (&self.target, &self.route) {
            (Some(target), Some(route)) => Some(Nav { target, route }),
            _ => None,
        };
        self.map.as_mut()?.draw(&mut self.renderer, self.shown, &map_key, nav)
    }

    /// Applies a config.toml written by the settings window.
    fn reload_config(&mut self) {
        let mtime = Config::modified();
        if mtime == self.config_mtime {
            return;
        }
        self.config_mtime = mtime;
        let Ok(new) = Config::load() else { return };
        let relayout = new.size != self.config.size
            || new.corner != self.config.corner
            || new.margin_x != self.config.margin_x
            || new.margin_y != self.config.margin_y
            || new.output != self.config.output;
        if new.view_metres != self.config.view_metres {
            self.view_metres = new.view_metres;
        }
        self.renderer.set_options(new.size, &new.poi_sections);
        if let Some(m) = &mut self.map {
            m.view = MapView::from_config(&new);
            m.dirty = true;
        }
        eprintln!("config reloaded");
        let only_in_game_changed = new.only_in_game != self.config.only_in_game;
        let output = if new.output.is_empty() { self.output.clone() } else { new.output.clone() };
        self.config = new;
        self.update_group();
        self.publish_group_points();
        if only_in_game_changed {
            self.update_menu();
        }
        if relayout {
            self.requests.push(Request::PlaceMinimap(output));
        }
        self.dirty = true;
    }

    /// Joins, restarts (other code, name, colour) or leaves groups so they
    /// match the settings; groups whose settings did not change keep running.
    fn update_group(&mut self) {
        let verbose = std::env::args().any(|a| a == "--verbose" || a == "-v");
        let wanted = self.config.group_settings(verbose);
        if self.groups.iter().map(|g| &g.settings).eq(wanted.iter()) {
            return;
        }
        let was_on = !self.groups.is_empty();
        let mut old: Vec<crate::group::Group> = std::mem::take(&mut self.groups);
        for settings in wanted {
            // A new label alone does not need a new connection.
            if let Some(i) = old.iter().position(|g| crate::group::Settings { label: settings.label.clone(), ..g.settings.clone() } == settings) {
                let mut group = old.remove(i);
                group.settings.label = settings.label;
                self.groups.push(group);
                continue;
            }
            eprintln!("group: joining {}", settings.label);
            let flag = self.group_changed.clone();
            let group = crate::group::Group::start(settings, Arc::new(move || flag.store(true, Ordering::SeqCst)));
            if let Some(p) = self.player {
                group.publish(Some(p));
            }
            self.groups.push(group);
        }
        for g in &old {
            eprintln!("group: leaving {}", g.settings.label);
        }
        drop(old);
        if self.groups.is_empty() && was_on {
            eprintln!("group: off");
        }
        self.publish_group_points();
        self.group_changed.store(true, Ordering::SeqCst);
        self.refresh_group();
    }

    /// Our colour as the others see it (automatic colours are only known to them).
    fn own_color(&self) -> [u8; 3] {
        crate::group::parse_color(&self.config.group_color).unwrap_or([255, 181, 71])
    }

    /// Shares our target (if allowed) and marker, and draws our marker.
    fn publish_group_points(&mut self) {
        if self.groups.is_empty() {
            self.renderer.own_pin = None;
            return;
        }
        let target = self.target.as_ref().filter(|_| self.config.group_share_nav).map(|t| crate::group::SharedPoint::new(t.point, &t.name));
        let pin = self.pin.as_ref().map(|p| crate::group::SharedPoint::new(p.point, &p.name));
        for group in &self.groups {
            group.publish_target(target.clone());
            group.publish_pin(pin.clone());
        }
        self.renderer.own_pin = pin.map(|p| (p, self.own_color()));
        if let Some(map) = &mut self.map {
            map.dirty = true;
        }
        self.dirty = true;
    }

    /// Takes the latest members and status from the groups' network threads.
    fn refresh_group(&mut self) {
        if !self.group_changed.swap(false, Ordering::SeqCst) {
            return;
        }
        let lists: Vec<(String, Vec<crate::group::Member>)> = self.groups.iter().map(|g| (g.status().label_for(&g.settings.label), g.members())).collect();
        let (members, cards) = crate::group::merge_groups(lists);
        self.renderer.group = members;
        self.renderer.group_cards = cards;
        // Routes of members who share their navigation, on our road graph.
        self.renderer.group_routes = self
            .renderer
            .group
            .iter()
            .enumerate()
            .filter_map(|(i, m)| {
                let (p, t) = (m.position?, m.target.as_ref()?);
                let (mx, my) = p.map_point();
                let from = (mx as f32, my as f32);
                let to = (t.x, t.y);
                Some((i, match &self.roads {
                    Some(roads) => roads.route(from, to),
                    None => crate::nav::Route::straight(from, to),
                }))
            })
            .collect();
        self.dirty = true;
        if let Some(m) = &mut self.map {
            m.dirty = true;
        }
    }

    /// The package manager replaced our executable: start the new version
    /// (after the file has stayed unchanged for a second, so the install is complete).
    fn check_new_version(&mut self) {
        let Some((path, started)) = &self.exe else { return };
        let Ok(now) = std::fs::metadata(path).and_then(|m| m.modified()) else {
            self.exe_pending = None;
            return;
        };
        if Some(now) == *started {
            return;
        }
        if self.exe_pending == Some(now) {
            eprintln!("new version installed, restarting");
            self.restart = true;
            self.exit = true;
        } else {
            self.exe_pending = Some(now);
        }
    }

    fn kick_scum(&mut self) {
        // Only while SCUM is the active window and the minimap is shown (not
        // toggled off): never while the user works in another program.
        if self.kicking || !self.game_focused || !self.visible() {
            return;
        }
        if self.last_kick.is_some_and(|t| t.elapsed() < KICK_EVERY) {
            return;
        }
        self.kicking = true;
        self.last_kick = Some(Instant::now());
        self.requests.push(Request::Kick(self.wanted_output()));
    }

    /// Every 33 ms: animation, and now and then config and version checks.
    pub fn tick(&mut self) {
        self.ticks = self.ticks.wrapping_add(1);
        if self.ticks % 30 == 0 {
            self.reload_config();
            self.check_new_version();
            crate::watch::set_output(&self.wanted_output());
            crate::watch::set_active(self.config.clock_enabled && self.config.clock_from_watch && self.game_focused && !self.in_menu());
            if self.clock().map(|c| c.0) != self.clock_drawn {
                self.dirty = true;
            }
        }
        self.refresh_group();
        if let Some(a) = &self.animation {
            let t = (a.start.elapsed().as_secs_f64() / a.duration.as_secs_f64()).min(1.0);
            self.shown = Some(lerp(&a.from, &a.to, t));
            if t >= 1.0 {
                self.animation = None;
            }
            self.dirty = true;
            if let Some(m) = &mut self.map {
                m.dirty = true;
            }
        }
    }

    pub fn visible(&self) -> bool {
        self.map.is_none() && self.enabled && (self.game_focused || self.config.always_visible) && !self.in_menu()
    }

    /// SCUM is in its main menu and the minimap should hide there.
    fn in_menu(&self) -> bool {
        self.config.only_in_game && self.scene == Some(Scene::Menu)
    }

    fn update_menu(&self) {
        self.menu_flag.store(self.in_menu(), Ordering::SeqCst);
    }

    /// `Some(visible)` when the minimap window needs a new picture: the
    /// minimap (`true`, see [`App::draw_minimap`]) or a cleared window.
    pub fn minimap_due(&self) -> Option<bool> {
        let visible = self.visible();
        if !self.dirty && visible == self.drawn_visible {
            return None;
        }
        if !visible && !self.drawn_visible {
            return None;
        }
        Some(visible)
    }

    pub fn draw_minimap(&mut self) -> Pixmap {
        let nav = match (&self.target, &self.route) {
            (Some(target), Some(route)) => Some(Nav { target, route }),
            _ => None,
        };
        let clock = self.clock();
        self.clock_drawn = clock.as_ref().map(|c| c.0.clone());
        let frame = Frame { position: self.shown, status: &self.status, view_metres: self.view_metres, rotate: self.config.rotate, nav, clock };
        self.renderer.draw(&frame)
    }

    /// The in-game time ("14:05", daylight) once the player has set the clock.
    fn clock(&self) -> Option<(String, bool)> {
        clock_now(&self.config, &self.time).map(|s| (crate::clock::format_hm(s), crate::clock::is_day(s, &self.time)))
    }

    /// SCUM's watch message was on screen: set the clock from it.
    fn watch_read(&mut self, glyphs: &[crate::watch::Glyph; 4], at: f64) {
        let speed = clock_speed(&self.config, &self.time);
        let predicted = (self.config.clock_set_unix > 0.0)
            .then(|| crate::clock::game_seconds(self.config.clock_set_game, self.config.clock_set_unix, speed, at));
        let Some(minute_start) = self.digits.read(glyphs, predicted) else {
            eprintln!("watch: message seen, digits not known yet ({})", self.digits.known());
            return;
        };
        // The running clock is finer than a minute: keep it while it shows the same minute.
        if predicted.is_some_and(|p| (p - minute_start).rem_euclid(crate::clock::DAY) < 60.0) {
            return;
        }
        eprintln!("watch: clock set to {}", crate::clock::format_hm(minute_start));
        self.config.clock_set_game = minute_start + 30.0;
        self.config.clock_set_unix = at;
        if let Err(e) = self.config.save() {
            eprintln!("watch: cannot save the clock: {e:#}");
        }
        self.config_mtime = Config::modified();
        self.dirty = true;
    }

    /// The platform showed the picture [`App::minimap_due`] asked for.
    pub fn minimap_shown(&mut self, visible: bool) {
        self.dirty = false;
        self.drawn_visible = visible;
    }

    /// The minimap window must get a first picture to appear at all.
    pub fn minimap_configured(&mut self) {
        self.dirty = true;
        self.drawn_visible = true;
    }
}

/// Starts the settings window as its own process (SCUM loses focus, so the map closes).
pub fn open_settings() {
    let Ok(me) = std::env::current_exe() else { return };
    match std::process::Command::new(me).args(["settings", "map"]).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => eprintln!("cannot open the settings: {e}"),
    }
}

/// In-game second of the day from the clock set in the settings (`None`: off or never set).
pub fn clock_now(config: &Config, time: &crate::clock::TimeSettings) -> Option<f64> {
    if !config.clock_enabled || config.clock_set_unix <= 0.0 {
        return None;
    }
    Some(crate::clock::game_seconds(config.clock_set_game, config.clock_set_unix, clock_speed(config, time), crate::clock::now_unix()))
}

/// The time speed the clock runs with: the setting, else SCUM.log's, else SCUM's default.
pub fn clock_speed(config: &Config, time: &crate::clock::TimeSettings) -> f64 {
    if config.clock_speed > 0.0 { config.clock_speed } else { time.speed.unwrap_or(crate::clock::DEFAULT_SPEED) }
}

fn distance(a: &Position, b: &Position) -> f64 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}

fn lerp(a: &Position, b: &Position, t: f64) -> Position {
    let mut dyaw = (b.yaw - a.yaw) % 360.0;
    if dyaw > 180.0 {
        dyaw -= 360.0;
    } else if dyaw < -180.0 {
        dyaw += 360.0;
    }
    Position {
        x: a.x + (b.x - a.x) * t,
        y: a.y + (b.y - a.y) * t,
        z: a.z + (b.z - a.z) * t,
        yaw: a.yaw + dyaw * t,
    }
}
