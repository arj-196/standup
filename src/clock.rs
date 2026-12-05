//! The one wall-clock read in Standup: [`now()`] (port of the retired Python build's `clock.py`).
//!
//! Every "what time is it" question goes through here, so a frozen instant can
//! be injected from outside the process: set `STANDUP_NOW` to an ISO-8601
//! instant (`2026-01-15T12:00:00Z`, an offset form, or a naive value taken as
//! UTC) and both the Python and the Rust implementation read the same "now"
//! (ADR 0008 § the parity bar). Unset or empty, it is the real UTC clock.
//!
//! Not routed here, deliberately: monotonic timers (`std::time::Instant`)
//! measure elapsed time, not the date, and file mtimes are facts about a file.
//!
//! This module also owns the Rust twin of Python's `datetime.fromisoformat`
//! ([`fromisoformat`]) and of a possibly-naive Python `datetime`
//! ([`Timestamp`]), because the clock is the first reader of an ISO string and
//! the Artifact store (`artifacts`) the second; one parser keeps the two
//! agreeing about which shapes are instants.

use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc, Weekday};

/// The environment variable that freezes [`now()`].
pub const ENV_VAR: &str = "STANDUP_NOW";

/// The current instant as UTC (`STANDUP_NOW` wins).
///
/// Python raises `ValueError` on an unparseable `STANDUP_NOW`; Rust has no
/// exceptions, so this **panics** with the same message text. Use
/// [`try_now()`] where the caller wants to report the error itself.
pub fn now() -> DateTime<Utc> {
    match try_now() {
        Ok(when) => when,
        Err(message) => panic!("{message}"),
    }
}

/// [`now()`] without the panic: `Err` carries Python's `ValueError` message,
/// verbatim — `STANDUP_NOW='not-a-time' is not an ISO-8601 instant (try
/// 2026-01-15T12:00:00Z)`.
pub fn try_now() -> Result<DateTime<Utc>, String> {
    // var_os + lossy: Python decodes a non-UTF-8 value with surrogateescape,
    // Rust with U+FFFD — either way it cannot parse, only the echo differs.
    let raw = std::env::var_os(ENV_VAR)
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default();
    let text = py_strip(&raw);
    if text.is_empty() {
        // Python's datetime.now() floors to the microsecond; so does this, so
        // a stamped `generated` compares the same way in both builds.
        let real = Utc::now();
        return Ok(DateTime::from_timestamp_micros(real.timestamp_micros()).unwrap_or(real));
    }
    let mut text = text.to_string();
    if text.ends_with(['Z', 'z']) {
        text.pop();
        text.push_str("+00:00");
    }
    match fromisoformat(&text) {
        Some(parsed) => Ok(parsed.to_utc()),
        None => Err(format!(
            "{ENV_VAR}={} is not an ISO-8601 instant (try 2026-01-15T12:00:00Z)",
            py_repr(&raw)
        )),
    }
}

// ── a Python datetime ──────────────────────────────────────────────────────

/// A Python `datetime` as `fromisoformat` returns it: naive, or aware with a
/// fixed offset. An enum-with-data, because Python keeps the two apart — a
/// naive value round-trips through `isoformat()` without an offset, and a
/// naive and an aware value never compare equal.
///
/// `PartialEq` matches Python's `==`: two aware values are equal when they
/// name the same instant (chrono compares `DateTime`s in UTC), naive ones
/// field by field, and naive ≠ aware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timestamp {
    Naive(NaiveDateTime),
    Aware(DateTime<FixedOffset>),
}

impl Timestamp {
    /// Python's `datetime.isoformat()`: `YYYY-MM-DDTHH:MM:SS`, then
    /// `.ffffff` only if there are microseconds, then the offset (`+HH:MM`,
    /// with `:SS` only if it has seconds) only if aware.
    pub fn isoformat(&self) -> String {
        match self {
            Timestamp::Naive(naive) => naive_isoformat(naive),
            Timestamp::Aware(aware) => {
                let mut out = naive_isoformat(&aware.naive_local());
                let secs = aware.offset().local_minus_utc();
                let sign = if secs < 0 { '-' } else { '+' };
                let secs = secs.abs();
                out.push_str(&format!("{sign}{:02}:{:02}", secs / 3600, secs % 3600 / 60));
                if secs % 60 != 0 {
                    out.push_str(&format!(":{:02}", secs % 60));
                }
                out
            }
        }
    }

    /// The instant, a naive value read as UTC — `artifacts._utc` and
    /// `clock.now`'s `replace(tzinfo=timezone.utc)` both.
    pub fn to_utc(&self) -> DateTime<Utc> {
        match self {
            Timestamp::Naive(naive) => naive.and_utc(),
            Timestamp::Aware(aware) => aware.with_timezone(&Utc),
        }
    }
}

impl From<DateTime<Utc>> for Timestamp {
    /// An aware UTC value, as `datetime.now(timezone.utc)` produces.
    fn from(when: DateTime<Utc>) -> Self {
        Timestamp::Aware(when.fixed_offset())
    }
}

fn naive_isoformat(naive: &NaiveDateTime) -> String {
    let mut out = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        naive.year(),
        naive.month(),
        naive.day(),
        naive.hour(),
        naive.minute(),
        naive.second()
    );
    let micros = naive.nanosecond() / 1000;
    if micros != 0 {
        out.push_str(&format!(".{micros:06}"));
    }
    out
}

// ── datetime.fromisoformat ─────────────────────────────────────────────────

/// Python 3.11+ `datetime.fromisoformat(text)`, `None` where Python raises
/// `ValueError`.
///
/// A char-level transcription of CPython's C parser (`_datetimemodule.c`:
/// `_find_isoformat_datetime_separator`, `parse_isoformat_date`,
/// `parse_isoformat_time`, `parse_hh_mm_ss_ff`), quirks included: any single
/// character separates date and time; `YYYYMMDD`, ISO week dates
/// (`2026-W03-4`), compact times (`120000`), 1–9+ fraction digits (truncated
/// to microseconds), `,` as the decimal mark, `Z`, `+HH`, `+HHMM`, `+HH:MM`,
/// `+HH:MM:SS[.ffffff]`, and hour 24 rolling to the next midnight.
///
/// Not representable, so `None` where Python succeeds: a UTC offset with a
/// non-zero sub-second part (`+02:00:30.5`) — chrono's `FixedOffset` holds
/// whole seconds. Python drops a sub-second part of a zero offset, and so does
/// this.
pub fn fromisoformat(text: &str) -> Option<Timestamp> {
    let s = sanitize(text);
    let len = s.len();
    let sep = find_separator(&s)?;
    let (year, month, day) = parse_date(&s, sep)?;
    let mut time = TimeParts::default();
    let mut tz: Option<(i32, i32)> = None;
    if len > sep {
        let (parts, offset) = parse_time(&s, sep + 1, len)?;
        time = parts;
        tz = offset;
    }
    let date = NaiveDate::from_ymd_opt(year, month as u32, day as u32)?;
    if !(1..=9999).contains(&year) {
        return None;
    }
    let mut hour = time.hour;
    let mut date = date;
    if hour == 24 {
        // 3.11+: midnight at the end of a day is the next day's midnight.
        if time.minute != 0 || time.second != 0 || time.microsecond != 0 {
            return None;
        }
        hour = 0;
        date = date.succ_opt()?;
        if date.year() > 9999 {
            return None;
        }
    }
    let clock = NaiveTime::from_hms_micro_opt(
        hour as u32,
        time.minute as u32,
        time.second as u32,
        time.microsecond as u32,
    )?;
    let naive = NaiveDateTime::new(date, clock);
    match tz {
        None => Some(Timestamp::Naive(naive)),
        Some((seconds, micros)) => {
            // tzinfo_from_isoformat_results: a zero-second offset is UTC,
            // whatever its microseconds say.
            if seconds != 0 && micros != 0 {
                return None; // sub-second offset: see the doc comment
            }
            let offset = FixedOffset::east_opt(seconds)?; // |offset| < 24h, as Python
            Some(Timestamp::Aware(naive.and_local_timezone(offset).single()?))
        }
    }
}

/// C parses the UTF-8 *bytes*, after `_sanitize_isoformat_str` swaps a
/// non-ASCII separator (at code point 7, 8 or 10, the only places one can
/// sit) for `T`. So a non-ASCII separator is one character, but non-ASCII
/// anywhere else counts once per byte — which decides, e.g., whether one stray
/// character before an offset is tolerated. Each byte becomes one `char`
/// (≥ 0x80 maps to a non-digit, never `:`/`.`/`+`), so the parser below can
/// index exactly as C does.
fn sanitize(text: &str) -> Vec<char> {
    let mut chars: Vec<char> = text.chars().collect();
    for pos in [7, 8, 10] {
        if pos > chars.len() {
            break;
        }
        if chars.get(pos).is_some_and(|c| !c.is_ascii()) {
            chars[pos] = 'T';
            break;
        }
    }
    chars.into_iter().collect::<String>().bytes().map(char::from).collect()
}

#[derive(Default)]
struct TimeParts {
    hour: i32,
    minute: i32,
    second: i32,
    microsecond: i32,
}

/// The char at `i`, or NUL past the end — C reads the string's terminator.
fn at(s: &[char], i: usize) -> char {
    s.get(i).copied().unwrap_or('\0')
}

fn is_digit(c: char) -> bool {
    c.is_ascii_digit()
}

/// `parse_digits`: exactly `n` ASCII digits from `*p`, accumulated onto `var`.
fn parse_digits(s: &[char], p: &mut usize, var: &mut i32, n: usize) -> Option<()> {
    for _ in 0..n {
        let c = at(s, *p);
        *p += 1;
        let digit = c.to_digit(10).filter(|_| c.is_ascii())?;
        *var = *var * 10 + digit as i32;
    }
    Some(())
}

/// `_find_isoformat_datetime_separator`: where the date ends.
fn find_separator(s: &[char]) -> Option<usize> {
    let len = s.len();
    if len == 7 {
        return Some(7);
    }
    if at(s, 4) == '-' {
        if at(s, 5) == 'W' {
            if len < 8 {
                return None;
            }
            if len > 8 && at(s, 8) == '-' {
                if len == 9 {
                    return None;
                }
                if len > 10 && is_digit(at(s, 10)) {
                    return Some(8);
                }
                return Some(10);
            }
            return Some(8);
        }
        return Some(10);
    }
    if at(s, 4) == 'W' {
        let mut idx = 7;
        while idx < len && is_digit(at(s, idx)) {
            idx += 1;
        }
        if idx < 9 {
            return Some(idx);
        }
        return Some(if idx % 2 == 0 { 7 } else { 8 });
    }
    Some(8)
}

/// `parse_isoformat_date`: (year, month, day) from the first `len` chars.
fn parse_date(s: &[char], len: usize) -> Option<(i32, i32, i32)> {
    let mut p = 0;
    let mut year = 0;
    parse_digits(s, &mut p, &mut year, 4)?;
    let uses_separator = at(s, p) == '-';
    if uses_separator {
        p += 1;
    }
    if at(s, p) == 'W' {
        p += 1;
        let (mut week, mut weekday) = (0, 0);
        parse_digits(s, &mut p, &mut week, 2)?;
        if p < len {
            if uses_separator {
                let c = at(s, p);
                p += 1;
                if c != '-' {
                    return None;
                }
            }
            parse_digits(s, &mut p, &mut weekday, 1)?;
        } else {
            weekday = 1;
        }
        let weekday = match weekday {
            1 => Weekday::Mon,
            2 => Weekday::Tue,
            3 => Weekday::Wed,
            4 => Weekday::Thu,
            5 => Weekday::Fri,
            6 => Weekday::Sat,
            7 => Weekday::Sun,
            _ => return None,
        };
        if !(1..=9999).contains(&year) {
            return None;
        }
        let date = NaiveDate::from_isoywd_opt(year, week as u32, weekday)?;
        return Some((date.year(), date.month() as i32, date.day() as i32));
    }
    let (mut month, mut day) = (0, 0);
    parse_digits(s, &mut p, &mut month, 2)?;
    if uses_separator {
        let c = at(s, p);
        p += 1;
        if c != '-' {
            return None;
        }
    }
    parse_digits(s, &mut p, &mut day, 2)?;
    Some((year, month, day))
}

/// `parse_isoformat_time` over `s[start..end]`: the time, and the offset as
/// (seconds, microseconds) if there is one.
#[allow(clippy::type_complexity)]
fn parse_time(s: &[char], start: usize, end: usize) -> Option<(TimeParts, Option<(i32, i32)>)> {
    // do { … } while (++tzinfo_pos < p_end): the first char is always looked at.
    let mut tz_pos = start;
    loop {
        if matches!(at(s, tz_pos), 'Z' | '+' | '-') {
            break;
        }
        tz_pos += 1;
        if tz_pos >= end {
            break;
        }
    }
    let mut time = TimeParts::default();
    let rv = parse_hh_mm_ss_ff(s, start, tz_pos, &mut time)?;
    if tz_pos == end {
        // No offset: anything left over is an error.
        return if rv { None } else { Some((time, None)) };
    }
    // Trailing junk before an offset (rv) is tolerated, exactly as in C.
    if at(s, tz_pos) == 'Z' {
        return if at(s, tz_pos + 1) != '\0' { None } else { Some((time, Some((0, 0)))) };
    }
    let sign = if at(s, tz_pos) == '-' { -1 } else { 1 };
    let mut tz = TimeParts::default();
    let rv = parse_hh_mm_ss_ff(s, tz_pos + 1, end, &mut tz)?;
    if rv {
        return None;
    }
    let seconds = sign * (tz.hour * 3600 + tz.minute * 60 + tz.second);
    Some((time, Some((seconds, sign * tz.microsecond))))
}

/// `parse_hh_mm_ss_ff` over `s[start..end]`. `None` is C's negative return;
/// `Some(true)` is "parsed, but not at the end of the string".
fn parse_hh_mm_ss_ff(s: &[char], start: usize, end: usize, out: &mut TimeParts) -> Option<bool> {
    let mut p = start;
    let mut has_separator = true;
    for i in 0..3 {
        let mut value = 0;
        parse_digits(s, &mut p, &mut value, 2)?;
        match i {
            0 => out.hour = value,
            1 => out.minute = value,
            _ => out.second = value,
        }
        let c = at(s, p);
        p += 1;
        if i == 0 {
            has_separator = c == ':';
        }
        if p >= end {
            return Some(c != '\0');
        } else if has_separator && c == ':' {
            if i == 2 {
                return None; // malformed microsecond separator
            }
            continue;
        } else if c == '.' || c == ',' {
            if i < 2 {
                return None; // decimal mark on hour or minute
            }
            break;
        } else if !has_separator {
            p -= 1;
        } else {
            return None; // malformed time separator
        }
    }
    // Fractional seconds: at most six digits parsed, the rest skipped.
    let remains = end.saturating_sub(p);
    let to_parse = remains.min(6);
    let mut micros = 0;
    parse_digits(s, &mut p, &mut micros, to_parse)?;
    if to_parse < 6 {
        const CORRECTION: [i32; 5] = [100_000, 10_000, 1_000, 100, 10];
        micros *= CORRECTION[to_parse.checked_sub(1)?];
    }
    out.microsecond = micros;
    while is_digit(at(s, p)) {
        p += 1;
    }
    Some(at(s, p) != '\0')
}

// ── Python string helpers ──────────────────────────────────────────────────

/// Python `str.strip()`: `str.isspace()` is Unicode White_Space plus the
/// four information separators U+001C..U+001F, which Rust's `trim` keeps.
fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}

/// Python `repr(str)`, for the error message. Quote choice and the ASCII
/// escapes are exact; "printable" for non-ASCII is approximated (controls,
/// non-space whitespace and common format characters are escaped, everything
/// else is kept) — Python consults the full Unicode database.
fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c == ' ' || (c.is_ascii() && !c.is_ascii_control()) => out.push(c),
            c if is_py_unprintable(c) => {
                let code = c as u32;
                if code <= 0xff {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn is_py_unprintable(c: char) -> bool {
    c.is_control()
        || (c.is_whitespace() && c != ' ')
        || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}' | '\u{feff}' | '\u{e000}'..='\u{f8ff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repr_matches_python_quoting() {
        assert_eq!(py_repr("not-a-time"), "'not-a-time'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("both ' and \""), "'both \\' and \"'");
        assert_eq!(py_repr("tab\there\x01\x7f"), "'tab\\there\\x01\\x7f'");
        assert_eq!(py_repr("café\u{a0}"), "'café\\xa0'");
    }

    #[test]
    fn strip_matches_python_isspace() {
        assert_eq!(py_strip("\x1c x \u{3000}\x1f"), "x");
    }
}
