//! Python's `json.dumps` (default arguments), reproduced byte for byte, plus
//! the two other Python formatting rules the fixture builders lean on
//! (`datetime.isoformat`, `str.splitlines`).
//!
//! Why a private twin instead of `serde_json::to_string`: the byte-parity bar
//! between `tests/support/*.py` and these builders (ADR 0008 § the parity bar)
//! needs `", "` / `": "` separators, `ensure_ascii=True` escaping
//! (`\uXXXX`, lowercase hex, surrogate pairs above the BMP), insertion key
//! order, and Python's float `repr`. Key order rides serde_json's
//! `preserve_order` feature (an `IndexMap` under the hood), so a `Value`
//! object prints in the order it was built — Python's dict order.
//!
//! Test-support only; included once per test crate with
//! `#[path = "support/pyjson.rs"] mod pyjson;` (the session builders reach it
//! as `crate::pyjson`).

#![allow(dead_code)]

use chrono::{DateTime, Timelike, Utc};
use serde_json::Value;

/// `json.dumps(value)` with Python's defaults.
pub fn py_json_dumps(value: &Value) -> String {
    let mut out = String::new();
    dump(value, &mut out);
    out
}

fn dump(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else {
                out.push_str(&py_float_repr(n.as_f64().unwrap_or(f64::NAN)));
            }
        }
        Value::String(s) => dump_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump_str(k, out);
                out.push_str(": ");
                dump(v, out);
            }
            out.push('}');
        }
    }
}

/// `ensure_ascii=True` string escaping.
fn dump_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut units = [0u16; 2];
                for u in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{:04x}", u));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `repr(float)`: shortest round-trip digits, fixed notation for
/// decimal exponents in `-4 < decpt <= 16`, otherwise `d.ddde+XX`.
pub fn py_float_repr(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let sign = if f.is_sign_negative() { "-" } else { "" };
    if f == 0.0 {
        return format!("{sign}0.0");
    }
    // `{:e}` yields the shortest round-trip digits: "1.2345e-5".
    let sci = format!("{:e}", f.abs());
    let (mant, exp) = sci.split_once('e').expect("scientific form");
    let exp: i32 = exp.parse().expect("exponent");
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let decpt = exp + 1;
    let n = digits.len() as i32;
    let body = if -4 < decpt && decpt <= 16 {
        if decpt <= 0 {
            format!("0.{}{}", "0".repeat((-decpt) as usize), digits)
        } else if decpt >= n {
            format!("{}{}.0", digits, "0".repeat((decpt - n) as usize))
        } else {
            format!("{}.{}", &digits[..decpt as usize], &digits[decpt as usize..])
        }
    } else {
        let frac = if n > 1 { format!(".{}", &digits[1..]) } else { String::new() };
        let e = decpt - 1;
        format!("{}{}e{}{:02}", &digits[..1], frac, if e < 0 { '-' } else { '+' }, e.abs())
    };
    format!("{sign}{body}")
}

/// `datetime.isoformat()` of an aware UTC instant with `+00:00` rewritten to
/// `Z` — microseconds appear only when non-zero, as in Python.
pub fn iso_z(dt: DateTime<Utc>) -> String {
    let micros = dt.nanosecond() / 1_000;
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    if micros == 0 {
        format!("{base}Z")
    } else {
        format!("{base}.{micros:06}Z")
    }
}

/// `datetime.isoformat(timespec="milliseconds")` with the same `Z` rewrite
/// (milliseconds are truncated, not rounded, as in Python).
pub fn iso_z_millis(dt: DateTime<Utc>) -> String {
    let millis = dt.nanosecond() / 1_000_000;
    format!("{}.{millis:03}Z", dt.format("%Y-%m-%dT%H:%M:%S"))
}

/// Python `str.splitlines()` (no `keepends`): splits on `\n`, `\r`, `\r\n`,
/// `\v`, `\f`, U+001C..U+001E, U+0085, U+2028, U+2029; a trailing separator
/// does not yield a trailing empty line.
pub fn py_splitlines(s: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    let mut pending = false;
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut cur));
                pending = false;
            }
            '\n' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => {
                lines.push(std::mem::take(&mut cur));
                pending = false;
            }
            c => {
                cur.push(c);
                pending = true;
            }
        }
    }
    if pending {
        lines.push(cur);
    }
    lines
}
