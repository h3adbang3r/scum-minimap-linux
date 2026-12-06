//! Click-through overlay window using the wlr layer-shell protocol (KWin, Hyprland, Sway…).
//! A layer surface on the `overlay` layer stays above fullscreen games.
//! What is shown and when is decided by [`App`]; this file only manages the
//! Wayland surfaces.

use crate::app::{App, AppEvent, Request};
use crate::config::Config;
use crate::fullmap::FullMap;
use crate::mapctl::Cursor;
use crate::render::to_argb8888;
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
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, QueueHandle,
};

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

pub struct Overlay {
    registry_state: RegistryState,
    output_state: OutputState,
    shm: Shm,
    pool: SlotPool,
    layer: Option<LayerSurface>,
    compositor: CompositorState,
    layer_shell: LayerShell,
    region: Region,
    qh: QueueHandle<Overlay>,
    configured: bool,
    app: App,
    seat_state: SeatState,
    pointer: Option<wl_pointer::WlPointer>,
    cursor_shape: Option<CursorShapeManager>,
    cursor_device: Option<WpCursorShapeDeviceV1>,
    full_map: Option<FullMap>,
    cursor_serial: u32,
    cursor_shape_now: Option<Shape>,
    kick: Option<Kick>,
    /// Reused minimap buffers with their size; a new one only while the
    /// compositor still holds all of them (at most `MAX_BUFFERS`).
    buffers: Vec<(smithay_client_toolkit::shm::slot::Buffer, u32, u32)>,
    stats: Stats,
}

const MAX_BUFFERS: usize = 3;

/// Counters for the log, to see where a frozen minimap stops.
struct Stats {
    since: Instant,
    draws: u32,
    busy: u32,
    failed: u32,
    frames: u32,
}

impl Stats {
    fn new() -> Stats {
        Stats { since: Instant::now(), draws: 0, busy: 0, failed: 0, frames: 0 }
    }
}

/// Runs the overlay; `Ok(true)` means it should be started again.
pub fn run(config: Config, events: Channel<AppEvent>, menu_flag: Arc<AtomicBool>) -> Result<bool> {
    let app = App::new(config, menu_flag)?;
    let conn = Connection::connect_to_env().context("no Wayland session (WAYLAND_DISPLAY not set?)")?;
    let (globals, mut queue) = registry_queue_init::<Overlay>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor missing")?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .context("compositor has no layer-shell (KDE Plasma, Hyprland, Sway work; GNOME does not)")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm missing")?;
    let (w, h) = app.renderer.dimensions();
    let pool = SlotPool::new((w * h * 4) as usize, &shm)?;
    // Empty input region: every click goes through to the game.
    let region = Region::new(&compositor)?;
    let mut overlay = Overlay {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        shm,
        pool,
        layer: None,
        compositor,
        layer_shell,
        region,
        qh: qh.clone(),
        configured: false,
        app,
        seat_state: SeatState::new(&globals, &qh),
        pointer: None,
        cursor_shape: CursorShapeManager::bind(&globals, &qh).ok(),
        cursor_device: None,
        full_map: None,
        cursor_serial: 0,
        cursor_shape_now: None,
        kick: None,
        buffers: Vec::new(),
        stats: Stats::new(),
    };
    // Learn the outputs' names first so the configured monitor can be chosen.
    queue.roundtrip(&mut overlay)?;
    queue.roundtrip(&mut overlay)?;
    let os = &overlay.output_state;
    let names: Vec<String> = os.outputs().filter_map(|o| os.info(&o)?.name).collect();
    eprintln!("outputs: {}", names.join(", "));
    let wanted = overlay.app.config.output.clone();
    overlay.create_layer(&wanted);

    let mut event_loop: EventLoop<Overlay> = EventLoop::try_new()?;
    let handle = event_loop.handle();
    WaylandSource::new(conn, queue).insert(handle.clone()).map_err(|e| anyhow::anyhow!("wayland source: {e}"))?;
    handle
        .insert_source(events, |event, _, overlay: &mut Overlay| match event {
            Event::Msg(msg) => {
                overlay.app.handle(msg);
                overlay.apply_requests();
                overlay.draw();
            }
            Event::Closed => overlay.app.exit = true,
        })
        .map_err(|e| anyhow::anyhow!("channel source: {e}"))?;
    handle
        .insert_source(Timer::from_duration(Duration::from_millis(33)), |_, _, overlay: &mut Overlay| {
            overlay.tick();
            TimeoutAction::ToDuration(Duration::from_millis(33))
        })
        .map_err(|e| anyhow::anyhow!("timer source: {e}"))?;

    while !overlay.app.exit {
        event_loop.dispatch(Duration::from_millis(100), &mut overlay)?;
    }
    Ok(overlay.app.restart)
}

impl Overlay {
    fn find_output(&self, name: &str) -> Option<wl_output::WlOutput> {
        let os = &self.output_state;
        os.outputs().find(|o| !name.is_empty() && os.info(o).and_then(|i| i.name).is_some_and(|n| n == name))
    }

    /// (Re)creates the layer surface on the named output ("" = compositor's choice).
    fn create_layer(&mut self, output_name: &str) {
        let output = self.find_output(output_name);
        if !output_name.is_empty() && output.is_none() {
            eprintln!("output {output_name:?} not found, using the compositor's choice");
        }
        self.layer = None;
        self.configured = false;
        let surface = self.compositor.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(&self.qh, surface, Layer::Overlay, Some("scum-minimap"), output.as_ref());
        let (w, h) = self.app.renderer.dimensions();
        let config = &self.app.config;
        let (mx, my) = (config.margin_x, config.margin_y);
        let (anchor, margin) = match config.corner.as_str() {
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
        self.app.output = if output.is_some() { output_name.to_string() } else { String::new() };
        self.app.dirty = true;
    }

    /// Carries out what the app asked for.
    fn apply_requests(&mut self) {
        for request in self.app.take_requests() {
            match request {
                Request::PlaceMinimap(output) => self.create_layer(&output),
                Request::OpenMap(output) => {
                    let output = self.find_output(&output);
                    self.full_map = FullMap::open(&self.compositor, &self.layer_shell, &self.shm, &self.qh, output.as_ref());
                    if self.full_map.is_none() {
                        self.app.close_map();
                        self.app.take_requests();
                    }
                    self.cursor_shape_now = None;
                }
                Request::CloseMap => self.full_map = None,
                Request::Kick(output) => self.kick_scum(&output),
            }
        }
        if self.app.map.is_none() {
            self.full_map = None;
        }
        if !self.app.kicking {
            self.kick = None;
        }
    }

    fn kick_scum(&mut self, output: &str) {
        let output = self.find_output(output);
        let surface = self.compositor.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(&self.qh, surface, Layer::Overlay, Some("scum-minimap-kick"), output.as_ref());
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.commit();
        eprintln!("clipboard: SCUM's location stopped arriving, nudging SCUM");
        self.kick = Some(Kick { layer, pool: None, since: Instant::now() });
    }

    fn tick(&mut self) {
        if self.kick.as_ref().is_some_and(|k| k.since.elapsed() >= KICK_SHOWN) {
            self.kick = None;
            self.app.kicking = false;
        }
        self.app.tick();
        self.apply_requests();
        if self.stats.since.elapsed() >= Duration::from_secs(10) {
            let s = &self.stats;
            let positions = std::mem::take(&mut self.app.positions);
            if self.app.game_focused || positions > 0 {
                eprintln!(
                    "minimap 10 s: {} positions, {} frames drawn, {} shown by the compositor, {} waits for a free buffer, {} buffer errors, pool {} KiB{}",
                    positions,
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
        self.draw_map();
        self.draw();
    }

    fn draw_map(&mut self) {
        let Some(map) = &mut self.full_map else { return };
        if let Some(ctl) = &self.app.map {
            map.set_hint_only(ctl.scum_view);
        }
        if let Some(pixmap) = self.app.draw_map() {
            map.present(&pixmap);
        }
    }

    fn draw(&mut self) {
        if !self.configured {
            return;
        }
        let Some(visible) = self.app.minimap_due() else { return };
        let (w, h) = self.app.renderer.dimensions();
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
            let pixmap = self.app.draw_minimap();
            to_argb8888(&pixmap, canvas, self.app.config.opacity);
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
        self.app.minimap_shown(visible);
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
            self.app.kicking = false;
            return;
        }
        if self.full_map.as_ref().is_some_and(|m| m.layer.wl_surface() == layer.wl_surface()) {
            self.full_map = None;
            self.app.close_map();
            self.app.take_requests();
            return;
        }
        self.app.exit = true;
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
            self.app.map_configured(configure.new_size.0, configure.new_size.1);
            if let Some(ctl) = &self.app.map {
                m.configure(ctl.hint_rect());
            }
            self.draw_map();
            return;
        }
        self.configured = true;
        // The first buffer must be attached for the surface to be mapped at all.
        self.app.minimap_configured();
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
        let Some(map) = &self.full_map else { return };
        let inputs = map.pointer_inputs(events);
        if inputs.is_empty() {
            return;
        }
        let surface = map.layer.wl_surface().clone();
        // Drawn on the next tick, so a fast drag does not queue up a frame per motion event.
        self.app.map_pointer(&inputs);
        self.apply_requests();
        let Some(ctl) = &self.app.map else { return };
        for e in events.iter().filter(|e| e.surface == surface) {
            if let PointerEventKind::Enter { serial } = e.kind {
                self.cursor_serial = serial;
                self.cursor_shape_now = None;
            }
            let shape = match ctl.cursor(e.position.0, e.position.1) {
                Cursor::Grabbing => Shape::Grabbing,
                Cursor::Default => Shape::Default,
                Cursor::Grab => Shape::Grab,
            };
            if self.cursor_shape_now != Some(shape) {
                if let Some(d) = &self.cursor_device {
                    d.set_shape(self.cursor_serial, shape);
                }
                self.cursor_shape_now = Some(shape);
            }
        }
        if let (Some(map), Some(ctl)) = (&mut self.full_map, &self.app.map) {
            map.set_hint_only(ctl.scum_view);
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
