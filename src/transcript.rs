//! `standup session <handle>` — render a Session's Transcript. Port of
//! the retired Python build's `transcript.py`.
//!
//! Your prompts and the agent's responses in reading order — a Claude Code
//! session or a Codex one, read through the same `logs::LineReader` face so
//! this view never learns which (ADR 0001 § two dialects, one reading). Tool
//! calls collapse to one-liners — `--tools` prints each one's whole input
//! beneath it, never its result; thinking is hidden unless asked for; injected
//! noise (system reminders, hook output, tool results, Codex's environment
//! blocks) is stripped so "you" is what you typed, and an interrupted turn is
//! marked as interrupted rather than credited to you. Each assistant turn is
//! annotated with its per-turn Notional Cost.
//!
//! This is the one view exempt from the inbox's never-wrap rule (CONTEXT.md):
//! prose wraps to the terminal width — through a hand port of Python's
//! `textwrap.fill` (below), since the parity bar is byte-identical output.
//!
//! The reads Python takes from the process (`termout.style()`,
//! `term_width()`, the Brief store under `$HOME`) are parameters of the `_in`
//! twins here; the plain functions read them as Python does (ADR 0008 § the
//! parity bar).

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::artifacts::{self, Store};
use crate::brief as brief_mod;
use crate::logs::{self, JsonObject, LineReader, Part, Roots, ToolCall};
use crate::loops as loops_mod;
use crate::models::Brief;
use crate::termout::{agent_tag, claim_hedges, claim_rule, session_ref, style, term_width, Style};
use crate::toolcalls;

// ── handle resolution ─────────────────────────────────────────────────────

static HEXISH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[0-9a-f]{4,40}\z").unwrap());

/// A handle that names no Session, or more than one. The message is the whole
/// user-facing text (Python's `HandleError(msg)`; `str(e)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandleError(pub String);

impl fmt::Display for HandleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HandleError {}

/// A Session Handle — any unambiguous prefix of a Session id — to its log,
/// over every root (`logs::Roots`, or one Claude Code root as a bare path).
pub fn resolve_handle(roots: impl Into<Roots>, handle: &str) -> Result<PathBuf, HandleError> {
    let where_ = logs::as_roots(roots).present();
    let matches: Vec<PathBuf> = where_
        .session_logs()
        .into_iter()
        .filter(|p| logs::session_id_of(p).starts_with(handle))
        .collect();
    if matches.is_empty() {
        // A git commit hash and a Session Handle are both short lowercase hex,
        // so the most likely miss here is a hash pasted out of a commit line.
        // Name the distinction rather than claim which one this was.
        let mut hint = String::new();
        if HEXISH.is_match(handle) {
            hint = format!(
                "\n  a Session Handle is the cyan 8-char id on a Session's title line;\
                 \n  a git commit hash (rendered @{handle}) addresses nothing here;\
                 \n  to read one, name its repo: standup <repo> diff @{handle}"
            );
        }
        return Err(HandleError(format!("standup: no session matches {}{hint}", py_repr(handle))));
    }
    // a full session id can appear under more than one project dir; dedup by id
    let ids: HashSet<String> = matches.iter().map(|p| logs::session_id_of(p)).collect();
    if ids.len() > 1 {
        let mut sorted = matches.clone();
        sorted.sort(); // Path order is component-wise, as Python's
        let listing: Vec<String> = sorted
            .iter()
            .map(|p| {
                let sid: String = logs::session_id_of(p).chars().take(8).collect();
                let parent = p.parent().map(py_name).unwrap_or_default();
                format!("  {sid}  {parent}")
            })
            .collect();
        return Err(HandleError(format!(
            "standup: {} is ambiguous:\n{}",
            py_repr(handle),
            listing.join("\n")
        )));
    }
    Ok(matches.into_iter().next().unwrap())
}

// ── one assistant line ────────────────────────────────────────────────────

/// One tool call as one line, through the renderer the Watch's Calls use —
/// so the two surfaces cannot drift (`toolcalls`).
fn tool_line(call: &ToolCall) -> String {
    let name = if call.name.is_empty() { "tool" } else { &call.name };
    toolcalls::one_liner(name, &Value::Object(call.input.clone()), 60)
}

/// `--tools`: the call's whole input beneath its one-liner — the static
/// counterpart to expanding a **Call** in the Watch, through the same
/// renderer, and bound by the same refusal to show a result (ADR 0004 § Calls).
fn tool_input_lines(call: &ToolCall) -> Vec<String> {
    toolcalls::input_rows(&Value::Object(call.input.clone()))
        .into_iter()
        .map(|(path, text)| match path {
            Some(path) => format!("      {path}  {text}"),
            None => format!("      {text}"),
        })
        .collect()
}

/// One tool call as a line shows it: its one-liner, whether it is part of an
/// above-floor Loop, and its input rows (empty without `--tools`).
type ToolRow = (String, bool, Vec<String>);

/// (prose texts, tool rows) — what one assistant line shows, in its own order.
fn visible(
    parts: &[Part],
    show_thinking: bool,
    looped_ids: &HashSet<String>,
    show_tools: bool,
) -> (Vec<String>, Vec<ToolRow>) {
    let mut texts = Vec::new();
    let mut tools = Vec::new();
    for p in parts {
        if p.kind == "text" {
            texts.push(p.text.clone());
        } else if p.kind == "thinking" && show_thinking {
            texts.push(format!("[thinking] {}", p.text));
        } else if p.kind == "call" {
            if let Some(call) = &p.call {
                let inputs = if show_tools { tool_input_lines(call) } else { Vec::new() };
                tools.push((tool_line(call), looped_ids.contains(&call.tool_id), inputs));
            }
        }
    }
    (texts, tools)
}

/// The parsed lines of one log, in order, with the file's reader — read as
/// Python's `open(path, errors="replace")` iterates it (universal newlines).
/// A bad or non-object line is skipped.
fn lines(path: &Path) -> io::Result<(Box<dyn LineReader>, Vec<JsonObject>)> {
    let reader = logs::reader(path);
    let text = logs::read_text(path)?;
    let objs = logs::py_lines(&text).into_iter().filter_map(logs::json_object).collect();
    Ok((reader, objs))
}

// ── the digest ────────────────────────────────────────────────────────────

/// What an over-budget digest gets instead of its middle. Marked rather than
/// silent: a summariser that reads a truncated session should say so.
pub const ELIDED: &str = "\n… [middle elided] …\n";

/// One digest entry: a plain line, or a turn (texts, tool rows, its cost).
enum Entry {
    Text(String),
    Turn(Vec<String>, Vec<ToolRow>, Option<f64>),
}

/// A compact plain-text rendering of one Session for an LLM pass — the one
/// body behind a Session Brief's digest and an Audit's
/// (ADR 0003 § the LLM-pass seam).
///
/// The same reading the Transcript renders, minus the colour: your prompts
/// through the one prompt reading (ADR 0001 § the one log reader), the agent's
/// prose, and each tool call as a one-liner.
///
/// `numbered = true` is what an Audit needs on top: `t<N>` turn markers — the
/// evidence coordinates a Handoff Prompt is written in — each turn's per-turn
/// Notional Cost, and a `⟳` on the tool calls of a detected Loop.
///
/// A turn is a line with something to show; its cost is that line's own usage
/// plus any usage line with nothing else on it that follows before the next
/// turn — Codex writes its usage a line after the response it prices, Claude
/// on the same line (ADR 0001 § two dialects, one reading).
///
/// Capped: when over budget, keep the head (where the objective is usually
/// set) plus the tail (where it landed), with the elision marked. Lengths and
/// cuts count code points, as Python's do. A log that cannot be read digests
/// to `""`.
pub fn digest(
    path: &Path,
    max_chars: i64,
    head_chars: i64,
    looped_ids: &HashSet<String>,
    numbered: bool,
) -> String {
    let who = logs::dialect_of(path).name.to_uppercase();
    let Ok((mut reader, objs)) = lines(path) else {
        return String::new();
    };
    let mut entries: Vec<Entry> = Vec::new();
    // index of the turn a trailing usage line may still price
    let mut last_turn: Option<usize> = None;
    for obj in &objs {
        if reader.is_interrupt(obj) {
            // kept, and labelled as itself: an Expert judging the human's
            // side of a session reads an abandoned turn as evidence, and
            // reading it as a prompt would make Esc look like a question
            entries.push(Entry::Text("INTERRUPTED BY USER".into()));
            last_turn = None;
            continue;
        }
        if let Some(prompt) = reader.prompt_in(obj, None) {
            entries.push(Entry::Text(format!("USER: {}", prompt.text)));
            last_turn = None;
            continue;
        }
        let parts = reader.assistant_parts(obj);
        let usage = reader.turn_usage(obj, None);
        let (texts, tools) = visible(&parts, false, looped_ids, false);
        if !texts.is_empty() || !tools.is_empty() {
            let cost = usage.as_ref().and_then(|u| u.cost());
            entries.push(Entry::Turn(texts, tools, cost));
            last_turn = Some(entries.len() - 1);
        } else if parts.is_empty() {
            if let (Some(u), Some(i)) = (usage, last_turn) {
                if let (Some(c), Entry::Turn(_, _, cost)) = (u.cost(), &mut entries[i]) {
                    *cost = Some(cost.unwrap_or(0.0) + c);
                }
            }
        }
    }

    let mut parts_out: Vec<String> = Vec::new();
    let mut turn = 0;
    for e in entries {
        let (texts, tools, cost) = match e {
            Entry::Text(line) => {
                parts_out.push(line);
                continue;
            }
            Entry::Turn(texts, tools, cost) => (texts, tools, cost),
        };
        turn += 1;
        let mut head = format!("{who}:");
        if numbered {
            // `if cost`: None and 0.0 both go untagged
            let tag = match cost {
                Some(c) if c != 0.0 => format!(" (${c:.2})"),
                _ => String::new(),
            };
            head = format!("[t{turn}{tag}] {who}:");
        }
        for t in texts {
            parts_out.push(format!("{head} {t}"));
            if numbered {
                head = format!("[t{turn}] {who}:");
            }
        }
        for (tl, looped, _rows) in tools {
            parts_out.push(format!("  {} {tl}", if looped { '⟳' } else { '·' }));
        }
    }
    let text = parts_out.join("\n");
    let chars: Vec<char> = text.chars().collect();
    if chars.len() as i64 > max_chars {
        // text[:head_chars] + ELIDED + text[-(max_chars - head_chars):]
        let head: String = py_slice(&chars, None, Some(head_chars)).iter().collect();
        let tail: String = py_slice(&chars, Some(-(max_chars - head_chars)), None).iter().collect();
        return head + ELIDED + &tail;
    }
    text
}

/// Python's `seq[start:stop]` (step 1) over code points: negative indices
/// count from the end, everything clamps, and `-0` is `0`.
fn py_slice(chars: &[char], start: Option<i64>, stop: Option<i64>) -> &[char] {
    let n = chars.len() as i64;
    let fix = |i: i64| if i < 0 { (i + n).max(0) } else { i.min(n) };
    let a = start.map(fix).unwrap_or(0);
    let b = stop.map(fix).unwrap_or(n);
    if a >= b {
        &[]
    } else {
        &chars[a as usize..b as usize]
    }
}

// ── the Transcript ────────────────────────────────────────────────────────

/// The Session Brief header shown at the very top of a Transcript.
///
/// A *claim*, not a derived fact (ADR 0003 § the shared model): marked and
/// hedged through the one claim renderer the inbox and the `audit` view also
/// use (`termout::claim_rule`), in its roomy form — a whole view's width has
/// space to say what "stale" means. Leads with the objective, then the
/// freeform body; a dim provenance line closes it. Carries no cost tag — Brief
/// Overhead stays a `cost`-view concern.
fn brief_block(brief: &Brief, st: &Style, width: usize, wrap: &dyn Fn(&str) -> String) -> Vec<String> {
    let header = claim_rule("brief", st, width as i64, &claim_hedges(brief, true));
    let mut lines = vec![header, st.bold(&wrap(&brief.objective))];
    if !brief.body.is_empty() {
        lines.push(String::new());
        lines.push(wrap(&brief.body));
    }
    let mut prov = Vec::new();
    if let Some(generated) = &brief.generated {
        // `generated.date()`: the date in the timestamp's own offset
        let date = match generated {
            crate::clock::Timestamp::Naive(n) => n.date(),
            crate::clock::Timestamp::Aware(a) => a.date_naive(),
        };
        prov.push(date.format("%Y-%m-%d").to_string());
    }
    if let Some(model) = brief.model.as_deref().filter(|m| !m.is_empty()) {
        prov.push(model.to_string());
    }
    if !prov.is_empty() {
        lines.push(String::new());
        lines.push(st.dim(&format!("  {}", prov.join(" · "))));
    }
    lines.push(String::new());
    lines
}

/// Consecutive assistant events buffered into one response block (summed cost).
struct Block {
    texts: Vec<String>,
    tools: Vec<ToolRow>,
    cost: f64,
    has_cost: bool,
}

/// The Transcript of one Session log, styled and sized as the process says
/// (`termout::style()`, `min(term_width(), 100)`), its Brief read from the
/// default store. `raw` is the log itself, untouched. An unreadable log is an
/// `Err` (Python raises).
pub fn render_transcript(path: &Path, show_thinking: bool, raw: bool, show_tools: bool) -> io::Result<String> {
    if raw {
        return raw_text(path);
    }
    render_transcript_in(path, show_thinking, raw, show_tools, &style(), term_width(), &brief_mod::STORE)
}

/// [`render_transcript`] with its process reads passed in: the style, the
/// terminal width (clamped to 100 here, as Python clamps `term_width()`), and
/// the Brief store.
pub fn render_transcript_in(
    path: &Path,
    show_thinking: bool,
    raw: bool,
    show_tools: bool,
    st: &Style,
    term_width: usize,
    briefs: &Store,
) -> io::Result<String> {
    if raw {
        return raw_text(path);
    }

    let width = term_width.min(100);
    let agent = logs::dialect_of(path).name;
    let sid = logs::session_id_of(path);

    let rule = |label: &str| -> String {
        let n = (width as i64 - label.chars().count() as i64 - 4).max(0) as usize;
        format!("── {label} {}", "─".repeat(n))
    };

    // wrap each source line on its own so intentional (markdown) breaks
    // survive, but runs of spaces within a line collapse — no leading-space
    // artifacts
    let wrap = |s: &str| -> String {
        s.split('\n')
            .map(|ln| if ln.chars().all(py_isspace) { String::new() } else { fill(ln, width) })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Session Brief (ADR 0003 § the Session Brief): read-only. Shown at the
    // top so the reader gets an instant understanding before the
    // conversation. Absent/body-less → silent.
    let mut brief = brief_mod::load_one_in(briefs, &sid);

    // Loops (ADR 0003 § the Audit): gutter-mark the tool calls of above-floor
    // Loops so the evidence is visible where you'd eyeball it. One extra pass
    // over one file.
    let looped_ids: HashSet<String> = loops_mod::significant(&loops_mod::detect(path))
        .into_iter()
        .flat_map(|l| l.tool_ids)
        .collect();

    let mut out: Vec<String> = Vec::new();
    if let Some(cwd) = logs::peek_cwd(path).filter(|c| !c.is_empty()) {
        let handle: String = sid.chars().take(8).collect();
        out.push(format!(
            "{}  {}{}",
            session_ref(&handle, st),
            st.bold(&py_name(Path::new(&cwd))),
            agent_tag(agent, st)
        ));
        out.push(String::new());
    }
    let brief_insert_idx = out.len();

    let mut block: Option<Block> = None;

    let flush = |block: &mut Option<Block>, out: &mut Vec<String>| {
        let Some(b) = block.take() else {
            return;
        };
        let tag = if b.has_cost { st.dim(&format!("  ${:.2}", b.cost)) } else { String::new() };
        out.push(st.yellow(&rule(agent)) + &tag);
        for t in &b.texts {
            out.push(wrap(t));
        }
        for (tl, looped, inp_lines) in &b.tools {
            out.push(if *looped { st.dim(&format!("  ⟳ {tl}")) } else { st.dim(&format!("  ⏺ {tl}")) });
            out.extend(inp_lines.iter().map(|ln| st.dim(ln)));
        }
        out.push(String::new());
    };

    let price = |block: &mut Option<Block>, cost: Option<f64>| {
        if let (Some(c), Some(b)) = (cost, block.as_mut()) {
            b.cost += c;
            b.has_cost = true;
        }
    };

    let (mut reader, objs) = lines(path)?;
    for obj in &objs {
        // An interrupt is not a prompt — its text is text nobody typed — but
        // it *is* why the turn above stops mid-sentence, so it gets a rule of
        // its own rather than being credited to you (ADR 0001 § the one log
        // reader).
        if reader.is_interrupt(obj) {
            flush(&mut block, &mut out);
            out.push(st.dim(&rule("interrupted")));
            out.push(String::new());
            continue;
        }
        // what you typed, through the one reading the Watch also shows
        // (ADR 0001 § the one log reader): injected bodies, system reminders
        // and bare tool results are none of them prompts
        if let Some(prompt) = reader.prompt_in(obj, None) {
            flush(&mut block, &mut out);
            out.push(st.cyan(&rule("you")));
            out.push(wrap(&prompt.text));
            out.push(String::new());
            continue;
        }
        let parts = reader.assistant_parts(obj);
        let cost = reader.turn_usage(obj, None).and_then(|u| u.cost());
        let (texts, tools) = visible(&parts, show_thinking, &looped_ids, show_tools);
        if !texts.is_empty() || !tools.is_empty() {
            let b = block.get_or_insert_with(|| Block {
                texts: Vec::new(),
                tools: Vec::new(),
                cost: 0.0,
                has_cost: false,
            });
            b.texts.extend(texts);
            b.tools.extend(tools);
            price(&mut block, cost);
        } else if parts.is_empty() {
            // a usage line with nothing else on it prices the block it follows
            price(&mut block, cost);
        }
    }
    flush(&mut block, &mut out);

    if let Some(brief) = brief.as_mut() {
        // Hedged by the same comparison the inbox uses, against the same
        // clock — the store owns both, so no surface can invent its own notion
        // of "the session moved on" (ADR 0003 § the shared model).
        artifacts::stamp_staleness(Some(brief), Some(path));
        let block = brief_block(brief, st, width, &wrap);
        out.splice(brief_insert_idx..brief_insert_idx, block);
    }

    if out.is_empty() {
        return Ok(st.dim("(no readable turns in this session)"));
    }
    Ok(out.join("\n"))
}

/// `path.read_text(errors="replace")`: the log as text, newlines translated
/// the way Python's text mode translates them (`\r\n` and `\r` read as `\n`).
fn raw_text(path: &Path) -> io::Result<String> {
    let text = logs::read_text(path)?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

// ── Python semantics this view leans on ───────────────────────────────────

/// `str.isspace()` per char: Unicode White_Space plus U+001C..U+001F, which
/// Python counts and Rust's `char::is_whitespace` does not.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `Path(p).name`: the last component of the normalised path, `""` for `/`.
fn py_name(path: &Path) -> String {
    let s = logs::path_str(path);
    match s.rsplit_once('/') {
        Some((_, name)) => name.to_string(),
        None if s == "." => String::new(),
        None => s,
    }
}

/// Python's `repr(str)`, for the `{handle!r}` in the error text: single quotes
/// unless the text has `'` and no `"`; backslash and C0 escapes; non-printable
/// code points as `\xNN` / `\uNNNN` / `\UNNNNNNNN`.
fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c == ' ' || is_printable(c) => out.push(c),
            c => {
                let n = c as u32;
                if n < 0x100 {
                    out.push_str(&format!("\\x{n:02x}"));
                } else if n < 0x10000 {
                    out.push_str(&format!("\\u{n:04x}"));
                } else {
                    out.push_str(&format!("\\U{n:08x}"));
                }
            }
        }
    }
    out.push(quote);
    out
}

/// Approximation of Python's `str.isprintable` per character: not Cc, and not
/// the common Cf/Zs/Zl/Zp code points (unassigned/Co/Cs are not detected —
/// std has no general-category table; irrelevant for a typed handle).
fn is_printable(c: char) -> bool {
    if c.is_control() {
        return false;
    }
    !matches!(c as u32,
        0x00A0 | 0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x1680
        | 0x180E | 0x2000..=0x200F | 0x2028..=0x202F | 0x205F..=0x2064
        | 0x2066..=0x206F | 0x3000 | 0xFEFF | 0xFFF9..=0xFFFB | 0xE000..=0xF8FF)
}

// ── textwrap.fill, ported ─────────────────────────────────────────────────
//
// CPython 3.14's `textwrap.TextWrapper` with its defaults (expand_tabs,
// replace_whitespace, break_long_words, drop_whitespace, break_on_hyphens; no
// indents, no max_lines). `wordsep_re` uses look-around, which the `regex`
// crate lacks, so the chunker below walks its alternatives by hand, in the
// same order and with the same laziness.

/// textwrap's `_whitespace`: ASCII only — U+00A0 and friends are word chars.
fn tw_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0b' | '\x0c' | '\r' | ' ')
}

static ND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A\p{Nd}\z").unwrap());

/// Python `re`'s `\w` on a str: alphanumeric (`str.isalnum`) or `_`.
/// Approximated by Rust's Alphabetic/Numeric, which differ from Python's
/// letter/number categories only on rare marks.
fn re_w(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// `\d`: a decimal digit (Unicode Nd).
fn re_d(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_digit()
    } else {
        ND.is_match(c.encode_utf8(&mut [0; 4]))
    }
}

/// `letter = [^\d\W]`
fn letter(c: char) -> bool {
    re_w(c) && !re_d(c)
}

/// `word_punct = [\w!"'&.,?]`
fn word_punct(c: char) -> bool {
    re_w(c) || matches!(c, '!' | '"' | '\'' | '&' | '.' | ',' | '?')
}

/// `-{2,}(?=\w)` at `i`: a run of two or more dashes followed by a word char
/// (the greedy run backtracks only onto dashes, so only the whole run can match).
fn em_dash_at(c: &[char], i: usize) -> Option<usize> {
    let mut j = i;
    while j < c.len() && c[j] == '-' {
        j += 1;
    }
    (j - i >= 2 && j < c.len() && re_w(c[j])).then_some(j)
}

/// `_munge_whitespace`: `expandtabs(8)`, then every textwrap whitespace char
/// to a space.
fn munge(text: &str) -> Vec<char> {
    let mut out = Vec::new();
    let mut col = 0usize;
    for ch in text.chars() {
        match ch {
            '\t' => {
                let n = 8 - col % 8;
                out.extend(std::iter::repeat_n(' ', n));
                col += n;
            }
            '\n' | '\r' => {
                out.push(' ');
                col = 0;
            }
            c => {
                out.push(if tw_ws(c) { ' ' } else { c });
                col += 1;
            }
        }
    }
    out
}

/// `wordsep_re.split(text)` with empty pieces dropped: whitespace runs,
/// em-dashes between words, and words broken after a hyphen between letters.
fn split_chunks(c: &[char]) -> Vec<Vec<char>> {
    let n = c.len();
    let mut chunks = Vec::new();
    let mut i = 0;
    while i < n {
        // any whitespace
        if tw_ws(c[i]) {
            let mut j = i;
            while j < n && tw_ws(c[j]) {
                j += 1;
            }
            chunks.push(c[i..j].to_vec());
            i = j;
            continue;
        }
        // em-dash between words: (?<=word_punct) -{2,} (?=\w)
        if i > 0 && word_punct(c[i - 1]) {
            if let Some(j) = em_dash_at(c, i) {
                chunks.push(c[i..j].to_vec());
                i = j;
                continue;
            }
        }
        // word, possibly hyphenated: nws+? then the first ending that fits
        let mut j = i + 1;
        let end = loop {
            // hyphenated word: -(?:(?<=lt{2}-)|(?<=lt-lt-))(?=lt-?lt)
            if j < n && c[j] == '-' {
                let behind = (j >= 2 && letter(c[j - 2]) && letter(c[j - 1]))
                    || (j >= 3 && letter(c[j - 3]) && c[j - 2] == '-' && letter(c[j - 1]));
                let ahead = j + 2 < n
                    && letter(c[j + 1])
                    && (letter(c[j + 2]) || (c[j + 2] == '-' && j + 3 < n && letter(c[j + 3])));
                if behind && ahead {
                    break j + 1;
                }
            }
            // end of word: (?=ws|\z)
            if j == n || tw_ws(c[j]) {
                break j;
            }
            // em-dash: (?<=word_punct)(?=-{2,}\w)
            if word_punct(c[j - 1]) && em_dash_at(c, j).is_some() {
                break j;
            }
            j += 1;
        };
        chunks.push(c[i..end].to_vec());
        i = end;
    }
    chunks
}

/// `chunk.strip() == ''` (Python's full whitespace set).
fn blank(chunk: &[char]) -> bool {
    chunk.iter().all(|&c| py_isspace(c))
}

/// `TextWrapper(width).wrap(text)`.
fn wrap_lines(text: &str, width: usize) -> Vec<String> {
    let mut chunks = split_chunks(&munge(text));
    chunks.reverse();
    let mut lines: Vec<String> = Vec::new();
    while !chunks.is_empty() {
        let mut cur_line: Vec<Vec<char>> = Vec::new();
        let mut cur_len = 0usize;
        if blank(chunks.last().unwrap()) && !lines.is_empty() {
            chunks.pop();
        }
        while let Some(last) = chunks.last() {
            let l = last.len();
            if cur_len + l <= width {
                cur_line.push(chunks.pop().unwrap());
                cur_len += l;
            } else {
                break;
            }
        }
        if chunks.last().is_some_and(|last| last.len() > width) {
            handle_long_word(&mut chunks, &mut cur_line, cur_len, width);
        }
        if cur_line.last().is_some_and(|last| blank(last)) {
            cur_line.pop();
        }
        if !cur_line.is_empty() {
            lines.push(cur_line.concat().into_iter().collect());
        }
    }
    lines
}

/// `_handle_long_word`: a chunk too long for any line is broken at the space
/// left, or just after the last hyphen before it.
fn handle_long_word(reversed_chunks: &mut Vec<Vec<char>>, cur_line: &mut Vec<Vec<char>>, cur_len: usize, width: usize) {
    let space_left = if width < 1 { 1 } else { width - cur_len };
    if space_left > 0 {
        let Some(chunk) = reversed_chunks.last_mut() else {
            return;
        };
        let mut end = space_left;
        if chunk.len() > space_left {
            if let Some(h) = chunk[..space_left].iter().rposition(|&c| c == '-') {
                if h > 0 && chunk[..h].iter().any(|&c| c != '-') {
                    end = h + 1;
                }
            }
        }
        let rest = chunk.split_off(end);
        cur_line.push(std::mem::replace(chunk, rest));
    } else if cur_line.is_empty() {
        cur_line.extend(reversed_chunks.pop());
    }
}

/// `textwrap.fill(text, width=width)`.
fn fill(text: &str, width: usize) -> String {
    wrap_lines(text, width).join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunks(s: &str) -> Vec<String> {
        split_chunks(&munge(s)).into_iter().map(|c| c.into_iter().collect()).collect()
    }

    #[test]
    fn chunks_match_pythons_docstring_example() {
        // TextWrapper._split's own docstring
        assert_eq!(
            chunks("Look, goof-ball -- use the -b option!"),
            ["Look,", " ", "goof-", "ball", " ", "--", " ", "use", " ", "the", " ", "-b", " ", "option!"]
        );
    }

    #[test]
    fn chunks_match_python_on_hyphens_and_dashes() {
        // Python: TextWrapper()._split(...)
        assert_eq!(chunks("a-b-c long-word-here x--y 12-34 ab--"), [
            "a-b-c", " ", "long-", "word-", "here", " ", "x", "--", "y", " ", "12-34", " ", "ab--"
        ]);
        assert_eq!(chunks("\tx\u{a0}y  z"), ["        ", "x\u{a0}y", "  ", "z"]);
    }

    #[test]
    fn fill_matches_python() {
        // Python: textwrap.fill(s, width=w)
        assert_eq!(fill("  lead  and trail  ", 10), "  lead\nand trail");
        assert_eq!(fill("abcdefghijklmnop", 5), "abcde\nfghij\nklmno\np");
        assert_eq!(fill("super-cali-fragilistic", 8), "super-\ncali-fra\ngilistic");
        assert_eq!(fill("x ---------- y", 4), "x --\n----\n----\ny");
    }

    #[test]
    fn money_rounds_half_to_even_like_python() {
        // Python: f"{0.125:.2f}", f"{0.375:.2f}", f"{1.005:.2f}"
        assert_eq!(format!("{:.2}", 0.125), "0.12");
        assert_eq!(format!("{:.2}", 0.375), "0.38");
        assert_eq!(format!("{:.2}", 1.005), "1.00");
    }

    #[test]
    fn slices_like_python() {
        let c: Vec<char> = "abcdef".chars().collect();
        assert_eq!(py_slice(&c, Some(-0), None), &c[..]);
        assert_eq!(py_slice(&c, Some(-2), None), &c[4..]);
        assert_eq!(py_slice(&c, Some(2), None), &c[2..]);
        assert_eq!(py_slice(&c, None, Some(10)), &c[..]);
    }
}
