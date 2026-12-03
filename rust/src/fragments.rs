//! Hunk-level attribution: which Session authored *this* change (ADR 0007).
//!
//! The inbox attributes at file granularity by **path overlap** — a reliable
//! test that answers "did this session ever touch this file". A diff needs a
//! sharper question, because a file two sessions touched renders as one body
//! of code and the drill-down's model (each file belongs to its *latest*
//! session) would print 200 lines of session A's work under session B's
//! header. At file granularity that mistake is a filename; at diff granularity
//! it is a misattributed change.
//!
//! So the diff view matches **content**. A session's log records the actual
//! text of every edit it made (`Edit.old_string`/`new_string`,
//! `Write.content`, `MultiEdit.edits[]`, `NotebookEdit.new_source`), and those
//! fragments are compared against the hunk in front of you.
//!
//! The matcher is deliberately **verbatim** — a contiguous, exact line block,
//! trailing whitespace stripped, no similarity scoring. Fuzzy matching is the
//! mechanism that produces confident wrong attributions, and a confident wrong
//! attribution is worse than an admitted gap. So the matcher either
//! recognises a block or says it cannot account for it (ADR 0007 § a hunk is
//! attributed verbatim or not at all).
//!
//! Five verdicts, one of which is new to the vocabulary:
//!
//! - **likely** — every run in the hunk is accounted for, all by one session.
//!   A claim, `~`-marked like every other claim.
//! - **shared** — every run is accounted for, but by two or more sessions. The
//!   hunk genuinely contains more than one session's work and cannot be split
//!   at this granularity, so the view declines to split it.
//! - **unaccounted** — some run is accounted for by nobody, in a file a
//!   session *did* touch. This is **not** an Unattributed Change and must
//!   never be rendered as one: it is either a hand edit or a false negative
//!   (the agent wrote it, then something reformatted it and the fragment no
//!   longer matches verbatim), and the matcher cannot tell those apart. Naming
//!   it separately is the honest move — and it happens to flag exactly the
//!   hunks worth a look.
//! - **unattributed** — no session ever touched this path. Reliable, because
//!   it rests on the path-overlap test rather than on content matching.
//!
//! One further strictness, not a softening: when the change being attributed
//! is a **commit**, only fragments recorded at or before the commit's own
//! timestamp count as evidence. A session that writes the same lines a day
//! later cannot have authored that commit, and without the bound it is
//! reported as a co-author of one.
//!
//! The index is a **projection** of the one log reader's edit blocks
//! (ADR 0001 § the one log reader), not a second reading of the log: `norm()`
//! and `realpath` are all this module adds. The reading itself is what the
//! Derived Cache holds, so there is no fragment index to keep in step with it.
//! The *match* is never cached: it runs against the live working tree, which
//! ADR 0001 § the Derived Cache keeps out of the cache entirely.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use indexmap::IndexMap;

use crate::cache::DerivedCache;
use crate::logs::{self, EditBlock};
use crate::unidiff::Hunk;

// Verdicts (CONTEXT.md -> Attribution Tier). `&'static str` constants rather
// than an enum: the tier is a shared vocabulary compared as text by the views,
// as in Python.
pub const LIKELY: &str = "likely";
pub const SHARED: &str = "shared";
pub const UNACCOUNTED: &str = "unaccounted";
pub const UNATTRIBUTED: &str = "unattributed";

/// Python's `str.isspace()` for one char: Unicode whitespace plus the
/// separators U+001C..U+001F, which Rust's `White_Space` property omits.
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python's `str.rstrip()` (no argument).
fn py_rstrip(s: &str) -> &str {
    s.trim_end_matches(py_space)
}

/// A fragment or run as comparable lines: trailing whitespace stripped, a
/// trailing newline not counted as a line. Leading whitespace is *kept* —
/// indentation is content, and two identically-worded lines at different
/// depths are different lines.
pub fn norm(text: &str) -> Vec<String> {
    // Python `split("\n")` and Rust `split('\n')` agree, empty tail included.
    let mut lines: Vec<String> = text.split('\n').map(|ln| py_rstrip(ln).to_string()).collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

/// One recorded edit: the text a session put in, and the text it took out.
/// `new` is empty for a pure deletion, `old` for a Write or a create.
///
/// `when` (epoch seconds, None when the log line carried no timestamp) exists
/// for one job: an edit made *after* a commit cannot have produced that
/// commit's content. Without it, a session that later happened to write the
/// same lines is reported as a co-author of a commit it could not have
/// touched. Using it makes attribution strictly *stricter*, never fuzzier.
#[derive(Debug, Clone, PartialEq)]
pub struct Fragment {
    /// realpath of the file the edit targeted
    pub path: String,
    pub new: Vec<String>,
    pub old: Vec<String>,
    pub when: Option<f64>,
}

/// Python's `os.path.realpath` (non-strict): the absolute path with every
/// symlink resolved as far as the path exists, the not-yet-existing tail kept
/// lexically (`..` and `.` folded). A file an edit created and a later edit
/// deleted must still have a stable identity, so a missing file is no error.
/// A symlink loop leaves the path as it was when the loop was noticed, as
/// Python does. A relative path starts from the working directory.
pub fn realpath(path: &str) -> String {
    let mut seen: HashMap<String, Option<String>> = HashMap::new();
    let (start, rest) = if path.starts_with('/') {
        ("/".to_string(), path.trim_start_matches('/').to_string())
    } else {
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".into());
        (cwd, path.to_string())
    };
    let (out, _ok) = joinrealpath(start, &rest, &mut seen);
    // Python ends with `abspath`, which drops a trailing slash a cut-short
    // walk may have left.
    match out.trim_end_matches('/') {
        "" => "/".to_string(),
        t => t.to_string(),
    }
}

/// `posixpath._joinrealpath`: walk `rest` onto the already-resolved `path`.
/// `seen` maps each symlink being (or already) resolved to its target; `None`
/// marks one still in progress, which is how a loop is spotted. The `bool` is
/// false once a loop cut the walk short.
fn joinrealpath(mut path: String, rest: &str, seen: &mut HashMap<String, Option<String>>) -> (String, bool) {
    let mut parts = rest.split('/');
    while let Some(name) = parts.next() {
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            // `split(path)`: drop the last component, but never past the root.
            match path.rfind('/') {
                Some(0) => path = "/".to_string(),
                Some(i) => path.truncate(i),
                None => {}
            }
            continue;
        }
        let newpath = join(&path, name);
        let is_link = fs::symlink_metadata(&newpath).is_ok_and(|m| m.file_type().is_symlink());
        if !is_link {
            path = newpath;
            continue;
        }
        if let Some(prev) = seen.get(&newpath) {
            match prev {
                Some(resolved) => {
                    path = resolved.clone();
                    continue;
                }
                None => {
                    // a loop: keep the link itself and the rest, unresolved
                    let tail: Vec<&str> = parts.collect();
                    return (join(&newpath, &tail.join("/")), false);
                }
            }
        }
        seen.insert(newpath.clone(), None);
        let Ok(target) = fs::read_link(&newpath) else {
            path = newpath;
            continue;
        };
        let target = target.to_string_lossy().into_owned();
        let base = if target.starts_with('/') { "/".to_string() } else { path.clone() };
        let (resolved, ok) = joinrealpath(base, target.trim_start_matches('/'), seen);
        if !ok {
            let tail: Vec<&str> = parts.collect();
            return (join(&resolved, &tail.join("/")), false);
        }
        seen.insert(newpath, Some(resolved.clone()));
        path = resolved;
    }
    (path, true)
}

/// `posixpath.join(a, b)` for a relative `b`.
fn join(a: &str, b: &str) -> String {
    if b.is_empty() {
        return if a.ends_with('/') || a.is_empty() { a.to_string() } else { format!("{a}/") };
    }
    if a.is_empty() || a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// A session's edit fragments, grouped by realpath.
///
/// The reader's `EditBlock`s, projected: comparable lines ([`norm`]) under a
/// resolved path. Reading through `read_log` means the log is parsed once per
/// change however many views ask for it, and that a shape the reader knows
/// about cannot be missing here — a MultiEdit whose hunks it could not read
/// still contributes its path, so a file the inbox attributes is a file this
/// index has heard of.
///
/// `cache` is Python's `cache=None`: `None` parses the log directly, `Some`
/// reads through the Derived Cache (a `&mut dyn` trait object).
pub fn for_session(
    log_path: &Path,
    cache: Option<&mut dyn DerivedCache>,
) -> IndexMap<String, Vec<Fragment>> {
    let parsed = match cache {
        Some(c) => logs::read_log(log_path, c),
        None => logs::parse_log(log_path),
    };
    project(&parsed.edits)
}

/// The projection itself, split out of [`for_session`] so it can be driven
/// without a log on disk (Python has no such seam; it is a helper of this
/// port): `EditBlock`s in, comparable fragments grouped by realpath out.
pub fn project(edits: &[EditBlock]) -> IndexMap<String, Vec<Fragment>> {
    let mut real: HashMap<String, String> = HashMap::new(); // one realpath call per distinct path
    let mut out: IndexMap<String, Vec<Fragment>> = IndexMap::new();
    for e in edits {
        let path = real.entry(e.path.clone()).or_insert_with(|| realpath(&e.path)).clone();
        out.entry(path.clone()).or_default().push(Fragment {
            path,
            new: norm(&e.new),
            old: norm(&e.old),
            when: e.when.map(|w| {
                // Python's `datetime.timestamp()`: whole microseconds, divided once.
                let micros = w.timestamp() * 1_000_000 + i64::from(w.timestamp_subsec_micros());
                micros as f64 / 1e6
            }),
        });
    }
    out
}

/// Is `needle` a contiguous block of `haystack`? Exact, never fuzzy.
fn contains(haystack: &[String], needle: &[String]) -> bool {
    let (n, h) = (needle.len(), haystack.len());
    if n == 0 || n > h {
        return false;
    }
    haystack.windows(n).any(|w| w == needle)
}

/// Fragments that could have produced the change being attributed.
///
/// `before` is a commit's timestamp (plus slack): an edit recorded after the
/// commit cannot be in it. For working-tree change there is no such bound —
/// every recorded edit is a candidate — so `before` is None there.
fn eligible(frags: &[Fragment], before: Option<f64>) -> Vec<&Fragment> {
    match before {
        None => frags.iter().collect(),
        Some(b) => frags.iter().filter(|f| f.when.is_none_or(|w| w <= b)).collect(),
    }
}

/// Does any of this session's fragments contain `run` verbatim? An added run
/// is looked for in what the session wrote, a removed run in what it replaced.
fn accounts_for(frags: &[&Fragment], sign: char, run: &[String]) -> bool {
    frags.iter().any(|f| contains(if sign == '+' { &f.new } else { &f.old }, run))
}

/// One hunk's attribution: a tier plus the sessions it names.
///
/// `partial` marks an `unaccounted` verdict that *did* account for some of the
/// hunk — the view says so rather than implying the whole hunk is a mystery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub tier: &'static str,
    pub session_ids: Vec<String>,
    pub partial: bool,
}

impl Verdict {
    pub fn new(tier: &'static str, session_ids: Vec<String>, partial: bool) -> Self {
        Verdict { tier, session_ids, partial }
    }

    fn bare(tier: &'static str) -> Self {
        Verdict::new(tier, Vec::new(), false)
    }
}

/// Hunk attribution over a fixed candidate set per file.
///
/// Candidates come from the inbox's own file-level attributions, which is both
/// cheaper and stricter than searching every session: a session that edited
/// the file necessarily has a `likely` attribution on it, so a session outside
/// that set cannot have authored the content either.
///
/// The `'a` lifetime is the borrow of the Derived Cache the matcher reads its
/// logs through (Python holds a reference; Rust must say how long it lives).
pub struct Matcher<'a> {
    cache: Option<&'a mut dyn DerivedCache>,
    /// sid -> path -> fragments
    index: HashMap<String, IndexMap<String, Vec<Fragment>>>,
}

impl<'a> Matcher<'a> {
    pub fn new(cache: Option<&'a mut dyn DerivedCache>) -> Self {
        Matcher { cache, index: HashMap::new() }
    }

    pub fn load(&mut self, session_id: &str, log_path: &Path) {
        if self.index.contains_key(session_id) {
            return;
        }
        let frags = match self.cache.as_mut() {
            Some(c) => for_session(log_path, Some(&mut **c)),
            None => for_session(log_path, None),
        };
        self.index.insert(session_id.to_string(), frags);
    }

    /// [`load`](Self::load) for fragments already in hand (a helper of this
    /// port, not in Python): same once-per-session rule, no log read.
    pub fn load_fragments(&mut self, session_id: &str, frags: IndexMap<String, Vec<Fragment>>) {
        self.index.entry(session_id.to_string()).or_insert(frags);
    }

    /// Attribute one hunk of `abs_path` among `candidates` (session ids).
    ///
    /// `whole_file` marks the synthetic single hunk of a brand-new file, where
    /// run matching is the wrong instrument: the file has no old side, so its
    /// entire content is one run, and one later edit to any line would make the
    /// whole file read `unaccounted`. A file that did not exist before was
    /// *created* by whoever wrote it, so a create is attributed at file level —
    /// which is both true and stable under further editing.
    ///
    /// `before` bounds the evidence to edits recorded no later than that epoch
    /// time — a commit's timestamp plus slack. It exists because a session that
    /// wrote the same lines *after* a commit cannot have authored that commit,
    /// and without the bound it is reported as a co-author of one. Working-tree
    /// change has no such bound, so `before` is None there.
    pub fn attribute(
        &self,
        abs_path: &str,
        hunk: &Hunk,
        candidates: &[String],
        whole_file: bool,
        before: Option<f64>,
    ) -> Verdict {
        let real = realpath(abs_path);
        let frags: Vec<(&String, Vec<&Fragment>)> = candidates
            .iter()
            .map(|sid| {
                let all = self
                    .index
                    .get(sid)
                    .and_then(|by_path| by_path.get(&real))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                (sid, eligible(all, before))
            })
            .collect();
        let touchers: Vec<&(&String, Vec<&Fragment>)> =
            frags.iter().filter(|(_, f)| !f.is_empty()).collect();
        if touchers.is_empty() {
            // No candidate session recorded an edit to this path at all. The
            // path-overlap verdict is the reliable one, so it stands.
            return Verdict::bare(UNATTRIBUTED);
        }
        let toucher_ids = || touchers.iter().map(|(sid, _)| (*sid).clone()).collect::<Vec<_>>();

        if whole_file {
            return Verdict::new(if touchers.len() == 1 { LIKELY } else { SHARED }, toucher_ids(), false);
        }

        // Whitespace-only runs carry no identity: a blank line matches almost
        // every fragment, so counting them would turn every hunk `shared`.
        let runs: Vec<(char, Vec<String>)> = hunk
            .runs()
            .into_iter()
            .filter(|(_, r)| r.iter().any(|ln| ln.chars().any(|c| !py_space(c))))
            .collect();
        if runs.is_empty() {
            // A whitespace-only hunk. Nothing to match on, so inherit the
            // file-level verdict rather than invent a sharper one.
            return Verdict::new(if touchers.len() == 1 { LIKELY } else { SHARED }, toucher_ids(), false);
        }

        let mut found: Vec<String> = Vec::new();
        let mut unmatched = false;
        for (sign, run) in &runs {
            let owners: Vec<&String> = touchers
                .iter()
                .filter(|(_, f)| accounts_for(f, *sign, run))
                .map(|(sid, _)| *sid)
                .collect();
            if owners.is_empty() {
                unmatched = true;
                continue;
            }
            for sid in owners {
                if !found.contains(sid) {
                    found.push(sid.clone());
                }
            }
        }

        if unmatched {
            let partial = !found.is_empty();
            return Verdict::new(UNACCOUNTED, found, partial);
        }
        if found.len() == 1 {
            return Verdict::new(LIKELY, found, false);
        }
        Verdict::new(SHARED, found, false)
    }
}
