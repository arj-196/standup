//! The domain dataclasses every view passes around.
//!
//! Port of the retired Python build's `models.py`. Python's mutable dataclasses become plain
//! structs with public fields (later waves build then mutate them, as Python
//! does). `Default` mirrors the Python field defaults — so a struct literal
//! with `..Default::default()` stands in for a Python call that omits fields;
//! the fields Python *requires* default to empty here and have a `new`
//! constructor that takes them. A Python `set` is a `BTreeSet` (consumers sort
//! it for output anyway); an insertion-ordered `dict` is an `IndexMap`.
//!
//! Datetimes are `DateTime<Utc>`: Python's log/git/mtime values are aware, and
//! every view renders them through `.astimezone()`, so the offset itself never
//! reaches output (ADR 0008 § the dependency mapping).

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use std::collections::BTreeSet;

/// A Session Brief (ADR 0003 § the Session Brief): an LLM-authored,
/// out-of-band account of a Session's objective. A *claim*, never a derived
/// fact — always rendered marked as such, and hedged (`stale`) when the log
/// advanced past `generated`. Read from `~/.standup/briefs/<sessionId>.brief.md`;
/// standup never writes it at render time.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Brief {
    pub session_id: String,
    pub objective: String,
    pub status: Option<String>,
    /// Python's `generated` is a `datetime`, naive or aware (a hand edit may drop
    /// the offset), so it is a [`Timestamp`], not a `DateTime<Utc>`.
    pub generated: Option<crate::clock::Timestamp>,
    pub model: Option<String>,
    pub body: String,
    pub stale: bool,
    /// the generation's own token usage (from `claude -p --output-format json`),
    /// priced as Brief Overhead (ADR 0003 § the Session Brief). Shape matches
    /// `rates::turn_cost`'s input.
    pub gen_usage: Option<serde_json::Map<String, serde_json::Value>>,
}

impl Brief {
    pub fn new(session_id: impl Into<String>, objective: impl Into<String>) -> Self {
        Brief { session_id: session_id.into(), objective: objective.into(), ..Default::default() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub session_id: String,
    pub log_path: String,
    pub cwd: Option<String>,
    /// Which agent's conversation this was — "claude" (Claude Code) or "codex"
    /// (ADR 0001 § two dialects, one reading). A fact read off the log's shape,
    /// never a claim, so the views print it bare where a Session is named.
    pub agent: String,
    pub custom_title: Option<String>,
    pub ai_title: Option<String>,
    pub slug: Option<String>,
    /// the two prompts a title falls back on. Claude Code writes `last-prompt`
    /// lines, so its Sessions carry the last; a Codex rollout carries no title
    /// at all, and its reader records the first prompt too, because a thread's
    /// last prompt is usually `y` and its first is what it was for
    /// (ADR 0001 § two dialects, one reading)
    pub first_prompt: Option<String>,
    pub last_prompt: Option<String>,
    /// The Session log's mtime: when the log last grew, and the *only* meaning
    /// this field carries as the log reader produces it
    /// (ADR 0001 § the one log reader).
    /// It is the staleness clock for out-of-band artifacts, which ask
    /// "did the session move on after this Brief was written" — a question only
    /// the file's own clock answers. "When the model last spoke" is a different
    /// question with its own name: `claude_logs::ParsedLog::last_turn`, and its
    /// window-bounded form is `cost::SessionCost::last_turn`. No view overwrites
    /// this field with either of them.
    pub last_activity: Option<DateTime<Utc>>,
    pub brief: Option<Brief>,
    pub branches: BTreeSet<String>,
    /// absolute file path -> timestamp of most recent Edit/Write
    pub edited_files: IndexMap<String, DateTime<Utc>>,
    /// short commit hashes captured from git commit stdout, hash -> timestamp
    pub commit_hashes: IndexMap<String, DateTime<Utc>>,
}

impl Default for Session {
    fn default() -> Self {
        Session {
            session_id: String::new(),
            log_path: String::new(),
            cwd: None,
            agent: "claude".to_string(),
            custom_title: None,
            ai_title: None,
            slug: None,
            first_prompt: None,
            last_prompt: None,
            last_activity: None,
            brief: None,
            branches: BTreeSet::new(),
            edited_files: IndexMap::new(),
            commit_hashes: IndexMap::new(),
        }
    }
}

/// Python's `str.split()` whitespace: Unicode White_Space plus the four
/// information-separator controls (U+001C..U+001F) that `str.isspace` also counts.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// The first `n` characters (Python `s[:n]` is by code point, never by byte).
fn char_prefix(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

impl Session {
    pub fn new(session_id: impl Into<String>, log_path: impl Into<String>) -> Self {
        Session { session_id: session_id.into(), log_path: log_path.into(), ..Default::default() }
    }

    /// custom > ai > slug > first/last prompt (collapsed, 60 chars) > the id's
    /// first 8 characters. An empty string counts as absent, as in Python.
    pub fn title(&self) -> String {
        for t in [&self.custom_title, &self.ai_title, &self.slug].into_iter().flatten() {
            if !t.is_empty() {
                return t.clone();
            }
        }
        let prompt = self
            .first_prompt
            .as_deref()
            .filter(|p| !p.is_empty())
            .or(self.last_prompt.as_deref().filter(|p| !p.is_empty()));
        if let Some(prompt) = prompt {
            let p = prompt.split(is_py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
            // Python: `p[:57] + "..." if len(p) > 60 else p` (both by code point)
            return if p.chars().count() > 60 { char_prefix(&p, 57) + "..." } else { p };
        }
        char_prefix(&self.session_id, 8)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Attribution {
    pub tier: String, // "exact" | "likely"
    pub session_id: String,
    pub title: String,
    pub when: Option<DateTime<Utc>>,
    /// the Session's agent, carried so a view can tag it
    pub agent: String,
}

impl Default for Attribution {
    fn default() -> Self {
        Attribution {
            tier: String::new(),
            session_id: String::new(),
            title: String::new(),
            when: None,
            agent: "claude".to_string(),
        }
    }
}

impl Attribution {
    pub fn new(tier: impl Into<String>, session_id: impl Into<String>, title: impl Into<String>) -> Self {
        Attribution { tier: tier.into(), session_id: session_id.into(), title: title.into(), ..Default::default() }
    }
}

/// A Session's uncommitted footprint in one repo (`session_id` None = unattributed).
///
/// Footprints may overlap: a multi-attributed file appears in every plausible
/// Session's Rollup — the RepoEntry header carries the true git totals.
/// (Python shares one `PendingFile` object across Rollups; here each Rollup
/// owns a clone, which no reader can tell apart.)
#[derive(Debug, Clone, PartialEq)]
pub struct Rollup {
    pub session_id: Option<String>,
    pub title: String,
    pub files: Vec<(String, PendingFile)>, // (branch, file)
    pub last_activity: Option<DateTime<Utc>>,
    /// the Session's agent (see `Session::agent`)
    pub agent: String,
}

impl Default for Rollup {
    fn default() -> Self {
        Rollup {
            session_id: None,
            title: String::new(),
            files: Vec::new(),
            last_activity: None,
            agent: "claude".to_string(),
        }
    }
}

impl Rollup {
    pub fn new(session_id: Option<String>, title: impl Into<String>) -> Self {
        Rollup { session_id, title: title.into(), ..Default::default() }
    }

    /// The Session Handle — 8-char sessionId prefix used to address this
    /// Session on the CLI (`standup session <handle>`). None when unattributed.
    pub fn handle(&self) -> Option<String> {
        // Python: `self.session_id[:8] if self.session_id else None` (empty id is falsy too)
        self.session_id.as_deref().filter(|s| !s.is_empty()).map(|s| char_prefix(s, 8))
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PendingFile {
    pub code: String, // porcelain status code, e.g. " M", "??"
    pub path: String, // relative to checkout toplevel
    pub attributions: Vec<Attribution>,
}

impl PendingFile {
    pub fn new(code: impl Into<String>, path: impl Into<String>) -> Self {
        PendingFile { code: code.into(), path: path.into(), attributions: Vec::new() }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Commit {
    pub sha: String,
    pub short: String,
    pub subject: String,
    pub when: DateTime<Utc>,
    /// Seconds east of UTC that git wrote the commit time in (`%cI`). `when`
    /// is the instant; this is only the offset Python's `isoformat()` prints
    /// in `--json`, kept so that output stays byte-identical
    /// (ADR 0008 § the parity bar).
    pub utc_offset_secs: i32,
    /// the Done filter's key: "my recent work"
    pub author_email: String,
    /// display only — what the commit header prints
    pub author_name: String,
    pub attributions: Vec<Attribution>,
}

impl Commit {
    /// `when` in the offset git wrote it in — what Python's `Commit.when` holds.
    pub fn when_as_written(&self) -> DateTime<chrono::FixedOffset> {
        let offset = chrono::FixedOffset::east_opt(self.utc_offset_secs)
            .unwrap_or_else(|| chrono::FixedOffset::east_opt(0).unwrap());
        self.when.with_timezone(&offset)
    }

    pub fn new(
        sha: impl Into<String>,
        short: impl Into<String>,
        subject: impl Into<String>,
        when: DateTime<Utc>,
    ) -> Self {
        Commit { sha: sha.into(), short: short.into(), subject: subject.into(), when, ..Default::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Checkout {
    pub path: String, // toplevel
    pub branch: String,
    pub is_main: bool,
    pub pending: Vec<PendingFile>,
    pub unpushed: Vec<Commit>,
}

impl Checkout {
    pub fn new(path: impl Into<String>, branch: impl Into<String>, is_main: bool) -> Self {
        Checkout { path: path.into(), branch: branch.into(), is_main, ..Default::default() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RepoEntry {
    pub name: String,
    pub main_path: String,
    pub checkouts: Vec<Checkout>, // main first
    /// terminal-state commits within the Recent Window: pushed, or — in a
    /// Remoteless Repo — merely committed (ADR 0006)
    pub done: Vec<Commit>,
    pub has_remote: bool,
}

impl Default for RepoEntry {
    fn default() -> Self {
        RepoEntry {
            name: String::new(),
            main_path: String::new(),
            checkouts: Vec::new(),
            done: Vec::new(),
            has_remote: true,
        }
    }
}

impl RepoEntry {
    pub fn new(name: impl Into<String>, main_path: impl Into<String>) -> Self {
        RepoEntry { name: name.into(), main_path: main_path.into(), ..Default::default() }
    }

    pub fn needs_decision(&self) -> bool {
        self.checkouts.iter().any(|c| !c.pending.is_empty() || !c.unpushed.is_empty())
    }

    pub fn latest_activity(&self) -> Option<DateTime<Utc>> {
        let mut times: Vec<DateTime<Utc>> =
            self.checkouts.iter().flat_map(|co| co.unpushed.iter().map(|c| c.when)).collect();
        times.extend(
            self.checkouts
                .iter()
                .flat_map(|co| co.pending.iter())
                .flat_map(|f| f.attributions.iter())
                .filter_map(|a| a.when),
        );
        times.extend(self.done.iter().map(|c| c.when));
        times.into_iter().max()
    }
}
