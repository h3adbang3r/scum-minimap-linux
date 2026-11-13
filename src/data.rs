//! Map data from the original SCUM MiniMap project: `scummap.bin` (POIs) and
//! `map-tiles.bin` (JPEG tile pyramid of the island map).

use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// World X/Y (centimetres) at the map's top-left corner and the map's extent.
const WORLD_LEFT: f64 = 617_718.0;
const WORLD_TOP: f64 = 618_618.0;
const WORLD_WIDTH: f64 = 1_521_618.0;
const WORLD_HEIGHT: f64 = 1_523_618.0;
/// Map width in metres.
pub const MAP_METRES: f64 = WORLD_WIDTH / 100.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Position {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw: f64,
}

impl Position {
    /// Parses SCUM's "Copy Location" text: `{X=1 Y=2 Z=3|P=0 Y=90 R=0}`.
    pub fn parse(text: &str) -> Option<Position> {
        let t = text.trim();
        if t.len() > 512 {
            return None;
        }
        let inner = t.strip_prefix('{')?.strip_suffix('}')?;
        let (loc, rot) = inner.split_once('|')?;
        let field = |part: &str, key: &str, nth: usize| -> Option<f64> {
            part.split_whitespace()
                .filter_map(|kv| kv.split_once('='))
                .filter(|(k, _)| *k == key)
                .nth(nth)
                .and_then(|(_, v)| v.parse::<f64>().ok())
                .filter(|v| v.is_finite())
        };
        let p = Position {
            x: field(loc, "X", 0)?,
            y: field(loc, "Y", 0)?,
            z: field(loc, "Z", 0)?,
            yaw: field(rot, "Y", 0)?,
        };
        field(rot, "P", 0)?;
        if p.x.abs() > 2e6 || p.y.abs() > 2e6 || p.z.abs() > 2e6 || p.yaw.abs() > 360.0 {
            return None;
        }
        Some(p)
    }

    /// Normalised map coordinates (0..1, left/top origin).
    pub fn map_point(&self) -> (f64, f64) {
        ((WORLD_LEFT - self.x) / WORLD_WIDTH, (WORLD_TOP - self.y) / WORLD_HEIGHT)
    }

    /// Unit vector of the view direction in map coordinates.
    pub fn heading(&self) -> (f64, f64) {
        let r = self.yaw.to_radians();
        (-r.cos(), -r.sin())
    }
}

/// SCUM sector name such as "B2" for a normalised map point.
pub fn sector(mx: f64, my: f64) -> String {
    let col = ((mx * 5.0).floor() as i32).clamp(0, 4);
    let row = ((my * 5.0).floor() as i32).clamp(0, 4);
    let letters = ["D", "C", "B", "A", "Z"];
    format!("{}{}", letters[row as usize], 4 - col)
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct Category {
    pub id: i32,
    pub section: String,
    pub name: String,
    pub color: u32,
}

#[derive(Clone, Debug)]
pub struct Marker {
    pub category: i32,
    pub x: f32,
    pub y: f32,
    pub title: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Settlement {
    pub name: String,
    pub x: f32,
    pub y: f32,
    pub radius: f32,
}

pub struct Pois {
    pub categories: HashMap<i32, Category>,
    pub markers: Vec<Marker>,
    pub settlements: Vec<Settlement>,
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).filter(|e| *e <= self.data.len()).context("scummap.bin is truncated")?;
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into()?))
    }
    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn text(&mut self, n: usize) -> Result<String> {
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
}

impl Pois {
    pub fn load(path: &Path) -> Result<Pois> {
        let data = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&data)
    }

    pub fn parse(data: &[u8]) -> Result<Pois> {
        let mut r = Reader { data, pos: 0 };
        if r.take(4)? != b"SCMP" {
            bail!("scummap.bin: invalid header");
        }
        let version = r.u16()?;
        if version != 1 && version != 2 {
            bail!("scummap.bin: unsupported version {version}");
        }
        let count = r.u16()?;
        let mut categories = HashMap::new();
        for _ in 0..count {
            let id = r.i32()?;
            let n = r.u8()? as usize;
            let section = r.text(n)?;
            let n = r.u8()? as usize;
            let name = r.text(n)?;
            let color = r.i32()? as u32;
            let _icon = r.i32()?;
            let _legacy = r.u8()?;
            categories.insert(id, Category { id, section, name, color });
        }
        let markers_len = r.i32()?;
        if !(0..=200_000).contains(&markers_len) {
            bail!("scummap.bin: invalid marker count");
        }
        let mut markers = Vec::with_capacity(markers_len as usize);
        for _ in 0..markers_len {
            let _id = r.i32()?;
            let category = r.i32()?;
            let x = r.f32()?.clamp(0.0, 1.0);
            let y = r.f32()?.clamp(0.0, 1.0);
            let n = r.u16()? as usize;
            let title = if n > 0 { Some(r.text(n)?) } else { None };
            markers.push(Marker { category, x, y, title });
        }
        // Habitat polygons (version 2) follow; the minimap does not use them yet.
        let settlements = markers
            .iter()
            .filter_map(|m| {
                let title = m.title.as_deref()?.trim();
                let (name, radius) = match m.category {
                    27 => (title.to_string(), 0.020),
                    26 if title.contains("City") || title == "Novigrad" => (title.replace(" City", "").trim().to_string(), 0.040),
                    80 => (title.to_string(), 0.015),
                    _ => return None,
                };
                Some(Settlement { name, x: m.x, y: m.y, radius })
            })
            .collect();
        Ok(Pois { categories, markers, settlements })
    }

    /// Settlement whose radius contains the point, nearest first.
    pub fn settlement_at(&self, mx: f64, my: f64) -> Option<&Settlement> {
        self.settlements
            .iter()
            .map(|s| (s, ((s.x as f64 - mx).powi(2) + (s.y as f64 - my).powi(2)).sqrt()))
            .filter(|(s, d)| *d <= s.radius as f64)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(s, _)| s)
    }
}

pub const TILE: u32 = 512;

pub struct Level {
    pub width: u32,
    pub height: u32,
    pub columns: u32,
    pub rows: u32,
    entries: Vec<(u64, u32)>,
}

/// Lazily decoded tile pyramid with a small LRU cache.
pub struct Tiles {
    file: File,
    pub levels: Vec<Level>,
    cache: HashMap<(usize, u32, u32), (u64, tiny_skia::Pixmap)>,
    clock: u64,
    /// Cache size in tiles; grows with the visible area (full map) and shrinks back for the minimap.
    pub cache_limit: usize,
}

pub const CACHE_MIN: usize = 48;

impl Tiles {
    pub fn open(path: &Path) -> Result<Tiles> {
        let mut file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let len = file.metadata()?.len();
        let mut head = [0u8; 12];
        file.read_exact(&mut head)?;
        if &head[0..4] != b"MTL2" || i32::from_le_bytes(head[4..8].try_into()?) != TILE as i32 {
            bail!("map-tiles.bin: invalid header");
        }
        let count = i32::from_le_bytes(head[8..12].try_into()?);
        if !(1..=16).contains(&count) {
            bail!("map-tiles.bin: invalid level count");
        }
        let mut levels = Vec::new();
        for _ in 0..count {
            let mut b = [0u8; 16];
            file.read_exact(&mut b)?;
            let v: Vec<u32> = b.chunks(4).map(|c| i32::from_le_bytes(c.try_into().unwrap()) as u32).collect();
            let (width, height, columns, rows) = (v[0], v[1], v[2], v[3]);
            if width == 0 || columns != width.div_ceil(TILE) || rows != height.div_ceil(TILE) || columns * rows > 4096 {
                bail!("map-tiles.bin: invalid level dimensions");
            }
            let mut entries = Vec::with_capacity((columns * rows) as usize);
            for _ in 0..columns * rows {
                let mut e = [0u8; 12];
                file.read_exact(&mut e)?;
                let off = i64::from_le_bytes(e[0..8].try_into()?) as u64;
                let n = i32::from_le_bytes(e[8..12].try_into()?) as u32;
                if n == 0 || n > 8 << 20 || off + n as u64 > len {
                    bail!("map-tiles.bin: invalid tile offset");
                }
                entries.push((off, n));
            }
            levels.push(Level { width, height, columns, rows, entries });
        }
        Ok(Tiles { file, levels, cache: HashMap::new(), clock: 0, cache_limit: CACHE_MIN })
    }

    /// Coarsest level that still has at least `px_per_map` pixels across the map.
    pub fn level_for(&self, px_per_map: f64) -> usize {
        let mut best = 0;
        for (i, l) in self.levels.iter().enumerate() {
            if l.width as f64 >= px_per_map {
                best = i;
            }
        }
        best
    }

    pub fn tile(&mut self, level: usize, col: u32, row: u32) -> Option<&tiny_skia::Pixmap> {
        self.clock += 1;
        let key = (level, col, row);
        if !self.cache.contains_key(&key) {
            let pixmap = self.decode(level, col, row).map_err(|e| eprintln!("tile {key:?}: {e:#}")).ok()?;
            while self.cache.len() >= self.cache_limit.max(1) {
                let Some(old) = self.cache.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| *k)
                else {
                    break;
                };
                self.cache.remove(&old);
            }
            self.cache.insert(key, (0, pixmap));
        }
        let entry = self.cache.get_mut(&key)?;
        entry.0 = self.clock;
        Some(&entry.1)
    }

    fn decode(&mut self, level: usize, col: u32, row: u32) -> Result<tiny_skia::Pixmap> {
        let l = &self.levels[level];
        let (off, n) = l.entries[(row * l.columns + col) as usize];
        let mut buf = vec![0u8; n as usize];
        self.file.seek(SeekFrom::Start(off))?;
        self.file.read_exact(&mut buf)?;
        let img = image::load_from_memory(&buf)?.to_rgba8();
        let (w, h) = img.dimensions();
        tiny_skia::Pixmap::from_vec(img.into_raw(), tiny_skia::IntSize::from_wh(w, h).context("empty tile")?)
            .context("tile size mismatch")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_copy_location() {
        let p = Position::parse("{X=-12.5 Y=-270302.625 Z=100|P=0.0 Y=13.952554 R=0}").unwrap();
        assert_eq!(p.y, -270302.625);
        assert_eq!(p.yaw, 13.952554);
        assert!(Position::parse("hello").is_none());
    }

    #[test]
    fn map_corners() {
        let p = Position { x: 617718.0, y: 618618.0, z: 0.0, yaw: 0.0 };
        assert_eq!(p.map_point(), (0.0, 0.0));
        assert_eq!(sector(0.0, 0.0), "D4");
        assert_eq!(sector(0.99, 0.99), "Z0");
    }
}

/// German names of the POI sections in scummap.bin.
pub fn section_label(section: &str) -> &str {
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

/// Sorts sections like the defaults (most useful first), the rest alphabetically.
pub fn sort_sections(sections: &mut Vec<String>) {
    const ORDER: [&str; 14] = [
        "Points of interest", "Outposts", "Bunkers", "Quests", "Buildings", "Vehicles", "Water sources", "Radiation",
        "Loot containers", "Construction materials", "Crops", "Fishing", "Hunting", "Other",
    ];
    sections.sort_by_key(|s| (ORDER.iter().position(|o| o == s).unwrap_or(usize::MAX), s.clone()));
    sections.dedup();
}

/// German category names: the original project's translation table plus our own
/// names for the categories it does not cover.
pub fn load_category_names(data: &Path) -> HashMap<String, String> {
    let mut names: HashMap<String, String> = std::fs::read_to_string(data.join("map-object-names-de.tsv"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('\t'))
        .map(|(en, de)| (en.trim().to_string(), de.trim().to_string()))
        .collect();
    for (en, de) in [
        ("Abandoned bunkers", "Verlassene Bunker"),
        ("Aircraft spawns", "Flugzeuge"),
        ("Animal feeders", "Futterstellen"),
        ("Boat spawns", "Boote"),
        ("Bunker Hatch Doors", "Bunkerluken"),
        ("Bunkers", "Bunker"),
        ("Car garages", "Garagen"),
        ("Caves", "Höhlen"),
        ("Decorative fountains", "Zierbrunnen"),
        ("Drill press / Lathe", "Bohrmaschine / Drehbank"),
        ("Fishing spots", "Angelplätze"),
        ("Fishing Supplies", "Angelbedarf"),
        ("Fountains", "Brunnen"),
        ("Gas stations", "Tankstellen"),
        ("Gun Shops", "Waffenläden"),
        ("Hand water pumps", "Handpumpen"),
        ("Hunter's Grotto", "Jägergrotte"),
        ("Hunting Camps", "Jagdlager"),
        ("Hunting Shops", "Jagdläden"),
        ("Hunting Towers", "Hochsitze"),
        ("Industrial storage silos", "Industriesilos"),
        ("Killboxes", "Killboxen"),
        ("Lighthouses", "Leuchttürme"),
        ("Lockers", "Spinde"),
        ("Medical Containers", "Sanitätskisten"),
        ("Military Hangars", "Militärhangars"),
        ("Military Warehouses", "Militärlager"),
        ("Mine entrances", "Mineneingänge"),
        ("Motorbike & bicycle spawns", "Motorräder & Fahrräder"),
        ("Natural springs", "Quellen"),
        ("Phone Booths", "Telefonzellen"),
        ("Police stations", "Polizeiwachen"),
        ("Quest Boards", "Quest-Tafeln"),
        ("Quest books", "Quest-Bücher"),
        ("Quest Mailboxes", "Quest-Briefkästen"),
        ("Research Facilities", "Forschungseinrichtungen"),
        ("Secret Bunkers", "Geheime Bunker"),
        ("Small Docks", "Kleine Anleger"),
        ("Small Shipwrecks", "Kleine Schiffswracks"),
        ("Underwater Caves", "Unterwasserhöhlen"),
        ("Vehicle repair shops", "Autowerkstätten"),
        ("Vehicle spawns", "Fahrzeuge"),
        ("Villages", "Dörfer"),
        ("Water dispensers", "Wasserspender"),
        ("Wells", "Ziehbrunnen"),
        ("Wheelbarrow spawns", "Schubkarren"),
        ("Workshops", "Werkstätten"),
        ("WW2 bunkers", "Weltkriegsbunker"),
    ] {
        names.entry(en.to_string()).or_insert_with(|| de.to_string());
    }
    names
}
