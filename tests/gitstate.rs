//! `gitstate`: the Checkout interface, and what a Repo Entry says about a
//! repo. Port of `tests/test_gitstate.py`.
//!
//! Two things are pinned here. The **Checkout interface** — the named
//! questions every other module asks about one checkout ("current branch",
//! "diff of this path", "this commit's files and subject", "unpushed count")
//! — is the only place porcelain formats, record separators and flag choices
//! live; no other module issues git argv. And the **Remoteless Repo** rule
//! (ADR 0006 § Decision), which is a property of the repository and therefore
//! of every one of its checkouts at once.
//!
//! Everything runs against real scratch repos: faking git's answers here
//! would be faking the thing under test.

#[path = "support/repos.rs"]
mod repos;

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use indexmap::IndexMap;
use regex::Regex;
use repos::{RepoOpts, Scratch};
use standup::gitstate;

fn yesterday() -> DateTime<Utc> {
    Utc::now() - Duration::days(1)
}

fn map(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn subjects(cs: &[standup::models::Commit]) -> Vec<String> {
    cs.iter().map(|c| c.subject.clone()).collect()
}

// --- the Checkout interface ----------------------------------------------

/// Every other module asks a named question. A module that assembles git
/// argv of its own has to re-decide the porcelain format, the separator and
/// the failure convention — and the three of them drifting apart is how two
/// dialects of "what git said" start.
///
/// A source scan of `src/`, so it catches the mistake at the moment it
/// is written: a `Command::new("git")` anywhere but `gitstate.rs`, or a reach
/// for the private runner. The one site spells its program `git_program()`
/// — `git` as `PATH` names it, with macOS's `/usr/bin/git` stub resolved to
/// the real binary it forwards to — so that spelling counts as the literal.
#[test]
fn git_subprocesses_have_exactly_one_calling_module() {
    let argv = Regex::new(r#"Command::new\(\s*(?:"git"|git_program\(\))\s*\)"#).unwrap();
    let runner = Regex::new(r"gitstate::git\(|use\s+[^\n]*gitstate::[^\n]*\bgit\b").unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files: Vec<_> = std::fs::read_dir(&src)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .collect();
    files.sort();
    let mut offenders: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for rs in files {
        let text = std::fs::read_to_string(&rs).unwrap();
        let name = rs.file_name().unwrap().to_string_lossy().into_owned();
        if name == "gitstate.rs" {
            assert_eq!(argv.find_iter(&text).count(), 1, "gitstate runs git from one place");
            continue;
        }
        let hits: Vec<String> = argv
            .find_iter(&text)
            .chain(runner.find_iter(&text))
            .map(|m| m.as_str().to_string())
            .collect();
        if !hits.is_empty() {
            offenders.insert(name, hits);
        }
    }
    assert_eq!(offenders, BTreeMap::new());
}

#[test]
fn the_current_branch_is_a_named_question() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());

    assert_eq!(gitstate::branch(&repo.p()), "main");

    repo.git(&["checkout", "-b", "feature"]);
    assert_eq!(gitstate::branch(&repo.p()), "feature");

    repo.git(&["checkout", "--detach"]);
    assert_eq!(gitstate::branch(&repo.p()), format!("detached@{}", repo.short_head()));
}

#[test]
fn head_is_a_named_question() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());

    assert_eq!(gitstate::head_sha(&repo.p()), repo.head());
    // a directory git cannot answer for is empty, never an error: the Watch
    // polls on a timer and a transient failure must not read as a change
    assert_eq!(gitstate::head_sha(&tmp.p("nowhere")), "");
}

#[test]
fn status_answers_with_each_pending_path_and_its_code() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");
    repo.write("alpha.py", "print('two')\n");
    repo.write("pkg/beta.py", "print('three')\n");
    repo.git(&["add", "alpha.py"]);

    assert_eq!(gitstate::status(&repo.p(), false), map(&[("alpha.py", "M "), ("pkg/", "??")]));
    // -uall lists files inside an untracked directory individually, which is
    // what the Watch needs to narrate one of them changing
    assert_eq!(
        gitstate::status(&repo.p(), true),
        map(&[("alpha.py", "M "), ("pkg/beta.py", "??")])
    );
}

/// A `Write` names a path the file already exists at by the time the log is
/// read, so only git can say whether the tool created it.
#[test]
fn an_untracked_path_is_distinguishable_from_a_modified_one() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");
    repo.write("alpha.py", "print('two')\n");
    repo.write("beta.py", "print('three')\n");

    assert!(gitstate::is_untracked(&repo.p(), "beta.py"));
    assert!(!gitstate::is_untracked(&repo.p(), "alpha.py"));
}

#[test]
fn a_file_can_be_read_as_head_left_it() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");
    repo.write("alpha.py", "print('two')\n");

    assert_eq!(gitstate::file_at_head(&repo.p(), "alpha.py").as_deref(), Some("print('one')\n"));
    assert_eq!(gitstate::file_at_head(&repo.p(), "beta.py"), None);
}

/// `diff HEAD`, so staged and unstaged change both appear — staging your
/// work must not blank the Attributed Diff.
#[test]
fn a_paths_diff_is_taken_against_head() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");
    repo.write("alpha.py", "print('one')\nprint('two')\n");
    repo.git(&["add", "alpha.py"]);

    let out = gitstate::path_diff(&repo.p(), "alpha.py", 0).expect("a diff");

    let changed: Vec<&str> = out
        .lines()
        .filter(|ln| {
            (ln.starts_with('+') || ln.starts_with('-'))
                && !(ln.starts_with("+++") || ln.starts_with("---"))
        })
        .collect();
    assert_eq!(changed, vec!["+print('two')"]);
    assert_eq!(gitstate::path_diff(&repo.p(), "nope.py", 0).as_deref(), Some(""));
}

/// One format, one parser: a commit read on its own carries the same fields
/// as one read out of a log range.
#[test]
fn a_commit_is_read_through_one_record_separated_format() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    let short = repo.commit("Add alpha");

    let c = gitstate::commit_meta(&repo.p(), &short).expect("the commit");

    assert_eq!(
        (c.sha.as_str(), c.short.as_str(), c.subject.as_str()),
        (repo.head().as_str(), short.as_str(), "Add alpha")
    );
    assert_eq!(
        (c.author_email.as_str(), c.author_name.as_str()),
        ("tests@standup.invalid", "Standup Tests")
    );
    // `c.when.tzinfo is not None` holds by type: `DateTime<Utc>` is always
    // aware. What can still go wrong is the instant, so pin it against git.
    let ct: i64 = repo.git(&["show", "-s", "--format=%ct", &short]).parse().unwrap();
    assert_eq!(c.when.timestamp(), ct);
    assert_eq!(gitstate::commit_meta(&repo.p(), "deadbee"), None);
}

#[test]
fn commits_between_two_heads_are_newest_first() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    let base = repo.head();
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");
    repo.write("beta.py", "print('two')\n");
    repo.commit("Add beta");

    let commits = gitstate::commits_between(&repo.p(), &base, &repo.head());

    assert_eq!(subjects(&commits), vec!["Add beta", "Add alpha"]);
    assert_eq!(gitstate::commits_between(&repo.p(), &repo.head(), &repo.head()), vec![]);
}

#[test]
fn a_commits_files_are_a_named_question() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    repo.write("beta.py", "print('two')\n");
    let short = repo.commit("Add two files");

    assert_eq!(gitstate::commit_files(&repo.p(), &short), vec!["alpha.py", "beta.py"]);

    let out = gitstate::commit_diff(&repo.p(), &short, 0);
    assert!(out.is_some_and(|o| o.contains("+print('one')")));
}

/// The `@abc1234` the drill-down prints, back to a full sha. A branch name
/// is not a commit hash and must not resolve here (ADR 0005 § two grammars).
#[test]
fn a_hash_prefix_resolves_to_its_commit_or_to_nothing() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    let short = repo.commit("Add alpha");

    assert_eq!(gitstate::resolve_commit_sha(&repo.p(), &short), Some(repo.head()));
    assert_eq!(gitstate::resolve_commit_sha(&repo.p(), "deadbee"), None);
}

#[test]
fn the_unpushed_count_falls_when_the_work_is_pushed() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::remote());
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");

    assert_eq!(gitstate::unpushed_count(&repo.p()), 1);

    repo.push();
    assert_eq!(gitstate::unpushed_count(&repo.p()), 0);
}

/// `None` is git declining to answer, which is not the same as "no
/// worktrees" — the Watch must not read a transient failure as removals
/// (ADR 0004 § the worktree lane).
#[test]
fn worktrees_are_listed_main_first_and_a_failure_says_so() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    let wt = repo.add_worktree(tmp.path("tt-feature"), "feature");

    assert_eq!(gitstate::worktrees(&repo.p()), Some(vec![repo.p(), wt.p()]));
    assert_eq!(gitstate::worktrees(&tmp.p("nowhere")), None);
}

// --- the Remoteless Repo rule (ADR 0006 § Decision) -----------------------

/// With nowhere to push, committing is the last action available, so
/// committed work is Done rather than Needs-Decision.
#[test]
fn a_remoteless_repo_has_no_unpushed_tier() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");

    let entries = gitstate::discover_repos(&[repo.p()], yesterday());
    let [entry] = entries.as_slice() else { panic!("one Repo Entry, got {}", entries.len()) };

    assert!(!entry.has_remote);
    assert_eq!(entry.checkouts[0].unpushed, vec![]);
    assert_eq!(subjects(&entry.done), vec!["Add alpha", "Initial commit"]);
}

/// A branch with no upstream in a repo that *does* have a remote is
/// genuinely pending a push: it keeps the Unpushed tier, and its commits stay
/// out of Done. Worktrees share one `git-common-dir`, so the classification
/// cannot split across a Repo Entry.
#[test]
fn the_rule_is_repo_level_not_branch_level() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::remote());
    let wt = repo.add_worktree(tmp.path("tt-feature"), "feature");
    wt.write("beta.py", "print('two')\n");
    let subject = "Work with no upstream";
    wt.commit(subject);

    let entries = gitstate::discover_repos(&[repo.p(), wt.p()], yesterday());
    let [entry] = entries.as_slice() else { panic!("one Repo Entry, got {}", entries.len()) };

    assert!(entry.has_remote);
    let [main, feature] = entry.checkouts.as_slice() else { panic!("two checkouts") };
    assert_eq!((main.branch.as_str(), feature.branch.as_str()), ("main", "feature"));
    assert_eq!(main.unpushed, vec![]);
    assert_eq!(subjects(&feature.unpushed), vec![subject]);
    assert!(!subjects(&entry.done).contains(&subject.to_string()));
}

/// The remote question is asked once at the repo, so a worktree cannot
/// disagree with its main checkout — and `--branches` is what makes the
/// worktree's commits reachable as Done.
#[test]
fn every_checkout_of_a_remoteless_repo_agrees() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    let wt = repo.add_worktree(tmp.path("tt-feature"), "feature");
    wt.write("beta.py", "print('two')\n");
    wt.commit("Work in a worktree");

    let entries = gitstate::discover_repos(&[repo.p(), wt.p()], yesterday());
    let [entry] = entries.as_slice() else { panic!("one Repo Entry, got {}", entries.len()) };

    assert!(!entry.has_remote);
    let unpushed: Vec<_> = entry.checkouts.iter().map(|co| co.unpushed.clone()).collect();
    assert_eq!(unpushed, vec![vec![], vec![]]);
    assert_eq!(subjects(&entry.done), vec!["Work in a worktree", "Initial commit"]);
}

/// Not adding a remote is a decision; adding one is too. A push is now
/// possible and pending, so the same commit moves back to Needs-Decision.
#[test]
fn adding_a_remote_flips_committed_work_back_to_unpushed() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    let subject = "Add alpha";
    repo.commit(subject);

    let bare = tmp.p("origin.git");
    repo.git(&["init", "--bare", "-b", "main", &bare]);
    repo.git(&["remote", "add", "origin", &bare]);

    let entries = gitstate::discover_repos(&[repo.p()], yesterday());
    let [entry] = entries.as_slice() else { panic!("one Repo Entry, got {}", entries.len()) };

    assert!(entry.has_remote);
    assert_eq!(subjects(&entry.checkouts[0].unpushed), vec![subject, "Initial commit"]);
    assert_eq!(entry.done, vec![]);
}

// --- edge cases checked against the Python build --------------------------

/// A rename is one entry keyed on the new path; git's quotes are stripped,
/// its escapes kept — what Python's `.strip('"')` does.
#[test]
fn a_rename_and_a_quoted_path_read_as_python_reads_them() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("old.py", "x = 1\n");
    repo.commit("Add old");
    repo.git(&["mv", "old.py", "new.py"]);
    repo.write("café.txt", "x\n");

    assert_eq!(
        gitstate::status(&repo.p(), false),
        map(&[("new.py", "R "), ("caf\\303\\251.txt", "??")])
    );
}

/// A Remoteless Repo's raw count is its whole history (ADR 0006 § Consequences).
#[test]
fn a_remoteless_unpushed_count_is_the_whole_history() {
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "x\n");
    repo.commit("Add alpha");
    assert_eq!(gitstate::unpushed_count(&repo.p()), 2);
    assert_eq!(gitstate::unpushed_count(&tmp.p("nowhere")), 0);
}

/// `checkout_paths` never answers empty, and a fixed date gives a fixed sha.
#[test]
fn checkout_paths_fall_back_and_a_fixed_date_pins_the_commit() {
    let tmp = Scratch::new();
    assert_eq!(gitstate::checkout_paths(&tmp.p("nowhere")), vec![tmp.p("nowhere")]);
    assert_eq!(gitstate::branch(&tmp.p("nowhere")), "?");

    let date = Some("2026-12-01T10:00:00+01:00".to_string());
    let a = tmp.repo("a", RepoOpts { date: date.clone(), ..Default::default() });
    let b = tmp.repo("b", RepoOpts { date, ..Default::default() });
    assert_eq!(a.head(), b.head());
    let c = gitstate::commit_meta(&a.p(), &a.head()).unwrap();
    assert_eq!(c.when.to_rfc3339(), "2026-12-01T09:00:00+00:00");
}

/// Repos fold on `git-common-dir` in first-seen order. A *subdirectory* cwd
/// does not fold into its repo: git prints `--git-common-dir` relative to the
/// cwd (`../.git`) and Python joins it onto the toplevel, so the key lands
/// beside the repo. A Python bug, pinned as shipped (ADR 0008 § accepted
/// costs) — checked against the Python build's `gitstate.resolve_checkout`.
#[test]
fn cwds_fold_on_the_common_dir_in_first_seen_order() {
    let tmp = Scratch::new();
    let one = tmp.repo("one", RepoOpts::default());
    let two = tmp.repo("two", RepoOpts::default());
    two.write("sub/x.py", "x\n");
    let sub = two.path.join("sub").to_string_lossy().into_owned();

    assert_eq!(
        gitstate::resolve_checkout(&sub),
        Some((two.p(), tmp.root.join(".git").to_string_lossy().into_owned()))
    );
    assert_eq!(
        gitstate::resolve_checkout(&two.p()),
        Some((two.p(), two.path.join(".git").to_string_lossy().into_owned()))
    );
    assert_eq!(gitstate::resolve_checkout(&tmp.p("nowhere")), None);

    let entries = gitstate::discover_repos(
        &[two.p(), one.p(), sub, two.p(), tmp.p("nowhere")],
        yesterday(),
    );
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["two", "one", "two"]);
}

// --- locating, then asking -----------------------------------------------------

/// `discover_repos` is `locate_repos` then `entries_of` over all of them, so a
/// view that picks one repo between the two reads the same entry the whole
/// scan would hold for it.
#[test]
fn locating_then_asking_one_repo_matches_discovering_all() {
    let tmp = Scratch::new();
    let one = tmp.repo("one", RepoOpts::default());
    let two = tmp.repo("two", RepoOpts::default());
    let wt = two.add_worktree(tmp.path("two-wt"), "feature");
    one.write("a.txt", "a\n");
    wt.write("b.txt", "b\n");
    let cwds = [one.p(), two.p(), wt.p()];

    let all = gitstate::discover_repos(&cwds, yesterday());
    let located = gitstate::locate_repos(&cwds);
    assert_eq!(located.len(), 2);
    assert_eq!(located.iter().map(|l| l.name()).collect::<Vec<_>>(), ["one", "two"]);
    for (i, at) in located.iter().enumerate() {
        assert_eq!(at.main_path(), all[i].main_path);
        let alone = gitstate::entries_of(&[at], yesterday());
        assert_eq!(alone, vec![all[i].clone()]);
    }
}

/// The two repo questions travel in one `rev-parse`; a path that holds a
/// newline cannot be split back into two lines, so it is asked the old way —
/// and answers the same.
#[test]
fn a_checkout_whose_path_has_a_newline_still_resolves() {
    let tmp = Scratch::new();
    let repo = tmp.repo("odd\nname", RepoOpts::default());
    let (top, key) = gitstate::resolve_checkout(&repo.p()).expect("a repo");
    assert!(top.ends_with("odd\nname"), "{top:?}");
    assert!(key.ends_with("odd\nname/.git"), "{key:?}");
}

/// Not a repo is `None` whichever way it is asked.
#[test]
fn a_directory_outside_git_does_not_resolve() {
    let tmp = Scratch::new();
    let plain = tmp.path("plain");
    std::fs::create_dir(&plain).unwrap();
    assert_eq!(gitstate::resolve_checkout(&plain.to_string_lossy()), None);
}
