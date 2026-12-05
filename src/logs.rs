//! The one log reading, in the shape every view consumes — and where the logs
//! live (ADR 0001 § two dialects, one reading). Port of the retired Python build's `logs.py`.
//!
//! Standup reads two agents' Session logs: Claude Code's
//! (`~/.claude/projects/<slug>/<sessionId>.jsonl`, read by `claude_logs`) and
//! Codex's (`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`, read by
//! `codex_logs`). The two schemas share nothing but the fact that they are
//! JSONL, so each has a **dialect** module that knows its lines — and *only*
//! that module. What they share is here:
//!
//! - the **typed reading**: [`ToolCall`], [`EditBlock`], [`Prompt`],
//!   [`TurnUsage`], the [`ParsedLog`] a whole file becomes, and the
//!   [`UsageTotals`] fold over turns. A consumer that holds one of these cannot
//!   tell which agent wrote the log, and that is the point;
//! - the **[`LineReader`] contract** a dialect fulfils, for the consumers that
//!   never hold a whole file (the Watch, the Loop detector, the Transcript). A
//!   reader is made *per file* ([`reader`]) because a Codex line does not name
//!   its model or its cwd; an earlier line did, and the reader remembers;
//! - **[`Roots`]**: which directories are read, and the enumerations over them
//!   the Universe, the cache's prune and the Watch's discovery all share;
//! - the **dispatch**: [`dialect_of`] by the file's own shape, and
//!   [`read_log`]/[`parse_log`]/[`reader`] resolved through it, plus the one
//!   Derived Cache round trip of the typed reading.
//!
//! **How a dialect plugs in.** Python looks a dialect's *module* up by name.
//! Rust has no module objects, so a dialect is a unit struct implementing the
//! [`DialectModule`] trait (`claude_logs::ClaudeLogs`, `codex_logs::CodexLogs`),
//! and [`CLAUDE`]/[`CODEX`] hold a `&'static dyn DialectModule` — a *trait
//! object*: a pointer plus a vtable, so `logs` calls the dialect's functions
//! without naming its type. Its line reader is likewise a
//! `Box<dyn LineReader>`. Nothing in this file changes when a dialect's body
//! is written.
//!
//! **Time.** Python's `datetime.fromisoformat` can return a *naive* value; the
//! typed reading here holds `DateTime<Utc>` (as `models::Session` does), so
//! [`parse_ts`] reads a naive log timestamp as UTC. Both agents write `Z`
//! timestamps, so no real log reaches the difference.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::cache::{self, DerivedCache, Stamp};
use crate::clock::{self, Timestamp};
use crate::models::Session;
use crate::rates::{self, TurnTokens};

/// A parsed JSON object — one log line (Python's `dict`), insertion-ordered.
pub type JsonObject = Map<String, Value>;

/// Bump when the typed reading changes shape or meaning (invalidates cache
/// rows of both dialects: the row is the shape, whichever schema it was read
/// from).
pub const READER_VERSION: i64 = 4;

pub const DEFAULT_PROJECTS_DIR: &str = "~/.claude/projects";
pub const DEFAULT_CODEX_DIR: &str = "~/.codex";

/// `[branch abc1234]` / `[main (root-commit) abc1234]` / `[detached HEAD
/// abc1234]` — the line `git commit` prints, which both agents' shell tools
/// echo back. `LazyLock`: compiled once on first use, like a module-level
/// `re.compile`. (`\n` is the only line break `(?m)^` honours, as in Python.)
pub static COMMIT_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\[[^\[\]\n]{1,80} ([0-9a-f]{7,40})\]").unwrap());

// Activity State transitions a reader reports (ADR 0004 § the Activity State):
// the turn settled, the model is composing, or a tool verb. `None` from
// `LineReader::activity` means the line moves the state nowhere.
pub const SETTLED: &str = "settled";
pub const THINKING: &str = "thinking";
/// the verb an unmapped tool falls to — true of anything
pub const ACTING: &str = "acting";

/// A log's last-append time — the one meaning of a Session's
/// `last_activity` (ADR 0001 § the one log reader), and what a windowed view
/// gates a file on before opening it. `None` when the file cannot be stat'd.
pub fn log_mtime(path: &Path) -> Option<DateTime<Utc>> {
    let meta = fs::metadata(path).ok()?;
    cache::mtime_of(&meta).map(|(_, mtime)| mtime)
}

/// `datetime.fromisoformat(raw)`, `None` for an empty or unparseable value.
/// A naive timestamp is read as UTC (see the module doc).
pub fn parse_ts(raw: Option<&str>) -> Option<DateTime<Utc>> {
    let raw = raw.filter(|r| !r.is_empty())?;
    clock::fromisoformat(raw).map(|t| t.to_utc())
}

// ── the typed reading ───────────────────────────────────────────────────────

/// One tool call: what the Session called, and with what.
///
/// The typed reading of a tool call *before* anything is made of it — the Loop
/// detector reads its shape, the Watch renders it as a **Call** or projects it
/// into file events, and the reader's `edits_of` turns the file-touching ones
/// into [`EditBlock`]s. `input` is the call's own input object, unclipped.
/// `name` is the raw tool name as the log spelled it — an MCP tool as
/// `mcp__<server>__<tool>` in both dialects, so `toolcalls::display_name`
/// shortens it the same way for both.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolCall {
    pub name: String,
    pub input: JsonObject,
    pub tool_id: String,
    pub turn_uuid: String,
    pub when: Option<DateTime<Utc>>,
}

/// One recorded edit: the text a Session put in, and the text it took out.
///
/// `new` is empty for a pure deletion, `old` for a Write or a create. A call
/// that lands several hunks (Claude's MultiEdit, a Codex `apply_patch` with
/// several `@@` sections) fans out to one EditBlock per hunk — `tool_id`
/// (shared across the fan-out) remembers they were one action.
///
/// `path` is absolute: Claude Code records absolute paths and a relative one
/// attributes nothing, so it is dropped; Codex's patch format is defined as
/// cwd-relative, so its reader joins the path to the cwd the log states — that
/// is reading the format, not guessing (ADR 0001 § two dialects, one reading).
///
/// `path_only` marks the block a call yields when the log records *that* it
/// edited a file but not *what* it wrote.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EditBlock {
    /// Edit | Write | MultiEdit | NotebookEdit | apply_patch
    pub tool: String,
    pub path: String,
    pub new: String,
    pub old: String,
    pub when: Option<DateTime<Utc>>,
    pub tool_id: String,
    pub path_only: bool,
}

impl EditBlock {
    /// Python's positional `EditBlock(tool, path, new, old, when, tool_id)`,
    /// `path_only` defaulting to false.
    pub fn new(
        tool: impl Into<String>,
        path: impl Into<String>,
        new: impl Into<String>,
        old: impl Into<String>,
        when: Option<DateTime<Utc>>,
        tool_id: impl Into<String>,
    ) -> Self {
        EditBlock {
            tool: tool.into(),
            path: path.into(),
            new: new.into(),
            old: old.into(),
            when,
            tool_id: tool_id.into(),
            path_only: false,
        }
    }
}

/// One user turn's typed text, and when it was typed.
///
/// "Typed" is the whole point: injected material is not a prompt. Both agents
/// splice text into the user's side of the conversation, and both write a line
/// when a turn is cut short that reads as prose nobody typed. A reader drops
/// all of it, so a consumer never has to know which of them exist.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Prompt {
    pub text: String,
    pub when: Option<DateTime<Utc>>,
}

impl Prompt {
    pub fn new(text: impl Into<String>, when: Option<DateTime<Utc>>) -> Self {
        Prompt { text: text.into(), when }
    }
}

/// A tool's return, as much of it as the feed may know: which call it answers
/// and whether it succeeded. Never its content — the Watch shows what was
/// asked, not what came back (ADR 0004 § Calls).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolResult {
    pub tool_id: String,
    pub ok: bool,
}

/// One piece of an assistant line in reading order — prose, hidden thinking,
/// or a tool call — for the Transcript, which lays all three out together.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Part {
    /// text | thinking | call
    pub kind: String,
    pub text: String,
    pub call: Option<ToolCall>,
}

impl Part {
    /// `Part("text", text)`
    pub fn text(text: impl Into<String>) -> Self {
        Part { kind: "text".into(), text: text.into(), call: None }
    }

    /// `Part("thinking", text)`
    pub fn thinking(text: impl Into<String>) -> Self {
        Part { kind: "thinking".into(), text: text.into(), call: None }
    }

    /// `Part("call", call=call)`
    pub fn call(call: ToolCall) -> Self {
        Part { kind: "call".into(), text: String::new(), call: Some(call) }
    }
}

/// One assistant turn's usage, typed as the Rate Card reads it.
///
/// Counts *and* the per-turn modifiers: fast mode, the batch tier, US
/// inference geo and web-search requests each move a turn's price (ADR 0002).
/// Cache writes are split by lifetime because they are priced differently; an
/// older log's undifferentiated `cache_creation_input_tokens` is read as 5m.
///
/// `input_tokens` is the **uncached** input. Claude's logs already count it
/// so; Codex's includes the cached share, and its reader subtracts it
/// (ADR 0002 § Codex usage).
#[derive(Debug, Clone, PartialEq)]
pub struct TurnUsage {
    pub model: Option<String>,
    pub when: Option<DateTime<Utc>>,
    pub turn_uuid: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_5m_tokens: i64,
    pub cache_write_1h_tokens: i64,
    pub web_search_requests: i64,
    pub speed: String,
    pub service_tier: String,
    pub inference_geo: String,
}

impl Default for TurnUsage {
    fn default() -> Self {
        TurnUsage {
            model: None,
            when: None,
            turn_uuid: String::new(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_5m_tokens: 0,
            cache_write_1h_tokens: 0,
            web_search_requests: 0,
            speed: "standard".into(),
            service_tier: "standard".into(),
            inference_geo: String::new(),
        }
    }
}

impl TurnUsage {
    /// The `usage` shape `rates` reads — the typed reading's round trip.
    pub fn as_usage(&self) -> JsonObject {
        let v = json!({
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens,
            "cache_read_input_tokens": self.cache_read_tokens,
            "cache_creation_input_tokens": self.cache_write_5m_tokens + self.cache_write_1h_tokens,
            "cache_creation": {
                "ephemeral_5m_input_tokens": self.cache_write_5m_tokens,
                "ephemeral_1h_input_tokens": self.cache_write_1h_tokens,
            },
            "speed": self.speed,
            "service_tier": self.service_tier,
            "inference_geo": self.inference_geo,
            "server_tool_use": {"web_search_requests": self.web_search_requests},
        });
        match v {
            Value::Object(m) => m,
            _ => unreachable!("json! of an object literal is an object"),
        }
    }

    /// This turn's Notional Cost, `None` when the Rate Card has no row for the
    /// model — never zero, which would read as a free turn.
    pub fn cost(&self) -> Option<f64> {
        rates::turn_cost(self.model.as_deref(), &self.as_usage())
    }

    /// The four display buckets for this turn.
    pub fn tokens(&self) -> TurnTokens {
        rates::turn_tokens(&self.as_usage())
    }
}

/// Summed per-turn usage: Notional Cost, its split by model, and the four
/// display buckets. `turns` counts *priced* turns; an unpriced one is counted
/// apart rather than folded in at zero dollars.
///
/// `tokens` is `rates::TurnTokens` — the typed twin of Python's
/// `{bucket: 0 for bucket in BUCKETS}` dict (read a bucket with `.get(name)`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UsageTotals {
    pub turns: i64,
    pub unpriced_turns: i64,
    pub cost: f64,
    /// model -> Notional Cost, in first-priced order (a Python dict)
    pub by_model: IndexMap<String, f64>,
    pub tokens: TurnTokens,
}

/// Price an iterable of TurnUsage turn by turn.
///
/// Turn by turn, never bucket by bucket: the modifiers are per-turn, so
/// summing tokens first and pricing once would mis-price any session that
/// mixed fast and standard turns.
pub fn usage_totals<'a>(turns: impl IntoIterator<Item = &'a TurnUsage>) -> UsageTotals {
    let mut totals = UsageTotals::default();
    for t in turns {
        let Some(c) = t.cost() else {
            totals.unpriced_turns += 1;
            continue;
        };
        totals.turns += 1;
        totals.cost += c;
        // a priced turn always names its model (an unnamed one has no Card row)
        let model = t.model.clone().unwrap_or_default();
        let prev = totals.by_model.get(&model).copied().unwrap_or(0.0);
        totals.by_model.insert(model, prev + c);
        let tk = t.tokens();
        totals.tokens.input += tk.input;
        totals.tokens.output += tk.output;
        totals.tokens.cache_write += tk.cache_write;
        totals.tokens.cache_read += tk.cache_read;
    }
    totals
}

/// One Session log, read once and typed.
///
/// `session` carries the facts the Triage Inbox needs (cwd, titles, branches,
/// edited files, captured commit hashes, which agent); the lists beside it
/// carry what the other views used to re-parse for themselves.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedLog {
    pub session: Session,
    pub edits: Vec<EditBlock>,
    pub prompts: Vec<Prompt>,
    pub turns: Vec<TurnUsage>,
}

impl ParsedLog {
    pub fn new(session: Session) -> Self {
        ParsedLog { session, edits: Vec::new(), prompts: Vec::new(), turns: Vec::new() }
    }

    /// *This log's* Notional Cost. A Session's is more: its subagent
    /// transcripts are separate files carrying usage the parent never echoes,
    /// and folding them in is the caller's job (ADR 0002 § subagent usage).
    pub fn totals(&self) -> UsageTotals {
        usage_totals(&self.turns)
    }

    /// The newest dated assistant turn — *not* the Session's last activity,
    /// which is the log file's mtime (see `models::Session::last_activity`).
    pub fn last_turn(&self) -> Option<DateTime<Utc>> {
        self.turns.iter().filter_map(|t| t.when).max()
    }
}

// ── the contract a dialect fulfils ──────────────────────────────────────────

/// One file's lines, read one at a time, in order (Python's `LineReader`
/// Protocol; a trait here, used as `Box<dyn LineReader>`).
///
/// Every method takes a parsed JSON line (`obj`). A reader may keep state
/// between calls — Codex names the model on one line and the usage on a later
/// one — which is why a reader is made per file and fed the file in order; the
/// methods that may absorb such a fact take `&mut self`. It must never *need*
/// the whole file: the Watch feeds it a tail.
pub trait LineReader {
    /// tool names whose call is a file event
    fn edit_tools(&self) -> &'static [&'static str];
    fn timestamp(&mut self, obj: &JsonObject) -> Option<DateTime<Utc>>;
    /// Fold what this line says about the Session itself — cwd, branch,
    /// titles, the agent — into `session`.
    fn note_session(&mut self, session: &mut Session, obj: &JsonObject);
    fn is_interrupt(&self, obj: &JsonObject) -> bool;
    fn prompt_in(&self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Option<Prompt>;
    fn tool_calls_in(&mut self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Vec<ToolCall>;
    fn edits_of(&self, call: &ToolCall) -> Vec<EditBlock>;
    /// The shell command a call runs, for the one tool per dialect whose
    /// argument is one (Claude's `Bash`, Codex's `exec_command`) — `None` for
    /// every other tool. The Watch renders it `$ …` with shell lexing.
    fn shell_command(&self, call: &ToolCall) -> Option<String>;
    /// A local read the Watch stays silent about (ADR 0004 § Calls).
    fn is_silent(&self, name: &str) -> bool;
    fn tool_results_in(&self, obj: &JsonObject) -> Vec<ToolResult>;
    fn commit_shas_in(&self, obj: &JsonObject) -> Vec<String>;
    fn turn_usage(&mut self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Option<TurnUsage>;
    fn assistant_parts(&mut self, obj: &JsonObject) -> Vec<Part>;
    /// SETTLED, THINKING, a tool verb, or `None` to leave the state as it was
    /// (ADR 0004 § the Activity State).
    fn activity(&mut self, obj: &JsonObject, ts: DateTime<Utc>) -> Option<&'static str>;
    /// Could this raw line carry a tool call or usage? The Loop detector's
    /// prefilter, so JSON parsing is skipped on lines that carry neither.
    fn hint(&self, line: &str) -> bool;
}

/// Fold edit blocks into the Session's path -> latest-edit index.
///
/// An undated block (a log line with no timestamp) is stamped `now` only when
/// the path is new: the index answers "did this session touch this file, and
/// how recently", and a missing stamp must not overwrite a real one.
pub fn note_edits(session: &mut Session, blocks: &[EditBlock]) {
    for e in blocks {
        let prev = session.edited_files.get(&e.path).copied();
        match (e.when, prev) {
            (Some(when), None) => {
                session.edited_files.insert(e.path.clone(), when);
            }
            (Some(when), Some(prev)) if when > prev => {
                session.edited_files.insert(e.path.clone(), when);
            }
            (None, None) => {
                session.edited_files.insert(e.path.clone(), clock::now());
            }
            _ => {}
        }
    }
}

/// Fold captured commit hashes into the Session, each at `ts` (or `now`, read
/// per hash as Python's loop does), keeping the latest sighting.
pub fn note_commits(session: &mut Session, shas: &[String], ts: Option<DateTime<Utc>>) {
    for sha in shas {
        let when = ts.unwrap_or_else(clock::now);
        let newer = match session.commit_hashes.get(sha) {
            None => true,
            Some(prev) => when > *prev,
        };
        if newer {
            session.commit_hashes.insert(sha.clone(), when);
        }
    }
}

/// A file as Python's `open(path, errors="replace")` reads it: UTF-8 with
/// U+FFFD for invalid bytes. `Err` when it cannot be read at all.
pub fn read_text(path: &Path) -> std::io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

/// The lines Python's text-mode iteration yields, *without* their terminator:
/// universal newlines, so `\r\n`, `\r` and `\n` each end a line; a last line
/// with no terminator is still a line; no empty line after a final newline.
pub fn py_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(&text[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(&text[start..i]);
                i += if bytes.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// `json.loads(line)` when it yields an object (`dict`), else `None` — a bad
/// line, a partial line and a non-object line are all skipped alike.
///
/// Known gaps against Python's parser, none of which a real log writes:
/// `NaN`/`Infinity`, a lone `\ud800` surrogate escape, and nesting deeper
/// than 128 levels are accepted by Python and skipped here.
pub fn json_object(line: &str) -> Option<JsonObject> {
    match serde_json::from_str::<Value>(line) {
        Ok(Value::Object(obj)) => Some(obj),
        _ => None,
    }
}

/// The full reading of one log through one reader — the same walk for both
/// dialects, so what a [`ParsedLog`] *is* is decided once.
///
/// Every line is parsed: the readings here need the whole conversation. A log
/// that cannot be opened comes back as an empty reading rather than an error —
/// a log a view asked for by path may have been deleted under it, and a
/// Session with nothing to say is dropped downstream by its missing `cwd`.
pub fn walk(reader: &mut dyn LineReader, path: &Path, session: Session) -> ParsedLog {
    let mut parsed = ParsedLog::new(session);
    let Ok(text) = read_text(path) else {
        return parsed;
    };
    for line in py_lines(&text) {
        let Some(obj) = json_object(line) else {
            continue;
        };
        let ts = reader.timestamp(&obj);
        reader.note_session(&mut parsed.session, &obj);
        let calls = reader.tool_calls_in(&obj, ts);
        if !calls.is_empty() {
            let blocks: Vec<EditBlock> = calls.iter().flat_map(|c| reader.edits_of(c)).collect();
            note_edits(&mut parsed.session, &blocks);
            parsed.edits.extend(blocks);
        }
        let shas = reader.commit_shas_in(&obj);
        note_commits(&mut parsed.session, &shas, ts);
        if let Some(prompt) = reader.prompt_in(&obj, ts) {
            parsed.prompts.push(prompt);
        }
        if let Some(turn) = reader.turn_usage(&obj, ts) {
            parsed.turns.push(turn);
        }
    }
    parsed
}

// ── the dialects, and where their logs live ─────────────────────────────────

/// What a dialect module exports to `logs` — the functions Python reaches as
/// `dialect.module.<name>`. Implemented by a unit struct in each dialect
/// module and held as a trait object (`&'static dyn DialectModule`), so the
/// dispatch here never names a dialect's types. `Sync` because the two
/// implementations live in `static`s.
pub trait DialectModule: Sync {
    /// The Session id a log carries.
    fn session_id_of(&self, path: &Path) -> String;
    /// The Derived Cache row id for a log (ADR 0001 § the accelerator protocol).
    fn cache_id(&self, path: &Path) -> String;
    /// A log's cwd from its head, without reading the whole file.
    fn peek_cwd(&self, path: &Path) -> Option<String>;
    /// A fresh [`LineReader`] for one file (Python's `module.Reader(path)`).
    fn reader(&self, path: &Path) -> Box<dyn LineReader>;
    /// Read one log. Pure: no cache, nothing on disk but this file.
    fn parse_log(&self, path: &Path) -> ParsedLog;
    /// Every Session log under this dialect's root, in a stable order.
    fn session_logs(&self, root: &Path) -> Vec<PathBuf>;
    /// Every log `read_log` can be handed under this dialect's root.
    fn readable_logs(&self, root: &Path) -> Vec<PathBuf>;
    /// One log's inbox facts, through the Derived Cache.
    fn swept_session(&self, log: &Path, stamp: &Stamp, cache: &mut dyn DerivedCache) -> Session;
    /// One log's inbox facts, computed — what `swept_session` does on a miss.
    /// Pure, so a sweep can run many at once.
    fn scan_session(&self, log: &Path, stamp: &Stamp) -> Session;
}

/// One agent's log schema: its name (the `Session.agent` value, and the word a
/// view prints) and the module that reads it.
pub struct Dialect {
    pub name: &'static str,
    pub module: &'static dyn DialectModule,
}

impl std::fmt::Debug for Dialect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dialect").field("name", &self.name).finish()
    }
}

impl PartialEq for Dialect {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

/// The registry: each dialect is listed once, here.
pub static CLAUDE: Dialect = Dialect { name: "claude", module: &crate::claude_logs::ClaudeLogs };
pub static CODEX: Dialect = Dialect { name: "codex", module: &crate::codex_logs::CodexLogs };

static ROLLOUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\Arollout-\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-").unwrap());

/// Python's `Path(p).name`: the last component, `""` for a root or empty path.
fn py_name(path: &Path) -> String {
    let s = path_str(path);
    match s.rsplit_once('/') {
        Some((_, name)) => name.to_string(),
        None if s == "." => String::new(),
        None => s,
    }
}

/// Python's `str(Path(p))`: repeated separators collapsed, `.` components
/// dropped, no trailing separator, `""` read as `.` (a leading `//` kept, as
/// POSIX paths do). What a Session's `log_path` and a message print.
pub fn path_str(path: &Path) -> String {
    let s = path.to_string_lossy();
    let (prefix, rest) = if s.starts_with("//") && !s.starts_with("///") {
        ("//", &s[2..])
    } else if s.starts_with('/') {
        ("/", s.trim_start_matches('/'))
    } else {
        ("", &s[..])
    };
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    let joined = format!("{prefix}{}", parts.join("/"));
    if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// Which agent wrote this log, from the file's own shape: Codex names every
/// rollout `rollout-<timestamp>-<id>.jsonl`; nothing under `~/.claude` does.
/// Decided by the name rather than the root it was found under, so a path
/// handed straight to a view (a Session Handle's log) needs no root context.
pub fn dialect_of(path: &Path) -> &'static Dialect {
    if ROLLOUT.is_match(&py_name(path)) {
        &CODEX
    } else {
        &CLAUDE
    }
}

/// The Session id a log carries — its file stem for Claude Code, the id in
/// the rollout's name for Codex (`codex_logs::session_id_of`).
pub fn session_id_of(path: &Path) -> String {
    dialect_of(path).module.session_id_of(path)
}

/// The Derived Cache row id for a log (ADR 0001 § the accelerator protocol) —
/// unique across the whole Scan Universe, which a Session id is not always (a
/// Claude subagent transcript is qualified by its parent).
pub fn cache_id(path: &Path) -> String {
    dialect_of(path).module.cache_id(path)
}

/// A log's cwd from its head, without reading the file — what the Watch's
/// discovery asks of a log that just appeared.
pub fn peek_cwd(path: &Path) -> Option<String> {
    dialect_of(path).module.peek_cwd(path)
}

/// A fresh [`LineReader`] for one file, in that file's dialect.
pub fn reader(path: &Path) -> Box<dyn LineReader> {
    dialect_of(path).module.reader(path)
}

/// Read one Session log. Pure: no cache, nothing on disk but this file.
pub fn parse_log(path: &Path) -> ParsedLog {
    dialect_of(path).module.parse_log(path)
}

/// Where the logs live: the Claude Code projects directory and the Codex home.
/// Either may be absent — a machine with one agent installed has one root —
/// and every enumeration here reads the roots that exist.
///
/// Passed around instead of a bare `projects_dir` so that "every Session log"
/// has one answer for the Universe's scan, the cache's prune, the cost view's
/// sweep and the Watch's discovery (ADR 0001 § two dialects, one reading).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roots {
    pub claude: Option<PathBuf>,
    pub codex: Option<PathBuf>,
}

/// `os.path.expanduser(raw)` for a `~/…` default: `$HOME` (even empty) with
/// trailing slashes stripped, else the password database, else unexpanded.
fn expand_home(raw: &str) -> PathBuf {
    let rest = raw.strip_prefix('~').unwrap_or(raw);
    #[allow(deprecated)]
    let home = match std::env::var_os("HOME") {
        Some(h) => h.to_string_lossy().into_owned(),
        None => match std::env::home_dir() {
            Some(h) => h.to_string_lossy().into_owned(),
            None => return PathBuf::from(raw),
        },
    };
    let joined = format!("{}{rest}", home.trim_end_matches('/'));
    PathBuf::from(if joined.is_empty() { "/".to_string() } else { joined })
}

impl Roots {
    /// No roots at all (Python's `Roots()`).
    pub fn none() -> Self {
        Roots { claude: None, codex: None }
    }

    /// The roots a command reads: each override, or its default under `$HOME`
    /// (expanded at call time, so a repointed home is honoured).
    pub fn default(projects_dir: Option<&Path>, codex_dir: Option<&Path>) -> Self {
        Roots {
            claude: Some(projects_dir.map(Path::to_path_buf).unwrap_or_else(|| expand_home(DEFAULT_PROJECTS_DIR))),
            codex: Some(codex_dir.map(Path::to_path_buf).unwrap_or_else(|| expand_home(DEFAULT_CODEX_DIR))),
        }
    }

    /// Only the roots that are directories on disk.
    pub fn present(&self) -> Self {
        let keep = |p: &Option<PathBuf>| p.as_ref().filter(|p| p.is_dir()).cloned();
        Roots { claude: keep(&self.claude), codex: keep(&self.codex) }
    }

    /// Python's `bool(roots)`: is any root named?
    pub fn is_some(&self) -> bool {
        self.claude.is_some() || self.codex.is_some()
    }

    /// Every Session log under the present roots, in a stable order.
    pub fn session_logs(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(root) = &self.claude {
            out.extend(CLAUDE.module.session_logs(root));
        }
        if let Some(root) = &self.codex {
            out.extend(CODEX.module.session_logs(root));
        }
        out
    }

    /// Every log `read_log` can be handed: the Session logs, plus the
    /// transcripts a level below them that are no Session (ADR 0002
    /// § subagent usage).
    pub fn readable_logs(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Some(root) = &self.claude {
            out.extend(CLAUDE.module.readable_logs(root));
        }
        if let Some(root) = &self.codex {
            out.extend(CODEX.module.readable_logs(root));
        }
        out
    }

    /// The roots as a message names them.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(root) = &self.claude {
            parts.push(format!("Claude Code logs at {}", path_str(root)));
        }
        if let Some(root) = &self.codex {
            parts.push(format!("Codex logs at {}", path_str(root)));
        }
        if parts.is_empty() {
            "no log roots".to_string()
        } else {
            parts.join(" or ")
        }
    }
}

/// A bare directory is the Claude Code root alone — the shape every consumer
/// took before Codex, kept so a fixture that builds a temp `projects_dir`
/// still reads as a Scan Universe.
impl From<&Path> for Roots {
    fn from(dir: &Path) -> Self {
        Roots { claude: Some(dir.to_path_buf()), codex: None }
    }
}

impl From<PathBuf> for Roots {
    fn from(dir: PathBuf) -> Self {
        Roots { claude: Some(dir), codex: None }
    }
}

impl From<&PathBuf> for Roots {
    fn from(dir: &PathBuf) -> Self {
        Roots::from(dir.as_path())
    }
}

impl From<&str> for Roots {
    fn from(dir: &str) -> Self {
        Roots::from(Path::new(dir))
    }
}

impl From<&Roots> for Roots {
    fn from(roots: &Roots) -> Self {
        roots.clone()
    }
}

/// A `Roots`, or the Claude Code root alone when handed a bare directory.
pub fn as_roots(where_: impl Into<Roots>) -> Roots {
    where_.into()
}

/// Every Session log's Derived Cache id — the keys of a derivation keyed on a
/// Session (ADR 0001 § the accelerator protocol), which is what its rows are
/// pruned against.
pub fn session_log_ids(roots: &Roots) -> BTreeSet<String> {
    roots.present().session_logs().iter().map(|p| cache_id(p)).collect()
}

/// Every id `read_log` can be handed, spelled as `cache_id` spells them — the
/// liveness of a derivation over *readings*, wider than one over Sessions.
pub fn readable_log_ids(roots: &Roots) -> BTreeSet<String> {
    roots.present().readable_logs().iter().map(|p| cache_id(p)).collect()
}

// ── the Derived Cache round trip ────────────────────────────────────────────

/// One Session log, read through the Derived Cache.
///
/// The whole typed reading is cached together, keyed on (size, mtime_ns) like
/// every other row: a Session's log is parsed once per change, however many
/// views ask for it (ADR 0001 § the one log reader). One row shape for both
/// dialects — the row *is* the typed reading, and `READER_VERSION` is shared.
pub fn read_log(path: &Path, cache: &mut dyn DerivedCache) -> ParsedLog {
    let Some(stamp) = Stamp::of(path) else {
        return parse_log(path);
    };
    let sid = session_id_of(path);
    let log_path = path_str(path);
    let mtime = stamp.mtime;
    cache.derive(
        &cache::LOGS,
        &cache_id(path),
        Some(&stamp),
        || parse_log(path),
        |row| log_from_cache(&sid, &log_path, Some(mtime), &row),
        |parsed| Some(log_to_cache(parsed)),
    )
}

/// Every Session of the Scan Universe, each log's inbox facts served from the
/// cache when unchanged — the sweep the Triage Inbox is built on.
pub fn scan_sessions(roots: &Roots, cache: &mut dyn DerivedCache) -> Vec<Session> {
    let roots = roots.present();
    let logs_list = crate::prof::span("scan.enumerate_logs", || roots.session_logs());

    // Three steps, so the expensive one can run on every core: ask the cache
    // about each log in order (it is one SQLite handle, so one thread), parse
    // every log it could not answer side by side (pure file reads — a cold
    // cache is thousands of them), then file the new rows. What `derive` does
    // one log at a time, with the same lookup, the same compute and the same
    // row, so a hit, a miss and the order of the result are all unchanged.
    struct Swept<'a> {
        log: &'a PathBuf,
        stamp: Stamp,
        dialect: &'static Dialect,
        session: Option<Session>,
    }
    let mut swept: Vec<Swept> = Vec::new();
    for log in &logs_list {
        let Some(stamp) = Stamp::of(log) else {
            continue;
        };
        let dialect = dialect_of(log);
        let (sid, log_path) = (dialect.module.session_id_of(log), path_str(log));
        let session = cache
            .lookup(&cache::SESSIONS, &dialect.module.cache_id(log), Some(&stamp))
            .and_then(|row| session_from_cache(&sid, &log_path, Some(stamp.mtime), &row));
        swept.push(Swept { log, stamp, dialect, session });
    }
    let missed: Vec<usize> = (0..swept.len()).filter(|&i| swept[i].session.is_none()).collect();
    let parsed = crate::prof::span("scan.parse_misses", || {
        crate::gitstate::pool(&missed, |&i| swept[i].dialect.module.scan_session(swept[i].log, &swept[i].stamp))
    });
    for (&i, session) in missed.iter().zip(parsed) {
        let s = &mut swept[i];
        if !cache.is_null() {
            let row = session_to_cache(&session);
            cache.record(&cache::SESSIONS, &s.dialect.module.cache_id(s.log), Some(&s.stamp), row);
        }
        s.session = Some(session);
    }

    let mut sessions = Vec::new();
    for s in swept {
        let session = s.session.expect("every log was a hit or has been parsed");
        if session.cwd.as_deref().is_some_and(|c| !c.is_empty()) {
            sessions.push(session);
        }
    }
    // The sweep is where the cache learns the logs are on disk; *which* of its
    // rows that makes live is each derivation's own declaration to answer
    // (ADR 0001 § the accelerator protocol).
    crate::prof::span("scan.prune_mark", || cache.prune(&roots));
    sessions
}

/// `datetime.isoformat()` of an aware UTC value (`+00:00`, micros if any).
fn iso(t: &DateTime<Utc>) -> String {
    Timestamp::from(*t).isoformat()
}

fn iso_opt(t: Option<DateTime<Utc>>) -> Value {
    t.map_or(Value::Null, |t| Value::String(iso(&t)))
}

/// The Session's inbox facts as one cache row.
pub fn session_to_cache(s: &Session) -> Value {
    let stamps = |m: &IndexMap<String, DateTime<Utc>>| -> Value {
        Value::Object(m.iter().map(|(k, t)| (k.clone(), Value::String(iso(t)))).collect())
    };
    json!({
        "cwd": s.cwd,
        "agent": s.agent,
        "custom_title": s.custom_title,
        "ai_title": s.ai_title,
        "slug": s.slug,
        "first_prompt": s.first_prompt,
        "last_prompt": s.last_prompt,
        "branches": s.branches.iter().collect::<Vec<_>>(),   // BTreeSet: sorted
        "edited_files": stamps(&s.edited_files),
        "commit_hashes": stamps(&s.commit_hashes),
    })
}

/// An optional string field: absent or null is `None`; any other type makes
/// the row unreadable (`Err`).
fn opt_str(d: &JsonObject, key: &str) -> Result<Option<String>, ()> {
    match d.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(()),
    }
}

/// `{path: isoformat}` back to datetimes; `d.get(key) or {}`.
fn stamp_map(d: &JsonObject, key: &str) -> Result<IndexMap<String, DateTime<Utc>>, ()> {
    match d.get(key) {
        None | Some(Value::Null) => Ok(IndexMap::new()),
        Some(Value::Object(m)) => m
            .iter()
            .map(|(k, v)| {
                let t = v.as_str().and_then(clock::fromisoformat).ok_or(())?;
                Ok((k.clone(), t.to_utc()))
            })
            .collect(),
        Some(_) => Err(()),
    }
}

/// A stored Session row back, or `None` when it is malformed — including a
/// row without `agent`, which predates the field: reparse.
pub fn session_from_cache(
    session_id: &str,
    log_path: &str,
    mtime: Option<DateTime<Utc>>,
    d: &Value,
) -> Option<Session> {
    let d = d.as_object()?;
    let mut s = Session::new(session_id, log_path);
    s.last_activity = mtime;
    s.cwd = opt_str(d, "cwd").ok()?;
    s.agent = d.get("agent")?.as_str()?.to_string();
    s.custom_title = opt_str(d, "custom_title").ok()?;
    s.ai_title = opt_str(d, "ai_title").ok()?;
    s.slug = opt_str(d, "slug").ok()?;
    s.first_prompt = opt_str(d, "first_prompt").ok()?;
    s.last_prompt = opt_str(d, "last_prompt").ok()?;
    s.branches = match d.get("branches") {
        None | Some(Value::Null) => BTreeSet::new(),
        Some(Value::Array(items)) => {
            items.iter().map(|b| b.as_str().map(str::to_string)).collect::<Option<_>>()?
        }
        Some(_) => return None,
    };
    s.edited_files = stamp_map(d, "edited_files").ok()?;
    s.commit_hashes = stamp_map(d, "commit_hashes").ok()?;
    Some(s)
}

/// The typed reading as one cache row. Positional: the lists are long, and a
/// repeated key is paid for on every entry.
pub fn log_to_cache(parsed: &ParsedLog) -> Value {
    let edits: Vec<Value> = parsed
        .edits
        .iter()
        .map(|e| json!([e.tool, e.path, e.new, e.old, iso_opt(e.when), e.tool_id, e.path_only]))
        .collect();
    let prompts: Vec<Value> = parsed.prompts.iter().map(|p| json!([p.text, iso_opt(p.when)])).collect();
    let turns: Vec<Value> = parsed
        .turns
        .iter()
        .map(|t| {
            json!([
                t.model,
                iso_opt(t.when),
                t.turn_uuid,
                t.input_tokens,
                t.output_tokens,
                t.cache_read_tokens,
                t.cache_write_5m_tokens,
                t.cache_write_1h_tokens,
                t.web_search_requests,
                t.speed,
                t.service_tier,
                t.inference_geo,
            ])
        })
        .collect();
    json!({
        "session": session_to_cache(&parsed.session),
        "edits": edits,
        "prompts": prompts,
        "turns": turns,
    })
}

/// A stored `when`: `parse_ts` of a string, `None` for null or `""`.
fn stored_ts(v: &Value) -> Result<Option<DateTime<Utc>>, ()> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => Ok(parse_ts(Some(s))),
        _ => Err(()),
    }
}

fn row_str(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

fn edit_from_row(row: &Value) -> Option<EditBlock> {
    let [tool, path, new, old, when, tid, only] = row.as_array()?.as_slice() else {
        return None;
    };
    Some(EditBlock {
        tool: row_str(tool)?,
        path: row_str(path)?,
        new: row_str(new)?,
        old: row_str(old)?,
        when: stored_ts(when).ok()?,
        tool_id: row_str(tid)?,
        path_only: only.as_bool()?,
    })
}

fn prompt_from_row(row: &Value) -> Option<Prompt> {
    let [text, when] = row.as_array()?.as_slice() else {
        return None;
    };
    Some(Prompt { text: row_str(text)?, when: stored_ts(when).ok()? })
}

/// `TurnUsage(model, parse_ts(when), *rest)`: up to ten positional fields
/// after the two, the rest defaulted — more is a malformed row.
fn turn_from_row(row: &Value) -> Option<TurnUsage> {
    let items = row.as_array()?;
    let [model, when, rest @ ..] = items.as_slice() else {
        return None;
    };
    if rest.len() > 10 {
        return None;
    }
    let mut t = TurnUsage {
        model: match model {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            _ => return None,
        },
        when: stored_ts(when).ok()?,
        ..TurnUsage::default()
    };
    for (i, v) in rest.iter().enumerate() {
        match i {
            0 => t.turn_uuid = row_str(v)?,
            1 => t.input_tokens = v.as_i64()?,
            2 => t.output_tokens = v.as_i64()?,
            3 => t.cache_read_tokens = v.as_i64()?,
            4 => t.cache_write_5m_tokens = v.as_i64()?,
            5 => t.cache_write_1h_tokens = v.as_i64()?,
            6 => t.web_search_requests = v.as_i64()?,
            7 => t.speed = row_str(v)?,
            8 => t.service_tier = row_str(v)?,
            _ => t.inference_geo = row_str(v)?,
        }
    }
    Some(t)
}

fn rows<T>(d: &JsonObject, key: &str, read: fn(&Value) -> Option<T>) -> Option<Vec<T>> {
    d.get(key)?.as_array()?.iter().map(read).collect()
}

/// A stored reading back, or `None` when the row is malformed — a row this
/// version cannot read costs a reparse and changes no output.
pub fn log_from_cache(
    session_id: &str,
    log_path: &str,
    mtime: Option<DateTime<Utc>>,
    d: &Value,
) -> Option<ParsedLog> {
    let d = d.as_object()?;
    Some(ParsedLog {
        session: session_from_cache(session_id, log_path, mtime, d.get("session")?)?,
        edits: rows(d, "edits", edit_from_row)?,
        prompts: rows(d, "prompts", prompt_from_row)?,
        turns: rows(d, "turns", turn_from_row)?,
    })
}
