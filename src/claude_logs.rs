//! Read `~/.claude/projects` JSONL session logs — the one module that knows
//! their schema (ADR 0001 § the one log reader; its place beside the Codex
//! reader is ADR 0001 § two dialects, one reading). Port of
//! the retired Python build's `claude_logs.py`.
//!
//! Two entry points, one set of line readings:
//!
//! - [`scan_sessions`] sweeps this root for the Triage Inbox's facts (cwd,
//!   titles, branches, edited files, captured commit hashes). Line-level
//!   prefiltering keeps JSON parsing off the ~99% of lines that carry none of
//!   them. `logs::scan_sessions` is the sweep over every root, and it reaches
//!   this one through [`swept_session`].
//! - [`parse_log`] reads *one* log completely into a typed [`ParsedLog`]: the
//!   same Session, plus the edit blocks, prompt text and per-turn usage the
//!   other views need. Every line is parsed. `logs::read_log` is the cached
//!   form.
//!
//! The **line readings** those two are built from are public in their own
//! right — [`tool_calls_in`], [`edits_of`]/[`edits_in`],
//! [`prompt_in`]/[`prompt_text`], [`turn_usage`], [`apply_title_fields`],
//! [`is_interrupt`] — because a whole-file reading is the wrong shape for a
//! consumer that never holds the whole file: the Watch tails a log as it
//! grows, and the Loop detector prefilters lines it will not count. [`Reader`]
//! wraps them into the `logs::LineReader` face both dialects present.
//!
//! **Malformed lines.** Python reaches into a line with `obj.get(...)` and
//! crashes (`AttributeError`/`TypeError`) on the handful of shapes no real log
//! writes — a `message` that is a string, a non-string `timestamp`, a non-dict
//! line where `cwd` was expected. Here every such shape reads as absent: the
//! line contributes nothing rather than aborting the reading.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};

use crate::cache::{self, DerivedCache, Stamp};
use crate::logs::{self, DialectModule, JsonObject, LineReader, Roots, ToolResult, ACTING, SETTLED, THINKING};
use crate::models::Session;
use crate::{rates, toolcalls};

// Python's `__all__` re-exports the shared typed reading from here, so a
// consumer that imported it from `claude_logs` keeps working.
pub use crate::logs::{
    log_mtime, usage_totals, EditBlock, ParsedLog, Part, Prompt, ToolCall, TurnUsage, UsageTotals,
    COMMIT_LINE_RE, READER_VERSION,
};

/// The tools whose call is a file event (a `frozenset` in Python; order is
/// never observed).
pub static EDIT_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// Activity State verbs (ADR 0004 § the Activity State): the pending tool call
/// read as one word. An unmapped tool falls to `acting` — true of anything, so
/// a new or MCP tool never needs a table entry to stay honest. (`LazyLock`: a
/// static built on first use, like a module-level dict.)
pub static ACT_VERBS: LazyLock<IndexMap<&'static str, &'static str>> = LazyLock::new(|| {
    IndexMap::from([
        ("Read", "reading"),
        ("Grep", "reading"),
        ("Glob", "reading"),
        ("NotebookRead", "reading"),
        ("WebFetch", "reading"),
        ("WebSearch", "reading"),
        ("Write", "writing"),
        ("Edit", "writing"),
        ("MultiEdit", "writing"),
        ("NotebookEdit", "writing"),
        ("Bash", "running"),
        ("BashOutput", "running"),
        ("KillShell", "running"),
    ])
});

/// A subagent transcript lives under its parent Session's directory
/// (`<proj>/<parent-session-id>/subagents/agent-<id>.jsonl`), one level below
/// where top-level Session logs sit — which is why the ordinary `*/*.jsonl`
/// glob can never find one (ADR 0004 § the worktree lane).
pub const SUBAGENT_GLOB: &str = "*/*/subagents/agent-*.jsonl";

/// cheap hint on the raw JSON line (stdout newlines are escaped as `\\n` there)
static COMMIT_HINT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\]\n]{1,80} [0-9a-f]{7,40}\]").unwrap());

// the noise Claude Code injects into a user turn's text, and the tags a slash
// command arrives wrapped in (`(?s)` is Python's `re.DOTALL`)
static REMINDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<system-reminder>.*?</system-reminder>").unwrap());
static CMD_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<command-name>(.*?)</command-name>").unwrap());
static CMD_ARGS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<command-args>(.*?)</command-args>").unwrap());
static CMD_TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)</?command-[^>]*>").unwrap());
/// the whole text of an interrupted turn's user line — `[Request interrupted
/// by user]`, and the `… for tool use]` variant a refused tool call writes.
/// (`re.match(...$)` on stripped text: anchored at both ends.)
static INTERRUPT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\[Request interrupted by user[^\]]*\]\z").unwrap());

// ── Python value semantics ──────────────────────────────────────────────────

/// Python's truthiness of a JSON value (`bool(obj.get(k))`).
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `obj.get(key)` when it is a non-empty string (`obj.get(key) or …`).
fn nonempty_str<'a>(obj: &'a JsonObject, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// `obj.get(key) or {}` for a key that should hold an object.
fn object_or_empty<'a>(obj: &'a JsonObject, key: &str) -> &'a JsonObject {
    static EMPTY: LazyLock<JsonObject> = LazyLock::new(Map::new);
    match obj.get(key) {
        Some(Value::Object(m)) => m,
        _ => &EMPTY,
    }
}

/// `str.isspace()`: Unicode White_Space plus U+001C..U+001F.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `str.strip()`.
fn py_strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// An integer count, `u.get(key, 0)` (a missing or non-integer value reads 0).
fn count(u: &JsonObject, key: &str) -> i64 {
    u.get(key).and_then(Value::as_i64).unwrap_or(0)
}

// ── one line of the log ─────────────────────────────────────────────────────
//
// Everything below knows the log's schema; nothing above or beside it does.
// The readings were each re-derived in two or three other modules once, which
// is how a mistyped prefilter in one of the copies could silently demote every
// session title to its last prompt (ADR 0001 § the one log reader).

/// Does this raw JSONL line plausibly carry one of a Session's title fields?
///
/// The cheap prefilter that lets the inbox's sweep skip JSON parsing on the
/// ~99% of lines that hold no title. Paired with [`apply_title_fields`], this
/// is the one place that knows the log's title schema.
pub fn title_hint(line: &str) -> bool {
    line.contains("\"custom-title\"") || line.contains("\"ai-title\"") || line.contains("\"last-prompt\"")
}

/// Fold a parsed line's title fields into the Session, honouring precedence.
///
/// Later lines win (a session retitled mid-run keeps the newer name), but a
/// field is never overwritten with an empty one. `slug` rides on ordinary
/// lines rather than a type of its own, so it is picked up opportunistically
/// from whatever lines the prefilter already admitted — never by widening the
/// prefilter to every line that mentions it.
pub fn apply_title_fields(session: &mut Session, obj: &JsonObject) {
    match obj.get("type").and_then(Value::as_str) {
        Some("custom-title") => {
            if let Some(t) = nonempty_str(obj, "customTitle") {
                session.custom_title = Some(t.to_string());
            }
        }
        Some("ai-title") => {
            if let Some(t) = nonempty_str(obj, "aiTitle") {
                session.ai_title = Some(t.to_string());
            }
        }
        Some("last-prompt") => {
            if let Some(t) = nonempty_str(obj, "lastPrompt") {
                session.last_prompt = Some(t.to_string());
            }
        }
        _ => {}
    }
    if let Some(slug) = nonempty_str(obj, "slug") {
        session.slug = Some(slug.to_string());
    }
}

/// One `tool_use` block as a [`ToolCall`].
fn call_of(item: &JsonObject, uuid: &str, ts: Option<DateTime<Utc>>) -> ToolCall {
    ToolCall {
        name: nonempty_str(item, "name").unwrap_or("").to_string(),
        tool_id: nonempty_str(item, "id").unwrap_or("").to_string(),
        input: match item.get("input") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        },
        turn_uuid: uuid.to_string(),
        when: ts,
    }
}

/// Every tool call one assistant line recorded, in log order.
///
/// Where the `message.content` walk lives for anything that *acts* on a call —
/// the Loop detector's shapes, the Watch's Calls and file events — so no two
/// of them re-derive it and disagree about malformed content.
pub fn tool_calls_in(obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Vec<ToolCall> {
    let Some(Value::Array(content)) = object_or_empty(obj, "message").get("content") else {
        return Vec::new();
    };
    let uuid = nonempty_str(obj, "uuid").unwrap_or("");
    content
        .iter()
        .filter_map(Value::as_object)
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("tool_use"))
        .map(|item| call_of(item, uuid, ts))
        .collect()
}

/// The edits one tool call recorded — empty for a call that edits no file.
///
/// The path aliases (`file_path`, `notebook_path`) and the new-text fallbacks
/// (`new_string`, `new_source`, `content`) live here and nowhere else: the
/// schema is Claude Code's, and reading it in three modules is how two of them
/// end up disagreeing about what a NotebookEdit wrote. A relative path
/// attributes nothing and is dropped, never guessed at.
pub fn edits_of(call: &ToolCall) -> Vec<EditBlock> {
    let name = call.name.as_str();
    if !EDIT_TOOLS.contains(&name) {
        return Vec::new();
    }
    let inp = &call.input;
    let Some(fp) = nonempty_str(inp, "file_path").or_else(|| nonempty_str(inp, "notebook_path")) else {
        return Vec::new();
    };
    // `os.path.isabs` on POSIX
    if !fp.starts_with('/') {
        return Vec::new();
    }
    if name == "MultiEdit" {
        let hunks: Vec<&JsonObject> = match inp.get("edits") {
            Some(Value::Array(items)) => items.iter().filter_map(Value::as_object).collect(),
            _ => Vec::new(),
        };
        if hunks.is_empty() {
            // a MultiEdit whose hunks are missing or malformed still says the
            // Session touched this file, and path overlap is the attribution
            // that rests on that alone (CONTEXT.md → Attribution Tier).
            // Dropping the call would silently cost the file its Session
            // Rollup.
            let mut block = EditBlock::new(name, fp, "", "", call.when, call.tool_id.clone());
            block.path_only = true;
            return vec![block];
        }
        return hunks
            .into_iter()
            .map(|e| {
                EditBlock::new(
                    name,
                    fp,
                    nonempty_str(e, "new_string").unwrap_or(""),
                    nonempty_str(e, "old_string").unwrap_or(""),
                    call.when,
                    call.tool_id.clone(),
                )
            })
            .collect();
    }
    let new = nonempty_str(inp, "new_string")
        .or_else(|| nonempty_str(inp, "new_source"))
        .or_else(|| nonempty_str(inp, "content"))
        .unwrap_or("");
    vec![EditBlock::new(name, fp, new, nonempty_str(inp, "old_string").unwrap_or(""), call.when, call.tool_id.clone())]
}

/// Every edit one assistant line recorded, in log order.
pub fn edits_in(obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Vec<EditBlock> {
    tool_calls_in(obj, ts).iter().flat_map(edits_of).collect()
}

/// The text of a user line's `toolUseResult`, "" when it carries none.
fn result_text(obj: &JsonObject) -> String {
    match obj.get("toolUseResult") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(m)) => nonempty_str(m, "stdout").unwrap_or("").to_string(),
        Some(other) => py_json_dumps(other),
    }
}

/// The first capture of `pattern` in `text`, stripped; "" when it misses.
fn tagged(pattern: &Regex, text: &str) -> String {
    pattern
        .captures(text)
        .and_then(|c| c.get(1))
        .map_or_else(String::new, |m| py_strip(m.as_str()).to_string())
}

/// A user turn's typed text, or `None` when the turn carried none.
///
/// A slash command arrives as `<command-name>`/`<command-args>` around a body
/// nobody typed, and reads back as the command line the user actually entered.
pub fn prompt_text(content: Option<&Value>) -> Option<String> {
    let mut text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            // a tool_result-only turn carries no user prose
            let parts: Vec<&str> = blocks
                .iter()
                .filter_map(Value::as_object)
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| nonempty_str(b, "text"))
                .collect();
            parts.join("\n")
        }
        _ => return None,
    };
    if text.contains("<command-name>") {
        let line = format!("{} {}", tagged(&CMD_NAME_RE, &text), tagged(&CMD_ARGS_RE, &text));
        text = py_strip(&line).to_string();
    }
    let without_reminders = REMINDER_RE.replace_all(&text, "");
    let cleaned = CMD_TAG_RE.replace_all(&without_reminders, "");
    let stripped = py_strip(&cleaned);
    (!stripped.is_empty()).then(|| stripped.to_string())
}

/// A line's `message.content`, `None` when absent.
fn content_of(obj: &JsonObject) -> Option<&Value> {
    object_or_empty(obj, "message").get("content")
}

/// Is this line a turn *cut short* rather than one finished or continued?
///
/// `Esc` mid-turn, the session quitting mid-turn, and a refused tool call all
/// arrive as an ordinary `user` line whose whole text is
/// `[Request interrupted by user]` — text nobody typed, which a reader looking
/// for prompts would take for a question you asked (ADR 0004 § the Activity
/// State).
///
/// **The text is the only marker actually written.** Claude Code sometimes
/// also tagged the line — `interruptedMessageId` (Esc),
/// `interruptedByShutdown` (quit mid-turn) — but rarely. The tags are still
/// read, because a log that has one is not wrong, but a reading that needs one
/// settles almost nothing.
pub fn is_interrupt(obj: &JsonObject) -> bool {
    if obj.get("type").and_then(Value::as_str) != Some("user") {
        return false;
    }
    if obj.contains_key("interruptedMessageId") || obj.contains_key("interruptedByShutdown") {
        return true;
    }
    prompt_text(content_of(obj)).is_some_and(|t| INTERRUPT_RE.is_match(&t))
}

/// One log line as a Prompt, or `None` when it is not one.
///
/// The whole rule in one call — the line must be a user turn, must not be
/// `isMeta`, must not be an interrupt, and must hold prose — so a consumer
/// reading a log line by line asks the same question [`parse_log`] asks,
/// rather than half of it. The rule is **prose makes a prompt**, whatever else
/// rides the line: a tool result with prose beside it is what you typed while
/// a call was in flight, and that is a real prompt (ADR 0001 § the one log
/// reader).
pub fn prompt_in(obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Option<Prompt> {
    if obj.get("type").and_then(Value::as_str) != Some("user") || truthy(obj.get("isMeta")) || is_interrupt(obj) {
        return None;
    }
    prompt_text(content_of(obj)).map(|text| Prompt::new(text, ts))
}

/// One assistant line's per-turn usage, `None` when the line carried none.
pub fn turn_usage(obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Option<TurnUsage> {
    let msg = object_or_empty(obj, "message");
    let Some(Value::Object(u)) = msg.get("usage") else {
        return None;
    };
    let (w5, w1) = rates::cache_write_split(u);
    let stu = object_or_empty(u, "server_tool_use");
    Some(TurnUsage {
        model: msg.get("model").and_then(Value::as_str).map(str::to_string),
        when: ts,
        turn_uuid: nonempty_str(obj, "uuid").unwrap_or("").to_string(),
        input_tokens: count(u, "input_tokens"),
        output_tokens: count(u, "output_tokens"),
        cache_read_tokens: count(u, "cache_read_input_tokens"),
        cache_write_5m_tokens: w5,
        cache_write_1h_tokens: w1,
        web_search_requests: count(stu, "web_search_requests"),
        speed: nonempty_str(u, "speed").unwrap_or("standard").to_string(),
        service_tier: nonempty_str(u, "service_tier").unwrap_or("standard").to_string(),
        inference_geo: nonempty_str(u, "inference_geo").unwrap_or("").to_string(),
    })
}

/// The line readings above, presented as one `logs::LineReader`.
///
/// Stateless apart from one fact about the *file*: whether it is a subagent
/// transcript, which decides how `isSidechain` lines are read for the Activity
/// State (ADR 0004 § the worktree lane).
#[derive(Debug, Clone)]
pub struct Reader {
    pub path: PathBuf,
    pub subagent: bool,
}

impl Reader {
    pub fn new(path: &Path) -> Self {
        Reader { path: path.to_path_buf(), subagent: path.to_string_lossy().contains("/subagents/") }
    }
}

impl LineReader for Reader {
    fn edit_tools(&self) -> &'static [&'static str] {
        EDIT_TOOLS
    }

    fn timestamp(&mut self, obj: &JsonObject) -> Option<DateTime<Utc>> {
        logs::parse_ts(obj.get("timestamp").and_then(Value::as_str))
    }

    fn note_session(&mut self, session: &mut Session, obj: &JsonObject) {
        if session.cwd.is_none() {
            if let Some(cwd) = nonempty_str(obj, "cwd") {
                session.cwd = Some(cwd.to_string());
            }
        }
        if let Some(branch) = nonempty_str(obj, "gitBranch") {
            session.branches.insert(branch.to_string());
        }
        apply_title_fields(session, obj);
    }

    fn is_interrupt(&self, obj: &JsonObject) -> bool {
        is_interrupt(obj)
    }

    fn prompt_in(&self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Option<Prompt> {
        prompt_in(obj, ts)
    }

    fn tool_calls_in(&mut self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Vec<ToolCall> {
        tool_calls_in(obj, ts)
    }

    fn edits_of(&self, call: &ToolCall) -> Vec<EditBlock> {
        edits_of(call)
    }

    /// Bash is the one tool whose argument is a shell command
    /// (ADR 0004 § Calls).
    fn shell_command(&self, call: &ToolCall) -> Option<String> {
        if call.name != "Bash" {
            return None;
        }
        let cmd = call.input.get("command").and_then(Value::as_str)?;
        (!py_strip(cmd).is_empty()).then(|| cmd.to_string())
    }

    fn is_silent(&self, name: &str) -> bool {
        toolcalls::SILENT_TOOLS.contains(&name)
    }

    fn tool_results_in(&self, obj: &JsonObject) -> Vec<ToolResult> {
        if obj.get("type").and_then(Value::as_str) != Some("user") {
            return Vec::new();
        }
        let Some(Value::Array(content)) = content_of(obj) else {
            return Vec::new();
        };
        content
            .iter()
            .filter_map(Value::as_object)
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result") && truthy(b.get("tool_use_id")))
            .map(|b| ToolResult {
                tool_id: b.get("tool_use_id").and_then(Value::as_str).unwrap_or("").to_string(),
                ok: !truthy(b.get("is_error")),
            })
            .collect()
    }

    fn commit_shas_in(&self, obj: &JsonObject) -> Vec<String> {
        if obj.get("type").and_then(Value::as_str) != Some("user") {
            return Vec::new();
        }
        COMMIT_LINE_RE.captures_iter(&result_text(obj)).map(|c| c[1].to_string()).collect()
    }

    fn turn_usage(&mut self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Option<TurnUsage> {
        turn_usage(obj, ts)
    }

    /// Prose, thinking and tool calls in the order the line holds them.
    fn assistant_parts(&mut self, obj: &JsonObject) -> Vec<Part> {
        if obj.get("type").and_then(Value::as_str) != Some("assistant") {
            return Vec::new();
        }
        let Some(Value::Array(content)) = content_of(obj) else {
            return Vec::new();
        };
        let uuid = nonempty_str(obj, "uuid").unwrap_or("");
        let ts = logs::parse_ts(obj.get("timestamp").and_then(Value::as_str));
        let mut parts = Vec::new();
        for b in content.iter().filter_map(Value::as_object) {
            let field = |k: &str| b.get(k).and_then(Value::as_str).map(py_strip).filter(|s| !s.is_empty());
            match b.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = field("text") {
                        parts.push(Part::text(t));
                    }
                }
                Some("thinking") => {
                    if let Some(t) = field("thinking") {
                        parts.push(Part::thinking(t));
                    }
                }
                Some("tool_use") => parts.push(Part::call(call_of(b, uuid, ts))),
                _ => {}
            }
        }
        parts
    }

    /// Advance the Activity State from one log line (CONTEXT.md).
    ///
    /// Four transitions, in the order they have to be tested:
    ///
    /// - an **interrupt** settles the session. It arrives as a plain user
    ///   line whose text is `[Request interrupted by user]`, so this must be
    ///   checked before the prompt reading — that text would otherwise look
    ///   like you asking a question, and the state would read `thinking` for
    ///   as long as the Watch stays open.
    /// - `stop_reason == "tool_use"` *and* a `tool_use` block on the line
    ///   names the call about to run: its verb. The stop reason alone is not
    ///   enough — see the comment in the body.
    /// - any other `stop_reason` ends the turn — the agent handed control back.
    /// - a tool result, or your prompt, leaves the model composing:
    ///   `thinking`, the one verb no line ever states.
    ///
    /// Sidechain lines inside a *parent* log are skipped: those reads are not
    /// this session's, and several running at once have no single answer. A
    /// subagent tailer's whole log is one sidechain, so there the flag carries
    /// no such ambiguity and tracking proceeds (ADR 0004 § the worktree lane).
    fn activity(&mut self, obj: &JsonObject, _ts: DateTime<Utc>) -> Option<&'static str> {
        if truthy(obj.get("isSidechain")) && !self.subagent {
            return None;
        }
        let etype = obj.get("type").and_then(Value::as_str);
        let message = object_or_empty(obj, "message");
        let content = message.get("content");

        if etype == Some("assistant") {
            if message.get("stop_reason").and_then(Value::as_str) != Some("tool_use") {
                return Some(SETTLED);
            }
            let calls = tool_calls_in(obj, None);
            let name = calls.last().map_or("", |c| c.name.as_str()); // parallel: the last one
            if name.is_empty() {
                // `stop_reason` belongs to the whole assistant *message*, but
                // the message's blocks are flushed as separate lines — a
                // preamble `text` block and an extended `thinking` block each
                // land on their own line carrying the same `tool_use` stop
                // reason. So the stop reason says "a tool comes later in this
                // message", not "this line announces one". A line that names
                // no tool is the model still composing, so leave the state
                // (and its age) exactly where the previous line left it.
                return None;
            }
            return Some(ACT_VERBS.get(name).copied().unwrap_or(ACTING));
        }

        if etype != Some("user") || truthy(obj.get("isMeta")) {
            return None;
        }
        if is_interrupt(obj) {
            return Some(SETTLED);
        }
        let returned = !matches!(obj.get("toolUseResult"), None | Some(Value::Null))
            || matches!(content, Some(Value::Array(blocks)) if blocks.iter().any(|b|
                b.get("type").and_then(Value::as_str) == Some("tool_result")));
        if returned || prompt_text(content).is_some() {
            return Some(THINKING);
        }
        None
    }

    fn hint(&self, line: &str) -> bool {
        line.contains("\"tool_use\"") || line.contains("\"usage\"")
    }
}

// ── the typed reading of one log ────────────────────────────────────────────

/// A Claude Code log is named by its `sessionId` (Python's `path.stem`).
pub fn session_id_of(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Read one Session log. Pure: no cache, nothing on disk but this file.
///
/// Every line is parsed — the readings need the whole conversation, so the
/// line-level prefilter the inbox's sweep uses would only hide turns. One
/// consequence to know about: `branches` is read off every line carrying
/// `gitBranch`, so a Session that changed branch away from an edit or a title
/// line lands here with a *superset* of what the prefiltered sweep sees.
pub fn parse_log(path: &Path) -> ParsedLog {
    let mut session = Session::new(session_id_of(path), logs::path_str(path));
    session.last_activity = log_mtime(path);
    logs::walk(&mut Reader::new(path), path, session)
}

/// One log through the Derived Cache — `logs::read_log`, kept here so the name
/// every consumer once imported still answers.
pub fn read_log(path: &Path, cache: &mut dyn DerivedCache) -> ParsedLog {
    logs::read_log(path, cache)
}

/// The Derived Cache row id for a log — its name in the cache, which is not
/// always the Session id inside it.
///
/// A Session's own log is named by its `sessionId` and that is unique across
/// the Scan Universe. A **subagent transcript** is named `agent-<id>` and is
/// unique only inside its parent's directory, so it is qualified by the
/// parent. Unqualified, two parents' identically-named transcripts share one
/// row the moment their size and mtime agree, and one Session is priced with
/// the other's turns (ADR 0002 § subagent usage).
pub fn cache_id(path: &Path) -> String {
    let name = |p: Option<&Path>| {
        p.and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    };
    let parent = path.parent();
    if name(parent) == "subagents" {
        return format!("{}/{}", name(parent.and_then(Path::parent)), session_id_of(path));
    }
    session_id_of(path)
}

/// The subdirectories of `dir` a pathlib wildcard component walks into: real
/// directories, not symlinks to one (what Python 3.14's `Path.glob` does).
fn wild_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// The entries of `dir` (of any type) whose name starts with `prefix` and
/// ends with `.jsonl` — the final `<prefix>*.jsonl` glob component.
fn jsonl_entries(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.len() >= prefix.len() + ".jsonl".len() && name.starts_with(prefix) && name.ends_with(".jsonl")
        })
        .map(|e| e.path())
        .collect()
}

/// Every Session log under a projects directory (`sorted(root.glob("*/*.jsonl"))`;
/// `PathBuf`'s order is pathlib's, component by component).
pub fn session_logs(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = wild_dirs(root).iter().flat_map(|d| jsonl_entries(d, "")).collect();
    out.sort();
    out
}

/// The subagent transcripts under a projects directory ([`SUBAGENT_GLOB`]).
fn subagent_logs(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = wild_dirs(root)
        .iter()
        .flat_map(|d| wild_dirs(d))
        // a literal component is followed even through a symlink
        .flat_map(|d| jsonl_entries(&d.join("subagents"), "agent-"))
        .collect();
    out.sort();
    out
}

/// The Session logs, plus the subagent transcripts a level below them
/// (ADR 0002 § subagent usage) — everything `read_log` can be handed.
pub fn readable_logs(root: &Path) -> Vec<PathBuf> {
    let mut out = session_logs(root);
    out.extend(subagent_logs(root));
    out
}

/// Every Session log's Derived Cache id under this dialect's root — a liveness
/// enumerator in the cache's own shape (ADR 0001 § the accelerator protocol),
/// so it may be handed the roots or the one directory (`impl Into<Roots>`).
pub fn session_log_ids(where_: impl Into<Roots>) -> BTreeSet<String> {
    match where_.into().claude {
        None => BTreeSet::new(),
        Some(root) => session_logs(&root).iter().map(|p| cache_id(p)).collect(),
    }
}

/// Every readable log's Derived Cache id under this dialect's root, spelled as
/// [`cache_id`] spells them.
pub fn readable_log_ids(where_: impl Into<Roots>) -> BTreeSet<String> {
    match where_.into().claude {
        None => BTreeSet::new(),
        Some(root) => readable_logs(&root).iter().map(|p| cache_id(p)).collect(),
    }
}

/// The head of a file holding at least its first `n` lines (universal
/// newlines), or the whole file when shorter — so a peek never reads a large
/// log to the end.
fn head_bytes(path: &Path, n: usize) -> std::io::Result<Vec<u8>> {
    let mut f = fs::File::open(path)?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let (mut lines, mut scanned) = (0usize, 0usize);
    loop {
        let got = f.read(&mut chunk)?;
        if got == 0 {
            return Ok(buf);
        }
        buf.extend_from_slice(&chunk[..got]);
        // count terminators; a `\r` at the very end may yet pair with a `\n`
        while scanned < buf.len() {
            match buf[scanned] {
                b'\n' => lines += 1,
                b'\r' if scanned + 1 < buf.len() => {
                    if buf[scanned + 1] == b'\n' {
                        scanned += 1;
                    }
                    lines += 1;
                }
                b'\r' => break,
                _ => {}
            }
            scanned += 1;
        }
        if lines >= n {
            return Ok(buf);
        }
    }
}

/// A log's `cwd` from its first lines that carry one (the first 50).
pub fn peek_cwd(log: &Path) -> Option<String> {
    let bytes = head_bytes(log, 50).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    logs::py_lines(&text)
        .into_iter()
        .take(50)
        .filter(|line| line.contains("\"cwd\""))
        .filter_map(logs::json_object)
        .find_map(|obj| nonempty_str(&obj, "cwd").map(str::to_string))
}

// ── the Triage Inbox's sweep ────────────────────────────────────────────────

fn interesting(line: &str) -> bool {
    if line.contains("\"tool_use\"") && EDIT_TOOLS.iter().any(|t| line.contains(&format!("\"{t}\""))) {
        return true;
    }
    if title_hint(line) {
        return true;
    }
    line.contains("\"toolUseResult\"") && COMMIT_HINT_RE.is_match(line)
}

fn full_scan(session: &mut Session, path: &Path) {
    let reader = Reader::new(path);
    // Python's `open` would raise here; the file was stat'd a moment ago, so
    // only a race reaches this, and an empty sweep is the honest answer
    let Ok(text) = logs::read_text(path) else {
        return;
    };
    for line in logs::py_lines(&text) {
        let obj = if session.cwd.is_none() && line.contains("\"cwd\"") {
            let Some(obj) = logs::json_object(line) else {
                continue;
            };
            if let Some(cwd) = nonempty_str(&obj, "cwd") {
                session.cwd = Some(cwd.to_string());
            }
            if let Some(branch) = nonempty_str(&obj, "gitBranch") {
                session.branches.insert(branch.to_string());
            }
            if !interesting(line) {
                continue;
            }
            obj
        } else if !interesting(line) {
            continue;
        } else {
            let Some(obj) = logs::json_object(line) else {
                continue;
            };
            obj
        };

        let ts = logs::parse_ts(obj.get("timestamp").and_then(Value::as_str));
        apply_title_fields(session, &obj);
        if let Some(branch) = nonempty_str(&obj, "gitBranch") {
            session.branches.insert(branch.to_string());
        }
        match obj.get("type").and_then(Value::as_str) {
            Some("assistant") => logs::note_edits(session, &edits_in(&obj, ts)),
            Some("user") => logs::note_commits(session, &reader.commit_shas_in(&obj), ts),
            _ => {}
        }
    }
}

/// One log's prefiltered sweep, computed: pure, no cache.
pub fn scan_session(log: &Path, stamp: &Stamp) -> Session {
    let t0 = std::time::Instant::now();
    let mut session = Session::new(session_id_of(log), logs::path_str(log));
    session.last_activity = Some(stamp.mtime);
    full_scan(&mut session, log);
    crate::prof::add("claude.full_scan(MISS)", t0.elapsed().as_nanos(), stamp.size as u64);
    session
}

/// One log's prefiltered sweep, through the Derived Cache.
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

/// Sweep one Claude Code root — `logs::scan_sessions` over that root alone.
pub fn scan_sessions(projects_dir: &Path, cache: &mut dyn DerivedCache) -> Vec<Session> {
    logs::scan_sessions(&Roots::from(projects_dir), cache)
}

// ── the dialect, as `logs` holds it ─────────────────────────────────────────

/// This dialect, as `logs::CLAUDE` holds it: a unit struct whose
/// `DialectModule` impl forwards to the free functions above (Python's
/// module object).
pub struct ClaudeLogs;

impl DialectModule for ClaudeLogs {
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

// ── `json.dumps` (defaults) ─────────────────────────────────────────────────

/// Python's `json.dumps(value)` with its defaults — `", "`/`": "` separators,
/// `ensure_ascii=True` — for a non-dict, non-string `toolUseResult`, which the
/// commit regex then reads. Floats print as `serde_json` spells them, which
/// differs from Python's `repr` only in exponent form (`1e-5` vs `1e-05`).
fn py_json_dumps(value: &Value) -> String {
    let mut out = String::new();
    dump(value, &mut out);
    out
}

fn dump(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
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

/// `py_encode_basestring_ascii`: everything outside `' '..='~'` is escaped.
fn dump_str(s: &str, out: &mut String) {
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
            _ => {
                let mut units = [0u16; 2];
                for u in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
        }
    }
    out.push('"');
}
