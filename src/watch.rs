//! Reads SCUM's watch message ("22:39", small white text at the left of the
//! screen) from a screenshot, so the in-game clock sets itself whenever the
//! player looks at the watch.
//!
//! SCUM's font is not available, so the digits are learned: three come from
//! a screenshot of h3adbang3r's (2, 3, 9), the others are learned when the
//! clock (set by hand once) predicts the time and the known digits agree.
//!
//! Platform independent; taking the screenshot is platform code
//! (`platform::screenshot`).

use crate::app::{AppEvent, EventSender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// A screenshot of one monitor, RGBA rows without padding.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Image {
    fn px(&self, x: u32, y: u32) -> [u8; 3] {
        let i = ((y * self.width + x) * 4) as usize;
        [self.rgba[i], self.rgba[i + 1], self.rgba[i + 2]]
    }
}

/// Size a digit is scaled to before comparing.
const GW: usize = 8;
const GH: usize = 12;
pub type Glyph = [u8; GW * GH];

/// Mean difference below which a digit counts as recognised (0..255).
const MATCH: u32 = 38;

/// Where SCUM shows the message at 1920×1080 ("22:39" at x 108–145, y 688–703),
/// with room around it; scaled with the screen height.
const AREA_1080: (f32, f32, f32, f32) = (20.0, 600.0, 320.0, 800.0);

/// Monitor SCUM is on, for the screenshot (set by the app).
static GAME_OUTPUT: Mutex<String> = Mutex::new(String::new());

pub fn set_output(name: &str) {
    let mut o = GAME_OUTPUT.lock().unwrap_or_else(|e| e.into_inner());
    if *o != name {
        *o = name.to_string();
    }
}

pub fn output() -> String {
    GAME_OUTPUT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Whether to read the watch now (setting on, SCUM in front; set by the app).
static ACTIVE: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);

pub fn set_active(on: bool) {
    ACTIVE.store(on, Ordering::Relaxed);
}

/// The player probably looked at the watch: take a few screenshots in the
/// next seconds (the message shows for a moment) and report the digits.
pub fn glance(tx: &EventSender) {
    if !ACTIVE.load(Ordering::Relaxed) || BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let tx = tx.clone();
    std::thread::spawn(move || {
        for wait in [400, 700, 1200, 1500] {
            std::thread::sleep(std::time::Duration::from_millis(wait));
            match crate::platform::screenshot(&output()) {
                Ok(img) => {
                    if let Some(glyphs) = find_time(&img) {
                        let _ = tx.send(AppEvent::WatchGlyphs(Box::new(glyphs), crate::clock::now_unix()));
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("watch: {e:#}");
                    break;
                }
            }
        }
        BUSY.store(false, Ordering::SeqCst);
    });
}

/// SCUM logs this line when the player looks at the watch (and now and then
/// otherwise): the moment to take a screenshot.
pub fn is_glance_line(line: &str) -> bool {
    line.contains("Duplicate mapping of key MouseWheelAxis") && line.contains("PhotoModeDolly")
}

fn brightness(p: [u8; 3]) -> u8 {
    let (lo, hi) = (p[0].min(p[1]).min(p[2]), p[0].max(p[1]).max(p[2]));
    // White text only: grey to white, not coloured.
    if hi - lo > 60 { 0 } else { lo }
}

#[derive(Clone, Copy, Debug)]
struct Blob {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

impl Blob {
    fn w(&self) -> u32 {
        self.x1 - self.x0 + 1
    }
    fn h(&self) -> u32 {
        self.y1 - self.y0 + 1
    }
    fn union(&self, o: &Blob) -> Blob {
        Blob { x0: self.x0.min(o.x0), y0: self.y0.min(o.y0), x1: self.x1.max(o.x1), y1: self.y1.max(o.y1) }
    }
}

/// The four digits of an "hh:mm" in the message area, scaled to glyphs.
pub fn find_time(img: &Image) -> Option<[Glyph; 4]> {
    let s = img.height as f32 / 1080.0;
    let (ax0, ay0, ax1, ay1) = AREA_1080;
    let x0 = ((ax0 * s) as u32).min(img.width);
    let y0 = ((ay0 * s) as u32).min(img.height);
    let x1 = ((ax1 * s) as u32).min(img.width);
    let y1 = ((ay1 * s) as u32).min(img.height);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (w, h) = (x1 - x0, y1 - y0);
    let on: Vec<bool> = (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).map(|(x, y)| brightness(img.px(x0 + x, y0 + y)) >= 160).collect();
    let blobs = components(&on, w, h);
    let text_h = 11.0 * s;
    // Digits: about the text height (parts of one digit merged first).
    let mut parts: Vec<Blob> = blobs.iter().copied().filter(|b| (b.h() as f32) >= 0.3 * text_h && (b.h() as f32) <= 1.5 * text_h && (b.w() as f32) <= 1.2 * text_h).collect();
    parts.sort_by_key(|b| b.x0);
    let mut digits: Vec<Blob> = Vec::new();
    for b in parts {
        if let Some(last) = digits.last_mut() {
            let overlap = last.x1.min(b.x1) as i64 - last.x0.max(b.x0) as i64;
            let u = last.union(&b);
            if overlap > (last.w().min(b.w()) as i64) / 2 && (u.h() as f32) <= 1.4 * text_h {
                *last = u;
                continue;
            }
        }
        digits.push(b);
    }
    digits.retain(|b| (b.h() as f32) >= 0.75 * text_h && (b.h() as f32) <= 1.4 * text_h && (b.w() as f32) >= 0.12 * b.h() as f32);
    let dots: Vec<Blob> = blobs.iter().copied().filter(|b| (b.w().max(b.h()) as f32) <= 0.4 * text_h).collect();
    let near = |a: &Blob, b: &Blob| {
        let gap = b.x0 as f32 - a.x1 as f32;
        gap >= -1.0 && gap <= 0.6 * text_h && (a.y0 as f32 - b.y0 as f32).abs() <= 0.25 * text_h && (a.y1 as f32 - b.y1 as f32).abs() <= 0.25 * text_h
    };
    for i in 0..digits.len().saturating_sub(3) {
        let [a, b, c, d] = [digits[i], digits[i + 1], digits[i + 2], digits[i + 3]];
        let gap = c.x0 as f32 - b.x1 as f32;
        let colon = dots.iter().filter(|p| p.x0 > b.x1 && p.x1 < c.x0 && p.y0 >= b.y0.saturating_sub(1) && p.y1 <= b.y1 + 1).count();
        if near(&a, &b) && near(&c, &d) && gap > 0.2 * text_h && gap <= 1.3 * text_h && colon >= 1 && (b.y0 as f32 - c.y0 as f32).abs() <= 0.25 * text_h {
            return Some([a, b, c, d].map(|blob| glyph(img, x0, y0, &blob)));
        }
    }
    None
}

/// 8-connected components of the lit pixels.
fn components(on: &[bool], w: u32, h: u32) -> Vec<Blob> {
    let mut seen = vec![false; on.len()];
    let mut out = Vec::new();
    let mut stack = Vec::new();
    for start in 0..on.len() {
        if !on[start] || seen[start] {
            continue;
        }
        seen[start] = true;
        stack.push(start);
        let (sx, sy) = ((start as u32) % w, (start as u32) / w);
        let mut b = Blob { x0: sx, y0: sy, x1: sx, y1: sy };
        let mut count = 0;
        while let Some(i) = stack.pop() {
            count += 1;
            let (x, y) = ((i as u32) % w, (i as u32) / w);
            b = b.union(&Blob { x0: x, y0: y, x1: x, y1: y });
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                    if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                        continue;
                    }
                    let j = (ny as u32 * w + nx as u32) as usize;
                    if on[j] && !seen[j] {
                        seen[j] = true;
                        stack.push(j);
                    }
                }
            }
        }
        // Large areas are bright scenery, not text.
        if count < 400 {
            out.push(b);
        }
    }
    out
}

/// The digit's brightness, scaled into the glyph grid (width at least 0.7×
/// height, centred, so a "1" keeps its shape).
fn glyph(img: &Image, ox: u32, oy: u32, b: &Blob) -> Glyph {
    let h = b.h() as f32;
    let w = (b.w() as f32).max(0.7 * h);
    let cx = (b.x0 + b.x1 + 1) as f32 / 2.0 + ox as f32;
    let top = (b.y0 + oy) as f32;
    let mut g = [0u8; GW * GH];
    for gy in 0..GH {
        for gx in 0..GW {
            // Average over the cell (3×3 samples).
            let mut sum = 0.0;
            for sy in 0..3 {
                for sx in 0..3 {
                    let x = cx - w / 2.0 + (gx as f32 + (sx as f32 + 0.5) / 3.0) * w / GW as f32;
                    let y = top + (gy as f32 + (sy as f32 + 0.5) / 3.0) * h / GH as f32;
                    if x < 0.0 || y < 0.0 || x >= img.width as f32 || y >= img.height as f32 {
                        continue;
                    }
                    let v = brightness(img.px(x as u32, y as u32)) as f32;
                    sum += ((v - 90.0) / 140.0).clamp(0.0, 1.0);
                }
            }
            g[gy * GW + gx] = (sum / 9.0 * 255.0).round() as u8;
        }
    }
    g
}

fn distance(a: &Glyph, b: &Glyph) -> u32 {
    a.iter().zip(b).map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs()).sum::<u32>() / (GW * GH) as u32
}

/// Digits 2, 3 and 9 from h3adbang3r's screenshot (1920×1080, 2026-12-26).
const SEEDS: [(u8, &str); 3] = [
    (2, include_str!("watch_seed_2.txt")),
    (3, include_str!("watch_seed_3.txt")),
    (9, include_str!("watch_seed_9.txt")),
];

/// The digits known so far.
#[derive(Clone)]
pub struct Digits {
    known: [Option<Glyph>; 10],
    /// Digits seen once near the predicted time: learned when seen again.
    pending: [Option<Glyph>; 10],
}

impl Digits {
    pub fn seeded() -> Digits {
        let mut d = Digits { known: [None; 10], pending: [None; 10] };
        for (n, hex) in SEEDS {
            d.known[n as usize] = from_hex(hex.trim());
        }
        d
    }

    /// Seeds plus what was learned before (`clock-digits.txt` next to the config).
    pub fn load() -> Digits {
        let mut d = Digits::seeded();
        if let Ok(text) = std::fs::read_to_string(Self::path()) {
            for line in text.lines() {
                if let Some((n, hex)) = line.split_once(' ') {
                    if let (Ok(n), Some(g)) = (n.parse::<usize>(), from_hex(hex.trim())) {
                        if n < 10 {
                            d.known[n] = Some(g);
                        }
                    }
                }
            }
        }
        d
    }

    fn path() -> std::path::PathBuf {
        crate::config::Config::path().with_file_name("clock-digits.txt")
    }

    fn save(&self) {
        if cfg!(test) {
            return;
        }
        let text: String = self.known.iter().enumerate().filter_map(|(n, g)| g.map(|g| format!("{n} {}\n", to_hex(&g)))).collect();
        if let Err(e) = std::fs::write(Self::path(), text) {
            eprintln!("watch: cannot save the digits: {e}");
        }
    }

    pub fn known(&self) -> String {
        (0..10).filter(|n| self.known[*n].is_some()).map(|n| n.to_string()).collect()
    }

    /// Best known digit for a glyph and its distance.
    fn best(&self, g: &Glyph) -> Option<(usize, u32)> {
        self.known.iter().enumerate().filter_map(|(n, k)| k.map(|k| (n, distance(g, &k)))).min_by_key(|x| x.1)
    }

    /// The time shown (second of the day at the start of that minute), read
    /// from the known digits or, with digits still unknown, the one time
    /// near `predicted` the known ones agree with (then the new digits are
    /// learned and saved).
    pub fn read(&mut self, glyphs: &[Glyph; 4], predicted: Option<f64>) -> Option<f64> {
        let direct: Vec<Option<usize>> = glyphs.iter().map(|g| self.best(g).filter(|b| b.1 < MATCH).map(|b| b.0)).collect();
        if let [Some(a), Some(b), Some(c), Some(d)] = direct[..] {
            let (hh, mm) = (a * 10 + b, c * 10 + d);
            if hh < 24 && mm < 60 {
                return Some((hh * 3600 + mm * 60) as f64);
            }
        }
        let predicted = predicted?;
        let minute = (predicted / 60.0).floor() as i64;
        let mut fits = Vec::new();
        for m in minute - 1..=minute + 1 {
            let m = m.rem_euclid(1440) as usize;
            let digits = [m / 600, (m / 60) % 10, (m % 60) / 10, m % 10];
            let ok = digits.iter().zip(glyphs).zip(&direct).all(|((&want, g), seen)| match self.known[want] {
                // Known digit: the glyph must look like it.
                Some(k) => distance(g, &k) < MATCH,
                // Unknown digit: the glyph must not be a known other one.
                None => seen.is_none(),
            });
            if ok {
                fits.push((m, digits));
            }
        }
        let [(m, digits)] = fits[..] else { return None };
        let mut learned = false;
        for (want, g) in digits.iter().zip(glyphs) {
            if self.known[*want].is_some() {
                continue;
            }
            // Twice the same shape for the same digit: learned.
            match self.pending[*want] {
                Some(p) if distance(&p, g) < MATCH => {
                    self.known[*want] = Some(*g);
                    learned = true;
                }
                _ => self.pending[*want] = Some(*g),
            }
        }
        if learned {
            eprintln!("watch: learned digits, known now {}", self.known());
            self.save();
        }
        Some((m * 60) as f64)
    }
}

fn to_hex(g: &Glyph) -> String {
    g.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Glyph> {
    if s.len() != GW * GH * 2 {
        return None;
    }
    let mut g = [0u8; GW * GH];
    for (i, b) in g.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(g)
}

/// Hex of each glyph (for `watch-test`, to build seeds).
pub fn describe(glyphs: &[Glyph; 4]) -> Vec<String> {
    glyphs.iter().map(to_hex).collect()
}

/// ASCII picture of a glyph (for `watch-test`).
pub fn ascii(g: &Glyph) -> String {
    (0..GH).map(|y| (0..GW).map(|x| match g[y * GW + x] { 0..=60 => '.', 61..=160 => '+', _ => '#' }).collect::<String>() + "\n").collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digit_image(text_glyphs: &[&Glyph; 4]) -> [Glyph; 4] {
        [*text_glyphs[0], *text_glyphs[1], *text_glyphs[2], *text_glyphs[3]]
    }

    #[test]
    fn reads_screenshot() {
        // h3adbang3r's screenshot (1920×1080), the area x 0–320, y 600–800.
        let crop = image::load_from_memory(include_bytes!("watch_test_2239.png")).unwrap().to_rgba8();
        let mut img = Image { width: 1920, height: 1080, rgba: vec![0; 1920 * 1080 * 4] };
        for y in 0..crop.height() {
            for x in 0..crop.width() {
                let i = (((600 + y) * 1920 + x) * 4) as usize;
                img.rgba[i..i + 4].copy_from_slice(&crop.get_pixel(x, y).0);
            }
        }
        let glyphs = find_time(&img).expect("message found");
        assert_eq!(Digits::seeded().read(&glyphs, None), Some((22 * 3600 + 39 * 60) as f64));
        // Nothing in an empty picture.
        let dark = Image { width: 1920, height: 1080, rgba: vec![0; 1920 * 1080 * 4] };
        assert!(find_time(&dark).is_none());
    }

    #[test]
    fn reads_and_learns() {
        let mut d = Digits::seeded();
        let two = d.known[2].unwrap();
        let three = d.known[3].unwrap();
        let nine = d.known[9].unwrap();
        // 22:39 is known completely.
        assert_eq!(d.read(&digit_image(&[&two, &two, &three, &nine]), None), Some((22 * 3600 + 39 * 60) as f64));
        // 23:32 too.
        assert_eq!(d.read(&digit_image(&[&two, &three, &three, &two]), None), Some((23 * 3600 + 32 * 60) as f64));
        // "22:3?" with an unknown last digit: only with a prediction.
        let mut four = [0u8; GW * GH];
        for (i, v) in four.iter_mut().enumerate() {
            *v = if i % GW == 5 || i / GW == 8 { 255 } else { 0 };
        }
        assert_eq!(d.read(&digit_image(&[&two, &two, &three, &four]), None), None);
        let p = (22 * 3600 + 33 * 60 + 40) as f64;
        assert_eq!(d.read(&digit_image(&[&two, &two, &three, &four]), Some(p)), Some((22 * 3600 + 34 * 60) as f64));
        assert!(d.known[4].is_none(), "learned only when seen twice");
        assert_eq!(d.read(&digit_image(&[&two, &two, &three, &four]), Some(p)), Some((22 * 3600 + 34 * 60) as f64));
        assert!(d.known[4].is_some());
        assert_eq!(d.read(&digit_image(&[&two, &two, &three, &four]), None), Some((22 * 3600 + 34 * 60) as f64));
    }
}
