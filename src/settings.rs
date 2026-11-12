//! Settings window (egui). Writes config.toml; a running minimap picks the change up.

use crate::config::Config;
use crate::outputs::{self, Monitor};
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

/// German names for the POI sections in scummap.bin.
fn section_label(section: &str) -> &str {
    match section {
        "Points of interest" => "Orte",
        "Outposts" => "Außenposten",
        "Bunkers" => "Bunker",
        "Quests" => "Quests",
        "Buildings" => "Gebäude",
        "Vehicles" => "Fahrzeuge",
        "Water sources" => "Wasserquellen",
        "Radiation" => "Strahlung",
        "Loot containers" => "Loot-Behälter",
        "Construction materials" => "Baumaterial",
        "Crops" => "Pflanzen",
        "Fishing" => "Angeln",
        "Hunting" => "Jagd",
        "Other" => "Sonstiges",
        other => other,
    }
}

fn section_toggle(ui: &mut egui::Ui, list: &mut Vec<String>, section: &str) {
    let mut on = list.iter().any(|s| s == section);
    if ui.checkbox(&mut on, "").changed() {
        if on {
            list.push(section.to_string());
        } else {
            list.retain(|s| s != section);
        }
    }
}

fn key_label(key: &str) -> String {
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

struct SettingsApp {
    config: Config,
    saved: Config,
    monitors: Vec<Monitor>,
    keys: Vec<String>,
    sections: Vec<String>,
    message: String,
}

impl SettingsApp {
    fn key_combo(ui: &mut egui::Ui, id: &str, value: &mut String, keys: &[String], allow_none: bool) {
        egui::ComboBox::from_id_salt(id).selected_text(key_label(value)).height(320.0).show_ui(ui, |ui| {
            if allow_none {
                ui.selectable_value(value, String::new(), "keine");
            }
            for k in keys {
                ui.selectable_value(value, k.clone(), key_label(k));
            }
        });
    }

    fn save(&mut self) {
        self.message = match self.config.save() {
            Ok(()) => {
                let restart = self.config.copy_key != self.saved.copy_key
                    || self.config.toggle_key != self.saved.toggle_key
                    || self.config.zoom_in_key != self.saved.zoom_in_key
                    || self.config.zoom_out_key != self.saved.zoom_out_key
                    || self.config.map_key != self.saved.map_key
                    || self.config.interval_ms != self.saved.interval_ms
                    || self.config.press_key != self.saved.press_key;
                self.saved = self.config.clone();
                if restart {
                    "Gespeichert. Tasten und Intervall gelten nach dem nächsten Start von SCUM.".into()
                } else {
                    "Gespeichert. Die laufende Minimap übernimmt das sofort.".into()
                }
            }
            Err(e) => format!("Fehler beim Speichern: {e:#}"),
        };
    }
}

impl eframe::App for SettingsApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("SCUM MiniMap");
            ui.add_space(8.0);

            ui.strong("Anzeige");
            egui::Grid::new("display").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                ui.label("Monitor");
                let current = if self.config.output.is_empty() {
                    "Automatisch (Monitor von SCUM)".to_string()
                } else {
                    self.monitors
                        .iter()
                        .find(|m| m.name == self.config.output)
                        .map(monitor_label)
                        .unwrap_or_else(|| format!("{} (nicht angeschlossen)", self.config.output))
                };
                egui::ComboBox::from_id_salt("monitor").selected_text(current).width(320.0).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.config.output, String::new(), "Automatisch (Monitor von SCUM)");
                    for m in &self.monitors {
                        ui.selectable_value(&mut self.config.output, m.name.clone(), monitor_label(m));
                    }
                });
                ui.end_row();

                ui.label("Ecke");
                let corner = CORNERS.iter().find(|c| c.0 == self.config.corner).map(|c| c.1).unwrap_or("Oben rechts");
                egui::ComboBox::from_id_salt("corner").selected_text(corner).show_ui(ui, |ui| {
                    for (value, label) in CORNERS {
                        ui.selectable_value(&mut self.config.corner, value.to_string(), label);
                    }
                });
                ui.end_row();

                ui.label("Abstand zum Rand");
                ui.horizontal(|ui| {
                    ui.add(egui::DragValue::new(&mut self.config.margin_x).range(0..=4000).prefix("waagrecht ").suffix(" px"));
                    ui.add(egui::DragValue::new(&mut self.config.margin_y).range(0..=4000).prefix("senkrecht ").suffix(" px"));
                });
                ui.end_row();

                ui.label("Größe");
                ui.add(egui::Slider::new(&mut self.config.size, 160..=600).suffix(" px"));
                ui.end_row();

                ui.label("Ausschnitt");
                ui.add(egui::Slider::new(&mut self.config.view_metres, 100.0..=4000.0).logarithmic(true).suffix(" m"));
                ui.end_row();

                ui.label("Deckkraft");
                ui.add(egui::Slider::new(&mut self.config.opacity, 0.2..=1.0));
                ui.end_row();

                ui.label("");
                ui.checkbox(&mut self.config.rotate, "Karte mit Blickrichtung drehen");
                ui.end_row();

                ui.label("");
                ui.checkbox(&mut self.config.always_visible, "Auch zeigen, wenn SCUM nicht im Vordergrund ist");
                ui.end_row();
            });

            ui.add_space(12.0);
            ui.strong("Tasten");
            egui::Grid::new("keys").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                ui.label("Copy Location in SCUM");
                Self::key_combo(ui, "copy", &mut self.config.copy_key, &self.keys, false);
                ui.end_row();

                ui.label("");
                ui.checkbox(&mut self.config.press_key, "Copy-Taste automatisch drücken");
                ui.end_row();

                ui.label("Abfrage alle");
                ui.add(egui::Slider::new(&mut self.config.interval_ms, 250..=5000).suffix(" ms"));
                ui.end_row();

                ui.label("Minimap ein/aus");
                Self::key_combo(ui, "toggle", &mut self.config.toggle_key, &self.keys, true);
                ui.end_row();

                ui.label("Hineinzoomen");
                Self::key_combo(ui, "zin", &mut self.config.zoom_in_key, &self.keys, true);
                ui.end_row();

                ui.label("Herauszoomen");
                Self::key_combo(ui, "zout", &mut self.config.zoom_out_key, &self.keys, true);
                ui.end_row();

                ui.label("Große Karte");
                Self::key_combo(ui, "map", &mut self.config.map_key, &self.keys, true);
                ui.end_row();
            });

            if !self.sections.is_empty() {
                ui.add_space(12.0);
                ui.strong("Markierungen");
                egui::Grid::new("pois").num_columns(3).spacing([16.0, 4.0]).show(ui, |ui| {
                    ui.label("");
                    ui.label("Minimap");
                    ui.label("Große Karte");
                    ui.end_row();
                    for section in &self.sections {
                        ui.label(section_label(section));
                        section_toggle(ui, &mut self.config.poi_sections, section);
                        section_toggle(ui, &mut self.config.map_poi_sections, section);
                        ui.end_row();
                    }
                });
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let changed = toml::to_string(&self.config).ok() != toml::to_string(&self.saved).ok();
                if ui.add_enabled(changed, egui::Button::new("Speichern")).clicked() {
                    self.save();
                }
                if ui.add_enabled(changed, egui::Button::new("Verwerfen")).clicked() {
                    self.config = self.saved.clone();
                    self.message.clear();
                }
                if ui.button("Standardwerte").clicked() {
                    let output = self.config.output.clone();
                    self.config = Config { output, ..Config::default() };
                }
            });
            if !self.message.is_empty() {
                ui.add_space(6.0);
                ui.label(&self.message);
            }
        });
    }
}

fn monitor_label(m: &Monitor) -> String {
    format!("{}  ·  {}×{} bei {},{}  ·  {}", m.name, m.width, m.height, m.x, m.y, m.description)
}

pub fn run() -> Result<()> {
    let config = Config::load()?;
    let monitors = outputs::list().unwrap_or_else(|e| {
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
    // Same order as the defaults first, the rest alphabetically.
    let order = Config::default().map_poi_sections;
    sections.sort_by_key(|s| (order.iter().position(|o| o == s).unwrap_or(usize::MAX), s.clone()));
    sections.dedup();
    let app = SettingsApp { saved: config.clone(), config, monitors, keys: key_choices(), sections, message: String::new() };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SCUM MiniMap – Einstellungen")
            .with_app_id("scum-minimap-settings")
            .with_inner_size([620.0, 760.0]),
        ..Default::default()
    };
    eframe::run_native("scum-minimap-settings", options, Box::new(|_| Ok(Box::new(app))))
        .map_err(|e| anyhow::anyhow!("cannot open the settings window: {e}"))
}
