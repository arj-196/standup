//! `standup install` / `standup uninstall` (ADR 0003 § the Session Brief).
//! Port of the retired Python build's `install.py`.
//!
//! Turnkey setup for the Session Brief Stop hook: merges a hook entry into the
//! user-level `~/.claude/settings.json` so it fires for every session on the
//! machine, idempotently and without clobbering existing hooks. Claude Code's
//! file watcher picks the change up with no restart.
//!
//! The hook command shims into this package (`standup _brief`); the logic thus
//! stays versioned and testable, and a missing `standup` on PATH just makes
//! the hook a no-op (it can never break a session).
//!
//! Rust shape: `settings.json` is the *user's* durable file, so every function
//! that touches it takes its path (`*_at`), and every function that prints
//! takes the writer (`&mut dyn Write`, a trait object: any sink — stdout, or a
//! `Vec<u8>` in a test). The file is read into a `serde_json::Map`, which with
//! the `preserve_order` feature is an insertion-ordered map (an `IndexMap`
//! inside), so unknown keys survive in the order the user wrote them, as a
//! Python `dict` keeps them. The bytes written are Python's
//! `json.dumps(data, indent=2) + "\n"`, reproduced by a private formatter.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::briefgen;
use crate::llmpass::{self, Pass, Transport};

/// seconds; a doctor-check must not hang an install
pub const PROBE_TIMEOUT: f64 = 60.0;

/// The hook's command: whichever `standup` is first on `PATH`. Identity
/// (`is_ours`) is read off it too, so a hook the Python build installed is
/// recognised as ours (ADR 0008 § the parity bar).
pub const HOOK_COMMAND: &str = "standup _brief";

/// `{"hooks": [{"type": "command", "command": HOOK_COMMAND, "async": true}]}`
pub fn hook_entry() -> Value {
    json!({"hooks": [{"type": "command", "command": HOOK_COMMAND, "async": true}]})
}

/// `~/.claude/settings.json`, from `$HOME` as Python's `expanduser` reads it
/// (a trailing `/` on `$HOME` is dropped).
pub fn settings() -> PathBuf {
    let home = match std::env::var_os("HOME") {
        Some(home) => home.to_string_lossy().into_owned(),
        None => match std::env::home_dir() {
            Some(home) => home.to_string_lossy().into_owned(),
            None => return PathBuf::from("~/.claude/settings.json"),
        },
    };
    PathBuf::from(format!("{}/.claude/settings.json", home.trim_end_matches('/')))
}

// ── the file ───────────────────────────────────────────────────────────────

/// The settings as a JSON object; `{}` if absent, unreadable, malformed, or
/// not an object. (Accepted cost, Python's too: `install` then writes the
/// hook over a malformed file.)
fn load(path: &Path) -> Map<String, Value> {
    if !path.exists() {
        return Map::new();
    }
    let Ok(bytes) = fs::read(path) else {
        return Map::new();
    };
    // `read_text()` decodes strictly (a bad byte is a ValueError → `{}`)
    let Ok(text) = String::from_utf8(bytes) else {
        return Map::new();
    };
    match serde_json::from_str::<Value>(&integer_negative_zero(&text)) {
        Ok(Value::Object(data)) => data,
        _ => Map::new(),
    }
}

/// serde_json reads the integer literal `-0` as the float `-0.0`; Python reads
/// it as the int `0` and writes it back as `0`. Rewrite each bare `-0` token
/// (outside strings, not followed by a fraction or exponent) to `0` first.
fn integer_negative_zero(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("-0") {
        return text.into();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let (mut in_str, mut escaped) = (false, false);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
        } else if c == '-'
            && chars.get(i + 1) == Some(&'0')
            && !matches!(chars.get(i + 2), Some('.' | 'e' | 'E' | '0'..='9'))
        {
            i += 1; // drop the sign; the `0` is pushed next round
            continue;
        }
        out.push(c);
        i += 1;
    }
    out.into()
}

/// `SETTINGS.write_text(json.dumps(data, indent=2) + "\n")`, parents made.
fn save(path: &Path, data: &Map<String, Value>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, dumps_indent2(data) + "\n")
}

/// Python's `json.dumps(data, indent=2)`: `ensure_ascii`, `", "`-free item
/// separators (`","` + newline), `": "` after keys, `{}`/`[]` for empties,
/// Python's float `repr`.
pub fn dumps_indent2(data: &Map<String, Value>) -> String {
    let mut out = String::new();
    dump_object(data, 0, &mut out);
    out
}

fn dump(value: &Value, level: usize, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => out.push_str(&i.to_string()),
            (_, Some(u), _) => out.push_str(&u.to_string()),
            (_, _, Some(f)) => out.push_str(&py_float_repr(f)),
            _ => out.push_str(&n.to_string()),
        },
        Value::String(s) => dump_str(s, out),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(level + 1, out);
                dump(item, level + 1, out);
            }
            newline(level, out);
            out.push(']');
        }
        Value::Object(map) => dump_object(map, level, out),
    }
}

fn dump_object(map: &Map<String, Value>, level: usize, out: &mut String) {
    if map.is_empty() {
        out.push_str("{}");
        return;
    }
    out.push('{');
    for (i, (k, v)) in map.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        newline(level + 1, out);
        dump_str(k, out);
        out.push_str(": ");
        dump(v, level + 1, out);
    }
    newline(level, out);
    out.push('}');
}

fn newline(level: usize, out: &mut String) {
    out.push('\n');
    out.push_str(&"  ".repeat(level));
}

/// `ensure_ascii=True` escaping: anything outside `' '..='~'` is escaped,
/// above the BMP as a UTF-16 surrogate pair, hex lowercase.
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
            ' '..='~' => out.push(c),
            c => {
                let mut units = [0u16; 2];
                for u in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
        }
    }
    out.push('"');
}

fn py_float_repr(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    crate::artifacts::py_float_repr(f)
}

// ── the shape checks (Python's AttributeError / TypeError, as text) ────────

/// What Python would die with on a settings file of an unexpected shape: the
/// exception's last traceback line. Returned as `InvalidData` so a caller
/// exits non-zero as Python's uncaught exception does.
fn crash(line: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, line)
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `entry.get("hooks", [])` iterated: a list's items, a str's chars or a
/// dict's keys (never dicts, so never ours); anything else is not iterable.
fn is_ours(entry: &Map<String, Value>) -> io::Result<bool> {
    match entry.get("hooks") {
        None => Ok(false),
        Some(Value::Array(hooks)) => Ok(hooks.iter().any(|h| {
            matches!(h, Value::Object(h) if h.get("command") == Some(&Value::String(HOOK_COMMAND.into())))
        })),
        Some(Value::String(_)) | Some(Value::Object(_)) => Ok(false),
        Some(other) => Err(crash(format!("TypeError: '{}' object is not iterable", type_name(other)))),
    }
}

// ── the doctor ─────────────────────────────────────────────────────────────

/// Return `None` if a real Session Brief pass works, else a human warning
/// (Python's `_doctor`).
///
/// The probe goes through the one seam Brief generation uses, on the Brief's
/// own model (ADR 0003 § the LLM-pass seam) — same binary, same flags, same
/// `--output-format json` the Overhead figure is read from — so a pass that
/// works here is a pass the hook can make. A missing binary is answered
/// without paying for anything.
pub fn doctor(transport: Option<&dyn Transport>) -> Option<String> {
    doctor_with(&which, transport)
}

/// [`doctor`] with `shutil.which` injected (a test's stand-in for PATH).
pub fn doctor_with(
    which: &dyn Fn(&str) -> Option<PathBuf>,
    transport: Option<&dyn Transport>,
) -> Option<String> {
    if which("claude").is_none() {
        return Some(
            "`claude` is not on PATH — the hook can't generate Briefs until Claude Code is installed."
                .into(),
        );
    }
    let probe = Pass {
        timeout: PROBE_TIMEOUT,
        ..Pass::new("doctor", briefgen::MODEL, "reply with exactly: OK")
    };
    match llmpass::run(&probe, transport) {
        Ok(_) => None,
        Err(e) => Some(format!(
            "a headless `claude -p` pass failed ({e}); Briefs won't generate. Try running it once interactively to sign in."
        )),
    }
}

/// `shutil.which(name)` on POSIX: the first `$PATH` entry holding an
/// executable, non-directory `name` (`os.defpath` when `PATH` is unset; an
/// empty `PATH` finds nothing; an empty entry is the current directory).
pub fn which(name: &str) -> Option<PathBuf> {
    let path = match std::env::var_os("PATH") {
        Some(p) => p.to_string_lossy().into_owned(),
        None => "/bin:/usr/bin".into(),
    };
    if path.is_empty() {
        return None;
    }
    path.split(':').find_map(|dir| {
        let candidate = if dir.is_empty() { PathBuf::from(name) } else { Path::new(dir).join(name) };
        executable(&candidate).then_some(candidate)
    })
}

#[cfg(unix)]
fn executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).map(|m| !m.is_dir() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

#[cfg(not(unix))]
fn executable(p: &Path) -> bool {
    fs::metadata(p).map(|m| !m.is_dir()).unwrap_or(false)
}

// ── the two commands ───────────────────────────────────────────────────────

/// `standup install`, on the real `~/.claude/settings.json`, printing to
/// stdout and probing the real `claude`.
pub fn install() -> io::Result<i32> {
    install_at(&settings(), &mut io::stdout(), &which, None)
}

/// `standup install` against an explicit settings file, writer, `which` and
/// transport. Idempotent: an entry already carrying [`HOOK_COMMAND`] is left
/// alone and the file is not rewritten.
pub fn install_at(
    settings: &Path,
    out: &mut dyn Write,
    which: &dyn Fn(&str) -> Option<PathBuf>,
    transport: Option<&dyn Transport>,
) -> io::Result<i32> {
    let mut data = load(settings);
    // `data.setdefault("hooks", {}).setdefault("Stop", [])`
    let hooks = data.entry("hooks").or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(hooks) = hooks else {
        return Err(crash(format!(
            "AttributeError: '{}' object has no attribute 'setdefault'",
            type_name(hooks)
        )));
    };
    let stop = hooks.entry("Stop").or_insert_with(|| Value::Array(Vec::new()));
    let already = match stop {
        Value::Array(entries) => {
            let mut found = false;
            for e in entries.iter() {
                if let Value::Object(e) = e {
                    if is_ours(e)? {
                        found = true;
                        break; // `any` short-circuits: later entries go unread
                    }
                }
            }
            found
        }
        // a str's chars and a dict's keys are never dicts: nothing is ours,
        // and the `append` below is what fails
        Value::String(_) | Value::Object(_) => false,
        other => return Err(crash(format!("TypeError: '{}' object is not iterable", type_name(other)))),
    };
    if already {
        writeln!(out, "standup: Session Brief hook already installed in {}", settings.display())?;
    } else {
        let Value::Array(entries) = stop else {
            return Err(crash(format!(
                "AttributeError: '{}' object has no attribute 'append'",
                type_name(stop)
            )));
        };
        entries.push(hook_entry());
        save(settings, &data)?;
        writeln!(out, "standup: installed the Session Brief Stop hook in {}", settings.display())?;
        writeln!(out, "  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/")?;
    }

    if let Some(warning) = doctor_with(which, transport) {
        writeln!(out, "\n  ⚠ {warning}")?;
        return Ok(0);
    }
    writeln!(out, "  ✓ headless `claude -p` authenticated — Briefs will generate.")?;
    Ok(0)
}

/// `standup uninstall`, on the real `~/.claude/settings.json`.
pub fn uninstall() -> io::Result<i32> {
    uninstall_at(&settings(), &mut io::stdout())
}

/// `standup uninstall` against an explicit settings file: removes only our
/// entries; every other Stop hook, and every other key, stays where it was.
pub fn uninstall_at(settings: &Path, out: &mut dyn Write) -> io::Result<i32> {
    let mut data = load(settings);
    // `data.get("hooks", {}).get("Stop")`
    let stop = match data.get("hooks") {
        None => None,
        Some(Value::Object(hooks)) => hooks.get("Stop"),
        Some(other) => {
            return Err(crash(format!(
                "AttributeError: '{}' object has no attribute 'get'",
                type_name(other)
            )))
        }
    };
    let Some(Value::Array(stop)) = stop else {
        writeln!(out, "standup: no Session Brief hook found.")?;
        return Ok(0);
    };
    let mut kept = Vec::new();
    for e in stop {
        let ours = match e {
            Value::Object(e) => is_ours(e)?,
            _ => false,
        };
        if !ours {
            kept.push(e.clone());
        }
    }
    if kept.len() == stop.len() {
        writeln!(out, "standup: no Session Brief hook found.")?;
        return Ok(0);
    }
    if let Some(Value::Object(hooks)) = data.get_mut("hooks") {
        hooks.insert("Stop".into(), Value::Array(kept));
    }
    save(settings, &data)?;
    writeln!(out, "standup: removed the Session Brief Stop hook from {}", settings.display())?;
    writeln!(out, "  (existing Briefs in ~/.standup/briefs/ are left in place)")?;
    Ok(0)
}
