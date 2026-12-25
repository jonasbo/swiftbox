//! How things are written on the screen.

use chrono::{DateTime, Datelike, Local};
use slint::Color;

pub fn plural(count: u64, one: &str) -> String {
    let many = match one {
        "address" => "addresses".to_string(),
        one => format!("{one}s"),
    };
    format!("{} {}", grouped(count), if count == 1 { one } else { &many })
}

/// 12345 becomes 12,345.
pub fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut text = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

pub fn older_than(days: u32) -> String {
    if days == 0 { String::new() } else { format!("older than {}", plural(days.into(), "day")) }
}

/// A number of days, where nothing means any age.
pub fn days(text: &str) -> Result<u32, String> {
    match text.trim() {
        "" => Ok(0),
        text => text
            .parse()
            .ok()
            .filter(|days| (1..=36500).contains(days))
            .ok_or_else(|| "Enter a whole number of days, or leave it empty.".into()),
    }
}

pub fn size(bytes: i64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / f64::from(1 << 20))
    } else {
        format!("{} KB", bytes.max(0).unsigned_abs().div_ceil(1024))
    }
}

/// One or two letters to recognise a sender by.
pub fn initials(name: &str) -> String {
    let mut words = name
        .split(|c: char| c.is_whitespace() || "@.,-_".contains(c))
        .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()));
    let letters: String = words.by_ref().take(2).collect();
    if letters.is_empty() { "?".into() } else { letters.to_uppercase() }
}

fn local(time: i64) -> Option<DateTime<Local>> {
    Some(DateTime::from_timestamp_millis(time)?.with_timezone(&Local))
}

/// The time for today, or else the day.
pub fn short_date(time: Option<i64>, now: DateTime<Local>) -> String {
    let Some(date) = time.and_then(local) else { return "Undated".into() };
    let pattern = if date.date_naive() == now.date_naive() {
        "%H:%M"
    } else if date.year() == now.year() {
        "%-d %b"
    } else {
        "%-d %b %Y"
    };
    date.format(pattern).to_string()
}

pub fn long_date(time: Option<i64>) -> String {
    time.and_then(local)
        .map_or("Date unavailable".into(), |date| date.format("%A %-d %B %Y, %H:%M").to_string())
}

pub fn clock(time: i64) -> String {
    local(time).map_or(String::new(), |date| date.format("%H:%M").to_string())
}

/// Reads `#1264c5`, with or without the `#`.
pub fn parse_color(text: &str) -> Option<u32> {
    let digits = text.trim().trim_start_matches('#');
    let valid = digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_hexdigit());
    valid.then(|| u32::from_str_radix(digits, 16).ok()).flatten()
}

pub fn color(rgb: u32) -> Color {
    let [_, r, g, b] = rgb.to_be_bytes();
    Color::from_rgb_u8(r, g, b)
}

/// The colour, made darker or lighter where needed to stay readable as text. Works in OKLCH, so
/// the hue stays the same.
pub fn readable(rgb: u32, on_dark: bool) -> Color {
    let linear = |shift: u32| {
        let v = f64::from(rgb >> shift & 255) / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    let (r, g, b) = (linear(16), linear(8), linear(0));
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    let lightness = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s;
    let a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s;
    let b = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s;
    let lightness = if on_dark { lightness.max(0.74) } else { lightness.min(0.52) };
    let l = (lightness + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (lightness - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (lightness - 0.0894841775 * a - 1.2914855480 * b).powi(3);
    let channel = |v: f64| {
        let v = v.clamp(0.0, 1.0);
        let v = if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
        (v * 255.0).round() as u8
    };
    Color::from_rgb_u8(
        channel(4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s),
        channel(-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s),
        channel(-0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn counts_and_ages() {
        assert_eq!(plural(1, "message"), "1 message");
        assert_eq!(plural(1234567, "message"), "1,234,567 messages");
        assert_eq!(plural(2, "address"), "2 addresses");
        assert_eq!((days(""), days(" 30 ")), (Ok(0), Ok(30)));
        assert!(["0", "-1", "1.5", "x", "36501"].iter().all(|text| days(text).is_err()));
        assert_eq!((size(2048), size(1), size(3 << 19)), ("2 KB".into(), "1 KB".into(), "1.5 MB".into()));
    }

    #[test]
    fn senders_have_initials() {
        for (name, expected) in [
            ("Mira Chen", "MC"),
            ("deals@outlet.example", "DO"),
            ("  ", "?"),
            ("élan", "É"),
            ("(A) b c", "AB"),
        ] {
            assert_eq!(initials(name), expected);
        }
    }

    #[test]
    fn dates_are_as_short_as_possible() {
        let now = Local.with_ymd_and_hms(2026, 12, 22, 20, 0, 0).unwrap();
        let at = |y, m, d| Some(Local.with_ymd_and_hms(y, m, d, 9, 5, 0).unwrap().timestamp_millis());
        assert_eq!(short_date(at(2026, 12, 22), now), "09:05");
        assert_eq!(short_date(at(2026, 3, 2), now), "2 Mar");
        assert_eq!(short_date(at(2025, 3, 2), now), "2 Mar 2025");
        assert_eq!(short_date(None, now), "Undated");
        assert_eq!(long_date(at(2026, 12, 22)), "Tuesday 22 December 2026, 09:05");
    }

    #[test]
    fn colors_stay_readable() {
        assert_eq!(parse_color(" #C50f1f "), Some(0xC50F1F));
        assert!(["", "#12345", "12345g", "+12345"].iter().all(|text| parse_color(text).is_none()));
        let light = |c: Color| u32::from(c.red()) * 3 + u32::from(c.green()) * 6 + u32::from(c.blue());
        assert!(light(readable(0xFFFF00, false)) < 1400, "yellow gets darker on white");
        assert!(light(readable(0x000080, true)) > 1000, "navy gets lighter on black");
        let kept = readable(0x1264C5, false);
        assert!(kept.red().abs_diff(0x12) < 12 && kept.blue().abs_diff(0xC5) < 12, "{kept:?}");
    }
}
