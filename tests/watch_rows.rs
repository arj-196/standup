//! Tests for `standup::watchrow` — the Watch's row model, decided without a UI
//! (ports `tests/test_watch_rows.py`; ADR 0004 § the stream/UI boundary).
//!
//! Admission into a **Change Run**, the fold for each of the two witnesses,
//! where the collapsed window sits, what the typing animation still owes, how a
//! **Call**'s input decomposes into body rows, and whether there is anything to
//! disclose — pinned as tables over Feed Events.

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::{json, Value};
use standup::watchrow::*;
use standup::watchstream::{CommitFile, FeedEvent};

const SID: &str = "1234abcd-0000-0000-0000-000000000000";
const OTHER: &str = "5678efab-0000-0000-0000-000000000000";

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 13, 9, 15, 0).unwrap()
}

fn at(seconds: i64) -> DateTime<Utc> {
    t0() + Duration::seconds(seconds)
}

fn s(x: &str) -> Vec<String> {
    x.split('\n').map(str::to_string).collect()
}

fn lines(prefix: &str, n: usize) -> String {
    (0..n).map(|i| format!("{prefix}{i}")).collect::<Vec<_>>().join("\n")
}

/// A Session's claimed edit — one hunk, from one tool call.
fn claim_with(seconds: i64, added: &str, removed: &str, tool_id: &str) -> FeedEvent {
    let mut e = FeedEvent::new("file", at(seconds));
    e.session_id = Some(SID.into());
    e.path = Some("src/alpha.py".into());
    e.change = Some("modify".into());
    e.added = added.into();
    e.removed = removed.into();
    e.tool_id = Some(tool_id.into());
    e
}

fn claim(seconds: i64) -> FeedEvent {
    claim_with(seconds, "one", "", "t1")
}

fn claim_added(seconds: i64, added: &str) -> FeedEvent {
    claim_with(seconds, added, "", "t1")
}

fn claim_tool(seconds: i64, added: &str, tool_id: &str) -> FeedEvent {
    claim_with(seconds, added, "", tool_id)
}

/// Git's observation of a dirty path — the whole delta, restating what it last
/// said about that path.
fn observation_with(seconds: i64, added: &str, removed: &str) -> FeedEvent {
    let mut e = FeedEvent::new("file", at(seconds));
    e.path = Some("src/alpha.py".into());
    e.change = Some("modify".into());
    e.added = added.into();
    e.removed = removed.into();
    e.restates = true;
    e
}

fn observation(seconds: i64) -> FeedEvent {
    observation_with(seconds, "one", "")
}

fn call(tool: &str, tool_input: Option<Value>, command: Option<&str>) -> FeedEvent {
    let mut e = FeedEvent::new("call", at(0));
    e.session_id = Some(SID.into());
    e.tool = Some(tool.into());
    e.command = command.map(str::to_string);
    e.tool_input = tool_input.map(|v| v.as_object().expect("an object").clone());
    e
}

fn call_default(tool_input: Value) -> FeedEvent {
    call("notion-fetch", Some(tool_input), None)
}

// --- admission: what a Change Run absorbs ---------------------------------

#[test]
fn what_a_change_run_admits() {
    let window = RUN_WINDOW.num_seconds();
    let mut other_path = claim(2);
    other_path.path = Some("src/beta.py".into());
    let mut other_session = claim(2);
    other_session.session_id = Some(OTHER.into());
    let mut live_replayed = claim(2);
    live_replayed.backfill = true;
    let mut replayed_first = claim(0);
    replayed_first.backfill = true;
    let mut call_t1 = call("notion-fetch", None, None);
    call_t1.tool_id = Some("t1".into());
    let mut commit = FeedEvent::new("commit", at(2));
    commit.session_id = Some(SID.into());
    commit.sha = Some("abc1234".into());
    commit.message = "landed".into();

    let table: Vec<(&str, FeedEvent, FeedEvent, bool)> = vec![
        ("the next hunk of the same file, same session", claim(0), claim_tool(2, "two", "t2"), true),
        ("another hunk of the same tool call", claim(0), claim_added(0, "two"), true),
        ("a hunk of a different file", claim(0), other_path, false),
        ("a hunk claimed by a different session", claim(0), other_session, false),
        ("git's observation of the file a session is claiming", claim(0), observation(2), false),
        ("a session's claim about the file git is observing", observation(0), claim(2), false),
        (
            "git's next observation of the same path",
            observation(0),
            observation_with(2, "one\ntwo", ""),
            true,
        ),
        ("a replayed hunk landing under a live run", claim(0), live_replayed, false),
        ("a live hunk landing under a replayed run", replayed_first, claim(2), false),
        ("a hunk arriving exactly on the run window", claim(0), claim(window), true),
        ("a hunk arriving a second past the run window", claim(0), claim(window + 1), false),
        ("a Call on the same file's tool id", claim(0), call_t1.clone(), false),
        ("a file event under a Call", call_t1, claim(2), false),
        ("a commit of the same path", claim(0), commit, false),
    ];
    for (what, first, nxt, absorbed) in table {
        assert_eq!(EventRow::new(first).absorbs(&nxt), absorbed, "{what}");
    }
}

#[test]
fn adjacency_is_asked_of_the_tail_row_only() {
    let mut row = EventRow::new(claim(0));
    row.absorb(&claim_tool(2, "two", "t2"), false);

    // the run has moved on with its newest event, but its identity — path,
    // witness, and the birth instant the window is measured from — has not
    assert!(row.absorbs(&claim_tool(4, "three", "t3")));
    assert!(!row.absorbs(&claim(RUN_WINDOW.num_seconds() + 1)));
}

// --- the fold: one shape per witness --------------------------------------

#[test]
fn a_claimed_run_accumulates_its_hunks_and_counts_tool_calls() {
    let mut row = EventRow::new(claim_with(0, "one", "ONE", "t1"));

    row.absorb(&claim_with(1, "two", "TWO", "t1"), false);
    row.absorb(&claim_with(2, "three", "", "t1"), false);

    assert_eq!(row.added_raw, ["one", "two", "three"]);
    assert_eq!(row.removed_raw, ["ONE", "TWO"]);
    assert_eq!(row.calls, ["t1".to_string()].into()); // one MultiEdit, three hunks
    assert_eq!(row.contributions, 3);

    row.absorb(&claim_tool(3, "four", "t2"), false);
    assert_eq!(row.calls, ["t1".to_string(), "t2".to_string()].into());
}

#[test]
fn a_git_witnessed_run_restates_the_whole_delta() {
    let mut row = EventRow::new(observation_with(0, "one\ntwo", "ONE"));

    row.absorb(&observation_with(2, "one", ""), false);

    assert_eq!(row.added_raw, ["one"]);
    assert!(row.removed_raw.is_empty());
    assert_eq!(row.contributions, 2);
    assert!(row.calls.is_empty()); // git polls are not tool calls
}

#[test]
fn a_run_keeps_the_time_and_change_it_was_born_with() {
    let mut row = EventRow::new(claim(0));

    row.absorb(&claim_tool(5, "two", "t2"), false);

    assert_eq!(row.event.when, at(0));
    assert_eq!(row.event.change.as_deref(), Some("modify"));
}

#[test]
fn the_counts_describe_the_body_beneath_them() {
    let mut claimed = EventRow::new(claim_with(0, "one\ntwo", "ONE", "t1"));
    claimed.absorb(&claim_tool(2, "three", "t2"), false);
    let mut observed = EventRow::new(observation_with(0, "one\ntwo", ""));
    observed.absorb(&observation_with(2, "one\ntwo\nthree", ""), false);

    assert_eq!((claimed.added_raw.len(), claimed.removed_raw.len()), (3, 1));
    assert_eq!((observed.added_raw.len(), observed.removed_raw.len()), (3, 0));
}

// --- the collapsed window: fold, don't clip -------------------------------

#[test]
fn a_lone_event_shows_its_head() {
    let row = EventRow::new(claim_added(0, &lines("l", 20)));

    assert_eq!((row.win_start, row.win_end), (0, HEAD_LINES));
    assert_eq!((row.lines_above, row.lines_below), (0, 20 - HEAD_LINES));
    assert_eq!(row.added_window(), s(&lines("l", HEAD_LINES)));
}

#[test]
fn an_accumulating_run_shows_its_tail_once_it_holds_more_than_one_hunk() {
    let mut row = EventRow::new(claim_added(0, &lines("l", 20)));
    row.absorb(&claim_tool(2, "fresh", "t2"), false);

    assert_eq!(row.win_end, 21);
    assert_eq!(row.lines_above, 21 - HEAD_LINES);
    assert_eq!(row.lines_below, 0);
    assert_eq!(row.added_window().last().map(String::as_str), Some("fresh"));
}

#[test]
fn a_restating_run_keeps_showing_its_head_however_often_it_restates() {
    let mut row = EventRow::new(observation_with(0, &lines("l", 20), ""));
    row.absorb(&observation_with(2, &lines("l", 20), ""), false);

    assert_eq!((row.win_start, row.lines_above), (0, 0));
    assert_eq!(row.lines_below, 20 - HEAD_LINES);
}

#[test]
fn the_removed_side_shows_its_head_and_counts_the_rest() {
    let row = EventRow::new(claim_with(0, "", &lines("r", 9), "t1"));

    assert_eq!(row.removed_head(), s(&lines("r", REMOVED_LINES)));
    assert_eq!(row.removed_hidden(), 9 - REMOVED_LINES);
}

#[test]
fn a_run_stays_bounded_however_much_it_absorbs() {
    let mut row = EventRow::new(claim_added(0, "one"));
    for i in 0..40 {
        row.absorb(&claim_tool(1, &format!("l{i}"), &format!("t{i}")), false);
    }

    assert_eq!(row.win_end - row.win_start, HEAD_LINES);
    assert_eq!(row.lines_above, 41 - HEAD_LINES);
}

// --- disclosure: is there anything to open? -------------------------------

#[test]
fn a_file_row_discloses_the_whole_body_when_the_window_hid_some_of_it() {
    let small = EventRow::new(claim_with(0, "one\ntwo", "ONE", "t1"));
    let big = EventRow::new(claim_with(0, &lines("l", 20), &lines("r", 9), "t1"));

    assert_eq!(small.disclosure_lines(), None);
    assert_eq!(big.disclosure_lines(), Some(29)); // 20 added + 9 removed
    assert!(big.expandable() && !small.expandable());
}

#[test]
fn a_call_that_the_header_carried_whole_discloses_nothing() {
    let short = EventRow::new(call("WebFetch", Some(json!({"url": "https://x.test"})), None));
    let url = format!("https://x.test/{}", "a".repeat(CALL_HEAD_LIMIT));
    let long = EventRow::new(call("WebFetch", Some(json!({ "url": url })), None));
    let multi = EventRow::new(call_default(json!({"id": "p", "depth": 2})));
    let empty = EventRow::new(call_default(json!({})));

    assert!(!short.call_expandable() && !short.expandable());
    assert!(long.call_expandable() && long.expandable());
    assert!(multi.call_expandable());
    assert!(empty.call_rows.is_empty() && !empty.call_expandable());
}

#[test]
fn a_commit_discloses_its_files_and_a_bare_git_fact_discloses_nothing() {
    let mut with_files = FeedEvent::new("commit", at(0));
    with_files.sha = Some("abc1234".into());
    with_files.message = "landed".into();
    with_files.files = vec![CommitFile {
        path: "a.py".into(),
        change: "modify".into(),
        added: "one".into(),
        removed: String::new(),
    }];
    let commit = EventRow::new(with_files);
    let mut bare_ev = FeedEvent::new("commit", at(0));
    bare_ev.sha = Some("abc1234".into());
    bare_ev.message = "landed".into();
    let bare = EventRow::new(bare_ev);
    let mut push_ev = FeedEvent::new("push", at(0));
    push_ev.message = "main  1 commit".into();
    let push = EventRow::new(push_ev);

    assert!(commit.expandable());
    assert!(!bare.expandable());
    assert!(!push.expandable());
}

// --- a Call's body: the input entire --------------------------------------

fn row(path: Option<&str>, text: &str) -> (Option<String>, String) {
    (path.map(str::to_string), text.to_string())
}

#[test]
fn a_calls_body_is_every_key_by_path_and_unclipped() {
    let mut ev = call(
        "notion-update-page",
        Some(json!({
            "page_id": "p1", "command": "update_content",
            "content_updates": [{"new_str": "hello\nworld"}],
            "empty": {},
        })),
        None,
    );
    ev.args = "update_content".into(); // the old lossy digest
    let r = EventRow::new(ev);

    assert_eq!(
        r.call_rows,
        vec![
            row(Some("page_id"), "p1"),
            row(Some("command"), "update_content"),
            row(Some("content_updates[0].new_str"), "hello"),
            row(None, "world"),
            row(Some("empty"), "{}"),
        ]
    );
    assert_eq!(r.shell_rows, 0);
}

#[test]
fn a_bash_calls_command_leads_its_body_and_its_other_keys_follow() {
    let r = EventRow::new(call(
        "Bash",
        Some(json!({"command": "cd src\nuv run pytest", "description": "run the suite"})),
        Some("cd src\nuv run pytest"),
    ));

    assert_eq!(r.shell_rows, 2);
    assert_eq!(
        r.call_rows,
        vec![
            row(None, "cd src"),
            row(None, "uv run pytest"),
            row(Some("description"), "run the suite"),
        ]
    );
}

#[test]
fn a_file_or_git_event_has_no_call_body() {
    assert!(EventRow::new(claim(0)).call_rows.is_empty());
    assert!(EventRow::new(observation(0)).call_rows.is_empty());
}

// --- the animation's character budget -------------------------------------

#[test]
fn the_budget_counts_the_windows_characters_and_its_newlines() {
    let r = EventRow::new(claim_added(0, "ab\ncde"));

    assert_eq!(r.total_chars, "ab".len() + 1 + "cde".len());
    assert_eq!(r.frozen_chars, 0); // a fresh block types from nothing
    assert_eq!(r.shown_chars, r.total_chars as f64); // instant until the UI rewinds it
}

#[test]
fn absorbed_text_types_in_from_where_the_last_contribution_stopped() {
    let mut r = EventRow::new(claim_added(0, "one\ntwo"));
    r.snap();

    r.absorb(&claim_tool(2, "three", "t2"), true);

    assert_eq!(r.frozen_chars, "one\ntwo\n".len());
    assert_eq!(r.shown_chars, r.frozen_chars as f64);
    assert_eq!(r.total_chars, "one\ntwo\nthree".len());
    assert!(r.animating());
}

#[test]
fn a_restatement_lands_instantly() {
    let mut r = EventRow::new(observation_with(0, "one", ""));

    r.absorb(&observation_with(2, "one\ntwo", ""), true);

    assert!(!r.animating());
    assert_eq!(r.shown_chars, r.total_chars as f64);
}

#[test]
fn the_budget_is_spent_a_frame_at_a_time_and_can_always_be_snapped() {
    let mut r = EventRow::new(claim_added(0, "abcdef"));
    r.rewind();

    assert_eq!(r.advance(4.0), 4.0);
    assert_eq!((r.shown_chars, r.pending_chars()), (4.0, 2.0));
    assert_eq!(r.advance(10.0), 2.0); // never overspends the window
    assert!(!r.animating());

    r.rewind();
    r.snap();
    assert_eq!(r.shown_chars, r.total_chars as f64);
    assert_eq!(r.total_chars, 6);
    assert_eq!(r.advance(1.0), 0.0); // nothing left to owe
}

// --- the containment rule -------------------------------------------------

/// ADR 0004 § the stream/UI boundary, one layer further out than the stream:
/// the row model is plain data, so the policy above is testable. Python checks
/// `sys.modules`; Rust's twin is that the source names no UI crate.
#[test]
fn the_row_model_imports_no_tui() {
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/watchrow.rs"))
        .expect("watchrow.rs");
    let code: String = src
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    for ui in ["ratatui", "crossterm", "termout", "theme"] {
        assert!(!code.contains(ui), "watchrow must not use {ui}");
    }
}

// --- extra edge cases (verified against Python) ---------------------------

#[test]
fn bash_with_an_empty_command_keeps_one_blank_shell_row() {
    // Python: `"".splitlines() or [""]`
    let r = EventRow::new(call("Bash", Some(json!({"command": ""})), Some("")));
    assert_eq!(r.shell_rows, 1);
    assert_eq!(r.call_rows, vec![row(None, "")]);
}

#[test]
fn the_char_budget_counts_code_points_not_bytes() {
    let r = EventRow::new(claim_added(0, "héllo\n日本"));
    assert_eq!(r.total_chars, 5 + 1 + 2);
}

#[test]
fn bash_keeps_the_key_order_of_its_remaining_keys() {
    let r = EventRow::new(call(
        "Bash",
        Some(json!({"zeta": "1", "command": "ls", "alpha": "2", "mid": "3"})),
        Some("ls"),
    ));
    let paths: Vec<_> = r.call_rows.iter().filter_map(|(p, _)| p.clone()).collect();
    assert_eq!(paths, ["zeta", "alpha", "mid"]);
}
