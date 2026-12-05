//! The Watch's ground truth: what git tells it, and the events that come out
//! (ADR 0004 § the event source). Port of `tests/test_watch_git.py`.
//!
//! The claim stream is one half of the Watch; this is the other. Every
//! question in here is asked of a real scratch repo through `gitstate`'s
//! Checkout interface — dirty paths, the branch, HEAD, a commit's files, the
//! unpushed count — so a change in how the question is *phrased* to git has to
//! leave these events alone.

#[path = "support/home.rs"]
mod home;
#[path = "support/repos.rs"]
mod repos;

use std::collections::HashSet;

use home::FakeHome;
use repos::{RepoOpts, Scratch, ScratchRepo};
use standup::brief;
use standup::universe::open_universe_at;
use standup::watchstream::{FeedEvent, GitWatcher, WatchOpts, WatchStream, PUSH_POLL_EVERY};

/// A WatchStream over the Scan Universe, which the Watch reads once at launch
/// and does not hold open (the Derived Cache is closed before the feed runs).
fn watch(repo: &ScratchRepo, home: &FakeHome) -> WatchStream {
    let u = open_universe_at(Some(&home.projects_dir()), Some(&home.codex_dir()), &home.cache_path()).unwrap();
    let opts = WatchOpts::new().briefs(brief::STORE.rooted_at(home.standup_root()));
    WatchStream::discover(&u, &repo.p(), opts).unwrap()
}

/// One ground-truth pass, with no tailed Session narrating anything.
fn git_poll(ws: &mut WatchStream) -> Vec<FeedEvent> {
    ws.git.poll(&HashSet::new(), &|_| None)
}

fn of_kind(events: Vec<FeedEvent>, kind: &str) -> Vec<FeedEvent> {
    events.into_iter().filter(|e| e.kind == kind).collect()
}

fn s(x: &str) -> String {
    x.to_string()
}

#[test]
fn a_dirty_file_is_narrated_as_its_own_delta() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let mut ws = watch(&repo, &home);

    repo.write("alpha.py", "print('one')\n");
    let evs = of_kind(git_poll(&mut ws), "file");
    assert_eq!(evs.len(), 1);
    let ev = &evs[0];
    assert_eq!(
        (ev.path.clone(), ev.change.clone(), ev.added.clone(), ev.removed.clone()),
        (Some(s("alpha.py")), Some(s("create")), s("print('one')"), s(""))
    );

    repo.write("alpha.py", "print('one')\nprint('two')\n");
    let evs = of_kind(git_poll(&mut ws), "file");
    assert_eq!(evs.len(), 1);
    let ev = &evs[0];
    // the whole delta since the reference snapshot, not since the last poll —
    // and still a creation, because the reference is an empty untracked file
    assert_eq!(
        (ev.change.clone(), ev.added.clone(), ev.removed.clone()),
        (Some(s("create")), s("print('one')\nprint('two')"), s(""))
    );
}

/// Adoption seeds silently — only what happens after the Watch opens counts.
#[test]
fn dirt_that_predates_the_watch_is_old_news() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");

    let mut ws = watch(&repo, &home);

    assert_eq!(ws.git.dirty_count(), 1);
    assert!(of_kind(git_poll(&mut ws), "file").is_empty());
}

/// Committed change reads exactly like uncommitted change: the same
/// added/removed blocks, under a commit header carrying the subject and the
/// short sha the drill-down prints.
#[test]
fn a_commit_is_an_event_carrying_its_own_files() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");
    let mut ws = watch(&repo, &home);

    repo.write("alpha.py", "print('one')\nprint('two')\n");
    repo.write("beta.py", "print('three')\n");
    git_poll(&mut ws); // the dirty pass, before the commit
    let short = repo.commit("Teach alpha to count");

    let evs = of_kind(git_poll(&mut ws), "commit");
    assert_eq!(evs.len(), 1);
    let ev = &evs[0];
    assert_eq!(
        (ev.sha.clone(), ev.message.clone(), ev.session_id.clone()),
        (Some(short), s("Teach alpha to count"), None)
    );
    let files: Vec<_> =
        ev.files.iter().map(|f| (f.path.clone(), f.change.clone(), f.added.clone(), f.removed.clone())).collect();
    assert_eq!(
        files,
        [
            (s("alpha.py"), s("modify"), s("print('two')"), s("")),
            (s("beta.py"), s("create"), s("print('three')"), s("")),
        ]
    );
}

#[test]
fn a_commit_is_attributed_to_the_session_that_claimed_its_sha() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let mut ws = watch(&repo, &home);
    repo.write("alpha.py", "print('one')\n");
    let short = repo.commit("Add alpha");

    let attribute = |sha: &str| sha.starts_with(short.as_str()).then(|| s("sid-1"));
    let evs = of_kind(ws.git.poll(&HashSet::new(), &attribute), "commit");

    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].session_id.as_deref(), Some("sid-1"));
}

#[test]
fn a_branch_switch_is_an_event() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    let mut ws = watch(&repo, &home);

    repo.git(&["checkout", "-b", "feature"]);

    let msgs: Vec<String> = of_kind(git_poll(&mut ws), "branch").into_iter().map(|e| e.message).collect();
    assert_eq!(msgs, ["main → feature"]);
    assert_eq!(ws.git.main_branch(), "feature");
}

/// The push check runs on its own slower cadence, and names the branch rather
/// than a remote: the count comes from `--not --remotes`, which does not say
/// which remote took the commits.
#[test]
fn a_push_is_counted_off_the_unpushed_count() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::remote());
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");
    let mut ws = watch(&repo, &home);
    assert_eq!(ws.git.unpushed[&repo.p()], 1);

    repo.push();
    let mut events = Vec::new();
    for _ in 0..PUSH_POLL_EVERY {
        events = git_poll(&mut ws);
    }

    let evs = of_kind(events, "push");
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].message, "main  1 commit");
    assert_eq!(ws.git.unpushed[&repo.p()], 0);
}

/// `standup watch` is deliberately unchanged by ADR 0006 § Consequences: the
/// count is internal, and with no remote `--not --remotes` excludes nothing
/// and so never falls. Add a remote and push mid-watch and the event still
/// fires, correctly — which is why the Watch was not special-cased.
#[test]
fn a_remoteless_repo_never_reports_a_push() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");
    let mut ws = watch(&repo, &home);

    for _ in 0..PUSH_POLL_EVERY * 2 {
        assert!(of_kind(git_poll(&mut ws), "push").is_empty());
    }
}

// --- edge cases checked against Python --------------------------------------

/// The cumulative delta is read off the matcher's opcodes; a file reverted to
/// its reference snapshot emits nothing, and a binary file degrades to a
/// one-line Unattributed Change (ADR 0004 § the Change Run).
#[test]
fn a_revert_is_silent_and_a_binary_file_is_unattributed() {
    let (tmp, home) = (Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "a\nb\n");
    repo.commit("Add alpha");
    let mut ws = watch(&repo, &home);

    repo.write("alpha.py", "a\nB\n");
    assert_eq!(of_kind(git_poll(&mut ws), "file").len(), 1);
    std::fs::write(repo.path.join("alpha.py"), "a\nb\nc\n").unwrap();
    std::fs::write(repo.path.join("alpha.py"), "a\nb\n").unwrap();
    // same bytes as HEAD: git no longer calls it dirty, so it went clean
    assert!(git_poll(&mut ws).is_empty());

    std::fs::write(repo.path.join("blob.bin"), b"\x00\x01\x02").unwrap();
    let evs = of_kind(git_poll(&mut ws), "unattributed");
    assert_eq!(evs.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(), ["blob.bin"]);
}

/// `_line_diff` keeps the lines a formatted diff would have taken for headers.
#[test]
fn the_line_diff_keeps_lines_that_look_like_diff_headers() {
    assert_eq!(
        GitWatcher::line_diff("a\n--- x\nb\n", "a\n+++ y\nb\n"),
        (s("+++ y"), s("--- x"))
    );
    assert_eq!(GitWatcher::line_diff("", ""), (s(""), s("")));
}
