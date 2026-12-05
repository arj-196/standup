//! Project Handles — the short, derived address of a project on the CLI.
//!
//! Port of the retired Python build's `handles.py`.
//!
//! A Project Handle is *derived*, never registered: it falls out of the names
//! currently in the Scan Universe, so it can grow a letter when a colliding
//! project appears (CONTEXT.md → Project Handle; ADR 0005 § Project Handles are
//! derived, not registered). Resolution is tiered and **errors on ambiguity** —
//! the `git` idiom Standup already uses for Session Handles — so a fragment that
//! fits two projects never silently picks one.
//!
//! One resolver serves the Triage Inbox, `cost`, and `watch`, so a handle means
//! the same thing in every view.
//!
//! Pure name matching over a slice of Targets, and nothing else: this module
//! knows no git and reads no logs, so handle resolution is testable without a
//! checkout (ADR 0001 § one module owns the scan). Turning a *path* into a
//! Target is a question about the Scan Universe, and lives in
//! `universe::Universe::resolve_repo`.
//!
//! Offsets are **code-point** offsets (Python indexes `str` by code point), so
//! every position here comes from `.chars()`, never from byte indices.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

/// Subcommand names and their aliases. `standup c` always dispatches to `cost`,
/// so a project may never *display* a handle the dispatcher would eat — it is
/// bumped to the next length instead. Reservation is a display rule only:
/// `standup cost c` resolves normally, because there `c` is an argument.
pub const RESERVED: [&str; 11] = [
    "c", "w", "s", "a", "cost", "watch", "show", "audit", "install", "uninstall",
    "completion",
];

/// No project matches the fragment, or more than one does. Carries the full,
/// ready-to-print message (a newtype around `String`; Python's `Exception(msg)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandleError(pub String);

impl fmt::Display for HandleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HandleError {}

/// One addressable project: its display name and its checkout path.
///
/// `Hash + Eq` because Python's frozen dataclass is used as a dict key
/// (`cli.py` maps Target -> entry).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Target {
    pub name: String,
    pub path: String,
}

impl Target {
    pub fn new(name: impl Into<String>, path: impl Into<String>) -> Self {
        Target { name: name.into(), path: path.into() }
    }
}

/// True for a filesystem path, false for a bare handle.
///
/// A bare word is *always* a handle, never whatever directory happens to sit
/// in the cwd — otherwise a scratch dir named `pm` would silently shadow
/// ProjectManagement.
pub fn looks_like_path(arg: &str) -> bool {
    arg.contains('/') || arg == "." || arg == ".." || arg.starts_with('~')
}

/// Split one `[A-Za-z0-9]+` word into parts, as Python's
/// `[A-Z]+(?![a-z])|[A-Z][a-z]*|[a-z]+|[0-9]+`. The `regex` crate has no
/// look-ahead, so the first alternative is unrolled: a run of capitals takes
/// all of itself unless a lowercase follows, in which case (run >= 2) it gives
/// back its last capital to start the next `Capitalised` part — `HTTPServer`
/// -> `HTTP`, `Server`. Returns (start, end) char offsets into `w`.
fn parts_of(w: &[char]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < w.len() {
        let c = w[i];
        let end = if c.is_ascii_uppercase() {
            let mut j = i;
            while j < w.len() && w[j].is_ascii_uppercase() {
                j += 1;
            }
            let followed_by_lower = j < w.len() && w[j].is_ascii_lowercase();
            if !followed_by_lower {
                j
            } else if j - i >= 2 {
                j - 1
            } else {
                // `[A-Z][a-z]*`
                let mut k = i + 1;
                while k < w.len() && w[k].is_ascii_lowercase() {
                    k += 1;
                }
                k
            }
        } else if c.is_ascii_lowercase() {
            let mut k = i;
            while k < w.len() && w[k].is_ascii_lowercase() {
                k += 1;
            }
            k
        } else {
            // `[0-9]+` — `parts_of` only ever sees `[A-Za-z0-9]` runs.
            let mut k = i;
            while k < w.len() && w[k].is_ascii_digit() {
                k += 1;
            }
            k
        };
        out.push((i, end));
        i = end;
    }
    out
}

/// (offset, word) for each word in a name, splitting separators and camelCase.
pub fn components(name: &str) -> Vec<(usize, String)> {
    let chars: Vec<char> = name.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && chars[i].is_ascii_alphanumeric() {
            i += 1;
        }
        let word = &chars[start..i];
        for (ps, pe) in parts_of(word) {
            out.push((start + ps, word[ps..pe].iter().collect()));
        }
    }
    out
}

/// First letter of each non-numeric word — multi-word names only.
///
/// Single-word names would yield one-letter acronyms that collide constantly
/// (`r` for both Recruitment and Robin); they get a prefix handle instead.
/// Returns the handle and the offsets it occupies in the name.
pub fn acronym(name: &str) -> Option<(String, Vec<usize>)> {
    let parts: Vec<(usize, String)> = components(name)
        .into_iter()
        .filter(|(_, t)| !t.chars().all(|c| c.is_ascii_digit()))
        .collect();
    if parts.len() < 2 {
        return None;
    }
    let handle: String = parts
        .iter()
        .map(|(_, t)| t.chars().next().expect("parts are non-empty"))
        .collect::<String>()
        .to_lowercase();
    Some((handle, parts.iter().map(|(i, _)| *i).collect()))
}

fn live(t: &Target) -> bool {
    Path::new(&t.path).is_dir()
}

/// Live beats dead: a deleted project never blocks an existing one, but stays
/// reachable when nothing live matched.
fn narrow(matches: Vec<&Target>) -> Vec<&Target> {
    let alive: Vec<&Target> = matches.iter().copied().filter(|t| live(t)).collect();
    if alive.is_empty() {
        matches
    } else {
        alive
    }
}

/// The five resolution tiers, in order (ADR 0005 § Project Handles are derived,
/// not registered): exact name, name prefix, acronym, name substring, path
/// substring. Each borrows from `targets` (`&'a Target` — the lifetime says the
/// answer cannot outlive the slice it points into).
fn tiers<'a>(needle: &str, targets: &'a [Target]) -> [Vec<&'a Target>; 5] {
    let pick = |f: &dyn Fn(&Target) -> bool| -> Vec<&'a Target> {
        targets.iter().filter(|t| f(t)).collect()
    };
    [
        pick(&|t| t.name.to_lowercase() == needle),
        pick(&|t| t.name.to_lowercase().starts_with(needle)),
        pick(&|t| acronym(&t.name).is_some_and(|a| a.0 == needle)),
        pick(&|t| t.name.to_lowercase().contains(needle)),
        pick(&|t| t.path.to_lowercase().contains(needle)),
    ]
}

/// Python's `os.path.expanduser("~")`: `$HOME` verbatim (trailing slashes
/// stripped, empty -> `/`), else the passwd entry.
fn home_dir() -> String {
    let raw = match std::env::var("HOME") {
        Ok(h) => h,
        #[allow(deprecated)]
        Err(_) => std::env::home_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "~".to_string()),
    };
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// `~`-abbreviate a path under `$HOME`. A plain string-prefix test, exactly as
/// Python does (`/Users/arjunx` also "starts with" `/Users/arjun`).
pub fn shorten_home(path: &str) -> String {
    let home = home_dir();
    match path.strip_prefix(home.as_str()) {
        Some(rest) => format!("~{rest}"),
        None => path.to_string(),
    }
}

/// Python's `repr(str)`, for the `{arg!r}` in the error text: single quotes
/// unless the text has `'` and no `"`; backslash and C0 escapes; non-printable
/// code points as `\xNN` / `\uNNNN` / `\UNNNNNNNN`.
fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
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
            c if c == ' ' || is_printable(c) => out.push(c),
            c => {
                let n = c as u32;
                if n < 0x100 {
                    out.push_str(&format!("\\x{n:02x}"));
                } else if n < 0x10000 {
                    out.push_str(&format!("\\u{n:04x}"));
                } else {
                    out.push_str(&format!("\\U{n:08x}"));
                }
            }
        }
    }
    out.push(quote);
    out
}

/// Approximation of Python's `str.isprintable` per character: not Cc, and not
/// the common Cf/Zs/Zl/Zp code points. (Unassigned/Co/Cs are not detected —
/// std has no general-category table; irrelevant for CLI fragments.)
fn is_printable(c: char) -> bool {
    if c.is_control() {
        return false;
    }
    !matches!(c as u32,
        0x00A0 | 0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x1680
        | 0x180E | 0x2000..=0x200F | 0x2028..=0x202F | 0x205F..=0x2064
        | 0x2066..=0x206F | 0x3000 | 0xFEFF | 0xFFF9..=0xFFFB | 0xE000..=0xF8FF)
}

/// A fragment -> exactly one project, or a `HandleError` that names the
/// alternatives. The first tier with any match decides; more than one match
/// inside that tier is ambiguous and never silently resolved. (Python default
/// `prog="standup"`; see [`resolve_as`] for another program name.)
pub fn resolve<'a>(arg: &str, targets: &'a [Target]) -> Result<&'a Target, HandleError> {
    resolve_as(arg, targets, "standup")
}

/// [`resolve`] with an explicit `prog` prefix for the error text.
pub fn resolve_as<'a>(
    arg: &str,
    targets: &'a [Target],
    prog: &str,
) -> Result<&'a Target, HandleError> {
    let needle = arg.trim_end_matches('/').to_lowercase();
    for tier in tiers(&needle, targets) {
        if tier.is_empty() {
            continue;
        }
        let hit = narrow(tier);
        if hit.len() == 1 {
            return Ok(hit[0]);
        }
        let listing = hit
            .iter()
            .map(|t| format!("  {}  {}", t.name, shorten_home(&t.path)))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(HandleError(format!(
            "{prog}: {} is ambiguous:\n{listing}",
            py_repr(arg)
        )));
    }
    let known = targets
        .iter()
        .map(|t| t.name.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    Err(HandleError(format!(
        "{prog}: no project matches {}\nknown projects: {known}",
        py_repr(arg)
    )))
}

/// A displayable handle must survive the CLI: not a subcommand the dispatcher
/// would eat, and not something the path tier would claim first (`.agents` must
/// not advertise `.`).
fn usable(cand: &str) -> bool {
    !RESERVED.contains(&cand) && !looks_like_path(cand)
}

/// Identity, not equality: Python's `resolve(...) is target`.
fn resolves_to(arg: &str, target: &Target, targets: &[Target]) -> bool {
    resolve(arg, targets).is_ok_and(|hit| std::ptr::eq(hit, target))
}

/// The handle to *display* for a project: its acronym when that is multi-word
/// and unambiguous, else its shortest unique prefix. Returns the handle and the
/// offsets it occupies in the name, or `None` when nothing short resolves (two
/// live projects sharing a name).
///
/// Every candidate is checked by round-tripping it through [`resolve`], so the
/// display can never advertise a handle that would error (ADR 0005 § Project
/// Handles are derived, not registered). `target` should be an element of
/// `targets` — the round trip compares by identity, as Python does.
pub fn handle_of(target: &Target, targets: &[Target]) -> Option<(String, Vec<usize>)> {
    if let Some(acr) = acronym(&target.name) {
        if usable(&acr.0) && resolves_to(&acr.0, target, targets) {
            return Some(acr);
        }
    }
    let name: Vec<char> = target.name.chars().collect();
    for k in 1..=name.len() {
        let cand: String = name[..k].iter().collect::<String>().to_lowercase();
        if !usable(&cand) {
            continue;
        }
        if resolves_to(&cand, target, targets) {
            return Some((cand, (0..k).collect()));
        }
    }
    None
}

/// Underline the handle's letters inside the name.
///
/// Underline rather than bold because project names already render bold, and
/// `\x1b[24m` ends the underline *without* ending the bold the caller wraps
/// around it (a bare `\x1b[0m` would drop the weight for the rest of the name).
pub fn mark(name: &str, positions: &[usize], enabled: bool) -> String {
    if !enabled || positions.is_empty() {
        return name.to_string();
    }
    let mut out = String::new();
    let mut on = false;
    for (i, ch) in name.chars().enumerate() {
        let want = positions.contains(&i);
        if want && !on {
            out.push_str("\x1b[4m");
            on = true;
        } else if !want && on {
            out.push_str("\x1b[24m");
            on = false;
        }
        out.push(ch);
    }
    if on {
        out.push_str("\x1b[24m");
    }
    out
}

/// A project's name with its Project Handle underlined — zero extra width,
/// which the inbox's never-wrap rule makes scarce.
pub fn marked(target: &Target, targets: &[Target], enabled: bool) -> String {
    match handle_of(target, targets) {
        Some((_, pos)) => mark(&target.name, &pos, enabled),
        None => mark(&target.name, &[], enabled),
    }
}
