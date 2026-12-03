//! Build a Session log the way Claude Code writes one — the Rust twin of
//! `tests/support/sessions.py`.
//!
//! Standup reads exactly one thing from the outside world it does not control:
//! the JSONL under `~/.claude/projects/<cwd-slug>/<sessionId>.jsonl`
//! (ADR 0001 § the Scan Universe). `claude_logs` reads it twice over — the
//! inbox's prefiltered sweep, and the typed full reading the other views are
//! moving onto (ADR 0001 § the one log reader) — so a fixture that satisfies
//! only one of them is a trap.
//!
//! [`SessionLog`] emits the line shapes those readings look for, in the schema
//! the real logs use: a `type` per line, `cwd`/`gitBranch`/`timestamp` on the
//! conversation lines, tool calls as `tool_use` blocks inside an assistant
//! `message` (a NotebookEdit naming its target `notebook_path`), per-turn
//! `usage` on every assistant line, injected bodies marked `isMeta`, a
//! `git commit` announcement in a user line's `toolUseResult`, and the
//! interrupt markers a cut-short turn leaves on a plain user line. Titles ride
//! their own line types (`ai-title`, `custom-title`, `last-prompt`).
//! [`fixture_session`] is the canonical small Session.
//! **Subagent transcripts** (ADR 0004 § the worktree lane; ADR 0002 §
//! subagent usage) are built with `SessionOpts::sidechain(true)` and written
//! with [`SessionLog::save_subagent`].
//!
//! # API shape (read this once)
//!
//! Python takes keyword arguments; Rust does not. The twin uses the
//! **options-struct pattern**: every Python function with keyword-only
//! parameters has a plain form (`turn("x")`) and a `_with` form taking a
//! struct with `Default` and chained setters (`turn_with("x",
//! TurnOpts::new().mid_turn(true))`). Mutators take and return `self` by
//! value, so a chain reads like the Python one; `save`/`to_jsonl` borrow.
//! Extra `**tool_input` keywords become an ordered `.input("key", json!(..))`
//! list (order is output order).
//!
//! # Differences from Python (deliberate)
//!
//! * **Clock.** Python defaults `start` to the real clock minus an hour. A
//!   Rust test must be deterministic, so the default is the fixed constant
//!   [`default_start`] (`2026-03-04T11:00:00Z`) — exactly what the Python
//!   builder produces with `datetime.now()` frozen at
//!   `2026-03-04T12:00:00Z`, which is how the golden files were generated.
//!   A test that needs the Recent Window or the cost month passes
//!   `.start(an_hour_ago())` (reads `standup::clock::now()`).
//! * **Mtimes.** Python sets none (`write_text` only); neither does this.
//!
//! Include from a test crate with `#[path = "support/sessions.rs"] mod
//! sessions;` **and** `#[path = "support/pyjson.rs"] mod pyjson;`. Output is byte-identical to Python's (`pyjson::py_json_dumps`).

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::{json, Map, Value};

// The including test crate must also declare
// `#[path = "support/pyjson.rs"] mod pyjson;` (one declaration per crate:
// clippy's `duplicate_mod` forbids loading the file twice).
use crate::pyjson::{iso_z, py_json_dumps};

/// A priced model (see `standup::rates::CARD`) so a fixture's turns cost
/// something other than None.
pub const MODEL: &str = "claude-sonnet-5";

/// One assistant turn's usage, in the shape the logs actually carry.
pub fn default_usage() -> Value {
    json!({
        "input_tokens": 12,
        "output_tokens": 340,
        "cache_read_input_tokens": 27_996,
        "cache_creation_input_tokens": 3_500,
        "cache_creation": {"ephemeral_5m_input_tokens": 3_500,
                           "ephemeral_1h_input_tokens": 0},
        "service_tier": "standard",
        "speed": "standard",
    })
}

/// Python's `STEP`: a minute between conversation lines.
pub fn default_step() -> Duration {
    Duration::minutes(1)
}

/// The fixed default start (see the module docs): one `DEFAULT_AGE` (an hour)
/// before `2026-03-04T12:00:00Z`.
pub fn default_start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 4, 11, 0, 0).unwrap()
}

/// Python's real default (`now - DEFAULT_AGE`), for the tests that need a
/// Session inside the Recent Window / current month. Reads the one allowed
/// clock, `standup::clock::now()`.
pub fn an_hour_ago() -> DateTime<Utc> {
    standup::clock::now() - Duration::hours(1)
}

/// Claude Code's directory name for a project: the cwd with every
/// non-alphanumeric character replaced by a dash
/// (`/Users/arjun/x` -> `-Users-arjun-x`). Per code point, ASCII
/// alphanumerics only, like Python's `re.sub(r"[^A-Za-z0-9]", "-", cwd)`.
pub fn project_dir_name(cwd: &str) -> String {
    cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

// -- options -------------------------------------------------------------

/// Constructor options of [`SessionLog`] (options-struct pattern; defaults are
/// Python's dataclass defaults).
#[derive(Clone, Debug)]
pub struct SessionOpts {
    pub session_id: String,
    pub cwd: String,
    pub branch: String,
    pub version: String,
    /// `None` -> [`default_start`].
    pub start: Option<DateTime<Utc>>,
    /// Gap between consecutive conversation lines (ADR 0004 § the Activity
    /// State: a fixture that can only step by a minute cannot express a
    /// one-second rule).
    pub step: Duration,
    /// Every conversation line's `isSidechain` flag.
    pub sidechain: bool,
}

impl Default for SessionOpts {
    fn default() -> Self {
        SessionOpts {
            session_id: "1a2b3c4d-0000-4000-8000-000000000001".into(),
            cwd: "/tmp/tt".into(),
            branch: "main".into(),
            version: "2.0.0".into(),
            start: None,
            step: default_step(),
            sidechain: false,
        }
    }
}

impl SessionOpts {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn session_id(mut self, v: impl Into<String>) -> Self {
        self.session_id = v.into();
        self
    }
    pub fn cwd(mut self, v: impl Into<String>) -> Self {
        self.cwd = v.into();
        self
    }
    pub fn branch(mut self, v: impl Into<String>) -> Self {
        self.branch = v.into();
        self
    }
    pub fn version(mut self, v: impl Into<String>) -> Self {
        self.version = v.into();
        self
    }
    pub fn start(mut self, v: DateTime<Utc>) -> Self {
        self.start = Some(v);
        self
    }
    pub fn step(mut self, v: Duration) -> Self {
        self.step = v;
        self
    }
    pub fn sidechain(mut self, v: bool) -> Self {
        self.sidechain = v;
        self
    }
}

/// `turn(..., model=, usage=, mid_turn=)` options; also the shared shape for
/// `thinking`.
#[derive(Clone, Debug)]
pub struct TurnOpts {
    pub model: String,
    pub usage: Option<Value>,
    pub mid_turn: bool,
}

impl Default for TurnOpts {
    fn default() -> Self {
        TurnOpts { model: MODEL.into(), usage: None, mid_turn: false }
    }
}

impl TurnOpts {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn model(mut self, v: impl Into<String>) -> Self {
        self.model = v.into();
        self
    }
    pub fn usage(mut self, v: Value) -> Self {
        self.usage = Some(v);
        self
    }
    /// A preamble text block flushed as its own line, carrying the message's
    /// `tool_use` stop reason while naming no tool (ADR 0004 § the Activity
    /// State).
    pub fn mid_turn(mut self, v: bool) -> Self {
        self.mid_turn = v;
        self
    }
}

/// `edit(file_path, *, tool=, model=, usage=, mid_turn=, **tool_input)`.
#[derive(Clone, Debug)]
pub struct EditOpts {
    pub tool: String,
    pub model: String,
    pub usage: Option<Value>,
    pub mid_turn: bool,
    /// The `**tool_input` keywords, in call order.
    pub input: Vec<(String, Value)>,
}

impl Default for EditOpts {
    fn default() -> Self {
        EditOpts {
            tool: "Edit".into(),
            model: MODEL.into(),
            usage: None,
            mid_turn: false,
            input: Vec::new(),
        }
    }
}

impl EditOpts {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn tool(mut self, v: impl Into<String>) -> Self {
        self.tool = v.into();
        self
    }
    pub fn model(mut self, v: impl Into<String>) -> Self {
        self.model = v.into();
        self
    }
    pub fn usage(mut self, v: Value) -> Self {
        self.usage = Some(v);
        self
    }
    pub fn mid_turn(mut self, v: bool) -> Self {
        self.mid_turn = v;
        self
    }
    /// One more `tool_input` keyword (after the path key).
    pub fn input(mut self, key: impl Into<String>, v: Value) -> Self {
        self.input.push((key.into(), v));
        self
    }
}

/// `call(tool, *, model=, usage=, mid_turn=, **tool_input)`.
#[derive(Clone, Debug)]
pub struct CallOpts {
    pub model: String,
    pub usage: Option<Value>,
    pub mid_turn: bool,
    pub input: Vec<(String, Value)>,
}

impl Default for CallOpts {
    fn default() -> Self {
        CallOpts { model: MODEL.into(), usage: None, mid_turn: false, input: Vec::new() }
    }
}

impl CallOpts {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn model(mut self, v: impl Into<String>) -> Self {
        self.model = v.into();
        self
    }
    pub fn usage(mut self, v: Value) -> Self {
        self.usage = Some(v);
        self
    }
    pub fn mid_turn(mut self, v: bool) -> Self {
        self.mid_turn = v;
        self
    }
    pub fn input(mut self, key: impl Into<String>, v: Value) -> Self {
        self.input.push((key.into(), v));
        self
    }
}

/// `interrupt(*, shutdown=, tagged=, text=)`.
#[derive(Clone, Debug)]
pub struct InterruptOpts {
    pub shutdown: bool,
    pub tagged: bool,
    pub text: String,
}

impl Default for InterruptOpts {
    fn default() -> Self {
        InterruptOpts { shutdown: false, tagged: false, text: "[Request interrupted by user]".into() }
    }
}

impl InterruptOpts {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn shutdown(mut self, v: bool) -> Self {
        self.shutdown = v;
        self
    }
    pub fn tagged(mut self, v: bool) -> Self {
        self.tagged = v;
        self
    }
    pub fn text(mut self, v: impl Into<String>) -> Self {
        self.text = v.into();
        self
    }
}

/// `commit(sha, subject, *, branch=, files=)`.
#[derive(Clone, Debug)]
pub struct CommitOpts {
    pub branch: Option<String>,
    pub files: i64,
}

impl Default for CommitOpts {
    fn default() -> Self {
        CommitOpts { branch: None, files: 1 }
    }
}

impl CommitOpts {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn branch(mut self, v: impl Into<String>) -> Self {
        self.branch = Some(v.into());
        self
    }
    pub fn files(mut self, v: i64) -> Self {
        self.files = v;
        self
    }
}

/// `save_subagent(..., description=, agent_type=)`.
#[derive(Clone, Debug)]
pub struct SubagentOpts {
    pub description: String,
    pub agent_type: String,
}

impl Default for SubagentOpts {
    fn default() -> Self {
        SubagentOpts { description: "Fix the fixture".into(), agent_type: "general-purpose".into() }
    }
}

impl SubagentOpts {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn description(mut self, v: impl Into<String>) -> Self {
        self.description = v.into();
        self
    }
    pub fn agent_type(mut self, v: impl Into<String>) -> Self {
        self.agent_type = v.into();
        self
    }
}

// -- the log -------------------------------------------------------------

/// One Session's JSONL, built line by line. Every mutator returns `self`.
#[derive(Clone, Debug)]
pub struct SessionLog {
    pub session_id: String,
    pub cwd: String,
    pub branch: String,
    pub version: String,
    pub step: Duration,
    pub sidechain: bool,
    /// Each line is a `Value::Object`, keys in emission order.
    pub lines: Vec<Value>,
    /// `(model, usage)` per assistant turn, in the order they were added —
    /// what a cost test compares against without re-deriving the Rate Card.
    pub usages: Vec<(String, Value)>,
    clock: DateTime<Utc>,
    /// The id of the most recent `tool_use` block, so a result line can name
    /// the call it answers.
    last_tool_id: Option<String>,
}

impl SessionLog {
    pub fn new(opts: SessionOpts) -> Self {
        SessionLog {
            session_id: opts.session_id,
            cwd: opts.cwd,
            branch: opts.branch,
            version: opts.version,
            step: opts.step,
            sidechain: opts.sidechain,
            lines: Vec::new(),
            usages: Vec::new(),
            clock: opts.start.unwrap_or_else(default_start),
            last_tool_id: None,
        }
    }

    // -- lines ------------------------------------------------------------

    /// A user turn, plus the `last-prompt` line Claude Code writes beside it —
    /// the title of last resort.
    pub fn prompt(mut self, text: &str) -> Self {
        self.conversation("user", json!({"role": "user", "content": text}), vec![]);
        let leaf = self.uuid();
        self.lines.push(json!({"type": "last-prompt", "sessionId": self.session_id,
                               "lastPrompt": text, "leafUuid": leaf}));
        self
    }

    /// A user line Claude Code injected rather than one you typed — marked
    /// `isMeta`. Never a prompt.
    pub fn meta(mut self, text: &str) -> Self {
        self.conversation("user", json!({"role": "user", "content": text}),
                          vec![("isMeta", json!(true))]);
        self
    }

    pub fn ai_title(mut self, title: &str) -> Self {
        self.lines.push(json!({"type": "ai-title", "sessionId": self.session_id,
                               "aiTitle": title}));
        self
    }

    pub fn custom_title(mut self, title: &str) -> Self {
        self.lines.push(json!({"type": "custom-title", "sessionId": self.session_id,
                               "customTitle": title}));
        self
    }

    /// A plain assistant turn, `"Working on it."`.
    pub fn turn_default(self) -> Self {
        self.turn("Working on it.")
    }

    /// A plain assistant turn, carrying per-turn `usage` like the real ones.
    pub fn turn(self, text: &str) -> Self {
        self.turn_with(text, TurnOpts::default())
    }

    /// [`turn`](Self::turn) with options; `mid_turn` is the shape that traps a
    /// reader of `stop_reason` alone (ADR 0004 § the Activity State).
    pub fn turn_with(mut self, text: &str, o: TurnOpts) -> Self {
        let reason = stop_reason(o.mid_turn);
        self.assistant(vec![json!({"type": "text", "text": text})], &o.model,
                       o.usage.as_ref(), reason);
        self
    }

    /// An assistant turn that opens on a hidden `thinking` block before its
    /// prose (`text` defaults to `"Working on it."` in Python).
    pub fn thinking(self, thought: &str) -> Self {
        self.thinking_with(thought, "Working on it.", TurnOpts::default())
    }

    /// `thinking(thought, text, model=, usage=)`; `mid_turn` is ignored, as
    /// Python's has no such parameter.
    pub fn thinking_with(mut self, thought: &str, text: &str, o: TurnOpts) -> Self {
        self.assistant(
            vec![json!({"type": "thinking", "thinking": thought, "signature": "sig"}),
                 json!({"type": "text", "text": text})],
            &o.model, o.usage.as_ref(), "end_turn");
        self
    }

    /// The user line Claude Code writes when a turn is cut short (untagged
    /// by default, because that is what nearly every real interrupt looks
    /// like; ADR 0004 § the Activity State).
    pub fn interrupt(self) -> Self {
        self.interrupt_with(InterruptOpts::default())
    }

    pub fn interrupt_with(mut self, o: InterruptOpts) -> Self {
        let mut extra: Vec<(&str, Value)> = Vec::new();
        if o.tagged {
            if o.shutdown {
                extra.push(("interruptedByShutdown", json!(true)));
            } else {
                extra.push(("interruptedMessageId", json!(self.uuid())));
            }
        }
        self.conversation(
            "user",
            json!({"role": "user", "content": [{"type": "text", "text": o.text}]}),
            extra);
        self
    }

    /// An assistant turn whose `tool_use` block edits `file_path` (absolute,
    /// or `claude_logs` ignores it).
    pub fn edit(self, file_path: &str) -> Self {
        self.edit_with(file_path, EditOpts::default())
    }

    /// [`edit`](Self::edit) with options. A `NotebookEdit` names its target
    /// `notebook_path`, not `file_path` — the real schema's alias.
    pub fn edit_with(mut self, file_path: &str, o: EditOpts) -> Self {
        let path_key = if o.tool == "NotebookEdit" { "notebook_path" } else { "file_path" };
        let mut input = Map::new();
        input.insert(path_key.into(), json!(file_path));
        for (k, v) in o.input {
            input.insert(k, v);
        }
        let block = json!({
            "type": "tool_use",
            "id": format!("toolu_{:024}", self.lines.len()),
            "name": o.tool,
            "input": Value::Object(input),
            "caller": {"type": "direct"},
        });
        self.last_tool_id = block["id"].as_str().map(str::to_owned);
        self.assistant(vec![block], &o.model, o.usage.as_ref(), stop_reason(o.mid_turn));
        self
    }

    /// An assistant turn whose `tool_use` block calls a tool that edits no
    /// file — a Call in the Watch's feed, a shape key in a Loop.
    pub fn call(self, tool: &str) -> Self {
        self.call_with(tool, CallOpts::default())
    }

    pub fn call_with(mut self, tool: &str, o: CallOpts) -> Self {
        let mut input = Map::new();
        for (k, v) in o.input {
            input.insert(k, v);
        }
        let block = json!({
            "type": "tool_use",
            "id": format!("toolu_{:024}", self.lines.len()),
            "name": tool,
            "input": Value::Object(input),
            "caller": {"type": "direct"},
        });
        self.last_tool_id = block["id"].as_str().map(str::to_owned);
        self.assistant(vec![block], &o.model, o.usage.as_ref(), stop_reason(o.mid_turn));
        self
    }

    /// The user line a tool's result rides back on: a `tool_result` block plus
    /// the `toolUseResult` field, and no prose — never a prompt.
    pub fn tool_result(self, output: &str) -> Self {
        self.tool_result_with(output, "")
    }

    /// `prose` adds a typed text block beside the result (ADR 0001 § the one
    /// log reader); empty adds none.
    pub fn tool_result_with(mut self, output: &str, prose: &str) -> Self {
        let id = self
            .last_tool_id
            .clone()
            .unwrap_or_else(|| format!("toolu_{:024}", self.lines.len()));
        let mut content = vec![json!({"type": "tool_result", "content": output,
                                      "tool_use_id": id})];
        if !prose.is_empty() {
            content.push(json!({"type": "text", "text": prose}));
        }
        self.conversation(
            "user",
            json!({"role": "user", "content": content}),
            vec![("toolUseResult", json!({"stdout": output, "stderr": "",
                                          "interrupted": false, "isImage": false,
                                          "noOutputExpected": false}))]);
        self
    }

    /// The `git commit` announcement Standup captures a hash from: a user line
    /// whose `toolUseResult.stdout` opens with `[<branch> <sha>] <subject>`.
    pub fn commit(self, sha: &str, subject: &str) -> Self {
        self.commit_with(sha, subject, CommitOpts::default())
    }

    pub fn commit_with(self, sha: &str, subject: &str, o: CommitOpts) -> Self {
        let branch = o.branch.unwrap_or_else(|| self.branch.clone());
        let plural = if o.files != 1 { "s" } else { "" };
        let stdout = format!("[{branch} {sha}] {subject}\n {f} file{plural} changed, \
                              {f} insertion(+)\n", f = o.files);
        self.tool_result(&stdout)
    }

    // -- output -------------------------------------------------------------

    pub fn to_jsonl(&self) -> String {
        self.lines.iter().map(|l| py_json_dumps(l) + "\n").collect()
    }

    /// Write the log under `projects_dir` in Claude Code's own layout
    /// (`<cwd-slug>/<sessionId>.jsonl`) and return its path.
    pub fn save(&self, projects_dir: &Path) -> PathBuf {
        let d = projects_dir.join(project_dir_name(&self.cwd));
        fs::create_dir_all(&d).unwrap();
        let log = d.join(format!("{}.jsonl", self.session_id));
        fs::write(&log, self.to_jsonl()).unwrap();
        log
    }

    pub fn save_subagent(&self, projects_dir: &Path, parent: &SessionLog) -> PathBuf {
        self.save_subagent_with(projects_dir, parent, SubagentOpts::default())
    }

    /// Write the log as a **subagent transcript** of `parent`: under the
    /// *parent's* project directory
    /// (`<parent-cwd-slug>/<parent-session-id>/subagents/agent-<id>.jsonl`),
    /// beside an `agent-<id>.meta.json` carrying the spawn `description`
    /// (ADR 0004 § the worktree lane). This log's `cwd` is where the agent
    /// worked and its `session_id` the bare agent id; build it with
    /// `sidechain(true)`.
    pub fn save_subagent_with(&self, projects_dir: &Path, parent: &SessionLog,
                              o: SubagentOpts) -> PathBuf {
        let d = projects_dir
            .join(project_dir_name(&parent.cwd))
            .join(&parent.session_id)
            .join("subagents");
        fs::create_dir_all(&d).unwrap();
        let log = d.join(format!("agent-{}.jsonl", self.session_id));
        fs::write(&log, self.to_jsonl()).unwrap();
        let meta = json!({"agentType": o.agent_type, "description": o.description,
                          "spawnedWithWorktree": self.cwd != parent.cwd,
                          "worktreePath": self.cwd, "spawnDepth": 1});
        fs::write(d.join(format!("agent-{}.meta.json", self.session_id)),
                  py_json_dumps(&meta)).unwrap();
        log
    }

    // -- internals ----------------------------------------------------------

    fn assistant(&mut self, content: Vec<Value>, model: &str, usage: Option<&Value>,
                 stop_reason: &str) {
        let u = usage.cloned().unwrap_or_else(default_usage);
        let message = json!({
            "role": "assistant", "type": "message", "model": model,
            "id": format!("msg_{:024}", self.lines.len()), "content": content,
            "stop_reason": stop_reason, "usage": u.clone(),
        });
        self.conversation("assistant", message, vec![]);
        self.usages.push((model.to_owned(), u));
    }

    fn conversation(&mut self, etype: &str, message: Value, extra: Vec<(&str, Value)>) {
        self.clock += self.step;
        let mut m = Map::new();
        m.insert("type".into(), json!(etype));
        m.insert("message".into(), message);
        m.insert("cwd".into(), json!(self.cwd));
        m.insert("gitBranch".into(), json!(self.branch));
        m.insert("sessionId".into(), json!(self.session_id));
        m.insert("uuid".into(), json!(self.uuid()));
        m.insert("parentUuid".into(), Value::Null);
        m.insert("isSidechain".into(), json!(self.sidechain));
        m.insert("userType".into(), json!("external"));
        m.insert("timestamp".into(), json!(iso_z(self.clock)));
        m.insert("version".into(), json!(self.version));
        for (k, v) in extra {
            m.insert(k.into(), v);
        }
        self.lines.push(Value::Object(m));
    }

    fn uuid(&self) -> String {
        let head: String = self.session_id.chars().take(24).collect();
        format!("{head}{:012}", self.lines.len())
    }
}

fn stop_reason(mid_turn: bool) -> &'static str {
    if mid_turn { "tool_use" } else { "end_turn" }
}

/// Options of [`fixture_session_with`] (`fixture_session`'s keywords, plus an
/// explicit `start`, which Python cannot take).
#[derive(Clone, Debug)]
pub struct FixtureOpts {
    pub session_id: String,
    pub sha: String,
    pub branch: String,
    pub start: Option<DateTime<Utc>>,
}

impl Default for FixtureOpts {
    fn default() -> Self {
        FixtureOpts {
            session_id: "1a2b3c4d-0000-4000-8000-000000000001".into(),
            sha: "abc1234".into(),
            branch: "main".into(),
            start: None,
        }
    }
}

impl FixtureOpts {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn session_id(mut self, v: impl Into<String>) -> Self {
        self.session_id = v.into();
        self
    }
    pub fn sha(mut self, v: impl Into<String>) -> Self {
        self.sha = v.into();
        self
    }
    pub fn branch(mut self, v: impl Into<String>) -> Self {
        self.branch = v.into();
        self
    }
    pub fn start(mut self, v: DateTime<Utc>) -> Self {
        self.start = Some(v);
        self
    }
}

/// The canonical small Session: a title, two edits, one captured commit hash,
/// and priced per-turn usage on every assistant line. Edits are
/// `<cwd>/alpha.py` and `<cwd>/beta.py`, so pointing this at a scratch repo
/// that holds those files is all an attribution test needs.
pub fn fixture_session(cwd: &str) -> SessionLog {
    fixture_session_with(cwd, FixtureOpts::default())
}

pub fn fixture_session_with(cwd: &str, o: FixtureOpts) -> SessionLog {
    let mut opts = SessionOpts::new().session_id(o.session_id).cwd(cwd).branch(o.branch.clone());
    opts.start = o.start;
    SessionLog::new(opts)
        .prompt("teach the inbox to read a fixture")
        .ai_title("Teach the inbox to read")
        .edit(&format!("{cwd}/alpha.py"))
        .edit_with(&format!("{cwd}/beta.py"),
                   EditOpts::new().tool("Write").input("content", json!("print('two')\n")))
        .turn("Committing.")
        .commit_with(&o.sha, "Add alpha and beta",
                     CommitOpts::new().branch(o.branch).files(2))
}
