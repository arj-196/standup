//! Port of the rate-card cases of `tests/test_cost.py`, plus the arithmetic
//! edge cases checked against Python (`uv run python`): every expected float
//! below is Python's own `repr`, compared bit-for-bit.
//!
//! Ported from `test_cost.py`:
//! - `test_a_turns_cache_write_is_read_the_same_way_priced_and_displayed`
//!   (its `rates.turn_tokens(disagreeing)["cache_write"] == 3_000` half; the
//!   `cost.scan_session_costs` half needs `cost` + `logs` and is left for the
//!   `cost` port).
//!
//! Left for the `cost`/`claude_logs`/`codex_logs` ports (they only *use* the
//! card to build their expected value from log fixtures): the
//! `sum(rates.turn_cost(m, u) ...)` assertions in `test_cost.py` (two:
//! subagent fold, unpriced subagent turn), `test_claude_logs.py`,
//! `test_codex_logs.py`, `test_harness.py`, `test_loops.py`, and
//! `test_llm_passes.py` (`turn_cost(row["model"], row["usage"]) > 0`).

use serde_json::{json, Map, Value};
use standup::rates::*;

fn usage(v: Value) -> Map<String, Value> {
    v.as_object().expect("usage fixture is an object").clone()
}

#[test]
fn a_turns_cache_write_is_read_the_same_way_priced_and_displayed() {
    // both spellings of the cache write, and they disagree: the sub-object wins
    let disagreeing = usage(json!({
        "input_tokens": 10, "output_tokens": 20,
        "cache_read_input_tokens": 0,
        "cache_creation_input_tokens": 9_000,
        "cache_creation": {"ephemeral_5m_input_tokens": 1_000,
                           "ephemeral_1h_input_tokens": 2_000},
    }));
    assert_eq!(turn_tokens(&disagreeing).cache_write, 3_000);
    assert_eq!(turn_tokens(&disagreeing).get("cache_write"), Some(3_000));
    assert_eq!(cache_write_split(&disagreeing), (1_000, 2_000));
}

#[test]
fn an_older_log_with_only_the_flat_cache_write_reads_it_as_5m() {
    let old = usage(json!({"cache_creation_input_tokens": 4_000}));
    assert_eq!(cache_write_split(&old), (4_000, 0));
    // a null / absent sub-object is `or {}`
    let nulled = usage(json!({"cache_creation": null, "cache_creation_input_tokens": 4}));
    assert_eq!(cache_write_split(&nulled), (4, 0));
    assert_eq!(cache_write_split(&usage(json!({}))), (0, 0));
}

#[test]
fn turn_tokens_has_the_four_buckets_in_display_order() {
    let u = usage(json!({"input_tokens": 1_234, "output_tokens": 567,
        "cache_read_input_tokens": 89_012,
        "cache_creation": {"ephemeral_5m_input_tokens": 3_456,
                           "ephemeral_1h_input_tokens": 789}}));
    let t = turn_tokens(&u);
    assert_eq!(BUCKETS, ["input", "output", "cache_write", "cache_read"]);
    assert_eq!(t.as_array(), [1_234, 567, 4_245, 89_012]);
    for (b, n) in BUCKETS.iter().zip(t.as_array()) {
        assert_eq!(t.get(b), Some(n));
    }
    assert_eq!(t.get("nope"), None);
}

#[test]
fn unknown_and_absent_models_are_unpriced_never_zero() {
    assert_eq!(turn_cost(Some("claude-nova-6"), &usage(json!({}))), None);
    assert_eq!(turn_cost(None, &usage(json!({}))), None);
    assert_eq!(turn_cost(Some(""), &usage(json!({}))), None);
    assert!(!is_priced(None));
    assert!(!is_priced(Some("claude-nova-6")));
    assert!(is_priced(Some("gpt-5.5")));
    assert!(is_priced(Some("claude-opus-5")));
    // a priced model with an empty turn is a real zero, not unpriced
    assert_eq!(turn_cost(Some("claude-opus-5"), &usage(json!({}))), Some(0.0));
}

#[test]
fn the_card_lists_python_rows_in_order() {
    assert_eq!(CARD.len(), 15);
    assert_eq!(CARD[0].0, "claude-opus-5");
    assert_eq!(CARD[14].0, "gpt-5.3-codex");
    let opus = rate(Some("claude-opus-5")).unwrap();
    assert_eq!((opus.input, opus.output, opus.fast), (5.0, 25.0, Some((10.0, 50.0))));
    assert_eq!(rate(Some("claude-fable-5")).unwrap().fast, None);
    assert_eq!(rate(Some("gpt-5.3-codex")).unwrap().fast, Some((3.5, 28.0)));
}

#[test]
fn per_token_arithmetic_matches_python_bit_for_bit() {
    let plain = usage(json!({"input_tokens": 1234, "output_tokens": 567,
        "cache_read_input_tokens": 89012,
        "cache_creation": {"ephemeral_5m_input_tokens": 3456,
                           "ephemeral_1h_input_tokens": 789}}));
    assert_eq!(turn_cost(Some("claude-opus-5"), &plain), Some(0.094341));

    // the Codex case of test_codex_logs: (10k*2.5 + 20k*2.5*CACHE_READ + 400*15) / 1e6
    let codex = usage(json!({"input_tokens": 10000, "output_tokens": 400,
        "cache_read_input_tokens": 20000}));
    assert_eq!(turn_cost(Some("gpt-5.4"), &codex), Some(0.036));
    let expected = (10_000.0 * 2.5 + 20_000.0 * 2.5 * CACHE_READ + 400.0 * 15.0) / 1e6;
    assert_eq!(turn_cost(Some("gpt-5.4"), &codex), Some(expected));

    // flat cache write read as 5m on a model with a card row
    let flat = usage(json!({"input_tokens": 10000, "output_tokens": 400,
        "cache_read_input_tokens": 20000, "cache_creation_input_tokens": 5000}));
    assert_eq!(turn_cost(Some("gpt-5.4"), &flat), Some(0.051625));

    // sub-object beats the flat count, and the batch tier halves it
    let both = usage(json!({"input_tokens": 33333, "output_tokens": 77777,
        "cache_read_input_tokens": 11111, "cache_creation_input_tokens": 9000,
        "cache_creation": {"ephemeral_5m_input_tokens": 1000,
                           "ephemeral_1h_input_tokens": 2000},
        "service_tier": "batch"}));
    assert_eq!(turn_cost(Some("gpt-5.6-luna"), &both), Some(0.05063561));
}

#[test]
fn fast_mode_swaps_the_pair_only_where_the_card_has_one() {
    let fast = usage(json!({"input_tokens": 1000, "output_tokens": 2000, "speed": "fast"}));
    assert_eq!(turn_cost(Some("claude-opus-5"), &fast), Some(0.11));
    assert_eq!(turn_cost(Some("claude-sonnet-5"), &fast), Some(0.022));
    // a null speed is "standard"
    let nulled = usage(json!({"input_tokens": 1, "speed": null}));
    assert_eq!(turn_cost(Some("claude-opus-5"), &nulled), Some(5.0 / 1e6));
}

#[test]
fn batch_us_geo_and_web_search_modifiers_apply_in_python_order() {
    let u = usage(json!({"input_tokens": 12345, "output_tokens": 678,
        "service_tier": "batch", "inference_geo": "us"}));
    assert_eq!(turn_cost(Some("claude-opus-4-8"), &u), Some(0.043271250000000004));

    let search = usage(json!({"input_tokens": 7, "output_tokens": 3,
        "server_tool_use": {"web_search_requests": 3}}));
    assert_eq!(turn_cost(Some("claude-haiku-4-5"), &search), Some(0.030022));

    // a null server_tool_use is `or {}`
    let nulled = usage(json!({"input_tokens": 1, "cache_creation": null,
        "cache_creation_input_tokens": 4, "server_tool_use": null, "speed": null}));
    assert_eq!(turn_cost(Some("claude-fable-5"), &nulled), Some(6e-05));
}
