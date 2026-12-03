//! `fragments` — hunk-level attribution (ADR 0007 § a hunk is attributed
//! verbatim or not at all).
//!
//! Python covers this module only through `tests/test_attributed_diff.py`
//! (which needs `diffview`), so these drive the [`Matcher`] directly. Every
//! expected verdict below was read off CPython 3.14 running
//! `standup.fragments.Matcher` on the same inputs (the Session logs built with
//! `tests/support/sessions.py`, the hunks built row by row).

use std::fs;
use std::os::unix::fs::symlink;

use chrono::{DateTime, Duration, Utc};
use standup::cache::NullCache;
use standup::fragments::*;
use standup::logs::EditBlock;
use standup::unidiff::{Hunk, Row};

// Support for the one end-to-end test below (a Session log on disk).
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/sessions.rs"]
mod sessions;
use sessions::{EditOpts, SessionLog, SessionOpts};

// --- builders ---------------------------------------------------------------

/// (tool, input key, text) — an Edit's `new_string` with its `old_string`, or a Write's `content`.
enum Ed {
    Edit(&'static str, &'static str),
    Write(&'static str),
}

fn hunk(rows: &[(char, &str)]) -> Hunk {
    let mut h = Hunk::new(1, 1);
    for (i, (sign, text)) in rows.iter().enumerate() {
        h.rows.push(Row::new(*sign, *text, i as i64 + 1));
    }
    h
}

struct Case {
    sessions: Vec<(&'static str, Vec<Ed>)>,
    rows: Vec<(char, &'static str)>,
    candidates: Vec<&'static str>,
    whole: bool,
    /// seconds relative to the first edit A recorded
    before: Option<f64>,
}

impl Case {
    fn new(sessions: Vec<(&'static str, Vec<Ed>)>, rows: &[(char, &'static str)], candidates: &[&'static str]) -> Self {
        Case { sessions, rows: rows.to_vec(), candidates: candidates.to_vec(), whole: false, before: None }
    }
    fn whole(mut self) -> Self {
        self.whole = true;
        self
    }
    fn before(mut self, secs: f64) -> Self {
        self.before = Some(secs);
        self
    }

    /// Project each session's edits (one second apart, from the same instant
    /// in every session), load them, attribute the hunk. The path is a real
    /// scratch directory so `realpath` has something to resolve.
    fn verdict(&self) -> (String, Vec<String>, bool) {
        let dir = tempfile::tempdir().unwrap();
        let d = fs::canonicalize(dir.path()).unwrap();
        let file = d.join("f.py").to_string_lossy().into_owned();
        let t0: DateTime<Utc> = "2026-03-04T11:00:00Z".parse().unwrap();
        let mut matcher = Matcher::new(None);
        for (sid, edits) in &self.sessions {
            let blocks: Vec<EditBlock> = edits
                .iter()
                .enumerate()
                .map(|(k, ed)| {
                    let when = Some(t0 + Duration::seconds(k as i64 + 1));
                    match ed {
                        Ed::Edit(old, new) => EditBlock::new("Edit", &file, *new, *old, when, format!("t{k}")),
                        Ed::Write(c) => EditBlock::new("Write", &file, *c, "", when, format!("t{k}")),
                    }
                })
                .collect();
            matcher.load_fragments(sid, project(&blocks));
        }
        // the first edit is at t0 + 1s; `before` is relative to it
        let before = self.before.map(|secs| (t0 + Duration::seconds(1)).timestamp() as f64 + secs);
        let cands: Vec<String> = self.candidates.iter().map(|s| s.to_string()).collect();
        let v = matcher.attribute(&file, &hunk(&self.rows), &cands, self.whole, before);
        (v.tier.to_string(), v.session_ids, v.partial)
    }
}

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn check(case: Case, tier: &str, sids: &[&str], partial: bool) {
    assert_eq!(case.verdict(), (tier.to_string(), ids(sids), partial));
}

use Ed::{Edit, Write};

// --- the five verdicts ------------------------------------------------------

#[test]
fn a_verbatim_block_is_likely_one_session() {
    check(
        Case::new(vec![("A", vec![Edit("a\n", "b\nc\n")])], &[('-', "a"), ('+', "b"), ('+', "c")], &["A"]),
        LIKELY, &["A"], false);
}

#[test]
fn a_block_no_session_wrote_is_unaccounted_not_unattributed() {
    check(
        Case::new(vec![("A", vec![Edit("a\n", "b\n")])], &[('+', "zzz")], &["A"]),
        UNACCOUNTED, &[], false);
}

#[test]
fn an_unaccounted_hunk_that_matched_something_is_partial() {
    check(
        Case::new(vec![("A", vec![Edit("a\n", "b\n")])],
                  &[('-', "a"), ('+', "b"), (' ', "ctx"), ('+', "hand")], &["A"]),
        UNACCOUNTED, &["A"], true);
}

#[test]
fn one_block_two_sessions_wrote_is_shared() {
    check(
        Case::new(vec![("A", vec![Edit("", "x\ny\n")]), ("B", vec![Edit("", "q\nx\ny\n")])],
                  &[('+', "x"), ('+', "y")], &["A", "B"]),
        SHARED, &["A", "B"], false);
}

#[test]
fn two_runs_each_owned_by_a_different_session_is_shared() {
    check(
        Case::new(vec![("A", vec![Edit("", "x\n")]), ("B", vec![Edit("", "y\n")])],
                  &[('+', "x"), (' ', "ctx"), ('+', "y")], &["A", "B"]),
        SHARED, &["A", "B"], false);
}

#[test]
fn no_candidate_with_an_edit_to_the_path_is_unattributed() {
    // no candidates at all, a candidate that has no log, one that never touched it
    let one = || vec![("A", vec![Edit("", "x\n")])];
    check(Case::new(one(), &[('+', "x")], &[]), UNATTRIBUTED, &[], false);
    check(Case::new(one(), &[('+', "x")], &["Z"]), UNATTRIBUTED, &[], false);
}

#[test]
fn a_candidate_that_never_touched_the_file_is_ignored() {
    check(
        Case::new(vec![("A", vec![Edit("", "x\n")]), ("B", vec![])], &[('+', "x")], &["A", "B"]),
        LIKELY, &["A"], false);
}

// --- what verbatim means ----------------------------------------------------

#[test]
fn trailing_whitespace_in_the_fragment_is_stripped() {
    check(
        Case::new(vec![("A", vec![Edit("", "x  \t\ny\n")])], &[('+', "x"), ('+', "y")], &["A"]),
        LIKELY, &["A"], false);
}

#[test]
fn trailing_whitespace_in_the_hunk_is_not_stripped() {
    // only the fragment is normalised: a hunk line with trailing spaces is a different line
    check(
        Case::new(vec![("A", vec![Edit("", "x\n")])], &[('+', "x  ")], &["A"]),
        UNACCOUNTED, &[], false);
}

#[test]
fn indentation_is_content() {
    check(
        Case::new(vec![("A", vec![Edit("", "    x\n")])], &[('+', "x")], &["A"]),
        UNACCOUNTED, &[], false);
    check(
        Case::new(vec![("A", vec![Edit("", "    x\n")])], &[('+', "    x")], &["A"]),
        LIKELY, &["A"], false);
}

#[test]
fn a_run_must_be_contiguous_in_the_fragment() {
    check(
        Case::new(vec![("A", vec![Edit("", "a\nb\nc\n")])], &[('+', "a"), ('+', "c")], &["A"]),
        UNACCOUNTED, &[], false);
    // ...but it need not be the whole fragment
    check(
        Case::new(vec![("A", vec![Edit("", "a\nb\nc\nd\n")])], &[('+', "b"), ('+', "c")], &["A"]),
        LIKELY, &["A"], false);
}

#[test]
fn a_removed_run_is_looked_for_in_what_the_session_replaced() {
    check(
        Case::new(vec![("A", vec![Edit("p\nq\n", "r\n")])],
                  &[('-', "p"), ('-', "q"), ('+', "r")], &["A"]),
        LIKELY, &["A"], false);
    // a session that only *wrote* p never removed it
    check(
        Case::new(vec![("A", vec![Edit("", "p\n")])], &[('-', "p")], &["A"]),
        UNACCOUNTED, &[], false);
}

#[test]
fn an_empty_fragment_side_matches_nothing() {
    // a pure deletion: `new` is empty, so an added run has nowhere to be found
    check(
        Case::new(vec![("A", vec![Edit("a\n", "")])], &[('-', "a")], &["A"]),
        LIKELY, &["A"], false);
    check(
        Case::new(vec![("A", vec![Edit("a\n", "")])], &[('+', "a")], &["A"]),
        UNACCOUNTED, &[], false);
}

#[test]
fn whitespace_only_runs_carry_no_identity() {
    // every run blank -> inherit the file-level verdict
    let one = || vec![("A", vec![Edit("", "x\n")])];
    check(Case::new(one(), &[('+', ""), ('+', "  ")], &["A"]), LIKELY, &["A"], false);
    check(
        Case::new(vec![("A", vec![Edit("", "x\n")]), ("B", vec![Edit("", "y\n")])],
                  &[('+', "")], &["A", "B"]),
        SHARED, &["A", "B"], false);
    // a hunk of context only has no runs at all
    check(Case::new(one(), &[(' ', "x")], &["A"]), LIKELY, &["A"], false);
}

#[test]
fn blank_lines_inside_a_run_still_have_to_match() {
    check(
        Case::new(vec![("A", vec![Write("a\n\n\nb\n\n")])],
                  &[('+', "a"), ('+', ""), ('+', ""), ('+', "b")], &["A"]),
        LIKELY, &["A"], false);
}

// --- encodings and line endings ---------------------------------------------

#[test]
fn non_ascii_text_matches_by_code_point() {
    check(
        Case::new(vec![("A", vec![Edit("", "h\u{e9}llo w\u{f6}rld \u{65e5}\u{672c}\n\u{1F600} ok\n")])],
                  &[('+', "h\u{e9}llo w\u{f6}rld \u{65e5}\u{672c}"), ('+', "\u{1F600} ok")], &["A"]),
        LIKELY, &["A"], false);
}

#[test]
fn crlf_in_the_fragment_is_stripped_but_not_in_the_hunk() {
    check(
        Case::new(vec![("A", vec![Edit("", "a\r\nb\r\n")])], &[('+', "a"), ('+', "b")], &["A"]),
        LIKELY, &["A"], false);
    check(
        Case::new(vec![("A", vec![Edit("", "a\nb\n")])], &[('+', "a\r"), ('+', "b\r")], &["A"]),
        UNACCOUNTED, &[], false);
}

#[test]
fn python_whitespace_is_what_gets_stripped() {
    // NBSP and IDEOGRAPHIC SPACE (Unicode spaces), and U+001C/U+001F, which
    // Python's str.rstrip() strips and Rust's White_Space does not
    for frag in ["x\u{a0}\u{3000}\n", "x\u{1c}\u{1f}\n"] {
        check(
            Case::new(vec![("A", vec![Edit("", frag)])], &[('+', "x")], &["A"]),
            LIKELY, &["A"], false);
    }
}

// --- a fragment appearing twice ---------------------------------------------

#[test]
fn a_fragment_recorded_twice_names_its_session_once() {
    check(
        Case::new(vec![("A", vec![Edit("", "x\n"), Edit("", "x\n")])], &[('+', "x")], &["A"]),
        LIKELY, &["A"], false);
    check(
        Case::new(vec![("A", vec![Edit("", "x\nz\nx\n")])], &[('+', "x")], &["A"]),
        LIKELY, &["A"], false);
}

#[test]
fn the_same_text_in_two_sessions_is_shared() {
    check(
        Case::new(vec![("A", vec![Edit("", "x\n")]), ("B", vec![Edit("", "x\n")])],
                  &[('+', "x")], &["A", "B"]),
        SHARED, &["A", "B"], false);
}

// --- a new file -------------------------------------------------------------

#[test]
fn a_whole_file_hunk_is_attributed_to_whoever_touched_the_file() {
    // the added row matches nothing, and it does not matter
    check(
        Case::new(vec![("A", vec![Write("a\nb\n")])],
                  &[('+', "a"), ('+', "b"), ('+', "edited later")], &["A"]).whole(),
        LIKELY, &["A"], false);
    check(
        Case::new(vec![("A", vec![Write("a\n")]), ("B", vec![Edit("a\n", "c\n")])],
                  &[('+', "a")], &["A", "B"]).whole(),
        SHARED, &["A", "B"], false);
}

// --- the commit bound -------------------------------------------------------

#[test]
fn an_edit_after_the_commit_is_not_evidence() {
    let one = || vec![("A", vec![Edit("", "x\n")])];
    check(Case::new(one(), &[('+', "x")], &["A"]).before(-1.0), UNATTRIBUTED, &[], false);
    // the bound is inclusive
    check(Case::new(one(), &[('+', "x")], &["A"]).before(0.0), LIKELY, &["A"], false);
    check(Case::new(one(), &[('+', "x")], &["A"]).before(1e6), LIKELY, &["A"], false);
}

// --- norm -------------------------------------------------------------------

fn lines(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn norm_strips_trailing_whitespace_and_trailing_blank_lines() {
    assert_eq!(norm("a  \n b\t\n\n\n"), lines(&["a", " b"]));
    assert_eq!(norm("a\n\nb"), lines(&["a", "", "b"]));
    assert_eq!(norm(""), Vec::<String>::new());
    assert_eq!(norm("\n"), Vec::<String>::new());
    assert_eq!(norm("   \n  "), Vec::<String>::new());
    assert_eq!(norm("a\r\nb\r\n"), lines(&["a", "b"]));
    // only \n splits: a lone \r is whitespace, not a line break
    assert_eq!(norm("a\rb"), lines(&["a\rb"]));
}

// --- realpath ---------------------------------------------------------------

#[test]
fn realpath_resolves_links_and_keeps_a_missing_tail() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let r = |p: &str| realpath(&format!("{}/{}", root.display(), p));
    let want = |p: &str| format!("{}/{}", root.display(), p);
    fs::create_dir_all(root.join("real/sub")).unwrap();
    symlink("real", root.join("link")).unwrap();
    symlink(root.join("real/sub"), root.join("abslink")).unwrap();
    symlink("../real", root.join("real/sub/up")).unwrap();
    symlink("loopb", root.join("loopa")).unwrap();
    symlink("loopa", root.join("loopb")).unwrap();

    assert_eq!(r("link/sub"), want("real/sub"));
    assert_eq!(r("link/nope/x"), want("real/nope/x"));
    assert_eq!(r("link/nope/../y"), want("real/y"));
    assert_eq!(r("link/sub/../../real"), want("real"));
    assert_eq!(r("abslink/.."), want("real"));
    assert_eq!(r("abslink/up/sub"), want("real/real/sub"));
    assert_eq!(r("real/./sub//"), want("real/sub"));
    assert_eq!(r("loopa"), want("loopa"));
    assert_eq!(r("loopa/x"), want("loopa/x"));
    assert_eq!(realpath("/"), "/");
    assert_eq!(realpath("/.."), "/");
}

#[test]
fn realpath_of_a_relative_path_starts_at_the_working_directory() {
    let cwd = fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
    assert_eq!(realpath("nope/x"), format!("{}/nope/x", cwd.display()));
    assert_eq!(realpath(""), cwd.to_string_lossy());
}

// --- project / for_session ----------------------------------------------------

#[test]
fn project_groups_fragments_by_realpath_in_first_seen_order() {
    let dir = tempfile::tempdir().unwrap();
    let d = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir_all(d.join("real")).unwrap();
    symlink("real", d.join("link")).unwrap();
    let via_link = d.join("link/f.py").to_string_lossy().into_owned();
    let direct = d.join("real/f.py").to_string_lossy().into_owned();
    let other = d.join("g.py").to_string_lossy().into_owned();
    let t = |s: i64| Some("2026-03-04T11:00:00Z".parse::<DateTime<Utc>>().unwrap() + Duration::seconds(s));
    let edits = vec![
        EditBlock::new("Edit", &other, "n  \n", "o\n", t(1), "a"),
        EditBlock::new("Edit", &via_link, "a\n", "", t(2), "b"),
        EditBlock::new("Edit", &direct, "b\n", "", t(3), "c"),
        EditBlock::new("MultiEdit", &direct, "", "", None, "d"),
    ];
    let got = project(&edits);
    assert_eq!(got.keys().cloned().collect::<Vec<_>>(), vec![other.clone(), direct.clone()]);
    let f = &got[&direct];
    assert_eq!(f.len(), 3);
    assert_eq!((f[0].new.clone(), f[0].old.clone()), (lines(&["a"]), Vec::<String>::new()));
    assert_eq!(f[1].new, lines(&["b"]));
    assert_eq!(f[0].path, direct);
    assert_eq!(f[0].when, Some(1_772_622_002.0));
    assert_eq!(f[2].when, None);
    assert_eq!(got[&other][0].new, lines(&["n"]));
    assert_eq!(got[&other][0].old, lines(&["o"]));
}

/// Python's `datetime.timestamp()` on a microsecond stamp: whole microseconds
/// divided once, so a fractional second round-trips exactly as in Python
/// (`datetime(2026,3,4,11,0,0,123456,tzinfo=utc).timestamp()` ==
/// 1772622000.123456).
#[test]
fn a_fragment_time_is_epoch_seconds_with_microseconds() {
    let w: DateTime<Utc> = "2026-03-04T11:00:00.123456Z".parse().unwrap();
    let got = project(&[EditBlock::new("Edit", "/nope/x", "a", "", Some(w), "t")]);
    assert_eq!(got["/nope/x"][0].when, Some(1772622000.123456));
}

#[test]
fn load_is_once_per_session() {
    let dir = tempfile::tempdir().unwrap();
    let d = fs::canonicalize(dir.path()).unwrap();
    let file = d.join("f.py").to_string_lossy().into_owned();
    let mk = |new: &str| project(&[EditBlock::new("Edit", &file, new, "", None, "t")]);
    let mut m = Matcher::new(None);
    m.load_fragments("S", mk("x\n"));
    m.load_fragments("S", mk("y\n")); // ignored, as Python's `if session_id in self._index`
    let h = hunk(&[('+', "x")]);
    let v = m.attribute(&file, &h, &ids(&["S"]), false, None);
    assert_eq!((v.tier, v.session_ids, v.partial), (LIKELY, ids(&["S"]), false));
}

/// The end-to-end path: a Session log on disk, read through the dialect,
/// projected, matched. Needs the real `claude_logs` dialect, which is still
/// the stub at the time this module was ported.
#[test]
#[ignore = "needs the claude_logs port: its dialect is still a stub"]
fn a_session_log_on_disk_attributes_a_hunk() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let d = fs::canonicalize(dir.path()).unwrap();
    let file = d.join("f.py").to_string_lossy().into_owned();
    let p = SessionLog::new(SessionOpts::new().session_id("S").cwd(d.to_string_lossy().into_owned()))
        .turn("go")
        .edit_with(&file, EditOpts::new().input("old_string", json!("")).input("new_string", json!("x  \n")))
        .save(&d.join("proj"));
    let mut cache = NullCache;
    let mut m = Matcher::new(Some(&mut cache));
    m.load("S", &p);
    let v = m.attribute(&file, &hunk(&[('+', "x")]), &ids(&["S"]), false, None);
    assert_eq!((v.tier, v.session_ids), (LIKELY, ids(&["S"])));
    assert_eq!(for_session(&p, None)[&file][0].new, lines(&["x"]));
}
