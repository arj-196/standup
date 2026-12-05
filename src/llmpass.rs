//! One LLM pass — the seam every paid pass goes through
//! (ADR 0003 § the LLM-pass seam).
//!
//! A **Pass** is prompt and model in; a **Result** is text plus priceable
//! `usage` out. Session Brief generation, the Audit's Expert Panel fan-out and
//! `standup install`'s doctor probe reach a model only through here, so
//! everything that surrounds a pass — locking, digesting, output parsing,
//! storing, itemising Overhead — is testable against a fake transport returning
//! canned text, with no `claude` binary and no network.
//!
//! Two rules live in the seam rather than once per generator, because both are
//! statements about *a pass*, not about a Brief or an Audit:
//!
//! - **an empty result is a failure.** A pass that returned nothing produced no
//!   claim, and an artifact is never stored partial (ADR 0003 § the shared model).
//! - **a pass that outruns its timeout is a failure**, named by its label. Each
//!   transport spells a timeout in its own dialect; a caller sees one `PassError`.
//!
//! Both transports live here too, and the seam picks one from a pass's *shape*
//! rather than letting a generator name it: a single pass goes through
//! `claude -p` (`run`), a fan-out through the Agent SDK (`run_all`). Neither is
//! an accident — see the ADR section for why one transport cannot serve both.
//!
//! Rust shape: Python's `Transport = Callable[[Pass], Result]` is the
//! [`Transport`] trait, with a blanket impl so any plain `fn`/closure of the
//! right signature *is* a transport (`claude_cli`, `agent_sdk`, a test fake).
//! Python's exception classes become the [`TransportError`] enum (an enum with
//! data: one variant per `except` arm of `_guard`). Python's `Result` keeps its
//! name, so inside this file the std type is spelled `StdResult`.

use std::collections::hash_map::RandomState;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::result::Result as StdResult;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

/// Seconds; every caller sets its own.
pub const DEFAULT_TIMEOUT: f64 = 120.0;

/// A pass produced no usable text: empty result, timeout, or a transport that
/// failed. The one error type a generator has to know about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassError(pub String);

impl PassError {
    pub fn new(msg: impl Into<String>) -> Self {
        PassError(msg.into())
    }
}

impl fmt::Display for PassError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PassError {}

/// How a transport failed, in the three shapes `_guard` tells apart.
/// Python raises any exception type; Rust names the three that matter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// Already a `PassError` (the transport wrote its own text): passes
    /// through the seam untouched.
    Pass(PassError),
    /// `TimeoutError` / `subprocess.TimeoutExpired`: the seam rewrites it as
    /// `"<label>: timed out after <N>s"`; the carried text is not shown.
    Timeout(String),
    /// Any other exception; carries Python's `str(e)`, shown after the label.
    Other(String),
}

/// One request to a model.
///
/// `prompt` is the instruction; `context` is bulk evidence (a transcript
/// digest, a siblings table, an Expert's claims). They are separate because the
/// `claude -p` transport pipes the evidence on **stdin** — a 120 KB digest must
/// never become an argv — and because the split says which half a prompt change
/// is a change to (ADR 0003 § the LLM-pass seam).
///
/// Python's dataclass defaults live in [`Pass::new`]; set the rest with struct
/// update syntax: `Pass { context: d, ..Pass::new("brief", m, p) }`.
#[derive(Debug, Clone, PartialEq)]
pub struct Pass {
    /// names the pass in progress output and Overhead
    pub label: String,
    pub model: String,
    pub prompt: String,
    pub context: String,
    pub cwd: Option<String>,
    /// seconds
    pub timeout: f64,
}

impl Pass {
    pub fn new(label: impl Into<String>, model: impl Into<String>, prompt: impl Into<String>) -> Self {
        Pass {
            label: label.into(),
            model: model.into(),
            prompt: prompt.into(),
            context: String::new(),
            cwd: None,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// What a pass answered, plus the `usage` its Overhead is priced from.
/// `usage` is an insertion-ordered JSON object (`serde_json` with
/// `preserve_order`), Python's `dict | None`.
#[derive(Debug, Clone, PartialEq)]
pub struct Result {
    pub label: String,
    pub model: String,
    pub text: String,
    pub usage: Option<Map<String, Value>>,
}

impl Result {
    /// The `{label, model, usage}` row an Audit's frontmatter itemises and a
    /// `cost` view prices (ADR 0003 § the Audit). Key order is Python's.
    pub fn overhead_row(&self) -> Map<String, Value> {
        let mut row = Map::new();
        row.insert("label".into(), Value::String(self.label.clone()));
        row.insert("model".into(), Value::String(self.model.clone()));
        row.insert(
            "usage".into(),
            self.usage.clone().map(Value::Object).unwrap_or(Value::Null),
        );
        row
    }
}

/// Python's `Transport = Callable[[Pass], Result]`. `Sync` is a supertrait
/// because `run_all` calls one transport from several threads at once.
pub trait Transport: Sync {
    fn call(&self, p: &Pass) -> StdResult<Result, TransportError>;
}

/// Blanket impl: every `Fn(&Pass) -> …` (a `fn` item or a closure) is a
/// transport, just as any callable is in Python.
impl<F> Transport for F
where
    F: Fn(&Pass) -> StdResult<Result, TransportError> + Sync,
{
    fn call(&self, p: &Pass) -> StdResult<Result, TransportError> {
        self(p)
    }
}

// ── the seam ───────────────────────────────────────────────────────────────

/// One pass, through `claude -p` unless a transport is injected.
///
/// Fails with `PassError` — and only `PassError` — when the pass produced
/// nothing usable.
pub fn run(p: &Pass, transport: Option<&dyn Transport>) -> StdResult<Result, PassError> {
    let default: &dyn Transport = &claude_cli;
    guard(p, transport.unwrap_or(default))
}

/// A fan-out of passes in parallel, through the Agent SDK unless a transport is
/// injected. Results come back **in the caller's order** (the panel's shape is
/// code, and both the concluder's sections and the Overhead itemisation are
/// read off it), while `progress` fires per pass as it lands — completion
/// order, on the calling thread, as `as_completed` does (ADR 0003 § the
/// LLM-pass seam).
///
/// The first failure *to land* fails the whole fan-out: a panel missing an
/// Expert is a different panel, not a cheaper one. After it, `progress` fires
/// no more. Accepted cost — the failing call still waits for its siblings to
/// finish, because a running subprocess cannot be cancelled the way a
/// coroutine could (`thread::scope` joins every thread before returning).
pub fn run_all<I, F>(
    passes: I,
    transport: Option<&dyn Transport>,
    mut progress: F,
) -> StdResult<Vec<Result>, PassError>
where
    I: IntoIterator<Item = Pass>,
    F: FnMut(&Result),
{
    let default: &dyn Transport = &agent_sdk;
    let t = transport.unwrap_or(default);
    let todo: Vec<Pass> = passes.into_iter().collect();
    if todo.is_empty() {
        return Ok(Vec::new());
    }
    let mut out: Vec<Option<Result>> = todo.iter().map(|_| None).collect();
    let mut failed: Option<PassError> = None;
    // `thread::scope` lets the spawned threads borrow `todo` and `t` from this
    // stack frame; the scope cannot end until every thread has joined.
    thread::scope(|s| {
        let (tx, rx) = mpsc::channel();
        for (i, p) in todo.iter().enumerate() {
            let tx = tx.clone();
            s.spawn(move || {
                let _ = tx.send((i, guard(p, t)));
            });
        }
        drop(tx);
        // the channel yields in completion order: Python's `as_completed`
        for (i, landed) in rx {
            if failed.is_some() {
                continue; // Python has raised out of the loop; siblings still run out
            }
            match landed {
                Ok(res) => {
                    progress(&res);
                    out[i] = Some(res);
                }
                Err(e) => failed = Some(e),
            }
        }
    });
    if let Some(e) = failed {
        return Err(e);
    }
    Ok(out.into_iter().flatten().collect())
}

/// The two rules, applied to every pass whatever ran it.
fn guard(p: &Pass, transport: &dyn Transport) -> StdResult<Result, PassError> {
    let res = match transport.call(p) {
        Ok(res) => res,
        Err(TransportError::Pass(e)) => return Err(e),
        Err(TransportError::Timeout(_)) => {
            return Err(PassError(format!(
                "{}: timed out after {}s",
                p.label,
                py_format_0f(p.timeout)
            )))
        }
        // the seam is the one place that knows a transport failure must reach a
        // generator as a failed *pass*, never as the transport's own error type
        Err(TransportError::Other(msg)) => return Err(PassError(format!("{}: {}", p.label, msg))),
    };
    if py_strip(&res.text).is_empty() {
        return Err(PassError(format!("{}: empty result from {}", p.label, p.model)));
    }
    Ok(res)
}

// ── transports ─────────────────────────────────────────────────────────────

/// `claude -p` in print mode: the keyless path verified for the Session Brief
/// (ADR 0003 § the shared model).
///
/// `--output-format json` is what makes the run's own `usage` readable, so
/// Brief Overhead is priced from the same object every other turn is;
/// `--no-session-persistence` keeps a generation out of `~/.claude/projects`,
/// where Standup would otherwise read its own pass back as a Session. Evidence
/// rides stdin, never argv. The environment is inherited unchanged.
pub fn claude_cli(p: &Pass) -> StdResult<Result, TransportError> {
    let argv = [
        "claude",
        "-p",
        p.prompt.as_str(),
        "--model",
        p.model.as_str(),
        "--output-format",
        "json",
        "--no-session-persistence",
    ];
    let cwd = p.cwd.as_deref().filter(|c| !c.is_empty()); // `p.cwd or None`
    let fail = |msg: String| TransportError::Pass(PassError(format!("{}: {}", p.label, msg)));
    let (status, stdout, stderr) = match communicate(&argv, &p.context, cwd, p.timeout) {
        Ok(Some(done)) => done,
        Ok(None) => {
            return Err(TransportError::Timeout(format!(
                "Command 'claude -p' timed out after {} seconds",
                p.timeout
            )))
        }
        Err(e) if e.raw_os_error().is_none() && e.kind() == io::ErrorKind::InvalidInput => {
            // Python raises ValueError (not OSError) for a NUL in argv or cwd
            return Err(TransportError::Other("embedded null byte".into()));
        }
        Err(e) => {
            return Err(fail(format!(
                "could not run claude -p ({})",
                py_oserror(&e, argv[0], cwd)
            )))
        }
    };
    // `text=True` decodes stdout, then stderr; a bad byte is a UnicodeDecodeError,
    // which `claude_cli` does not catch, so `_guard` shows it after the label
    let stdout = py_decode_utf8(stdout).map_err(TransportError::Other)?;
    py_decode_utf8(stderr).map_err(TransportError::Other)?;
    let code = returncode(status);
    if code != 0 {
        return Err(fail(format!("claude -p exited {code}")));
    }
    let data: Value = match serde_json::from_str(&stdout) {
        Ok(v) => v,
        Err(_) => return Err(fail("unreadable json from claude -p".into())),
    };
    let Value::Object(data) = data else {
        return Err(fail("unreadable json from claude -p".into()));
    };
    let usage = match data.get("usage") {
        Some(Value::Object(u)) => Some(u.clone()),
        _ => None,
    };
    // `str(data.get("result") or "")`
    let text = match data.get("result") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    Ok(Result { label: p.label.clone(), model: p.model.clone(), text, usage })
}

/// The Claude Agent SDK transport — the programmatic face of `claude -p`,
/// driving the same binary and inheriting the same login (ADR 0003 § the
/// LLM-pass seam). One turn, no tools, no user settings: an Expert judges the
/// evidence it was handed and nothing else, which is what keeps a panel's cost
/// predictable.
///
/// Python calls `claude_agent_sdk.query(prompt, ClaudeAgentOptions(model,
/// max_turns=1, allowed_tools=[], setting_sources=[], cwd))` under
/// `asyncio.wait_for(timeout)`. Rust has no SDK, so [`agent_sdk_with`] speaks
/// the SDK's stream-json wire protocol to the binary directly, ported from
/// `claude-agent-sdk` [`AGENT_SDK_VERSION`]; this is that call on `claude`.
pub fn agent_sdk(p: &Pass) -> StdResult<Result, TransportError> {
    agent_sdk_with(OsStr::new("claude"), p)
}

/// The one prompt the Agent SDK transport sends: instruction, a blank line,
/// then the evidence — or the instruction alone when there is no evidence.
pub fn agent_sdk_prompt(p: &Pass) -> String {
    if p.context.is_empty() {
        p.prompt.clone()
    } else {
        format!("{}\n\n{}", p.prompt, p.context)
    }
}

// ── the Agent SDK's wire protocol ──────────────────────────────────────────

/// The `claude-agent-sdk` release whose wire protocol [`agent_sdk_with`]
/// speaks, sent as `CLAUDE_AGENT_SDK_VERSION` exactly as that SDK sends it.
pub const AGENT_SDK_VERSION: &str = "0.2.128";

/// The SDK's `_DEFAULT_MAX_BUFFER_SIZE`: the longest stdout message it reads,
/// counted in characters.
const MAX_BUFFER_SIZE: usize = 1024 * 1024;

/// The `query()` call of [`agent_sdk`], against `program` — `claude` in
/// production, a fake in tests (ADR 0003 § the LLM-pass seam). Blocking: it
/// runs on one of `run_all`'s scoped threads, with no async runtime.
///
/// What goes over the wire, in order (each line is Python's `json.dumps` to
/// the byte — `", "`/`": "` separators, non-ASCII `\u`-escaped):
///
/// 1. spawn `program` with the SDK's argv (below), the inherited environment
///    minus `CLAUDECODE`, plus `CLAUDE_CODE_ENTRYPOINT=sdk-py`,
///    `CLAUDE_AGENT_SDK_VERSION` and — with a cwd — `PWD`; stderr inherited
///    (the SDK pipes it only for a `stderr` callback), so a chatty CLI can never
///    fill a pipe nobody drains;
/// 2. stdin ← `{"type": "control_request", "request_id": "req_1_<8 hex>",
///    "request": {"subtype": "initialize", "hooks": null}}`, then **wait** for
///    the matching `control_response` (an `error` subtype fails the pass with
///    its `error`; no answer within `max(CLAUDE_CODE_STREAM_CLOSE_TIMEOUT ms,
///    60 s)` fails it as `Control request timeout: initialize`);
/// 3. stdin ← `{"type": "user", "session_id": "", "message": {"role": "user",
///    "content": <prompt>}, "parent_tool_use_id": null}`, then stdin is
///    **closed at once** — with no hooks and no SDK MCP servers the SDK does not
///    wait for the result first;
/// 4. stdout is read line by line until EOF: blank and non-`{` lines are
///    skipped, a `{` line that is not JSON fails the pass; the last `result`
///    message gives `text` (`result or ""`) and `usage` (kept only if an object);
/// 5. EOF, then the exit code: non-zero fails the pass — with the last
///    `is_error` result's errors when the CLI reported one.
///
/// A `control_request` from the CLI is answered as the SDK answers it when
/// nothing is registered (`can_use_tool` → "canUseTool callback is not
/// provided", an unknown MCP server → a JSON-RPC error, …) while stdin is still
/// open, and dropped once it is closed, as the SDK's handler then fails to
/// write. Every failure is [`TransportError::Other`] carrying the text the SDK
/// raises, so `guard` shows `"<label>: <text>"` exactly as `_guard` does; the
/// deadline is [`TransportError::Timeout`].
///
/// Deliberate differences from the Python SDK (ADR 0003 § the LLM-pass seam):
///
/// - **binary**: the SDK prefers its bundled `claude`, then `claude` on PATH;
///   Rust has none bundled and runs `program` (PATH-resolved when bare). A
///   missing binary reads `Claude Code not found at: <program>`.
/// - **no version probe**: Rust behaves as if `CLAUDE_AGENT_SDK_SKIP_VERSION_CHECK`
///   were set. The probe (`claude -v`, 2 s budget) only logs a warning below
///   2.0.0 and never changes the conversation; it would cost a second spawn per
///   Expert.
/// - **teardown**: on a timeout, an error or an early `{"type": "end"}`, the SDK
///   closes stdin, waits up to 5 s, then SIGTERM, then SIGKILL; Rust kills and
///   reaps at once — the pass has already failed or finished.
/// - **not ported**, because this call never registers them: hooks,
///   `can_use_tool`, SDK MCP servers, the session store, task-lifecycle
///   tracking (it only delays closing stdin when hooks or SDK MCP servers
///   exist), OTEL trace propagation, `control_cancel_request` (handlers here
///   never block).
/// - a truthy non-string `result` makes Python's `_guard` crash with an
///   `AttributeError` (not a `PassError`); Rust fails the pass with that text.
/// - approximations: a UTF-8 error's position is per line (Python: per read
///   chunk); `NaN`/`Infinity` in a line fail as bad JSON (Python accepts them);
///   a stdin write error reads `Failed to write to process stdin: [Errno N] …`;
///   messages queued before the initialize answer are unbounded (Python's
///   buffer of 100 would stall); a bad `CLAUDE_CODE_STREAM_CLOSE_TIMEOUT` fails
///   before spawning (Python spawns first, then fails).
pub fn agent_sdk_with(program: &OsStr, p: &Pass) -> StdResult<Result, TransportError> {
    // `asyncio.wait_for` with a timeout ≤ 0 cancels the call before it starts
    if p.timeout <= 0.0 {
        return Err(TransportError::Timeout(String::new()));
    }
    let deadline = Duration::try_from_secs_f64(p.timeout)
        .ok()
        .and_then(|d| Instant::now().checked_add(d));
    let init_timeout = initialize_timeout()?;
    let cwd = p.cwd.as_deref().filter(|c| !c.is_empty()); // `p.cwd or None`
    let mut child = spawn_cli(program, &p.model, cwd)?;
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    // `Wire` owns the child; its `Drop` kills and reaps it on every early return
    let mut wire = Wire {
        child,
        stdin: stdin.map(spawn_writer),
        events: spawn_reader(stdout),
        deadline,
        pending: None,
        write_broken: false,
        last_error_result_text: None,
        reader_done: false,
        exited: false,
    };
    let (text, usage) = wire.converse(&agent_sdk_prompt(p), init_timeout)?;
    // `msg.result or ""`, then `_guard`'s `res.text.strip()`
    let text = match text {
        Value::String(s) => s,
        v if !py_truthy(&v) => String::new(),
        v => {
            return Err(TransportError::Other(format!(
                "'{}' object has no attribute 'strip'",
                py_type_name(&v)
            )))
        }
    };
    Ok(Result { label: p.label.clone(), model: p.model.clone(), text, usage })
}

/// The SDK's `_build_command` for this one call. `system_prompt=None` sends an
/// empty system prompt; `setting_sources=[]` is `--setting-sources=` (no user,
/// project or local settings).
fn agent_sdk_args(model: &str) -> Vec<String> {
    // FINDING (2026-12-03, claude-agent-sdk 0.2.128, `_build_command`):
    // `allowed_tools=[]` emits NO flag at all — `--allowedTools` is added only
    // for a non-empty list, and the tool-disabling `--tools ""` only when
    // `tools=[]` (a different option, left `None` here). So the Python panel
    // runs with the CLI's default tool set. Mirrored as-is (the captured wire
    // is the referee); whether to add `--tools ""` is the user's open decision
    // (ADR 0003 § the LLM-pass seam, open question).
    [
        "--output-format", "stream-json", "--verbose",
        "--system-prompt", "",
        "--max-turns", "1",
        "--model", model,
        "--setting-sources=",
        "--input-format", "stream-json",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// `int(os.environ.get("CLAUDE_CODE_STREAM_CLOSE_TIMEOUT", "60000"))` ms,
/// floored at 60 s: how long the initialize handshake may take.
fn initialize_timeout() -> StdResult<f64, TransportError> {
    let raw = std::env::var("CLAUDE_CODE_STREAM_CLOSE_TIMEOUT").unwrap_or_else(|_| "60000".into());
    let ms: i64 = py_strip(&raw).parse().map_err(|_| {
        TransportError::Other(format!("invalid literal for int() with base 10: {}", py_repr_str(&raw)))
    })?;
    Ok((ms as f64 / 1000.0).max(60.0))
}

/// `anyio.open_process` as `SubprocessCLITransport.connect` calls it, with its
/// error texts.
fn spawn_cli(program: &OsStr, model: &str, cwd: Option<&str>) -> StdResult<Child, TransportError> {
    let mut cmd = Command::new(program);
    cmd.args(agent_sdk_args(model))
        .env_remove("CLAUDECODE")
        .env("CLAUDE_CODE_ENTRYPOINT", "sdk-py")
        .env("CLAUDE_AGENT_SDK_VERSION", AGENT_SDK_VERSION)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if let Some(dir) = cwd {
        cmd.current_dir(dir).env("PWD", dir);
    }
    let shown = program.to_string_lossy();
    cmd.spawn().map_err(|e| {
        TransportError::Other(match e.raw_os_error() {
            Some(2) => match cwd {
                Some(dir) if !Path::new(dir).exists() => format!("Working directory does not exist: {dir}"),
                _ => format!("Claude Code not found at: {shown}"),
            },
            None if e.kind() == io::ErrorKind::InvalidInput => {
                "Failed to start Claude Code: embedded null byte".into()
            }
            _ => format!("Failed to start Claude Code: {}", py_oserror(&e, &shown, cwd)),
        })
    })
}

/// One stdout read, as the reader thread hands it over.
enum Event {
    /// a complete line, without its `\n`
    Line(Vec<u8>),
    /// bytes after the last `\n` at EOF
    Tail(Vec<u8>),
    Eof,
    ReadError(String),
}

/// What the SDK's message stream hands its consumer.
enum Item {
    Msg(Map<String, Value>),
    /// the reader failed: the consumer raises this text
    Fail(String),
}

/// One step of the reader (`Query._read_messages`).
enum Pump {
    Nothing,
    Item(Item),
    /// the initialize request was answered: `Err` carries the text it raises
    InitDone(StdResult<(), String>),
    /// stdout ended and nothing more will arrive
    Ended,
    /// the wait's own bound passed
    Deadline,
    /// the pass's deadline passed while waiting for the exit code
    TimedOut,
}

/// A stdin write the writer thread performs, and where it reports back.
type WriteJob = (Vec<u8>, mpsc::Sender<io::Result<()>>);

/// The SDK's `Query` over `SubprocessCLITransport`, as one blocking state
/// machine. Two helper threads keep every wait bounded by the deadline: one
/// reads stdout into a channel (the calling thread `recv_timeout`s on it), one
/// writes stdin (so a CLI that stops reading cannot block the caller past the
/// deadline). Both are detached, never joined: a grandchild holding a pipe
/// must not hang the pass.
struct Wire {
    child: Child,
    /// the writer thread's inbox; dropping it closes stdin (`end_input`)
    stdin: Option<mpsc::Sender<WriteJob>>,
    events: mpsc::Receiver<Event>,
    deadline: Option<Instant>,
    /// the initialize request's id while its answer is outstanding
    pending: Option<String>,
    /// a write failed: the transport is no longer ready for writing
    write_broken: bool,
    /// `Query._last_error_result_text`
    last_error_result_text: Option<String>,
    reader_done: bool,
    exited: bool,
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.stdin = None;
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Wire {
    /// `process_query` for a string prompt: initialize, send the prompt, close
    /// stdin, then consume messages to the end. Returns the last result's raw
    /// `result` value and its `usage` if that is an object.
    fn converse(
        &mut self,
        prompt: &str,
        init_timeout: f64,
    ) -> StdResult<(Value, Option<Map<String, Value>>), TransportError> {
        let id = format!("req_1_{}", random_hex8());
        self.pending = Some(id.clone());
        let init = serde_json::json!({
            "type": "control_request",
            "request_id": id,
            "request": {"subtype": "initialize", "hooks": null},
        });
        self.write(&py_json_dumps(&init))?;
        let init_deadline = Duration::try_from_secs_f64(init_timeout)
            .ok()
            .and_then(|d| Instant::now().checked_add(d));
        let until = match (self.deadline, init_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // messages that land before the handshake wait for the consumer, in order
        let mut queued: VecDeque<Item> = VecDeque::new();
        loop {
            match self.pump(until) {
                Pump::InitDone(Ok(())) => break,
                Pump::InitDone(Err(e)) => return Err(TransportError::Other(e)),
                Pump::Item(it) => queued.push_back(it),
                Pump::Nothing => {}
                Pump::TimedOut => return Err(TransportError::Timeout(String::new())),
                Pump::Ended | Pump::Deadline => {
                    // stdout is over (or the bound passed): nobody will answer, so
                    // whichever of the two timers comes first fires
                    if let Some(t) = until {
                        thread::sleep(t.saturating_duration_since(Instant::now()));
                    }
                    if self.deadline.is_some_and(|d| Instant::now() >= d) {
                        return Err(TransportError::Timeout(String::new()));
                    }
                    return Err(TransportError::Other("Control request timeout: initialize".into()));
                }
            }
        }

        let user = serde_json::json!({
            "type": "user",
            "session_id": "",
            "message": {"role": "user", "content": prompt},
            "parent_tool_use_id": null,
        });
        self.write(&py_json_dumps(&user))?;
        self.stdin = None; // `wait_for_result_and_end_input`: nothing to wait for

        let (mut text, mut usage) = (Value::Null, None);
        loop {
            let item = match queued.pop_front() {
                Some(it) => it,
                None => match self.pump(self.deadline) {
                    Pump::Item(it) => it,
                    Pump::Nothing | Pump::InitDone(_) => continue,
                    Pump::Ended => break,
                    Pump::Deadline | Pump::TimedOut => return Err(TransportError::Timeout(String::new())),
                },
            };
            // `Query.receive_messages`, then `parse_message`, then the caller's loop
            let msg = match item {
                Item::Fail(e) => return Err(TransportError::Other(e)),
                Item::Msg(m) => m,
            };
            match msg.get("type").and_then(Value::as_str) {
                Some("end") => break,
                Some("error") => {
                    let e = msg.get("error").cloned().unwrap_or_else(|| Value::String("Unknown error".into()));
                    return Err(TransportError::Other(py_str(&e)));
                }
                _ => {}
            }
            if parse_message(&msg).map_err(TransportError::Other)? {
                text = msg.get("result").cloned().unwrap_or(Value::Null);
                usage = match msg.get("usage") {
                    Some(Value::Object(u)) => Some(u.clone()),
                    _ => None,
                };
            }
        }
        Ok((text, usage))
    }

    /// `SubprocessCLITransport.write`: one line to stdin, bounded by the deadline.
    fn write(&mut self, line: &str) -> StdResult<(), TransportError> {
        let not_ready = || TransportError::Other("ProcessTransport is not ready for writing".into());
        let Some(tx) = self.stdin.as_ref().filter(|_| !self.write_broken) else {
            return Err(not_ready());
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        if tx.send((format!("{line}\n").into_bytes(), reply_tx)).is_err() {
            return Err(not_ready());
        }
        let reply = match self.deadline {
            None => reply_rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            Some(d) => reply_rx.recv_timeout(d.saturating_duration_since(Instant::now())),
        };
        match reply {
            Ok(Ok(())) => Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(TransportError::Timeout(String::new())),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.write_broken = true;
                Err(not_ready())
            }
            Ok(Err(e)) => {
                self.write_broken = true;
                Err(TransportError::Other(format!("Failed to write to process stdin: {}", py_strerror(&e))))
            }
        }
    }

    /// Receive one stdout event (waiting at most until `until`) and route it.
    fn pump(&mut self, until: Option<Instant>) -> Pump {
        if self.reader_done {
            return Pump::Ended;
        }
        let ev = match until {
            None => self.events.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            Some(t) => self.events.recv_timeout(t.saturating_duration_since(Instant::now())),
        };
        match ev {
            Err(mpsc::RecvTimeoutError::Timeout) => Pump::Deadline,
            Err(mpsc::RecvTimeoutError::Disconnected) | Ok(Event::Eof) => self.on_eof(),
            Ok(Event::Line(bytes)) => self.on_line(bytes, false),
            Ok(Event::Tail(bytes)) => self.on_line(bytes, true),
            Ok(Event::ReadError(e)) => self.fail(e, false),
        }
    }

    /// `_read_messages_impl` after the last line: wait for the exit code.
    fn on_eof(&mut self) -> Pump {
        let code = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break returncode(status),
                Ok(None) => {}
                Err(_) => break -1,
            }
            if self.deadline.is_some_and(|d| Instant::now() >= d) {
                return Pump::TimedOut;
            }
            thread::sleep(Duration::from_millis(5));
        };
        self.exited = true;
        if code == 0 {
            self.reader_done = true;
            return Pump::Ended;
        }
        // `ProcessError("Command failed with exit code N", exit_code=N,
        // stderr="Check stderr output for details")`, as `str()` renders it
        self.fail(
            format!("Command failed with exit code {code} (exit code: {code})\nError output: Check stderr output for details"),
            true,
        )
    }

    /// `_LineFramer` + `guard` + `_parse_stdout_line`, then routing. A tail
    /// that is not JSON is a write cut off mid-line: dropped, not an error.
    fn on_line(&mut self, bytes: Vec<u8>, tail: bool) -> Pump {
        let line = match py_decode_utf8(bytes) {
            Ok(s) => s,
            Err(e) => return self.fail(e, false),
        };
        if line.chars().count() > MAX_BUFFER_SIZE {
            return self.fail(
                format!("Failed to decode JSON: JSON message exceeded maximum buffer size of {MAX_BUFFER_SIZE} bytes..."),
                false,
            );
        }
        let line = py_strip(&line);
        if line.is_empty() || !line.starts_with('{') {
            return Pump::Nothing; // blank, or non-JSON noise such as `[SandboxDebug] …`
        }
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(m)) => self.route(m),
            _ if tail => Pump::Nothing,
            _ => {
                let head: String = line.chars().take(100).collect();
                self.fail(format!("Failed to decode JSON: {head}..."), false)
            }
        }
    }

    /// The reader raised: an outstanding initialize request raises the error
    /// itself; otherwise the consumer gets it — rewritten to the CLI's own
    /// error text when a process exit follows an `is_error` result.
    fn fail(&mut self, raw: String, process_error: bool) -> Pump {
        self.reader_done = true;
        if self.pending.take().is_some() {
            return Pump::InitDone(Err(raw));
        }
        let text = match (&self.last_error_result_text, process_error) {
            (Some(t), true) => format!("Claude Code returned an error result: {t}"),
            _ => raw,
        };
        Pump::Item(Item::Fail(text))
    }

    /// `Query._read_messages`' routing of one parsed message.
    fn route(&mut self, msg: Map<String, Value>) -> Pump {
        let ty = msg.get("type").and_then(Value::as_str);
        match ty {
            Some("control_response") => {
                // `message.get("response", {})`, then `.get(...)` on it
                let empty = Map::new();
                let response = match msg.get("response") {
                    None => &empty,
                    Some(Value::Object(r)) => r,
                    Some(other) => {
                        let e = format!("'{}' object has no attribute 'get'", py_type_name(other));
                        return self.fail(e, false);
                    }
                };
                let request_id = response.get("request_id");
                if let Some(e) = request_id.and_then(py_unhashable) {
                    return self.fail(e, false);
                }
                let ours = matches!((&self.pending, request_id), (Some(p), Some(Value::String(r))) if p == r);
                if !ours {
                    return Pump::Nothing;
                }
                self.pending = None;
                if response.get("subtype").and_then(Value::as_str) == Some("error") {
                    let e = response.get("error").cloned().unwrap_or_else(|| Value::String("Unknown error".into()));
                    return Pump::InitDone(Err(py_str(&e)));
                }
                Pump::InitDone(Ok(()))
            }
            Some("control_request") => {
                self.answer(&msg);
                Pump::Nothing
            }
            Some("control_cancel_request" | "transcript_mirror") => Pump::Nothing,
            _ => {
                if ty == Some("result") {
                    self.last_error_result_text = if msg.get("is_error").is_some_and(py_truthy) {
                        match error_result_text(&msg) {
                            Ok(t) => Some(t),
                            Err(e) => return self.fail(e, false),
                        }
                    } else {
                        None
                    };
                } else if !(ty == Some("system")
                    && msg.get("subtype").and_then(Value::as_str) == Some("session_state_changed"))
                {
                    self.last_error_result_text = None;
                }
                Pump::Item(Item::Msg(msg))
            }
        }
    }

    /// `Query._handle_control_request` with nothing registered: every request
    /// is refused the way the SDK refuses it. A request missing `request_id`,
    /// `request` or its `subtype` kills the SDK's handler before it answers, so
    /// it gets no answer here either; once stdin is closed nothing is written.
    fn answer(&mut self, msg: &Map<String, Value>) {
        if self.stdin.is_none() || self.write_broken {
            return;
        }
        let (Some(request_id), Some(Value::Object(data))) = (msg.get("request_id"), msg.get("request")) else {
            return;
        };
        let Some(subtype) = data.get("subtype") else {
            return;
        };
        let outcome: StdResult<Value, String> = match subtype.as_str() {
            Some("can_use_tool") if !data.contains_key("input") => Err("'input'".into()),
            Some("can_use_tool") => Err("canUseTool callback is not provided".into()),
            Some("hook_callback") => match data.get("callback_id") {
                None => Err("'callback_id'".into()),
                Some(id) => Err(py_unhashable(id).unwrap_or_else(|| format!("No hook callback found for ID: {}", py_str(id)))),
            },
            Some("mcp_message") => {
                let (server, message) = (data.get("server_name"), data.get("message"));
                match (server, message) {
                    (Some(s), Some(m)) if py_truthy(s) && py_truthy(m) => match (s, m) {
                        (Value::String(s), Value::Object(m)) => Ok(serde_json::json!({"mcp_response": {
                            "jsonrpc": "2.0",
                            "id": m.get("id").cloned().unwrap_or(Value::Null),
                            "error": {"code": -32601, "message": format!("Server '{s}' not found")},
                        }})),
                        _ => Err(String::new()), // a failed `assert isinstance(...)`
                    },
                    _ => Err("Missing server_name or message for MCP request".into()),
                }
            }
            _ => Err(format!("Unsupported control request subtype: {}", py_str(subtype))),
        };
        let response = match outcome {
            Ok(r) => serde_json::json!({"type": "control_response", "response": {
                "subtype": "success", "request_id": request_id, "response": r,
            }}),
            Err(e) => serde_json::json!({"type": "control_response", "response": {
                "subtype": "error", "request_id": request_id, "error": e,
            }}),
        };
        // a failed answer is the handler task's own death: silent, but the
        // transport is no longer ready for writing
        let _ = self.write(&py_json_dumps(&response));
    }
}

/// The text `Query` keeps for an `is_error` result: `"; ".join(errors)`, or
/// the subtype when that is empty. `Err` is the `TypeError` a bad `errors`
/// raises in the reader.
fn error_result_text(msg: &Map<String, Value>) -> StdResult<String, String> {
    let joined = match msg.get("errors").filter(|v| py_truthy(v)) {
        None => String::new(),
        Some(Value::Array(items)) => {
            let mut parts = Vec::with_capacity(items.len());
            for (i, v) in items.iter().enumerate() {
                match v {
                    Value::String(s) => parts.push(s.as_str()),
                    other => {
                        return Err(format!(
                            "sequence item {i}: expected str instance, {} found",
                            py_type_name(other)
                        ))
                    }
                }
            }
            parts.join("; ")
        }
        Some(Value::String(s)) => s.chars().map(String::from).collect::<Vec<_>>().join("; "),
        Some(Value::Object(o)) => o.keys().cloned().collect::<Vec<_>>().join("; "),
        Some(_) => return Err("can only join an iterable".into()),
    };
    if !joined.is_empty() {
        return Ok(joined);
    }
    Ok(match msg.get("subtype") {
        None => "unknown error".into(),
        Some(v) => py_str(v),
    })
}

/// Why `message_parser.parse_message` raised while reading a field.
enum Miss {
    /// a `KeyError`: the repr of the missing key, which the parser rewraps
    Key(String),
    /// anything else, which escapes the parser as is
    Raw(String),
}

/// `v[key]` with Python's errors.
fn item<'a>(v: &'a Value, key: &str) -> StdResult<&'a Value, Miss> {
    match v {
        Value::Object(m) => field(m, key),
        Value::String(_) => Err(Miss::Raw("string indices must be integers, not 'str'".into())),
        Value::Array(_) => Err(Miss::Raw("list indices must be integers or slices, not str".into())),
        other => Err(Miss::Raw(format!("'{}' object is not subscriptable", py_type_name(other)))),
    }
}

fn field<'a>(m: &'a Map<String, Value>, key: &str) -> StdResult<&'a Value, Miss> {
    m.get(key).ok_or_else(|| Miss::Key(py_repr_str(key)))
}

fn need(m: &Map<String, Value>, keys: &[&str]) -> StdResult<(), Miss> {
    keys.iter().try_for_each(|k| field(m, k).map(|_| ()))
}

/// The content blocks of a user or assistant message, field by field.
fn blocks(raw: &[Value], shapes: &[(&str, &[&str])]) -> StdResult<(), Miss> {
    for b in raw {
        let Value::Object(b) = b else {
            return Err(Miss::Raw(format!("Invalid content block (expected dict, got {})", py_type_name(b))));
        };
        let ty = field(b, "type")?;
        if let Some((_, keys)) = shapes.iter().find(|(name, _)| ty.as_str() == Some(name)) {
            need(b, keys)?;
        }
    }
    Ok(())
}

/// `message_parser.parse_message`, reduced to what it can raise: `Ok(true)`
/// for a `result` message, `Ok(false)` for any other (or an unknown type,
/// which it skips), `Err` with the exception's text.
fn parse_message(data: &Map<String, Value>) -> StdResult<bool, String> {
    let (ty, sub) = (data.get("type"), data.get("subtype"));
    if ty.and_then(Value::as_str) == Some("system")
        && matches!(sub.and_then(Value::as_str), Some("hook_started" | "hook_response"))
    {
        return Ok(false);
    }
    if !ty.is_some_and(py_truthy) {
        return Err("Message missing 'type' field".into());
    }
    let kind = match ty.and_then(Value::as_str) {
        Some(k @ ("user" | "assistant" | "system" | "result" | "stream_event" | "rate_limit_event")) => k,
        _ => return Ok(false),
    };
    let checked = (|| -> StdResult<(), Miss> {
        match kind {
            "user" => {
                if let Value::Array(raw) = item(field(data, "message")?, "content")? {
                    blocks(raw, &[("text", &["text"]), ("tool_use", &["id", "name", "input"]), ("tool_result", &["tool_use_id"])])?;
                }
                Ok(())
            }
            "assistant" => {
                let message = field(data, "message")?;
                let Value::Array(raw) = item(message, "content")? else {
                    let got = py_type_name(item(message, "content")?);
                    return Err(Miss::Raw(format!("Invalid assistant content (expected list, got {got})")));
                };
                blocks(raw, &[
                    ("text", &["text"]),
                    ("thinking", &["thinking", "signature"]),
                    ("tool_use", &["id", "name", "input"]),
                    ("tool_result", &["tool_use_id"]),
                    ("server_tool_use", &["id", "name", "input"]),
                    ("advisor_tool_result", &["tool_use_id", "content"]),
                ])?;
                item(message, "model").map(|_| ())
            }
            "system" => match field(data, "subtype")?.as_str() {
                Some("task_started") => need(data, &["task_id", "description", "uuid", "session_id"]),
                Some("task_progress") => need(data, &["task_id", "description", "usage", "uuid", "session_id"]),
                Some("task_notification") => {
                    need(data, &["task_id", "status", "output_file", "summary", "uuid", "session_id"])
                }
                _ => Ok(()),
            },
            "result" => {
                need(data, &["subtype", "duration_ms", "duration_api_ms", "is_error", "num_turns", "session_id"])?;
                if let Some(d) = data.get("deferred_tool_use").filter(|d| py_truthy(d)) {
                    for k in ["id", "name", "input"] {
                        item(d, k)?;
                    }
                }
                Ok(())
            }
            "stream_event" => need(data, &["uuid", "session_id", "event"]),
            _ => {
                item(field(data, "rate_limit_info")?, "status")?;
                need(data, &["uuid", "session_id"])
            }
        }
    })();
    match checked {
        Ok(()) => Ok(kind == "result"),
        Err(Miss::Key(k)) => Err(format!("Missing required field in {kind} message: {k}")),
        Err(Miss::Raw(e)) => Err(e),
    }
}

/// The stdout reader thread: lines into a channel, so the calling thread can
/// wait on them with `recv_timeout` (the deadline) instead of a blocking read.
fn spawn_reader(stdout: Option<ChildStdout>) -> mpsc::Receiver<Event> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if let Some(stdout) = stdout {
            let mut r = BufReader::new(stdout);
            loop {
                let mut buf = Vec::new();
                match r.read_until(b'\n', &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        let ev = if buf.last() == Some(&b'\n') {
                            buf.pop();
                            Event::Line(buf)
                        } else {
                            Event::Tail(buf)
                        };
                        if tx.send(ev).is_err() {
                            return; // the pass is over; nobody is listening
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        let _ = tx.send(Event::ReadError(e.to_string()));
                        return;
                    }
                }
            }
        }
        let _ = tx.send(Event::Eof);
    });
    rx
}

/// The stdin writer thread: performs each write it is sent and reports back;
/// stdin closes when its inbox is dropped and the last write has returned.
fn spawn_writer(mut stdin: ChildStdin) -> mpsc::Sender<WriteJob> {
    let (tx, rx) = mpsc::channel::<WriteJob>();
    thread::spawn(move || {
        for (buf, reply) in rx {
            let _ = reply.send(stdin.write_all(&buf).and_then(|()| stdin.flush()));
        }
    });
    tx
}

/// Eight hex digits, as `os.urandom(4).hex()` makes them for a request id.
/// `RandomState` is std's randomly keyed hasher: random enough for an id.
fn random_hex8() -> String {
    let mut h = RandomState::new().build_hasher();
    h.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    format!("{:08x}", h.finish() as u32)
}

/// `json.dumps(v)` with its defaults: `", "` and `": "` separators,
/// `ensure_ascii` (every non-ASCII or control character `\u`-escaped, astral
/// ones as surrogate pairs), floats as `repr`.
fn py_json_dumps(v: &Value) -> String {
    let mut out = String::new();
    py_json_into(v, &mut out);
    out
}

fn py_json_into(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => out.push_str(&i.to_string()),
            (_, Some(u), _) => out.push_str(&u.to_string()),
            (_, _, Some(f)) => out.push_str(&py_float_repr(f)),
            _ => out.push_str(&n.to_string()),
        },
        Value::String(s) => py_json_str_into(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_json_into(x, out);
            }
            out.push(']');
        }
        Value::Object(o) => {
            out.push('{');
            for (i, (k, x)) in o.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_json_str_into(k, out);
                out.push_str(": ");
                py_json_into(x, out);
            }
            out.push('}');
        }
    }
}

fn py_json_str_into(s: &str, out: &mut String) {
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

/// `type(v).__name__` of a value `json.loads` produced.
fn py_type_name(v: &Value) -> &'static str {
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

/// The `TypeError` Python raises for a list or dict used as a dict key.
fn py_unhashable(v: &Value) -> Option<String> {
    match v {
        Value::Array(_) | Value::Object(_) => {
            let t = py_type_name(v);
            Some(format!("cannot use '{t}' as a dict key (unhashable type: '{t}')"))
        }
        _ => None,
    }
}

/// `str(OSError)` without a filename: `[Errno 32] Broken pipe`.
fn py_strerror(e: &io::Error) -> String {
    let Some(errno) = e.raw_os_error() else {
        return e.to_string();
    };
    let full = e.to_string();
    let strerror = full.strip_suffix(&format!(" (os error {errno})")).unwrap_or(&full).to_string();
    format!("[Errno {errno}] {strerror}")
}

// ── subprocess.run(input=…, capture_output=True, timeout=…) ────────────────

/// A finished child: exit status, raw stdout, raw stderr.
type Finished = (ExitStatus, Vec<u8>, Vec<u8>);

/// Run `argv` with `input` on stdin, collecting stdout and stderr. `Ok(None)`
/// is `TimeoutExpired`: the child is killed and reaped, and — as Python does on
/// POSIX — its pipes are not waited on. The deadline covers reading the pipes
/// to EOF too, as `communicate(timeout=…)` does.
fn communicate(
    argv: &[&str],
    input: &str,
    cwd: Option<&str>,
    timeout: f64,
) -> io::Result<Option<Finished>> {
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + Duration::try_from_secs_f64(timeout.max(0.0)).unwrap_or_default();

    let stdin = child.stdin.take();
    let input = input.as_bytes().to_vec();
    // a child that stops reading early is not an error (BrokenPipe ignored, as Python does)
    let writer = thread::spawn(move || {
        if let Some(mut s) = stdin {
            let _ = s.write_all(&input);
        }
    });
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = reader(child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>));
    let err = reader(child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>));

    let status = loop {
        if let Some(status) = child.try_wait()? {
            if out.is_finished() && err.is_finished() {
                break status;
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None); // reader threads are detached, not joined
        }
        thread::sleep(Duration::from_millis(5));
    };
    let _ = writer.join();
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    Ok(Some((status, stdout, stderr)))
}

/// `Popen.returncode`: the exit code, or minus the signal that killed it.
fn returncode(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return -sig;
        }
    }
    -1
}

/// `str(OSError)` as `subprocess` raises it: `[Errno 2] No such file or
/// directory: 'claude'`. Python names the cwd when the child's `chdir` failed
/// and the program otherwise; Rust cannot tell the two apart, so a cwd that is
/// not a directory is taken to be the culprit.
fn py_oserror(e: &io::Error, program: &str, cwd: Option<&str>) -> String {
    let Some(errno) = e.raw_os_error() else {
        return e.to_string();
    };
    let full = e.to_string();
    let suffix = format!(" (os error {errno})");
    let strerror = full.strip_suffix(&suffix).unwrap_or(&full);
    let filename = match cwd {
        Some(dir) if !Path::new(dir).is_dir() => dir,
        _ => program,
    };
    format!("[Errno {errno}] {strerror}: {}", py_repr_str(filename))
}

// ── Python semantics the seam leans on ─────────────────────────────────────

/// `f"{x:.0f}"`: round half to even, like Rust's own `{:.0}`.
fn py_format_0f(x: f64) -> String {
    format!("{x:.0}")
}

/// `str.isspace()`: Unicode White_Space plus U+001C..U+001F, which Python
/// counts and Rust's `char::is_whitespace` does not.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `str.strip()` with no arguments.
fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

/// `bytes.decode("utf-8")`, failing with the text of Python's
/// `UnicodeDecodeError`.
fn py_decode_utf8(bytes: Vec<u8>) -> StdResult<String, String> {
    String::from_utf8(bytes).map_err(|e| {
        let bytes = e.as_bytes();
        let err = e.utf8_error();
        let start = err.valid_up_to();
        let (end, reason) = match err.error_len() {
            None => (bytes.len(), "unexpected end of data"),
            Some(n) => {
                let b = bytes[start];
                let reason = if !(0xC2..=0xF4).contains(&b) {
                    "invalid start byte"
                } else {
                    "invalid continuation byte"
                };
                (start + n, reason)
            }
        };
        if end - start == 1 {
            format!(
                "'utf-8' codec can't decode byte 0x{:02x} in position {start}: {reason}",
                bytes[start]
            )
        } else {
            format!(
                "'utf-8' codec can't decode bytes in position {start}-{}: {reason}",
                end - 1
            )
        }
    })
}

/// Python truthiness of a JSON value.
fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `str(v)` of a value `json.loads` produced.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// `repr(v)` of a value `json.loads` produced.
fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => i.to_string(),
            (_, Some(u), _) => u.to_string(),
            (_, _, Some(f)) => py_float_repr(f),
            _ => n.to_string(),
        },
        Value::String(s) => py_repr_str(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!("{}: {}", py_repr_str(k), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// `repr(float)`: shortest round-trip digits, positional for decimal exponents
/// −4..=15, otherwise `d.ddde±XX`.
fn py_float_repr(f: f64) -> String {
    if f.is_nan() {
        return "nan".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let sci = format!("{f:e}"); // shortest digits, e.g. "-1.5e-5"
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let (sign, mant) = match mant.strip_prefix('-') {
        Some(m) => ("-", m),
        None => ("", mant),
    };
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    if (-4..16).contains(&exp) {
        if exp >= 0 {
            let int_len = exp as usize + 1;
            let padded = format!("{digits:0<int_len$}");
            let (int_part, frac) = padded.split_at(int_len);
            let frac = if frac.is_empty() { "0" } else { frac };
            format!("{sign}{int_part}.{frac}")
        } else {
            let zeros = "0".repeat((-exp - 1) as usize);
            format!("{sign}0.{zeros}{digits}")
        }
    } else {
        let (first, rest) = digits.split_at(1);
        let mant = if rest.is_empty() { first.to_string() } else { format!("{first}.{rest}") };
        let esign = if exp < 0 { '-' } else { '+' };
        format!("{sign}{mant}e{esign}{:02}", exp.abs())
    }
}

/// `repr(str)`: single quotes unless the text holds `'` and no `"`. Escapes
/// cover the ASCII and C1 controls and the Unicode separators; other
/// non-printable code points (format characters, unassigned) print as-is,
/// where Python would escape them.
fn py_repr_str(s: &str) -> String {
    let q = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(q);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == q => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (0x7f..=0xa0).contains(&(c as u32)) || c == '\u{ad}' => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c if c != ' ' && c.is_whitespace() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(q);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_0f_rounds_half_to_even_like_python() {
        // Python: [f'{x:.0f}' for x in (0.5,1.5,2.5,120.0,42,0.4999,1e20)]
        let got: Vec<String> = [0.5, 1.5, 2.5, 120.0, 42.0, 0.4999, 1e20]
            .iter()
            .map(|x| py_format_0f(*x))
            .collect();
        assert_eq!(got, ["0", "2", "2", "120", "42", "0", "100000000000000000000"]);
    }

    #[test]
    fn strip_counts_python_whitespace() {
        assert_eq!(py_strip("\u{1c}\u{1f} \n"), "");
        assert_eq!(py_strip("\u{a0}x\u{3000}"), "x");
        assert_eq!(py_strip("\u{200b}"), "\u{200b}"); // not space in either
    }

    #[test]
    fn utf8_errors_read_as_python_unicode_decode_errors() {
        let cases: [(&[u8], &str); 7] = [
            (b"\xff", "'utf-8' codec can't decode byte 0xff in position 0: invalid start byte"),
            (b"ab\xe2\x82", "'utf-8' codec can't decode bytes in position 2-3: unexpected end of data"),
            (b"\xe2\x82\x28", "'utf-8' codec can't decode bytes in position 0-1: invalid continuation byte"),
            (b"\xe2\x28", "'utf-8' codec can't decode byte 0xe2 in position 0: invalid continuation byte"),
            (b"\xed\xa0\x80", "'utf-8' codec can't decode byte 0xed in position 0: invalid continuation byte"),
            (b"x\xf0\x90\x80", "'utf-8' codec can't decode bytes in position 1-3: unexpected end of data"),
            (b"\xc0\x80", "'utf-8' codec can't decode byte 0xc0 in position 0: invalid start byte"),
        ];
        for (bytes, want) in cases {
            assert_eq!(py_decode_utf8(bytes.to_vec()).unwrap_err(), want);
        }
    }

    #[test]
    fn float_repr_matches_python() {
        let cases = [
            (1e16, "1e+16"),
            (1e-5, "1e-05"),
            (1e-4, "0.0001"),
            (123456789012345.6, "123456789012345.6"),
            (1.5, "1.5"),
            (2.0, "2.0"),
            (-0.0001, "-0.0001"),
            (1e100, "1e+100"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (1234567890123456.0, "1234567890123456.0"),
        ];
        for (f, want) in cases {
            assert_eq!(py_float_repr(f), want);
        }
    }

    #[test]
    fn a_non_string_result_reads_as_python_str() {
        // str({'a': [1, "it's", None, True, 2.5], 'b': 'x"y', 'c': 'a\'b"c', 'd': …})
        let v = serde_json::json!({
            "a": [1, "it's", null, true, 2.5],
            "b": "x\"y",
            "c": "a'b\"c",
            "d": "\u{1}\u{7f}\u{85}\u{a0}\u{2028}\t\u{e9}\u{ad}",
        });
        assert_eq!(
            py_str(&v),
            "{'a': [1, \"it's\", None, True, 2.5], 'b': 'x\"y', 'c': 'a\\'b\"c', \
             'd': '\\x01\\x7f\\x85\\xa0\\u2028\\t\u{e9}\\xad'}"
        );
        assert!(!py_truthy(&serde_json::json!(0)));
        assert!(!py_truthy(&serde_json::json!(0.0)));
        assert!(!py_truthy(&serde_json::json!({})));
    }

    #[test]
    fn json_dumps_is_pythons() {
        // json.dumps({'a':[1,2.5,1e16,None,True],'b':{},'c':[],'d':'\x08\x0c\x01/­\U0001F600','e':-0.0})
        let v = serde_json::json!({
            "a": [1, 2.5, 1e16, null, true], "b": {}, "c": [],
            "d": "\u{8}\u{c}\u{1}/\u{ad}\u{1F600}", "e": -0.0,
        });
        assert_eq!(
            py_json_dumps(&v),
            r#"{"a": [1, 2.5, 1e+16, null, true], "b": {}, "c": [], "d": "\b\f\u0001/\u00ad\ud83d\ude00", "e": -0.0}"#
        );
    }

    #[test]
    fn os_errors_read_as_python_oserror() {
        let e = io::Error::from_raw_os_error(2);
        assert_eq!(
            py_oserror(&e, "claude", None),
            "[Errno 2] No such file or directory: 'claude'"
        );
        assert_eq!(
            py_oserror(&e, "claude", Some("/nonexistent-dir")),
            "[Errno 2] No such file or directory: '/nonexistent-dir'"
        );
        let e = io::Error::from_raw_os_error(13);
        assert_eq!(py_oserror(&e, "/etc/hosts", None), "[Errno 13] Permission denied: '/etc/hosts'");
    }

    /// Runs `git` (the one external binary tests may run) through the same
    /// `communicate` `claude_cli` uses: stdin piped in, stdout captured.
    #[test]
    fn communicate_pipes_stdin_and_captures_stdout() {
        let (status, out, _) = communicate(&["git", "hash-object", "--stdin"], "hello\n", None, 30.0)
            .unwrap()
            .unwrap();
        assert_eq!(returncode(status), 0);
        assert_eq!(String::from_utf8(out).unwrap(), "ce013625030ba8dba906f756967f9e9ca394464a\n");
    }

    #[test]
    fn communicate_reports_a_missing_cwd_as_python_does() {
        let e = communicate(&["git", "--version"], "", Some("/nonexistent-standup-dir"), 30.0).unwrap_err();
        assert_eq!(
            py_oserror(&e, "git", Some("/nonexistent-standup-dir")),
            "[Errno 2] No such file or directory: '/nonexistent-standup-dir'"
        );
    }
}
