//! The Watch's claim stream: what a tailed Session log says it did
//! (ADR 0004 § the event source). Port of `tests/test_watch_claims.py`.
//!
//! The other half of the Watch is git's ground truth (`watch_git.rs`). This
//! half is read out of the JSONL — and read through the one log reader
//! (ADR 0001 § the one log reader), so every shape pinned here is a shape the
//! Transcript and the Attributed Diff read the same way. The Watch's own
//! reading of a `tool_use` block is gone; what is left is a projection, and
//! these tests are what says the projection kept every event it used to emit.

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::collections::HashSet;

use home::FakeHome;
use repos::{RepoOpts, Scratch, ScratchRepo};
use serde_json::json;
use sessions::{an_hour_ago, CallOpts, EditOpts, SessionLog, SessionOpts};
use standup::brief;
use standup::fragments::realpath;
use standup::termout::Style;
use standup::transcript;
use standup::universe::open_universe_at;
use standup::watchstream::{FeedEvent, WatchOpts, WatchStream};

fn opts(home: &FakeHome) -> WatchOpts {
    WatchOpts::new().briefs(brief::STORE.rooted_at(home.standup_root()))
}

fn watch(repo: &ScratchRepo, home: &FakeHome) -> WatchStream {
    let u = open_universe_at(Some(&home.projects_dir()), Some(&home.codex_dir()), &home.cache_path()).unwrap();
    WatchStream::discover(&u, &repo.p(), opts(home)).unwrap()
}

/// The backfill of every Live Session in `repo` — the claim stream with no
/// git poll in it.
fn events(repo: &ScratchRepo, home: &FakeHome) -> Vec<FeedEvent> {
    watch(repo, home).start()
}

fn log_in(repo: &ScratchRepo) -> SessionLog {
    SessionLog::new(SessionOpts::new().cwd(repo.p()).start(an_hour_ago()))
}

fn edit(old: &str, new: &str) -> EditOpts {
    EditOpts::new().input("old_string", json!(old)).input("new_string", json!(new))
}

fn bash(cmd: &str) -> CallOpts {
    CallOpts::new().input("command", json!(cmd))
}

fn prompts(events: &[FeedEvent]) -> Vec<String> {
    events.iter().filter(|e| e.kind == "prompt").map(|e| e.message.clone()).collect()
}

/// One event per hunk, carrying the text the Session put in and the text it
/// took out: an Edit's two sides, a Write's content, a MultiEdit's hunks
/// under one tool id, and a NotebookEdit's `new_source` read through the same
/// reading. On the backfill pass a Write reads `modify` — the tree has long
/// moved on, so the replay does not ask git whether the path was new.
#[test]
fn every_recorded_edit_becomes_a_file_event() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let p = repo.p();
    log_in(&repo)
        .prompt("teach alpha to count")
        .edit_with(&format!("{p}/alpha.py"), edit("one\n", "two\n"))
        .edit_with(&format!("{p}/beta.py"), EditOpts::new().tool("Write").input("content", json!("print('two')\n")))
        .edit_with(&format!("{p}/gamma.py"), EditOpts::new().tool("MultiEdit").input("edits", json!([
            {"old_string": "a", "new_string": "A"},
            {"old_string": "b", "new_string": "B"}])))
        .edit_with(&format!("{p}/nb.ipynb"), EditOpts::new().tool("NotebookEdit").input("new_source", json!("cell = 1")))
        .save(&home.projects_dir());

    let files: Vec<FeedEvent> = events(&repo, &home).into_iter().filter(|e| e.kind == "file").collect();

    let got: Vec<(String, String, String, String)> = files
        .iter()
        .map(|e| (e.path.clone().unwrap(), e.change.clone().unwrap(), e.added.clone(), e.removed.clone()))
        .collect();
    let want = [
        ("alpha.py", "modify", "two\n", "one\n"),
        ("beta.py", "modify", "print('two')\n", ""),
        ("gamma.py", "modify", "A", "a"),
        ("gamma.py", "modify", "B", "b"),
        ("nb.ipynb", "modify", "cell = 1", ""),
    ];
    assert_eq!(
        got,
        want.map(|(a, b, c, d)| (a.to_string(), b.to_string(), c.to_string(), d.to_string()))
    );
    // the MultiEdit's hunks were one action by the agent, and only the shared
    // tool id remembers that once they are separate events
    // (ADR 0004 § the Change Run)
    let gamma: HashSet<_> =
        files.iter().filter(|e| e.path.as_deref() == Some("gamma.py")).map(|e| e.tool_id.clone()).collect();
    assert_eq!(gamma.len(), 1);
}

/// A MultiEdit whose hunks the reader could not make out still attributes its
/// file (ADR 0001 § the one log reader) — but there is no change to show, so
/// the feed says nothing rather than drawing an empty one. The path is still
/// explained, so the git watcher does not report it as an Unattributed Change
/// either.
#[test]
fn a_call_the_log_recorded_no_text_for_narrates_nothing() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    log_in(&repo)
        .prompt("rewrite alpha")
        .edit_with(&format!("{}/alpha.py", repo.p()), EditOpts::new().tool("MultiEdit"))
        .save(&home.projects_dir());

    let mut ws = watch(&repo, &home);
    let events = ws.start();

    assert!(events.iter().all(|e| e.kind != "file"));
    let explained: HashSet<String> = ws.tailers.values().flat_map(|t| t.edited_paths.iter().cloned()).collect();
    assert_eq!(explained, HashSet::from([realpath(&repo.path.join("alpha.py").to_string_lossy())]));
}

/// Bash carries its shell `command`; another tool carries an `args` digest; a
/// local read narrates nothing (ADR 0004 § Calls).
#[test]
fn a_call_is_every_tool_that_touches_no_file_and_is_not_silent() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    log_in(&repo)
        .prompt("look around")
        .call_with("Read", CallOpts::new().input("file_path", json!(format!("{}/alpha.py", repo.p()))))
        .call_with("Bash", bash("pytest -q"))
        .call_with("WebFetch", CallOpts::new().input("url", json!("https://example.invalid/doc")))
        .save(&home.projects_dir());

    let calls: Vec<_> = events(&repo, &home)
        .into_iter()
        .filter(|e| e.kind == "call")
        .map(|e| (e.tool.unwrap(), e.command, e.args))
        .collect();

    assert_eq!(
        calls,
        [
            ("Bash".to_string(), Some("pytest -q".to_string()), String::new()),
            ("WebFetch".to_string(), None, "https://example.invalid/doc".to_string()),
        ]
    );
}

/// The one shape the Watch's prompt reading and the Transcript's parted on,
/// settled on the reader's (ADR 0001 § the one log reader): the prose was
/// typed, so a Watch that dropped the line lost a real prompt.
///
/// It is a prompt in full, so it is a chapter break like any other: the
/// launch replay starts *there*, and the call it interrupted stays in the
/// chapter above (ADR 0004 § the event source).
#[test]
fn a_typed_line_beside_a_tool_result_is_still_a_prompt() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    log_in(&repo)
        .prompt("run the suite")
        .call_with("Bash", bash("pytest"))
        .tool_result_with("2 failed", "stop — run the other suite")
        .save(&home.projects_dir());

    let events = events(&repo, &home);

    assert_eq!(prompts(&events), ["stop — run the other suite"]);
    assert_eq!(events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["prompt"]); // the new chapter, alone
}

/// Two surfaces show you what you typed, and one reading answers for both
/// (ADR 0001 § the one log reader) — including the shapes that are *not*
/// prompts: an injected `isMeta` body nobody typed, and a slash command,
/// which reads back as the line you entered rather than the body behind it.
#[test]
fn the_watch_and_the_transcript_read_prompts_the_same_way() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let log = log_in(&repo)
        .prompt("run the suite")
        .call_with("Bash", bash("pytest"))
        .meta("# Test-Driven Development\nthe injected skill body")
        .tool_result_with("2 failed", "stop — run /tdd instead")
        .save(&home.projects_dir());

    let feed = prompts(&events(&repo, &home));
    let briefs = brief::STORE.rooted_at(home.standup_root());
    let text = transcript::render_transcript_in(&log, false, false, false, &Style::new(false), 100, &briefs).unwrap();

    assert_eq!(feed, ["stop — run /tdd instead"]);
    assert!(text.contains("stop — run /tdd instead"));
    assert!(!text.contains("the injected skill body"));
}

/// `[Request interrupted by user]` is the one non-prompt that reads as prose,
/// so the feed used to open a chapter titled with it. It is not a prompt in
/// the one reading, so it is no chapter here (ADR 0001 § the one log reader).
#[test]
fn an_interrupt_opens_no_chapter() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    log_in(&repo)
        .prompt("run the suite")
        .call_with("Bash", bash("sleep 600"))
        .interrupt()
        .save(&home.projects_dir());

    assert_eq!(prompts(&events(&repo, &home)), ["run the suite"]);
}

/// Injected material is not a prompt: a result with no prose beside it is the
/// Session's own machinery, and the feed says nothing about it.
#[test]
fn a_bare_tool_result_is_not_a_prompt() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    log_in(&repo)
        .prompt("run the suite")
        .call_with("Bash", bash("pytest"))
        .tool_result("all green")
        .save(&home.projects_dir());

    let events = events(&repo, &home);

    assert_eq!(prompts(&events), ["run the suite"]);
    assert_eq!(events.iter().filter(|e| e.kind == "call_result").map(|e| e.ok).collect::<Vec<_>>(), [Some(true)]);
}
