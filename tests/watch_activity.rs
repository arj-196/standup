//! The Activity State: what the tail of a Session's log says the agent is
//! doing *now* (ADR 0004 § the Activity State). Port of
//! `tests/test_watch_activity.py`.
//!
//! Read through the stream's published state, never off a tailer, because the
//! state as published is the state *plus* the display floor — a reading of the
//! log against the clock — and the floor is the half no other Watch test could
//! see.
//!
//! The clock is injected rather than waited on: Python monkeypatches
//! `watchstream._now`, the one place the stream asks what time it is; the Rust
//! stream takes that clock as a closure (`WatchOpts::clock`), so pinning it is
//! what makes a one-second rule testable in a millisecond. Everything runs
//! over temp JSONL plus a scratch repo.

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use chrono::{DateTime, Duration, TimeZone, Utc};
use home::FakeHome;
use repos::{RepoOpts, Scratch, ScratchRepo};
use serde_json::json;
use sessions::{CallOpts, EditOpts, InterruptOpts, SessionLog, SessionOpts, TurnOpts};
use standup::brief;
use standup::cache::NullCache;
use standup::claude_logs;
use standup::watchstream::{Activity, WatchOpts, WatchStream, ACT_FLOOR};

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 13, 9, 0, 0).unwrap()
}

/// a real log's gap, not a fixture minute
fn step() -> Duration {
    Duration::milliseconds(200)
}

/// long past the display floor
fn later() -> Duration {
    Duration::seconds(30)
}

/// A Session in `repo`, its lines a fifth of a second apart from T0.
fn log(repo: &ScratchRepo, session_id: &str) -> SessionLog {
    SessionLog::new(SessionOpts::new().cwd(repo.p()).session_id(session_id).start(t0()).step(step()))
}

fn default_log(repo: &ScratchRepo) -> SessionLog {
    log(repo, &"1".repeat(36))
}

/// A started Watch over every log written so far, read `at` after T0.
///
/// Started and read at the same instant: backfill walks the whole file and
/// leaves the state at the true tail, so a session mid-turn at launch is
/// already in the right state before its first live line arrives.
fn watch(repo: &ScratchRepo, home: &FakeHome, at: Duration) -> WatchStream {
    let now = t0() + at;
    let sessions = claude_logs::scan_sessions(&home.projects_dir(), &mut NullCache);
    let opts = WatchOpts::new()
        .briefs(brief::STORE.rooted_at(home.standup_root()))
        .live_window(Duration::days(365))
        .clock(move || now);
    let name = repo.path.file_name().unwrap().to_string_lossy().into_owned();
    let mut ws = WatchStream::new(&name, &[repo.p()], &sessions, home.projects_dir(), opts);
    ws.start();
    ws
}

/// One log's published Activity State — None when the turn is over.
fn activity(repo: &ScratchRepo, home: &FakeHome, log: &SessionLog, at: Duration) -> Option<Activity> {
    log.save(&home.projects_dir());
    let info = watch(repo, home, at).session_info(&log.session_id);
    info.expect("the lane should exist even with no activity").activity
}

fn bash(cmd: &str) -> CallOpts {
    CallOpts::new().mid_turn(true).input("command", json!(cmd))
}

fn write_mid_turn() -> EditOpts {
    EditOpts::new().tool("Write").input("content", json!("x = 1\n")).mid_turn(true)
}

fn pair(a: Option<Activity>) -> (String, DateTime<Utc>) {
    let a = a.expect("an Activity State");
    (a.verb, a.since)
}

// --- the verbs the log states ---------------------------------------------

/// The verb is a fact off the log: the tool the turn stopped on, mapped to one
/// word. A local read narrates nothing the feed can show and still answers
/// `reading` here; an unmapped tool falls to `acting`, which is true of
/// anything — so a new or MCP tool never needs a table entry to stay honest.
#[test]
fn a_pending_tool_call_is_read_as_one_word() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let alpha = format!("{}/alpha.py", repo.p());
    let logs = [
        ("reading", log(&repo, &"a".repeat(36)).prompt("go")
            .call_with("Read", CallOpts::new().mid_turn(true).input("file_path", json!(alpha)))),
        ("writing", log(&repo, &"b".repeat(36)).prompt("go").edit_with(&alpha, write_mid_turn())),
        ("running", log(&repo, &"c".repeat(36)).prompt("go").call_with("Bash", bash("pytest -q"))),
        ("acting", log(&repo, &"d".repeat(36)).prompt("go")
            .call_with("mcp__notion__notion-fetch", CallOpts::new().mid_turn(true).input("page_id", json!("abc")))),
    ];
    for (_, l) in &logs {
        l.save(&home.projects_dir());
    }

    let ws = watch(&repo, &home, later());

    for (verb, l) in &logs {
        assert_eq!(ws.session_info(&l.session_id).unwrap().activity.unwrap().verb, *verb);
    }
}

/// The one verb no line ever states. A tool result with no assistant line
/// after it leaves the model composing, and the state's age is the age of
/// that line — the pause is all there is to read.
#[test]
fn thinking_is_inferred_from_silence() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let l = default_log(&repo).prompt("write alpha").call_with("Bash", bash("pytest -q")).tool_result("ok");

    let act = activity(&repo, &home, &l, later()).unwrap();

    assert_eq!(act.verb, "thinking");
    assert_eq!(act.since, t0() + step() * 3); // the tool_result line, not `now`
}

#[test]
fn a_prompt_with_no_answer_yet_is_thinking() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let act = activity(&repo, &home, &default_log(&repo).prompt("what changed?"), later());

    assert_eq!(pair(act), ("thinking".to_string(), t0() + step()));
}

/// Absence is the answer: any `stop_reason` other than `tool_use` ends the
/// turn, and the Watch then says nothing about the session.
#[test]
fn a_settled_turn_has_no_activity_at_all() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let l = default_log(&repo)
        .prompt("write alpha")
        .call_with("Bash", bash("pytest -q"))
        .tool_result("ok")
        .turn("Done.");

    assert_eq!(activity(&repo, &home, &l, later()), None);
}

/// `stop_reason` belongs to the whole assistant *message*, whose blocks are
/// flushed as separate lines: a preamble text block carries `tool_use` while
/// naming no tool. Reading the stop reason alone made every one of those
/// `acting` — a verb reserved for a tool absent from the table.
#[test]
fn a_line_naming_no_tool_leaves_the_state_where_it_was() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let l = default_log(&repo)
        .prompt("write alpha")
        .call_with("Bash", bash("pytest -q"))
        .turn_with("Let me check the failure.", TurnOpts::new().mid_turn(true));

    let act = activity(&repo, &home, &l, later()).unwrap();

    assert_eq!(act.verb, "running"); // not `acting`
    assert_eq!(act.since, t0() + step() * 2); // and not the later line's age
}

// --- an interrupt settles the state ---------------------------------------

/// Esc, a mid-turn shutdown and a refused tool call all arrive as plain user
/// lines, and must be read before the prompt reading: their text is
/// `[Request interrupted by user]`, which would otherwise look like a question
/// — and the state would read `thinking` for as long as the Watch stays open.
#[test]
fn an_interrupt_settles_the_state() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let esc = log(&repo, &"e".repeat(36)).prompt("write alpha").call_with("Bash", bash("sleep 600")).interrupt();
    let refused = log(&repo, &"f".repeat(36))
        .prompt("write alpha")
        .call_with("Bash", bash("sleep 600"))
        .interrupt_with(InterruptOpts::new().text("[Request interrupted by user for tool use]"));

    assert_eq!(activity(&repo, &home, &esc, later()), None);
    assert_eq!(activity(&repo, &home, &refused, later()), None);
}

/// The interrupt used to be read off `interruptedMessageId` /
/// `interruptedByShutdown` alone — tags almost no real interrupt line carries
/// (2 of 79 across a machine's logs), which left interrupted sessions stuck
/// reading `thinking` until they aged out of the Live window. Both shapes
/// settle: a log that has the tag is not wrong (ADR 0004 § the Activity
/// State).
#[test]
fn an_interrupt_settles_the_state_without_its_retired_tag() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let untagged = log(&repo, &"a".repeat(36)).prompt("write alpha").call_with("Bash", bash("sleep 600")).interrupt();
    let tagged = log(&repo, &"b".repeat(36))
        .prompt("write alpha")
        .call_with("Bash", bash("sleep 600"))
        .interrupt_with(InterruptOpts::new().tagged(true));
    let quit = log(&repo, &"c".repeat(36))
        .prompt("write alpha")
        .call_with("Bash", bash("sleep 600"))
        .interrupt_with(InterruptOpts::new().shutdown(true).tagged(true));

    assert_eq!(activity(&repo, &home, &untagged, later()), None);
    assert_eq!(activity(&repo, &home, &tagged, later()), None);
    assert_eq!(activity(&repo, &home, &quit, later()), None);
}

// --- the display floor ----------------------------------------------------

/// Without the floor `reading` and `writing` were unobservable — a local
/// `Read` returns in ~25ms, below the poll interval, so the band read
/// `thinking` in nearly every frame. The verb holds for ACT_FLOOR, and the age
/// shown is the verb's real age, never the floor's.
#[test]
fn a_tool_verb_holds_the_band_against_thinking_for_the_floor() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let l = default_log(&repo)
        .prompt("write alpha")
        .edit_with(&format!("{}/alpha.py", repo.p()), write_mid_turn())
        .tool_result("ok");
    let (tool_line, result_line) = (t0() + step() * 2, t0() + step() * 3);

    let within = activity(&repo, &home, &l, step() * 2 + ACT_FLOOR / 2);
    assert_eq!(pair(within), ("writing".to_string(), tool_line));

    let past = activity(&repo, &home, &l, step() * 2 + ACT_FLOOR * 2);
    assert_eq!(pair(past), ("thinking".to_string(), result_line));
}

/// The floor delays staler silence, never fresher news: a settled turn blanks
/// the band the instant the agent hands control back, even inside the floor's
/// window.
#[test]
fn the_floor_yields_to_a_turn_that_is_over() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let l = default_log(&repo)
        .prompt("write alpha")
        .edit_with(&format!("{}/alpha.py", repo.p()), write_mid_turn())
        .tool_result("ok")
        .turn("Done.");

    assert_eq!(activity(&repo, &home, &l, step() * 2 + ACT_FLOOR / 2), None);
}

#[test]
fn the_next_tool_verb_overwrites_the_held_one() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let l = default_log(&repo)
        .prompt("write alpha")
        .edit_with(&format!("{}/alpha.py", repo.p()), write_mid_turn())
        .tool_result("ok")
        .call_with("Bash", bash("pytest -q"));

    let act = activity(&repo, &home, &l, step() * 4 + ACT_FLOOR / 2);

    assert_eq!(pair(act), ("running".to_string(), t0() + step() * 4));
}
