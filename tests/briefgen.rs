//! Generating the Session Brief, with the model faked out
//! (ADR 0003 § the LLM-pass seam). Port of the Brief cases of
//! `tests/test_generation.py`.
//!
//! The seam makes the generator testable: a Session Brief's gating, locking,
//! digesting, output parsing and storing run here against canned text, with no
//! `claude` binary and no network. The durable root is the fake home's, passed
//! in (`generate_in`), never `$HOME`.
//!
//! Not here: the five Audit cases of that file (owed by `auditgen`:
//! `test_the_panel_fans_out_to_four_experts_and_one_concluder`,
//! `test_each_expert_sees_only_the_evidence_it_needs`,
//! `test_the_concluder_weighs_claims_and_never_reads_the_transcript`,
//! `test_an_audit_stores_the_concluders_markdown_and_itemised_overhead`,
//! `test_a_failed_pass_stores_no_audit`), and the two doctor cases, which are
//! in `tests/install.rs`.

#[path = "support/home.rs"]
mod home;
#[path = "support/llm.rs"]
mod llm;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/sessions.rs"]
mod sessions;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::json;
use standup::artifacts::Store;
use standup::brief;
use standup::briefgen::{self, generate_in, hook_job, parse_output, HookJob};
use standup::llmpass::{PassError, TransportError};

use home::FakeHome;
use llm::{FakeLLM, BRIEF_REPLY};
use sessions::{CallOpts, EditOpts, SessionLog, SessionOpts};

// ── a Session worth summarising ────────────────────────────────────────────

/// A small Session with prose, an Edit and a plain Call — the shape both
/// digests have to survive, tool calls included.
fn session(cwd: &str) -> SessionLog {
    SessionLog::new(SessionOpts::new().cwd(cwd))
        .ai_title("Teach the inbox to read")
        .prompt("render the brief under the title")
        .turn("Reading the store first.")
        .call_with("Read", CallOpts::new().input("file_path", json!(format!("{cwd}/brief.py"))))
        .edit_with(
            &format!("{cwd}/render.py"),
            EditOpts::new().input("old_string", json!("a")).input("new_string", json!("b")),
        )
        .turn("Done.")
}

fn store(home: &FakeHome) -> Store {
    brief::STORE.rooted_at(home.standup_root())
}

fn stem(log: &Path) -> String {
    log.file_stem().unwrap().to_string_lossy().into_owned()
}

fn generate(home: &FakeHome, log: &Path, fake: &FakeLLM) -> Option<PathBuf> {
    generate_in(&store(home), &stem(log), log, None, Some(fake)).unwrap()
}

/// The prompt is Python's byte for byte: (UTF-8 length, byte sum, newlines)
/// as Python reports them for `briefgen.PROMPT`.
#[test]
fn the_prompt_is_pythons_bytes() {
    let b = briefgen::PROMPT.as_bytes();
    let sum: u64 = b.iter().map(|&x| x as u64).sum();
    assert_eq!((b.len(), sum, b.iter().filter(|&&x| x == b'\n').count()), (590, 53067, 8));
}

// ── the reply format ───────────────────────────────────────────────────────

fn parsed(objective: &str, status: Option<&str>, body: &str) -> (String, Option<String>, String) {
    (objective.into(), status.map(str::to_string), body.into())
}

/// The Brief's reply format (`OBJECTIVE` / `STATUS` / `SUMMARY`) is the one
/// thing a Brief pass is contracted on, and the parse is what turns a model's
/// text into the frontmatter contract (ADR 0003 § the Session Brief).
#[test]
fn the_brief_output_format_is_parsed_leniently() {
    let cases = [
        (
            BRIEF_REPLY,
            parsed(
                "Teach the inbox to read Session Briefs",
                Some("in-progress"),
                "- read the store\n- rendered the objective",
            ),
        ),
        // the format is a contract with a model, so it is read leniently:
        // casing and surrounding prose are not the claim
        (
            "objective: Ship the cost view\nstatus: DONE\nsummary:\n- shipped",
            parsed("Ship the cost view", Some("done"), "- shipped"),
        ),
        // a status outside the four is no status at all, never a made-up one
        (
            "OBJECTIVE: Ship it\nSTATUS: nearly\nSUMMARY:\n- some of it",
            parsed("Ship it", None, "- some of it"),
        ),
        // objective-only is legitimate: the body is what `standup session` shows
        ("OBJECTIVE: Ship it", parsed("Ship it", None, "")),
        // no objective is nothing worth showing
        ("I could not read the session.", parsed("", None, "")),
    ];
    for (reply, expected) in cases {
        assert_eq!(parse_output(reply), expected, "{reply:?}");
    }
}

/// Extra edges, each checked against Python's `parse_output`: indentation and
/// `\r\n`, a colon inside the objective, a later OBJECTIVE winning, a STATUS
/// line ending the summary, Python-only whitespace (U+001F) and line breaks
/// (U+2028), blank lines inside the summary dropped, indentation kept.
#[test]
fn parse_output_edges_match_python() {
    assert_eq!(
        parse_output("  Objective:  a: b \r\nSTATUS:  Blocked \r\n"),
        parsed("a: b", Some("blocked"), "")
    );
    assert_eq!(
        parse_output("OBJECTIVE: one\nOBJECTIVE: two\nSUMMARY:\n- x\nSTATUS: done\n- y"),
        parsed("two", Some("done"), "- x")
    );
    assert_eq!(
        parse_output("OBJECTIVE: x\u{1f}\u{2028}SUMMARY:\n\n  - a\n\n  - b  \n"),
        parsed("x", None, "- a\n  - b")
    );
    assert_eq!(parse_output(""), parsed("", None, ""));
}

// ── the write ──────────────────────────────────────────────────────────────

/// The whole generation path with the model faked: digest → pass → parse →
/// store. The Brief that lands is the one a render path reads, and its
/// recorded `usage` is what prices Brief Overhead (ADR 0003 § the Session
/// Brief).
#[test]
fn generating_a_brief_stores_the_objective_and_its_overhead() {
    let home = FakeHome::new();
    let log = session("/tmp/tt").save(&home.projects_dir());
    let fake = FakeLLM::new().reply(BRIEF_REPLY);

    let path = generate(&home, &log, &fake);

    let path = path.expect("a path");
    assert!(path.exists());
    assert_eq!(path, store(&home).path_for(&stem(&log)));
    let b = brief::load_one_in(&store(&home), &stem(&log)).expect("a brief");
    assert_eq!(b.objective, "Teach the inbox to read Session Briefs");
    assert_eq!(b.status.as_deref(), Some("in-progress"));
    assert!(b.body.contains("read the store"));
    assert_eq!(b.model.as_deref(), Some(briefgen::MODEL));
    assert!(brief::overhead_cost(&b) > 0.0);
    assert!(b.generated.is_some());
    // the lock is gone on the success path too
    assert!(!store(&home).lock_for(&stem(&log)).exists());
}

/// What the pass is shown is the Session, not the log: your prompts, Claude's
/// prose, and each tool call as a one-liner. A digest that fell over on a
/// session containing a tool call would leave every real session Brief-less.
#[test]
fn the_digest_carries_the_session_including_its_tool_calls() {
    let home = FakeHome::new();
    let log = session("/tmp/tt").save(&home.projects_dir());
    let fake = FakeLLM::new().reply(BRIEF_REPLY);

    generate(&home, &log, &fake);

    let passes = fake.passes();
    assert_eq!(passes.len(), 1);
    let p = &passes[0];
    assert!(p.label == "brief" && p.model == briefgen::MODEL);
    assert!(p.context.contains("USER: render the brief under the title"));
    assert!(p.context.contains("CLAUDE: Reading the store first."));
    assert!(p.context.contains("Read") && p.context.contains("Edit"));
    // the instruction is the prompt; the evidence is context, never argv-bound
    assert!(p.prompt.contains("OBJECTIVE:") && !p.context.contains(&p.prompt));
    assert_eq!(p.prompt, briefgen::PROMPT);
    assert_eq!(p.timeout, 120.0);
    assert_eq!(p.cwd, None);
}

/// The cwd the hook reported reaches the pass.
#[test]
fn the_hooks_cwd_reaches_the_pass() {
    let home = FakeHome::new();
    let log = session("/tmp/tt").save(&home.projects_dir());
    let fake = FakeLLM::new().reply(BRIEF_REPLY);

    generate_in(&store(&home), &stem(&log), &log, Some("/tmp/tt"), Some(&fake)).unwrap();

    assert_eq!(fake.pass_for("brief").cwd.as_deref(), Some("/tmp/tt"));
}

/// A long Session is cut in the middle — the head sets the objective, the
/// tail says where it landed — and the cut is marked rather than silent.
#[test]
fn an_over_budget_digest_keeps_head_and_tail_and_marks_the_elision() {
    let home = FakeHome::new();
    let mut log = session("/tmp/tt");
    for i in 0..400 {
        log = log.turn(&format!("step {i} {}", "x".repeat(200)));
    }
    let saved = log.prompt("and finally, ship it").save(&home.projects_dir());
    let fake = FakeLLM::new().reply(BRIEF_REPLY);

    generate(&home, &saved, &fake);

    let passes = fake.passes();
    assert_eq!(passes.len(), 1);
    let p = &passes[0];
    assert!(p.context.chars().count() as i64 <= briefgen::MAX_DIGEST + 40);
    assert!(p.context.contains("USER: render the brief under the title"));
    assert!(p.context.contains("USER: and finally, ship it"));
    assert!(p.context.contains("elided"));
}

/// A summariser problem must never break a session, and must never leave a
/// lock behind that stops the next one (ADR 0003 § the Artifact store).
#[test]
fn a_failed_pass_stores_no_brief_and_leaves_no_lock() {
    let home = FakeHome::new();
    let log = session("/tmp/tt").save(&home.projects_dir());
    let fake =
        FakeLLM::new().raises("brief", TransportError::Pass(PassError::new("brief: empty result")));

    assert_eq!(generate(&home, &log, &fake), None);
    assert!(brief::load_one_in(&store(&home), &stem(&log)).is_none());
    assert!(!store(&home).lock_for(&stem(&log)).exists());
}

/// A Brief with no objective is not worth showing, so it is not written: the
/// Session renders title-only, exactly as before Briefs existed.
#[test]
fn an_objectiveless_reply_stores_no_brief() {
    let home = FakeHome::new();
    let log = session("/tmp/tt").save(&home.projects_dir());

    assert_eq!(generate(&home, &log, &FakeLLM::new().reply("no idea, sorry")), None);
    assert!(brief::load_one_in(&store(&home), &stem(&log)).is_none());
    assert!(!store(&home).lock_for(&stem(&log)).exists());
}

/// An unreadable log digests to nothing: no pass is paid for, no lock left.
#[test]
fn an_unreadable_log_pays_for_nothing() {
    let home = FakeHome::new();
    let missing = home.projects_dir().join("-tmp-tt/1b2c3d4e-0000-0000-0000-00000000dead.jsonl");
    let fake = FakeLLM::new().reply(BRIEF_REPLY);

    assert_eq!(generate(&home, &missing, &fake), None);
    assert!(fake.passes().is_empty());
    assert!(!store(&home).lock_for(&stem(&missing)).exists());
}

/// The lockfile is the debounce's other half: while one generation holds it,
/// a second declines rather than paying for the same Brief twice
/// (ADR 0003 § the Artifact store).
#[test]
fn a_generation_in_flight_declines_the_second_one() {
    let home = FakeHome::new();
    let log = session("/tmp/tt").save(&home.projects_dir());
    let lock = store(&home).lock_for(&stem(&log));
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    File::create(&lock).unwrap();
    let fake = FakeLLM::new().reply(BRIEF_REPLY);

    assert_eq!(generate(&home, &log, &fake), None);
    assert!(fake.passes().is_empty());
    assert!(lock.exists()); // the holder's lock is not stolen or removed
}

/// A lock older than two generation timeouts belongs to a generation that
/// died: it is stolen, the Brief is written, and the lock is cleaned up.
/// Exactly at the age it is already stale (`>=`), as in Python.
#[test]
fn a_stale_lock_is_stolen_and_released() {
    let home = FakeHome::new();
    let log = session("/tmp/tt").save(&home.projects_dir());
    let lock = store(&home).lock_for(&stem(&log));
    File::create(&lock)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(241))
        .unwrap();
    let fake = FakeLLM::new().reply(BRIEF_REPLY);

    assert!(generate(&home, &log, &fake).is_some());
    assert_eq!(fake.passes().len(), 1);
    assert!(!lock.exists());
}

/// A lock just younger than the steal age still declines.
#[test]
fn a_young_lock_is_not_stolen() {
    let home = FakeHome::new();
    let log = session("/tmp/tt").save(&home.projects_dir());
    let lock = store(&home).lock_for(&stem(&log));
    File::create(&lock)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(200))
        .unwrap();
    let fake = FakeLLM::new().reply(BRIEF_REPLY);

    assert_eq!(generate(&home, &log, &fake), None);
    assert!(lock.exists());
}

// ── the hook's gates (everything `run_from_hook_stdin` decides pre-fork) ────

fn payload(session_id: &str, log: &Path) -> Vec<u8> {
    json!({"session_id": session_id, "transcript_path": log.to_string_lossy(), "cwd": "/tmp/tt"})
        .to_string()
        .into_bytes()
}

/// A footprint session with no fresh Brief is a job; the cwd rides along.
#[test]
fn the_hook_accepts_a_footprint_session() {
    let home = FakeHome::new();
    let log = session("/tmp/tt").save(&home.projects_dir());

    let job = hook_job(&payload(&stem(&log), &log), &store(&home)).unwrap();

    assert_eq!(
        job,
        Some(HookJob { session_id: stem(&log), log_path: log.clone(), cwd: Some("/tmp/tt".into()) })
    );
}

/// No Edit/Write, no Brief: a throwaway chat is never paid for.
#[test]
fn the_hook_skips_a_session_without_a_footprint() {
    let home = FakeHome::new();
    let log = SessionLog::new(SessionOpts::new().cwd("/tmp/tt"))
        .prompt("what is 2+2")
        .turn("4")
        .call_with("Read", CallOpts::new().input("file_path", json!("/tmp/tt/x")))
        .save(&home.projects_dir());

    assert_eq!(hook_job(&payload(&stem(&log), &log), &store(&home)).unwrap(), None);
}

/// A Brief written within the tolerance is current enough: debounced.
#[test]
fn the_hook_debounces_on_a_fresh_brief() {
    let home = FakeHome::new();
    let log = session("/tmp/tt").save(&home.projects_dir());
    generate(&home, &log, &FakeLLM::new().reply(BRIEF_REPLY)).unwrap();

    assert_eq!(hook_job(&payload(&stem(&log), &log), &store(&home)).unwrap(), None);
}

/// Malformed, empty or partial hook input is `return 0`; a non-object
/// payload is what Python dies on (`data.get` on a list).
#[test]
fn the_hook_reads_its_input_as_python_does() {
    let home = FakeHome::new();
    let st = store(&home);
    assert_eq!(hook_job(b"", &st), Ok(None));
    assert_eq!(hook_job(b"{not json", &st), Ok(None));
    assert_eq!(hook_job(b"\xff\xfe", &st), Ok(None));
    assert_eq!(hook_job(br#"{"session_id": "x"}"#, &st), Ok(None));
    assert_eq!(hook_job(br#"{"session_id": "", "transcript_path": "/x"}"#, &st), Ok(None));
    assert_eq!(hook_job(br#"{"session_id": "x", "transcript_path": "/nope.jsonl"}"#, &st), Ok(None));
    assert_eq!(
        hook_job(b"[1]", &st),
        Err("AttributeError: 'list' object has no attribute 'get'".into())
    );
    assert_eq!(
        hook_job(b"null", &st),
        Err("AttributeError: 'NoneType' object has no attribute 'get'".into())
    );
}
