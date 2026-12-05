//! Generating the Audit, with the model faked out (ADR 0003 § the LLM-pass
//! seam). Port of the five Audit cases of `tests/test_generation.py`, plus a
//! byte-parity case against Python.
//!
//! The seam makes the panel testable: the Expert Panel fan-out — who sees which
//! evidence, what the concluder is handed, how Overhead is itemised — runs here
//! against canned text, with no `claude` binary and no network. The durable
//! root is the fake home's, passed in (`generate_in`), never `$HOME`.
//!
//! The clock is frozen (`STANDUP_NOW`) once per test binary, before any test
//! reads it, so the stored `generated` is Python's to the byte.

#[path = "support/home.rs"]
mod home;
#[path = "support/llm.rs"]
mod llm;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::SystemTime;

use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value};
use standup::audit;
use standup::auditgen::{self, generate_in, GenerateError, CLAIM_RULES};
use standup::brief;
use standup::cache::NullCache;
use standup::llmpass::Result as PassResult;
use standup::models::Brief;
use standup::universe::Universe;

use home::FakeHome;
use llm::FakeLLM;
use repos::{RepoOpts, Scratch};
use sessions::{CallOpts, EditOpts, SessionLog, SessionOpts};

const FROZEN_NOW: &str = "2026-03-04T12:00:00Z";

/// Freeze the clock once, process-wide. Every test calls this first (after
/// the git isolation, the other process-wide setter), so no thread reads the
/// environment while it is being written.
fn setup() {
    static FREEZE: Once = Once::new();
    repos::isolate();
    FREEZE.call_once(|| std::env::set_var(standup::clock::ENV_VAR, FROZEN_NOW));
}

// ── a Session worth auditing ───────────────────────────────────────────────

fn read(path: &str) -> CallOpts {
    CallOpts::new().input("file_path", json!(path))
}

fn edit(old: &str, new: &str) -> EditOpts {
    EditOpts::new().input("old_string", json!(old)).input("new_string", json!(new))
}

/// A small Session with prose, an Edit and a plain Call.
fn session(cwd: &str) -> SessionLog {
    SessionLog::new(SessionOpts::new().cwd(cwd))
        .ai_title("Teach the inbox to read")
        .prompt("render the brief under the title")
        .turn("Reading the store first.")
        .call_with("Read", read(&format!("{cwd}/brief.py")))
        .edit_with(&format!("{cwd}/render.py"), edit("a", "b"))
        .turn("Done.")
}

fn stem(log: &Path) -> String {
    log.file_stem().unwrap().to_string_lossy().into_owned()
}

fn audits(home: &FakeHome) -> standup::artifacts::Store {
    audit::STORE.rooted_at(home.standup_root())
}

// ── the Audit's Expert Panel ───────────────────────────────────────────────

const PANEL_REPLIES: [(&str, &str); 5] = [
    ("loop-expert", "- the Read→Edit loop is scriptable (t2)"),
    ("llm-as-cpu", "No findings."),
    ("prompt-structure", "- the instruction belongs in CLAUDE.md"),
    ("recurrence", "- recurred in 1 sibling, combined Loop Cost $0.10"),
    ("concluder", "## Verdict\nMostly hand work.\n\n## Handoff Prompt\n(no handoff)"),
];

fn panel_labels() -> HashSet<String> {
    PANEL_REPLIES.iter().map(|(l, _)| l.to_string()).collect()
}

/// The target Session plus a sibling in the same Repo Entry — the
/// deterministic evidence a panel is assembled from. Returns the fake (with
/// `overrides` on top of [`PANEL_REPLIES`]), the target's log, and what must
/// outlive the test body.
struct Panel {
    home: FakeHome,
    _scratch: Scratch,
    fake: FakeLLM,
    target: PathBuf,
}

fn panel(overrides: &[(&str, &str)]) -> Panel {
    setup();
    let home = FakeHome::new();
    let scratch = Scratch::new();
    let repo = scratch.repo("tt", RepoOpts::default());
    let cwd = repo.p();
    let target = session(&cwd).save(&home.projects_dir());
    SessionLog::new(SessionOpts::new().session_id("9f8e7d6c-0000-4000-8000-000000000002").cwd(&cwd))
        .ai_title("A sibling that ground the same way")
        .prompt("do it again")
        .call_with("Read", read(&format!("{cwd}/brief.py")))
        .edit_with(&format!("{cwd}/brief.py"), edit("a", "b"))
        .save(&home.projects_dir());
    let fake = FakeLLM::new().replies(&PANEL_REPLIES).replies(overrides);
    Panel { home, _scratch: scratch, fake, target }
}

fn universe(home: &FakeHome) -> Universe {
    Universe::new(home.projects_dir(), Box::new(NullCache))
}

fn run(p: &Panel) -> Result<PathBuf, GenerateError> {
    let u = universe(&p.home);
    generate_in(&p.home.standup_root(), &p.target, &u, |_| {}, Some(&p.fake))
}

/// The panel's roster is Standup's code, never a model's discretion: four
/// narrow Sonnet Experts and one Opus concluder, every time
/// (ADR 0003 § the Audit).
#[test]
fn the_panel_fans_out_to_four_experts_and_one_concluder() {
    let p = panel(&[]);

    run(&p).unwrap();

    let labels = p.fake.labels();
    assert_eq!(labels.iter().cloned().collect::<HashSet<_>>(), panel_labels());
    // the Experts run in parallel and land in any order; the concluder runs
    // last, because it judges what they claimed
    assert_eq!(labels.last().map(String::as_str), Some("concluder"));
    let experts: HashSet<String> =
        p.fake.passes().into_iter().filter(|x| x.label != "concluder").map(|x| x.model).collect();
    assert_eq!(experts, HashSet::from([auditgen::EXPERT_MODEL.to_string()]));
    assert_eq!(p.fake.pass_for("concluder").model, auditgen::CONCLUDER_MODEL);
}

/// Only the target Session gets the deep read; the Recurrence Expert gets
/// siblings as metadata and Loop fingerprints, so audit cost does not scale
/// with sibling count (ADR 0003 § the Audit).
#[test]
fn each_expert_sees_only_the_evidence_it_needs() {
    let p = panel(&[]);

    run(&p).unwrap();

    for label in ["loop-expert", "llm-as-cpu", "prompt-structure"] {
        assert!(p.fake.text_for(label).contains("USER: render the brief under the title"), "{label}");
    }
    let recurrence = p.fake.text_for("recurrence");
    assert!(recurrence.contains("A sibling that ground the same way"));
    assert!(!recurrence.contains("USER: render the brief under the title"));
}

/// The expensive model receives the Experts' claims plus the deterministic
/// Loop table — never the raw transcript. That is what keeps its context small
/// and its cost predictable (ADR 0003 § the Audit).
#[test]
fn the_concluder_weighs_claims_and_never_reads_the_transcript() {
    let p = panel(&[]);

    run(&p).unwrap();

    let seen = p.fake.text_for("concluder");
    for claim in ["scriptable", "belongs in CLAUDE.md", "combined Loop Cost"] {
        assert!(seen.contains(claim), "{claim}");
    }
    assert!(!seen.contains("USER: render the brief under the title"));
}

/// The Audit proper is the concluder's markdown; every pass's own `usage` is
/// recorded so Audit Overhead is itemised per Expert (ADR 0003 § the Audit).
#[test]
fn an_audit_stores_the_concluders_markdown_and_itemised_overhead() {
    let p = panel(&[]);
    let u = universe(&p.home);
    let mut paid: Vec<String> = Vec::new();

    generate_in(&p.home.standup_root(), &p.target, &u, |r: &PassResult| paid.push(r.label.clone()), Some(&p.fake))
        .unwrap();

    let a = audit::load_one_in(&audits(&p.home), &stem(&p.target)).expect("an audit");
    assert!(a.body.starts_with("## Verdict"));
    let items = a.overhead_items();
    assert_eq!(
        items.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(),
        ["loop-expert", "llm-as-cpu", "prompt-structure", "recurrence", "concluder"]
    );
    assert!(items.iter().all(|(_, cost)| *cost > 0.0));
    let sum: f64 = items.iter().map(|(_, c)| c).sum();
    assert!((a.overhead_cost() - sum).abs() <= 1e-6 * sum.abs().max(1e-12));
    let mut paid_sorted = paid.clone();
    paid_sorted.sort();
    let mut want: Vec<String> = panel_labels().into_iter().collect();
    want.sort();
    assert_eq!(paid_sorted, want);
    assert_eq!(a.siblings_considered, 1);
}

/// Nothing partial is ever stored: a panel that lost an Expert raises rather
/// than writing an Audit missing a voice (ADR 0003 § the Audit).
#[test]
fn a_failed_pass_stores_no_audit() {
    let p = panel(&[("llm-as-cpu", "")]);

    let err = run(&p).unwrap_err();

    match err {
        GenerateError::Audit(e) => assert!(e.0.contains("llm-as-cpu"), "{e}"),
        other => panic!("expected an AuditError, got {other:?}"),
    }
    assert!(audit::load_one_in(&audits(&p.home), &stem(&p.target)).is_none());
}

// ── extra cases ────────────────────────────────────────────────────────────

/// A real run reaches the Agent SDK transport, which speaks the SDK's wire
/// protocol to `claude` (ADR 0003 § the LLM-pass seam). Driven here against a
/// fake `claude` that reads the handshake and exits 1 — never the real binary
/// (the wire itself is pinned in `tests/llmpass_sdk.rs`): the run fails
/// cleanly with the SDK's exit-code text, named by an Expert, never hangs,
/// stores nothing.
#[test]
fn a_real_run_whose_cli_fails_fails_cleanly() {
    use std::os::unix::fs::PermissionsExt;

    let p = panel(&[]);
    let u = universe(&p.home);
    let mut landed = 0;
    let bin = tempfile::TempDir::new().unwrap();
    let claude = bin.path().join("claude");
    fs::write(&claude, "#!/bin/sh\nIFS= read -r _\nexit 1\n").unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
    let t = |pass: &standup::llmpass::Pass| standup::llmpass::agent_sdk_with(claude.as_os_str(), pass);

    let err = generate_in(&p.home.standup_root(), &p.target, &u, |_| landed += 1, Some(&t)).unwrap_err();

    let msg = err.to_string();
    assert!(matches!(err, GenerateError::Audit(_)));
    assert!(msg.contains("Command failed with exit code 1 (exit code: 1)"), "{msg}");
    assert!(["loop-expert", "llm-as-cpu", "prompt-structure", "recurrence"].iter().any(|l| msg.starts_with(l)), "{msg}");
    assert_eq!(landed, 0);
    assert!(audit::load_one_in(&audits(&p.home), &stem(&p.target)).is_none());
}

/// A log with no readable turns pays for nothing (Python's
/// `AuditError("no readable turns in this session")`).
#[test]
fn an_unreadable_session_pays_for_nothing() {
    setup();
    let home = FakeHome::new();
    let missing = home.projects_dir().join("-tmp-tt/1b2c3d4e-0000-0000-0000-00000000dead.jsonl");
    let fake = FakeLLM::new();
    let u = universe(&home);

    let err = generate_in(&home.standup_root(), &missing, &u, |_| {}, Some(&fake)).unwrap_err();

    assert_eq!(err.to_string(), "no readable turns in this session");
    assert!(fake.passes().is_empty());
}

/// The fixed instruction texts are Python's bytes: (UTF-8 length, byte sum,
/// newlines) as Python reports them for `_CLAIM_RULES` and for each pass built
/// over placeholder evidence.
#[test]
fn the_prompts_are_pythons_bytes() {
    fn pin(s: &str) -> (usize, u64, usize) {
        let b = s.as_bytes();
        (b.len(), b.iter().map(|&x| x as u64).sum(), b.iter().filter(|&&x| x == b'\n').count())
    }
    assert_eq!(pin(CLAIM_RULES), (351, 32974, 0));
    let passes = auditgen::expert_passes("D", "T", "L", &[], None);
    let got: Vec<(String, (usize, u64, usize), String)> =
        passes.iter().map(|p| (p.label.clone(), pin(&p.prompt), p.context.clone())).collect();
    let digest = "--- TRANSCRIPT DIGEST ---\nD".to_string();
    assert_eq!(
        got,
        [
            ("loop-expert".to_string(), (750, 69533, 6), digest.clone()),
            ("llm-as-cpu".to_string(), (779, 72851, 2), digest.clone()),
            ("prompt-structure".to_string(), (717, 66776, 2), digest),
            ("recurrence".to_string(), (852, 78279, 6), "--- SIBLINGS (JSON) ---\n[]".to_string()),
        ]
    );
    assert_eq!(pin(&auditgen::concluder_pass("X", None, "T", &[]).prompt), (1387, 126081, 16));
}

// ── byte parity with Python ────────────────────────────────────────────────

const PARITY_CWD: &str = "/nonexistent-standup-parity/tt";

fn at(h: u32, m: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 4, h, m, 0).unwrap()
}

fn touch(path: &Path, when: DateTime<Utc>) {
    File::options().write(true).open(path).unwrap().set_modified(SystemTime::from(when)).unwrap();
}

fn parity_brief(session_id: &str, objective: &str, status: &str, body: &str) -> Brief {
    Brief {
        session_id: session_id.into(),
        objective: objective.into(),
        status: Some(status.into()),
        generated: Some(at(11, 55).into()),
        model: Some("claude-haiku-4-5".into()),
        body: body.into(),
        stale: false,
        gen_usage: None,
    }
}

/// The Audit file Rust stores, and every pass it builds, equal Python's for
/// the same fixture, fake replies and frozen clock: a looped target with a
/// non-ASCII, quoted title and a Brief; a looped sibling with a non-ASCII
/// Brief; an unlooped sibling; a session in another directory. The expected
/// values are `uv run python audit_parity.py` (the script mirrors this
/// fixture with `tests/support/sessions.py` and `tests/support/llm.py`),
/// embedded verbatim.
#[test]
fn the_stored_audit_and_every_pass_are_pythons_bytes() {
    setup();
    let home = FakeHome::new();
    let projects = home.projects_dir();
    let opts = || SessionOpts::new().cwd(PARITY_CWD).start(at(11, 0));

    let mut target = SessionLog::new(opts())
        .ai_title("Teach the caf\u{e9} to read \u{2014} \"fast\"")
        .prompt("render the brief under the title")
        .turn("Reading the store first.");
    for i in 0..6 {
        target = target
            .call_with("Read", read(&format!("{PARITY_CWD}/brief{i}.py")))
            .edit_with(&format!("{PARITY_CWD}/render.py"), edit(&format!("a{i}"), &format!("b{i}")));
    }
    let tpath = target.turn("Done.").save(&projects);

    let mut sib_a = SessionLog::new(opts().session_id("9f8e7d6c-0000-4000-8000-000000000002"))
        .ai_title("A sibling that ground the same way")
        .prompt("do it again");
    for i in 0..6 {
        sib_a = sib_a
            .call_with("Read", read(&format!("{PARITY_CWD}/brief{i}.py")))
            .edit_with(&format!("{PARITY_CWD}/brief.py"), edit("a", "b"));
    }
    let apath = sib_a.save(&projects);
    let bpath = SessionLog::new(opts().session_id("5e5e5e5e-0000-4000-8000-000000000003"))
        .prompt("a quick one, nothing looped")
        .edit_with(&format!("{PARITY_CWD}/x.py"), edit("a", "b"))
        .save(&projects);
    let opath = SessionLog::new(
        opts().session_id("0f0f0f0f-0000-4000-8000-000000000004").cwd("/nonexistent-standup-parity/elsewhere"),
    )
    .prompt("not a sibling")
    .edit_with("/nonexistent-standup-parity/elsewhere/y.py", edit("a", "b"))
    .save(&projects);
    for (p, when) in [(&apath, at(11, 30)), (&bpath, at(11, 40)), (&opath, at(11, 45)), (&tpath, at(11, 50))] {
        touch(p, when);
    }

    let briefs = brief::STORE.rooted_at(home.standup_root());
    brief::save_in(&briefs, &parity_brief(&stem(&tpath), "Teach the inbox \u{2014} properly", "done", "- x")).unwrap();
    brief::save_in(&briefs, &parity_brief(&stem(&apath), "Ship the na\u{ef}ve view", "in-progress", "- y")).unwrap();

    let fake = FakeLLM::new().replies(&[
        ("loop-expert", "- the Read\u{2192}Edit loop is scriptable (t2)"),
        ("llm-as-cpu", "No findings."),
        ("prompt-structure", "- the instruction belongs in CLAUDE.md"),
        ("recurrence", "- recurred in 1 sibling, combined Loop Cost $0.10"),
        ("concluder", "## Verdict\nMostly hand work.\n\n## Handoff Prompt\n(no handoff)"),
    ]);
    let u = universe(&home);

    let out = generate_in(&home.standup_root(), &tpath, &u, |_| {}, Some(&fake)).unwrap();

    let want: Value = serde_json::from_str(PYTHON_PARITY).unwrap();
    assert_eq!(fs::read_to_string(&out).unwrap(), want["audit"].as_str().unwrap());
    let want_passes = want["passes"].as_object().unwrap();
    assert_eq!(want_passes.len(), 5);
    for (label, w) in want_passes {
        let p = fake.pass_for(label);
        assert_eq!(p.model, w["model"].as_str().unwrap(), "{label} model");
        assert_eq!(p.prompt, w["prompt"].as_str().unwrap(), "{label} prompt");
        assert_eq!(p.context, w["context"].as_str().unwrap(), "{label} context");
        assert_eq!(p.timeout, w["timeout"].as_f64().unwrap(), "{label} timeout");
        assert_eq!(p.cwd, None, "{label} cwd");
        assert!(w["cwd"].is_null());
    }
}

/// `{"audit": <file text>, "passes": {label: {model, prompt, context, timeout,
/// cwd}}}` as Python printed it (`json.dump(…, ensure_ascii=True, indent=1)`).
const PYTHON_PARITY: &str = r####"{
 "audit": "---\nsession_id: 1a2b3c4d-0000-4000-8000-000000000001\ntarget_title: Teach the caf\u00e9 to read \u2014 \"fast\"\ngenerated: 2026-03-04T12:00:00+00:00\nsiblings_considered: 2\noverhead: [{\"label\":\"loop-expert\",\"model\":\"claude-sonnet-5\",\"usage\":{\"input_tokens\":12,\"output_tokens\":340,\"cache_read_input_tokens\":27996,\"cache_creation_input_tokens\":3500,\"cache_creation\":{\"ephemeral_5m_input_tokens\":3500,\"ephemeral_1h_input_tokens\":0},\"service_tier\":\"standard\",\"speed\":\"standard\"}},{\"label\":\"llm-as-cpu\",\"model\":\"claude-sonnet-5\",\"usage\":{\"input_tokens\":12,\"output_tokens\":340,\"cache_read_input_tokens\":27996,\"cache_creation_input_tokens\":3500,\"cache_creation\":{\"ephemeral_5m_input_tokens\":3500,\"ephemeral_1h_input_tokens\":0},\"service_tier\":\"standard\",\"speed\":\"standard\"}},{\"label\":\"prompt-structure\",\"model\":\"claude-sonnet-5\",\"usage\":{\"input_tokens\":12,\"output_tokens\":340,\"cache_read_input_tokens\":27996,\"cache_creation_input_tokens\":3500,\"cache_creation\":{\"ephemeral_5m_input_tokens\":3500,\"ephemeral_1h_input_tokens\":0},\"service_tier\":\"standard\",\"speed\":\"standard\"}},{\"label\":\"recurrence\",\"model\":\"claude-sonnet-5\",\"usage\":{\"input_tokens\":12,\"output_tokens\":340,\"cache_read_input_tokens\":27996,\"cache_creation_input_tokens\":3500,\"cache_creation\":{\"ephemeral_5m_input_tokens\":3500,\"ephemeral_1h_input_tokens\":0},\"service_tier\":\"standard\",\"speed\":\"standard\"}},{\"label\":\"concluder\",\"model\":\"claude-opus-5\",\"usage\":{\"input_tokens\":12,\"output_tokens\":340,\"cache_read_input_tokens\":27996,\"cache_creation_input_tokens\":3500,\"cache_creation\":{\"ephemeral_5m_input_tokens\":3500,\"ephemeral_1h_input_tokens\":0},\"service_tier\":\"standard\",\"speed\":\"standard\"}}]\n---\n\n## Verdict\nMostly hand work.\n\n## Handoff Prompt\n(no handoff)\n",
 "passes": {
  "loop-expert": {
   "model": "claude-sonnet-5",
   "prompt": "You are the Loop Expert on a fixed audit panel judging one Claude Code session (1a2b3c4d \"Teach the caf\u00e9 to read \u2014 \"fast\"\") for automatable waste.\nA deterministic detector found these Loops (repeated same-shape tool-call runs):\n\n| loop | iterations | turns | loop cost |\n|---|---|---|---|\n| Read\u2192Edit nonexistent-standup-parity/tt | 6 | 12 | $0.21 |\n\nFor EACH Loop, judge: scriptable (a plain script could have done this work), legitimate (retries, exploration, iterative dev \u2014 not automatable), or unclear. Justify from the transcript digest that follows.\nRules: be skeptical and concrete. Every claim must cite evidence \u2014 turn markers (t<N>) or Loop labels from the material below. Dollar figures may only restate numbers given to you; never project savings. Do NOT propose fixes or scripts \u2014 a concluder owns solutions. Reply in terse markdown bullets. If you find nothing, reply exactly: No findings.",
   "context": "--- TRANSCRIPT DIGEST ---\nUSER: render the brief under the title\n[t1 ($0.02)] CLAUDE: Reading the store first.\n  \u27f3 Read /nonexistent-standup-parity/tt/brief0.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief1.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief2.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief3.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief4.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief5.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n[t14 ($0.02)] CLAUDE: Done.",
   "timeout": 420,
   "cwd": null
  },
  "llm-as-cpu": {
   "model": "claude-sonnet-5",
   "prompt": "You are the LLM-as-CPU Expert on a fixed audit panel judging one Claude Code session (1a2b3c4d \"Teach the caf\u00e9 to read \u2014 \"fast\"\").\nIn the transcript digest that follows, find turns where the assistant performs mechanical data transformation IN ITS HEAD \u2014 parsing, reformatting, arithmetic, copying values between formats, generating repetitive boilerplate \u2014 work a script would do for ~$0. Distinguish from genuine reasoning/design, which is what the model is for.\nRules: be skeptical and concrete. Every claim must cite evidence \u2014 turn markers (t<N>) or Loop labels from the material below. Dollar figures may only restate numbers given to you; never project savings. Do NOT propose fixes or scripts \u2014 a concluder owns solutions. Reply in terse markdown bullets. If you find nothing, reply exactly: No findings.",
   "context": "--- TRANSCRIPT DIGEST ---\nUSER: render the brief under the title\n[t1 ($0.02)] CLAUDE: Reading the store first.\n  \u27f3 Read /nonexistent-standup-parity/tt/brief0.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief1.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief2.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief3.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief4.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief5.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n[t14 ($0.02)] CLAUDE: Done.",
   "timeout": 420,
   "cwd": null
  },
  "prompt-structure": {
   "model": "claude-sonnet-5",
   "prompt": "You are the Prompt-Structure Expert on a fixed audit panel judging one Claude Code session (1a2b3c4d \"Teach the caf\u00e9 to read \u2014 \"fast\"\").\nJudge the HUMAN's side of the transcript digest that follows: instructions re-explained that belong in CLAUDE.md, repeated boilerplate prompts that should be a skill or slash command, context pasted that a tool could fetch, vague asks that caused expensive exploration.\nRules: be skeptical and concrete. Every claim must cite evidence \u2014 turn markers (t<N>) or Loop labels from the material below. Dollar figures may only restate numbers given to you; never project savings. Do NOT propose fixes or scripts \u2014 a concluder owns solutions. Reply in terse markdown bullets. If you find nothing, reply exactly: No findings.",
   "context": "--- TRANSCRIPT DIGEST ---\nUSER: render the brief under the title\n[t1 ($0.02)] CLAUDE: Reading the store first.\n  \u27f3 Read /nonexistent-standup-parity/tt/brief0.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief1.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief2.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief3.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief4.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n  \u27f3 Read /nonexistent-standup-parity/tt/brief5.py\n  \u27f3 Edit /nonexistent-standup-parity/tt/render.py  {\"old_string\": \"a\u2026\n[t14 ($0.02)] CLAUDE: Done.",
   "timeout": 420,
   "cwd": null
  },
  "recurrence": {
   "model": "claude-sonnet-5",
   "prompt": "You are the Recurrence Expert on a fixed audit panel.\nTarget session: 1a2b3c4d \"Teach the caf\u00e9 to read \u2014 \"fast\"\"\nTarget objective (LLM-authored claim): Teach the inbox \u2014 properly\nTarget Loops:\n| loop | iterations | turns | loop cost |\n|---|---|---|---|\n| Read\u2192Edit nonexistent-standup-parity/tt | 6 | 12 | $0.21 |\n\nBelow are sibling sessions from the SAME repository (title, objective when known, detected Loops with measured Loop Costs). Identify which siblings plausibly share the target's objective or exhibit the same Loop shapes. Report recurrence as MEASURED FACT only: name the matching siblings and sum the Loop Costs you were given (e.g. 'recurred in 4 sessions, combined Loop Cost $23'). Never forecast future costs.\nRules: be skeptical and concrete. Every claim must cite evidence \u2014 turn markers (t<N>) or Loop labels from the material below. Dollar figures may only restate numbers given to you; never project savings. Do NOT propose fixes or scripts \u2014 a concluder owns solutions. Reply in terse markdown bullets. If you find nothing, reply exactly: No findings.",
   "context": "--- SIBLINGS (JSON) ---\n[\n {\n  \"handle\": \"5e5e5e5e\",\n  \"title\": \"a quick one, nothing looped\",\n  \"objective\": null,\n  \"loops\": [],\n  \"session_cost\": 0.02\n },\n {\n  \"handle\": \"9f8e7d6c\",\n  \"title\": \"A sibling that ground the same way\",\n  \"objective\": \"Ship the na\\u00efve view\",\n  \"loops\": [\n   {\n    \"label\": \"Read\\u2192Edit nonexistent-standup-parity/tt\",\n    \"iterations\": 6,\n    \"cost\": 0.21\n   }\n  ],\n  \"session_cost\": 0.21\n }\n]",
   "timeout": 420,
   "cwd": null
  },
  "concluder": {
   "model": "claude-opus-5",
   "prompt": "You are the concluder of a fixed audit panel for `standup`, a CLI that analyses Claude Code sessions for automatable cost. Four Experts examined session 1a2b3c4d \"Teach the caf\u00e9 to read \u2014 \"fast\"\" in repo /nonexistent-standup-parity/tt. Their raw claims follow, plus the deterministic Loop table. You did NOT read the transcript \u2014 weigh the claims against each other, discard weak or contradicted ones, and conclude.\n\nWrite the final Audit as markdown with EXACTLY these sections:\n\n## Verdict\n2-4 sentences: how much of this session's cost is automatable work, and what kind.\n\n## Findings\nBullet list. Each: `~` prefix (every finding is a claim), the claim, the expert it came from, the evidence (t<N> / Loop label), and measured dollars where given. Keep only claims that survive scrutiny.\n\n## Recurrence\nMeasured facts only, from the Recurrence Expert. If no siblings match, say so in one line.\n\n## Handoff Prompt\nA single fenced ```text block: a paste-ready prompt for a FRESH Claude Code session in the target repo that builds the automation script(s). Self-contained: name the repo, cite the evidence (`standup session <handle>`, turns t<N>), describe exactly what the script must do, and require the session to verify the script against a real example. If nothing is worth scripting, write `(no handoff \u2014 nothing scriptable found)` instead of the fenced block.\n\nDollar figures are measured carve-outs of past cost \u2014 NEVER present them as projected savings.",
   "context": "--- DETERMINISTIC LOOP TABLE ---\n| loop | iterations | turns | loop cost |\n|---|---|---|---|\n| Read\u2192Edit nonexistent-standup-parity/tt | 6 | 12 | $0.21 |\n\n--- EXPERT CLAIMS ---\n### loop-expert\n- the Read\u2192Edit loop is scriptable (t2)\n\n### llm-as-cpu\nNo findings.\n\n### prompt-structure\n- the instruction belongs in CLAUDE.md\n\n### recurrence\n- recurred in 1 sibling, combined Loop Cost $0.10",
   "timeout": 600,
   "cwd": null
  }
 }
}"####;
