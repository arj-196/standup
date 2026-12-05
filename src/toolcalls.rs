//! How a tool call reads as one line — shared by the Watch and the Transcript.
//!
//! Port of the retired Python build's `toolcalls.py`.
//!
//! Two surfaces render a tool call as prose: a **Call** in the Watch's feed and
//! a tool one-liner in a **Transcript**. They must not drift, so the naming rule
//! and the argument digest live here, exactly as the diff row shape lives in
//! `diffrows` for the Watch and the Attributed Diff (ADR 0004 § the stream/UI
//! boundary).
//!
//! Plain Rust, no TUI: both callers style the result themselves. A tool call's
//! input arrives as a `serde_json::Value` (an enum-with-data: `Null | Bool |
//! Number | String | Array | Object`), the Rust twin of Python's loosely typed
//! parsed JSON; `preserve_order` makes its objects keep key order like a dict.

use serde_json::Value;

/// Python's default `limit` for [`arg_digest`] and [`one_liner`].
pub const DEFAULT_LIMIT: usize = 160;

/// The only tools the Watch stays silent about (ADR 0004 § Calls): a local
/// read changes nothing and answers nothing that the Activity State's `reading`
/// does not already answer. Everything *not* named here earns a row — including
/// a tool that ships next month — which is the same call ACT_VERBS makes when it
/// falls an unmapped tool to `acting`. A tool that changes a file is not silent
/// either: it is a file event carrying a diff body, and the one list of those is
/// `claude_logs::EDIT_TOOLS`.
pub const SILENT_TOOLS: [&str; 6] = [
    "Read", "Grep", "Glob", "NotebookRead", "BashOutput", "KillShell",
];

/// A claude.ai connector is logged as `mcp__<server>__<tool>`, and for those
/// servers `<server>` is a bare UUID with no local mapping to a name — not in
/// `~/.claude.json`, not in the JSONL. Printing it names nothing to the reader
/// and eats 36 columns of a header that clips, so it is dropped. A server the
/// log *can* name is kept, because two servers may expose the same tool
/// (`claude-in-chrome·computer` vs `Claude_Browser·computer`).
const MCP_PREFIX: &str = "mcp__";

/// Argument keys worth showing bare, in preference order. The slice only decides
/// what *leads* the digest — it never decides what the digest contains, because
/// the remaining keys follow it as compact JSON (ADR 0004 § Calls). Ranking one
/// key used to mean discarding its siblings, which cost 1108 of this machine's
/// 4615 non-Bash calls their remaining arguments and rendered `notion-update-page`
/// as the bare verb `update_content`: the key naming the page was dropped because
/// `command` outranks `page_id`.
/// `cmd` is Codex's `exec_command` argument, `patch` its `apply_patch` body and
/// `code` its REPL tools' script — the same rank their Claude counterparts hold.
const ARG_KEYS: [&str; 15] = [
    "file_path", "notebook_path", "command", "cmd", "patch", "path", "pattern",
    "query", "url", "uri", "prompt", "code", "id", "page_id", "expression",
];

/// `mcp__5ac0edc4-…__notion-fetch` -> `notion-fetch`;
/// `mcp__claude-in-chrome__computer` -> `claude-in-chrome·computer`.
pub fn display_name(raw: &str) -> String {
    let Some(rest) = raw.strip_prefix(MCP_PREFIX) else {
        return raw.to_string();
    };
    // Python's `str.partition("__")`: split at the first separator.
    let Some((server, tool)) = rest.split_once("__") else {
        return if rest.is_empty() { raw } else { rest }.to_string();
    };
    if tool.is_empty() {
        return if rest.is_empty() { raw } else { rest }.to_string();
    }
    if is_uuidish(server) {
        tool.to_string()
    } else {
        format!("{server}·{tool}")
    }
}

/// `_UUIDISH`: `\A[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\Z`,
/// case-insensitive. Hand-rolled (ASCII hex only) rather than a `regex`.
fn is_uuidish(s: &str) -> bool {
    const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
    let mut parts = s.split('-');
    for want in GROUPS {
        match parts.next() {
            Some(p) if p.len() == want && p.bytes().all(|b| b.is_ascii_hexdigit()) => {}
            _ => return false,
        }
    }
    parts.next().is_none()
}

/// The call's input as one line, carrying as much of it as `limit` holds:
/// the preferred key's value bare and first, then every remaining key as
/// compact JSON. Clipped — a header clips (ADR 0004 § fold, don't clip) — and
/// [`input_rows`] is the untruncated reading the caller shows in a body.
///
/// A single-key input therefore reads exactly as it always did (`WebFetch
/// https://…`); a multi-key one no longer loses its siblings to the ranking.
pub fn arg_digest(inp: &Value, limit: usize) -> String {
    let Some(map) = inp.as_object().filter(|m| !m.is_empty()) else {
        return String::new();
    };
    let lead = ARG_KEYS.iter().copied().find(|k| {
        map.get(*k)
            .and_then(Value::as_str)
            .is_some_and(|s| !py_strip_is_empty(s))
    });
    let mut parts: Vec<String> = Vec::new();
    if let Some(k) = lead {
        // `lead` was found by a `Some(str)` test, so the unwrap-free chain holds.
        let text = map.get(k).and_then(Value::as_str).unwrap_or_default();
        parts.push(py_split_join(text));
    }
    let rest: serde_json::Map<String, Value> = map
        .iter()
        .filter(|(k, _)| Some(k.as_str()) != lead)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !rest.is_empty() {
        parts.push(py_split_join(&json(&Value::Object(rest))));
    }
    clip(&parts.join("  "), limit)
}

/// The call's input **entire**, as `(path, text)` rows a caller lays out.
///
/// Every leaf of the input gets its dotted/indexed path (`content_updates[0]
/// .new_str`) and its value; a value's own line breaks become their own rows,
/// carrying `None` for the path, so multi-line text reads as text instead of
/// as `\n` escapes. Nothing is clipped and nothing is dropped — the point of
/// the body is that it *is* the request (ADR 0004 § Calls).
///
/// Path-per-leaf rather than pretty JSON: a 5KB markdown value is the thing
/// being read here, and `json.dumps(indent=2)` leaves it a single escaped
/// string. The structure stays recoverable from the paths, so the reshape
/// loses nothing — it is presentation, like the diff row shape.
pub fn input_rows(inp: &Value) -> Vec<(Option<String>, String)> {
    if py_falsy(inp) {
        // a call with no arguments has no body, not a `{}` row
        return Vec::new();
    }
    let mut leaves = Vec::new();
    collect_leaves(inp, "", &mut leaves);
    let mut rows = Vec::new();
    for (path, value) in leaves {
        let mut lines = py_splitlines(&value).into_iter();
        // `value.splitlines() or [""]`
        let first = lines.next().unwrap_or_default();
        rows.push((path, first));
        rows.extend(lines.map(|ln| (None, ln)));
    }
    rows
}

/// `notion-fetch https://app.notion.com/p/…` — the Transcript's whole line.
pub fn one_liner(name: &str, inp: &Value, limit: usize) -> String {
    let shown = display_name(name);
    let arg = arg_digest(inp, limit);
    if arg.is_empty() {
        shown
    } else {
        format!("{shown} {arg}")
    }
}

/// Walk to every scalar, pushing `(path or None, text)`. An *empty* dict or
/// list is itself a leaf (`{}`, `[]`) — a key whose value is empty must still
/// appear, or the body would silently answer a question it was not asked.
fn collect_leaves(value: &Value, path: &str, out: &mut Vec<(Option<String>, String)>) {
    match value {
        Value::Object(m) if !m.is_empty() => {
            for (k, v) in m {
                let sub = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                collect_leaves(v, &sub, out);
            }
        }
        Value::Array(a) if !a.is_empty() => {
            for (i, v) in a.iter().enumerate() {
                collect_leaves(v, &format!("{path}[{i}]"), out);
            }
        }
        _ => {
            let text = match value {
                Value::String(s) => s.clone(),
                other => json(other),
            };
            // Python's `path or None`: an empty path (even a real empty key) is None.
            out.push(((!path.is_empty()).then(|| path.to_string()), text));
        }
    }
}

/// `json.dumps(value, ensure_ascii=False)`: `", "` and `": "` separators, no
/// escaping of non-ASCII. serde_json's own compact writer differs in both, and
/// in float spelling, so this is a hand-written twin (verified against Python in
/// `tests/toolcalls.rs`).
///
/// Known gap: an integer beyond `u64`/`i64` is held by serde_json as `f64`
/// (no `arbitrary_precision`), so it prints as a float where Python prints the
/// exact integer.
pub(crate) fn json(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Value, out: &mut String) {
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
        Value::String(s) => write_json_str(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, v) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_json(v, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, v)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_json_str(k, out);
                out.push_str(": ");
                write_json(v, out);
            }
            out.push('}');
        }
    }
}

/// Python's `ESCAPE` with `ensure_ascii=False`: `"` `\` and C0 controls only
/// (U+007F and everything above pass through raw).
fn write_json_str(s: &str, out: &mut String) {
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
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `float.__repr__` (shortest round-trip digits; positional notation
/// for decimal exponents -4..=15, else `d.ddde±XX` with at least two exponent
/// digits). Rust's `{:e}` supplies the same shortest digits.
fn py_float_repr(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f < 0.0 { "-Infinity" } else { "Infinity" }.into();
    }
    let sign = if f.is_sign_negative() { "-" } else { "" };
    let sci = format!("{:e}", f.abs()); // e.g. "1.5e20", "0e0"
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let n = digits.len() as i32;
    let decpt = exp + 1;
    let body = if !(-3..=16).contains(&decpt) {
        let mut m = digits[..1].to_string();
        if n > 1 {
            m.push('.');
            m.push_str(&digits[1..]);
        }
        format!("{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    } else if decpt <= 0 {
        format!("0.{}{digits}", "0".repeat((-decpt) as usize))
    } else if decpt >= n {
        format!("{digits}{}.0", "0".repeat((decpt - n) as usize))
    } else {
        format!("{}.{}", &digits[..decpt as usize], &digits[decpt as usize..])
    };
    format!("{sign}{body}")
}

/// `s if len(s) <= limit else s[: limit - 1] + "…"` — by code point, never by
/// byte. (`limit == 0` mirrors Python's `s[:-1]`: drop the last character.)
fn clip(s: &str, limit: usize) -> String {
    let len = s.chars().count();
    if len <= limit {
        return s.to_string();
    }
    let keep = if limit == 0 { len - 1 } else { limit - 1 };
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

/// Python's `str.isspace` set, which is Rust's `White_Space` plus the
/// information separators U+001C..U+001F.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `not s.strip()`
fn py_strip_is_empty(s: &str) -> bool {
    s.chars().all(is_py_space)
}

/// `" ".join(s.split())`
fn py_split_join(s: &str) -> String {
    s.split(is_py_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `str.splitlines()`: breaks at `\n \r \r\n \v \f \x1c \x1d \x1e \x85
///  `, terminators dropped, no trailing empty line.
fn py_splitlines(s: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}'
            | '\u{2028}' | '\u{2029}' => lines.push(std::mem::take(&mut cur)),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut cur));
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Python truthiness of a parsed JSON value (`if not inp`).
fn py_falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
    }
}
