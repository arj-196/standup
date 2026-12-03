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

use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::result::Result as StdResult;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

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

/// The Agent SDK transport is not ported: `claude-agent-sdk` has no Rust twin,
/// and its wire protocol is an open decision (ADR 0003 § the LLM-pass seam;
/// docs/rust-port-plan.md § 8 D1). Every call fails, so `run_all` without an
/// injected transport fails as a pass, named by its label.
///
/// What it must do when ported: one turn, no tools, no user settings — an
/// Expert judges the evidence it was handed and nothing else, which is what
/// keeps a panel's cost predictable. The prompt it sends is
/// [`agent_sdk_prompt`].
pub fn agent_sdk(_p: &Pass) -> StdResult<Result, TransportError> {
    Err(TransportError::Other(
        "the Agent SDK transport is not yet ported (ADR 0003 § the LLM-pass seam; plan § 8 D1)"
            .into(),
    ))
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
