//! Session Brief adapter (ADR 0003 § the Session Brief); port of
//! the retired Python build's `brief.py`.
//!
//! A Session Brief is an LLM-authored, out-of-band account of a Session's
//! objective, written *during* the session by a Claude Code Stop hook (installed
//! via `standup install`). The render path only ever *reads* one — generation
//! lives in `briefgen` — so rendering stays deterministic and the "never
//! LLM-generated at render time" rule (CONTEXT.md → Resume) holds.
//!
//! Location, frontmatter, atomic write, pruning and staleness are the Artifact
//! store's (`artifacts`, ADR 0003 § the Artifact store); this module owns only
//! what is Brief-shaped — the fields the frontmatter carries and the [`Brief`]
//! they become:
//!
//! ```text
//! ---
//! objective: <one declarative line — what the session set out to do>
//! status: in-progress        # done | in-progress | blocked | abandoned
//! generated: 2026-07-22T21:40:00Z
//! model: claude-haiku-4-5
//! gen_usage: {"input_tokens": …}   # priced as Brief Overhead
//! ---
//! <freeform body — shown only in `standup session`>
//! ```
//!
//! A missing, unreadable, or objective-less Brief is never an error: the Session
//! simply renders title-only, exactly as before Briefs existed.
//!
//! Every function that reads or writes takes the store from [`STORE`] by
//! default; the `*_in` twin takes it explicitly — Python tests rebind
//! `artifacts.ROOT`, Rust tests pass the store (ADR 0008 § the parity bar).

use std::io;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::artifacts::{self, Document, FieldValue, Store};
use crate::models::{Brief, Session};
use crate::rates;
use crate::termout;

/// `~/.standup/briefs/<sessionId>.brief.md`, the root read at call time.
pub const STORE: Store = Store::new("briefs", ".brief.md");

// A trait impl, where Python duck-types: `stamp_staleness` needs
// generated/stale, `claim_hedges` needs status/stale (ADR 0003 § the shared
// model — one `~`-marking implementation).
impl artifacts::Claim for Brief {
    fn generated(&self) -> Option<crate::clock::Timestamp> {
        self.generated
    }
    fn stale(&self) -> bool {
        self.stale
    }
    fn set_stale(&mut self, stale: bool) {
        self.stale = stale;
    }
}

impl termout::Claim for Brief {
    fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }
    fn stale(&self) -> bool {
        self.stale
    }
}

fn to_brief(session_id: &str, doc: &Document) -> Option<Brief> {
    let objective = doc.frontmatter.text("objective")?; // nothing worth showing
    Some(Brief {
        session_id: session_id.to_string(),
        objective,
        status: doc.frontmatter.text("status"),
        generated: doc.frontmatter.timestamp("generated"),
        model: doc.frontmatter.text("model"),
        body: py_strip(&doc.body).to_string(),
        stale: false,
        gen_usage: doc.frontmatter.mapping("gen_usage"),
    })
}

/// Read a single Session's Brief by id, or `None` if absent/unreadable.
pub fn load_one(session_id: &str) -> Option<Brief> {
    load_one_in(&STORE, session_id)
}

/// [`load_one`] over an explicit store.
pub fn load_one_in(store: &Store, session_id: &str) -> Option<Brief> {
    to_brief(session_id, &store.read(session_id)?)
}

/// Attach each Session's Brief (if any) and hedge the ones its Session has
/// moved past. Returns `{session_id: Brief}` for the ones found, in the
/// sessions' order (an `IndexMap`, as Python's dict).
pub fn load_for_sessions(sessions: &mut [Session]) -> IndexMap<String, Brief> {
    load_for_sessions_in(&STORE, sessions)
}

/// [`load_for_sessions`] over an explicit store.
pub fn load_for_sessions_in(store: &Store, sessions: &mut [Session]) -> IndexMap<String, Brief> {
    // The files are read on the worker pool — there is one `open` per Session
    // and nearly all of them a miss, so the time is syscall latency, not work —
    // and everything order-dependent (the staleness stamp, the dict, which
    // Session a Brief lands on) happens after, in Session order, as before.
    let ids: Vec<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
    let docs = crate::gitstate::pool(&ids, |id| store.read(id));
    let mut briefs = IndexMap::new();
    for (s, doc) in sessions.iter_mut().zip(docs) {
        let Some(mut b) = doc.and_then(|d| to_brief(&s.session_id, &d)) else {
            continue;
        };
        artifacts::stamp_staleness(Some(&mut b), Some(Path::new(&s.log_path)));
        // Python shares one object between `s.brief` and the dict; a clone is
        // indistinguishable to every reader (Brief has no identity semantics).
        s.brief = Some(b.clone());
        briefs.insert(s.session_id.clone(), b);
    }
    briefs
}

/// Write one Brief — the inverse of [`load_one`], so the frontmatter contract
/// is stated once in each direction. `briefgen` decides *what* to claim; this
/// decides what a Brief looks like on disk.
pub fn save(brief: &Brief) -> io::Result<PathBuf> {
    save_in(&STORE, brief)
}

/// [`save`] over an explicit store.
pub fn save_in(store: &Store, brief: &Brief) -> io::Result<PathBuf> {
    store.write(
        &brief.session_id,
        [
            ("objective", FieldValue::from(brief.objective.clone())),
            ("status", brief.status.clone().into()),
            ("generated", brief.generated.into()),
            ("model", brief.model.clone().into()),
            ("gen_usage", brief.gen_usage.clone().into()),
        ],
        &brief.body,
    )
}

/// Notional Cost of generating this Brief (Brief Overhead, ADR 0003 § the
/// Session Brief), priced from the recorded generation usage by the Rate Card.
/// 0.0 if unknown/unpriced.
pub fn overhead_cost(brief: &Brief) -> f64 {
    match &brief.gen_usage {
        // Python: `if not brief.gen_usage` — an empty dict is falsy too
        None => 0.0,
        Some(usage) if usage.is_empty() => 0.0,
        Some(usage) => rates::turn_cost(brief.model.as_deref(), usage).unwrap_or(0.0),
    }
}

/// Python `str.strip()`: Unicode White_Space plus U+001C..U+001F (a private
/// twin, per the port's rule against sharing private helpers).
fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}
