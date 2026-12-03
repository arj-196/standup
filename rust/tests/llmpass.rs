//! The LLM-pass seam: what a pass promises, and how it fails
//! (ADR 0003 § the LLM-pass seam). Port of `tests/test_llm_passes.py`.
//!
//! Standup makes paid passes in three places — a Session Brief, the Audit's
//! Expert Panel, and `standup install`'s doctor probe — and all three reach a
//! model only through `llmpass`. What is pinned here is the seam's own
//! contract, which is why the generators can be tested against canned text:
//!
//! * a pass answers with text plus the `usage` an Overhead figure is priced from;
//! * an **empty result is a failure**, never a stored artifact;
//! * a pass that **outruns its timeout is a failure**, named by its label;
//! * no transport failure escapes wearing the transport's own error type.
//!
//! No test here spawns `claude` or touches the network: every pass goes
//! through `FakeLLM`, or through the unported Agent SDK transport, which fails
//! without spawning anything.

#[path = "support/llm.rs"]
mod llm;

use std::sync::Mutex;

use llm::{default_usage, FakeLLM, BRIEF_REPLY};
use serde_json::Value;
use standup::llmpass::{self, Pass, PassError, TransportError};

fn pass_(label: &str, model: &str) -> Pass {
    Pass::new(label, model, "summarise this")
}

fn brief_pass() -> Pass {
    pass_("brief", "claude-haiku-4-5")
}

/// Prompt and model in, text plus priceable usage out. The Result's Overhead
/// row is exactly what a Brief's `gen_usage` and an Audit's `overhead` carry,
/// so an Overhead figure is the Rate Card applied to what the seam returned
/// (ADR 0003 § the LLM-pass seam).
#[test]
fn a_pass_answers_with_text_and_the_usage_its_overhead_is_priced_from() {
    let fake = FakeLLM::new().reply("OBJECTIVE: something");

    let res = llmpass::run(&brief_pass(), Some(&fake)).unwrap();

    assert_eq!(res.text, "OBJECTIVE: something");
    assert!(res.label == "brief" && res.model == "claude-haiku-4-5");
    let row = res.overhead_row();
    assert!(row["label"] == "brief" && row["model"] == "claude-haiku-4-5");
    // Python also asserts `rates.turn_cost(row["model"], row["usage"]) > 0`;
    // `rates` is ported in its own Wave A box, so this pins the usage the Rate
    // Card prices instead: the fake's priced usage, carried through unchanged.
    assert_eq!(row["usage"], Value::Object(default_usage()));
    let keys: Vec<&str> = row.keys().map(String::as_str).collect();
    assert_eq!(keys, ["label", "model", "usage"]);
}

/// The transport is handed a `Pass`, not a pile of arguments: instruction,
/// model, bulk evidence, cwd and the pass's own timeout travel together, so a
/// generator names none of them twice.
#[test]
fn the_seam_hands_the_transport_the_whole_pass() {
    let fake = FakeLLM::new();

    let p = Pass {
        context: "--- DIGEST ---\nUSER: go".into(),
        cwd: Some("/tmp/tt".into()),
        timeout: 42.0,
        ..brief_pass()
    };
    llmpass::run(&p, Some(&fake)).unwrap();

    let passes = fake.passes();
    let [p] = passes.as_slice() else { panic!("expected one pass, saw {}", passes.len()) };
    assert!(p.context.starts_with("--- DIGEST ---"));
    assert_eq!((p.cwd.as_deref(), p.timeout), (Some("/tmp/tt"), 42.0));
}

/// A pass that returned nothing has produced no claim. The rule lives in the
/// seam because it is a statement about a pass, not about a Brief or an Audit —
/// and because nothing partial may ever be stored (ADR 0003 § the LLM-pass
/// seam). Parametrised in Python over `""` and `"   \n  "`.
#[test]
fn an_empty_result_is_a_failure() {
    for reply in ["", "   \n  "] {
        let fake = FakeLLM::new().reply(reply);

        let err = llmpass::run(&pass_("loop-expert", "claude-haiku-4-5"), Some(&fake)).unwrap_err();

        assert!(err.0.contains("empty result"), "{reply:?}: {err}");
    }
}

/// Both transports can time out, and each spells it in its own dialect (an
/// awaited coroutine, a killed subprocess). The seam collapses them into one
/// `PassError` that names the pass and the bound it broke, so a caller never
/// matches on a transport's error type. Parametrised in Python over
/// `TimeoutError("no answer")` and `subprocess.TimeoutExpired(…, timeout=120)`.
#[test]
fn a_timed_out_pass_is_a_failure_naming_the_pass() {
    for boom in [
        TransportError::Timeout("no answer".into()),
        TransportError::Timeout("Command '['claude', '-p']' timed out after 120 seconds".into()),
    ] {
        let fake = FakeLLM::new().raises("recurrence", boom);
        let p = Pass { timeout: 120.0, ..pass_("recurrence", "claude-haiku-4-5") };

        let err = llmpass::run(&p, Some(&fake)).unwrap_err();

        assert!(err.0.contains("recurrence: timed out after 120s"), "{err}");
    }
}

/// The seam is the one place that knows a transport's failure must arrive as
/// a failed *pass*: a missing binary, a broken pipe, an SDK error and a
/// malformed reply are all one thing to a generator that must not break the
/// session it summarises.
#[test]
fn no_transport_failure_escapes_as_itself() {
    let fake = FakeLLM::new().raises("brief", TransportError::Other("sdk exploded".into()));

    let err: PassError = llmpass::run(&brief_pass(), Some(&fake)).unwrap_err();

    assert!(err.0.contains("sdk exploded"), "{err}");
}

/// The Expert Panel's shape is Standup's code, so the fan-out preserves the
/// order the caller declared — the concluder's sections and the Overhead
/// itemisation are read off it — while `progress` fires per pass so a run can
/// print what it just paid for (ADR 0003 § the Audit).
#[test]
fn a_fan_out_keeps_the_callers_order_and_reports_each_pass_as_it_lands() {
    let fake = FakeLLM::new().replies(&[("a", "claim a"), ("b", "claim b"), ("c", "claim c")]);
    let mut seen: Vec<String> = Vec::new();
    let passes: Vec<Pass> = ["a", "b", "c"].iter().map(|l| pass_(l, "claude-sonnet-5")).collect();

    let out = llmpass::run_all(passes, Some(&fake), |r| seen.push(r.label.clone())).unwrap();

    let labels: Vec<&str> = out.iter().map(|r| r.label.as_str()).collect();
    assert_eq!(labels, ["a", "b", "c"]);
    let texts: Vec<&str> = out.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(texts, ["claim a", "claim b", "claim c"]);
    seen.sort();
    assert_eq!(seen, ["a", "b", "c"]);
}

/// A panel with a missing Expert is not a cheaper panel: it is a different
/// one. The fan-out surfaces the first failure rather than returning a partial
/// roster its caller would have to notice.
#[test]
fn one_failed_pass_fails_the_whole_fan_out() {
    let fake = FakeLLM::new().replies(&[("b", "")]);
    let passes: Vec<Pass> = ["a", "b", "c"].iter().map(|l| pass_(l, "claude-sonnet-5")).collect();

    let err = llmpass::run_all(passes, Some(&fake), |_| {}).unwrap_err();

    assert!(err.0.contains("b: empty result"), "{err}");
}

#[test]
fn a_fan_out_of_nothing_is_not_a_pass() {
    let out = llmpass::run_all(Vec::new(), Some(&FakeLLM::new()), |_| {}).unwrap();
    assert!(out.is_empty());
}

// ── beyond the Python file: edge cases checked against Python ─────────────

/// `f"{p.timeout:.0f}"` rounds half to even, and a fractional bound rounds.
#[test]
fn a_timeout_names_its_bound_the_way_python_formats_it() {
    for (timeout, want) in [(2.5, "x: timed out after 2s"), (0.5, "x: timed out after 0s"), (42.0, "x: timed out after 42s")] {
        let fake = FakeLLM::new().raises("x", TransportError::Timeout(String::new()));
        let err = llmpass::run(&Pass { timeout, ..pass_("x", "m") }, Some(&fake)).unwrap_err();
        assert_eq!(err.0, want);
    }
}

/// `str.strip()` counts U+001C..U+001F as whitespace; Rust's `trim` does not.
#[test]
fn a_reply_of_python_whitespace_is_empty() {
    let fake = FakeLLM::new().reply("\u{1c}\u{1d}\u{1e}\u{1f}\u{3000}");
    let err = llmpass::run(&pass_("brief", "claude-haiku-4-5"), Some(&fake)).unwrap_err();
    assert_eq!(err.0, "brief: empty result from claude-haiku-4-5");
}

/// A `PassError` the transport wrote itself passes through without a second label.
#[test]
fn a_pass_error_from_the_transport_passes_through_untouched() {
    let fake = FakeLLM::new().raises(
        "doctor",
        TransportError::Pass(PassError::new("doctor: claude -p exited 1")),
    );
    let err = llmpass::run(&pass_("doctor", "m"), Some(&fake)).unwrap_err();
    assert_eq!(err.0, "doctor: claude -p exited 1");
}

/// `progress` fires once per landed pass, on the caller's thread, and not at
/// all after the first failure has landed.
#[test]
fn progress_stops_at_the_first_failure() {
    // a single pass that fails: progress never fires
    let fake = FakeLLM::new().reply("");
    let mut fired = 0;
    let err = llmpass::run_all(vec![pass_("only", "m")], Some(&fake), |_| fired += 1).unwrap_err();
    assert_eq!((fired, err.0.as_str()), (0, "only: empty result from m"));
}

/// Every pass of a failed fan-out still ran: the failing call waits for its
/// siblings (ADR 0003 § the LLM-pass seam, accepted cost).
#[test]
fn a_failed_fan_out_still_runs_every_pass() {
    let fake = FakeLLM::new().raises("a", TransportError::Other("boom".into()));
    let passes: Vec<Pass> = ["a", "b", "c"].iter().map(|l| pass_(l, "m")).collect();

    let err = llmpass::run_all(passes, Some(&fake), |_| {}).unwrap_err();

    assert_eq!(err.0, "a: boom");
    let mut labels = fake.labels();
    labels.sort();
    assert_eq!(labels, ["a", "b", "c"]);
}

/// A plain closure is a transport, as any callable is in Python.
#[test]
fn a_closure_is_a_transport() {
    let calls = Mutex::new(0);
    let t = |p: &Pass| -> Result<llmpass::Result, TransportError> {
        *calls.lock().unwrap() += 1;
        Ok(llmpass::Result { label: p.label.clone(), model: p.model.clone(), text: "ok".into(), usage: None })
    };
    let res = llmpass::run(&brief_pass(), Some(&t)).unwrap();
    assert_eq!((res.text.as_str(), res.usage.is_none()), ("ok", true));
    assert_eq!(res.overhead_row()["usage"], Value::Null);
    assert_eq!(*calls.lock().unwrap(), 1);
}

/// A fan-out with no injected transport goes to the Agent SDK, which is not
/// ported yet (plan § 8 D1): it fails as a pass, named by its label, and
/// spawns nothing.
#[test]
fn the_unported_agent_sdk_fails_as_a_pass() {
    let err = llmpass::run_all(vec![pass_("loop-expert", "m")], None, |_| {}).unwrap_err();
    assert_eq!(
        err.0,
        "loop-expert: the Agent SDK transport is not yet ported \
         (ADR 0003 § the LLM-pass seam; plan § 8 D1)"
    );
}

/// The SDK prompt is instruction, blank line, evidence — or the instruction alone.
#[test]
fn the_agent_sdk_prompt_joins_instruction_and_evidence() {
    assert_eq!(llmpass::agent_sdk_prompt(&brief_pass()), "summarise this");
    let p = Pass { context: "EVIDENCE".into(), ..brief_pass() };
    assert_eq!(llmpass::agent_sdk_prompt(&p), "summarise this\n\nEVIDENCE");
}

#[test]
fn a_pass_defaults_like_the_python_dataclass() {
    let p = Pass::new("l", "m", "p");
    assert_eq!((p.context.as_str(), p.cwd.clone(), p.timeout), ("", None, 120.0));
    assert_eq!(llmpass::DEFAULT_TIMEOUT, 120.0);
}

/// The fake reads back what it was asked, as `tests/support/llm.py` does.
#[test]
fn the_fake_reads_back_what_each_pass_was_shown() {
    let fake = FakeLLM::new().reply(BRIEF_REPLY);
    let p = Pass { context: "DIGEST".into(), ..brief_pass() };

    let res = llmpass::run(&p, Some(&fake)).unwrap();

    assert!(res.text.starts_with("OBJECTIVE: Teach the inbox to read Session Briefs\nSTATUS: in-progress\n"));
    assert_eq!(fake.labels(), ["brief"]);
    assert_eq!(fake.text_for("brief"), "summarise this\nDIGEST");
    let missing = std::panic::catch_unwind(|| fake.pass_for("nope")).unwrap_err();
    let msg = missing.downcast_ref::<String>().unwrap();
    assert_eq!(msg, "no pass labelled 'nope'; saw ['brief']");
}
