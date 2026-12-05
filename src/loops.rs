//! Loop detection (ADR 0003 § the Audit): repeated same-shape tool-call
//! n-grams in a Session. Port of the retired Python build's `loops.py`.
//!
//! A Loop is a *measured fact*, not a judgment — a run of >= [`MIN_ITERATIONS`]
//! repetitions of an n-gram (n <= [`MAX_NGRAM`]) of tool calls matching on tool
//! name + argument shape (dirname for file tools, command head for the shell
//! tool). Its Loop Cost is the summed per-turn Notional Cost of the assistant
//! turns the loop's calls live in — a carve-out of the Session's Notional Cost,
//! never a projected saving.
//!
//! Detection is free, deterministic, and always-on: derived purely from the
//! JSONL and cached in the Derived Cache keyed on (size, mtime_ns,
//! [`DETECTOR_VERSION`]) (ADR 0001 § the Derived Cache). Whether a Loop is
//! *scriptable* is a semantic question that belongs to the Audit (the Loop
//! Expert), never to this module.
//!
//! A display floor keeps noise (retry storms, cheap grinds) out of view: a Loop
//! prints only when its cost clears min($1, 10% of the session's Notional
//! Cost). Below-floor Loops still exist in the data — the Audit may see them.

use std::collections::HashSet;
use std::path::Path;

use indexmap::IndexMap;
use serde_json::{json, Value};

use crate::cache::{self, DerivedCache};
use crate::logs::{self, LineReader, ToolCall};
use crate::toolcalls;

/// bump when detection logic changes (invalidates cache rows)
pub const DETECTOR_VERSION: i64 = 4;

pub const MIN_ITERATIONS: usize = 5;
pub const MAX_NGRAM: usize = 3;
/// non-matching calls tolerated between iterations
pub const GAP_TOLERANCE: usize = 2;
pub const FLOOR_DOLLARS: f64 = 1.0;
pub const FLOOR_FRACTION: f64 = 0.10;

/// Tools whose argument is a path, so two calls are "the same" when they name
/// the same directory. The file-touching ones are the reader's own set
/// (`edit_tools`, per dialect); these are the local reads beside them.
pub const READ_TOOLS: [&str; 3] = ["Read", "Glob", "Grep"];
const PATH_KEYS: [&str; 3] = ["file_path", "notebook_path", "path"];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Loop {
    /// `"Read→Edit src/standup"`, `"Bash pytest"`
    pub label: String,
    /// the shape keys, one per gram position
    pub ngram: Vec<String>,
    pub iterations: i64,
    /// distinct assistant turns spanned
    pub turns: i64,
    /// Loop Cost — priced turns only
    pub cost: f64,
    pub unpriced_turns: i64,
    /// tool_use ids, for gutter marks
    pub tool_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LoopScan {
    /// every detected Loop, cost desc
    pub loops: Vec<Loop>,
    /// full-session Notional Cost (the floor's base)
    pub session_cost: f64,
}

/// The above-floor Loops — the only ones any view prints.
pub fn significant(scan: &LoopScan) -> Vec<Loop> {
    let floor = if scan.session_cost > 0.0 {
        FLOOR_DOLLARS.min(FLOOR_FRACTION * scan.session_cost)
    } else {
        FLOOR_DOLLARS
    };
    scan.loops.iter().filter(|l| l.cost >= floor).cloned().collect()
}

// ── Python string twins (private, by the port plan) ─────────────────────────

/// Python `str.isspace` per char: Unicode White_Space plus U+001C..U+001F.
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `os.path.basename` (posix): everything after the last `/`.
fn basename(p: &str) -> &str {
    p.rfind('/').map_or(p, |i| &p[i + 1..])
}

/// `os.path.dirname` (posix): the head, its trailing slashes stripped unless
/// it is all slashes.
fn dirname(p: &str) -> &str {
    let head = p.rfind('/').map_or("", |i| &p[..=i]);
    if !head.is_empty() && head.chars().any(|c| c != '/') {
        head.trim_end_matches('/')
    } else {
        head
    }
}

/// CPython's `sum()` over floats (3.12+): Neumaier-compensated, so a Loop's
/// cost is bit-identical to Python's `sum(priced)`.
fn py_sum(xs: &[f64]) -> f64 {
    let mut total = 0.0_f64;
    let mut comp = 0.0_f64;
    for &x in xs {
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

// ── shapes ──────────────────────────────────────────────────────────────────

/// The shape key of one tool call: what must match for calls to be 'the
/// same'. The reader says which tool is the shell and which touch files, so
/// the rule reads the same over both dialects (ADR 0001 § two dialects, one
/// reading).
fn shape(reader: &dyn LineReader, call: &ToolCall) -> String {
    let name = if call.name.is_empty() { "tool" } else { call.name.as_str() };
    if let Some(cmd) = reader.shell_command(call) {
        let head = cmd.split(py_space).find(|w| !w.is_empty()).map_or("", basename);
        return format!("{name}:{head}");
    }
    if reader.edit_tools().contains(&name) || READ_TOOLS.contains(&name) {
        let edits = reader.edits_of(call);
        let fp = match edits.first() {
            Some(e) => e.path.clone(),
            None => PATH_KEYS
                .iter()
                .find_map(|k| call.input.get(*k).and_then(Value::as_str))
                .unwrap_or("")
                .to_string(),
        };
        return format!("{name}:{}", dirname(&fp));
    }
    format!("{name}:")
}

fn short_dir(d: &str) -> String {
    let segs: Vec<&str> = d.split('/').filter(|s| !s.is_empty()).collect();
    segs[segs.len().saturating_sub(2)..].join("/")
}

fn label(gram: &[String]) -> String {
    // mcp__<server-id>__notion-fetch -> notion-fetch: the server id is
    // identity (kept in the shape key) but noise in a label. Through the
    // renderer the Watch's Calls and the Transcript's one-liners use, so a
    // tool is named the same way everywhere (ADR 0004 § Calls).
    let split = |k: &String| {
        let (a, b) = k.split_once(':').unwrap_or((k.as_str(), ""));
        (a.to_string(), b.to_string())
    };
    let tools: Vec<String> = gram.iter().map(|k| toolcalls::display_name(&split(k).0)).collect();
    let mut uniq: Vec<String> = Vec::new();
    for c in gram.iter().map(|k| split(k).1).filter(|c| !c.is_empty()) {
        if !uniq.contains(&c) {
            uniq.push(c);
        }
    }
    let mut head = tools.join("→");
    if let Some(first) = uniq.first() {
        let mut shown = if first.contains('/') { short_dir(first) } else { first.clone() };
        if uniq.len() > 1 {
            shown.push_str(" +");
        }
        head.push(' ');
        head.push_str(&shown);
    }
    head
}

// ── detection ───────────────────────────────────────────────────────────────

struct Elem {
    shape: String,
    tool_id: String,
    turn_uuid: String,
}

/// All runs of `gram` in `seq` with >= [`MIN_ITERATIONS`] iterations,
/// tolerating up to [`GAP_TOLERANCE`] non-matching elements between
/// iterations. Returns (iterations, covered indexes) per run.
fn runs_of(gram: &[String], seq: &[String]) -> Vec<(usize, Vec<usize>)> {
    let (n, total) = (gram.len(), seq.len());
    let mut runs = Vec::new();
    let mut i = 0;
    while i + n <= total {
        if seq[i..i + n] != *gram {
            i += 1;
            continue;
        }
        let mut idxs: Vec<usize> = (i..i + n).collect();
        let (mut iters, mut j, mut gap) = (1, i + n, 0);
        while j + n <= total {
            if seq[j..j + n] == *gram {
                idxs.extend(j..j + n);
                iters += 1;
                j += n;
                gap = 0;
            } else if gap < GAP_TOLERANCE {
                j += 1;
                gap += 1;
            } else {
                break;
            }
        }
        if iters >= MIN_ITERATIONS {
            runs.push((iters, idxs));
            i = j;
        } else {
            i += 1;
        }
    }
    runs
}

type TurnCost = IndexMap<String, Option<f64>>;

fn find_loops(elements: &[Elem], turn_cost: &TurnCost) -> Vec<Loop> {
    let seq: Vec<String> = elements.iter().map(|e| e.shape.clone()).collect();
    let total = seq.len();

    let mut candidates: Vec<(Vec<String>, usize, Vec<usize>)> = Vec::new();
    for n in 1..=MAX_NGRAM {
        // a slice as the map key (Python's tuple): borrowed, no copies
        let mut counts: IndexMap<&[String], usize> = IndexMap::new();
        if total >= n {
            for i in 0..=total - n {
                *counts.entry(&seq[i..i + n]).or_insert(0) += 1;
            }
        }
        for (gram, cnt) in counts {
            if cnt < MIN_ITERATIONS {
                continue;
            }
            for (iters, idxs) in runs_of(gram, &seq) {
                candidates.push((gram.to_vec(), iters, idxs));
            }
        }
    }

    // greedy by coverage: the run explaining the most calls wins its elements;
    // deterministic tiebreaks (earliest start, then the gram itself) — a
    // stable sort, as Python's
    candidates.sort_by(|a, b| {
        b.2.len().cmp(&a.2.len()).then(a.2[0].cmp(&b.2[0])).then_with(|| a.0.cmp(&b.0))
    });
    let mut consumed: HashSet<usize> = HashSet::new();
    // separate runs of the same gram are one Loop recurring — merge them
    let mut by_gram: IndexMap<Vec<String>, (usize, Vec<usize>)> = IndexMap::new();
    for (gram, iters, idxs) in candidates {
        if idxs.iter().any(|i| consumed.contains(i)) {
            continue;
        }
        consumed.extend(idxs.iter().copied());
        let entry = by_gram.entry(gram).or_insert((0, Vec::new()));
        entry.0 += iters;
        entry.1.extend(idxs);
    }

    let mut loops: Vec<Loop> = by_gram
        .into_iter()
        .map(|(gram, (iters, idxs))| {
            let mut uuids: Vec<&str> = Vec::new();
            for i in &idxs {
                let u = elements[*i].turn_uuid.as_str();
                if !uuids.contains(&u) {
                    uuids.push(u);
                }
            }
            let priced: Vec<f64> =
                uuids.iter().filter_map(|u| turn_cost.get(*u).copied().flatten()).collect();
            Loop {
                label: label(&gram),
                iterations: iters as i64,
                turns: uuids.len() as i64,
                cost: py_sum(&priced),
                unpriced_turns: (uuids.len() - priced.len()) as i64,
                tool_ids: idxs
                    .iter()
                    .map(|i| elements[*i].tool_id.clone())
                    .filter(|t| !t.is_empty())
                    .collect(),
                ngram: gram,
            }
        })
        .collect();
    loops.sort_by(|a, b| {
        b.cost
            .partial_cmp(&a.cost)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.iterations.cmp(&a.iterations))
            .then_with(|| a.label.cmp(&b.label))
    });
    loops
}

/// Read one session JSONL and detect its Loops. Pure derivation.
///
/// Both readings are the log reader's — the tool calls on a line and the
/// line's per-turn usage (ADR 0001 § the one log reader), in whichever dialect
/// the file is. What stays here is the prefilter: the reader's `hint` says
/// whether a raw line can carry either, and skipping the JSON parse on the
/// rest is the whole reason detection is free.
///
/// A turn's cost accumulates per `turn_uuid`. Claude stamps each usage line
/// with its own uuid, so this is one price per line; Codex's calls name their
/// turn while its usage lines each carry their own id, so a Loop's cost there
/// is the sum over the turns its calls fall in — coarser, and stated as such
/// (ADR 0001 § two dialects, one reading).
///
/// A log that cannot be read comes back as an empty scan (Python raises; every
/// caller reaches here through `for_session`, whose stamp check has already
/// turned a missing file into an empty scan).
pub fn detect(path: &Path) -> LoopScan {
    let mut reader = logs::reader(path);
    let mut elements: Vec<Elem> = Vec::new();
    let mut turn_cost: TurnCost = IndexMap::new();
    let mut session_cost = 0.0_f64;
    let Ok(text) = logs::read_text(path) else {
        return LoopScan::default();
    };
    for line in logs::py_lines(&text) {
        if !reader.hint(line) {
            continue;
        }
        let Some(obj) = logs::json_object(line) else {
            continue;
        };
        if let Some(turn) = reader.turn_usage(&obj, None) {
            let c = turn.cost();
            let prev = turn_cost.get(&turn.turn_uuid).copied().flatten();
            let merged = match (prev, c) {
                (None, c) => c,
                (p, None) => p,
                (Some(p), Some(c)) => Some(p + c),
            };
            turn_cost.insert(turn.turn_uuid.clone(), merged);
            if let Some(c) = c {
                session_cost += c;
            }
        }
        for call in reader.tool_calls_in(&obj, None) {
            elements.push(Elem {
                shape: shape(reader.as_ref(), &call),
                tool_id: call.tool_id,
                turn_uuid: call.turn_uuid,
            });
        }
    }
    LoopScan { loops: find_loops(&elements, &turn_cost), session_cost }
}

// ── cache round-trip ────────────────────────────────────────────────────────

fn to_cache(scan: &LoopScan) -> Option<Value> {
    Some(json!({
        "session_cost": scan.session_cost,
        "loops": scan.loops.iter().map(|l| json!({
            "label": l.label, "ngram": l.ngram, "iterations": l.iterations,
            "turns": l.turns, "cost": l.cost, "unpriced_turns": l.unpriced_turns,
            "tool_ids": l.tool_ids,
        })).collect::<Vec<_>>(),
    }))
}

/// `None` is an unreadable row (Python's `Loop(**l)` would raise): the caller
/// recomputes.
fn from_cache(d: Value) -> Option<LoopScan> {
    let mut loops = Vec::new();
    if let Some(rows) = d.get("loops").and_then(Value::as_array) {
        for l in rows {
            let strings = |k: &str| -> Option<Vec<String>> {
                l.get(k)?.as_array()?.iter().map(|v| v.as_str().map(str::to_string)).collect()
            };
            loops.push(Loop {
                label: l.get("label")?.as_str()?.to_string(),
                ngram: strings("ngram")?,
                iterations: l.get("iterations")?.as_i64()?,
                turns: l.get("turns")?.as_i64()?,
                cost: l.get("cost")?.as_f64()?,
                unpriced_turns: l.get("unpriced_turns")?.as_i64()?,
                tool_ids: strings("tool_ids")?,
            });
        }
    }
    let session_cost = d.get("session_cost").and_then(Value::as_f64).unwrap_or(0.0);
    Some(LoopScan { loops, session_cost })
}

/// Detect via the Derived Cache: unchanged files are never re-read.
pub fn for_session(path: &Path, cache: &mut dyn DerivedCache) -> LoopScan {
    let Some(stamp) = cache::Stamp::of(path) else {
        return LoopScan::default();
    };
    cache.derive(
        &cache::LOOPS,
        &logs::cache_id(path),
        Some(&stamp),
        || detect(path),
        from_cache,
        to_cache,
    )
}
