//! Notional Cost aggregation: per-Session, grouped per-project (Repo Entry).
//! Port of the retired Python build's `cost.py`.
//!
//! Spans *all* sessions (any git footprint or none) — a wider population than
//! the Triage Inbox. Groups by Repo Entry identity (worktrees fold into their
//! parent checkout), falling back to the raw cwd for sessions whose dir is not
//! a git repo.
//!
//! A Session's usage includes its subagent transcripts
//! (`<project>/<sessionId>/subagents/agent-*.jsonl`): their per-turn `usage` is
//! never echoed into the parent log, so the parent alone under-counts
//! subagent-heavy work. Folded into the parent Session's own figures, never a
//! separate row (ADR 0002 § subagent usage).
//!
//! Stateless: recomputed from the logs each run — through the one log reader,
//! so the parse is the same one the inbox pays for and the Derived Cache
//! serves an unchanged log to both (ADR 0001 § the one log reader). The window
//! (chosen by the CLI; default the current calendar month) bounds which files
//! are read by mtime; individual turns are then filtered by their own
//! timestamp so sessions straddling the edge count exactly.
//!
//! **Money.** `f64` in Python's operation order: where Python calls `sum()` on
//! floats (Neumaier-compensated since 3.12) this uses the private [`py_sum`]
//! twin; where it uses `+=`, plain addition.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use indexmap::IndexMap;

use crate::artifacts::{self, Store};
use crate::audit;
use crate::brief;
use crate::cache::DerivedCache;
use crate::logs::{self, Roots, TurnUsage, UsageTotals};
use crate::loops::{self, Loop};
use crate::models::Session;
use crate::rates::TurnTokens;
use crate::universe;

/// Python's `datetime.min` in UTC — where a row with no dated turn sorts
/// under `order="recent"`.
const EPOCH: DateTime<Utc> = DateTime::<Utc>::MIN_UTC;

/// One Session priced over one window.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionCost {
    pub session: Session,
    /// the priced fold of every turn this Session counted in the window — its
    /// own and its subagents'. Held rather than re-derived field by field: the
    /// arithmetic is `logs::usage_totals`', and a second copy of it here is how
    /// the two ways to price a session start to disagree.
    pub usage: UsageTotals,
    /// subagent transcripts that contributed at least one in-window turn to
    /// the figures above (ADR 0002 § subagent usage). The fold's visible mark:
    /// a session line whose tokens include delegated work says so.
    pub subagents: i64,
    /// the newest counted turn — what `--recent` ranks by, and what the views
    /// show as this row's recency. Deliberately *not* `session.last_activity`,
    /// which is the log file's mtime and nothing else (ADR 0001 § the one log
    /// reader): this one is window-bounded and answers "when did the work
    /// these figures price happen".
    pub last_turn: Option<DateTime<Utc>>,
    /// above-floor Loops (ADR 0003 § the Audit): free, derived, attached by
    /// [`attach_loops`]. Loop Cost is a carve-out of this session's Notional
    /// Cost, never a saving.
    pub loops: Vec<Loop>,
}

impl SessionCost {
    /// A row with no counted turns yet (Python's dataclass defaults).
    pub fn new(session: Session) -> Self {
        SessionCost { session, usage: UsageTotals::default(), subagents: 0, last_turn: None, loops: Vec::new() }
    }

    pub fn cost(&self) -> f64 {
        self.usage.cost
    }

    pub fn by_model(&self) -> &IndexMap<String, f64> {
        &self.usage.by_model
    }

    pub fn tokens(&self) -> &TurnTokens {
        &self.usage.tokens
    }

    /// Priced turns. An unpriced one is counted apart, never at $0 (ADR 0002).
    pub fn turns(&self) -> i64 {
        self.usage.turns
    }

    pub fn unpriced_turns(&self) -> i64 {
        self.usage.unpriced_turns
    }

    pub fn loop_cost(&self) -> f64 {
        py_sum(self.loops.iter().map(|l| l.cost))
    }

    pub fn title(&self) -> String {
        self.session.title()
    }

    /// The Session Handle shown: the first 8 code points of the `sessionId`.
    pub fn handle(&self) -> String {
        self.session.session_id.chars().take(8).collect()
    }

    /// `max(by_model, key=by_model.get)`: the first model with the top cost.
    pub fn dominant_model(&self) -> Option<&str> {
        let mut best: Option<(&str, f64)> = None;
        for (m, &c) in self.by_model() {
            if best.is_none_or(|(_, b)| c > b) {
                best = Some((m.as_str(), c));
            }
        }
        best.map(|(m, _)| m)
    }

    /// One-word hint at what makes this session heavy.
    pub fn why(&self) -> &'static str {
        let tk = self.tokens();
        let total = tk.input + tk.output + tk.cache_write + tk.cache_read;
        let total_tok = if total == 0 { 1 } else { total };
        let cost = self.cost();
        if cost != 0.0 && self.by_model().get("claude-fable-5").copied().unwrap_or(0.0) / cost > 0.6 {
            return "fable";
        }
        if tk.cache_read as f64 / total_tok as f64 > 0.75 {
            return "cache-heavy";
        }
        // output tokens are the priciest per-token, so weight by a rough 5x
        if tk.output * 5 > tk.input + tk.cache_write {
            return "out-heavy";
        }
        ""
    }
}

/// One project's (Repo Entry's, or bare directory's) Sessions over a window.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectCost {
    pub key: String,
    pub name: String,
    pub path: String,
    pub sessions: Vec<SessionCost>,
    /// Brief Overhead (ADR 0003 § the Session Brief): Notional Cost of
    /// generating this project's Session Briefs, kept separate from `cost` so
    /// it is never folded in silently.
    pub brief_overhead: f64,
    pub brief_count: i64,
    /// Audit Overhead (ADR 0003 § the Audit): same move for the Expert Panel's
    /// own cost.
    pub audit_overhead: f64,
    pub audit_count: i64,
}

impl ProjectCost {
    pub fn new(key: impl Into<String>, name: impl Into<String>, path: impl Into<String>) -> Self {
        ProjectCost {
            key: key.into(),
            name: name.into(),
            path: path.into(),
            sessions: Vec::new(),
            brief_overhead: 0.0,
            brief_count: 0,
            audit_overhead: 0.0,
            audit_count: 0,
        }
    }

    pub fn cost(&self) -> f64 {
        py_sum(self.sessions.iter().map(SessionCost::cost))
    }

    /// Per-model Notional Cost across the sessions, in first-seen order.
    pub fn by_model(&self) -> IndexMap<String, f64> {
        let mut merged: IndexMap<String, f64> = IndexMap::new();
        for s in &self.sessions {
            for (m, &c) in s.by_model() {
                let prev = merged.get(m).copied().unwrap_or(0.0);
                merged.insert(m.clone(), prev + c);
            }
        }
        merged
    }

    /// The newest counted turn across this project's sessions — the
    /// project-level reading of `SessionCost::last_turn`, and what `--recent`
    /// ranks projects by.
    pub fn last_turn(&self) -> Option<DateTime<Utc>> {
        self.sessions.iter().filter_map(|s| s.last_turn).max()
    }
}

/// The turns a windowed figure counts.
///
/// A turn whose line carried no timestamp counts: it is still work the
/// Session did, and the alternative — dropping what cannot be dated — would
/// under-price it silently.
fn in_window(turns: Vec<TurnUsage>, window_start: DateTime<Utc>) -> Vec<TurnUsage> {
    turns.into_iter().filter(|t| t.when.is_none_or(|w| w >= window_start)).collect()
}

/// This Session's subagent transcripts (ADR 0002 § subagent usage).
///
/// Separate files, so separate readings — the parent's log carries none of
/// their usage. Each is mtime-gated like the parent, a pure read saver since
/// turns are timestamp-filtered anyway.
fn subagent_logs(parent_log: &Path, window_start: DateTime<Utc>) -> Vec<PathBuf> {
    let stem = parent_log.file_stem().unwrap_or_default();
    let agents_dir = parent_log.parent().unwrap_or(Path::new("")).join(stem).join("subagents");
    // `sorted(agents_dir.glob("agent-*.jsonl"))`
    let mut found: Vec<PathBuf> = match fs::read_dir(&agents_dir) {
        Err(_) => Vec::new(),
        Ok(rd) => rd
            .filter_map(Result::ok)
            .filter(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.len() >= "agent-.jsonl".len() && name.starts_with("agent-") && name.ends_with(".jsonl")
            })
            .map(|e| e.path())
            .collect(),
    };
    found.sort();
    found
        .into_iter()
        .filter(|f| logs::log_mtime(f).is_some_and(|m| m >= window_start))
        .collect()
}

/// One Session priced: its own in-window turns plus its subagents', folded
/// into one row. `None` when nothing counted in the window.
///
/// Usage is all a subagent transcript contributes — titles and cwd are the
/// parent's business, and a subagent log carries neither.
fn session_cost(log: &Path, window_start: DateTime<Utc>, cache: &mut dyn DerivedCache) -> Option<SessionCost> {
    let parsed = logs::read_log(log, cache);
    let mut counted = in_window(parsed.turns, window_start);
    let mut subagents = 0;
    for f in subagent_logs(log, window_start) {
        let delegated = in_window(logs::read_log(&f, cache).turns, window_start);
        if !delegated.is_empty() {
            subagents += 1;
            counted.extend(delegated);
        }
    }
    if counted.is_empty() {
        return None;
    }
    let last_turn = counted.iter().filter_map(|t| t.when).max();
    Some(SessionCost {
        session: parsed.session,
        // one fold over the concatenated turns, never a sum of two folds:
        // pricing is per-turn (ADR 0002), so the turns of one Session are one
        // list however many files they were read from
        usage: logs::usage_totals(&counted),
        subagents,
        last_turn,
        loops: Vec::new(),
    })
}

/// Price every Session of the Scan Universe over one window.
///
/// `roots` is where the logs live (`Roots`, or one Claude Code root as a bare
/// path). `cache` is the open Derived Cache — the same rows the inbox's
/// reading fills, so a log unchanged since any earlier view read it is not
/// opened (ADR 0001 § the Derived Cache).
pub fn scan_session_costs(roots: impl Into<Roots>, window_start: DateTime<Utc>,
                          cache: &mut dyn DerivedCache) -> Vec<SessionCost> {
    let mut out = Vec::new();
    for log in logs::as_roots(roots).present().session_logs() {
        match logs::log_mtime(&log) {
            Some(m) if m >= window_start => {}
            _ => continue,
        }
        if let Some(sc) = session_cost(&log, window_start, cache) {
            if sc.session.cwd.as_deref().is_some_and(|c| !c.is_empty()) {
                out.push(sc);
            }
        }
    }
    out
}

/// How [`group_by_project`] ranks both levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Order {
    /// where the load concentrates (Python's `order="cost"`, the default)
    #[default]
    Cost,
    /// newest counted turn first (`order="recent"`)
    Recent,
}

impl Order {
    /// Python's spelling, `"cost"` or `"recent"` — anything but `"recent"` is
    /// cost, as Python's `else` branch reads it.
    pub fn from_name(name: &str) -> Order {
        if name == "recent" { Order::Recent } else { Order::Cost }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Order::Cost => "cost",
            Order::Recent => "recent",
        }
    }
}

/// `sort(key=..., reverse=True)`: descending, ties keep their order (Rust's
/// `sort_by` is stable, as Python's sort is).
fn desc<T: PartialOrd>(a: &T, b: &T) -> Ordering {
    b.partial_cmp(a).unwrap_or(Ordering::Equal)
}

/// Bucket sessions by Repo Entry identity (`universe::owner_of` — worktrees
/// fold into their main checkout), the directory itself for a non-repo cwd.
///
/// `order` ranks both levels the same way: [`Order::Cost`] (the default —
/// where the load concentrates) or [`Order::Recent`] (newest counted turn
/// first — what the last few sessions cost, however cheap). A session that
/// counted no dated turn sorts last under recent rather than borrowing a rank.
///
/// Takes the rows by value: Python's projects share the very `SessionCost`
/// objects of the scan, so [`attach_loops`] reaches them through either; here
/// a row has one owner, and loops are attached through the projects'
/// sessions (`projects.iter_mut().flat_map(|p| p.sessions.iter_mut())`).
pub fn group_by_project(session_costs: Vec<SessionCost>, order: Order) -> Vec<ProjectCost> {
    // each distinct cwd is asked once, all of them side by side (an owner is
    // two git spawns, and a scan has a hundred directories)
    let mut cwds: IndexMap<&str, ()> = IndexMap::new();
    for sc in &session_costs {
        if let Some(cwd) = sc.session.cwd.as_deref().filter(|c| !c.is_empty()) {
            cwds.entry(cwd).or_insert(());
        }
    }
    let asked: Vec<&str> = cwds.keys().copied().collect();
    let answers = crate::gitstate::pool(&asked, |cwd| universe::owner_of(Some(cwd)));
    let owners: IndexMap<String, Option<universe::Owner>> =
        asked.iter().map(|c| c.to_string()).zip(answers).collect();

    let mut projects: IndexMap<String, ProjectCost> = IndexMap::new();
    for sc in session_costs {
        let owner = sc.session.cwd.as_deref().and_then(|c| owners.get(c)).and_then(Option::as_ref);
        let Some(owner) = owner else {
            continue; // unreachable: scan_session_costs drops a cwd-less session
        };
        projects
            .entry(owner.key.clone())
            .or_insert_with(|| ProjectCost::new(owner.key.clone(), owner.name(), owner.path.clone()))
            .sessions
            .push(sc);
    }

    let mut out: Vec<ProjectCost> = projects.into_values().collect();
    match order {
        Order::Recent => {
            for p in &mut out {
                p.sessions.sort_by(|a, b| desc(&a.last_turn.unwrap_or(EPOCH), &b.last_turn.unwrap_or(EPOCH)));
            }
            out.sort_by(|a, b| desc(&a.last_turn().unwrap_or(EPOCH), &b.last_turn().unwrap_or(EPOCH)));
        }
        Order::Cost => {
            for p in &mut out {
                p.sessions.sort_by(|a, b| desc(&a.cost(), &b.cost()));
            }
            out.sort_by(|a, b| desc(&a.cost(), &b.cost()));
        }
    }
    out
}

/// Attach each session's above-floor Loops (ADR 0003 § the Audit). Free and
/// derived: served from the Derived Cache; only changed session files are
/// re-read.
pub fn attach_loops<'a>(session_costs: impl IntoIterator<Item = &'a mut SessionCost>,
                        cache: &mut dyn DerivedCache) {
    for sc in session_costs {
        let scan = loops::for_session(Path::new(&sc.session.log_path), cache);
        sc.loops = loops::significant(&scan);
    }
}

/// Attach each Session's Brief and price it as Brief Overhead (ADR 0003 § the
/// Session Brief), from the durable store under `$HOME`.
///
/// One pass, because the drill-down needs both halves of the same file: the
/// objective (rendered as a `~`-marked claim under the session's title, which
/// it augments and never replaces) and the generation's own usage — attributed
/// to the repo whose sessions the Briefs summarise, read-only and deliberately
/// not folded into `cost`.
///
/// Hedging is the store's, against the log the Session was read from: this
/// view never gets to pick its own clock, or the same Brief could read
/// `(stale)` in the inbox and unhedged here (ADR 0003 § the shared model).
pub fn attach_briefs(projects: &mut [ProjectCost]) {
    attach_briefs_in(projects, &brief::STORE)
}

/// [`attach_briefs`] over an explicit Brief store (a test's temp root).
pub fn attach_briefs_in(projects: &mut [ProjectCost], store: &Store) {
    for proj in projects {
        for sc in &mut proj.sessions {
            let Some(mut b) = brief::load_one_in(store, &sc.session.session_id) else { continue };
            artifacts::stamp_staleness(Some(&mut b), Some(Path::new(&sc.session.log_path)));
            proj.brief_overhead += brief::overhead_cost(&b);
            proj.brief_count += 1;
            sc.session.brief = Some(b);
        }
    }
}

/// Price each project's Audits (ADR 0003 § the Audit) as Audit Overhead — the
/// Expert Panel's own recorded usage, attributed to the repo whose session was
/// audited. Separate and labelled, never folded into Notional Cost.
pub fn attach_audit_overhead(projects: &mut [ProjectCost]) {
    attach_audit_overhead_in(projects, &audit::STORE)
}

/// [`attach_audit_overhead`] over an explicit Audit store.
pub fn attach_audit_overhead_in(projects: &mut [ProjectCost], store: &Store) {
    for proj in projects {
        for sc in &proj.sessions {
            let Some(a) = audit::load_one_in(store, &sc.session.session_id) else { continue };
            proj.audit_overhead += a.overhead_cost();
            proj.audit_count += 1;
        }
    }
}

/// Python's built-in `sum()` over floats: Neumaier-compensated since 3.12, so
/// a plain fold can differ in the last bit. Starts from int `0`, which adds
/// nothing. (Private twin of `loops`'.)
pub(crate) fn py_sum(xs: impl IntoIterator<Item = f64>) -> f64 {
    let mut total = 0.0_f64;
    let mut comp = 0.0_f64;
    for x in xs {
        let t = total + x;
        if total.abs() >= x.abs() {
            comp += (total - t) + x;
        } else {
            comp += (x - t) + total;
        }
        total = t;
    }
    if comp != 0.0 && comp.is_finite() {
        total += comp;
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_sum_compensates_like_python() {
        // Python 3.12+: sum([0.1] * 10) == 1.0; a plain fold gives 0.9999999999999999
        assert_eq!(py_sum(std::iter::repeat_n(0.1, 10)), 1.0);
        assert_eq!(py_sum([1e100, 1.0, -1e100]), 1.0);
        assert_eq!(py_sum(std::iter::empty()), 0.0);
    }
}
