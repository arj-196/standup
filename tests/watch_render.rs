//! What the Watch draws for a fixture feed, frozen. Port of
//! `tests/test_watch_render.py`, drawn through `ratatui::backend::TestBackend`.
//!
//! The row model moved out of the widget (ADR 0004 § the stream/UI boundary):
//! admission, folding, the collapsed window, the animation's character
//! budget, a Call's body rows and the disclosure rule all live in `watchrow`,
//! and the widget only draws what they decide. The contract of that move is
//! that *nothing on screen shifts* — so these goldens were captured from the
//! Python feed and fail here if a row's shape, count, marker or window moves.
//!
//! Rows are read back off the TestBackend buffer and compared with trailing
//! spaces stripped, as the Python goldens are: what trails a row is geometry
//! the two diff surfaces share and `diffrows` owns — the disclosure marker's
//! own space, and the removed-row wash rectangle that runs to full content
//! width (ADR 0004 § the removed-row field). The rectangle is asserted
//! directly, once.

use chrono::{DateTime, Duration, TimeZone, Utc};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color as RColor, Modifier};
use ratatui::Terminal;
use serde_json::json;
use standup::diffrows::{cell_len, Text};
use standup::theme::{Depth, Theme};
use standup::watchstream::FeedEvent;
use standup::watchui::{put_text, EventWidget};

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 13, 9, 15, 0).unwrap()
}

const SID: &str = "1234abcd-0000-0000-0000-000000000000";

fn at(seconds: f64) -> DateTime<Utc> {
    t0() + Duration::milliseconds((seconds * 1000.0) as i64)
}

fn truecolor() -> Theme {
    Theme::new(false, Some(Depth::Truecolor))
}

/// A Session's claim: one Edit hunk on `src/alpha.py`.
fn claimed(seconds: f64, added: &str, removed: &str, tool_id: &str) -> FeedEvent {
    let mut e = FeedEvent::new("file", at(seconds));
    e.session_id = Some(SID.into());
    e.path = Some("src/alpha.py".into());
    e.change = Some("modify".into());
    e.added = added.into();
    e.removed = removed.into();
    e.tool_id = Some(tool_id.into());
    e
}

/// Git's observation: the whole delta of a dirty path, restating.
fn observed(seconds: f64, added: &str, removed: &str) -> FeedEvent {
    let mut e = FeedEvent::new("file", at(seconds));
    e.path = Some("notes/todo.md".into());
    e.change = Some("modify".into());
    e.added = added.into();
    e.removed = removed.into();
    e.restates = true;
    e
}

fn obj(v: serde_json::Value) -> Option<serde_json::Map<String, serde_json::Value>> {
    v.as_object().cloned()
}

fn call() -> FeedEvent {
    let mut e = FeedEvent::new("call", at(9.0));
    e.session_id = Some(SID.into());
    e.tool = Some("notion-update-page".into());
    e.args = r#"a-page-id  {"command": "update_content", "content_updates": [{"new_str": "hello\nworld"}]}"#.into();
    e.tool_input = obj(json!({"page_id": "a-page-id", "command": "update_content",
                              "content_updates": [{"new_str": "hello\nworld"}], "n": 3}));
    e.tool_id = Some("c2".into());
    e
}

fn bash() -> FeedEvent {
    let mut e = FeedEvent::new("call", at(10.0));
    e.session_id = Some(SID.into());
    e.tool = Some("Bash".into());
    e.command = Some("cd src\nuv run pytest -x".into());
    e.tool_input = obj(json!({"command": "cd src\nuv run pytest -x", "description": "run the suite"}));
    e.tool_id = Some("c1".into());
    e
}

fn long() -> FeedEvent {
    let mut e = FeedEvent::new("file", at(11.0));
    e.session_id = Some(SID.into());
    e.path = Some("src/wide.py".into());
    e.change = Some("modify".into());
    e.added = format!("x = {}", "y".repeat(90));
    e.tool_id = Some("t4".into());
    e
}

fn block() -> String {
    (0..14).map(|i| format!("line {i} of the block")).collect::<Vec<_>>().join("\n")
}

/// One screen row of a buffer as text: wide glyphs occupy two cells, and the
/// cell they hide is skipped.
fn row_text(buf: &Buffer, y: u16) -> String {
    let mut out = String::new();
    let mut x = 0;
    while x < buf.area.width {
        let sym = buf[(x, y)].symbol();
        out.push_str(sym);
        x += cell_len(sym).max(1) as u16;
    }
    out
}

/// Draw `text` through a TestBackend `width` cells wide, as many rows tall as
/// it has lines, and read it back.
fn screen(text: &Text, width: u16) -> (Vec<String>, Buffer) {
    let height = text.plain().split('\n').count() as u16;
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|f| put_text(f.buffer_mut(), Rect::new(0, 0, width, height), text)).unwrap();
    let buf = term.backend().buffer().clone();
    ((0..height).map(|y| row_text(&buf, y)).collect(), buf)
}

/// Render one feed entry — the first event plus whatever its Change Run
/// absorbs — as the rows it occupies, `rstrip`ed and newline-joined.
fn rows(events: Vec<FeedEvent>, expand: u8, width: u16, wrap: bool) -> String {
    let mut it = events.into_iter();
    let mut w = EventWidget::new(it.next().unwrap(), truecolor(), 1);
    w.wrap = wrap;
    w.gap_seconds = Some(12.0); // a visible gap, so the gutter renders
    for ev in it {
        assert!(w.absorbs(&ev), "the fixture meant this to fold: {ev:?}");
        w.absorb(&ev, false);
    }
    w.expand_level = expand;
    let text = w.render_event(false, width as i64);
    screen(&text, width).0.iter().map(|r| format!("{}\n", r.trim_end())).collect()
}

// --- the Change Run, both witnesses ---------------------------------------

const CLAIMED_RUN: &str = " +12s 1▏ ✎  src/alpha.py  modify  +19 −2  ×2                                             ▸ 21 lines
       ▏      − ONE
       ▏      − TWO
       ▏      … ▸ 7 earlier lines
       ▏      + line 2 of the block
       ▏      + line 3 of the block
       ▏      + line 4 of the block
       ▏      + line 5 of the block
       ▏      + line 6 of the block
       ▏      + line 7 of the block
       ▏      + line 8 of the block
       ▏      + line 9 of the block
       ▏      + line 10 of the block
       ▏      + line 11 of the block
       ▏      + line 12 of the block
       ▏      + line 13 of the block
";

const CLAIMED_RUN_EXPANDED: &str = " +12s 1▏ ✎  src/alpha.py  modify  +5 −2  ×2                                                       ▾
       ▏      − ONE
       ▏      − TWO
       ▏      + one
       ▏      + two
       ▏      + three
       ▏      + four
       ▏      + five
";

const OBSERVED_RUN: &str = " +12s ·· ~  notes/todo.md  modify  +4 −1  ~unattributed
      ·       − c
      ·       + a
      ·       + b
      ·       + d
      ·       + e
";

/// Three hunks on one file, folded: `×2` counts the *tool calls* the run
/// absorbed, the counts are the sum of the body beneath, and the window sits on
/// the tail with the earlier lines counted above it (ADR 0004 § the Change
/// Run).
#[test]
fn a_claimed_run_renders_its_tail_with_the_earlier_lines_counted() {
    let got = rows(
        vec![
            claimed(1.0, "one\ntwo\nthree", "ONE\nTWO", "t1"),
            claimed(3.0, "four\nfive", "", "t2"),
            claimed(5.0, &block(), "", "t2"),
        ],
        0,
        100,
        true,
    );
    assert_eq!(got, CLAIMED_RUN);
}

/// Expanded, there is no window and so nothing to count — the whole
/// accumulated body, removed side first.
#[test]
fn an_expanded_run_shows_every_line_and_counts_nothing() {
    let got = rows(
        vec![claimed(1.0, "one\ntwo\nthree", "ONE\nTWO", "t1"), claimed(3.0, "four\nfive", "", "t2")],
        1,
        100,
        true,
    );
    assert_eq!(got, CLAIMED_RUN_EXPANDED);
}

/// Git's observation supersedes: the body is the latest whole delta, the head
/// is what shows, and there is no `×N` — N would be a fact about the poll
/// interval, not about the agent (ADR 0004 § the Change Run). No Session
/// claims it, so the row is `~`-marked and the lane reads `··`.
#[test]
fn a_git_witnessed_run_restates_and_carries_no_multiplier() {
    let got = rows(vec![observed(2.0, "a\nb", "c"), observed(4.0, "a\nb\nd\ne", "c")], 0, 100, true);
    assert_eq!(got, OBSERVED_RUN);
}

/// The wash is a rectangle from the sign column to full content width (ADR
/// 0004 § the removed-row field), which is why the goldens above are compared
/// `rstrip`ed: a removed row is padded out with spaces to carry it.
#[test]
fn a_removed_row_is_washed_to_full_content_width() {
    let mut w = EventWidget::new(claimed(1.0, "one", "ONE", "t1"), truecolor(), 1);

    let text = w.render_event(false, 100);
    let plain: Vec<&str> = text.plain().split('\n').collect();
    let (header, removed, added) = (plain[0], plain[1], plain[2]);

    assert!(removed.trim_end().ends_with("− ONE") && removed.chars().count() == 100);
    // the added side is sliced by character count for the typing animation,
    // so it is emitted ragged and carries no wash
    assert!(added.trim_end().ends_with("+ one") && added.chars().count() == added.trim_end().chars().count());
    assert!(header.trim_end().ends_with("+1 −1"));

    // and on screen: the field's colour runs from the sign column (col 15) to
    // the last cell, and never reaches the gutter or the lane
    let (_, buf) = screen(&text, 100);
    let field = RColor::Rgb(0x29, 0x1a, 0x1e);
    let field_hex = Theme::new(false, Some(Depth::Truecolor)).hex("removed_bg");
    assert_eq!(field_hex.to_lowercase(), "#291a1e", "the fixture's field colour");
    assert!((14..100).all(|x| buf[(x, 1)].bg == field), "the wash spans sign column to edge");
    assert!((0..14).all(|x| buf[(x, 1)].bg != field), "the gutter and lane stay clean");
    assert!((0..100).all(|x| buf[(x, 2)].bg != field), "an added row carries no field");
}

// --- a Call's disclosure and its body -------------------------------------

const CALL_HEADER: &str = " +12s 1▏ ⏺  notion-update-page  a-page-id {\"command\": \"update_content\", \"content_update…  ▸ 5 lines
";

const CALL_BODY: &str = " +12s 1▏ ⏺  notion-update-page  a-page-id {\"command\": \"update_content\", \"content_updates\": [{\"n…  ▾
       ▏        page_id  a-page-id
       ▏        command  update_content
       ▏        content_updates[0].new_str  hello
       ▏        world
       ▏        n  3
";

const BASH_BODY: &str = " +12s 1▏ ⏺  $ cd src uv run pytest -x                                                             ▾
       ▏        cd src
       ▏        uv run pytest -x
       ▏        description  run the suite
";

/// The marker is budgeted before the argument, so the argument is what yields
/// to the width (ADR 0004 § Calls).
#[test]
fn a_call_advertises_its_body_and_clips_the_argument_around_the_marker() {
    assert_eq!(rows(vec![call()], 0, 100, true), CALL_HEADER);
}

/// Every key, by path, with a value's own line break becoming its own row and
/// nothing clipped — and never a result (ADR 0004 § Calls).
#[test]
fn an_expanded_call_shows_the_whole_input_by_key_path() {
    assert_eq!(rows(vec![call()], 1, 100, true), CALL_BODY);
}

/// Bash is the one Call whose argument is a shell command, so its lines lead
/// the body shell-lexed; the remaining keys follow as ordinary rows, so no
/// tool is carved out of "the body is the input" (ADR 0004 § Calls).
#[test]
fn an_expanded_bash_call_leads_with_its_command_then_its_other_keys() {
    assert_eq!(rows(vec![bash()], 1, 100, true), BASH_BODY);
}

// --- fold, don't clip -----------------------------------------------------

const FOLDED: &str = " +12s 1▏ ✎  src/wide.py  modify  +1
       ▏      + x =
       ▏      ↳ yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy
       ▏      ↳ yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy
       ▏      ↳ yyyyyyyyyy
";

const CLIPPED: &str = " +12s 1▏ ✎  src/wide.py  modify  +1
       ▏      + x = yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy
";

/// A body line is the change itself and may not be truncated silently, so it
/// folds onto further rows carrying the `↳` and the same left columns; wrap off
/// gives back the one-row-per-line grid (ADR 0004 § fold, don't clip).
///
/// The clipped golden is the *rendered* row; Textual draws it 56 cells wide
/// with the overflow clipped by `text-overflow: clip`, which the second half
/// asserts off the buffer.
#[test]
fn a_long_body_line_folds_by_default_and_clips_with_wrap_off() {
    assert_eq!(rows(vec![long()], 0, 56, true), FOLDED);

    let mut w = EventWidget::new(long(), truecolor(), 1);
    w.wrap = false;
    w.gap_seconds = Some(12.0);
    let text = w.render_event(false, 56);
    let plain: String = text.plain().split('\n').map(|r| format!("{}\n", r.trim_end())).collect();
    assert_eq!(plain, CLIPPED);
    let (screen_rows, _) = screen(&text, 56);
    assert_eq!(screen_rows[1], format!("       ▏      + x = {}", "y".repeat(56 - 20)));
}

// --- colour carriers: the markings whose meaning is a colour ----------------

/// Selection rides the lane (ADR 0004 § selection in the lane): on every row of
/// the selected block the bar column (col 8) takes the `selection` background
/// and the bar thickens `▏` → `▎`; nothing right of the lane changes — the
/// removed-row field included.
#[test]
fn selection_marks_the_lane_and_never_the_body() {
    let theme = truecolor();
    let sel_bg = RColor::Rgb(0x2c, 0x3a, 0x4d);
    assert_eq!(theme.hex("selection").to_lowercase(), "#2c3a4d", "the fixture's selection colour");

    let mut plain_w = EventWidget::new(claimed(1.0, "one", "ONE", "t1"), theme, 1);
    let mut sel_w = plain_w.clone();
    sel_w.selected = true;
    let (plain_rows, plain_buf) = screen(&plain_w.render_event(false, 100), 100);
    let (sel_rows, sel_buf) = screen(&sel_w.render_event(false, 100), 100);

    for y in 0..3u16 {
        assert_eq!(sel_buf[(7, y)].symbol(), "▎");
        assert_eq!(plain_buf[(7, y)].symbol(), "▏");
        assert_eq!(sel_buf[(7, y)].bg, sel_bg, "row {y}: the band sits under the bar");
        assert_ne!(plain_buf[(7, y)].bg, sel_bg);
        for x in (0..100).filter(|x| *x != 7) {
            assert_eq!(sel_buf[(x, y)], plain_buf[(x, y)], "cell ({x},{y}) changed under selection");
        }
    }
    let unbar = |r: &String| r.replace('▎', "▏");
    assert_eq!(sel_rows.iter().map(unbar).collect::<Vec<_>>(), plain_rows);
}

/// Under 16 colours (no backgrounds) the selection falls back to reverse video,
/// one column wide — a rail, not a page.
#[test]
fn selection_without_backgrounds_is_one_reversed_cell() {
    let mut w = EventWidget::new(claimed(1.0, "one", "", "t1"), Theme::new(false, Some(Depth::Ansi16)), 1);
    w.selected = true;
    let (_, buf) = screen(&w.render_event(false, 60), 60);
    for y in 0..2u16 {
        assert!(buf[(7, y)].modifier.contains(Modifier::REVERSED));
        assert!((0..60).filter(|x| *x != 7).all(|x| !buf[(x, y)].modifier.contains(Modifier::REVERSED)));
    }
}

/// The typing cursor `▌` is the fresh mark of a block still landing: bold and
/// blinking in the `added` role, and gone once the block has landed (ADR 0004 §
/// Motion never outlives the data).
#[test]
fn a_typing_block_carries_a_blinking_added_cursor() {
    let mut w = EventWidget::new(claimed(1.0, "hello world", "", "t1"), truecolor(), 1);
    w.row.rewind();
    w.row.advance(5.0);
    let text = w.render_event(false, 60);
    let (rows, buf) = screen(&text, 60);
    assert_eq!(rows[1].trim_end(), "       ▏      + hello▌");
    let x = 21u16;
    assert_eq!(buf[(x, 1)].symbol(), "▌");
    assert!(buf[(x, 1)].modifier.contains(Modifier::BOLD | Modifier::SLOW_BLINK));
    assert_eq!(buf[(x, 1)].fg, RColor::Rgb(0x6f, 0xcf, 0x7c));
    assert_eq!(truecolor().hex("added").to_lowercase(), "#6fcf7c");

    w.row.snap();
    let (rows, _) = screen(&w.render_event(false, 60), 60);
    assert_eq!(rows[1].trim_end(), "       ▏      + hello world");
}
