//! Full-screen map opened with SCUM's map key: a second layer surface that
//! takes the mouse (drag to pan, wheel to zoom, sidebar clicks) but never the keyboard.

use crate::data::{Category, Position};
use crate::mapui::{self, Action, MapView, UiState};
use crate::render::{to_argb8888, MapCamera, Renderer};
use smithay_client_toolkit::{
    compositor::CompositorState,
    seat::pointer::{PointerEvent, PointerEventKind},
    shell::{
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface},
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm},
};
use std::collections::HashMap;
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
        })
    }

    fn map_width(&self) -> f64 {
        (self.width - mapui::sidebar_width(self.width, self.height)) as f64
    }

    /// Zoom at which the whole map fits the map area.
    fn fit(&self) -> f64 {
        self.map_width().min(self.height as f64).max(1.0)
    }

    pub fn configure(&mut self, width: u32, height: u32, player: Option<Position>) {
        self.width = width.max(1);
        self.height = height.max(1);
        self.configured = true;
        if self.cam.is_none() {
            let fit = self.fit();
            self.cam = Some(match player {
                Some(p) => {
                    let (mx, my) = p.map_point();
                    MapCamera { mx, my, px_per_map: fit * 4.0 }
                }
                None => MapCamera { mx: 0.5, my: 0.5, px_per_map: fit },
            });
        }
        self.clamp();
        self.dirty = true;
    }

    /// Keeps the map on screen: an axis smaller than the map area is centred,
    /// a larger one may not be dragged past its edge.
    fn clamp(&mut self) {
        let (w, h, fit) = (self.map_width(), self.height as f64, self.fit());
        if let Some(c) = &mut self.cam {
            c.px_per_map = c.px_per_map.clamp(fit * 0.9, MAX_PX_PER_MAP);
            c.mx = clamp_axis(c.mx, w / 2.0 / c.px_per_map);
            c.my = clamp_axis(c.my, h / 2.0 / c.px_per_map);
        }
    }

    /// Zooms by `factor`, keeping the map point under (x, y) in place.
    fn zoom_at(&mut self, factor: f64, x: f64, y: f64) {
        let (ox, oy) = (x - self.map_width() / 2.0, y - self.height as f64 / 2.0);
        let fit = self.fit();
        let Some(cam) = self.cam.as_mut() else { return };
        let (px, py) = (cam.mx + ox / cam.px_per_map, cam.my + oy / cam.px_per_map);
        cam.px_per_map = (cam.px_per_map * factor).clamp(fit * 0.9, MAX_PX_PER_MAP);
        cam.mx = px - ox / cam.px_per_map;
        cam.my = py - oy / cam.px_per_map;
        self.dirty = true;
    }

    pub fn pointer_events(
        &mut self,
        events: &[PointerEvent],
        player: Option<Position>,
        categories: &HashMap<i32, Category>,
    ) -> Vec<MapCommand> {
        let mut commands = Vec::new();
        for e in events {
            if &e.surface != self.layer.wl_surface() {
                continue;
            }
            let (x, y) = e.position;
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
                PointerEventKind::Press { button: BTN_RIGHT, .. } if !in_sidebar => {
                    if let (Some(p), Some(cam)) = (player, self.cam.as_mut()) {
                        let (mx, my) = p.map_point();
                        cam.mx = mx;
                        cam.my = my;
                        self.dirty = true;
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

    pub fn dragging(&self) -> bool {
        self.drag.is_some() || self.dragging_opacity
    }

    /// Pointer over the sidebar or the zoom/opacity controls.
    pub fn over_controls(&self, x: f64, y: f64) -> bool {
        x >= self.map_width() || self.ui.hit(x as f32, y as f32).is_some()
    }

    pub fn draw(&mut self, renderer: &mut Renderer, player: Option<Position>, map_key: &str) {
        if !self.configured || !self.dirty {
            return;
        }
        let Some(cam) = self.cam else { return };
        let (w, h) = (self.width, self.height);
        let Ok((buffer, canvas)) = self.pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888) else {
            return;
        };
        let pixmap = renderer.draw_full_map(w, h, &cam, player, &self.view, &mut self.ui, map_key);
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
