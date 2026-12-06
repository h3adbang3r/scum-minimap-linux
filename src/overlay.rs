//! Click-through overlay window using the wlr layer-shell protocol (KWin, Hyprland, Sway…).
//! A layer surface on the `overlay` layer stays above fullscreen games.

use crate::config::Config;
use crate::fullmap::{FullMap, MapCommand};
use crate::mapui::MapView;
use crate::nav::{Roads, Route, Target};
use crate::settings::key_label;
use crate::data::Position;
use crate::game_state::Scene;
use crate::render::{to_argb8888, Frame, Nav, Renderer, Status};
use anyhow::{Context, Result};
use calloop::channel::{Channel, Event};
use calloop::timer::{TimeoutAction, Timer};
use calloop::EventLoop;
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{cursor_shape::CursorShapeManager, PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, QueueHandle,
};

/// Messages from the worker threads to the overlay.
#[derive(Debug)]
pub enum AppEvent {
    GameFocused(bool),
    Position(Position),
    ChatPaused(bool),
    Toggle,
    Zoom(i32),
    Error(String),
    /// Monitor (Wayland output name) SCUM is on, reported by KWin.
    GameOutput(String),
    /// Map key pressed in SCUM: open or close the full map.
    ToggleMap,
    /// Escape pressed in SCUM: close the full map.
    CloseMap,
    /// A mouse wheel turned (read from the device, any window).
    Wheel,
    /// The settings window asked for a restart.
    Restart,
    /// Copy Location has not reached the clipboard for a while.
    Stuck,
    /// SCUM's log says main menu or game (`None`: unknown).
    Scene(Option<Scene>),
}

/// A brief, invisible full-screen surface that takes the pointer from SCUM and
/// gives it back. Opening the big map made SCUM's Copy Location reach the
/// clipboard again after it had stopped (h3adbang3r tested: only our map
/// helps, not SCUM's own); this does the same without showing anything.
struct Kick {
    layer: LayerSurface,
    pool: Option<SlotPool>,
    since: Instant,
}

const KICK_SHOWN: Duration = Duration::from_millis(250);
const KICK_EVERY: Duration = Duration::from_secs(5);

struct Animation {
    from: Position,
    to: Position,
    start: Instant,
    duration: Duration,
}

pub struct Overlay {
    registry_state: RegistryState,
    output_state: OutputState,
    shm: Shm,
    pool: SlotPool,
    layer: Option<LayerSurface>,
    layer_output: String,
    compositor: CompositorState,
    layer_shell: LayerShell,
    region: Region,
    qh: QueueHandle<Overlay>,
    configured: bool,
    config_mtime: Option<std::time::SystemTime>,
    ticks: u32,
    renderer: Renderer,
    roads: Option<Roads>,
    target: Option<Target>,
    route: Option<Route>,
    /// Latest reported position (not the animated one).
    player: Option<Position>,
    config: Config,
    seat_state: SeatState,
    pointer: Option<wl_pointer::WlPointer>,
    cursor_shape: Option<CursorShapeManager>,
    cursor_device: Option<WpCursorShapeDeviceV1>,
    full_map: Option<FullMap>,
    cursor_serial: u32,
    cursor_shape_now: Option<Shape>,

    game_focused: bool,
    enabled: bool,
    status: Status,
    shown: Option<Position>,
    animation: Option<Animation>,
    view_metres: f64,
    dirty: bool,
    drawn_visible: bool,
    exit: bool,
    /// Set when the overlay should start again (new version or settings button).
    restart: bool,
    /// Our executable and its mtime at start, to notice a new installed version.
    exe: Option<(std::path::PathBuf, Option<std::time::SystemTime>)>,
    /// mtime of a changed executable, restart once it stays the same for a second.
    exe_pending: Option<std::time::SystemTime>,
    kick: Option<Kick>,
    last_kick: Option<Instant>,
    /// Reused minimap buffers with their size; a new one only while the
    /// compositor still holds all of them (at most `MAX_BUFFERS`).
    buffers: Vec<(smithay_client_toolkit::shm::slot::Buffer, u32, u32)>,
    stats: Stats,
    /// What SCUM's log says, and the flag the copy loop and hotkeys read.
    scene: Option<Scene>,
    menu_flag: Arc<AtomicBool>,
    /// Position sharing with the group (None: off).
    group: Option<crate::group::Group>,
    /// Set by the group's network thread when members changed.
    group_changed: Arc<AtomicBool>,
}

const MAX_BUFFERS: usize = 3;

/// Counters for the log, to see where a frozen minimap stops.
struct Stats {
    since: Instant,
    positions: u32,
    draws: u32,
    busy: u32,
    failed: u32,
    frames: u32,
}

impl Stats {
    fn new() -> Stats {
        Stats { since: Instant::now(), positions: 0, draws: 0, busy: 0, failed: 0, frames: 0 }
    }
}

/// Runs the overlay; `Ok(true)` means it should be started again.
pub fn run(config: Config, events: Channel<AppEvent>, menu_flag: Arc<AtomicBool>) -> Result<bool> {
    let renderer = Renderer::new(&config.data_dir(), config.size, &config.poi_sections)?;
    let conn = Connection::connect_to_env().context("no Wayland session (WAYLAND_DISPLAY not set?)")?;
    let (globals, mut queue) = registry_queue_init::<Overlay>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor missing")?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .context("compositor has no layer-shell (KDE Plasma, Hyprland, Sway work; GNOME does not)")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm missing")?;
    let (w, h) = renderer.dimensions();
    let pool = SlotPool::new((w * h * 4) as usize, &shm)?;
    // Empty input region: every click goes through to the game.
    let region = Region::new(&compositor)?;
    let mut overlay = Overlay {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        shm,
        pool,
        layer: None,
        layer_output: String::new(),
        compositor,
        layer_shell,
        region,
        qh: qh.clone(),
        configured: false,
        config_mtime: Config::modified(),
        ticks: 0,
        roads: match Roads::load(&config.data_dir()) {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!("navigation without roads: {e:#}");
                None
            }
        },
        target: None,
        route: None,
        player: None,
        renderer,
        seat_state: SeatState::new(&globals, &qh),
        pointer: None,
        cursor_shape: CursorShapeManager::bind(&globals, &qh).ok(),
        cursor_device: None,
        full_map: None,
        cursor_serial: 0,
        cursor_shape_now: None,
        view_metres: config.view_metres,
        config,
        game_focused: false,
        enabled: true,
        status: Status::Waiting,
        shown: None,
        animation: None,
        buffers: Vec::new(),
        stats: Stats::new(),
        dirty: true,
        drawn_visible: false,
        exit: false,
        restart: false,
        exe: std::env::current_exe().ok().map(|p| {
            let m = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
            (p, m)
        }),
        exe_pending: None,
        kick: None,
        last_kick: None,
        scene: None,
        menu_flag,
        group: None,
        group_changed: Arc::new(AtomicBool::new(false)),
    };
    overlay.update_group();
    // Learn the outputs' names first so the configured monitor can be chosen.
    queue.roundtrip(&mut overlay)?;
    queue.roundtrip(&mut overlay)?;
    let os = &overlay.output_state;
    let names: Vec<String> = os.outputs().filter_map(|o| os.info(&o)?.name).collect();
    eprintln!("outputs: {}", names.join(", "));
    let wanted = overlay.config.output.clone();
    overlay.create_layer(&wanted);

    let mut event_loop: EventLoop<Overlay> = EventLoop::try_new()?;
    let handle = event_loop.handle();
    WaylandSource::new(conn, queue).insert(handle.clone()).map_err(|e| anyhow::anyhow!("wayland source: {e}"))?;
    handle
        .insert_source(events, |event, _, overlay: &mut Overlay| match event {
            Event::Msg(msg) => overlay.handle(msg),
            Event::Closed => overlay.exit = true,
        })
        .map_err(|e| anyhow::anyhow!("channel source: {e}"))?;
    handle
        .insert_source(Timer::from_duration(Duration::from_millis(33)), |_, _, overlay: &mut Overlay| {
            overlay.tick();
            TimeoutAction::ToDuration(Duration::from_millis(33))
        })
        .map_err(|e| anyhow::anyhow!("timer source: {e}"))?;

    while !overlay.exit {
        event_loop.dispatch(Duration::from_millis(100), &mut overlay)?;
    }
    Ok(overlay.restart)
}

impl Overlay {
    /// (Re)creates the layer surface on the named output ("" = compositor's choice).
    fn create_layer(&mut self, output_name: &str) {
        let os = &self.output_state;
        let output = os.outputs().find(|o| !output_name.is_empty() && os.info(o).and_then(|i| i.name).is_some_and(|n| n == output_name));
        if !output_name.is_empty() && output.is_none() {
            eprintln!("output {output_name:?} not found, using the compositor's choice");
        }
        self.layer = None;
        self.configured = false;
        let surface = self.compositor.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(&self.qh, surface, Layer::Overlay, Some("scum-minimap"), output.as_ref());
        let (w, h) = self.renderer.dimensions();
        let (mx, my) = (self.config.margin_x, self.config.margin_y);
        let (anchor, margin) = match self.config.corner.as_str() {
            "top-left" => (Anchor::TOP | Anchor::LEFT, (my, 0, 0, mx)),
            "bottom-left" => (Anchor::BOTTOM | Anchor::LEFT, (0, 0, my, mx)),
            "bottom-right" => (Anchor::BOTTOM | Anchor::RIGHT, (0, mx, my, 0)),
            _ => (Anchor::TOP | Anchor::RIGHT, (my, mx, 0, 0)),
        };
        layer.set_anchor(anchor);
        layer.set_margin(margin.0, margin.1, margin.2, margin.3);
        layer.set_size(w, h);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.wl_surface().set_input_region(Some(self.region.wl_region()));
        layer.commit();
        self.layer = Some(layer);
        self.layer_output = if output.is_some() { output_name.to_string() } else { String::new() };
        self.dirty = true;
    }

    fn handle(&mut self, event: AppEvent) {
        match event {
            AppEvent::GameFocused(f) => {
                self.game_focused = f;
                // Alt-Tab away from SCUM: the map must not stay over the desktop.
                if !f {
                    self.close_map();
                }
            }
            AppEvent::Position(p) => {
                self.stats.positions += 1;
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
                if let Some(g) = &self.group {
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
                if self.full_map.is_some() {
                    self.close_map();
                } else {
                    self.open_map();
                }
            }
            AppEvent::CloseMap => self.close_map(),
            AppEvent::Scene(scene) => {
                let was = self.in_menu();
                self.scene = scene;
                self.update_menu();
                if self.in_menu() && !was {
                    // Next game may be another server: forget the old position.
                    self.close_map();
                    self.kick = None;
                    self.animation = None;
                    self.shown = None;
                    self.player = None;
                    self.route = None;
                    if let Some(g) = &self.group {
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
                if let Some(m) = &mut self.full_map {
                    m.device_wheel();
                }
                return;
            }
            AppEvent::GameOutput(name) => {
                // A fixed monitor in the config wins; otherwise follow SCUM.
                if self.config.output.is_empty() && !name.is_empty() && name != self.layer_output {
                    eprintln!("SCUM is on output {name}, moving the minimap there");
                    self.create_layer(&name);
                    return;
                }
            }
        }
        self.dirty = true;
        self.draw();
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
        self.dirty = true;
        if let Some(m) = &mut self.full_map {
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
        } else {
            self.route = Some(match &self.roads {
                Some(roads) => roads.route(from, target.point),
                None => crate::nav::Route::straight(from, target.point),
            });
        }
        if let Some(m) = &mut self.full_map {
            m.dirty = true;
        }
    }

    fn open_map(&mut self) {
        if self.in_menu() {
            return;
        }
        let name = if self.config.output.is_empty() { self.layer_output.clone() } else { self.config.output.clone() };
        let os = &self.output_state;
        let output = os.outputs().find(|o| !name.is_empty() && os.info(o).and_then(|i| i.name).is_some_and(|n| n == name));
        self.full_map = FullMap::open(&self.compositor, &self.layer_shell, &self.shm, &self.qh, output.as_ref(), MapView::from_config(&self.config));
        self.cursor_shape_now = None;
        eprintln!("full map opened");
    }

    fn close_map(&mut self) {
        if self.full_map.take().is_some() {
            eprintln!("full map closed");
        }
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
        if let Some(m) = &mut self.full_map {
            m.view = MapView::from_config(&new);
            m.dirty = true;
        }
        eprintln!("config reloaded");
        let only_in_game_changed = new.only_in_game != self.config.only_in_game;
        let output = if new.output.is_empty() { self.layer_output.clone() } else { new.output.clone() };
        self.config = new;
        self.update_group();
        if only_in_game_changed {
            self.update_menu();
        }
        if relayout {
            self.create_layer(&output);
        }
        self.dirty = true;
    }

    /// Starts, restarts (other code, name, colour) or stops the group connection.
    fn update_group(&mut self) {
        let verbose = std::env::args().any(|a| a == "--verbose" || a == "-v");
        let wanted = self.config.group_settings(verbose);
        if self.group.as_ref().map(|g| &g.settings) == wanted.as_ref() {
            return;
        }
        self.group = None;
        self.renderer.group.clear();
        self.renderer.group_status = None;
        if let Some(settings) = wanted {
            eprintln!("group: joining with code {}…", settings.code.chars().take(2).collect::<String>());
            let flag = self.group_changed.clone();
            let group = crate::group::Group::start(settings, Arc::new(move || flag.store(true, Ordering::SeqCst)));
            if let Some(p) = self.player {
                group.publish(Some(p));
            }
            self.renderer.group_status = Some(group.status().label());
            self.group = Some(group);
        } else {
            eprintln!("group: off");
        }
        self.dirty = true;
        if let Some(m) = &mut self.full_map {
            m.dirty = true;
        }
    }

    /// Takes the latest members and status from the group's network thread.
    fn refresh_group(&mut self) {
        if !self.group_changed.swap(false, Ordering::SeqCst) {
            return;
        }
        let Some(group) = &self.group else { return };
        self.renderer.group = group.members();
        self.renderer.group_status = Some(group.status().label());
        self.dirty = true;
        if let Some(m) = &mut self.full_map {
            m.dirty = true;
        }
    }

    /// pacman replaced our executable: start the new version (after the file
    /// has stayed unchanged for a second, so the install is complete).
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
        if self.kick.is_some() || !self.game_focused || !self.visible() {
            return;
        }
        if self.last_kick.is_some_and(|t| t.elapsed() < KICK_EVERY) {
            return;
        }
        let name = if self.config.output.is_empty() { self.layer_output.clone() } else { self.config.output.clone() };
        let os = &self.output_state;
        let output = os.outputs().find(|o| !name.is_empty() && os.info(o).and_then(|i| i.name).is_some_and(|n| n == name));
        let surface = self.compositor.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(&self.qh, surface, Layer::Overlay, Some("scum-minimap-kick"), output.as_ref());
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.commit();
        eprintln!("clipboard: SCUM's location stopped arriving, nudging SCUM");
        self.kick = Some(Kick { layer, pool: None, since: Instant::now() });
        self.last_kick = Some(Instant::now());
    }

    fn tick(&mut self) {
        if self.kick.as_ref().is_some_and(|k| k.since.elapsed() >= KICK_SHOWN) {
            self.kick = None;
        }
        self.ticks = self.ticks.wrapping_add(1);
        if self.ticks % 30 == 0 {
            self.reload_config();
            self.check_new_version();
        }
        if self.stats.since.elapsed() >= Duration::from_secs(10) {
            let s = &self.stats;
            if self.game_focused || s.positions > 0 {
                eprintln!(
                    "minimap 10 s: {} positions, {} frames drawn, {} shown by the compositor, {} waits for a free buffer, {} buffer errors, pool {} KiB{}",
                    s.positions,
                    s.draws,
                    s.frames,
                    s.busy,
                    s.failed,
                    self.pool.len() / 1024,
                    if self.full_map.is_some() { ", big map open" } else { "" }
                );
            }
            self.stats = Stats::new();
        }
        self.refresh_group();
        if let Some(a) = &self.animation {
            let t = (a.start.elapsed().as_secs_f64() / a.duration.as_secs_f64()).min(1.0);
            self.shown = Some(lerp(&a.from, &a.to, t));
            if t >= 1.0 {
                self.animation = None;
            }
            self.dirty = true;
            if let Some(m) = &mut self.full_map {
                m.dirty = true;
            }
        }
        if let Some(m) = &mut self.full_map {
            m.draw(&mut self.renderer, self.shown, &key_label(&self.config.map_key), match (&self.target, &self.route) { (Some(target), Some(route)) => Some(Nav { target, route }), _ => None });
        }
        self.draw();
    }

    fn visible(&self) -> bool {
        self.full_map.is_none() && self.enabled && (self.game_focused || self.config.always_visible) && !self.in_menu()
    }

    /// SCUM is in its main menu and the minimap should hide there.
    fn in_menu(&self) -> bool {
        self.config.only_in_game && self.scene == Some(Scene::Menu)
    }

    fn update_menu(&self) {
        self.menu_flag.store(self.in_menu(), Ordering::SeqCst);
    }

    fn draw(&mut self) {
        if !self.configured {
            return;
        }
        let visible = self.visible();
        if !self.dirty && visible == self.drawn_visible {
            return;
        }
        if !visible && !self.drawn_visible {
            return;
        }
        let (w, h) = self.renderer.dimensions();
        self.buffers.retain(|b| (b.1, b.2) == (w, h));
        let index = match self.buffers.iter().position(|b| b.0.canvas(&mut self.pool).is_some()) {
            Some(i) => i,
            None if self.buffers.len() < MAX_BUFFERS => {
                match self.pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888) {
                    Ok((buffer, _)) => {
                        self.buffers.push((buffer, w, h));
                        self.buffers.len() - 1
                    }
                    Err(e) => {
                        self.stats.failed += 1;
                        if self.stats.failed == 1 {
                            eprintln!("minimap: cannot create a buffer: {e}");
                        }
                        return;
                    }
                }
            }
            None => {
                // The compositor still holds all our buffers; draw on the next tick.
                self.stats.busy += 1;
                return;
            }
        };
        let buffer = &self.buffers[index].0;
        let Some(canvas) = buffer.canvas(&mut self.pool) else { return };
        if visible {
            let nav = match (&self.target, &self.route) { (Some(target), Some(route)) => Some(Nav { target, route }), _ => None };
            let frame = Frame { position: self.shown, status: &self.status, view_metres: self.view_metres, rotate: self.config.rotate, nav };
            let pixmap = self.renderer.draw(&frame);
            to_argb8888(&pixmap, canvas, self.config.opacity);
        } else {
            canvas.fill(0);
        }
        let Some(layer) = &self.layer else { return };
        let surface = layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        surface.frame(&self.qh, smithay_client_toolkit::compositor::FrameCallbackData(surface.clone()));
        if buffer.attach_to(surface).is_ok() {
            layer.commit();
            self.stats.draws += 1;
        }
        self.dirty = false;
        self.drawn_visible = visible;
    }
}

/// Starts the settings window as its own process (SCUM loses focus, so the map closes).
fn open_settings() {
    let Ok(me) = std::env::current_exe() else { return };
    match std::process::Command::new(me).args(["settings", "map"]).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => eprintln!("cannot open the settings: {e}"),
    }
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

impl CompositorHandler for Overlay {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.stats.frames += 1;
    }
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for Overlay {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for Overlay {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if self.kick.as_ref().is_some_and(|k| k.layer.wl_surface() == layer.wl_surface()) {
            self.kick = None;
            return;
        }
        if self.full_map.as_ref().is_some_and(|m| m.layer.wl_surface() == layer.wl_surface()) {
            self.full_map = None;
            return;
        }
        self.exit = true;
    }
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface, configure: LayerSurfaceConfigure, _: u32) {
        if let Some(k) = self.kick.as_mut().filter(|k| k.layer.wl_surface() == layer.wl_surface()) {
            // Fully transparent, but mapped and taking the pointer.
            let (w, h) = (configure.new_size.0.max(1), configure.new_size.1.max(1));
            if let Ok(mut pool) = SlotPool::new((w * h * 4) as usize, &self.shm) {
                if let Ok((buffer, canvas)) = pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888) {
                    canvas.fill(0);
                    let surface = k.layer.wl_surface();
                    surface.damage_buffer(0, 0, w as i32, h as i32);
                    if buffer.attach_to(surface).is_ok() {
                        k.layer.commit();
                    }
                }
                k.pool = Some(pool);
            }
            return;
        }
        if let Some(m) = self.full_map.as_mut().filter(|m| m.layer.wl_surface() == layer.wl_surface()) {
            m.configure(configure.new_size.0, configure.new_size.1);
            m.draw(&mut self.renderer, self.shown, &key_label(&self.config.map_key), match (&self.target, &self.route) { (Some(target), Some(route)) => Some(Nav { target, route }), _ => None });
            return;
        }
        self.configured = true;
        self.dirty = true;
        // The first buffer must be attached for the surface to be mapped at all.
        self.drawn_visible = true;
        self.draw();
    }
}

impl SeatHandler for Overlay {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Pointer && self.pointer.is_none() {
            if let Ok(pointer) = self.seat_state.get_pointer(qh, &seat) {
                self.cursor_device = self.cursor_shape.as_ref().map(|m| m.get_shape_device(&pointer, qh));
                self.pointer = Some(pointer);
            }
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Pointer {
            if let Some(d) = self.cursor_device.take() {
                d.destroy();
            }
            if let Some(p) = self.pointer.take() {
                p.release();
            }
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for Overlay {
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, pointer: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        if let Some(k) = &self.kick {
            for e in events.iter().filter(|e| &e.surface == k.layer.wl_surface()) {
                if let PointerEventKind::Enter { serial } = e.kind {
                    // No cursor flicker while the nudge surface has the pointer.
                    pointer.set_cursor(serial, None, 0, 0);
                }
            }
        }
        let Some(map) = &mut self.full_map else { return };
        // Drawn on the next tick, so a fast drag does not queue up a frame per motion event.
        let commands = map.pointer_events(events, self.shown, &self.renderer, self.target.as_ref());
        for e in events.iter().filter(|e| &e.surface == map.layer.wl_surface()) {
            if let PointerEventKind::Enter { serial } = e.kind {
                self.cursor_serial = serial;
                self.cursor_shape_now = None;
            }
            let shape = if map.dragging() {
                Shape::Grabbing
            } else if map.over_controls(e.position.0, e.position.1) {
                Shape::Default
            } else {
                Shape::Grab
            };
            if self.cursor_shape_now != Some(shape) {
                if let Some(d) = &self.cursor_device {
                    d.set_shape(self.cursor_serial, shape);
                }
                self.cursor_shape_now = Some(shape);
            }
        }
        for command in commands {
            match command {
                MapCommand::SetTarget(t) => self.set_target(Some(t)),
                MapCommand::ClearTarget => self.set_target(None),
                MapCommand::Save => {
                    let Some(map) = &self.full_map else { continue };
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
}

impl ShmHandler for Overlay {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_registry!(Overlay);

impl ProvidesRegistryState for Overlay {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

smithay_client_toolkit::delegate_dispatch2!(Overlay);
