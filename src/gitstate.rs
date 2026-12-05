//! Git state: the Checkout interface, and the Repo Entry built out of it.
//! Port of the retired Python build's `gitstate.py`.
//!
//! Repo identity is `git rev-parse --git-common-dir` (worktrees roll up under
//! their main checkout; independent clones stay separate).
//!
//! **One module runs git.** `git` is the single subprocess call site in
//! Standup, and every other module — the Attributed Diff, the Watch, the
//! drill-down — asks a *named question* about a **Checkout** (CONTEXT.md)
//! instead of assembling argv: [`branch`], [`status`], [`head_sha`],
//! [`path_diff`], [`commit_meta`], [`unpushed_count`]. That is the Checkout
//! interface. What it keeps in one place is everything a caller would
//! otherwise have to re-decide: the porcelain status shape and its rename
//! arrow, the `\x1f`-separated commit-log format and its parser, the diff
//! flags that make output stable (`--no-color --no-ext-diff
//! --find-renames`), and the failure convention below. git runs through
//! `std::process::Command` only, never `git2` (ADR 0008 § the dependency
//! mapping).
//!
//! **A question git cannot answer returns nothing, never an error.** `None`
//! (or `""`, or `[]`, per the signature) means "git declined" — a missing
//! object, a directory that is not a repo, a timeout. Callers poll on timers
//! and render snapshots; a raised error there would turn a transient failure
//! into a crash. Where "git declined" and "the answer is empty" must be told
//! apart, the return type says so: [`worktrees`] is `None` on failure and a
//! list otherwise, because the Watch would otherwise read a failed
//! `worktree list` as every worktree having been removed.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Timelike, Utc};
use indexmap::IndexMap;

use crate::models::{Checkout, Commit, PendingFile, RepoEntry};

pub const SEP: &str = "\x1f";
/// One commit, one line, record-separated: the fields every view needs, in
/// the only format Standup asks git for. `parse_commits` is its only reader.
pub const LOG_FORMAT: &str = "%H\x1f%h\x1f%s\x1f%cI\x1f%ae\x1f%an";
pub const LOG_FIELDS: usize = 6;
pub const UNPUSHED_CAP: usize = 30;
pub const MAX_GIT_WORKERS: usize = 16;
/// stable diff output: no pager colour, no user's external differ, renames
/// detected so a move is not read as a delete plus a create
pub const DIFF_FLAGS: [&str; 3] = ["--no-color", "--no-ext-diff", "--find-renames"];

/// `subprocess.run(..., timeout=15)`.
const GIT_TIMEOUT: Duration = Duration::from_secs(15);

/// The program every git question runs: `git`, as `PATH` names it — except on
/// macOS, where `PATH` usually reaches `/usr/bin/git`, which is not git but a
/// stub that looks up the active developer directory and re-executes the real
/// binary from it. Doing that lookup ourselves, once, answers the same
/// question that stub answers for each of the several hundred spawns a scan
/// makes (it measured at roughly half the wall time of the whole inbox).
///
/// It is the *same executable* the stub would have run, found by asking the
/// stub's own question (`xcode-select -p`); anything unexpected — another git
/// first on `PATH`, no answer, no git in that directory — leaves plain `git`,
/// which is the old behaviour exactly (ADR 0008 § the dependency mapping).
///
/// `OnceLock` is a cell that is filled by the first caller and read by every
/// later one, from any thread.
fn git_program() -> &'static std::ffi::OsStr {
    static PROGRAM: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();
    PROGRAM.get_or_init(|| resolve_git_program().unwrap_or_else(|| "git".into())).as_os_str()
}

fn resolve_git_program() -> Option<std::ffi::OsString> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::PermissionsExt;
        let is_exe = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
        // what `git` means to a spawn: the first executable of that name on PATH
        let on_path = std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|d| d.join("git"))
            .find(|p| is_exe(p))?;
        if on_path != Path::new("/usr/bin/git") {
            return None;
        }
        // `xcode-select -p` is the stub's own question (it honours
        // `$DEVELOPER_DIR` and the machine's link, or its default), asked once.
        let printed = Command::new("/usr/bin/xcode-select").arg("-p").stdin(Stdio::null()).output().ok()?;
        if !printed.status.success() {
            return None;
        }
        let dev = PathBuf::from(String::from_utf8(printed.stdout).ok()?.trim_end_matches('\n'));
        let real = dev.join("usr/bin/git");
        is_exe(&real).then(|| real.into_os_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

// --------------------------------------------------------------------------
// Python twins: the string and path semantics the Python build relies on
// --------------------------------------------------------------------------

/// Python's `str.isspace()`: Rust's `char::is_whitespace` plus the
/// `\x1c`-`\x1f` separators Python also counts.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `str.strip()` with no arguments.
fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

/// Python's `str.splitlines()`: breaks at `\n`, `\r`, `\r\n`, `\v`, `\f`,
/// `\x1c`-`\x1e`, `\x85`, U+2028, U+2029 — but not `\x1f`, which is
/// [`SEP`]. No terminator kept, no trailing empty piece.
fn py_splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        let is_break = matches!(
            c,
            '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}'..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        out.push(&s[start..i]);
        start = i + c.len_utf8();
        if c == '\r' {
            if let Some(&(_, '\n')) = it.peek() {
                it.next();
                start += 1;
            }
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// What `subprocess.run(text=True)` does to a captured stream: a strict UTF-8
/// decode, then universal newlines (`\r\n` and lone `\r` become `\n`).
///
/// Python's decode error is *not* among the exceptions `_git` catches, so a
/// non-UTF-8 answer (a binary blob via `file_at_head`, a Latin-1 commit
/// subject) crashes the Python build. Ported as is (ADR 0008 § accepted
/// costs): a panic carrying `UnicodeDecodeError`'s text.
fn py_text(bytes: Vec<u8>) -> String {
    let s = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => panic!("UnicodeDecodeError: {}", utf8_error_text(e.as_bytes(), e.utf8_error())),
    };
    if s.contains('\r') {
        s.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        s
    }
}

/// The message Python's `UnicodeDecodeError` carries for this byte string.
fn utf8_error_text(bytes: &[u8], err: std::str::Utf8Error) -> String {
    let start = err.valid_up_to();
    let (end, reason) = match err.error_len() {
        None => (bytes.len(), "unexpected end of data"),
        Some(n) => {
            let b = bytes[start];
            let reason = if !(0xC2..=0xF4).contains(&b) {
                "invalid start byte"
            } else {
                "invalid continuation byte"
            };
            (start + n, reason)
        }
    };
    if end - start == 1 {
        format!("'utf-8' codec can't decode byte 0x{:02x} in position {start}: {reason}", bytes[start])
    } else {
        format!("'utf-8' codec can't decode bytes in position {start}-{}: {reason}", end - 1)
    }
}

/// `os.path.basename`: everything after the last `/`.
fn py_basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// `os.path.isdir`: follows symlinks, false for anything unreadable.
fn py_isdir(p: &str) -> bool {
    !p.is_empty() && Path::new(p).is_dir()
}

/// `os.path.normpath` on an absolute POSIX path: collapse `.`, `..` and
/// repeated slashes lexically.
fn py_normpath_abs(p: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for comp in p.components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// `os.path.realpath(p)` (non-strict): symlinks resolved. `canonicalize`
/// answers for any path that exists; for one that does not, Python resolves
/// the existing prefix and keeps the rest lexically, which is mirrored by
/// resolving the longest existing ancestor and normalising the remainder.
fn py_realpath(p: &str) -> String {
    let abs = if p.starts_with('/') {
        PathBuf::from(p)
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(p)
    };
    let norm = py_normpath_abs(&abs);
    if let Ok(real) = std::fs::canonicalize(&norm) {
        return real.to_string_lossy().into_owned();
    }
    // longest existing ancestor, then the missing tail as written
    let mut head = norm.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while let Some(name) = head.file_name().map(|n| n.to_os_string()) {
        head.pop();
        tail.push(name);
        if let Ok(real) = std::fs::canonicalize(&head) {
            let mut out = real;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return out.to_string_lossy().into_owned();
        }
    }
    norm.to_string_lossy().into_owned()
}

/// `datetime.isoformat()` of an aware UTC datetime: microseconds only when
/// non-zero, offset always `+00:00`.
fn py_isoformat_utc(dt: &DateTime<Utc>) -> String {
    let micros = dt.nanosecond() / 1_000;
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    if micros != 0 {
        format!("{base}.{micros:06}+00:00")
    } else {
        format!("{base}+00:00")
    }
}

// --------------------------------------------------------------------------
// the one subprocess call site
// --------------------------------------------------------------------------

/// Run git in `path` and return stdout, or None if it could not answer.
///
/// The one place Standup shells out. Everything above it is a named question.
/// `git -C <path> <args…>`, inheriting the environment and working directory;
/// a spawn failure (no `git` on `PATH`), a non-zero exit, or outrunning the
/// 15 s timeout (the child is killed) all answer `None`.
fn git(path: &str, args: &[&str]) -> Option<String> {
    let t0 = Instant::now();
    let r = git_inner(path, args);
    crate::prof::add_lazy(
        || format!("git {}", args.iter().take(2).copied().collect::<Vec<_>>().join(" ")),
        t0.elapsed().as_nanos(),
        1,
    );
    r
}

fn git_inner(path: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(git_program())
        .arg("-C")
        .arg(path)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;

    // Drain both pipes on their own threads, so a chatty git cannot block on
    // a full pipe while we wait for it to exit.
    let mut so = child.stdout.take()?;
    let mut se = child.stderr.take()?;
    let out_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = so.read_to_end(&mut buf);
        buf
    });
    let err_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = se.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + GIT_TIMEOUT;
    // Poll `try_wait` finely: a typical git question answers in ten
    // milliseconds, and a coarse back-off (it used to climb to 20 ms) leaves each
    // answer waiting on the poll rather than on git. A hundred polls a second
    // to a thousand is nothing against a process spawn.
    let mut pause = Duration::from_micros(100);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => {
                thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(1));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    let status = status?; // TimeoutExpired: Python returns None before decoding

    // Python decodes both streams before it looks at the return code.
    let stdout = py_text(stdout);
    let _ = py_text(stderr);
    if !status.success() {
        return None;
    }
    Some(stdout)
}

/// `LOG_FORMAT` records -> Commits, in the order git listed them (newest
/// first).
///
/// A line that is not that format is dropped rather than guessed at, and so is
/// one whose `%cI` will not parse — a Commit without a time cannot be
/// windowed, aged or bounded, and every view does at least one of those. `%cI`
/// is machine-written ISO-8601, so the drop is a floor, not a path.
///
/// `Commit.when` is UTC (`DateTime<Utc>`); the offset git wrote it in rides
/// beside it in `utc_offset_secs`, because `--json` prints it.
fn parse_commits(out: Option<&str>) -> Vec<Commit> {
    let mut commits = Vec::new();
    for line in py_splitlines(out.unwrap_or("")) {
        let parts: Vec<&str> = line.split(SEP).collect();
        if parts.len() != LOG_FIELDS {
            continue;
        }
        let (sha, short, subject, ciso, email, name) =
            (parts[0], parts[1], parts[2], parts[3], parts[4], parts[5]);
        let Some(when) = parse_iso_offset(ciso) else {
            continue;
        };
        let mut c = Commit::new(sha, short, subject, when.with_timezone(&Utc));
        c.utc_offset_secs = when.offset().local_minus_utc();
        c.author_email = email.to_string();
        c.author_name = name.to_string();
        commits.push(c);
    }
    commits
}

/// `datetime.fromisoformat` for what `%cI` writes (`2026-12-03T10:00:00+01:00`),
/// offset kept. A naive stamp has no instant to convert, and git never
/// writes one, so it is dropped like any other unparseable line.
fn parse_iso_offset(s: &str) -> Option<DateTime<chrono::FixedOffset>> {
    DateTime::parse_from_rfc3339(s)
        .or_else(|_| DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%:z"))
        .ok()
}

// --------------------------------------------------------------------------
// the Checkout interface: named questions about one checkout
// --------------------------------------------------------------------------

/// The checkout's current branch, or `detached@<short sha>`. `?` when git
/// cannot say — the Watch prints this, so it always has to be a string.
pub fn branch(checkout: &str) -> String {
    if let Some(out) = git(checkout, &["symbolic-ref", "--short", "-q", "HEAD"]) {
        if !py_strip(&out).is_empty() {
            return py_strip(&out).to_string();
        }
    }
    match git(checkout, &["rev-parse", "--short", "HEAD"]) {
        Some(sha) if !sha.is_empty() => format!("detached@{}", py_strip(&sha)),
        _ => "?".to_string(),
    }
}

/// The full sha at HEAD, `""` when git cannot say.
pub fn head_sha(checkout: &str) -> String {
    py_strip(&git(checkout, &["rev-parse", "HEAD"]).unwrap_or_default()).to_string()
}

/// Pending paths -> their two-letter porcelain code, in git's own order
/// (`IndexMap`: a dict that keeps insertion order).
///
/// One entry per path, which is what porcelain prints: a rename is a single
/// line keyed on its *new* path (git writes `old -> new`), and the quoting
/// git applies to unusual names is undone — as far as stripping the
/// surrounding `"` goes; escapes inside stay as git wrote them. `untracked_all`
/// asks for `-uall`, which lists the files inside an untracked directory
/// individually instead of collapsing them to one `dir/` entry.
pub fn status(checkout: &str, untracked_all: bool) -> IndexMap<String, String> {
    let mut args = vec!["status", "--porcelain"];
    if untracked_all {
        args.push("-uall");
    }
    let out = git(checkout, &args).unwrap_or_default();
    let mut st = IndexMap::new();
    for line in py_splitlines(&out) {
        // by code point, as Python slices
        if line.chars().count() < 4 {
            continue;
        }
        let code: String = line.chars().take(2).collect();
        let mut p: String = line.chars().skip(3).collect();
        if let Some((_, new)) = p.split_once(" -> ") {
            // rename: keep the new path
            p = new.to_string();
        }
        st.insert(p.trim_matches('"').to_string(), code);
    }
    st
}

/// Whether git has never seen this path — create vs modify for a `Write`,
/// which the file itself can no longer answer by the time a log line is read.
pub fn is_untracked(checkout: &str, rel: &str) -> bool {
    git(checkout, &["status", "--porcelain", "--", rel]).unwrap_or_default().starts_with("??")
}

/// The path's content as HEAD has it; None when there is no such blob (a
/// brand-new file, or git could not read it).
pub fn file_at_head(checkout: &str, rel: &str) -> Option<String> {
    git(checkout, &["show", &format!("HEAD:{rel}")])
}

/// One path's uncommitted diff, as unified text.
///
/// Against `HEAD`, not the index: the inbox counts staged change as Active
/// Work, so a view that showed only unstaged change would go blank the moment
/// you `git add`.
pub fn path_diff(checkout: &str, rel: &str, context: i64) -> Option<String> {
    let u = format!("-U{context}");
    let mut args = vec!["diff", u.as_str()];
    args.extend(DIFF_FLAGS);
    args.extend(["HEAD", "--", rel]);
    git(checkout, &args)
}

/// One commit's diff, as unified text with no header lines of its own
/// (`--format=`). Empty for a merge commit, which git shows no combined diff
/// for by default.
pub fn commit_diff(checkout: &str, sha: &str, context: i64) -> Option<String> {
    let u = format!("-U{context}");
    let mut args = vec!["show", u.as_str()];
    args.extend(DIFF_FLAGS);
    args.extend(["--format=", sha]);
    git(checkout, &args)
}

/// One commit's sha, subject, time and author. None when this checkout has
/// no such commit.
pub fn commit_meta(checkout: &str, sha: &str) -> Option<Commit> {
    let fmt = format!("--format={LOG_FORMAT}");
    let out = git(checkout, &["show", "-s", &fmt, sha]);
    parse_commits(out.as_deref()).into_iter().next()
}

/// The commits `old_sha..new_sha` adds, newest first. Empty when the range
/// is empty or git could not walk it — a rebase, an amend or a reset makes the
/// old sha unreachable, and the caller decides what to say about that.
pub fn commits_between(checkout: &str, old_sha: &str, new_sha: &str) -> Vec<Commit> {
    let fmt = format!("--format={LOG_FORMAT}");
    let range = format!("{old_sha}..{new_sha}");
    parse_commits(git(checkout, &["log", &fmt, &range]).as_deref())
}

/// The repo-relative paths one commit touched; `[]` when git declined or
/// the commit touched nothing (a merge, an empty commit) — the two are not
/// worth telling apart to a caller that lists filenames.
pub fn commit_files(checkout: &str, sha: &str) -> Vec<String> {
    let out = git(checkout, &["show", "--name-only", "--format=", sha]).unwrap_or_default();
    py_splitlines(&out).into_iter().filter(|l| !l.is_empty()).map(str::to_string).collect()
}

/// A hash prefix -> the full sha of the commit it names in this checkout,
/// or None. Commits only: a branch name resolves to nothing here.
pub fn resolve_commit_sha(checkout: &str, prefix: &str) -> Option<String> {
    let spec = format!("{prefix}^{{commit}}");
    let out = git(checkout, &["rev-parse", "--verify", "--quiet", &spec])?;
    let s = py_strip(&out);
    (!s.is_empty()).then(|| s.to_string())
}

/// How many commits are not reachable from any remote ref; zero when git
/// cannot say.
///
/// A raw count, not the Unpushed tier: with no remotes `--not --remotes`
/// excludes nothing, so a Remoteless Repo answers with its *whole* history.
/// Only the Watch asks, and only for the *fall* in the number that means a
/// push happened — which is why `standup watch` needed no change under
/// ADR 0006 § Consequences. The tier itself is `unpushed`, which is empty
/// there by decision.
pub fn unpushed_count(checkout: &str) -> i64 {
    let out = git(checkout, &["rev-list", "--count", "HEAD", "--not", "--remotes"]).unwrap_or_default();
    py_strip(&out).parse::<i64>().unwrap_or(0)
}

/// Every checkout of the repo containing `toplevel`, main first — or None
/// when git could not answer, which callers must not read as "no worktrees".
///
/// Only a caller that *watches* the list for changes needs that distinction;
/// everyone else wants [`checkout_paths`].
pub fn worktrees(toplevel: &str) -> Option<Vec<String>> {
    let out = git(toplevel, &["worktree", "list", "--porcelain"])?;
    Some(
        py_splitlines(&out)
            .into_iter()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(str::to_string)
            .collect(),
    )
}

/// The repo's checkouts that exist on disk, main first — the list to walk.
///
/// Never empty: when git declines, or when every path it named has since been
/// removed, the answer is `toplevel` itself. A caller about to read one repo
/// is better served by the path it was given than by an empty list it has to
/// guard, and every question below already answers safely for a directory
/// that is not there.
pub fn checkout_paths(toplevel: &str) -> Vec<String> {
    let listed: Vec<String> =
        worktrees(toplevel).unwrap_or_default().into_iter().filter(|w| py_isdir(w)).collect();
    if listed.is_empty() {
        vec![toplevel.to_string()]
    } else {
        listed
    }
}

/// Whether the repo has any remote configured. Repo-level, never
/// branch-level: a branch with no upstream in a repo that *does* have a
/// remote is genuinely pending a push, and stays in the Unpushed tier
/// (ADR 0006 § Decision). Worktrees share `git-common-dir`, so this cannot
/// split across a Repo Entry.
pub fn has_remote(path: &str) -> bool {
    git(path, &["remote"]).is_some_and(|out| !py_strip(&out).is_empty())
}

// --------------------------------------------------------------------------
// the Repo Entry
// --------------------------------------------------------------------------

/// Committed-but-not-pushed work. Empty for a Remoteless Repo: with nowhere
/// to push, committed is already terminal, so those commits are Done, not
/// Needs-Decision (ADR 0006 § Decision).
fn unpushed(path: &str, remote: bool) -> Vec<Commit> {
    if !remote {
        return Vec::new();
    }
    let fmt = format!("--format={LOG_FORMAT}");
    let mut out = git(path, &["log", &fmt, "@{upstream}..HEAD"]);
    if out.is_none() {
        // no upstream: anything not reachable from any remote ref
        let cap = format!("-n{UNPUSHED_CAP}");
        out = git(path, &["log", &fmt, &cap, "HEAD", "--not", "--remotes"]);
    }
    let mut commits = parse_commits(out.as_deref());
    commits.truncate(UNPUSHED_CAP);
    commits
}

/// My commits that reached their terminal state within the Recent Window.
///
/// Terminal is repo-relative (ADR 0006 § Decision): pushed (reachable from a
/// remote ref) for a normal repo, merely committed for a Remoteless Repo —
/// `--branches` is the local mirror of `--remotes`, "everywhere this repo's
/// work has landed". Do not "fix" this back to an early return: a Remoteless
/// Repo has no Unpushed tier, so this is the only place its commits are ever
/// reported.
///
/// `--since` is written as Python's `since.isoformat()` of the UTC instant;
/// Python passes whatever offset the caller's datetime carried, which names
/// the same instant, so git selects the same commits.
fn done(path: &str, since: &DateTime<Utc>, user_email: Option<&str>, remote: bool) -> Vec<Commit> {
    let scope = if remote { "--remotes" } else { "--branches" };
    let fmt = format!("--format={LOG_FORMAT}");
    let since_arg = format!("--since={}", py_isoformat_utc(since));
    let mut commits = parse_commits(git(path, &["log", &fmt, &since_arg, scope]).as_deref());
    if let Some(email) = user_email.filter(|e| !e.is_empty()) {
        commits.retain(|c| c.author_email == email);
    }
    commits.truncate(UNPUSHED_CAP);
    commits
}

/// Map a cwd to (its checkout's toplevel, realpath of git-common-dir).
///
/// The raw git question. The *domain* question — which Repo Entry owns this
/// directory — is `universe::owner_of`, which is what callers outside this
/// module want: it promotes a worktree to its main checkout and answers for a
/// directory that is not in a repo at all.
pub fn resolve_checkout(cwd: &str) -> Option<(String, String)> {
    if !py_isdir(cwd) {
        return None;
    }
    // One spawn for both answers. `rev-parse` with two arguments succeeds
    // exactly when each would alone (it stops at the first it cannot answer),
    // so a failure here is the same `None` the two-spawn form returned. A
    // success with anything but the plain shape — two non-empty lines — is
    // asked the old way, one question per spawn, so odd cases (a path with a
    // newline in it) cannot read differently.
    let out = git(cwd, &["rev-parse", "--show-toplevel", "--git-common-dir"])?;
    let plain = out.strip_suffix('\n').map(|o| o.split('\n').collect::<Vec<_>>()).and_then(|l| match l[..] {
        [t, c] if !py_strip(t).is_empty() && !py_strip(c).is_empty() => Some((format!("{t}\n"), format!("{c}\n"))),
        _ => None,
    });
    let (toplevel, common) = match plain {
        Some((t, c)) => (Some(t), Some(c)),
        None => (git(cwd, &["rev-parse", "--show-toplevel"]), git(cwd, &["rev-parse", "--git-common-dir"])),
    };
    let (toplevel, common) = match (toplevel, common) {
        (Some(t), Some(c)) if !t.is_empty() && !c.is_empty() => (t, c),
        _ => return None,
    };
    let toplevel = py_strip(&toplevel).to_string();
    let mut common = py_strip(&common).to_string();
    if !common.starts_with('/') {
        // os.path.join(toplevel, common)
        common = if toplevel.is_empty() || toplevel.ends_with('/') {
            format!("{toplevel}{common}")
        } else {
            format!("{toplevel}/{common}")
        };
    }
    let real = py_realpath(&common);
    Some((toplevel, real))
}

/// Where one repo's checkouts are: the cheap half of what an entry needs
/// (one `git worktree list`), enough to name the repo — its Target is
/// `(basename(main), main)` — without asking it anything else.
pub struct Located {
    main: String,
    /// the checkouts to walk, one per distinct realpath, in listing order
    checkouts: Vec<String>,
}

impl Located {
    /// The main checkout's path, which is the Repo Entry's `main_path`.
    pub fn main_path(&self) -> &str {
        &self.main
    }

    /// The Repo Entry's name.
    pub fn name(&self) -> String {
        py_basename(&self.main).to_string()
    }
}

fn locate(toplevel: &str) -> Located {
    let listed = checkout_paths(toplevel);
    let main = listed[0].clone();
    let mut seen: HashSet<String> = HashSet::new();
    let checkouts = listed.into_iter().filter(|wt| seen.insert(py_realpath(wt))).collect();
    Located { main, checkouts }
}

/// A [`Located`] plus the two repo-level facts every per-checkout question
/// depends on.
struct RepoHead<'a> {
    at: &'a Located,
    user_email: Option<String>,
    remote: bool,
}

fn repo_head(at: &Located) -> RepoHead<'_> {
    let email = git(&at.main, &["config", "user.email"]).unwrap_or_default();
    let user_email = Some(py_strip(&email)).filter(|e| !e.is_empty()).map(str::to_string);
    // asked once at the repo, not once per worktree: remote config is common
    let remote = has_remote(&at.main);
    RepoHead { at, user_email, remote }
}

/// One independent git question about one repo. `repo` indexes the heads and
/// `checkout` indexes that head's checkouts.
#[derive(Clone, Copy)]
enum Ask {
    Branch { repo: usize, checkout: usize },
    Status { repo: usize, checkout: usize },
    Unpushed { repo: usize, checkout: usize },
    Done { repo: usize },
}

/// The answer to an [`Ask`], tagged the same way so it can be filed back.
enum Answer {
    Branch(String),
    Status(Vec<PendingFile>),
    Unpushed(Vec<Commit>),
    Done(Vec<Commit>),
}

/// Every Repo Entry for `heads`, in order.
///
/// The per-checkout questions (branch, status, unpushed) and the per-repo
/// `done` question are all independent of each other, so they go to the pool
/// as one flat list rather than one repo at a time: a repo with thirty
/// worktrees no longer serialises its ninety git calls behind one worker
/// while the other fifteen sit idle. Each answer is filed back by the index
/// its question carried, so the entries are exactly what asking them one after
/// another would have produced.
fn build_entries(heads: &[RepoHead<'_>], since: &DateTime<Utc>) -> Vec<RepoEntry> {
    let mut asks: Vec<Ask> = Vec::new();
    for (repo, head) in heads.iter().enumerate() {
        asks.push(Ask::Done { repo });
        for checkout in 0..head.at.checkouts.len() {
            asks.push(Ask::Status { repo, checkout });
            asks.push(Ask::Unpushed { repo, checkout });
            asks.push(Ask::Branch { repo, checkout });
        }
    }
    let answers = crate::prof::span("discover.phase2b", || {
        pool(&asks, |ask| match *ask {
            Ask::Branch { repo, checkout } => Answer::Branch(branch(&heads[repo].at.checkouts[checkout])),
            Ask::Status { repo, checkout } => Answer::Status(
                status(&heads[repo].at.checkouts[checkout], false)
                    .into_iter()
                    .map(|(p, code)| PendingFile::new(code, p))
                    .collect(),
            ),
            Ask::Unpushed { repo, checkout } => {
                Answer::Unpushed(unpushed(&heads[repo].at.checkouts[checkout], heads[repo].remote))
            }
            Ask::Done { repo } => {
                let h = &heads[repo];
                Answer::Done(done(&h.at.main, since, h.user_email.as_deref(), h.remote))
            }
        })
    });

    let mut entries: Vec<RepoEntry> = heads
        .iter()
        .map(|h| {
            let mut entry = RepoEntry::new(py_basename(&h.at.main), h.at.main.clone());
            entry.has_remote = h.remote;
            entry.checkouts = h
                .at
                .checkouts
                .iter()
                .map(|wt| Checkout::new(wt.clone(), String::new(), *wt == h.at.main))
                .collect();
            entry
        })
        .collect();
    for (ask, answer) in asks.iter().zip(answers) {
        match (*ask, answer) {
            (Ask::Branch { repo, checkout }, Answer::Branch(b)) => entries[repo].checkouts[checkout].branch = b,
            (Ask::Status { repo, checkout }, Answer::Status(p)) => entries[repo].checkouts[checkout].pending = p,
            (Ask::Unpushed { repo, checkout }, Answer::Unpushed(u)) => {
                entries[repo].checkouts[checkout].unpushed = u
            }
            (Ask::Done { repo }, Answer::Done(d)) => entries[repo].done = d,
            _ => unreachable!("an answer is always the kind its question was"),
        }
    }

    for entry in entries.iter_mut() {
        // drop done commits that are still sitting in an unpushed list (belt & braces)
        let unpushed_shas: HashSet<&str> =
            entry.checkouts.iter().flat_map(|co| co.unpushed.iter().map(|c| c.sha.as_str())).collect();
        let kept: Vec<Commit> =
            entry.done.iter().filter(|c| !unpushed_shas.contains(c.sha.as_str())).cloned().collect();
        entry.done = kept;
    }
    entries
}

/// `ThreadPoolExecutor(max_workers=min(MAX_GIT_WORKERS, len(items))).map(fn,
/// items)`: run `f` over `items` on up to 16 scoped threads
/// (`std::thread::scope` — threads that may borrow from this stack frame
/// because they are joined before it returns), results in input order.
pub(crate) fn pool<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    if items.is_empty() {
        return Vec::new();
    }
    let workers = MAX_GIT_WORKERS.min(items.len());
    let next = AtomicUsize::new(0);
    let slots: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= items.len() {
                    break;
                }
                let r = f(&items[i]);
                slots.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(r);
            });
        }
    });
    slots
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .map(|r| r.expect("every slot filled once the scope has joined"))
        .collect()
}

/// Where every repo the given cwds fall in keeps its checkouts, one per repo
/// (keyed on the realpath of `git-common-dir`), in the order each repo was
/// first seen. The cheap half of [`discover_repos`]: enough to name each repo,
/// and to pick the one a view is about before asking it anything more.
pub fn locate_repos<S: AsRef<str> + Sync>(cwds: &[S]) -> Vec<Located> {
    // order-preserving dedup, as dict.fromkeys
    let mut seen_cwd: HashSet<&str> = HashSet::new();
    let unique_cwds: Vec<&str> =
        cwds.iter().map(|c| c.as_ref()).filter(|c| seen_cwd.insert(c)).collect();

    // Phase 1: resolve cwds -> repo keys in parallel, then dedup keeping first-seen order.
    let resolved = crate::prof::span("discover.phase1", || pool(&unique_cwds, |c| resolve_checkout(c)));
    let mut top_of_key: IndexMap<String, String> = IndexMap::new();
    for (toplevel, key) in resolved.into_iter().flatten() {
        top_of_key.entry(key).or_insert(toplevel);
    }
    let order: Vec<&String> = top_of_key.values().collect();

    // Phase 2a: where each repo's checkouts are.
    crate::prof::span("discover.phase2a", || pool(&order, |toplevel| locate(toplevel)))
}

/// The Repo Entries of the given repos, in order: every question git is asked
/// about them, on the worker pool.
pub fn entries_of(located: &[&Located], since: DateTime<Utc>) -> Vec<RepoEntry> {
    let heads = crate::prof::span("discover.phase2a-facts", || pool(located, |at| repo_head(at)));
    build_entries(&heads, &since)
}

/// Every Repo Entry the given cwds fall in, one per repo (keyed on the
/// realpath of `git-common-dir`), in the order each repo was first seen.
pub fn discover_repos<S: AsRef<str> + Sync>(cwds: &[S], since: DateTime<Utc>) -> Vec<RepoEntry> {
    let located = locate_repos(cwds);
    let all: Vec<&Located> = located.iter().collect();
    entries_of(&all, since)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitlines_keeps_the_record_separator() {
        assert_eq!(py_splitlines("a\x1fb\r\nc\u{2028}d\n"), vec!["a\x1fb", "c", "d"]);
    }

    #[test]
    fn isoformat_matches_python() {
        let dt = DateTime::parse_from_rfc3339("2026-12-02T10:00:00+00:00").unwrap().with_timezone(&Utc);
        assert_eq!(py_isoformat_utc(&dt), "2026-12-02T10:00:00+00:00");
        let dt = DateTime::parse_from_rfc3339("2026-12-02T10:00:00.123456789Z").unwrap().with_timezone(&Utc);
        assert_eq!(py_isoformat_utc(&dt), "2026-12-02T10:00:00.123456+00:00");
    }

    #[test]
    fn a_commit_line_parses_to_utc_and_a_bad_one_is_dropped() {
        let out = "abc\x1fab\x1fsubj\x1f2026-12-03T10:00:00+01:00\x1fe@x\x1fN\nbad line\n\
                   abc\x1fab\x1fsubj\x1fnot-a-date\x1fe@x\x1fN\n";
        let cs = parse_commits(Some(out));
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].when.to_rfc3339(), "2026-12-03T09:00:00+00:00");
        assert_eq!((cs[0].author_email.as_str(), cs[0].author_name.as_str()), ("e@x", "N"));
    }

    #[test]
    fn text_mode_translates_newlines_like_python() {
        assert_eq!(py_text(b"a\r\nb\rc\n".to_vec()), "a\nb\nc\n");
    }

    #[test]
    #[should_panic(expected = "UnicodeDecodeError: 'utf-8' codec can't decode byte 0xff in position 1: invalid start byte")]
    fn a_non_utf8_answer_fails_as_python_does() {
        py_text(b"a\xff\r\n".to_vec());
    }

    #[test]
    fn basename_and_realpath_follow_os_path() {
        assert_eq!(py_basename("/a/b/tt"), "tt");
        assert_eq!(py_basename("/a/b/"), "");
        assert_eq!(py_realpath("/nonexistent-standup/x/../y"), "/nonexistent-standup/y");
    }
}
