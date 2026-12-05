//! The Attributed Diff over a scratch repo (ADR 0007 § Decision).
//! Port of `tests/test_attributed_diff.py`, plus golden comparisons against
//! the Python build.
//!
//! `standup <repo> diff` is the one view that reads git's *diff structure* —
//! hunks, context, line numbers — rather than a status line. Everything it renders
//! comes back from `git` through `gitstate`, so these tests are also the guard
//! that the Checkout interface asks git the same questions the raw argv did:
//! uncommitted work is read as `diff HEAD` (staged change included), and a commit
//! is read as its own `show`.
//!
//! ## The goldens
//!
//! [`golden_fixture`] builds one repo and two Session logs byte-for-byte as a
//! Python script did (`tests/support` builders, the same files, the same fixed
//! git dates — so the same commit hashes), and every `GOLDEN_*` constant at
//! the bottom is that script's `diffview.render` output with the fixture root
//! replaced by `{ROOT}`, under `TZ=UTC`. The fixture covers: a hunk another
//! Session wrote (`~ <handle>` above it), a `shared` hunk, a partially and a
//! wholly `unaccounted` hunk, staged change, an untracked file a Session
//! created, unattributed dirt, an untracked binary and an untracked
//! directory, a rename / a binary / a deletion inside a commit with an
//! `exact` header, a stale Brief, long lines that fold (word-wise and
//! mid-token), a tab and wide glyphs.
//!
//! NO_COLOR variants are compared byte for byte (ADR 0008 § the parity bar).
//! Colour variants (truecolor, 256, 16) are compared as text and structure
//! with SGR stripped, and byte for byte on every line that carries no syntax
//! colour — every line except the code of a body row of a file pygments
//! lexes, where only the gutter and sign cells are compared byte for byte
//! (ADR 0008 § accepted costs: token colours may differ).
//!
//! The Python generator, kept here so the goldens can be regenerated (run as
//! `PYTHONPATH=. uv run python gen.py <empty-dir> golden.json` from the repo
//! root, then turn the JSON into the constants below):
//!
//! ```text
//! S1 = "1a2b3c4d-0000-4000-8000-000000000001"; S2 = "5e6f7a8b-0000-4000-8000-000000000002"
//! D0 = "2026-03-04T10:00:00+00:00"; D1 = "2026-03-04T12:00:00+00:00"
//! NOW = 2026-03-05T09:00:00Z; env: TZ=UTC, GIT_CONFIG_GLOBAL/SYSTEM=/dev/null
//! alpha(over) = "".join(over.get(i, f"def f{i}():\n    return {i}\n") for i in 1..=22)
//! LONG_WORDS = 'X = "' + "abcdefghij " * 10 + '"\n'; LONG_TOKEN = 'Y = "' + "x" * 90 + '"\n'
//! dated(D0); repo = make_repo(ROOT / "tt")
//! write alpha.py=alpha(), beta.py, gamma.txt, delta.py, old_name.py, doomed.txt, data.bin; commit "Base"
//! dated(D1); alpha.py=alpha({2: F2, 14: F14}); old_name.py -> new_name.py; rm doomed.txt;
//!   data.bin changed; short = commit "Teach alpha to count"
//! dirt: alpha.py=alpha({2,14,5,9,15,20}) + LONG_WORDS + LONG_TOKEN; beta.py (staged);
//!   gamma.txt (tab, é, 漢字); delta.py; untracked epsilon.py, zeta.md, blob.bin, newdir/inner.txt
//! S1 @11:00 "Teach alpha to count": edits f2, commit(short), f5, f9 (old side), beta, Write epsilon
//! S2 @11:30 "Polish alpha": edits f14, f9 (new side), f15 (old side), f20, the long lines, gamma (wrong text)
//! sessions = claude_logs.scan_sessions(projects, NullCache())
//! entries = gitstate.discover_repos(cwds, 2026-02-01); join.attribute(entries, sessions, NullCache())
//! briefs = {S1: Brief(S1, "Teach   alpha\nto count  properly", stale=True)}
//! render(name, depth, context=, only=, commit=, width=, stat=, wrap=) with
//!   diffview.Theme = lambda: Theme(depth=depth), one fresh Matcher(NullCache()) per render
//! ```
//! [`golden_fixture`] below is the authoritative statement of the file
//! contents and edits; the Python script mirrors it line for line.

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::sync::Once;

use chrono::{DateTime, Duration, TimeZone, Utc};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::json;

use home::FakeHome;
use repos::{RepoOpts, Scratch, ScratchRepo};
use sessions::{an_hour_ago, EditOpts, SessionLog, SessionOpts};
use standup::cache::{open_cache_at, DerivedCache, NullCache};
use standup::claude_logs;
use standup::diffrows::pygments_has_lexer;
use standup::diffview::{
    build_active, build_commit, render_themed, resolve_commit, Group, RenderOpts, CONTEXT_DEFAULT,
};
use standup::fragments::{Matcher, LIKELY, UNACCOUNTED};
use standup::gitstate;
use standup::join;
use standup::models::{Brief, RepoEntry, Session};
use standup::theme::{Depth, Theme};

const SID: &str = "1a2b3c4d-0000-4000-8000-000000000001";
const HANDLE: &str = "1a2b3c4d";

fn now() -> DateTime<Utc> {
    standup::clock::now()
}

fn no_color() -> Theme {
    Theme::new(false, Some(Depth::None))
}

/// A committed `alpha.py`, an uncommitted second line, and a Session whose
/// log records the edit that produced it.
fn seed(repo: &ScratchRepo, home: &FakeHome) {
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");
    repo.write("alpha.py", "print('one')\nprint('two')\n");
    SessionLog::new(SessionOpts::new().session_id(SID).cwd(repo.p()).start(an_hour_ago()))
        .prompt("teach alpha to count")
        .ai_title("Teach alpha to count")
        .edit_with(
            &format!("{}/alpha.py", repo.p()),
            EditOpts::new()
                .input("old_string", json!("print('one')\n"))
                .input("new_string", json!("print('one')\nprint('two')\n")),
        )
        .save(&home.projects_dir());
}

/// The inbox's own pipeline, as `standup <repo> diff` runs it.
fn scan(home: &FakeHome, cache: &mut dyn DerivedCache, since: DateTime<Utc>) -> (RepoEntry, IndexMap<String, Session>) {
    let sessions = claude_logs::scan_sessions(&home.projects_dir(), cache);
    let cwds: Vec<String> = sessions.iter().filter_map(|s| s.cwd.clone()).filter(|c| !c.is_empty()).collect();
    let mut entries = gitstate::discover_repos(&cwds, since);
    join::attribute(&mut entries, &sessions, Some(cache));
    let by_id = sessions.into_iter().map(|s| (s.session_id.clone(), s)).collect();
    (entries.swap_remove(0), by_id)
}

fn scan_recent(home: &FakeHome, cache: &mut dyn DerivedCache) -> (RepoEntry, IndexMap<String, Session>) {
    scan(home, cache, now() - Duration::days(7))
}

fn ids(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// One Session's uncommitted hunk, under that Session's header: the group
/// comes from the drill-down's Rollups, the verdict from the log's own edit
/// fragments (ADR 0007 § Decision).
#[test]
fn test_uncommitted_work_is_grouped_and_attributed() {
    let (scratch, home) = (Scratch::new(), FakeHome::new());
    let repo = scratch.repo("tt", RepoOpts::default());
    seed(&repo, &home);
    let mut nc = NullCache;
    let (entry, by_id) = scan_recent(&home, &mut nc);

    let mut nc2 = NullCache;
    let groups = build_active(&entry, &by_id, &mut Matcher::new(Some(&mut nc2)), CONTEXT_DEFAULT, None);

    assert_eq!(groups.len(), 1);
    let g = &groups[0];
    assert_eq!((g.session_id.as_deref(), g.handle().as_deref()), (Some(SID), Some(HANDLE)));
    assert_eq!(g.files.len(), 1);
    let fb = &g.files[0];
    assert_eq!((fb.path.as_str(), fb.change.as_str(), fb.code.as_str()), ("alpha.py", "modify", " M"));
    assert_eq!((fb.added(), fb.removed()), (1, 0));
    assert_eq!(fb.blocks.len(), 1);
    let hb = &fb.blocks[0];
    assert_eq!(hb.hunk.added(), vec!["print('two')"]);
    assert_eq!((hb.verdict.tier, ids(&hb.verdict.session_ids)), (LIKELY, vec![SID]));
}

/// A MultiEdit whose `edits[]` the reader cannot make out still says the
/// Session touched the file (ADR 0001 § the one log reader), and hunk
/// attribution reads the same blocks: the honest verdict is `unaccounted` —
/// a change in a file a Session *did* touch, matched by nothing — not
/// `unattributed`, which claims no Session ever touched the path.
#[test]
fn test_a_call_whose_hunks_are_unreadable_still_names_a_file_a_session_touched() {
    let (scratch, home) = (Scratch::new(), FakeHome::new());
    let repo = scratch.repo("tt", RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    repo.commit("Add alpha");
    repo.write("alpha.py", "print('one')\nprint('two')\n");
    SessionLog::new(SessionOpts::new().session_id(SID).cwd(repo.p()).start(an_hour_ago()))
        .prompt("teach alpha to count")
        .edit_with(&format!("{}/alpha.py", repo.p()), EditOpts::new().tool("MultiEdit"))
        .save(&home.projects_dir());
    let mut nc = NullCache;
    let (entry, by_id) = scan_recent(&home, &mut nc);

    let mut nc2 = NullCache;
    let groups = build_active(&entry, &by_id, &mut Matcher::new(Some(&mut nc2)), CONTEXT_DEFAULT, None);

    let blocks = &groups[0].files[0].blocks;
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].verdict.tier, UNACCOUNTED);
    assert!(!blocks[0].verdict.partial);
}

/// The Derived Cache is a pure accelerator (ADR 0001 § the Derived Cache):
/// the fragments a hunk is matched against are a projection of the cached
/// reading, so a warm run must produce the same verdicts as a cold one.
#[test]
fn test_attribution_reads_the_same_hunks_warm_and_cold() {
    let (scratch, home) = (Scratch::new(), FakeHome::new());
    let repo = scratch.repo("tt", RepoOpts::default());
    seed(&repo, &home);

    let verdicts = || {
        let mut cache = open_cache_at(&home.cache_path());
        let (entry, by_id) = scan_recent(&home, &mut *cache);
        let groups = build_active(&entry, &by_id, &mut Matcher::new(Some(&mut *cache)), CONTEXT_DEFAULT, None);
        let out: Vec<(&'static str, Vec<String>)> = groups
            .iter()
            .flat_map(|g| &g.files)
            .flat_map(|fb| &fb.blocks)
            .map(|b| (b.verdict.tier, b.verdict.session_ids.clone()))
            .collect();
        cache.flush();
        out
    };

    let cold = verdicts();
    assert_eq!(cold, vec![(LIKELY, vec![SID.to_string()])]);
    assert_eq!(verdicts(), cold);
}

/// `diff HEAD`, never `diff`: staging your work must not blank the view.
#[test]
fn test_staged_work_still_shows_up() {
    let (scratch, home) = (Scratch::new(), FakeHome::new());
    let repo = scratch.repo("tt", RepoOpts::default());
    seed(&repo, &home);
    repo.git(&["add", "alpha.py"]);

    let mut nc = NullCache;
    let (entry, by_id) = scan_recent(&home, &mut nc);
    let mut nc2 = NullCache;
    let groups = build_active(&entry, &by_id, &mut Matcher::new(Some(&mut nc2)), CONTEXT_DEFAULT, None);

    assert_eq!(groups[0].files.len(), 1);
    let fb = &groups[0].files[0];
    assert_eq!((fb.path.as_str(), fb.code.as_str(), fb.added()), ("alpha.py", "M ", 1));
    assert_eq!(fb.blocks[0].hunk.added(), vec!["print('two')"]);
}

/// git cannot diff a file it does not know about, so the view synthesises
/// the diff from its content rather than reporting "no diff available".
#[test]
fn test_an_untracked_file_diffs_against_empty() {
    let (scratch, home) = (Scratch::new(), FakeHome::new());
    let repo = scratch.repo("tt", RepoOpts::default());
    seed(&repo, &home);
    repo.write("beta.py", "print('three')\n");
    let mut nc = NullCache;
    let (entry, by_id) = scan_recent(&home, &mut nc);

    let mut nc2 = NullCache;
    let groups = build_active(&entry, &by_id, &mut Matcher::new(Some(&mut nc2)), CONTEXT_DEFAULT, None);

    let files: IndexMap<&str, &standup::diffview::FileBlock> =
        groups.iter().flat_map(|g| &g.files).map(|fb| (fb.path.as_str(), fb)).collect();
    assert_eq!(files["beta.py"].change, "create");
    assert_eq!(files["beta.py"].blocks[0].hunk.added(), vec!["print('three')"]);
}

/// `standup tt diff @abc1234`: the header carries the commit's own subject,
/// author and time, and the body is the commit's files (ADR 0005 § two
/// grammars).
#[test]
fn test_a_commit_is_addressed_by_hash_and_read_as_its_own_diff() {
    let (scratch, home) = (Scratch::new(), FakeHome::new());
    let repo = scratch.repo("tt", RepoOpts::default());
    seed(&repo, &home);
    let short = repo.commit("Teach alpha to count");
    let mut nc = NullCache;
    let (entry, by_id) = scan_recent(&home, &mut nc);

    let (checkout, sha) = resolve_commit(&entry, &format!("@{short}")).expect("resolves");
    let mut nc2 = NullCache;
    let cd = build_commit(&entry, &checkout, &sha, &by_id, &mut Matcher::new(Some(&mut nc2)), CONTEXT_DEFAULT, None);

    assert_eq!(checkout, repo.p());
    assert_eq!(sha, repo.head());
    assert_eq!(
        (cd.sha.as_str(), cd.short.as_str(), cd.subject.as_str()),
        (repo.head().as_str(), short.as_str(), "Teach alpha to count")
    );
    assert_eq!(cd.author, "Standup Tests");
    // Python asserts an aware datetime; a `DateTime<Utc>` always is one
    assert!(cd.when.is_some());
    assert_eq!(cd.files.len(), 1);
    let fb = &cd.files[0];
    assert_eq!(
        (fb.path.as_str(), fb.change.as_str(), fb.added(), fb.removed()),
        ("alpha.py", "modify", 1, 0)
    );
    assert_eq!(fb.blocks[0].hunk.added(), vec!["print('two')"]);
}

#[test]
fn test_a_hash_that_names_no_commit_here_is_an_error() {
    let (scratch, home) = (Scratch::new(), FakeHome::new());
    let repo = scratch.repo("tt", RepoOpts::default());
    seed(&repo, &home);
    let mut nc = NullCache;
    let (entry, _) = scan_recent(&home, &mut nc);

    for r in ["@deadbee", "@main"] {
        assert!(resolve_commit(&entry, r).is_err(), "{r} should not resolve");
    }
}

/// The whole text, plainly: the repo header (`· no remote`, carried
/// unconditionally per ADR 0006 § Decision), the
/// Session header, the file line and the hunk body with its line numbers.
/// (Python sets `NO_COLOR`; the theme is pinned to it here instead, so the
/// test never touches the process environment.)
#[test]
fn test_the_rendered_view_says_what_it_read() {
    let (scratch, home) = (Scratch::new(), FakeHome::new());
    let repo = scratch.repo("tt", RepoOpts::default());
    seed(&repo, &home);
    let mut nc = NullCache;
    let (entry, by_id) = scan_recent(&home, &mut nc);
    let mut nc2 = NullCache;
    let groups = build_active(&entry, &by_id, &mut Matcher::new(Some(&mut nc2)), CONTEXT_DEFAULT, None);

    let titles: IndexMap<String, String> = [(SID.to_string(), "Teach alpha to count".to_string())].into();
    let opts = RenderOpts { width: 80, ..RenderOpts::new(&titles) };
    let text = render_themed(&no_color(), &entry, &groups, now(), &opts);

    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    assert!(lines[0].starts_with("tt  "));
    assert!(lines[0].ends_with("· no remote"));
    assert!(lines[2].starts_with(&format!("{HANDLE}  ~ \"Teach alpha to count\"")));
    assert!(lines[3].contains("  alpha.py  modify  +1"));
    let two: Vec<&str> = lines.iter().copied().filter(|ln| ln.contains("print('two')")).collect();
    assert_eq!(two, vec!["      2 │ + print('two')"]);
}

// ── extra cases, each checked against Python ────────────────────────────────

/// The error text, verbatim from Python (`{ref!r}` is Python's repr).
#[test]
fn resolve_commit_errors_say_what_python_says() {
    let (scratch, home) = (Scratch::new(), FakeHome::new());
    let repo = scratch.repo("tt", RepoOpts::default());
    seed(&repo, &home);
    let mut nc = NullCache;
    let (entry, _) = scan_recent(&home, &mut nc);

    assert_eq!(
        resolve_commit(&entry, "@main").unwrap_err().to_string(),
        "standup diff: '@main' is not a commit hash\n  \
         a commit is named as @<hash> (the grey @abc1234 the drill-down prints);\n  \
         branch names and revision expressions (@main, @HEAD~2) are not accepted"
    );
    assert_eq!(
        resolve_commit(&entry, "@").unwrap_err().to_string().lines().next(),
        Some("standup diff: '@' is not a commit hash")
    );
    assert_eq!(resolve_commit(&entry, "@deadbee").unwrap_err().to_string(), "standup diff: no commit @deadbee in tt");
    // the `@` is optional to this function (the CLI requires it)
    let short = repo.short_head();
    assert_eq!(resolve_commit(&entry, &short).unwrap().1, repo.head());
}

/// No Active Work: the one faint line under the repo header; a filter is
/// announced even then.
#[test]
fn a_clean_repo_says_so() {
    let mut entry = RepoEntry::new("tt", "/nowhere/tt");
    let titles = IndexMap::new();
    let text = render_themed(&no_color(), &entry, &[], now(), &RenderOpts::new(&titles));
    assert_eq!(text, "tt  /nowhere/tt\n\nclean — no Active Work to diff");

    entry.has_remote = false;
    let opts = RenderOpts { only_session: Some("abcdef0123"), ..RenderOpts::new(&titles) };
    assert_eq!(
        render_themed(&no_color(), &entry, &[], now(), &opts),
        "tt  /nowhere/tt · no remote\n\n\
         filtered to session abcdef01  — hunks this session accounts for, in this repo only\n\n\
         clean — no Active Work to diff"
    );
}

/// The bodiless shapes, expected text from Python: a commit whose diff was
/// not read (no meta either), a note in place of counts, `no diff` for a
/// binary with no note, and the `[branch]` tag of a multi-checkout repo.
#[test]
fn bodiless_files_and_an_unread_commit() {
    use standup::diffview::{CommitDiff, FileBlock};
    use standup::models::Checkout;
    let mut entry = RepoEntry::new("tt", "/nowhere/tt");
    entry.checkouts = vec![Checkout::new("/nowhere/tt", "main", true), Checkout::new("/nowhere/wt", "wt", false)];
    let titles = IndexMap::new();
    let cd = CommitDiff {
        sha: "abc".into(),
        short: "abc".into(),
        subject: String::new(),
        when: None,
        author: String::new(),
        exact: vec![],
        files: vec![],
        truncated: true,
    };
    let opts = RenderOpts { commit: Some(&cd), ..RenderOpts::new(&titles) };
    assert_eq!(
        render_themed(&no_color(), &entry, &[], now(), &opts),
        "tt  /nowhere/tt\n\ncommit @abc  \n  \n\n  diff not read — too large or unreadable"
    );

    let mut fb = FileBlock::new("wt", "a/b.py", "modify", " M");
    fb.note = "no diff available (too large, or git could not read it)".into();
    let mut fb2 = FileBlock::new("", "c.bin", "create", "??");
    fb2.binary = true;
    let g = Group { session_id: None, title: "unattributed".into(), last_activity: None, files: vec![fb, fb2] };
    let groups = [g];
    assert_eq!(
        render_themed(&no_color(), &entry, &groups, now(), &RenderOpts::new(&titles)),
        "tt  /nowhere/tt\n\nunattributed  no session explains these changes\n  \
         [wt] a/b.py  modify  no diff available (too large, or git could not read it)\n\n  \
         c.bin  create  no diff"
    );
    let stat = RenderOpts { stat: true, ..RenderOpts::new(&titles) };
    assert_eq!(
        render_themed(&no_color(), &entry, &groups, now(), &stat),
        "tt  /nowhere/tt\n\nunattributed  no session explains these changes\n  \
         [wt] a/b.py  modify  no diff available (too large, or git could not read it)\n  \
         c.bin   create  no diff"
    );
}

// ── the goldens ─────────────────────────────────────────────────────────────

const S1: &str = "1a2b3c4d-0000-4000-8000-000000000001";
const S2: &str = "5e6f7a8b-0000-4000-8000-000000000002";

/// `TZ=UTC` for the whole test binary, once: `humanize` prints local time and
/// the goldens were captured under UTC. Process-wide like `repos::isolate`;
/// no test here depends on another zone.
fn utc() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("TZ", "UTC"));
}

fn alpha(over: &[(usize, &str)]) -> String {
    (1..=22)
        .map(|i| {
            over.iter()
                .find(|(n, _)| *n == i)
                .map(|(_, s)| s.to_string())
                .unwrap_or_else(|| format!("def f{i}():\n    return {i}\n"))
        })
        .collect()
}

fn long_words() -> String {
    format!("X = \"{}\"\n", "abcdefghij ".repeat(10))
}

fn long_token() -> String {
    format!("Y = \"{}\"\n", "x".repeat(90))
}

fn edit(old: &str, new: &str) -> EditOpts {
    EditOpts::new().input("old_string", json!(old)).input("new_string", json!(new))
}

struct Golden {
    scratch: Scratch,
    _home: FakeHome,
    entry: RepoEntry,
    by_id: IndexMap<String, Session>,
    titles: IndexMap<String, String>,
    briefs: IndexMap<String, Brief>,
    checkout: String,
    sha: String,
    short: String,
}

const F2: &str = "def f2():\n    return 20\n    # twenty\n";
const F14: &str = "def f14():\n    return 14 * 2\n";
const F5: &str = "def f5():\n    return 5\n    # five, counted\n";
const F9: &str = "def f9():\n    return 9 * 1\n    # nine\n";
const F15: &str = "def f15():\n    return 'fifteen'\n";
const F20: &str = "def f20():\n    return 20 + 0\n";

fn golden_fixture() -> Golden {
    utc();
    let scratch = Scratch::new();
    let home = FakeHome::new();
    let mut repo = scratch.repo("tt", RepoOpts { date: Some("2026-03-04T10:00:00+00:00".into()), ..Default::default() });
    repo.write("alpha.py", &alpha(&[]));
    repo.write("beta.py", "import os\n\nVALUE = 1\n");
    repo.write("gamma.txt", "first\nsecond\nthird\n");
    repo.write("delta.py", "A = 1\nB = 2\n");
    repo.write("old_name.py", "KEEP = True\nALSO = 'same'\n");
    repo.write("doomed.txt", "going\naway\n");
    repo.write("data.bin", "\x00\x01one\n");
    repo.commit("Base");

    repo.date = Some("2026-03-04T12:00:00+00:00".into());
    repo.write("alpha.py", &alpha(&[(2, F2), (14, F14)]));
    std::fs::remove_file(repo.path.join("old_name.py")).unwrap();
    repo.write("new_name.py", "KEEP = True\nALSO = 'same'\n");
    std::fs::remove_file(repo.path.join("doomed.txt")).unwrap();
    repo.write("data.bin", "\x00\x02two\n");
    let short = repo.commit("Teach alpha to count");

    // working-tree dirt on top of the commit
    let dirt = alpha(&[(2, F2), (14, F14), (5, F5), (9, F9), (15, F15), (20, F20)]) + &long_words() + &long_token();
    repo.write("alpha.py", &dirt);
    repo.write("beta.py", "import os\n\nVALUE = 2\n");
    repo.git(&["add", "beta.py"]);
    repo.write("gamma.txt", "first\nsecond\tcol\nthird é 漢字\n");
    repo.write("delta.py", "A = 1\nB = 3\n");
    repo.write("epsilon.py", "def eps():\n    return 'e'\n");
    repo.write("zeta.md", "# zeta\n\nnotes\n");
    repo.write("blob.bin", "\x00raw\n");
    repo.write("newdir/inner.txt", "inner\n");

    let p = repo.p();
    let at = |rel: &str| format!("{p}/{rel}");
    let projects = home.projects_dir();
    SessionLog::new(SessionOpts::new().session_id(S1).cwd(p.clone()).start(Utc.with_ymd_and_hms(2026, 3, 4, 11, 0, 0).unwrap()))
        .prompt("teach alpha to count")
        .ai_title("Teach alpha to count")
        .edit_with(&at("alpha.py"), edit("def f2():\n    return 2\n", F2))
        .commit(&short, "Teach alpha to count")
        .edit_with(&at("alpha.py"), edit("def f5():\n    return 5\n", F5))
        .edit_with(&at("alpha.py"), edit("    return 9\n", "    return nine\n"))
        .edit_with(&at("beta.py"), edit("VALUE = 1", "VALUE = 2"))
        .edit_with(&at("epsilon.py"), EditOpts::new().tool("Write").input("content", json!("def eps():\n    return 'e'\n")))
        .save(&projects);
    let long = long_words() + &long_token();
    SessionLog::new(SessionOpts::new().session_id(S2).cwd(p.clone()).start(Utc.with_ymd_and_hms(2026, 3, 4, 11, 30, 0).unwrap()))
        .prompt("polish alpha")
        .ai_title("Polish alpha")
        .edit_with(&at("alpha.py"), edit("    return 14\n", "    return 14 * 2\n"))
        .edit_with(&at("alpha.py"), edit("x", "    return 9 * 1\n    # nine\n"))
        .edit_with(&at("alpha.py"), edit("    return 15\n", "    return fifteen\n"))
        .edit_with(&at("alpha.py"), edit("    return 20\n", "    return 20 + 0\n"))
        .edit_with(&at("alpha.py"), edit("", &long))
        .edit_with(&at("gamma.txt"), edit("nothing", "like this"))
        .save(&projects);

    let mut nc = NullCache;
    let (entry, by_id) = scan(&home, &mut nc, Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap());
    let titles = by_id.iter().map(|(sid, s)| (sid.clone(), s.title())).collect();
    let mut brief = Brief::new(S1, "Teach   alpha\nto count  properly");
    brief.stale = true;
    let briefs: IndexMap<String, Brief> = [(S1.to_string(), brief)].into();
    let (checkout, sha) = resolve_commit(&entry, &format!("@{short}")).expect("the commit resolves");
    Golden { scratch, _home: home, entry, by_id, titles, briefs, checkout, sha, short }
}

/// One render of the golden fixture: Python's `render(name, depth, …)`.
#[derive(Clone, Copy)]
struct Variant {
    depth: Depth,
    context: i64,
    only: Option<&'static str>,
    commit: bool,
    width: i64,
    stat: bool,
    wrap: bool,
}

impl Variant {
    fn new(depth: Depth, width: i64) -> Self {
        Variant { depth, context: CONTEXT_DEFAULT, only: None, commit: false, width, stat: false, wrap: true }
    }
}

fn golden_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 5, 9, 0, 0).unwrap()
}

fn render_variant(g: &Golden, v: Variant) -> String {
    let mut nc = NullCache;
    let mut m = Matcher::new(Some(&mut nc));
    let t = Theme::new(false, Some(v.depth));
    let mut opts = RenderOpts::new(&g.titles);
    opts.briefs = Some(&g.briefs);
    opts.width = v.width;
    opts.stat = v.stat;
    opts.wrap = v.wrap;
    opts.only_session = v.only;
    let text = if v.commit {
        let cd = build_commit(&g.entry, &g.checkout, &g.sha, &g.by_id, &mut m, v.context, v.only);
        render_themed(&t, &g.entry, &[], golden_now(), &RenderOpts { commit: Some(&cd), ..opts })
    } else {
        let groups: Vec<Group> = build_active(&g.entry, &g.by_id, &mut m, v.context, v.only);
        render_themed(&t, &g.entry, &groups, golden_now(), &opts)
    };
    text.replace(&g.scratch.root.to_string_lossy().into_owned(), "{ROOT}")
}

/// Byte-for-byte, with a readable first difference on failure.
fn assert_text(name: &str, got: &str, want: &str) {
    if got == want {
        return;
    }
    let (g, w): (Vec<&str>, Vec<&str>) = (got.split('\n').collect(), want.split('\n').collect());
    for i in 0..g.len().max(w.len()) {
        let (gl, wl) = (g.get(i), w.get(i));
        if gl != wl {
            panic!("{name}: first difference at line {}\n  rust:   {gl:?}\n  python: {wl:?}\n--- rust ---\n{got}", i + 1);
        }
    }
    unreachable!();
}

#[test]
fn golden_hashes_match_python() {
    let g = golden_fixture();
    assert_eq!(g.short, GOLDEN_SHORT, "the fixture commit's hash; git dates or content drifted");
}

#[test]
fn golden_no_color_active_work() {
    let g = golden_fixture();
    let n = Depth::None;
    let cases: [(&str, Variant, &str); 9] = [
        ("active_w80", Variant::new(n, 80), GOLDEN_ACTIVE_W80),
        ("active_w40", Variant::new(n, 40), GOLDEN_ACTIVE_W40),
        ("active_w120", Variant::new(n, 120), GOLDEN_ACTIVE_W120),
        ("active_w200", Variant::new(n, 200), GOLDEN_ACTIVE_W200),
        ("active_stat_w80", Variant { stat: true, ..Variant::new(n, 80) }, GOLDEN_ACTIVE_STAT_W80),
        ("active_u0_w80", Variant { context: 0, ..Variant::new(n, 80) }, GOLDEN_ACTIVE_U0_W80),
        ("active_u10_w80", Variant { context: 10, ..Variant::new(n, 80) }, GOLDEN_ACTIVE_U10_W80),
        ("active_nowrap_w40", Variant { wrap: false, ..Variant::new(n, 40) }, GOLDEN_ACTIVE_NOWRAP_W40),
        ("active_only_s1_w80", Variant { only: Some(S1), ..Variant::new(n, 80) }, GOLDEN_ACTIVE_ONLY_S1_W80),
    ];
    for (name, v, want) in cases {
        assert_text(name, &render_variant(&g, v), want);
    }
}

#[test]
fn golden_no_color_commit() {
    let g = golden_fixture();
    let c = Variant { commit: true, ..Variant::new(Depth::None, 80) };
    let cases: [(&str, Variant, &str); 4] = [
        ("commit_w80", c, GOLDEN_COMMIT_W80),
        ("commit_stat_w80", Variant { stat: true, ..c }, GOLDEN_COMMIT_STAT_W80),
        ("commit_u0_w40", Variant { context: 0, width: 40, ..c }, GOLDEN_COMMIT_U0_W40),
        ("commit_only_s2_w80", Variant { only: Some(S2), ..c }, GOLDEN_COMMIT_ONLY_S2_W80),
    ];
    for (name, v, want) in cases {
        assert_text(name, &render_variant(&g, v), want);
    }
}

fn sgr_re() -> Regex {
    Regex::new("\x1b\\[[0-9;]*m").unwrap()
}

/// A line as (SGR in force, character) per visible character.
fn cells(line: &str) -> Vec<(String, char)> {
    let re = sgr_re();
    let mut out = Vec::new();
    let mut state = String::new();
    let mut pos = 0;
    for m in re.find_iter(line) {
        out.extend(line[pos..m.start()].chars().map(|c| (state.clone(), c)));
        state = if m.as_str() == "\x1b[0m" { String::new() } else { m.as_str().to_string() };
        pos = m.end();
    }
    out.extend(line[pos..].chars().map(|c| (state.clone(), c)));
    out
}

/// The colour bar (ADR 0008 § the parity bar): identical text and structure everywhere;
/// identical SGR everywhere but the code cells of a lexed file's body rows.
fn assert_colour(name: &str, got: &str, want: &[&str]) {
    let re = sgr_re();
    let want_joined = want.join("\n");
    assert_text(&format!("{name} (SGR stripped)"), &re.replace_all(got, ""), &re.replace_all(&want_joined, ""));
    let file_line = Regex::new(r"^  (?:\[\S+\] )?(\S+)\s+(?:create|modify|delete|rename)  ").unwrap();
    let body_row = Regex::new(r"^(?:\s+\d+ │ |\s{10}↳ )").unwrap();
    let mut lexed = false;
    let mut syntax_rows = 0;
    for (i, (g, w)) in got.split('\n').zip(want.iter()).enumerate() {
        let plain = re.replace_all(w, "");
        if plain.is_empty() {
            lexed = false;
        } else if let Some(c) = file_line.captures(&plain) {
            lexed = pygments_has_lexer(&c[1]);
        }
        if lexed && body_row.is_match(&plain) {
            // gutter and sign: the first 12 cells
            let (gc, wc) = (cells(g), cells(w));
            assert_eq!(gc[..12], wc[..12], "{name}: gutter SGR differs at line {}", i + 1);
            syntax_rows += 1;
            continue;
        }
        assert_eq!(g, *w, "{name}: SGR differs at line {}", i + 1);
    }
    assert!(syntax_rows > 0 || name.contains("stat"), "{name}: no syntax rows exercised");
}

#[test]
fn golden_colour() {
    let g = golden_fixture();
    let (tc, c256, c16) = (Depth::Truecolor, Depth::Ansi256, Depth::Ansi16);
    let cases: [(&str, Variant, &[&str]); 6] = [
        ("color_active_truecolor_w80", Variant::new(tc, 80), GOLDEN_COLOR_ACTIVE_TRUECOLOR_W80),
        ("color_active_256_w80", Variant::new(c256, 80), GOLDEN_COLOR_ACTIVE_256_W80),
        ("color_active_16_w40", Variant::new(c16, 40), GOLDEN_COLOR_ACTIVE_16_W40),
        ("color_stat_truecolor_w80", Variant { stat: true, ..Variant::new(tc, 80) }, GOLDEN_COLOR_STAT_TRUECOLOR_W80),
        ("color_commit_truecolor_w80", Variant { commit: true, ..Variant::new(tc, 80) }, GOLDEN_COLOR_COMMIT_TRUECOLOR_W80),
        ("color_commit_16_w80", Variant { commit: true, ..Variant::new(c16, 80) }, GOLDEN_COLOR_COMMIT_16_W80),
    ];
    for (name, v, want) in cases {
        assert_colour(name, &render_variant(&g, v), want);
    }
}

// ── goldens: generated from Python, see the module docs ──────────────────

const GOLDEN_SHORT: &str = "9b7f962";

const GOLDEN_ACTIVE_W80: &str = r##"tt  {ROOT}/tt · no remote

5e6f7a8b  ~ "Polish alpha" · yesterday 11:37
  alpha.py  modify  +7 −3
        │ ~ 1a2b3c4d  ~"Teach alpha to count"
      9 │       return 4
     10 │   def f5():
     11 │       return 5
     12 │ +     # five, counted
     13 │   def f6():
     14 │       return 6
     15 │   def f7():
        ⋮ 
        │ ~ shared  no single session accounts for this hunk · 1a2b3c4d 5e6f7a8b
     17 │   def f8():
     18 │       return 8
     19 │   def f9():
     19 │ −     return 9
     20 │ +     return 9 * 1
     21 │ +     # nine
     22 │   def f10():
     23 │       return 10
     24 │   def f11():
        ⋮ 
        │ ~ unaccounted  part of this hunk is not accounted for by 5e6f7a8b
     30 │   def f14():
     31 │       return 14 * 2
     32 │   def f15():
     31 │ −     return 15
     33 │ +     return 'fifteen'
     34 │   def f16():
     35 │       return 16
     36 │   def f17():
        ⋮ 
     40 │   def f19():
     41 │       return 19
     42 │   def f20():
     41 │ −     return 20
     43 │ +     return 20 + 0
     44 │   def f21():
     45 │       return 21
     46 │   def f22():
     47 │       return 22
     48 │ + X = "abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij         
          ↳ abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij "            
     49 │ + Y =                                                                 
          ↳ "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
          ↳ xxxxxxxxxxxxxxxxxxxxxxx"                                            

  gamma.txt  modify  +2 −2
        │ ~ unaccounted  no session's edits account for this hunk
      1 │   first
      2 │ − second
      3 │ − third
      2 │ + second      col
      3 │ + third é 漢字

1a2b3c4d  ~ "Teach alpha to count" · yesterday 11:07
  ~ Teach alpha to count properly  (stale)
  beta.py  modify  +1 −1
      1 │   import os
      2 │   
      3 │ − VALUE = 1
      3 │ + VALUE = 2

  epsilon.py  create  +2
      1 │ + def eps():
      2 │ +     return 'e'

unattributed  no session explains these changes
  delta.py  modify  +1 −1
      1 │   A = 1
      2 │ − B = 2
      2 │ + B = 3

  blob.bin  create  binary

  newdir/  create  untracked directory — nothing here is tracked yet

  zeta.md  create  +3
      1 │ + # zeta
      2 │ + 
      3 │ + notes"##;

const GOLDEN_ACTIVE_W40: &str = r##"tt  {ROOT}/tt · no remote

5e6f7a8b  ~ "Polish alpha" · yesterday 11:37
  alpha.py  modify  +7 −3
        │ ~ 1a2b3c4d  ~"Teach alpha to count"
      9 │       return 4
     10 │   def f5():
     11 │       return 5
     12 │ +     # five, counted
     13 │   def f6():
     14 │       return 6
     15 │   def f7():
        ⋮ 
        │ ~ shared  no single session accounts for this hunk · 1a2b3c4d 5e6f7a8b
     17 │   def f8():
     18 │       return 8
     19 │   def f9():
     19 │ −     return 9
     20 │ +     return 9 * 1
     21 │ +     # nine
     22 │   def f10():
     23 │       return 10
     24 │   def f11():
        ⋮ 
        │ ~ unaccounted  part of this hunk is not accounted for by 5e6f7a8b
     30 │   def f14():
     31 │       return 14 * 2
     32 │   def f15():
     31 │ −     return 15
     33 │ +     return 'fifteen'
     34 │   def f16():
     35 │       return 16
     36 │   def f17():
        ⋮ 
     40 │   def f19():
     41 │       return 19
     42 │   def f20():
     41 │ −     return 20
     43 │ +     return 20 + 0
     44 │   def f21():
     45 │       return 21
     46 │   def f22():
     47 │       return 22
     48 │ + X = "abcdefghij abcdefghij  
          ↳ abcdefghij abcdefghij       
          ↳ abcdefghij abcdefghij       
          ↳ abcdefghij abcdefghij       
          ↳ abcdefghij abcdefghij "     
     49 │ + Y =                         
          ↳ "xxxxxxxxxxxxxxxxxxxxxxxxxxx
          ↳ xxxxxxxxxxxxxxxxxxxxxxxxxxxx
          ↳ xxxxxxxxxxxxxxxxxxxxxxxxxxxx
          ↳ xxxxxxx"                    

  gamma.txt  modify  +2 −2
        │ ~ unaccounted  no session's edits account for this hunk
      1 │   first
      2 │ − second
      3 │ − third
      2 │ + second      col
      3 │ + third é 漢字

1a2b3c4d  ~ "Teach alpha to count" · yesterday 11:07
  ~ Teach alpha to count properly  (stale)
  beta.py  modify  +1 −1
      1 │   import os
      2 │   
      3 │ − VALUE = 1
      3 │ + VALUE = 2

  epsilon.py  create  +2
      1 │ + def eps():
      2 │ +     return 'e'

unattributed  no session explains these changes
  delta.py  modify  +1 −1
      1 │   A = 1
      2 │ − B = 2
      2 │ + B = 3

  blob.bin  create  binary

  newdir/  create  untracked directory — nothing here is tracked yet

  zeta.md  create  +3
      1 │ + # zeta
      2 │ + 
      3 │ + notes"##;

const GOLDEN_ACTIVE_W120: &str = r##"tt  {ROOT}/tt · no remote

5e6f7a8b  ~ "Polish alpha" · yesterday 11:37
  alpha.py  modify  +7 −3
        │ ~ 1a2b3c4d  ~"Teach alpha to count"
      9 │       return 4
     10 │   def f5():
     11 │       return 5
     12 │ +     # five, counted
     13 │   def f6():
     14 │       return 6
     15 │   def f7():
        ⋮ 
        │ ~ shared  no single session accounts for this hunk · 1a2b3c4d 5e6f7a8b
     17 │   def f8():
     18 │       return 8
     19 │   def f9():
     19 │ −     return 9
     20 │ +     return 9 * 1
     21 │ +     # nine
     22 │   def f10():
     23 │       return 10
     24 │   def f11():
        ⋮ 
        │ ~ unaccounted  part of this hunk is not accounted for by 5e6f7a8b
     30 │   def f14():
     31 │       return 14 * 2
     32 │   def f15():
     31 │ −     return 15
     33 │ +     return 'fifteen'
     34 │   def f16():
     35 │       return 16
     36 │   def f17():
        ⋮ 
     40 │   def f19():
     41 │       return 19
     42 │   def f20():
     41 │ −     return 20
     43 │ +     return 20 + 0
     44 │   def f21():
     45 │       return 21
     46 │   def f22():
     47 │       return 22
     48 │ + X = "abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij     
          ↳ abcdefghij "                                                                                                
     49 │ + Y = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"

  gamma.txt  modify  +2 −2
        │ ~ unaccounted  no session's edits account for this hunk
      1 │   first
      2 │ − second
      3 │ − third
      2 │ + second      col
      3 │ + third é 漢字

1a2b3c4d  ~ "Teach alpha to count" · yesterday 11:07
  ~ Teach alpha to count properly  (stale)
  beta.py  modify  +1 −1
      1 │   import os
      2 │   
      3 │ − VALUE = 1
      3 │ + VALUE = 2

  epsilon.py  create  +2
      1 │ + def eps():
      2 │ +     return 'e'

unattributed  no session explains these changes
  delta.py  modify  +1 −1
      1 │   A = 1
      2 │ − B = 2
      2 │ + B = 3

  blob.bin  create  binary

  newdir/  create  untracked directory — nothing here is tracked yet

  zeta.md  create  +3
      1 │ + # zeta
      2 │ + 
      3 │ + notes"##;

const GOLDEN_ACTIVE_W200: &str = r##"tt  {ROOT}/tt · no remote

5e6f7a8b  ~ "Polish alpha" · yesterday 11:37
  alpha.py  modify  +7 −3
        │ ~ 1a2b3c4d  ~"Teach alpha to count"
      9 │       return 4
     10 │   def f5():
     11 │       return 5
     12 │ +     # five, counted
     13 │   def f6():
     14 │       return 6
     15 │   def f7():
        ⋮ 
        │ ~ shared  no single session accounts for this hunk · 1a2b3c4d 5e6f7a8b
     17 │   def f8():
     18 │       return 8
     19 │   def f9():
     19 │ −     return 9
     20 │ +     return 9 * 1
     21 │ +     # nine
     22 │   def f10():
     23 │       return 10
     24 │   def f11():
        ⋮ 
        │ ~ unaccounted  part of this hunk is not accounted for by 5e6f7a8b
     30 │   def f14():
     31 │       return 14 * 2
     32 │   def f15():
     31 │ −     return 15
     33 │ +     return 'fifteen'
     34 │   def f16():
     35 │       return 16
     36 │   def f17():
        ⋮ 
     40 │   def f19():
     41 │       return 19
     42 │   def f20():
     41 │ −     return 20
     43 │ +     return 20 + 0
     44 │   def f21():
     45 │       return 21
     46 │   def f22():
     47 │       return 22
     48 │ + X = "abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij "
     49 │ + Y = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"

  gamma.txt  modify  +2 −2
        │ ~ unaccounted  no session's edits account for this hunk
      1 │   first
      2 │ − second
      3 │ − third
      2 │ + second      col
      3 │ + third é 漢字

1a2b3c4d  ~ "Teach alpha to count" · yesterday 11:07
  ~ Teach alpha to count properly  (stale)
  beta.py  modify  +1 −1
      1 │   import os
      2 │   
      3 │ − VALUE = 1
      3 │ + VALUE = 2

  epsilon.py  create  +2
      1 │ + def eps():
      2 │ +     return 'e'

unattributed  no session explains these changes
  delta.py  modify  +1 −1
      1 │   A = 1
      2 │ − B = 2
      2 │ + B = 3

  blob.bin  create  binary

  newdir/  create  untracked directory — nothing here is tracked yet

  zeta.md  create  +3
      1 │ + # zeta
      2 │ + 
      3 │ + notes"##;

const GOLDEN_ACTIVE_STAT_W80: &str = r##"tt  {ROOT}/tt · no remote

5e6f7a8b  ~ "Polish alpha" · yesterday 11:37
  alpha.py   modify  +7 −3   ~ 1 shared · 1 unaccounted · 1a2b3c4d
  gamma.txt  modify  +2 −2   ~ 1 unaccounted

1a2b3c4d  ~ "Teach alpha to count" · yesterday 11:07
  ~ Teach alpha to count properly  (stale)
  beta.py     modify  +1 −1
  epsilon.py  create  +2

unattributed  no session explains these changes
  delta.py  modify  +1 −1
  blob.bin  create  binary
  newdir/   create  untracked directory — nothing here is tracked yet
  zeta.md   create  +3"##;

const GOLDEN_ACTIVE_U0_W80: &str = r##"tt  {ROOT}/tt · no remote

5e6f7a8b  ~ "Polish alpha" · yesterday 11:37
  alpha.py  modify  +7 −3
        │ ~ 1a2b3c4d  ~"Teach alpha to count"
     12 │ +     # five, counted
        ⋮ 
        │ ~ shared  no single session accounts for this hunk · 1a2b3c4d 5e6f7a8b
     19 │ −     return 9
     20 │ +     return 9 * 1
     21 │ +     # nine
        ⋮ 
        │ ~ unaccounted  part of this hunk is not accounted for by 5e6f7a8b
     31 │ −     return 15
     33 │ +     return 'fifteen'
        ⋮ 
     41 │ −     return 20
     43 │ +     return 20 + 0
        ⋮ 
     48 │ + X = "abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij         
          ↳ abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij "            
     49 │ + Y =                                                                 
          ↳ "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
          ↳ xxxxxxxxxxxxxxxxxxxxxxx"                                            

  gamma.txt  modify  +2 −2
        │ ~ unaccounted  no session's edits account for this hunk
      2 │ − second
      3 │ − third
      2 │ + second      col
      3 │ + third é 漢字

1a2b3c4d  ~ "Teach alpha to count" · yesterday 11:07
  ~ Teach alpha to count properly  (stale)
  beta.py  modify  +1 −1
      3 │ − VALUE = 1
      3 │ + VALUE = 2

  epsilon.py  create  +2
      1 │ + def eps():
      2 │ +     return 'e'

unattributed  no session explains these changes
  delta.py  modify  +1 −1
      2 │ − B = 2
      2 │ + B = 3

  blob.bin  create  binary

  newdir/  create  untracked directory — nothing here is tracked yet

  zeta.md  create  +3
      1 │ + # zeta
      2 │ + 
      3 │ + notes"##;

const GOLDEN_ACTIVE_U10_W80: &str = r##"tt  {ROOT}/tt · no remote

5e6f7a8b  ~ "Polish alpha" · yesterday 11:37
  alpha.py  modify  +7 −3
        │ ~ unaccounted  part of this hunk is not accounted for by 1a2b3c4d 5e6f7a8b
      2 │       return 1
      3 │   def f2():
      4 │       return 20
      5 │       # twenty
      6 │   def f3():
      7 │       return 3
      8 │   def f4():
      9 │       return 4
     10 │   def f5():
     11 │       return 5
     12 │ +     # five, counted
     13 │   def f6():
     14 │       return 6
     15 │   def f7():
     16 │       return 7
     17 │   def f8():
     18 │       return 8
     19 │   def f9():
     19 │ −     return 9
     20 │ +     return 9 * 1
     21 │ +     # nine
     22 │   def f10():
     23 │       return 10
     24 │   def f11():
     25 │       return 11
     26 │   def f12():
     27 │       return 12
     28 │   def f13():
     29 │       return 13
     30 │   def f14():
     31 │       return 14 * 2
     32 │   def f15():
     31 │ −     return 15
     33 │ +     return 'fifteen'
     34 │   def f16():
     35 │       return 16
     36 │   def f17():
     37 │       return 17
     38 │   def f18():
     39 │       return 18
     40 │   def f19():
     41 │       return 19
     42 │   def f20():
     41 │ −     return 20
     43 │ +     return 20 + 0
     44 │   def f21():
     45 │       return 21
     46 │   def f22():
     47 │       return 22
     48 │ + X = "abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij         
          ↳ abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij "            
     49 │ + Y =                                                                 
          ↳ "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
          ↳ xxxxxxxxxxxxxxxxxxxxxxx"                                            

  gamma.txt  modify  +2 −2
        │ ~ unaccounted  no session's edits account for this hunk
      1 │   first
      2 │ − second
      3 │ − third
      2 │ + second      col
      3 │ + third é 漢字

1a2b3c4d  ~ "Teach alpha to count" · yesterday 11:07
  ~ Teach alpha to count properly  (stale)
  beta.py  modify  +1 −1
      1 │   import os
      2 │   
      3 │ − VALUE = 1
      3 │ + VALUE = 2

  epsilon.py  create  +2
      1 │ + def eps():
      2 │ +     return 'e'

unattributed  no session explains these changes
  delta.py  modify  +1 −1
      1 │   A = 1
      2 │ − B = 2
      2 │ + B = 3

  blob.bin  create  binary

  newdir/  create  untracked directory — nothing here is tracked yet

  zeta.md  create  +3
      1 │ + # zeta
      2 │ + 
      3 │ + notes"##;

const GOLDEN_ACTIVE_NOWRAP_W40: &str = r##"tt  {ROOT}/tt · no remote

5e6f7a8b  ~ "Polish alpha" · yesterday 11:37
  alpha.py  modify  +7 −3
        │ ~ 1a2b3c4d  ~"Teach alpha to count"
      9 │       return 4
     10 │   def f5():
     11 │       return 5
     12 │ +     # five, counted
     13 │   def f6():
     14 │       return 6
     15 │   def f7():
        ⋮ 
        │ ~ shared  no single session accounts for this hunk · 1a2b3c4d 5e6f7a8b
     17 │   def f8():
     18 │       return 8
     19 │   def f9():
     19 │ −     return 9
     20 │ +     return 9 * 1
     21 │ +     # nine
     22 │   def f10():
     23 │       return 10
     24 │   def f11():
        ⋮ 
        │ ~ unaccounted  part of this hunk is not accounted for by 5e6f7a8b
     30 │   def f14():
     31 │       return 14 * 2
     32 │   def f15():
     31 │ −     return 15
     33 │ +     return 'fifteen'
     34 │   def f16():
     35 │       return 16
     36 │   def f17():
        ⋮ 
     40 │   def f19():
     41 │       return 19
     42 │   def f20():
     41 │ −     return 20
     43 │ +     return 20 + 0
     44 │   def f21():
     45 │       return 21
     46 │   def f22():
     47 │       return 22
     48 │ + X = "abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij abcdefghij "
     49 │ + Y = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"

  gamma.txt  modify  +2 −2
        │ ~ unaccounted  no session's edits account for this hunk
      1 │   first
      2 │ − second
      3 │ − third
      2 │ + second      col
      3 │ + third é 漢字

1a2b3c4d  ~ "Teach alpha to count" · yesterday 11:07
  ~ Teach alpha to count properly  (stale)
  beta.py  modify  +1 −1
      1 │   import os
      2 │   
      3 │ − VALUE = 1
      3 │ + VALUE = 2

  epsilon.py  create  +2
      1 │ + def eps():
      2 │ +     return 'e'

unattributed  no session explains these changes
  delta.py  modify  +1 −1
      1 │   A = 1
      2 │ − B = 2
      2 │ + B = 3

  blob.bin  create  binary

  newdir/  create  untracked directory — nothing here is tracked yet

  zeta.md  create  +3
      1 │ + # zeta
      2 │ + 
      3 │ + notes"##;

const GOLDEN_ACTIVE_ONLY_S1_W80: &str = r##"tt  {ROOT}/tt · no remote

filtered to session 1a2b3c4d  — hunks this session accounts for, in this repo only

5e6f7a8b  ~ "Polish alpha" · yesterday 11:37
  alpha.py  modify  +3 −1
        │ ~ 1a2b3c4d  ~"Teach alpha to count"
      9 │       return 4
     10 │   def f5():
     11 │       return 5
     12 │ +     # five, counted
     13 │   def f6():
     14 │       return 6
     15 │   def f7():
        ⋮ 
        │ ~ shared  no single session accounts for this hunk · 1a2b3c4d 5e6f7a8b
     17 │   def f8():
     18 │       return 8
     19 │   def f9():
     19 │ −     return 9
     20 │ +     return 9 * 1
     21 │ +     # nine
     22 │   def f10():
     23 │       return 10
     24 │   def f11():

1a2b3c4d  ~ "Teach alpha to count" · yesterday 11:07
  ~ Teach alpha to count properly  (stale)
  beta.py  modify  +1 −1
      1 │   import os
      2 │   
      3 │ − VALUE = 1
      3 │ + VALUE = 2

  epsilon.py  create  +2
      1 │ + def eps():
      2 │ +     return 'e'

unattributed  no session explains these changes
  blob.bin  create  binary

  newdir/  create  untracked directory — nothing here is tracked yet"##;

const GOLDEN_COMMIT_W80: &str = r##"tt  {ROOT}/tt · no remote

commit @9b7f962  Teach alpha to count
  yesterday 12:00 · Standup Tests
  exact  logged by 1a2b3c4d

  alpha.py  modify  +3 −2
        │ ~ 1a2b3c4d  ~"Teach alpha to count"
      1 │   def f1():
      2 │       return 1
      3 │   def f2():
      4 │ −     return 2
      4 │ +     return 20
      5 │ +     # twenty
      6 │   def f3():
      7 │       return 3
      8 │   def f4():
        ⋮ 
        │ ~ 5e6f7a8b  ~"Polish alpha"
     26 │   def f13():
     27 │       return 13
     28 │   def f14():
     28 │ −     return 14
     29 │ +     return 14 * 2
     30 │   def f15():
     31 │       return 15
     32 │   def f16():

  data.bin  modify  binary

  doomed.txt  delete  +0 −2
        │ ~ unattributed  no session ever touched this path
      1 │ − going
      2 │ − away

  new_name.py  rename  +0"##;

const GOLDEN_COMMIT_STAT_W80: &str = r##"tt  {ROOT}/tt · no remote

commit @9b7f962  Teach alpha to count
  yesterday 12:00 · Standup Tests
  exact  logged by 1a2b3c4d

  alpha.py     modify  +3 −2   ~ 1a2b3c4d 5e6f7a8b
  data.bin     modify  binary
  doomed.txt   delete  +0 −2
  new_name.py  rename  +0"##;

const GOLDEN_COMMIT_U0_W40: &str = r##"tt  {ROOT}/tt · no remote

commit @9b7f962  Teach alpha to count
  yesterday 12:00 · Standup Tests
  exact  logged by 1a2b3c4d

  alpha.py  modify  +3 −2
        │ ~ 1a2b3c4d  ~"Teach alpha to count"
      4 │ −     return 2
      4 │ +     return 20
      5 │ +     # twenty
        ⋮ 
        │ ~ 5e6f7a8b  ~"Polish alpha"
     28 │ −     return 14
     29 │ +     return 14 * 2

  data.bin  modify  binary

  doomed.txt  delete  +0 −2
        │ ~ unattributed  no session ever touched this path
      1 │ − going
      2 │ − away

  new_name.py  rename  +0"##;

const GOLDEN_COMMIT_ONLY_S2_W80: &str = r##"tt  {ROOT}/tt · no remote

filtered to session 5e6f7a8b  — hunks this session accounts for, in this repo only

commit @9b7f962  Teach alpha to count
  yesterday 12:00 · Standup Tests
  exact  logged by 1a2b3c4d

  alpha.py  modify  +1 −1
        │ ~ 5e6f7a8b  ~"Polish alpha"
     26 │   def f13():
     27 │       return 13
     28 │   def f14():
     28 │ −     return 14
     29 │ +     return 14 * 2
     30 │   def f15():
     31 │       return 15
     32 │   def f16():

  data.bin  modify  binary"##;

const GOLDEN_COLOR_ACTIVE_TRUECOLOR_W80: &[&str] = &[
    "\x1b[1;38;2;214;219;227mtt\x1b[0m\x1b[1;38;2;138;147;162m  {ROOT}/tt\x1b[0m\x1b[1;38;2;99;109;124m · no remote\x1b[0m",
    "",
    "\x1b[38;2;86;212;232m5e6f7a8b\x1b[0m\x1b[3;38;2;199;169;107m  ~ \"Polish alpha\"\x1b[0m\x1b[38;2;138;147;162m · yesterday 11:37\x1b[0m",
    "  \x1b[1;38;2;220;227;236malpha\x1b[0m\x1b[38;2;111;168;184m.py\x1b[0m  \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;111;207;124m+7\x1b[0m\x1b[38;2;240;113;120m −3\x1b[0m",
    "       \x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;3;38;2;199;169;107m~ \x1b[0m\x1b[1;3;38;2;86;212;232m1a2b3c4d\x1b[0m\x1b[1;3;38;2;199;169;107m  ~\"Teach alpha to count\"\x1b[0m",
    "  \x1b[38;2;99;109;124m    9\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m4\x1b[0m",
    "  \x1b[38;2;99;109;124m   10\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf5\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m   11\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m5\x1b[0m",
    "  \x1b[38;2;138;147;162m   12\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;149;144;119m# five, counted\x1b[0m",
    "  \x1b[38;2;99;109;124m   13\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf6\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m   14\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m6\x1b[0m",
    "  \x1b[38;2;99;109;124m   15\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf7\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "       \x1b[38;2;99;109;124m ⋮ \x1b[0m",
    "       \x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;3;38;2;199;169;107m~ shared\x1b[0m\x1b[1;3;38;2;199;169;107m  no single session accounts for this hunk · \x1b[0m\x1b[1;3;38;2;86;212;232m1a2b3c4d\x1b[0m\x1b[1;3;38;2;138;147;162m \x1b[0m\x1b[1;3;38;2;86;212;232m5e6f7a8b\x1b[0m",
    "  \x1b[38;2;99;109;124m   17\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf8\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m   18\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m8\x1b[0m",
    "  \x1b[38;2;99;109;124m   19\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf9\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;138;147;162m   19\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m    \x1b[0m\x1b[38;2;102;217;239;48;2;41;26;30mreturn\x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m \x1b[0m\x1b[38;2;174;129;255;48;2;41;26;30m9\x1b[0m\x1b[48;2;41;26;30m                                                        \x1b[0m",
    "  \x1b[38;2;138;147;162m   20\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m9\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m*\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m1\x1b[0m",
    "  \x1b[38;2;138;147;162m   21\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;149;144;119m# nine\x1b[0m",
    "  \x1b[38;2;99;109;124m   22\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf10\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m   23\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m10\x1b[0m",
    "  \x1b[38;2;99;109;124m   24\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf11\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "       \x1b[38;2;99;109;124m ⋮ \x1b[0m",
    "       \x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;3;38;2;199;169;107m~ unaccounted\x1b[0m\x1b[1;3;38;2;199;169;107m  part of this hunk is not accounted for by \x1b[0m\x1b[1;3;38;2;86;212;232m5e6f7a8b\x1b[0m",
    "  \x1b[38;2;99;109;124m   30\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf14\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m   31\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m14\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m*\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m2\x1b[0m",
    "  \x1b[38;2;99;109;124m   32\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf15\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;138;147;162m   31\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m    \x1b[0m\x1b[38;2;102;217;239;48;2;41;26;30mreturn\x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m \x1b[0m\x1b[38;2;174;129;255;48;2;41;26;30m15\x1b[0m\x1b[48;2;41;26;30m                                                       \x1b[0m",
    "  \x1b[38;2;138;147;162m   33\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;230;219;116m'\x1b[0m\x1b[38;2;230;219;116mfifteen\x1b[0m\x1b[38;2;230;219;116m'\x1b[0m",
    "  \x1b[38;2;99;109;124m   34\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf16\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m   35\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m16\x1b[0m",
    "  \x1b[38;2;99;109;124m   36\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf17\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "       \x1b[38;2;99;109;124m ⋮ \x1b[0m",
    "  \x1b[38;2;99;109;124m   40\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf19\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m   41\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m19\x1b[0m",
    "  \x1b[38;2;99;109;124m   42\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf20\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;138;147;162m   41\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m    \x1b[0m\x1b[38;2;102;217;239;48;2;41;26;30mreturn\x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m \x1b[0m\x1b[38;2;174;129;255;48;2;41;26;30m20\x1b[0m\x1b[48;2;41;26;30m                                                       \x1b[0m",
    "  \x1b[38;2;138;147;162m   43\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m20\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m+\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m0\x1b[0m",
    "  \x1b[38;2;99;109;124m   44\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf21\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m   45\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m21\x1b[0m",
    "  \x1b[38;2;99;109;124m   46\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf22\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m   47\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m22\x1b[0m",
    "  \x1b[38;2;138;147;162m   48\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242mX\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m\x1b[38;2;230;219;116mabcdefghij abcdefghij abcdefghij abcdefghij abcdefghij \x1b[0m        ",
    "          \x1b[38;2;99;109;124m↳ \x1b[0m\x1b[38;2;230;219;116mabcdefghij abcdefghij abcdefghij abcdefghij abcdefghij \x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m            ",
    "  \x1b[38;2;138;147;162m   49\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242mY\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m                                                                ",
    "          \x1b[38;2;99;109;124m↳ \x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m\x1b[38;2;230;219;116mxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\x1b[0m",
    "          \x1b[38;2;99;109;124m↳ \x1b[0m\x1b[38;2;230;219;116mxxxxxxxxxxxxxxxxxxxxxxx\x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m                                            ",
    "",
    "  \x1b[1;38;2;220;227;236mgamma\x1b[0m\x1b[38;2;111;168;184m.txt\x1b[0m  \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;111;207;124m+2\x1b[0m\x1b[38;2;240;113;120m −2\x1b[0m",
    "       \x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;3;38;2;199;169;107m~ unaccounted\x1b[0m\x1b[1;3;38;2;199;169;107m  no session's edits account for this hunk\x1b[0m",
    "  \x1b[38;2;99;109;124m    1\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242mfirst\x1b[0m",
    "  \x1b[38;2;138;147;162m    2\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30msecond\x1b[0m\x1b[48;2;41;26;30m                                                              \x1b[0m",
    "  \x1b[38;2;138;147;162m    3\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30mthird\x1b[0m\x1b[48;2;41;26;30m                                                               \x1b[0m",
    "  \x1b[38;2;138;147;162m    2\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242msecond      \x1b[0m\x1b[38;2;248;248;242mcol\x1b[0m",
    "  \x1b[38;2;138;147;162m    3\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242mthird é 漢字\x1b[0m",
    "",
    "\x1b[38;2;86;212;232m1a2b3c4d\x1b[0m\x1b[3;38;2;199;169;107m  ~ \"Teach alpha to count\"\x1b[0m\x1b[38;2;138;147;162m · yesterday 11:07\x1b[0m",
    "\x1b[1;3;38;2;199;169;107m  ~ \x1b[0m\x1b[1;3;38;2;199;169;107mTeach alpha to count properly\x1b[0m\x1b[1;3;38;2;99;109;124m  (stale)\x1b[0m",
    "  \x1b[1;38;2;220;227;236mbeta\x1b[0m\x1b[38;2;111;168;184m.py\x1b[0m  \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;111;207;124m+1\x1b[0m\x1b[38;2;240;113;120m −1\x1b[0m",
    "  \x1b[38;2;99;109;124m    1\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;255;70;137mimport\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;248;248;242mos\x1b[0m",
    "  \x1b[38;2;99;109;124m    2\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  ",
    "  \x1b[38;2;138;147;162m    3\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30mVALUE\x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m \x1b[0m\x1b[38;2;255;70;137;48;2;41;26;30m=\x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m \x1b[0m\x1b[38;2;174;129;255;48;2;41;26;30m1\x1b[0m\x1b[48;2;41;26;30m                                                           \x1b[0m",
    "  \x1b[38;2;138;147;162m    3\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242mVALUE\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m2\x1b[0m",
    "",
    "  \x1b[1;38;2;220;227;236mepsilon\x1b[0m\x1b[38;2;111;168;184m.py\x1b[0m  \x1b[38;2;138;147;162mcreate  \x1b[0m\x1b[38;2;111;207;124m+2\x1b[0m",
    "  \x1b[38;2;138;147;162m    1\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46meps\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;138;147;162m    2\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;230;219;116m'\x1b[0m\x1b[38;2;230;219;116me\x1b[0m\x1b[38;2;230;219;116m'\x1b[0m",
    "",
    "\x1b[1;3;38;2;199;169;107munattributed\x1b[0m\x1b[1;3;38;2;199;169;107m  no session explains these changes\x1b[0m",
    "  \x1b[1;38;2;220;227;236mdelta\x1b[0m\x1b[38;2;111;168;184m.py\x1b[0m  \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;111;207;124m+1\x1b[0m\x1b[38;2;240;113;120m −1\x1b[0m",
    "  \x1b[38;2;99;109;124m    1\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242mA\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m1\x1b[0m",
    "  \x1b[38;2;138;147;162m    2\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30mB\x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m \x1b[0m\x1b[38;2;255;70;137;48;2;41;26;30m=\x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m \x1b[0m\x1b[38;2;174;129;255;48;2;41;26;30m2\x1b[0m\x1b[48;2;41;26;30m                                                               \x1b[0m",
    "  \x1b[38;2;138;147;162m    2\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242mB\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m3\x1b[0m",
    "",
    "  \x1b[1;38;2;220;227;236mblob\x1b[0m\x1b[38;2;111;168;184m.bin\x1b[0m  \x1b[38;2;138;147;162mcreate  \x1b[0m\x1b[38;2;99;109;124mbinary\x1b[0m",
    "",
    "  \x1b[38;2;138;147;162mnewdir/\x1b[0m  \x1b[38;2;138;147;162mcreate  \x1b[0m\x1b[38;2;99;109;124muntracked directory — nothing here is tracked yet\x1b[0m",
    "",
    "  \x1b[1;38;2;220;227;236mzeta\x1b[0m\x1b[38;2;111;168;184m.md\x1b[0m  \x1b[38;2;138;147;162mcreate  \x1b[0m\x1b[38;2;111;207;124m+3\x1b[0m",
    "  \x1b[38;2;138;147;162m    1\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242m# zeta\x1b[0m",
    "  \x1b[38;2;138;147;162m    2\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m",
    "  \x1b[38;2;138;147;162m    3\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242mnotes\x1b[0m",
];

const GOLDEN_COLOR_ACTIVE_256_W80: &[&str] = &[
    "\x1b[1;38;5;253mtt\x1b[0m\x1b[1;38;5;246m  {ROOT}/tt\x1b[0m\x1b[1;38;5;242m · no remote\x1b[0m",
    "",
    "\x1b[38;5;80m5e6f7a8b\x1b[0m\x1b[3;38;5;179m  ~ \"Polish alpha\"\x1b[0m\x1b[38;5;246m · yesterday 11:37\x1b[0m",
    "  \x1b[1;38;5;254malpha\x1b[0m\x1b[38;5;109m.py\x1b[0m  \x1b[38;5;246mmodify  \x1b[0m\x1b[38;5;114m+7\x1b[0m\x1b[38;5;210m −3\x1b[0m",
    "       \x1b[38;5;242m │ \x1b[0m\x1b[1;3;38;5;179m~ \x1b[0m\x1b[1;3;38;5;80m1a2b3c4d\x1b[0m\x1b[1;3;38;5;179m  ~\"Teach alpha to count\"\x1b[0m",
    "  \x1b[38;5;242m    9\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m4\x1b[0m",
    "  \x1b[38;5;242m   10\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf5\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;242m   11\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m5\x1b[0m",
    "  \x1b[38;5;246m   12\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;149;144;119m# five, counted\x1b[0m",
    "  \x1b[38;5;242m   13\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf6\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;242m   14\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m6\x1b[0m",
    "  \x1b[38;5;242m   15\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf7\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "       \x1b[38;5;242m ⋮ \x1b[0m",
    "       \x1b[38;5;242m │ \x1b[0m\x1b[1;3;38;5;179m~ shared\x1b[0m\x1b[1;3;38;5;179m  no single session accounts for this hunk · \x1b[0m\x1b[1;3;38;5;80m1a2b3c4d\x1b[0m\x1b[1;3;38;5;246m \x1b[0m\x1b[1;3;38;5;80m5e6f7a8b\x1b[0m",
    "  \x1b[38;5;242m   17\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf8\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;242m   18\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m8\x1b[0m",
    "  \x1b[38;5;242m   19\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf9\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;246m   19\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;210;48;5;52m− \x1b[0m\x1b[38;5;231;48;5;52m    \x1b[0m\x1b[38;5;81;48;5;52mreturn\x1b[0m\x1b[38;5;231;48;5;52m \x1b[0m\x1b[38;5;141;48;5;52m9\x1b[0m\x1b[48;5;52m                                                        \x1b[0m",
    "  \x1b[38;5;246m   20\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m9\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m*\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m1\x1b[0m",
    "  \x1b[38;5;246m   21\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;149;144;119m# nine\x1b[0m",
    "  \x1b[38;5;242m   22\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf10\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;242m   23\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m10\x1b[0m",
    "  \x1b[38;5;242m   24\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf11\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "       \x1b[38;5;242m ⋮ \x1b[0m",
    "       \x1b[38;5;242m │ \x1b[0m\x1b[1;3;38;5;179m~ unaccounted\x1b[0m\x1b[1;3;38;5;179m  part of this hunk is not accounted for by \x1b[0m\x1b[1;3;38;5;80m5e6f7a8b\x1b[0m",
    "  \x1b[38;5;242m   30\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf14\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;242m   31\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m14\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m*\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m2\x1b[0m",
    "  \x1b[38;5;242m   32\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf15\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;246m   31\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;210;48;5;52m− \x1b[0m\x1b[38;5;231;48;5;52m    \x1b[0m\x1b[38;5;81;48;5;52mreturn\x1b[0m\x1b[38;5;231;48;5;52m \x1b[0m\x1b[38;5;141;48;5;52m15\x1b[0m\x1b[48;5;52m                                                       \x1b[0m",
    "  \x1b[38;5;246m   33\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;230;219;116m'\x1b[0m\x1b[38;2;230;219;116mfifteen\x1b[0m\x1b[38;2;230;219;116m'\x1b[0m",
    "  \x1b[38;5;242m   34\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf16\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;242m   35\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m16\x1b[0m",
    "  \x1b[38;5;242m   36\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf17\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "       \x1b[38;5;242m ⋮ \x1b[0m",
    "  \x1b[38;5;242m   40\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf19\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;242m   41\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m19\x1b[0m",
    "  \x1b[38;5;242m   42\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf20\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;246m   41\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;210;48;5;52m− \x1b[0m\x1b[38;5;231;48;5;52m    \x1b[0m\x1b[38;5;81;48;5;52mreturn\x1b[0m\x1b[38;5;231;48;5;52m \x1b[0m\x1b[38;5;141;48;5;52m20\x1b[0m\x1b[48;5;52m                                                       \x1b[0m",
    "  \x1b[38;5;246m   43\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m20\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m+\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m0\x1b[0m",
    "  \x1b[38;5;242m   44\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf21\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;242m   45\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m21\x1b[0m",
    "  \x1b[38;5;242m   46\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf22\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;242m   47\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m22\x1b[0m",
    "  \x1b[38;5;246m   48\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242mX\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m\x1b[38;2;230;219;116mabcdefghij abcdefghij abcdefghij abcdefghij abcdefghij \x1b[0m        ",
    "          \x1b[38;5;242m↳ \x1b[0m\x1b[38;2;230;219;116mabcdefghij abcdefghij abcdefghij abcdefghij abcdefghij \x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m            ",
    "  \x1b[38;5;246m   49\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242mY\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m                                                                ",
    "          \x1b[38;5;242m↳ \x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m\x1b[38;2;230;219;116mxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\x1b[0m",
    "          \x1b[38;5;242m↳ \x1b[0m\x1b[38;2;230;219;116mxxxxxxxxxxxxxxxxxxxxxxx\x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m                                            ",
    "",
    "  \x1b[1;38;5;254mgamma\x1b[0m\x1b[38;5;109m.txt\x1b[0m  \x1b[38;5;246mmodify  \x1b[0m\x1b[38;5;114m+2\x1b[0m\x1b[38;5;210m −2\x1b[0m",
    "       \x1b[38;5;242m │ \x1b[0m\x1b[1;3;38;5;179m~ unaccounted\x1b[0m\x1b[1;3;38;5;179m  no session's edits account for this hunk\x1b[0m",
    "  \x1b[38;5;242m    1\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242mfirst\x1b[0m",
    "  \x1b[38;5;246m    2\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;210;48;5;52m− \x1b[0m\x1b[38;5;231;48;5;52msecond\x1b[0m\x1b[48;5;52m                                                              \x1b[0m",
    "  \x1b[38;5;246m    3\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;210;48;5;52m− \x1b[0m\x1b[38;5;231;48;5;52mthird\x1b[0m\x1b[48;5;52m                                                               \x1b[0m",
    "  \x1b[38;5;246m    2\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242msecond      \x1b[0m\x1b[38;2;248;248;242mcol\x1b[0m",
    "  \x1b[38;5;246m    3\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242mthird é 漢字\x1b[0m",
    "",
    "\x1b[38;5;80m1a2b3c4d\x1b[0m\x1b[3;38;5;179m  ~ \"Teach alpha to count\"\x1b[0m\x1b[38;5;246m · yesterday 11:07\x1b[0m",
    "\x1b[1;3;38;5;179m  ~ \x1b[0m\x1b[1;3;38;5;179mTeach alpha to count properly\x1b[0m\x1b[1;3;38;5;242m  (stale)\x1b[0m",
    "  \x1b[1;38;5;254mbeta\x1b[0m\x1b[38;5;109m.py\x1b[0m  \x1b[38;5;246mmodify  \x1b[0m\x1b[38;5;114m+1\x1b[0m\x1b[38;5;210m −1\x1b[0m",
    "  \x1b[38;5;242m    1\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;255;70;137mimport\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;248;248;242mos\x1b[0m",
    "  \x1b[38;5;242m    2\x1b[0m\x1b[38;5;242m │ \x1b[0m  ",
    "  \x1b[38;5;246m    3\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;210;48;5;52m− \x1b[0m\x1b[38;5;231;48;5;52mVALUE\x1b[0m\x1b[38;5;231;48;5;52m \x1b[0m\x1b[38;5;204;48;5;52m=\x1b[0m\x1b[38;5;231;48;5;52m \x1b[0m\x1b[38;5;141;48;5;52m1\x1b[0m\x1b[48;5;52m                                                           \x1b[0m",
    "  \x1b[38;5;246m    3\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242mVALUE\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m2\x1b[0m",
    "",
    "  \x1b[1;38;5;254mepsilon\x1b[0m\x1b[38;5;109m.py\x1b[0m  \x1b[38;5;246mcreate  \x1b[0m\x1b[38;5;114m+2\x1b[0m",
    "  \x1b[38;5;246m    1\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46meps\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;5;246m    2\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;230;219;116m'\x1b[0m\x1b[38;2;230;219;116me\x1b[0m\x1b[38;2;230;219;116m'\x1b[0m",
    "",
    "\x1b[1;3;38;5;179munattributed\x1b[0m\x1b[1;3;38;5;179m  no session explains these changes\x1b[0m",
    "  \x1b[1;38;5;254mdelta\x1b[0m\x1b[38;5;109m.py\x1b[0m  \x1b[38;5;246mmodify  \x1b[0m\x1b[38;5;114m+1\x1b[0m\x1b[38;5;210m −1\x1b[0m",
    "  \x1b[38;5;242m    1\x1b[0m\x1b[38;5;242m │ \x1b[0m  \x1b[38;2;248;248;242mA\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m1\x1b[0m",
    "  \x1b[38;5;246m    2\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;210;48;5;52m− \x1b[0m\x1b[38;5;231;48;5;52mB\x1b[0m\x1b[38;5;231;48;5;52m \x1b[0m\x1b[38;5;204;48;5;52m=\x1b[0m\x1b[38;5;231;48;5;52m \x1b[0m\x1b[38;5;141;48;5;52m2\x1b[0m\x1b[48;5;52m                                                               \x1b[0m",
    "  \x1b[38;5;246m    2\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242mB\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m3\x1b[0m",
    "",
    "  \x1b[1;38;5;254mblob\x1b[0m\x1b[38;5;109m.bin\x1b[0m  \x1b[38;5;246mcreate  \x1b[0m\x1b[38;5;242mbinary\x1b[0m",
    "",
    "  \x1b[38;5;246mnewdir/\x1b[0m  \x1b[38;5;246mcreate  \x1b[0m\x1b[38;5;242muntracked directory — nothing here is tracked yet\x1b[0m",
    "",
    "  \x1b[1;38;5;254mzeta\x1b[0m\x1b[38;5;109m.md\x1b[0m  \x1b[38;5;246mcreate  \x1b[0m\x1b[38;5;114m+3\x1b[0m",
    "  \x1b[38;5;246m    1\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242m# zeta\x1b[0m",
    "  \x1b[38;5;246m    2\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m",
    "  \x1b[38;5;246m    3\x1b[0m\x1b[38;5;242m │ \x1b[0m\x1b[1;38;5;114m+ \x1b[0m\x1b[38;2;248;248;242mnotes\x1b[0m",
];

const GOLDEN_COLOR_ACTIVE_16_W40: &[&str] = &[
    "\x1b[1;37mtt\x1b[0m\x1b[1;90m  {ROOT}/tt\x1b[0m\x1b[1;2;90m · no remote\x1b[0m",
    "",
    "\x1b[36m5e6f7a8b\x1b[0m\x1b[3;33m  ~ \"Polish alpha\"\x1b[0m\x1b[90m · yesterday 11:37\x1b[0m",
    "  \x1b[1;37malpha\x1b[0m\x1b[36m.py\x1b[0m  \x1b[90mmodify  \x1b[0m\x1b[32m+7\x1b[0m\x1b[31m −3\x1b[0m",
    "       \x1b[2;90m │ \x1b[0m\x1b[1;3;33m~ \x1b[0m\x1b[1;3;36m1a2b3c4d\x1b[0m\x1b[1;3;33m  ~\"Teach alpha to count\"\x1b[0m",
    "  \x1b[2;90m    9\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m4\x1b[0m",
    "  \x1b[2;90m   10\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf5\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m   11\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m5\x1b[0m",
    "  \x1b[90m   12\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;149;144;119m# five, counted\x1b[0m",
    "  \x1b[2;90m   13\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf6\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m   14\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m6\x1b[0m",
    "  \x1b[2;90m   15\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf7\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "       \x1b[2;90m ⋮ \x1b[0m",
    "       \x1b[2;90m │ \x1b[0m\x1b[1;3;33m~ shared\x1b[0m\x1b[1;3;33m  no single session accounts for this hunk · \x1b[0m\x1b[1;3;36m1a2b3c4d\x1b[0m\x1b[1;3;90m \x1b[0m\x1b[1;3;36m5e6f7a8b\x1b[0m",
    "  \x1b[2;90m   17\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf8\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m   18\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m8\x1b[0m",
    "  \x1b[2;90m   19\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf9\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[90m   19\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;31m− \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m9\x1b[0m",
    "  \x1b[90m   20\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m9\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m*\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m1\x1b[0m",
    "  \x1b[90m   21\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;149;144;119m# nine\x1b[0m",
    "  \x1b[2;90m   22\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf10\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m   23\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m10\x1b[0m",
    "  \x1b[2;90m   24\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf11\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "       \x1b[2;90m ⋮ \x1b[0m",
    "       \x1b[2;90m │ \x1b[0m\x1b[1;3;33m~ unaccounted\x1b[0m\x1b[1;3;33m  part of this hunk is not accounted for by \x1b[0m\x1b[1;3;36m5e6f7a8b\x1b[0m",
    "  \x1b[2;90m   30\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf14\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m   31\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m14\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m*\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m2\x1b[0m",
    "  \x1b[2;90m   32\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf15\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[90m   31\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;31m− \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m15\x1b[0m",
    "  \x1b[90m   33\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;230;219;116m'\x1b[0m\x1b[38;2;230;219;116mfifteen\x1b[0m\x1b[38;2;230;219;116m'\x1b[0m",
    "  \x1b[2;90m   34\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf16\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m   35\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m16\x1b[0m",
    "  \x1b[2;90m   36\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf17\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "       \x1b[2;90m ⋮ \x1b[0m",
    "  \x1b[2;90m   40\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf19\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m   41\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m19\x1b[0m",
    "  \x1b[2;90m   42\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf20\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[90m   41\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;31m− \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m20\x1b[0m",
    "  \x1b[90m   43\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m20\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m+\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m0\x1b[0m",
    "  \x1b[2;90m   44\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf21\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m   45\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m21\x1b[0m",
    "  \x1b[2;90m   46\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf22\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m   47\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m22\x1b[0m",
    "  \x1b[90m   48\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242mX\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m\x1b[38;2;230;219;116mabcdefghij abcdefghij \x1b[0m ",
    "          \x1b[2;90m↳ \x1b[0m\x1b[38;2;230;219;116mabcdefghij abcdefghij \x1b[0m      ",
    "          \x1b[2;90m↳ \x1b[0m\x1b[38;2;230;219;116mabcdefghij abcdefghij \x1b[0m      ",
    "          \x1b[2;90m↳ \x1b[0m\x1b[38;2;230;219;116mabcdefghij abcdefghij \x1b[0m      ",
    "          \x1b[2;90m↳ \x1b[0m\x1b[38;2;230;219;116mabcdefghij abcdefghij \x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m     ",
    "  \x1b[90m   49\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242mY\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m                        ",
    "          \x1b[2;90m↳ \x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m\x1b[38;2;230;219;116mxxxxxxxxxxxxxxxxxxxxxxxxxxx\x1b[0m",
    "          \x1b[2;90m↳ \x1b[0m\x1b[38;2;230;219;116mxxxxxxxxxxxxxxxxxxxxxxxxxxxx\x1b[0m",
    "          \x1b[2;90m↳ \x1b[0m\x1b[38;2;230;219;116mxxxxxxxxxxxxxxxxxxxxxxxxxxxx\x1b[0m",
    "          \x1b[2;90m↳ \x1b[0m\x1b[38;2;230;219;116mxxxxxxx\x1b[0m\x1b[38;2;230;219;116m\"\x1b[0m                    ",
    "",
    "  \x1b[1;37mgamma\x1b[0m\x1b[36m.txt\x1b[0m  \x1b[90mmodify  \x1b[0m\x1b[32m+2\x1b[0m\x1b[31m −2\x1b[0m",
    "       \x1b[2;90m │ \x1b[0m\x1b[1;3;33m~ unaccounted\x1b[0m\x1b[1;3;33m  no session's edits account for this hunk\x1b[0m",
    "  \x1b[2;90m    1\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242mfirst\x1b[0m",
    "  \x1b[90m    2\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;31m− \x1b[0m\x1b[38;2;248;248;242msecond\x1b[0m",
    "  \x1b[90m    3\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;31m− \x1b[0m\x1b[38;2;248;248;242mthird\x1b[0m",
    "  \x1b[90m    2\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242msecond      \x1b[0m\x1b[38;2;248;248;242mcol\x1b[0m",
    "  \x1b[90m    3\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242mthird é 漢字\x1b[0m",
    "",
    "\x1b[36m1a2b3c4d\x1b[0m\x1b[3;33m  ~ \"Teach alpha to count\"\x1b[0m\x1b[90m · yesterday 11:07\x1b[0m",
    "\x1b[1;3;33m  ~ \x1b[0m\x1b[1;3;33mTeach alpha to count properly\x1b[0m\x1b[1;2;3;90m  (stale)\x1b[0m",
    "  \x1b[1;37mbeta\x1b[0m\x1b[36m.py\x1b[0m  \x1b[90mmodify  \x1b[0m\x1b[32m+1\x1b[0m\x1b[31m −1\x1b[0m",
    "  \x1b[2;90m    1\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;255;70;137mimport\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;248;248;242mos\x1b[0m",
    "  \x1b[2;90m    2\x1b[0m\x1b[2;90m │ \x1b[0m  ",
    "  \x1b[90m    3\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;31m− \x1b[0m\x1b[38;2;248;248;242mVALUE\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m1\x1b[0m",
    "  \x1b[90m    3\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242mVALUE\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m2\x1b[0m",
    "",
    "  \x1b[1;37mepsilon\x1b[0m\x1b[36m.py\x1b[0m  \x1b[90mcreate  \x1b[0m\x1b[32m+2\x1b[0m",
    "  \x1b[90m    1\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46meps\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[90m    2\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;230;219;116m'\x1b[0m\x1b[38;2;230;219;116me\x1b[0m\x1b[38;2;230;219;116m'\x1b[0m",
    "",
    "\x1b[1;3;33munattributed\x1b[0m\x1b[1;3;33m  no session explains these changes\x1b[0m",
    "  \x1b[1;37mdelta\x1b[0m\x1b[36m.py\x1b[0m  \x1b[90mmodify  \x1b[0m\x1b[32m+1\x1b[0m\x1b[31m −1\x1b[0m",
    "  \x1b[2;90m    1\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242mA\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m1\x1b[0m",
    "  \x1b[90m    2\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;31m− \x1b[0m\x1b[38;2;248;248;242mB\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m2\x1b[0m",
    "  \x1b[90m    2\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242mB\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m=\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m3\x1b[0m",
    "",
    "  \x1b[1;37mblob\x1b[0m\x1b[36m.bin\x1b[0m  \x1b[90mcreate  \x1b[0m\x1b[2;90mbinary\x1b[0m",
    "",
    "  \x1b[90mnewdir/\x1b[0m  \x1b[90mcreate  \x1b[0m\x1b[2;90muntracked directory — nothing here is tracked yet\x1b[0m",
    "",
    "  \x1b[1;37mzeta\x1b[0m\x1b[36m.md\x1b[0m  \x1b[90mcreate  \x1b[0m\x1b[32m+3\x1b[0m",
    "  \x1b[90m    1\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242m# zeta\x1b[0m",
    "  \x1b[90m    2\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m",
    "  \x1b[90m    3\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242mnotes\x1b[0m",
];

const GOLDEN_COLOR_STAT_TRUECOLOR_W80: &[&str] = &[
    "\x1b[1;38;2;214;219;227mtt\x1b[0m\x1b[1;38;2;138;147;162m  {ROOT}/tt\x1b[0m\x1b[1;38;2;99;109;124m · no remote\x1b[0m",
    "",
    "\x1b[38;2;86;212;232m5e6f7a8b\x1b[0m\x1b[3;38;2;199;169;107m  ~ \"Polish alpha\"\x1b[0m\x1b[38;2;138;147;162m · yesterday 11:37\x1b[0m",
    "  \x1b[1;38;2;220;227;236malpha\x1b[0m\x1b[38;2;111;168;184m.py\x1b[0m   \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;111;207;124m+7\x1b[0m\x1b[38;2;240;113;120m −3\x1b[0m   \x1b[1;3;38;2;199;169;107m~ \x1b[0m\x1b[1;3;38;2;199;169;107m1 shared · 1 unaccounted · \x1b[0m\x1b[1;3;38;2;86;212;232m1a2b3c4d\x1b[0m",
    "  \x1b[1;38;2;220;227;236mgamma\x1b[0m\x1b[38;2;111;168;184m.txt\x1b[0m  \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;111;207;124m+2\x1b[0m\x1b[38;2;240;113;120m −2\x1b[0m   \x1b[1;3;38;2;199;169;107m~ \x1b[0m\x1b[1;3;38;2;199;169;107m1 unaccounted\x1b[0m",
    "",
    "\x1b[38;2;86;212;232m1a2b3c4d\x1b[0m\x1b[3;38;2;199;169;107m  ~ \"Teach alpha to count\"\x1b[0m\x1b[38;2;138;147;162m · yesterday 11:07\x1b[0m",
    "\x1b[1;3;38;2;199;169;107m  ~ \x1b[0m\x1b[1;3;38;2;199;169;107mTeach alpha to count properly\x1b[0m\x1b[1;3;38;2;99;109;124m  (stale)\x1b[0m",
    "  \x1b[1;38;2;220;227;236mbeta\x1b[0m\x1b[38;2;111;168;184m.py\x1b[0m     \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;111;207;124m+1\x1b[0m\x1b[38;2;240;113;120m −1\x1b[0m",
    "  \x1b[1;38;2;220;227;236mepsilon\x1b[0m\x1b[38;2;111;168;184m.py\x1b[0m  \x1b[38;2;138;147;162mcreate  \x1b[0m\x1b[38;2;111;207;124m+2\x1b[0m",
    "",
    "\x1b[1;3;38;2;199;169;107munattributed\x1b[0m\x1b[1;3;38;2;199;169;107m  no session explains these changes\x1b[0m",
    "  \x1b[1;38;2;220;227;236mdelta\x1b[0m\x1b[38;2;111;168;184m.py\x1b[0m  \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;111;207;124m+1\x1b[0m\x1b[38;2;240;113;120m −1\x1b[0m",
    "  \x1b[1;38;2;220;227;236mblob\x1b[0m\x1b[38;2;111;168;184m.bin\x1b[0m  \x1b[38;2;138;147;162mcreate  \x1b[0m\x1b[38;2;99;109;124mbinary\x1b[0m",
    "  \x1b[38;2;138;147;162mnewdir/\x1b[0m   \x1b[38;2;138;147;162mcreate  \x1b[0m\x1b[38;2;99;109;124muntracked directory — nothing here is tracked yet\x1b[0m",
    "  \x1b[1;38;2;220;227;236mzeta\x1b[0m\x1b[38;2;111;168;184m.md\x1b[0m   \x1b[38;2;138;147;162mcreate  \x1b[0m\x1b[38;2;111;207;124m+3\x1b[0m",
];

const GOLDEN_COLOR_COMMIT_TRUECOLOR_W80: &[&str] = &[
    "\x1b[1;38;2;214;219;227mtt\x1b[0m\x1b[1;38;2;138;147;162m  {ROOT}/tt\x1b[0m\x1b[1;38;2;99;109;124m · no remote\x1b[0m",
    "",
    "\x1b[38;2;229;184;77mcommit \x1b[0m\x1b[38;2;125;133;144m@9b7f962\x1b[0m\x1b[38;2;229;184;77m  \x1b[0m\x1b[1;38;2;214;219;227mTeach alpha to count\x1b[0m",
    "  \x1b[38;2;138;147;162myesterday 12:00\x1b[0m\x1b[38;2;138;147;162m · Standup Tests\x1b[0m",
    "\x1b[1;38;2;111;207;124m  exact\x1b[0m\x1b[1;38;2;138;147;162m  logged by \x1b[0m\x1b[1;38;2;86;212;232m1a2b3c4d\x1b[0m",
    "",
    "  \x1b[1;38;2;220;227;236malpha\x1b[0m\x1b[38;2;111;168;184m.py\x1b[0m  \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;111;207;124m+3\x1b[0m\x1b[38;2;240;113;120m −2\x1b[0m",
    "       \x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;3;38;2;199;169;107m~ \x1b[0m\x1b[1;3;38;2;86;212;232m1a2b3c4d\x1b[0m\x1b[1;3;38;2;199;169;107m  ~\"Teach alpha to count\"\x1b[0m",
    "  \x1b[38;2;99;109;124m    1\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf1\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m    2\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m1\x1b[0m",
    "  \x1b[38;2;99;109;124m    3\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf2\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;138;147;162m    4\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m    \x1b[0m\x1b[38;2;102;217;239;48;2;41;26;30mreturn\x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m \x1b[0m\x1b[38;2;174;129;255;48;2;41;26;30m2\x1b[0m\x1b[48;2;41;26;30m                                                        \x1b[0m",
    "  \x1b[38;2;138;147;162m    4\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m20\x1b[0m",
    "  \x1b[38;2;138;147;162m    5\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;149;144;119m# twenty\x1b[0m",
    "  \x1b[38;2;99;109;124m    6\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf3\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m    7\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m3\x1b[0m",
    "  \x1b[38;2;99;109;124m    8\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf4\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "       \x1b[38;2;99;109;124m ⋮ \x1b[0m",
    "       \x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;3;38;2;199;169;107m~ \x1b[0m\x1b[1;3;38;2;86;212;232m5e6f7a8b\x1b[0m\x1b[1;3;38;2;199;169;107m  ~\"Polish alpha\"\x1b[0m",
    "  \x1b[38;2;99;109;124m   26\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf13\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m   27\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m13\x1b[0m",
    "  \x1b[38;2;99;109;124m   28\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf14\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;138;147;162m   28\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m    \x1b[0m\x1b[38;2;102;217;239;48;2;41;26;30mreturn\x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30m \x1b[0m\x1b[38;2;174;129;255;48;2;41;26;30m14\x1b[0m\x1b[48;2;41;26;30m                                                       \x1b[0m",
    "  \x1b[38;2;138;147;162m   29\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;111;207;124m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m14\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m*\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m2\x1b[0m",
    "  \x1b[38;2;99;109;124m   30\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf15\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[38;2;99;109;124m   31\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m15\x1b[0m",
    "  \x1b[38;2;99;109;124m   32\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf16\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "",
    "  \x1b[1;38;2;220;227;236mdata\x1b[0m\x1b[38;2;111;168;184m.bin\x1b[0m  \x1b[38;2;138;147;162mmodify  \x1b[0m\x1b[38;2;99;109;124mbinary\x1b[0m",
    "",
    "  \x1b[1;38;2;220;227;236mdoomed\x1b[0m\x1b[38;2;111;168;184m.txt\x1b[0m  \x1b[38;2;138;147;162mdelete  \x1b[0m\x1b[38;2;111;207;124m+0\x1b[0m\x1b[38;2;240;113;120m −2\x1b[0m",
    "       \x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;3;38;2;199;169;107m~ unattributed\x1b[0m\x1b[1;3;38;2;199;169;107m  no session ever touched this path\x1b[0m",
    "  \x1b[38;2;138;147;162m    1\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30mgoing\x1b[0m\x1b[48;2;41;26;30m                                                               \x1b[0m",
    "  \x1b[38;2;138;147;162m    2\x1b[0m\x1b[38;2;99;109;124m │ \x1b[0m\x1b[1;38;2;240;113;120;48;2;41;26;30m− \x1b[0m\x1b[38;2;248;248;242;48;2;41;26;30maway\x1b[0m\x1b[48;2;41;26;30m                                                                \x1b[0m",
    "",
    "  \x1b[1;38;2;220;227;236mnew_name\x1b[0m\x1b[38;2;111;168;184m.py\x1b[0m  \x1b[38;2;138;147;162mrename  \x1b[0m\x1b[38;2;111;207;124m+0\x1b[0m",
];

const GOLDEN_COLOR_COMMIT_16_W80: &[&str] = &[
    "\x1b[1;37mtt\x1b[0m\x1b[1;90m  {ROOT}/tt\x1b[0m\x1b[1;2;90m · no remote\x1b[0m",
    "",
    "\x1b[93mcommit \x1b[0m\x1b[90m@9b7f962\x1b[0m\x1b[93m  \x1b[0m\x1b[1;37mTeach alpha to count\x1b[0m",
    "  \x1b[90myesterday 12:00\x1b[0m\x1b[90m · Standup Tests\x1b[0m",
    "\x1b[1;32m  exact\x1b[0m\x1b[1;90m  logged by \x1b[0m\x1b[1;36m1a2b3c4d\x1b[0m",
    "",
    "  \x1b[1;37malpha\x1b[0m\x1b[36m.py\x1b[0m  \x1b[90mmodify  \x1b[0m\x1b[32m+3\x1b[0m\x1b[31m −2\x1b[0m",
    "       \x1b[2;90m │ \x1b[0m\x1b[1;3;33m~ \x1b[0m\x1b[1;3;36m1a2b3c4d\x1b[0m\x1b[1;3;33m  ~\"Teach alpha to count\"\x1b[0m",
    "  \x1b[2;90m    1\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf1\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m    2\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m1\x1b[0m",
    "  \x1b[2;90m    3\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf2\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[90m    4\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;31m− \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m2\x1b[0m",
    "  \x1b[90m    4\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m20\x1b[0m",
    "  \x1b[90m    5\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;149;144;119m# twenty\x1b[0m",
    "  \x1b[2;90m    6\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf3\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m    7\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m3\x1b[0m",
    "  \x1b[2;90m    8\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf4\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "       \x1b[2;90m ⋮ \x1b[0m",
    "       \x1b[2;90m │ \x1b[0m\x1b[1;3;33m~ \x1b[0m\x1b[1;3;36m5e6f7a8b\x1b[0m\x1b[1;3;33m  ~\"Polish alpha\"\x1b[0m",
    "  \x1b[2;90m   26\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf13\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m   27\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m13\x1b[0m",
    "  \x1b[2;90m   28\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf14\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[90m   28\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;31m− \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m14\x1b[0m",
    "  \x1b[90m   29\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;32m+ \x1b[0m\x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m14\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;255;70;137m*\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m2\x1b[0m",
    "  \x1b[2;90m   30\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf15\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "  \x1b[2;90m   31\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;248;248;242m    \x1b[0m\x1b[38;2;102;217;239mreturn\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;174;129;255m15\x1b[0m",
    "  \x1b[2;90m   32\x1b[0m\x1b[2;90m │ \x1b[0m  \x1b[38;2;102;217;239mdef\x1b[0m\x1b[38;2;248;248;242m \x1b[0m\x1b[38;2;166;226;46mf16\x1b[0m\x1b[38;2;248;248;242m(\x1b[0m\x1b[38;2;248;248;242m)\x1b[0m\x1b[38;2;248;248;242m:\x1b[0m",
    "",
    "  \x1b[1;37mdata\x1b[0m\x1b[36m.bin\x1b[0m  \x1b[90mmodify  \x1b[0m\x1b[2;90mbinary\x1b[0m",
    "",
    "  \x1b[1;37mdoomed\x1b[0m\x1b[36m.txt\x1b[0m  \x1b[90mdelete  \x1b[0m\x1b[32m+0\x1b[0m\x1b[31m −2\x1b[0m",
    "       \x1b[2;90m │ \x1b[0m\x1b[1;3;33m~ unattributed\x1b[0m\x1b[1;3;33m  no session ever touched this path\x1b[0m",
    "  \x1b[90m    1\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;31m− \x1b[0m\x1b[38;2;248;248;242mgoing\x1b[0m",
    "  \x1b[90m    2\x1b[0m\x1b[2;90m │ \x1b[0m\x1b[1;31m− \x1b[0m\x1b[38;2;248;248;242maway\x1b[0m",
    "",
    "  \x1b[1;37mnew_name\x1b[0m\x1b[36m.py\x1b[0m  \x1b[90mrename  \x1b[0m\x1b[32m+0\x1b[0m",
];
