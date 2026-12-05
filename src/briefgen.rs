//! Session Brief generator (ADR 0003 § the Session Brief) — the
//! `standup _brief` code path. Port of the retired Python build's `briefgen.py`.
//!
//! Invoked by the Claude Code Stop hook (installed via `standup install`), NOT
//! by the interactive `standup` display command. It reads the hook's stdin
//! JSON and, if the session is worth summarising, spawns a detached background
//! job that runs one Brief pass over a digest of the transcript and writes the
//! Brief to `~/.standup/briefs/<sessionId>.brief.md`.
//!
//! Design (ADR 0003 § the Session Brief):
//! - **out-of-band**: double-forks so the interactive turn is never blocked,
//!   even if the hook's `async: true` is unsupported by the running Claude Code;
//! - **gated**: only sessions with a code footprint (an Edit/Write) get a Brief;
//! - **debounced**: the store's freshness check + a lockfile keep it to ~once
//!   per idle gap, on the one tolerance a reader hedges past;
//! - **turnkey**: the pass reuses the user's existing Claude Code auth — no API
//!   key (verified 2026-07-22, CC 2.1.201);
//! - **cost-tracked**: the pass reports its own `usage`, which is recorded in
//!   the Brief as Brief Overhead and priced by the Rate Card.
//!
//! Three things this module does *not* own. The location, frontmatter and
//! atomic write are the Artifact store's (`artifacts`), reached through
//! `brief::save`. The digest is `transcript::digest` — one rendering behind
//! both artifacts' generators (ADR 0003 § the LLM-pass seam). Reaching a model
//! at all is `llmpass`'s, which owns the empty-result and timeout rules. What
//! is left here is the decision to generate, the prompt, and the reply format.
//!
//! Rust shape: the durable root is a parameter (`*_in` functions take a
//! [`Store`]) where Python rebinds `artifacts.ROOT` in tests, so no test ever
//! reaches the real `~/.standup`.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;

use crate::artifacts::Store;
use crate::claude_logs::EDIT_TOOLS;
use crate::llmpass::{self, Pass, Transport};
use crate::models::Brief;
use crate::{brief, clock, transcript};

pub const MODEL: &str = "claude-haiku-4-5";
/// seconds for the Brief pass
pub const GEN_TIMEOUT: i64 = 120;
/// chars of transcript fed to the summariser
pub const MAX_DIGEST: i64 = 60_000;
/// when over budget: keep this much head + the rest tail
pub const HEAD_DIGEST: i64 = 40_000;

/// The Brief pass's instruction, byte-for-byte Python's `PROMPT`.
pub const PROMPT: &str = concat!(
    "You are summarising a Claude Code coding session for a triage tool. ",
    "Below is a digest of the session (the user's prompts and the assistant's ",
    "actions). Identify the session's PRIMARY objective — what it set out to ",
    "achieve — as one short declarative line. If several objectives ran, pick ",
    "the dominant through-line. Then judge its status.\n\n",
    "Reply in EXACTLY this format, nothing else:\n",
    "OBJECTIVE: <one line, no trailing period, <= 90 chars>\n",
    "STATUS: <one of: done | in-progress | blocked | abandoned>\n",
    "SUMMARY:\n",
    "- <what happened, one bullet>\n",
    "- <optional further bullets / secondary objectives>\n",
);

pub const STATUSES: [&str; 4] = ["done", "in-progress", "blocked", "abandoned"];

// ── gating & debounce ──────────────────────────────────────────────────────

/// Cheap, LLM-free check: did the session make an Edit/Write? Matches the
/// population standup actually displays (footprint sessions).
///
/// Python reads with `errors="replace"` in text mode, so lines split on
/// universal newlines (`\n`, `\r\n`, `\r`); an unreadable path (missing, a
/// directory) is `false`.
fn has_footprint(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    text.split('\n').flat_map(|l| l.split('\r')).any(|line| {
        line.contains("\"tool_use\"") && EDIT_TOOLS.iter().any(|t| line.contains(&format!("\"{t}\"")))
    })
}

/// Claim the generation lock, or decline. A lock older than two generation
/// timeouts is stale and may be stolen; anything younger means a generation is
/// genuinely in flight (ADR 0003 § the Artifact store).
///
/// `create_new` is Python's `O_CREAT | O_EXCL`: atomic, so two racing
/// generators cannot both claim. A stolen lock is not re-created — the file is
/// already there, and the thief's guard removes it on the way out, as Python's
/// `finally` does.
fn take_lock(lock: &Path) -> bool {
    match OpenOptions::new().write(true).create_new(true).open(lock) {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let Ok(modified) = fs::metadata(lock).and_then(|m| m.modified()) else {
                return false;
            };
            // `datetime.fromtimestamp(st_mtime)` keeps microseconds
            let mtime: DateTime<Utc> = modified.into();
            let mtime = DateTime::from_timestamp_micros(mtime.timestamp_micros()).unwrap_or(mtime);
            clock::now() - mtime >= TimeDelta::seconds(GEN_TIMEOUT * 2)
        }
        Err(_) => false,
    }
}

/// The lock's release, tied to scope: an RAII guard (Resource Acquisition Is
/// Initialisation — the value's `Drop` runs on *every* exit from the scope that
/// owns it: an early `return`, a `?`, or a panic unwinding). It is Python's
/// `try: … finally: lock.unlink()`, and like it a failed unlink is ignored.
struct LockGuard(PathBuf);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

// ── the reply format ───────────────────────────────────────────────────────

/// Parse the OBJECTIVE/STATUS/SUMMARY reply into `(objective, status, body)`.
///
/// Read leniently — casing and surrounding prose are not the claim — but never
/// invented: a status outside [`STATUSES`] is no status at all, and an
/// objective-less reply yields `""`, which the caller stores as nothing.
///
/// Python's `splitlines`, `strip`, `upper` and `lower` are Unicode-aware; the
/// private twins below follow them (Python whitespace includes U+001C..U+001F,
/// which Rust's `char::is_whitespace` does not).
pub fn parse_output(text: &str) -> (String, Option<String>, String) {
    let mut objective = String::new();
    let mut status: Option<String> = None;
    let mut body_lines: Vec<&str> = Vec::new();
    let mut in_summary = false;
    for raw in py_splitlines(text) {
        let line = py_rstrip(raw);
        let upper = py_strip(line).to_uppercase();
        if upper.starts_with("OBJECTIVE:") {
            objective = py_strip(after_colon(line)).to_string();
            in_summary = false;
        } else if upper.starts_with("STATUS:") {
            let val = py_strip(after_colon(line)).to_lowercase();
            status = if STATUSES.contains(&val.as_str()) { Some(val) } else { None };
            in_summary = false;
        } else if upper.starts_with("SUMMARY:") {
            in_summary = true;
        } else if in_summary && !py_strip(line).is_empty() {
            body_lines.push(line);
        }
    }
    (objective, status, py_strip(&body_lines.join("\n")).to_string())
}

/// `line.split(":", 1)[1]` — the caller has already seen a `:` in the line.
fn after_colon(line: &str) -> &str {
    line.split_once(':').map(|(_, rest)| rest).unwrap_or("")
}

// ── the write ──────────────────────────────────────────────────────────────

/// Lock, digest, one Brief pass, parse, store; return the Brief's path.
///
/// `Ok(None)` means there was nothing to claim — a generation already in
/// flight, an unreadable session, a failed pass, or a reply with no objective.
/// None of those is an error: a summariser problem must never break the
/// session it summarises, and a Session with no Brief renders title-only.
/// `Err` is the one thing Python lets raise: the store's write failing.
pub fn generate(
    session_id: &str,
    log_path: &Path,
    cwd: Option<&str>,
    transport: Option<&dyn Transport>,
) -> io::Result<Option<PathBuf>> {
    generate_in(&brief::STORE, session_id, log_path, cwd, transport)
}

/// [`generate`] over an explicit store (a test's durable root).
pub fn generate_in(
    store: &Store,
    session_id: &str,
    log_path: &Path,
    cwd: Option<&str>,
    transport: Option<&dyn Transport>,
) -> io::Result<Option<PathBuf>> {
    let lock = store.lock_for(session_id);
    if !take_lock(&lock) {
        return Ok(None);
    }
    // from here on every return path — including `?` and a panic — unlinks
    // the lock when `_guard` goes out of scope
    let _guard = LockGuard(lock);

    let digest = transcript::digest(log_path, MAX_DIGEST, HEAD_DIGEST, &HashSet::new(), false);
    if py_strip(&digest).is_empty() {
        return Ok(None);
    }
    let pass = Pass {
        context: digest,
        cwd: cwd.map(str::to_string),
        timeout: GEN_TIMEOUT as f64,
        ..Pass::new("brief", MODEL, PROMPT)
    };
    let Ok(res) = llmpass::run(&pass, transport) else {
        return Ok(None);
    };
    let (objective, status, body) = parse_output(&res.text);
    if objective.is_empty() {
        return Ok(None);
    }
    let b = Brief {
        session_id: session_id.to_string(),
        objective,
        status,
        generated: Some(clock::now().into()),
        model: Some(res.model),
        body,
        stale: false,
        gen_usage: res.usage,
    };
    brief::save_in(store, &b).map(Some)
}

// ── entry point (called by cli for `standup _brief`) ───────────────────────

/// What the Stop hook asked for, once it has passed every gate that runs
/// *before* the detach: Python's locals at the `_detach()` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookJob {
    pub session_id: String,
    pub log_path: PathBuf,
    pub cwd: Option<String>,
}

/// Everything `run_from_hook_stdin` decides before it detaches: parse the hook
/// JSON, the footprint gate, the debounce. `Ok(None)` is Python's early
/// `return 0`; `Err` carries the exception line Python would die with (a
/// non-object payload, a non-string `transcript_path`), so the caller exits 1.
///
/// Divergences from Python, all on payloads Claude Code never sends: a truthy
/// non-string `session_id` is used as Python's `str()` of it for scalars, but
/// an array/object one is declined; a truthy non-string `cwd` is declined
/// up front (Python would run the pass and fail it — no Brief either way).
pub fn hook_job(input: &[u8], store: &Store) -> Result<Option<HookJob>, String> {
    // `json.load(sys.stdin)`: undecodable or malformed input is `return 0`
    let Ok(text) = std::str::from_utf8(input) else {
        return Ok(None);
    };
    let Ok(data) = serde_json::from_str::<Value>(text) else {
        return Ok(None);
    };
    let Value::Object(data) = data else {
        return Err(format!(
            "AttributeError: '{}' object has no attribute 'get'",
            py_type_name(&data)
        ));
    };
    let session_id = data.get("session_id").unwrap_or(&Value::Null);
    let log = data.get("transcript_path").unwrap_or(&Value::Null);
    let cwd = data.get("cwd").unwrap_or(&Value::Null);
    if !py_truthy(session_id) || !py_truthy(log) {
        return Ok(None);
    }
    let Value::String(log) = log else {
        return Err(format!(
            "TypeError: argument should be a str or an os.PathLike object where __fspath__ returns a str, not '{}'",
            py_type_name(log)
        ));
    };
    let Some(session_id) = py_scalar_str(session_id) else {
        return Ok(None);
    };
    let cwd = match cwd {
        Value::String(s) => Some(s.clone()),
        v if !py_truthy(v) => None,
        _ => return Ok(None),
    };
    let log_path = PathBuf::from(log);
    if !log_path.exists() || !has_footprint(&log_path) {
        return Ok(None);
    }
    if store.written_within_tolerance(&session_id) {
        return Ok(None); // debounce
    }
    Ok(Some(HookJob { session_id, log_path, cwd }))
}

/// `standup _brief`: read the Stop hook's JSON from stdin and maybe generate.
/// Always returns 0 fast — a summariser problem must never break a session.
/// (Python dies with a traceback on a non-object payload; that is exit 1 here,
/// the exception line on stderr.)
pub fn run_from_hook_stdin() -> i32 {
    let mut input = Vec::new();
    if io::stdin().read_to_end(&mut input).is_err() {
        return 0;
    }
    let job = match hook_job(&input, &brief::STORE) {
        Ok(Some(job)) => job,
        Ok(None) => return 0,
        Err(line) => {
            eprintln!("{line}");
            return 1;
        }
    };
    if !detach() {
        return 0; // original process returns immediately; grandchild does the work
    }
    let _ = generate(&job.session_id, &job.log_path, job.cwd.as_deref(), None);
    sys::exit_now(0)
}

/// Double-fork so the heavy work outlives the hook. Returns `true` only in the
/// fully detached grandchild; the original process gets `false` and must
/// exit. If fork is unavailable, runs inline rather than lose the Brief.
fn detach() -> bool {
    sys::detach()
}

/// Python's `os.fork` / `os.setsid` / `os._exit` / `os.dup2`. `std` has no
/// fork, and no crate beyond `Cargo.toml` is allowed, so these are
/// declared straight from the C library `std` already links on Unix — an
/// `extern "C"` block (FFI: foreign function interface), each call `unsafe`
/// because the compiler cannot check C's contract.
#[cfg(unix)]
mod sys {
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    use std::os::raw::c_int;

    extern "C" {
        fn fork() -> c_int;
        fn setsid() -> c_int;
        fn dup2(src: c_int, dst: c_int) -> c_int;
        fn _exit(status: c_int) -> !;
    }

    pub(super) fn detach() -> bool {
        // SAFETY: the hook process is single-threaded at this point, so the
        // child inherits a consistent state; the parent only returns.
        unsafe {
            match fork() {
                pid if pid < 0 => return true, // fork unavailable: run inline
                0 => {}
                _ => return false,
            }
            setsid();
            match fork() {
                pid if pid < 0 => return true,
                0 => {}
                _ => _exit(0),
            }
        }
        if let Ok(devnull) = OpenOptions::new().read(true).write(true).open("/dev/null") {
            for fd in 0..3 {
                // SAFETY: dup2 onto the standard descriptors; a failure is ignored
                unsafe {
                    dup2(devnull.as_raw_fd(), fd);
                }
            }
        }
        true
    }

    pub(super) fn exit_now(status: c_int) -> ! {
        // SAFETY: `_exit` ends the process without running atexit handlers,
        // as Python's `os._exit` does.
        unsafe { _exit(status) }
    }
}

#[cfg(not(unix))]
mod sys {
    pub(super) fn detach() -> bool {
        true
    }
    pub(super) fn exit_now(status: i32) -> ! {
        std::process::exit(status)
    }
}

// ── Python's str/json semantics, privately ─────────────────────────────────

/// `str.isspace`: Rust's whitespace plus the four separators U+001C..U+001F.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

fn py_rstrip(s: &str) -> &str {
    s.trim_end_matches(py_isspace)
}

/// `str.splitlines()`: every Unicode line boundary, `\r\n` as one, no empty
/// trailing line.
fn py_splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let boundary = matches!(
            c,
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !boundary {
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

/// Python truthiness of a JSON value.
fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python's `str()` of a scalar JSON value (what an f-string makes of a
/// non-string `session_id`); `None` for arrays and objects.
fn py_scalar_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(if *b { "True" } else { "False" }.into()),
        Value::Number(n) if n.is_f64() => n.as_f64().map(crate::artifacts::py_float_repr),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitlines_matches_python() {
        // "a\r\nb\rc\x1cd e\n" .splitlines() == ['a','b','c','d','e']
        assert_eq!(py_splitlines("a\r\nb\rc\u{1c}d\u{2028}e\n"), vec!["a", "b", "c", "d", "e"]);
        assert_eq!(py_splitlines(""), Vec::<&str>::new());
        assert_eq!(py_splitlines("\n\n"), vec!["", ""]);
    }

    #[test]
    fn python_whitespace_includes_the_file_separators() {
        assert_eq!(py_strip("\u{1f} x \u{1c}"), "x");
    }
}
