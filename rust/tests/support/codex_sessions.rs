//! Build a Codex Session log the way Codex writes one — the Rust twin of
//! `tests/support/codex_sessions.py`.
//!
//! The second of the two agents Standup reads (ADR 0001 § two dialects, one
//! reading): a rollout under
//! `~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<id>.jsonl`, every line
//! `{timestamp, ordinal, type, payload}`. The shapes it must get right are the
//! ones a Claude-shaped fixture would never exercise: the model on
//! `turn_context` rather than on the usage line, `apply_patch` hunks with
//! cwd-relative paths, `exec_command` as the shell, `token_count` usage that
//! counts cached input *inside* `input_tokens` (ADR 0002 § Codex usage), a
//! `turn_aborted` event as the interrupt, and the `<environment_context>`-style
//! items Codex splices into the user's side of the conversation.
//! [`fixture_codex_session`] is the canonical small one.
//!
//! # API shape
//!
//! Same **options-struct pattern** as `sessions.rs` (Rust has no keyword
//! arguments): a plain method plus a `_with` form taking a `Default` struct
//! with chained setters; mutators take and return `self`. `**args` of `call`
//! become an ordered `Vec<(&str, Value)>`.
//!
//! # Differences from Python (deliberate)
//!
//! * **Clock.** Python defaults `start` to the real clock minus an hour; the
//!   twin defaults to the fixed constant `default_start()`
//!   (`2026-03-04T11:00:00Z`, what Python yields with `now()` frozen at
//!   `12:00:00Z`, which is how the golden files were generated). Pass
//!   `.start(an_hour_ago())` when a test needs the real window.
//! * **Mtimes.** Python sets none; neither does this.
//!
//! Include with `#[path = "support/codex_sessions.rs"] mod codex_sessions;`
//! **and** `#[path = "support/pyjson.rs"] mod pyjson;`.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};

// The including test crate must also declare
// `#[path = "support/pyjson.rs"] mod pyjson;` (one declaration per crate:
// clippy's `duplicate_mod` forbids loading the file twice).
use crate::pyjson::{iso_z_millis, py_json_dumps, py_splitlines};

/// A priced OpenAI model (see `standup::rates::CARD`), deliberately not the
/// newest.
pub const MODEL: &str = "gpt-5.4";

/// The fixed default start (an hour before `2026-03-04T12:00:00Z`).
pub fn default_start() -> DateTime<Utc> {
    use chrono::TimeZone;
    Utc.with_ymd_and_hms(2026, 3, 4, 11, 0, 0).unwrap()
}

/// Python's real default (`now - DEFAULT_AGE`), via `standup::clock::now()`.
pub fn an_hour_ago() -> DateTime<Utc> {
    standup::clock::now() - Duration::hours(1)
}

/// Constructor options of [`CodexLog`] (Python's dataclass fields).
#[derive(Clone, Debug)]
pub struct CodexOpts {
    pub session_id: String,
    pub cwd: String,
    /// `None` writes `"git": null` in `session_meta`.
    pub branch: Option<String>,
    pub model: String,
    /// `user` is a conversation you had; `subagent` and `guardian_review` are
    /// Codex's own auto-review threads, which are no Session (codex_logs).
    pub thread_source: String,
    pub start: Option<DateTime<Utc>>,
    pub step: Duration,
    /// A fork writes `rollout-<ts>-<parent>_<own>.jsonl`; the parent's id.
    pub forked_from: Option<String>,
}

impl Default for CodexOpts {
    fn default() -> Self {
        CodexOpts {
            session_id: "01a00000-0000-7000-8000-000000000001".into(),
            cwd: "/tmp/tt".into(),
            branch: Some("main".into()),
            model: MODEL.into(),
            thread_source: "user".into(),
            start: None,
            step: Duration::minutes(1),
            forked_from: None,
        }
    }
}

impl CodexOpts {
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
        self.branch = Some(v.into());
        self
    }
    /// Python's `branch=None`.
    pub fn no_branch(mut self) -> Self {
        self.branch = None;
        self
    }
    pub fn model(mut self, v: impl Into<String>) -> Self {
        self.model = v.into();
        self
    }
    pub fn thread_source(mut self, v: impl Into<String>) -> Self {
        self.thread_source = v.into();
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
    pub fn forked_from(mut self, v: impl Into<String>) -> Self {
        self.forked_from = Some(v.into());
        self
    }
}

/// `turn(text, *, phase=, usage=, model=)`.
#[derive(Clone, Debug)]
pub struct TurnOpts {
    pub phase: String,
    pub usage: Option<Value>,
    pub model: Option<String>,
}

impl Default for TurnOpts {
    fn default() -> Self {
        TurnOpts { phase: "final_answer".into(), usage: None, model: None }
    }
}

impl TurnOpts {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn phase(mut self, v: impl Into<String>) -> Self {
        self.phase = v.into();
        self
    }
    pub fn usage(mut self, v: Value) -> Self {
        self.usage = Some(v);
        self
    }
    pub fn model(mut self, v: impl Into<String>) -> Self {
        self.model = Some(v.into());
        self
    }
}

/// `usage(usage=None, *, model=None, input_tokens=, cached=, output_tokens=,
/// reasoning_tokens=)`.
#[derive(Clone, Debug)]
pub struct UsageOpts {
    /// A full `token_count` usage object, used verbatim when set.
    pub usage: Option<Value>,
    pub model: Option<String>,
    pub input_tokens: i64,
    pub cached: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
}

impl Default for UsageOpts {
    fn default() -> Self {
        UsageOpts {
            usage: None,
            model: None,
            input_tokens: 30_000,
            cached: 20_000,
            output_tokens: 400,
            reasoning_tokens: 100,
        }
    }
}

impl UsageOpts {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn usage(mut self, v: Value) -> Self {
        self.usage = Some(v);
        self
    }
    pub fn model(mut self, v: impl Into<String>) -> Self {
        self.model = Some(v.into());
        self
    }
    pub fn input_tokens(mut self, v: i64) -> Self {
        self.input_tokens = v;
        self
    }
    pub fn cached(mut self, v: i64) -> Self {
        self.cached = v;
        self
    }
    pub fn output_tokens(mut self, v: i64) -> Self {
        self.output_tokens = v;
        self
    }
    pub fn reasoning_tokens(mut self, v: i64) -> Self {
        self.reasoning_tokens = v;
        self
    }
}

/// One Codex thread's rollout, built line by line. Every mutator returns
/// `self`.
#[derive(Clone, Debug)]
pub struct CodexLog {
    pub session_id: String,
    pub cwd: String,
    pub branch: Option<String>,
    /// The model of the *current* turn (a `usage(model=..)` switches it).
    pub model: String,
    pub thread_source: String,
    pub step: Duration,
    pub forked_from: Option<String>,
    pub lines: Vec<Value>,
    /// `(model, usage-as-the-Rate-Card-reads-it)` per usage line, in order.
    pub usages: Vec<(String, Value)>,
    clock: DateTime<Utc>,
    started_at: DateTime<Utc>,
    last_call_id: Option<String>,
    /// `true` when the last call was a custom tool (`apply_patch`), which is
    /// answered by `custom_tool_call_output` rather than
    /// `function_call_output`.
    last_kind_custom: bool,
    turn_no: i64,
    turn_id: String,
}

impl CodexLog {
    pub fn new(opts: CodexOpts) -> Self {
        let clock = opts.start.unwrap_or_else(default_start);
        let mut log = CodexLog {
            session_id: opts.session_id,
            cwd: opts.cwd,
            branch: opts.branch,
            model: opts.model,
            thread_source: opts.thread_source,
            step: opts.step,
            forked_from: opts.forked_from,
            lines: Vec::new(),
            usages: Vec::new(),
            clock,
            started_at: clock,
            last_call_id: None,
            last_kind_custom: false,
            turn_no: 0,
            turn_id: String::new(),
        };
        log.turn_id = log.new_turn_id();
        let git = match &log.branch {
            Some(b) => json!({"commit_hash": "0".repeat(40), "branch": b,
                              "repository_url": null}),
            None => Value::Null,
        };
        let meta = json!({"id": log.session_id, "session_id": log.session_id,
                          "timestamp": log.iso(), "cwd": log.cwd,
                          "originator": "codex_work_desktop", "cli_version": "0.153.4",
                          "source": "vscode", "thread_source": log.thread_source,
                          "model_provider": "openai", "git": git});
        log.line("session_meta", meta);
        log.turn_context(None);
        log
    }

    // -- turn structure -----------------------------------------------------

    fn new_turn_id(&mut self) -> String {
        self.turn_no += 1;
        let head: String = self.session_id.chars().take(8).collect();
        format!("{head}-turn-{:04}", self.turn_no)
    }

    fn turn_context(&mut self, model: Option<&str>) {
        let m = model.map(str::to_owned).unwrap_or_else(|| self.model.clone());
        let p = json!({"turn_id": self.turn_id, "cwd": self.cwd, "model": m,
                       "approval_policy": "on-request"});
        self.line("turn_context", p);
    }

    /// Start a fresh turn: Codex restates the model (and cwd) on a
    /// `turn_context` line at the top of every turn, and announces
    /// `task_started`. Prompts call this for you.
    pub fn new_turn(self) -> Self {
        self.new_turn_with(None)
    }

    pub fn new_turn_with(mut self, model: Option<&str>) -> Self {
        self.turn_id = self.new_turn_id();
        self.turn_context(model);
        let tid = self.turn_id.clone();
        self.event("task_started", vec![("turn_id", json!(tid))]);
        self
    }

    // -- lines ----------------------------------------------------------------

    /// A user turn: your text as an `input_text` item.
    pub fn prompt(self, text: &str) -> Self {
        self.prompt_with(text, &[])
    }

    /// `injected` are items Codex spliced in beside the text, each its own
    /// item (an `<environment_context>` block, a plugin list, an AGENTS.md
    /// header).
    pub fn prompt_with(mut self, text: &str, injected: &[&str]) -> Self {
        self = self.new_turn();
        let mut items: Vec<Value> =
            injected.iter().map(|t| json!({"type": "input_text", "text": t})).collect();
        items.push(json!({"type": "input_text", "text": text}));
        self.item(json!({"type": "message", "role": "user", "content": items}));
        self
    }

    /// The `<environment_context>` item Codex sends at the top of a thread, as
    /// its own user message — never a prompt.
    pub fn environment(mut self) -> Self {
        let text = format!("<environment_context>\n  <cwd>{}</cwd>\n  <shell>zsh</shell>\n\
                            </environment_context>", self.cwd);
        self.item(json!({"type": "message", "role": "user",
                         "content": [{"type": "input_text", "text": text}]}));
        self
    }

    /// An assistant message, followed by the `token_count` line Codex writes
    /// for the response that produced it — the usage rides a *separate* line
    /// and names no model.
    pub fn turn(self, text: &str) -> Self {
        self.turn_with(text, TurnOpts::default())
    }

    pub fn turn_with(mut self, text: &str, o: TurnOpts) -> Self {
        self.item(json!({"type": "message", "role": "assistant", "phase": o.phase,
                         "content": [{"type": "output_text", "text": text}]}));
        let mut u = UsageOpts::new();
        u.usage = o.usage;
        u.model = o.model;
        self.usage_with(u)
    }

    /// A reasoning item: its content is encrypted, only the summary reads.
    pub fn reasoning(self) -> Self {
        self.reasoning_with("**Planning the change**")
    }

    pub fn reasoning_with(mut self, summary: &str) -> Self {
        self.item(json!({"type": "reasoning",
                         "summary": [{"type": "summary_text", "text": summary}],
                         "encrypted_content": "gAAA\u{2026}"}));
        self
    }

    /// One `token_count` event with the default token counts.
    pub fn usage(self) -> Self {
        self.usage_with(UsageOpts::default())
    }

    /// Codex's `input_tokens` *includes* the cached share, so the Rate Card
    /// reads `input_tokens - cached` as the uncached input (ADR 0002 § Codex
    /// usage); `usages` records that reading.
    pub fn usage_with(mut self, o: UsageOpts) -> Self {
        if let Some(m) = &o.model {
            if *m != self.model {
                self.model = m.clone();
                let m = m.clone();
                self.turn_context(Some(&m));
            }
        }
        let u = o.usage.unwrap_or_else(|| {
            json!({"input_tokens": o.input_tokens, "cached_input_tokens": o.cached,
                   "cache_write_input_tokens": 0, "output_tokens": o.output_tokens,
                   "reasoning_output_tokens": o.reasoning_tokens,
                   "total_tokens": o.input_tokens + o.output_tokens})
        });
        self.event("token_count", vec![
            ("info", json!({"total_token_usage": u, "last_token_usage": u,
                            "model_context_window": 258_400})),
            ("rate_limits", Value::Null),
        ]);
        let n = |k: &str| u[k].as_i64().unwrap_or(0);
        let read = json!({
            "input_tokens": n("input_tokens") - n("cached_input_tokens"),
            "output_tokens": n("output_tokens"),
            "cache_read_input_tokens": n("cached_input_tokens"),
            "cache_creation_input_tokens": n("cache_write_input_tokens"),
        });
        self.usages.push((self.model.clone(), read));
        self
    }

    /// An `exec_command` function call — Codex's shell, the one tool whose
    /// argument is a shell command (ADR 0004 § Calls). `workdir` defaults to
    /// the cwd.
    pub fn shell(self, cmd: &str) -> Self {
        let cwd = self.cwd.clone();
        self.shell_in(cmd, &cwd)
    }

    pub fn shell_in(self, cmd: &str, workdir: &str) -> Self {
        self.call("exec_command", vec![("cmd", json!(cmd)), ("workdir", json!(workdir)),
                                       ("max_output_tokens", json!(12_000))])
    }

    /// A `function_call`: `name` with JSON-encoded `arguments` (`args` in
    /// order).
    pub fn call(self, name: &str, args: Vec<(&str, Value)>) -> Self {
        self.call_ns(None, name, args)
    }

    /// As [`call`](Self::call); an MCP tool carries its server as `namespace`
    /// (`mcp__notion`), which the reader folds into the
    /// `mcp__<server>__<tool>` spelling Claude's logs use.
    pub fn call_ns(mut self, namespace: Option<&str>, name: &str,
                   args: Vec<(&str, Value)>) -> Self {
        let call_id = format!("call_{:016}", self.lines.len());
        let mut a = Map::new();
        for (k, v) in args {
            a.insert(k.into(), v);
        }
        let mut payload = json!({"type": "function_call",
                                 "id": format!("fc_{:08}", self.lines.len()),
                                 "name": name,
                                 "arguments": py_json_dumps(&Value::Object(a)),
                                 "call_id": call_id});
        if let Some(ns) = namespace.filter(|s| !s.is_empty()) {
            payload["namespace"] = json!(ns);
        }
        self.last_call_id = Some(call_id);
        self.last_kind_custom = false;
        self.item(payload);
        self
    }

    /// An `apply_patch` custom tool call updating one file (`old`/`new` is the
    /// one-hunk shorthand). `path` is cwd-relative unless absolute.
    pub fn patch(self, path: &str, old: &str, new: &str) -> Self {
        self.patch_hunks(path, &[(old, new)])
    }

    /// Several `(old, new)` sections under one call.
    pub fn patch_hunks(self, path: &str, hunks: &[(&str, &str)]) -> Self {
        let mut body = vec!["*** Begin Patch".to_owned(), format!("*** Update File: {path}")];
        for (o, n) in hunks {
            body.push("@@".into());
            body.extend(py_splitlines(o).into_iter().map(|l| format!("-{l}")));
            body.extend(py_splitlines(n).into_iter().map(|l| format!("+{l}")));
        }
        body.push("*** End Patch".into());
        self.custom("apply_patch", &body.join("\n"))
    }

    /// An `apply_patch` that creates a file.
    pub fn add_file(self, path: &str, content: &str) -> Self {
        let mut body = vec!["*** Begin Patch".to_owned(), format!("*** Add File: {path}")];
        body.extend(py_splitlines(content).into_iter().map(|l| format!("+{l}")));
        body.push("*** End Patch".into());
        self.custom("apply_patch", &body.join("\n"))
    }

    /// The output line for the last call, stating exit status 0 the way
    /// `exec_command` does.
    pub fn result(self, output: &str) -> Self {
        self.result_with(output, Some(0))
    }

    /// `exit_code: None` states no exit status (an `apply_patch` result).
    pub fn result_with(mut self, output: &str, exit_code: Option<i64>) -> Self {
        let head = match exit_code {
            Some(c) => format!("Chunk ID: c1\nWall time: 0.1 seconds\n\
                                Process exited with code {c}\nOutput:\n"),
            None => String::new(),
        };
        let kind = if self.last_kind_custom {
            "custom_tool_call_output"
        } else {
            "function_call_output"
        };
        self.item(json!({"type": kind, "id": format!("fco_{:08}", self.lines.len()),
                         "call_id": self.last_call_id.clone().unwrap_or_default(),
                         "output": format!("{head}{output}")}));
        self
    }

    /// A `git commit` run through the shell, with the announcement Standup
    /// captures a hash from riding its result.
    pub fn commit(self, sha: &str, subject: &str) -> Self {
        self.commit_files(sha, subject, 1)
    }

    pub fn commit_files(self, sha: &str, subject: &str, files: i64) -> Self {
        let branch = self.branch.clone().unwrap_or_else(|| "main".into());
        let plural = if files != 1 { "s" } else { "" };
        self.shell(&format!("git commit -m {}", py_json_dumps(&json!(subject))))
            .result(&format!("[{branch} {sha}] {subject}\n {files} file{plural} changed\n"))
    }

    /// The `turn_aborted` event an interrupted turn ends on.
    pub fn aborted(mut self) -> Self {
        let tid = self.turn_id.clone();
        self.event("turn_aborted", vec![("turn_id", json!(tid)),
                                        ("reason", json!("interrupted"))]);
        self
    }

    /// `task_complete`: the agent handed control back.
    pub fn complete(self) -> Self {
        self.complete_with("Done.")
    }

    pub fn complete_with(mut self, last_message: &str) -> Self {
        let tid = self.turn_id.clone();
        self.event("task_complete", vec![("turn_id", json!(tid)),
                                         ("last_agent_message", json!(last_message))]);
        self
    }

    // -- output -----------------------------------------------------------------

    pub fn file_name(&self) -> String {
        let stamp = self.started_at.format("%Y-%m-%dT%H-%M-%S");
        let ids = match &self.forked_from {
            Some(p) => format!("{p}_{}", self.session_id),
            None => self.session_id.clone(),
        };
        format!("rollout-{stamp}-{ids}.jsonl")
    }

    pub fn to_jsonl(&self) -> String {
        self.lines.iter().map(|l| py_json_dumps(l) + "\n").collect()
    }

    /// Write the rollout under `codex_dir` in Codex's own dated tree
    /// (`sessions/YYYY/MM/DD/`) and return its path.
    pub fn save(&self, codex_dir: &Path) -> PathBuf {
        let d = codex_dir.join("sessions").join(self.started_at.format("%Y/%m/%d").to_string());
        self.write_into(d)
    }

    /// As [`save`](Self::save) but into `archived_sessions/`.
    pub fn save_archived(&self, codex_dir: &Path) -> PathBuf {
        self.write_into(codex_dir.join("archived_sessions"))
    }

    fn write_into(&self, d: PathBuf) -> PathBuf {
        fs::create_dir_all(&d).unwrap();
        let log = d.join(self.file_name());
        fs::write(&log, self.to_jsonl()).unwrap();
        log
    }

    // -- internals ----------------------------------------------------------------

    fn custom(mut self, name: &str, body: &str) -> Self {
        let call_id = format!("call_{:016}", self.lines.len());
        self.last_call_id = Some(call_id.clone());
        self.last_kind_custom = true;
        self.item(json!({"type": "custom_tool_call",
                         "id": format!("ctc_{:08}", self.lines.len()),
                         "status": "completed", "call_id": call_id, "name": name,
                         "input": body}));
        self
    }

    /// `payload.setdefault("internal_chat_message_metadata_passthrough", ..)`
    fn item(&mut self, mut payload: Value) {
        let obj = payload.as_object_mut().unwrap();
        if !obj.contains_key("internal_chat_message_metadata_passthrough") {
            obj.insert("internal_chat_message_metadata_passthrough".into(),
                       json!({"turn_id": self.turn_id}));
        }
        self.line("response_item", payload);
    }

    fn event(&mut self, kind: &str, payload: Vec<(&str, Value)>) {
        let mut p = Map::new();
        p.insert("type".into(), json!(kind));
        for (k, v) in payload {
            p.insert(k.into(), v);
        }
        self.line("event_msg", Value::Object(p));
    }

    fn line(&mut self, ty: &str, payload: Value) {
        self.clock += self.step;
        self.lines.push(json!({"timestamp": self.iso(), "ordinal": self.lines.len(),
                               "type": ty, "payload": payload}));
    }

    fn iso(&self) -> String {
        iso_z_millis(self.clock)
    }
}

/// Options of [`fixture_codex_session_with`] (plus an explicit `start`).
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
            session_id: "01a00000-0000-7000-8000-000000000001".into(),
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

/// The canonical small Codex Session: a prompt, two patched files, one
/// captured commit hash, and priced usage on every response. Edits are
/// `<cwd>/alpha.py` and `<cwd>/beta.py`, written cwd-relative in the patch, as
/// Codex writes them.
pub fn fixture_codex_session(cwd: &str) -> CodexLog {
    fixture_codex_session_with(cwd, FixtureOpts::default())
}

pub fn fixture_codex_session_with(cwd: &str, o: FixtureOpts) -> CodexLog {
    let mut opts = CodexOpts::new().session_id(o.session_id).cwd(cwd).branch(o.branch);
    opts.start = o.start;
    let patched = "Success. Updated the following files:\nM alpha.py";
    let added = "Success. Updated the following files:\nA beta.py";
    CodexLog::new(opts)
        .environment()
        .prompt("teach the inbox to read a rollout")
        .reasoning()
        .turn_with("On it.", TurnOpts::new().phase("commentary"))
        .patch("alpha.py", "x = 1", "x = 2").result_with(patched, None)
        .usage()
        .add_file("beta.py", "print('two')\n").result_with(added, None)
        .usage()
        .commit_files(&o.sha, "Add alpha and beta", 2)
        .turn("Committed.")
        .complete()
}
