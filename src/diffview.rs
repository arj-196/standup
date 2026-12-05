//! The Attributed Diff: `standup <repo> diff` (ADR 0005 § two grammars, ADR 0007).
//! Port of the retired Python build's `diffview.py`.
//!
//! The drill-down tells you *three files changed*. This tells you *what changed*,
//! and who changed it — the last magnification of the same session-major model:
//!
//! ```text
//! standup            the Triage Inbox
//! standup tt         the drill-down: rollups expanded into files
//! standup tt diff    the Attributed Diff: files expanded into hunks
//! ```
//!
//! Two things it is deliberately not. It is not `watch`: it renders a snapshot, so
//! it is paged static text rather than a live view, and it takes git's diff
//! *structure* (hunks, context, line numbers) where the Watch takes an added block
//! and a removed block. And it is not `git diff`: every hunk carries the Session
//! that authored it, which is the whole point of the view (ADR 0007).
//!
//! Scope is **Active Work** — uncommitted change, read as `git diff HEAD` so
//! staged and unstaged both appear (staging your work must not blank the view) and
//! untracked files diff against empty. Committed change is reached by naming a
//! commit: `standup tt diff @abc1234`. The `@` is required, and it is the sigil the
//! drill-down already prints, so a commit is paste-ready — and a bare hex stays
//! what it is everywhere else in Standup, a Session Handle (CONTEXT.md).
//!
//! ## What is Rust-only here
//!
//! Python renders through a rich `Console` (`_to_ansi`), which downgrades every
//! colour to the terminal's depth. Rust has no rich, so [`to_ansi`] is that
//! console, reduced to what this view reaches (soft wrap: no wrapping, no
//! cropping, tabs expanded at 8), and [`downgrade`] is rich's
//! `Color.downgrade` (truecolor → 256 by the cube/greys rule, → 16 by palette
//! distance). Only syntax-token colours may differ from Python's (ADR 0008 § accepted costs);
//! every other SGR byte is meant to match.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;

use crate::diffrows::{self, RowLayout, Text};
use crate::fragments::{realpath, Matcher, Verdict, LIKELY, SHARED, UNACCOUNTED, UNATTRIBUTED};
use crate::gitstate;
use crate::join;
use crate::models::{Brief, RepoEntry, Session};
use crate::render::humanize;
use crate::theme::{Color, Depth, Style, Theme};
use crate::unidiff::{self, FileDiff, Hunk};

/// a diff past this is summarised, never rendered
pub const MAX_DIFF_BYTES: usize = 2_000_000;
pub const CONTEXT_DEFAULT: i64 = 3;
/// width of the line-number gutter
pub const NUM_COL: usize = 5;
/// code stops getting wider than this is readable
pub const MAX_WIDTH: i64 = 160;
/// seconds of slack on a commit's attribution cutoff
pub const COMMIT_SLACK: f64 = 30.0 * 60.0;

/// A `standup diff` failure whose text is shown to the user as is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffError(pub String);

impl fmt::Display for DiffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DiffError {}

// --------------------------------------------------------------------------
// assembly
// --------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct HunkBlock {
    pub hunk: Hunk,
    pub verdict: Verdict,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileBlock {
    /// worktree branch, for a multi-checkout repo
    pub branch: String,
    /// repo-relative
    pub path: String,
    pub change: String,
    /// porcelain status code, "" for a commit
    pub code: String,
    pub blocks: Vec<HunkBlock>,
    pub binary: bool,
    /// why there is no body, when there isn't
    pub note: String,
}

impl FileBlock {
    /// `FileBlock(branch, path, change, code)` with Python's field defaults.
    pub fn new(
        branch: impl Into<String>,
        path: impl Into<String>,
        change: impl Into<String>,
        code: impl Into<String>,
    ) -> Self {
        FileBlock {
            branch: branch.into(),
            path: path.into(),
            change: change.into(),
            code: code.into(),
            blocks: Vec::new(),
            binary: false,
            note: String::new(),
        }
    }

    pub fn added(&self) -> usize {
        self.blocks.iter().map(|b| b.hunk.added().len()).sum()
    }

    pub fn removed(&self) -> usize {
        self.blocks.iter().map(|b| b.hunk.removed().len()).sum()
    }
}

/// One session's files (session_id None = unattributed), mirroring the
/// drill-down's Session Rollups exactly — same grouping, same order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Group {
    pub session_id: Option<String>,
    pub title: String,
    pub last_activity: Option<DateTime<Utc>>,
    pub files: Vec<FileBlock>,
}

impl Group {
    pub fn handle(&self) -> Option<String> {
        self.session_id.as_deref().map(|s| s.chars().take(8).collect())
    }
}

/// Python's `os.path.join(a, b)` for two parts: `b` wins when absolute.
fn path_join(a: &str, b: &str) -> String {
    if b.starts_with('/') {
        b.to_string()
    } else if a.is_empty() || a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// Python's text-mode `open(path, errors="replace").read()`: UTF-8 with
/// replacement characters, universal newlines (`\r\n` and lone `\r` read as
/// `\n`).
fn read_text(path: &str) -> std::io::Result<String> {
    let bytes = fs::read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// One dirty file as a located diff, or None when git can't produce one.
///
/// `git diff HEAD` rather than `git diff`: the inbox counts staged change as
/// Active Work, so a view that showed only unstaged change would go blank the
/// moment you `git add`. Untracked files are invisible to `git diff` entirely
/// and are synthesised from their content instead.
fn file_diff(checkout: &str, rel: &str, code: &str, context: i64) -> Option<FileDiff> {
    if code.starts_with('?') {
        let abs_path = path_join(checkout, rel);
        if rel.ends_with('/') || Path::new(&abs_path).is_dir() {
            // git reports a wholly-untracked directory as one entry; there is no
            // file to diff, and saying "no diff available" would read as a
            // failure rather than as what it is
            return None;
        }
        let size = fs::metadata(&abs_path).ok()?.len();
        if size > MAX_DIFF_BYTES as u64 {
            return None;
        }
        let text = read_text(&abs_path).ok()?;
        if text.contains('\0') {
            let mut fd = FileDiff::new(rel);
            fd.change = unidiff::CREATE.to_string();
            fd.binary = true;
            return Some(fd);
        }
        return Some(unidiff::untracked_filediff(rel, &text));
    }

    let out = gitstate::path_diff(checkout, rel, context)?;
    // Python's `len(out)`: characters, not bytes
    if out.chars().count() > MAX_DIFF_BYTES {
        return None;
    }
    unidiff::parse(&out).into_iter().next()
}

fn attribute_file(
    matcher: &Matcher,
    checkout: &str,
    fd: &FileDiff,
    candidates: &[String],
    before: Option<f64>,
) -> Vec<HunkBlock> {
    let abs_path = path_join(checkout, &fd.path);
    // a brand-new file is one hunk with no old side: attribute it as a creation,
    // not as a run match over its whole content (see Matcher.attribute)
    let whole = fd.change == unidiff::CREATE && fd.hunks.len() == 1;
    fd.hunks
        .iter()
        .map(|h| HunkBlock {
            hunk: h.clone(),
            verdict: matcher.attribute(&abs_path, h, candidates, whole, before),
        })
        .collect()
}

/// Keep the blocks `only_session` accounts for; `None` when the filter is on
/// and nothing is left (the file is then dropped).
fn filter_blocks(blocks: Vec<HunkBlock>, only_session: Option<&str>) -> Option<Vec<HunkBlock>> {
    let Some(only) = only_session.filter(|s| !s.is_empty()) else {
        return Some(blocks);
    };
    let kept: Vec<HunkBlock> = blocks
        .into_iter()
        .filter(|b| b.verdict.session_ids.iter().any(|s| s == only))
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept)
    }
}

/// The repo's Active Work as attributed groups.
///
/// Grouping is `join::rollups()` verbatim — a file sits under its *latest*
/// session, unattributed files trail last. That model is fine for a filename
/// and dangerous for a body of code, which is exactly why the hunks inside
/// carry their own verdicts: where a hunk disagrees with the header it sits
/// under, the view says so (ADR 0007).
///
/// `sessions_by_id` is Python's `{sid: Session}` dict (an `IndexMap`, for its
/// insertion order); `context` is `-U`, [`CONTEXT_DEFAULT`] by default.
pub fn build_active(
    entry: &RepoEntry,
    sessions_by_id: &IndexMap<String, Session>,
    matcher: &mut Matcher,
    context: i64,
    only_session: Option<&str>,
) -> Vec<Group> {
    // a dict comprehension: a later checkout on the same branch wins
    let checkout_of: HashMap<&str, &str> = entry
        .checkouts
        .iter()
        .map(|co| (co.branch.as_str(), co.path.as_str()))
        .collect();
    let mut groups: Vec<Group> = Vec::new();

    for r in join::rollups(entry) {
        let mut g = Group {
            session_id: r.session_id.clone(),
            title: r.title.clone(),
            last_activity: r.last_activity,
            files: Vec::new(),
        };
        for (branch, pf) in &r.files {
            let checkout = checkout_of.get(branch.as_str()).copied().unwrap_or(&entry.main_path);
            let candidates: Vec<String> = pf.attributions.iter().map(|a| a.session_id.clone()).collect();
            for sid in &candidates {
                if let Some(s) = sessions_by_id.get(sid) {
                    matcher.load(sid, Path::new(&s.log_path));
                }
            }

            let Some(fd) = file_diff(checkout, &pf.path, &pf.code, context) else {
                let note = if pf.path.ends_with('/') {
                    "untracked directory — nothing here is tracked yet"
                } else {
                    "no diff available (too large, or git could not read it)"
                };
                let mut fb = FileBlock::new(branch.as_str(), pf.path.as_str(), change_of(&pf.code), pf.code.as_str());
                fb.note = note.to_string();
                g.files.push(fb);
                continue;
            };
            if fd.binary {
                let mut fb = FileBlock::new(branch.as_str(), pf.path.as_str(), fd.change.as_str(), pf.code.as_str());
                fb.binary = true;
                fb.note = "binary".to_string();
                g.files.push(fb);
                continue;
            }
            let blocks = attribute_file(matcher, checkout, &fd, &candidates, None);
            let Some(blocks) = filter_blocks(blocks, only_session) else {
                continue;
            };
            let mut fb = FileBlock::new(branch.as_str(), pf.path.as_str(), fd.change.as_str(), pf.code.as_str());
            fb.blocks = blocks;
            g.files.push(fb);
        }
        if !g.files.is_empty() {
            groups.push(g);
        }
    }
    groups
}

fn change_of(code: &str) -> &'static str {
    if code.starts_with('?') {
        return unidiff::CREATE;
    }
    if code.contains('D') {
        return unidiff::DELETE;
    }
    if code.contains('A') {
        return unidiff::CREATE;
    }
    if code.contains('R') {
        return unidiff::RENAME;
    }
    unidiff::MODIFY
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommitDiff {
    pub sha: String,
    pub short: String,
    pub subject: String,
    pub when: Option<DateTime<Utc>>,
    pub author: String,
    /// session ids that logged this sha
    pub exact: Vec<String>,
    pub files: Vec<FileBlock>,
    pub truncated: bool,
}

/// Python's `repr(str)`, for the `{ref!r}` in the error text. Quote choice and
/// the ASCII escapes are exact; "printable" for non-ASCII is approximated by
/// `char::is_control` and a few format characters — Python consults the full
/// Unicode database.
fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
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
            c if c == ' ' || (c.is_ascii() && !c.is_ascii_control()) => out.push(c),
            c if c.is_control()
                || (c.is_whitespace() && c != ' ')
                || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}') =>
            {
                let code = c as u32;
                if code <= 0xff {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `@abc1234` -> (checkout, full sha), inside this Repo Entry only.
///
/// A commit hash addresses nothing globally in Standup (CONTEXT.md); ADR 0005
/// § two grammars narrows that to "nothing *outside* a named Repo Entry". So
/// the search stops at this repo's checkouts and errors rather than widening —
/// the repo was named, and answering about a different one is the misdirection
/// every other view is built to avoid. Hash prefixes only: `@main` and
/// `@HEAD~2` are revision expressions the glossary has no word for.
pub fn resolve_commit(entry: &RepoEntry, r#ref: &str) -> Result<(String, String), DiffError> {
    let sha = r#ref.strip_prefix('@').unwrap_or(r#ref);
    if sha.is_empty() || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(DiffError(format!(
            "standup diff: {} is not a commit hash\n  \
             a commit is named as @<hash> (the grey @abc1234 the drill-down prints);\n  \
             branch names and revision expressions (@main, @HEAD~2) are not accepted",
            py_repr(r#ref)
        )));
    }
    for co in &entry.checkouts {
        if let Some(full) = gitstate::resolve_commit_sha(&co.path, sha) {
            if !full.is_empty() {
                return Ok((co.path.clone(), full));
            }
        }
    }
    Err(DiffError(format!("standup diff: no commit @{sha} in {}", entry.name)))
}

/// A commit's timestamp as Python's `datetime.timestamp()`.
fn epoch_seconds(when: DateTime<Utc>) -> f64 {
    when.timestamp() as f64 + f64::from(when.timestamp_subsec_micros()) / 1e6
}

/// One commit as an attributed diff.
///
/// The commit *header* can carry the one attribution in Standup that is a fact
/// rather than a claim: `exact`, when a session's own `git commit` stdout
/// recorded this hash. The hunks are still matched individually, because a
/// commit can bundle more than one session's work — and where it does, the
/// header's single name would be a half-truth.
pub fn build_commit(
    entry: &RepoEntry,
    checkout: &str,
    sha: &str,
    sessions_by_id: &IndexMap<String, Session>,
    matcher: &mut Matcher,
    context: i64,
    only_session: Option<&str>,
) -> CommitDiff {
    let meta = gitstate::commit_meta(checkout, sha);
    let full = meta.as_ref().map(|m| m.sha.clone()).unwrap_or_default();
    let when = meta.as_ref().map(|m| m.when);

    let exact: Vec<String> = sessions_by_id
        .iter()
        .filter(|(_, s)| s.commit_hashes.keys().any(|h| sha.starts_with(h.as_str()) || full.starts_with(h.as_str())))
        .map(|(sid, _)| sid.clone())
        .collect();
    // evidence recorded after the commit cannot be in it (ADR 0007). The slack
    // absorbs clock skew and an `--amend` that lands just after the edits.
    let before = when.map(|w| epoch_seconds(w) + COMMIT_SLACK);
    let mut cd = CommitDiff {
        sha: if full.is_empty() { sha.to_string() } else { full.clone() },
        short: meta.as_ref().map(|m| m.short.clone()).unwrap_or_else(|| sha.chars().take(8).collect()),
        subject: meta.as_ref().map(|m| m.subject.clone()).unwrap_or_default(),
        when,
        author: meta.as_ref().map(|m| m.author_name.clone()).unwrap_or_default(),
        exact,
        files: Vec::new(),
        truncated: false,
    };

    let Some(out) = gitstate::commit_diff(checkout, sha, context) else {
        cd.truncated = true;
        return cd;
    };
    if out.chars().count() > MAX_DIFF_BYTES {
        cd.truncated = true;
        return cd;
    }

    let branch = entry
        .checkouts
        .iter()
        .find(|co| co.path == checkout)
        .map(|co| co.branch.clone())
        .unwrap_or_default();
    let files = unidiff::parse(&out);
    // One reverse index for the whole commit, not a scan per file: a commit can
    // touch dozens of paths and the Scan Universe holds hundreds of sessions
    // with thousands of edited files between them.
    let mut touched: HashMap<String, Vec<String>> = HashMap::new();
    let wanted: std::collections::HashSet<String> =
        files.iter().map(|fd| realpath(&path_join(checkout, &fd.path))).collect();
    for (sid, s) in sessions_by_id {
        for p in s.edited_files.keys() {
            let real = realpath(p);
            if wanted.contains(&real) {
                touched.entry(real).or_default().push(sid.clone());
            }
        }
    }

    for fd in &files {
        let abs_path = path_join(checkout, &fd.path);
        let candidates: Vec<String> = touched.get(&realpath(&abs_path)).cloned().unwrap_or_default();
        for sid in &candidates {
            matcher.load(sid, Path::new(&sessions_by_id[sid.as_str()].log_path));
        }
        if fd.binary {
            let mut fb = FileBlock::new(branch.as_str(), fd.path.as_str(), fd.change.as_str(), "");
            fb.binary = true;
            fb.note = "binary".to_string();
            cd.files.push(fb);
            continue;
        }
        let blocks = attribute_file(matcher, checkout, fd, &candidates, before);
        let Some(blocks) = filter_blocks(blocks, only_session) else {
            continue;
        };
        let mut fb = FileBlock::new(branch.as_str(), fd.path.as_str(), fd.change.as_str(), "");
        fb.blocks = blocks;
        cd.files.push(fb);
    }
    cd
}

// --------------------------------------------------------------------------
// rendering
// --------------------------------------------------------------------------

fn handle_text(t: &Theme, sid: Option<&str>) -> Text {
    let h: String = match sid {
        Some(s) if !s.is_empty() => s.chars().take(8).collect(),
        _ => "········".to_string(),
    };
    Text::new(&h, t.style("address"))
}

/// The handles of `sids`, space-separated (muted spaces), onto `out`.
fn append_handles(t: &Theme, out: &mut Text, sids: &[String]) {
    for (i, sid) in sids.iter().enumerate() {
        if i > 0 {
            out.append(" ", t.style("muted"));
        }
        out.append_text(&handle_text(t, Some(sid)));
    }
}

/// The one-line mark above a hunk — printed only when the hunk disagrees
/// with the header it sits under.
///
/// Silence therefore means "as the group header says", which is what keeps the
/// marks meaningful: a note on every hunk of an unremarkable file would be
/// read as decoration and skipped.
///
/// `grouped=false` is the commit view, which has no session header for a hunk
/// to agree with — so there silence would mean nothing, and every verdict is
/// stated.
fn verdict_note(
    t: &Theme,
    v: &Verdict,
    group_sid: Option<&str>,
    titles: &IndexMap<String, String>,
    grouped: bool,
) -> Option<Text> {
    let claim = t.style("claim");
    let claim_bold = t.style_with("claim", true, false);
    let first = v.session_ids.first().map(String::as_str);
    if v.tier == LIKELY {
        if first.is_some() && first == group_sid {
            return None;
        }
        let mut out = Text::new("~ ", claim_bold);
        out.append_text(&handle_text(t, first));
        if let Some(title) = first.and_then(|s| titles.get(s)).filter(|s| !s.is_empty()) {
            out.append(&format!("  ~\"{title}\""), claim);
        }
        return Some(out);
    }
    if v.tier == SHARED {
        let mut out = Text::new("~ shared", claim_bold);
        out.append("  no single session accounts for this hunk · ", claim);
        append_handles(t, &mut out, &v.session_ids);
        return Some(out);
    }
    if v.tier == UNACCOUNTED {
        let mut out = Text::new("~ unaccounted", claim_bold);
        if v.partial {
            out.append("  part of this hunk is not accounted for by ", claim);
            append_handles(t, &mut out, &v.session_ids);
        } else {
            out.append("  no session's edits account for this hunk", claim);
        }
        return Some(out);
    }
    if v.tier == UNATTRIBUTED && (group_sid.is_some() || !grouped) {
        // silent only inside the `unattributed` group, whose header already said it
        let mut out = Text::new("~ unattributed", claim_bold);
        out.append("  no session ever touched this path", claim);
        return Some(out);
    }
    None
}

/// One file's line: an optional `[branch]` tag, then the shared file summary
/// (`diffrows::file_summary`). Public for the cross-surface test that holds
/// it to the Watch's line (`both_diff_surfaces_render_the_same_file_summary`);
/// Python's `_file_line`.
pub fn file_line(t: &Theme, fb: &FileBlock, multi: bool, pad: i64) -> Text {
    let mut line = Text::plain_text("  ");
    if multi && !fb.branch.is_empty() {
        line.append(&format!("[{}] ", fb.branch), t.style("address"));
    }
    let note = if fb.binary || !fb.note.is_empty() {
        Some(if fb.note.is_empty() { "no diff" } else { fb.note.as_str() })
    } else {
        None
    };
    line.append_text(&diffrows::file_summary(
        t,
        &fb.path,
        &fb.change,
        fb.added() as i64,
        fb.removed() as i64,
        pad,
        note,
    ));
    line
}

/// The `--stat` line's attribution digest.
///
/// `--stat` prints no hunks, so a hunk-level verdict has nowhere to live; the
/// file line carries the shape of what the bodies would have said instead —
/// never a single name that the hunks would contradict.
fn tier_summary(t: &Theme, fb: &FileBlock, group_sid: Option<&str>) -> Option<Text> {
    if fb.blocks.is_empty() {
        return None;
    }
    let n_shared = fb.blocks.iter().filter(|b| b.verdict.tier == SHARED).count();
    let n_unacc = fb.blocks.iter().filter(|b| b.verdict.tier == UNACCOUNTED).count();
    // a set, then `sorted()`: a BTreeSet is both
    let others: std::collections::BTreeSet<&str> = fb
        .blocks
        .iter()
        .filter(|b| b.verdict.tier == LIKELY)
        .filter_map(|b| b.verdict.session_ids.first())
        .map(String::as_str)
        .filter(|sid| Some(*sid) != group_sid)
        .collect();
    let mut bits: Vec<String> = Vec::new();
    if n_shared > 0 {
        bits.push(format!("{n_shared} shared"));
    }
    if n_unacc > 0 {
        bits.push(format!("{n_unacc} unaccounted"));
    }
    if bits.is_empty() && others.is_empty() {
        return None;
    }
    let mut out = Text::new("~ ", t.style_with("claim", true, false));
    if !bits.is_empty() {
        let tail = if others.is_empty() { "" } else { " · " };
        out.append(&format!("{}{tail}", bits.join(" · ")), t.style("claim"));
    }
    for (i, sid) in others.iter().enumerate() {
        if i > 0 {
            out.append(" ", t.style("muted"));
        }
        out.append_text(&handle_text(t, Some(sid)));
    }
    Some(out)
}

/// Cols 1–10: the line number, then the rule.
///
/// One column, not two: a context or added row is numbered on the new side, a
/// removed row on the old side, and the sign column already says which side
/// you are reading — a second column would restate it at the cost of width the
/// fold rule makes scarce.
fn number_gutter(t: &Theme, row: &unidiff::Row) -> Text {
    let style = if row.sign == ' ' { t.style("faint") } else { t.style("muted") };
    let mut g = Text::plain_text("  ");
    g.append(&format!("{:>NUM_COL$}", row.number), style);
    g.append(" │ ", t.style("faint"));
    g
}

/// What every hunk of one render shares: Python's keyword arguments to
/// `_hunk_rows`, gathered so the call sites stay short.
struct HunkCtx<'a> {
    width: i64,
    group_sid: Option<&'a str>,
    titles: &'a IndexMap<String, String>,
    wrap: bool,
    grouped: bool,
}

fn hunk_rows(t: &Theme, fb: &FileBlock, hb: &HunkBlock, cx: &HunkCtx, first: bool) -> Vec<Text> {
    let mut out: Vec<Text> = Vec::new();
    if !first {
        // hunks are discontiguous regions of one file; without a gap the line
        // numbers jump mid-column and read as a single run of code
        let mut gap = Text::plain_text(&" ".repeat(2 + NUM_COL));
        gap.append(" ⋮ ", t.style("faint"));
        out.push(gap);
    }
    if let Some(note) = verdict_note(t, &hb.verdict, cx.group_sid, cx.titles, cx.grouped) {
        // above the hunk it describes, never below: a mark that trails a body is
        // read as belonging to it
        let mut lead = Text::plain_text(&" ".repeat(2 + NUM_COL));
        lead.append(" │ ", t.style("faint"));
        lead.append_text(&note);
        out.push(lead);
    }
    let no_color = t.depth == Depth::None;
    for row in &hb.hunk.rows {
        let code = diffrows::styled_lines(&row.text, Some(&fb.path), no_color).swap_remove(0);
        let sign = match row.sign {
            '+' => Some("+"),
            '-' => Some("-"),
            _ => None, // `row.sign.strip() or None`
        };
        let gutter = number_gutter(t, row);
        let mut layout = RowLayout::new(&gutter, cx.width);
        layout.wrap = cx.wrap;
        out.extend(diffrows::sign_rows(t, sign, &code, &layout));
    }
    out
}

/// Python `str.split()` (no argument): runs of whitespace, ends trimmed;
/// `str.isspace` includes the U+001C..U+001F separators Rust's does not.
fn py_split_whitespace(s: &str) -> Vec<&str> {
    s.split(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .filter(|w| !w.is_empty())
        .collect()
}

fn group_header(
    t: &Theme,
    g: &Group,
    now: DateTime<Utc>,
    briefs: Option<&IndexMap<String, Brief>>,
) -> Vec<Text> {
    let mut out: Vec<Text> = Vec::new();
    match g.session_id.as_deref().filter(|s| !s.is_empty()) {
        Some(sid) => {
            let mut head = handle_text(t, Some(sid));
            head.append(&format!("  ~ \"{}\"", g.title), t.style("claim"));
            if g.last_activity.is_some() {
                head.append(&format!(" · {}", humanize(g.last_activity, now)), t.style("muted"));
            }
            out.push(head);
            let brief = briefs.and_then(|b| b.get(sid));
            if let Some(brief) = brief.filter(|b| !b.objective.is_empty()) {
                let mut bl = Text::new("  ~ ", t.style_with("claim", true, false));
                bl.append(&py_split_whitespace(&brief.objective).join(" "), t.style("claim"));
                if brief.stale {
                    bl.append("  (stale)", t.style("faint"));
                }
                out.push(bl);
            }
        }
        None => {
            let mut head = Text::new("unattributed", t.style_with("claim", true, false));
            head.append("  no session explains these changes", t.style("claim"));
            out.push(head);
        }
    }
    out
}

// ── rich's Console, as far as this view reaches it ─────────────────────────

/// `colorsys.rgb_to_hls`, as Python computes it (lightness and saturation;
/// the hue is not needed).
fn rgb_to_ls(r: f64, g: f64, b: f64) -> (f64, f64) {
    let maxc = r.max(g).max(b);
    let minc = r.min(g).min(b);
    let sumc = maxc + minc;
    let rangec = maxc - minc;
    let l = sumc / 2.0;
    if minc == maxc {
        return (l, 0.0);
    }
    let s = if l <= 0.5 { rangec / sumc } else { rangec / (2.0 - maxc - minc) };
    (l, s)
}

/// rich's `STANDARD_PALETTE`: what a 16-colour downgrade measures against.
const STANDARD_PALETTE: [(i64, i64, i64); 16] = [
    (0, 0, 0),
    (170, 0, 0),
    (0, 170, 0),
    (170, 85, 0),
    (0, 0, 170),
    (170, 0, 170),
    (0, 170, 170),
    (170, 170, 170),
    (85, 85, 85),
    (255, 85, 85),
    (85, 255, 85),
    (255, 255, 85),
    (85, 85, 255),
    (255, 85, 255),
    (85, 255, 255),
    (255, 255, 255),
];

/// rich's `Palette.match`: the index of the nearest palette colour by its
/// weighted ("redmean") distance; the first wins a tie, as Python's `min`.
fn standard_match(rgb: (u8, u8, u8)) -> u8 {
    let (r1, g1, b1) = (i64::from(rgb.0), i64::from(rgb.1), i64::from(rgb.2));
    let distance = |&(r2, g2, b2): &(i64, i64, i64)| -> f64 {
        // Python `//` and `>>` floor toward negative infinity, as these do
        let red_mean = (r1 + r2).div_euclid(2);
        let (red, green, blue) = (r1 - r2, g1 - g2, b1 - b2);
        let sum = (((512 + red_mean) * red * red) >> 8) + 4 * green * green + (((767 - red_mean) * blue * blue) >> 8);
        (sum as f64).sqrt()
    };
    let mut best = 0usize;
    let mut best_d = f64::INFINITY;
    for (i, c) in STANDARD_PALETTE.iter().enumerate() {
        let d = distance(c);
        if d < best_d {
            best = i;
            best_d = d;
        }
    }
    best as u8
}

/// rich's `Color.downgrade(system)`: a colour as a terminal of `depth` can
/// paint it. Truecolor → 256 goes by saturation (under 15% → the grey ramp)
/// or the 6×6×6 cube; anything → 16 is the nearest standard colour. A colour
/// already at or below the depth is returned as is; so is everything at
/// truecolor (and `None` depth never reaches here).
fn downgrade(color: Color, depth: Depth) -> Color {
    match (depth, color) {
        (Depth::Ansi256, Color::Rgb(red, green, blue)) => {
            let n = |v: u8| f64::from(v) / 255.0;
            let (l, s) = rgb_to_ls(n(red), n(green), n(blue));
            // If saturation is under 15% assume it is grayscale
            if s < 0.15 {
                let gray = (l * 25.0).round_ties_even() as i64; // Python `round`
                let number = match gray {
                    0 => 16,
                    25 => 231,
                    g => 231 + g,
                };
                return Color::EightBit(number as u8);
            }
            let six = |v: u8| {
                let v = f64::from(v);
                let x = if v < 95.0 { v / 95.0 } else { 1.0 + (v - 95.0) / 40.0 };
                x.round_ties_even() as i64
            };
            Color::EightBit((16 + 36 * six(red) + 6 * six(green) + six(blue)) as u8)
        }
        (Depth::Ansi16, Color::Rgb(..) | Color::EightBit(_)) => {
            Color::Standard(standard_match(color.get_truecolor()))
        }
        _ => color,
    }
}

/// `Style._make_ansi_codes(color_system)`: attributes in rich's bit order,
/// then the downgraded foreground, then background.
fn sgr_at(style: &Style, depth: Depth) -> String {
    let downgraded = Style {
        color: style.color.map(|c| downgrade(c, depth)),
        bgcolor: style.bgcolor.map(|c| downgrade(c, depth)),
        ..*style
    };
    downgraded.sgr()
}

/// Python's `_to_ansi`: the lines through a rich `Console` at `width` with
/// `soft_wrap=True` — no wrapping and no cropping, so `width` changes nothing
/// here; each line's tabs expand at 8, each segment is painted at `depth`
/// (nothing under `None`, NO_COLOR), and the trailing newline goes.
fn to_ansi(lines: &[Text], depth: Depth) -> String {
    let mut buf = String::new();
    for line in lines {
        // rich's `Text.wrap` under overflow "ignore": split on newlines, expand
        // tabs, rejoin with "\n"
        let mut joined = Text::default();
        for (i, mut part) in line.split('\n', false, true).into_iter().enumerate() {
            if i > 0 {
                joined.append("\n", Style::null());
            }
            if part.plain().contains('\t') {
                part.expand_tabs(8);
            }
            joined.append_text(&part);
        }
        for seg in joined.segments() {
            if depth == Depth::None || seg.style.is_null() {
                buf.push_str(&seg.text);
                continue;
            }
            let attrs = sgr_at(&seg.style, depth);
            if attrs.is_empty() {
                buf.push_str(&seg.text);
            } else {
                buf.push_str(&format!("\x1b[{attrs}m{}\x1b[0m", seg.text));
            }
        }
        buf.push('\n');
    }
    buf.trim_end_matches('\n').to_string()
}

/// `render`'s keyword arguments. `titles` and `briefs` are Python's
/// `{sid: title}` / `{sid: Brief}` dicts.
#[derive(Debug, Clone, Copy)]
pub struct RenderOpts<'a> {
    pub titles: &'a IndexMap<String, String>,
    pub briefs: Option<&'a IndexMap<String, Brief>>,
    pub width: i64,
    pub stat: bool,
    pub wrap: bool,
    pub only_session: Option<&'a str>,
    pub commit: Option<&'a CommitDiff>,
}

impl<'a> RenderOpts<'a> {
    /// Python's defaults: width 100, wrap on, no stat, no filter, no commit.
    pub fn new(titles: &'a IndexMap<String, String>) -> Self {
        RenderOpts {
            titles,
            briefs: None,
            width: 100,
            stat: false,
            wrap: true,
            only_session: None,
            commit: None,
        }
    }
}

/// The view as text, coloured for the terminal `Theme::default()` detects.
pub fn render(entry: &RepoEntry, groups: &[Group], now: DateTime<Utc>, opts: &RenderOpts) -> String {
    render_themed(&Theme::default(), entry, groups, now, opts)
}

/// [`render`] with an explicit theme — a seam of this port (Python builds its
/// `Theme()` inside `render`), so a test can pick the colour depth without
/// touching the process environment.
pub fn render_themed(
    t: &Theme,
    entry: &RepoEntry,
    groups: &[Group],
    now: DateTime<Utc>,
    opts: &RenderOpts,
) -> String {
    let width = opts.width.min(MAX_WIDTH);
    let multi = entry.checkouts.len() > 1;
    let mut lines: Vec<Text> = Vec::new();

    let mut head = Text::new(&entry.name, t.style_with("primary", true, false));
    head.append(&format!("  {}", short_home(&entry.main_path)), t.style("muted"));
    if !entry.has_remote {
        head.append(" · no remote", t.style("faint"));
    }
    lines.push(head);
    lines.push(Text::default());

    if let Some(only) = opts.only_session.filter(|s| !s.is_empty()) {
        let mut note = Text::new("filtered to session ", t.style("muted"));
        note.append_text(&handle_text(t, Some(only)));
        note.append("  — hunks this session accounts for, in this repo only", t.style("muted"));
        lines.push(note);
        lines.push(Text::default());
    }

    let sect = |files: &[FileBlock], group_sid: Option<&str>, grouped: bool| {
        let cx = HunkCtx { width, group_sid, titles: opts.titles, wrap: opts.wrap, grouped };
        files_section(t, files, &cx, multi, opts.stat)
    };

    if let Some(commit) = opts.commit {
        lines.extend(commit_header(t, commit, now));
        if commit.truncated {
            lines.push(Text::new("  diff not read — too large or unreadable", t.style("faint")));
            lines.push(Text::default());
        }
        lines.extend(sect(&commit.files, None, false));
        return to_ansi(&lines, t.depth);
    }

    if groups.is_empty() {
        lines.push(Text::new("clean — no Active Work to diff", t.style("faint")));
        return to_ansi(&lines, t.depth);
    }

    for g in groups {
        lines.extend(group_header(t, g, now, opts.briefs));
        lines.extend(sect(&g.files, g.session_id.as_deref(), true));
    }
    to_ansi(&lines, t.depth)
}

fn commit_header(t: &Theme, cd: &CommitDiff, now: DateTime<Utc>) -> Vec<Text> {
    let mut head = Text::new("commit ", t.style("git"));
    head.append(&format!("@{}", cd.short), t.style("reference"));
    head.append("  ", Style::null());
    head.append(&cd.subject, t.style_with("primary", true, false));
    let mut out = vec![head];
    let mut meta = Text::plain_text("  ");
    if cd.when.is_some() {
        meta.append(&humanize(cd.when, now), t.style("muted"));
    }
    if !cd.author.is_empty() {
        meta.append(&format!(" · {}", cd.author), t.style("muted"));
    }
    out.push(meta);
    if !cd.exact.is_empty() {
        // the one attribution in Standup that is a fact: the session's own
        // `git commit` stdout recorded this hash (CONTEXT.md -> Attribution Tier)
        let mut line = Text::new("  exact", t.style_with("added", true, false));
        line.append("  logged by ", t.style("muted"));
        append_handles(t, &mut line, &cd.exact);
        out.push(line);
    }
    out.push(Text::default());
    out
}

fn files_section(t: &Theme, files: &[FileBlock], cx: &HunkCtx, multi: bool, stat: bool) -> Vec<Text> {
    let mut lines: Vec<Text> = Vec::new();
    if stat {
        let pad = files.iter().map(|f| f.path.chars().count()).max().unwrap_or(0) as i64 + 2;
        for fb in files {
            let mut line = file_line(t, fb, multi, pad);
            if let Some(summary) = tier_summary(t, fb, cx.group_sid) {
                line.append("   ", Style::null());
                line.append_text(&summary);
            }
            lines.push(line);
        }
        lines.push(Text::default());
        return lines;
    }

    for fb in files {
        lines.push(file_line(t, fb, multi, 0));
        for (i, hb) in fb.blocks.iter().enumerate() {
            lines.extend(hunk_rows(t, fb, hb, cx, i == 0));
        }
        lines.push(Text::default());
    }
    lines
}

/// `~` for the home prefix. Python's `os.path.expanduser("~")`: `$HOME` with
/// trailing slashes dropped (`/` if that leaves nothing); the match is a
/// plain string prefix, as Python's. With `HOME` unset Python asks the
/// password database; `std::env::home_dir` does too (as `logs` relies on).
fn short_home(path: &str) -> String {
    #[allow(deprecated)] // only `HOME`-less behaviour was ever the concern
    let home = match std::env::var_os("HOME") {
        Some(h) => h.to_string_lossy().into_owned(),
        None => match std::env::home_dir() {
            Some(h) => h.to_string_lossy().into_owned(),
            None => return path.to_string(),
        },
    };
    let home = home.trim_end_matches('/');
    let home = if home.is_empty() { "/" } else { home };
    match path.strip_prefix(home) {
        Some(rest) => format!("~{rest}"),
        None => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repr_quotes_like_python() {
        assert_eq!(py_repr("@main"), "'@main'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a\tb\\"), "'a\\tb\\\\'");
    }

    // Every expected value below is rich's own `Color.downgrade` (rich
    // 15.0.0), printed by `uv run python`: 70 truecolours (the monokai and
    // theme hexes, greys, primaries, then seeded random ones) to 256 and to
    // 16 colours, and every eight-bit colour 16..=255 to 16.
    const TRUE_TO_256: &[(u8, u8, u8, u8)] = &[
        (248, 248, 242, 231), (149, 144, 119, 244), (102, 217, 239, 81), (255, 70, 137, 204),
        (166, 226, 46, 148), (174, 129, 255, 141), (230, 219, 116, 186), (237, 0, 126, 198),
        (39, 40, 34, 235), (16, 20, 24, 16), (214, 219, 227, 188), (138, 147, 162, 246),
        (99, 109, 124, 242), (86, 212, 232, 80), (199, 169, 107, 179), (111, 207, 124, 78),
        (240, 113, 120, 204), (41, 26, 30, 16), (0, 0, 0, 16), (255, 255, 255, 231),
        (128, 128, 128, 244), (127, 127, 127, 243), (95, 95, 95, 240), (10, 10, 10, 232),
        (245, 245, 245, 255), (95, 0, 0, 52), (0, 0, 95, 17), (255, 0, 0, 196), (0, 255, 0, 46),
        (0, 0, 255, 21), (18, 52, 86, 23), (254, 220, 186, 223), (165, 205, 104, 149),
        (77, 60, 26, 58), (202, 38, 78, 161), (24, 184, 255, 39), (37, 22, 94, 17),
        (48, 49, 208, 62), (187, 59, 147, 132), (29, 178, 8, 34), (109, 236, 235, 86),
        (19, 50, 161, 25), (44, 1, 70, 17), (222, 6, 206, 164), (214, 26, 169, 163),
        (35, 196, 23, 40), (123, 56, 46, 94), (46, 113, 239, 27), (217, 90, 148, 168),
        (30, 67, 187, 25), (63, 98, 248, 63), (114, 76, 96, 59), (31, 172, 97, 35),
        (203, 25, 180, 163), (25, 99, 197, 26), (113, 49, 163, 61), (23, 217, 175, 43),
        (68, 47, 125, 54), (148, 71, 171, 97), (214, 153, 100, 173), (73, 219, 205, 80),
        (60, 79, 67, 238), (157, 241, 84, 155), (92, 136, 43, 64), (52, 195, 183, 79),
        (96, 48, 161, 61), (190, 170, 228, 146), (49, 226, 107, 77), (32, 37, 224, 20),
        (30, 132, 11, 28),
    ];
    const TRUE_TO_16: &[(u8, u8, u8, u8)] = &[
        (248, 248, 242, 15), (149, 144, 119, 7), (102, 217, 239, 14), (255, 70, 137, 9),
        (166, 226, 46, 10), (174, 129, 255, 7), (230, 219, 116, 11), (237, 0, 126, 5),
        (39, 40, 34, 0), (16, 20, 24, 0), (214, 219, 227, 15), (138, 147, 162, 7),
        (99, 109, 124, 8), (86, 212, 232, 14), (199, 169, 107, 7), (111, 207, 124, 10),
        (240, 113, 120, 9), (41, 26, 30, 0), (0, 0, 0, 0), (255, 255, 255, 15), (128, 128, 128, 7),
        (127, 127, 127, 8), (95, 95, 95, 8), (10, 10, 10, 0), (245, 245, 245, 15), (95, 0, 0, 1),
        (0, 0, 95, 4), (255, 0, 0, 1), (0, 255, 0, 2), (0, 0, 255, 4), (18, 52, 86, 8),
        (254, 220, 186, 15), (165, 205, 104, 7), (77, 60, 26, 8), (202, 38, 78, 9),
        (24, 184, 255, 6), (37, 22, 94, 8), (48, 49, 208, 12), (187, 59, 147, 5), (29, 178, 8, 2),
        (109, 236, 235, 14), (19, 50, 161, 4), (44, 1, 70, 0), (222, 6, 206, 5), (214, 26, 169, 5),
        (35, 196, 23, 2), (123, 56, 46, 8), (46, 113, 239, 12), (217, 90, 148, 9), (30, 67, 187, 4),
        (63, 98, 248, 12), (114, 76, 96, 8), (31, 172, 97, 6), (203, 25, 180, 5), (25, 99, 197, 12),
        (113, 49, 163, 5), (23, 217, 175, 6), (68, 47, 125, 8), (148, 71, 171, 5),
        (214, 153, 100, 7), (73, 219, 205, 14), (60, 79, 67, 8), (157, 241, 84, 10),
        (92, 136, 43, 8), (52, 195, 183, 6), (96, 48, 161, 8), (190, 170, 228, 7),
        (49, 226, 107, 10), (32, 37, 224, 4), (30, 132, 11, 2),
    ];
    const EIGHT_TO_16: &[(u8, u8)] = &[
        (16, 0), (17, 4), (18, 4), (19, 4), (20, 4), (21, 4), (22, 2), (23, 8), (24, 8), (25, 6),
        (26, 12), (27, 12), (28, 2), (29, 6), (30, 6), (31, 6), (32, 6), (33, 12), (34, 2), (35, 6),
        (36, 6), (37, 6), (38, 6), (39, 6), (40, 2), (41, 10), (42, 6), (43, 6), (44, 6), (45, 14),
        (46, 2), (47, 10), (48, 10), (49, 6), (50, 14), (51, 14), (52, 1), (53, 5), (54, 5),
        (55, 5), (56, 5), (57, 12), (58, 3), (59, 8), (60, 8), (61, 12), (62, 12), (63, 12),
        (64, 3), (65, 8), (66, 8), (67, 7), (68, 12), (69, 12), (70, 2), (71, 10), (72, 7), (73, 7),
        (74, 7), (75, 14), (76, 10), (77, 10), (78, 10), (79, 7), (80, 14), (81, 14), (82, 10),
        (83, 10), (84, 10), (85, 14), (86, 14), (87, 14), (88, 1), (89, 5), (90, 5), (91, 5),
        (92, 5), (93, 5), (94, 3), (95, 8), (96, 8), (97, 12), (98, 12), (99, 12), (100, 3),
        (101, 8), (102, 7), (103, 7), (104, 7), (105, 12), (106, 3), (107, 7), (108, 7), (109, 7),
        (110, 7), (111, 7), (112, 10), (113, 10), (114, 7), (115, 7), (116, 7), (117, 14),
        (118, 10), (119, 10), (120, 10), (121, 14), (122, 14), (123, 14), (124, 1), (125, 5),
        (126, 5), (127, 5), (128, 5), (129, 5), (130, 3), (131, 9), (132, 9), (133, 7), (134, 13),
        (135, 13), (136, 3), (137, 7), (138, 7), (139, 7), (140, 7), (141, 7), (142, 3), (143, 7),
        (144, 7), (145, 7), (146, 7), (147, 7), (148, 11), (149, 7), (150, 7), (151, 7), (152, 7),
        (153, 15), (154, 11), (155, 11), (156, 11), (157, 7), (158, 15), (159, 15), (160, 1),
        (161, 5), (162, 5), (163, 5), (164, 5), (165, 5), (166, 3), (167, 9), (168, 9), (169, 13),
        (170, 13), (171, 13), (172, 3), (173, 9), (174, 7), (175, 7), (176, 7), (177, 13), (178, 3),
        (179, 7), (180, 7), (181, 7), (182, 7), (183, 7), (184, 11), (185, 11), (186, 11), (187, 7),
        (188, 15), (189, 15), (190, 11), (191, 11), (192, 11), (193, 15), (194, 15), (195, 15),
        (196, 1), (197, 9), (198, 5), (199, 5), (200, 5), (201, 13), (202, 9), (203, 9), (204, 9),
        (205, 13), (206, 13), (207, 13), (208, 9), (209, 9), (210, 9), (211, 13), (212, 13),
        (213, 13), (214, 11), (215, 11), (216, 7), (217, 7), (218, 7), (219, 15), (220, 11),
        (221, 11), (222, 11), (223, 15), (224, 15), (225, 15), (226, 11), (227, 11), (228, 11),
        (229, 15), (230, 15), (231, 15), (232, 0), (233, 0), (234, 0), (235, 0), (236, 8), (237, 8),
        (238, 8), (239, 8), (240, 8), (241, 8), (242, 8), (243, 8), (244, 7), (245, 7), (246, 7),
        (247, 7), (248, 7), (249, 7), (250, 7), (251, 7), (252, 7), (253, 15), (254, 15), (255, 15),
    ];

    #[test]
    fn truecolor_downgrades_to_256_as_rich() {
        for &(r, g, b, want) in TRUE_TO_256 {
            assert_eq!(downgrade(Color::Rgb(r, g, b), Depth::Ansi256), Color::EightBit(want), "{r},{g},{b}");
        }
    }

    #[test]
    fn truecolor_downgrades_to_16_as_rich() {
        for &(r, g, b, want) in TRUE_TO_16 {
            assert_eq!(downgrade(Color::Rgb(r, g, b), Depth::Ansi16), Color::Standard(want), "{r},{g},{b}");
        }
    }

    #[test]
    fn eight_bit_downgrades_to_16_as_rich() {
        for &(n, want) in EIGHT_TO_16 {
            assert_eq!(downgrade(Color::EightBit(n), Depth::Ansi16), Color::Standard(want), "{n}");
        }
    }

    #[test]
    fn a_colour_at_or_below_the_depth_is_kept() {
        assert_eq!(downgrade(Color::Rgb(1, 2, 3), Depth::Truecolor), Color::Rgb(1, 2, 3));
        assert_eq!(downgrade(Color::EightBit(80), Depth::Ansi256), Color::EightBit(80));
        assert_eq!(downgrade(Color::Standard(9), Depth::Ansi256), Color::Standard(9));
        assert_eq!(downgrade(Color::Standard(9), Depth::Ansi16), Color::Standard(9));
    }
}
