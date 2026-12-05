//! The attribution join: git changes -> Sessions, with honest tiers.
//!
//! Port of the retired Python build's `join.py`.
//!
//! - exact:  commit hash captured in a Session's `git commit` stdout
//! - likely: file-path overlap with a Session's Edit/Write calls (shown with ~)
//!
//! File paths are matched by the path itself, not the Session's cwd, so a
//! Session that edited files outside its own repo attributes correctly.
//! An attribution is ageless apart from the commit window below
//! (ADR 0001 § Ageless attribution, and one time knob); a commit's own hash is
//! the one attribution that is a fact, everything else is a `~` claim
//! (ADR 0007 § a commit's own hash stays the one attribution that is a fact).
//!
//! **Borrowing, the design constraint.** Python mutates `RepoEntry`, `Commit`
//! and `PendingFile` in place through shared references. Rust spells that
//! `&mut`, and the borrow checker allows one live `&mut` to a value at a time:
//! so [`attribute`] takes `&mut [RepoEntry]`, and where a helper needs the
//! commits (mutably) *and* facts that live in the same entry (`main_path`,
//! the checkout paths) beside them, the facts are copied out first so the
//! entry is only borrowed once.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};
use indexmap::IndexMap;

use crate::cache::{self, DerivedCache};
use crate::gitstate;
use crate::models::{Attribution, Commit, RepoEntry, Rollup, Session};

/// max commits per repo to attribute via file overlap
pub const LIKELY_COMMIT_CAP: i64 = 15;
/// session edit must precede the commit by less than this
pub fn likely_window_before() -> Duration {
    Duration::days(7)
}
/// small slack for clock skew / amend
pub fn likely_window_after() -> Duration {
    Duration::minutes(30)
}

/// `datetime.min` (aware, UTC): the sort key of an attribution with no time.
const EPOCH: DateTime<Utc> = DateTime::<Utc>::MIN_UTC;

fn attr(session: &Session, tier: &str, when: Option<DateTime<Utc>>) -> Attribution {
    Attribution {
        tier: tier.to_string(),
        session_id: session.session_id.clone(),
        title: session.title(),
        when,
        agent: session.agent.clone(),
    }
}

/// Newest first; ties keep their order (Python's `sorted(reverse=True)` is
/// stable, and so is `sort_by`).
fn sort_newest_first(attributions: &mut [Attribution]) {
    attributions.sort_by_key(|a| Reverse(a.when.unwrap_or(EPOCH)));
}

// ── os.path twins ───────────────────────────────────────────────────────────

/// `os.path.join(a, b)`: an absolute `b` discards `a`; otherwise one separator.
fn py_join(a: &str, b: &str) -> String {
    if b.starts_with('/') || a.is_empty() {
        b.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// `os.path.realpath(p)` (non-strict), Python's own algorithm: walk the
/// components, resolve each symlink as it is met (a `..` pops the *resolved*
/// path, so it is symlink-aware), and keep components that do not exist as
/// written. `fs::canonicalize` alone would fail on a missing path.
fn py_realpath(p: &str) -> String {
    let abs = if p.starts_with('/') {
        p.to_string()
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        py_join(&cwd.to_string_lossy(), p)
    };
    let mut resolved: Vec<OsString> = Vec::new();
    // work list of components still to walk, last element = next to take
    let mut todo: Vec<OsString> = abs.split('/').rev().map(OsString::from).collect();
    let mut links = 0;
    while let Some(name) = todo.pop() {
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            resolved.pop();
            continue;
        }
        let mut next = PathBuf::from("/");
        next.extend(&resolved);
        next.push(&name);
        match std::fs::symlink_metadata(&next) {
            Ok(m) if m.file_type().is_symlink() => {
                links += 1;
                if links > 40 {
                    // a loop: Python leaves the rest unresolved
                    resolved.push(name);
                    continue;
                }
                let Ok(target) = std::fs::read_link(&next) else {
                    resolved.push(name);
                    continue;
                };
                let target = target.to_string_lossy().into_owned();
                if target.starts_with('/') {
                    resolved.clear();
                }
                todo.extend(target.split('/').rev().map(OsString::from));
            }
            _ => resolved.push(name),
        }
    }
    let mut out = String::from("/");
    out.push_str(&resolved.iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join("/"));
    out
}

// ── pending files ───────────────────────────────────────────────────────────

/// `py_realpath`, remembered for the length of one `attribute` call.
///
/// Resolving a path is a `lstat` per component, and the same few thousand
/// edited paths are asked about once per pending file per Session. Within one
/// run the filesystem is read once and the answer reused, which is the same
/// answer a repeat call would give (nothing here mutates the tree).
#[derive(Default)]
struct Realpaths {
    memo: HashMap<String, String>,
}

impl Realpaths {
    fn of(&mut self, p: &str) -> &str {
        // `entry(...).or_insert_with` runs the closure only on a first sighting
        self.memo.entry(p.to_string()).or_insert_with(|| py_realpath(p))
    }
}

/// Every active Session's edited paths, resolved once and indexed by the
/// resolved path — so "which Sessions touched this file" is a hash lookup,
/// not a scan over every edit of every Session.
struct EditIndex {
    /// resolved path -> (index into the active list, edit time), edit order kept
    exact: HashMap<String, Vec<(usize, DateTime<Utc>)>>,
    /// the same rows flat, for a pending *directory* (untracked `dir/`), which
    /// matches by prefix and so cannot be looked up
    flat: Vec<(String, usize, DateTime<Utc>)>,
}

impl EditIndex {
    fn build(sessions: &[&Session], paths: &mut Realpaths) -> Self {
        let mut exact: HashMap<String, Vec<(usize, DateTime<Utc>)>> = HashMap::new();
        let mut flat = Vec::new();
        for (i, s) in sessions.iter().enumerate() {
            for (fp, ts) in &s.edited_files {
                let rp = paths.of(fp).to_string();
                exact.entry(rp.clone()).or_default().push((i, *ts));
                flat.push((rp, i, *ts));
            }
        }
        EditIndex { exact, flat }
    }

    /// Each matching Session's newest edit time, as `(index, time)` in Session
    /// order — what the old nested loop pushed, in the order it pushed it.
    fn matching(&self, target: &str, is_dir: bool) -> Vec<(usize, DateTime<Utc>)> {
        let mut best: BTreeMap<usize, DateTime<Utc>> = BTreeMap::new();
        let mut note = |i: usize, ts: DateTime<Utc>| {
            best.entry(i).and_modify(|b| *b = (*b).max(ts)).or_insert(ts);
        };
        if let Some(hits) = self.exact.get(target) {
            for &(i, ts) in hits {
                note(i, ts);
            }
        }
        if is_dir {
            let dir_prefix = format!("{target}/");
            for (rp, i, ts) in &self.flat {
                if rp.starts_with(&dir_prefix) {
                    note(*i, *ts);
                }
            }
        }
        best.into_iter().collect()
    }
}

fn match_pending(entry: &mut RepoEntry, sessions: &[&Session], index: &EditIndex) {
    for checkout in entry.checkouts.iter_mut() {
        // `checkout.path` is read while `checkout.pending` is mutated: two
        // disjoint fields of one `&mut Checkout`, which the borrow checker allows.
        let path = checkout.path.as_str();
        for pf in checkout.pending.iter_mut() {
            let target = py_realpath(&py_join(path, &pf.path));
            let is_dir = pf.path.ends_with('/');
            for (i, best) in index.matching(&target, is_dir) {
                pf.attributions.push(attr(sessions[i], "likely", Some(best)));
            }
            sort_newest_first(&mut pf.attributions);
        }
    }
}

// ── commits ─────────────────────────────────────────────────────────────────

fn match_commits_exact(commits: &mut [&mut Commit], sessions: &[&Session]) {
    for c in commits.iter_mut() {
        for s in sessions {
            for (short, ts) in &s.commit_hashes {
                if c.sha.starts_with(short.as_str()) {
                    c.attributions.push(attr(s, "exact", Some(*ts)));
                    break;
                }
            }
        }
        sort_newest_first(&mut c.attributions);
    }
}

/// `commit_files(sha)`, served from / recorded in the Derived Cache (immutable by sha).
fn commit_files(cache: &mut Option<&mut dyn DerivedCache>, toplevel: &str, sha: &str) -> Vec<String> {
    let compute = || gitstate::commit_files(toplevel, sha);
    match cache.as_deref_mut() {
        None => compute(),
        Some(cache) => cache.derive(
            &cache::COMMIT_FILES,
            sha,
            None,
            compute,
            |stored| serde_json::from_value::<Vec<String>>(stored).ok(),
            // never cache an empty result
            |files| (!files.is_empty()).then(|| serde_json::json!(files)),
        ),
    }
}

/// Microseconds between two instants, absolute (Python: `abs(delta.total_seconds())`;
/// a timedelta is exact to the microsecond, so integers order identically).
fn distance_us(a: DateTime<Utc>, b: DateTime<Utc>) -> i64 {
    (a - b).num_microseconds().unwrap_or(i64::MAX).abs()
}

/// `main_path` and `tops` (the realpaths of the entry's checkouts) are passed
/// by value-ish borrow rather than as `&RepoEntry`: the caller holds the
/// commits as `&mut`, which live inside that same entry.
fn match_commits_likely(
    main_path: &str,
    tops: &[String],
    commits: &mut [&mut Commit],
    sessions: &[&Session],
    cache: &mut Option<&mut dyn DerivedCache>,
    paths: &mut Realpaths,
) {
    let mut budget = LIKELY_COMMIT_CAP;
    for c in commits.iter_mut() {
        if !c.attributions.is_empty() || budget <= 0 {
            continue;
        }
        budget -= 1;
        let files: HashSet<String> = commit_files(cache, main_path, &c.sha).into_iter().collect();
        if files.is_empty() {
            continue;
        }
        let lo = c.when - likely_window_before();
        let hi = c.when + likely_window_after();
        let mut candidates: Vec<(i64, &Session, DateTime<Utc>)> = Vec::new();
        for s in sessions {
            let mut best: Option<DateTime<Utc>> = None;
            for (fp, ts) in &s.edited_files {
                if !(lo <= *ts && *ts <= hi) {
                    continue;
                }
                let rp = paths.of(fp);
                // `os.path.relpath(rp, t)` for the first checkout `rp` sits under
                let rel = tops.iter().find_map(|t| rp.strip_prefix(&format!("{t}/")).map(str::to_string));
                if !rel.is_some_and(|r| files.contains(&r)) {
                    continue;
                }
                if best.is_none_or(|b| distance_us(c.when, *ts) < distance_us(c.when, b)) {
                    best = Some(*ts);
                }
            }
            if let Some(best) = best {
                candidates.push((distance_us(c.when, best), s, best));
            }
        }
        candidates.sort_by_key(|t| t.0);
        c.attributions.extend(candidates.iter().take(3).map(|(_, s, ts)| attr(s, "likely", Some(*ts))));
    }
}

/// Attribute every Repo Entry's pending files and commits to Sessions, in place.
///
/// `cache` is the Derived Cache the per-commit file lists ride on; `None` and
/// a [`cache::NullCache`] both mean "compute every time".
pub fn attribute(entries: &mut [RepoEntry], sessions: &[Session], mut cache: Option<&mut dyn DerivedCache>) {
    let active: Vec<&Session> =
        sessions.iter().filter(|s| !s.edited_files.is_empty() || !s.commit_hashes.is_empty()).collect();
    let mut paths = Realpaths::default();
    // built once, only if some checkout has pending files to attribute
    let any_pending = entries.iter().any(|e| e.checkouts.iter().any(|co| !co.pending.is_empty()));
    let index = EditIndex::build(if any_pending { &active } else { &[] }, &mut paths);
    let index = &index;
    for entry in entries.iter_mut() {
        match_pending(entry, &active, index);
        let main_path = entry.main_path.clone();
        let tops: Vec<String> = entry.checkouts.iter().map(|co| py_realpath(&co.path)).collect();
        // every unpushed commit of every checkout, then the Done ones: disjoint
        // fields of `entry`, so all of them can be `&mut` at once
        let mut all_commits: Vec<&mut Commit> = entry
            .checkouts
            .iter_mut()
            .flat_map(|co| co.unpushed.iter_mut())
            .chain(entry.done.iter_mut())
            .collect();
        match_commits_exact(&mut all_commits, &active);
        match_commits_likely(&main_path, &tops, &mut all_commits, &active, &mut cache, &mut paths);
    }
}

/// Invert pending-file attributions into Session Rollups.
///
/// Each file lands in exactly one Rollup — its latest Session (attributions
/// are sorted newest-first). Older Sessions that also touched the file survive
/// as the `also ~"…"` annotation in the drill-down, not as duplicate Rollups.
/// Files no Session explains collect in a trailing unattributed Rollup. Sorted
/// by most recent activity, unattributed always last.
pub fn rollups(entry: &RepoEntry) -> Vec<Rollup> {
    // an insertion-ordered dict: ties in the sort below keep first-seen order
    let mut buckets: IndexMap<String, Rollup> = IndexMap::new();
    let mut unattributed = Rollup::new(None, "unattributed");
    for co in &entry.checkouts {
        for pf in &co.pending {
            let Some(a) = pf.attributions.first() else {
                unattributed.files.push((co.branch.clone(), pf.clone()));
                continue;
            };
            // latest Session wins; one Rollup per file
            let r = buckets.entry(a.session_id.clone()).or_insert_with(|| Rollup {
                session_id: Some(a.session_id.clone()),
                title: a.title.clone(),
                agent: a.agent.clone(),
                ..Default::default()
            });
            r.files.push((co.branch.clone(), pf.clone()));
            if let Some(when) = a.when {
                if r.last_activity.is_none_or(|la| when > la) {
                    r.last_activity = Some(when);
                }
            }
        }
    }
    let mut out: Vec<Rollup> = buckets.into_values().collect();
    out.sort_by_key(|r| Reverse(r.last_activity.unwrap_or(EPOCH)));
    if !unattributed.files.is_empty() {
        out.push(unattributed);
    }
    out
}
