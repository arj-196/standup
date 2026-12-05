//! The Watch sees worktrees natively (ADR 0004 § the worktree lane). Port of
//! `tests/test_watch_worktrees.py`.
//!
//! Claude Code runs agents in worktrees it creates mid-run under
//! `.claude/worktrees/`, and writes each agent's transcript one level below
//! the top-level Session logs. Both halves of the Watch have to notice: the
//! claim stream (a subagent transcript becomes its own lane) and the ground
//! truth (a checkout that appears mid-watch gets polled, one that vanishes is
//! let go).

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use home::FakeHome;
use repos::{RepoOpts, Scratch, ScratchRepo};
use sessions::{an_hour_ago, fixture_session_with, EditOpts, FixtureOpts, SessionLog, SessionOpts, SubagentOpts};
use standup::brief;
use standup::cache::NullCache;
use standup::claude_logs;
use standup::universe::open_universe_at;
use standup::watchstream::{WatchOpts, WatchStream};

const AGENT_ID: &str = "ab12cd34ef567890a";

/// A WatchStream over the Scan Universe, which the Watch reads once at launch
/// and does not hold open (the Derived Cache is closed before the feed runs).
fn watch(repo: &ScratchRepo, home: &FakeHome) -> WatchStream {
    let u = open_universe_at(Some(&home.projects_dir()), Some(&home.codex_dir()), &home.cache_path()).unwrap();
    let opts = WatchOpts::new().briefs(brief::STORE.rooted_at(home.standup_root()));
    WatchStream::discover(&u, &repo.p(), opts).unwrap()
}

/// A parent Session in the main checkout, plus a subagent transcript whose cwd
/// is a `.claude/worktrees/…` worktree of the same repo. Returns the worktree
/// checkout.
fn worktree_agent(repo: &ScratchRepo, home: &FakeHome, mid_turn: bool) -> ScratchRepo {
    let wt = repo.add_worktree(
        repo.path.join(".claude").join("worktrees").join(format!("agent-{AGENT_ID}")),
        &format!("wt-{}", &AGENT_ID[..4]),
    );
    let parent = fixture_session_with(&repo.p(), FixtureOpts::new().start(an_hour_ago()));
    parent.save(&home.projects_dir());
    let sub = SessionLog::new(
        SessionOpts::new().session_id(AGENT_ID).cwd(wt.p()).sidechain(true).start(an_hour_ago()),
    )
    .prompt("You are implementing issue #1 in an isolated git worktree.")
    .edit_with(&format!("{}/alpha.py", wt.p()), EditOpts::new().mid_turn(mid_turn));
    sub.save_subagent_with(&home.projects_dir(), &parent,
                           SubagentOpts::new().description("Implement issue #1 in worktree"));
    wt
}

// --- the claim stream: subagent transcripts become lanes -----------------

/// A subagent transcript already on disk at launch is tailed like any Live
/// Session: addressed by the agent id, titled by the spawn description from
/// its `.meta.json` (ADR 0004 § the worktree lane).
#[test]
fn a_worktree_agents_transcript_is_a_lane() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    worktree_agent(&repo, &home, false);

    let ws = watch(&repo, &home);

    assert!(ws.tailers.contains_key(AGENT_ID));
    assert!(ws.tailers[AGENT_ID].subagent);
    assert_eq!(ws.tailers[AGENT_ID].session.title(), "Implement issue #1 in worktree");
}

/// Deepest root wins: an edit inside a worktree nested under the main
/// checkout reads `alpha.py`, never `.claude/worktrees/…/alpha.py` relative
/// to main (ADR 0004 § the worktree lane).
#[test]
fn a_worktree_edit_resolves_against_the_worktree_root() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    worktree_agent(&repo, &home, false);

    let mut ws = watch(&repo, &home);
    let events = ws.start();

    let claimed: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "file" && e.session_id.as_deref() == Some(AGENT_ID))
        .map(|e| e.path.clone().unwrap())
        .collect();
    assert_eq!(claimed, ["alpha.py"]);
}

/// The whole point: the Watch is already open when the agent (and its
/// worktree) is spawned. One discovery pass adopts the checkout first, then
/// finds the transcript — so the lane's paths resolve against the worktree
/// from its first event (ADR 0004 § the worktree lane).
#[test]
fn a_subagent_transcript_appearing_mid_watch_gets_a_lane() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let mut ws = watch(&repo, &home);

    worktree_agent(&repo, &home, false);
    ws.expire_discovery_timer();
    let events = ws.poll();

    let appeared = format!("appeared — wt-{}", &AGENT_ID[..4]);
    assert!(events.iter().any(|e| e.kind == "worktree" && e.message.ends_with(&appeared)));
    assert!(events.iter().any(|e| e.kind == "session" && e.session_id.as_deref() == Some(AGENT_ID)));
    let files: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "file" && e.session_id.as_deref() == Some(AGENT_ID))
        .map(|e| e.path.clone().unwrap())
        .collect();
    assert_eq!(files, ["alpha.py"]);
}

/// A subagent transcript is all `isSidechain` lines. In its own lane they are
/// the session's activity; in a *parent* log the sidechain skip stands
/// (ADR 0004 § the worktree lane).
#[test]
fn sidechain_lines_drive_a_subagent_lanes_activity() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    worktree_agent(&repo, &home, true);
    // a parent-log line marked sidechain: some other agent's work, not this lane's
    let inline = "9".repeat(36);
    SessionLog::new(
        SessionOpts::new().session_id(inline.clone()).cwd(repo.p()).sidechain(true).start(an_hour_ago()),
    )
    .prompt("inline sidechain")
    .edit_with(&format!("{}/beta.py", repo.p()), EditOpts::new().mid_turn(true))
    .save(&home.projects_dir());

    let mut ws = watch(&repo, &home);
    ws.start();

    assert_eq!(ws.tailers[AGENT_ID].act_verb, Some("writing"));
    assert_eq!(ws.tailers[inline.as_str()].act_verb, None);
}

/// Subagent lanes are a Watch-only discovery: the Scan Universe (and with it
/// the Triage Inbox and `cost`) keeps reading top-level Session logs alone
/// (ADR 0004 § the worktree lane).
#[test]
fn the_inbox_scanner_still_ignores_subagent_transcripts() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    worktree_agent(&repo, &home, false);

    let sessions = claude_logs::scan_sessions(&home.projects_dir(), &mut NullCache);

    let parent = fixture_session_with(&repo.p(), FixtureOpts::new());
    assert_eq!(sessions.iter().map(|s| s.session_id.clone()).collect::<Vec<_>>(), [parent.session_id]);
}

// --- the ground truth: checkouts come and go mid-watch --------------------

/// The checkout list is re-asked on the discovery cadence: a worktree that
/// appears mid-watch joins the watched set (one `worktree` event), and dirt in
/// it is narrated by the git watcher from then on (ADR 0004 § the worktree
/// lane).
#[test]
fn a_worktree_created_mid_watch_is_adopted_and_polled() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let mut ws = watch(&repo, &home);
    assert_eq!(ws.checkouts().len(), 1);

    let wt = repo.add_worktree(repo.path.join(".claude").join("worktrees").join("agent-x"), "wt-x");
    ws.expire_discovery_timer();
    let events = ws.poll();

    let msgs: Vec<_> = events.iter().filter(|e| e.kind == "worktree").map(|e| e.message.clone()).collect();
    assert_eq!(msgs, ["agent-x appeared — wt-x"]);
    assert_eq!(ws.checkouts().len(), 2);

    wt.write("gamma.py", "x = 1\n");
    ws.expire_git_timer();
    let events = ws.poll();

    let files: Vec<_> = events.into_iter().filter(|e| e.kind == "file").collect();
    assert_eq!(files.len(), 1);
    let ev = &files[0];
    assert_eq!(
        (ev.path.as_deref(), ev.change.as_deref(), ev.session_id.as_deref()),
        (Some("gamma.py"), Some("create"), None)
    );
    assert_eq!(ev.added, "x = 1");
}

#[test]
fn a_removed_worktree_is_let_go() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let wt = repo.add_worktree(repo.path.join(".claude").join("worktrees").join("agent-x"), "wt-x");
    let mut ws = watch(&repo, &home);
    assert_eq!(ws.checkouts().len(), 2);

    repo.git(&["worktree", "remove", "--force", &wt.p()]);
    ws.expire_discovery_timer();
    let events = ws.poll();

    let msgs: Vec<_> = events.iter().filter(|e| e.kind == "worktree").map(|e| e.message.clone()).collect();
    assert_eq!(msgs, ["agent-x removed"]);
    assert_eq!(ws.checkouts().len(), 1);
    assert_eq!(ws.git.dirty_count(), 0);
}
