//! One entry in the Watch's feed, as policy rather than as a widget.
//!
//! Port of the retired Python build's `watchrow.py`.
//!
//! An [`EventRow`] is what a Watch entry *is* before anything draws it: one Feed
//! Event, or one **Change Run** of them (CONTEXT.md → Change Run), holding the
//! rules that decide what the entry contains — which later event it admits, how
//! the two witnesses fold, where the collapsed window sits, how many characters
//! the typing animation still owes, how a **Call**'s input decomposes into body
//! rows, and whether there is anything to disclose at all.
//!
//! Plain data and `String`s by design, one layer further out than the stream
//! (ADR 0004 § the stream/UI boundary): no ratatui, no crossterm. Nothing here
//! measures a cell, picks a style or knows a terminal width — the numbers it
//! produces are counts of *lines* and *characters* in the text the log and git
//! supplied. The widget in `watchui` holds one of these and renders it, so the
//! policy is table-testable against Feed Events alone.
//!
//! The division of labour: this module owns the *content* of an entry and
//! `watchui` owns its *appearance*. The collapsed window's bounds are here and
//! the syntax highlighting inside it is there; the animation's character budget
//! is here and the clock driving it is there; a Call's body rows are here and
//! their columns are there.

use std::collections::HashSet;

use chrono::TimeDelta;
use serde_json::{Map, Value};

use crate::toolcalls;
use crate::watchstream::FeedEvent;

/// Animated window into a large block; the rest collapses.
pub const HEAD_LINES: usize = 12;
/// Removed-text lines shown collapsed.
pub const REMOVED_LINES: usize = 4;
/// Chars of a Call's argument the header carries; past this it clips and the
/// body holds the rest.
pub const CALL_HEAD_LIMIT: usize = 100;
/// Seconds: recency younger than this reads as live. It lives here rather than
/// in the UI because [`RUN_WINDOW`] *is* it, and one constant with two readers
/// beats two that must be kept equal.
pub const FRESH: i64 = 30;
/// A Change Run stops absorbing this long after it was born (ADR 0004 § the
/// Change Run), so sustained work on one file still produces rows and a run's
/// displayed time can never be staler than this. Deliberately [`FRESH`]: the
/// same threshold the header already uses to mean "recent" should mean it here
/// too. (`chrono::TimeDelta` is Python's `timedelta`; `RUN_WINDOW.num_seconds()`
/// is its `total_seconds()`.)
pub const RUN_WINDOW: TimeDelta = TimeDelta::seconds(FRESH);

/// One Call body row: `(dotted/indexed path or None, text)`.
pub type CallRow = (Option<String>, String);

/// One feed entry's content: a Feed Event, plus whatever its Change Run
/// absorbed.
///
/// Constructed from the event and then *evolved* by [`EventRow::absorb`]; every
/// derived figure is recomputed there, so a reader of this object never has to
/// know which order things happened in. All fields are `pub` because the widget
/// reads them directly, as in Python; only this module should write them.
#[derive(Debug, Clone)]
pub struct EventRow {
    pub event: FeedEvent,
    /// Change Run state. `calls` holds the *tool call* ids folded in, so one
    /// MultiEdit counts once however many hunks it emitted; `contributions`
    /// counts the events, which is what decides where the window sits. Only its
    /// length reaches output, so an unordered `HashSet` is safe.
    pub calls: HashSet<String>,
    pub contributions: usize,
    /// The body as raw lines: counting, window bounds and the char budget all
    /// work off these, so none of them pays for highlighting.
    pub added_raw: Vec<String>,
    pub removed_raw: Vec<String>,
    /// A Call's body: the input entire, as `(path, text)` rows. Bash keeps its
    /// own reading — the command's lines lead (`shell_rows` of them, shell-lexed
    /// by the caller), and its remaining keys follow as ordinary rows, so no tool
    /// is silently carved out of "the body is the input" (ADR 0004 § Calls).
    pub shell_rows: usize,
    pub call_rows: Vec<CallRow>,
    /// The collapsed window into the body, in line indices.
    pub win_start: usize,
    pub win_end: usize,
    pub lines_above: usize,
    pub lines_below: usize,
    /// The animation's char budget. `shown_chars` is `f64` because a frame's
    /// budget is fractional (Python's int silently becomes a float in
    /// `advance`); the other two are whole counts of code points.
    pub total_chars: usize,
    pub shown_chars: f64,
    pub frozen_chars: usize,
}

impl EventRow {
    pub fn new(event: FeedEvent) -> Self {
        let calls: HashSet<String> = match event.tool_id.as_deref() {
            Some(id) if !id.is_empty() => HashSet::from([id.to_string()]),
            _ => HashSet::new(),
        };
        let is_file = event.kind == "file";
        let added_raw = if is_file { split_lines_nl(&event.added) } else { Vec::new() };
        let removed_raw = if is_file { split_lines_nl(&event.removed) } else { Vec::new() };
        let mut shell_rows = 0;
        let mut call_rows: Vec<CallRow> = Vec::new();
        if event.kind == "call" {
            // `dict(event.tool_input or {})`, then `rest.pop("command")` for Bash.
            // Rebuilt by filtering rather than `Map::remove`, which under
            // `preserve_order` is a swap-remove and would reorder the keys.
            let mut rest: Map<String, Value> = event.tool_input.clone().unwrap_or_default();
            if let Some(command) = &event.command {
                let mut lines = py_splitlines(command);
                if lines.is_empty() {
                    lines.push(String::new());
                }
                shell_rows = lines.len();
                call_rows = lines.into_iter().map(|ln| (None, ln)).collect();
                rest = rest.into_iter().filter(|(k, _)| k != "command").collect();
            }
            call_rows.extend(toolcalls::input_rows(&Value::Object(rest)));
        }
        let mut row = EventRow {
            event,
            calls,
            contributions: 1,
            added_raw,
            removed_raw,
            shell_rows,
            call_rows,
            win_start: 0,
            win_end: 0,
            lines_above: 0,
            lines_below: 0,
            total_chars: 0,
            shown_chars: 0.0,
            frozen_chars: 0,
        };
        let n = row.added_raw.len();
        row.reflow(n);
        row
    }

    // -- the Change Run -------------------------------------------------------

    /// Does `ev` continue this row's Change Run (ADR 0004 § the Change Run)?
    ///
    /// Strict adjacency: the caller only ever asks the *tail* row, so a run
    /// grows at the bottom of the feed and never rewrites a row above the
    /// reader. Any other event between two same-file events has already closed
    /// the run by the time this is asked.
    ///
    /// The witness must match — a Session's claim and git's observation are
    /// different kinds of statement and never merge — as must the backfill side
    /// of the launch boundary, so a live event cannot grow a replayed block
    /// across the rule that separates them. [`RUN_WINDOW`] closes a run that
    /// would otherwise absorb a long burst forever, which is what keeps the feed
    /// producing rows while the agent works and bounds how stale the run's
    /// displayed timestamp can be.
    pub fn absorbs(&self, ev: &FeedEvent) -> bool {
        let e = &self.event;
        e.kind == "file"
            && ev.kind == "file"
            && ev.path == e.path
            && ev.session_id == e.session_id
            && ev.restates == e.restates
            && ev.backfill == e.backfill
            && ev.when - e.when <= RUN_WINDOW
    }

    /// Fold `ev` into this Change Run.
    ///
    /// Two shapes, one per witness. A Session claims hunks, which *accumulate*:
    /// the body grows and the new text types in from where the last one stopped.
    /// The git watcher states the whole delta of the path, which *supersedes*:
    /// the body is replaced and lands instantly, because re-typing rows already
    /// on screen every poll is a flicker, not an animation.
    ///
    /// `when`, `change` and the gap gutter stay as the run was born with them —
    /// rows must not rewrite themselves under a reader — and [`RUN_WINDOW`] is
    /// what bounds the resulting staleness.
    pub fn absorb(&mut self, ev: &FeedEvent, animate: bool) {
        let e = &mut self.event;
        if let Some(id) = ev.tool_id.as_deref().filter(|s| !s.is_empty()) {
            self.calls.insert(id.to_string());
        }
        let fresh = if ev.restates {
            e.added = ev.added.clone();
            e.removed = ev.removed.clone();
            0
        } else {
            e.added = join_nonempty(&e.added, &ev.added);
            e.removed = join_nonempty(&e.removed, &ev.removed);
            if ev.added.is_empty() { 0 } else { ev.added.split('\n').count() }
        };
        self.added_raw = split_lines_nl(&e.added);
        self.removed_raw = split_lines_nl(&e.removed);
        self.contributions += 1;
        self.reflow(fresh);
        if animate && fresh > 0 {
            self.shown_chars = self.frozen_chars as f64;
        }
    }

    // -- the collapsed window -------------------------------------------------

    /// Recompute the collapsed window and the animation's char budget.
    ///
    /// The window sits where the news is (ADR 0004 § the Change Run). An
    /// accumulating run is chronological, so once it holds more than one
    /// contribution it shows its *tail* — otherwise the newest hunk, the one you
    /// are watching for, would be the one hidden behind the line count. A lone
    /// event and a restating witness both show their *head*: a single hunk reads
    /// top-down, and a cumulative body is a file-ordered snapshot with no newest
    /// end at all.
    ///
    /// `fresh_lines` is how many added lines arrived in the contribution being
    /// reflowed for. Everything ahead of them in the window is already on screen,
    /// and becomes the frozen head that must not re-type.
    fn reflow(&mut self, fresh_lines: usize) {
        let len = self.added_raw.len();
        let tail = self.contributions > 1 && !self.event.restates;
        self.win_start = if tail { len.saturating_sub(HEAD_LINES) } else { 0 };
        self.win_end = len.min(self.win_start + HEAD_LINES);
        let win = &self.added_raw[self.win_start..self.win_end];
        self.lines_above = self.win_start;
        self.lines_below = len - self.win_end;
        // `len` counts code points, as Python's does; each line pays one for its newline
        let cost = |s: &String| s.chars().count() + 1;
        self.total_chars = if win.is_empty() { 0 } else { win.iter().map(cost).sum::<usize>() - 1 };
        let n_fresh = fresh_lines.min(win.len());
        let frozen: usize = win[..win.len() - n_fresh].iter().map(cost).sum();
        self.frozen_chars = frozen.min(self.total_chars);
        self.shown_chars = self.total_chars as f64; // instant by default; the UI may lower it
    }

    /// The added lines a collapsed body shows, unhighlighted.
    pub fn added_window(&self) -> &[String] {
        &self.added_raw[self.win_start..self.win_end]
    }

    /// The removed lines a collapsed body shows. Removed text has no window that
    /// moves: it is the text that *was* there, so the head of it is always the
    /// readable part.
    pub fn removed_head(&self) -> &[String] {
        &self.removed_raw[..self.removed_raw.len().min(REMOVED_LINES)]
    }

    /// Removed lines a collapsed body counts rather than shows.
    pub fn removed_hidden(&self) -> usize {
        self.removed_raw.len().saturating_sub(REMOVED_LINES)
    }

    // -- disclosure -----------------------------------------------------------

    /// `▸ N lines` for a collapsed file body — the whole body's line count — or
    /// `None` when the collapsed rendering already showed all of it.
    ///
    /// The count describes the body beneath it (ADR 0004 § the Change Run: the
    /// header always describes its own body), so it counts both sides of the
    /// change and compares against what the collapsed window plus the removed
    /// head actually put on screen.
    pub fn disclosure_lines(&self) -> Option<usize> {
        let body = self.added_raw.len() + self.removed_raw.len();
        let shown = self.removed_head().len() + (self.win_end - self.win_start);
        (body > shown).then_some(body)
    }

    /// Does this Call hold more than its header row showed? One scalar the
    /// header carried whole is not more — and saying so is the point: a Call
    /// used to advertise nothing either way, so a row with nothing to open was
    /// indistinguishable from one that simply refused to open (ADR 0004 § Calls).
    pub fn call_expandable(&self) -> bool {
        let rows = &self.call_rows;
        if rows.len() > 1 {
            return true;
        }
        rows.first().is_some_and(|r| r.1.chars().count() > CALL_HEAD_LIMIT)
    }

    /// Is there a body to open at all?
    ///
    /// What bare `enter` needs in order to pick the newest entry that will
    /// actually answer it. A file entry qualifies on *hidden added lines* alone:
    /// [`disclosure_lines`](Self::disclosure_lines) is the header's promise about
    /// the whole body, while this is the question of whether expanding reveals
    /// text the collapsed rendering withheld.
    ///
    /// A prompt is not answered here — whether its chapter rule truncated the
    /// text is a question about the rendered width, so it stays with the
    /// renderer.
    pub fn expandable(&self) -> bool {
        let e = &self.event;
        match e.kind.as_str() {
            "call" => self.call_expandable(),
            "commit" => !e.files.is_empty(),
            _ => self.lines_above > 0 || self.lines_below > 0,
        }
    }

    // -- the animation's character budget ---------------------------------------

    /// Is there text in the window still owed to the screen?
    pub fn animating(&self) -> bool {
        self.shown_chars < self.total_chars as f64
    }

    pub fn pending_chars(&self) -> f64 {
        (self.total_chars as f64 - self.shown_chars).max(0.0)
    }

    /// Type up to `chars` more of the window; returns what was spent, so a
    /// frame's budget can be shared across the queue without the caller
    /// recomputing what was owed.
    pub fn advance(&mut self, chars: f64) -> f64 {
        let step = self.pending_chars().min(chars);
        self.shown_chars += step;
        step
    }

    /// Type this window from nothing — a freshly arrived live block.
    pub fn rewind(&mut self) {
        self.shown_chars = 0.0;
    }

    /// Land the whole window at once. The staleness bound, `G`, and expanding
    /// all end here: motion may never outlive the data, so finishing instantly
    /// is always allowed (ADR 0004 § Motion never outlives the data).
    pub fn snap(&mut self) {
        self.shown_chars = self.total_chars as f64;
    }
}

/// `s.split("\n") if s else []` — the empty string has no lines (not one empty
/// line), which is what a missing body means.
fn split_lines_nl(s: &str) -> Vec<String> {
    if s.is_empty() {
        Vec::new()
    } else {
        s.split('\n').map(str::to_string).collect()
    }
}

/// `"\n".join(p for p in (a, b) if p)`
fn join_nonempty(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (false, false) => format!("{a}\n{b}"),
        (false, true) => a.to_string(),
        (true, _) => b.to_string(),
    }
}

/// Python's `str.splitlines()`: breaks at `\n \r \r\n \v \f \x1c \x1d \x1e \x85
/// U+2028 U+2029`, terminators dropped, no trailing empty line. A private twin
/// of the one in `toolcalls`.
fn py_splitlines(s: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => lines.push(std::mem::take(&mut cur)),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut cur));
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}
