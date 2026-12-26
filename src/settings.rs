//! Settings window (egui). Writes config.toml; a running minimap picks the change up.

use crate::config::Config;
use crate::data::section_label;
use crate::config::Monitor;
use anyhow::Result;
use eframe::egui;

const CORNERS: [(&str, &str); 4] =
    [("top-right", "Oben rechts"), ("top-left", "Oben links"), ("bottom-right", "Unten rechts"), ("bottom-left", "Unten links")];

fn key_choices() -> Vec<String> {
    let mut keys: Vec<String> = (1..=12).map(|n| format!("KEY_F{n}")).collect();
    keys.extend((b'A'..=b'Z').map(|c| format!("KEY_{}", c as char)));
    keys.extend((0..=9).map(|n| format!("KEY_{n}")));
    keys.extend((0..=9).map(|n| format!("KEY_KP{n}")));
    for k in [
        "KPPLUS", "KPMINUS", "KPASTERISK", "KPSLASH", "KPDOT", "KPENTER", "INSERT", "DELETE", "HOME", "END", "PAGEUP",
        "PAGEDOWN", "PAUSE", "SCROLLLOCK",
    ] {
        keys.push(format!("KEY_{k}"));
    }
    keys
}

pub fn key_label(key: &str) -> String {
    if key.is_empty() {
        return "keine".into();
    }
    let k = key.trim_start_matches("KEY_");
    match k {
        "KPPLUS" => "Num +".into(),
        "KPMINUS" => "Num −".into(),
        "KPASTERISK" => "Num *".into(),
        "KPSLASH" => "Num /".into(),
        "KPDOT" => "Num ,".into(),
        "KPENTER" => "Num Enter".into(),
        _ if k.starts_with("KP") => format!("Num {}", &k[2..]),
        _ => k.to_string(),
    }
}

// The original MiniMap's settings palette (WpfFieldTheme).
const GROUND: egui::Color32 = egui::Color32::from_rgb(0x0E, 0x11, 0x14);
const PANEL: egui::Color32 = egui::Color32::from_rgb(0x15, 0x1A, 0x1F);
const RAISED: egui::Color32 = egui::Color32::from_rgb(0x1D, 0x24, 0x2B);
const LINE: egui::Color32 = egui::Color32::from_rgb(0x2A, 0x33, 0x3C);
const INK: egui::Color32 = egui::Color32::from_rgb(0xE9, 0xEE, 0xF2);
const MUTED: egui::Color32 = egui::Color32::from_rgb(0xA4, 0xB1, 0xBC);
const AMBER: egui::Color32 = egui::Color32::from_rgb(0xFF, 0xB5, 0x47);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    General,
    Minimap,
    Map,
    Keys,
    Group,
}

impl Page {
    const ALL: [Page; 5] = [Page::General, Page::Minimap, Page::Map, Page::Keys, Page::Group];

    fn title(self) -> &'static str {
        match self {
            Page::General => "Allgemein",
            Page::Minimap => "Minimap",
            Page::Map => "Große Karte",
            Page::Keys => "Tasten",
            Page::Group => "Gruppen",
        }
    }
}

struct SettingsApp {
    config: Config,
    saved: Config,
    monitors: Vec<Monitor>,
    keys: Vec<String>,
    sections: Vec<String>,
    message: String,
    page: Page,
    styled: bool,
    /// Time typed for setting the in-game clock.
    clock_input: String,
    /// Time settings found in SCUM.log.
    log_time: crate::clock::TimeSettings,
}

/// Semibold text in the original's sizes.
fn strong(text: &str, size: f32) -> egui::RichText {
    egui::RichText::new(text).size(size).color(INK).family(egui::FontFamily::Name("semibold".into()))
}

fn muted(text: &str, size: f32) -> egui::RichText {
    egui::RichText::new(text).size(size).color(MUTED)
}

/// The original's toggle: a 42×22 pill, amber with a dark knob when on.
fn toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let (rect, mut response) = ui.allocate_exact_size(egui::vec2(42.0, 22.0), egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(response.id, *on);
    let painter = ui.painter();
    let fill = if *on { AMBER } else { LINE };
    painter.rect_filled(rect, 11.0, fill);
    if response.hovered() {
        painter.rect_stroke(rect, 11.0, egui::Stroke::new(1.0, MUTED), egui::StrokeKind::Inside);
    }
    let x = egui::lerp((rect.left() + 11.0)..=(rect.right() - 11.0), t);
    painter.circle_filled(egui::pos2(x, rect.center().y), 8.0, if *on { GROUND } else { MUTED });
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Slider in the original's look: amber track and round amber thumb, value box on the right.
fn slider<N: egui::emath::Numeric>(ui: &mut egui::Ui, value: &mut N, range: std::ops::RangeInclusive<N>, suffix: &str, log: bool) -> bool {
    let mut changed = ui
        .add_sized([84.0, 30.0], egui::DragValue::new(value).range(range.clone()).suffix(suffix).min_decimals(0).max_decimals(0))
        .changed();
    ui.scope(|ui| {
        let w = &mut ui.style_mut().visuals.widgets;
        for v in [&mut w.inactive, &mut w.hovered, &mut w.active] {
            v.bg_fill = AMBER;
            v.fg_stroke = egui::Stroke::new(1.0, GROUND);
            v.bg_stroke = egui::Stroke::new(1.0, GROUND);
        }
        ui.style_mut().visuals.widgets.inactive.bg_fill = LINE;
        let s = egui::Slider::new(value, range).show_value(false).logarithmic(log).handle_shape(egui::style::HandleShape::Circle);
        changed |= ui.add(s).changed();
    });
    changed
}

/// One setting: label (and an optional hint below it) on the left, control on the right.
fn row<R>(ui: &mut egui::Ui, label: &str, hint: Option<&str>, control: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let mut out = None;
    ui.horizontal(|ui| {
        ui.set_min_height(40.0);
        // Controls first (from the right), then the text wraps in the space left of them.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            out = Some(control(ui));
            ui.add_space(16.0);
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.add_space(if hint.is_some() { 4.0 } else { 10.0 });
                ui.add(egui::Label::new(egui::RichText::new(label).size(16.0).color(INK)).wrap());
                if let Some(hint) = hint {
                    ui.add(egui::Label::new(muted(hint, 13.0)).wrap());
                }
            });
        });
    });
    out.expect("row control")
}

/// A titled card, like the original's settings sections.
fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(8.0);
    egui::Frame::new()
        .fill(PANEL)
        .stroke(egui::Stroke::new(1.0, LINE))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(strong(title, 18.0));
            ui.add_space(4.0);
            add(ui);
        });
    ui.add_space(4.0);
}

fn separator(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 0.0, LINE);
}

fn section_switch(ui: &mut egui::Ui, list: &mut Vec<String>, section: &str) {
    let mut on = list.iter().any(|s| s == section);
    if toggle(ui, &mut on).changed() {
        if on {
            list.push(section.to_string());
        } else {
            list.retain(|s| s != section);
        }
    }
}

fn button(ui: &mut egui::Ui, text: &str, primary: bool, enabled: bool) -> bool {
    let label = if primary {
        egui::RichText::new(text).size(16.0).color(GROUND).family(egui::FontFamily::Name("semibold".into()))
    } else {
        strong(text, 16.0)
    };
    let mut b = egui::Button::new(label).min_size(egui::vec2(110.0, 36.0)).corner_radius(6.0);
    if primary {
        b = b.fill(AMBER).stroke(egui::Stroke::new(1.0, AMBER));
    }
    ui.add_enabled(enabled, b).on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn load_fonts(ctx: &egui::Context, data: &std::path::Path) {
    let mut fonts = egui::FontDefinitions::default();
    let regular = std::fs::read(data.join("fonts/BarlowSemiCondensed-Regular.ttf"));
    let semibold = std::fs::read(data.join("fonts/BarlowSemiCondensed-SemiBold.ttf"));
    if let Ok(bytes) = regular {
        fonts.font_data.insert("barlow".into(), std::sync::Arc::new(egui::FontData::from_owned(bytes)));
        fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "barlow".into());
    }
    let mut family = Vec::new();
    if let Ok(bytes) = semibold {
        fonts.font_data.insert("barlow-semibold".into(), std::sync::Arc::new(egui::FontData::from_owned(bytes)));
        family.push("barlow-semibold".to_string());
    }
    // Fallbacks (symbols, umlauts if the font is missing).
    family.extend(fonts.families.get(&egui::FontFamily::Proportional).cloned().unwrap_or_default());
    fonts.families.insert(egui::FontFamily::Name("semibold".into()), family);
    ctx.set_fonts(fonts);
}

fn apply_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        let v = &mut style.visuals;
        *v = egui::Visuals::dark();
        v.panel_fill = GROUND;
        v.window_fill = RAISED;
        v.extreme_bg_color = GROUND;
        v.faint_bg_color = PANEL;
        v.override_text_color = Some(INK);
        v.slider_trailing_fill = true;
        v.selection.bg_fill = AMBER;
        v.selection.stroke = egui::Stroke::new(1.0, GROUND);
        v.hyperlink_color = AMBER;
        v.window_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(0x7E, 0x8F, 0x9F));
        v.menu_corner_radius = 6.into();
        v.window_corner_radius = 6.into();
        for (w, fill, stroke) in [
            (&mut v.widgets.noninteractive, PANEL, LINE),
            (&mut v.widgets.inactive, RAISED, LINE),
            (&mut v.widgets.hovered, egui::Color32::from_rgb(0x26, 0x2F, 0x38), MUTED),
            (&mut v.widgets.active, egui::Color32::from_rgb(0x2C, 0x36, 0x40), INK),
            (&mut v.widgets.open, RAISED, MUTED),
        ] {
            w.bg_fill = fill;
            w.weak_bg_fill = fill;
            w.bg_stroke = egui::Stroke::new(1.0, stroke);
            w.corner_radius = 6.into();
            w.fg_stroke = egui::Stroke::new(1.5, INK);
            w.expansion = 0.0;
        }
        v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, INK);
        // Slider thumbs are amber like the original's.
        v.widgets.inactive.fg_stroke = egui::Stroke::new(1.5, INK);
        let sp = &mut style.spacing;
        sp.item_spacing = egui::vec2(10.0, 6.0);
        sp.button_padding = egui::vec2(12.0, 6.0);
        sp.interact_size = egui::vec2(40.0, 30.0);
        sp.slider_width = 220.0;
        sp.combo_width = 220.0;
        sp.scroll = egui::style::ScrollStyle::solid();
        sp.scroll.bar_width = 10.0;
        for (text_style, size) in [
            (egui::TextStyle::Body, 16.0),
            (egui::TextStyle::Button, 16.0),
            (egui::TextStyle::Small, 13.0),
            (egui::TextStyle::Heading, 28.0),
            (egui::TextStyle::Monospace, 15.0),
        ] {
            if let Some(f) = style.text_styles.get_mut(&text_style) {
                f.size = size;
            }
        }
    });
}

impl SettingsApp {
    fn key_combo(ui: &mut egui::Ui, id: &str, value: &mut String, keys: &[String], allow_none: bool) {
        egui::ComboBox::from_id_salt(id).selected_text(key_label(value)).width(150.0).height(320.0).show_ui(ui, |ui| {
            if allow_none {
                ui.selectable_value(value, String::new(), "keine");
            }
            for k in keys {
                ui.selectable_value(value, k.clone(), key_label(k));
            }
        });
    }

    fn changed(&self) -> bool {
        toml::to_string(&self.config).ok() != toml::to_string(&self.saved).ok()
    }

    fn save(&mut self) -> bool {
        // The big map stores its own layers and filters while this window is
        // open; keep those instead of writing back what was loaded at start.
        if let Ok(disk) = Config::load() {
            if self.config.map_hidden_categories == self.saved.map_hidden_categories {
                self.config.map_hidden_categories = disk.map_hidden_categories;
            }
            if self.config.map_poi_sections == self.saved.map_poi_sections {
                self.config.map_poi_sections = disk.map_poi_sections;
            }
            if self.config.map_grid == self.saved.map_grid {
                self.config.map_grid = disk.map_grid;
            }
            if self.config.map_labels == self.saved.map_labels {
                self.config.map_labels = disk.map_labels;
            }
            if self.config.map_opacity == self.saved.map_opacity {
                self.config.map_opacity = disk.map_opacity;
            }
            // The minimap sets the clock from the watch message meanwhile.
            if self.config.clock_set_unix == self.saved.clock_set_unix {
                self.config.clock_set_game = disk.clock_set_game;
                self.config.clock_set_unix = disk.clock_set_unix;
            }
        }
        match self.config.save() {
            Ok(()) => {
                let restart = self.config.copy_key != self.saved.copy_key
                    || self.config.toggle_key != self.saved.toggle_key
                    || self.config.zoom_in_key != self.saved.zoom_in_key
                    || self.config.zoom_out_key != self.saved.zoom_out_key
                    || self.config.map_key != self.saved.map_key
                    || self.config.map_typing_guard != self.saved.map_typing_guard
                    || self.config.interval_ms != self.saved.interval_ms
                    || self.config.press_key != self.saved.press_key;
                self.saved = self.config.clone();
                self.message = if restart {
                    // New keys and interval are read at start: restart the running minimap.
                    match crate::platform::request_restart() {
                        Ok(()) => "Gespeichert. Die Minimap startet mit den neuen Tasten neu.".into(),
                        Err(_) => "Gespeichert. Tasten und Intervall gelten beim nächsten Start der Minimap.".into(),
                    }
                } else {
                    "Gespeichert. Die laufende Minimap übernimmt das sofort.".into()
                };
                true
            }
            Err(e) => {
                self.message = format!("Fehler beim Speichern: {e:#}");
                false
            }
        }
    }

    fn general(&mut self, ui: &mut egui::Ui) {
        section(ui, "Anzeige", |ui| {
            row(ui, "Monitor", Some("Automatisch folgt dem Monitor, auf dem SCUM läuft."), |ui| {
                let current = if self.config.output.is_empty() {
                    "Automatisch (Monitor von SCUM)".to_string()
                } else {
                    self.monitors
                        .iter()
                        .find(|m| m.name == self.config.output)
                        .map(monitor_label)
                        .unwrap_or_else(|| format!("{} (nicht angeschlossen)", self.config.output))
                };
                egui::ComboBox::from_id_salt("monitor").selected_text(current).width(300.0).truncate().show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.config.output, String::new(), "Automatisch (Monitor von SCUM)");
                    for m in &self.monitors {
                        ui.selectable_value(&mut self.config.output, m.name.clone(), monitor_label(m));
                    }
                });
            });
            separator(ui);
            row(ui, "Auch ohne SCUM im Vordergrund zeigen", Some("Sonst blendet sich die Minimap aus, sobald ein anderes Fenster aktiv ist."), |ui| {
                toggle(ui, &mut self.config.always_visible)
            });
            separator(ui);
            row(ui, "Nur im laufenden Spiel zeigen", Some("Im Hauptmenü von SCUM bleibt die Minimap aus (erkannt über SCUM.log)."), |ui| {
                toggle(ui, &mut self.config.only_in_game)
            });
        });
        section(ui, "Position aus SCUM", |ui| {
            row(ui, "Copy-Taste automatisch drücken", Some("Die MiniMap drückt „Copy Location“ selbst und liest die Zwischenablage."), |ui| {
                toggle(ui, &mut self.config.press_key)
            });
            separator(ui);
            row(ui, "Abfrage alle", None, |ui| slider(ui, &mut self.config.interval_ms, 250..=5000, " ms", false));
        });
    }

    fn minimap(&mut self, ui: &mut egui::Ui) {
        section(ui, "Position", |ui| {
            row(ui, "Ecke", None, |ui| {
                let corner = CORNERS.iter().find(|c| c.0 == self.config.corner).map(|c| c.1).unwrap_or("Oben rechts");
                egui::ComboBox::from_id_salt("corner").selected_text(corner).width(180.0).show_ui(ui, |ui| {
                    for (value, label) in CORNERS {
                        ui.selectable_value(&mut self.config.corner, value.to_string(), label);
                    }
                });
            });
            separator(ui);
            row(ui, "Abstand zum Rand waagrecht", None, |ui| {
                ui.add_sized([84.0, 30.0], egui::DragValue::new(&mut self.config.margin_x).range(0..=4000).suffix(" px"))
            });
            separator(ui);
            row(ui, "Abstand zum Rand senkrecht", None, |ui| {
                ui.add_sized([84.0, 30.0], egui::DragValue::new(&mut self.config.margin_y).range(0..=4000).suffix(" px"))
            });
        });
        section(ui, "Darstellung", |ui| {
            row(ui, "Größe", None, |ui| slider(ui, &mut self.config.size, 160..=600, " px", false));
            separator(ui);
            row(ui, "Ausschnitt", Some("Wie viele Meter die Minimap zeigt"), |ui| {
                slider(ui, &mut self.config.view_metres, 100.0..=4000.0, " m", true)
            });
            separator(ui);
            row(ui, "Deckkraft", None, |ui| {
                let mut percent = (self.config.opacity * 100.0).round() as i32;
                if slider(ui, &mut percent, 20..=100, " %", false) {
                    self.config.opacity = percent as f32 / 100.0;
                }
            });
            separator(ui);
            row(ui, "Karte mit Blickrichtung drehen", None, |ui| toggle(ui, &mut self.config.rotate));
        });
        self.clock_section(ui);
        if !self.sections.is_empty() {
            section(ui, "Markierungen auf der Minimap", |ui| {
                for (i, section) in self.sections.iter().enumerate() {
                    if i > 0 {
                        separator(ui);
                    }
                    row(ui, &section_label(section), None, |ui| section_switch(ui, &mut self.config.poi_sections, section));
                }
            });
        }
    }

    /// SCUM tells nobody its time of day: set once from the in-game watch,
    /// the clock runs on with the time speed.
    fn clock_section(&mut self, ui: &mut egui::Ui) {
        section(ui, "Ingame-Uhr", |ui| {
            row(ui, "Uhrzeit auf der Minimap zeigen", Some("Rechts unten in der Infozeile, mit Sonne oder Mond."), |ui| {
                toggle(ui, &mut self.config.clock_enabled)
            });
            separator(ui);
            row(
                ui,
                "Automatisch stellen, wenn du auf die Uhr schaust",
                Some("Die Minimap liest die Uhrzeit-Meldung vom Bildschirm. Neue Ziffern lernt sie, sobald die Uhr einmal von Hand gestellt ist."),
                |ui| toggle(ui, &mut self.config.clock_from_watch),
            );
            separator(ui);
            row(ui, "Uhr stellen", Some("Uhrzeit von der Armbanduhr im Spiel eintragen (z. B. 14:30) und „Stellen“ drücken."), |ui| {
                let stellen = button(ui, "Stellen", true, crate::clock::parse_time(&self.clock_input).is_some());
                let field = ui.add_sized([84.0, 30.0], egui::TextEdit::singleline(&mut self.clock_input).hint_text("hh:mm"));
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if stellen || enter {
                    if let Some(t) = crate::clock::parse_time(&self.clock_input) {
                        self.config.clock_set_game = t;
                        self.config.clock_set_unix = crate::clock::now_unix();
                        self.config.clock_enabled = true;
                        self.clock_input.clear();
                        self.save();
                    }
                }
            });
            separator(ui);
            let found = match self.log_time.speed {
                Some(v) => format!("Automatisch: {v} aus SCUM.log."),
                None => format!("Automatisch: {} (SCUM-Standard, nicht im SCUM.log gefunden).", crate::clock::DEFAULT_SPEED),
            };
            let hint = format!("{found} Geht die Uhr vor oder nach, passt der Server einen eigenen Wert an.");
            row(ui, "Zeitfaktor", Some(&hint), |ui| {
                ui.add_sized(
                    [84.0, 30.0],
                    egui::DragValue::new(&mut self.config.clock_speed)
                        .range(0.0..=100.0)
                        .speed(0.01)
                        .max_decimals(2)
                        .custom_formatter(|v, _| if v <= 0.0 { "auto".into() } else { format!("{v:.2}") }),
                )
            });
            separator(ui);
            let now = crate::app::clock_now(&self.saved, &self.log_time);
            let status = match now {
                Some(t) => format!("{} Uhr", crate::clock::format_hm(t)),
                None if self.saved.clock_set_unix > 0.0 => "ausgeschaltet".into(),
                None => "noch nicht gestellt".into(),
            };
            row(ui, "Ingame-Zeit jetzt", Some("So zeigt es die Minimap. Wetter verrät SCUM leider nicht."), |ui| ui.label(strong(&status, 16.0)));
            if now.is_some() {
                ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
            }
        });
    }

    fn map(&mut self, ui: &mut egui::Ui) {
        section(ui, "Ebenen", |ui| {
            row(ui, "Sektorraster", None, |ui| toggle(ui, &mut self.config.map_grid));
            separator(ui);
            row(ui, "Ortsnamen", None, |ui| toggle(ui, &mut self.config.map_labels));
            separator(ui);
            row(ui, "Deckkraft", None, |ui| {
                let mut percent = (self.config.map_opacity * 100.0).round() as i32;
                if slider(ui, &mut percent, 30..=100, " %", false) {
                    self.config.map_opacity = percent as f32 / 100.0;
                }
            });
        });
        if !self.sections.is_empty() {
            section(ui, "Markierungen auf der großen Karte", |ui| {
                ui.label(muted("Einzelne Kategorien schaltest du in der Seitenleiste der großen Karte.", 13.0));
                for section in &self.sections {
                    separator(ui);
                    row(ui, &section_label(section), None, |ui| section_switch(ui, &mut self.config.map_poi_sections, section));
                }
            });
        }
    }

    fn keys(&mut self, ui: &mut egui::Ui) {
        ui.label(muted("Beim Speichern startet die Minimap mit den neuen Tasten neu.", 14.0));
        section(ui, "SCUM", |ui| {
            row(ui, "Copy Location", Some("Muss mit der Taste in SCUM übereinstimmen"), |ui| {
                Self::key_combo(ui, "copy", &mut self.config.copy_key, &self.keys, false)
            });
        });
        section(ui, "MiniMap", |ui| {
            row(ui, "Minimap ein/aus", None, |ui| Self::key_combo(ui, "toggle", &mut self.config.toggle_key, &self.keys, true));
            separator(ui);
            row(ui, "Hineinzoomen", None, |ui| Self::key_combo(ui, "zin", &mut self.config.zoom_in_key, &self.keys, true));
            separator(ui);
            row(ui, "Herauszoomen", None, |ui| Self::key_combo(ui, "zout", &mut self.config.zoom_out_key, &self.keys, true));
            separator(ui);
            row(ui, "Große Karte", None, |ui| Self::key_combo(ui, "map", &mut self.config.map_key, &self.keys, true));
            separator(ui);
            row(
                ui,
                "Karten-Taste beim Tippen ignorieren",
                Some("Für Chat und Suchfelder: Kommt kurz vor oder nach der Taste ein Buchstabe, öffnet sich die Karte nicht."),
                |ui| toggle(ui, &mut self.config.map_typing_guard),
            );
        });
    }
}

impl SettingsApp {
    fn group(&mut self, ui: &mut egui::Ui) {
        ui.label(muted(
            "Alle mit demselben Gruppencode sehen sich auf Minimap und großer Karte. Ohne eigenen Server: \
             die Mitglieder finden sich über das BitTorrent-DHT und verbinden sich direkt miteinander.",
            14.0,
        ));
        section(ui, "Deine Gruppen", |ui| {
            ui.label(muted("Du kannst in mehreren Gruppen gleichzeitig sein, z. B. Clan und Freunde. Jede Gruppe sieht nur ihre eigenen Mitglieder.", 13.0));
            let mut remove = None;
            let count = self.config.groups.len();
            for i in 0..count {
                let title = self.config.group_label(i);
                ui.push_id(i, |ui| {
                    separator(ui);
                    row(ui, &title, Some("An: du bist in dieser Gruppe online."), |ui| {
                        if button(ui, "Entfernen", false, true) {
                            remove = Some(i);
                        }
                        ui.add_space(8.0);
                        toggle(ui, &mut self.config.groups[i].enabled);
                    });
                    let g = &mut self.config.groups[i];
                    row(ui, "Name der Gruppe", Some("Nur für dich, z. B. Clan oder Freunde"), |ui| {
                        ui.add_sized([220.0, 30.0], egui::TextEdit::singleline(&mut g.label).char_limit(24).hint_text(title.as_str()))
                    });
                    row(ui, "Gruppencode", Some("Erstelle einen neuen Code und schick ihn deinen Mitspielern, oder trag ihren ein."), |ui| {
                        if button(ui, "Neu", false, true) {
                            g.code = crate::group::new_code();
                        }
                        if button(ui, "Kopieren", false, !g.code.is_empty()) {
                            ui.ctx().copy_text(g.code.clone());
                            self.message = "Gruppencode kopiert.".into();
                        }
                        ui.add_sized([170.0, 30.0], egui::TextEdit::singleline(&mut g.code).char_limit(64).hint_text("XXXXX-XXXXX"))
                    });
                });
                let g = &self.config.groups[i];
                let code = crate::group::normalize_code(&g.code);
                if g.enabled && !crate::group::code_valid(&g.code) {
                    ui.label(egui::RichText::new("Der Gruppencode braucht mindestens 8 Buchstaben oder Ziffern.").size(13.0).color(AMBER));
                } else if self.config.groups[..i].iter().any(|o| crate::group::normalize_code(&o.code) == code) {
                    ui.label(egui::RichText::new("Diesen Gruppencode hast du schon weiter oben eingetragen.").size(13.0).color(AMBER));
                }
            }
            if let Some(i) = remove {
                self.config.groups.remove(i);
            }
            separator(ui);
            ui.add_space(8.0);
            let full = self.config.groups.len() >= crate::config::MAX_GROUPS;
            ui.horizontal(|ui| {
                if button(ui, "Gruppe hinzufügen", self.config.groups.is_empty(), !full) {
                    self.config.groups.push(crate::config::GroupEntry { code: crate::group::new_code(), label: String::new(), enabled: true });
                    self.config.group_enabled = true;
                }
                if full {
                    ui.label(muted(&format!("Höchstens {} Gruppen gleichzeitig.", crate::config::MAX_GROUPS), 13.0));
                } else if self.config.groups.is_empty() {
                    ui.label(muted("Noch keine Gruppe: füge eine hinzu und schick den Code deinen Mitspielern.", 13.0));
                }
            });
            ui.add_space(4.0);
        });
        section(ui, "Du", |ui| {
            row(ui, "Position mit deinen Gruppen teilen", Some("Aus: du bist in keiner Gruppe online."), |ui| toggle(ui, &mut self.config.group_enabled));
            separator(ui);
            row(ui, "Dein Name", Some("So sehen dich die anderen auf der Karte"), |ui| {
                ui.add_sized([220.0, 30.0], egui::TextEdit::singleline(&mut self.config.group_name).char_limit(24).hint_text("z. B. h3adbang3r"))
            });
            separator(ui);
            row(ui, "Navigation mit deinen Gruppen teilen", Some("Die anderen sehen dein Ziel und deine Route in deiner Farbe."), |ui| {
                toggle(ui, &mut self.config.group_share_nav)
            });
            separator(ui);
            row(ui, "Deine Farbe", None, |ui| {
                let current = crate::group::parse_color(&self.config.group_color);
                for c in crate::group::PALETTE.iter().rev() {
                    let (rect, response) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::click());
                    let color = egui::Color32::from_rgb(c[0], c[1], c[2]);
                    ui.painter().circle_filled(rect.center(), 10.0, color);
                    if current == Some(*c) {
                        ui.painter().circle_stroke(rect.center(), 11.5, egui::Stroke::new(2.0, INK));
                    }
                    if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        self.config.group_color = crate::group::format_color(*c);
                    }
                }
                let auto = ui.selectable_label(current.is_none(), "Auto");
                if auto.clicked() {
                    self.config.group_color.clear();
                }
            });
        });
        section(ui, "Erweitert", |ui| {
            row(ui, "Eigener Relay-Server", Some("Nur nötig, wenn die öffentlichen Relays nicht gehen: URL eines eigenen iroh-relay. Alle Mitglieder brauchen dieselbe."), |ui| {
                ui.add_sized([300.0, 30.0], egui::TextEdit::singleline(&mut self.config.group_relay).hint_text("leer = öffentliche Relays"))
            });
        });
    }
}

impl eframe::App for SettingsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.styled {
            apply_style(ui.ctx());
            self.styled = true;
        }
        let ctx = ui.ctx().clone();
        egui::Panel::top("heading")
            .frame(egui::Frame::new().fill(GROUND).inner_margin(egui::Margin { left: 24, right: 24, top: 20, bottom: 14 }))
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(strong("Einstellungen", 28.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(muted(&format!("v{}", env!("CARGO_PKG_VERSION")), 13.0));
                    });
                });
            });
        egui::Panel::bottom("footer")
            .frame(egui::Frame::new().fill(GROUND).inner_margin(egui::Margin { left: 24, right: 24, top: 12, bottom: 18 }))
            .show_separator_line(false)
            .show(ui, |ui| {
                // Own line above the buttons, so a long message never runs under them.
                if !self.message.is_empty() {
                    ui.add(egui::Label::new(muted(&self.message, 13.0)).wrap());
                    ui.add_space(6.0);
                }
                ui.horizontal(|ui| {
                    let changed = self.changed();
                    if button(ui, "Standardwerte", false, true) {
                        let output = self.config.output.clone();
                        self.config = Config { output, ..Config::default() };
                    }
                    if button(ui, "Minimap neu starten", false, true) {
                        if self.changed() {
                            self.save();
                        }
                        self.message = match crate::platform::request_restart() {
                            Ok(()) => "Minimap startet neu, mit allen Einstellungen und der installierten Version.".into(),
                            Err(e) => format!("Neustart nicht möglich: {e:#}"),
                        };
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if button(ui, "Fertig", true, true) && (!self.changed() || self.save()) {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if button(ui, "Speichern", false, changed) {
                            self.save();
                        }
                        if button(ui, "Verwerfen", false, changed) {
                            self.config = self.saved.clone();
                            self.message.clear();
                        }
                    });
                });
            });
        egui::Panel::left("categories")
            .frame(egui::Frame::new().fill(GROUND).inner_margin(egui::Margin { left: 24, right: 0, top: 0, bottom: 0 }))
            .resizable(false)
            .show_separator_line(false)
            .exact_size(214.0)
            .show(ui, |ui| {
                egui::Frame::new().fill(PANEL).corner_radius(8.0).inner_margin(4).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.set_min_height(ui.available_height());
                    for page in Page::ALL {
                        let selected = page == self.page;
                        let color = if selected { AMBER } else { INK };
                        let label = egui::RichText::new(page.title()).size(15.0).color(color).family(egui::FontFamily::Name("semibold".into()));
                        let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 44.0), egui::Sense::click());
                        if selected || response.hovered() {
                            ui.painter().rect_filled(rect, 6.0, RAISED);
                        }
                        let galley = egui::WidgetText::from(label).into_galley(ui, Some(egui::TextWrapMode::Truncate), rect.width() - 20.0, egui::TextStyle::Button);
                        let mut left = rect.left() + 12.0;
                        if selected {
                            // The original marks the open page with a check.
                            let (cx, cy) = (left + 6.0, rect.center().y);
                            let tick = [egui::pos2(cx - 5.0, cy), egui::pos2(cx - 1.5, cy + 4.0), egui::pos2(cx + 5.5, cy - 4.5)];
                            ui.painter().line(tick.to_vec(), egui::Stroke::new(2.2, AMBER));
                            left += 20.0;
                        }
                        ui.painter().galley(egui::pos2(left, rect.center().y - galley.size().y / 2.0), galley, INK);
                        if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            self.page = page;
                        }
                        ui.add_space(2.0);
                    }
                });
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(GROUND).inner_margin(egui::Margin { left: 20, right: 12, top: 0, bottom: 0 }))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt(self.page.title()).auto_shrink([false, false]).show(ui, |ui| {
                    ui.add_space(2.0);
                    ui.label(strong(self.page.title(), 24.0));
                    ui.add_space(4.0);
                    match self.page {
                        Page::General => self.general(ui),
                        Page::Minimap => self.minimap(ui),
                        Page::Map => self.map(ui),
                        Page::Keys => self.keys(ui),
                        Page::Group => self.group(ui),
                    }
                    ui.add_space(12.0);
                });
            });
    }
}

fn monitor_label(m: &Monitor) -> String {
    format!("{}  ·  {}×{} bei {},{}  ·  {}", m.name, m.width, m.height, m.x, m.y, m.description)
}

pub fn run(page: Option<&str>) -> Result<()> {
    let config = Config::load()?;
    let monitors = crate::platform::monitors().unwrap_or_else(|e| {
        eprintln!("cannot list monitors: {e:#}");
        Vec::new()
    });
    let mut sections: Vec<String> = match crate::data::Pois::load(&config.data_dir().join("scummap.bin")) {
        Ok(p) => p.categories.into_values().map(|c| c.section).collect(),
        Err(e) => {
            eprintln!("cannot read the markers: {e:#}");
            Vec::new()
        }
    };
    crate::data::sort_sections(&mut sections);
    let data = config.data_dir();
    let app = SettingsApp {
        saved: config.clone(),
        config,
        monitors,
        keys: key_choices(),
        sections,
        message: String::new(),
        page: match page {
            Some("minimap") => Page::Minimap,
            Some("map") => Page::Map,
            Some("keys") => Page::Keys,
            Some("group") => Page::Group,
            _ => Page::General,
        },
        styled: false,
        clock_input: String::new(),
        log_time: {
            let mut watch = crate::game_state::LogWatch::new();
            watch.poll();
            watch.time()
        },
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SCUM MiniMap – Einstellungen")
            .with_app_id("scum-minimap-settings")
            .with_inner_size([900.0, 780.0])
            .with_min_inner_size([720.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native("scum-minimap-settings", options, Box::new(move |cc| {
        load_fonts(&cc.egui_ctx, &data);
        Ok(Box::new(app))
    }))
        .map_err(|e| anyhow::anyhow!("cannot open the settings window: {e}"))
}
