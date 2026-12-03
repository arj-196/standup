//! The Triage Inbox, the `<repo>` drill-down and the cost views' text — the
//! render-owed halves of `tests/test_cost.py` (2 cases), the frozen text of
//! `tests/test_cost_golden.py` (overview and drill-down), the inbox half of
//! `tests/test_artifacts.py::test_every_surface_hedges_a_stale_claim_in_the_same_words`,
//! and golden full renders.
//!
//! **Goldens.** `tests/render/<case>.txt` is Python's own output for the same
//! model objects, written by `tests/render/gen_golden.py`; [`entries`],
//! [`briefs`] and [`projects`] below build those objects field for field, and
//! each `golden_*` case renders with the style, width and `now` pinned and
//! compares byte for byte. Regenerate with
//! `uv run python rust/tests/render/gen_golden.py . rust/tests/render`
//! from the repo root. `humanize` prints local time, so this binary runs
//! under `TZ=UTC`, as the generator does.
//!
//! `test_artifacts.py::test_both_artifacts_render_as_marked_claims` has no
//! inbox half: its Transcript half is in `transcript.rs`, its `audit` half is
//! owed by `cli` (`_render_audit`).

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/sessions.rs"]
mod sessions;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::SystemTime;

use chrono::{DateTime, Duration, TimeZone, Utc};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Value};

use home::FakeHome;
use sessions::{an_hour_ago, fixture_session, fixture_session_with, FixtureOpts, SessionLog, SessionOpts, TurnOpts};
use standup::artifacts;
use standup::brief;
use standup::cache::{DerivedCache, NullCache};
use standup::clock::{self, Timestamp};
use standup::cost::{self, group_by_project, scan_session_costs, Order, ProjectCost, SessionCost};
use standup::logs::UsageTotals;
use standup::loops::Loop;
use standup::models::{Attribution, Brief, Checkout, Commit, PendingFile, RepoEntry, Session};
use standup::rates::TurnTokens;
use standup::render::*;
use standup::termout::{self, Style};

// ── harness ────────────────────────────────────────────────────────────────

/// `TZ=UTC` for the whole test binary, once: `humanize` prints local time.
fn utc() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("TZ", "UTC"));
}

fn plain() -> Style {
    Style::new(false)
}

fn golden(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/render").join(format!("{name}.txt"));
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

fn set_mtime(path: &Path, when: DateTime<Utc>) {
    File::options().write(true).open(path).unwrap().set_modified(SystemTime::from(when)).unwrap();
}

// ── the golden fixture (gen_golden.py builds the same objects) ─────────────

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap()
}

fn since() -> DateTime<Utc> {
    now() - Duration::days(7)
}

fn ago(d: Duration) -> DateTime<Utc> {
    now() - d
}

const LONG: &str = "Réécrire le moteur de rendu — un titre ünïcode bien trop long pour 40 colonnes";
const S1: &str = "5e55a001-0000-4000-8000-000000000001";
const S2: &str = "c0de0002-0000-4000-8000-000000000002";
const S3: &str = "fade0003-0000-4000-8000-000000000003";
const S4: &str = "b1ef0004-0000-4000-8000-000000000004";

fn att(tier: &str, sid: &str, title: &str, when: DateTime<Utc>, agent: &str) -> Attribution {
    Attribution { tier: tier.into(), session_id: sid.into(), title: title.into(), when: Some(when), agent: agent.into() }
}

fn a1() -> Attribution {
    att("likely", S1, "Gamma module", ago(Duration::hours(2)), "claude")
}
fn a2() -> Attribution {
    att("exact", S2, "Port the rollout reader", ago(Duration::days(1) + Duration::hours(3)), "codex")
}
fn a3() -> Attribution {
    att("likely", S3, LONG, ago(Duration::days(3)), "claude")
}
fn a4() -> Attribution {
    att("likely", S4, "Ship the release", ago(Duration::days(9)), "claude")
}

fn commit(short: &str, subject: &str, when: DateTime<Utc>, attrs: Vec<Attribution>) -> Commit {
    let mut c = Commit::new(format!("{short}{}", "0".repeat(33)), short, subject, when);
    c.attributions = attrs;
    c
}

fn pf(code: &str, path: &str, attrs: Vec<Attribution>) -> PendingFile {
    PendingFile { code: code.into(), path: path.into(), attributions: attrs }
}

fn checkout(path: &str, branch: &str, is_main: bool, pending: Vec<PendingFile>, unpushed: Vec<Commit>) -> Checkout {
    Checkout { path: path.into(), branch: branch.into(), is_main, pending, unpushed }
}

fn entry(name: &str, checkouts: Vec<Checkout>, done: Vec<Commit>, has_remote: bool) -> RepoEntry {
    RepoEntry { name: name.into(), main_path: format!("/srv/code/{name}"), checkouts, done, has_remote }
}

fn entries() -> Vec<RepoEntry> {
    let d = Duration::days;
    let h = Duration::hours;
    let tt = entry(
        "tt",
        vec![checkout(
            "/srv/code/tt",
            "main",
            true,
            vec![
                pf(" M", "alpha.py", vec![a1()]),
                pf(" M", "src/beta/gamma.py", vec![a1(), a2()]),
                pf("A ", "src/beta/delta.py", vec![a1(), a2(), a3()]),
                pf("??", "docs/a/b/c.md", vec![a1()]),
                pf(" D", "tests/t.py", vec![a1()]),
                pf("M ", "lib/x.rs", vec![a2()]),
                pf("", "notes.txt", vec![]),
            ],
            vec![commit("854ccbc", "Teach gamma to count", ago(h(1)), vec![a1()])],
        )],
        vec![commit("1394930", "Health route", ago(d(2)), vec![a1()])],
        true,
    );
    let app = entry(
        "app",
        vec![
            checkout("/srv/code/app", "main", true, vec![pf(" M", "app.py", vec![a3()])], vec![]),
            checkout(
                "/srv/code/app-wt",
                "feature/long-branch-name",
                false,
                vec![pf("??", "feature.py", vec![]), pf(" M", "core/engine/run.py", vec![a3(), a1()])],
                vec![
                    commit("c7da495", "Scaffold the feature", ago(d(3)), vec![]),
                    commit("ecdd918", "Bump version", ago(d(3) + h(1)), vec![a3(), a1(), a2()]),
                ],
            ),
        ],
        vec![],
        true,
    );
    let ship = entry(
        "ship",
        vec![checkout(
            "/srv/code/ship",
            "release",
            true,
            vec![],
            vec![
                commit("aaaa001", "Cut 1.0", ago(d(4)), vec![a4()]),
                commit("aaaa002", "Changelog", ago(d(4) + h(1)), vec![a4()]),
                commit("aaaa003", "By hand", ago(d(5)), vec![]),
                commit("aaaa004", "Fix the build", ago(d(6)), vec![a2()]),
            ],
        )],
        vec![],
        true,
    );
    let pm = entry(
        "ProjectManagement",
        vec![checkout(
            "/srv/code/ProjectManagement",
            "main",
            true,
            vec![],
            vec![commit("bbbb001", "Plan the quarter", ago(h(5)), vec![])],
        )],
        vec![],
        true,
    );
    let api = entry(
        "api",
        vec![checkout("/srv/code/api", "main", true, vec![], vec![])],
        vec![
            commit("cccc001", "Add the health route", ago(d(1)), vec![a1(), a2(), a3()]),
            commit("cccc002", "Unattributed tidy", ago(d(2)), vec![]),
        ],
        true,
    );
    let local = entry(
        "local",
        vec![checkout("/srv/code/local", "main", true, vec![], vec![])],
        vec![commit("dddd001", "Local only", ago(d(1)), vec![a4()])],
        false,
    );
    vec![tt, app, ship, pm, api, local]
}

fn brief_of(sid: &str, objective: &str, status: Option<&str>, stale: bool) -> Brief {
    Brief { status: status.map(str::to_owned), stale, ..Brief::new(sid, objective) }
}

fn briefs() -> Briefs {
    let mut m = IndexMap::new();
    m.insert(S1.to_string(), brief_of(S1, "Teach gamma to count, then wire it into the inbox", Some("in-progress"), false));
    m.insert(S2.to_string(), brief_of(S2, "Rollout reader", None, true));
    m.insert(S3.to_string(), brief_of(S3, "Rewrite the renderer", Some("blocked"), true));
    m.insert(S4.to_string(), brief_of(S4, "", Some("done"), false));
    m
}

fn usage(cost: f64, by_model: &[(&str, f64)], tokens: [i64; 4], turns: i64, unpriced: i64) -> UsageTotals {
    UsageTotals {
        turns,
        unpriced_turns: unpriced,
        cost,
        by_model: by_model.iter().map(|(m, c)| (m.to_string(), *c)).collect(),
        tokens: TurnTokens { input: tokens[0], output: tokens[1], cache_write: tokens[2], cache_read: tokens[3] },
    }
}

fn session(sid: &str, title: &str, agent: &str, brief: Option<Brief>) -> Session {
    Session {
        cwd: Some("/srv/code/tt".into()),
        agent: agent.into(),
        custom_title: Some(title.into()),
        brief,
        ..Session::new(sid, format!("/logs/{sid}.jsonl"))
    }
}

fn a_loop(label: &str, ngram: &[&str], iterations: i64, turns: i64, cost: f64, unpriced: i64) -> Loop {
    Loop {
        label: label.into(),
        ngram: ngram.iter().map(|s| s.to_string()).collect(),
        iterations,
        turns,
        cost,
        unpriced_turns: unpriced,
        tool_ids: vec![],
    }
}

fn projects() -> Vec<ProjectCost> {
    let b = briefs();
    let mut tt = ProjectCost::new("/srv/code/tt", "tt", "/srv/code/tt");
    tt.sessions = vec![
        SessionCost {
            session: session(S1, "Gamma module", "claude", Some(b[S1].clone())),
            usage: usage(
                1234.5678,
                &[("claude-opus-4-8", 1000.25), ("claude-opus-5", 200.0), ("claude-sonnet-5", 34.3178)],
                [1_250_000, 999_500, 12_345, 987],
                40,
                2,
            ),
            subagents: 3,
            last_turn: Some(ago(Duration::hours(2))),
            loops: vec![
                a_loop("Bash pytest", &["Bash pytest"], 6, 6, 12.5, 0),
                a_loop("Read→Edit src/standup", &["Read", "Edit"], 4, 8, 3.25, 2),
            ],
        },
        SessionCost {
            session: session(S2, "Port the rollout reader", "codex", Some(b[S3].clone())),
            usage: usage(0.5, &[("gpt-5-codex", 0.5)], [12, 340, 0, 28_000], 1, 0),
            subagents: 1,
            last_turn: Some(ago(Duration::days(1) + Duration::hours(3))),
            loops: vec![a_loop("Bash cargo test", &["Bash cargo"], 3, 3, 0.25, 1)],
        },
        SessionCost {
            session: session(S3, LONG, "claude", None),
            usage: usage(0.0, &[], [0, 0, 0, 0], 0, 3),
            subagents: 0,
            last_turn: None,
            loops: vec![],
        },
    ];
    tt.brief_overhead = 0.42;
    tt.brief_count = 2;
    tt.audit_overhead = 1.5;
    tt.audit_count = 1;
    let mut other = ProjectCost::new("/srv/other", "other", "/srv/other");
    other.sessions = vec![SessionCost {
        session: session(S4, "Long output", "claude", None),
        usage: usage(3.0128, &[("claude-fable-5", 3.0128)], [900, 120_000, 1_000, 4_000], 1, 0),
        subagents: 0,
        last_turn: Some(ago(Duration::days(9))),
        loops: vec![],
    }];
    vec![tt, other]
}

fn all_sessions() -> Vec<SessionCost> {
    projects().into_iter().flat_map(|p| p.sessions).collect()
}

// ── golden full renders ────────────────────────────────────────────────────

fn overview(color: bool, width: usize, show_all: bool, window: &str, b: Option<&Briefs>) -> String {
    utc();
    render_overview_in(&entries(), since(), now(), show_all, window, b, &Style::new(color), width)
}

fn detail(i: usize, color: bool, width: usize, show_all: bool, window: &str, handle: Option<&str>) -> String {
    utc();
    let b = briefs();
    render_detail_in(&entries()[i], now(), show_all, window, Some(&b), handle, &Style::new(color), width)
}

#[test]
fn golden_overview_plain_80() {
    assert_golden("overview_plain_80", &overview(false, 80, false, "7d", Some(&briefs())));
}

#[test]
fn golden_overview_plain_40() {
    assert_golden("overview_plain_40", &overview(false, 40, false, "7d", Some(&briefs())));
}

#[test]
fn golden_overview_color_120_all() {
    assert_golden("overview_color_120_all", &overview(true, 120, true, "2w", Some(&briefs())));
}

#[test]
fn golden_overview_plain_80_all_since() {
    assert_golden("overview_plain_80_all_since", &overview(false, 80, true, "yesterday", None));
}

#[test]
fn golden_overview_color_40_all() {
    assert_golden("overview_color_40_all", &overview(true, 40, true, "7d", Some(&briefs())));
}

#[test]
fn golden_overview_empty_plain_80_all() {
    utc();
    let text = render_overview_in(&[], since(), now(), true, "7d", None, &plain(), 80);
    assert_golden("overview_empty_plain_80_all", &text);
}

#[test]
fn golden_detail_tt_plain_80() {
    assert_golden("detail_tt_plain_80", &detail(0, false, 80, false, "7d", Some("tt")));
}

#[test]
fn golden_detail_tt_color_40_all() {
    assert_golden("detail_tt_color_40_all", &detail(0, true, 40, true, "3d", Some("t")));
}

#[test]
fn golden_detail_app_plain_120() {
    assert_golden("detail_app_plain_120", &detail(1, false, 120, false, "7d", None));
}

#[test]
fn golden_detail_app_color_80_all() {
    // an empty handle falls back to the name, as Python's `handle or entry.name`
    assert_golden("detail_app_color_80_all", &detail(1, true, 80, true, "7d", Some("")));
}

#[test]
fn golden_detail_ship_plain_40() {
    utc();
    let text = render_detail_in(&entries()[2], now(), true, "7d", None, None, &plain(), 40);
    assert_golden("detail_ship_plain_40", &text);
}

#[test]
fn golden_detail_api_plain_80_all() {
    utc();
    let text = render_detail_in(&entries()[4], now(), true, "2026-06-01", None, None, &plain(), 80);
    assert_golden("detail_api_plain_80_all", &text);
}

#[test]
fn golden_detail_local_plain_80() {
    utc();
    let text = render_detail_in(&entries()[5], now(), false, "7d", None, None, &plain(), 80);
    assert_golden("detail_local_plain_80", &text);
}

#[test]
fn golden_detail_local_color_80_all() {
    utc();
    let text = render_detail_in(&entries()[5], now(), true, "7d", None, None, &Style::new(true), 80);
    assert_golden("detail_local_color_80_all", &text);
}

#[test]
fn golden_cost_overview_plain_100() {
    utc();
    let text = render_cost_overview_in(&projects(), "June 2026", now(), Order::Cost, &plain(), 100);
    assert_golden("cost_overview_plain_100", &text);
}

#[test]
fn golden_cost_overview_color_40_recent() {
    utc();
    let text = render_cost_overview_in(&projects(), "last 30d", now(), Order::Recent, &Style::new(true), 40);
    assert_golden("cost_overview_color_40_recent", &text);
}

#[test]
fn golden_cost_overview_plain_120_recent() {
    utc();
    let text = render_cost_overview_in(&projects(), "all time", now(), Order::Recent, &plain(), 120);
    assert_golden("cost_overview_plain_120_recent", &text);
}

#[test]
fn golden_cost_overview_empty_plain_20() {
    utc();
    let text = render_cost_overview_in(&[], "June 2026", now(), Order::Cost, &plain(), 20);
    assert_golden("cost_overview_empty_plain_20", &text);
}

#[test]
fn golden_cost_detail_plain_100() {
    utc();
    let text = render_cost_detail_in(&projects()[0], "June 2026", now(), Order::Cost, &plain(), 100);
    assert_golden("cost_detail_plain_100", &text);
}

#[test]
fn golden_cost_detail_color_80_recent() {
    utc();
    let text =
        render_cost_detail_in(&projects()[0], "since yesterday", now(), Order::Recent, &Style::new(true), 80);
    assert_golden("cost_detail_color_80_recent", &text);
}

#[test]
fn golden_cost_detail_plain_40() {
    utc();
    let text = render_cost_detail_in(&projects()[0], "June 2026", now(), Order::Cost, &plain(), 40);
    assert_golden("cost_detail_plain_40", &text);
}

#[test]
fn golden_cost_detail_other_plain_80() {
    utc();
    let text = render_cost_detail_in(&projects()[1], "June 2026", now(), Order::Cost, &plain(), 80);
    assert_golden("cost_detail_other_plain_80", &text);
}

#[test]
fn golden_cost_footer_plain_120() {
    assert_golden("cost_footer_plain_120", &render_cost_footer_in(&all_sessions(), "7d", &plain(), 120));
}

#[test]
fn golden_cost_footer_color_60() {
    let text = render_cost_footer_in(&all_sessions(), "yesterday", &Style::new(true), 60);
    assert_golden("cost_footer_color_60", &text);
}

#[test]
fn golden_cost_footer_plain_30() {
    assert_golden("cost_footer_plain_30", &render_cost_footer_in(&all_sessions(), "2w", &plain(), 30));
}

#[test]
fn golden_cost_footer_empty_plain_80() {
    assert_golden("cost_footer_empty_plain_80", &render_cost_footer_in(&[], "7d", &plain(), 80));
}

// ── the never-wrap rule ────────────────────────────────────────────────────

/// No clamped line exceeds the width, in any view — content grows vertically,
/// never wraps (CONTEXT.md, "Resume"). Widths in code points. The short fixed
/// lines Python leaves unclamped (section heads, the footer hint) are skipped,
/// exactly the ones `render.py` never passes through `clamp`.
#[test]
fn no_line_exceeds_the_width() {
    utc();
    let b = briefs();
    for width in [40usize, 80, 120] {
        for color in [false, true] {
            let st = Style::new(color);
            let mut texts = vec![
                render_overview_in(&entries(), since(), now(), true, "7d", Some(&b), &st, width),
                render_cost_overview_in(&projects(), "June 2026", now(), Order::Recent, &st, width),
                render_cost_footer_in(&all_sessions(), "7d", &st, width),
            ];
            for e in &entries() {
                texts.push(render_detail_in(e, now(), true, "7d", Some(&b), Some("x"), &st, width));
            }
            for p in &projects() {
                texts.push(render_cost_detail_in(p, "June 2026", now(), Order::Cost, &st, width));
            }
            for t in &texts {
                for line in t.split('\n') {
                    let bare = termout::ansi_re().replace_all(line, "");
                    if bare.ends_with("read the changes") || bare.starts_with("unpushed · ") {
                        continue;
                    }
                    assert!(termout::visible_len(line) <= width, "width {width}: {line:?}");
                }
            }
        }
    }
}

// ── humanize ───────────────────────────────────────────────────────────────

/// Python's `humanize`, at each of its four distances (local time, here UTC).
#[test]
fn humanize_names_the_distance() {
    utc();
    let n = now();
    assert_eq!(humanize(None, n), "");
    assert_eq!(humanize(Some(ago(Duration::hours(2))), n), "10:00");
    assert_eq!(humanize(Some(n + Duration::hours(3)), n), "15:00"); // a future stamp reads as today
    assert_eq!(humanize(Some(ago(Duration::days(1))), n), "yesterday 12:00");
    assert_eq!(humanize(Some(ago(Duration::hours(12) + Duration::minutes(1))), n), "yesterday 23:59");
    assert_eq!(humanize(Some(ago(Duration::days(6))), n), "Tue 12:00");
    assert_eq!(humanize(Some(ago(Duration::days(7))), n), "Jun 08");
    assert_eq!(humanize(Some(ago(Duration::days(200))), n), "Nov 27");
}

// ── test_cost.py: the render halves ────────────────────────────────────────

fn yesterday() -> DateTime<Utc> {
    clock::now() - Duration::days(1)
}

fn session_log(cwd: &str) -> SessionLog {
    fixture_session_with(cwd, FixtureOpts::new().start(an_hour_ago()))
}

/// `test_a_recent_ordered_view_says_so`: the header gains `by recency` in
/// both views, and the default view stays unmarked — a re-ordered money
/// column must never read as mis-sorted.
#[test]
fn a_recent_ordered_view_says_so() {
    let home = FakeHome::new();
    session_log("/tmp/tt").save(&home.projects_dir());
    let n = clock::now();

    let scs = scan_session_costs(home.projects_dir(), yesterday(), &mut NullCache);
    let projects = group_by_project(scs, Order::from_name("recent"));

    let first = |t: String| t.split('\n').next().unwrap().to_string();
    let overview = render_cost_overview_in(&projects, "this month", n, Order::Recent, &plain(), 100);
    assert!(first(overview).contains("by recency"));
    let detail = render_cost_detail_in(&projects[0], "this month", n, Order::Recent, &plain(), 100);
    assert!(first(detail).contains("by recency"));
    // the default view stays unmarked
    assert!(!render_cost_overview_in(&projects, "this month", n, Order::Cost, &plain(), 100).contains("by recency"));
}

/// `test_the_drill_down_marks_the_fold`: the token line says how many subagent
/// transcripts it includes (ADR 0002 § subagent usage).
#[test]
fn the_drill_down_marks_the_fold() {
    let home = FakeHome::new();
    let pd = home.projects_dir();
    let parent = session_log("/tmp/tt");
    let agent = SessionLog::new(SessionOpts::new().session_id("a1").cwd("/tmp/tt").sidechain(true).start(an_hour_ago()))
        .turn("delegated");
    parent.save(&pd);
    agent.save_subagent(&pd, &parent);

    let scs = scan_session_costs(&pd, yesterday(), &mut NullCache);
    assert_eq!(scs.len(), 1);
    let projects = group_by_project(scs, Order::Cost);
    assert_eq!(projects.len(), 1);
    let text = render_cost_detail_in(&projects[0], "this month", clock::now(), Order::Cost, &plain(), 100);

    assert!(text.contains("incl 1 subagent"));
}

// ── test_cost_golden.py: the frozen text ───────────────────────────────────

fn big() -> Value {
    json!({"input_tokens": 900, "output_tokens": 120_000,
           "cache_read_input_tokens": 4_000, "cache_creation_input_tokens": 1_000})
}

fn log_at(session_id: &str, cwd: &str, sidechain: bool, start: DateTime<Utc>) -> SessionLog {
    SessionLog::new(SessionOpts::new().session_id(session_id).cwd(cwd).sidechain(sidechain).start(start))
}

/// Three Sessions over two projects: a delegating one, one that spent a turn
/// on a model the Rate Card has no row for, and one elsewhere.
fn golden_universe(pd: &Path) {
    let now = clock::now();
    let parent = log_at("aaaaaaaa-0000-4000-8000-000000000001", "/tmp/tt", false, now - Duration::hours(3))
        .prompt("fan the work out")
        .ai_title("Heavy lifting")
        .turn("spawning")
        .turn("reporting");
    let sub = log_at("a1", "/tmp/tt", true, now - Duration::hours(2)).turn("delegated");
    parent.save(pd);
    sub.save_subagent(pd, &parent);

    log_at("bbbbbbbb-0000-4000-8000-000000000002", "/tmp/tt", false, now - Duration::hours(1))
        .prompt("try the new model")
        .turn_with("from the future", TurnOpts::new().model("claude-nova-6"))
        .turn("and back again")
        .save(pd);

    log_at("cccccccc-0000-4000-8000-000000000003", "/tmp/other", false, now - Duration::minutes(30))
        .prompt("write the long one")
        .custom_title("Long output")
        .turn_with("at length", TurnOpts::new().model("claude-opus-5").usage(big()))
        .save(pd);
}

/// `standup cost -s 30d`'s pipeline, as `cli._cmd_cost` runs it.
fn golden_projects(home: &FakeHome, c: &mut dyn DerivedCache) -> Vec<ProjectCost> {
    let window_start = clock::now() - Duration::days(30);
    let scs = scan_session_costs(home.projects_dir(), window_start, c);
    let mut projects = group_by_project(scs, Order::Cost);
    cost::attach_briefs_in(&mut projects, &brief::STORE.rooted_at(home.standup_root()));
    cost::attach_audit_overhead_in(&mut projects, &standup::audit::STORE.rooted_at(home.standup_root()));
    cost::attach_loops(projects.iter_mut().flat_map(|p| p.sessions.iter_mut()), c);
    projects
}

/// Wall-clock stamps normalised, as the Python goldens do: `humanize` prints
/// local `HH:MM`; the recency *position* is pinned by the ordering tests.
fn normalise(text: &str) -> String {
    let re = Regex::new(r"(?:yesterday |[A-Z][a-z]{2} )?\d\d:\d\d").unwrap();
    re.replace_all(text, "<time>").into_owned()
}

const OVERVIEW: &str = "\
COST · last 30d
notional API-equivalent load — not money paid (real spend: claude.ai)

  $3.01  other   1 session   opus 100%
  $0.07  tt   2 sessions   sonnet 100%
  ─────
  $3.08  total  ·  opus $3.01 · sonnet $0.07
";

const DETAIL: &str = "\
tt — $0.07 notional · last 30d
notional API-equivalent load — not money paid (real spend: claude.ai)

  $0.05  aaaaaaaa  \"Heavy lifting\"  sonnet  cache-heavy
         in 36 · out 1k · cache-w 10k · cache-r 84k · incl 1 subagent · <time>
         standup session aaaaaaaa

  $0.02  bbbbbbbb  \"try the new model\"  sonnet  cache-heavy
         in 12 · out 340 · cache-w 4k · cache-r 28k · <time>
         standup session bbbbbbbb

";

/// `test_the_overview_is_what_it_was`: what `standup cost -s 30d` printed
/// before the cost view moved onto the shared reading, at `COLUMNS=100`
/// (`print` adds the trailing newline).
#[test]
fn the_overview_is_what_it_was() {
    let home = FakeHome::new();
    golden_universe(&home.projects_dir());
    let projects = golden_projects(&home, &mut NullCache);

    let out = render_cost_overview_in(&projects, "last 30d", clock::now(), Order::Cost, &plain(), 100) + "\n";

    assert_eq!(normalise(&out), OVERVIEW);
}

/// `test_the_drill_down_is_what_it_was`: `standup cost tt -s 30d`.
#[test]
fn the_drill_down_is_what_it_was() {
    let home = FakeHome::new();
    golden_universe(&home.projects_dir());
    let projects = golden_projects(&home, &mut NullCache);
    let tt = projects.iter().find(|p| p.name == "tt").unwrap();

    let out = render_cost_detail_in(tt, "last 30d", clock::now(), Order::Cost, &plain(), 100) + "\n";

    assert_eq!(normalise(&out), DETAIL);
}

// ── test_artifacts.py: the inbox half ──────────────────────────────────────

/// `test_every_surface_hedges_a_stale_claim_in_the_same_words`, the inbox
/// spelling: the claim is `~`-marked and hedged in the short spelling its
/// one-line layout has room for, never the long one (ADR 0003 § the shared
/// model). Python calls `render._brief_line(b, st, 100, "  ")`; here the same
/// line is read off the inbox the Brief renders in.
#[test]
fn every_surface_hedges_a_stale_claim_in_the_same_words_inbox() {
    utc();
    let home = FakeHome::new();
    let store = brief::STORE.rooted_at(home.standup_root());
    let written = Utc::now();
    let log = fixture_session("/tmp/tt").save(&home.projects_dir());
    set_mtime(&log, written);
    let sid = log.file_stem().unwrap().to_string_lossy().into_owned();
    let saved = Brief {
        generated: Some(Timestamp::Aware((written - Duration::minutes(30)).fixed_offset())),
        ..Brief::new(sid.clone(), "Teach the inbox to read")
    };
    brief::save_in(&store, &saved).unwrap();

    let mut b = brief::load_one_in(&store, &sid).unwrap();
    artifacts::stamp_staleness(Some(&mut b), Some(log.as_path()));
    let mut map = IndexMap::new();
    map.insert(sid.clone(), b);
    let e = RepoEntry {
        checkouts: vec![checkout(
            "/srv/code/tt",
            "main",
            true,
            vec![pf(" M", "a.py", vec![att("likely", &sid, "Fixture", written, "claude")])],
            vec![],
        )],
        ..RepoEntry::new("tt", "/srv/code/tt")
    };

    for color in [false, true] {
        let st = Style::new(color);
        let text = render_overview_in(std::slice::from_ref(&e), since(), now(), false, "7d", Some(&map), &st, 100);
        let line = text.split('\n').find(|l| l.contains("Teach the inbox to read")).unwrap();
        assert!(line.contains(termout::CLAIM));
        assert!(line.ends_with(&st.dim(&format!("  ({})", termout::STALE_SHORT))));
        assert!(!line.contains(termout::STALE_LONG));
        let detail = render_detail_in(&e, now(), false, "7d", Some(&map), None, &st, 100);
        assert!(detail.split('\n').any(|l| l.contains("Teach the inbox to read") && l.contains("(stale)")));
    }
}
