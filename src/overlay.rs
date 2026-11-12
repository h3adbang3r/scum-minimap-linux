//! Click-through overlay window using the wlr layer-shell protocol (KWin, Hyprland, Sway…).
//! A layer surface on the `overlay` layer stays above fullscreen games.

use crate::config::Config;
use crate::data::Position;
use crate::render::{to_argb8888, Frame, Renderer, Status};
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
    shell::{
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use std::time::{Duration, Instant};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm, wl_surface},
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
}

struct Animation {
    from: Position,
    to: Position,
    start: Instant,
    duration: Duration,
}

struct Overlay {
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
    config: Config,

    game_focused: bool,
    enabled: bool,
    status: Status,
    shown: Option<Position>,
    animation: Option<Animation>,
    view_metres: f64,
    dirty: bool,
    drawn_visible: bool,
    exit: bool,
}

pub fn run(config: Config, events: Channel<AppEvent>) -> Result<()> {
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
        renderer,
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
    };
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
    Ok(())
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
            AppEvent::GameFocused(f) => self.game_focused = f,
            AppEvent::Position(p) => {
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
        eprintln!("config reloaded");
        let output = if new.output.is_empty() { self.layer_output.clone() } else { new.output.clone() };
        self.config = new;
        if relayout {
            self.create_layer(&output);
        }
        self.dirty = true;
    }

    fn tick(&mut self) {
        self.ticks = self.ticks.wrapping_add(1);
        if self.ticks % 30 == 0 {
            self.reload_config();
        }
        if let Some(a) = &self.animation {
            let t = (a.start.elapsed().as_secs_f64() / a.duration.as_secs_f64()).min(1.0);
            self.shown = Some(lerp(&a.from, &a.to, t));
            if t >= 1.0 {
                self.animation = None;
            }
            self.dirty = true;
        }
        self.draw();
    }

    fn visible(&self) -> bool {
        self.enabled && (self.game_focused || self.config.always_visible)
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
        let Ok((buffer, canvas)) = self.pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888) else {
            return;
        };
        if visible {
            let frame = Frame { position: self.shown, status: &self.status, view_metres: self.view_metres, rotate: self.config.rotate };
            let pixmap = self.renderer.draw(&frame);
            to_argb8888(&pixmap, canvas, self.config.opacity);
        } else {
            canvas.fill(0);
        }
        let Some(layer) = &self.layer else { return };
        let surface = layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            layer.commit();
        }
        self.dirty = false;
        self.drawn_visible = visible;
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
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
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
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.exit = true;
    }
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface, _: LayerSurfaceConfigure, _: u32) {
        self.configured = true;
        self.dirty = true;
        // The first buffer must be attached for the surface to be mapped at all.
        self.drawn_visible = true;
        self.draw();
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
    registry_handlers![OutputState];
}

smithay_client_toolkit::delegate_dispatch2!(Overlay);
