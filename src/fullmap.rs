//! Full-screen map opened with SCUM's map key: a second layer surface that
//! takes the mouse (drag to pan, wheel to zoom, sidebar clicks) but never the keyboard.

use crate::data::Position;
use crate::nav::Target;
use crate::mapui::{self, Action, MapView, UiState};
use crate::render::{to_argb8888, MapCamera, Renderer};
use smithay_client_toolkit::{
    compositor::{CompositorState, Region},
    seat::pointer::{PointerEvent, PointerEventKind},
    shell::{
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface},
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm},
};
use wayland_client::{protocol::wl_output, protocol::wl_shm, QueueHandle};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const MAX_PX_PER_MAP: f64 = 14481.0 * 2.5;

/// Requests from the map to the overlay, which owns the config.
#[derive(Debug, PartialEq)]
pub enum MapCommand {
    /// The view changed: store it in config.toml.
    Save,
    OpenSettings,
    SetTarget(Target),
    ClearTarget,
}

pub struct FullMap {
    pub layer: LayerSurface,
    pool: SlotPool,
    pub configured: bool,
    width: u32,
    height: u32,
    cam: Option<MapCamera>,
    drag: Option<(f64, f64, f64, f64)>,
    dragging_opacity: bool,
    pub view: MapView,
    ui: UiState,
    pub dirty: bool,
    /// Zoomed out below 1.0×: our map is hidden so SCUM's own map (server zones,
    /// airdrops) shows; only a small hint at the bottom left takes the mouse.
    scum_view: bool,
    /// When SCUM's map was revealed; the rest of that wheel gesture is ignored.
    scum_since: std::time::Instant,
    /// The pointer is over the hint (between its Enter and Leave).
    on_hint: bool,
    hint_region: Option<Region>,
}

impl FullMap {
    pub fn open(
        compositor: &CompositorState,
        layer_shell: &LayerShell,
        shm: &Shm,
        qh: &QueueHandle<crate::overlay::Overlay>,
        output: Option<&wl_output::WlOutput>,
        view: MapView,
    ) -> Option<FullMap> {
        let hint_region = Region::new(compositor).ok();
        let surface = compositor.create_surface(qh);
        let layer = layer_shell.create_layer_surface(qh, surface, Layer::Overlay, Some("scum-minimap-map"), output);
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.commit();
        let pool = SlotPool::new(1920 * 1080 * 4, shm).ok()?;
        Some(FullMap {
            layer,
            pool,
            configured: false,
            width: 0,
            height: 0,
            cam: None,
            drag: None,
            dragging_opacity: false,
            view,
            ui: UiState::default(),
            dirty: true,
            scum_view: false,
            scum_since: std::time::Instant::now(),
            on_hint: false,
            hint_region,
        })
    }

    fn map_width(&self) -> f64 {
        (self.width - mapui::sidebar_width(self.width, self.height)) as f64
    }

    /// Zoom at which the whole map fits the map area.
    fn fit(&self) -> f64 {
        self.map_width().min(self.height as f64).max(1.0)
    }

    pub fn configure(&mut self, width: u32, height: u32) {
        let first = !self.configured;
        self.width = width.max(1);
        self.height = height.max(1);
        self.configured = true;
        if first {
            if let Some(region) = &self.hint_region {
                let r = mapui::scum_hint_rect(self.width, self.height);
                region.add(r.left() as i32, r.top() as i32, r.width().ceil() as i32, r.height().ceil() as i32);
            }
        }
        if self.cam.is_none() {
            // Opens at 1.0×: the whole map, centred.
            self.cam = Some(MapCamera { mx: 0.5, my: 0.5, px_per_map: self.fit() });
        }
        self.clamp();
        self.dirty = true;
    }

    /// Keeps the map on screen: an axis smaller than the map area is centred,
    /// a larger one may not be dragged past its edge.
    fn clamp(&mut self) {
        let (w, h, fit) = (self.map_width(), self.height as f64, self.fit());
        if let Some(c) = &mut self.cam {
            c.px_per_map = c.px_per_map.clamp(fit, MAX_PX_PER_MAP);
            c.mx = clamp_axis(c.mx, w / 2.0 / c.px_per_map);
            c.my = clamp_axis(c.my, h / 2.0 / c.px_per_map);
        }
    }

    /// Zooms by `factor`, keeping the map point under (x, y) in place.
    fn zoom_at(&mut self, factor: f64, x: f64, y: f64) {
        let (ox, oy) = (x - self.map_width() / 2.0, y - self.height as f64 / 2.0);
        let fit = self.fit();
        let Some(cam) = self.cam.as_mut() else { return };
        // Zooming out past 1.0× hands over to SCUM's own map.
        if factor < 1.0 && cam.px_per_map <= fit * 1.001 {
            self.set_scum_view(true);
            return;
        }
        let (px, py) = (cam.mx + ox / cam.px_per_map, cam.my + oy / cam.px_per_map);
        cam.px_per_map = (cam.px_per_map * factor).clamp(fit, MAX_PX_PER_MAP);
        cam.mx = px - ox / cam.px_per_map;
        cam.my = py - oy / cam.px_per_map;
        self.dirty = true;
    }

    /// A wheel turn read from the mouse itself: on the hint it brings our map back.
    pub fn device_wheel(&mut self) {
        if self.scum_view && self.on_hint && self.scum_since.elapsed() > std::time::Duration::from_millis(500) {
            self.set_scum_view(false);
        }
    }

    fn set_scum_view(&mut self, on: bool) {
        if on == self.scum_view {
            return;
        }
        self.scum_view = on;
        self.drag = None;
        self.dragging_opacity = false;
        let surface = self.layer.wl_surface();
        self.on_hint = false;
        if on {
            self.scum_since = std::time::Instant::now();
            surface.set_input_region(self.hint_region.as_ref().map(|r| r.wl_region()));
        } else {
            // Back at 1.0×: the whole map, centred, taking the whole screen's mouse again.
            surface.set_input_region(None);
            self.cam = Some(MapCamera { mx: 0.5, my: 0.5, px_per_map: self.fit() });
        }
        self.dirty = true;
    }

    pub fn pointer_events(
        &mut self,
        events: &[PointerEvent],
        player: Option<Position>,
        renderer: &Renderer,
        target: Option<&Target>,
    ) -> Vec<MapCommand> {
        let categories = &renderer.pois.categories;
        let mut commands = Vec::new();
        for e in events {
            if &e.surface != self.layer.wl_surface() {
                continue;
            }
            let (x, y) = e.position;
            if std::env::var_os("SCUM_MINIMAP_DEBUG_POINTER").is_some() {
                eprintln!("pointer: scum_view={} at ({x:.0},{y:.0}) {:?}", self.scum_view, e.kind);
            }
            if self.scum_view {
                // The input region is only the hint, so every event here is on
                // it. Any wheel turn counts: with natural scrolling or some
                // mice "up" arrives as a positive value or only as a stop.
                let back = match e.kind {
                    PointerEventKind::Press { button: BTN_LEFT, .. } => true,
                    PointerEventKind::Axis { .. } => self.scum_since.elapsed() > std::time::Duration::from_millis(500),
                    PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                        self.on_hint = true;
                        false
                    }
                    PointerEventKind::Leave { .. } => {
                        self.on_hint = false;
                        false
                    }
                    _ => false,
                };
                if back {
                    self.set_scum_view(false);
                }
                continue;
            }
            let in_sidebar = x >= self.map_width();
            match e.kind {
                PointerEventKind::Press { button: BTN_LEFT, .. } => match self.ui.hit(x as f32, y as f32).cloned() {
                    Some(Action::ZoomIn) => self.zoom_at(1.5, self.map_width() / 2.0, self.height as f64 / 2.0),
                    Some(Action::ZoomOut) => self.zoom_at(1.0 / 1.5, self.map_width() / 2.0, self.height as f64 / 2.0),
                    Some(Action::ZoomReset) => {
                        let fit = self.fit();
                        self.cam = Some(MapCamera { mx: 0.5, my: 0.5, px_per_map: fit });
                        self.dirty = true;
                    }
                    Some(Action::Opacity) => {
                        self.dragging_opacity = true;
                        self.view.opacity = self.ui.opacity_at(x as f32);
                        self.dirty = true;
                    }
                    Some(Action::Settings) => commands.push(MapCommand::OpenSettings),
                    Some(Action::ClearTarget) => commands.push(MapCommand::ClearTarget),
                    Some(Action::CenterPlayer) => {
                        if let (Some(p), Some(cam)) = (player, self.cam.as_mut()) {
                            (cam.mx, cam.my) = p.map_point();
                            self.dirty = true;
                        }
                    }
                    Some(Action::Nothing) => {}
                    Some(action) => {
                        if mapui::apply(&action, &mut self.view, &mut self.ui, categories) {
                            commands.push(MapCommand::Save);
                        }
                        self.dirty = true;
                    }
                    None if !in_sidebar => {
                        if let Some(cam) = &self.cam {
                            self.drag = Some((x, y, cam.mx, cam.my));
                        }
                    }
                    None => {}
                },
                PointerEventKind::Release { button: BTN_LEFT, .. } => {
                    self.drag = None;
                    if self.dragging_opacity {
                        self.dragging_opacity = false;
                        commands.push(MapCommand::Save);
                    }
                }
                PointerEventKind::Press { button: BTN_RIGHT, .. } if !in_sidebar && self.ui.hit(x as f32, y as f32).is_none() => {
                    if let Some(command) = self.pick_target(x, y, renderer, target) {
                        commands.push(command);
                    }
                }
                PointerEventKind::Motion { .. } => {
                    if self.dragging_opacity {
                        self.view.opacity = self.ui.opacity_at(x as f32);
                        self.dirty = true;
                    } else if let (Some((sx, sy, mx, my)), Some(cam)) = (self.drag, self.cam.as_mut()) {
                        cam.mx = mx - (x - sx) / cam.px_per_map;
                        cam.my = my - (y - sy) / cam.px_per_map;
                        self.dirty = true;
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let steps = if vertical.discrete != 0 {
                        vertical.discrete as f64
                    } else if vertical.value120 != 0 {
                        vertical.value120 as f64 / 120.0
                    } else {
                        vertical.absolute / 15.0
                    };
                    if steps == 0.0 {
                        continue;
                    }
                    if in_sidebar {
                        self.ui.scroll_by((steps * 48.0) as f32 * mapui::scale(self.height));
                    } else {
                        self.zoom_at(1.25f64.powf(-steps), x, y);
                    }
                    self.dirty = true;
                }
                _ => {}
            }
        }
        self.clamp();
        commands
    }

    /// Right click on the map: the target there (nearest shown POI within reach, else the
    /// point itself), or clearing the current target when it was clicked.
    fn pick_target(&self, x: f64, y: f64, renderer: &Renderer, current: Option<&Target>) -> Option<MapCommand> {
        let cam = self.cam?;
        let to_screen = |mx: f64, my: f64| {
            ((mx - cam.mx) * cam.px_per_map + self.map_width() / 2.0, (my - cam.my) * cam.px_per_map + self.height as f64 / 2.0)
        };
        let near = |mx: f32, my: f32, reach: f64| {
            let (sx, sy) = to_screen(mx as f64, my as f64);
            let d = ((sx - x).powi(2) + (sy - y).powi(2)).sqrt();
            (d <= reach).then_some(d)
        };
        let reach = 14.0 * mapui::scale(self.height) as f64;
        if let Some(t) = current {
            if near(t.point.0, t.point.1, reach).is_some() {
                return Some(MapCommand::ClearTarget);
            }
        }
        let pois = &renderer.pois;
        let best = pois
            .markers
            .iter()
            .filter(|m| pois.categories.get(&m.category).is_some_and(|c| self.view.shows(c)))
            .filter_map(|m| near(m.x, m.y, reach).map(|d| (d, m)))
            .min_by(|a, b| a.0.total_cmp(&b.0));
        let target = match best {
            Some((_, m)) => {
                let category = pois.categories.get(&m.category);
                let category_name = category.map(|c| renderer.names_de.get(&c.name).cloned().unwrap_or_else(|| c.name.clone()));
                let name = match (&m.title, category_name) {
                    (Some(t), _) if !t.trim().is_empty() => t.trim().to_string(),
                    (_, Some(c)) => format!("{c} ({})", crate::data::sector(m.x as f64, m.y as f64)),
                    _ => "Markierung".to_string(),
                };
                Target { point: (m.x, m.y), name }
            }
            None => {
                let mx = cam.mx + (x - self.map_width() / 2.0) / cam.px_per_map;
                let my = cam.my + (y - self.height as f64 / 2.0) / cam.px_per_map;
                if !(0.0..=1.0).contains(&mx) || !(0.0..=1.0).contains(&my) {
                    return None;
                }
                Target { point: (mx as f32, my as f32), name: format!("Punkt in {}", crate::data::sector(mx, my)) }
            }
        };
        Some(MapCommand::SetTarget(target))
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some() || self.dragging_opacity
    }

    /// Pointer over the sidebar or the zoom/opacity controls.
    pub fn over_controls(&self, x: f64, y: f64) -> bool {
        self.scum_view || x >= self.map_width() || self.ui.hit(x as f32, y as f32).is_some()
    }

    pub fn draw(&mut self, renderer: &mut Renderer, player: Option<Position>, map_key: &str, nav: Option<crate::render::Nav>) {
        if !self.configured || !self.dirty {
            return;
        }
        let Some(cam) = self.cam else { return };
        let (w, h) = (self.width, self.height);
        let Ok((buffer, canvas)) = self.pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888) else {
            return;
        };
        let pixmap = if self.scum_view {
            renderer.draw_scum_hint(w, h)
        } else {
            renderer.draw_full_map(w, h, &cam, player, &self.view, &mut self.ui, map_key, nav)
        };
        to_argb8888(&pixmap, canvas, 1.0);
        let surface = self.layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            self.layer.commit();
        }
        self.dirty = false;
    }
}

/// `half` is half the window in map units along this axis.
fn clamp_axis(centre: f64, half: f64) -> f64 {
    if half >= 0.5 { 0.5 } else { centre.clamp(half, 1.0 - half) }
}

#[cfg(test)]
mod tests {
    use super::clamp_axis;

    #[test]
    fn centres_small_axis_and_keeps_edges() {
        assert_eq!(clamp_axis(0.1, 0.6), 0.5);
        assert_eq!(clamp_axis(0.1, 0.2), 0.2);
        assert_eq!(clamp_axis(0.95, 0.2), 0.8);
        assert_eq!(clamp_axis(0.4, 0.2), 0.4);
    }
}
