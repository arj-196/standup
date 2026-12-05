//! The Scan Universe module: identity, the scan pipeline, and handle
//! resolution (ADR 0001 § one module owns the scan) — the Rust port of
//! `tests/test_universe.py`, all 15 cases. (The handles-only half of the
//! resolution cases is pinned again, without a Universe, in `handles.rs`.)
//!
//! The seams are the ones the views are allowed to know about — `owner_of`,
//! `open_universe`, and the `Universe` methods — never the git calls or the
//! cache rows underneath them.
//!
//! Differences from Python, on purpose: no `$HOME` is moved, so every
//! Universe is opened with both roots and the cache path passed explicitly
//! (`open_universe_at`); and `chdir` is process-wide under the threaded test
//! runner, so "standing in" a directory is `newest_session_in_at`'s argument.

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::rc::Rc;

use chrono::{DateTime, Duration, Utc};
use home::FakeHome;
use repos::{RepoOpts, Scratch};
use sessions::{an_hour_ago, fixture_session_with, FixtureOpts, SessionLog};
use standup::cache::{self, Stamp};
use standup::clock;
use standup::fragments::realpath;
use standup::universe::{self, open_universe_at, owner_of, LookupError, Universe, UniverseError};

fn yesterday() -> DateTime<Utc> {
    clock::now() - Duration::days(1)
}

/// conftest's `session_log(cwd=…)`: the canonical fixture Session, started
/// an hour ago as Python's real-clock default is.
fn session_log(cwd: &str) -> SessionLog {
    fixture_session_with(cwd, FixtureOpts::new().start(an_hour_ago()))
}

fn session_log_id(cwd: &str, session_id: &str) -> SessionLog {
    fixture_session_with(cwd, FixtureOpts::new().session_id(session_id).start(an_hour_ago()))
}

/// `universe.open_universe(projects_dir)` under the fake home.
fn open(home: &FakeHome) -> Universe {
    open_universe_at(Some(&home.projects_dir()), Some(&home.codex_dir()), &home.cache_path())
        .unwrap_or_else(|e| panic!("{e}"))
}

fn real(p: &Path) -> String {
    realpath(&p.to_string_lossy())
}

// --- Repo Entry identity (CONTEXT.md -> Repo Entry) -------------------------

/// Identity is git-common-dir, so a worktree rolls up under its main checkout
/// — and answers with the main checkout's path, never its own.
#[test]
fn a_worktree_and_its_main_checkout_are_one_repo_entry() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    let wt = repo.add_worktree(tmp.path("wt"), "feature");

    let here = owner_of(Some(&repo.p())).unwrap();
    let inside = owner_of(Some(&wt.p())).unwrap();

    assert_eq!(inside.key, here.key);
    assert_eq!(realpath(&inside.path), real(&repo.path));
    assert_eq!(inside.name(), "tt");
}

#[test]
fn two_clones_are_two_repo_entries() {
    let tmp = Scratch::new();
    let one = tmp.repo("one", RepoOpts::default());
    let two = tmp.repo("two", RepoOpts::default());
    assert_ne!(owner_of(Some(&one.p())).unwrap().key, owner_of(Some(&two.p())).unwrap().key);
}

/// A cwd with no repo is still a `cost` grouping key — it just isn't a Repo
/// Entry, and says so rather than being silently dropped.
#[test]
fn a_directory_outside_git_owns_itself() {
    let tmp = Scratch::new();
    let plain = tmp.path("notarepo");
    fs::create_dir(&plain).unwrap();

    let owner = owner_of(Some(&plain.to_string_lossy())).unwrap();

    assert!(!owner.is_repo);
    assert_eq!(owner.key, real(&plain));
    assert_eq!(owner.name(), "notarepo");
}

#[test]
fn a_vanished_directory_still_answers() {
    let tmp = tempfile::tempdir().unwrap();
    let gone = tmp.path().join("gone");
    let owner = owner_of(Some(&gone.to_string_lossy())).unwrap();
    assert!(!owner.is_repo);
    assert_eq!(owner.key, real(&gone));
}

#[test]
fn no_cwd_has_no_owner() {
    assert_eq!(owner_of(None), None);
    assert_eq!(owner_of(Some("")), None);
}

// --- the scan pipeline ------------------------------------------------------

/// open cache -> scan sessions -> discover repos -> attribute, behind one
/// method: a view asks for Repo Entries and gets them attributed.
#[test]
fn the_pipeline_discovers_and_attributes_in_one_call() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    session_log(&repo.p()).save(&home.projects_dir());

    let entries = open(&home).entries(yesterday());

    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.name, "tt");
    let pending = &entry.checkouts[0].pending;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].path, "alpha.py");
    let tiers: Vec<&str> = pending[0].attributions.iter().map(|a| a.tier.as_str()).collect();
    assert_eq!(tiers, ["likely"]);
}

/// Two views' worth of questions, one scan: `entries` and `sessions` are the
/// same pipeline, not two of them. (Python's `is` → pointer identity.)
#[test]
fn the_pipeline_is_walked_once_per_command() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    session_log(&repo.p()).save(&home.projects_dir());

    let since = yesterday();
    let u = open(&home);
    let first = u.entries(since);
    assert!(Rc::ptr_eq(&u.entries(since), &first));
    assert!(std::ptr::eq(u.sessions(), u.sessions()));
}

#[test]
fn missing_logs_are_one_named_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let err = open_universe_at(
        Some(&tmp.path().join("nowhere")),
        Some(&tmp.path().join("nor-here")),
        &tmp.path().join("cache.db"),
    )
    .err()
    .expect("no roots at all must fail");
    assert!(err.0.contains("no Claude Code logs found"), "{err}");
    // the whole text, as Python prints it
    assert_eq!(
        err.0,
        format!(
            "standup: no Claude Code logs found at {}, and no Codex logs at {}",
            tmp.path().join("nowhere").display(),
            tmp.path().join("nor-here").display()
        )
    );
}

/// The Derived Cache is a pure accelerator, so a view that blew up must still
/// leave it warm — a flush skipped on the error path costs the next run a full
/// reparse and nothing says so (ADR 0001 § the Derived Cache). The view
/// "raises" by panicking; `Drop` flushes during the unwind.
#[test]
fn the_cache_is_flushed_even_when_the_view_raises() {
    let home = FakeHome::new();
    let log = session_log("/tmp/tt").save(&home.projects_dir());

    let blew_up = catch_unwind(AssertUnwindSafe(|| {
        let u = open(&home);
        u.sessions();
        panic!("the view blew up");
    }));
    assert!(blew_up.is_err());

    let mut warm = cache::open_cache_at(&home.cache_path());
    let stem = log.file_stem().unwrap().to_string_lossy().into_owned();
    let row = warm.as_mut().derive_value(&cache::SESSIONS, &stem, Stamp::of(&log).as_ref(), || {
        panic!("the sweep's row was never written")
    });
    assert!(!row.is_null());
}

// --- resolution, without a git checkout where the domain allows it ----------

/// `handles` knows no git: resolution is name matching over Targets, so a
/// project whose directory does not exist is still addressable.
#[test]
fn a_project_handle_resolves_without_touching_git() {
    let home = FakeHome::new();
    session_log_id("/tmp/ProjectManagement", "11111111-0000-4000-8000-000000000001")
        .save(&home.projects_dir());
    session_log_id("/tmp/standup", "22222222-0000-4000-8000-000000000002").save(&home.projects_dir());

    let u = open(&home);
    assert_eq!(u.resolve_repo("pm", None, "standup").unwrap().name, "ProjectManagement");
    assert_eq!(u.resolve_repo("st", None, "standup").unwrap().name, "standup");
    assert!(u.resolve_repo("nope", None, "standup").is_err());
}

/// A Session that ran outside git is still a name you can resolve — `cost`
/// and `session --in` answer for it — but not one the Watch can accept: its
/// ground truth is git, so it could never narrate a single event there.
#[test]
fn a_non_repo_directory_is_addressable_but_not_watchable() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    let plain = tmp.path("notarepo");
    fs::create_dir(&plain).unwrap();
    session_log_id(&repo.p(), "11111111-0000-4000-8000-000000000001").save(&home.projects_dir());
    session_log_id(&plain.to_string_lossy(), "22222222-0000-4000-8000-000000000002")
        .save(&home.projects_dir());

    let u = open(&home);
    let mut all: Vec<String> = u.targets(false).into_iter().map(|t| t.name).collect();
    all.sort();
    assert_eq!(all, ["notarepo", "tt"]);
    let watchable: Vec<String> = u.targets(true).into_iter().map(|t| t.name).collect();
    assert_eq!(watchable, ["tt"]);
}

#[test]
fn a_session_handle_resolves_without_touching_git() {
    let home = FakeHome::new();
    session_log_id("/tmp/tt", "3b0a693b-0000-4000-8000-000000000001").save(&home.projects_dir());

    let u = open(&home);
    let path = u.resolve_session("3b0a").unwrap();
    assert!(path.file_stem().unwrap().to_string_lossy().starts_with("3b0a693b"));
}

#[test]
fn a_path_resolves_to_the_repo_entry_that_owns_it() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    let wt = repo.add_worktree(tmp.path("wt"), "feature");
    session_log(&repo.p()).save(&home.projects_dir());

    let u = open(&home);
    assert_eq!(u.resolve_repo(&wt.p(), None, "standup").unwrap().name, "tt");
}

/// A worktree's Session is the Repo Entry's Session — worktrees roll up
/// (CONTEXT.md -> Repo Entry).
#[test]
fn the_newest_session_of_a_repo_entry_includes_its_worktrees() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    let wt = repo.add_worktree(tmp.path("wt"), "feature");
    let five_hours_ago = clock::now() - Duration::hours(5);
    let older = fixture_session_with(
        &repo.p(),
        FixtureOpts::new().session_id("11111111-0000-4000-8000-000000000001").start(five_hours_ago),
    )
    .prompt("older")
    .save(&home.projects_dir());
    // Python relies on the second save landing a later mtime; pin it so the
    // order cannot tie on a coarse filesystem clock
    let then = std::time::SystemTime::from(five_hours_ago);
    fs::File::options().write(true).open(&older).unwrap().set_modified(then).unwrap();
    session_log_id(&wt.p(), "22222222-0000-4000-8000-000000000002").save(&home.projects_dir());

    let u = open(&home);
    let (session, where_) = u.newest_session_in(Some("tt"), "standup session").unwrap();

    assert!(session.session_id.starts_with("22222222"));
    assert_eq!(where_, "tt");
}

/// No fallback to "newest session anywhere": a transcript from an unrelated
/// repo is exactly the silent misdirection every view is built to avoid.
#[test]
fn standing_outside_the_scan_universe_is_an_error() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let plain = tmp.path("notarepo");
    fs::create_dir(&plain).unwrap();

    let u = open(&home);
    let err = u.newest_session_in_at(None, "standup session", &plain.to_string_lossy()).unwrap_err();
    assert!(matches!(err, LookupError::Universe(_)));
    assert!(err.to_string().contains("not inside a git repo"), "{err}");
}

// --- extra: error text and edges verified against Python --------------------

/// `standup session --in tt <handle>` for a handle that ran elsewhere: the
/// text Python prints, byte for byte (shape read off `universe.py`).
#[test]
fn a_handle_from_another_repo_names_where_it_ran() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    session_log_id(&repo.p(), "11111111-0000-4000-8000-000000000001").save(&home.projects_dir());
    let stray = session_log_id("/nonexistent/elsewhere", "22222222-0000-4000-8000-000000000002")
        .save(&home.projects_dir());

    let u = open(&home);
    let err = u.check_session_in(&stray, "tt", "standup session").unwrap_err();
    assert_eq!(
        err.to_string(),
        "standup session: 22222222 is not a session of tt — it ran in /nonexistent/elsewhere\n  \
         a Session Handle already names its repo: `standup session 22222222` reads it"
    );
    let own = u.resolve_session("1111").unwrap();
    assert_eq!(u.check_session_in(&own, "tt", "standup session"), Ok(()));
}

#[test]
fn a_path_argument_that_is_no_directory_or_no_repo_says_which() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let plain = tmp.path("notarepo");
    fs::create_dir(&plain).unwrap();
    session_log("/tmp/tt").save(&home.projects_dir());
    let u = open(&home);

    let missing = format!("{}/nope", tmp.root.display());
    assert_eq!(
        u.resolve_repo(&missing, None, "standup").unwrap_err().0,
        format!("standup: no such directory: {missing}")
    );
    let p = plain.to_string_lossy().into_owned();
    assert_eq!(
        u.resolve_repo(&p, None, "standup cost").unwrap_err().0,
        format!("standup cost: '{p}' is not inside a git repo")
    );
}

#[test]
fn a_repo_with_no_sessions_has_no_newest_one() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    let u = open(&home);
    let err = u.newest_session_in_at(None, "standup session", &repo.p()).unwrap_err();
    assert!(err.to_string().starts_with("standup session: no sessions recorded for "), "{err}");
}

#[test]
fn the_universe_error_is_a_plain_message() {
    let e = UniverseError("standup: x".into());
    assert_eq!(e.to_string(), "standup: x");
    assert_eq!(universe::DEFAULT_PROJECTS_DIR, "~/.claude/projects");
}

// --- the scoped entry -------------------------------------------------------

/// `scoped_entry` is `entries` for one repo without asking git about the
/// others: the same Targets, and for the chosen one the very entry (pending
/// files, unpushed commits, attributions) the whole pipeline holds.
#[test]
fn a_scoped_entry_is_what_the_whole_pipeline_holds_for_that_repo() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let one = tmp.repo("one", RepoOpts::default());
    let two = tmp.repo("two", RepoOpts::default());
    let wt = two.add_worktree(tmp.path("two-wt"), "feature");
    one.write("alpha.py", "print('one')\n");
    two.write("beta.py", "print('two')\n");
    wt.write("gamma.py", "print('three')\n");
    session_log(&one.p()).save(&home.projects_dir());
    session_log_id(&two.p(), "2a2a2a2a-0000-4000-8000-000000000002").save(&home.projects_dir());
    session_log_id(&wt.p(), "3b3b3b3b-0000-4000-8000-000000000003").save(&home.projects_dir());

    let since = yesterday();
    let whole = open(&home).entries(since);
    let all_targets: Vec<_> = whole
        .iter()
        .map(|e| standup::handles::Target::new(e.name.clone(), e.main_path.clone()))
        .collect();
    assert_eq!(whole.len(), 2);

    for want in &all_targets {
        let u = open(&home);
        let (targets, hit, entry) = u
            .scoped_entry(since, |ts| -> Result<_, String> {
                ts.iter().find(|t| *t == want).cloned().ok_or_else(|| "no such target".to_string())
            })
            .unwrap();
        assert_eq!(targets, all_targets);
        assert_eq!(&hit, want);
        let expected = whole.iter().find(|e| e.main_path == want.path).unwrap();
        assert_eq!(&entry, expected);
    }
}

/// What `pick` says goes back untouched, and nothing was read for it.
#[test]
fn a_scoped_entry_passes_the_pickers_error_through() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    session_log(&repo.p()).save(&home.projects_dir());

    let got = open(&home).scoped_entry(yesterday(), |_| Err::<standup::handles::Target, _>("nope".to_string()));
    assert_eq!(got.err(), Some("nope".to_string()));
}
