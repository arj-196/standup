//! The Artifact store (ADR 0003 § the Artifact store); port of
//! the retired Python build's `artifacts.py`.
//!
//! A **Session Brief** and an **Audit** are the same object on disk: an
//! LLM-authored claim about one Session, produced out of band, kept in the
//! durable `~/.standup` root as markdown behind a small frontmatter block,
//! written atomically, *staled* rather than refreshed, and pruned when its
//! session log dies. That shape lives here once. `brief` and `audit` are its
//! two adapters and own only what differs — which frontmatter fields their
//! kind carries, and how it renders.
//!
//! Nothing in this module runs a model or knows what a Brief means; the read
//! side is pure filesystem work, which is what keeps the render path
//! deterministic (ADR 0003 § the shared model).
//!
//! The on-disk bytes are shared with the Python build and must stay identical
//! (ADR 0008 § the parity bar): frontmatter values are rendered exactly as
//! Python's `str()`, `datetime.isoformat()` and
//! `json.dumps(value, separators=(",", ":"))` (ASCII-escaped) render them.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, TimeDelta, Utc};
use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::clock::{self, Timestamp};

/// One number, two jobs (ADR 0003 § the Artifact store): the generator refuses
/// to rewrite an artifact younger than this, so an artifact may lag its
/// session by at most this much — which is exactly the point past which a
/// reader must hedge. Held together by identity here, not by a comment in two
/// modules.
pub const TOLERANCE: TimeDelta = TimeDelta::minutes(5);

/// The durable root, `~/.standup`, resolved from `$HOME` at *call* time
/// (Python's `ROOT`, from `os.path.expanduser`). A [`Store`] built with
/// [`Store::new`] reads it on every call; tests pass their own root instead
/// ([`Store::with_root`], [`Store::rooted_at`]).
pub fn default_root() -> PathBuf {
    // expanduser: $HOME if set (even empty), else the password database.
    let home = match std::env::var_os("HOME") {
        Some(home) => home.to_string_lossy().into_owned(),
        None => match std::env::home_dir() {
            Some(home) => home.to_string_lossy().into_owned(),
            None => return PathBuf::from("~/.standup"),
        },
    };
    PathBuf::from(format!("{}/.standup", home.trim_end_matches('/')))
}

/// What staleness stamping needs of an artifact: when it was generated, and
/// somewhere to record that its Session has moved on. A trait where Python
/// has a `Protocol`; the Brief and Audit models implement it in wave B.
pub trait Claim {
    fn generated(&self) -> Option<Timestamp>;
    fn stale(&self) -> bool;
    fn set_stale(&mut self, stale: bool);
}

// ── frontmatter ────────────────────────────────────────────────────────────

/// A parsed `--- ... ---` block: `key: value` lines, read by type.
///
/// No YAML dependency — a handful of scalar keys buys nothing from one. Every
/// accessor answers `None`/`0`/`[]` rather than failing: an artifact is
/// hand-editable, and a reader that crashes on a typo is worse than one that
/// shows less.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Frontmatter {
    // IndexMap: Python's dict keeps insertion order, and so must this.
    fields: IndexMap<String, String>,
}

impl Frontmatter {
    pub fn new(fields: IndexMap<String, String>) -> Self {
        Frontmatter { fields }
    }

    /// The stripped value, `None` if absent or blank.
    pub fn text(&self, key: &str) -> Option<String> {
        let raw = py_strip(self.fields.get(key).map(String::as_str).unwrap_or(""));
        (!raw.is_empty()).then(|| raw.to_string())
    }

    /// `datetime.fromisoformat` of the value, `None` if absent or unparseable
    /// (see [`clock::fromisoformat`] for the one shape Rust cannot hold).
    pub fn timestamp(&self, key: &str) -> Option<Timestamp> {
        clock::fromisoformat(&self.text(key)?)
    }

    /// `int(value)`, 0 if absent or not an integer.
    pub fn count(&self, key: &str) -> i64 {
        self.count_or(key, 0)
    }

    /// `int(value)`, `default` if absent or not an integer. Python's `int()`
    /// grammar: optional sign, ASCII digits, single `_` between digits.
    /// Unlike Python: non-ASCII digits and values beyond `i64` give `default`.
    pub fn count_or(&self, key: &str, default: i64) -> i64 {
        self.text(key).and_then(|raw| py_int(&raw)).unwrap_or(default)
    }

    /// The value as a JSON object, `None` if absent, invalid, or not an object.
    pub fn mapping(&self, key: &str) -> Option<Map<String, Value>> {
        match self.json(key)? {
            Value::Object(map) => Some(map),
            _ => None,
        }
    }

    /// The objects of a JSON list value; non-objects dropped, `[]` otherwise.
    pub fn records(&self, key: &str) -> Vec<Map<String, Value>> {
        match self.json(key) {
            Some(Value::Array(items)) => items
                .into_iter()
                .filter_map(|v| match v {
                    Value::Object(map) => Some(map),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// `json.loads`. serde_json is stricter at the edges: it rejects `NaN`,
    /// `Infinity`, lone surrogate escapes, and nesting past 128, all of which
    /// Python accepts — those read as absent here.
    fn json(&self, key: &str) -> Option<Value> {
        serde_json::from_str(&self.text(key)?).ok()
    }
}

/// One artifact as read: its frontmatter and its markdown body.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub frontmatter: Frontmatter,
    /// The markdown beneath the block, stripped of its separator.
    pub body: String,
}

/// Split a leading `--- ... ---` block off the body.
///
/// Anything the parser does not understand is ignored rather than fatal, and
/// a file with no frontmatter at all is all body.
pub(crate) fn split(text: &str) -> Document {
    let all_body = || Document { frontmatter: Frontmatter::default(), body: py_strip(text).to_string() };
    if !text.starts_with("---") {
        return all_body();
    }
    let lines = py_splitlines(text);
    let Some(end) = (1..lines.len()).find(|&i| py_strip(lines[i]) == "---") else {
        return all_body();
    };
    let mut fields = IndexMap::new();
    for line in &lines[1..end] {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let (key, mut val) = (py_strip(key), py_strip(val));
        // Quotes are stripped by code point, as Python slices.
        let mut chars = val.chars();
        if let (Some(first), Some(last)) = (chars.next(), chars.next_back()) {
            if first == last && (first == '"' || first == '\'') {
                val = &val[first.len_utf8()..val.len() - last.len_utf8()];
            }
        }
        if !key.is_empty() {
            fields.insert(key.to_string(), val.to_string());
        }
    }
    Document {
        frontmatter: Frontmatter::new(fields),
        body: py_strip(&lines[end + 1..].join("\n")).to_string(),
    }
}

/// A frontmatter value to write — the Python types `_render` distinguishes.
/// An enum-with-data stands in for Python's `object`.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldValue {
    /// Python `None`: the key is omitted.
    Null,
    Text(String),
    Int(i64),
    /// Written as Python's `repr(float)` (`0.1`, `1e+16`, `1e-05`).
    Float(f64),
    /// Written as `True` / `False`, as Python's `str(bool)`.
    Bool(bool),
    Timestamp(Timestamp),
    /// Written as one line of compact, ASCII-escaped JSON.
    Object(Map<String, Value>),
    /// Written as one line of compact, ASCII-escaped JSON.
    List(Vec<Value>),
}

impl From<&str> for FieldValue {
    fn from(v: &str) -> Self {
        FieldValue::Text(v.to_string())
    }
}
impl From<String> for FieldValue {
    fn from(v: String) -> Self {
        FieldValue::Text(v)
    }
}
impl From<i64> for FieldValue {
    fn from(v: i64) -> Self {
        FieldValue::Int(v)
    }
}
impl From<f64> for FieldValue {
    fn from(v: f64) -> Self {
        FieldValue::Float(v)
    }
}
impl From<bool> for FieldValue {
    fn from(v: bool) -> Self {
        FieldValue::Bool(v)
    }
}
impl From<Timestamp> for FieldValue {
    fn from(v: Timestamp) -> Self {
        FieldValue::Timestamp(v)
    }
}
impl From<Map<String, Value>> for FieldValue {
    fn from(v: Map<String, Value>) -> Self {
        FieldValue::Object(v)
    }
}
impl From<Vec<Value>> for FieldValue {
    fn from(v: Vec<Value>) -> Self {
        FieldValue::List(v)
    }
}
impl<T: Into<FieldValue>> From<Option<T>> for FieldValue {
    fn from(v: Option<T>) -> Self {
        v.map_or(FieldValue::Null, Into::into)
    }
}

/// The write side of the frontmatter contract, inverse of [`split`].
///
/// `Null` values are omitted — an absent key and an empty one read the same,
/// and omitting keeps hand-inspection honest. Timestamps go out ISO, objects
/// and lists as one line of compact JSON (a frontmatter value is one line).
pub(crate) fn render<K: AsRef<str>>(fields: impl IntoIterator<Item = (K, FieldValue)>) -> String {
    let mut out = vec!["---".to_string()];
    for (key, value) in fields {
        let rendered = match value {
            FieldValue::Null => continue,
            FieldValue::Text(s) => s,
            FieldValue::Int(i) => i.to_string(),
            FieldValue::Float(f) => py_float_repr(f),
            FieldValue::Bool(b) => (if b { "True" } else { "False" }).to_string(),
            FieldValue::Timestamp(t) => t.isoformat(),
            FieldValue::Object(map) => py_json_dumps(&Value::Object(map)),
            FieldValue::List(items) => py_json_dumps(&Value::Array(items)),
        };
        out.push(format!("{}: {rendered}", key.as_ref()));
    }
    out.push("---".to_string());
    out.join("\n")
}

// ── the store ──────────────────────────────────────────────────────────────

/// One kind of Artifact, on disk: `~/.standup/<dirname>/<sessionId><suffix>`.
///
/// Keyed by the Session it describes, which is what makes orphan pruning and
/// staleness answerable without an index. `const`-constructible, so a kind
/// can declare `pub const STORE: Store = Store::new("briefs", ".brief.md");`
/// as Python's adapters do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    /// `None`: [`default_root()`], read at call time, as Python reads `ROOT`.
    root: Option<PathBuf>,
    pub dirname: &'static str,
    pub suffix: &'static str,
}

impl Store {
    /// A store under the default durable root (`$HOME/.standup`).
    pub const fn new(dirname: &'static str, suffix: &'static str) -> Self {
        Store { root: None, dirname, suffix }
    }

    /// A store under an explicit root — the Rust form of a test rebinding
    /// Python's `artifacts.ROOT`.
    pub fn with_root(root: impl Into<PathBuf>, dirname: &'static str, suffix: &'static str) -> Self {
        Store { root: Some(root.into()), dirname, suffix }
    }

    /// The same kind of store, re-rooted (e.g. a kind's `STORE` in a test).
    pub fn rooted_at(&self, root: impl Into<PathBuf>) -> Self {
        Store::with_root(root, self.dirname, self.suffix)
    }

    pub fn root(&self) -> PathBuf {
        self.root.clone().unwrap_or_else(default_root)
    }

    pub fn dir(&self) -> PathBuf {
        self.root().join(self.dirname)
    }

    pub fn path_for(&self, session_id: &str) -> PathBuf {
        self.dir().join(format!("{session_id}{}", self.suffix))
    }

    /// Path a generator may take exclusively while it works, beside the
    /// artifact it is about to write.
    ///
    /// The directory is made here, not at write time: the lock is the *first*
    /// thing a generation touches, so on a machine that has produced no
    /// artifact yet an absent directory would fail every run before any write
    /// could create it. Best-effort — a mkdir that fails leaves the caller's
    /// `O_EXCL` open to report the problem.
    pub fn lock_for(&self, session_id: &str) -> PathBuf {
        let _ = fs::create_dir_all(self.dir());
        let path = self.path_for(session_id);
        with_name_suffix(&path, ".lock")
    }

    /// The artifact as frontmatter + body, or `None` if absent/unreadable.
    /// A missing artifact is never an error (ADR 0003 § the shared model).
    ///
    /// Read as Python's `read_text(errors="replace")` does: invalid UTF-8
    /// becomes U+FFFD, and universal newlines turn `\r\n` and `\r` into `\n`.
    pub fn read(&self, session_id: &str) -> Option<Document> {
        let bytes = fs::read(self.path_for(session_id)).ok()?;
        let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n");
        Some(split(&text))
    }

    /// Write atomically: a reader racing a generator sees the old artifact or
    /// the new one, never half a frontmatter block. The scratch file is
    /// per-process (`<name>.<pid>.tmp`), so two generators racing cannot
    /// interleave into one. Like Python, a failed write leaves the scratch
    /// file behind.
    pub fn write<K: AsRef<str>>(
        &self,
        session_id: &str,
        fields: impl IntoIterator<Item = (K, FieldValue)>,
        body: &str,
    ) -> io::Result<PathBuf> {
        let path = self.path_for(session_id);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = with_name_suffix(&path, &format!(".{}.tmp", std::process::id()));
        fs::write(&tmp, format!("{}\n\n{}\n", render(fields), py_strip(body)))?;
        fs::rename(&tmp, &path)?;
        Ok(path)
    }

    /// The generation debounce: an artifact this young is current enough that
    /// regenerating would buy nothing a reader could see
    /// (ADR 0003 § the Artifact store).
    ///
    /// Reads the artifact's *mtime* against wall-clock now — deliberately not
    /// the `generated` field against the log, which is the reader's question:
    /// the debounce must answer before the file is parsed, and its job is only
    /// to rate-limit the generator. The two meet at the one tolerance, so an
    /// artifact the generator declines to rewrite is never one a reader hedges.
    pub fn written_within_tolerance(&self, session_id: &str) -> bool {
        let Some(written) = mtime(&self.path_for(session_id)) else {
            return false;
        };
        clock::now() - written < TOLERANCE
    }

    /// Delete artifacts whose Session log is gone — an orphan goes the way of
    /// a cache row (ADR 0003 § the shared model). Best-effort, never fails: a
    /// failed unlink costs disk, not correctness.
    ///
    /// Python globs `*<suffix>`: dotfiles included, case-sensitive, and a lock
    /// or scratch file (`….lock`, `….tmp`) never matches.
    pub fn prune_orphans<S: AsRef<str>>(&self, live_ids: impl IntoIterator<Item = S>) {
        let live: std::collections::HashSet<String> =
            live_ids.into_iter().map(|s| s.as_ref().to_string()).collect();
        let Ok(entries) = fs::read_dir(self.dir()) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(self.suffix) else {
                continue;
            };
            if !live.contains(stem) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// `path.with_name(path.name + suffix)`.
fn with_name_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

// ── staleness ──────────────────────────────────────────────────────────────

/// Did the Session advance past the claim?
///
/// The clock is chosen *here*, not by the caller: the session log's mtime, on
/// every surface (ADR 0003 § the shared model). "Did the file grow after the
/// artifact was written?" is the literal question staleness asks, and a
/// view-local clock always answers a narrower one — which is how the same
/// Brief would come to render `(stale)` in one view and unhedged in another.
///
/// Exactly at [`TOLERANCE`] is not yet stale: the generator is allowed to lag
/// by that much, so hedging there would hedge every artifact it wrote on time.
///
/// A naive `generated` is read as UTC (Python's `_utc`). Every writer stamps
/// UTC, so a naive one came from a hand edit that dropped the offset; assuming
/// UTC keeps the comparison answerable, where refusing it would leave a
/// hand-edited artifact permanently unhedged.
pub fn log_advanced_past(generated: Option<Timestamp>, log_path: Option<&Path>) -> bool {
    let (Some(generated), Some(log_path)) = (generated, log_path) else {
        return false;
    };
    // Python's Path("") is ".", so an empty path stats the working directory.
    let log_path = if log_path.as_os_str().is_empty() { Path::new(".") } else { log_path };
    let Some(mtime) = mtime(log_path) else {
        return false; // no log to compare against: nothing says the claim moved
    };
    mtime > generated.to_utc() + TOLERANCE
}

/// Hedge an artifact whose Session continued past it. Never *un*-stales:
/// staleness is one-way, since nothing regenerates at render time.
pub fn stamp_staleness<C: Claim + ?Sized>(artifact: Option<&mut C>, log_path: Option<&Path>) {
    if let Some(artifact) = artifact {
        if log_advanced_past(artifact.generated(), log_path) {
            artifact.set_stale(true);
        }
    }
}

/// A file's mtime as Python sees it: `datetime.fromtimestamp(st_mtime,
/// tz=timezone.utc)`, where `st_mtime` is the float `sec + nsec * 1e-9` and
/// the fraction is rounded half-even to microseconds. Mirrored so a
/// boundary comparison lands on the same side in both builds.
fn mtime(path: &Path) -> Option<DateTime<Utc>> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let nanos: i128 = match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    let (sec, nsec) = (nanos.div_euclid(1_000_000_000), nanos.rem_euclid(1_000_000_000));
    py_fromtimestamp(sec as f64 + nsec as f64 * 1e-9)
}

/// `_PyTime_DoubleToDenominator(…, 1e6, ROUND_HALF_EVEN)`, then a UTC datetime.
fn py_fromtimestamp(t: f64) -> Option<DateTime<Utc>> {
    let mut intpart = t.trunc();
    let mut floatpart = (t - intpart) * 1e6;
    let mut rounded = floatpart.round();
    if (floatpart - rounded).abs() == 0.5 {
        rounded = 2.0 * (floatpart / 2.0).round();
    }
    floatpart = rounded;
    if floatpart >= 1e6 {
        floatpart -= 1e6;
        intpart += 1.0;
    } else if floatpart < 0.0 {
        floatpart += 1e6;
        intpart -= 1.0;
    }
    DateTime::from_timestamp(intpart as i64, (floatpart as u32) * 1000)
}

// ── Python text and JSON, byte for byte ────────────────────────────────────

/// Python `str.strip()`: Unicode White_Space plus U+001C..U+001F.
fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}

/// Python `str.splitlines()`: every Unicode line boundary, `\r\n` as one, no
/// trailing empty line.
fn py_splitlines(s: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let boundary = matches!(
            c,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !boundary {
            continue;
        }
        lines.push(&s[start..i]);
        let mut next = i + c.len_utf8();
        if c == '\r' {
            if let Some(&(j, '\n')) = chars.peek() {
                chars.next();
                next = j + 1;
            }
        }
        start = next;
    }
    if start < s.len() {
        lines.push(&s[start..]);
    }
    lines
}

/// Python `int(text)` for ASCII input: sign, digits, `_` only between digits.
fn py_int(text: &str) -> Option<i64> {
    let text = py_strip(text);
    let (negative, digits) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return None;
    }
    let mut value: i64 = 0;
    for c in digits.chars().filter(|&c| c != '_') {
        let d = i64::from(c.to_digit(10).filter(|_| c.is_ascii())?);
        value = value.checked_mul(10)?.checked_add(if negative { -d } else { d })?;
    }
    Some(value)
}

/// Python `repr(float)`: the shortest round-tripping digits, positional when
/// the decimal exponent is in `-4..16`, else `d.ddde±XX`; always a `.0` on
/// an integral positional value.
pub(crate) fn py_float_repr(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    // Rust's `{:e}` has the shortest round-trip *length*, as Python's repr,
    // but where two strings of that length round-trip it may not pick the one
    // nearest `x`, which Python does. The correctly rounded string of that
    // length is the nearest; use it whenever it round-trips.
    let shortest = format!("{x:e}");
    let n = shortest.split_once('e').map_or(0, |(m, _)| m.chars().filter(char::is_ascii_digit).count());
    let nearest = format!("{:.*e}", n.saturating_sub(1), x);
    let sci = if nearest.parse::<f64>() == Ok(x) { nearest } else { shortest };
    let (mantissa, exp) = sci.split_once('e').expect("LowerExp always has an exponent");
    let exp: i32 = exp.parse().expect("LowerExp exponent is an integer");
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", mantissa),
    };
    let digits: String = mantissa.chars().filter(|&c| c != '.').collect();
    let decpt = exp + 1; // value = 0.DIGITS × 10^decpt
    let n = digits.len() as i32;
    let body = if decpt <= -4 || decpt > 16 {
        let (first, rest) = digits.split_at(1);
        let frac = if rest.is_empty() { String::new() } else { format!(".{rest}") };
        let e = decpt - 1;
        format!("{first}{frac}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
    } else if decpt <= 0 {
        format!("0.{}{digits}", "0".repeat((-decpt) as usize))
    } else if decpt >= n {
        format!("{digits}{}.0", "0".repeat((decpt - n) as usize))
    } else {
        let (int, frac) = digits.split_at(decpt as usize);
        format!("{int}.{frac}")
    };
    format!("{sign}{body}")
}

/// Python `json.dumps(value, separators=(",", ":"))` with its defaults
/// (`ensure_ascii=True`, no key sorting): `serde_json`'s compact writer
/// differs in non-ASCII escaping (`é`, surrogate pairs, `\u007f`) and
/// float formatting (`1e-05`, `1e+16`), so this writes the bytes itself.
pub(crate) fn py_json_dumps(value: &Value) -> String {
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
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_str(k, out);
                out.push(':');
                write_json(v, out);
            }
            out.push('}');
        }
    }
}

/// `py_encode_basestring_ascii`: everything outside `' '..='~'` is escaped.
fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_repr_matches_python() {
        // each right-hand side is Python's repr()
        for (x, want) in [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (0.1, "0.1"),
            (2.5, "2.5"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (1e-5, "1e-05"),
            (1e-4, "0.0001"),
            (2.5e-7, "2.5e-07"),
            (123456789.123, "123456789.123"),
            (1e22, "1e+22"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (12345678901234567.0, "1.2345678901234568e+16"),
            (f64::INFINITY, "inf"),
            (f64::NAN, "nan"),
        ] {
            assert_eq!(py_float_repr(x), want, "{x}");
        }
        // two 17-digit strings round-trip; Python picks the nearest (a 20k
        // random-float differential against CPython found these)
        for (bits, want) in [
            (4835665207820840585u64, "1951601819917218.2"),
            (4809693563002191312, "34595157129853.812"),
            (14040912732848150728, "-120254593151331.12"),
        ] {
            assert_eq!(py_float_repr(f64::from_bits(bits)), want);
        }
    }

    #[test]
    fn splitlines_matches_python() {
        assert_eq!(py_splitlines("a\nb\r\nc\rd\x0be\u{2028}f\n"), ["a", "b", "c", "d", "e", "f"]);
        assert_eq!(py_splitlines("\n"), [""]);
        assert!(py_splitlines("").is_empty());
    }

    #[test]
    fn int_matches_python() {
        for (raw, want) in [("12", Some(12)), ("0012", Some(12)), ("-7", Some(-7)), ("+3", Some(3)),
            ("1_000", Some(1000)), ("1__0", None), ("_1", None), ("1_", None), ("1.5", None),
            ("", None), ("-", None)] {
            assert_eq!(py_int(raw), want, "{raw:?}");
        }
    }
}
