//! The big map's state and mouse handling, independent of the window system:
//! camera (zoom/pan), sidebar clicks, navigation target picking and the
//! "SCUM's own map" mode. The Wayland layer surface (Linux) and the layered
//! window (Windows) only feed it pointer events and show what it draws.

use crate::data::Position;
use crate::mapui::{self, Action, MapView, UiState};
use crate::nav::Target;
use crate::render::{MapCamera, Nav, Renderer};
use std::time::{Duration, Instant};
use tiny_skia::Pixmap;

const MAX_PX_PER_MAP: f64 = 14481.0 * 2.5;

/// Requests from the map to the app, which owns the config and the target.
#[derive(Debug, PartialEq)]
pub enum MapCommand {
    /// The view changed: store it in config.toml.
    Save,
    OpenSettings,
    SetTarget(Target),
    ClearTarget,
    /// Share the current target as our group marker, or take the marker back.
    TogglePin,
}

/// What happened to the pointer over the map window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PointerKind {
    Enter,
    Leave,
    Motion,
    LeftDown,
    LeftUp,
    RightDown,
    /// Wheel turned by this many notches; positive means towards the user
    /// (zoom out), as on Wayland. 0.0: a wheel event without a known amount.
    Wheel(f64),
}

#[derive(Clone, Copy, Debug)]
pub struct PointerInput {
    pub x: f64,
    pub y: f64,
    pub kind: PointerKind,
}

/// The mouse cursor the map wants at a point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    Default,
    Grab,
    Grabbing,
}

pub struct MapCtl {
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
    pub scum_view: bool,
    /// When SCUM's map was revealed; the rest of that wheel gesture is ignored.
    scum_since: Instant,
    /// The pointer is over the hint (between its Enter and Leave).
    on_hint: bool,
}

impl MapCtl {
    pub fn new(view: MapView) -> MapCtl {
        MapCtl {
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
            scum_since: Instant::now(),
            on_hint: false,
        }
    }

    fn map_width(&self) -> f64 {
        (self.width - mapui::sidebar_width(self.width, self.height)) as f64
    }

    /// Zoom at which the whole map fits the map area.
    fn fit(&self) -> f64 {
        self.map_width().min(self.height as f64).max(1.0)
    }

    /// The window got its size (first time or a resize).
    pub fn configure(&mut self, width: u32, height: u32) {
        self.width = width.max(1);
        self.height = height.max(1);
        self.configured = true;
        if self.cam.is_none() {
            // Opens at 1.0×: the whole map, centred.
            self.cam = Some(MapCamera { mx: 0.5, my: 0.5, px_per_map: self.fit() });
        }
        self.clamp();
        self.dirty = true;
    }

    /// The small hint that stays clickable while SCUM's map shows.
    pub fn hint_rect(&self) -> tiny_skia::Rect {
        mapui::scum_hint_rect(self.width, self.height)
    }

    /// Keeps the map on screen: an axis smaller than the map area is centred
    /// (horizontally on the screen, see below), a larger one may not be dragged past its edge.
    fn clamp(&mut self) {
        let (w, h, fit) = (self.map_width(), self.height as f64, self.fit());
        if let Some(c) = &mut self.cam {
            c.px_per_map = c.px_per_map.clamp(fit, MAX_PX_PER_MAP);
            c.mx = if c.px_per_map <= w {
                // Narrower than the map area: centred on the whole screen like
                // SCUM's own map (sidebar permitting), so switching looks seamless.
                let screen_x = (self.width as f64 / 2.0).clamp(c.px_per_map / 2.0, w - c.px_per_map / 2.0);
                0.5 - (screen_x - w / 2.0) / c.px_per_map
            } else {
                clamp_axis(c.mx, w / 2.0 / c.px_per_map)
            };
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
        if self.scum_view && self.on_hint && self.scum_since.elapsed() > Duration::from_millis(500) {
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
        self.on_hint = false;
        if on {
            self.scum_since = Instant::now();
        } else {
            // Back at 1.0×: the whole map, centred.
            self.cam = Some(MapCamera { mx: 0.5, my: 0.5, px_per_map: self.fit() });
            self.clamp();
        }
        self.dirty = true;
    }

    pub fn pointer_events(
        &mut self,
        events: &[PointerInput],
        player: Option<Position>,
        renderer: &Renderer,
        target: Option<&Target>,
    ) -> Vec<MapCommand> {
        let categories = &renderer.pois.categories;
        let mut commands = Vec::new();
        for e in events {
            let (x, y) = (e.x, e.y);
            if std::env::var_os("SCUM_MINIMAP_DEBUG_POINTER").is_some() {
                eprintln!("pointer: scum_view={} at ({x:.0},{y:.0}) {:?}", self.scum_view, e.kind);
            }
            if self.scum_view {
                // Only the hint takes the mouse now, so every event here is on
                // it. Any wheel turn counts: with natural scrolling or some
                // mice "up" arrives as a positive value or only as a stop.
                let r = self.hint_rect();
                let (fx, fy) = (x as f32, y as f32);
                let on_hint = fx >= r.left() && fx <= r.right() && fy >= r.top() && fy <= r.bottom();
                let back = match e.kind {
                    PointerKind::LeftDown => on_hint,
                    PointerKind::Wheel(_) => on_hint && self.scum_since.elapsed() > Duration::from_millis(500),
                    PointerKind::Enter | PointerKind::Motion => {
                        self.on_hint = on_hint;
                        false
                    }
                    PointerKind::Leave => {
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
                PointerKind::LeftDown => match self.ui.hit(x as f32, y as f32).cloned() {
                    Some(Action::ZoomIn) => self.zoom_at(1.5, self.map_width() / 2.0, self.height as f64 / 2.0),
                    Some(Action::ZoomOut) => self.zoom_at(1.0 / 1.5, self.map_width() / 2.0, self.height as f64 / 2.0),
                    Some(Action::ZoomReset) => {
                        let fit = self.fit();
                        self.cam = Some(MapCamera { mx: 0.5, my: 0.5, px_per_map: fit });
                        self.clamp();
                        self.dirty = true;
                    }
                    Some(Action::Opacity) => {
                        self.dragging_opacity = true;
                        self.view.opacity = self.ui.opacity_at(x as f32);
                        self.dirty = true;
                    }
                    Some(Action::Settings) => commands.push(MapCommand::OpenSettings),
                    Some(Action::ClearTarget) => commands.push(MapCommand::ClearTarget),
                    Some(Action::TogglePin) => commands.push(MapCommand::TogglePin),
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
                PointerKind::LeftUp => {
                    self.drag = None;
                    if self.dragging_opacity {
                        self.dragging_opacity = false;
                        commands.push(MapCommand::Save);
                    }
                }
                PointerKind::RightDown if !in_sidebar && self.ui.hit(x as f32, y as f32).is_none() => {
                    if let Some(command) = self.pick_target(x, y, renderer, target) {
                        commands.push(command);
                    }
                }
                PointerKind::Motion => {
                    if self.dragging_opacity {
                        self.view.opacity = self.ui.opacity_at(x as f32);
                        self.dirty = true;
                    } else if let (Some((sx, sy, mx, my)), Some(cam)) = (self.drag, self.cam.as_mut()) {
                        cam.mx = mx - (x - sx) / cam.px_per_map;
                        cam.my = my - (y - sy) / cam.px_per_map;
                        self.dirty = true;
                    }
                }
                PointerKind::Wheel(steps) => {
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
        // Group markers and the others' targets come before map markers.
        let shared = renderer
            .group_points()
            .into_iter()
            .filter_map(|gp| near(gp.point.x, gp.point.y, reach * 1.3).map(|d| (d, gp)))
            .min_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, gp)) = shared {
            return Some(MapCommand::SetTarget(Target { point: (gp.point.x, gp.point.y), name: gp.label }));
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

    /// The cursor to show at (x, y).
    pub fn cursor(&self, x: f64, y: f64) -> Cursor {
        if self.dragging() {
            Cursor::Grabbing
        } else if self.over_controls(x, y) {
            Cursor::Default
        } else {
            Cursor::Grab
        }
    }

    /// A new picture when something changed since the last one.
    pub fn draw(&mut self, renderer: &mut Renderer, player: Option<Position>, map_key: &str, nav: Option<Nav>) -> Option<Pixmap> {
        if !self.configured || !self.dirty {
            return None;
        }
        let cam = self.cam?;
        let (w, h) = (self.width, self.height);
        let pixmap = if self.scum_view {
            renderer.draw_scum_hint(w, h)
        } else {
            renderer.draw_full_map(w, h, &cam, player, &self.view, &mut self.ui, map_key, nav)
        };
        self.dirty = false;
        Some(pixmap)
    }
}

/// `half` is half the window in map units along this axis.
fn clamp_axis(centre: f64, half: f64) -> f64 {
    if half >= 0.5 { 0.5 } else { centre.clamp(half, 1.0 - half) }
}

#[cfg(test)]
mod tests {
    use super::{clamp_axis, MapCtl};
    use crate::mapui::MapView;

    /// At 1.0× on 1920×1080 the map lies where SCUM's own map does: x 420–1500.
    #[test]
    fn opens_where_scums_map_is() {
        let mut m = MapCtl::new(MapView::from_config(&crate::config::Config::default()));
        m.configure(1920, 1080);
        let cam = m.cam.unwrap();
        let left = (0.0 - cam.mx) * cam.px_per_map + m.map_width() / 2.0;
        assert!((left - 420.0).abs() < 0.5, "left edge {left}");
        assert!((cam.px_per_map - 1080.0).abs() < 0.5);
    }

    #[test]
    fn centres_small_axis_and_keeps_edges() {
        assert_eq!(clamp_axis(0.1, 0.6), 0.5);
        assert_eq!(clamp_axis(0.1, 0.2), 0.2);
        assert_eq!(clamp_axis(0.95, 0.2), 0.8);
        assert_eq!(clamp_axis(0.4, 0.2), 0.4);
    }
}
