//! The Watch stream's own seam: a stream built from resolved values, and the
//! two answers it publishes — `poll()` and `vitals()` (ADR 0004 § discovery
//! is an entry point, not the constructor). Port of
//! `tests/test_watch_stream.py`.
//!
//! The other Watch test files each pin one witness: the claim stream
//! (`watch_claims.rs`), git's ground truth (`watch_git.rs`), the worktree lane
//! (`watch_worktrees.rs`). This one pins the *stream object* — that it can be
//! built without a Scan Universe, that one `poll()` folds both witnesses into
//! one chronological answer, and that `vitals()` carries everything the UI
//! needs without reaching into the stream's own state.
//!
//! Everything here runs against temp JSONL under a temp `projects_dir` plus a
//! scratch git repo: no `~/.claude`, no Derived Cache, no `claude` binary.

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use chrono::{DateTime, Duration, Utc};
use home::FakeHome;
use repos::{RepoOpts, Scratch, ScratchRepo};
use serde_json::json;
use sessions::{an_hour_ago, CallOpts, EditOpts, SessionLog, SessionOpts};
use standup::brief;
use standup::cache::NullCache;
use standup::claude_logs;
use standup::clock;
use standup::models::Session;
use standup::universe::open_universe_at;
use standup::watchstream::{WatchOpts, WatchStream, LIVE_THRESHOLD};

const SID: &str = "1a2b3c4d-0000-4000-8000-000000000001"; // `SessionLog().session_id`

/// Every Session in the temp log tree, read the way the Watch's caller reads
/// them — through the one log reader, over no cache at all.
fn sessions_of(projects_dir: &Path) -> Vec<Session> {
    claude_logs::scan_sessions(projects_dir, &mut NullCache)
}

/// The fake home's Brief store, so no lane reads the real `~/.standup`.
fn opts(home: &FakeHome) -> WatchOpts {
    WatchOpts::new().briefs(brief::STORE.rooted_at(home.standup_root()))
}

/// A WatchStream from resolved values: this repo's checkout, these Sessions,
/// this log directory. The plain constructor is the whole fixture surface —
/// nothing here resolves a Project Handle or opens the Derived Cache.
fn stream(repo: &ScratchRepo, home: &FakeHome, o: WatchOpts) -> WatchStream {
    let pd = home.projects_dir();
    let name = repo.path.file_name().unwrap().to_string_lossy().into_owned();
    WatchStream::new(&name, &[repo.p()], &sessions_of(&pd), pd, o)
}

/// `SessionLog(cwd=…)`, started an hour ago as Python's real-clock default is.
fn log_in(repo: &ScratchRepo) -> SessionLog {
    SessionLog::new(SessionOpts::new().cwd(repo.p()).start(an_hour_ago()))
}

/// `os.utime(path, (t, t))`: a Session's recency is its log's mtime — when the
/// log last grew (ADR 0001 § the one log reader).
fn age(path: &Path, when: DateTime<Utc>) {
    let t = SystemTime::from(when);
    fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
}

fn keys(ws: &WatchStream) -> Vec<String> {
    ws.tailers.keys().cloned().collect()
}

// --- discovery is the entry point, not the constructor --------------------

/// No Universe: the constructor takes the checkouts and the Sessions somebody
/// else resolved, and tails the ones that ran in this Repo Entry inside the
/// Live window (ADR 0004 § discovery is an entry point, not the constructor).
#[test]
fn a_stream_is_built_from_resolved_checkouts_and_sessions() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let pd = home.projects_dir();
    log_in(&repo)
        .prompt("teach alpha to count")
        .edit_with(&format!("{}/alpha.py", repo.p()),
                   EditOpts::new().input("old_string", json!("one\n")).input("new_string", json!("two\n")))
        .save(&pd);
    // a Session of another repo entirely: resolved, handed over, and not tailed
    SessionLog::new(SessionOpts::new().session_id("9".repeat(36)).cwd("/tmp/elsewhere").start(an_hour_ago()))
        .prompt("somewhere else")
        .save(&pd);

    let mut ws = stream(&repo, &home, opts(&home));

    assert_eq!(keys(&ws), [SID]);
    let files: Vec<_> = ws.start().into_iter().filter(|e| e.kind == "file").map(|e| e.path).collect();
    assert_eq!(files, [Some("alpha.py".to_string())]);
}

/// `discover()` is the launch path: a Project Handle (here a checkout path)
/// and the Scan Universe in, the same stream out — so the two entry points
/// cannot drift (ADR 0004 § discovery is an entry point, not the constructor).
#[test]
fn discovery_resolves_the_same_stream_through_the_universe() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    log_in(&repo).prompt("teach alpha to count").save(&home.projects_dir());

    let ws = {
        let u = open_universe_at(Some(&home.projects_dir()), Some(&home.codex_dir()), &home.cache_path()).unwrap();
        WatchStream::discover(&u, &repo.p(), opts(&home)).unwrap()
    };

    assert_eq!(ws.name, "tt");
    assert_eq!(ws.checkouts(), [repo.p()]);
    assert_eq!(keys(&ws), [SID]);
    assert_eq!(ws.projects_dir, Some(home.projects_dir()));
}

/// One window decides both which Sessions are picked up and which ones the
/// header calls live, and `--since` widens it — the Watch's one recency claim
/// (CONTEXT.md → Live Session).
#[test]
fn a_settled_session_is_out_of_the_window_until_it_is_widened() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let old = clock::now() - Duration::hours(3);
    let log = SessionLog::new(SessionOpts::new().cwd(repo.p()).start(old))
        .prompt("long done")
        .save(&home.projects_dir());
    // ageing the fixture means ageing the file
    age(&log, old);

    assert!(stream(&repo, &home, opts(&home)).tailers.is_empty());
    let widened = stream(&repo, &home, opts(&home).live_window(Duration::hours(4)));
    assert_eq!(keys(&widened), [SID]);
    assert_eq!(widened.live_window, Duration::hours(4));
    assert_eq!(stream(&repo, &home, opts(&home)).live_window, LIVE_THRESHOLD);
}

// --- poll(): both witnesses, one answer -----------------------------------

/// A poll reads what the tailed logs appended *and* what git can see, and
/// hands back both — the claims-vs-truth split the whole Watch is built on
/// (ADR 0004 § the event source). A path a Session claimed is narrated once,
/// by the Session; the unclaimed one is the git watcher's, and unattributed.
#[test]
fn one_poll_folds_the_claim_stream_and_the_ground_truth() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let pd = home.projects_dir();
    let log = log_in(&repo).prompt("teach alpha to count");
    log.save(&pd);
    let mut ws = stream(&repo, &home, opts(&home));
    ws.start();

    // the Session claims one file, a human dirties another, and both land in
    // the same window — the tail is appended to the *same* log the Watch is
    // tailing
    repo.write("alpha.py", "print('one')\n");
    repo.write("beta.py", "print('two')\n");
    let log = log.edit_with(&format!("{}/alpha.py", repo.p()),
                            EditOpts::new().tool("Write").input("content", json!("print('one')\n")));
    log.save(&pd);
    ws.expire_git_timer();
    let events = ws.poll();

    let claimed: Vec<_> = events.iter().filter(|e| e.kind == "file" && e.session_id.is_some()).collect();
    let witnessed: Vec<_> = events.iter().filter(|e| e.kind == "file" && e.session_id.is_none()).collect();
    assert_eq!(
        claimed.iter().map(|e| (e.path.clone().unwrap(), e.added.clone())).collect::<Vec<_>>(),
        [("alpha.py".to_string(), "print('one')\n".to_string())]
    );
    assert_eq!(
        witnessed.iter().map(|e| (e.path.clone().unwrap(), e.change.clone().unwrap(), e.added.clone()))
            .collect::<Vec<_>>(),
        [("beta.py".to_string(), "create".to_string(), "print('two')".to_string())]
    );
    // the git watcher restates a path's whole delta; a Session's claim adds
    // one hunk to it (ADR 0004 § the Change Run)
    assert_eq!(claimed.iter().map(|e| e.restates).collect::<Vec<_>>(), [false]);
    assert_eq!(witnessed.iter().map(|e| e.restates).collect::<Vec<_>>(), [true]);
}

/// Discovery runs on its own cadence while the Watch is open: a log that did
/// not exist at launch is announced once, then tailed from the top — it is
/// all fresh.
#[test]
fn a_session_log_appearing_mid_watch_gets_a_lane() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let mut ws = stream(&repo, &home, opts(&home));

    let sid = "7".repeat(36);
    SessionLog::new(SessionOpts::new().session_id(sid.clone()).cwd(repo.p()).start(an_hour_ago()))
        .prompt("a session that started after the watch")
        .edit_with(&format!("{}/alpha.py", repo.p()),
                   EditOpts::new().input("old_string", json!("one\n")).input("new_string", json!("two\n")))
        .save(&home.projects_dir());
    ws.expire_discovery_timer();
    let events = ws.poll();

    let sessions: Vec<_> =
        events.iter().filter(|e| e.kind == "session").map(|e| (e.kind.clone(), e.session_id.clone())).collect();
    assert_eq!(sessions, [("session".to_string(), Some(sid.clone()))]);
    let files: Vec<_> = events.iter().filter(|e| e.kind == "file").map(|e| e.path.clone()).collect();
    assert_eq!(files, [Some("alpha.py".to_string())]);
    assert_eq!(ws.session_num(&sid), 1);
}

/// `-q`: files, commits, pushes and Unattributed Changes only — no Calls, no
/// prompts, no session marks.
#[test]
fn quiet_drops_everything_that_is_not_a_change() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    log_in(&repo)
        .prompt("teach alpha to count")
        .call_with("Bash", CallOpts::new().input("command", json!("pytest -q")))
        .edit_with(&format!("{}/alpha.py", repo.p()),
                   EditOpts::new().input("old_string", json!("one\n")).input("new_string", json!("two\n")))
        .save(&home.projects_dir());

    let kinds: HashSet<String> =
        stream(&repo, &home, opts(&home).quiet(true)).start().into_iter().map(|e| e.kind).collect();

    assert_eq!(kinds, HashSet::from(["file".to_string()]));
}

// --- vitals: everything the header needs, published -----------------------

#[test]
fn vitals_state_the_repo_its_branch_and_its_dirt() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    log_in(&repo).prompt("teach alpha to count").save(&home.projects_dir());
    repo.write("alpha.py", "print('one')\n");

    let v = stream(&repo, &home, opts(&home)).vitals();

    assert_eq!((v.repo.as_str(), v.path.clone(), v.branch.as_str(), v.dirty), ("tt", repo.p(), "main", 1));
}

/// A `LiveSessionInfo` is the whole of what the header (and the `s` key)
/// needs about a Session — including the log path, so opening a Transcript
/// never means reaching into the stream's tailers (ADR 0004 § discovery is an
/// entry point, not the constructor).
#[test]
fn a_live_session_row_carries_its_lane_number_handle_and_log() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let log = log_in(&repo)
        .ai_title("Teach alpha to count")
        .prompt("teach alpha to count")
        .save(&home.projects_dir());

    let v = stream(&repo, &home, opts(&home)).vitals();

    assert_eq!(v.live.len(), 1);
    let ls = &v.live[0];
    assert_eq!((ls.num, ls.handle(), ls.title.as_str()), (1, SID[..8].to_string(), "Teach alpha to count"));
    assert_eq!(Path::new(&ls.log_path), log);
    assert_eq!(v.last.as_ref().unwrap().session_id, ls.session_id);
}

/// The quiet header states the absence with a handle, so a widened window is
/// what turns that Session into a lane rather than the only way to name it.
#[test]
fn the_last_appended_session_is_named_even_when_nothing_is_live() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let old = clock::now() - Duration::hours(3);
    let log = log_in(&repo).prompt("long done").save(&home.projects_dir());
    age(&log, old);

    let v = stream(&repo, &home, opts(&home).live_window(Duration::hours(4))).vitals();
    assert_eq!(v.live.iter().map(|ls| ls.session_id.as_str()).collect::<Vec<_>>(), [SID]);

    let mut ws = stream(&repo, &home, opts(&home));
    ws.add_tailer(sessions_of(&home.projects_dir()).remove(0)); // tailed, but long out of window
    let v = ws.vitals();
    assert!(v.live.is_empty());
    assert_eq!(v.last.map(|l| l.session_id), Some(SID.to_string()));
}

/// The header states a widened window, always — it is why a Session that went
/// quiet an hour ago has a lane. The *fact* travels on Vitals, so the UI
/// neither imports `LIVE_THRESHOLD` nor re-derives the comparison
/// (ADR 0004 § discovery is an entry point, not the constructor).
#[test]
fn a_widened_live_window_is_published_as_a_fact() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());

    assert_eq!(stream(&repo, &home, opts(&home)).vitals().widened_window, None);
    assert_eq!(
        stream(&repo, &home, opts(&home).live_window(Duration::hours(2))).vitals().widened_window,
        Some(Duration::hours(2))
    );
}

/// What the `s` key asks: the Session it is about, live or settled, and None
/// for one this Watch never tailed.
#[test]
fn a_tailed_sessions_info_is_published_by_id() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let log = log_in(&repo).prompt("teach alpha").save(&home.projects_dir());

    let ws = stream(&repo, &home, opts(&home));

    let info = ws.session_info(SID).unwrap();
    assert_eq!(Path::new(&info.log_path), log);
    assert!(ws.session_info(&"9".repeat(36)).is_none());
}

// --- edge cases checked against Python --------------------------------------

/// The tailer reads complete lines only: a partial last line waits for its
/// newline, a line that is not UTF-8 is skipped, and a log that shrinks is
/// read again from the top (truncation/rotation) — as `_Tailer.read_new` does.
#[test]
fn the_tail_reads_complete_lines_and_starts_over_when_truncated() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let pd = home.projects_dir();
    let log = log_in(&repo).prompt("first");
    let path = log.save(&pd);
    let mut ws = stream(&repo, &home, opts(&home));
    ws.start();

    let log = log.prompt("second");
    let full = log.to_jsonl();
    let lines: Vec<&str> = full.split_inclusive('\n').collect();
    let prefix: String = lines[..lines.len() - 2].concat();
    let tail_line = lines[lines.len() - 2]; // the `user` line of "second"
    // half a line: nothing yet
    let half = &tail_line[..tail_line.len() / 2];
    fs::write(&path, format!("{prefix}{half}")).unwrap();
    assert!(ws.poll().iter().all(|e| e.kind != "prompt"));
    // an invalid-UTF-8 line before the rest of it is skipped, the line lands
    let mut bytes = prefix.clone().into_bytes();
    bytes.extend_from_slice(b"\xff\xfe not json\n");
    bytes.extend_from_slice(tail_line.as_bytes());
    fs::write(&path, &bytes).unwrap();
    let msgs: Vec<String> = ws.poll().into_iter().filter(|e| e.kind == "prompt").map(|e| e.message).collect();
    assert_eq!(msgs, ["second"]);
    // truncated to something shorter: read from the top again
    let short = log_in(&repo).prompt("third").to_jsonl();
    assert!((short.len() as u64) < fs::metadata(&path).unwrap().len());
    fs::write(&path, &short).unwrap();
    let msgs: Vec<String> = ws.poll().into_iter().filter(|e| e.kind == "prompt").map(|e| e.message).collect();
    assert_eq!(msgs, ["third"]);
}

/// The cadences are read off the injected monotonic clock, so a test steps the
/// stream through them without sleeping: git every GIT_POLL_INTERVAL (first
/// poll at once), discovery every DISCOVERY_INTERVAL from construction.
#[test]
fn the_cadences_run_on_the_injected_monotonic_clock() {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration as StdDuration, Instant};

    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let t = Arc::new(Mutex::new(Instant::now()));
    let clock = Arc::clone(&t);
    let mut ws = stream(&repo, &home, opts(&home).monotonic(move || *clock.lock().unwrap()));
    let advance = |secs: u64| *t.lock().unwrap() += StdDuration::from_secs(secs);

    assert!(ws.poll().is_empty()); // the first git pass runs at once: nothing dirty
    repo.write("alpha.py", "x\n");
    advance(1);
    assert!(ws.poll().is_empty()); // inside the git interval
    advance(1);
    assert_eq!(ws.poll().iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["file"]);

    log_in(&repo).prompt("late").save(&home.projects_dir());
    advance(7); // 9s since construction: no discovery yet
    assert!(ws.poll().iter().all(|e| e.kind != "session"));
    advance(1);
    assert_eq!(ws.poll().iter().filter(|e| e.kind == "session").count(), 1);
}

/// `parting_snapshot()` with nothing seen; the minute count rounds and floors
/// at 1, as Python's `max(1, round(secs / 60))`.
#[test]
fn the_parting_snapshot_names_what_was_seen() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let mut ws = stream(&repo, &home, opts(&home));
    assert_eq!(ws.parting_snapshot(), "watched tt for 1m — no activity\nnow: clean on main");

    repo.write("alpha.py", "x\n");
    ws.expire_git_timer();
    ws.poll();
    assert_eq!(ws.parting_snapshot(), "watched tt for 1m — 1 file touched\nnow: 1 dirty on main");
}
