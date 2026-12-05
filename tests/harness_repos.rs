//! The harness testing itself — the scratch-repo half. Port of the
//! `# --- the scratch repo` cases of `tests/test_harness.py`.
//!
//! A scratch repo `gitstate` does not recognise is worse than no harness:
//! every test built on it would be green about nothing. These pin the builder
//! in `support/repos.rs` against the reader it exists to feed. The fixture
//! Session and isolation halves of that file belong to the `sessions` builder's
//! port.

#[path = "support/repos.rs"]
mod repos;

use chrono::{DateTime, Duration, Utc};
use repos::{make_repo, RepoOpts, Scratch};
use standup::gitstate;

fn yesterday() -> DateTime<Utc> {
    Utc::now() - Duration::days(1)
}

fn subjects(cs: &[standup::models::Commit]) -> Vec<String> {
    cs.iter().map(|c| c.subject.clone()).collect()
}

#[test]
fn a_scratch_repo_has_no_remote_by_default() {
    let tmp = Scratch::new();
    let repo = make_repo(tmp.path("tt"), RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");

    let entries = gitstate::discover_repos(&[repo.p()], yesterday());
    let [entry] = entries.as_slice() else { panic!("one Repo Entry, got {}", entries.len()) };

    assert_eq!(entry.name, "tt");
    assert!(!entry.has_remote);
    assert_eq!(entry.checkouts.len(), 1);
    assert_eq!(entry.checkouts[0].branch, "main");
    // committed is terminal in a Remoteless Repo (ADR 0006 § Decision)
    assert_eq!(entry.checkouts[0].unpushed, vec![]);
    assert_eq!(subjects(&entry.done), vec!["Add alpha", "Initial commit"]);
}

#[test]
fn a_repo_with_a_remote_reports_unpushed_commits() {
    let tmp = Scratch::new();
    let repo = make_repo(tmp.path("tt"), RepoOpts::remote());
    repo.write("alpha.py", "print('one')\n");
    let sha = repo.commit("Add alpha");

    let entries = gitstate::discover_repos(&[repo.p()], yesterday());
    let [entry] = entries.as_slice() else { panic!("one Repo Entry") };

    assert!(entry.has_remote);
    let shorts: Vec<&str> = entry.checkouts[0].unpushed.iter().map(|c| c.short.as_str()).collect();
    assert_eq!(shorts, vec![sha.as_str()]);
    // Done is "reached its terminal state": the pushed initial commit, and not
    // the one still sitting in the Unpushed tier
    assert_eq!(subjects(&entry.done), vec!["Initial commit"]);

    repo.push();
    let entries = gitstate::discover_repos(&[repo.p()], yesterday());
    let [entry] = entries.as_slice() else { panic!("one Repo Entry") };
    assert_eq!(entry.checkouts[0].unpushed, vec![]);
    assert_eq!(subjects(&entry.done), vec!["Add alpha", "Initial commit"]);
}

#[test]
fn pending_files_show_up_as_pending() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('dirty')\n");

    let entries = gitstate::discover_repos(&[repo.p()], yesterday());
    let [entry] = entries.as_slice() else { panic!("one Repo Entry") };

    let pending: Vec<(&str, &str)> =
        entry.checkouts[0].pending.iter().map(|f| (f.code.as_str(), f.path.as_str())).collect();
    assert_eq!(pending, vec![("??", "alpha.py")]);
    assert!(entry.needs_decision());
}

#[test]
fn a_worktree_folds_into_its_parent_repo_entry() {
    let tmp = Scratch::new();
    let repo = make_repo(tmp.path("tt"), RepoOpts::default());
    let wt = repo.add_worktree(tmp.path("tt-feature"), "feature");
    wt.write("beta.py", "print('two')\n");

    let entries = gitstate::discover_repos(&[repo.p(), wt.p()], yesterday());

    assert_eq!(entries.len(), 1); // one Repo Entry, two checkouts
    let entry = &entries[0];
    let branches: Vec<&str> = entry.checkouts.iter().map(|c| c.branch.as_str()).collect();
    assert_eq!(branches, vec!["main", "feature"]);
    assert!(entry.checkouts[0].is_main);
    let paths: Vec<&str> = entry.checkouts[1].pending.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["beta.py"]);
}

/// The sha a Session's `git commit` stdout would announce — the join key
/// between a fixture Session and a scratch repo.
#[test]
fn the_commit_helper_returns_the_short_sha_the_log_would_carry() {
    let tmp = Scratch::new();
    let repo = make_repo(tmp.path("tt"), RepoOpts::default());
    repo.write("alpha.py", "x = 1\n");
    let sha = repo.commit("Add alpha");

    assert_eq!(repo.git(&["rev-parse", "--short", "HEAD"]), sha);
    let entries = gitstate::discover_repos(&[repo.p()], yesterday());
    assert_eq!(entries[0].done[0].short, sha);
}
