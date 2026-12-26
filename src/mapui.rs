//! Sidebar and controls of the full map, modelled on the original MiniMap's
//! map panel: position, layers, POI categories with switches, zoom and opacity.
//! Pure drawing plus hit regions; no platform code, so a Windows build can reuse it.

use crate::config::Config;
use crate::data::{sector, section_label, sort_sections, Category};
use crate::render::{paint, Renderer};
use std::collections::{HashMap, HashSet};
use tiny_skia::{Color, FillRule, Mask, Path, PathBuilder, Pixmap, Rect, Stroke, Transform};

const BG: [u8; 3] = [14, 17, 20];
pub(crate) const SURFACE: [u8; 3] = [24, 29, 34];
pub(crate) const BORDER: [u8; 3] = [46, 56, 66];
const INK: [u8; 3] = [233, 238, 242];
const MUTED: [u8; 3] = [150, 160, 170];
const ACCENT: [u8; 3] = [255, 181, 71];

/// What the full map shows; edited in the sidebar and stored in config.toml.
#[derive(Clone, Debug, PartialEq)]
pub struct MapView {
    pub sections: HashSet<String>,
    pub hidden: HashSet<i32>,
    pub grid: bool,
    pub labels: bool,
    pub opacity: f32,
}

impl MapView {
    pub fn from_config(c: &Config) -> MapView {
        MapView {
            sections: c.map_poi_sections.iter().cloned().collect(),
            hidden: c.map_hidden_categories.iter().copied().collect(),
            grid: c.map_grid,
            labels: c.map_labels,
            opacity: c.map_opacity.clamp(0.2, 1.0),
        }
    }

    pub fn store(&self, c: &mut Config) {
        let mut sections: Vec<String> = self.sections.iter().cloned().collect();
        sort_sections(&mut sections);
        c.map_poi_sections = sections;
        let mut hidden: Vec<i32> = self.hidden.iter().copied().collect();
        hidden.sort_unstable();
        c.map_hidden_categories = hidden;
        c.map_grid = self.grid;
        c.map_labels = self.labels;
        c.map_opacity = (self.opacity * 100.0).round() / 100.0;
    }

    pub fn shows(&self, c: &Category) -> bool {
        self.sections.contains(&c.section) && !self.hidden.contains(&c.id)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Grid,
    Labels,
    /// Section switch: all categories of the section on/off.
    Section(String),
    /// Click on a section row: show/hide its categories.
    Expand(String),
    Category(i32),
    All(bool),
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Opacity,
    Settings,
    /// Centre the map on the player.
    CenterPlayer,
    ClearTarget,
    /// Share the target as group marker / take it back.
    TogglePin,
    /// Background of the sidebar and controls: swallows the click.
    Nothing,
}

pub struct Hit {
    rect: Rect,
    pub action: Action,
}

/// Sidebar state that is not stored in the config.
#[derive(Default)]
pub struct UiState {
    pub scroll: f32,
    pub max_scroll: f32,
    pub expanded: HashSet<String>,
    pub hits: Vec<Hit>,
    /// Left and right end of the opacity slider.
    pub opacity_track: (f32, f32),
}

impl UiState {
    pub fn hit(&self, x: f32, y: f32) -> Option<&Action> {
        self.hits.iter().find(|h| x >= h.rect.left() && x < h.rect.right() && y >= h.rect.top() && y < h.rect.bottom()).map(|h| &h.action)
    }

    pub fn scroll_by(&mut self, dy: f32) {
        self.scroll = (self.scroll + dy).clamp(0.0, self.max_scroll.max(0.0));
    }

    /// Slider value 0.2..1 for a pointer x position.
    pub fn opacity_at(&self, x: f32) -> f32 {
        let (a, b) = self.opacity_track;
        if b <= a {
            return 1.0;
        }
        0.2 + 0.8 * ((x - a) / (b - a)).clamp(0.0, 1.0)
    }
}

/// UI scale: 1 at 1080p, larger on high-resolution screens.
pub fn scale(h: u32) -> f32 {
    (h as f32 / 1080.0).clamp(1.0, 2.0)
}

pub fn sidebar_width(w: u32, h: u32) -> u32 {
    ((340.0 * scale(h)) as u32).min(w / 3)
}

/// Applies a sidebar action to the view; returns true when the config must be saved.
pub fn apply(action: &Action, view: &mut MapView, ui: &mut UiState, categories: &HashMap<i32, Category>) -> bool {
    match action {
        Action::Grid => view.grid = !view.grid,
        Action::Labels => view.labels = !view.labels,
        Action::Section(s) => {
            let on = view.sections.contains(s) && categories.values().any(|c| &c.section == s && !view.hidden.contains(&c.id));
            if on {
                view.sections.remove(s);
            } else {
                view.sections.insert(s.clone());
                // Switching a section on shows all of its categories again.
                for c in categories.values().filter(|c| &c.section == s) {
                    view.hidden.remove(&c.id);
                }
            }
        }
        Action::Expand(s) => {
            if !ui.expanded.remove(s) {
                ui.expanded.insert(s.clone());
            }
            return false;
        }
        Action::Category(id) => {
            let Some(cat) = categories.get(id) else { return false };
            if view.shows(cat) {
                view.hidden.insert(*id);
            } else {
                if !view.sections.contains(&cat.section) {
                    // The section was off: switch it on with only this category.
                    view.sections.insert(cat.section.clone());
                    view.hidden.extend(categories.values().filter(|c| c.section == cat.section).map(|c| c.id));
                }
                view.hidden.remove(id);
            }
        }
        Action::All(on) => {
            view.hidden.clear();
            view.sections = if *on { categories.values().map(|c| c.section.clone()).collect() } else { HashSet::new() };
        }
        _ => return false,
    }
    true
}

fn rgb(c: [u8; 3]) -> Color {
    Color::from_rgba8(c[0], c[1], c[2], 255)
}

fn rounded(r: Rect, radius: f32) -> Option<Path> {
    let k = radius.min(r.width() / 2.0).min(r.height() / 2.0);
    let (l, t, rt, b) = (r.left(), r.top(), r.right(), r.bottom());
    let mut pb = PathBuilder::new();
    pb.move_to(l + k, t);
    pb.line_to(rt - k, t);
    pb.quad_to(rt, t, rt, t + k);
    pb.line_to(rt, b - k);
    pb.quad_to(rt, b, rt - k, b);
    pb.line_to(l + k, b);
    pb.quad_to(l, b, l, b - k);
    pb.line_to(l, t + k);
    pb.quad_to(l, t, l + k, t);
    pb.close();
    pb.finish()
}

pub(crate) fn card(pm: &mut Pixmap, r: Rect, fill: [u8; 3], border: [u8; 3], radius: f32, mask: Option<&Mask>) {
    if let Some(p) = rounded(r, radius) {
        pm.fill_path(&p, &paint(rgb(fill)), FillRule::Winding, Transform::identity(), mask);
        let mut s = Stroke::default();
        s.width = 1.0;
        pm.stroke_path(&p, &paint(rgb(border)), &s, Transform::identity(), mask);
    }
}

fn switch(pm: &mut Pixmap, x: f32, y: f32, s: f32, on: bool, mask: Option<&Mask>) {
    let r = Rect::from_xywh(x, y, 38.0 * s, 20.0 * s).unwrap();
    if let Some(p) = rounded(r, 10.0 * s) {
        let fill = if on { ACCENT } else { BORDER };
        pm.fill_path(&p, &paint(rgb(fill)), FillRule::Winding, Transform::identity(), mask);
    }
    let kx = if on { x + 28.0 * s } else { x + 10.0 * s };
    if let Some(k) = PathBuilder::from_circle(kx, y + 10.0 * s, 7.0 * s) {
        let knob = if on { [20, 22, 25] } else { MUTED };
        pm.fill_path(&k, &paint(rgb(knob)), FillRule::Winding, Transform::identity(), mask);
    }
}

/// Small triangle: pointing right (collapsed) or down (expanded).
fn arrow(pm: &mut Pixmap, x: f32, y: f32, s: f32, down: bool, mask: Option<&Mask>) {
    let mut pb = PathBuilder::new();
    if down {
        pb.move_to(x, y - 3.0 * s);
        pb.line_to(x + 10.0 * s, y - 3.0 * s);
        pb.line_to(x + 5.0 * s, y + 4.0 * s);
    } else {
        pb.move_to(x + 2.0 * s, y - 6.0 * s);
        pb.line_to(x + 9.0 * s, y);
        pb.line_to(x + 2.0 * s, y + 6.0 * s);
    }
    pb.close();
    if let Some(p) = pb.finish() {
        pm.fill_path(&p, &paint(rgb(MUTED)), FillRule::Winding, Transform::identity(), mask);
    }
}

/// The hint shown over SCUM's own map (zoomed out below 1.0×); the only clickable area then.
pub fn scum_hint_rect(w: u32, h: u32) -> Rect {
    let s = scale(h);
    let width = (560.0 * s).min(w as f32 - 40.0 * s).max(100.0);
    Rect::from_xywh(20.0 * s, h as f32 - 72.0 * s, width, 52.0 * s).unwrap()
}

impl Renderer {
    /// Transparent frame with only the way back to our map.
    pub(crate) fn draw_scum_hint(&self, w: u32, h: u32) -> Pixmap {
        let mut pm = Pixmap::new(w.max(1), h.max(1)).expect("pixmap");
        let s = scale(h);
        let r = scum_hint_rect(w, h);
        card(&mut pm, r, SURFACE, BORDER, 9.0 * s, None);
        self.draw_text(&mut pm, "SCUM-Karte", r.left() + 16.0 * s, r.top() + 32.0 * s, 17.0 * s, ACCENT, None);
        let hint = self.text_fit("Klick oder Mausrad: zurück zur MiniMap-Karte", 14.0 * s, r.width() - 130.0 * s);
        self.draw_text(&mut pm, &hint, r.left() + 112.0 * s, r.top() + 31.0 * s, 14.0 * s, MUTED, None);
        self.draw_group_on_scum_map(&mut pm, w, h);
        pm
    }

    fn text_right(&self, pm: &mut Pixmap, text: &str, right: f32, y: f32, px: f32, color: [u8; 3], mask: Option<&Mask>) {
        let w = self.text_width(text, px);
        self.draw_text(pm, text, right - w, y, px, color, mask);
    }

    fn text_fit(&self, text: &str, px: f32, max: f32) -> String {
        if self.text_width(text, px) <= max {
            return text.to_string();
        }
        let mut t: String = text.to_string();
        while !t.is_empty() && self.text_width(&format!("{t}…"), px) > max {
            t.pop();
        }
        format!("{t}…")
    }

    /// Zoom buttons and opacity slider, bottom left of the map area.
    pub(crate) fn draw_map_controls(&self, pm: &mut Pixmap, ui: &mut UiState, map_w: u32, h: u32, zoom: f64, opacity: f32, has_player: bool) {
        let s = scale(h);
        ui.hits.clear();
        let width = (470.0 * s).min(map_w as f32 - 40.0 * s);
        if width < 200.0 {
            ui.opacity_track = (0.0, 0.0);
            return;
        }
        let r = Rect::from_xywh(20.0 * s, h as f32 - 72.0 * s, width, 52.0 * s).unwrap();
        card(pm, r, SURFACE, BORDER, 9.0 * s, None);
        let (top, bh) = (r.top() + 9.0 * s, 34.0 * s);
        let mut buttons = vec![
            (r.left() + 10.0 * s, 32.0 * s, "−".to_string(), Action::ZoomOut),
            (r.left() + 46.0 * s, 58.0 * s, format!("{zoom:.1}×"), Action::ZoomReset),
            (r.left() + 108.0 * s, 32.0 * s, "+".to_string(), Action::ZoomIn),
        ];
        if has_player {
            buttons.push((r.left() + 148.0 * s, 74.0 * s, "Zu mir".to_string(), Action::CenterPlayer));
        }
        for (x, w, label, action) in buttons {
            let b = Rect::from_xywh(x, top, w, bh).unwrap();
            card(pm, b, BG, BORDER, 6.0 * s, None);
            let px = if label.len() == 1 || label == "−" { 20.0 * s } else { 15.0 * s };
            let tw = self.text_width(&label, px);
            self.draw_text(pm, &label, x + (w - tw) / 2.0, top + bh / 2.0 + px * 0.35, px, INK, None);
            ui.hits.push(Hit { rect: b, action });
        }
        let label_x = r.left() + 236.0 * s;
        self.draw_text(pm, "Deckkraft", label_x, top + bh / 2.0 + 5.0 * s, 14.0 * s, MUTED, None);
        let (a, b) = (label_x + 76.0 * s, r.right() - 18.0 * s);
        let y = top + bh / 2.0;
        if b > a + 20.0 {
            let track = Rect::from_xywh(a, y - 2.0 * s, b - a, 4.0 * s).unwrap();
            pm.fill_rect(track, &paint(rgb(BORDER)), Transform::identity(), None);
            let f = ((opacity - 0.2) / 0.8).clamp(0.0, 1.0);
            let filled = Rect::from_xywh(a, y - 2.0 * s, (b - a) * f, 4.0 * s);
            if let Some(filled) = filled {
                pm.fill_rect(filled, &paint(rgb(ACCENT)), Transform::identity(), None);
            }
            if let Some(k) = PathBuilder::from_circle(a + (b - a) * f, y, 7.0 * s) {
                pm.fill_path(&k, &paint(rgb(INK)), FillRule::Winding, Transform::identity(), None);
            }
            ui.opacity_track = (a, b);
            ui.hits.push(Hit { rect: Rect::from_xywh(a - 10.0 * s, top, b - a + 20.0 * s, bh).unwrap(), action: Action::Opacity });
        }
        // Clicks on the card background must not start a map drag.
        ui.hits.push(Hit { rect: r, action: Action::Nothing });
    }

    /// Target card top left of the map area (as in the original): name, distance, ETA, clear.
    pub(crate) fn draw_target_card(&self, pm: &mut Pixmap, ui: &mut UiState, map_w: u32, h: u32, nav: crate::render::Nav) {
        let s = scale(h);
        let width = (440.0 * s).min(map_w as f32 - 40.0 * s);
        if width < 200.0 {
            return;
        }
        let r = Rect::from_xywh(20.0 * s, 20.0 * s, width, 92.0 * s).unwrap();
        card(pm, r, SURFACE, BORDER, 9.0 * s, None);
        if let Some(dot) = PathBuilder::from_circle(r.left() + 22.0 * s, r.top() + 48.0 * s, 6.0 * s) {
            pm.fill_path(&dot, &paint(Color::from_rgba8(90, 190, 255, 255)), FillRule::Winding, Transform::identity(), None);
        }
        let left = r.left() + 42.0 * s;
        // With a group: a button that shares the target as group marker.
        let group = !self.group_cards.is_empty();
        let pinned = self.own_pin.as_ref().is_some_and(|(p, _)| (p.x, p.y) == nav.target.point);
        let text_w = width - 42.0 * s - if group { 196.0 } else { 70.0 } * s;
        self.draw_text(pm, "ZIEL", left, r.top() + 22.0 * s, 12.0 * s, MUTED, None);
        let name = self.text_fit(&nav.target.name, 20.0 * s, text_w);
        self.draw_text(pm, &name, left, r.top() + 50.0 * s, 20.0 * s, INK, None);
        let how = if nav.route.on_roads { "über Straßen" } else { "Luftlinie" };
        let info = format!(
            "{}  ({how})  ·  Ankunft ca. {}",
            crate::nav::format_distance(nav.route.metres),
            crate::nav::format_duration(nav.route.seconds)
        );
        let info = self.text_fit(&info, 14.0 * s, width - 42.0 * s - 16.0 * s);
        self.draw_text(pm, &info, left, r.top() + 76.0 * s, 14.0 * s, MUTED, None);
        let b = Rect::from_xywh(r.right() - 60.0 * s, r.top() + 26.0 * s, 46.0 * s, 36.0 * s).unwrap();
        card(pm, b, BG, BORDER, 6.0 * s, None);
        let tw = self.text_width("×", 22.0 * s);
        self.draw_text(pm, "×", b.left() + (b.width() - tw) / 2.0, b.top() + 26.0 * s, 22.0 * s, INK, None);
        ui.hits.push(Hit { rect: b, action: Action::ClearTarget });
        if group {
            let label = if pinned { "Geteilt" } else { "Für Gruppe" };
            let g = Rect::from_xywh(b.left() - 124.0 * s, b.top(), 116.0 * s, 36.0 * s).unwrap();
            let fill = if pinned { ACCENT } else { BG };
            card(pm, g, fill, if pinned { ACCENT } else { BORDER }, 6.0 * s, None);
            let tw = self.text_width(label, 14.0 * s);
            let ink = if pinned { BG } else { INK };
            self.draw_text(pm, label, g.left() + (g.width() - tw) / 2.0, g.top() + 23.0 * s, 14.0 * s, ink, None);
            ui.hits.push(Hit { rect: g, action: Action::TogglePin });
        }
        ui.hits.push(Hit { rect: r, action: Action::Nothing });
    }

    /// The sidebar right of the map area. Call after `draw_map_controls` (it appends hits).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_sidebar(
        &self,
        pm: &mut Pixmap,
        ui: &mut UiState,
        x0: u32,
        w: u32,
        h: u32,
        position: Option<crate::data::Position>,
        view: &MapView,
        map_key: &str,
    ) {
        let s = scale(h);
        let (x0, sw, hf) = (x0 as f32, (w as f32 - x0 as f32), h as f32);
        if sw < 100.0 {
            return;
        }
        pm.fill_rect(Rect::from_xywh(x0, 0.0, sw, hf).unwrap(), &paint(rgb(BG)), Transform::identity(), None);
        pm.fill_rect(Rect::from_xywh(x0, 0.0, 1.0, hf).unwrap(), &paint(rgb(BORDER)), Transform::identity(), None);
        let left = x0 + 20.0 * s;
        let width = sw - 40.0 * s;
        let right = left + width;

        // Title with the map key.
        self.draw_text(pm, "KARTE", left, 44.0 * s, 24.0 * s, INK, None);
        if !map_key.is_empty() {
            let kw = (self.text_width(map_key, 15.0 * s) + 18.0 * s).max(34.0 * s);
            let k = Rect::from_xywh(right - kw, 20.0 * s, kw, 30.0 * s).unwrap();
            card(pm, k, SURFACE, BORDER, 6.0 * s, None);
            let tw = self.text_width(map_key, 15.0 * s);
            self.draw_text(pm, map_key, k.left() + (kw - tw) / 2.0, k.top() + 20.0 * s, 15.0 * s, INK, None);
        }

        // Position card.
        let pc = Rect::from_xywh(left, 66.0 * s, width, 58.0 * s).unwrap();
        card(pm, pc, SURFACE, BORDER, 8.0 * s, None);
        let (line1, line2) = match position {
            Some(p) => {
                let (mx, my) = p.map_point();
                let town = self.pois.settlement_at(mx, my).map(|t| t.name.clone()).unwrap_or_else(|| "Wildnis".into());
                (format!("{}  ·  {}", sector(mx, my), town), format!("X {:.0}   Y {:.0}", p.x / 100.0, p.y / 100.0))
            }
            None => ("Position unbekannt".to_string(), "Warte auf Copy Location…".to_string()),
        };
        let line1 = self.text_fit(&line1, 17.0 * s, width - 24.0 * s);
        self.draw_text(pm, &line1, left + 12.0 * s, pc.top() + 25.0 * s, 17.0 * s, INK, None);
        self.draw_text(pm, &line2, left + 12.0 * s, pc.top() + 46.0 * s, 13.0 * s, MUTED, None);

        // Scrollable part.
        let top = 142.0 * s;
        let bottom = hf - 64.0 * s;
        let viewport = Rect::from_ltrb(x0 + 1.0, top, x0 + sw, bottom.max(top + 1.0)).unwrap();
        let mut clip = Mask::new(pm.width(), pm.height()).expect("mask");
        clip.fill_path(&PathBuilder::from_rect(viewport), FillRule::Winding, false, Transform::identity());
        let m = Some(&clip);
        let mut hits: Vec<Hit> = Vec::new();
        let mut push = |rect: Rect, action: Action| {
            if let Some(r) = rect.intersect(&viewport) {
                hits.push(Hit { rect: r, action });
            }
        };
        let mut y = top - ui.scroll;

        self.draw_text(pm, "EBENEN", left, y + 18.0 * s, 13.0 * s, MUTED, m);
        y += 30.0 * s;
        for (label, on, action) in [("Sektorraster", view.grid, Action::Grid), ("Ortsnamen", view.labels, Action::Labels)] {
            let row = Rect::from_xywh(left, y, width, 38.0 * s).unwrap();
            self.draw_text(pm, label, left, y + 25.0 * s, 16.0 * s, INK, m);
            switch(pm, right - 38.0 * s, y + 9.0 * s, s, on, m);
            push(row, action);
            y += 40.0 * s;
        }

        y += 18.0 * s;
        self.draw_text(pm, "MARKIERUNGEN", left, y + 21.0 * s, 13.0 * s, MUTED, m);
        for (i, (label, action)) in [("Keine", Action::All(false)), ("Alle", Action::All(true))].into_iter().enumerate() {
            let bw = 62.0 * s;
            let b = Rect::from_xywh(right - bw - i as f32 * (bw + 8.0 * s), y, bw, 30.0 * s).unwrap();
            card(pm, b, SURFACE, BORDER, 6.0 * s, m);
            let tw = self.text_width(label, 14.0 * s);
            self.draw_text(pm, label, b.left() + (bw - tw) / 2.0, y + 20.0 * s, 14.0 * s, INK, m);
            push(b, action);
        }
        y += 42.0 * s;

        let mut by_section: HashMap<&str, Vec<&Category>> = HashMap::new();
        for c in self.pois.categories.values() {
            by_section.entry(c.section.as_str()).or_default().push(c);
        }
        let mut sections: Vec<String> = by_section.keys().map(|k| k.to_string()).collect();
        sort_sections(&mut sections);
        for section in &sections {
            let mut cats = by_section[section.as_str()].clone();
            let name_of = |c: &Category| self.names_de.get(&c.name).cloned().unwrap_or_else(|| c.name.clone());
            cats.sort_by_key(|c| name_of(c).to_lowercase());
            let shown = cats.iter().filter(|c| view.shows(c)).count();
            let expanded = ui.expanded.contains(section);
            let row = Rect::from_xywh(left, y, width, 38.0 * s).unwrap();
            arrow(pm, left, y + 19.0 * s, s, expanded, m);
            let label = self.text_fit(section_label(section), 16.0 * s, width - 130.0 * s);
            self.draw_text(pm, &label, left + 18.0 * s, y + 25.0 * s, 16.0 * s, INK, m);
            self.text_right(pm, &format!("{shown} / {}", cats.len()), right - 48.0 * s, y + 24.0 * s, 13.0 * s, MUTED, m);
            switch(pm, right - 38.0 * s, y + 9.0 * s, s, shown > 0, m);
            push(Rect::from_xywh(right - 44.0 * s, y, 44.0 * s, 38.0 * s).unwrap(), Action::Section(section.clone()));
            push(row, Action::Expand(section.clone()));
            y += 38.0 * s;
            if expanded {
                for c in cats {
                    let crow = Rect::from_xywh(left, y, width, 32.0 * s).unwrap();
                    let sq = Rect::from_xywh(left + 18.0 * s, y + 12.0 * s, 9.0 * s, 9.0 * s).unwrap();
                    let col = c.color;
                    pm.fill_rect(sq, &paint(Color::from_rgba8((col >> 16) as u8, (col >> 8) as u8, col as u8, 255)), Transform::identity(), m);
                    let name = self.text_fit(&name_of(c), 14.0 * s, width - 130.0 * s);
                    let ink = if view.shows(c) { INK } else { MUTED };
                    self.draw_text(pm, &name, left + 36.0 * s, y + 21.0 * s, 14.0 * s, ink, m);
                    let count = self.counts.get(&c.id).copied().unwrap_or(0);
                    self.text_right(pm, &count.to_string(), right - 48.0 * s, y + 21.0 * s, 12.0 * s, MUTED, m);
                    switch(pm, right - 38.0 * s, y + 6.0 * s, s, view.shows(c), m);
                    push(crow, Action::Category(c.id));
                    y += 32.0 * s;
                }
            }
            pm.fill_rect(Rect::from_xywh(left, y + 3.0 * s, width, 1.0).unwrap(), &paint(rgb(BORDER)), Transform::identity(), m);
            y += 8.0 * s;
        }

        y += 16.0 * s;
        let b = Rect::from_xywh(left, y, width, 38.0 * s).unwrap();
        card(pm, b, SURFACE, BORDER, 7.0 * s, m);
        let label = "Einstellungen …";
        let tw = self.text_width(label, 15.0 * s);
        self.draw_text(pm, label, left + (width - tw) / 2.0, y + 25.0 * s, 15.0 * s, INK, m);
        push(b, Action::Settings);
        y += 50.0 * s;

        let content = y + ui.scroll - top;
        ui.max_scroll = (content - (bottom - top)).max(0.0);
        ui.scroll = ui.scroll.clamp(0.0, ui.max_scroll);
        if ui.max_scroll > 0.0 {
            let vh = bottom - top;
            let thumb = (vh * vh / content).max(32.0 * s);
            let ty = top + ui.scroll / ui.max_scroll * (vh - thumb);
            pm.fill_rect(Rect::from_xywh(x0 + sw - 7.0 * s, top, 3.0 * s, vh).unwrap(), &paint(rgb(BORDER)), Transform::identity(), None);
            pm.fill_rect(Rect::from_xywh(x0 + sw - 7.0 * s, ty, 3.0 * s, thumb).unwrap(), &paint(rgb(MUTED)), Transform::identity(), None);
        }
        ui.hits.extend(hits);
        // Everything else on the sidebar swallows clicks.
        ui.hits.push(Hit { rect: Rect::from_xywh(x0, 0.0, sw, hf).unwrap(), action: Action::Nothing });

        // Hints.
        pm.fill_rect(Rect::from_xywh(x0 + 1.0, bottom, sw - 1.0, hf - bottom).unwrap(), &paint(rgb(BG)), Transform::identity(), None);
        pm.fill_rect(Rect::from_xywh(left, bottom, width, 1.0).unwrap(), &paint(rgb(BORDER)), Transform::identity(), None);
        self.draw_text(pm, "Mausrad: Zoom  ·  Ziehen: Verschieben", left, bottom + 24.0 * s, 13.0 * s, MUTED, None);
        let close = if map_key.is_empty() { "Esc".to_string() } else { format!("{map_key} / Esc") };
        self.draw_text(pm, &format!("Rechtsklick: Ziel  ·  {close}: Schließen"), left, bottom + 44.0 * s, 13.0 * s, MUTED, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cats() -> HashMap<i32, Category> {
        let c = |id, section: &str| (id, Category { id, section: section.into(), name: format!("c{id}"), color: 0 });
        [c(1, "A"), c(2, "A"), c(3, "B")].into_iter().collect()
    }

    fn view() -> MapView {
        MapView { sections: ["A".to_string()].into(), hidden: HashSet::new(), grid: true, labels: true, opacity: 1.0 }
    }

    #[test]
    fn category_switch_hides_and_shows() {
        let (cats, mut v, mut ui) = (cats(), view(), UiState::default());
        assert!(apply(&Action::Category(1), &mut v, &mut ui, &cats));
        assert!(!v.shows(&cats[&1]) && v.shows(&cats[&2]));
        // A category of a hidden section switches its section on, alone.
        apply(&Action::Category(3), &mut v, &mut ui, &cats);
        assert!(v.shows(&cats[&3]));
        // Section A off, then one category on: only that one appears.
        apply(&Action::Section("A".into()), &mut v, &mut ui, &cats);
        apply(&Action::Category(2), &mut v, &mut ui, &cats);
        assert!(v.shows(&cats[&2]) && !v.shows(&cats[&1]));
    }

    #[test]
    fn section_switch_and_all() {
        let (cats, mut v, mut ui) = (cats(), view(), UiState::default());
        v.hidden.insert(1);
        apply(&Action::Section("A".into()), &mut v, &mut ui, &cats);
        assert!(!v.shows(&cats[&2]));
        apply(&Action::Section("A".into()), &mut v, &mut ui, &cats);
        assert!(v.shows(&cats[&1]) && v.shows(&cats[&2]), "switching on shows the whole section");
        apply(&Action::All(false), &mut v, &mut ui, &cats);
        assert!(cats.values().all(|c| !v.shows(c)));
        apply(&Action::All(true), &mut v, &mut ui, &cats);
        assert!(cats.values().all(|c| v.shows(c)));
        assert!(!apply(&Action::Expand("A".into()), &mut v, &mut ui, &cats));
        assert!(ui.expanded.contains("A"));
    }
}
