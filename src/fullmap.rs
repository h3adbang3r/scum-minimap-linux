//! Wayland side of the big map opened with SCUM's map key: a second layer
//! surface that takes the mouse but never the keyboard. What it shows and how
//! it reacts to the mouse lives in `mapctl` (shared with Windows).

use crate::mapctl::{PointerInput, PointerKind};
use smithay_client_toolkit::{
    compositor::{CompositorState, Region},
    seat::pointer::{PointerEvent, PointerEventKind},
    shell::{
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface},
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm},
};
use tiny_skia::Pixmap;
use wayland_client::{protocol::wl_output, protocol::wl_shm, QueueHandle};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

pub struct FullMap {
    pub layer: LayerSurface,
    pool: SlotPool,
    hint_region: Option<Region>,
    /// Whether the input region is only the hint (SCUM's own map shows).
    hint_only: bool,
    configured: bool,
}

impl FullMap {
    pub fn open(
        compositor: &CompositorState,
        layer_shell: &LayerShell,
        shm: &Shm,
        qh: &QueueHandle<crate::overlay::Overlay>,
        output: Option<&wl_output::WlOutput>,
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
        Some(FullMap { layer, pool, hint_region, hint_only: false, configured: false })
    }

    /// First configure: the hint's input region is known from the size.
    pub fn configure(&mut self, hint: tiny_skia::Rect) {
        if !self.configured {
            if let Some(region) = &self.hint_region {
                region.add(hint.left() as i32, hint.top() as i32, hint.width().ceil() as i32, hint.height().ceil() as i32);
            }
        }
        self.configured = true;
    }

    /// While SCUM's own map shows only the hint takes the mouse.
    pub fn set_hint_only(&mut self, on: bool) {
        if on == self.hint_only {
            return;
        }
        self.hint_only = on;
        let surface = self.layer.wl_surface();
        if on {
            surface.set_input_region(self.hint_region.as_ref().map(|r| r.wl_region()));
        } else {
            surface.set_input_region(None);
        }
    }

    /// This surface's pointer events in the shared form.
    pub fn pointer_inputs(&self, events: &[PointerEvent]) -> Vec<PointerInput> {
        let mut out = Vec::new();
        for e in events {
            if &e.surface != self.layer.wl_surface() {
                continue;
            }
            let (x, y) = e.position;
            let kind = match e.kind {
                PointerEventKind::Enter { .. } => PointerKind::Enter,
                PointerEventKind::Leave { .. } => PointerKind::Leave,
                PointerEventKind::Motion { .. } => PointerKind::Motion,
                PointerEventKind::Press { button: BTN_LEFT, .. } => PointerKind::LeftDown,
                PointerEventKind::Release { button: BTN_LEFT, .. } => PointerKind::LeftUp,
                PointerEventKind::Press { button: BTN_RIGHT, .. } => PointerKind::RightDown,
                PointerEventKind::Axis { vertical, .. } => PointerKind::Wheel(if vertical.discrete != 0 {
                    vertical.discrete as f64
                } else if vertical.value120 != 0 {
                    vertical.value120 as f64 / 120.0
                } else {
                    vertical.absolute / 15.0
                }),
                _ => continue,
            };
            out.push(PointerInput { x, y, kind });
        }
        out
    }

    pub fn present(&mut self, pixmap: &Pixmap) {
        let (w, h) = (pixmap.width(), pixmap.height());
        let Ok((buffer, canvas)) = self.pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888) else {
            return;
        };
        crate::render::to_argb8888(pixmap, canvas, 1.0);
        let surface = self.layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            self.layer.commit();
        }
    }
}
