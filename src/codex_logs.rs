//! Read Codex's rollout JSONL — the one module that knows its schema
//! (ADR 0001 § two dialects, one reading). Port of the retired Python build's `codex_logs.py`.
//!
//! Codex writes one file per thread, `~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-
//! <id>.jsonl` (`archived_sessions/` once archived), every line
//! `{timestamp, ordinal, type, payload}`. What Standup reads out of it, and the
//! line it lives on:
//!
//! | reading | line |
//! | --- | --- |
//! | cwd, branch, the thread's kind | `session_meta` (`payload.cwd`, `payload.git.branch`, `payload.thread_source`) |
//! | the model | `turn_context.payload.model`, restated per turn — a usage line never names it |
//! | a prompt | `response_item` / `message` / `role: user`, its `input_text` items minus the injected ones |
//! | an assistant's prose, its thinking | `response_item` / `message` / `role: assistant`; `reasoning.summary` (the content itself is encrypted) |
//! | a tool call | `response_item` / `function_call` (`name`, `namespace`, JSON `arguments`), `custom_tool_call` (`exec`, `apply_patch`: a string `input`), `web_search_call` |
//! | its result | `function_call_output` / `custom_tool_call_output`, joined on `call_id` |
//! | per-turn usage | `event_msg` / `token_count`, `info.last_token_usage` |
//! | an interrupt | `event_msg` / `turn_aborted` |
//! | a turn's edges | `event_msg` / `task_started`, `task_complete` |
//!
//! Three schema facts a consumer would otherwise have to know, hidden here:
//!
//! - **`apply_patch` paths are cwd-relative** by the format's own definition, so
//!   the reader joins them to the cwd the log states — reading the format, not
//!   guessing a path. Each `@@` section is one `EditBlock`; the hunks of one call
//!   share its `tool_id`, exactly as a MultiEdit's do.
//! - **`input_tokens` includes the cached share.** OpenAI counts cached input
//!   inside `input_tokens`; the typed reading's `input_tokens` is the *uncached*
//!   input (ADR 0002 § Codex usage), so the reader subtracts.
//! - **not every rollout is a Session.** Codex runs its own threads beside yours —
//!   `thread_source` `subagent` and `guardian_review` are the auto-reviewer
//!   reading your session — and those get no `cwd` here, which is how a log with
//!   nothing to say leaves the Scan Universe (`logs::scan_sessions` drops a
//!   cwd-less Session). Their usage is Codex's own overhead, not your work, and is
//!   counted nowhere (an accepted cost, ADR 0002 § Codex usage).
//!
//! A resumed thread writes a *new* rollout named `rollout-<ts>-<thread-id>_<fork
//! -id>.jsonl`, with the parent thread's id inside. Each file is one Session, and
//! the Session id is the *last* id in the file name — the one that is unique to
//! the file — so `standup session <handle>` names one log, never two.
//!
//! **Python's dynamic values.** A rollout field Python would accept with any
//! truthy JSON type (a `cwd`, a `model`, a tool `name`) is read here only when
//! it is a string; a value Python would crash on (a non-dict `payload`, a
//! non-string `text`) is read as absent. No real rollout writes either.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde_json::{Map, Value};

use crate::cache::{self, DerivedCache, Stamp};
use crate::logs::{
    self, DialectModule, EditBlock, JsonObject, LineReader, ParsedLog, Part, Prompt, ToolCall, ToolResult, TurnUsage,
    ACTING, SETTLED, THINKING,
};
use crate::models::Session;

/// the tool whose call is a file event; everything else is a Call
pub const EDIT_TOOLS: &[&str] = &["apply_patch"];
/// the tools whose argument is a shell command — rendered `$ …` (ADR 0004
/// § Calls). `exec_command` is the current one; `shell` is the older function
/// whose `command` is an argv list.
pub const SHELL_TOOLS: &[&str] = &["exec_command", "shell", "local_shell", "container.exec"];

/// Activity State verbs (ADR 0004 § the Activity State): the pending tool call
/// read as one word. An unmapped tool falls to ACTING (see [`act_verb`]).
/// Python's dict, as ordered pairs.
pub const ACT_VERBS: &[(&str, &str)] = &[
    ("exec_command", "running"),
    ("shell", "running"),
    ("local_shell", "running"),
    ("write_stdin", "running"),
    ("apply_patch", "writing"),
    ("web_search", "reading"),
    ("view_image", "reading"),
    ("tool_search", "reading"),
];

/// `ACT_VERBS.get(name, ACTING)`.
pub fn act_verb(name: &str) -> &'static str {
    ACT_VERBS.iter().find(|(tool, _)| *tool == name).map_or(ACTING, |(_, verb)| verb)
}

/// thread kinds that are Codex's own work, not a conversation the user had
const INTERNAL_THREADS: &[&str] = &["subagent", "guardian_review"];

/// Python `re`'s `\s` (`str.isspace`): Unicode White_Space plus the four
/// information separators U+001C..U+001F, which the regex crate's `\s` lacks.
const PY_SPACE: &str = r"[\s\x1C-\x1F]";

static ROLLOUT_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\Arollout-\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-(.+)\z").unwrap());
/// A user item Codex spliced in rather than one you typed: a tag-wrapped block
/// (`<environment_context>`, `<recommended_plugins>`, `<INSTRUCTIONS>`,
/// `<skill>`, `<image …>`, `<turn_aborted>` …), a closing tag written as its own
/// item (`</image>`), or one of the plain-text headers it uses for the same job
/// — the files-mentioned block behind an attachment, the Chrome extension's tab
/// context, the plugin list. (Python's `\w` is `str.isalnum` or `_`, spelled
/// `[\p{L}\p{N}_]` here: the regex crate's `\w` also takes combining marks.)
static TAG_WRAPPED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\A</?[A-Za-z_][\p{{L}}\p{{N}}_-]*({PY_SPACE}[^>]*)?>")).unwrap());
const INJECTED_HEADS: &[&str] =
    &["# AGENTS.md instructions", "# Files mentioned by the user", "# Chrome tabs:", "Here is a list of plugins"];
/// the exit status a shell result states, in the spellings the tools use
static EXIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)(?:Process exited with code|Exit code:?|exit code){PY_SPACE}*(\d+)")).unwrap()
});
static EXIT_JSON_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r#""exit_code":{PY_SPACE}*(\d+)"#)).unwrap());

/// An empty JSON object, for Python's `obj.get("payload") or {}`.
static EMPTY: LazyLock<JsonObject> = LazyLock::new(Map::new);

// ── Python string and path twins (private) ──────────────────────────────────

/// `str.isspace` for one character.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn py_strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

fn py_lstrip(s: &str) -> &str {
    s.trim_start_matches(is_py_space)
}

/// `str.splitlines()`: every Unicode line boundary Python honours, `\r\n` as
/// one, no empty line after a final terminator.
fn py_splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let is_break = matches!(
            c,
            '\n' | '\r' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        out.push(&s[start..i]);
        let mut end = i + c.len_utf8();
        if c == '\r' {
            if let Some(&(j, '\n')) = chars.peek() {
                chars.next();
                end = j + 1;
            }
        }
        start = end;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// `posixpath.normpath`.
fn py_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let initial = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial == 0 && comps.is_empty()) || comps.last() == Some(&"..") {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let joined = format!("{}{}", "/".repeat(initial), comps.join("/"));
    if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// `os.path.join(a, b)` for a relative `b`.
fn py_join(a: &str, b: &str) -> String {
    if a.is_empty() || a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// Python's `Path(p).name`.
fn py_name(path: &Path) -> String {
    let s = logs::path_str(path);
    match s.rsplit_once('/') {
        Some((_, name)) => name.to_string(),
        None if s == "." => String::new(),
        None => s,
    }
}

/// Python 3.14's `Path(p).stem`: the name up to its last `.`, unless that
/// leaves nothing but dots.
fn py_stem(path: &Path) -> String {
    let name = py_name(path);
    if let Some(i) = name.rfind('.') {
        let stem = &name[..i];
        if !stem.trim_start_matches('.').is_empty() {
            return stem.to_string();
        }
    }
    name
}

/// `shlex.quote`: safe as-is when every character is ASCII `\w` or one of
/// `@%+=:,./-`, else single-quoted.
fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    let safe = s.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// Python's `repr(float)`: the shortest round-trip digits, positional for
/// exponents in `-4..16`, else `1e+16` style.
fn py_float_repr(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let sci = format!("{f:e}"); // shortest round-trip, e.g. "-1.5e-7"
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let (sign, mant) = mant.strip_prefix('-').map_or(("", mant), |m| ("-", m));
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    if (-4..16).contains(&exp) {
        let point = exp + 1; // digits before the decimal point
        let body = if point <= 0 {
            format!("0.{}{digits}", "0".repeat((-point) as usize))
        } else if (point as usize) >= digits.len() {
            format!("{digits}{}.0", "0".repeat(point as usize - digits.len()))
        } else {
            format!("{}.{}", &digits[..point as usize], &digits[point as usize..])
        };
        format!("{sign}{body}")
    } else {
        let m = if digits.len() > 1 { format!("{}.{}", &digits[..1], &digits[1..]) } else { digits };
        format!("{sign}{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    }
}

/// `repr(str)`: single quotes unless the text holds a `'` and no `"`.
fn py_str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::from(quote);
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
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `repr()` of a decoded JSON value, as Python prints it inside a container.
fn py_repr(v: &Value) -> String {
    match v {
        Value::String(s) => py_str_repr(s),
        Value::Array(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter().map(|(k, v)| format!("{}: {}", py_str_repr(k), py_repr(v))).collect::<Vec<_>>().join(", ")
        ),
        other => py_str(other),
    }
}

/// `str()` of a decoded JSON value: a string is itself; the rest print as
/// Python's `None`/`True`/numbers/containers.
fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (_, Some(u)) => u.to_string(),
            _ => py_float_repr(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => py_repr(v),
    }
}

/// Python truthiness of a decoded JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// `d.get(key)` when it is a non-empty string (Python's `d.get(key) or …`
/// over a string field).
fn str_field<'a>(d: &'a JsonObject, key: &str) -> Option<&'a str> {
    d.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// `obj.get("payload") or {}`.
fn payload_of(obj: &JsonObject) -> &JsonObject {
    obj.get("payload").and_then(Value::as_object).unwrap_or(&EMPTY)
}

/// `u.get(key, 0) or 0` as an integer count (a float is truncated; Python
/// would keep it a float).
fn count(u: &JsonObject, key: &str) -> i64 {
    match u.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().map_or(0, |f| f as i64)),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

// ── the module-level reading ────────────────────────────────────────────────

/// The id in the rollout's name — the last one when a fork suffixed its own,
/// so every file has an id no other file shares (see the module doc).
/// A name that is not a rollout's falls back to the stem, as Claude's do.
pub fn session_id_of(path: &Path) -> String {
    let name = py_name(path);
    let name = name.strip_suffix(".jsonl").unwrap_or(&name);
    match ROLLOUT_ID.captures(name) {
        Some(m) => {
            let ids = m.get(1).map_or("", |g| g.as_str());
            ids.rsplit('_').next().unwrap_or(ids).to_string()
        }
        None => py_stem(path),
    }
}

/// A rollout's stem is unique on its own: timestamp plus every id.
pub fn cache_id(path: &Path) -> String {
    py_stem(path)
}

/// The directories inside `dir` (a symlink to one counts, as pathlib's glob
/// follows it), in no particular order.
fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_dir()).collect()
}

/// The entries of `dir` matching the glob `rollout-*.jsonl`.
fn rollouts_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name().to_str().is_some_and(|n| {
                n.len() >= "rollout-".len() + ".jsonl".len() && n.starts_with("rollout-") && n.ends_with(".jsonl")
            })
        })
        .map(|e| e.path())
        .collect()
}

/// Every rollout under a Codex home: the dated tree, plus the archive. Each
/// half sorted as Python sorts paths — component by component, which is also
/// `PathBuf`'s `Ord`.
pub fn session_logs(root: &Path) -> Vec<PathBuf> {
    let mut dated: Vec<PathBuf> = subdirs(&root.join("sessions"))
        .iter()
        .flat_map(|y| subdirs(y))
        .flat_map(|m| subdirs(&m))
        .flat_map(|d| rollouts_in(&d))
        .collect();
    dated.sort();
    let mut archived = rollouts_in(&root.join("archived_sessions"));
    archived.sort();
    dated.extend(archived);
    dated
}

/// Codex keeps no transcript beside a rollout that `read_log` would be
/// handed, so the readable set is the Session set.
pub fn readable_logs(root: &Path) -> Vec<PathBuf> {
    session_logs(root)
}

/// The first `n` lines of a file as Python's text-mode `readline` yields them
/// (`errors="replace"`, universal newlines), reading only as much as needed.
fn head_lines(path: &Path, n: usize) -> std::io::Result<Vec<String>> {
    let mut f = fs::File::open(path)?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut eof = false;
    // 2n + 2 terminator bytes guarantee n + 1 line breaks even if every one is
    // `\r\n`, so the first n lines are complete and none ends at a cut `\r`
    while buf.iter().filter(|b| **b == b'\n' || **b == b'\r').count() < 2 * n + 2 {
        let got = f.read(&mut chunk)?;
        if got == 0 {
            eof = true;
            break;
        }
        buf.extend_from_slice(&chunk[..got]);
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = logs::py_lines(&text).into_iter().map(str::to_string).collect();
    if !eof {
        lines.pop(); // the last may be cut mid-line
    }
    lines.truncate(n);
    Ok(lines)
}

/// The cwd from the `session_meta` head line, `None` for an internal thread
/// (which has nothing a Repo Entry should hear about).
pub fn peek_cwd(path: &Path) -> Option<String> {
    let lines = head_lines(path, 5).ok()?;
    for line in lines {
        let Some(obj) = logs::json_object(&line) else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) == Some("session_meta") {
            let meta = payload_of(&obj);
            if meta.get("thread_source").and_then(Value::as_str).is_some_and(|t| INTERNAL_THREADS.contains(&t)) {
                return None;
            }
            return str_field(meta, "cwd").map(str::to_string);
        }
    }
    None
}

/// A tool output's text: a string, or the `input_text` items joined.
fn text_of(output: Option<&Value>) -> String {
    match output {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_object)
            .map(|item| item.get("text").and_then(Value::as_str).unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Did the tool succeed, as far as its output says? An exit status decides
/// when one is stated; a result that states none is not a failure.
fn verdict(text: &str) -> bool {
    if let Some(m) = EXIT_RE.captures(text).or_else(|| EXIT_JSON_RE.captures(text)) {
        return &m[1] == "0";
    }
    !text.contains("Script failed")
}

fn injected(text: &str) -> bool {
    let t = py_lstrip(text);
    TAG_WRAPPED.is_match(t) || INJECTED_HEADS.iter().any(|h| t.starts_with(h))
}

/// An `apply_patch` body as `(path, new, old, path_only)` hunks.
///
/// `*** Update File: p` opens a file whose `@@` sections are each a hunk of
/// ` `/`-`/`+` lines (context rows dropped: an EditBlock holds what changed);
/// `*** Add File: p` is one hunk of `+` lines with nothing taken out;
/// `*** Delete File: p` names a file with no text to show, so it is path-only;
/// `*** Move to:` renames the file being updated — the edit stays filed under
/// the path it was made to. Relative paths join `cwd`; an absolute one stands.
pub fn parse_patch(patch: &str, cwd: Option<&str>) -> Vec<(String, String, String, bool)> {
    #[derive(PartialEq)]
    enum Mode {
        Update,
        Add,
    }
    let resolve = |p: &str| -> String {
        let p = py_strip(p);
        match cwd {
            Some(cwd) if !cwd.is_empty() && !p.starts_with('/') => py_normpath(&py_join(cwd, p)),
            _ => p.to_string(),
        }
    };

    /// The walk's state; `flush` is Python's nested closure over it.
    struct Walk<'a> {
        hunks: Vec<(String, String, String, bool)>,
        path: Option<String>,
        added: Vec<&'a str>,
        removed: Vec<&'a str>,
        open_hunk: bool,
    }
    impl Walk<'_> {
        fn flush(&mut self) {
            if let Some(p) = &self.path {
                if self.open_hunk && (!self.added.is_empty() || !self.removed.is_empty()) {
                    self.hunks.push((p.clone(), self.added.join("\n"), self.removed.join("\n"), false));
                }
            }
            self.added.clear();
            self.removed.clear();
            self.open_hunk = false;
        }
    }

    let mut w = Walk { hunks: Vec::new(), path: None, added: Vec::new(), removed: Vec::new(), open_hunk: false };
    let mut mode: Option<Mode> = None;
    for line in py_splitlines(patch) {
        if let Some(rest) = line.strip_prefix("*** Update File: ") {
            w.flush();
            w.path = Some(resolve(rest));
            mode = Some(Mode::Update);
        } else if let Some(rest) = line.strip_prefix("*** Add File: ") {
            w.flush();
            w.path = Some(resolve(rest));
            mode = Some(Mode::Add);
            w.open_hunk = true;
        } else if let Some(rest) = line.strip_prefix("*** Delete File: ") {
            w.flush();
            let p = resolve(rest);
            w.hunks.push((p.clone(), String::new(), String::new(), true));
            w.path = Some(p);
            mode = None;
        } else if line.starts_with("*** Move to: ") {
            continue;
        } else if line.starts_with("*** ") {
            // Begin Patch / End Patch
            w.flush();
            w.path = None;
        } else if line.starts_with("@@") && mode == Some(Mode::Update) {
            w.flush();
            w.open_hunk = true;
        } else if w.path.is_some() && mode.is_some() {
            if let Some(rest) = line.strip_prefix('+') {
                w.added.push(rest);
                w.open_hunk = true;
            } else if let Some(rest) = line.strip_prefix('-') {
                w.removed.push(rest);
                w.open_hunk = true;
            }
            // a ` ` context row, or a bare row: not part of the change
        }
    }
    w.flush();
    w.hunks
}

// ── the line reader ─────────────────────────────────────────────────────────

/// One rollout's lines, in order (`logs::LineReader`). Stateful, because a
/// line rarely says everything about itself: the model comes from the last
/// `turn_context`, and a patch's paths from the cwd the thread declared.
///
/// Every trait method that may absorb (`&mut self`) absorbs those facts from
/// the line it is handed before answering, so a consumer that asks only some
/// of the questions — the Watch never calls `note_session` — still reads a
/// patch against the right cwd and a usage line against the right model.
/// Absorbing twice is harmless: the facts are set once and then held.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Reader {
    pub path: PathBuf,
    pub model: Option<String>,
    pub cwd: Option<String>,
    /// a Codex-internal thread: no Session here
    pub internal: bool,
}

impl Reader {
    pub fn new(path: &Path) -> Self {
        Reader { path: path.to_path_buf(), model: None, cwd: None, internal: false }
    }

    fn absorb(&mut self, obj: &JsonObject) {
        let etype = obj.get("type").and_then(Value::as_str);
        let payload = payload_of(obj);
        match etype {
            Some("session_meta") => {
                if payload.get("thread_source").and_then(Value::as_str).is_some_and(|t| INTERNAL_THREADS.contains(&t)) {
                    self.internal = true;
                }
                if let Some(cwd) = str_field(payload, "cwd") {
                    self.cwd.get_or_insert_with(|| cwd.to_string());
                }
            }
            Some("turn_context") => {
                if let Some(model) = str_field(payload, "model") {
                    self.model = Some(model.to_string());
                }
                if let Some(cwd) = str_field(payload, "cwd") {
                    self.cwd.get_or_insert_with(|| cwd.to_string());
                }
            }
            Some("event_msg") if payload.get("type").and_then(Value::as_str) == Some("thread_settings_applied") => {
                if let Some(model) =
                    payload.get("thread_settings").and_then(Value::as_object).and_then(|s| str_field(s, "model"))
                {
                    self.model = Some(model.to_string());
                }
            }
            _ => {}
        }
    }

    /// The line's payload when it is a `response_item` of this `kind`.
    fn item<'a>(obj: &'a JsonObject, kind: &str) -> Option<&'a JsonObject> {
        if obj.get("type").and_then(Value::as_str) != Some("response_item") {
            return None;
        }
        let payload = payload_of(obj);
        (payload.get("type").and_then(Value::as_str) == Some(kind)).then_some(payload)
    }

    /// `(call_id, text)` of a tool-output line.
    fn output(obj: &JsonObject) -> Option<(String, String)> {
        let payload =
            Self::item(obj, "function_call_output").or_else(|| Self::item(obj, "custom_tool_call_output"))?;
        Some((str_field(payload, "call_id").unwrap_or("").to_string(), text_of(payload.get("output"))))
    }
}

impl LineReader for Reader {
    fn edit_tools(&self) -> &'static [&'static str] {
        EDIT_TOOLS
    }

    // -- session facts ------------------------------------------------------

    fn timestamp(&mut self, obj: &JsonObject) -> Option<DateTime<Utc>> {
        self.absorb(obj);
        logs::parse_ts(obj.get("timestamp").and_then(Value::as_str))
    }

    fn note_session(&mut self, session: &mut Session, obj: &JsonObject) {
        self.absorb(obj);
        session.agent = "codex".into();
        if obj.get("type").and_then(Value::as_str) == Some("session_meta") {
            if let Some(branch) = payload_of(obj).get("git").and_then(Value::as_object).and_then(|g| str_field(g, "branch"))
            {
                session.branches.insert(branch.to_string());
            }
        }
        if !self.internal && session.cwd.is_none() {
            if let Some(cwd) = self.cwd.as_deref().filter(|c| !c.is_empty()) {
                session.cwd = Some(cwd.to_string());
            }
        }
        if let Some(prompt) = self.prompt_in(obj, None) {
            // a rollout carries no title, so the first prompt is the title of
            // last resort (models::Session::title) — the last one is where a
            // session says `y`
            if session.first_prompt.as_deref().is_none_or(str::is_empty) {
                session.first_prompt = Some(prompt.text.clone());
            }
            session.last_prompt = Some(prompt.text);
        }
    }

    // -- the conversation ---------------------------------------------------

    /// The turn was cut short: Codex writes a `turn_aborted` event, and the
    /// `<turn_aborted>` note it later splices into the user's side is injected
    /// text the prompt reading already drops.
    fn is_interrupt(&self, obj: &JsonObject) -> bool {
        obj.get("type").and_then(Value::as_str) == Some("event_msg")
            && payload_of(obj).get("type").and_then(Value::as_str) == Some("turn_aborted")
    }

    fn prompt_in(&self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Option<Prompt> {
        let msg = Self::item(obj, "message")?;
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            return None;
        }
        let content = msg.get("content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        let typed: Vec<&str> = content
            .iter()
            .filter_map(Value::as_object)
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("input_text"))
            .map(|item| item.get("text").and_then(Value::as_str).unwrap_or(""))
            .filter(|p| !py_strip(p).is_empty() && !injected(p))
            .map(py_strip)
            .collect();
        if typed.is_empty() {
            return None;
        }
        Some(Prompt::new(typed.join("\n"), ts))
    }

    fn tool_calls_in(&mut self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Vec<ToolCall> {
        self.absorb(obj);
        if obj.get("type").and_then(Value::as_str) != Some("response_item") {
            return Vec::new();
        }
        let payload = payload_of(obj);
        let kind = payload.get("type").and_then(Value::as_str);
        let turn = payload
            .get("internal_chat_message_metadata_passthrough")
            .and_then(Value::as_object)
            .and_then(|meta| str_field(meta, "turn_id"))
            .unwrap_or("")
            .to_string();
        let call = |name: String, input: JsonObject, tool_id: &str| ToolCall {
            name,
            input,
            tool_id: tool_id.to_string(),
            turn_uuid: turn.clone(),
            when: ts,
        };
        match kind {
            Some("function_call") => {
                let mut name = str_field(payload, "name").unwrap_or("").to_string();
                if let Some(ns) = str_field(payload, "namespace") {
                    // an MCP tool, spelled the way Claude's logs spell one so the
                    // shared renderer shortens both alike (ADR 0004 § Calls)
                    name = if ns.starts_with("mcp__") { format!("{ns}__{name}") } else { format!("mcp__{ns}__{name}") };
                }
                let raw = payload.get("arguments");
                let input = match raw {
                    Some(Value::Object(m)) => m.clone(),
                    _ => {
                        let decoded = raw.and_then(Value::as_str).and_then(logs::json_object);
                        match (decoded, raw) {
                            (Some(d), _) => d,
                            (None, Some(r)) if truthy(r) => {
                                let mut m = Map::new();
                                m.insert("arguments".into(), r.clone());
                                m
                            }
                            _ => Map::new(),
                        }
                    }
                };
                vec![call(name, input, str_field(payload, "call_id").unwrap_or(""))]
            }
            Some("custom_tool_call") => {
                let name = str_field(payload, "name").unwrap_or("").to_string();
                let key = if name == "apply_patch" { "patch" } else { "input" };
                let mut input = Map::new();
                if let Some(body @ Value::String(_)) = payload.get("input") {
                    input.insert(key.into(), body.clone());
                }
                vec![call(name, input, str_field(payload, "call_id").unwrap_or(""))]
            }
            Some("web_search_call") => {
                let input = payload.get("action").and_then(Value::as_object).cloned().unwrap_or_default();
                vec![call("web_search".into(), input, str_field(payload, "id").unwrap_or(""))]
            }
            Some("tool_search_call") => {
                let input = payload.get("arguments").and_then(Value::as_object).cloned().unwrap_or_default();
                let tool_id = str_field(payload, "call_id").or_else(|| str_field(payload, "id")).unwrap_or("");
                vec![call("tool_search".into(), input, tool_id)]
            }
            _ => Vec::new(),
        }
    }

    // resolved against the cwd absorbed so far — the thread's, declared on its
    // first line, so a tailer that started mid-file still has it once any
    // `turn_context` has passed
    fn edits_of(&self, call: &ToolCall) -> Vec<EditBlock> {
        if !EDIT_TOOLS.contains(&call.name.as_str()) {
            return Vec::new();
        }
        let Some(patch) = call.input.get("patch").and_then(Value::as_str) else {
            return Vec::new();
        };
        parse_patch(patch, self.cwd.as_deref())
            .into_iter()
            .map(|(path, new, old, only)| EditBlock {
                path_only: only,
                ..EditBlock::new("apply_patch", path, new, old, call.when, call.tool_id.clone())
            })
            .collect()
    }

    fn shell_command(&self, call: &ToolCall) -> Option<String> {
        if !SHELL_TOOLS.contains(&call.name.as_str()) {
            return None;
        }
        if let Some(cmd) = call.input.get("cmd").and_then(Value::as_str) {
            if !py_strip(cmd).is_empty() {
                return Some(cmd.to_string());
            }
        }
        match call.input.get("command") {
            Some(Value::Array(argv)) if !argv.is_empty() => {
                Some(argv.iter().map(|a| shlex_quote(&py_str(a))).collect::<Vec<_>>().join(" "))
            }
            Some(Value::String(argv)) if !py_strip(argv).is_empty() => Some(argv.clone()),
            _ => None,
        }
    }

    /// Codex has no local-read tool apart from the shell, so nothing is
    /// silent: every call earns a row (ADR 0004 § Calls).
    fn is_silent(&self, _name: &str) -> bool {
        false
    }

    fn tool_results_in(&self, obj: &JsonObject) -> Vec<ToolResult> {
        match Self::output(obj) {
            Some((call_id, text)) if !call_id.is_empty() => vec![ToolResult { tool_id: call_id, ok: verdict(&text) }],
            _ => Vec::new(),
        }
    }

    fn commit_shas_in(&self, obj: &JsonObject) -> Vec<String> {
        let Some((_, text)) = Self::output(obj) else {
            return Vec::new();
        };
        logs::COMMIT_LINE_RE.captures_iter(&text).map(|m| m[1].to_string()).collect()
    }

    fn turn_usage(&mut self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Option<TurnUsage> {
        self.absorb(obj);
        if obj.get("type").and_then(Value::as_str) != Some("event_msg") {
            return None;
        }
        let payload = payload_of(obj);
        if payload.get("type").and_then(Value::as_str) != Some("token_count") {
            return None;
        }
        let u = payload.get("info")?.as_object()?.get("last_token_usage")?.as_object()?;
        let cached = count(u, "cached_input_tokens");
        // one id per usage line, so a turn's several responses are several
        // priced turns rather than one counted once
        let part = |key: &str| obj.get(key).map_or_else(String::new, py_str);
        let turn_uuid = format!("{}@{}", part("ordinal"), part("timestamp"));
        Some(TurnUsage {
            model: self.model.clone(),
            when: ts,
            turn_uuid,
            input_tokens: (count(u, "input_tokens") - cached).max(0),
            output_tokens: count(u, "output_tokens"),
            cache_read_tokens: cached,
            cache_write_5m_tokens: count(u, "cache_write_input_tokens"),
            ..TurnUsage::default()
        })
    }

    fn assistant_parts(&mut self, obj: &JsonObject) -> Vec<Part> {
        let items_of = |d: &JsonObject, key: &str| -> Vec<JsonObject> {
            d.get(key)
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
                .unwrap_or_default()
        };
        let text_in = |item: &JsonObject| item.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(msg) = Self::item(obj, "message") {
            if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                return Vec::new();
            }
            return items_of(msg, "content")
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("output_text"))
                .map(text_in)
                .filter(|t| !py_strip(t).is_empty())
                .map(Part::text)
                .collect();
        }
        if let Some(reasoning) = Self::item(obj, "reasoning") {
            return items_of(reasoning, "summary")
                .iter()
                .map(text_in)
                .filter(|t| !py_strip(t).is_empty())
                .map(Part::thinking)
                .collect();
        }
        self.tool_calls_in(obj, None).into_iter().map(Part::call).collect()
    }

    /// Codex states its turn edges outright — `task_started`,
    /// `task_complete`, `turn_aborted` — so only the pause between a tool's
    /// result and the next line is inferred (ADR 0004 § the Activity State).
    fn activity(&mut self, obj: &JsonObject, _ts: DateTime<Utc>) -> Option<&'static str> {
        self.absorb(obj);
        let etype = obj.get("type").and_then(Value::as_str);
        let payload = payload_of(obj);
        let kind = payload.get("type").and_then(Value::as_str);
        if etype == Some("event_msg") {
            return match kind {
                Some("task_complete" | "turn_aborted") => Some(SETTLED),
                Some("task_started") => Some(THINKING),
                _ => None,
            };
        }
        if etype != Some("response_item") {
            return None;
        }
        if matches!(kind, Some("function_call_output" | "custom_tool_call_output")) {
            return Some(THINKING);
        }
        if kind == Some("message") && payload.get("role").and_then(Value::as_str) == Some("user") {
            return self.prompt_in(obj, None).map(|_| THINKING);
        }
        self.tool_calls_in(obj, None).last().map(|c| act_verb(&c.name))
    }

    fn hint(&self, line: &str) -> bool {
        line.contains("\"function_call\"")
            || line.contains("\"custom_tool_call\"")
            || line.contains("\"token_count\"")
            || line.contains("\"web_search_call\"")
    }
}

// ── whole files ─────────────────────────────────────────────────────────────

/// Read one rollout. Pure: no cache, nothing on disk but this file.
pub fn parse_log(path: &Path) -> ParsedLog {
    let mut session = Session::new(session_id_of(path), logs::path_str(path));
    session.agent = "codex".into();
    session.last_activity = logs::log_mtime(path);
    logs::walk(&mut Reader::new(path), path, session)
}

/// One rollout's inbox facts, computed: pure, no cache. No prefilter: a
/// rollout's facts ride lines a cheap scan cannot tell apart, and the full
/// reading's row is the one the other views ask for anyway.
pub fn scan_session(log: &Path, stamp: &Stamp) -> Session {
    let t0 = std::time::Instant::now();
    let s = parse_log(log).session;
    crate::prof::add("codex.parse_log(MISS)", t0.elapsed().as_nanos(), stamp.size as u64);
    s
}

/// One rollout's inbox facts, through the Derived Cache.
pub fn swept_session(log: &Path, stamp: &Stamp, cache: &mut dyn DerivedCache) -> Session {
    let sid = session_id_of(log);
    let log_path = logs::path_str(log);
    cache.derive(
        &cache::SESSIONS,
        &cache_id(log),
        Some(stamp),
        || scan_session(log, stamp),
        |row| logs::session_from_cache(&sid, &log_path, Some(stamp.mtime), &row),
        |s| Some(logs::session_to_cache(s)),
    )
}

/// This dialect, as `logs::CODEX` holds it: a unit struct whose trait methods
/// forward to the module-level functions above (Python's module object).
pub struct CodexLogs;

impl DialectModule for CodexLogs {
    fn session_id_of(&self, path: &Path) -> String {
        session_id_of(path)
    }
    fn cache_id(&self, path: &Path) -> String {
        cache_id(path)
    }
    fn peek_cwd(&self, path: &Path) -> Option<String> {
        peek_cwd(path)
    }
    fn reader(&self, path: &Path) -> Box<dyn LineReader> {
        Box::new(Reader::new(path))
    }
    fn parse_log(&self, path: &Path) -> ParsedLog {
        parse_log(path)
    }
    fn session_logs(&self, root: &Path) -> Vec<PathBuf> {
        session_logs(root)
    }
    fn readable_logs(&self, root: &Path) -> Vec<PathBuf> {
        readable_logs(root)
    }
    fn swept_session(&self, log: &Path, stamp: &Stamp, cache: &mut dyn DerivedCache) -> Session {
        swept_session(log, stamp, cache)
    }
    fn scan_session(&self, log: &Path, stamp: &Stamp) -> Session {
        scan_session(log, stamp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_twins() {
        assert_eq!(py_splitlines("a\r\nb\rc\u{2028}d\n"), ["a", "b", "c", "d"]);
        assert_eq!(py_splitlines("a\n\nb"), ["a", "", "b"]);
        assert_eq!(py_normpath("/tmp/tt/../x/./y"), "/tmp/x/y");
        assert_eq!(py_normpath("//a//b"), "//a/b");
        assert_eq!(py_normpath("../a"), "../a");
        assert_eq!(py_stem(Path::new("a.")), "a");
        assert_eq!(py_stem(Path::new(".jsonl")), ".jsonl");
        assert_eq!(py_stem(Path::new("x/a..")), "a.");
        assert_eq!(shlex_quote("it's"), "'it'\"'\"'s'");
        assert_eq!(shlex_quote("ok-1/2.@%+=:,"), "ok-1/2.@%+=:,");
        assert_eq!(shlex_quote(""), "''");
        assert_eq!(py_float_repr(1e16), "1e+16");
        assert_eq!(py_float_repr(2.0), "2.0");
        assert_eq!(py_float_repr(0.0001), "0.0001");
        assert_eq!(py_float_repr(0.00001), "1e-05");
        assert_eq!(py_float_repr(-1.5), "-1.5");
        assert_eq!(py_float_repr(123.456), "123.456");
    }
}
