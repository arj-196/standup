//! Terminal output primitives, shared by every static view.
//! Port of the retired Python build's `termout.py`.
//!
//! The Triage Inbox (`render`), the Transcript (`transcript`) and the `audit`
//! view (`cli`) all need the same four things before they can print anything:
//! whether colour is on, how wide the terminal is, how to keep a line inside
//! that width, and how to mark a short hex so a Session Handle can never read
//! as a commit hash.
//!
//! Independent of the Watch's colour system (`theme`), which shares none of
//! this. What it *does* share is the claim vocabulary below.
//!
//! ## The `~`-claim renderer
//!
//! An out-of-band Artifact is a claim, never a derived fact, so it is rendered
//! `~`-marked and hedged when its Session moved on (ADR 0003 § the shared
//! model). That rule has one implementation here — `claim_hedges` for the
//! vocabulary, plus the two layouts a claim appears in:
//!
//! - `claim_line` — the inbox and the `cost` drill-down: one clamped line under
//!   a Session's title line, hedges in a dim `(…)` suffix;
//! - `claim_rule` — the Transcript's Brief header and the `audit` header: a
//!   labelled rule across the view, which has room to spell the hedge out.
//!
//! Two layouts, one vocabulary: the surfaces differ in how much room they have,
//! never in whether they hedge.
//!
//! Widths are `i64` because Python's are plain ints: a caller's `width - 4`
//! may go negative, and `clamp` / `claim_rule` must behave as Python does then.

use std::io::IsTerminal;
use std::sync::OnceLock;

use regex::Regex;

/// `ANSI_RE` — an SGR escape, `\033[…m`. Compiled once (`OnceLock` is a
/// thread-safe lazily initialised static).
pub fn ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;]*m").expect("static regex"))
}

/// The honesty glyph, shared with the `likely` attribution tier: what follows
/// is a claim someone made, not something Standup derived (CONTEXT.md →
/// Attribution Tier, Session Brief).
pub const CLAIM: &str = "~";

/// One hedge, two spellings — picked by the room the layout has, never by the
/// surface's own opinion of the artifact (ADR 0003 § the shared model).
pub const STALE_SHORT: &str = "stale";
pub const STALE_LONG: &str = "may be stale — the session continued past it";

/// Plain 16-colour SGR styling, on or off as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub enabled: bool,
}

impl Style {
    pub fn new(enabled: bool) -> Self {
        Style { enabled }
    }

    fn c(&self, code: &str, s: &str) -> String {
        if self.enabled {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    pub fn bold(&self, s: &str) -> String {
        self.c("1", s)
    }
    pub fn dim(&self, s: &str) -> String {
        self.c("2", s)
    }
    pub fn red(&self, s: &str) -> String {
        self.c("31", s)
    }
    pub fn green(&self, s: &str) -> String {
        self.c("32", s)
    }
    pub fn yellow(&self, s: &str) -> String {
        self.c("33", s)
    }
    pub fn cyan(&self, s: &str) -> String {
        self.c("36", s)
    }
}

/// Colour is on when stdout is a terminal and `NO_COLOR` is unset or empty.
pub fn style() -> Style {
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    Style::new(std::io::stdout().is_terminal() && !no_color)
}

/// `shutil.get_terminal_size((100, 24)).columns`: `COLUMNS` first, then the
/// size of the terminal on stdout, then 100.
pub fn term_width() -> usize {
    let env = std::env::var("COLUMNS").ok();
    let env_cols = env.as_deref().and_then(py_int);
    // shutil queries the tty only when COLUMNS (or LINES) is unusable; the
    // column count it returns depends on COLUMNS alone, so skipping the query
    // when COLUMNS is usable changes nothing observable
    let queried = match env_cols {
        Some(c) if c > 0 => None,
        _ => stdout_columns(),
    };
    resolve_columns(env.as_deref(), queried, 100)
}

/// The pure half of `shutil.get_terminal_size`'s column rule: `COLUMNS` when it
/// parses as a positive Python `int`, else the queried tty width when it is
/// non-zero, else `fallback`. `queried` is `None` when the query failed
/// (stdout not a terminal).
pub fn resolve_columns(columns_env: Option<&str>, queried: Option<u16>, fallback: usize) -> usize {
    match columns_env.and_then(py_int) {
        Some(c) if c > 0 => c as usize,
        _ => match queried {
            Some(q) if q > 0 => q as usize,
            _ => fallback,
        },
    }
}

/// Python `int(s)` for a decimal string: surrounding whitespace, one optional
/// sign, digits with single `_` separators. (Python also accepts non-ASCII
/// Unicode digits; nobody sets COLUMNS to those.)
fn py_int(s: &str) -> Option<i64> {
    let t = s.trim_matches(py_isspace);
    let (neg, body) = match t.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    if body.is_empty() || body.starts_with('_') || body.ends_with('_') || body.contains("__") {
        return None;
    }
    if !body.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    let digits: String = body.chars().filter(|c| *c != '_').collect();
    let n: i64 = digits.parse().ok()?;
    Some(if neg { -n } else { n })
}

/// `os.get_terminal_size(1).columns` via the `TIOCGWINSZ` ioctl. std already
/// links the C library, so declaring the one symbol needs no crate.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn stdout_columns() -> Option<u16> {
    #[repr(C)]
    struct WinSize {
        ws_row: u16,
        ws_col: u16,
        ws_xpixel: u16,
        ws_ypixel: u16,
    }
    extern "C" {
        fn ioctl(
            fd: std::os::raw::c_int,
            request: std::os::raw::c_ulong,
            ...
        ) -> std::os::raw::c_int;
    }
    #[cfg(target_os = "macos")]
    const TIOCGWINSZ: std::os::raw::c_ulong = 0x4008_7468;
    #[cfg(target_os = "linux")]
    const TIOCGWINSZ: std::os::raw::c_ulong = 0x5413;

    let mut ws = WinSize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ writes exactly one `struct winsize` through the
    // pointer, which points at a live, correctly laid out (`repr(C)`) value.
    let rc = unsafe { ioctl(1, TIOCGWINSZ, &mut ws as *mut WinSize) };
    if rc == 0 {
        Some(ws.ws_col)
    } else {
        None
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn stdout_columns() -> Option<u16> {
    None
}

/// Python's `str.isspace` per char: Rust's `char::is_whitespace` (Unicode
/// White_Space) plus U+001C..U+001F, which Python counts and Rust does not.
pub(crate) fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// The line's length with SGR escapes removed, in code points (Python `len`;
/// no wcwidth — a wide CJK char counts 1, as in Python).
pub fn visible_len(line: &str) -> usize {
    ansi_re().replace_all(line, "").chars().count()
}

/// Guarantee the line fits; a clamped line loses styling rather than wrap.
pub fn clamp(line: &str, width: i64) -> String {
    if (visible_len(line) as i64) <= width {
        return line.to_string();
    }
    let plain = ansi_re().replace_all(line, "");
    let keep = (width - 1).max(0) as usize;
    let head: String = plain.chars().take(keep).collect();
    format!("{}…", head.trim_end_matches(py_isspace))
}

/// A Session Handle — the only short hex in Standup you can actually type.
///
/// It gets the *stronger* of the two treatments (see `commit_ref`) because it
/// outranks a commit hash: it is an address, not a reference. Cyan is the
/// colour Standup already gives the human's side of a session.
pub fn session_ref(handle: &str, st: &Style) -> String {
    st.cyan(handle)
}

/// The word that says which agent a Session belongs to, dim, for the Sessions
/// that are not Claude Code's — `codex` after a title. A fact read off the
/// log's shape (ADR 0001 § two dialects, one reading), so it is printed bare,
/// never `~`-marked; Claude Code's own carry nothing.
pub fn agent_tag(agent: &str, st: &Style) -> String {
    if agent == "claude" || agent.is_empty() {
        String::new()
    } else {
        format!("  {}", st.dim(agent))
    }
}

/// A commit's short hash, marked so it can never read as a Session Handle.
///
/// The `@` sigil carries the distinction on its own when colour cannot (piped
/// output, NO_COLOR); grey makes the hash recede behind the handle beside it.
pub fn commit_ref(short: &str, st: &Style) -> String {
    st.dim(&format!("@{short}"))
}

// ── the `~`-claim renderer ─────────────────────────────────────────────────

/// What `claim_hedges` reads off an out-of-band Artifact. Python duck-types
/// (`getattr(artifact, "status", None)`); a trait with default methods is the
/// Rust spelling — a Brief overrides both, an Audit only `stale`, and a third
/// kind of Artifact needs no edit here to be hedged correctly.
pub trait Claim {
    /// The status the author gave it, if the kind has one.
    fn status(&self) -> Option<&str> {
        None
    }
    /// Staleness as the Artifact store stamped it.
    fn stale(&self) -> bool {
        false
    }
}

/// The hedges one out-of-band Artifact carries, in reading order.
///
/// A `status` the author gave it (`done` is the terminal one and says nothing,
/// so it is dropped) and staleness as the Artifact store stamped it. `verbose`
/// picks the roomier spelling of the same hedge — a rule of layout, not of
/// trust (ADR 0003 § the shared model).
pub fn claim_hedges<A: Claim + ?Sized>(artifact: &A, verbose: bool) -> Vec<String> {
    let mut hedges = Vec::new();
    if let Some(status) = artifact.status() {
        if !status.is_empty() && status != "done" {
            hedges.push(status.to_string());
        }
    }
    if artifact.stale() {
        hedges.push(if verbose { STALE_LONG } else { STALE_SHORT }.to_string());
    }
    hedges
}

/// A claim as one clamped line: `~ text  (hedge, hedge)`.
///
/// The inbox's and the `cost` drill-down's shape — it sits under a title line
/// it augments and never replaces, so it obeys the never-wrap rule and the
/// hedges ride in a dim suffix rather than costing a line of their own.
pub fn claim_line<S: AsRef<str>>(
    text: &str,
    st: &Style,
    width: i64,
    indent: &str,
    hedges: &[S],
) -> String {
    let suffix = if hedges.is_empty() {
        String::new()
    } else {
        let joined: Vec<&str> = hedges.iter().map(|h| h.as_ref()).collect();
        st.dim(&format!("  ({})", joined.join(", ")))
    };
    clamp(&format!("{indent}{} {text}{suffix}", st.dim(CLAIM)), width)
}

/// A claim's header as a labelled rule: `── ~ brief · in-progress ─────`.
///
/// The Transcript's and the `audit` view's shape: the claim is a whole block
/// below it, so the mark and its hedges get the width of the view — which is
/// what `claim_hedges(verbose = true)` is for.
pub fn claim_rule<S: AsRef<str>>(label: &str, st: &Style, width: i64, hedges: &[S]) -> String {
    let mut text = format!("── {CLAIM} {label}");
    if !hedges.is_empty() {
        let joined: Vec<&str> = hedges.iter().map(|h| h.as_ref()).collect();
        text.push_str(" · ");
        text.push_str(&joined.join(" · "));
    }
    text.push(' ');
    let len = text.chars().count() as i64;
    if len < width {
        // `rule[len(text):]` of a `width`-long rule: the remaining dashes
        let rest = "─".repeat((width - len) as usize);
        st.dim(&(text + &rest))
    } else {
        st.dim(&text)
    }
}
