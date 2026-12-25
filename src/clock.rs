//! Times and dates, written the way the user's Windows settings say.

use std::ptr;

use chrono::{DateTime, Datelike, Local, Timelike};
use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::Globalization::{
    GetDateFormatEx, GetLocaleInfoEx, GetTimeFormatEx, LOCALE_SSHORTDATE, LOCALE_SSHORTTIME,
};

/// More than Windows allows for a format, or a time or date written in it.
const MAX_LEN: usize = 256;

/// The time, with the date unless it's today.
pub fn clock(t: DateTime<Local>, now: DateTime<Local>) -> String {
    let time = setting(LOCALE_SSHORTTIME)
        .and_then(|format| time_text(None, &format, t))
        .unwrap_or_else(|| t.format("%H:%M").to_string());
    if t.date_naive() == now.date_naive() {
        return time;
    }
    let date = setting(LOCALE_SSHORTDATE)
        .and_then(|format| date_text(None, &format, t))
        .unwrap_or_else(|| t.format("%Y-%m-%d").to_string());
    format!("{date} {time}")
}

/// One of the user's regional settings.
fn setting(kind: u32) -> Option<String> {
    // SAFETY: `read` passes a buffer and its length; null means the user's.
    read(|buffer, len| unsafe { GetLocaleInfoEx(ptr::null(), kind, buffer, len) })
}

/// Without a locale, uses the user's own.
fn time_text(locale: Option<&str>, format: &str, t: DateTime<Local>) -> Option<String> {
    let (locale, format, time) = (locale.map(wide), wide(format), system_time(t));
    let locale = locale.as_ref().map_or(ptr::null(), |l| l.as_ptr());
    // SAFETY: the strings are null-terminated and, like `time`, outlive the
    // call; `read` passes a buffer and its length.
    readable(read(|buffer, len| unsafe {
        GetTimeFormatEx(locale, 0, &time, format.as_ptr(), buffer, len)
    })?)
}

/// Without a locale, uses the user's own.
fn date_text(locale: Option<&str>, format: &str, t: DateTime<Local>) -> Option<String> {
    let (locale, format, date) = (locale.map(wide), wide(format), system_time(t));
    let locale = locale.as_ref().map_or(ptr::null(), |l| l.as_ptr());
    // SAFETY: as in `time_text`; the last argument must be null.
    readable(read(|buffer, len| unsafe {
        GetDateFormatEx(locale, 0, &date, format.as_ptr(), buffer, len, ptr::null())
    })?)
}

/// Calls a function that fills a buffer with a null-terminated string and
/// returns its length, or 0 if it failed.
fn read(fill: impl FnOnce(*mut u16, i32) -> i32) -> Option<String> {
    let mut buffer = [0u16; MAX_LEN];
    let len = usize::try_from(fill(buffer.as_mut_ptr(), MAX_LEN as i32)).ok()?;
    let text = buffer.get(..len.checked_sub(1)?)?;
    Some(String::from_utf16_lossy(text))
}

/// Drops invisible marks and special spaces. Returns `None` for scripts that
/// the app's font lacks, like the Japanese for "AM", as they'd show as boxes.
fn readable(text: String) -> Option<String> {
    let text: String = text
        .chars()
        .filter(|c| !matches!(c, '\u{200e}' | '\u{200f}'))
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    // Latin, Greek and Cyrillic come first.
    text.chars().all(|c| c < '\u{530}').then_some(text)
}

fn system_time(t: DateTime<Local>) -> SYSTEMTIME {
    // All of these are far below the limit of a `u16`.
    SYSTEMTIME {
        wYear: t.year() as u16,
        wMonth: t.month() as u16,
        wDayOfWeek: t.weekday().num_days_from_sunday() as u16,
        wDay: t.day() as u16,
        wHour: t.hour() as u16,
        wMinute: t.minute() as u16,
        wSecond: t.second() as u16,
        wMilliseconds: 0,
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(day: u32, hour: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 3, day, hour, 5, 0).unwrap()
    }

    #[test]
    fn follows_regional_formats() {
        let time = |locale, format| time_text(Some(locale), format, at(13, 16));
        assert_eq!(time("en-US", "h:mm tt").as_deref(), Some("4:05 PM"));
        assert_eq!(time("de-DE", "HH:mm").as_deref(), Some("16:05"));
        assert_eq!(time("fi-FI", "H.mm").as_deref(), Some("16.05"));
        assert_eq!(time("ja-JP", "tt h:mm"), None, "not in the font");

        let date = |locale, format| date_text(Some(locale), format, at(3, 16));
        assert_eq!(date("en-US", "M/d/yyyy").as_deref(), Some("3/3/2026"));
        assert_eq!(date("en-GB", "dd/MM/yyyy").as_deref(), Some("03/03/2026"));
        assert_eq!(date("de-DE", "dd.MM.yyyy").as_deref(), Some("03.03.2026"));
    }

    #[test]
    fn replaces_what_would_show_wrong() {
        let clean = |s: &str| readable(s.into());
        assert_eq!(clean("4:05\u{202f}PM").as_deref(), Some("4:05 PM"));
        assert_eq!(clean("\u{200f}13/3").as_deref(), Some("13/3"));
        assert_eq!(clean("13.03 г.").as_deref(), Some("13.03 г."));
    }

    #[test]
    fn adds_the_date_unless_today() {
        // The formats depend on this computer's settings.
        let time = clock(at(13, 4), at(13, 9));
        assert!(time.contains('4') && time.contains("05"), "{time}");
        let full = clock(at(13, 4), at(14, 9));
        let date = full.strip_suffix(&time).unwrap();
        assert!(date.contains("13") && date.ends_with(' '), "{full}");
    }
}
