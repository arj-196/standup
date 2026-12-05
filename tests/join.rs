//! `join`: the attribution join — git changes -> Sessions, with honest tiers.
//! Port of the `join`-level cases of `tests/test_inbox_cache.py`, plus direct
//! unit tests of the join rules.
//!
//! Every expected value below was produced by running the Python `join` on the
//! same fixture (symbolic form: tier, Session id, minutes from `T0`), not
//! derived from the Rust. Commits that need a file list run against real
//! scratch repos (`git` is the one external binary the suite uses).

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use chrono::{DateTime, Duration, TimeZone, Utc};
use home::FakeHome;
use repos::{make_repo, RepoOpts, Scratch};
use sessions::{an_hour_ago, fixture_session_with, FixtureOpts};
use standup::cache::{self, DerivedCache, NullCache, COMMIT_FILES};
use standup::gitstate;
use standup::join::{attribute, rollups};
use standup::logs::{scan_sessions, Roots};
use standup::models::{Attribution, Checkout, Commit, PendingFile, RepoEntry, Session};

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 4, 12, 0, 0).unwrap()
}

fn mins(n: i64) -> DateTime<Utc> {
    t0() + Duration::minutes(n)
}

/// `tier:session:seconds-from-T0:agent:title`, the shape the Python reference printed.
fn fa(a: &Attribution) -> String {
    let secs = a.when.map(|w| (w - t0()).num_seconds().to_string()).unwrap_or_else(|| "None".into());
    format!("{}:{}:{}:{}:{}", a.tier, a.session_id, secs, a.agent, a.title)
}

fn fas(v: &[Attribution]) -> Vec<String> {
    v.iter().map(fa).collect()
}

fn ids(v: &[Attribution]) -> Vec<&str> {
    v.iter().map(|a| a.session_id.as_str()).collect()
}

fn session(sid: &str, edits: &[(String, DateTime<Utc>)], hashes: &[(&str, DateTime<Utc>)]) -> Session {
    let mut s = Session::new(sid, "/x");
    for (p, t) in edits {
        s.edited_files.insert(p.clone(), *t);
    }
    for (h, t) in hashes {
        s.commit_hashes.insert(h.to_string(), *t);
    }
    s
}

fn edits(pairs: &[(&str, DateTime<Utc>)]) -> Vec<(String, DateTime<Utc>)> {
    pairs.iter().map(|(p, t)| (p.to_string(), *t)).collect()
}

fn pf(code: &str, path: &str) -> PendingFile {
    PendingFile::new(code, path)
}

fn canonical_tmp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let p = fs::canonicalize(dir.path()).unwrap();
    (dir, p)
}

fn commit_at(r: &repos::ScratchRepo, subject: &str) -> Commit {
    let head = r.head();
    Commit::new(head.clone(), head[..7].to_string(), subject, t0())
}

// ---------------------------------------------------------------------------
// tests/test_inbox_cache.py — the cases that need `cli` stay as placeholders
// ---------------------------------------------------------------------------

/// `test_inbox_cache.py`'s `one_repo_inbox`: a pushed commit (Done), an
/// unpushed one, and uncommitted dirt a Session claims.
fn inbox_for_cli() -> (Scratch, FakeHome) {
    let scratch = Scratch::new();
    let home = FakeHome::new();
    let repo = scratch.repo("tt", RepoOpts::remote());
    repo.write("alpha.py", "print('one')\n");
    let sha = repo.commit("Add alpha");
    repo.push();
    repo.write("beta.py", "print('two')\n");
    repo.commit("Add beta");
    repo.write("alpha.py", "print('one, changed')\n");
    fixture_session_with(&repo.p(), FixtureOpts::new().sha(sha).start(an_hour_ago())).save(&home.projects_dir());
    (scratch, home)
}

/// The Derived Cache is a pure accelerator (ADR 0001 § the Derived Cache):
/// the Triage Inbox prints the same bytes whether the cache is warm, cold, or
/// deleted — pinned at the seam a user reads, `cli::run`'s output.
fn assert_inbox_byte_identical_warm_cold_and_deleted(argv: &[&str]) {
    let (_scratch, home) = inbox_for_cli();
    let env = standup::cli::Env::for_home(home.path());
    let cache_dir = env.cache_path.parent().unwrap().to_path_buf();
    let projects = home.projects_dir().to_string_lossy().into_owned();
    let mut full: Vec<String> = vec!["--projects-dir".into(), projects];
    full.extend(argv.iter().map(|a| a.to_string()));
    let run = || {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(standup::cli::run(&full, &env, &mut out, &mut err), 0, "{}", String::from_utf8_lossy(&err));
        String::from_utf8(out).unwrap()
    };

    let cold = run();
    assert!(cache_dir.is_dir(), "the first run should have written a cache");
    let warm = run();
    fs::remove_dir_all(&cache_dir).unwrap();
    let deleted = run();

    assert_eq!(cold, warm);
    assert_eq!(cold, deleted);
    assert!(cold.contains("tt"));
}

#[test]
fn the_inbox_is_byte_identical_warm_cold_and_deleted_overview() {
    assert_inbox_byte_identical_warm_cold_and_deleted(&[]);
}

#[test]
fn the_inbox_is_byte_identical_warm_cold_and_deleted_retrospective() {
    assert_inbox_byte_identical_warm_cold_and_deleted(&["-a"]);
}

#[test]
fn the_inbox_is_byte_identical_warm_cold_and_deleted_drill_down() {
    assert_inbox_byte_identical_warm_cold_and_deleted(&["tt"]);
}

/// `one_repo_inbox`: a pushed commit (Done), an unpushed one, and uncommitted
/// dirt a Session claims — plus a hand-edited file no Session did.
struct Inbox {
    _scratch: Scratch,
    home: FakeHome,
    repo: repos::ScratchRepo,
    sha: String,
}

fn one_repo_inbox() -> Inbox {
    let scratch = Scratch::new();
    let home = FakeHome::new();
    let repo = scratch.repo("tt", RepoOpts::remote());
    repo.write("alpha.py", "print('one')\n");
    let sha = repo.commit("Add alpha");
    repo.push();
    repo.write("beta.py", "print('two')\n");
    repo.commit("Add beta");
    repo.write("alpha.py", "print('one, changed')\n");
    repo.write("stray.txt", "hand edit\n");
    fixture_session_with(&repo.p(), FixtureOpts::new().sha(sha.clone()).start(an_hour_ago()))
        .save(&home.projects_dir());
    Inbox { _scratch: scratch, home, repo, sha }
}

/// scan -> discover -> attribute: the pipeline `Universe::entries` will own.
fn run_pipeline(inbox: &Inbox, cache: &mut dyn DerivedCache) -> (Vec<Session>, Vec<RepoEntry>) {
    let roots = Roots { claude: Some(inbox.home.projects_dir()), codex: None };
    let sessions = scan_sessions(&roots, cache);
    let cwds: Vec<String> = sessions.iter().filter_map(|s| s.cwd.clone()).collect();
    let mut entries = gitstate::discover_repos(&cwds, standup::clock::now() - Duration::days(1));
    attribute(&mut entries, &sessions, Some(cache));
    (sessions, entries)
}

/// The join-level half of `test_the_inbox_is_byte_identical_warm_cold_and_deleted`:
/// the Derived Cache is a pure accelerator (ADR 0001 § the Derived Cache), so
/// the attributed entries are equal cold, warm and after the cache is deleted.
#[test]
fn the_attributed_entries_are_identical_cold_warm_and_with_the_cache_deleted() {
    let inbox = one_repo_inbox();
    let db = inbox.home.cache_path();

    let mut cache = cache::open_cache_at(&db);
    let (sessions, cold) = run_pipeline(&inbox, cache.as_mut());
    cache.flush();
    assert!(db.exists(), "the first run should have written a cache");

    let mut cache = cache::open_cache_at(&db);
    let (_, warm) = run_pipeline(&inbox, cache.as_mut());
    cache.flush();

    fs::remove_dir_all(db.parent().unwrap()).unwrap();
    let mut cache = cache::open_cache_at(&db);
    let (_, deleted) = run_pipeline(&inbox, cache.as_mut());

    assert_eq!(cold, warm);
    assert_eq!(cold, deleted);
    let mut null = NullCache;
    let (_, uncached) = run_pipeline(&inbox, &mut null);
    assert_eq!(cold, uncached);

    // ... and what they say (Python's answer on the same fixture)
    assert_eq!(cold.len(), 1);
    let e = &cold[0];
    assert_eq!(e.name, "tt");
    assert_eq!(e.checkouts.len(), 1);
    let co = &e.checkouts[0];
    let alpha = co.pending.iter().find(|p| p.path == "alpha.py").unwrap();
    let stray = co.pending.iter().find(|p| p.path == "stray.txt").unwrap();
    assert_eq!(alpha.code, " M");
    assert_eq!(stray.code, "??");
    assert_eq!(alpha.attributions.len(), 1);
    let a = &alpha.attributions[0];
    assert_eq!((a.tier.as_str(), a.session_id.as_str(), a.title.as_str()),
               ("likely", "1a2b3c4d-0000-4000-8000-000000000001", "Teach the inbox to read"));
    assert_eq!(a.when, Some(sessions[0].edited_files[&format!("{}/alpha.py", inbox.repo.p())]));
    assert!(stray.attributions.is_empty(), "dirt no Session wrote is unattributed");

    let beta = &co.unpushed;
    assert_eq!(beta.len(), 1);
    assert_eq!(beta[0].subject, "Add beta");
    assert_eq!(beta[0].attributions.iter().map(|a| a.tier.as_str()).collect::<Vec<_>>(), ["likely"]);

    let done: Vec<(&str, Vec<&str>)> = e
        .done
        .iter()
        .map(|c| (c.subject.as_str(), c.attributions.iter().map(|a| a.tier.as_str()).collect()))
        .collect();
    assert_eq!(done, [("Add alpha", vec!["exact"]), ("Initial commit", vec![])]);
    assert!(e.done[0].sha.starts_with(&inbox.sha), "the captured hash is a prefix of the sha");

    let rolls = rollups(e);
    #[allow(clippy::type_complexity)]
    let shape: Vec<(Option<&str>, &str, Vec<(&str, &str)>)> = rolls
        .iter()
        .map(|r| {
            (r.session_id.as_deref().map(|s| &s[..8]), r.title.as_str(),
             r.files.iter().map(|(b, p)| (b.as_str(), p.path.as_str())).collect())
        })
        .collect();
    assert_eq!(shape, [
        (Some("1a2b3c4d"), "Teach the inbox to read", vec![("main", "alpha.py")]),
        (None, "unattributed", vec![("main", "stray.txt")]),
    ]);
}

// ---------------------------------------------------------------------------
// pending files: a file touched by two Sessions, dirs, symlinks, unattributed
// ---------------------------------------------------------------------------

#[test]
fn pending_files_attribute_by_path_newest_session_first() {
    let (_d, tmp) = canonical_tmp();
    let real = tmp.join("real");
    fs::create_dir(&real).unwrap();
    symlink(&real, tmp.join("link")).unwrap();
    let w = real.to_string_lossy().into_owned();
    let t = tmp.to_string_lossy().into_owned();

    let mut a = session(
        "aaaa1111-0",
        &edits(&[(&format!("{w}/alpha.py"), mins(-120)), (&format!("{w}/newdir/x.py"), mins(-180)),
                 (&format!("{w}/two.py"), mins(-60))]),
        &[],
    );
    a.custom_title = Some("Alpha work".into());
    let mut b = session(
        "bbbb2222-0",
        // the same file by two spellings: the later *time* wins, not the later key
        &edits(&[(&format!("{w}/alpha.py"), mins(-60)), (&format!("{w}/./alpha.py"), mins(-400)),
                 (&format!("{w}/two.py"), mins(-60)),
                 // through a symlink: matched by realpath, not by spelling
                 (&format!("{t}/link/linked.py"), mins(-30))]),
        &[],
    );
    b.agent = "codex".into();
    b.ai_title = Some("Beta work".into());
    let c = Session::new("cccc3333-0", "/x"); // no edits, no hashes: filtered out

    let mut main = Checkout::new(w.clone(), "main", true);
    main.pending = vec![pf(" M", "alpha.py"), pf("??", "newdir/"), pf(" M", "other.py"), pf(" M", "two.py"),
                        pf("??", "linked.py"), pf("??", "newdir2/")];
    let mut wt = Checkout::new(format!("{t}/wt"), "feature", false);
    wt.pending = vec![pf(" M", "alpha.py")];
    let mut e = RepoEntry::new("r", w.clone());
    e.checkouts = vec![main, wt];

    attribute(std::slice::from_mut(&mut e), &[a, b, c], None);

    let got = |co: usize, i: usize| fas(&e.checkouts[co].pending[i].attributions);
    assert_eq!(got(0, 0), ["likely:bbbb2222-0:-3600:codex:Beta work", "likely:aaaa1111-0:-7200:claude:Alpha work"]);
    // a trailing-slash path claims everything under that directory
    assert_eq!(got(0, 1), ["likely:aaaa1111-0:-10800:claude:Alpha work"]);
    assert!(got(0, 2).is_empty(), "no Session touched other.py");
    // equal times: Session order is kept (a stable sort)
    assert_eq!(got(0, 3), ["likely:aaaa1111-0:-3600:claude:Alpha work", "likely:bbbb2222-0:-3600:codex:Beta work"]);
    assert_eq!(got(0, 4), ["likely:bbbb2222-0:-1800:codex:Beta work"]);
    assert!(got(0, 5).is_empty(), "newdir2/ is not a prefix of newdir/");
    // the worktree's alpha.py is a different path from the main checkout's
    assert!(got(1, 0).is_empty());

    let rolls = rollups(&e);
    let shape: Vec<_> = rolls
        .iter()
        .map(|r| {
            (r.session_id.clone(), r.title.clone(), r.agent.clone(),
             r.last_activity.map(|w| (w - t0()).num_seconds()),
             r.files.iter().map(|(b, p)| (b.clone(), p.path.clone())).collect::<Vec<_>>())
        })
        .collect();
    let f = |b: &str, p: &str| (b.to_string(), p.to_string());
    assert_eq!(shape, vec![
        (Some("bbbb2222-0".into()), "Beta work".into(), "codex".into(), Some(-1800),
         vec![f("main", "alpha.py"), f("main", "linked.py")]),
        (Some("aaaa1111-0".into()), "Alpha work".into(), "claude".into(), Some(-3600),
         vec![f("main", "newdir/"), f("main", "two.py")]),
        (None, "unattributed".into(), "claude".into(), None,
         vec![f("main", "other.py"), f("main", "newdir2/"), f("feature", "alpha.py")]),
    ]);
}

#[test]
fn rollups_of_an_entry_with_no_checkouts_is_empty() {
    assert!(rollups(&RepoEntry::new("e", "/e")).is_empty());
}

fn attributed(path: &str, attrs: Vec<Attribution>) -> PendingFile {
    let mut p = pf(" M", path);
    p.attributions = attrs;
    p
}

fn at(sid: &str, title: &str, when: Option<DateTime<Utc>>, agent: &str) -> Attribution {
    Attribution { tier: "likely".into(), session_id: sid.into(), title: title.into(), when, agent: agent.into() }
}

/// A file lands in its *latest* Session's Rollup only; ties keep first-seen
/// order; a Rollup whose Session carries no time sorts as `datetime.min`
/// (after every dated one, before the unattributed one, which is always last).
#[test]
fn rollups_one_per_file_latest_wins_ties_first_seen_unattributed_last() {
    let mut e = RepoEntry::new("r7", "/r7");
    let mut main = Checkout::new("/r7", "main", true);
    main.pending = vec![
        attributed("a", vec![at("s1", "One", Some(mins(-5)), "claude")]),
        attributed("b", vec![at("s2", "Two", Some(mins(-5)), "codex")]),
        attributed("c", vec![]),
        attributed("d", vec![at("s3", "Three", None, "claude")]),
        attributed("e", vec![at("s1", "One", Some(mins(-1)), "claude"), at("s2", "Two", Some(mins(-9)), "codex")]),
        attributed("f", vec![at("s4", "Four", Some(mins(-50)), "claude")]),
    ];
    let mut wt = Checkout::new("/r7wt", "feat", false);
    wt.pending = vec![attributed("g", vec![])];
    e.checkouts = vec![main, wt];

    let shape: Vec<_> = rollups(&e)
        .iter()
        .map(|r| {
            (r.session_id.clone(), r.title.clone(), r.agent.clone(),
             r.last_activity.map(|w| (w - t0()).num_seconds()),
             r.files.iter().map(|(b, p)| format!("{b}/{}", p.path)).collect::<Vec<_>>(), r.handle())
        })
        .collect();
    let s = |x: &str| Some(x.to_string());
    assert_eq!(shape, vec![
        (s("s1"), "One".into(), "claude".into(), Some(-60), vec!["main/a".into(), "main/e".into()], s("s1")),
        (s("s2"), "Two".into(), "codex".into(), Some(-300), vec!["main/b".into()], s("s2")),
        (s("s4"), "Four".into(), "claude".into(), Some(-3000), vec!["main/f".into()], s("s4")),
        (s("s3"), "Three".into(), "claude".into(), None, vec!["main/d".into()], s("s3")),
        (None, "unattributed".into(), "claude".into(), None, vec!["main/c".into(), "feat/g".into()], None),
    ]);
}

// ---------------------------------------------------------------------------
// commits: exact by hash
// ---------------------------------------------------------------------------

/// A captured hash is a *prefix* of the sha; the first matching hash of a
/// Session is its one attribution; an empty prefix matches every commit; and
/// the list is newest first.
#[test]
fn a_commit_captured_by_hash_is_exact_by_prefix() {
    let mut e = RepoEntry::new("r2", "/nonexistent/r2");
    let cm1 = Commit::new("abcdef0123456789", "abcdef0", "s1", mins(0));
    let cm2 = Commit::new("1234567fffffffff", "1234567", "s2", mins(0));
    let cm3 = Commit::new("deadbeefcafe0000", "deadbee", "s3", mins(0));
    let mut s1 = session("s1111111-0", &[], &[("abcdef0", mins(-10)), ("abcd", mins(-5)), ("zzz", mins(-1))]);
    s1.custom_title = Some("One".into());
    let s2 = session("s2222222-0", &[], &[("abcdef01", mins(-20)), ("1234567", mins(-7))]);
    let s3 = session("s3333333-0", &[], &[("", mins(-3))]);
    let mut co = Checkout::new("/nonexistent/r2", "main", true);
    co.unpushed = vec![cm1];
    e.checkouts = vec![co];
    e.done = vec![cm2, cm3];

    attribute(std::slice::from_mut(&mut e), &[s1, s2, s3], None);

    let all = [&e.checkouts[0].unpushed[0], &e.done[0], &e.done[1]];
    assert_eq!(fas(&all[0].attributions), [
        "exact:s3333333-0:-180:claude:s3333333",
        "exact:s1111111-0:-600:claude:One",
        "exact:s2222222-0:-1200:claude:s2222222",
    ]);
    assert_eq!(fas(&all[1].attributions), ["exact:s3333333-0:-180:claude:s3333333", "exact:s2222222-0:-420:claude:s2222222"]);
    assert_eq!(fas(&all[2].attributions), ["exact:s3333333-0:-180:claude:s3333333"]);
}

// ---------------------------------------------------------------------------
// commits: inferred from file overlap — windows, ranking, worktrees, the cap
// ---------------------------------------------------------------------------

/// The fixture the commit tests share (and `ref.py` built): a repo with a
/// worktree, six commits, and a dozen Sessions placed around `T0`.
struct Fixture {
    _scratch: Scratch,
    entry: RepoEntry,
    sessions: Vec<Session>,
    commits: [Commit; 6],
}

fn commit_fixture() -> Fixture {
    let scratch = Scratch::new();
    let r = make_repo(scratch.path("g"), RepoOpts::default());
    let commit_file =|rel: &str, text: &str, msg: &str| {
        r.write(rel, text);
        r.commit(msg);
        commit_at(&r, msg)
    };
    let c1 = commit_file("alpha.py", "1\n", "c1");
    let c2 = commit_file("beta.py", "2\n", "c2");
    let c3 = commit_file("gamma.py", "3\n", "c3");
    let c4 = commit_file("delta.py", "4\n", "c4");
    let wt = r.add_worktree(scratch.path("gwt"), "feat");
    wt.write("eps.py", "5\n");
    wt.commit("c5");
    let c5 = commit_at(&wt, "c5");
    r.git(&["commit", "--allow-empty", "-m", "c6"]);
    let c6 = commit_at(&r, "c6");
    let (g, gw, t) = (r.p(), wt.p(), scratch.p("elsewhere"));

    let week = 7 * 24 * 60;
    let s = |sid: &str, e: &[(&str, DateTime<Utc>)], h: &[(&str, DateTime<Utc>)]| session(sid, &edits(e), h);
    let beta = format!("{g}/beta.py");
    let sessions = vec![
        s("xxxx0000-0", &[(&format!("{g}/alpha.py"), mins(-1))], &[(&c1.sha[..7], mins(-2))]),
        s("yyyy0000-0", &[(&beta, mins(-120))], &[]),
        s("zzzz0000-0", &[(&beta, mins(-60))], &[]),
        // the same file by two spellings, an hour before and ten minutes after:
        // each Session offers its *nearest* edit to the commit
        s("zzz20000-0", &[(&beta, mins(-60)), (&format!("{g}/./beta.py"), mins(10))], &[]),
        s("wwww0000-0", &[(&beta, mins(-180))], &[]),
        s("vvvv0000-0", &[(&beta, mins(-240))], &[]),
        // the window is inclusive: 7 days before, 30 minutes after
        s("pppp0000-0", &[(&format!("{g}/gamma.py"), mins(-week))], &[]),
        s("qqqq0000-0", &[(&format!("{g}/gamma.py"), mins(30))], &[]),
        // ... and a second outside either end is out
        s("oooo0001-0", &[(&format!("{g}/delta.py"), mins(-week) - Duration::seconds(1))], &[]),
        s("oooo0002-0", &[(&format!("{g}/delta.py"), mins(30) + Duration::seconds(1))], &[]),
        // a worktree edit maps through *its* checkout; a path under no checkout maps to nothing
        s("rrrr0000-0", &[(&format!("{gw}/eps.py"), mins(-5)), (&format!("{t}/gamma.py"), mins(-5))], &[]),
        // an empty commit has no files to overlap
        s("nnnn0000-0", &[(&format!("{g}/c6.py"), mins(-5))], &[]),
    ];

    let mut entry = RepoEntry::new("g", g.clone());
    let mut main = Checkout::new(g, "main", true);
    main.unpushed = vec![c3.clone()];
    let mut feat = Checkout::new(gw, "feat", false);
    feat.unpushed = vec![c5.clone()];
    entry.checkouts = vec![main, feat];
    entry.done = vec![c1.clone(), c2.clone(), c4.clone(), c6.clone()];
    Fixture { _scratch: scratch, entry, sessions, commits: [c1, c2, c3, c4, c5, c6] }
}

/// The six commits' attributions, in `c1..c6` order, wherever they sit in the entry.
fn commit_attributions(e: &RepoEntry) -> Vec<Vec<Attribution>> {
    let by = |subject: &str| -> Vec<Attribution> {
        e.checkouts
            .iter()
            .flat_map(|co| co.unpushed.iter())
            .chain(e.done.iter())
            .find(|c| c.subject == subject)
            .unwrap()
            .attributions
            .clone()
    };
    ["c1", "c2", "c3", "c4", "c5", "c6"].iter().map(|s| by(s)).collect()
}

fn titles_of_the_fixture() -> Vec<Vec<String>> {
    // Python's answer: tier:session:seconds:agent:title per commit
    vec![
        vec!["exact:xxxx0000-0:-120:claude:xxxx0000".into()],
        vec![
            "likely:zzz20000-0:600:claude:zzz20000".into(),
            "likely:zzzz0000-0:-3600:claude:zzzz0000".into(),
            "likely:yyyy0000-0:-7200:claude:yyyy0000".into(),
        ],
        vec!["likely:qqqq0000-0:1800:claude:qqqq0000".into(), "likely:pppp0000-0:-604800:claude:pppp0000".into()],
        vec![],
        vec!["likely:rrrr0000-0:-300:claude:rrrr0000".into()],
        vec![],
    ]
}

/// ADR 0007 § a commit's own hash stays the one attribution that is a fact:
/// c1 is `exact` (and never second-guessed by the edit that also overlaps it);
/// c2 is inferred from overlap, nearest edit first, at most three Sessions
/// (W and V are farther than Y); c3 takes both inclusive window edges; c4 has
/// only edits just outside the window; c5 is a worktree commit attributed
/// through the worktree's own path; c6 is empty.
#[test]
fn a_commit_is_exact_by_hash_else_likely_by_file_overlap_within_the_window() {
    let mut fx = commit_fixture();
    attribute(std::slice::from_mut(&mut fx.entry), &fx.sessions, None);
    let got: Vec<Vec<String>> = commit_attributions(&fx.entry).iter().map(|v| fas(v)).collect();
    assert_eq!(got, titles_of_the_fixture());
}

#[test]
fn a_null_cache_and_no_cache_agree() {
    let mut fx = commit_fixture();
    let mut null = NullCache;
    attribute(std::slice::from_mut(&mut fx.entry), &fx.sessions, Some(&mut null));
    let got: Vec<Vec<String>> = commit_attributions(&fx.entry).iter().map(|v| fas(v)).collect();
    assert_eq!(got, titles_of_the_fixture());
}

/// The per-commit file list rides the Derived Cache (ADR 0001 § the Derived
/// Cache): recorded on first sight, never for an empty result, and served in
/// preference to asking git again — which a lying row proves.
#[test]
fn commit_files_are_recorded_in_the_cache_and_served_from_it() {
    let mut fx = commit_fixture();
    let (_d, tmp) = canonical_tmp();

    let mut cache = cache::open_cache_at(&tmp.join("cache.db"));
    attribute(std::slice::from_mut(&mut fx.entry), &fx.sessions, Some(cache.as_mut()));
    let got: Vec<Vec<String>> = commit_attributions(&fx.entry).iter().map(|v| fas(v)).collect();
    assert_eq!(got, titles_of_the_fixture());

    let stored = |cache: &mut dyn DerivedCache, c: &Commit| cache.lookup(&COMMIT_FILES, &c.sha, None);
    let [c1, c2, c3, c4, c5, c6] = &fx.commits;
    // Python: c1 'MISS' (exact, never asked), the four with files cached, c6 'MISS' (empty: not stored)
    assert_eq!(stored(cache.as_mut(), c1), None);
    assert_eq!(stored(cache.as_mut(), c2), Some(serde_json::json!(["beta.py"])));
    assert_eq!(stored(cache.as_mut(), c3), Some(serde_json::json!(["gamma.py"])));
    assert_eq!(stored(cache.as_mut(), c4), Some(serde_json::json!(["delta.py"])));
    assert_eq!(stored(cache.as_mut(), c5), Some(serde_json::json!(["eps.py"])));
    assert_eq!(stored(cache.as_mut(), c6), None);

    // a row the cache holds wins over git: c2's file list says `zzz.py`, so no edit overlaps it
    let mut lying = cache::open_cache_at(&tmp.join("cache2.db"));
    lying.record(&COMMIT_FILES, &c2.sha, None, serde_json::json!(["zzz.py"]));
    for co in fx.entry.checkouts.iter_mut() {
        co.unpushed.iter_mut().for_each(|c| c.attributions.clear());
    }
    fx.entry.done.iter_mut().for_each(|c| c.attributions.clear());
    attribute(std::slice::from_mut(&mut fx.entry), &fx.sessions, Some(lying.as_mut()));
    let got: Vec<Vec<String>> =
        commit_attributions(&fx.entry).iter().map(|v| ids(v).iter().map(|s| s.to_string()).collect()).collect();
    assert_eq!(got, vec![
        vec!["xxxx0000-0".to_string()],
        vec![],
        vec!["qqqq0000-0".into(), "pppp0000-0".into()],
        vec![],
        vec!["rrrr0000-0".into()],
        vec![],
    ]);
}

/// At most `LIKELY_COMMIT_CAP` (15) commits per repo are inferred — walked
/// unpushed first, then Done — and an empty commit costs budget too, while one
/// that is already `exact` does not.
#[test]
fn the_likely_commit_cap_counts_unpushed_first_then_done() {
    let scratch = Scratch::new();
    // 17 commits, 7 unpushed (walked first) and 10 done: the last two done miss out
    let r4 = make_repo(scratch.path("b"), RepoOpts::default());
    let mut commits = Vec::new();
    for i in 0..17 {
        r4.write(&format!("f{i}.py"), &format!("{i}\n"));
        r4.commit(&format!("b{i}"));
        commits.push(commit_at(&r4, &format!("b{i}")));
    }
    let sb = session(
        "bbbb0000-0",
        &(0..17).map(|i| (format!("{}/f{i}.py", r4.p()), mins(-1))).collect::<Vec<_>>(),
        &[],
    );
    let mut e4 = RepoEntry::new("b", r4.p());
    let mut co = Checkout::new(r4.p(), "main", true);
    co.unpushed = commits[..7].to_vec();
    e4.checkouts = vec![co];
    e4.done = commits[7..].to_vec();
    attribute(std::slice::from_mut(&mut e4), &[sb], None);
    let got: Vec<bool> =
        e4.checkouts[0].unpushed.iter().chain(e4.done.iter()).map(|c| !c.attributions.is_empty()).collect();
    let mut want = vec![true; 15];
    want.extend([false, false]);
    assert_eq!(got, want);

    // empty commits (i % 4 == 0) consume budget; the two captured by hash are exact and do not
    let r5 = make_repo(scratch.path("b2"), RepoOpts::default());
    let mut cms = Vec::new();
    for i in 0..20 {
        if i % 4 == 0 {
            r5.git(&["commit", "--allow-empty", "-m", &format!("e{i}")]);
        } else {
            r5.write(&format!("f{i}.py"), &format!("{i}\n"));
            r5.commit(&format!("b{i}"));
        }
        cms.push(commit_at(&r5, &format!("b{i}")));
    }
    let sb = session(
        "bbbb0000-0",
        &(0..20).map(|i| (format!("{}/f{i}.py", r5.p()), mins(-1))).collect::<Vec<_>>(),
        &[(&cms[1].sha[..7], mins(0)), (&cms[2].sha[..7], mins(0))],
    );
    let mut e5 = RepoEntry::new("b2", r5.p());
    let mut co = Checkout::new(r5.p(), "main", true);
    co.unpushed = cms;
    e5.checkouts = vec![co];
    attribute(std::slice::from_mut(&mut e5), &[sb], None);
    let tiers: Vec<Vec<&str>> =
        e5.checkouts[0].unpushed.iter().map(|c| c.attributions.iter().map(|a| a.tier.as_str()).collect()).collect();
    let (x, l, n) = (vec!["exact"], vec!["likely"], Vec::<&str>::new());
    assert_eq!(tiers, vec![
        n.clone(), x.clone(), x, l.clone(), n.clone(), l.clone(), l.clone(), l.clone(), n.clone(), l.clone(),
        l.clone(), l.clone(), n.clone(), l.clone(), l.clone(), l, n.clone(), n.clone(), n.clone(), n,
    ]);
}

/// A commit sha nobody can resolve has no files to overlap (git declines): no attribution, no panic.
#[test]
fn an_unresolvable_commit_gets_no_likely_attribution() {
    let scratch = Scratch::new();
    let r = make_repo(scratch.path("u"), RepoOpts::default());
    let mut e = RepoEntry::new("u", r.p());
    let mut co = Checkout::new(r.p(), "main", true);
    co.unpushed = vec![Commit::new("0123456789abcdef0123456789abcdef01234567", "0123456", "ghost", t0())];
    e.checkouts = vec![co];
    let s = session("ssss0000-0", &edits(&[(&format!("{}/README.md", r.p()), mins(-1))]), &[]);
    attribute(std::slice::from_mut(&mut e), &[s], None);
    assert!(e.checkouts[0].unpushed[0].attributions.is_empty());
}
