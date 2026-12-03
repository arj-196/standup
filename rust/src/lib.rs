//! standup, ported to Rust.
//!
//! Modules are 1:1 with `src/standup/<module>.py` (ADR 0008 § the 1:1 module
//! rule), so every ADR citation and doc reference keeps pointing at something
//! real. Uncomment one line per module as it is ported, in wave order
//! (docs/rust-port-plan.md § 6).

pub mod cli;

// Wave A — no internal imports
// pub mod models;
// pub mod rates;
// pub mod handles;
// pub mod termout;
// pub mod toolcalls;
// pub mod unidiff;
// pub mod theme;
// pub mod artifacts;
// pub mod llmpass;

// Wave B — readers
// pub mod cache;
// pub mod logs;
// pub mod claude_logs;
// pub mod codex_logs;
// pub mod gitstate;
// pub mod fragments;
// pub mod loops;
// pub mod brief;
// pub mod audit;

// Wave C — joins and views
// pub mod join;
// pub mod universe;
// pub mod cost;
// pub mod transcript;
// pub mod render;
// pub mod diffrows;
// pub mod diffview;

// Wave D — CLI and generators (`cli` is live above)
// pub mod briefgen;
// pub mod auditgen;
// pub mod install;

// Wave E — the Watch
// pub mod watchstream;
// pub mod watchrow;
// pub mod watchui;
