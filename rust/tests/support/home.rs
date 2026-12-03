//! A throwaway home directory — the Rust twin of `tests/conftest.py`'s
//! `fake_home`, `projects_dir` and `codex_dir` fixtures.
//!
//! The suite must run with no real `~/.claude`, `~/.codex` or `~/.standup`
//! in reach: `~/.standup` is a **durable** root holding Session Briefs and
//! Audits that nothing can recompute (ADR 0001 § the Derived Cache), so a test
//! that wrote there would destroy the user's data.
//!
//! **Difference from Python, on purpose:** conftest repoints `$HOME` and
//! rebinds module constants (`artifacts.ROOT`, `cache.CACHE_PATH`,
//! `install.SETTINGS`). Rust tests run in threads of one process, so the
//! process `HOME` is never touched; instead the Rust modules take their roots
//! as explicit parameters and a test passes them from this struct. If a ported
//! module still reads `HOME` internally, that is a port bug to report, not a
//! reason to mutate the environment here.
//!
//! The git-config isolation half of conftest lives in `support/repos.rs`
//! (`repos::isolate`), which every scratch-repo builder calls.
//!
//! Layout, as conftest builds it:
//!
//! ```text
//! <tmp>/.claude/projects/     (the Scan Universe's Claude root; `projects_dir`)
//! <tmp>/.claude/settings.json (path only; `install.SETTINGS`)
//! <tmp>/.codex/               (the Codex root; `codex_dir`)
//! <tmp>/.standup/             (the durable root; `artifacts.ROOT`)
//! <tmp>/.standup/cache/cache.db (path only; `cache.CACHE_PATH`)
//! ```
//!
//! Include with `#[path = "support/home.rs"] mod home;`.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

/// A fake `$HOME` in a tempdir, deleted on drop. Directories (not files) are
/// created eagerly; `settings.json` and the cache db are paths only.
pub struct FakeHome {
    dir: TempDir,
}

impl FakeHome {
    pub fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let home = FakeHome { dir };
        fs::create_dir_all(home.projects_dir()).unwrap();
        fs::create_dir_all(home.codex_dir()).unwrap();
        fs::create_dir_all(home.standup_root()).unwrap();
        home
    }

    /// The fake home itself (`fake_home`).
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// `~/.claude`.
    pub fn claude_dir(&self) -> PathBuf {
        self.path().join(".claude")
    }

    /// `~/.claude/projects` — the Scan Universe's root (`projects_dir`).
    pub fn projects_dir(&self) -> PathBuf {
        self.claude_dir().join("projects")
    }

    /// `~/.codex` (`codex_dir`).
    pub fn codex_dir(&self) -> PathBuf {
        self.path().join(".codex")
    }

    /// `~/.standup` — the durable root (`artifacts.ROOT`).
    pub fn standup_root(&self) -> PathBuf {
        self.path().join(".standup")
    }

    /// `~/.standup/cache/cache.db` (`cache.CACHE_PATH`); the file is not
    /// created.
    pub fn cache_path(&self) -> PathBuf {
        self.standup_root().join("cache").join("cache.db")
    }

    /// `~/.claude/settings.json` (`install.SETTINGS`); not created.
    pub fn settings_path(&self) -> PathBuf {
        self.claude_dir().join("settings.json")
    }
}

impl Default for FakeHome {
    fn default() -> Self {
        Self::new()
    }
}
