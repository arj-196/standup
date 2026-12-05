//! The Scan Universe: the one module that answers "what does Standup see"
//! (ADR 0001 § one module owns the scan). Port of the retired Python build's `universe.py`.
//!
//! Every view asks the same four questions — what Sessions exist, what Repo
//! Entries they discovered, which Repo Entry owns a directory, and which
//! Session here is newest — and this module owns them, hiding three things a
//! view has no business knowing:
//!
//! * **the Derived Cache's lifecycle.** Opened once per command and flushed on
//!   every path out, error paths included (ADR 0001 § the Derived Cache). Here
//!   that is `Drop` on [`Universe`] (RAII — Rust's `with` block): an early
//!   `return`, a `?` and a panic all run it.
//! * **where the logs live, and the one way looking for them fails.** The
//!   hidden `--projects-dir`/`--codex-dir` overrides ([`ProjectsDirArgs`]) and
//!   the "no Claude Code logs found" message are declared once here. Two
//!   agents' logs make one Scan Universe (ADR 0001 § two dialects, one
//!   reading): a `cwd` is a `cwd` whichever wrote it.
//! * **Repo Entry identity.** `git rev-parse --git-common-dir`, the rule that
//!   folds worktrees into their main checkout (CONTEXT.md → Repo Entry).
//!
//! Path resolution lives here too, which is why `handles` imports no git: a
//! Project Handle is pure name matching over a list of Targets, and turning a
//! *path* into one of those Targets is a question about the Universe.
//!
//! **Rust shape.** Python memoizes into plain attributes behind `self`; here
//! the memos sit in `OnceCell`/`RefCell` (*interior mutability*: a cache
//! filled behind `&self`), so a view can hold `u.sessions()` while it asks
//! `u.resolve_repo(..)` — the borrow checker would refuse that over `&mut self`.

use std::cell::{OnceCell, RefCell, RefMut};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;

use crate::cache::{self as cache_mod, DerivedCache};
use crate::gitstate;
use crate::handles::{self, HandleError, Target};
use crate::join;
use crate::logs::{self, Roots};
use crate::models::{RepoEntry, Session};
use crate::transcript;

pub const DEFAULT_PROJECTS_DIR: &str = logs::DEFAULT_PROJECTS_DIR;
pub const DEFAULT_CODEX_DIR: &str = logs::DEFAULT_CODEX_DIR;

/// The Scan Universe cannot be read: no Claude Code or Codex logs where they
/// live. Carries the full, ready-to-print message (Python's `Exception(msg)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniverseError(pub String);

impl fmt::Display for UniverseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UniverseError {}

/// What a Universe question that resolves a repo can fail with: Python raises
/// either `UniverseError` or `handles.HandleError` from the same call, and the
/// CLI prints both the same way (`cli._USER_ERRORS`). An *enum with data* —
/// one variant per Python exception class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupError {
    Universe(UniverseError),
    Handle(HandleError),
}

impl fmt::Display for LookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LookupError::Universe(e) => e.fmt(f),
            LookupError::Handle(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for LookupError {}

impl From<UniverseError> for LookupError {
    fn from(e: UniverseError) -> Self {
        LookupError::Universe(e)
    }
}

impl From<HandleError> for LookupError {
    fn from(e: HandleError) -> Self {
        LookupError::Handle(e)
    }
}

/// The Repo Entry a directory belongs to — the answer to "which Repo Entry
/// owns this cwd", not a domain term of its own (CONTEXT.md names no *owner*).
///
/// `key` is the identity a Repo Entry is folded on — the realpath of
/// `git rev-parse --git-common-dir`, which worktrees share with their main
/// checkout and independent clones never do (CONTEXT.md → Repo Entry).
///
/// A directory outside git has no Repo Entry, but still has to be *grouped*
/// somewhere (the `cost` view spans Sessions with no git footprint at all), so
/// it owns itself: `key` is its realpath and `is_repo` is false. Callers that
/// only speak in Repo Entries drop those; nobody has to reinvent the fallback.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Owner {
    pub key: String,
    pub path: String,
    pub is_repo: bool,
}

impl Owner {
    /// `os.path.basename(path.rstrip("/")) or path`.
    pub fn name(&self) -> String {
        let base = py_basename(self.path.trim_end_matches('/'));
        if base.is_empty() { self.path.clone() } else { base.to_string() }
    }

    pub fn as_target(&self) -> Target {
        Target::new(self.name(), self.path.clone())
    }
}

/// `os.path.basename`: everything after the last `/`.
fn py_basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// `os.path.dirname`: everything before the last `/`, trailing slashes
/// dropped unless the head is all slashes.
fn py_dirname(p: &str) -> String {
    let i = p.rfind('/').map_or(0, |i| i + 1);
    let head = &p[..i];
    if !head.is_empty() && head.chars().any(|c| c != '/') {
        head.trim_end_matches('/').to_string()
    } else {
        head.to_string()
    }
}

/// `os.path.isdir`: follows symlinks, false for anything unreadable or empty.
fn py_isdir(p: &str) -> bool {
    !p.is_empty() && Path::new(p).is_dir()
}

/// The Repo Entry's main checkout, given any of its checkouts.
///
/// Derived from the common dir rather than asked of `git worktree list`: the
/// common dir of a worktree *is* the main checkout's `.git`, so the main
/// checkout is its parent — free, where a worktree walk would be one more git
/// subprocess per repo on paths (shell completion) that were tuned to avoid
/// exactly that. Anything unusual (a separate git dir, a bare repo) fails the
/// shape test and keeps the checkout git actually reported.
fn main_checkout(toplevel: &str, common: &str) -> String {
    if py_basename(common) != ".git" {
        return toplevel.to_string();
    }
    let parent = py_dirname(common);
    if py_isdir(&parent) { parent } else { toplevel.to_string() }
}

/// Which Repo Entry owns this directory — the one implementation of the rule.
///
/// `None` only when there is no directory to ask about (`None` or `""`); a
/// directory that exists but is not in a repo owns itself (see [`Owner`]).
pub fn owner_of(cwd: Option<&str>) -> Option<Owner> {
    let cwd = cwd.filter(|c| !c.is_empty())?;
    match gitstate::resolve_checkout(cwd) {
        None => Some(Owner {
            key: crate::fragments::realpath(cwd),
            path: cwd.to_string(),
            is_repo: false,
        }),
        Some((toplevel, key)) => {
            let path = main_checkout(&toplevel, &key);
            Some(Owner { key, path, is_repo: true })
        }
    }
}

/// `os.path.expanduser(DEFAULT_PROJECTS_DIR)` — the hidden flag's default,
/// read off `$HOME` when the parser is built, as Python's is.
pub fn default_projects_dir() -> String {
    logs::path_str(&Roots::default(None, None).claude.unwrap_or_default())
}

/// `os.path.expanduser(DEFAULT_CODEX_DIR)`.
pub fn default_codex_dir() -> String {
    logs::path_str(&Roots::default(None, None).codex.unwrap_or_default())
}

/// The hidden `--projects-dir` and `--codex-dir` overrides, declared in one
/// place — one per log root (ADR 0001 § two dialects, one reading). Python's
/// `add_projects_dir_argument(parser)`; a subcommand `#[command(flatten)]`s
/// it (or `ProjectsDirArgs::augment_args(cmd)` on a builder `Command`).
///
/// Hidden is a decision, not an omission (CLAUDE.md § CLI help): they are test
/// and debugging entry points, and listing them would invite them to be
/// configured.
#[derive(clap::Args, Debug, Clone, PartialEq, Eq)]
pub struct ProjectsDirArgs {
    #[arg(long = "projects-dir", hide = true, default_value_t = default_projects_dir())]
    pub projects_dir: String,
    #[arg(long = "codex-dir", hide = true, default_value_t = default_codex_dir())]
    pub codex_dir: String,
}

/// `entries(since)`'s memo: the `since` it was computed for, and the answer.
type EntriesMemo = (DateTime<Utc>, Rc<Vec<RepoEntry>>);

/// One command's view of the Scan Universe, over one open Derived Cache.
///
/// Every answer is computed once and reused: a command that resolves a repo,
/// reads its Sessions and then names the newest one parses the logs a single
/// time. Construct it with [`open_universe`], which owns the cache's
/// lifecycle; the cache is flushed when the Universe is dropped.
pub struct Universe {
    /// the log roots this command reads
    pub roots: Roots,
    /// the open Derived Cache, borrowed mutably per question ([`Universe::cache`])
    cache: RefCell<Box<dyn DerivedCache>>,
    sessions: OnceCell<Vec<Session>>,
    owners: RefCell<HashMap<String, Option<Owner>>>,
    /// `(since, entries)`: recomputed when asked for a different `since`.
    /// `Rc` so the answer outlives the memo slot it was read from.
    entries: RefCell<Option<EntriesMemo>>,
    flushed: bool,
}

impl Drop for Universe {
    /// Python's `finally: cache.flush()` — runs on every path out.
    fn drop(&mut self) {
        self.flush();
    }
}

impl Universe {
    /// Python's `Universe(roots, cache)`: `roots` is a `Roots`, or one Claude
    /// Code root handed as a bare path (the shape every caller used before
    /// Codex).
    pub fn new(roots: impl Into<Roots>, cache: Box<dyn DerivedCache>) -> Self {
        Universe {
            roots: logs::as_roots(roots),
            cache: RefCell::new(cache),
            sessions: OnceCell::new(),
            owners: RefCell::new(HashMap::new()),
            entries: RefCell::new(None),
            flushed: false,
        }
    }

    /// The open Derived Cache, for the views that read through it
    /// (`cost::scan_session_costs(&u.roots, since, &mut **u.cache())`).
    /// Panics if already borrowed — never the case outside one call here.
    pub fn cache(&self) -> RefMut<'_, Box<dyn DerivedCache>> {
        self.cache.borrow_mut()
    }

    /// Flush the Derived Cache now (idempotent; `Drop` calls it too).
    pub fn flush(&mut self) {
        if !self.flushed {
            self.flushed = true;
            crate::prof::span("cache.flush", || self.cache.get_mut().flush());
        }
    }

    // --- the scan pipeline ---------------------------------------------------

    /// Every Session of the Scan Universe, newest parse served warm.
    pub fn sessions(&self) -> &[Session] {
        self.sessions
            .get_or_init(|| crate::prof::span("scan_sessions", || logs::scan_sessions(&self.roots, &mut **self.cache.borrow_mut())))
    }

    /// The same Sessions, mutable — for `brief::load_for_sessions`, which
    /// attaches each Session's Brief in place, as Python mutates the objects
    /// `sessions()` handed out (`cli`'s inbox `--json` then prints them).
    pub fn sessions_mut(&mut self) -> &mut [Session] {
        self.sessions();
        self.sessions.get_mut().expect("initialised by sessions()")
    }

    /// The Claude Code root alone — for the one consumer whose layout is
    /// Claude's (subagent transcripts, ADR 0004 § the worktree lane).
    pub fn projects_dir(&self) -> Option<&Path> {
        self.roots.claude.as_deref()
    }

    /// The Repo Entries, with their git state attributed to Sessions — the
    /// whole pipeline (scan → discover → attribute) in the one place it lives.
    ///
    /// `since` bounds the Done retrospective only; Needs-Decision Items and
    /// their attribution stay ageless (ADR 0001 § ageless attribution).
    pub fn entries(&self, since: DateTime<Utc>) -> Rc<Vec<RepoEntry>> {
        if let Some((at, entries)) = self.entries.borrow().as_ref() {
            if *at == since {
                return Rc::clone(entries);
            }
        }
        let sessions = self.sessions();
        let cwds: Vec<&str> =
            sessions.iter().filter_map(|s| s.cwd.as_deref()).filter(|c| !c.is_empty()).collect();
        let mut entries = gitstate::discover_repos(&cwds, since);
        crate::prof::span("join.attribute", || join::attribute(&mut entries, sessions, Some(&mut **self.cache.borrow_mut())));
        let entries = Rc::new(entries);
        *self.entries.borrow_mut() = Some((since, Rc::clone(&entries)));
        entries
    }

    /// One Repo Entry — the one a view is about — without asking git anything
    /// about the others (ADR 0001 § One module owns the scan).
    ///
    /// [`entries`](Self::entries) is the whole pipeline over every repo; a view
    /// that names one repo needs every repo's *name* (a Project Handle is
    /// resolved against all of them, and its shortest unambiguous form depends
    /// on all of them) but only that one repo's git state. So: locate every
    /// repo (one `git worktree list` each), hand `pick` the Targets they
    /// make — exactly the ones `entries` would — and read and attribute only
    /// the chosen one. Its result is what `entries` would have held for it,
    /// since attribution is per-entry; when two repos share a Target the later
    /// one wins, as `by_target` over `entries` has it.
    ///
    /// `pick` errors propagate untouched. Returns the Targets, the chosen
    /// one, and its entry.
    pub fn scoped_entry<E>(
        &self,
        since: DateTime<Utc>,
        pick: impl FnOnce(&[Target]) -> Result<Target, E>,
    ) -> Result<(Vec<Target>, Target, RepoEntry), E> {
        let sessions = self.sessions();
        let cwds: Vec<&str> =
            sessions.iter().filter_map(|s| s.cwd.as_deref()).filter(|c| !c.is_empty()).collect();
        let located = gitstate::locate_repos(&cwds);

        // `{Target: repo}`, listed: first-seen position, later repo wins
        let mut by_target: IndexMap<Target, &gitstate::Located> = IndexMap::new();
        for at in &located {
            by_target.insert(Target::new(at.name(), at.main_path().to_string()), at);
        }
        let targets: Vec<Target> = by_target.keys().cloned().collect();
        let hit = pick(&targets)?;
        let at = by_target[&hit];

        let mut entries = gitstate::entries_of(&[at], since);
        crate::prof::span("join.attribute", || {
            join::attribute(&mut entries, sessions, Some(&mut **self.cache.borrow_mut()))
        });
        let entry = entries.pop().expect("one repo in, one entry out");
        Ok((targets, hit, entry))
    }

    // --- identity ------------------------------------------------------------

    /// [`owner_of`], memoized: a Session scan asks about the same handful of
    /// directories hundreds of times, and each miss is two git subprocesses.
    pub fn owner(&self, cwd: Option<&str>) -> Option<Owner> {
        let cwd = cwd.filter(|c| !c.is_empty())?;
        if let Some(hit) = self.owners.borrow().get(cwd) {
            return hit.clone();
        }
        let owner = owner_of(Some(cwd));
        self.owners.borrow_mut().insert(cwd.to_string(), owner.clone());
        owner
    }

    /// Answer [`owner`](Self::owner) for every distinct Session cwd at once, on
    /// the git worker pool.
    ///
    /// A view that asks about *all* Sessions (`targets`, `sessions_in`) would
    /// otherwise pay for each directory's git spawns one after another; the
    /// answers are the same ones `owner` would compute lazily, only computed
    /// side by side. Directories already answered are not asked again.
    fn warm_owners(&self) {
        let mut wanted: Vec<&str> = Vec::new();
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        {
            let owners = self.owners.borrow();
            for s in self.sessions() {
                if let Some(cwd) = s.cwd.as_deref().filter(|c| !c.is_empty()) {
                    if !owners.contains_key(cwd) && seen.insert(cwd) {
                        wanted.push(cwd);
                    }
                }
            }
        }
        let answers = gitstate::pool(&wanted, |cwd| owner_of(Some(cwd)));
        let mut owners = self.owners.borrow_mut();
        for (cwd, owner) in wanted.into_iter().zip(answers) {
            owners.insert(cwd.to_string(), owner);
        }
    }

    /// The Scan Universe as resolvable Project Handles, one per Repo Entry.
    ///
    /// Built from the Session scan, not from git discovery: resolving a handle
    /// needs names and paths, and must not pay for a status walk of every repo.
    ///
    /// A Session can have run in a directory that is no repo at all, and it is
    /// still addressable — `standup session --in <it>` and the completion
    /// candidates both name it. `repos_only` drops those, for the caller whose
    /// answer comes from git: a name the Watch cannot produce a single git
    /// event for is not something it can watch.
    pub fn targets(&self, repos_only: bool) -> Vec<Target> {
        self.warm_owners();
        // `dict.fromkeys(...)`: distinct cwds, first-seen order
        let mut cwds: IndexMap<&str, ()> = IndexMap::new();
        for s in self.sessions() {
            if let Some(cwd) = s.cwd.as_deref().filter(|c| !c.is_empty()) {
                cwds.entry(cwd).or_insert(());
            }
        }
        let mut seen: IndexMap<String, Target> = IndexMap::new();
        for cwd in cwds.keys() {
            let Some(owner) = self.owner(Some(cwd)) else { continue };
            if repos_only && !owner.is_repo {
                continue;
            }
            seen.entry(owner.key.clone()).or_insert_with(|| owner.as_target());
        }
        seen.into_values().collect()
    }

    /// Every Session that ran in one Repo Entry, worktrees included.
    pub fn sessions_in(&self, key: &str) -> Vec<&Session> {
        self.warm_owners();
        self.sessions()
            .iter()
            .filter(|s| self.owner(s.cwd.as_deref()).is_some_and(|o| o.key == key))
            .collect()
    }

    // --- resolution ----------------------------------------------------------

    /// A `<repo>` argument → one project. A path (`.`, `../x`, `~/y`) is
    /// resolved through git; a bare word is a Project Handle (ADR 0005
    /// § Project Handles). `targets: None` means "this Universe's own"; `prog`
    /// is Python's default `"standup"` unless a view names itself.
    pub fn resolve_repo(&self, arg: &str, targets: Option<&[Target]>, prog: &str)
                        -> Result<Target, HandleError> {
        let candidates: Vec<Target> = match targets {
            Some(t) => t.to_vec(),
            None => self.targets(false),
        };
        if !handles::looks_like_path(arg) {
            return handles::resolve_as(arg, &candidates, prog).cloned();
        }

        let p = py_abspath(&py_expanduser(arg));
        if !py_isdir(&p) {
            return Err(HandleError(format!("{prog}: no such directory: {arg}")));
        }
        let owner = match self.owner(Some(&p)) {
            Some(o) if o.is_repo => o,
            _ => return Err(HandleError(format!("{prog}: {} is not inside a git repo", py_repr(arg)))),
        };
        let real_owner = crate::fragments::realpath(&owner.path);
        for t in &candidates {
            if t.path == owner.path || crate::fragments::realpath(&t.path) == real_owner {
                return Ok(t.clone());
            }
        }
        // The Universe knows this repo under a path that is not its main
        // checkout — a layout the common-dir shape test cannot name (a separate
        // git dir). Fold on the identity key, which every checkout shares.
        for t in &candidates {
            if self.owner(Some(&t.path)).is_some_and(|o| o.key == owner.key) {
                return Ok(t.clone());
            }
        }
        Err(HandleError(format!("{prog}: {} has no recorded sessions", handles::shorten_home(&owner.path))))
    }

    /// A Session Handle (any unambiguous `sessionId` prefix) → its log.
    pub fn resolve_session(&self, handle: &str) -> Result<PathBuf, transcript::HandleError> {
        transcript::resolve_handle(&self.roots, handle)
    }

    /// A Session Handle *and* a repo: confirm the handle belongs to that Repo
    /// Entry. (Python's default `prog` is `"standup session"`.)
    ///
    /// `standup st session <handle>` names a repo it does not strictly need — a
    /// Session Handle already implies its repo. Rather than reject the pair
    /// (which made the object-first spelling useless the moment you pasted a
    /// handle into it) or ignore the repo (which would answer about a different
    /// project without saying so), the repo becomes a *constraint*: the same
    /// rule ADR 0005 § two grammars applies to `@<hash>`, where naming a repo
    /// means the answer must come from it.
    pub fn check_session_in(&self, log_path: &Path, repo: &str, prog: &str) -> Result<(), LookupError> {
        let hit = self.resolve_repo(repo, None, prog)?;
        let want = match self.owner(Some(&hit.path)) {
            Some(o) if o.is_repo => o,
            _ => return Err(UniverseError(format!("{prog}: {} is not a git repo", hit.name)).into()),
        };

        let sid = logs::session_id_of(log_path);
        let session = self.sessions().iter().find(|s| s.session_id == sid);
        let found = session.and_then(|s| self.owner(s.cwd.as_deref()));
        if found.as_ref().is_some_and(|f| f.key == want.key) {
            return Ok(());
        }
        let cwd = session.and_then(|s| s.cwd.as_deref()).filter(|c| !c.is_empty());
        let where_ = match (&found, cwd) {
            (Some(f), _) if f.is_repo => f.name(),
            (_, Some(cwd)) => handles::shorten_home(cwd),
            _ => "an unknown directory".to_string(),
        };
        let short = first_chars(&sid, 8);
        Err(UniverseError(format!(
            "{prog}: {short} is not a session of {} — it ran in {where_}\n  \
             a Session Handle already names its repo: `standup session {short}` reads it",
            hit.name
        ))
        .into())
    }

    /// The most recently appended Session of one Repo Entry, and the name to
    /// call it by — what `standup session` means with no handle (`repo=None`:
    /// the one you are standing in, `os.getcwd()`), and what
    /// `standup <repo> session` means with one.
    ///
    /// Deliberately no fallback to "newest session anywhere": handing back a
    /// transcript from an unrelated repo is the kind of silent misdirection
    /// every other view is built to avoid. Standing outside the Scan Universe
    /// is an error, and says so.
    pub fn newest_session_in(&self, repo: Option<&str>, prog: &str) -> Result<(Session, String), LookupError> {
        // Python's os.getcwd() raises on a vanished cwd; here that reads as
        // standing nowhere, which is the "not inside a git repo" error.
        let here = std::env::current_dir().map(|p| logs::path_str(&p)).unwrap_or_default();
        self.newest_session_in_at(repo, prog, &here)
    }

    /// [`newest_session_in`](Self::newest_session_in) with the working
    /// directory passed in — the seam a test uses instead of `chdir`, which is
    /// process-wide under Rust's threaded test runner.
    pub fn newest_session_in_at(&self, repo: Option<&str>, prog: &str, cwd: &str)
                                -> Result<(Session, String), LookupError> {
        let (key, where_) = match repo {
            None => match self.owner(Some(cwd)) {
                Some(here) if here.is_repo => (here.key, handles::shorten_home(cwd)),
                _ => {
                    return Err(UniverseError(format!(
                        "{prog}: not inside a git repo — name a session handle, \
                         or a repo with `standup <repo> session`"
                    ))
                    .into())
                }
            },
            Some(repo) => {
                let hit = self.resolve_repo(repo, None, prog)?;
                match self.owner(Some(&hit.path)) {
                    Some(owner) if owner.is_repo => (owner.key, hit.name),
                    _ => return Err(UniverseError(format!("{prog}: {} is not a git repo", hit.name)).into()),
                }
            }
        };

        // `max(mine, key=last_activity)`: the *first* maximal Session wins
        let mut best: Option<&Session> = None;
        for s in self.sessions_in(&key) {
            let Some(at) = s.last_activity else { continue };
            if best.is_none_or(|b| at > b.last_activity.unwrap_or(at)) {
                best = Some(s);
            }
        }
        match best {
            Some(s) => Ok((s.clone(), where_)),
            None => Err(UniverseError(format!("{prog}: no sessions recorded for {where_}")).into()),
        }
    }
}

/// Open the Scan Universe over the Derived Cache at its default path, and
/// flush it on the way out — including when the view raised (ADR 0001 § the
/// Derived Cache): the returned [`Universe`] flushes when dropped.
///
/// Either root may be missing — a machine with one agent installed has one —
/// and the Universe reads the ones that exist. Fails with [`UniverseError`]
/// only when *neither* is there, so the message is written once instead of
/// once per subcommand. A `None` root is its default under `$HOME`.
pub fn open_universe(projects_dir: Option<&Path>, codex_dir: Option<&Path>) -> Result<Universe, UniverseError> {
    open_universe_at(projects_dir, codex_dir, &cache_mod::cache_path())
}

/// [`open_universe`] over the Derived Cache at an explicit path — the seam a
/// test uses instead of repointing `$HOME`. The cache is opened only once the
/// roots are known to exist, as in Python.
pub fn open_universe_at(projects_dir: Option<&Path>, codex_dir: Option<&Path>, cache_path: &Path)
                        -> Result<Universe, UniverseError> {
    let wanted = Roots::default(projects_dir, codex_dir);
    let present = wanted.present();
    if !present.is_some() {
        let show = |p: &Option<PathBuf>| p.as_deref().map(logs::path_str).unwrap_or_else(|| "None".into());
        return Err(UniverseError(format!(
            "standup: no Claude Code logs found at {}, and no Codex logs at {}",
            show(&wanted.claude),
            show(&wanted.codex)
        )));
    }
    Ok(Universe::new(present, crate::prof::span("cache.open", || cache_mod::open_cache_at(cache_path))))
}

// --- private twins of Python's path and repr helpers -------------------------

/// The first `n` code points (Python's `s[:n]`).
fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `os.path.expanduser` for `~` and `~/…`: `$HOME` (trailing slashes
/// stripped, `/` if that leaves nothing). `~user` forms are left unexpanded
/// — Python would ask the password database; no crate here can.
fn py_expanduser(p: &str) -> String {
    if !(p == "~" || p.starts_with("~/")) {
        return p.to_string();
    }
    #[allow(deprecated)]
    let home = match std::env::var_os("HOME") {
        Some(h) => h.to_string_lossy().into_owned(),
        None => match std::env::home_dir() {
            Some(h) => h.to_string_lossy().into_owned(),
            None => return p.to_string(),
        },
    };
    let joined = format!("{}{}", home.trim_end_matches('/'), &p[1..]);
    if joined.is_empty() { "/".to_string() } else { joined }
}

/// `os.path.abspath`: joined onto the cwd when relative, then `normpath`
/// (`.`/`..`/repeated slashes folded lexically; exactly two leading slashes
/// kept, as POSIX allows).
fn py_abspath(p: &str) -> String {
    let joined = if p.starts_with('/') {
        p.to_string()
    } else {
        let cwd = std::env::current_dir().map(|c| logs::path_str(&c)).unwrap_or_else(|_| "/".into());
        if cwd.ends_with('/') { format!("{cwd}{p}") } else { format!("{cwd}/{p}") }
    };
    let initial = if joined.starts_with("//") && !joined.starts_with("///") { 2 } else { 1 };
    let mut parts: Vec<&str> = Vec::new();
    for comp in joined.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    format!("{}{}", "/".repeat(initial), parts.join("/"))
}

/// Python's `repr(str)`, for the `{arg!r}` in the error text: single quotes
/// unless the text has `'` and no `"`; backslash and C0 escapes; non-printable
/// code points as `\xNN` / `\uNNNN` / `\UNNNNNNNN`. (Twin of `handles`'
/// private one.)
fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c == ' ' || is_printable(c) => out.push(c),
            c => {
                let n = c as u32;
                if n < 0x100 {
                    out.push_str(&format!("\\x{n:02x}"));
                } else if n < 0x10000 {
                    out.push_str(&format!("\\u{n:04x}"));
                } else {
                    out.push_str(&format!("\\U{n:08x}"));
                }
            }
        }
    }
    out.push(quote);
    out
}

/// Approximation of Python's `str.isprintable` per character (see `handles`).
fn is_printable(c: char) -> bool {
    if c.is_control() {
        return false;
    }
    !matches!(c as u32,
        0x00A0 | 0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x1680
        | 0x180E | 0x2000..=0x200F | 0x2028..=0x202F | 0x205F..=0x2064
        | 0x2066..=0x206F | 0x3000 | 0xFEFF | 0xFFF9..=0xFFFB | 0xE000..=0xF8FF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirname_and_basename_match_posixpath() {
        assert_eq!(py_dirname("/a/.git"), "/a");
        assert_eq!(py_dirname(".git"), "");
        assert_eq!(py_dirname("/.git"), "/");
        assert_eq!(py_dirname("//x"), "//");
        assert_eq!(py_dirname("/a//b"), "/a");
        assert_eq!(py_basename("/a/b/"), "");
    }

    #[test]
    fn abspath_folds_lexically() {
        assert_eq!(py_abspath("/a/./b/../c//d/"), "/a/c/d");
        assert_eq!(py_abspath("//a/b"), "//a/b");
        assert_eq!(py_abspath("///a/b"), "/a/b");
        assert_eq!(py_abspath("/.."), "/");
    }

    #[test]
    fn repr_quotes_like_python() {
        assert_eq!(py_repr("x"), "'x'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a'b\"c"), "'a\\'b\"c'");
        assert_eq!(py_repr("tab\t"), "'tab\\t'");
    }
}
