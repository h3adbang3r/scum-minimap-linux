//! User configuration in `~/.config/scum-minimap/config.toml` (Windows: `%APPDATA%\\scum-minimap\\config.toml`).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// One group in the settings.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct GroupEntry {
    /// Everyone with the same code is in the same group.
    pub code: String,
    /// Our own name for the group (only shown to us); empty: "Gruppe N".
    pub label: String,
    /// Off: kept in the list but not joined.
    pub enabled: bool,
}

/// At most this many groups at once (each runs its own connection).
pub const MAX_GROUPS: usize = 5;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// Key bound to "Copy Location" in SCUM (evdev name, e.g. KEY_F11).
    pub copy_key: String,
    /// Press the copy key automatically via uinput (false: press it yourself in SCUM).
    pub press_key: bool,
    /// How often the position is requested while SCUM is focused.
    pub interval_ms: u64,
    /// Toggle the minimap on/off (empty = no hotkey).
    pub toggle_key: String,
    pub zoom_in_key: String,
    pub zoom_out_key: String,
    /// Keys that open SCUM's chat; requests pause until Enter/Escape.
    pub chat_keys: Vec<String>,
    /// Visible map width in metres.
    pub view_metres: f64,
    /// Minimap diameter in pixels.
    pub size: u32,
    /// Screen corner: top-left, top-right, bottom-left, bottom-right.
    pub corner: String,
    pub margin_x: i32,
    pub margin_y: i32,
    /// Wayland output name (e.g. DP-1); empty = compositor's choice.
    pub output: String,
    /// Overall opacity 0..1.
    pub opacity: f32,
    /// Rotate the map with the view direction instead of north-up.
    pub rotate: bool,
    /// Show the minimap even when SCUM is not focused.
    pub always_visible: bool,
    /// Hide the minimap in SCUM's main menu (read from SCUM.log); only shown in a running game.
    pub only_in_game: bool,
    /// Window classes treated as SCUM (KWin resourceClass, lower case).
    pub game_classes: Vec<String>,
    /// Key that opens the full map (SCUM's map key).
    pub map_key: String,
    /// Ignore the map key while typing (chat, search fields): a letter key
    /// shortly before or after it means text, not the map.
    pub map_typing_guard: bool,
    /// POI sections drawn on the full map.
    pub map_poi_sections: Vec<String>,
    /// Single categories (scummap.bin ids) hidden on the full map.
    pub map_hidden_categories: Vec<i32>,
    /// Sector grid and names on the full map.
    pub map_grid: bool,
    /// Town names on the full map.
    pub map_labels: bool,
    /// Opacity of the map area of the full map (the sidebar stays opaque).
    pub map_opacity: f32,
    /// POI sections drawn on the minimap.
    pub poi_sections: Vec<String>,
    /// Directory with map-tiles.bin, scummap.bin and fonts.
    pub data_dir: String,
    /// Share positions with a group (peer to peer, see group.rs).
    pub group_enabled: bool,
    /// Old single group code (before 0.5.0); moved into `groups` on load.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub group_code: String,
    /// Groups we are in at the same time (each with its own code).
    pub groups: Vec<GroupEntry>,
    /// Name shown to the other members.
    pub group_name: String,
    /// Own colour "#rrggbb"; empty: automatic.
    pub group_color: String,
    /// Own iroh relay server (https://…); empty: public relays.
    pub group_relay: String,
    /// Show our navigation target and route to the group.
    pub group_share_nav: bool,
    /// Show SCUM's in-game time on the minimap (once it is set).
    pub clock_enabled: bool,
    /// In-game second of the day the clock was set to …
    pub clock_set_game: f64,
    /// … and when (seconds since 1970; 0: never set).
    pub clock_set_unix: f64,
    /// In-game seconds per real second; 0: from SCUM.log (scum.TimeOfDaySpeed).
    pub clock_speed: f64,
    /// Set the clock from SCUM's watch message on screen (screenshot when the
    /// log says the player looked at the watch).
    pub clock_from_watch: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            copy_key: "KEY_F11".into(),
            press_key: true,
            interval_ms: 1000,
            toggle_key: "KEY_F10".into(),
            zoom_in_key: "KEY_KPPLUS".into(),
            zoom_out_key: "KEY_KPMINUS".into(),
            chat_keys: vec!["KEY_T".into()],
            view_metres: 600.0,
            size: 260,
            corner: "top-right".into(),
            margin_x: 24,
            margin_y: 24,
            output: String::new(),
            opacity: 0.92,
            rotate: false,
            always_visible: false,
            only_in_game: true,
            game_classes: vec!["steam_app_513710".into(), "scum-win64-shipping.exe".into(), "scum.exe".into()],
            map_key: "KEY_M".into(),
            map_typing_guard: true,
            map_poi_sections: [
                "Points of interest", "Outposts", "Bunkers", "Quests", "Buildings", "Vehicles", "Water sources", "Radiation",
                "Loot containers",
            ]
            .map(String::from)
            .to_vec(),
            map_hidden_categories: Vec::new(),
            map_grid: true,
            map_labels: true,
            map_opacity: 0.95,
            poi_sections: ["Points of interest", "Outposts", "Bunkers", "Quests"].map(String::from).to_vec(),
            data_dir: String::new(),
            group_enabled: false,
            group_code: String::new(),
            groups: Vec::new(),
            group_name: String::new(),
            group_color: String::new(),
            group_relay: String::new(),
            group_share_nav: true,
            clock_enabled: true,
            clock_set_game: 0.0,
            clock_set_unix: 0.0,
            clock_speed: 0.0,
            clock_from_watch: true,
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("scum-minimap/config.toml")
    }

    /// Loads the config, writing the defaults on first start.
    pub fn load() -> Result<Config> {
        let path = Self::path();
        if !path.exists() {
            let config = Config::default();
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&path, toml::to_string_pretty(&config)?)?;
            return Ok(config);
        }
        let text = std::fs::read_to_string(&path)?;
        let mut config: Config = toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))?;
        if let Some(code) = config.migrate() {
            config.move_old_key(&code);
        }
        Ok(config)
    }

    /// Moves the single group code of older versions into the group list; returns it.
    fn migrate(&mut self) -> Option<String> {
        let code = std::mem::take(&mut self.group_code);
        if code.trim().is_empty() {
            return None;
        }
        if !self.groups.iter().any(|g| crate::group::normalize_code(&g.code) == crate::group::normalize_code(&code)) {
            self.groups.insert(0, GroupEntry { code: code.clone(), label: String::new(), enabled: true });
        }
        Some(code)
    }

    /// The old single network key becomes the key of the migrated group, so
    /// its members still know our member id.
    fn move_old_key(&self, code: &str) {
        if let Some(dir) = Self::path().parent() {
            let (old, new) = (dir.join("group-key"), crate::group::key_file(dir, code));
            if old.exists() && !new.exists() {
                let _ = new.parent().map(std::fs::create_dir_all);
                let _ = std::fs::rename(&old, &new);
            }
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        if !self.data_dir.is_empty() {
            return PathBuf::from(&self.data_dir);
        }
        if let Ok(dir) = std::env::var("SCUM_MINIMAP_DATA") {
            return PathBuf::from(dir);
        }
        #[cfg(windows)]
        {
            // The zip has the data next to the program.
            if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.join("data"))) {
                return dir;
            }
        }
        PathBuf::from("/usr/share/scum-minimap")
    }
}

impl Config {
    /// Settings of every group to join: switched on, code long enough, each code once.
    pub fn group_settings(&self, verbose: bool) -> Vec<crate::group::Settings> {
        if !self.group_enabled {
            return Vec::new();
        }
        let mut seen = Vec::new();
        let mut out = Vec::new();
        for (i, g) in self.groups.iter().enumerate() {
            let code = crate::group::normalize_code(&g.code);
            if !g.enabled || !crate::group::code_valid(&code) || seen.contains(&code) || out.len() >= MAX_GROUPS {
                continue;
            }
            seen.push(code);
            out.push(crate::group::Settings {
                code: g.code.clone(),
                label: self.group_label(i),
                name: self.group_name.trim().to_string(),
                color: crate::group::parse_color(&self.group_color),
                relay: self.group_relay.trim().to_string(),
                key_file: Self::path().parent().map(|d| crate::group::key_file(d, &g.code)),
                verbose,
            });
        }
        out
    }

    /// The name we show for group `i`: its label, or "Gruppe" / "Gruppe N".
    pub fn group_label(&self, i: usize) -> String {
        match self.groups.get(i).map(|g| g.label.trim()) {
            Some(l) if !l.is_empty() => l.chars().take(24).collect(),
            _ if self.groups.len() <= 1 => "Gruppe".into(),
            _ => format!("Gruppe {}", i + 1),
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn modified() -> Option<std::time::SystemTime> {
        std::fs::metadata(Self::path()).and_then(|m| m.modified()).ok()
    }
}

/// A monitor the minimap can be placed on (settings window).
#[derive(Clone, Debug)]
pub struct Monitor {
    /// Wayland output name (DP-1) or Windows display device (\\.\DISPLAY1).
    pub name: String,
    pub description: String,
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_round_trip_and_old_code_moves() {
        let mut c: Config = toml::from_str("group_enabled = true\ngroup_code = \"ABCDE-FGHIJ\"\ngroup_name = \"h3adbang3r\"\n").unwrap();
        c.migrate();
        assert_eq!(c.groups, vec![GroupEntry { code: "ABCDE-FGHIJ".into(), label: String::new(), enabled: true }]);
        assert_eq!(c.group_label(0), "Gruppe");
        c.groups.push(GroupEntry { code: "KLMNO-PQRST".into(), label: "Clan".into(), enabled: true });
        c.groups.push(GroupEntry { code: "abcde fghij".into(), label: String::new(), enabled: true });
        c.groups.push(GroupEntry { code: "ZZZZZ-ZZZZZ".into(), label: String::new(), enabled: false });
        let text = toml::to_string_pretty(&c).unwrap();
        assert!(!text.contains("group_code"));
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.groups, c.groups);
        // Same code twice and switched-off groups are not joined.
        let joined: Vec<String> = back.group_settings(false).into_iter().map(|s| s.label).collect();
        assert_eq!(joined, ["Gruppe 1", "Clan"]);
        let mut off = back.clone();
        off.group_enabled = false;
        assert!(off.group_settings(false).is_empty());
    }
}
