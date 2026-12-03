//! A fake LLM transport: canned text in, a `Result` out — the Rust twin of
//! `tests/support/llm.py`.
//!
//! Every paid pass Standup makes goes through one seam — prompt and model in,
//! text plus priceable `usage` out (`llmpass`, ADR 0003 § the LLM-pass seam) —
//! so a single double stands in for the whole outside world on the generation
//! path. With it, the work that surrounds a pass (locking, digesting, output
//! parsing, storing, Overhead itemisation) is exercised with **no `claude`
//! binary and no network**.
//!
//! `FakeLLM` is a `Transport`: it is called with a `Pass` and answers with a
//! `Result`. It records every `Pass` it was handed, because *what reached which
//! pass* is half of what the panel's fan-out has to get right — the Recurrence
//! Expert must see the siblings and the concluder must never see the transcript
//! (ADR 0003 § the Audit).
//!
//! Include it from a test crate with `#[path = "support/llm.rs"] mod llm;`.

// Each test crate that includes this file uses a different subset of it.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Map, Value};
use standup::llmpass::{Pass, Result, Transport, TransportError};

/// The reply shape a Session Brief pass is contracted to answer in
/// (`briefgen.PROMPT`). Kept here so a Brief test reads as a test of the
/// *parsing*, not of a string literal it also had to invent.
pub const BRIEF_REPLY: &str = "OBJECTIVE: Teach the inbox to read Session Briefs\n\
STATUS: in-progress\n\
SUMMARY:\n\
- read the store\n\
- rendered the objective\n";

/// `tests/support/sessions.py`'s `DEFAULT_USAGE`, one assistant turn's usage in
/// the shape the logs carry. Lives here until the `sessions` twin lands; then
/// this should re-export that one.
pub fn default_usage() -> Map<String, Value> {
    let v = json!({
        "input_tokens": 12,
        "output_tokens": 340,
        "cache_read_input_tokens": 27_996,
        "cache_creation_input_tokens": 3_500,
        "cache_creation": {"ephemeral_5m_input_tokens": 3_500,
                           "ephemeral_1h_input_tokens": 0},
        "service_tier": "standard",
        "speed": "standard",
    });
    match v {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

/// A transport that answers from canned text.
///
/// `reply` answers every pass; `replies` overrides it per pass label; `raises`
/// maps a label to the error that pass fails with. `usage` is the priced
/// `usage` each Result carries, so a test can assert Brief/Audit Overhead is
/// still recorded and still priced by the Rate Card.
///
/// `passes` sits behind a `Mutex` because the fan-out calls one transport from
/// several threads (`Transport: Sync`).
pub struct FakeLLM {
    pub reply: String,
    pub replies: HashMap<String, String>,
    pub raises: HashMap<String, TransportError>,
    pub usage: Map<String, Value>,
    passes: Mutex<Vec<Pass>>,
}

impl Default for FakeLLM {
    fn default() -> Self {
        FakeLLM {
            reply: "a claim".into(),
            replies: HashMap::new(),
            raises: HashMap::new(),
            usage: default_usage(),
            passes: Mutex::new(Vec::new()),
        }
    }
}

impl FakeLLM {
    /// `FakeLLM()` — answers "a claim" to everything.
    pub fn new() -> Self {
        Self::default()
    }

    /// `FakeLLM(reply=…)`
    pub fn reply(mut self, text: &str) -> Self {
        self.reply = text.into();
        self
    }

    /// `FakeLLM(replies={label: text, …})`
    pub fn replies(mut self, pairs: &[(&str, &str)]) -> Self {
        for (label, text) in pairs {
            self.replies.insert((*label).into(), (*text).into());
        }
        self
    }

    /// `FakeLLM(raises={label: exc})`
    pub fn raises(mut self, label: &str, err: TransportError) -> Self {
        self.raises.insert(label.into(), err);
        self
    }

    /// `FakeLLM(usage=…)`
    pub fn usage(mut self, usage: Map<String, Value>) -> Self {
        self.usage = usage;
        self
    }

    // -- reading back what the seam was asked ----------------------------

    /// Every pass handed to this transport, in call order.
    pub fn passes(&self) -> Vec<Pass> {
        self.passes.lock().unwrap().clone()
    }

    pub fn labels(&self) -> Vec<String> {
        self.passes().into_iter().map(|p| p.label).collect()
    }

    pub fn pass_for(&self, label: &str) -> Pass {
        let passes = self.passes();
        match passes.iter().find(|p| p.label == label) {
            Some(p) => p.clone(),
            None => {
                let saw: Vec<String> = self.labels().iter().map(|l| format!("'{l}'")).collect();
                panic!("no pass labelled '{label}'; saw [{}]", saw.join(", "))
            }
        }
    }

    /// Everything one pass was shown — instruction and evidence together, which
    /// is the unit a claim about "what this Expert saw" is about.
    pub fn text_for(&self, label: &str) -> String {
        let p = self.pass_for(label);
        format!("{}\n{}", p.prompt, p.context)
    }
}

impl Transport for FakeLLM {
    fn call(&self, p: &Pass) -> std::result::Result<Result, TransportError> {
        self.passes.lock().unwrap().push(p.clone());
        if let Some(err) = self.raises.get(&p.label) {
            return Err(err.clone());
        }
        let text = self.replies.get(&p.label).unwrap_or(&self.reply).clone();
        Ok(Result {
            label: p.label.clone(),
            model: p.model.clone(),
            text,
            usage: Some(self.usage.clone()),
        })
    }
}
