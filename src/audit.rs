//! Audit adapter (ADR 0003 § the Audit); port of the retired Python build's `audit.py`.
//!
//! An Audit is the on-demand, LLM-authored judgment of one Session: which turns
//! are LLM-as-CPU work, whether the pattern recurs in sibling Sessions, and a
//! Handoff Prompt for scripting it away. The Expert Panel in `auditgen` produces
//! it; the read path only ever *reads*, exactly like a Session Brief.
//!
//! Location, frontmatter, atomic write, pruning and staleness are the Artifact
//! store's (`artifacts`, ADR 0003 § the Artifact store) — a Brief and an Audit
//! differ only in their fields:
//!
//! ```text
//! ---
//! session_id: <the Session this judges>
//! target_title: <its derived title at generation time>
//! generated: 2026-07-30T09:12:00Z
//! siblings_considered: 12
//! overhead: [{"label": …, "model": …, "usage": {…}}]   # one per panel pass
//! ---
//! <the concluder's markdown — the Audit proper>
//! ```
//!
//! `overhead` is priced by the Rate Card as Audit Overhead, itemised per Expert.
//! An Audit is staled by its *target* Session continuing past generation, never
//! by sibling drift: the siblings are evidence the panel weighed, not the claim.
//! A missing or unreadable Audit is never an error: `standup audit` simply
//! offers to generate one.
//!
//! `*_in` twins take the store explicitly, as in `brief`.

use std::io;
use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::artifacts::{self, FieldValue, Store};
use crate::clock::Timestamp;
use crate::rates;
use crate::termout;

/// `~/.standup/audits/<sessionId>.audit.md`, the root read at call time.
pub const STORE: Store = Store::new("audits", ".audit.md");

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Audit {
    pub session_id: String,
    /// the concluder's markdown — the Audit proper
    pub body: String,
    pub generated: Option<Timestamp>,
    pub target_title: Option<String>,
    pub siblings_considered: i64,
    /// one `{label, model, usage}` per panel pass (4 Experts + concluder);
    /// JSON objects, because a hand-edited file may carry any shape
    pub overhead: Vec<Map<String, Value>>,
    pub stale: bool,
}

impl Audit {
    pub fn new(session_id: impl Into<String>) -> Self {
        Audit { session_id: session_id.into(), ..Default::default() }
    }

    /// Total Audit Overhead: each pass whose `usage` is an object, priced by
    /// the Rate Card (an unpriced model counts 0.0).
    pub fn overhead_cost(&self) -> f64 {
        self.overhead
            .iter()
            .filter_map(|o| match o.get("usage") {
                Some(Value::Object(usage)) => Some(rates::turn_cost(model_of(o), usage).unwrap_or(0.0)),
                _ => None,
            })
            .fold(0.0, |acc, c| acc + c)
    }

    /// `(label, cost)` per pass — the itemisation ADR 0003 § the Audit
    /// requires. A pass without a usable `usage` object costs 0.0; a missing
    /// label is `"?"`.
    pub fn overhead_items(&self) -> Vec<(String, f64)> {
        self.overhead
            .iter()
            .map(|o| {
                let cost = match o.get("usage") {
                    Some(Value::Object(usage)) => rates::turn_cost(model_of(o), usage).unwrap_or(0.0),
                    _ => 0.0,
                };
                let label = match o.get("label") {
                    None => "?".to_string(),
                    Some(Value::String(s)) => s.clone(),
                    // Python hands back the object itself; a non-string label
                    // is a hand edit, shown as its JSON
                    Some(other) => other.to_string(),
                };
                (label, cost)
            })
            .collect()
    }
}

impl artifacts::Claim for Audit {
    fn generated(&self) -> Option<Timestamp> {
        self.generated
    }
    fn stale(&self) -> bool {
        self.stale
    }
    fn set_stale(&mut self, stale: bool) {
        self.stale = stale;
    }
}

// An Audit has no status of its own: `status` keeps its default `None`.
impl termout::Claim for Audit {
    fn stale(&self) -> bool {
        self.stale
    }
}

/// A pass's model as a Rate Card key; a non-string model is unpriced.
fn model_of(o: &Map<String, Value>) -> Option<&str> {
    o.get("model").and_then(Value::as_str)
}

pub fn load_one(session_id: &str) -> Option<Audit> {
    load_one_in(&STORE, session_id)
}

/// [`load_one`] over an explicit store.
pub fn load_one_in(store: &Store, session_id: &str) -> Option<Audit> {
    let doc = store.read(session_id)?;
    let fm = &doc.frontmatter;
    Some(Audit {
        session_id: session_id.to_string(),
        body: py_strip(&doc.body).to_string(),
        generated: fm.timestamp("generated"),
        target_title: fm.text("target_title"),
        siblings_considered: fm.count("siblings_considered"),
        overhead: fm.records("overhead"),
        stale: false,
    })
}

/// Write one Audit — the inverse of [`load_one`]. A pass that recorded no
/// `usage` is not written: it could not be itemised as Audit Overhead, and an
/// Audit's frontmatter is exactly what the cost views can price.
///
/// A kept pass lacking `label`, `model` or `usage` is Python's `KeyError`;
/// here it is an `InvalidInput` error with the same message.
pub fn save(audit: &Audit) -> io::Result<PathBuf> {
    save_in(&STORE, audit)
}

/// [`save`] over an explicit store.
pub fn save_in(store: &Store, audit: &Audit) -> io::Result<PathBuf> {
    let mut overhead = Vec::new();
    for o in audit.overhead.iter().filter(|o| o.get("usage").is_some_and(py_truthy)) {
        let mut row = Map::new();
        for key in ["label", "model", "usage"] {
            let value = o.get(key).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("KeyError: '{key}'"))
            })?;
            row.insert(key.to_string(), value.clone());
        }
        overhead.push(Value::Object(row));
    }
    store.write(
        &audit.session_id,
        [
            ("session_id", FieldValue::from(audit.session_id.clone())),
            ("target_title", audit.target_title.clone().into()),
            ("generated", audit.generated.into()),
            ("siblings_considered", audit.siblings_considered.into()),
            ("overhead", overhead.into()),
        ],
        &audit.body,
    )
}

/// Python truthiness of a JSON value: `None`, `False`, `0`, `0.0`, `""`, `[]`
/// and `{}` are falsy.
fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Python `str.strip()` (private twin; see `brief`).
fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}
