//! Software rendering of the compact minimap into a tiny-skia pixmap.

use crate::data::{sector, Category, Pois, Position, Tiles, MAP_METRES, TILE};
use crate::mapui::{MapView, UiState};
use crate::nav::{format_distance, format_duration, Route, Target};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tiny_skia::{
    Color, FillRule, FilterQuality, Mask, Paint, PathBuilder, Pixmap, PixmapPaint, Rect, Stroke, Transform,
};

pub const STATUS_HEIGHT: u32 = 46;
const GAP: u32 = 6;

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// SCUM not seen yet / no position received.
    Waiting,
    Tracking,
    ChatPaused,
    Error(String),
}

pub struct Frame<'a> {
    pub position: Option<Position>,
    pub status: &'a Status,
    pub view_metres: f64,
    pub rotate: bool,
    pub nav: Option<Nav<'a>>,
    /// In-game time ("14:05") and whether it is daylight; `None`: clock not set.
    pub clock: Option<(String, bool)>,
}

/// Active navigation: target and the current route to it.
#[derive(Clone, Copy)]
pub struct Nav<'a> {
    pub target: &'a Target,
    pub route: &'a Route,
}

const ROUTE: [u8; 3] = [90, 190, 255];

/// Camera of the full map: centre in normalised map coordinates and zoom.
#[derive(Clone, Copy, Debug)]
pub struct MapCamera {
    pub mx: f64,
    pub my: f64,
    pub px_per_map: f64,
}

pub struct Renderer {
    pub tiles: Tiles,
    pub pois: Pois,
    /// Markers per category id.
    pub counts: HashMap<i32, usize>,
    /// German category names.
    pub names_de: HashMap<String, String>,
    font: fontdue::Font,
    sections: HashSet<String>,
    pub size: u32,
    /// Other group members, drawn on the minimap and the full map.
    pub group: Vec<crate::group::Member>,
    /// Status and members of each group for the full map (empty: no group).
    pub group_cards: Vec<crate::group::GroupCard>,
    /// Routes of members who share their navigation (index into `group`).
    pub group_routes: Vec<(usize, Route)>,
    /// Our own group marker and our colour.
    pub own_pin: Option<(crate::group::SharedPoint, [u8; 3])>,
}

/// A shared point to draw: a member's target or a group marker.
pub(crate) struct GroupPoint<'a> {
    pub point: &'a crate::group::SharedPoint,
    pub color: [u8; 3],
    /// Shown next to it: "Name: marker name".
    pub label: String,
    pub pin: bool,
}

impl Renderer {
    pub fn new(data: &Path, size: u32, sections: &[String]) -> Result<Renderer> {
        let tiles = Tiles::open(&data.join("map-tiles.bin"))?;
        let pois = Pois::load(&data.join("scummap.bin"))?;
        let font = load_font(data)?;
        let mut counts = HashMap::new();
        for m in &pois.markers {
            *counts.entry(m.category).or_insert(0) += 1;
        }
        let names_de = crate::data::load_category_names(data);
        Ok(Renderer { tiles, pois, counts, names_de, font, sections: sections.iter().cloned().collect(), size: size.max(120), group: Vec::new(), group_cards: Vec::new(), group_routes: Vec::new(), own_pin: None })
    }

    pub fn set_options(&mut self, size: u32, sections: &[String]) {
        self.size = size.max(120);
        self.sections = sections.iter().cloned().collect();
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.size, self.size + GAP + STATUS_HEIGHT)
    }

    pub fn draw(&mut self, frame: &Frame) -> Pixmap {
        let (w, h) = self.dimensions();
        let mut pm = Pixmap::new(w, h).expect("pixmap");
        let size = self.size as f32;
        let (cx, cy, radius) = (size / 2.0, size / 2.0, size / 2.0 - 2.0);

        let mut mask = Mask::new(w, h).expect("mask");
        let circle = PathBuilder::from_circle(cx, cy, radius).expect("circle");
        mask.fill_path(&circle, FillRule::Winding, true, Transform::identity());

        // Background disc (water colour) so missing tiles are not transparent.
        pm.fill_path(&circle, &paint(Color::from_rgba8(14, 22, 28, 235)), FillRule::Winding, Transform::identity(), None);

        if let Some(pos) = frame.position {
            let (mx, my) = pos.map_point();
            let (hx, hy) = pos.heading();
            let heading_deg = hy.atan2(hx).to_degrees() as f32;
            let rotation = if frame.rotate { -90.0 - heading_deg } else { 0.0 };
            let px_per_map = MAP_METRES / frame.view_metres * size as f64;
            self.draw_tiles(&mut pm, Some(&mask), (size as f64 / 2.0, size as f64 / 2.0), mx, my, px_per_map, rotation, cx, cy);
            let sections = self.sections.clone();
            self.draw_pois(&mut pm, Some(&mask), size as f64 / 2.0, &|c: &Category| sections.contains(&c.section), 13.0, mx, my, px_per_map, rotation, cx, cy);
            let tf = Transform::from_translate(cx, cy).pre_rotate(rotation);
            let to_px = |p: (f32, f32)| (((p.0 as f64 - mx) * px_per_map) as f32, ((p.1 as f64 - my) * px_per_map) as f32);
            if let Some(nav) = frame.nav {
                draw_route(&mut pm, nav.route, to_px, tf, 3.5, Some(&mask));
                let (tx, ty) = to_px(nav.target.point);
                let mut t = tiny_skia::Point::from_xy(tx, ty);
                tf.map_point(&mut t);
                if ((t.x - cx).powi(2) + (t.y - cy).powi(2)).sqrt() < radius - 8.0 {
                    draw_target(&mut pm, t.x, t.y, 1.0);
                }
            }
            self.draw_group_routes(&mut pm, to_px, tf, 2.0, Some(&mask));
            let inside = |gx: f32, gy: f32| {
                let (px, py) = to_px((gx, gy));
                let mut p = tiny_skia::Point::from_xy(px, py);
                tf.map_point(&mut p);
                (((p.x - cx).powi(2) + (p.y - cy).powi(2)).sqrt() < radius - 8.0).then_some((p.x, p.y))
            };
            self.draw_group_points(&mut pm, inside, 0.8, 0.0, Some(&mask));
            // Group members: inside the circle as arrows, outside as markers on the ring.
            let mut outside = Vec::new();
            for m in &self.group {
                let Some(mp) = m.position else { continue };
                let (gx, gy) = mp.map_point();
                let mut p = tiny_skia::Point::from_xy(((gx - mx) * px_per_map) as f32, ((gy - my) * px_per_map) as f32);
                tf.map_point(&mut p);
                let (dx, dy) = (p.x - cx, p.y - cy);
                if (dx * dx + dy * dy).sqrt() < radius - 10.0 {
                    let (mhx, mhy) = mp.heading();
                    let heading = mhy.atan2(mhx).to_degrees() as f32 + rotation;
                    self.draw_member(&mut pm, p.x, p.y, heading, m, 0.85, Some(&mask));
                } else {
                    outside.push((dy.atan2(dx), m));
                }
            }
            draw_player(&mut pm, cx, cy, if frame.rotate { -90.0 } else { heading_deg });
            if frame.rotate {
                self.draw_north(&mut pm, rotation, cx, cy, radius);
            }
            // Ring.
            let mut stroke = Stroke::default();
            stroke.width = 2.0;
            pm.stroke_path(&circle, &paint(Color::from_rgba8(255, 181, 71, 220)), &stroke, Transform::identity(), None);
            // Target outside the circle: arrow on the ring pointing at it.
            if let Some(nav) = frame.nav {
                let (tx, ty) = to_px(nav.target.point);
                let mut t = tiny_skia::Point::from_xy(tx, ty);
                tf.map_point(&mut t);
                let (dx, dy) = (t.x - cx, t.y - cy);
                let d = (dx * dx + dy * dy).sqrt();
                if d >= radius - 8.0 {
                    let angle = dy.atan2(dx);
                    let (ex, ey) = (cx + angle.cos() * (radius - 9.0), cy + angle.sin() * (radius - 9.0));
                    draw_edge_arrow(&mut pm, ex, ey, angle.to_degrees());
                }
            }
            for (angle, m) in outside {
                let (ex, ey) = (cx + angle.cos() * (radius - 7.0), cy + angle.sin() * (radius - 7.0));
                draw_member_edge(&mut pm, ex, ey, member_color(m));
            }
        } else {
            let mut stroke = Stroke::default();
            stroke.width = 2.0;
            pm.stroke_path(&circle, &paint(Color::from_rgba8(255, 181, 71, 220)), &stroke, Transform::identity(), None);
        }

        self.draw_status(&mut pm, frame);
        pm
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_tiles(&mut self, pm: &mut Pixmap, mask: Option<&Mask>, (half_w, half_h): (f64, f64), mx: f64, my: f64, px_per_map: f64, rotation: f32, cx: f32, cy: f32) {
        let level = self.tiles.level_for(px_per_map);
        let (lw, lh) = (self.tiles.levels[level].width as f64, self.tiles.levels[level].height as f64);
        let (cols, rows) = (self.tiles.levels[level].columns, self.tiles.levels[level].rows);
        let scale = px_per_map / lw; // screen px per level px
        let (lcx, lcy) = (mx * lw, my * lh);
        let (hw, hh) = (half_w / scale + 2.0, half_h / scale + 2.0);
        let t = TILE as f64;
        let c0 = ((lcx - hw) / t).floor().max(0.0) as u32;
        let r0 = ((lcy - hh) / t).floor().max(0.0) as u32;
        let c1 = (((lcx + hw) / t).floor() as i64).clamp(-1, cols as i64 - 1);
        let r1 = (((lcy + hh) / t).floor() as i64).clamp(-1, rows as i64 - 1);
        let visible = ((c1 - c0 as i64 + 1).max(0) * (r1 - r0 as i64 + 1).max(0)) as usize;
        self.tiles.cache_limit = crate::data::CACHE_MIN.max(visible * 3 / 2);
        let ppaint = PixmapPaint { quality: FilterQuality::Bilinear, ..PixmapPaint::default() };
        for row in r0 as i64..=r1 {
            for col in c0 as i64..=c1 {
                let (col, row) = (col as u32, row as u32);
                let Some(tile) = self.tiles.tile(level, col, row) else { continue };
                let tf = Transform::from_translate(cx, cy)
                    .pre_rotate(rotation)
                    .pre_scale(scale as f32, scale as f32)
                    .pre_translate((col as f64 * t - lcx) as f32, (row as f64 * t - lcy) as f32);
                pm.draw_pixmap(0, 0, tile.as_ref(), &ppaint, tf, mask);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_pois(&self, pm: &mut Pixmap, mask: Option<&Mask>, half_px: f64, visible: &dyn Fn(&Category) -> bool, labels_px: f32, mx: f64, my: f64, px_per_map: f64, rotation: f32, cx: f32, cy: f32) {
        let tf = Transform::from_translate(cx, cy).pre_rotate(rotation);
        let reach = half_px / px_per_map;
        let mut labels = Vec::new();
        for m in &self.pois.markers {
            let (dx, dy) = (m.x as f64 - mx, m.y as f64 - my);
            if dx.abs() > reach || dy.abs() > reach {
                continue;
            }
            let Some(cat) = self.pois.categories.get(&m.category) else { continue };
            if !visible(cat) {
                continue;
            }
            let mut p = tiny_skia::Point::from_xy((dx * px_per_map) as f32, (dy * px_per_map) as f32);
            tf.map_point(&mut p);
            let c = cat.color;
            let color = Color::from_rgba8((c >> 16) as u8, (c >> 8) as u8, c as u8, 255);
            let radius = (px_per_map / 3500.0).clamp(2.5, 5.0) as f32;
            if let Some(dot) = PathBuilder::from_circle(p.x, p.y, radius) {
                pm.fill_path(&dot, &paint(color), FillRule::Winding, Transform::identity(), mask);
                let mut s = Stroke::default();
                s.width = 1.2;
                pm.stroke_path(&dot, &paint(Color::from_rgba8(10, 12, 14, 220)), &s, Transform::identity(), mask);
            }
            if matches!(m.category, 26 | 27 | 80) {
                if let Some(t) = &m.title {
                    labels.push((p, t.clone()));
                }
            }
        }
        if labels_px <= 0.0 {
            return;
        }
        for (p, text) in labels {
            let width = self.text_width(&text, labels_px);
            self.draw_text(pm, &text, p.x - width / 2.0, p.y - 8.0, labels_px, [240, 240, 235], mask);
        }
    }

    /// Draws the full-screen map into a `w`×`h` pixmap: map area on the left,
    /// sidebar on the right (see mapui.rs).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_full_map(
        &mut self,
        w: u32,
        h: u32,
        cam: &MapCamera,
        position: Option<Position>,
        view: &MapView,
        ui: &mut UiState,
        map_key: &str,
        nav: Option<Nav>,
    ) -> Pixmap {
        let mut pm = Pixmap::new(w.max(1), h.max(1)).expect("pixmap");
        let map_w = w - crate::mapui::sidebar_width(w, h);
        let map_rect = Rect::from_xywh(0.0, 0.0, map_w.max(1) as f32, h as f32).unwrap();
        // No background: around the map the game shows through, like around SCUM's own map.
        let mut clip = Mask::new(w.max(1), h.max(1)).expect("mask");
        clip.fill_path(&PathBuilder::from_rect(map_rect), FillRule::Winding, false, Transform::identity());
        let (cx, cy) = (map_w as f32 / 2.0, h as f32 / 2.0);
        // At 1.0× our map lies exactly on SCUM's own map (same place, same
        // scale), so only the overlay is drawn and SCUM's map shows through.
        let overlay_only = cam.px_per_map <= (map_w.min(h) as f64).max(1.0) * 1.001;
        if !overlay_only {
            self.draw_tiles(&mut pm, Some(&clip), (map_w as f64 / 2.0, h as f64 / 2.0), cam.mx, cam.my, cam.px_per_map, 0.0, cx, cy);
        }

        let to_screen = |x: f64, y: f64| ((cx as f64 + (x - cam.mx) * cam.px_per_map) as f32, (cy as f64 + (y - cam.my) * cam.px_per_map) as f32);
        // SCUM's map has its own sector grid.
        let grid = view.grid && !overlay_only;
        if grid {
            let mut grid = PathBuilder::new();
            for i in 0..=5 {
                let k = i as f64 / 5.0;
                let (x0, y0) = to_screen(k, 0.0);
                let (x1, y1) = to_screen(k, 1.0);
                grid.move_to(x0, y0);
                grid.line_to(x1, y1);
                let (x0, y0) = to_screen(0.0, k);
                let (x1, y1) = to_screen(1.0, k);
                grid.move_to(x0, y0);
                grid.line_to(x1, y1);
            }
            if let Some(path) = grid.finish() {
                let mut s = Stroke::default();
                s.width = 1.5;
                pm.stroke_path(&path, &paint(Color::from_rgba8(255, 255, 255, 70)), &s, Transform::identity(), Some(&clip));
            }
            for row in 0..5 {
                for col in 0..5 {
                    let (x, y) = to_screen(col as f64 / 5.0, row as f64 / 5.0);
                    let name = sector((col as f64 + 0.5) / 5.0, (row as f64 + 0.5) / 5.0);
                    self.draw_text(&mut pm, &name, x + 8.0, y + 24.0, 20.0, [255, 210, 140], Some(&clip));
                }
            }
        }

        let half = (map_w.max(h) as f64) / 2.0 * 1.05;
        self.draw_pois(&mut pm, Some(&clip), half, &|c: &Category| view.shows(c), 0.0, cam.mx, cam.my, cam.px_per_map, 0.0, cx, cy);
        // Place names are their own layer, independent of the marker filter.
        if view.labels {
            let px = if cam.px_per_map > 2500.0 {
                15.0
            } else if cam.px_per_map > 1600.0 {
                13.0
            } else {
                12.0
            };
            let mut labels: Vec<(u8, f32, f32, &str)> = Vec::new();
            for m in self.pois.markers.iter().filter(|m| matches!(m.category, 26 | 27 | 80)) {
                let Some(title) = m.title.as_deref() else { continue };
                let (x, y) = to_screen(m.x as f64, m.y as f64);
                if x < -150.0 || x > map_w as f32 + 150.0 || y < -30.0 || y > h as f32 + 30.0 {
                    continue;
                }
                labels.push((label_rank(m.category, title), x, y, title));
            }
            labels.sort_by_key(|l| l.0);
            // Sector names are drawn first; place names keep clear of them.
            let mut blocked = Vec::new();
            if grid {
                for row in 0..5 {
                    for col in 0..5 {
                        let (x, y) = to_screen(col as f64 / 5.0, row as f64 / 5.0);
                        let name = sector((col as f64 + 0.5) / 5.0, (row as f64 + 0.5) / 5.0);
                        blocked.push((x + 6.0, y + 4.0, x + 10.0 + self.text_width(&name, 20.0), y + 28.0));
                    }
                }
            }
            let placed = place_labels(&labels, px, blocked, |t| self.text_width(t, px));
            for (x, baseline, title) in placed {
                self.draw_text(&mut pm, title, x, baseline, px, [240, 240, 235], Some(&clip));
            }
        }

        if let Some(nav) = nav {
            let to_px = |p: (f32, f32)| to_screen(p.0 as f64, p.1 as f64);
            draw_route(&mut pm, nav.route, to_px, Transform::identity(), 4.5, Some(&clip));
            let (tx, ty) = to_screen(nav.target.point.0 as f64, nav.target.point.1 as f64);
            if tx < map_w as f32 {
                draw_target(&mut pm, tx, ty, 1.3);
            }
        }

        {
            let to_px = |p: (f32, f32)| to_screen(p.0 as f64, p.1 as f64);
            self.draw_group_routes(&mut pm, to_px, Transform::identity(), 3.0, Some(&clip));
            let on_map = |x: f32, y: f32| {
                let (sx, sy) = to_screen(x as f64, y as f64);
                (sx < map_w as f32).then_some((sx, sy))
            };
            self.draw_group_points(&mut pm, on_map, 1.1, 13.0 * crate::mapui::scale(h), Some(&clip));
        }
        for m in &self.group {
            let Some(mp) = m.position else { continue };
            let (gx, gy) = mp.map_point();
            let (sx, sy) = to_screen(gx, gy);
            if sx < map_w as f32 {
                let (mhx, mhy) = mp.heading();
                self.draw_member(&mut pm, sx, sy, mhy.atan2(mhx).to_degrees() as f32, m, 1.0, Some(&clip));
            }
        }

        if let Some(p) = position {
            let (px, py) = p.map_point();
            let (sx, sy) = to_screen(px, py);
            let (hx, hy) = p.heading();
            if sx < map_w as f32 {
                draw_player(&mut pm, sx, sy, hy.atan2(hx).to_degrees() as f32);
            }
        }

        // Map opacity applies to the map area only; sidebar and controls stay solid.
        if view.opacity < 1.0 {
            let o = (view.opacity.clamp(0.0, 1.0) * 255.0) as u32;
            let stride = w as usize * 4;
            for row in pm.data_mut().chunks_exact_mut(stride) {
                for b in &mut row[..map_w as usize * 4] {
                    *b = (*b as u32 * o / 255) as u8;
                }
            }
        }

        let fit = (map_w.min(h) as f64).max(1.0);
        self.draw_map_controls(&mut pm, ui, map_w, h, cam.px_per_map / fit, view.opacity, position.is_some());
        if let Some(nav) = nav {
            self.draw_target_card(&mut pm, ui, map_w, h, nav);
        }
        self.draw_group_card(&mut pm, h, position);
        self.draw_sidebar(&mut pm, ui, map_w, w, h, position, view, map_key);
        pm
    }

    /// Every shared point: our marker, the others' markers and their targets.
    pub(crate) fn group_points(&self) -> Vec<GroupPoint<'_>> {
        let mut out = Vec::new();
        if let Some((pin, color)) = &self.own_pin {
            out.push(GroupPoint { point: pin, color: *color, label: format!("Du: {}", pin.name), pin: true });
        }
        for m in &self.group {
            let color = member_color(m);
            if let Some(p) = &m.pin {
                out.push(GroupPoint { point: p, color, label: format!("{}: {}", m.name, p.name), pin: true });
            }
            if let Some(t) = &m.target {
                out.push(GroupPoint { point: t, color, label: format!("Ziel {}", m.name), pin: false });
            }
        }
        out
    }

    /// Routes of the others in their colour, thinner and lighter than ours.
    fn draw_group_routes(&self, pm: &mut Pixmap, to_px: impl Fn((f32, f32)) -> (f32, f32) + Copy, tf: Transform, width: f32, mask: Option<&Mask>) {
        for (i, route) in &self.group_routes {
            if let Some(m) = self.group.get(*i) {
                draw_route_colored(pm, route, to_px, tf, width, member_color(m), 170, mask);
            }
        }
    }

    /// Group markers (pins) and the others' targets (rings), with labels when `labels_px` > 0.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_group_points(&self, pm: &mut Pixmap, to_screen: impl Fn(f32, f32) -> Option<(f32, f32)>, scale: f32, labels_px: f32, mask: Option<&Mask>) {
        for gp in self.group_points() {
            let Some((x, y)) = to_screen(gp.point.x, gp.point.y) else { continue };
            if gp.pin {
                draw_pin(pm, x, y, gp.color, scale, mask);
            } else {
                draw_ring(pm, x, y, gp.color, scale, mask);
            }
            if labels_px > 0.0 {
                let w = self.text_width(&gp.label, labels_px);
                let dy = if gp.pin { -24.0 * scale } else { -12.0 * scale };
                self.draw_text(pm, &gp.label, x - w / 2.0, y + dy, labels_px, gp.color, mask);
            }
        }
    }

    /// A group member: arrow in their colour with their name below.
    #[allow(clippy::too_many_arguments)]
    fn draw_member(&self, pm: &mut Pixmap, x: f32, y: f32, heading_deg: f32, m: &crate::group::Member, scale: f32, mask: Option<&Mask>) {
        let c = member_color(m);
        let tf = Transform::from_translate(x, y).pre_rotate(heading_deg).pre_scale(scale, scale);
        let mut pb = PathBuilder::new();
        pb.move_to(10.0, 0.0);
        pb.line_to(-6.5, -7.0);
        pb.line_to(-2.5, 0.0);
        pb.line_to(-6.5, 7.0);
        pb.close();
        if let Some(p) = pb.finish() {
            pm.fill_path(&p, &paint(Color::from_rgba8(c[0], c[1], c[2], 255)), FillRule::Winding, tf, mask);
            let s = Stroke { width: 1.5, ..Stroke::default() };
            pm.stroke_path(&p, &paint(Color::from_rgba8(10, 12, 14, 255)), &s, tf, mask);
        }
        let px = 12.0 * scale.max(0.9);
        let w = self.text_width(&m.name, px);
        self.draw_text(pm, &m.name, x - w / 2.0, y + 13.0 * scale + px, px, c, mask);
    }

    /// Group members over SCUM's own map. SCUM has no zoom there: the map is a
    /// square as high as the screen, centred (h3adbang3r's screenshot,
    /// 1920×1080: x 420–1500), with the same 5×5 sectors as ours.
    pub(crate) fn draw_group_on_scum_map(&self, pm: &mut Pixmap, w: u32, h: u32) {
        let side = w.min(h) as f64;
        let (left, top) = ((w as f64 - side) / 2.0, (h as f64 - side) / 2.0);
        let scale = (side / 1080.0).clamp(0.8, 2.0) as f32;
        let to_screen = |x: f32, y: f32| Some(((left + x as f64 * side) as f32, (top + y as f64 * side) as f32));
        let to_px = |p: (f32, f32)| ((left + p.0 as f64 * side) as f32, (top + p.1 as f64 * side) as f32);
        self.draw_group_routes(pm, to_px, Transform::identity(), 3.0 * scale, None);
        self.draw_group_points(pm, to_screen, 1.1 * scale, 13.0 * scale, None);
        for m in &self.group {
            let Some(p) = m.position else { continue };
            let (mx, my) = p.map_point();
            if !(0.0..=1.0).contains(&mx) || !(0.0..=1.0).contains(&my) {
                continue;
            }
            let (hx, hy) = p.heading();
            let (x, y) = ((left + mx * side) as f32, (top + my * side) as f32);
            self.draw_member(pm, x, y, hy.atan2(hx).to_degrees() as f32, m, 1.2 * scale, None);
        }
    }

    /// Group status and members with distance, bottom left of the full map.
    fn draw_group_card(&self, pm: &mut Pixmap, h: u32, position: Option<Position>) {
        if self.group_cards.is_empty() {
            return;
        }
        let member_row = |m: &crate::group::Member| {
                let detail = match (m.position, position) {
                    _ if m.stale => "keine Verbindung".to_string(),
                    (Some(theirs), Some(mine)) => {
                        let (ax, ay) = theirs.map_point();
                        let (bx, by) = mine.map_point();
                        format!("{}  ·  {}", sector(ax, ay), format_distance(crate::nav::metres((ax as f32, ay as f32), (bx as f32, by as f32))))
                    }
                    (Some(theirs), None) => {
                        let (ax, ay) = theirs.map_point();
                        sector(ax, ay)
                    }
                    (None, _) => "nicht im Spiel".to_string(),
                };
                (format!("{}  ·  {detail}", m.name), member_color(m))
        };
        // One block per group: its status line, then its members.
        let blocks: Vec<(&str, Vec<(String, [u8; 3])>)> = self
            .group_cards
            .iter()
            .map(|c| (c.status.as_str(), c.members.iter().filter_map(|i| self.group.get(*i)).map(member_row).collect()))
            .collect();
        let s = crate::mapui::scale(h);
        let px = 14.0 * s;
        let width = blocks
            .iter()
            .flat_map(|(status, rows)| std::iter::once(self.text_width(status, px) + 24.0 * s).chain(rows.iter().map(|r| self.text_width(&r.0, px) + 34.0 * s)))
            .fold(220.0 * s, f32::max);
        let row_h = 22.0 * s;
        let gap = 10.0 * s;
        let height = blocks.iter().map(|(_, rows)| 36.0 * s + rows.len() as f32 * row_h).sum::<f32>() + gap * (blocks.len() - 1) as f32;
        // Above the zoom/opacity bar (bottom left, 72 px high incl. margin).
        let (x, top) = (20.0 * s, h as f32 - 84.0 * s - height);
        if let Some(r) = Rect::from_xywh(x, top, width, height) {
            crate::mapui::card(pm, r, crate::mapui::SURFACE, crate::mapui::BORDER, 9.0 * s, None);
        }
        let mut y = top;
        for (n, (status, rows)) in blocks.iter().enumerate() {
            if n > 0 {
                if let Some(line) = Rect::from_xywh(x + 12.0 * s, y - gap / 2.0 - 0.5 * s, width - 24.0 * s, 1.0 * s) {
                    let c = crate::mapui::BORDER;
                    pm.fill_rect(line, &paint(Color::from_rgba8(c[0], c[1], c[2], 255)), Transform::identity(), None);
                }
            }
            self.draw_text(pm, status, x + 12.0 * s, y + 23.0 * s, px, [233, 238, 242], None);
            for (i, (text, c)) in rows.iter().enumerate() {
                let ry = y + 34.0 * s + i as f32 * row_h;
                if let Some(dot) = PathBuilder::from_circle(x + 18.0 * s, ry + 10.0 * s, 5.0 * s) {
                    pm.fill_path(&dot, &paint(Color::from_rgba8(c[0], c[1], c[2], 255)), FillRule::Winding, Transform::identity(), None);
                }
                self.draw_text(pm, text, x + 30.0 * s, ry + 15.0 * s, px, [210, 216, 222], None);
            }
            y += 36.0 * s + rows.len() as f32 * row_h + gap;
        }
    }

    fn draw_north(&self, pm: &mut Pixmap, rotation: f32, cx: f32, cy: f32, radius: f32) {
        let mut p = tiny_skia::Point::from_xy(0.0, -(radius - 12.0));
        Transform::from_rotate(rotation).map_point(&mut p);
        if let Some(c) = PathBuilder::from_circle(cx + p.x, cy + p.y, 9.0) {
            pm.fill_path(&c, &paint(Color::from_rgba8(10, 12, 14, 220)), FillRule::Winding, Transform::identity(), None);
        }
        let w = self.text_width("N", 12.0);
        self.draw_text(pm, "N", cx + p.x - w / 2.0, cy + p.y + 4.5, 12.0, [255, 255, 255], None);
    }

    fn draw_status(&self, pm: &mut Pixmap, frame: &Frame) {
        let top = (self.size + GAP) as f32;
        let rect = Rect::from_xywh(0.0, top, self.size as f32, STATUS_HEIGHT as f32).unwrap();
        pm.fill_rect(rect, &paint(Color::from_rgba8(21, 26, 31, 230)), Transform::identity(), None);
        let accent = Rect::from_xywh(0.0, top, 3.0, STATUS_HEIGHT as f32).unwrap();
        pm.fill_rect(accent, &paint(Color::from_rgba8(255, 181, 71, 255)), Transform::identity(), None);
        let (line1, line2) = match (frame.status, frame.position) {
            (Status::Error(e), _) => ("Fehler".to_string(), e.clone()),
            (Status::ChatPaused, _) => ("Chat aktiv".to_string(), "Position pausiert (Enter/Esc)".to_string()),
            (_, Some(p)) => {
                let (mx, my) = p.map_point();
                let place = self.pois.settlement_at(mx, my).map(|s| s.name.clone()).unwrap_or_else(|| "Wildnis".into());
                (format!("{}  ·  {}", sector(mx, my), place), match frame.nav {
                    Some(nav) => format!("Ziel {}  ·  {}", format_distance(nav.route.metres), format_duration(nav.route.seconds)),
                    None => format!("X {:.0}  Y {:.0}", p.x / 100.0, p.y / 100.0),
                })
            }
            (_, None) => ("Warte auf Position…".to_string(), "Copy Location in SCUM belegen".to_string()),
        };
        // In-game time at the right of the first line, with a sun or moon.
        let mut room = self.size as f32 - 22.0;
        if let Some((time, day)) = &frame.clock {
            let color = if *day { [255, 205, 120] } else { [150, 185, 255] };
            let w = self.text_width(time, 16.0);
            let x = self.size as f32 - 10.0 - w;
            self.draw_text(pm, time, x, top + 19.0, 16.0, color, None);
            draw_sky_icon(pm, x - 10.0, top + 13.5, *day, color);
            room = x - 32.0;
        }
        let line1 = fit(&line1, room, |t| self.text_width(t, 16.0));
        self.draw_text(pm, &line1, 12.0, top + 19.0, 16.0, [233, 238, 242], None);
        self.draw_text(pm, &line2, 12.0, top + 38.0, 13.0, [150, 160, 170], None);
    }

    pub(crate) fn text_width(&self, text: &str, px: f32) -> f32 {
        text.chars().map(|c| self.font.metrics(c, px).advance_width).sum()
    }

    /// Draws text with a dark outline; `y` is the baseline.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_text(&self, pm: &mut Pixmap, text: &str, x: f32, y: f32, px: f32, rgb: [u8; 3], mask: Option<&Mask>) {
        // A black halo keeps light text readable over the map. Dark text (e.g. on the amber
        // accent button) is drawn without it: there the halo only smears the glyphs.
        let dark = rgb[0] as u32 * 3 + rgb[1] as u32 * 6 + rgb[2] as u32 <= 80 * 10;
        let halo = [(-1.0, 0.0, [0, 0, 0]), (1.0, 0.0, [0, 0, 0]), (0.0, -1.0, [0, 0, 0]), (0.0, 1.0, [0, 0, 0]), (0.0, 0.0, rgb)];
        for &(dx, dy, color) in if dark { &halo[4..] } else { &halo[..] } {
            let mut pen = x + dx;
            for ch in text.chars() {
                let (m, bitmap) = self.font.rasterize(ch, px);
                let gx = (pen + m.xmin as f32).round() as i32;
                let gy = (y + dy - m.height as f32 - m.ymin as f32).round() as i32;
                blend_glyph(pm, &bitmap, m.width, m.height, gx, gy, color, mask);
                pen += m.advance_width;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_glyph(pm: &mut Pixmap, coverage: &[u8], gw: usize, gh: usize, gx: i32, gy: i32, rgb: [u8; 3], mask: Option<&Mask>) {
    let (w, h) = (pm.width() as i32, pm.height() as i32);
    let data = pm.data_mut();
    for row in 0..gh as i32 {
        for col in 0..gw as i32 {
            let (x, y) = (gx + col, gy + row);
            if x < 0 || y < 0 || x >= w || y >= h {
                continue;
            }
            let mut a = coverage[(row * gw as i32 + col) as usize] as u32;
            if let Some(m) = mask {
                a = a * m.data()[(y * w + x) as usize] as u32 / 255;
            }
            if a == 0 {
                continue;
            }
            let i = ((y * w + x) * 4) as usize;
            // Premultiplied source-over.
            for c in 0..3 {
                let src = rgb[c] as u32 * a / 255;
                data[i + c] = (src + data[i + c] as u32 * (255 - a) / 255) as u8;
            }
            data[i + 3] = (a + data[i + 3] as u32 * (255 - a) / 255) as u8;
        }
    }
}

/// Draw order of place names: cities, towns, villages, then other named places.
/// Cuts `text` with "…" so it is at most `width` wide.
fn fit(text: &str, width: f32, measure: impl Fn(&str) -> f32) -> String {
    if measure(text) <= width {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let t: String = chars.iter().collect::<String>().trim_end().to_string() + "…";
        if measure(&t) <= width {
            return t;
        }
    }
    String::new()
}

/// Small sun (day) or crescent moon (night) centred at x, y.
fn draw_sky_icon(pm: &mut Pixmap, x: f32, y: f32, day: bool, c: [u8; 3]) {
    let color = Color::from_rgba8(c[0], c[1], c[2], 255);
    if day {
        if let Some(disc) = PathBuilder::from_circle(x, y, 3.6) {
            pm.fill_path(&disc, &paint(color), FillRule::Winding, Transform::identity(), None);
        }
        let mut pb = PathBuilder::new();
        for i in 0..8 {
            let a = i as f32 * std::f32::consts::FRAC_PI_4;
            pb.move_to(x + a.cos() * 5.3, y + a.sin() * 5.3);
            pb.line_to(x + a.cos() * 7.3, y + a.sin() * 7.3);
        }
        if let Some(rays) = pb.finish() {
            let mut stroke = Stroke::default();
            stroke.width = 1.4;
            stroke.line_cap = tiny_skia::LineCap::Round;
            pm.stroke_path(&rays, &paint(color), &stroke, Transform::identity(), None);
        }
    } else {
        // Crescent: a disc with an offset disc cut away.
        let mut mask = Mask::new(pm.width(), pm.height()).expect("mask");
        if let Some(cut) = PathBuilder::from_circle(x + 3.2, y - 2.0, 5.2) {
            mask.fill_path(&cut, FillRule::Winding, true, Transform::identity());
            mask.invert();
        }
        if let Some(disc) = PathBuilder::from_circle(x, y, 6.0) {
            pm.fill_path(&disc, &paint(color), FillRule::Winding, Transform::identity(), Some(&mask));
        }
    }
}

fn label_rank(category: i32, title: &str) -> u8 {
    match category {
        26 if title.contains("City") || title == "Novigrad" => 0,
        27 => 1,
        80 => 2,
        _ => 3,
    }
}

/// Greedy label placement: each label (in priority order) takes the first of
/// above / below / right / left of its marker that overlaps no label placed
/// before it; labels with no free spot, and repeated names, are left out.
/// Returns (left x, baseline y, text).
fn place_labels<'a>(
    labels: &[(u8, f32, f32, &'a str)],
    px: f32,
    blocked: Vec<(f32, f32, f32, f32)>,
    width: impl Fn(&str) -> f32,
) -> Vec<(f32, f32, &'a str)> {
    let mut boxes = blocked;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let (pad, height) = (3.0, px * 1.05);
    for &(_, x, y, title) in labels {
        if !seen.insert(title) {
            continue;
        }
        let w = width(title);
        // Top-left corners of the candidate boxes.
        let candidates = [
            (x - w / 2.0, y - 8.0 - height),
            (x - w / 2.0, y + 8.0),
            (x + 9.0, y - height / 2.0),
            (x - 9.0 - w, y - height / 2.0),
        ];
        let free = candidates.into_iter().find(|&(l, t)| {
            let (r, b) = (l + w, t + height);
            boxes.iter().all(|&(bl, bt, br, bb)| r + pad <= bl || l >= br + pad || b + pad <= bt || t >= bb + pad)
        });
        if let Some((l, t)) = free {
            boxes.push((l, t, l + w, t + height));
            out.push((l, t + px * 0.82, title));
        }
    }
    out
}

/// Route line with a dark casing; `to_px` maps map points to pixels before `tf`.
fn draw_route(pm: &mut Pixmap, route: &Route, to_px: impl Fn((f32, f32)) -> (f32, f32), tf: Transform, width: f32, mask: Option<&Mask>) {
    let mut pb = PathBuilder::new();
    for (i, &p) in route.points.iter().enumerate() {
        let (x, y) = to_px(p);
        if i == 0 { pb.move_to(x, y) } else { pb.line_to(x, y) }
    }
    let Some(path) = pb.finish() else { return };
    let mut s = Stroke { width: width + 3.0, line_cap: tiny_skia::LineCap::Round, line_join: tiny_skia::LineJoin::Round, ..Stroke::default() };
    if !route.on_roads {
        s.dash = tiny_skia::StrokeDash::new(vec![width * 3.0, width * 2.0], 0.0);
    }
    pm.stroke_path(&path, &paint(Color::from_rgba8(8, 20, 34, 200)), &s, tf, mask);
    s.width = width;
    pm.stroke_path(&path, &paint(Color::from_rgba8(ROUTE[0], ROUTE[1], ROUTE[2], 255)), &s, tf, mask);
}

#[allow(clippy::too_many_arguments)]
fn draw_route_colored(pm: &mut Pixmap, route: &Route, to_px: impl Fn((f32, f32)) -> (f32, f32), tf: Transform, width: f32, c: [u8; 3], alpha: u8, mask: Option<&Mask>) {
    let mut pb = PathBuilder::new();
    for (i, &p) in route.points.iter().enumerate() {
        let (x, y) = to_px(p);
        if i == 0 { pb.move_to(x, y) } else { pb.line_to(x, y) }
    }
    let Some(path) = pb.finish() else { return };
    let mut s = Stroke { width: width + 2.0, line_cap: tiny_skia::LineCap::Round, line_join: tiny_skia::LineJoin::Round, ..Stroke::default() };
    s.dash = tiny_skia::StrokeDash::new(vec![width * 3.0, width * 2.0], 0.0);
    pm.stroke_path(&path, &paint(Color::from_rgba8(8, 12, 16, alpha / 2)), &s, tf, mask);
    s.width = width;
    pm.stroke_path(&path, &paint(Color::from_rgba8(c[0], c[1], c[2], alpha)), &s, tf, mask);
}

/// Group marker: a map pin standing on the point.
fn draw_pin(pm: &mut Pixmap, x: f32, y: f32, c: [u8; 3], scale: f32, mask: Option<&Mask>) {
    let tf = Transform::from_translate(x, y).pre_scale(scale, scale);
    let mut pb = PathBuilder::new();
    pb.move_to(0.0, 0.0);
    pb.cubic_to(-3.0, -6.0, -9.0, -10.0, -9.0, -17.0);
    pb.cubic_to(-9.0, -23.0, -5.0, -27.0, 0.0, -27.0);
    pb.cubic_to(5.0, -27.0, 9.0, -23.0, 9.0, -17.0);
    pb.cubic_to(9.0, -10.0, 3.0, -6.0, 0.0, 0.0);
    pb.close();
    if let Some(p) = pb.finish() {
        pm.fill_path(&p, &paint(Color::from_rgba8(c[0], c[1], c[2], 255)), FillRule::Winding, tf, mask);
        let s = Stroke { width: 1.5, ..Stroke::default() };
        pm.stroke_path(&p, &paint(Color::from_rgba8(10, 12, 14, 255)), &s, tf, mask);
    }
    if let Some(dot) = PathBuilder::from_circle(0.0, -17.0, 3.5) {
        pm.fill_path(&dot, &paint(Color::from_rgba8(10, 12, 14, 255)), FillRule::Winding, tf, mask);
    }
}

/// Another member's navigation target: a ring in their colour.
fn draw_ring(pm: &mut Pixmap, x: f32, y: f32, c: [u8; 3], scale: f32, mask: Option<&Mask>) {
    if let Some(p) = PathBuilder::from_circle(x, y, 7.0 * scale) {
        pm.stroke_path(&p, &paint(Color::from_rgba8(10, 12, 14, 255)), &Stroke { width: 5.0 * scale, ..Stroke::default() }, Transform::identity(), mask);
        pm.stroke_path(&p, &paint(Color::from_rgba8(c[0], c[1], c[2], 255)), &Stroke { width: 2.5 * scale, ..Stroke::default() }, Transform::identity(), mask);
    }
    if let Some(p) = PathBuilder::from_circle(x, y, 2.5 * scale) {
        pm.fill_path(&p, &paint(Color::from_rgba8(c[0], c[1], c[2], 255)), FillRule::Winding, Transform::identity(), mask);
    }
}

/// Target marker: ringed dot.
pub(crate) fn draw_target(pm: &mut Pixmap, x: f32, y: f32, scale: f32) {
    for (r, c) in [(9.0, [8, 20, 34]), (7.0, ROUTE), (3.0, [255, 255, 255])] {
        if let Some(p) = PathBuilder::from_circle(x, y, r * scale) {
            pm.fill_path(&p, &paint(Color::from_rgba8(c[0], c[1], c[2], 255)), FillRule::Winding, Transform::identity(), None);
        }
    }
}

fn draw_edge_arrow(pm: &mut Pixmap, x: f32, y: f32, angle_deg: f32) {
    let tf = Transform::from_translate(x, y).pre_rotate(angle_deg);
    let mut pb = PathBuilder::new();
    pb.move_to(8.0, 0.0);
    pb.line_to(-6.0, -7.0);
    pb.line_to(-6.0, 7.0);
    pb.close();
    if let Some(p) = pb.finish() {
        pm.fill_path(&p, &paint(Color::from_rgba8(ROUTE[0], ROUTE[1], ROUTE[2], 255)), FillRule::Winding, tf, None);
        let s = Stroke { width: 1.5, ..Stroke::default() };
        pm.stroke_path(&p, &paint(Color::from_rgba8(8, 20, 34, 255)), &s, tf, None);
    }
}

/// Member colour, greyed out while they are silent.
fn member_color(m: &crate::group::Member) -> [u8; 3] {
    if m.stale {
        let [r, g, b] = m.color;
        let grey = ((r as u32 + g as u32 + b as u32) / 3) as u8;
        [grey / 2 + 50, grey / 2 + 50, grey / 2 + 50]
    } else {
        m.color
    }
}

/// Group member outside the minimap: a dot in their colour on the ring.
fn draw_member_edge(pm: &mut Pixmap, x: f32, y: f32, c: [u8; 3]) {
    if let Some(dot) = PathBuilder::from_circle(x, y, 5.0) {
        pm.fill_path(&dot, &paint(Color::from_rgba8(c[0], c[1], c[2], 255)), FillRule::Winding, Transform::identity(), None);
        let s = Stroke { width: 1.5, ..Stroke::default() };
        pm.stroke_path(&dot, &paint(Color::from_rgba8(10, 12, 14, 255)), &s, Transform::identity(), None);
    }
}

fn draw_player(pm: &mut Pixmap, cx: f32, cy: f32, heading_deg: f32) {
    let tf = Transform::from_translate(cx, cy).pre_rotate(heading_deg);
    // View cone.
    let mut pb = PathBuilder::new();
    pb.move_to(0.0, 0.0);
    pb.line_to(46.0, -24.0);
    pb.quad_to(54.0, 0.0, 46.0, 24.0);
    pb.close();
    if let Some(p) = pb.finish() {
        pm.fill_path(&p, &paint(Color::from_rgba8(255, 181, 71, 70)), FillRule::Winding, tf, None);
    }
    // Arrow.
    let mut pb = PathBuilder::new();
    pb.move_to(11.0, 0.0);
    pb.line_to(-7.0, -7.5);
    pb.line_to(-3.0, 0.0);
    pb.line_to(-7.0, 7.5);
    pb.close();
    if let Some(p) = pb.finish() {
        pm.fill_path(&p, &paint(Color::from_rgba8(255, 181, 71, 255)), FillRule::Winding, tf, None);
        let mut s = Stroke::default();
        s.width = 1.5;
        pm.stroke_path(&p, &paint(Color::from_rgba8(10, 12, 14, 255)), &s, tf, None);
    }
}

pub(crate) fn paint(color: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color);
    p.anti_alias = true;
    p
}

fn load_font(data: &Path) -> Result<fontdue::Font> {
    let mut candidates = vec![
        data.join("fonts/BarlowSemiCondensed-SemiBold.ttf"),
        data.join("fonts/BarlowSemiCondensed-Regular.ttf"),
    ];
    if let Ok(out) = std::process::Command::new("fc-match").args(["-f", "%{file}", "sans:bold"]).output() {
        candidates.push(String::from_utf8_lossy(&out.stdout).trim().into());
    }
    candidates.push("/usr/share/fonts/TTF/DejaVuSans-Bold.ttf".into());
    for path in candidates {
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(font) = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()) {
                return Ok(font);
            }
        }
    }
    None.context("no usable font found (install ttf-dejavu)")
}

/// Converts a premultiplied RGBA pixmap to Wayland ARGB8888 (little endian BGRA) with extra opacity.
pub fn to_argb8888(pm: &Pixmap, out: &mut [u8], opacity: f32) {
    let o = (opacity.clamp(0.0, 1.0) * 255.0) as u32;
    for (src, dst) in pm.data().chunks_exact(4).zip(out.chunks_exact_mut(4)) {
        dst[0] = (src[2] as u32 * o / 255) as u8;
        dst[1] = (src[1] as u32 * o / 255) as u8;
        dst[2] = (src[0] as u32 * o / 255) as u8;
        dst[3] = (src[3] as u32 * o / 255) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::place_labels;

    #[test]
    fn labels_never_overlap() {
        let labels = [(0, 100.0, 100.0, "Big City"), (1, 104.0, 102.0, "Town"), (2, 100.0, 100.0, "Village"), (3, 300.0, 300.0, "Far")];
        let placed = place_labels(&labels, 15.0, Vec::new(), |t| t.len() as f32 * 8.0);
        let boxes: Vec<_> = placed.iter().map(|&(x, b, t)| (x, b - 15.0, x + t.len() as f32 * 8.0, b)).collect();
        for (i, a) in boxes.iter().enumerate() {
            for b in &boxes[i + 1..] {
                assert!(a.2 <= b.0 || b.2 <= a.0 || a.3 <= b.1 || b.3 <= a.1, "{a:?} overlaps {b:?}");
            }
        }
        assert_eq!(placed[0].2, "Big City");
        assert!(placed.iter().any(|p| p.2 == "Far"));
    }
}
