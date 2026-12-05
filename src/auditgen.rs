//! Audit generator (ADR 0003 § the Audit) — the code-driven Expert Panel.
//! Port of the retired Python build's `auditgen.py`.
//!
//! `standup audit <handle>` runs this on demand. Standup's own code performs
//! the fan-out: four narrow Sonnet Experts run in parallel over only the
//! evidence each needs, then one Opus concluder receives their claims plus the
//! deterministic data (never the raw transcript) and owns the solution and the
//! Handoff Prompt. No model ever decides the panel's shape.
//!
//! Reaching a model is `llmpass`'s (ADR 0003 § the LLM-pass seam): this module
//! builds five **Pass**es and reads five **Result**s, so the panel's shape, the
//! evidence split and the Overhead itemisation are testable against canned
//! text. The seam owns the transport, the timeout rule and the empty-result
//! rule — an Expert that answered nothing fails the whole panel, and nothing
//! partial is stored.
//!
//! Every pass's `usage` is recorded and itemised in the Audit's frontmatter as
//! Audit Overhead; each `standup audit` run prints the overhead it just
//! incurred.
//!
//! The Audit's location, frontmatter and atomic write are the Artifact store's
//! (`artifacts`), reached through `audit::save` — this module owns the panel,
//! never the file format.
//!
//! Rust shape: the durable root is a parameter ([`generate_in`] takes it)
//! where Python rebinds `artifacts.ROOT` in tests; it roots both the Brief
//! store (read for objectives) and the Audit store (written). Without an
//! injected transport the fan-out runs through `llmpass::agent_sdk`, which
//! speaks the Agent SDK's stream-json wire protocol to `claude` on PATH
//! (ADR 0003 § the LLM-pass seam); a pass that fails surfaces as an
//! [`AuditError`] and stores nothing.

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use crate::artifacts::{self, Store};
use crate::audit::{self, Audit};
use crate::cache::DerivedCache;
use crate::llmpass::{self, Pass, Transport};
use crate::models::Session;
use crate::universe::{self, Universe};
use crate::{brief, clock, logs, loops, transcript};

pub const EXPERT_MODEL: &str = "claude-sonnet-5";
pub const CONCLUDER_MODEL: &str = "claude-opus-5";
/// seconds per panel pass
pub const PASS_TIMEOUT: i64 = 420;
/// the concluder reads four Experts before it writes
pub const CONCLUDER_TIMEOUT: i64 = 600;
/// chars of target transcript fed to transcript-reading Experts
pub const MAX_DIGEST: i64 = 120_000;
/// over budget: keep this much head + the rest tail
pub const HEAD_DIGEST: i64 = 70_000;
/// most recent same-repo sessions offered to the Recurrence Expert
pub const MAX_SIBLINGS: usize = 40;

/// The panel failed: no readable turns, or a pass failed (its `PassError`
/// text, label first). Python's `AuditError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditError(pub String);

impl fmt::Display for AuditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AuditError {}

/// Why [`generate`] stored no Audit. An enum-with-data because Python raises
/// two different things out of `generate`: its own `AuditError` (the CLI
/// prints it and exits 1) and, uncaught, the store's `OSError` when the
/// atomic write itself fails.
#[derive(Debug)]
pub enum GenerateError {
    Audit(AuditError),
    Store(io::Error),
}

impl fmt::Display for GenerateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GenerateError::Audit(e) => e.fmt(f),
            GenerateError::Store(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for GenerateError {}

impl From<AuditError> for GenerateError {
    fn from(e: AuditError) -> Self {
        GenerateError::Audit(e)
    }
}

// ── deterministic evidence ─────────────────────────────────────────────────

fn loop_table(scan: &loops::LoopScan) -> String {
    if scan.loops.is_empty() {
        return "(no Loops detected)".into();
    }
    let mut lines = vec!["| loop | iterations | turns | loop cost |".to_string(), "|---|---|---|---|".to_string()];
    for l in &scan.loops {
        // `f"{x:.2f}"` and Rust's `{:.2}` both round the exact binary value
        // half-to-even
        lines.push(format!("| {} | {} | {} | ${:.2} |", l.label, l.iterations, l.turns, l.cost));
    }
    lines.join("\n")
}

fn repo_key(cwd: Option<&str>) -> Option<String> {
    universe::owner_of(cwd).map(|o| o.key)
}

/// Deterministic gathering only (ADR 0003 § the Audit): same Repo Entry,
/// capped, with title + Brief (when present) + Loop fingerprints/costs.
/// Matching is the Recurrence Expert's job.
///
/// Each sibling is an insertion-ordered JSON object (`serde_json` with
/// `preserve_order`), so the dump keeps Python's key order.
fn gather_siblings(
    target: &Session,
    sessions: &[Session],
    cache: &mut dyn DerivedCache,
    briefs: &Store,
) -> Vec<Value> {
    let Some(key) = repo_key(target.cwd.as_deref()) else {
        return Vec::new();
    };
    let mut sibs: Vec<&Session> = sessions
        .iter()
        .filter(|s| s.session_id != target.session_id && repo_key(s.cwd.as_deref()).as_deref() == Some(&key))
        .collect();
    // `sort(key=…, reverse=True)` is stable among equal keys, as `sort_by`
    // with the comparison flipped is; a missing activity sorts as oldest
    let when = |s: &Session| s.last_activity.unwrap_or(DateTime::<Utc>::MIN_UTC);
    sibs.sort_by_key(|s| std::cmp::Reverse(when(s)));
    sibs.into_iter()
        .take(MAX_SIBLINGS)
        .map(|s| {
            let b = brief::load_one_in(briefs, &s.session_id);
            let scan = loops::for_session(Path::new(&s.log_path), cache);
            let loops_json: Vec<Value> = loops::significant(&scan)
                .iter()
                .map(|l| {
                    let mut m = Map::new();
                    m.insert("label".into(), Value::String(l.label.clone()));
                    m.insert("iterations".into(), Value::from(l.iterations));
                    m.insert("cost".into(), py_float(py_round2(l.cost)));
                    Value::Object(m)
                })
                .collect();
            let mut m = Map::new();
            m.insert("handle".into(), Value::String(s.session_id.chars().take(8).collect()));
            m.insert("title".into(), Value::String(s.title()));
            m.insert("objective".into(), b.map_or(Value::Null, |b| Value::String(b.objective)));
            m.insert("loops".into(), Value::Array(loops_json));
            m.insert("session_cost".into(), py_float(py_round2(scan.session_cost)));
            Value::Object(m)
        })
        .collect()
}

// ── the panel ──────────────────────────────────────────────────────────────

/// Appended to every Expert's instruction; byte-for-byte Python's `_CLAIM_RULES`.
pub const CLAIM_RULES: &str = concat!(
    "Rules: be skeptical and concrete. Every claim must cite evidence — turn ",
    "markers (t<N>) or Loop labels from the material below. Dollar figures may ",
    "only restate numbers given to you; never project savings. Do NOT propose ",
    "fixes or scripts — a concluder owns solutions. Reply in terse markdown ",
    "bullets. If you find nothing, reply exactly: No findings."
);

fn expert(label: &str, prompt: String, context: String) -> Pass {
    Pass { context, timeout: PASS_TIMEOUT as f64, ..Pass::new(label, EXPERT_MODEL, prompt) }
}

/// The fixed roster, as five-sixths of the panel: four Experts, each handed
/// only the evidence its question needs. The instruction is the Pass's prompt;
/// the bulk evidence is its context (ADR 0003 § the LLM-pass seam).
pub fn expert_passes(
    digest: &str,
    loop_table: &str,
    target_label: &str,
    siblings: &[Value],
    target_brief: Option<&str>,
) -> Vec<Pass> {
    let transcript_evidence = format!("--- TRANSCRIPT DIGEST ---\n{digest}");
    // `if target_brief` — an empty objective is no line at all
    let objective_line = match target_brief {
        Some(b) if !b.is_empty() => format!("Target objective (LLM-authored claim): {b}\n"),
        _ => String::new(),
    };
    vec![
        expert(
            "loop-expert",
            format!(
                "You are the Loop Expert on a fixed audit panel judging one Claude \
                 Code session ({target_label}) for automatable waste.\n\
                 A deterministic detector found these Loops (repeated same-shape \
                 tool-call runs):\n\n{loop_table}\n\n\
                 For EACH Loop, judge: scriptable (a plain script could have done \
                 this work), legitimate (retries, exploration, iterative dev — not \
                 automatable), or unclear. Justify from the transcript digest that \
                 follows.\n{CLAIM_RULES}"
            ),
            transcript_evidence.clone(),
        ),
        expert(
            "llm-as-cpu",
            format!(
                "You are the LLM-as-CPU Expert on a fixed audit panel judging one \
                 Claude Code session ({target_label}).\n\
                 In the transcript digest that follows, find turns where the \
                 assistant performs mechanical data transformation IN ITS HEAD — \
                 parsing, reformatting, arithmetic, copying values between \
                 formats, generating repetitive boilerplate — work a script would \
                 do for ~$0. Distinguish from genuine reasoning/design, which is \
                 what the model is for.\n{CLAIM_RULES}"
            ),
            transcript_evidence.clone(),
        ),
        expert(
            "prompt-structure",
            format!(
                "You are the Prompt-Structure Expert on a fixed audit panel judging \
                 one Claude Code session ({target_label}).\n\
                 Judge the HUMAN's side of the transcript digest that follows: \
                 instructions re-explained that belong in CLAUDE.md, repeated \
                 boilerplate prompts that should be a skill or slash command, \
                 context pasted that a tool could fetch, vague asks that caused \
                 expensive exploration.\n{CLAIM_RULES}"
            ),
            transcript_evidence,
        ),
        expert(
            "recurrence",
            format!(
                "You are the Recurrence Expert on a fixed audit panel.\n\
                 Target session: {target_label}\n\
                 {objective_line}\
                 Target Loops:\n{loop_table}\n\n\
                 Below are sibling sessions from the SAME repository (title, \
                 objective when known, detected Loops with measured Loop Costs). \
                 Identify which siblings plausibly share the target's objective or \
                 exhibit the same Loop shapes. Report recurrence as MEASURED FACT \
                 only: name the matching siblings and sum the Loop Costs you were \
                 given (e.g. 'recurred in 4 sessions, combined Loop Cost $23'). \
                 Never forecast future costs.\n{CLAIM_RULES}"
            ),
            format!("--- SIBLINGS (JSON) ---\n{}", py_json_dumps_indent1(&Value::Array(siblings.to_vec()))),
        ),
    ]
}

/// The Opus concluder: the Experts' claims plus the deterministic Loop table,
/// and deliberately **not** the transcript (ADR 0003 § the Audit).
pub fn concluder_pass(
    target_label: &str,
    repo_path: Option<&str>,
    loop_table: &str,
    reports: &[llmpass::Result],
) -> Pass {
    let sections = reports
        .iter()
        .map(|r| {
            let text = py_strip(&r.text);
            format!("### {}\n{}", r.label, if text.is_empty() { "(empty)" } else { text })
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    // `(f" in repo {repo_path}" if repo_path else "")`
    let in_repo = match repo_path {
        Some(p) if !p.is_empty() => format!(" in repo {p}"),
        _ => String::new(),
    };
    let prompt = format!(
        "You are the concluder of a fixed audit panel for `standup`, a CLI that \
         analyses Claude Code sessions for automatable cost. Four Experts \
         examined session {target_label}{in_repo}. Their raw claims \
         follow, plus the deterministic Loop table. You did NOT read the \
         transcript — weigh the claims against each other, discard weak or \
         contradicted ones, and conclude.\n\n\
         Write the final Audit as markdown with EXACTLY these sections:\n\n\
         ## Verdict\n2-4 sentences: how much of this session's cost is \
         automatable work, and what kind.\n\n\
         ## Findings\nBullet list. Each: `~` prefix (every finding is a claim), \
         the claim, the expert it came from, the evidence (t<N> / Loop label), \
         and measured dollars where given. Keep only claims that survive \
         scrutiny.\n\n\
         ## Recurrence\nMeasured facts only, from the Recurrence Expert. If no \
         siblings match, say so in one line.\n\n\
         ## Handoff Prompt\nA single fenced ```text block: a paste-ready prompt \
         for a FRESH Claude Code session in the target repo that builds the \
         automation script(s). Self-contained: name the repo, cite the evidence \
         (`standup session <handle>`, turns t<N>), describe exactly what the \
         script must do, and require the session to verify the script against \
         a real example. If nothing is worth scripting, write `(no handoff — \
         nothing scriptable found)` instead of the fenced block.\n\n\
         Dollar figures are measured carve-outs of past cost — NEVER present \
         them as projected savings."
    );
    let context = format!("--- DETERMINISTIC LOOP TABLE ---\n{loop_table}\n\n--- EXPERT CLAIMS ---\n{sections}");
    Pass { context, timeout: CONCLUDER_TIMEOUT as f64, ..Pass::new("concluder", CONCLUDER_MODEL, prompt) }
}

// ── entry point ────────────────────────────────────────────────────────────

/// Run the full panel for one session and store the Audit. Fails with
/// [`GenerateError::Audit`] on a panel failure (nothing partial is ever
/// stored); `progress` is called with each `Result` as it lands, so a run can
/// print what it paid.
pub fn generate<F>(
    log_path: &Path,
    u: &Universe,
    progress: F,
    transport: Option<&dyn Transport>,
) -> Result<PathBuf, GenerateError>
where
    F: FnMut(&llmpass::Result),
{
    generate_in(&artifacts::default_root(), log_path, u, progress, transport)
}

/// [`generate`] under an explicit durable root (a test's `~/.standup`): the
/// Briefs are read from, and the Audit written to, stores rooted there.
pub fn generate_in<F>(
    root: &Path,
    log_path: &Path,
    u: &Universe,
    mut progress: F,
    transport: Option<&dyn Transport>,
) -> Result<PathBuf, GenerateError>
where
    F: FnMut(&llmpass::Result),
{
    let briefs = brief::STORE.rooted_at(root);
    let audits = audit::STORE.rooted_at(root);

    let sid = log_path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let sessions = u.sessions();
    let target = match sessions.iter().find(|s| s.session_id == sid) {
        Some(s) => s.clone(),
        // A footprint-less session is absent from the inbox's sweep, so read
        // its log directly — through the one log reader, which yields the same
        // Session (cwd, titles) and caches the reading for whatever asks next
        // (ADR 0001 § the one log reader). Reaching for the sweep's private
        // prefiltered scan would have made this module a rival reading.
        None => logs::read_log(log_path, &mut **u.cache()).session,
    };

    let scan = loops::for_session(log_path, &mut **u.cache());
    let looped_ids: HashSet<String> =
        loops::significant(&scan).into_iter().flat_map(|l| l.tool_ids).collect();
    let digest = transcript::digest(log_path, MAX_DIGEST, HEAD_DIGEST, &looped_ids, true);
    if py_strip(&digest).is_empty() {
        return Err(AuditError("no readable turns in this session".into()).into());
    }

    let table = loop_table(&scan);
    let siblings = gather_siblings(&target, sessions, &mut **u.cache(), &briefs);
    let b = brief::load_one_in(&briefs, &sid);
    let target_label = format!("{} \"{}\"", sid.chars().take(8).collect::<String>(), target.title());

    // Python's `try: … except PassError` around both fan-outs: a closure so
    // `?` inside it stops at the first failed pass, mapped once below
    let mut panel = || -> Result<(Vec<llmpass::Result>, llmpass::Result), llmpass::PassError> {
        let reports = llmpass::run_all(
            expert_passes(&digest, &table, &target_label, &siblings, b.as_ref().map(|b| b.objective.as_str())),
            transport,
            &mut progress,
        )?;
        // a fan-out of one: the concluder judges what the Experts claimed, so
        // it runs after them — on the same transport, through the same two rules
        let mut concluded = llmpass::run_all(
            [concluder_pass(&target_label, target.cwd.as_deref(), &table, &reports)],
            transport,
            &mut progress,
        )?;
        // `(concluder,) = …`: `run_all` answers one Result per pass
        let concluder = concluded.pop().expect("one pass, one result");
        Ok((reports, concluder))
    };
    let (reports, concluder) = panel().map_err(|e| AuditError(e.to_string()))?;

    let overhead: Vec<Map<String, Value>> =
        reports.iter().chain(std::iter::once(&concluder)).map(llmpass::Result::overhead_row).collect();
    let a = Audit {
        session_id: sid,
        body: concluder.text,
        generated: Some(clock::now().into()),
        target_title: Some(target.title()),
        siblings_considered: siblings.len() as i64,
        overhead,
        stale: false,
    };
    audit::save_in(&audits, &a).map_err(GenerateError::Store)
}

// ── Python's str/float/json semantics, privately ───────────────────────────

/// `str.isspace`: Rust's whitespace plus the four separators U+001C..U+001F.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

/// `round(x, 2)`: the correctly rounded two-decimal string, read back — what
/// CPython does (Rust's `{:.2}` rounds the exact binary value, as Python does).
fn py_round2(x: f64) -> f64 {
    format!("{x:.2}").parse().unwrap_or(x)
}

/// A float that stays a float in JSON (`1.0`, never `1`).
fn py_float(x: f64) -> Value {
    serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number)
}

/// `json.dumps(value, indent=1)` with its other defaults (`ensure_ascii=True`,
/// separators `(",", ": ")`, insertion order): written by hand because
/// `serde_json`'s pretty printer differs in escaping and float formatting.
fn py_json_dumps_indent1(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, 0, &mut out);
    out
}

fn write_json(value: &Value, depth: usize, out: &mut String) {
    let newline = |out: &mut String, d: usize| {
        out.push('\n');
        out.push_str(&" ".repeat(d));
    };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if n.is_f64() {
                out.push_str(&artifacts::py_float_repr(n.as_f64().unwrap_or(f64::NAN)));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_json_str(s, out),
        Value::Array(items) if items.is_empty() => out.push_str("[]"),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_json(item, depth + 1, out);
            }
            newline(out, depth);
            out.push(']');
        }
        Value::Object(map) if map.is_empty() => out.push_str("{}"),
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_json_str(k, out);
                out.push_str(": ");
                write_json(v, depth + 1, out);
            }
            newline(out, depth);
            out.push('}');
        }
    }
}

/// A JSON string as Python's `ensure_ascii=True` writes it: printable ASCII
/// as-is, the short escapes, everything else `\uXXXX` per UTF-16 unit.
fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Each right-hand side is Python's `json.dumps(v, indent=1)`.
    #[test]
    fn json_indent1_matches_python() {
        assert_eq!(py_json_dumps_indent1(&json!([])), "[]");
        let v = json!([{"handle": "1a2b3c4d", "title": "caf\u{e9} \"x\" \u{1f600}", "objective": null,
                        "loops": [], "session_cost": 1.0},
                       {"loops": [{"label": "Read", "iterations": 5, "cost": 0.1}], "e": {}}]);
        assert_eq!(
            py_json_dumps_indent1(&v),
            "[\n {\n  \"handle\": \"1a2b3c4d\",\n  \"title\": \"caf\\u00e9 \\\"x\\\" \\ud83d\\ude00\",\n  \
             \"objective\": null,\n  \"loops\": [],\n  \"session_cost\": 1.0\n },\n {\n  \"loops\": [\n   {\n    \
             \"label\": \"Read\",\n    \"iterations\": 5,\n    \"cost\": 0.1\n   }\n  ],\n  \"e\": {}\n }\n]"
        );
    }

    /// Python: `[round(x, 2) for x in (0.125, 0.375, 2.675, 1.005, 0.0, 12.3456)]`
    #[test]
    fn round2_matches_python() {
        let got: Vec<f64> = [0.125, 0.375, 2.675, 1.005, 0.0, 12.3456].iter().map(|x| py_round2(*x)).collect();
        assert_eq!(got, [0.12, 0.38, 2.67, 1.0, 0.0, 12.35]);
    }
}
