//! The Watch UI: a terminal app over the watchstream Feed Events
//! (ADR 0004 § the stream/UI boundary).
//!
//! Port of the retired Python build's `watchui.py` — a rewrite of the Textual shell on
//! `ratatui` + `crossterm`, with the same behaviour and the same rendered rows.
//! This is the only module that imports ratatui/crossterm — and it draws feed
//! entries rather than deciding what they hold: an entry's content is
//! [`watchrow::EventRow`], on the terminal-free side of the boundary with the
//! stream (ADR 0004 § the stream/UI boundary). Layout and colour follow the
//! "Watch Redesigned" specs (pass 1: layout; pass 2: colour): prompts are
//! chapter rules, the clock is a gap gutter, sessions get a lane (digit + bar),
//! and every colour is a role from `theme` with a glyph or attribute carrier
//! that survives NO_COLOR. Diff bodies are the one saturated register:
//! per-token monokai at full strength on added and removed lines alike,
//! backfilled or live — the foreground never carries change-semantics. Those
//! live in the ±gutter and, on removed rows only, in a faint background wash
//! that restates it (ADR 0004 § the removed-row field); otherwise backgrounds
//! are reserved for the header/status bands. The feed's surface is never
//! repainted under an event — selection marks the session lane, not the body
//! (ADR 0004 § selection in the lane), so a diff reads the same selected or not.
//!
//! Body lines fold by default and header lines clip (ADR 0004 § fold, don't
//! clip): the feed's own prose about an event may be shortened, the code it is
//! quoting may not. The folding is done here, row by row, so a continuation row
//! still carries the gap gutter and the session lane.
//!
//! The typing animation is presentation-only under a hard staleness bound: the
//! display may lag the log by at most [`STALENESS_BOUND`] seconds — typing
//! speed compresses (down to instant landing) to honour it. Delight never
//! outranks truth (CONTEXT.md → Watch; ADR 0004 § Motion never outlives the
//! data).
//!
//! # Shape (Elm-style update/view split)
//!
//! Textual's widgets, bindings and CSS become one plain struct, [`WatchApp`],
//! driven by explicit messages: [`WatchApp::handle_key`],
//! [`WatchApp::handle_mouse`], [`WatchApp::tick`] (the three Textual
//! intervals), [`WatchApp::resize`] and the focus pair are the *update* half —
//! they mutate state and nothing else — and [`WatchApp::draw`] is the *view*
//! half, a pure projection of that state onto a `ratatui::Frame`. Because
//! neither half touches a terminal, every state transition and every rendered
//! row is testable against `ratatui::backend::TestBackend` with an injected
//! [`WatchStream`] and injected clocks; only [`run`] (raw mode, alternate
//! screen, event polling, a panic-safe restore) touches the real terminal.
//!
//! There are no modal states: no pause, no buffering. Scrolling back holds the
//! *view* still (Textual's released anchor, ported in [`WatchApp::scroll_to`]);
//! the stream is polled and every event is added at once whatever the view is
//! doing.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeDelta, Utc};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier, Style as RStyle};
use ratatui::text::{Line, Span as RSpan};
use ratatui::Frame;

use crate::clock as wall;
use crate::diffrows::{self, lexed_command, styled_lines, Overflow, RowLayout, Text};
use crate::theme::{Color, Depth, Style, Theme};
use crate::transcript;
// The row model, and the two of its constants this module also reads: FRESH
// (recency younger than this reads in live-green) because a Change Run's
// window *is* it, and CALL_HEAD_LIMIT because a Call's body threshold *is* its
// header's. One constant with two readers, not two kept equal by hand
// (ADR 0004 § the stream/UI boundary).
use crate::watchrow::{EventRow, CALL_HEAD_LIMIT, FRESH};
use crate::watchstream::{Clock, FeedEvent, LiveSessionInfo, Monotonic, WatchStream};

/// seconds between stream polls
pub const POLL_INTERVAL: f64 = 0.25;
/// animation frames per second
pub const FPS: f64 = 30.0;
/// max seconds the display may lag the log
pub const STALENESS_BOUND: f64 = 2.5;
/// chars/sec at rest — the leisurely default
pub const BASE_SPEED: f64 = 160.0;
pub const SPEED_MIN: f64 = 40.0;
pub const SPEED_MAX: f64 = 2000.0;
/// beyond this, blocks land instantly (flash, no typing)
pub const SNAP_SPEED: f64 = 8000.0;
/// commit's file list shown collapsed; rest counted
pub const COMMIT_FILE_LINES: usize = 6;
/// feed cap; oldest events beyond it are dropped
pub const MAX_EVENTS: usize = 500;
/// extra events tolerated while reading scrollback
pub const TRIM_SLACK: usize = 200;
/// gaps below this many seconds stay quiet
pub const GAP_SHOW: f64 = 5.0;
/// header activity strip: 8 cells, one minute each
pub const STRIP_CELLS: usize = 8;
pub const STRIP_BLOCKS: &str = "▁▂▃▄▅▆▇█";
/// below this width: strips, briefs, hint labels drop
pub const NARROW: i64 = 100;
/// Activity State spinner frames
pub const SPIN: &str = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";
/// spinner frame rate — wall-clock driven, so an ad-hoc status refresh can't
/// jitter it; matched to 1/POLL_INTERVAL so no frame is skipped
pub const SPIN_FPS: f64 = 4.0;
/// frozen spinner: nothing appended for FRESH seconds
pub const SPIN_STALL: &str = "⠿";
/// acting sessions named in the footer; rest counted
pub const ACTS_SHOWN: usize = 3;
/// cells left of a body line's first character
pub const CODE_COL: usize = 16;
/// ditto, for an expanded prompt's own text
pub const PROMPT_COL: i64 = 12;
/// seconds after the terminal regains focus in which a click is read as the
/// window gesture, not a feed one
pub const REFOCUS_GRACE: f64 = 0.35;
/// the left rail: gap gutter + session lane + its space. An event's spine, on
/// every row it occupies — and so the handle that stays reachable in an open
/// body
pub const RAIL_COLS: u16 = 9;
/// Textual's `App.scroll_sensitivity_y`: rows one wheel notch scrolls.
const WHEEL_ROWS: i64 = 2;
/// Textual's double-click window (`App.CLICK_CHAIN_TIME_THRESHOLD`).
const CLICK_CHAIN: f64 = 0.5;
/// How long a `notify` toast stays (Textual's default timeout).
const NOTICE_SECONDS: f64 = 5.0;

// ── small Python twins ─────────────────────────────────────────────────────

/// Python `str.isspace` (Unicode White_Space plus U+001C..U+001F).
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `" ".join(s.split())`
fn squash(s: &str) -> String {
    s.split(py_isspace).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Python `str.splitlines()` (terminators dropped, no trailing empty line).
fn py_splitlines(s: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}' => {
                lines.push(std::mem::take(&mut cur))
            }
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

fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// `s.split("\n")` counted, Python-style (an empty string is one piece).
fn nl_pieces(s: &str) -> i64 {
    s.split('\n').count() as i64
}

fn hm(when: DateTime<Utc>) -> String {
    when.with_timezone(&Local).format("%H:%M").to_string()
}

fn hms(when: DateTime<Utc>) -> String {
    when.with_timezone(&Local).format("%H:%M:%S").to_string()
}

/// Python's `int(td.total_seconds())`: truncation toward zero.
fn secs(td: TimeDelta) -> i64 {
    let ms = td.num_microseconds().unwrap_or(i64::MAX) as f64 / 1e6;
    ms.trunc() as i64
}

fn secs_f(td: TimeDelta) -> f64 {
    td.num_microseconds().unwrap_or(i64::MAX) as f64 / 1e6
}

fn ago(when: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let s = secs(now - when).max(0);
    if s < 60 {
        return format!("{s}s ago");
    }
    if s < 3600 {
        return format!("{}m ago", s / 60);
    }
    format!("{}h{:02}m ago", s / 3600, (s % 3600) / 60)
}

/// A bare compact duration — `ago` without the "ago", for an Activity State
/// that is still running rather than something that already happened.
fn dur(seconds: f64) -> String {
    let s = (seconds.trunc() as i64).max(0);
    if s < 60 {
        return format!("{s}s");
    }
    if s < 3600 {
        return format!("{}m", s / 60);
    }
    format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
}

/// One line of at most `limit` characters, whitespace squashed.
fn one_line(s: &str, limit: i64) -> String {
    let s = squash(s);
    if char_len(&s) as i64 > limit {
        let keep = (limit - 1).max(0) as usize;
        let mut out: String = s.chars().take(keep).collect();
        out.push('…');
        out
    } else {
        s
    }
}

/// A Live window back in the spelling it was typed in (`2h`, `45m`).
fn window(td: TimeDelta) -> String {
    let s = secs(td);
    for (size, unit) in [(604800, "w"), (86400, "d"), (3600, "h")] {
        if s % size == 0 {
            return format!("{}{unit}", s / size);
        }
    }
    format!("{}m", (s / 60).max(1))
}

fn elapsed(seconds: f64, wide: bool) -> String {
    let s = seconds.trunc() as i64;
    if wide {
        return format!("{:02}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60);
    }
    if s < 5400 {
        format!("{}m", s / 60)
    } else {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    }
}

fn plain(s: &str) -> Text {
    Text::plain_text(s)
}

fn styled(s: &str, style: Style) -> Text {
    Text::new(s, style)
}

/// A Text's console lines: `plain.split("\n")`, styles kept.
pub fn text_lines(text: &Text) -> Vec<Text> {
    let hits: Vec<usize> = text
        .plain()
        .chars()
        .enumerate()
        .filter(|(_, c)| *c == '\n')
        .map(|(i, _)| i)
        .collect();
    if hits.is_empty() {
        return vec![text.clone()];
    }
    let offsets: Vec<usize> = hits.iter().flat_map(|&i| [i, i + 1]).collect();
    text.divide(&offsets).into_iter().step_by(2).collect()
}

// ── EventWidget ─────────────────────────────────────────────────────────────

/// (path, change, added lines, removed lines) per file of a commit.
type CommitLines = Vec<(String, String, Vec<Text>, Vec<Text>)>;

/// One Feed Event — or one Change Run of them: a header line behind the gap
/// gutter and session lane, plus (for files, commits, prompts, Calls) an
/// optional body. File events own a typed-animation body; commits expand in
/// two steps — header → file list → every file's diff.
///
/// A file widget is not fixed at one event. Consecutive file events for the
/// same path and the same witness are folded into it as a **Change Run** (ADR
/// 0004 § the Change Run), so one file being worked on reads as one entry that
/// evolves rather than a row per tool call or per git poll.
///
/// What the entry *contains* is not this type's business: the [`EventRow`] it
/// holds owns admission, folding, the collapsed window, the animation's
/// character budget, a Call's body rows and the disclosure rule, all of it
/// terminal-free and table-testable (ADR 0004 § the stream/UI boundary). This
/// widget owns only how those are drawn — highlighting, columns, glyphs, and
/// the row's width.
#[derive(Debug, Clone)]
pub struct EventWidget {
    /// identity within the feed (Python compares widgets by object identity)
    pub id: u64,
    pub row: EventRow,
    pub t: Theme,
    /// stable session lane number, 0 = none
    pub num: usize,
    /// files/prompts/Calls: 0|1 · commits: 0|1|2
    pub expand_level: u8,
    /// app-wide; the app syncs it on every refresh
    pub wrap: bool,
    pub call_ok: Option<bool>,
    /// set by the app (visible-chain gap)
    pub gap_seconds: Option<f64>,
    /// digit vs bar — set by the app
    pub lane_head: bool,
    /// Textual's `selected` CSS class
    pub selected: bool,
    /// Textual's `display`: hidden by a session filter
    pub display: bool,
    lexed: HashMap<String, Vec<Text>>,
    // commit diffs are highlighted lazily: a commit can carry many files, and
    // lexing them all at mount time would stall the feed for a body nobody has
    // asked to see yet
    commit_lines: Option<CommitLines>,
    /// what the last refresh drew (Textual's `Static.update`)
    rendered: Text,
    height: usize,
}

impl EventWidget {
    // backfill is *not* faded: replayed code must read as clearly as live code.
    // The boundary rule and the missing animation carry the distinction
    // instead of a wash that muddies every monokai token.
    pub fn new(event: FeedEvent, theme: Theme, num: usize) -> EventWidget {
        EventWidget {
            id: 0,
            row: EventRow::new(event),
            t: theme,
            num,
            expand_level: 0,
            wrap: true,
            call_ok: None,
            gap_seconds: None,
            lane_head: true,
            selected: false,
            display: true,
            lexed: HashMap::new(),
            commit_lines: None,
            rendered: Text::default(),
            height: 1,
        }
    }

    /// The event this entry was born from (its body grows as the run absorbs).
    pub fn event(&self) -> &FeedEvent {
        &self.row.event
    }

    pub fn expanded(&self) -> bool {
        self.expand_level > 0
    }

    /// A chapter (prompt) carries one blank row above its rule.
    fn margin_top(&self) -> usize {
        usize::from(self.event().kind == "prompt")
    }

    /// The rows the last refresh drew.
    pub fn rendered(&self) -> &Text {
        &self.rendered
    }

    // -- the Change Run -------------------------------------------------------

    /// Does `ev` continue this widget's Change Run? The row decides (ADR 0004 §
    /// the Change Run); the widget only ever asks about its own.
    pub fn absorbs(&self, ev: &FeedEvent) -> bool {
        self.row.absorbs(ev)
    }

    /// Fold `ev` into this Change Run, and drop the highlighting of a body that
    /// just changed. The fold itself is the row's ([`EventRow::absorb`]); what
    /// belongs here is the cache of `Text` built from it.
    pub fn absorb(&mut self, ev: &FeedEvent, animate: bool) {
        self.row.absorb(ev, animate);
        self.lexed.clear();
    }

    // -- body construction ----------------------------------------------------

    /// Highlight a slice of the body, cached under `key` until it changes.
    ///
    /// Highlighting is linear in the text, so nothing may lex more than it
    /// renders. A restating Change Run replaces its whole body on every git
    /// poll, and a collapsed body only ever shows a dozen lines of it — lexing
    /// the whole thing each time would cost tens of milliseconds inside the
    /// animation loop. The full body is lexed only when the reader expands it,
    /// the same laziness a commit's per-file diffs already use.
    ///
    /// A window is therefore highlighted *in isolation*, which is already true
    /// of every session-claimed event (a hunk is not a whole file): a construct
    /// that opens above the window can read differently than it does expanded,
    /// and the expanded body is the authoritative rendering.
    fn lex(&mut self, key: String, raw: &[String]) -> Vec<Text> {
        if let Some(hit) = self.lexed.get(&key) {
            return hit.clone();
        }
        let hit = if raw.is_empty() {
            Vec::new()
        } else {
            styled_lines(&raw.join("\n"), self.row.event.path.as_deref(), self.t.depth == Depth::None)
        };
        self.lexed.insert(key, hit.clone());
        hit
    }

    /// The whole added body, highlighted — the expanded reading.
    fn added_lines(&mut self) -> Vec<Text> {
        let raw = self.row.added_raw.clone();
        self.lex("added".into(), &raw)
    }

    /// The whole removed body, highlighted — the expanded reading.
    fn removed_lines(&mut self) -> Vec<Text> {
        let raw = self.row.removed_raw.clone();
        self.lex("removed".into(), &raw)
    }

    /// The removed lines a collapsed body shows, highlighted.
    fn removed_head(&mut self) -> Vec<Text> {
        let raw = self.row.removed_head().to_vec();
        self.lex("removed_head".into(), &raw)
    }

    /// The added lines a collapsed body shows, highlighted. Where that window
    /// sits is the row's decision (ADR 0004 § the Change Run).
    fn window_lines(&mut self) -> Vec<Text> {
        let raw = self.row.added_window().to_vec();
        let key = format!("win:{}:{}", self.row.win_start, self.row.win_end);
        self.lex(key, &raw)
    }

    /// (path, change, added lines, removed lines) per file of a commit,
    /// syntax-highlighted on first use and cached thereafter.
    fn commit_lines(&mut self) -> CommitLines {
        if self.commit_lines.is_none() {
            let no_color = self.t.depth == Depth::None;
            let lines = self
                .row
                .event
                .files
                .iter()
                .map(|f| {
                    let lex = |s: &str| if s.is_empty() { Vec::new() } else { styled_lines(s, Some(&f.path), no_color) };
                    (f.path.clone(), f.change.clone(), lex(&f.added), lex(&f.removed))
                })
                .collect();
            self.commit_lines = Some(lines);
        }
        self.commit_lines.clone().unwrap_or_default()
    }

    // -- the left columns -----------------------------------------------------

    /// Cols 1–6: the gap gutter. Quiet below GAP_SHOW; second-gaps faint,
    /// minute-gaps muted — the least-read text is the least-visible text.
    /// Chapters leave it blank: their rule carries the absolute time.
    fn gap_cell(&self) -> Text {
        let t = &self.t;
        let gap = match self.gap_seconds {
            Some(g) if self.event().kind != "prompt" && g >= GAP_SHOW => g,
            _ => return plain(&" ".repeat(6)),
        };
        let s = gap.trunc() as i64;
        if s < 60 {
            return styled(&format!("{:>5} ", format!("+{s}s")), t.style("faint"));
        }
        let m = s / 60;
        let label = if m < 60 { format!("+{m}m") } else { format!("+{}h", m / 60) };
        styled(&format!("{label:>5} "), t.style("muted"))
    }

    /// Cols 7–8: the session lane. Digit at run start, then a bar; git-only
    /// rows get ·· — the digit, not the hue, is the NO_COLOR carrier.
    ///
    /// The lane is also where selection lives (ADR 0004 § selection in the
    /// lane): on the selected event the bar column — col 8, one cell — carries
    /// the selection band on every row of the block, and the bar thickens from
    /// `▏` to `▎`. Both are left-aligned eighth-blocks, so the line grows in
    /// place: a selection that moved the lane sideways would make the spine of
    /// the feed jump.
    fn lane_cell(&self, head: bool) -> Text {
        let t = &self.t;
        let sel = self.selected;
        let mut cell = Text::default();
        let num = self.num as i64;
        let mut bar;
        if self.event().session_id.is_none() {
            cell.append("·", t.style("faint"));
            bar = styled(if head { "·" } else { " " }, t.style("faint"));
        } else {
            if head && (1..=9).contains(&self.num) {
                cell.append(&self.num.to_string(), t.session(num, true));
            } else {
                cell.append(" ", Style::null());
            }
            bar = styled(if sel { "▎" } else { "▏" }, t.session(num, sel));
        }
        if sel {
            let band = t.background("selection").unwrap_or(Style { reverse: Some(true), ..Style::default() });
            bar.stylize(band, 0, None);
        }
        cell.append_text(&bar);
        cell
    }

    fn prefix(&self, first: bool) -> Text {
        let mut p = if first { self.gap_cell() } else { plain(&" ".repeat(6)) };
        p.append_text(&self.lane_cell(first && self.lane_head));
        p.append(" ", Style::null());
        p
    }

    // -- header content -------------------------------------------------------

    /// (header content from the mark column on, right-edge disclosure).
    ///
    /// `width` is the row budget: a Call sizes its argument against what the
    /// verdict and the disclosure marker have already claimed.
    fn header(&self, width: i64) -> (Text, Option<Text>) {
        let (e, t) = (self.event(), &self.t);
        let mut out = Text::default();
        let mut right: Option<Text> = None;
        match e.kind.as_str() {
            "file" => {
                let row = &self.row;
                let (plus, minus) = (row.added_raw.len() as i64, row.removed_raw.len() as i64);
                if e.session_id.is_none() {
                    // git is the only witness — a claim gap
                    out.append("~", t.style_with("claim", true, false));
                } else {
                    out.append("✎", t.style("file"));
                }
                out.append("  ", Style::null());
                out.append_text(&diffrows::path_text(t, e.path.as_deref().unwrap_or("?")));
                out.append(&format!("  {}  ", e.change.as_deref().unwrap_or("None")), t.style("muted"));
                out.append_text(&diffrows::counts(t, plus, minus));
                // A Change Run that folded several tool calls says so: the
                // counts are a sum, and ×N is what answers "why is this bigger
                // than one edit?". Only on a claimed run — on a restating one,
                // N would be the number of git polls that happened to catch the
                // file, which is a fact about GIT_POLL_INTERVAL and not about
                // the agent (ADR 0004 § the Change Run).
                if !e.restates && row.calls.len() > 1 {
                    out.append(&format!("  ×{}", row.calls.len()), t.style("muted"));
                }
                if e.session_id.is_none() {
                    out.append("  ~unattributed", t.style("claim"));
                }
                if self.expanded() {
                    right = Some(styled("▾ ", t.style("primary")));
                } else if let Some(hidden) = row.disclosure_lines() {
                    right = Some(styled(&format!("▸ {hidden} lines "), t.style("faint")));
                }
            }
            "call" => {
                // One kind, one glyph: `⏺` says *a call happened* and the text
                // says which. Bash is the tool whose argument is a shell
                // command, so it keeps `$` and shell lexing; every other tool
                // shows its name and its input digest (ADR 0004 § Calls).
                // A Call advertises its body like every other expandable event
                // — `▸ N lines` beside a file event, `▸ N files` beside a
                // commit. Its absence is load-bearing: no marker means the
                // header already showed the whole request.
                //
                // Marker and verdict are settled *before* the argument, and the
                // argument is budgeted against what is left: they are the row's
                // two facts, while the argument is the one part with somewhere
                // else to be read in full, so it is the part that yields
                // (ADR 0004 § fold, don't clip).
                if self.row.call_expandable() {
                    let n = self.row.call_rows.len();
                    right = Some(if self.expanded() {
                        styled("▾ ", t.style("primary"))
                    } else {
                        styled(&format!("▸ {n} line{} ", if n != 1 { "s" } else { "" }), t.style("faint"))
                    });
                }
                let verdict = match self.call_ok {
                    Some(true) => Some(("  ✓", "added")),
                    Some(false) => Some(("  ✗", "removed")),
                    None => None,
                };
                let tool = e.tool.as_deref().filter(|s| !s.is_empty()).unwrap_or("tool");
                let lead = 5 + if e.command.is_some() { 0 } else { char_len(tool) as i64 };
                let spent = self.prefix(true).cell_len() as i64
                    + lead
                    + verdict.map_or(0, |v| char_len(v.0) as i64)
                    + right.as_ref().map_or(0, |r| r.cell_len() as i64 + 2);
                let budget = 16.max((CALL_HEAD_LIMIT as i64).min(width - spent));
                out.append("⏺", t.style("muted"));
                if let Some(cmd) = &e.command {
                    out.append("  $ ", t.style("faint"));
                    out.append_text(&lexed_command(&one_line(cmd, budget), t.depth == Depth::None));
                } else {
                    out.append("  ", Style::null());
                    out.append(tool, t.style_with("primary", true, false));
                    if !e.args.is_empty() {
                        out.append("  ", Style::null());
                        out.append(&one_line(&e.args, budget), t.style("muted"));
                    }
                }
                if let Some((glyph, role)) = verdict {
                    out.append(glyph, t.style_with(role, true, false));
                }
            }
            "commit" => {
                out.append("⚑", t.style_with("git", true, false));
                out.append("  ", Style::null());
                out.append("commit ", t.style("git"));
                out.append(&format!("@{}", e.sha.as_deref().unwrap_or("None")), t.style("reference"));
                out.append("  ", Style::null());
                out.append(&one_line(&e.message, 80), t.style("primary"));
                if !e.files.is_empty() {
                    // only when a diff was actually read
                    let plus: i64 = e.files.iter().filter(|f| !f.added.is_empty()).map(|f| nl_pieces(&f.added)).sum();
                    let minus: i64 =
                        e.files.iter().filter(|f| !f.removed.is_empty()).map(|f| nl_pieces(&f.removed)).sum();
                    let n = e.files.len();
                    let s = if n != 1 { "s" } else { "" };
                    out.append(&format!("  {n} file{s} "), t.style("muted"));
                    out.append_text(&diffrows::counts(t, plus, minus));
                    let n_txt = format!("{n} file{s}");
                    right = Some(match self.expand_level {
                        0 => styled(&format!("▸ {n_txt} "), t.style("faint")),
                        1 => styled(&format!("▾ {n_txt} "), t.style("primary")),
                        _ => styled("▾ ", t.style("primary")),
                    });
                }
            }
            "push" => {
                out.append("⇧", t.style_with("git", true, false));
                out.append("  ", Style::null());
                out.append("push ", t.style("git"));
                let (branch, rest) = e.message.split_once("  ").unwrap_or((&e.message, ""));
                out.append(branch, t.style("primary"));
                if !rest.is_empty() {
                    out.append(&format!("  {rest}"), t.style("muted"));
                }
                if let Some(sha) = e.sha.as_deref().filter(|s| !s.is_empty()) {
                    out.append(&format!("  @{sha}"), t.style("reference"));
                }
            }
            "branch" => {
                out.append("⑂", t.style_with("chapter", true, false));
                out.append("  ", Style::null());
                out.append("branch ", t.style("chapter"));
                match e.message.split_once(" → ") {
                    Some((old, new)) => {
                        out.append(old, t.style("primary"));
                        out.append(" → ", t.style("muted"));
                        out.append(new, t.style("primary"));
                    }
                    None => {
                        out.append(&e.message, t.style("primary"));
                    }
                }
            }
            "worktree" => {
                // same glyph and hue as a branch switch: both restructure where
                // the narrative can come from, and both are git facts
                out.append("⑂", t.style_with("chapter", true, false));
                out.append("  ", Style::null());
                out.append("worktree ", t.style("chapter"));
                let (name, rest) = e.message.split_once(' ').unwrap_or((&e.message, ""));
                out.append(name, t.style("primary"));
                if !rest.is_empty() {
                    out.append(&format!(" {rest}"), t.style("muted"));
                }
            }
            "unattributed" => {
                out.append("~", t.style_with("claim", true, false));
                out.append("  ", Style::null());
                out.append(&one_line(&e.message, 80), t.style("primary"));
                out.append("  ~unattributed", t.style("claim"));
                out.append("  (git cannot diff)", t.style("faint"));
            }
            "session" => {
                out.append("●", t.style("address"));
                out.append("  ", Style::null());
                out.append("session ", t.style("muted"));
                out.append(&e.handle().unwrap_or_else(|| "?".into()), t.style("address"));
                out.append(" appeared", t.style("muted"));
                if !e.title.is_empty() {
                    out.append(" — ", t.style("muted"));
                    out.append(&one_line(&e.title, 60), t.style("primary"));
                }
            }
            _ => {
                out.append("·  ", t.style("muted"));
                out.append(&one_line(&e.message, 90), t.style("primary"));
            }
        }
        (out, right)
    }

    /// `── you: prompt ─ handle ────…──── HH:MM ──` across the full row.
    fn chapter_rule(&self, width: i64) -> Text {
        let (e, t) = (self.event(), &self.t);
        let mut line = self.prefix(true);
        line.append("── ", t.style_with("chapter", true, false));
        line.append("you: ", t.style("chapter"));
        let clock = hm(e.when);
        let clen = char_len(&clock) as i64;
        // room = width − prefix − fixed glyphs; keep ≥3 fill dashes
        let fixed = line.cell_len() as i64 + 3 + 8 + 1 + clen + 3 + 3;
        let text = one_line(&e.message, 10.max(width - fixed));
        line.append(&text, t.style_with("primary", true, false));
        line.append(" ─ ", t.style("faint"));
        line.append(&e.handle().unwrap_or_else(|| "········".into()), t.style("address"));
        let fill = 3.max(width - line.cell_len() as i64 - clen - 3 - 2) as usize;
        line.append(&format!(" {} ", "─".repeat(fill)), t.style("faint"));
        line.append(&clock, t.style("muted"));
        line.append(" ──", t.style("faint"));
        line
    }

    // -- rendering --------------------------------------------------------------

    /// Header, then its right-edge marker at the far column.
    ///
    /// A header clips (ADR 0004 § fold, don't clip) — but it clips *itself*,
    /// never its marker. The marker is the row's only statement about whether
    /// a body exists, so the left side yields instead.
    fn rline(mut left: Text, right: Option<Text>, width: i64) -> Text {
        if let Some(right) = right {
            let pad = width - left.cell_len() as i64 - right.cell_len() as i64;
            if pad > 0 {
                left.append(&" ".repeat(pad as usize), Style::null());
            } else {
                left.truncate(0.max(width - right.cell_len() as i64 - 2), Overflow::Ellipsis, false);
                left.append("  ", Style::null());
            }
            left.append_text(&right);
        }
        left
    }

    /// A body line as the rows it occupies — the shared rule (ADR 0004 § fold,
    /// don't clip).
    fn fold(&self, line: &Text, avail: i64) -> Vec<Text> {
        diffrows::fold(&self.t, line, avail, self.wrap, diffrows::WRAP_ROWS)
    }

    /// Everything left of a body line's sign column: the gap gutter and session
    /// lane (cols 1–9), then cols 10–14 of dead space. Its width is what puts
    /// the sign in cols 15–16 and the code at col 17, and it is what the wash
    /// must not reach — an identity hue needs clean surface.
    fn body_gutter(&self) -> Text {
        let mut g = self.prefix(false);
        g.append(&" ".repeat(5), Style::null());
        g
    }

    /// One body line, in the row shape both diff surfaces share.
    ///
    /// The three channels, the wash and its bounds, and the fold all live in
    /// `diffrows::sign_rows` so that the Watch and the Attributed Diff cannot
    /// drift apart — including on the selected event, which paints no band of
    /// its own over the body (ADR 0004 § selection in the lane).
    ///
    /// A continuation row repeats the gutter rather than blanking it (ADR 0004
    /// § fold, don't clip): the lane must not break — an event is one block,
    /// and a rail with holes in it reads as several.
    fn sign_row(&self, out: &mut Text, sign: Option<&str>, code: &Text, width: i64) {
        let gutter = self.body_gutter();
        let layout = RowLayout {
            gutter: &gutter,
            cont_gutter: Some(&gutter),
            width,
            wrap: self.wrap,
            wrap_rows: diffrows::WRAP_ROWS,
        };
        for row in diffrows::sign_rows(&self.t, sign, code, &layout) {
            out.append("\n", Style::null());
            out.append_text(&row);
        }
    }

    /// The collapsed-line count. `above` is for a Change Run showing its tail:
    /// the hidden lines are the run's earlier ones, and a counter under them
    /// would claim they came after.
    fn more_row(&self, out: &mut Text, n: usize, noun: &str, above: bool) {
        out.append("\n", Style::null());
        out.append_text(&self.prefix(false));
        let word = if above { "earlier" } else { "more" };
        out.append(&format!("     … ▸ {n} {word} {noun}"), self.t.style("faint"));
    }

    /// Two shallow levels: the file list (level 1), then every file's diff
    /// (level 2) — same gutter and same highlighting as a live file event; the
    /// only difference is that git, not a session, supplied it.
    pub fn commit_body(&mut self, mut out: Text, width: i64) -> Text {
        let t = self.t;
        if self.expand_level == 1 {
            let blocks = &self.row.event.files;
            let head = &blocks[..blocks.len().min(COMMIT_FILE_LINES)];
            let pad = head.iter().map(|f| char_len(&f.path)).max().unwrap_or(0) as i64 + 2;
            for f in head {
                let plus = if f.added.is_empty() { 0 } else { nl_pieces(&f.added) };
                let minus = if f.removed.is_empty() { 0 } else { nl_pieces(&f.removed) };
                out.append("\n", Style::null());
                out.append_text(&self.prefix(false));
                out.append("      ", Style::null());
                out.append_text(&diffrows::file_summary(&t, &f.path, &f.change, plus, minus, pad, None));
            }
            if blocks.len() > COMMIT_FILE_LINES {
                self.more_row(&mut out, blocks.len() - COMMIT_FILE_LINES, "files", false);
            }
            return out;
        }
        for (path, change, added, removed) in self.commit_lines() {
            out.append("\n", Style::null());
            out.append_text(&self.prefix(false));
            out.append("      ", Style::null());
            out.append_text(&diffrows::path_text(&t, &path));
            out.append(&format!("  {change}"), t.style("muted"));
            for ln in &removed {
                self.sign_row(&mut out, Some("-"), ln, width);
            }
            for ln in &added {
                self.sign_row(&mut out, Some("+"), ln, width);
            }
        }
        out
    }

    /// Is the prompt long enough that expanding shows more than its rule?
    /// Same budget as the chapter rule's, or the original had line structure.
    fn prompt_is_long(&self, width: i64) -> bool {
        let m = &self.event().message;
        m.trim_matches(py_isspace).contains('\n') || char_len(&squash(m)) as i64 > 10.max(width - 45)
    }

    /// The entry as the rows it occupies, at `width` cells, headers only in
    /// stat mode.
    pub fn render_event(&mut self, stat_mode: bool, width: i64) -> Text {
        let t = self.t;
        let kind = self.event().kind.clone();
        if kind == "prompt" {
            let mut out = self.chapter_rule(width);
            // expandable when the rule visibly truncated it (same budget as
            // chapter_rule's) or the original had line structure to show
            if self.expanded() && self.prompt_is_long(width) && !stat_mode {
                for raw in py_splitlines(&self.event().message) {
                    let chunks = self.fold(&styled(&raw, t.style("primary")), width - PROMPT_COL);
                    for (i, chunk) in chunks.iter().enumerate() {
                        out.append("\n", Style::null());
                        out.append_text(&self.prefix(false));
                        out.append(if i > 0 { " ↳ " } else { "   " }, t.style("faint"));
                        out.append_text(chunk);
                    }
                }
            }
            return out;
        }

        let (head, mut right) = self.header(width);
        if stat_mode {
            let e = self.event();
            let has_body = (kind == "file" && (!e.added.is_empty() || !e.removed.is_empty()))
                || (kind == "commit" && !e.files.is_empty())
                || (kind == "call" && self.row.call_expandable());
            right = has_body.then(|| styled("▸ ", t.style("faint")));
        }
        let mut line = self.prefix(true);
        line.append_text(&head);
        let mut out = Self::rline(line, right, width);
        if stat_mode || !matches!(kind.as_str(), "file" | "call" | "commit") {
            return out;
        }
        if kind == "commit" {
            return if self.expanded() && !self.event().files.is_empty() { self.commit_body(out, width) } else { out };
        }
        if kind == "call" {
            // The body is the request itself: every key of the input, by
            // path, unclipped, with the log's own line structure. It is *not*
            // built from the header's digest, since a digest cannot be
            // expanded back into what it summarised. What was **asked** is all
            // it ever shows: the Watch never renders a tool's result, expanded
            // or not (ADR 0004 § Calls).
            if self.expanded() && self.row.call_expandable() {
                for (i, (path, text)) in self.row.call_rows.iter().enumerate() {
                    let code = if i < self.row.shell_rows {
                        lexed_command(text, t.depth == Depth::None)
                    } else if let Some(path) = path {
                        let mut c = styled(path, t.style("muted"));
                        if !text.is_empty() {
                            c.append("  ", Style::null());
                            c.append(text, t.style("primary"));
                        }
                        c
                    } else {
                        // a value's own second and later lines
                        styled(text, t.style("primary"))
                    };
                    self.sign_row(&mut out, None, &code, width);
                }
            }
            return out;
        }

        // file event body: the gutter says what changed, the colors say what it
        // is, and a removed row's surface says what changed a second time
        if self.expanded() {
            for ln in self.removed_lines() {
                self.sign_row(&mut out, Some("-"), &ln, width);
            }
            for ln in self.added_lines() {
                self.sign_row(&mut out, Some("+"), &ln, width);
            }
            return out;
        }

        if !self.row.removed_raw.is_empty() {
            for ln in self.removed_head() {
                self.sign_row(&mut out, Some("-"), &ln, width);
            }
            if self.row.removed_hidden() > 0 {
                self.more_row(&mut out, self.row.removed_hidden(), "lines", false);
            }
        }
        if self.row.lines_above > 0 {
            // a Change Run showing its tail: the rest is above
            self.more_row(&mut out, self.row.lines_above, "lines", true);
        }
        let mut shown = self.row.shown_chars.trunc() as i64;
        let animating = self.row.animating();
        for ln in self.window_lines() {
            if shown <= 0 {
                break;
            }
            let n = ln.len() as i64;
            let piece = if shown >= n { ln.clone() } else { ln.divide(&[shown as usize]).swap_remove(0) };
            self.sign_row(&mut out, Some("+"), &piece, width);
            shown -= n + 1; // +1 spends the newline
        }
        if animating {
            out.append("▌", t.style_with("added", true, false) + Style { blink: Some(true), ..Style::default() });
        } else if self.row.lines_below > 0 {
            self.more_row(&mut out, self.row.lines_below, "lines", false);
        }
        out
    }

    /// Re-draw this entry (Textual's `refresh_event`): `wrap` is the app's,
    /// and the result is kept for [`WatchApp::draw`].
    pub fn refresh_event(&mut self, stat_mode: bool, wrap: bool, width: i64) {
        self.wrap = wrap;
        self.rendered = self.render_event(stat_mode, width);
        self.height = text_lines(&self.rendered).len();
    }

    /// Rows this entry occupies in the feed, its chapter margin included.
    fn outer_height(&self) -> usize {
        if self.display {
            self.margin_top() + self.height
        } else {
            0
        }
    }
}

// ── the feed ────────────────────────────────────────────────────────────────

/// One child of the feed: an entry, or the backfill boundary rule.
#[derive(Debug, Clone)]
enum FeedItem {
    Event(Box<EventWidget>),
    /// The ┈ rule between replay and live (one blank row above it).
    Boundary { line: Text },
}

impl FeedItem {
    fn outer_height(&self) -> usize {
        match self {
            FeedItem::Event(w) => w.outer_height(),
            FeedItem::Boundary { .. } => 2,
        }
    }
}

/// The clocks the app reads: the wall clock (`clock::now()` by default) and the
/// monotonic one (`Instant::now`). Tests inject both.
#[derive(Clone)]
pub struct WatchClocks {
    pub wall: Clock,
    pub monotonic: Monotonic,
}

impl Default for WatchClocks {
    fn default() -> Self {
        WatchClocks { wall: Arc::new(wall::now), monotonic: Arc::new(Instant::now) }
    }
}

/// A click, as Textual delivers one: where the button came up (screen cells)
/// and how many clicks it chains (2 = double click).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Click {
    pub x: u16,
    pub y: u16,
    pub chain: u32,
}

/// `standup watch` — see CONTEXT.md (Watch, Feed Event, Live Session).
pub struct WatchApp {
    pub stream: WatchStream,
    pub t: Theme,
    pub stat_mode: bool,
    pub wrap: bool,
    pub speed: f64,
    pub filter_sid: Option<String>,
    /// set by `q`: the terminal loop ends
    pub quit: bool,
    feed: Vec<FeedItem>,
    next_id: u64,
    /// widget ids, typing order
    anim_queue: Vec<u64>,
    call_widgets: HashMap<String, u64>,
    selected: Option<u64>,
    t0: Instant,
    last_event_at: Option<DateTime<Utc>>,
    /// events landed while scrolled
    new_below: usize,
    /// the last *visible* event's (when, session) — the chain the gap gutter
    /// and lane describe
    tail_meta: TailMeta,
    /// the last widget mounted — the only one a Change Run may grow (strict
    /// adjacency, ADR 0004 § the Change Run). Distinct from `tail_meta`, which
    /// tracks the last *visible* event because the gap gutter and lane
    /// describe what is seen.
    tail_widget: Option<u64>,
    activity: HashMap<String, VecDeque<DateTime<Utc>>>,
    /// session ids by header row
    vitals_rows: Vec<String>,
    /// terminal window has focus
    focused: bool,
    /// monotonic stamp of the last blurred → focused transition (None: never)
    refocused_at: Option<Instant>,
    /// where the button went down — a click carries the cell it was released
    /// on, so this is what tells a press from a drag through a body
    pressed_at: Option<(u16, u16)>,
    last_click: Option<(Instant, (u16, u16), u32)>,
    /// text selection in the feed, in content coordinates (row, cell): where
    /// the drag started, and the selected range — the reading gestures' own
    /// result (ADR 0004 § mouse gestures)
    sel_anchor: Option<(usize, u16)>,
    selection: Option<((usize, u16), (usize, u16))>,
    copy_request: Option<String>,
    // -- Textual's VerticalScroll, ported: anchored at mount, released by
    // reading gestures, re-engaged at the bottom or by G
    anchor_released: bool,
    scroll_y: usize,
    // -- screen
    width: u16,
    height: u16,
    keymap_shown: bool,
    keymap: Text,
    vitals: Text,
    rule: Text,
    status: Text,
    notice: Option<(String, Instant)>,
    transcript_request: Option<String>,
    // -- the three Textual intervals
    next_poll: Instant,
    next_frame: Instant,
    next_second: Instant,
    wall: Clock,
    mono: Monotonic,
}

impl WatchApp {
    /// Textual's `__init__` and `on_mount`, in one: the stream's backfill is
    /// read, mounted unanimated above the boundary rule, and the feed anchors
    /// to the bottom. `width`×`height` is the terminal.
    pub fn new(mut stream: WatchStream, theme: Theme, wrap: bool, width: u16, height: u16, clocks: WatchClocks) -> WatchApp {
        let backfill = stream.start();
        let t0 = (clocks.monotonic)();
        let mut app = WatchApp {
            stream,
            t: theme,
            stat_mode: false,
            wrap,
            speed: BASE_SPEED,
            filter_sid: None,
            quit: false,
            feed: Vec::new(),
            next_id: 1,
            anim_queue: Vec::new(),
            call_widgets: HashMap::new(),
            selected: None,
            t0,
            last_event_at: None,
            new_below: 0,
            tail_meta: None,
            tail_widget: None,
            activity: HashMap::new(),
            vitals_rows: Vec::new(),
            focused: true,
            refocused_at: None,
            pressed_at: None,
            last_click: None,
            sel_anchor: None,
            selection: None,
            copy_request: None,
            anchor_released: false,
            scroll_y: 0,
            width,
            height,
            keymap_shown: false,
            keymap: Text::default(),
            vitals: Text::default(),
            rule: Text::default(),
            status: Text::default(),
            notice: None,
            transcript_request: None,
            next_poll: t0 + Duration::from_secs_f64(POLL_INTERVAL),
            next_frame: t0 + Duration::from_secs_f64(1.0 / FPS),
            next_second: t0 + Duration::from_secs(1),
            wall: clocks.wall,
            mono: clocks.monotonic,
        };
        let count = backfill.len();
        for ev in backfill {
            app.add_event(ev, false);
        }
        if count > 0 {
            app.mount_boundary(count);
        }
        app.refresh_vitals();
        app.refresh_status();
        // the feed follows the bottom while you're there; any scroll up
        // releases it, and returning to the bottom (or G) re-engages it —
        // nothing pauses
        app.sync_scroll();
        app
    }

    // -- accessors (the state tests read) ------------------------------------

    /// The feed's entries in order, hidden ones included.
    pub fn widgets(&self) -> impl Iterator<Item = &EventWidget> {
        self.feed.iter().filter_map(|i| match i {
            FeedItem::Event(w) => Some(&**w),
            FeedItem::Boundary { .. } => None,
        })
    }

    pub fn widget(&self, id: u64) -> Option<&EventWidget> {
        self.widgets().find(|w| w.id == id)
    }

    fn widget_mut(&mut self, id: u64) -> Option<&mut EventWidget> {
        self.feed.iter_mut().find_map(|i| match i {
            FeedItem::Event(w) if w.id == id => Some(&mut **w),
            _ => None,
        })
    }

    pub fn selected(&self) -> Option<&EventWidget> {
        self.selected.and_then(|id| self.widget(id))
    }

    pub fn feed_len(&self) -> usize {
        self.feed.len()
    }

    pub fn has_boundary(&self) -> bool {
        self.feed.iter().any(|i| matches!(i, FeedItem::Boundary { .. }))
    }

    pub fn animating(&self) -> usize {
        self.anim_queue.len()
    }

    pub fn new_below(&self) -> usize {
        self.new_below
    }

    pub fn keymap_visible(&self) -> bool {
        self.keymap_shown
    }

    pub fn status_text(&self) -> &Text {
        &self.status
    }

    pub fn vitals_text(&self) -> &Text {
        &self.vitals
    }

    pub fn scroll_y(&self) -> usize {
        self.scroll_y
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_ref().map(|n| n.0.as_str())
    }

    /// The Transcript text `s` asked to page; the terminal loop hands it to
    /// `less -R` and the Watch resumes where it was.
    pub fn take_transcript_request(&mut self) -> Option<String> {
        self.transcript_request.take()
    }

    /// What `ctrl+c` asked to put on the clipboard; the terminal loop sends
    /// it through the terminal's own clipboard escape (OSC 52).
    pub fn take_copy_request(&mut self) -> Option<String> {
        self.copy_request.take()
    }

    /// The selected feed text, rows joined by newlines, each row's trailing
    /// blanks dropped — what `ctrl+c` copies.
    pub fn selected_text(&self) -> Option<String> {
        let (a, b) = self.selection?;
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        let mut out = Vec::new();
        for row in start.0..=end.0 {
            let line = self.content_line(row).map(|t| t.plain().to_string()).unwrap_or_default();
            let lo = if row == start.0 { start.1 as usize } else { 0 };
            let hi = if row == end.0 { end.1 as usize + 1 } else { usize::MAX };
            let mut cell = 0usize;
            let mut piece = String::new();
            for c in line.chars() {
                let w = diffrows::cell_len(&c.to_string()).max(1);
                if cell >= lo && cell < hi {
                    piece.push(c);
                }
                cell += w;
            }
            out.push(piece.trim_end().to_string());
        }
        Some(out.join("\n"))
    }

    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    // -- layout ----------------------------------------------------------------

    /// Is the feed following live (anchored to the bottom)?
    pub fn following(&self) -> bool {
        !self.anchor_released
    }

    pub fn content_width(&self) -> i64 {
        let mut w = self.width as i64 - 2; // feed padding
        if !self.following() {
            w -= 1; // the scrolled-only scrollbar
        }
        40.max(w)
    }

    fn vitals_height(&self) -> usize {
        text_lines(&self.vitals).len()
    }

    fn keymap_height(&self) -> usize {
        if self.keymap_shown {
            text_lines(&self.keymap).len()
        } else {
            0
        }
    }

    /// Rows the feed has on screen: everything but the two bands, the rule and
    /// the key map.
    pub fn feed_height(&self) -> usize {
        (self.height as usize).saturating_sub(self.vitals_height() + 1 + self.keymap_height() + 1)
    }

    fn content_height(&self) -> usize {
        self.feed.iter().map(FeedItem::outer_height).sum()
    }

    pub fn max_scroll_y(&self) -> usize {
        self.content_height().saturating_sub(self.feed_height())
    }

    /// Textual's `scroll_to`: optionally release the anchor, then move; any
    /// movement that lands on the bottom re-engages it (`_check_anchor`).
    fn scroll_to(&mut self, y: i64, release: bool) {
        if release {
            self.anchor_released = true;
        }
        let y = y.clamp(0, self.max_scroll_y() as i64) as usize;
        if y != self.scroll_y {
            self.scroll_y = y;
            self.check_anchor();
        }
    }

    fn check_anchor(&mut self) {
        if self.anchor_released && self.scroll_y >= self.max_scroll_y() {
            self.anchor_released = false;
        }
    }

    /// Content changed under the view: a following feed stays on the bottom;
    /// a released one holds its offset, clamped to what is left.
    fn sync_scroll(&mut self) {
        let max = self.max_scroll_y();
        if self.following() {
            self.scroll_y = max;
        } else if self.scroll_y > max {
            self.scroll_y = max;
            self.check_anchor();
        }
    }

    fn release_anchor(&mut self) {
        self.anchor_released = true;
    }

    /// `scroll_end`: re-engage the anchor and go to the bottom.
    fn scroll_end(&mut self) {
        self.anchor_released = false;
        self.scroll_y = self.max_scroll_y();
    }

    /// Where an entry sits in the feed's content: (first row, rows), margin
    /// excluded.
    fn region_of(&self, id: u64) -> Option<(usize, usize)> {
        let mut y = 0;
        for item in &self.feed {
            match item {
                FeedItem::Event(w) if w.id == id => {
                    return w.display.then_some((y + w.margin_top(), w.height));
                }
                _ => y += item.outer_height(),
            }
        }
        None
    }

    /// Textual's `scroll_visible`: the least scroll that brings the entry into
    /// view — its top, when it is taller than the view.
    fn scroll_visible(&mut self, id: u64) {
        let Some((top, h)) = self.region_of(id) else { return };
        let (wtop, wh) = (self.scroll_y as i64, self.feed_height() as i64);
        let wbottom = wtop + wh;
        let (top, h) = (top as i64, (h as i64).min(wh));
        let bottom = top + h;
        let inside = |v: i64| wbottom > v && v >= wtop;
        if inside(top) && inside(bottom) {
            return;
        }
        let a = top - wtop;
        let b = top - (wbottom - h);
        let delta = if a.abs() <= b.abs() { a } else { b };
        self.scroll_to(wtop + delta, false);
    }

    pub fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        self.refresh_vitals();
        self.refresh_status();
        let ids: Vec<u64> = self.widgets().map(|w| w.id).collect();
        for id in ids {
            self.refresh_widget(id);
        }
        self.sync_scroll();
    }

    // -- terminal focus ---------------------------------------------------------

    pub fn focus_lost(&mut self) {
        self.focused = false;
    }

    /// The click that brings the terminal forward is a window gesture, not a
    /// feed one: it lands wherever the pointer happened to rest, so obeying it
    /// would expand an arbitrary event. Stamp the transition and let
    /// `refocus_click` swallow that one click (ADR 0004 § a refocusing click is
    /// not a gesture).
    pub fn focus_gained(&mut self) {
        if !self.focused {
            self.refocused_at = Some((self.mono)());
        }
        self.focused = true;
    }

    /// True while a click could still be the one that refocused the window.
    /// The terminal reports FocusIn in the same burst as that click, so the
    /// window is short. Terminals without focus reporting (Apple Terminal)
    /// never send FocusIn, and there every click counts.
    fn refocus_click(&self) -> bool {
        self.refocused_at
            .is_some_and(|at| (self.mono)().saturating_duration_since(at).as_secs_f64() < REFOCUS_GRACE)
    }

    // -- reading gestures -------------------------------------------------------

    /// True when the click is the tail of a gesture that was about reading the
    /// text, not pressing a control (ADR 0004 § mouse gestures): a **drag** —
    /// pressed on one cell, released on another — or a **double or triple
    /// click**. Neither is a request to expand or collapse anything.
    fn reading_gesture(&self, click: Click) -> bool {
        click.chain > 1 || self.pressed_at.is_some_and(|p| p != (click.x, click.y))
    }

    /// The ┈ rule that names both sides of launch: replay above, live below.
    fn mount_boundary(&mut self, count: usize) {
        let (t, width) = (self.t, self.content_width());
        let clock = hms((self.wall)());
        let mut line = Text::default();
        line.append("┈┈ ", t.style("faint"));
        line.append("backfill", t.style("claim"));
        line.append(&format!(" · {count} events replayed from log "), t.style("muted"));
        let fill = 3.max(width - line.cell_len() as i64 - char_len(&clock) as i64 - 16 - 2) as usize;
        line.append(&format!("{} ", "┈".repeat(fill)), t.style("faint"));
        line.append(&clock, t.style("muted"));
        line.append(" ┈ ", t.style("faint"));
        line.append("live below", t.style_with("live", true, false));
        line.append(" ┈┈", t.style("faint"));
        self.next_id += 1;
        self.feed.push(FeedItem::Boundary { line });
        // nothing live may grow a replayed Change Run across this rule
        self.tail_widget = None;
        self.sync_scroll();
    }

    // -- the feed -----------------------------------------------------------------

    /// One stream poll: every new event lands now, whatever the view is doing.
    pub fn poll(&mut self) {
        for ev in self.stream.poll() {
            self.add_event(ev, true);
        }
        self.refresh_status();
    }

    fn visible_to(&self, ev: &FeedEvent) -> bool {
        let Some(filter) = &self.filter_sid else { return true };
        // the filter hides other sessions' work but never repo facts: commits,
        // pushes, branch switches, and Unattributed Changes stay — the feed
        // must not hide dirt (ground truth is never filtered away)
        if matches!(ev.kind.as_str(), "commit" | "push" | "branch" | "unattributed" | "worktree") {
            return true;
        }
        ev.session_id.as_ref().is_none_or(|s| s == filter)
    }

    fn refresh_widget(&mut self, id: u64) {
        let (stat, wrap, width) = (self.stat_mode, self.wrap, self.content_width());
        if let Some(w) = self.widget_mut(id) {
            w.refresh_event(stat, wrap, width);
        }
    }

    /// Land one Feed Event: a `call_result` settles its Call's verdict, a file
    /// event that continues the tail's Change Run folds into it, anything else
    /// mounts an entry of its own.
    pub fn add_event(&mut self, ev: FeedEvent, animate: bool) {
        if ev.kind == "call_result" {
            let key = ev.tool_id.clone().unwrap_or_default();
            if let Some(id) = self.call_widgets.remove(&key) {
                if let Some(w) = self.widget_mut(id) {
                    w.call_ok = ev.ok;
                }
                self.refresh_widget(id);
                self.sync_scroll();
            }
            return;
        }
        self.last_event_at = Some(ev.when);
        if let Some(sid) = ev.session_id.as_deref().filter(|s| !s.is_empty()) {
            self.activity.entry(sid.to_string()).or_default().push_back(ev.when);
        }
        // Change Run (ADR 0004 § the Change Run): a file event that continues
        // the tail widget's run folds into it instead of mounting a row of its
        // own. The target is the last *mounted* widget, not the last visible
        // one, so a run's membership is a fact about the stream and cannot
        // change when a filter is toggled.
        let following = self.following();
        if let Some(tid) = self.tail_widget {
            let absorbs = self.widget(tid).is_some_and(|w| w.absorbs(&ev));
            if absorbs {
                let animating = {
                    let w = self.widget_mut(tid).expect("tail widget is in the feed");
                    w.absorb(&ev, animate && !ev.backfill);
                    w.row.animating()
                };
                if animate && !following {
                    self.new_below += 1;
                }
                if animating && !self.anim_queue.contains(&tid) {
                    self.anim_queue.push(tid);
                }
                self.refresh_widget(tid);
                self.sync_scroll();
                return;
            }
        }
        let num = self.stream.session_num(ev.session_id.as_deref().unwrap_or(""));
        let mut w = EventWidget::new(ev, self.t, num);
        w.id = self.next_id;
        self.next_id += 1;
        let id = w.id;
        self.tail_widget = Some(id);
        if w.event().kind == "call" {
            if let Some(tid) = w.event().tool_id.as_deref().filter(|s| !s.is_empty()) {
                self.call_widgets.insert(tid.to_string(), id);
            }
        }
        if !self.visible_to(w.event()) {
            w.display = false;
        } else {
            place_after(&mut self.tail_meta, &mut w);
        }
        if animate && !following {
            self.new_below += 1;
        }
        if animate && w.event().kind == "file" && w.row.total_chars > 0 && !w.event().backfill {
            w.row.rewind();
            self.anim_queue.push(id);
        }
        self.feed.push(FeedItem::Event(Box::new(w)));
        self.refresh_widget(id);
        self.trim();
        self.sync_scroll();
    }

    /// Recompute every visible event's gap and lane run-start (after a
    /// filter change reshapes the visible chain).
    fn relayout(&mut self) {
        self.tail_meta = None;
        for item in self.feed.iter_mut() {
            if let FeedItem::Event(w) = item {
                if w.display {
                    place_after(&mut self.tail_meta, w);
                }
            }
        }
        let ids: Vec<u64> = self.widgets().filter(|w| w.display).map(|w| w.id).collect();
        for id in ids {
            self.refresh_widget(id);
        }
        self.sync_scroll();
    }

    /// Cap the feed at MAX_EVENTS. While the reader is scrolled back the trim
    /// is deferred (dropping events above them would shift the view) up to
    /// TRIM_SLACK extra events — a hard bound so a busy feed can't grow
    /// without limit.
    fn trim(&mut self) {
        let cap = if self.following() { MAX_EVENTS } else { MAX_EVENTS + TRIM_SLACK };
        if self.feed.len() <= cap {
            return;
        }
        let drop = self.feed.len() - MAX_EVENTS;
        let gone: Vec<FeedItem> = self.feed.drain(..drop).collect();
        for old in gone {
            let FeedItem::Event(old) = old else { continue };
            if old.event().kind == "call" {
                if let Some(tid) = old.event().tool_id.as_deref().filter(|s| !s.is_empty()) {
                    self.call_widgets.remove(tid);
                }
            }
            if self.selected == Some(old.id) {
                self.selected = None;
            }
            if self.tail_widget == Some(old.id) {
                // nothing may grow a dropped run
                self.tail_widget = None;
            }
            self.anim_queue.retain(|id| *id != old.id);
        }
        self.sync_scroll();
    }

    // -- the animation engine -------------------------------------------------------

    /// One animation frame. The staleness bound is enforced here: the speed is
    /// never below what clears the whole queue's debt within STALENESS_BOUND,
    /// and past SNAP_SPEED everything lands at once (ADR 0004 § Motion never
    /// outlives the data).
    pub fn tick_animation(&mut self) {
        if self.anim_queue.is_empty() {
            return;
        }
        let remaining: f64 =
            self.anim_queue.iter().filter_map(|id| self.widget(*id)).map(|w| w.row.pending_chars()).sum();
        let speed = self.speed.max(remaining / STALENESS_BOUND);
        if speed >= SNAP_SPEED {
            // burst: land everything instantly
            for id in std::mem::take(&mut self.anim_queue) {
                if let Some(w) = self.widget_mut(id) {
                    w.row.snap();
                }
                self.refresh_widget(id);
            }
        } else {
            let mut budget = speed / FPS;
            while budget > 0.0 && !self.anim_queue.is_empty() {
                let head = self.anim_queue[0];
                let done = match self.widget_mut(head) {
                    Some(w) => {
                        budget -= w.row.advance(budget);
                        !w.row.animating()
                    }
                    None => true,
                };
                self.refresh_widget(head);
                if done {
                    self.anim_queue.remove(0);
                }
            }
        }
        self.sync_scroll();
    }

    /// The three Textual intervals, driven off the injected monotonic clock:
    /// poll every POLL_INTERVAL, animate at FPS, refresh the bands each second.
    pub fn tick(&mut self) {
        let now = (self.mono)();
        if now >= self.next_frame {
            self.tick_animation();
            self.next_frame = now + Duration::from_secs_f64(1.0 / FPS);
        }
        if now >= self.next_poll {
            self.poll();
            self.next_poll = now + Duration::from_secs_f64(POLL_INTERVAL);
        }
        if now >= self.next_second {
            self.tick_second();
            self.next_second = now + Duration::from_secs(1);
        }
        if self.notice.as_ref().is_some_and(|(_, at)| now.saturating_duration_since(*at).as_secs_f64() >= NOTICE_SECONDS) {
            self.notice = None;
        }
    }

    /// How long the terminal loop may block before the next timer is due.
    pub fn until_next_tick(&self) -> Duration {
        let now = (self.mono)();
        let next = self.next_frame.min(self.next_poll).min(self.next_second);
        next.saturating_duration_since(now)
    }

    // -- header + status bar ----------------------------------------------------------

    pub fn tick_second(&mut self) {
        self.refresh_vitals();
        self.refresh_status();
    }

    /// 8 cells, one minute each, oldest first: events per minute as pure block
    /// heights — optional garnish, dropped on narrow screens.
    fn strip(&mut self, sid: &str, now: DateTime<Utc>) -> String {
        let blocks: Vec<char> = STRIP_BLOCKS.chars().collect();
        let Some(q) = self.activity.get_mut(sid).filter(|q| !q.is_empty()) else {
            return blocks[0].to_string().repeat(STRIP_CELLS);
        };
        let span = TimeDelta::minutes(STRIP_CELLS as i64);
        while q.front().is_some_and(|w| now - *w > span) {
            q.pop_front();
        }
        let mut cells = String::new();
        for i in (0..STRIP_CELLS as i64).rev() {
            let (lo, hi) = (now - TimeDelta::minutes(i + 1), now - TimeDelta::minutes(i));
            let n = q.iter().filter(|w| lo < **w && **w <= hi).count();
            cells.push(blocks[n.min(blocks.len() - 1)]);
        }
        cells
    }

    pub fn refresh_vitals(&mut self) {
        let (t, v) = (self.t, self.stream.vitals());
        let now = (self.wall)();
        let width = 40.max(self.width as i64 - 2);
        let wide = width >= NARROW - 2;
        let mut rows: Vec<Text> = Vec::new();
        self.vitals_rows.clear();

        let mut top = Text::default();
        top.append("standup", t.style("muted"));
        top.append(" · ", t.style("faint"));
        top.append(&v.repo, t.style_with("primary", true, false));
        top.append("   ⑂ ", t.style("faint"));
        top.append(&v.branch, t.style("primary"));
        top.append("   ✎ ", t.style("faint"));
        top.append(
            &v.dirty.to_string(),
            if v.dirty > 0 { t.style_with("primary", true, false) } else { t.style("muted") },
        );
        top.append(" dirty", t.style("muted"));
        let mut clock = format!(
            "watch {}",
            elapsed((self.mono)().saturating_duration_since(self.t0).as_secs_f64(), wide)
        );
        // A widened Live window (--since) is stated, always: it is why a
        // session that went quiet an hour ago has a lane. The stream publishes
        // the *fact*; the UI does not re-derive it from the default window.
        if let Some(w) = v.widened_window {
            clock = format!("live ≤{} · {clock}", window(w));
        }
        let pad = width - top.cell_len() as i64 - char_len(&clock) as i64;
        top.append(&" ".repeat(2.max(pad) as usize), Style::null());
        top.append(&clock, t.style("faint"));
        rows.push(top);

        if v.live.is_empty() {
            let mut quiet = Text::default();
            quiet.append("no live session", t.style_with("primary", true, false));
            if let Some(last) = &v.last {
                quiet.append(" · last log append ", t.style("muted"));
                quiet.append(&ago(last.last_append, now), t.style("primary"));
                quiet.append("  (", t.style("faint"));
                quiet.append(&last.handle(), t.style("address"));
                if !last.title.is_empty() {
                    quiet.append(&format!("  {}", one_line(&last.title, 40)), t.style("muted"));
                }
                quiet.append(")", t.style("faint"));
            }
            rows.push(quiet);
        }

        let mut shown: Vec<LiveSessionInfo> = v.live.iter().take(3).cloned().collect();
        if v.live.len() > 3 {
            // the 3 most recent, kept in stable-number order
            let mut by_recency = v.live.clone();
            by_recency.sort_by_key(|a| std::cmp::Reverse(a.last_append)); // stable, as Python's reverse sort
            shown = by_recency.into_iter().take(3).collect();
            shown.sort_by_key(|l| l.num);
        }
        for ls in &shown {
            self.vitals_rows.push(ls.session_id.clone());
            let num = ls.num as i64;
            let mut row = Text::default();
            row.append(&format!("[{}]", ls.num), t.session(num, true));
            row.append(
                if self.filter_sid.as_deref() == Some(ls.session_id.as_str()) { "▸" } else { " " },
                t.style_with("primary", true, false),
            );
            row.append(" ", Style::null());
            row.append(&ls.handle(), t.style("address"));
            row.append("  ", Style::null());
            row.append(&one_line(&ls.title, 50), t.style_with("primary", true, false));
            let ago_s = ago(ls.last_append, now);
            let recency =
                if now - ls.last_append < TimeDelta::seconds(FRESH) { t.style("live") } else { t.style("muted") };
            let tail_w = if wide { STRIP_CELLS as i64 + 2 } else { 0 } + char_len(&ago_s) as i64;
            if let Some(obj) = ls.objective.as_deref().filter(|o| !o.is_empty() && wide) {
                // the Brief is garnish beside the strip and recency: it gets
                // whatever room is left, never the other way around
                let avail = width - row.cell_len() as i64 - tail_w - 5;
                if avail >= 12 {
                    row.append(&format!("  ~{}", one_line(obj, 60.min(avail))), t.style("claim"));
                }
            }
            let gap = 2.max(width - row.cell_len() as i64 - tail_w) as usize;
            row.append(&" ".repeat(gap), Style::null());
            if wide {
                let strip = self.strip(&ls.session_id, now);
                row.append(&strip, t.style("faint"));
                row.append("  ", Style::null());
            }
            row.append(&ago_s, recency);
            rows.push(row);
        }
        if v.live.len() > 3 {
            rows.push(styled(&format!(" … +{} more", v.live.len() - 3), t.style("faint")));
        }

        let mut out = Text::default();
        for (i, r) in rows.iter().enumerate() {
            if i > 0 {
                out.append("\n", Style::null());
            }
            out.append_text(r);
        }
        self.vitals = out;
        self.rule = styled(&"─".repeat(width as usize), t.style("faint"));
        self.sync_scroll();
    }

    fn hints(&self, wide: bool) -> Vec<(&'static str, &'static str)> {
        if !wide {
            return vec![("?", "keys")];
        }
        if !self.following() {
            // each hint names what the key gives you, so `w` reads as the state
            // you'd move to, not the one you're in
            return vec![("G", "live"), ("⏎", "expand"), ("w", if self.wrap { "clip" } else { "wrap" }), ("?", "keys")];
        }
        if self.filter_sid.is_some() {
            return vec![("Esc", "clear"), ("Tab", "next"), ("s", "transcript"), ("?", "keys")];
        }
        if self.stat_mode {
            return vec![("d", "bodies"), ("⏎", "expand"), ("1-9", "filter"), ("?", "keys")];
        }
        if self.selected().is_some_and(|w| w.expanded()) {
            return vec![("⏎", "collapse"), ("s", "transcript"), ("G", "live"), ("?", "keys")];
        }
        if !self.anim_queue.is_empty() {
            return vec![("⏎", "expand"), ("d", "stat"), ("+ −", "speed"), ("?", "keys")];
        }
        vec![("⏎", "expand"), ("d", "stat"), ("[ ]", "chapter"), ("?", "keys")]
    }

    /// Every acting Live Session's Activity State, in lane order.
    ///
    /// A settled session contributes *nothing* — the footer only grows when
    /// work is actually happening, which is why every acting session can be
    /// named rather than one being picked over the others.
    ///
    /// The spinner turns only while the log is being appended; past FRESH
    /// seconds it freezes to a static glyph in muted colour. Motion therefore
    /// maps to arriving data, never to a state word (CONTEXT.md → Activity
    /// State; ADR 0004 § the Activity State; ADR 0004 § Motion never outlives
    /// the data).
    fn activity_state(&self, live: &[LiveSessionInfo], now: DateTime<Utc>, budget: i64) -> Option<Text> {
        let t = &self.t;
        let acting: Vec<&LiveSessionInfo> = live.iter().filter(|ls| ls.activity.is_some()).collect();
        if acting.is_empty() || budget < 12 {
            return None;
        }
        let spin: Vec<char> = SPIN.chars().collect();
        let ticks = ((self.mono)().saturating_duration_since(self.t0).as_secs_f64() * SPIN_FPS) as usize;
        let frame = spin[ticks % spin.len()].to_string();
        let fresh_of = |ls: &LiveSessionInfo| now - ls.last_append < TimeDelta::seconds(FRESH);
        let mut out = Text::default();
        for ls in acting.iter().take(ACTS_SHOWN) {
            if out.cell_len() > 0 {
                out.append("  ·  ", t.style("faint"));
            }
            let fresh = fresh_of(ls);
            let act = ls.activity.as_ref().expect("acting");
            out.append(&format!("[{}]", ls.num), t.session(ls.num as i64, true));
            out.append(" ", Style::null());
            out.append(if fresh { &frame } else { SPIN_STALL }, t.style(if fresh { "live" } else { "muted" }));
            out.append(" ", Style::null());
            out.append(&act.verb, t.style_with("primary", true, false));
            out.append(&format!(" {}", dur(secs_f(now - act.since))), t.style("muted"));
        }
        if acting.len() > ACTS_SHOWN {
            out.append(&format!("  +{}", acting.len() - ACTS_SHOWN), t.style("faint"));
        }
        if out.cell_len() as i64 <= budget {
            return Some(out);
        }
        // no room for the verbs: the count alone still answers the one question
        let any_fresh = acting.iter().any(|ls| fresh_of(ls));
        let mut short = Text::default();
        short.append(if any_fresh { &frame } else { SPIN_STALL }, t.style(if any_fresh { "live" } else { "muted" }));
        short.append(&format!(" {} acting", acting.len()), t.style_with("primary", true, false));
        (short.cell_len() as i64 <= budget).then_some(short)
    }

    pub fn refresh_status(&mut self) {
        let t = self.t;
        let following = self.following();
        if following {
            self.new_below = 0;
        }
        let width = 40.max(self.width as i64 - 2);
        let wide = width >= 90;
        let now = (self.wall)();
        let mut bar = Text::default();

        let (live_chip, back_chip) = if t.paints_backgrounds() {
            let chip = |bg: &str| Style {
                color: Color::parse(t.hex("surface")),
                bgcolor: Color::parse(t.hex(bg)),
                bold: Some(true),
                ..Style::default()
            };
            (chip("live"), chip("claim"))
        } else {
            let s = Style { reverse: Some(true), bold: Some(true), ..Style::default() };
            (s, s)
        };
        let mut hints = Text::default();
        for (i, (key, label)) in self.hints(wide).iter().enumerate() {
            if i > 0 {
                hints.append(" · ", t.style("faint"));
            }
            hints.append(key, t.style_with("primary", true, false));
            hints.append(&format!(" {label}"), t.style("muted"));
        }

        // the modes, built before the Activity State so it can be given a real
        // width budget rather than pushed off the end by them
        let mut tail = Text::default();
        if let Some(sid) = &self.filter_sid {
            let num = self.stream.session_num(sid) as i64;
            tail.append("  ·  ", t.style("faint"));
            tail.append("filter ", t.style("muted"));
            tail.append(&format!("[{num}] "), t.session(num, true));
            tail.append(&sid.chars().take(8).collect::<String>(), t.style("address"));
        }
        if self.stat_mode {
            tail.append("  ·  ", t.style("faint"));
            tail.append("stat", t.style_with("primary", true, false));
            tail.append(" — headers only", t.style("muted"));
        }
        if !self.wrap {
            // the band names modes you are *not* in by default: wrap is on
            // unless you turned it off, so it is the off state that gets said
            tail.append("  ·  ", t.style("faint"));
            tail.append("no wrap", t.style_with("primary", true, false));
            tail.append(" — long lines clip", t.style("muted"));
        }
        if !self.anim_queue.is_empty() || self.speed != BASE_SPEED {
            tail.append("  ·  ", t.style("faint"));
            tail.append(&format!("{} c/s", self.speed.trunc() as i64), t.style("muted"));
        }

        let v = self.stream.vitals();
        let mut quiet = false;
        if following {
            bar.append(" ● LIVE ", live_chip);
            bar.append("  ", Style::null());
            if v.live.is_empty() {
                quiet = true;
                bar.append("git only", t.style("primary"));
                bar.append(" · poll 2s · last change ", t.style("muted"));
                let last = self.last_event_at.map_or_else(|| "—".to_string(), |w| ago(w, now));
                bar.append(&last, t.style("primary"));
            }
        } else {
            bar.append(" ▲ SCROLLED ", back_chip);
            bar.append("  ", Style::null());
            let behind = self.max_scroll_y().saturating_sub(self.scroll_y);
            bar.append(&format!("−{behind} rows "), t.style("primary"));
            bar.append("· ", t.style("faint"));
            bar.append(&format!("{} new below", self.new_below), t.style_with("primary", true, false));
        }

        // Activity State sits as far left as the band allows — it is the one
        // thing here you look for without reading. It shows while scrolled
        // back too: that is precisely when you have stopped watching the feed
        // and still need to know whether the agent is done.
        let act = if quiet {
            None
        } else {
            let budget = width - bar.cell_len() as i64 - tail.cell_len() as i64 - hints.cell_len() as i64 - 4;
            self.activity_state(&v.live, now, budget)
        };
        if let Some(act) = act {
            if !following {
                bar.append("  ·  ", t.style("faint"));
            }
            bar.append_text(&act);
        }
        // nothing acting: the band says nothing at all. There is no fallback
        // recency here — a number that is always present trains you to stop
        // reading the one segment that matters when it is.
        bar.append_text(&tail);

        let pad = width - bar.cell_len() as i64 - hints.cell_len() as i64 - 1;
        bar.append(&" ".repeat(2.max(pad) as usize), Style::null());
        bar.append_text(&hints);
        bar.append(" ", Style::null());
        self.status = bar;
    }

    // -- controls -------------------------------------------------------------------

    /// One key back to now: snap animation debt, drop the selection,
    /// re-anchor at the bottom, and trim any scrollback overflow.
    pub fn action_go_live(&mut self) {
        for id in std::mem::take(&mut self.anim_queue) {
            if let Some(w) = self.widget_mut(id) {
                w.row.snap();
            }
            self.refresh_widget(id);
        }
        self.select(None);
        self.scroll_end(); // also re-engages the anchor
        self.trim();
        self.refresh_status();
    }

    pub fn action_go_top(&mut self) {
        self.release_anchor();
        self.scroll_to(0, true);
        self.refresh_status();
    }

    pub fn action_filter_all(&mut self) {
        self.filter_sid = None;
        self.apply_filter();
    }

    pub fn action_filter_n(&mut self, n: usize) {
        let v = self.stream.vitals();
        if let Some(ls) = v.live.iter().find(|ls| ls.num == n) {
            self.filter_sid = Some(ls.session_id.clone());
            self.apply_filter();
        }
    }

    pub fn action_cycle_filter(&mut self) {
        let sids: Vec<String> = self.stream.vitals().live.into_iter().map(|ls| ls.session_id).collect();
        if sids.is_empty() {
            return;
        }
        match self.filter_sid.as_ref().and_then(|f| sids.iter().position(|s| s == f)) {
            None => self.filter_sid = Some(sids[0].clone()),
            Some(i) => self.filter_sid = sids.get(i + 1).cloned(),
        }
        self.apply_filter();
    }

    fn apply_filter(&mut self) {
        let vis: Vec<(u64, bool)> = self.widgets().map(|w| (w.id, self.visible_to(w.event()))).collect();
        for (id, v) in vis {
            if let Some(w) = self.widget_mut(id) {
                w.display = v;
            }
        }
        self.relayout();
        self.refresh_vitals();
        self.refresh_status();
    }

    /// Clicking a session row in the header toggles its filter. The click that
    /// refocused the terminal is not one of those clicks, and neither is a drag
    /// or a double click through the band — those are reading it (ADR 0004 §
    /// mouse gestures). `click.y` is relative to the band.
    pub fn click_vitals_row(&mut self, click: Click) {
        if self.refocus_click() || self.reading_gesture(click) {
            return;
        }
        // row 0 is the vitals line
        let i = click.y as i64 - 1;
        if i >= 0 && (i as usize) < self.vitals_rows.len() {
            let sid = self.vitals_rows[i as usize].clone();
            self.filter_sid = if self.filter_sid.as_ref() == Some(&sid) { None } else { Some(sid) };
            self.apply_filter();
        }
    }

    fn refresh_all(&mut self) {
        let ids: Vec<u64> = self.widgets().map(|w| w.id).collect();
        for id in ids {
            self.refresh_widget(id);
        }
        self.sync_scroll();
    }

    pub fn action_toggle_stat(&mut self) {
        self.stat_mode = !self.stat_mode;
        self.refresh_all();
        self.refresh_status();
    }

    /// Wrap (on by default): a body line too long for the row continues on the
    /// next row instead of running off the right edge. Bodies only — headers
    /// stay one row each, so the feed still reads as one row per event. Turning
    /// it off gives back the fixed-height grid.
    pub fn action_toggle_wrap(&mut self) {
        self.wrap = !self.wrap;
        self.refresh_all();
        self.refresh_status();
    }

    /// The rows of the key map overlay: (keys, what they do).
    pub const KEYMAP: [(&'static str, &'static str); 14] = [
        ("↑ ↓ · j k · wheel", "select events / scroll (leaves live-follow)"),
        ("enter · click", "expand ⇄ collapse (commits: header → files → diffs)"),
        ("click the rail", "collapse an open event from beside any body line"),
        ("drag · dbl click", "select body text — never toggles; ctrl+c copies"),
        ("[ ]", "jump to previous / next chapter"),
        ("G · End", "jump to live, resume following"),
        ("g · Home", "jump to the top of scrollback"),
        ("1–9 · Tab · Esc", "filter to session (binds the id) · cycle · clear"),
        ("d", "toggle stat mode (headers only)"),
        ("w", "wrap on (default) ⇄ off: long body lines fold, marked ↳"),
        ("s", "open the session's Transcript in less"),
        ("+ −", "typing speed (capped by the ≤2.5s honesty rule)"),
        ("?", "toggle this key map"),
        ("q", "quit; prints a parting snapshot"),
    ];

    /// The full key map as a temporary overlay — a toggle, not a mode.
    pub fn action_toggle_keymap(&mut self) {
        if self.keymap_shown {
            self.keymap_shown = false;
            self.sync_scroll();
            return;
        }
        let t = self.t;
        let mut out = Text::default();
        for (i, (k, does)) in Self::KEYMAP.iter().enumerate() {
            if i > 0 {
                out.append("\n", Style::null());
            }
            let pad = 18usize.saturating_sub(char_len(k));
            out.append(&format!("{k}{}", " ".repeat(pad)), t.style_with("primary", true, false));
            out.append(does, t.style("muted"));
        }
        self.keymap = out;
        self.keymap_shown = true;
        self.sync_scroll();
    }

    pub fn action_toggle_expand(&mut self) {
        let Some(id) = self.selected.or_else(|| self.last_expandable()) else { return };
        if let Some(w) = self.widget_mut(id) {
            if w.event().kind == "commit" && !w.event().files.is_empty() {
                w.expand_level = (w.expand_level + 1) % 3;
            } else {
                w.expand_level = if w.expand_level > 0 { 0 } else { 1 };
            }
            w.row.snap(); // expanding also finishes any typing
        }
        self.anim_queue.retain(|x| *x != id);
        self.refresh_widget(id);
        self.sync_scroll();
        self.refresh_status();
    }

    fn last_expandable(&self) -> Option<u64> {
        // a Call that has nothing to open must not be what bare `enter` picks
        // — otherwise "expand the newest expandable event" lands on a row that
        // then does nothing. The row answers for every kind but the prompt,
        // whose rule is about the rendered width (`EventRow::expandable`)
        let all: Vec<&EventWidget> = self.widgets().collect();
        all.into_iter()
            .rev()
            .find(|w| w.display && (w.row.expandable() || w.event().kind == "prompt"))
            .map(|w| w.id)
    }

    pub fn action_faster(&mut self) {
        self.speed = SPEED_MAX.min(self.speed * 1.5);
        self.refresh_status();
    }

    pub fn action_slower(&mut self) {
        self.speed = SPEED_MIN.max(self.speed / 1.5);
        self.refresh_status();
    }

    // -- scrollback (reading releases the live follow; G re-engages it) -------------

    fn visible_events(&self) -> Vec<u64> {
        self.widgets().filter(|w| w.display).map(|w| w.id).collect()
    }

    fn select(&mut self, id: Option<u64>) {
        if let Some(old) = self.selected {
            if let Some(w) = self.widget_mut(old) {
                w.selected = false;
            }
            self.refresh_widget(old);
        }
        self.selected = id;
        if let Some(id) = id {
            // reading intent: stop following so the feed holds still under you
            self.release_anchor();
            if let Some(w) = self.widget_mut(id) {
                w.selected = true;
            }
            self.refresh_widget(id);
            self.sync_scroll();
            self.scroll_visible(id);
            self.refresh_status();
        }
        self.sync_scroll();
    }

    pub fn action_select_prev(&mut self) {
        let evs = self.visible_events();
        if evs.is_empty() {
            return;
        }
        match self.selected.and_then(|s| evs.iter().position(|x| *x == s)) {
            None => self.select(evs.last().copied()),
            Some(i) if i > 0 => self.select(Some(evs[i - 1])),
            Some(_) => {}
        }
    }

    pub fn action_select_next(&mut self) {
        let evs = self.visible_events();
        let Some(i) = self.selected.and_then(|s| evs.iter().position(|x| *x == s)) else { return };
        if i < evs.len() - 1 {
            self.select(Some(evs[i + 1]));
        } else {
            self.action_go_live();
        }
    }

    pub fn action_chapter_prev(&mut self) {
        self.jump_chapter(-1);
    }

    pub fn action_chapter_next(&mut self) {
        self.jump_chapter(1);
    }

    /// `[` and `]`: chapters are the skeleton — jump between prompt rules.
    fn jump_chapter(&mut self, step: i32) {
        let evs = self.visible_events();
        let chapters: Vec<usize> = evs
            .iter()
            .enumerate()
            .filter(|(_, id)| self.widget(**id).is_some_and(|w| w.event().kind == "prompt"))
            .map(|(i, _)| i)
            .collect();
        if chapters.is_empty() {
            return;
        }
        let i = self.selected.and_then(|s| evs.iter().position(|x| *x == s)).unwrap_or(evs.len());
        if step < 0 {
            if let Some(&c) = chapters.iter().rev().find(|c| **c < i) {
                self.select(Some(evs[c]));
            }
        } else if let Some(&c) = chapters.iter().find(|c| **c > i) {
            self.select(Some(evs[c]));
        }
    }

    pub fn action_page_up(&mut self) {
        self.release_anchor();
        let y = self.scroll_y as i64 - self.feed_height() as i64;
        self.scroll_to(y, true);
        self.refresh_status();
    }

    /// A move toward live never releases the follow. (Textual's
    /// `scroll_page_down` releases the anchor even when it cannot move, so a
    /// PageDown already at the bottom read as `▲ SCROLLED −0 rows`; the manual
    /// says reaching the bottom follows again, and that is what this does.)
    pub fn action_page_down(&mut self) {
        let y = self.scroll_y as i64 + self.feed_height() as i64;
        self.scroll_to(y, false);
        self.refresh_status();
    }

    /// The mouse wheel: up releases the follow, down never does — and reaching
    /// the bottom re-engages it.
    pub fn wheel(&mut self, up: bool) {
        if up {
            self.scroll_to(self.scroll_y as i64 - WHEEL_ROWS, true);
        } else {
            self.scroll_to(self.scroll_y as i64 + WHEEL_ROWS, false);
        }
        self.refresh_status();
    }

    /// A click selects the clicked event and toggles its expansion in one
    /// gesture — click to expand, click again to collapse.
    ///
    /// While the entry is collapsed the whole of it is that control. Once it is
    /// expanded the body is the text you asked to read, and only the entry's
    /// own furniture still toggles (ADR 0004 § mouse gestures): the header row,
    /// and the **left rail** — the gap gutter and session lane that run down
    /// every row of the block. Between the rail and the right edge a click does
    /// nothing.
    ///
    /// The click that refocused the terminal does nothing, nor does the tail of
    /// a reading gesture. `x`/`y` are relative to the widget; `click` carries
    /// the screen cell, for the drag test.
    pub fn click_select(&mut self, id: u64, x: u16, y: u16, click: Click) {
        if self.refocus_click() || self.reading_gesture(click) {
            return;
        }
        if self.widget(id).is_some_and(|w| w.expanded()) && y > 0 && x >= RAIL_COLS {
            return;
        }
        if self.selected != Some(id) {
            self.select(Some(id));
        }
        self.action_toggle_expand();
    }

    // -- hand off to `standup session` ------------------------------------------------

    /// `s`: the selection's session, else the filter's, else the first Live
    /// Session — its Transcript, rendered as `standup session` renders it, for
    /// the terminal loop to page.
    pub fn action_open_transcript(&mut self) {
        let mut sid = self.selected().and_then(|w| w.event().session_id.clone()).filter(|s| !s.is_empty());
        if sid.is_none() {
            sid = self.filter_sid.clone();
        }
        if sid.is_none() {
            sid = self.stream.vitals().live.first().map(|ls| ls.session_id.clone());
        }
        let Some(info) = sid.and_then(|s| self.stream.session_info(&s)) else { return };
        match transcript::render_transcript(Path::new(&info.log_path), false, false, false) {
            // never let a bad log kill the watch
            Err(e) => self.notice = Some((format!("transcript failed: {e}"), (self.mono)())),
            Ok(text) => self.transcript_request = Some(text),
        }
    }

    // -- update: keys and mouse ---------------------------------------------------------

    /// Every binding of the Watch (`docs/watch-manual.md` § 4). Returns whether
    /// the key was one of them.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            // copy the selection through the terminal's clipboard escape
            self.copy_request = self.selected_text();
            return true;
        }
        match key.code {
            // `q`, and Textual's own ctrl+q
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc | KeyCode::Char('0') => self.action_filter_all(),
            KeyCode::Tab => self.action_cycle_filter(),
            KeyCode::Enter => self.action_toggle_expand(),
            KeyCode::Char('d') => self.action_toggle_stat(),
            KeyCode::Char('w') => self.action_toggle_wrap(),
            KeyCode::Char('s') => self.action_open_transcript(),
            KeyCode::Char('+') | KeyCode::Char('=') => self.action_faster(),
            KeyCode::Char('-') => self.action_slower(),
            KeyCode::Up | KeyCode::Char('k') => self.action_select_prev(),
            KeyCode::Down | KeyCode::Char('j') => self.action_select_next(),
            KeyCode::PageUp => self.action_page_up(),
            KeyCode::PageDown => self.action_page_down(),
            KeyCode::End | KeyCode::Char('G') => self.action_go_live(),
            KeyCode::Home | KeyCode::Char('g') => self.action_go_top(),
            KeyCode::Char('[') => self.action_chapter_prev(),
            KeyCode::Char(']') => self.action_chapter_next(),
            KeyCode::Char('?') => self.action_toggle_keymap(),
            KeyCode::Char(c @ '1'..='9') => self.action_filter_n(c as usize - '0' as usize),
            _ => return false,
        }
        true
    }

    /// Which zone a screen row is in: the vitals band (row within it), the
    /// feed (content row), or neither.
    fn feed_top(&self) -> usize {
        self.vitals_height() + 1
    }

    /// The entry under a screen cell, as (id, x, y) relative to the entry.
    fn widget_at(&self, sx: u16, sy: u16) -> Option<(u64, u16, u16)> {
        let (top, fh) = (self.feed_top(), self.feed_height());
        let sy = sy as usize;
        if sy < top || sy >= top + fh || sx == 0 || sx as i64 > self.content_width() {
            return None;
        }
        let content = self.content_height();
        let pad = fh.saturating_sub(content); // align-vertical: bottom
        let row = (sy - top).checked_sub(pad)? + self.scroll_y;
        let mut y = 0;
        for item in &self.feed {
            let h = item.outer_height();
            if let FeedItem::Event(w) = item {
                if w.display {
                    let start = y + w.margin_top();
                    if row >= start && row < y + h {
                        return Some((w.id, sx - 1, (row - start) as u16));
                    }
                }
            }
            y += h;
        }
        None
    }

    /// One row of the feed's content (margins and the boundary included).
    fn content_line(&self, row: usize) -> Option<Text> {
        let mut y = 0;
        for item in &self.feed {
            let h = item.outer_height();
            if row < y + h {
                let i = row - y;
                return Some(match item {
                    FeedItem::Event(w) => {
                        if i < w.margin_top() {
                            Text::default()
                        } else {
                            text_lines(&w.rendered).swap_remove(i - w.margin_top())
                        }
                    }
                    FeedItem::Boundary { line } => {
                        if i == 0 {
                            Text::default()
                        } else {
                            line.clone()
                        }
                    }
                });
            }
            y += h;
        }
        None
    }

    /// A screen cell as a feed content position (row, cell), if it is in the
    /// feed's content.
    fn feed_pos(&self, sx: u16, sy: u16) -> Option<(usize, u16)> {
        let (top, fh) = (self.feed_top(), self.feed_height());
        let sy = sy as usize;
        if sy < top || sy >= top + fh || sx == 0 {
            return None;
        }
        let pad = fh.saturating_sub(self.content_height());
        let row = (sy - top).checked_sub(pad)? + self.scroll_y;
        (row < self.content_height()).then_some((row, sx - 1))
    }

    /// Mouse input: press, release (a click, possibly chained or a drag), and
    /// the wheel. Screen coordinates. A drag selects text and a double click
    /// selects the whole entry — reading gestures, never toggles.
    pub fn handle_mouse(&mut self, m: MouseEvent) {
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.pressed_at = Some((m.column, m.row));
                self.sel_anchor = self.feed_pos(m.column, m.row);
                self.selection = None;
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let (Some(a), Some(p)) = (self.sel_anchor, self.feed_pos(m.column, m.row)) {
                    self.selection = Some((a, p));
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let now = (self.mono)();
                let pos = (m.column, m.row);
                let chain = match self.last_click {
                    Some((at, p, n)) if p == pos && now.saturating_duration_since(at).as_secs_f64() <= CLICK_CHAIN => n + 1,
                    _ => 1,
                };
                self.last_click = Some((now, pos, chain));
                let click = Click { x: m.column, y: m.row, chain };
                if (m.row as usize) < self.vitals_height() {
                    self.click_vitals_row(click);
                } else if let Some((id, x, y)) = self.widget_at(m.column, m.row) {
                    if chain > 1 {
                        // a double click takes the whole entry
                        if let Some((top, h)) = self.region_of(id) {
                            self.selection = Some(((top, 0), (top + h.saturating_sub(1), u16::MAX)));
                        }
                    }
                    self.click_select(id, x, y, click);
                }
                self.pressed_at = None;
                self.sel_anchor = None;
            }
            MouseEventKind::ScrollUp => self.wheel(true),
            MouseEventKind::ScrollDown => self.wheel(false),
            _ => {}
        }
    }

    // -- view ---------------------------------------------------------------------------

    /// The *view* half: project the state onto the frame. Reads state only
    /// (the `&mut` is for a resize the frame reports).
    pub fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        if (area.width, area.height) != (self.width, self.height) {
            self.resize(area.width, area.height);
        }
        self.render(frame.buffer_mut());
    }

    /// Paint the whole screen into `buf`.
    pub fn render(&self, buf: &mut Buffer) {
        let area = *buf.area();
        let t = &self.t;
        let (surface, raised) = if t.paints_backgrounds() {
            let fg = to_rcolor(Color::parse(t.hex("primary")));
            (
                RStyle { fg, bg: to_rcolor(Color::parse(t.hex("surface"))), ..RStyle::default() },
                RStyle { fg, bg: to_rcolor(Color::parse(t.hex("raised"))), ..RStyle::default() },
            )
        } else {
            (RStyle::default(), RStyle::default())
        };
        buf.set_style(area, surface);
        let w = area.width;
        let mut y = area.y;
        let bottom = area.y + area.height;
        // vitals band
        for line in text_lines(&self.vitals) {
            if y >= bottom {
                return;
            }
            buf.set_style(Rect::new(area.x, y, w, 1), raised);
            put_line(buf, area.x + 1, y, w.saturating_sub(2), &line);
            y += 1;
        }
        // the rule
        if y < bottom {
            put_line(buf, area.x + 1, y, w.saturating_sub(2), &self.rule);
            y += 1;
        }
        // status, docked at the bottom
        let status_y = bottom.saturating_sub(1);
        // the feed
        let fh = self.feed_height();
        let feed_rect = Rect::new(area.x, y, w, fh as u16);
        self.render_feed(buf, feed_rect, surface);
        y += fh as u16;
        // key map overlay
        if self.keymap_shown {
            for line in text_lines(&self.keymap) {
                if y >= status_y {
                    break;
                }
                buf.set_style(Rect::new(area.x, y, w, 1), raised);
                put_line(buf, area.x + 1, y, w.saturating_sub(2), &line);
                y += 1;
            }
        }
        if status_y >= area.y && status_y < bottom {
            buf.set_style(Rect::new(area.x, status_y, w, 1), raised);
            put_line(buf, area.x, status_y, w, &self.status);
            // a `notify` toast sits on the row above the band
            if let Some((msg, _)) = &self.notice {
                if status_y > area.y {
                    let n = Text::new(&format!(" {msg} "), t.style_with("removed", true, false));
                    let x = w.saturating_sub(n.cell_len() as u16 + 1);
                    put_line(buf, area.x + x, status_y - 1, w - x, &n);
                }
            }
        }
    }

    fn render_feed(&self, buf: &mut Buffer, rect: Rect, surface: RStyle) {
        let fh = rect.height as usize;
        if fh == 0 {
            return;
        }
        let cw = rect.width.saturating_sub(if self.following() { 2 } else { 3 });
        // flatten the visible rows of the content window
        let content = self.content_height();
        let pad = fh.saturating_sub(content);
        let (first, last) = (self.scroll_y, self.scroll_y + fh.saturating_sub(pad));
        let mut row = 0usize;
        let mut screen = rect.y as usize + pad;
        for item in &self.feed {
            let h = item.outer_height();
            if row + h <= first {
                row += h;
                continue;
            }
            if row >= last {
                break;
            }
            let lines: Vec<Text> = match item {
                FeedItem::Event(w) if w.display => {
                    let mut v = vec![Text::default(); w.margin_top()];
                    v.extend(text_lines(&w.rendered));
                    v
                }
                FeedItem::Event(_) => Vec::new(),
                FeedItem::Boundary { line } => vec![Text::default(), line.clone()],
            };
            for line in lines {
                if row >= first && row < last {
                    put_line(buf, rect.x + 1, screen as u16, cw, &line);
                    screen += 1;
                }
                row += 1;
            }
        }
        // the text selection: reverse video over the selected cells
        if let Some((a, b)) = self.selection {
            let (start, end) = if a <= b { (a, b) } else { (b, a) };
            for sy in 0..fh {
                let Some(row) = sy.checked_sub(pad).map(|r| r + self.scroll_y) else { continue };
                if row < start.0 || row > end.0 || row >= content {
                    continue;
                }
                let lo = if row == start.0 { start.1 } else { 0 };
                let hi = if row == end.0 { end.1 } else { u16::MAX };
                for cx in lo..=hi.min(cw.saturating_sub(1)) {
                    let cell = &mut buf[(rect.x + 1 + cx, rect.y + sy as u16)];
                    cell.modifier.insert(Modifier::REVERSED);
                }
            }
        }
        // the scrolled-only scrollbar
        if !self.following() {
            let x = rect.x + rect.width.saturating_sub(1);
            let max = self.max_scroll_y();
            let thumb = if content == 0 { fh } else { (fh * fh).div_ceil(content.max(1)).clamp(1, fh) };
            let pos = (self.scroll_y * (fh - thumb)).checked_div(max).unwrap_or(0);
            let faint = to_rcolor(Color::parse(self.t.hex("faint")));
            for i in 0..fh {
                let cell = &mut buf[(x, rect.y + i as u16)];
                cell.set_symbol(" ");
                cell.set_style(surface);
                if i >= pos && i < pos + thumb {
                    match faint {
                        Some(c) if self.t.paints_backgrounds() => {
                            cell.set_bg(c);
                        }
                        _ => {
                            cell.set_symbol("▐");
                        }
                    }
                }
            }
        }
    }
}

/// Gap gutter and lane run-start, relative to the previous *visible* event —
/// the chain the reader actually sees.
type TailMeta = Option<(DateTime<Utc>, Option<String>)>;

fn place_after(tail_meta: &mut TailMeta, w: &mut EventWidget) {
    let (when, sid) = (w.event().when, w.event().session_id.clone());
    w.gap_seconds = tail_meta.as_ref().map(|(prev, _)| secs_f(when - *prev));
    w.lane_head = tail_meta.as_ref().is_none_or(|(_, prev)| *prev != sid);
    *tail_meta = Some((when, sid));
}

// ── theme → ratatui ────────────────────────────────────────────────────────

fn to_rcolor(c: Option<Color>) -> Option<RColor> {
    c.map(|c| match c {
        Color::Standard(n) | Color::EightBit(n) => RColor::Indexed(n),
        Color::Rgb(r, g, b) => RColor::Rgb(r, g, b),
    })
}

/// The one place a `theme::Style` (rich's tri-state attributes) becomes a
/// `ratatui::style::Style`: `Some(true)` adds a modifier, `Some(false)` removes
/// one, `None` inherits the cell underneath.
fn to_ratatui(s: &Style) -> RStyle {
    let mut out = RStyle { fg: to_rcolor(s.color), bg: to_rcolor(s.bgcolor), ..RStyle::default() };
    for (attr, m) in [
        (s.bold, Modifier::BOLD),
        (s.dim, Modifier::DIM),
        (s.italic, Modifier::ITALIC),
        (s.underline, Modifier::UNDERLINED),
        (s.blink, Modifier::SLOW_BLINK),
        (s.reverse, Modifier::REVERSED),
        (s.strike, Modifier::CROSSED_OUT),
    ] {
        match attr {
            Some(true) => out = out.add_modifier(m),
            Some(false) => out = out.remove_modifier(m),
            None => {}
        }
    }
    out
}

/// Paint a `Text` into `area`, one console line per row, each clipped at the
/// area's width — how every band and entry reaches the screen.
pub fn put_text(buf: &mut Buffer, area: Rect, text: &Text) {
    for (i, line) in text_lines(text).iter().enumerate().take(area.height as usize) {
        put_line(buf, area.x, area.y + i as u16, area.width, line);
    }
}

/// One console line of a `Text`, styled, clipped at `width` cells
/// (`text-wrap: nowrap; text-overflow: clip`).
fn put_line(buf: &mut Buffer, x: u16, y: u16, width: u16, text: &Text) {
    if width == 0 || !buf.area().contains((x, y).into()) {
        return;
    }
    let spans: Vec<RSpan> = text.segments().into_iter().map(|s| RSpan::styled(s.text, to_ratatui(&s.style))).collect();
    buf.set_line(x, y, &Line::from(spans), width);
}

// ── the terminal ──────────────────────────────────────────────────────────────

/// Raw mode, the alternate screen, mouse capture and focus reports, for as
/// long as this value lives. `Drop` restores the terminal — on a normal return
/// and on a panic's unwind alike, so a crash never leaves the shell raw (an
/// RAII guard: the destructor is the cleanup).
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<TerminalGuard> {
        crossterm::terminal::enable_raw_mode()?;
        crossterm::execute!(
            io::stdout(),
            crossterm::terminal::EnterAlternateScreen,
            crossterm::event::EnableMouseCapture,
            crossterm::event::EnableFocusChange,
        )?;
        Ok(TerminalGuard)
    }

    fn leave() {
        let _ = crossterm::execute!(
            io::stdout(),
            crossterm::event::DisableFocusChange,
            crossterm::event::DisableMouseCapture,
            crossterm::terminal::LeaveAlternateScreen,
            crossterm::cursor::Show,
        );
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        TerminalGuard::leave();
    }
}

/// Standard base64 (RFC 4648, padded) — the payload of an OSC 52 copy.
pub fn base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// `less -R` over the Transcript, with the Watch suspended around it.
fn page(text: &str) -> io::Result<()> {
    TerminalGuard::leave();
    let child = Command::new("less").arg("-R").stdin(Stdio::piped()).spawn();
    if let Ok(mut child) = child {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
    crossterm::terminal::enable_raw_mode()?;
    crossterm::execute!(
        io::stdout(),
        crossterm::terminal::EnterAlternateScreen,
        crossterm::event::EnableMouseCapture,
        crossterm::event::EnableFocusChange,
    )
}

/// The real terminal loop — the one function tests never call. Draw, wait for
/// input or the next timer, dispatch, tick; until `q`.
pub fn run(app: &mut WatchApp) -> io::Result<()> {
    let _guard = TerminalGuard::enter()?;
    let mut terminal = ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(io::stdout()))?;
    // No `terminal.clear()` here: the alternate screen starts blank and so do
    // ratatui's buffers, and `clear()` first asks the terminal where its
    // cursor is — a query that fails the whole Watch on a terminal that does
    // not answer (a bare pty, some multiplexers).
    loop {
        terminal.draw(|f| app.draw(f))?;
        if app.quit {
            return Ok(());
        }
        if let Some(text) = app.take_copy_request() {
            let mut out = io::stdout();
            write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()))?;
            out.flush()?;
        }
        if let Some(text) = app.take_transcript_request() {
            page(&text)?;
            terminal.clear()?;
            continue;
        }
        if event::poll(app.until_next_tick())? {
            match event::read()? {
                Event::Key(k) => {
                    app.handle_key(k);
                }
                Event::Mouse(m) => app.handle_mouse(m),
                Event::Resize(w, h) => app.resize(w, h),
                Event::FocusGained => app.focus_gained(),
                Event::FocusLost => app.focus_lost(),
                Event::Paste(_) => {}
            }
        }
        app.tick();
    }
}

/// Run the app; returns the parting snapshot to print on plain stdout.
///
/// Always the dark palette: `Theme` still resolves light values, but nothing
/// exposes them — see `theme` on why the light variant is withdrawn.
pub fn run_watch(stream: WatchStream, wrap: bool) -> io::Result<String> {
    let theme = Theme::default();
    let (w, h) = crossterm::terminal::size()?;
    let mut app = WatchApp::new(stream, theme, wrap, w, h, WatchClocks::default());
    run(&mut app)?;
    Ok(app.stream.parting_snapshot())
}
