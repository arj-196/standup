//! Scratch git repos: with and without a remote, with a worktree — the Rust
//! twin of `tests/support/repos.py`.
//!
//! `gitstate` shells out to real `git` and asks it real questions — worktree
//! list, porcelain status, `@{upstream}..HEAD`, `git remote`. Faking that
//! surface would be faking the thing under test, so these helpers build actual
//! repositories in a tmp dir. `git` is the one external binary the suite
//! needs; nothing here touches the network.
//!
//! The three shapes that matter to the domain:
//!
//! * **no remote** — a Remoteless Repo, where committed is already terminal
//!   (ADR 0006 § Decision), so its commits are Done and it has no Unpushed tier;
//! * **with a remote** — a bare repo beside the checkout, standing in for
//!   `origin`, so a commit is Unpushed until `push()`;
//! * **with a worktree** — two checkouts sharing one `git-common-dir`, which is
//!   the identity `gitstate` folds a Repo Entry on.
//!
//! Every repo carries its own `user.email`/`user.name` in local config:
//! `gitstate` filters Done commits by the repo's configured email. Identity is
//! *only* in that config (no `GIT_AUTHOR_*` env), so a test can still commit as
//! a stranger with `git -c user.email=…`.
//!
//! **Isolation.** Python's conftest cuts global and system git config out for
//! the whole run. The Rust twin is [`isolate`], called by every builder here:
//! once per test binary it sets `GIT_CONFIG_GLOBAL=/dev/null`,
//! `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_SYSTEM=/dev/null`,
//! `GIT_TERMINAL_PROMPT=0` and drops `GIT_DIR` in the *process* environment —
//! process-wide because `gitstate`'s own `git` children inherit it, and those
//! are the answers under test. `HOME` is not moved.
//!
//! **Fixed dates.** `RepoOpts::date` (or `ScratchRepo::date`, settable between
//! commits) pins `GIT_AUTHOR_DATE` and `GIT_COMMITTER_DATE` on every git the
//! repo runs, so commit hashes are stable (ADR 0008 § the parity bar).
//!
//! Include it from a test crate with `#[path = "support/repos.rs"] mod repos;`.

// Each test crate that includes this file uses a different subset of it.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use tempfile::TempDir;

pub const USER_NAME: &str = "Standup Tests";
pub const USER_EMAIL: &str = "tests@standup.invalid";
/// `ScratchRepo.write`'s default text.
pub const PLACEHOLDER: &str = "placeholder\n";

const ISOLATION: [(&str, &str); 4] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_SYSTEM", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
];

static ISOLATE: Once = Once::new();

/// Cut the developer's global and system git config out of this test
/// process, once. Every test that reaches git goes through a builder here
/// first, so the `Once` has run before any `gitstate` call reads the env.
pub fn isolate() {
    ISOLATE.call_once(|| {
        for (k, v) in ISOLATION {
            std::env::set_var(k, v);
        }
        std::env::remove_var("GIT_DIR");
    });
}

/// Run git with the isolation applied to the child too; panics on failure
/// (`check=True`), returns stdout stripped.
fn run_git(dir: Option<&Path>, args: &[&str], date: Option<&str>) -> String {
    isolate();
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.arg("-C").arg(d);
    }
    cmd.args(args);
    for (k, v) in ISOLATION {
        cmd.env(k, v);
    }
    cmd.env_remove("GIT_DIR");
    if let Some(d) = date {
        cmd.env("GIT_AUTHOR_DATE", d).env("GIT_COMMITTER_DATE", d);
    }
    let out = cmd.output().expect("git is on PATH");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("git answered UTF-8").trim().to_string()
}

/// One checkout. A worktree is a `ScratchRepo` too — same operations, a
/// different path into the same repository.
#[derive(Debug, Clone, PartialEq)]
pub struct ScratchRepo {
    pub path: PathBuf,
    pub remote_path: Option<PathBuf>,
    /// pinned `GIT_AUTHOR_DATE`/`GIT_COMMITTER_DATE`, any format git accepts
    pub date: Option<String>,
}

impl ScratchRepo {
    /// `path` as the `str` every `gitstate` question takes.
    pub fn p(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    pub fn git(&self, args: &[&str]) -> String {
        run_git(Some(&self.path), args, self.date.as_deref())
    }

    /// Write a file in the checkout, creating parents. Leaves it untracked
    /// or modified — i.e. as a pending change — until `commit()`.
    pub fn write(&self, rel: &str, text: &str) -> PathBuf {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parents");
        }
        fs::write(&p, text).expect("write file");
        p
    }

    /// `write(rel)` with the default text.
    pub fn write_placeholder(&self, rel: &str) -> PathBuf {
        self.write(rel, PLACEHOLDER)
    }

    /// Stage everything and commit; return the **short** sha — the one a
    /// Session's `git commit` stdout announces, and so the join key a fixture
    /// Session uses to claim this commit.
    pub fn commit(&self, message: &str) -> String {
        self.commit_files(message, &[])
    }

    /// `commit(message, files=[...])`: stage only `files` (all, when empty).
    pub fn commit_files(&self, message: &str, files: &[&str]) -> String {
        let mut add = vec!["add"];
        if files.is_empty() {
            add.push("-A");
        } else {
            add.extend_from_slice(files);
        }
        self.git(&add);
        self.git(&["commit", "-m", message]);
        self.git(&["rev-parse", "--short", "HEAD"])
    }

    /// Add a worktree on a new branch, and return it as its own checkout.
    pub fn add_worktree(&self, path: impl AsRef<Path>, branch: &str) -> ScratchRepo {
        let path = path.as_ref();
        self.git(&["worktree", "add", "-b", branch, &path.to_string_lossy()]);
        ScratchRepo {
            path: path.to_path_buf(),
            remote_path: self.remote_path.clone(),
            date: self.date.clone(),
        }
    }

    /// Push the current branch to `origin`, setting its upstream.
    pub fn push(&self) {
        let b = self.branch();
        self.push_branch(&b);
    }

    /// `push(branch=...)`.
    pub fn push_branch(&self, branch: &str) {
        assert!(
            self.remote_path.is_some(),
            "this scratch repo has no remote — make_repo(remote=True)"
        );
        self.git(&["push", "-u", "origin", branch]);
    }

    pub fn branch(&self) -> String {
        self.git(&["rev-parse", "--abbrev-ref", "HEAD"])
    }

    pub fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"])
    }

    pub fn short_head(&self) -> String {
        self.git(&["rev-parse", "--short", "HEAD"])
    }
}

/// `make_repo`'s keyword options.
#[derive(Debug, Clone)]
pub struct RepoOpts {
    pub remote: bool,
    pub initial_commit: bool,
    pub date: Option<String>,
}

impl Default for RepoOpts {
    fn default() -> Self {
        RepoOpts { remote: false, initial_commit: true, date: None }
    }
}

impl RepoOpts {
    pub fn remote() -> Self {
        RepoOpts { remote: true, ..Default::default() }
    }
}

/// Create a repo at `path`, on `main`.
///
/// `remote: true` puts a bare repo beside it (`<name>.git`) as `origin` and —
/// if there is an initial commit — pushes it, so the checkout starts level
/// with its upstream and the *next* commit is the Unpushed one. Without a
/// remote the result is a Remoteless Repo (ADR 0006 § Decision).
pub fn make_repo(path: impl AsRef<Path>, opts: RepoOpts) -> ScratchRepo {
    let path = path.as_ref().to_path_buf();
    fs::create_dir_all(&path).expect("create repo dir");
    let mut repo = ScratchRepo { path: path.clone(), remote_path: None, date: opts.date.clone() };
    repo.git(&["init", "-b", "main"]);
    repo.git(&["config", "user.name", USER_NAME]);
    repo.git(&["config", "user.email", USER_EMAIL]);
    repo.git(&["config", "commit.gpgsign", "false"]);

    if opts.remote {
        let name = path.file_name().expect("repo path has a name").to_string_lossy();
        let bare = path.parent().expect("repo path has a parent").join(format!("{name}.git"));
        run_git(None, &["init", "--bare", "-b", "main", &bare.to_string_lossy()], None);
        repo.git(&["remote", "add", "origin", &bare.to_string_lossy()]);
        repo.remote_path = Some(bare);
    }

    if opts.initial_commit {
        repo.write("README.md", "# scratch\n");
        repo.commit("Initial commit");
        if opts.remote {
            repo.push();
        }
    }
    repo
}

/// The conftest's `tmp_path` + `scratch_repo` factory: one temp dir per test,
/// repos land under it by name. The root is canonicalised (macOS's
/// `/var` -> `/private/var`), because git answers with real paths and the
/// tests compare against these.
pub struct Scratch {
    _dir: TempDir,
    pub root: PathBuf,
}

impl Scratch {
    pub fn new() -> Self {
        isolate();
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonical tempdir");
        Scratch { _dir: dir, root }
    }

    /// `tmp_path / name`.
    pub fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// `tmp_path / name` as a `String`.
    pub fn p(&self, name: &str) -> String {
        self.path(name).to_string_lossy().into_owned()
    }

    /// `scratch_repo(name, **kwargs)`.
    pub fn repo(&self, name: &str, opts: RepoOpts) -> ScratchRepo {
        make_repo(self.path(name), opts)
    }
}

impl Default for Scratch {
    fn default() -> Self {
        Self::new()
    }
}
