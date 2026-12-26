//! SCUM's in-game clock. SCUM tells a client nothing about the current time
//! of day (Copy Location only gives the position), but its log names the
//! time settings (`scum.TimeOfDaySpeed`, sunrise, sunset). The player sets
//! the clock once from the wristwatch in the game; from then on it runs with
//! the time speed, also while the minimap is not running.
//!
//! Platform independent.

use std::time::{SystemTime, UNIX_EPOCH};

pub const DAY: f64 = 86_400.0;
/// SCUM's default `scum.TimeOfDaySpeed`: a day takes 6.25 real hours.
pub const DEFAULT_SPEED: f64 = 3.84;

/// Time settings read from SCUM.log (seconds of the day for sunrise/sunset).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TimeSettings {
    pub speed: Option<f64>,
    pub sunrise: Option<f64>,
    pub sunset: Option<f64>,
}

impl TimeSettings {
    /// Takes the value from a `LogConfig: Setting CVar [[scum.X:value]]`
    /// line; `true` when it changed something.
    pub fn apply_line(&mut self, line: &str) -> bool {
        let Some(start) = line.find("[[scum.") else { return false };
        let rest = &line[start + 7..];
        let Some(end) = rest.find("]]") else { return false };
        let Some((name, value)) = rest[..end].split_once(':') else { return false };
        let before = *self;
        match name {
            "TimeOfDaySpeed" => {
                if let Some(v) = value.trim().parse::<f64>().ok().filter(|v| *v > 0.0 && *v < 1000.0) {
                    self.speed = Some(v);
                }
            }
            "SunriseTime" => self.sunrise = parse_time(value).or(self.sunrise),
            "SunsetTime" => self.sunset = parse_time(value).or(self.sunset),
            _ => return false,
        }
        *self != before
    }
}

/// "08:00:00", "8:00", "14.30" or "1430" → seconds of the day.
pub fn parse_time(text: &str) -> Option<f64> {
    let text = text.trim();
    let parts: Vec<&str> = if text.contains([':', '.']) {
        text.split([':', '.']).collect()
    } else if text.len() == 4 && text.chars().all(|c| c.is_ascii_digit()) {
        vec![&text[..2], &text[2..]]
    } else {
        vec![text]
    };
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut n = [0u32; 3];
    for (i, p) in parts.iter().enumerate() {
        n[i] = p.trim().parse().ok()?;
    }
    if n[0] > 23 || n[1] > 59 || n[2] > 59 {
        return None;
    }
    Some((n[0] * 3600 + n[1] * 60 + n[2]) as f64)
}

/// Now, in seconds since 1970 (the clock's anchor survives restarts).
pub fn now_unix() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// In-game second of the day at `now`, for a clock set to `set_game` at `set_unix`.
pub fn game_seconds(set_game: f64, set_unix: f64, speed: f64, now: f64) -> f64 {
    (set_game + (now - set_unix) * speed).rem_euclid(DAY)
}

/// "14:05"
pub fn format_hm(seconds: f64) -> String {
    let minutes = (seconds.rem_euclid(DAY) / 60.0).floor() as u32;
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Daylight between sunrise and sunset (SCUM's defaults 06:00 and 21:00).
pub fn is_day(seconds: f64, settings: &TimeSettings) -> bool {
    let rise = settings.sunrise.unwrap_or(6.0 * 3600.0);
    let set = settings.sunset.unwrap_or(21.0 * 3600.0);
    if rise <= set { seconds >= rise && seconds < set } else { seconds >= rise || seconds < set }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_lines() {
        // From h3adbang3r's SCUM.log (2026-12-26).
        let mut t = TimeSettings::default();
        assert!(t.apply_line("[2026.12.26-16.15.22:202][  0]LogConfig: Setting CVar [[scum.TimeOfDaySpeed:3.840000]]"));
        assert!(t.apply_line("[2026.12.26-16.15.22:202][  0]LogConfig: Setting CVar [[scum.SunriseTime:06:00:00]]"));
        assert!(t.apply_line("[2026.12.26-16.15.22:202][  0]LogConfig: Setting CVar [[scum.SunsetTime:21:00:00]]"));
        assert!(!t.apply_line("[2026.12.26-16.15.22:247][  0]LogConfig: Setting CVar [[scum.TimeOfDaySpeed:3.84]]"));
        assert!(!t.apply_line("[2026.12.26-16.15.22:202][  0]LogConfig: Setting CVar [[scum.EnableFog:1]]"));
        assert_eq!(t, TimeSettings { speed: Some(3.84), sunrise: Some(21600.0), sunset: Some(75600.0) });
    }

    #[test]
    fn running_clock() {
        assert_eq!(parse_time("14:30"), Some(52200.0));
        assert_eq!(parse_time("1430"), Some(52200.0));
        assert_eq!(parse_time("7.05"), Some(25500.0));
        assert_eq!(parse_time("8"), Some(28800.0));
        assert_eq!(parse_time("25:00"), None);
        assert_eq!(parse_time("abc"), None);
        // One real hour at 3.84 is 3 h 50.4 min in the game.
        let t = game_seconds(parse_time("22:00").unwrap(), 1000.0, 3.84, 1000.0 + 3600.0);
        assert_eq!(format_hm(t), "01:50");
        let s = TimeSettings::default();
        assert!(is_day(12.0 * 3600.0, &s));
        assert!(!is_day(t, &s));
    }
}
