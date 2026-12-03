//! `standup session` — the Transcript, and the digest behind Briefs and
//! Audits. Port of `tests/test_transcript.py`, the Transcript halves owed by
//! `tests/test_artifacts.py`, and golden full renders.
//!
//! Both render the one prompt reading (ADR 0001 § the one log reader), so what
//! they may say about a line is fixed there.
//!
//! **Goldens.** `tests/transcript/<case>.txt` is Python's own output for the
//! same builder calls (the Rust builders are byte-parity twins of the Python
//! ones), written by `tests/transcript/gen_golden.py`; each `golden_*` test
//! below makes the calls its Python case makes, renders with the style, width
//! and Brief store pinned, and compares byte for byte. Regenerate with
//! `uv run python rust/tests/transcript/gen_golden.py . rust/tests/transcript`
//! from the repo root.

#[path = "support/codex_sessions.rs"]
mod codex_sessions;
#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/sessions.rs"]
mod sessions;

use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use serde_json::json;
use standup::artifacts::Store;
use standup::brief;
use standup::clock::Timestamp;
use standup::loops;
use standup::models::Brief;
use standup::termout::{self, Style};
use standup::transcript::{self, digest, render_transcript_in};

use codex_sessions::{CodexLog, CodexOpts};
use home::FakeHome;
use sessions::{fixture_session, CallOpts, SessionLog, SessionOpts, SubagentOpts, TurnOpts};

// ── harness ────────────────────────────────────────────────────────────────

fn briefs(home: &FakeHome) -> Store {
    brief::STORE.rooted_at(home.standup_root())
}

/// `render_transcript` with the process reads Python takes pinned.
fn render(home: &FakeHome, log: &Path, color: bool, width: usize, thinking: bool, tools: bool) -> String {
    render_transcript_in(log, thinking, false, tools, &Style::new(color), width, &briefs(home)).unwrap()
}

fn none() -> HashSet<String> {
    HashSet::new()
}

fn set_mtime(path: &Path, when: DateTime<Utc>) {
    File::options().write(true).open(path).unwrap().set_modified(SystemTime::from(when)).unwrap();
}

fn golden(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/transcript").join(format!("{name}.txt"));
    fs::read_to_string(path).unwrap()
}

/// Byte-for-byte, with a line diff on failure (the strings are long).
fn assert_golden(name: &str, got: &str) {
    let want = golden(name);
    if got != want {
        let (g, w): (Vec<&str>, Vec<&str>) = (got.split('\n').collect(), want.split('\n').collect());
        for i in 0..g.len().max(w.len()) {
            let (a, b) = (g.get(i), w.get(i));
            if a != b {
                panic!("{name}: first difference at line {}\n  rust:   {a:?}\n  python: {b:?}", i + 1);
            }
        }
        panic!("{name}: differs");
    }
}

/// `brief_mod.save(Brief(...))` with `generated` 2026-03-04T12:00Z, and the
/// log's mtime at it (fresh) or 30 minutes past it (stale).
fn with_brief(
    home: &FakeHome,
    log: &Path,
    stale: bool,
    objective: &str,
    status: Option<&str>,
    model: Option<&str>,
    body: &str,
) {
    let generated = Utc.with_ymd_and_hms(2026, 3, 4, 12, 0, 0).unwrap();
    let b = Brief {
        session_id: log.file_stem().unwrap().to_string_lossy().into_owned(),
        objective: objective.into(),
        status: status.map(str::to_owned),
        generated: Some(Timestamp::Aware(generated.fixed_offset())),
        model: model.map(str::to_owned),
        body: body.into(),
        stale: false,
        gen_usage: None,
    };
    brief::save_in(&briefs(home), &b).unwrap();
    set_mtime(log, generated + if stale { TimeDelta::minutes(30) } else { TimeDelta::zero() });
}

// ── the builder calls each golden case makes (gen_golden.py) ───────────────

const PROSE: &str = "Here is the plan — first we read the parser, then we fix the \
off-by-one in tokenise(); a well-known, long-standing bug.\n\
\n\
- step one:\tread `src/standup/claude_logs.py` carefully\n\
- step two: https://example.com/a/very/long/url/that/cannot/break/anywhere/at/all\n   \
indented   line   with   runs   of   spaces   \n\
Café naïve — ünïcode words wrap by code point, not by byte -- see?";

fn log_in(cwd: &str) -> SessionLog {
    SessionLog::new(SessionOpts::new().cwd(cwd))
}

fn grinding() -> SessionLog {
    let cwd = "/tmp/tt";
    let mut log = log_in(cwd).prompt("make the tests pass");
    for i in 0..5 {
        log = log.call_with("Read", CallOpts::new().input("file_path", json!(format!("{cwd}/alpha.py"))));
        log = log.edit_with(
            &format!("{cwd}/alpha.py"),
            sessions::EditOpts::new()
                .input("old_string", json!(format!("x = {i}")))
                .input("new_string", json!(format!("x = {}", i + 1))),
        );
    }
    log
}

fn prose_log() -> SessionLog {
    SessionLog::new(
        SessionOpts::new().cwd("/Users/arjun/Café x/repo").session_id("5e55a0b1-0000-4000-8000-000000000002"),
    )
    .prompt(PROSE)
    .meta("skill body, never shown")
    .thinking_with("weighing the tokeniser against the reader", PROSE, TurnOpts::new())
    .call_with(
        "Bash",
        CallOpts::new()
            .input("command", json!("uv run pytest -q tests/test_transcript.py"))
            .input("description", json!("run the suite")),
    )
    .tool_result("2 passed")
    .call_with(
        "Edit",
        CallOpts::new()
            .input("file_path", json!("/Users/arjun/Café x/repo/a.py"))
            .input("old_string", json!("x = 1\ny = 2"))
            .input("new_string", json!("x = 2\ny = 3"))
            .input("replace_all", json!(false))
            .input("edits", json!([{"a": 1}, {}]))
            .input("meta", json!({})),
    )
    .call("TodoWrite")
    .turn_with("Done — both fixed.", TurnOpts::new().mid_turn(true))
    .prompt("thanks\n\n\tand one more thing")
    .turn("Sure.")
}

/// `tests/test_transcript.py::_log`
fn interrupt_log() -> SessionLog {
    log_in("/tmp/tt")
        .prompt("fix the parser")
        .turn("starting on it")
        .call_with("Bash", CallOpts::new().input("command", json!("sleep 600")))
        .interrupt()
        .prompt("never mind, run the suite")
}

fn codex_log() -> CodexLog {
    CodexLog::new(CodexOpts::new().cwd("/tmp/tt"))
        .prompt("say hi then run ls")
        .reasoning()
        .turn("Hi.")
        .shell("ls -la")
        .result("total 0")
        .call_ns(Some("mcp__notion"), "search", vec![("query", json!("standup docs"))])
        .result("hit")
        .usage()
        .complete()
        .prompt("now explain it in a long paragraph please")
        .turn(PROSE)
}

fn looped(log: &Path) -> HashSet<String> {
    loops::significant(&loops::detect(log)).into_iter().flat_map(|l| l.tool_ids).collect()
}

// ── tests/test_transcript.py ───────────────────────────────────────────────

/// An interrupt is not a prompt — `[Request interrupted by user]` is text
/// nobody typed — but it is why the turn above it stops mid-sentence, so the
/// Transcript keeps it under a rule of its own. Rendering it as `you` would
/// put words in the reader's mouth; dropping it would lose the reason the
/// answer ends (ADR 0001 § the one log reader).
#[test]
fn the_transcript_marks_an_interrupt_instead_of_crediting_it_to_you() {
    let home = FakeHome::new();
    let log = interrupt_log().save(&home.projects_dir());
    let out = render(&home, &log, false, 100, false, false);

    assert!(out.contains("interrupted"));
    assert!(!out.contains("[Request interrupted by user]"));
    assert_eq!(out.matches("── you").count(), 2); // the two real prompts, not three
}

/// The Audit's prompt-structure Expert judges the human's side of a session,
/// where an abandoned turn is evidence — so the digest keeps the interrupt,
/// labelled as itself rather than as a question that was asked.
#[test]
fn the_digest_labels_an_interrupt_as_one() {
    let home = FakeHome::new();
    let log = interrupt_log().save(&home.projects_dir());
    let out = digest(&log, 10_000, 5_000, &none(), false);

    assert!(out.contains("INTERRUPTED BY USER"));
    assert!(!out.contains("USER: [Request interrupted"));
    assert!(out.contains("USER: fix the parser"));
    assert!(out.contains("USER: never mind, run the suite"));
}

// ── the Transcript halves of tests/test_artifacts.py ───────────────────────

/// `_log_written_at`: the fixture Session's log, its mtime at `when` — the one
/// clock staleness is measured against (ADR 0003 § the shared model).
fn log_written_at(home: &FakeHome, when: DateTime<Utc>) -> PathBuf {
    let log = fixture_session("/tmp/tt").save(&home.projects_dir());
    set_mtime(&log, when);
    log
}

fn save_brief(home: &FakeHome, sid: &str, objective: &str, status: Option<&str>, body: &str, generated: DateTime<Utc>) {
    let b = Brief {
        session_id: sid.into(),
        objective: objective.into(),
        status: status.map(str::to_owned),
        generated: Some(Timestamp::Aware(generated.fixed_offset())),
        model: Some("claude-haiku-4-5".into()),
        body: body.into(),
        stale: false,
        gen_usage: None,
    };
    brief::save_in(&briefs(home), &b).unwrap();
}

fn stem(log: &Path) -> String {
    log.file_stem().unwrap().to_string_lossy().into_owned()
}

/// `test_both_artifacts_render_as_marked_claims`, the Transcript half: neither
/// artifact is a derived fact, so the Brief wears the `~` idiom and says when
/// it is only a status (CONTEXT.md → Session Brief). The `audit` view half is
/// owed by the `cli` port.
#[test]
fn both_artifacts_render_as_marked_claims_transcript() {
    let home = FakeHome::new();
    let generated = Utc.with_ymd_and_hms(2026, 3, 4, 12, 0, 0).unwrap();
    let log = log_written_at(&home, generated);
    save_brief(&home, &stem(&log), "Teach the inbox to read", Some("in-progress"), "- read a fixture", generated);

    let text = render(&home, &log, false, 100, false, false);

    assert!(text.contains("── ~ brief · in-progress ")); // the claim's header
    assert!(text.contains("Teach the inbox to read"));
    assert!(text.contains("- read a fixture"));
    assert!(text.contains("2026-03-04")); // provenance line
    assert!(!text.contains("may be stale")); // nothing moved on
}

/// `test_every_surface_hedges_the_same_brief`, the Transcript half: the
/// fixture's in-file timestamps predate the Brief; only the log's mtime says
/// the Session moved on, and that is the clock the Transcript reads
/// (ADR 0003 § the shared model). The inbox half is in `tests/brief.rs`.
#[test]
fn every_surface_hedges_the_same_brief_transcript() {
    let home = FakeHome::new();
    let now = Utc.with_ymd_and_hms(2026, 3, 4, 12, 0, 0).unwrap();
    let log = log_written_at(&home, now);
    save_brief(&home, &stem(&log), "Teach the inbox to read", Some("in-progress"), "did some things",
               now - TimeDelta::minutes(30));

    let text = render(&home, &log, false, 100, false, false);

    assert!(text.contains("may be stale"));
}

/// `test_every_surface_hedges_a_stale_claim_in_the_same_words`, the Transcript
/// spelling: the whole view's width has room for the long hedge, never the
/// short one alone (ADR 0003 § the shared model).
#[test]
fn every_surface_hedges_a_stale_claim_in_the_same_words_transcript() {
    let home = FakeHome::new();
    let now = Utc.with_ymd_and_hms(2026, 3, 4, 12, 0, 0).unwrap();
    let log = log_written_at(&home, now);
    save_brief(&home, &stem(&log), "Teach the inbox to read", None, "body", now - TimeDelta::minutes(30));

    for color in [false, true] {
        let text = render(&home, &log, color, 100, false, false);
        assert!(text.contains(termout::CLAIM));
        assert!(text.contains(termout::STALE_LONG));
    }
}

// ── handles ────────────────────────────────────────────────────────────────

#[test]
fn a_handle_resolves_to_its_log_and_a_miss_names_the_commit_hash_trap() {
    let home = FakeHome::new();
    fixture_session("/tmp/tt").save(&home.projects_dir());
    let api = log_in("/tmp/api").save(&home.projects_dir()); // same id, another project dir

    // two paths but one id: not ambiguous, and Python answers the first listed
    let first = transcript::resolve_handle(home.projects_dir(), "1a2b").unwrap();
    assert_eq!(first, api);

    // Python: str(HandleError) for each handle
    let miss = transcript::resolve_handle(home.projects_dir(), "deadbee").unwrap_err();
    assert_eq!(
        miss.to_string(),
        "standup: no session matches 'deadbee'\n  a Session Handle is the cyan 8-char id on a \
         Session's title line;\n  a git commit hash (rendered @deadbee) addresses nothing here;\n  \
         to read one, name its repo: standup <repo> diff @deadbee"
    );
    let miss = transcript::resolve_handle(home.projects_dir(), "it's").unwrap_err();
    assert_eq!(miss.to_string(), "standup: no session matches \"it's\"");

    SessionLog::new(SessionOpts::new().session_id("1a2bffff-0000-4000-8000-000000000009"))
        .save(&home.projects_dir());
    let amb = transcript::resolve_handle(home.projects_dir(), "1a2b").unwrap_err();
    assert_eq!(
        amb.to_string(),
        "standup: '1a2b' is ambiguous:\n  1a2b3c4d  -tmp-api\n  1a2b3c4d  -tmp-tt\n  1a2bffff  -tmp-tt"
    );
}

#[test]
fn a_raw_transcript_is_the_log_itself() {
    let home = FakeHome::new();
    let log = prose_log().save(&home.projects_dir());
    let raw = render_transcript_in(&log, false, true, false, &Style::new(true), 80, &briefs(&home)).unwrap();
    assert_golden("prose_raw", &raw);
    assert_eq!(raw, fs::read_to_string(&log).unwrap());
}

#[test]
fn an_unreadable_log_is_an_error_for_the_transcript_and_empty_for_the_digest() {
    let home = FakeHome::new();
    let gone = home.projects_dir().join("-tmp-tt").join("1a2b3c4d-0000-4000-8000-00000000dead.jsonl");
    assert!(render_transcript_in(&gone, false, false, false, &Style::new(false), 80, &briefs(&home)).is_err());
    assert_eq!(digest(&gone, 100, 50, &none(), true), "");
}

// ── goldens: Python's output, byte for byte ────────────────────────────────

#[test]
fn golden_fixture_plain_80() {
    let home = FakeHome::new();
    let log = fixture_session("/tmp/tt").save(&home.projects_dir());
    assert_golden("fixture_plain_80", &render(&home, &log, false, 80, false, false));
}

#[test]
fn golden_fixture_color_120_tools() {
    let home = FakeHome::new();
    let log = fixture_session("/tmp/tt").save(&home.projects_dir());
    assert_golden("fixture_color_120_tools", &render(&home, &log, true, 120, false, true));
}

#[test]
fn golden_prose_plain_40_thinking_tools() {
    let home = FakeHome::new();
    let log = prose_log().save(&home.projects_dir());
    assert_golden("prose_plain_40_thinking_tools", &render(&home, &log, false, 40, true, true));
}

#[test]
fn golden_prose_color_80() {
    let home = FakeHome::new();
    let log = prose_log().save(&home.projects_dir());
    assert_golden("prose_color_80", &render(&home, &log, true, 80, false, false));
}

#[test]
fn golden_prose_plain_7() {
    let home = FakeHome::new();
    let log = prose_log().save(&home.projects_dir());
    assert_golden("prose_plain_7", &render(&home, &log, false, 7, true, false));
}

#[test]
fn golden_loops_color_80_tools() {
    let home = FakeHome::new();
    let log = grinding().save(&home.projects_dir());
    let out = render(&home, &log, true, 80, false, true);
    assert!(out.contains("⟳ Read"));
    assert_golden("loops_color_80_tools", &out);
}

#[test]
fn golden_interrupt_plain_80() {
    let home = FakeHome::new();
    let log = interrupt_log().save(&home.projects_dir());
    assert_golden("interrupt_plain_80", &render(&home, &log, false, 80, false, false));
}

#[test]
fn golden_codex_color_80_thinking_tools() {
    let home = FakeHome::new();
    let log = codex_log().save(&home.codex_dir());
    assert_golden("codex_color_80_thinking_tools", &render(&home, &log, true, 80, true, true));
}

#[test]
fn golden_codex_plain_40() {
    let home = FakeHome::new();
    let log = codex_log().save(&home.codex_dir());
    assert_golden("codex_plain_40", &render(&home, &log, false, 40, false, false));
}

#[test]
fn golden_empty() {
    let home = FakeHome::new();
    let log = log_in("/tmp/tt").save(&home.projects_dir());
    assert_golden("empty_color", &render(&home, &log, true, 80, false, false));
    assert_golden("empty_plain", &render(&home, &log, false, 80, false, false));
}

#[test]
fn golden_subagent_plain_80_tools() {
    let home = FakeHome::new();
    let parent = fixture_session("/tmp/tt");
    let agent = SessionLog::new(SessionOpts::new().session_id("abc123").cwd("/tmp/tt-wt").sidechain(true))
        .turn("delegated work")
        .edit("/tmp/tt-wt/a.py");
    parent.save(&home.projects_dir());
    let log = agent.save_subagent_with(
        &home.projects_dir(),
        &parent,
        SubagentOpts::new().description("Fix the fixture").agent_type("Explore"),
    );
    assert_golden("subagent_plain_80_tools", &render(&home, &log, false, 80, false, true));
}

#[test]
fn golden_brief_fresh_plain_80() {
    let home = FakeHome::new();
    let log = fixture_session("/tmp/tt").save(&home.projects_dir());
    let body = format!("- read a fixture\n- then the second one\n\n{PROSE}");
    with_brief(
        &home,
        &log,
        false,
        "Teach the inbox to read a fixture end to end, without wrapping the objective into a wall",
        Some("in-progress"),
        Some("claude-haiku-4-5"),
        &body,
    );
    assert_golden("brief_fresh_plain_80", &render(&home, &log, false, 80, false, false));
}

#[test]
fn golden_brief_stale_color_100() {
    let home = FakeHome::new();
    let log = fixture_session("/tmp/tt").save(&home.projects_dir());
    with_brief(&home, &log, true, "Teach the inbox to read", None, None, "");
    assert_golden("brief_stale_color_100", &render(&home, &log, true, 100, false, false));
}

#[test]
fn golden_brief_stale_blocked_plain_40() {
    let home = FakeHome::new();
    let log = codex_log().save(&home.codex_dir());
    with_brief(&home, &log, true, "Say hi", Some("blocked"), Some("claude-haiku-4-5"), "short");
    assert_golden("brief_stale_blocked_plain_40", &render(&home, &log, false, 40, false, false));
}

#[test]
fn golden_digest_loops_numbered() {
    let home = FakeHome::new();
    let log = grinding().save(&home.projects_dir());
    assert_golden("digest_loops_numbered", &digest(&log, 10_000, 5_000, &looped(&log), true));
}

#[test]
fn golden_digest_prose() {
    let home = FakeHome::new();
    let log = prose_log().save(&home.projects_dir());
    assert_golden("digest_prose", &digest(&log, 10_000, 5_000, &none(), false));
}

#[test]
fn golden_digest_codex_numbered() {
    let home = FakeHome::new();
    let log = codex_log().save(&home.codex_dir());
    assert_golden("digest_codex_numbered", &digest(&log, 10_000, 5_000, &none(), true));
}

#[test]
fn golden_digest_elided() {
    let home = FakeHome::new();
    let log = prose_log().save(&home.projects_dir());
    let out = digest(&log, 300, 120, &none(), true);
    assert!(out.contains(transcript::ELIDED));
    assert_golden("digest_elided", &out);
}

#[test]
fn golden_digest_interrupt() {
    let home = FakeHome::new();
    let log = interrupt_log().save(&home.projects_dir());
    assert_golden("digest_interrupt", &digest(&log, 10_000, 5_000, &none(), true));
}
