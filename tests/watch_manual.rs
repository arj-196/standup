//! `docs/watch-manual.md` as the acceptance spec: one test per row of every
//! key table and every marking table in it, named after the row.
//!
//! Each test drives the [`WatchApp`] the way the terminal loop does —
//! `handle_key`, `handle_mouse`, `tick`, `add_event` — over a [`WatchStream`]
//! built from fixture logs and a scratch repo, with both clocks injected, and
//! reads the screen back off `ratatui::backend::TestBackend`. Nothing here
//! touches a real terminal, the real `~/.claude`, or the `claude` binary.
//!
//! Tables covered: § 3 the kind marks, the role table, what closes a Change
//! Run, the Activity State verbs; § 4 every key table. The troubleshooting
//! table (§ 7) and the one-page reference (§ 8) restate these rows and are not
//! repeated.

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant, SystemTime};

use chrono::{DateTime, Duration, TimeZone, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use home::FakeHome;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color as RColor, Modifier};
use ratatui::Terminal;
use repos::{RepoOpts, Scratch, ScratchRepo};
use serde_json::json;
use sessions::{CallOpts, EditOpts, SessionLog, SessionOpts};
use standup::brief;
use standup::cache::NullCache;
use standup::claude_logs;
use standup::diffrows::cell_len;
use standup::theme::{Color, Depth, Theme, SESSION_HUES};
use standup::watchstream::{CommitFile, FeedEvent, WatchOpts, WatchStream};
use standup::watchui::{WatchApp, WatchClocks, BASE_SPEED, SPEED_MAX, SPEED_MIN, STALENESS_BOUND};

const S1: &str = "11111111-0000-4000-8000-000000000001";
const S2: &str = "22222222-0000-4000-8000-000000000002";
const W: u16 = 120;
const H: u16 = 40;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 13, 9, 0, 0).unwrap()
}

fn theme() -> Theme {
    Theme::new(false, Some(Depth::Truecolor))
}

// ── the fixture ─────────────────────────────────────────────────────────────

/// A scratch repo, a fake home, and two shared clocks the test moves by hand.
struct Fx {
    _tmp: Scratch,
    home: FakeHome,
    repo: ScratchRepo,
    wall: Arc<Mutex<DateTime<Utc>>>,
    mono: Arc<Mutex<Instant>>,
}

impl Fx {
    fn new() -> Fx {
        let tmp = Scratch::new();
        let repo = tmp.repo("tt", RepoOpts::default());
        Fx {
            _tmp: tmp,
            home: FakeHome::new(),
            repo,
            wall: Arc::new(Mutex::new(t0() + Duration::seconds(60))),
            mono: Arc::new(Mutex::new(Instant::now())),
        }
    }

    /// The default two lanes: [1] edited alpha.py, [2] ran the suite.
    fn two_sessions() -> Fx {
        let fx = Fx::new();
        let alpha = format!("{}/alpha.py", fx.repo.p());
        fx.save(
            SessionLog::new(SessionOpts::new().cwd(fx.repo.p()).session_id(S1).start(t0()))
                .prompt("teach alpha to count")
                .edit_with(&alpha, EditOpts::new().input("old_string", json!("one\n")).input("new_string", json!("two\n"))),
            t0() + Duration::seconds(10),
        );
        fx.save(
            SessionLog::new(SessionOpts::new().cwd(fx.repo.p()).session_id(S2).start(t0() + Duration::seconds(20)))
                .prompt("fix the beta test")
                .call_with("Bash", CallOpts::new().input("command", json!("uv run pytest"))),
            t0() + Duration::seconds(30),
        );
        fx
    }

    /// Write a log and set its mtime: a Session's recency is when its log last
    /// grew (ADR 0001 § the one log reader).
    fn save(&self, log: SessionLog, mtime: DateTime<Utc>) {
        let path = log.save(&self.home.projects_dir());
        age(&path, mtime);
    }

    fn clocks(&self) -> WatchClocks {
        let (w, m) = (self.wall.clone(), self.mono.clone());
        WatchClocks { wall: Arc::new(move || *w.lock().unwrap()), monotonic: Arc::new(move || *m.lock().unwrap()) }
    }

    fn stream(&self) -> WatchStream {
        let c = self.clocks();
        let (wall, mono) = (c.wall.clone(), c.monotonic.clone());
        let opts = WatchOpts::new()
            .briefs(brief::STORE.rooted_at(self.home.standup_root()))
            .clock(move || wall())
            .monotonic(move || mono());
        let sessions = claude_logs::scan_sessions(&self.home.projects_dir(), &mut NullCache);
        WatchStream::new("tt", &[self.repo.p()], &sessions, self.home.projects_dir(), opts)
    }

    fn app(&self) -> WatchApp {
        self.app_sized(W, H)
    }

    fn app_sized(&self, w: u16, h: u16) -> WatchApp {
        WatchApp::new(self.stream(), theme(), true, w, h, self.clocks())
    }

    /// Move both clocks on.
    fn advance(&self, seconds: f64) {
        *self.wall.lock().unwrap() += Duration::milliseconds((seconds * 1000.0) as i64);
        *self.mono.lock().unwrap() += StdDuration::from_secs_f64(seconds);
    }
}

fn age(path: &Path, when: DateTime<Utc>) {
    let t = SystemTime::from(when);
    fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
}

// ── driving and reading ─────────────────────────────────────────────────────

fn key(app: &mut WatchApp, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn ch(app: &mut WatchApp, c: char) {
    key(app, KeyCode::Char(c));
}

fn mouse(app: &mut WatchApp, kind: MouseEventKind, x: u16, y: u16) {
    app.handle_mouse(MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE });
}

fn click(app: &mut WatchApp, x: u16, y: u16) {
    mouse(app, MouseEventKind::Down(MouseButton::Left), x, y);
    mouse(app, MouseEventKind::Up(MouseButton::Left), x, y);
}

fn draw(app: &mut WatchApp) -> Buffer {
    let (w, h) = app.size();
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| app.draw(f)).unwrap();
    term.backend().buffer().clone()
}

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

/// The screen, one string per row, trailing spaces stripped.
fn screen(app: &mut WatchApp) -> Vec<String> {
    let buf = draw(app);
    (0..buf.area.height).map(|y| row_text(&buf, y).trim_end().to_string()).collect()
}

/// The first screen row containing `needle`, and its index.
fn find_row(rows: &[String], needle: &str) -> Option<(u16, String)> {
    rows.iter().enumerate().find(|(_, r)| r.contains(needle)).map(|(i, r)| (i as u16, r.clone()))
}

fn must_row(app: &mut WatchApp, needle: &str) -> (u16, String) {
    let rows = screen(app);
    find_row(&rows, needle).unwrap_or_else(|| panic!("no row with {needle:?} in\n{}", rows.join("\n")))
}

/// The screen column where `needle` starts on row `y` (in cells).
fn col_of(buf: &Buffer, y: u16, needle: &str) -> u16 {
    let first = needle.chars().next().unwrap().to_string();
    let n = needle.chars().count() as u16;
    for x in 0..buf.area.width {
        let s: String = (x..(x + n).min(buf.area.width)).map(|i| buf[(i, y)].symbol()).collect();
        if s == needle || (buf[(x, y)].symbol() == first && s.starts_with(needle)) {
            return x;
        }
    }
    panic!("{needle:?} not on row {y}: {}", row_text(buf, y))
}

fn rgb(c: Option<Color>) -> RColor {
    match c.expect("a colour") {
        Color::Rgb(r, g, b) => RColor::Rgb(r, g, b),
        Color::Standard(n) | Color::EightBit(n) => RColor::Indexed(n),
    }
}

fn role(name: &str) -> RColor {
    rgb(Color::parse(theme().hex(name)))
}

fn status(app: &WatchApp) -> String {
    app.status_text().plain().to_string()
}

// ── synthetic Feed Events ───────────────────────────────────────────────────

fn at(seconds: i64) -> DateTime<Utc> {
    t0() + Duration::seconds(seconds)
}

fn file(sid: Option<&str>, path: &str, added: &str, removed: &str, when: i64, tool_id: &str) -> FeedEvent {
    let mut e = FeedEvent::new("file", at(when));
    e.session_id = sid.map(str::to_string);
    e.path = Some(path.into());
    e.change = Some("modify".into());
    e.added = added.into();
    e.removed = removed.into();
    e.restates = sid.is_none();
    e.tool_id = Some(tool_id.into()).filter(|s: &String| !s.is_empty());
    e
}

fn bash_call(sid: &str, cmd: &str, when: i64, tool_id: &str) -> FeedEvent {
    let mut e = FeedEvent::new("call", at(when));
    e.session_id = Some(sid.into());
    e.tool = Some("Bash".into());
    e.command = Some(cmd.into());
    e.tool_input = json!({"command": cmd}).as_object().cloned();
    e.tool_id = Some(tool_id.into());
    e
}

fn result(tool_id: &str, ok: bool, when: i64) -> FeedEvent {
    let mut e = FeedEvent::new("call_result", at(when));
    e.tool_id = Some(tool_id.into());
    e.ok = Some(ok);
    e
}

fn prompt(sid: &str, msg: &str, when: i64) -> FeedEvent {
    let mut e = FeedEvent::new("prompt", at(when));
    e.session_id = Some(sid.into());
    e.message = msg.into();
    e
}

fn commit(sha: &str, msg: &str, files: Vec<(&str, &str, &str)>, when: i64) -> FeedEvent {
    let mut e = FeedEvent::new("commit", at(when));
    e.sha = Some(sha.into());
    e.message = msg.into();
    e.files = files
        .into_iter()
        .map(|(p, a, r)| CommitFile { path: p.into(), change: "modify".into(), added: a.into(), removed: r.into() })
        .collect();
    e
}

fn fact(kind: &str, msg: &str, sha: Option<&str>, when: i64) -> FeedEvent {
    let mut e = FeedEvent::new(kind, at(when));
    e.message = msg.into();
    e.sha = sha.map(str::to_string);
    e
}

/// Enough live file events (each its own row) to overflow the feed.
fn flood(app: &mut WatchApp, n: i64, start: i64) {
    for i in 0..n {
        app.add_event(file(Some(S1), &format!("src/f{i}.py"), "x = 1", "", start + i * 40, &format!("f{i}")), false);
    }
}

// ═══ § 3 the feed: kind marks ══════════════════════════════════════════════

/// `✎` file — a file was written, edited, or deleted (session-claimed).
#[test]
fn mark_pencil_file_was_written_edited_or_deleted() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "src/x.py", "a = 1", "", 100, "e1"), false);
    let (y, row) = must_row(&mut app, "src/x.py");
    assert!(row.contains("✎  src/x.py  modify  +1"), "{row}");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "✎"), y)].fg, role("file"));
}

/// `~` amber file — the same, but git is the only witness, tagged
/// `~unattributed`.
#[test]
fn mark_tilde_amber_file_git_is_the_only_witness() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(None, "notes.md", "a", "", 100, ""), false);
    let (y, row) = must_row(&mut app, "notes.md");
    assert!(row.contains("·· ~  notes.md  modify  +1  ~unattributed"), "{row}");
    let buf = draw(&mut app);
    let tilde = &buf[(col_of(&buf, y, "~  notes"), y)];
    assert_eq!(tilde.fg, role("claim"));
    assert!(tilde.modifier.contains(Modifier::ITALIC | Modifier::BOLD));
}

/// `⏺` call — `$ cmd` for the shell tool, otherwise the tool's name and its
/// input; `✓`/`✗` when it returns; `▸ N lines` when there is more input.
#[test]
fn mark_record_call_is_a_tool_call_that_changed_no_file() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(bash_call(S1, "make lint", 100, "b1"), false);
    assert!(must_row(&mut app, "make lint").1.contains("⏺  $ make lint"));
    app.add_event(result("b1", true, 101), false);
    assert!(must_row(&mut app, "make lint").1.ends_with("$ make lint  ✓"));

    let mut mcp = FeedEvent::new("call", at(110));
    mcp.session_id = Some(S1.into());
    mcp.tool = Some("notion-search".into());
    mcp.args = "query  standup".into();
    mcp.tool_input = json!({"query": "standup", "limit": 5}).as_object().cloned();
    mcp.tool_id = Some("m1".into());
    app.add_event(mcp, false);
    app.add_event(result("m1", false, 111), false);
    let row = must_row(&mut app, "notion-search").1;
    // the header's argument is one line, whitespace squashed
    assert!(row.contains("⏺  notion-search  query standup  ✗"), "{row}");
    assert!(row.ends_with("▸ 2 lines"), "{row}");
}

/// `──` violet prompt — you typed something: a full-width chapter rule.
#[test]
fn mark_rule_violet_prompt_is_a_chapter() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(prompt(S1, "document the watch keys", 100), false);
    let (y, row) = must_row(&mut app, "you: document the watch keys");
    assert!(row.contains("── you: document the watch keys ─ 11111111 ───"), "{row}");
    assert!(row.ends_with(&format!("{} ──", at(100).with_timezone(&chrono::Local).format("%H:%M"))), "{row}");
    assert_eq!(row.chars().count(), (W - 2) as usize + 1, "full width: padding + content width");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "── you"), y)].fg, role("chapter"));
}

/// `⚑` gold commit — a new commit reached HEAD, `@<sha>` and its diff.
#[test]
fn mark_flag_gold_commit_reached_head() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(commit("abc1234", "teach alpha", vec![("alpha.py", "two\nthree", "one")], 100), false);
    let (y, row) = must_row(&mut app, "commit @abc1234");
    assert!(row.contains("⚑  commit @abc1234  teach alpha  1 file +2 −1"), "{row}");
    assert!(row.ends_with("▸ 1 file"), "{row}");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "⚑"), y)].fg, role("git"));
}

/// `⇧` gold push — commits left for a remote.
#[test]
fn mark_up_arrow_gold_push_left_for_a_remote() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(fact("push", "main  2 commits", Some("abc1234"), 100), false);
    let (y, row) = must_row(&mut app, "push main");
    assert!(row.contains("⇧  push main  2 commits  @abc1234"), "{row}");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "⇧"), y)].fg, role("git"));
}

/// `⑂` violet branch — branch switch, `old → new`.
#[test]
fn mark_fork_violet_branch_switch() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(fact("branch", "main → feature", None, 100), false);
    let (y, row) = must_row(&mut app, "branch main");
    assert!(row.contains("⑂  branch main → feature"), "{row}");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "⑂"), y)].fg, role("chapter"));
}

/// `~` amber unattributed — changed files git can't even diff.
#[test]
fn mark_tilde_amber_unattributed_git_cannot_diff() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(fact("unattributed", "blob.bin", None, 100), false);
    let (y, row) = must_row(&mut app, "blob.bin");
    assert!(row.contains("~  blob.bin  ~unattributed  (git cannot diff)"), "{row}");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "~  blob"), y)].fg, role("claim"));
}

/// `●` cyan session — a brand-new session log appeared in this repo.
#[test]
fn mark_dot_cyan_session_log_appeared() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    let mut e = FeedEvent::new("session", at(100));
    e.session_id = Some("33333333-0000-4000-8000-000000000003".into());
    e.title = "port the watch".into();
    app.add_event(e, false);
    let (y, row) = must_row(&mut app, "appeared");
    assert!(row.contains("●  session 33333333 appeared — port the watch"), "{row}");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "●"), y)].fg, role("address"));
}

/// `⑂` violet worktree — a worktree joined or left the watched set.
#[test]
fn mark_fork_violet_worktree_joined_or_left() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(fact("worktree", "agent-1 appeared — feature", None, 100), false);
    app.add_event(fact("worktree", "agent-1 removed", None, 140), false);
    let (y, row) = must_row(&mut app, "worktree agent-1 appeared");
    assert!(row.contains("⑂  worktree agent-1 appeared — feature"), "{row}");
    assert!(must_row(&mut app, "worktree agent-1 removed").1.contains("⑂  worktree agent-1 removed"));
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "⑂"), y)].fg, role("chapter"));
}

// ═══ § 3 the role table ════════════════════════════════════════════════════

/// primary — titles, prompt text, subjects, branch names.
#[test]
fn role_primary_titles_prompt_text_subjects_branch_names() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    let buf = draw(&mut app);
    let y = 1; // [1]'s header row
    let title = &buf[(col_of(&buf, y, "teach alpha to count"), y)];
    assert_eq!(title.fg, role("primary"));
    assert!(title.modifier.contains(Modifier::BOLD));
}

/// muted — verbs, labels, counts' nouns, directory segments.
#[test]
fn role_muted_verbs_labels_nouns_directories() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "src/x.py", "a", "", 100, "e1"), false);
    let (y, _) = must_row(&mut app, "src/x.py");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "src/"), y)].fg, role("muted"));
    assert_eq!(buf[(col_of(&buf, y, "modify"), y)].fg, role("muted"));
}

/// faint — gap gutter seconds, rules, separators, `▸`/`▾`.
#[test]
fn role_faint_gap_gutter_rules_separators_markers() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    let block: String = (0..20).map(|i| format!("l{i}")).collect::<Vec<_>>().join("\n");
    app.add_event(file(Some(S1), "src/w.py", "w", "", 100, "e0"), false);
    app.add_event(file(Some(S1), "src/x.py", &block, "", 140, "e1"), false);
    let (y, row) = must_row(&mut app, "src/x.py");
    assert!(row.contains("+40s"), "a 40s gap shows in the gutter: {row}");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "+40s"), y)].fg, role("faint"));
    assert_eq!(buf[(col_of(&buf, y, "▸ 20 lines"), y)].fg, role("faint"));
    assert_eq!(buf[(1, 3)].symbol(), "─", "the rule under the vitals band");
    assert_eq!(buf[(1, 3)].fg, role("faint"));
}

/// address (cyan) — Session Handles, everywhere they appear.
#[test]
fn role_address_session_handles() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, 1, "11111111"), 1)].fg, role("address"));
}

/// reference (grey) — commit hashes, `@`-sigiled.
#[test]
fn role_reference_commit_hashes() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(commit("abc1234", "subject", vec![], 100), false);
    let (y, _) = must_row(&mut app, "@abc1234");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "@abc1234"), y)].fg, role("reference"));
}

/// claim (amber, italic) — Briefs, `~unattributed`.
#[test]
fn role_claim_briefs_and_unattributed() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(None, "n.md", "a", "", 100, ""), false);
    let (y, _) = must_row(&mut app, "~unattributed");
    let buf = draw(&mut app);
    let c = &buf[(col_of(&buf, y, "~unattributed"), y)];
    assert_eq!(c.fg, role("claim"));
    assert!(c.modifier.contains(Modifier::ITALIC));
}

/// chapter (violet) — prompt rules, branch switches.
#[test]
fn role_chapter_prompt_rules_and_branch_switches() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(fact("branch", "main → b", None, 100), false);
    let (y, _) = must_row(&mut app, "branch main");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "branch "), y)].fg, role("chapter"));
    let (py, _) = find_row(&screen(&mut app), "you: fix the beta test").unwrap();
    assert_eq!(buf[(col_of(&buf, py, "you: "), py)].fg, role("chapter"));
}

/// added (green) — `+` gutter, `+N` counts, `✓`, `● LIVE`, fresh recency.
#[test]
fn role_added_gutter_counts_tick_live_chip_fresh_recency() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "src/x.py", "a", "", 100, "e1"), false);
    app.add_event(bash_call(S1, "true", 101, "b1"), false);
    app.add_event(result("b1", true, 102), false);
    let buf = draw(&mut app);
    let rows = screen(&mut app);
    let (y, _) = find_row(&rows, "src/x.py").unwrap();
    assert_eq!(buf[(col_of(&buf, y, "+1"), y)].fg, role("added"));
    assert_eq!(buf[(col_of(&buf, y + 1, "+ a"), y + 1)].fg, role("added"));
    let (y, _) = find_row(&rows, "$ true").unwrap();
    assert_eq!(buf[(col_of(&buf, y, "✓"), y)].fg, role("added"));
    let sy = H - 1;
    assert_eq!(buf[(col_of(&buf, sy, "● LIVE"), sy)].bg, role("live"));
    // fresh recency: [2]'s log grew 30s before the wall clock's 60s, [1]'s 50s
    *fx.wall.lock().unwrap() = t0() + Duration::seconds(45);
    app.tick_second();
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, 2, "15s ago"), 2)].fg, role("live"));
    assert_eq!(buf[(col_of(&buf, 1, "35s ago"), 1)].fg, role("muted"));
}

/// removed (red) — `−` gutter, `−N` counts, `✗`.
#[test]
fn role_removed_gutter_counts_cross() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "src/x.py", "a", "b", 100, "e1"), false);
    let (y, _) = must_row(&mut app, "src/x.py");
    let buf = draw(&mut app);
    assert_eq!(buf[(col_of(&buf, y, "−1"), y)].fg, role("removed"));
    assert_eq!(buf[(col_of(&buf, y + 1, "− b"), y + 1)].fg, role("removed"));
}

/// removed-field — the faint wash behind removed code, sign column to the
/// right edge, never on the gutter or lane (ADR 0004 § the removed-row field).
#[test]
fn role_removed_field_washes_removed_code() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "src/x.py", "a", "b", 100, "e1"), false);
    let (y, _) = must_row(&mut app, "src/x.py");
    let buf = draw(&mut app);
    let sign = col_of(&buf, y + 1, "− b");
    assert_eq!(sign, 15, "the sign column: padding + 14 cells of gutter");
    assert!((sign..W - 1).all(|x| buf[(x, y + 1)].bg == role("removed_bg")));
    assert!((0..sign).all(|x| buf[(x, y + 1)].bg != role("removed_bg")));
    assert!((0..W).all(|x| buf[(x, y + 2)].bg != role("removed_bg")), "added rows carry no field");
}

/// file — `✎` marks, bold basenames.
#[test]
fn role_file_marks_and_bold_basenames() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "src/x.py", "a", "", 100, "e1"), false);
    let (y, _) = must_row(&mut app, "src/x.py");
    let buf = draw(&mut app);
    let base = &buf[(col_of(&buf, y, "x.py") , y)];
    assert_eq!(base.fg, role("file"));
    assert!(base.modifier.contains(Modifier::BOLD));
    assert_eq!(buf[(col_of(&buf, y, ".py"), y)].fg, role("ext"));
}

/// git-truth (gold) — `⚑` commits, `⇧` pushes: facts outshine claims.
#[test]
fn role_git_truth_commits_and_pushes() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(commit("abc1234", "s", vec![], 100), false);
    app.add_event(fact("push", "main", None, 101), false);
    let buf = draw(&mut app);
    let rows = screen(&mut app);
    for mark in ["⚑", "⇧"] {
        let (y, _) = find_row(&rows, mark).unwrap();
        let c = &buf[(col_of(&buf, y, mark), y)];
        assert_eq!(c.fg, role("git"));
        assert!(c.modifier.contains(Modifier::BOLD));
    }
}

/// session hues (blue/pink/teal) — lane digit + bar, header number; sessions
/// past three get the digit only.
#[test]
fn role_session_hues_lane_digit_bar_and_header_number() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "src/a.py", "a", "", 90, "e0"), false);
    app.add_event(file(Some(S2), "src/b.py", "a", "", 100, "e1"), false);
    let (y, row) = must_row(&mut app, "src/b.py");
    assert!(row.starts_with("  +10s 2▏"), "{row}");
    let buf = draw(&mut app);
    let pink = rgb(Color::parse(SESSION_HUES[1].dark));
    assert_eq!(buf[(7, y)].symbol(), "2");
    assert_eq!(buf[(7, y)].fg, pink);
    assert_eq!(buf[(8, y)].fg, pink, "the bar wears the hue");
    assert_eq!(buf[(1, 2)].symbol(), "[");
    assert_eq!(buf[(2, 2)].fg, pink, "the header number wears it too");
    assert_eq!(buf[(1, 1)].fg, rgb(Color::parse(SESSION_HUES[0].dark)));
}

/// selection — the band under the selected event's lane bar, col 8, and the
/// bar thickens `▏` → `▎` (ADR 0004 § selection in the lane).
#[test]
fn role_selection_band_under_the_lane_bar() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "src/x.py", "a", "b", 100, "e1"), false);
    key(&mut app, KeyCode::Up);
    let (y, _) = must_row(&mut app, "src/x.py");
    let buf = draw(&mut app);
    for r in y..y + 3 {
        assert_eq!(buf[(8, r)].symbol(), "▎", "row {r}");
        assert_eq!(buf[(8, r)].bg, role("selection"), "row {r}");
        assert!((9..W - 2).all(|x| buf[(x, r)].bg != role("selection")), "the body is never washed");
    }
}

// ═══ § 3 what closes a Change Run ══════════════════════════════════════════

fn rows_for(app: &mut WatchApp, path: &str) -> usize {
    // `  path  `: the header's own spacing, so `a.py` never matches `alpha.py`
    screen(app).iter().filter(|r| r.contains(&format!("  {path}  "))).count()
}

/// any other event between two same-file events — a Call, another file, a
/// prompt chapter.
#[test]
fn close_run_any_other_event_between_two_same_file_events() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "a.py", "1", "", 100, "e1"), false);
    app.add_event(file(Some(S1), "a.py", "2", "", 101, "e2"), false);
    assert_eq!(rows_for(&mut app, "a.py"), 1, "consecutive same-file edits fold");
    assert!(must_row(&mut app, "  a.py  ").1.contains("+2  ×2"));
    app.add_event(bash_call(S1, "ls", 102, "b1"), false);
    app.add_event(file(Some(S1), "a.py", "3", "", 103, "e3"), false);
    assert_eq!(rows_for(&mut app, "a.py"), 2);
}

/// ~30 seconds since the run opened.
#[test]
fn close_run_thirty_seconds_since_the_run_opened() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "a.py", "1", "", 100, "e1"), false);
    app.add_event(file(Some(S1), "a.py", "2", "", 130, "e2"), false);
    assert_eq!(rows_for(&mut app, "a.py"), 1, "30s is still inside the window");
    app.add_event(file(Some(S1), "a.py", "3", "", 131, "e3"), false);
    assert_eq!(rows_for(&mut app, "a.py"), 2);
}

/// a different file, or a different session.
#[test]
fn close_run_a_different_file_or_a_different_session() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "a.py", "1", "", 100, "e1"), false);
    app.add_event(file(Some(S1), "b.py", "2", "", 101, "e2"), false);
    app.add_event(file(Some(S2), "b.py", "3", "", 102, "e3"), false);
    assert_eq!(rows_for(&mut app, "a.py"), 1);
    assert_eq!(rows_for(&mut app, "b.py"), 2);
}

/// the different witness — a session claim never folds into a git
/// observation.
#[test]
fn close_run_the_different_witness() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "a.py", "1", "", 100, "e1"), false);
    app.add_event(file(None, "a.py", "1", "", 101, ""), false);
    assert_eq!(rows_for(&mut app, "a.py"), 2);
}

/// the backfill boundary — nothing live grows a replayed run across the rule.
#[test]
fn close_run_the_backfill_boundary() {
    let fx = Fx::new();
    let alpha = format!("{}/alpha.py", fx.repo.p());
    fx.save(
        SessionLog::new(SessionOpts::new().cwd(fx.repo.p()).session_id(S1).start(t0()))
            .prompt("go")
            .edit_with(&alpha, EditOpts::new().input("old_string", json!("a\n")).input("new_string", json!("b\n"))),
        t0() + Duration::seconds(10),
    );
    let mut app = fx.app();
    assert!(app.has_boundary());
    let replayed = app.widgets().last().unwrap().event().clone();
    assert_eq!(replayed.kind, "file");
    let mut live = replayed.clone();
    live.backfill = false;
    live.when = replayed.when + Duration::seconds(1);
    live.tool_id = Some("live1".into());
    app.add_event(live, true);
    let rows = screen(&mut app);
    let n = rows.iter().filter(|r| r.contains("  alpha.py  ")).count();
    assert_eq!(n, 2, "{}", rows.join("\n"));
    let boundary = rows.iter().position(|r| r.contains("┈┈ backfill · ")).unwrap();
    let live_row = rows.iter().rposition(|r| r.contains("  alpha.py  ")).unwrap();
    assert!(live_row > boundary, "the live edit sits below the rule");
}

// ═══ § 3 the status bar: Activity State verbs ═══════════════════════════════

fn acting_app(fx: &Fx, log: SessionLog) -> WatchApp {
    fx.save(log, t0() + Duration::seconds(50));
    fx.app()
}

fn one_log(fx: &Fx) -> SessionLog {
    SessionLog::new(SessionOpts::new().cwd(fx.repo.p()).session_id(S1).start(t0()).step(Duration::seconds(1)))
}

fn assert_verb(app: &WatchApp, verb: &str) {
    let s = status(app);
    assert!(s.contains(&format!("[1] ⠋ {verb} ")), "status: {s}");
}

/// `thinking` — the model is composing, no tool call in flight.
#[test]
fn verb_thinking_the_model_is_composing() {
    let fx = Fx::new();
    let app = acting_app(&fx, one_log(&fx).prompt("go"));
    assert_verb(&app, "thinking");
}

/// `reading` — Read, Grep, Glob, WebFetch, WebSearch.
#[test]
fn verb_reading_read_grep_glob_webfetch_websearch() {
    let fx = Fx::new();
    let p = format!("{}/a.py", fx.repo.p());
    let app = acting_app(
        &fx,
        one_log(&fx).prompt("go").call_with("Read", CallOpts::new().mid_turn(true).input("file_path", json!(p))),
    );
    assert_verb(&app, "reading");
}

/// `writing` — Write, Edit, MultiEdit, NotebookEdit.
#[test]
fn verb_writing_write_edit_multiedit_notebookedit() {
    let fx = Fx::new();
    let p = format!("{}/a.py", fx.repo.p());
    let app = acting_app(
        &fx,
        one_log(&fx).prompt("go").edit_with(&p, EditOpts::new().tool("Write").input("content", json!("x\n")).mid_turn(true)),
    );
    assert_verb(&app, "writing");
}

/// `running` — Bash and its shell companions.
#[test]
fn verb_running_bash_and_its_shell_companions() {
    let fx = Fx::new();
    let app = acting_app(
        &fx,
        one_log(&fx).prompt("go").call_with("Bash", CallOpts::new().mid_turn(true).input("command", json!("sleep 9"))),
    );
    assert_verb(&app, "running");
    // and the spinner freezes once nothing has appended for FRESH seconds
    fx.advance(60.0);
    let mut app = app;
    app.refresh_status();
    assert!(status(&app).contains("[1] ⠿ running"), "{}", status(&app));
}

/// `acting` — any other tool, including MCP tools.
#[test]
fn verb_acting_any_other_tool() {
    let fx = Fx::new();
    let app = acting_app(
        &fx,
        one_log(&fx).prompt("go").call_with("mcp__notion__search", CallOpts::new().mid_turn(true).input("q", json!("x"))),
    );
    assert_verb(&app, "acting");
}

/// A settled session shows nothing at all: the absence is the answer.
#[test]
fn verb_absent_when_every_session_has_handed_its_turn_back() {
    let fx = Fx::two_sessions();
    let app = fx.app();
    let s = status(&app);
    assert!(!s.contains("[1]") && !s.contains("[2]"), "{s}");
}

// ═══ § 4 follow, or hold still ═════════════════════════════════════════════

/// `End` or `G` — go live: drop the selection, finish typing, follow again.
#[test]
fn key_end_or_capital_g_goes_live() {
    for code in [KeyCode::End, KeyCode::Char('G')] {
        let fx = Fx::two_sessions();
        let mut app = fx.app();
        app.add_event(file(Some(S1), "a.py", "a long line being typed", "", 100, "e1"), true);
        assert_eq!(app.animating(), 1);
        key(&mut app, KeyCode::Up);
        assert!(!app.following() && app.selected().is_some());
        key(&mut app, code);
        assert!(app.following());
        assert!(app.selected().is_none());
        assert_eq!(app.animating(), 0, "typing finished instantly");
        assert!(status(&app).contains("● LIVE"));
    }
}

/// `Home` or `g` — jump to the top of scrollback.
#[test]
fn key_home_or_g_jumps_to_the_top_of_scrollback() {
    for code in [KeyCode::Home, KeyCode::Char('g')] {
        let fx = Fx::two_sessions();
        let mut app = fx.app();
        flood(&mut app, 30, 100);
        assert!(app.max_scroll_y() > 0);
        key(&mut app, code);
        assert_eq!(app.scroll_y(), 0);
        assert!(!app.following());
        let rows = screen(&mut app);
        // rows 0–2 the band, 3 the rule, 4 the chapter's own blank margin
        assert!(rows[5].contains("you: teach alpha to count"), "the oldest event leads: {}", rows[5]);
        assert!(status(&app).contains("▲ SCROLLED"));
    }
}

// ═══ § 4 look back ═════════════════════════════════════════════════════════

/// `↑` or `k` — select the previous event (the first selects the newest).
#[test]
fn key_up_or_k_selects_the_previous_event() {
    for code in [KeyCode::Up, KeyCode::Char('k')] {
        let fx = Fx::two_sessions();
        let mut app = fx.app();
        app.add_event(file(Some(S1), "a.py", "1", "", 100, "e1"), false);
        app.add_event(file(Some(S1), "b.py", "1", "", 101, "e2"), false);
        key(&mut app, code);
        assert_eq!(app.selected().unwrap().event().path.as_deref(), Some("b.py"));
        assert!(!app.following(), "selecting holds the view");
        key(&mut app, code);
        assert_eq!(app.selected().unwrap().event().path.as_deref(), Some("a.py"));
        let (y, _) = must_row(&mut app, "  a.py  ");
        assert_eq!(draw(&mut app)[(8, y)].symbol(), "▎");
    }
}

/// `↓` or `j` — select the next event; past the last, go live.
#[test]
fn key_down_or_j_selects_the_next_event() {
    for code in [KeyCode::Down, KeyCode::Char('j')] {
        let fx = Fx::two_sessions();
        let mut app = fx.app();
        app.add_event(file(Some(S1), "a.py", "1", "", 100, "e1"), false);
        app.add_event(file(Some(S1), "b.py", "1", "", 101, "e2"), false);
        key(&mut app, code);
        assert!(app.selected().is_none(), "nothing selected: ↓ has nowhere to go");
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Up);
        key(&mut app, code);
        assert_eq!(app.selected().unwrap().event().path.as_deref(), Some("b.py"));
        key(&mut app, code);
        assert!(app.selected().is_none() && app.following(), "walking past the end goes live");
    }
}

/// `[` — jump to the previous chapter (prompt rule).
#[test]
fn key_left_bracket_jumps_to_the_previous_chapter() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    ch(&mut app, '[');
    assert_eq!(app.selected().unwrap().event().message, "fix the beta test");
    ch(&mut app, '[');
    assert_eq!(app.selected().unwrap().event().message, "teach alpha to count");
    ch(&mut app, '[');
    assert_eq!(app.selected().unwrap().event().message, "teach alpha to count", "no earlier chapter");
}

/// `]` — jump to the next chapter.
#[test]
fn key_right_bracket_jumps_to_the_next_chapter() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    key(&mut app, KeyCode::Home);
    ch(&mut app, ']');
    assert!(app.selected().is_none(), "with nothing selected there is no chapter after the end");
    ch(&mut app, '[');
    ch(&mut app, '[');
    ch(&mut app, ']');
    assert_eq!(app.selected().unwrap().event().message, "fix the beta test");
}

/// `PageUp` — scroll up a page.
#[test]
fn key_pageup_scrolls_up_a_page() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    flood(&mut app, 30, 100);
    let (max, page) = (app.max_scroll_y(), app.feed_height());
    key(&mut app, KeyCode::PageUp);
    assert_eq!(app.scroll_y(), max - page);
    assert!(!app.following());
    assert!(status(&app).contains(&format!("−{page} rows")), "{}", status(&app));
}

/// `PageDown` — scroll down a page (and reaching the bottom follows again).
#[test]
fn key_pagedown_scrolls_down_a_page() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    flood(&mut app, 60, 100);
    key(&mut app, KeyCode::Home);
    key(&mut app, KeyCode::PageDown);
    assert_eq!(app.scroll_y(), app.feed_height());
    assert!(!app.following());
    let mut presses = 1;
    while !app.following() && presses < 50 {
        key(&mut app, KeyCode::PageDown);
        presses += 1;
    }
    assert_eq!(app.scroll_y(), app.max_scroll_y());
    key(&mut app, KeyCode::PageDown);
    assert!(app.following(), "scrolling back to the bottom rejoins live");
}

/// mouse click — select the clicked event and expand it; on an open event its
/// header row or its left rail collapses it, and the body is text.
#[test]
fn mouse_click_selects_and_expands_the_clicked_event() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    let block: String = (0..20).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
    app.add_event(file(Some(S1), "a.py", &block, "", 100, "e1"), false);
    let (y, _) = must_row(&mut app, "  a.py  ");
    click(&mut app, 40, y + 2); // a preview row of the closed entry
    let sel = app.selected().unwrap();
    assert_eq!(sel.event().path.as_deref(), Some("a.py"));
    assert!(sel.expanded());
    assert!(!app.following());

    let (y, _) = must_row(&mut app, "  a.py  ");
    let (ly, _) = must_row(&mut app, "+ line 15");
    fx.advance(1.0);
    click(&mut app, 40, ly); // the open body is text: nothing
    assert!(app.selected().unwrap().expanded());
    fx.advance(1.0);
    click(&mut app, 5, ly); // the rail, beside any body line, folds it
    assert!(!app.selected().unwrap().expanded());
    fx.advance(1.0);
    let (y2, _) = must_row(&mut app, "  a.py  ");
    click(&mut app, 60, y2);
    assert!(app.selected().unwrap().expanded());
    fx.advance(1.0);
    let (y3, _) = must_row(&mut app, "  a.py  ");
    click(&mut app, 60, y3); // the header row folds it too
    assert!(!app.selected().unwrap().expanded());
    let _ = y;
}

/// drag / double click — select text; never expands or collapses. And the
/// click that refocuses the terminal is ignored.
#[test]
fn drag_or_double_click_never_expands_or_collapses() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    let block: String = (0..20).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
    app.add_event(file(Some(S1), "a.py", &block, "", 100, "e1"), false);
    let (y, _) = must_row(&mut app, "  a.py  ");
    // a drag: pressed on one cell, released on another
    mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 30, y + 2);
    mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 50, y + 3);
    assert!(app.selected().is_none());
    // a double click: the first click is real, the second is the reading gesture
    click(&mut app, 30, y + 2);
    assert!(app.selected().unwrap().expanded());
    click(&mut app, 30, y + 2);
    assert!(app.selected().unwrap().expanded(), "the second click of a double click is discarded");
    // the refocusing click
    fx.advance(1.0);
    let (y, _) = must_row(&mut app, "  a.py  ");
    app.focus_lost();
    app.focus_gained();
    click(&mut app, 30, y);
    assert!(app.selected().unwrap().expanded(), "the click that brought the window forward is not a gesture");
    fx.advance(0.6); // past REFOCUS_GRACE, and past the double-click window
    click(&mut app, 30, y);
    assert!(!app.selected().unwrap().expanded(), "past REFOCUS_GRACE clicks count again");
}

// ═══ § 4 see more of one thing ═════════════════════════════════════════════

/// `enter` — expand / collapse the selected event (commits: header → files →
/// diffs); with nothing selected, the newest expandable event.
#[test]
fn key_enter_expands_or_collapses_the_selected_event() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(commit("abc1234", "two files", vec![("a.py", "one", "zero"), ("b.py", "two", "")], 100), false);
    app.add_event(bash_call(S1, "ls", 101, "b1"), false); // one line: nothing to open
    key(&mut app, KeyCode::Enter);
    let rows = screen(&mut app);
    assert!(find_row(&rows, "▾ 2 files").is_some(), "the newest *expandable* event: the commit");
    assert!(find_row(&rows, "a.py  modify  +1 −1").is_some());
    key(&mut app, KeyCode::Enter);
    let rows = screen(&mut app);
    assert!(find_row(&rows, "− zero").is_some() && find_row(&rows, "+ two").is_some());
    key(&mut app, KeyCode::Enter);
    assert!(find_row(&screen(&mut app), "▸ 2 files").is_some(), "a third enter collapses it");
}

/// `d` — stat mode: headers only.
#[test]
fn key_d_stat_mode_headers_only() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "a.py", "one\ntwo", "", 100, "e1"), false);
    assert!(find_row(&screen(&mut app), "+ one").is_some());
    ch(&mut app, 'd');
    let rows = screen(&mut app);
    assert!(find_row(&rows, "+ one").is_none());
    assert!(find_row(&rows, "a.py").unwrap().1.ends_with("▸"));
    assert!(status(&app).contains("stat — headers only"));
    ch(&mut app, 'd');
    assert!(find_row(&screen(&mut app), "+ one").is_some());
}

/// `w` — wrap (on by default): long body lines fold onto further rows ⇄ clip.
#[test]
fn key_w_wrap_folds_or_clips_long_body_lines() {
    let fx = Fx::two_sessions();
    let mut app = fx.app_sized(60, 30);
    app.add_event(file(Some(S1), "w.py", &format!("x = {}", "y".repeat(90)), "", 100, "e1"), false);
    assert!(find_row(&screen(&mut app), "↳ yyyy").is_some());
    ch(&mut app, 'w');
    assert!(find_row(&screen(&mut app), "↳").is_none());
    assert!(status(&app).contains("no wrap — long lines clip"));
    ch(&mut app, 'w');
    assert!(find_row(&screen(&mut app), "↳ yyyy").is_some());
}

// ═══ § 4 focus on one session ══════════════════════════════════════════════

/// `1`–`9` — filter to that numbered Live Session; repo facts stay.
#[test]
fn key_one_to_nine_filters_to_that_numbered_live_session() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(commit("abc1234", "a fact", vec![], 100), false);
    ch(&mut app, '2');
    assert_eq!(app.filter_sid.as_deref(), Some(S2));
    let rows = screen(&mut app);
    assert!(find_row(&rows, "you: teach alpha").is_none(), "[1]'s chapter leaves the feed");
    assert!(find_row(&rows, "you: fix the beta test").is_some());
    assert!(find_row(&rows, "@abc1234").is_some(), "commits stay under every filter");
    assert!(rows[2].starts_with(" [2]▸"), "{}", rows[2]);
    assert!(status(&app).contains("filter [2] 22222222"));
    ch(&mut app, '7');
    assert_eq!(app.filter_sid.as_deref(), Some(S2), "no session 7: nothing changes");
}

/// `Tab` — cycle to the next session, then back to all.
#[test]
fn key_tab_cycles_to_the_next_session_then_back_to_all() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    key(&mut app, KeyCode::Tab);
    assert_eq!(app.filter_sid.as_deref(), Some(S1));
    key(&mut app, KeyCode::Tab);
    assert_eq!(app.filter_sid.as_deref(), Some(S2));
    key(&mut app, KeyCode::Tab);
    assert_eq!(app.filter_sid, None);
}

/// `Esc` or `0` — clear the filter.
#[test]
fn key_esc_or_zero_clears_the_filter() {
    for code in [KeyCode::Esc, KeyCode::Char('0')] {
        let fx = Fx::two_sessions();
        let mut app = fx.app();
        ch(&mut app, '1');
        assert!(app.filter_sid.is_some());
        key(&mut app, code);
        assert_eq!(app.filter_sid, None);
        assert!(find_row(&screen(&mut app), "you: fix the beta test").is_some());
    }
}

/// click a header session row — toggle its filter (and a refocusing click or
/// a drag through the band does not).
#[test]
fn click_a_header_session_row_toggles_its_filter() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    click(&mut app, 20, 2);
    assert_eq!(app.filter_sid.as_deref(), Some(S2));
    fx.advance(1.0);
    click(&mut app, 20, 2);
    assert_eq!(app.filter_sid, None);
    fx.advance(1.0);
    mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 20, 1);
    mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 30, 1);
    assert_eq!(app.filter_sid, None, "a drag through the band reads it");
    app.focus_lost();
    app.focus_gained();
    click(&mut app, 20, 1);
    assert_eq!(app.filter_sid, None, "the refocusing click");
}

// ═══ § 4 read the conversation ═════════════════════════════════════════════

/// `s` — open that session's Transcript in `less`: the selection's session
/// first, then the filter's, then the newest Live Session; nothing on a
/// git-only event with nothing else to fall back to.
#[test]
fn key_s_opens_the_session_transcript() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    ch(&mut app, '[');
    ch(&mut app, '[');
    ch(&mut app, 's');
    let text = app.take_transcript_request().expect("a transcript to page");
    assert!(text.contains("teach alpha to count"), "{text}");
    ch(&mut app, '2');
    key(&mut app, KeyCode::End);
    ch(&mut app, 's');
    assert!(app.take_transcript_request().unwrap().contains("fix the beta test"));
}

// ═══ § 4 change the typing speed ═══════════════════════════════════════════

/// `+` or `=` — 1.5× faster (up to 2000 chars/sec).
#[test]
fn key_plus_or_equals_types_faster() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    ch(&mut app, '+');
    assert_eq!(app.speed, BASE_SPEED * 1.5);
    assert!(status(&app).contains("240 c/s"));
    for _ in 0..20 {
        ch(&mut app, '=');
    }
    assert_eq!(app.speed, SPEED_MAX);
}

/// `-` — 1.5× slower (down to 40 chars/sec).
#[test]
fn key_minus_types_slower() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    ch(&mut app, '-');
    assert!((app.speed - BASE_SPEED / 1.5).abs() < 1e-9);
    for _ in 0..20 {
        ch(&mut app, '-');
    }
    assert_eq!(app.speed, SPEED_MIN);
}

/// The speed is a floor, not a ceiling (ADR 0004 § Motion never outlives
/// the data): every frame spends at least what would clear the whole queue's
/// debt within STALENESS_BOUND at the rate it is then owed — so setting 40 c/s
/// never shows the past slowly — and past SNAP_SPEED a burst lands at once.
#[test]
fn the_display_never_lags_the_log_by_more_than_the_staleness_bound() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    for _ in 0..10 {
        ch(&mut app, '-');
    }
    assert_eq!(app.speed, SPEED_MIN);
    let block: String = (0..12).map(|i| format!("{i:02} {}", "z".repeat(60))).collect::<Vec<_>>().join("\n");
    app.add_event(file(Some(S1), "big.py", &block, "", 100, "e1"), true);
    let pending = |app: &WatchApp| app.widgets().last().unwrap().row.pending_chars();
    let owed = pending(&app);
    assert!(owed > 700.0);
    fx.advance(0.05);
    app.tick();
    let spent = owed - pending(&app);
    assert!(spent >= owed / STALENESS_BOUND / 30.0 - 1e-9, "spent {spent} of {owed} in one frame");
    assert!(spent > SPEED_MIN / 30.0 * 2.0, "compressed well past the 40 c/s floor");

    // a burst past SNAP_SPEED × the bound lands in one frame: flash, no typing
    let huge: String = (0..12).map(|_| "q".repeat(3000)).collect::<Vec<_>>().join("\n");
    app.add_event(file(Some(S1), "huge.py", &huge, "", 200, "e2"), true);
    assert_eq!(app.animating(), 2);
    app.tick_animation();
    assert_eq!(app.animating(), 0, "everything owed landed at once");
}

// ═══ § 4 remember the keys ═════════════════════════════════════════════════

/// `?` — toggle the full key map as an overlay above the status bar.
#[test]
fn key_question_mark_toggles_the_key_map() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    let before = app.feed_height();
    ch(&mut app, '?');
    assert!(app.keymap_visible());
    let rows = screen(&mut app);
    let n = rows.len();
    assert!(rows[n - 2].contains("q                 quit; prints a parting snapshot"), "{}", rows[n - 2]);
    assert!(rows[n - 15].contains("↑ ↓ · j k · wheel select events"), "{}", rows[n - 15]);
    assert_eq!(app.feed_height(), before - 14, "the feed keeps flowing above it");
    ch(&mut app, '?');
    assert!(!app.keymap_visible());
}

// ═══ § 4 leave ═════════════════════════════════════════════════════════════

/// `q` — quit, and print the parting snapshot.
#[test]
fn key_q_quits_and_prints_the_parting_snapshot() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    ch(&mut app, 'q');
    assert!(app.quit);
    assert!(app.stream.parting_snapshot().starts_with("watched tt for "));
}

// ═══ § 4 there is no pause ═════════════════════════════════════════════════

/// Scrollback holds the view, never the stream: events keep landing beneath
/// the reader, `N new below` ticks, and the rows on screen do not move.
#[test]
fn scrolling_back_holds_the_view_while_events_keep_landing() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    flood(&mut app, 30, 100);
    key(&mut app, KeyCode::PageUp);
    let before = screen(&mut app);
    let y = app.scroll_y();
    for i in 0..5 {
        app.add_event(file(Some(S2), &format!("late{i}.py"), "x", "", 5000 + i, &format!("l{i}")), true);
    }
    app.refresh_status();
    assert_eq!(app.scroll_y(), y);
    let after = screen(&mut app);
    let feed = |rows: &[String]| rows[4..rows.len() - 1].to_vec();
    assert_eq!(feed(&before), feed(&after), "the view held still");
    assert_eq!(app.widgets().filter(|w| w.event().path.as_deref().is_some_and(|p| p.starts_with("late"))).count(), 5);
    assert!(status(&app).contains("5 new below"), "{}", status(&app));
}

// ═══ the whole screen, against Python's ════════════════════════════════════

/// Python's Watch on the same fixture (`Fx::two_sessions`), 100×24, driven
/// headless through Textual's Pilot with the wall clock at T0+60s and the
/// monotonic clock pinned — captured with `App.run_test()` and the
/// compositor's strips, trailing blanks stripped. `{p1}`/`{p2}` are the two
/// chapter rules' local `HH:MM`, `{now}` the boundary's local `HH:MM:SS`.
const PY_PLAIN: &str = " standup · tt   ⑂ main   ✎ 0 dirty                                                   watch 00:00:00
 [1]  11111111  teach alpha to count                                              ▁▁▁▁▁▁▁▂  50s ago
 [2]  22222222  fix the beta test                                                 ▁▁▁▁▁▁▁▁  30s ago
 ──────────────────────────────────────────────────────────────────────────────────────────────────









       1▏ ── you: teach alpha to count ─ 11111111 ──────────────────────────────────────── {p1} ──

       2▏ ── you: fix the beta test ─ 22222222 ─────────────────────────────────────────── {p2} ──
  +40s 1▏ ✎  alpha.py  modify  +2 −2
        ▏      − one
        ▏      −
        ▏      + two
  +20s 2▏ ⏺  $ uv run pytest

 ┈┈ backfill · 4 events replayed from log ┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈ {now} ┈ live below ┈┈
 ● LIVE                                                  ⏎ expand · d stat · [ ] chapter · ? keys";

/// The same after `↑ ↑` (Pilot `press("up")` twice).
const PY_SELECTED_TAIL: &str = "  +40s 1▎ ✎  alpha.py  modify  +2 −2
        ▎      − one
        ▎      −
        ▎      + two
  +20s 2▏ ⏺  $ uv run pytest

 ┈┈ backfill · 4 events replayed from log ┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈ {now} ┈ live below ┈┈
 ▲ SCROLLED   −0 rows · 0 new below                           G live · ⏎ expand · w clip · ? keys";

/// The same after `?` (Pilot `press("question_mark")`): the feed's last five
/// rows, then the key map, then the band.
const PY_KEYMAP_TAIL: &str = " ──────────────────────────────────────────────────────────────────────────────────────────────────
        ▏      −
        ▏      + two
  +20s 2▏ ⏺  $ uv run pytest

 ┈┈ backfill · 4 events replayed from log ┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈┈ {now} ┈ live below ┈┈
 ↑ ↓ · j k · wheel select events / scroll (leaves live-follow)
 enter · click     expand ⇄ collapse (commits: header → files → diffs)
 click the rail    collapse an open event from beside any body line
 drag · dbl click  select body text — never toggles; ctrl+c copies
 [ ]               jump to previous / next chapter
 G · End           jump to live, resume following
 g · Home          jump to the top of scrollback
 1–9 · Tab · Esc   filter to session (binds the id) · cycle · clear
 d                 toggle stat mode (headers only)
 w                 wrap on (default) ⇄ off: long body lines fold, marked ↳
 s                 open the session's Transcript in less
 + −               typing speed (capped by the ≤2.5s honesty rule)
 ?                 toggle this key map
 q                 quit; prints a parting snapshot
 ● LIVE                                                  ⏎ expand · d stat · [ ] chapter · ? keys";

fn fill(golden: &str, app: &WatchApp) -> String {
    let local = |t: DateTime<Utc>, f: &str| t.with_timezone(&chrono::Local).format(f).to_string();
    let prompts: Vec<DateTime<Utc>> =
        app.widgets().filter(|w| w.event().kind == "prompt").map(|w| w.event().when).collect();
    golden
        .replace("{p1}", &local(prompts[0], "%H:%M"))
        .replace("{p2}", &local(prompts[1], "%H:%M"))
        .replace("{now}", &local(t0() + Duration::seconds(60), "%H:%M:%S"))
}

/// Layout parity with the Textual app (the redesign specs as Python encodes
/// them): the raised band, the rule, a bottom-aligned feed with its chapter
/// margins and boundary rule, the docked status band — row for row.
#[test]
fn the_whole_screen_matches_python() {
    let fx = Fx::two_sessions();
    let mut app = fx.app_sized(100, 24);
    assert_eq!(screen(&mut app).join("\n"), fill(PY_PLAIN, &app));

    key(&mut app, KeyCode::Up);
    key(&mut app, KeyCode::Up);
    let rows = screen(&mut app);
    assert_eq!(rows[rows.len() - 8..].join("\n"), fill(PY_SELECTED_TAIL, &app));

    let mut app = fx.app_sized(100, 24);
    ch(&mut app, '?');
    let rows = screen(&mut app);
    assert_eq!(rows[3..].join("\n"), fill(PY_KEYMAP_TAIL, &app));
}

/// drag / double click — the reading gestures *select*: a drag marks the
/// cells it crossed (reverse video), a double click takes the whole entry, and
/// `ctrl+c` copies the selection through the terminal's clipboard escape.
#[test]
fn drag_or_double_click_selects_text_and_ctrl_c_copies_it() {
    let fx = Fx::two_sessions();
    let mut app = fx.app();
    app.add_event(file(Some(S1), "a.py", "alpha = 1\nbeta = 2", "", 100, "e1"), false);
    let (y, _) = must_row(&mut app, "+ alpha = 1");
    let buf = draw(&mut app);
    let x0 = col_of(&buf, y, "alpha");
    mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x0, y);
    mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), x0 + 3, y + 1);
    mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x0 + 3, y + 1);
    assert_eq!(app.selected_text().as_deref(), Some("alpha = 1\n       ▏      + beta"));
    let buf = draw(&mut app);
    assert!(buf[(x0, y)].modifier.contains(Modifier::REVERSED));
    assert!(!buf[(x0 - 1, y)].modifier.contains(Modifier::REVERSED));
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(app.take_copy_request().as_deref(), Some("alpha = 1\n       ▏      + beta"));
    assert!(!app.quit, "ctrl+c copies; it never quits");

    fx.advance(1.0);
    click(&mut app, x0, y);
    click(&mut app, x0, y);
    let whole = app.selected_text().unwrap();
    assert!(whole.contains("✎  a.py  modify  +2") && whole.ends_with("+ beta = 2"), "{whole}");
    assert_eq!(standup::watchui::base64(b"ab\n"), "YWIK");
}
