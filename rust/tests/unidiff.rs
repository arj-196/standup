//! Ports of `tests/test_unidiff.py` (the parser cases) plus edge cases checked
//! against the Python module.
//!
//! The Python file also drives `WatchStream`, `diffrows` and `diffview`, which
//! are not ported yet; those cases are listed at the bottom as `#[ignore]`d
//! placeholders so the count of 14 stays visible.

use std::path::{Path, PathBuf};
use std::process::Command;

use standup::unidiff::{self, parse, untracked_filediff, Hunk, Row};
use tempfile::TempDir;

// --- a scratch git repo (twin of tests/support/repos.py, minimal) ------------

struct Repo {
    _dir: TempDir,
    path: PathBuf,
}

impl Repo {
    fn new() -> Repo {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("repo");
        std::fs::create_dir_all(&path).unwrap();
        let r = Repo { _dir: dir, path };
        r.git(&["init", "-q", "-b", "main"]);
        r.git(&["config", "user.name", "Standup Tests"]);
        r.git(&["config", "user.email", "tests@standup.invalid"]);
        r.git(&["config", "commit.gpgsign", "false"]);
        r
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.path)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_DIR")
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn write(&self, rel: &str, text: &str) {
        self.write_bytes(rel, text.as_bytes());
    }

    fn write_bytes(&self, rel: &str, bytes: &[u8]) {
        let p = self.path.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    fn commit(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
        self.git(&["rev-parse", "--short", "HEAD"])
    }

    fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

const MAX_COMMIT_DIFF_BYTES: usize = 400_000;

/// What the Watch reads of one commit: `(path, change, added, removed)` joined
/// by "\n", as `_GitWatcher._commit_files` projects `unidiff.parse` of
/// `git show -U0 --no-color --no-ext-diff --find-renames --format= <sha>`.
fn commit_files(repo: &Repo, sha: &str, max_bytes: usize) -> Vec<(String, String, String, String)> {
    let out = repo.git(&[
        "show", "-U0", "--no-color", "--no-ext-diff", "--find-renames", "--format=", sha,
    ]);
    if out.is_empty() || out.len() > max_bytes {
        return vec![];
    }
    let mut files = vec![];
    for fd in parse(&out) {
        let (added, removed) = (fd.added_lines(), fd.removed_lines());
        if !added.is_empty() || !removed.is_empty() || fd.change == unidiff::RENAME {
            files.push((fd.path.clone(), fd.change.clone(), added.join("\n"), removed.join("\n")));
        }
    }
    files
}

fn s(x: &str) -> String {
    x.to_string()
}

// --- one parser: `---` and `+++` inside a hunk body --------------------------

#[test]
fn a_dashes_line_in_a_hunk_body_is_a_row_not_a_header() {
    let repo = Repo::new();
    repo.write("q.sql", "a\n-- sql comment\nb\n");
    repo.commit("add q.sql");
    repo.write("q.sql", "a\n++ bumped\nb\n");
    let sha = repo.commit("edit q.sql");

    let files = commit_files(&repo, &sha, MAX_COMMIT_DIFF_BYTES);

    assert_eq!(files, vec![(s("q.sql"), s("modify"), s("++ bumped"), s("-- sql comment"))]);
}

// --- one parser: the diff-header path reading --------------------------------

#[test]
fn a_quoted_path_is_unquoted_once_for_both_surfaces() {
    let repo = Repo::new();
    repo.write("café.txt", "x\n");
    let sha = repo.commit("add a non-ASCII path");

    let files = commit_files(&repo, &sha, MAX_COMMIT_DIFF_BYTES);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].0, "café.txt");
    assert_eq!(files[0].1, "create");

    let out = repo.git(&["show", "--format=", "-U0", "--no-color", &sha]);
    assert!(out.contains("\"b/caf\\303\\251.txt\""), "git must quote the path: {out}");
    let paths: Vec<String> = parse(&out).into_iter().map(|f| f.path).collect();
    assert_eq!(paths, vec![s("café.txt")]);
}

#[test]
fn a_deleted_quoted_path_reads_off_the_git_header() {
    let repo = Repo::new();
    repo.write("café.txt", "x\n");
    repo.commit("add it");
    std::fs::remove_file(repo.path().join("café.txt")).unwrap();
    let sha = repo.commit("delete it");

    let files = commit_files(&repo, &sha, MAX_COMMIT_DIFF_BYTES);

    assert_eq!(files, vec![(s("café.txt"), s("delete"), s(""), s("x"))]);
}

#[test]
fn a_path_with_a_space_drops_gits_tab_delimiter() {
    let repo = Repo::new();
    repo.write("my file.txt", "x\n");
    let sha = repo.commit("add a spaced path");

    let files = commit_files(&repo, &sha, MAX_COMMIT_DIFF_BYTES);

    assert_eq!(files.len(), 1);
    assert_eq!((files[0].0.as_str(), files[0].1.as_str()), ("my file.txt", "create"));
}

#[test]
fn a_rename_reads_the_post_image_path() {
    let repo = Repo::new();
    repo.write("old.py", &"x = 1\n".repeat(20));
    repo.commit("add old.py");
    repo.git(&["mv", "old.py", "new.py"]);
    let sha = repo.commit("rename");

    let files = commit_files(&repo, &sha, MAX_COMMIT_DIFF_BYTES);

    assert_eq!(files.len(), 1);
    assert_eq!((files[0].0.as_str(), files[0].1.as_str()), ("new.py", "rename"));
}

// --- one parser: the Watch projects instead of re-parsing --------------------

#[test]
fn a_commits_files_project_git_own_account() {
    let repo = Repo::new();
    repo.write("keep.py", "one\ntwo\n");
    repo.write("gone.py", "bye\n");
    repo.commit("seed");

    repo.write("keep.py", "one\nTWO\n");
    repo.write("fresh.py", "new\nlines\n");
    std::fs::remove_file(repo.path().join("gone.py")).unwrap();
    let sha = repo.commit("the commit under test");

    let files = commit_files(&repo, &sha, MAX_COMMIT_DIFF_BYTES);
    let by_path: std::collections::HashMap<_, _> =
        files.iter().map(|f| (f.0.clone(), f)).collect();

    let mut keys: Vec<_> = by_path.keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, vec![s("fresh.py"), s("gone.py"), s("keep.py")]);
    let t = |k: &str| {
        let f = by_path[k];
        (f.1.clone(), f.2.clone(), f.3.clone())
    };
    assert_eq!(t("keep.py"), (s("modify"), s("TWO"), s("two")));
    assert_eq!(t("fresh.py"), (s("create"), s("new\nlines"), s("")));
    assert_eq!(t("gone.py"), (s("delete"), s(""), s("bye")));
}

#[test]
fn a_merge_commit_shows_no_files_rather_than_guessing() {
    let repo = Repo::new();
    repo.write("a.py", "a\n");
    repo.commit("on main");
    repo.git(&["checkout", "-q", "-b", "side"]);
    repo.write("b.py", "b\n");
    repo.commit("on side");
    repo.git(&["checkout", "-q", "main"]);
    repo.write("c.py", "c\n");
    repo.commit("on main again");
    repo.git(&["merge", "-q", "--no-ff", "-m", "merge side", "side"]);

    assert!(commit_files(&repo, &repo.head(), MAX_COMMIT_DIFF_BYTES).is_empty());
}

#[test]
fn an_oversized_commit_diff_is_not_projected() {
    let repo = Repo::new();
    repo.write("a.py", &"x = 1\n".repeat(100));
    let sha = repo.commit("a hundred lines");
    assert!(!commit_files(&repo, &sha, MAX_COMMIT_DIFF_BYTES).is_empty());

    // Python monkeypatches MAX_COMMIT_DIFF_BYTES to 10; here it is an argument.
    assert!(commit_files(&repo, &sha, 10).is_empty());
}

#[test]
fn a_binary_file_is_left_out_of_the_file_list() {
    let repo = Repo::new();
    let blob: Vec<u8> = (0..=255u8).collect();
    repo.write_bytes("blob.bin", &blob);
    repo.write("a.py", "x = 1\n");
    let sha = repo.commit("a blob and a file");

    let paths: Vec<String> =
        commit_files(&repo, &sha, MAX_COMMIT_DIFF_BYTES).into_iter().map(|f| f.0).collect();

    assert_eq!(paths, vec![s("a.py")]);
}

// --- cases that need modules not yet ported ----------------------------------

/// The same rule on the sibling path. An uncommitted change is diffed against
/// a snapshot rather than by git, and that reader used to filter `---`/`+++`
/// out of `difflib`'s *text* — swallowing the identical rows for the identical
/// reason. It reads the matcher's opcodes now, so there is no formatted diff
/// to misread.
#[test]
fn a_dirty_files_delta_keeps_its_dashes_too() {
    use standup::universe::open_universe_at;
    use standup::watchstream::{WatchOpts, WatchStream};

    let repo = Repo::new();
    repo.write("q.sql", "a\n-- sql comment\nb\n");
    repo.commit("add q.sql");
    let home = tempfile::tempdir().unwrap();
    let projects_dir = home.path().join(".claude").join("projects");
    std::fs::create_dir_all(&projects_dir).unwrap();
    let opts = WatchOpts::new().briefs(standup::brief::STORE.rooted_at(home.path().join(".standup")));
    let mut ws = {
        let u = open_universe_at(Some(&projects_dir), Some(&home.path().join(".codex")),
                                 &home.path().join("cache.db")).unwrap();
        WatchStream::discover(&u, &repo.path().to_string_lossy(), opts).unwrap()
    };

    repo.write("q.sql", "a\n++ bumped\nb\n");
    ws.expire_git_timer();
    let events: Vec<_> = ws.poll().into_iter().filter(|e| e.kind == "file").collect();

    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!((ev.path.as_deref(), ev.change.as_deref()), (Some("q.sql"), Some("modify")));
    assert_eq!(ev.added, "++ bumped");
    assert_eq!(ev.removed, "-- sql comment");
}

// `the_file_summary_line_is_composed_once`,
// `the_file_summary_pads_the_path_column_to_a_width` and
// `the_file_summary_carries_a_note_instead_of_counts` are ported, same names
// and asserted values, in `rust/tests/diffrows.rs`.

/// The Watch's commit file list and the Attributed Diff's `--stat` line are
/// the same statement about the same file, so they are one composition. Only
/// each surface's own gutter may differ (ADR 0004 § the stream/UI
/// boundary). The `diffview` half; the Watch half is
/// [`both_diff_surfaces_render_the_same_file_summary_watch_half`].
#[test]
fn both_diff_surfaces_render_the_same_file_summary() {
    use standup::diffrows;
    use standup::diffview::{file_line, FileBlock, HunkBlock};
    use standup::fragments::Verdict;
    use standup::theme::{Depth, Theme};

    let t = Theme::new(false, Some(Depth::Truecolor));
    let pad = "src/a.py".len() as i64 + 2; // the Watch's own rule for a one-file list
    let summary = diffrows::file_summary(&t, "src/a.py", "modify", 2, 1, pad, None);

    let mut hunk = Hunk::new(1, 1);
    hunk.rows = vec![Row::new('-', "three", 1), Row::new('+', "one", 1), Row::new('+', "two", 2)];
    let mut fb = FileBlock::new("", "src/a.py", "modify", "");
    // Python passes `verdict=None`; the line never reads it
    fb.blocks = vec![HunkBlock { hunk, verdict: Verdict::new("likely", vec![], false) }];
    let static_line = file_line(&t, &fb, false, pad);

    assert!(static_line.plain().ends_with(summary.plain()));
}

/// The Watch half of [`both_diff_surfaces_render_the_same_file_summary`]: a
/// commit's file list (`EventWidget.commit_body` at level 1) ends in the same
/// `file_summary` line the `--stat` view prints (ADR 0004 § the stream/UI
/// boundary).
#[test]
fn both_diff_surfaces_render_the_same_file_summary_watch_half() {
    use chrono::TimeZone;
    use standup::diffrows::{self, Text};
    use standup::theme::{Depth, Theme};
    use standup::watchstream::{CommitFile, FeedEvent};
    use standup::watchui::EventWidget;

    let t = Theme::new(false, Some(Depth::Truecolor));
    let pad = "src/a.py".len() as i64 + 2; // the Watch's own rule for a one-file list
    let summary = diffrows::file_summary(&t, "src/a.py", "modify", 2, 1, pad, None);

    let mut event = FeedEvent::new("commit", chrono::Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap());
    event.sha = Some("abc1234".into());
    event.message = "a commit".into();
    event.files = vec![CommitFile {
        path: "src/a.py".into(),
        change: "modify".into(),
        added: "one\ntwo".into(),
        removed: "three".into(),
    }];
    let mut widget = EventWidget::new(event, t, 1);
    widget.expand_level = 1;
    let live = widget.commit_body(Text::default(), 100);

    assert!(live.plain().ends_with(summary.plain()));
}

// --- edge cases, each verified against the Python module ---------------------

#[test]
fn splitlines_mirrors_pythons_break_set() {
    use standup::unidiff::parse as p;
    // `-` rows separated by every Python line break, none of them `\n`.
    // Python: "diff --git a/x b/x\n@@ -1 +1 @@\n-a\x0bb\x0cc\x1cd\x1de\x1ef\x85g h i\rj\r\nk"
    let text = "diff --git a/x b/x\n@@ -1 +1 @@\n-a\u{b}b\u{c}c\u{1c}d\u{1d}e\u{1e}f\u{85}g\u{2028}h\u{2029}i\rj\r\nk";
    let files = p(text);
    // `b`..`k` start with no sign, so only `-a` is a row.
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].hunks[0].rows, vec![Row::new('-', "a", 1)]);
    // and a `+` row split mid-line by U+2028 loses its tail
    let files = p("diff --git a/x b/x\n@@ -0,0 +1 @@\n+one\u{2028}two\n");
    assert_eq!(files[0].hunks[0].rows, vec![Row::new('+', "one", 1)]);
}

#[test]
fn empty_and_blank_input() {
    assert!(parse("").is_empty());
    assert!(parse("\n\n").is_empty());
    assert!(parse("not a diff at all\n").is_empty());
}

#[test]
fn rows_numbers_context_and_no_newline_marker() {
    let text = "diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n\
                @@ -3,4 +3,4 @@ fn x\n ctx\n-old\n\\ No newline at end of file\n+new\n+newer\n\n tail\n";
    let files = parse(text);
    assert_eq!(files.len(), 1);
    let f = &files[0];
    assert_eq!((f.path.as_str(), f.change.as_str()), ("f", "modify"));
    let h = &f.hunks[0];
    assert_eq!((h.old_start, h.new_start), (3, 3));
    assert_eq!(
        h.rows,
        vec![
            Row::new(' ', "ctx", 3),
            Row::new('-', "old", 4),
            Row::new('+', "new", 4),
            Row::new('+', "newer", 5),
            Row::new(' ', "", 6), // a bare empty line is a context row
            Row::new(' ', "tail", 7),
        ]
    );
    assert_eq!(f.added(), 2);
    assert_eq!(f.removed(), 1);
}

#[test]
fn runs_split_on_context_and_on_sign_change() {
    let mut h = Hunk::new(1, 1);
    h.rows = vec![
        Row::new('-', "a", 1),
        Row::new('+', "b", 1),
        Row::new('+', "c", 2),
        Row::new(' ', "k", 3),
        Row::new('+', "d", 4),
    ];
    assert_eq!(
        h.runs(),
        vec![
            ('-', vec![s("a")]),
            ('+', vec![s("b"), s("c")]),
            ('+', vec![s("d")]),
        ]
    );
    assert_eq!(h.added(), vec![s("b"), s("c"), s("d")]);
    assert_eq!(h.removed(), vec![s("a")]);
}

#[test]
fn mode_only_and_binary_sections_survive_the_filter() {
    let text = "diff --git a/m b/m\nold mode 100644\nnew mode 100755\n\
                diff --git a/n b/n\nnew file mode 100644\n\
                diff --git a/b.bin b/b.bin\nBinary files a/b.bin and b/b.bin differ\n\
                diff --git a/g b/g\nGIT binary patch\nliteral 1\n";
    let files = parse(text);
    let got: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.change.as_str(), f.binary)).collect();
    // `m` is a MODIFY with no hunks and not binary: dropped, as in Python.
    assert_eq!(got, vec![("n", "create", false), ("b.bin", "modify", true), ("g", "modify", true)]);
}

#[test]
fn rename_with_old_path_and_quoting() {
    let text = "diff --git a/a b/b b/c d\nsimilarity index 100%\nrename from a b\nrename to c d\n";
    let files = parse(text);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "c d");
    assert_eq!(files[0].old_path.as_deref(), Some("a b"));
    assert_eq!(files[0].change, "rename");

    let text = "diff --git \"a/caf\\303\\251\" \"b/caf\\303\\251 2\"\nrename from \"caf\\303\\251\"\nrename to \"caf\\303\\251 2\"\n";
    let files = parse(text);
    assert_eq!(files[0].old_path.as_deref(), Some("café"));
    assert_eq!(files[0].path, "café 2");
}

#[test]
fn git_header_path_shapes() {
    // quoted a-side holding an escaped quote and ` b/`
    let text = "diff --git \"a/x \\\" b/y\" \"b/x \\\" b/y\"\ndeleted file mode 100644\n";
    assert_eq!(parse(text)[0].path, "x \" b/y");
    // unquoted a-side containing " b/" splits wrong, by design (git's ambiguity)
    let text = "diff --git a/p b/q a/p b/q\nnew file mode 100644\n";
    assert_eq!(parse(text)[0].path, "p");
    // bare header with no b-side at all
    let text = "diff --git a/lonely\nnew file mode 100644\n";
    assert_eq!(parse(text)[0].path, "lonely");
    // an unquoted a-side followed by a quoted b-side
    let text = "diff --git a/x \"b/caf\\303\\251\"\nnew file mode 100644\n";
    assert_eq!(parse(text)[0].path, "x");
}

#[test]
fn unquote_escapes_match_python() {
    // Values taken from `unidiff._unquote` in Python.
    let case = |quoted: &str| -> String {
        let text = format!("diff --git {quoted} {quoted}\nnew file mode 100644\n");
        parse(&text)[0].path.clone()
    };
    assert_eq!(case(r#""a/t\tb""#), "t\tb");
    assert_eq!(case(r#""a/q\"r""#), "q\"r");
    assert_eq!(case(r#""a/back\\slash""#), "back\\slash");
    assert_eq!(case(r#""a/\z""#), "z"); // unknown single-char escape: the char itself
    assert_eq!(case(r#""a/\400""#), "400"); // `\4` is no octal lead (max `\377`): single-char branch drops the backslash
}

#[test]
fn invalid_utf8_from_octal_escapes_is_replaced() {
    let text = "diff --git \"a/\\377x\" \"b/\\377x\"\nnew file mode 100644\n";
    assert_eq!(parse(text)[0].path, "\u{fffd}x");
}

#[test]
fn untracked_file_is_one_added_hunk() {
    let fd = untracked_filediff("n.txt", "a\nb\n");
    assert_eq!((fd.path.as_str(), fd.change.as_str()), ("n.txt", "create"));
    assert_eq!(fd.hunks.len(), 1);
    assert_eq!((fd.hunks[0].old_start, fd.hunks[0].new_start), (0, 1));
    assert_eq!(fd.hunks[0].rows, vec![Row::new('+', "a", 1), Row::new('+', "b", 2)]);

    // no trailing newline: the last line still counts
    assert_eq!(untracked_filediff("n", "a\nb").hunks[0].rows.len(), 2);
    // empty content: no hunk at all
    assert!(untracked_filediff("n", "").hunks.is_empty());
    // a lone newline is one empty added line
    assert_eq!(untracked_filediff("n", "\n").hunks[0].rows, vec![Row::new('+', "", 1)]);
}
