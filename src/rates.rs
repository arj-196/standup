//! The Rate Card: model -> price, and a per-turn Notional Cost function.
//!
//! Port of the retired Python build's `rates.py`.
//!
//! Notional Cost is an API-equivalent *weight* (see CONTEXT.md / ADR 0002 § the
//! Rate Card) — what a turn's tokens would cost at published pay-as-you-go
//! rates. It is not money paid.
//!
//! Base input + output are stored per model; cache rates are *derived* by the
//! published multipliers, and per-turn modifiers (fast mode, batch tier, US
//! inference geo, web search) are read from the turn's own `usage` object.
//!
//! Source: platform.claude.com/docs/en/about-claude/pricing (captured
//! 2026-07-22; claude-opus-5 added 2026-07-30). Update the numbers and the date
//! when Anthropic changes prices.
//!
//! The OpenAI rows price Codex Sessions (ADR 0002 § Codex usage). Source:
//! developers.openai.com/api/docs/pricing (captured 2026-09-09), standard tier,
//! short context. Cached input is 10% of input and a short-context cache write
//! 1.25× on every row that lists one, so the shared multipliers below hold for
//! both providers; the long-context rows (>272K-token prompts, 2× input) are
//! not modelled — no Codex log seen carries a prompt that long. The Codex
//! reader's `input_tokens` is already the uncached share, so a row prices it as
//! Anthropic's do.
//!
//! A turn's `usage` object is a `serde_json::Map` (Python's `dict`): the shape
//! is the log's, not ours, so keys are read leniently — a missing or non-numeric
//! count is 0, as Python's `u.get(key, 0)` is for an absent key.

use serde_json::{Map, Value};

/// One CARD row: per-million-token base rates, and the Opus fast-mode
/// (input, output) pair where the model has one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rate {
    pub input: f64,
    pub output: f64,
    pub fast: Option<(f64, f64)>,
}

const fn row(input: f64, output: f64) -> Rate {
    Rate { input, output, fast: None }
}

const fn row_fast(input: f64, output: f64, fast: (f64, f64)) -> Rate {
    Rate { input, output, fast: Some(fast) }
}

/// model -> price, in Python's declaration order (a slice, not a map: the Card
/// is a constant and lookups are over fifteen rows).
pub const CARD: &[(&str, Rate)] = &[
    ("claude-opus-5", row_fast(5.0, 25.0, (10.0, 50.0))),
    ("claude-opus-4-8", row_fast(5.0, 25.0, (10.0, 50.0))),
    ("claude-fable-5", row(10.0, 50.0)),
    ("claude-mythos-5", row(10.0, 50.0)),
    ("claude-sonnet-5", row(2.0, 10.0)), // introductory rate (through Aug 31 2026)
    ("claude-haiku-4-5", row(1.0, 5.0)),
    // OpenAI, as Codex names them in `turn_context.model`
    ("gpt-6-astra", row(10.0, 50.0)),
    ("gpt-5.6-sol", row(4.0, 20.0)),
    ("gpt-5.6-terra", row(2.0, 12.0)),
    ("gpt-5.6-luna", row(0.2, 1.2)),
    ("gpt-5.5", row(5.0, 30.0)),
    ("gpt-5.4", row(2.5, 15.0)),
    ("gpt-5.4-mini", row(0.75, 4.5)),
    ("gpt-5.4-nano", row(0.2, 1.25)),
    ("gpt-5.3-codex", row_fast(1.75, 14.0, (3.5, 28.0))),
];

// cache multipliers relative to base input
pub const CACHE_READ: f64 = 0.1;
pub const CACHE_WRITE_5M: f64 = 1.25;
pub const CACHE_WRITE_1H: f64 = 2.0;

pub const WEB_SEARCH_PER_REQ: f64 = 0.01; // $10 / 1000 searches

/// The four display buckets `turn_tokens` splits a turn into, in display order.
/// Named here because the Rate Card is what makes them four: they are the
/// counts priced differently, not an arbitrary grouping.
pub const BUCKETS: [&str; 4] = ["input", "output", "cache_write", "cache_read"];

/// The Card row for a model, or `None` if unpriced. Python: `CARD.get(model or "")`.
pub fn rate(model: Option<&str>) -> Option<&'static Rate> {
    let model = model.unwrap_or("");
    CARD.iter().find(|(name, _)| *name == model).map(|(_, r)| r)
}

pub fn is_priced(model: Option<&str>) -> bool {
    rate(model).is_some()
}

/// A usage count as Python's `int`: JSON integers as-is, a stray float
/// truncated, anything else (absent, null, text) 0.
fn count(u: &Map<String, Value>, key: &str) -> i64 {
    match u.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        _ => 0,
    }
}

/// One turn's cache writes as (5-minute, 1-hour) tokens.
///
/// The two lifetimes are priced differently, so the split is part of pricing
/// and lives here. An older log carries one undifferentiated
/// `cache_creation_input_tokens` instead of the sub-object; it is read as 5m.
pub fn cache_write_split(u: &Map<String, Value>) -> (i64, i64) {
    // `u.get("cache_creation") or {}`: a missing, null or non-object value is empty
    let empty = Map::new();
    let cc = match u.get("cache_creation") {
        Some(Value::Object(m)) => m,
        _ => &empty,
    };
    let mut w5 = count(cc, "ephemeral_5m_input_tokens");
    let w1 = count(cc, "ephemeral_1h_input_tokens");
    if w5 == 0 && w1 == 0 {
        w5 = count(u, "cache_creation_input_tokens");
    }
    (w5, w1)
}

/// Notional Cost of one assistant turn, or `None` if the model is unpriced.
///
/// Operation order is Python's, so the f64 result is bit-identical: the five
/// products are summed left to right, then divided by 1e6, then the batch
/// (×0.5) and US-geo (×1.1) modifiers, then web searches are added.
pub fn turn_cost(model: Option<&str>, u: &Map<String, Value>) -> Option<f64> {
    let card = rate(model)?;
    let (mut base_in, mut out_rate) = (card.input, card.output);
    let speed = match u.get("speed").and_then(Value::as_str) {
        Some(s) if !s.is_empty() => s,
        _ => "standard",
    };
    if speed == "fast" {
        if let Some((fast_in, fast_out)) = card.fast {
            base_in = fast_in;
            out_rate = fast_out;
        }
    }

    let (w5, w1) = cache_write_split(u);

    let mut dollars = (count(u, "input_tokens") as f64 * base_in
        + count(u, "output_tokens") as f64 * out_rate
        + count(u, "cache_read_input_tokens") as f64 * base_in * CACHE_READ
        + w5 as f64 * base_in * CACHE_WRITE_5M
        + w1 as f64 * base_in * CACHE_WRITE_1H)
        / 1_000_000.0;

    if u.get("service_tier").and_then(Value::as_str) == Some("batch") {
        dollars *= 0.5;
    }
    if u.get("inference_geo").and_then(Value::as_str) == Some("us") {
        dollars *= 1.1;
    }
    let searches = match u.get("server_tool_use") {
        Some(Value::Object(stu)) => count(stu, "web_search_requests"),
        _ => 0,
    };
    dollars += searches as f64 * WEB_SEARCH_PER_REQ;
    Some(dollars)
}

/// Four display buckets for one turn (Python: a `dict` keyed by `BUCKETS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TurnTokens {
    pub input: i64,
    pub output: i64,
    pub cache_write: i64,
    pub cache_read: i64,
}

impl TurnTokens {
    /// The bucket named `bucket` (one of [`BUCKETS`]), as Python's `d[bucket]`.
    pub fn get(&self, bucket: &str) -> Option<i64> {
        match bucket {
            "input" => Some(self.input),
            "output" => Some(self.output),
            "cache_write" => Some(self.cache_write),
            "cache_read" => Some(self.cache_read),
            _ => None,
        }
    }

    /// The counts in [`BUCKETS`] order.
    pub fn as_array(&self) -> [i64; 4] {
        [self.input, self.output, self.cache_write, self.cache_read]
    }
}

/// Four display buckets for one turn.
///
/// The cache-write bucket is `cache_write_split`'s sum, so the number shown is
/// the number priced. Display used to prefer the flat
/// `cache_creation_input_tokens` and fall back to the sub-object — the
/// opposite preference to pricing — which agreed on every log seen but would
/// have priced one figure and printed another on a log where the two differ.
pub fn turn_tokens(u: &Map<String, Value>) -> TurnTokens {
    let (w5, w1) = cache_write_split(u);
    TurnTokens {
        input: count(u, "input_tokens"),
        output: count(u, "output_tokens"),
        cache_write: w5 + w1,
        cache_read: count(u, "cache_read_input_tokens"),
    }
}
