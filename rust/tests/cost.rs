//! The cost view's aggregation rules — the Rust port of `tests/test_cost.py`
//! (14 cases), `tests/test_cost_golden.py` (4 cases, at the level of figures)
//! and `tests/test_harness.py::test_the_cost_view_prices_the_fixture_turns`.
//!
//! Subagent transcripts carry their own per-turn `usage`, and the parent log
//! never echoes it — counting the parent alone under-counts subagent-heavy
//! work. These tests pin the fold (ADR 0002 § subagent usage): into the parent
//! Session's line, never a separate row, marked rather than silent.
//!
//! Differences from Python, on purpose:
//! * "a warm scan reparses nothing" cannot monkeypatch `parse_log`; the logs'
//!   bytes are blanked to the same length with their mtimes put back, so the
//!   stamp still matches and a reparse would read nothing (the technique of
//!   `claude_logs.rs`).
//! * The goldens freeze `standup cost`'s printed text and `--json`. The text
//!   is `render`'s and the payload `cli`'s, neither ported yet: here each
//!   golden pins the *figures* the frozen text and payload are made of; the
//!   two cases that are nothing but rendering are `#[ignore]`d placeholders.
//! * Python's fixture `start` defaults to the real clock minus an hour; the
//!   Rust builder's is a fixed date, so every Session that must land inside a
//!   window passes `start(an_hour_ago())` (or the Python test's own offset).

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

use chrono::{DateTime, Duration, Utc};
use home::FakeHome;
use repos::{RepoOpts, Scratch};
use serde_json::{json, Map, Value};
use sessions::{an_hour_ago, fixture_session_with, FixtureOpts, SessionLog, SessionOpts, TurnOpts};
use standup::cache::{self, DerivedCache, NullCache};
use standup::clock;
use standup::cost::{self, group_by_project, scan_session_costs, Order, ProjectCost, SessionCost};
use standup::handles::Target;
use standup::models::Brief;
use standup::{brief, claude_logs, logs, rates, universe};

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * b.abs().max(1e-12)
}

fn yesterday() -> DateTime<Utc> {
    clock::now() - Duration::days(1)
}

fn obj(v: &Value) -> &Map<String, Value> {
    v.as_object().expect("a usage object")
}

/// conftest's `session_log(cwd=…)`, started an hour ago as Python's is.
fn session_log(cwd: &str) -> SessionLog {
    fixture_session_with(cwd, FixtureOpts::new().start(an_hour_ago()))
}

/// `SessionLog(session_id=…, cwd=…, sidechain=…, start=…)`.
fn log_at(session_id: &str, cwd: &str, sidechain: bool, start: DateTime<Utc>) -> SessionLog {
    SessionLog::new(SessionOpts::new().session_id(session_id).cwd(cwd).sidechain(sidechain).start(start))
}

/// The subagent of most cases: `SessionLog(session_id="a1", cwd=…, sidechain=True)`.
fn agent(cwd: &str) -> SessionLog {
    log_at("a1", cwd, true, an_hour_ago())
}

fn priced(usages: &[(String, Value)]) -> f64 {
    usages.iter().map(|(m, u)| rates::turn_cost(Some(m), obj(u)).unwrap()).sum()
}

fn output_tokens(usages: &[(String, Value)]) -> i64 {
    usages.iter().map(|(_, u)| u["output_tokens"].as_i64().unwrap()).sum()
}

/// Overwrite a log with same-length blanks and put its mtime back: its stamp
/// still matches the cached row, and a reparse would read nothing.
fn blank(path: &Path) {
    let meta = fs::metadata(path).unwrap();
    let modified = meta.modified().unwrap();
    fs::write(path, " ".repeat(meta.len() as usize)).unwrap();
    fs::File::options().write(true).open(path).unwrap().set_modified(modified).unwrap();
}

fn handles(p: &ProjectCost) -> Vec<String> {
    p.sessions.iter().map(SessionCost::handle).collect()
}

/// The single row of a one-Session scan (`(sc,) = …`).
fn only(mut scs: Vec<SessionCost>) -> SessionCost {
    assert_eq!(scs.len(), 1, "expected exactly one priced Session");
    scs.remove(0)
}

// --- test_cost.py ------------------------------------------------------------

/// The cost view prices from the shared cached reading, so it inherits the
/// Derived Cache the inbox already had (ADR 0001 § the one log reader): a
/// second run over unchanged logs opens neither the parent nor the subagent
/// transcript, and answers the same.
#[test]
fn a_warm_cost_scan_reparses_nothing() {
    let home = FakeHome::new();
    let pd = home.projects_dir();
    let parent = session_log("/tmp/tt");
    let parent_log = parent.save(&pd);
    let agent_log = agent("/tmp/tt").turn("delegated").save_subagent(&pd, &parent);

    let mut c = cache::open_cache_at(&home.cache_path());
    let cold = only(scan_session_costs(&pd, yesterday(), c.as_mut()));
    c.flush();

    blank(&parent_log);
    blank(&agent_log);
    let warm = only(scan_session_costs(&pd, yesterday(), cache::open_cache_at(&home.cache_path()).as_mut()));

    assert!(approx(warm.cost(), cold.cost()));
    assert_eq!((warm.turns(), warm.unpriced_turns()), (cold.turns(), cold.unpriced_turns()));
    assert_eq!(warm.tokens(), cold.tokens());
    assert_eq!(warm.subagents, 1);
    assert_eq!(cold.subagents, 1);
    assert_eq!(warm.title(), cold.title());
}

/// The Derived Cache prunes the rows of logs that are gone (ADR 0001 § the
/// Derived Cache). A subagent transcript is a log the inbox's sweep never
/// enumerates — it globs `*/*.jsonl` and a transcript sits a level below that
/// — so a prune that knew only the sweep's ids would throw away the cost
/// view's subagent readings on every inbox run (`standup -a` does both in one
/// command; ADR 0001 § the one log reader).
#[test]
fn a_subagent_reading_survives_the_inboxs_prune() {
    let home = FakeHome::new();
    let pd = home.projects_dir();
    let parent = session_log("/tmp/tt");
    let parent_log = parent.save(&pd);
    let agent_log = agent("/tmp/tt").turn("delegated").save_subagent(&pd, &parent);

    let mut c = cache::open_cache_at(&home.cache_path());
    claude_logs::scan_sessions(&pd, c.as_mut()); // the inbox: it prunes
    scan_session_costs(&pd, yesterday(), c.as_mut());
    c.flush();

    blank(&parent_log);
    blank(&agent_log);
    let warm = only(scan_session_costs(&pd, yesterday(), cache::open_cache_at(&home.cache_path()).as_mut()));

    assert_eq!(warm.subagents, 1);
}

/// A Session's log is named by its `sessionId`, unique across the Scan
/// Universe; a subagent transcript's name is unique only inside its parent's
/// directory. Two parents can each spawn an `agent-x`, and the Derived Cache
/// is keyed on (id, size, mtime_ns) — so unless the id is qualified by the
/// parent, the cheap session can be served the expensive one's turns
/// (ADR 0001 § the Derived Cache).
#[test]
fn two_subagents_of_the_same_name_never_share_a_cache_row() {
    let home = FakeHome::new();
    let pd = home.projects_dir();
    let now = clock::now();
    // same shape, same byte length, one digit apart: whatever makes these two
    // transcripts collide must not be their content
    let cheap = json!({"input_tokens": 100, "output_tokens": 100,
                       "cache_read_input_tokens": 100, "cache_creation_input_tokens": 100});
    let mut rich = cheap.clone();
    rich["output_tokens"] = json!(900);
    let mut written = Vec::new();
    for (name, usage) in [("parent-one", cheap), ("parent-two", rich)] {
        let p = log_at(name, "/tmp/tt", false, now - Duration::hours(2)).prompt("delegate it");
        p.save(&pd);
        let a = log_at("x", "/tmp/tt", true, now - Duration::hours(1))
            .turn_with("work", TurnOpts::new().usage(usage));
        written.push(a.save_subagent(&pd, &p));
    }
    // the collision this guards against needs the whole key to match
    assert_eq!(written[0].file_name(), written[1].file_name());
    assert_eq!(fs::metadata(&written[0]).unwrap().len(), fs::metadata(&written[1]).unwrap().len());
    let stamp = fs::metadata(&written[0]).unwrap().modified().unwrap();
    for log in &written {
        fs::File::options().write(true).open(log).unwrap().set_modified(stamp).unwrap();
    }

    let by_handle = |scs: Vec<SessionCost>| -> Vec<(String, f64)> {
        let mut v: Vec<(String, f64)> = scs.iter().map(|sc| (sc.handle(), sc.cost())).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    };
    let mut c = cache::open_cache_at(&home.cache_path());
    let cold = by_handle(scan_session_costs(&pd, yesterday(), c.as_mut()));
    c.flush();
    let warm = by_handle(scan_session_costs(&pd, yesterday(), cache::open_cache_at(&home.cache_path()).as_mut()));

    assert_eq!(cold.iter().map(|(h, _)| h.as_str()).collect::<Vec<_>>(), ["parent-o", "parent-t"]);
    assert_ne!(cold[0].1, cold[1].1); // the fixtures differ at all
    assert_eq!(warm, cold);
}

/// A log can carry both spellings of the cache write — the flat
/// `cache_creation_input_tokens` and the `cache_creation` sub-object — and
/// they need not agree. Pricing reads the sub-object (the two lifetimes are
/// priced apart, ADR 0002), so display reads it too: one number priced and a
/// different one shown is the drift a single reading exists to prevent.
#[test]
fn a_turns_cache_write_is_read_the_same_way_priced_and_displayed() {
    let home = FakeHome::new();
    let disagreeing = json!({"input_tokens": 10, "output_tokens": 20,
                             "cache_read_input_tokens": 0,
                             "cache_creation_input_tokens": 9_000,
                             "cache_creation": {"ephemeral_5m_input_tokens": 1_000,
                                                "ephemeral_1h_input_tokens": 2_000}});

    assert_eq!(rates::turn_tokens(obj(&disagreeing)).cache_write, 3_000);

    SessionLog::new(SessionOpts::new().cwd("/tmp/tt").start(an_hour_ago()))
        .turn_with("wrote cache", TurnOpts::new().usage(disagreeing))
        .save(&home.projects_dir());
    let sc = only(scan_session_costs(home.projects_dir(), yesterday(), &mut NullCache));
    assert_eq!(sc.tokens().cache_write, 3_000);
}

/// Title precedence is one module's rule, applied to both readings of a log
/// — not two copies kept in sync by review, which is the drift that once
/// demoted every cost-view title to its last prompt (ADR 0001 § the one log
/// reader).
#[test]
fn the_cost_view_and_the_inbox_agree_about_a_sessions_title() {
    let home = FakeHome::new();
    let pd = home.projects_dir();
    log_at(&"0".repeat(36), "/tmp/tt", false, an_hour_ago())
        .prompt("do the thing")
        .ai_title("An AI title")
        .custom_title("What Arj called it")
        .turn("on it")
        .save(&pd);

    let sc = only(scan_session_costs(&pd, yesterday(), &mut NullCache));
    let scanned = claude_logs::scan_sessions(&pd, &mut NullCache);
    assert_eq!(scanned.len(), 1);
    let scanned = &scanned[0];

    assert_eq!(sc.title(), "What Arj called it");
    assert_eq!(scanned.title(), "What Arj called it");
    assert_eq!(sc.session.custom_title, scanned.custom_title);
    assert_eq!(sc.session.ai_title, scanned.ai_title);
    assert_eq!(sc.session.last_prompt, scanned.last_prompt);
}

/// One meaning everywhere (ADR 0001 § the one log reader): the Session the
/// cost view carries says when its log last grew, exactly as the inbox's
/// does. The window-bounded reading the view ranks and shows is a different
/// fact under its own name — `SessionCost::last_turn`.
#[test]
fn the_cost_view_leaves_last_activity_meaning_the_logs_mtime() {
    let home = FakeHome::new();
    let log = session_log("/tmp/tt").save(&home.projects_dir());
    let mtime = logs::log_mtime(&log).unwrap();

    let sc = only(scan_session_costs(home.projects_dir(), yesterday(), &mut NullCache));

    assert_eq!(sc.session.last_activity, Some(mtime));
    assert!(sc.last_turn.is_some_and(|t| t < mtime));
}

/// The cost view groups by Repo Entry, and worktrees fold into their parent
/// checkout (CONTEXT.md → the `cost` view) — so a project whose only Sessions
/// ran in a worktree is still named after the main checkout, never after the
/// worktree that happened to be seen first.
#[test]
fn a_worktree_session_groups_under_its_main_checkout() {
    let home = FakeHome::new();
    let tmp = Scratch::new();
    let repo = tmp.repo("tt", RepoOpts::default());
    let wt = repo.add_worktree(tmp.path("wt-branchy"), "feature");
    session_log(&wt.p()).save(&home.projects_dir());

    let scs = scan_session_costs(home.projects_dir(), yesterday(), &mut NullCache);
    let projects = group_by_project(scs, Order::Cost);

    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].name, "tt");
    assert_eq!(projects[0].path, repo.p());
}

#[test]
fn subagent_usage_folds_into_the_parent_session() {
    let home = FakeHome::new();
    let pd = home.projects_dir();
    let parent = session_log("/tmp/tt");
    // a worktree agent: its own cwd is the worktree, not the parent checkout —
    // the fold still lands on the parent Session, whose cwd decides the project
    let sub = agent("/tmp/tt/.claude/worktrees/x").turn("reading the tree").turn("reporting back");
    parent.save(&pd);
    sub.save_subagent(&pd, &parent);

    // one row, not two: a subagent is the Session's work, not a Session
    let sc = only(scan_session_costs(&pd, yesterday(), &mut NullCache));

    let all: Vec<(String, Value)> = parent.usages.iter().chain(&sub.usages).cloned().collect();
    assert_eq!(sc.session.cwd.as_deref(), Some("/tmp/tt"));
    assert_eq!(sc.turns(), all.len() as i64);
    assert!(approx(sc.cost(), priced(&all)));
    assert_eq!(sc.tokens().output, output_tokens(&all));
    assert_eq!(sc.subagents, 1);
}

#[test]
fn an_unpriced_subagent_turn_is_flagged_never_zero_dollars() {
    let home = FakeHome::new();
    let pd = home.projects_dir();
    let parent = session_log("/tmp/tt");
    let sub = agent("/tmp/tt").turn_with("future model", TurnOpts::new().model("claude-nova-6"));
    parent.save(&pd);
    sub.save_subagent(&pd, &parent);

    let sc = only(scan_session_costs(&pd, yesterday(), &mut NullCache));

    assert_eq!(sc.unpriced_turns(), 1);
    assert!(approx(sc.cost(), priced(&parent.usages)));
}

/// Turns are window-filtered by their own timestamps on both logs: a parent
/// that went quiet before the window still earns its row when its subagent
/// worked inside it.
#[test]
fn delegated_work_alone_keeps_a_session_in_the_window() {
    let home = FakeHome::new();
    let pd = home.projects_dir();
    let now = clock::now();
    let parent = SessionLog::new(SessionOpts::new().cwd("/tmp/tt").start(now - Duration::days(30)))
        .prompt("fan the work out")
        .turn("spawning");
    let sub = log_at("a1", "/tmp/tt", true, now - Duration::hours(1)).turn("late work");
    parent.save(&pd);
    sub.save_subagent(&pd, &parent);

    let sc = only(scan_session_costs(&pd, yesterday(), &mut NullCache));

    assert_eq!(sc.turns(), sub.usages.len() as i64); // the parent's own turn fell outside
    assert_eq!(sc.subagents, 1);
    assert!(sc.last_turn.is_some_and(|t| t >= yesterday()));
}

#[test]
fn a_subagent_outside_the_window_neither_counts_nor_marks() {
    let home = FakeHome::new();
    let pd = home.projects_dir();
    let now = clock::now();
    let parent = SessionLog::new(SessionOpts::new().cwd("/tmp/tt").start(now - Duration::hours(2)))
        .prompt("small ask")
        .turn("done directly");
    let sub = log_at("a1", "/tmp/tt", true, now - Duration::days(30)).turn("old work");
    parent.save(&pd);
    sub.save_subagent(&pd, &parent);

    let sc = only(scan_session_costs(&pd, yesterday(), &mut NullCache));

    assert_eq!(sc.turns(), parent.usages.len() as i64);
    assert_eq!(sc.subagents, 0);
}

/// `--recent` ranks both levels by their newest counted turn, newest first —
/// the review-my-latest-sessions lens, where cheap and fresh beats expensive
/// and stale. Default stays by cost.
#[test]
fn recent_orders_sessions_and_projects_by_their_newest_turn() {
    let home = FakeHome::new();
    let pd = home.projects_dir();
    let now = clock::now();
    let big = json!({"input_tokens": 0, "output_tokens": 1_000_000,
                     "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0});
    log_at("old-expensive", "/tmp/tt", false, now - Duration::days(5))
        .prompt("the heavy one")
        .turn_with("big", TurnOpts::new().usage(big))
        .save(&pd);
    log_at("new-cheap", "/tmp/tt", false, now - Duration::hours(1))
        .prompt("the fresh one")
        .turn("small")
        .save(&pd);
    log_at("other-fresh", "/tmp/other", false, now - Duration::minutes(30))
        .prompt("elsewhere")
        .turn("tiny")
        .save(&pd);

    let scs = scan_session_costs(&pd, now - Duration::days(30), &mut NullCache);

    let by_cost = group_by_project(scs.clone(), Order::Cost);
    assert_eq!(by_cost.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), ["/tmp/tt", "/tmp/other"]);
    assert_eq!(handles(&by_cost[0]), ["old-expe", "new-chea"]);

    let by_recent = group_by_project(scs, Order::from_name("recent"));
    assert_eq!(by_recent.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), ["/tmp/other", "/tmp/tt"]);
    let tt = by_recent.iter().find(|p| p.path == "/tmp/tt").unwrap();
    assert_eq!(handles(tt), ["new-chea", "old-expe"]);
}

/// The header gains `by recency` in both views — `render_cost_overview` /
/// `render_cost_detail` are `render`'s.
#[test]
#[ignore = "needs render"]
fn a_recent_ordered_view_says_so() {}

/// The token line says how many subagent transcripts it includes —
/// `render_cost_detail` is `render`'s. (The figure it prints, `subagents`, is
/// pinned by `subagent_usage_folds_into_the_parent_session`.)
#[test]
#[ignore = "needs render"]
fn the_drill_down_marks_the_fold() {}

// --- test_harness.py ---------------------------------------------------------

#[test]
fn the_cost_view_prices_the_fixture_turns() {
    let home = FakeHome::new();
    let session = session_log("/tmp/tt");
    session.save(&home.projects_dir());

    let sc = only(scan_session_costs(home.projects_dir(), yesterday(), &mut NullCache));

    assert_eq!(sc.turns(), session.usages.len() as i64);
    assert_eq!(sc.unpriced_turns(), 0);
    assert!(approx(sc.cost(), priced(&session.usages)));
    assert_eq!(sc.tokens().output, output_tokens(&session.usages));
    // the inbox's sweep and the cost view must agree about what a Session is
    // *called* — one reading of the title schema, not two
    assert_eq!(sc.title(), "Teach the inbox to read");
}

// --- test_cost_golden.py: the figures behind what `standup cost` prints ------

/// a turn heavy in output tokens, on a second model family — what makes the
/// overview's model split and the `out-heavy` why-tag appear
fn big() -> Value {
    json!({"input_tokens": 900, "output_tokens": 120_000,
           "cache_read_input_tokens": 4_000, "cache_creation_input_tokens": 1_000})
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

/// Python's `round(x, 4)`, for comparing against the frozen payload.
fn round4(x: f64) -> f64 {
    format!("{x:.4}").parse().unwrap()
}

/// The overview: `$3.01 other 1 session opus 100%`, `$0.07 tt 2 sessions
/// sonnet 100%`, `$3.08 total · opus $3.01 · sonnet $0.07`. The printed
/// lines are `render`'s; these are the figures they print.
#[test]
fn the_overview_is_what_it_was() {
    let home = FakeHome::new();
    golden_universe(&home.projects_dir());

    let projects = golden_projects(&home, &mut NullCache);

    let rows: Vec<(String, String, usize)> =
        projects.iter().map(|p| (format!("{:.2}", p.cost()), p.name.clone(), p.sessions.len())).collect();
    assert_eq!(rows, [("3.01".into(), "other".into(), 1), ("0.07".into(), "tt".into(), 2)]);
    assert_eq!(projects[0].by_model().keys().collect::<Vec<_>>(), ["claude-opus-5"]);
    assert_eq!(projects[1].by_model().keys().collect::<Vec<_>>(), ["claude-sonnet-5"]);
    let total: f64 = projects.iter().map(ProjectCost::cost).sum();
    assert_eq!(format!("{total:.2}"), "3.08");
}

/// The drill-down of `tt`: two rows, `$0.05 aaaaaaaa "Heavy lifting" sonnet
/// cache-heavy` with `in 36 · out 1k · cache-w 10k · cache-r 84k · incl 1
/// subagent`, and `$0.02 bbbbbbbb "try the new model" sonnet cache-heavy`
/// with `in 12 · out 340 · cache-w 4k · cache-r 28k`. `tt` resolves the way
/// the CLI resolves it: a Project Handle over the projects' own Targets.
#[test]
fn the_drill_down_is_what_it_was() {
    let home = FakeHome::new();
    golden_universe(&home.projects_dir());
    let u = universe::open_universe_at(Some(&home.projects_dir()), Some(&home.codex_dir()), &home.cache_path())
        .unwrap();

    let projects = golden_projects(&home, &mut **u.cache());
    let targets: Vec<Target> = projects.iter().map(|p| Target::new(p.name.clone(), p.path.clone())).collect();
    let hit = u.resolve_repo("tt", Some(&targets), "standup cost").unwrap();
    let tt = projects.iter().find(|p| p.name == hit.name && p.path == hit.path).unwrap();

    assert_eq!(format!("{:.2}", tt.cost()), "0.07");
    let rows: Vec<_> = tt
        .sessions
        .iter()
        .map(|s| {
            let tk = s.tokens();
            (format!("{:.2}", s.cost()), s.handle(), s.title(), s.dominant_model().map(str::to_string),
             s.why(), (tk.input, tk.output, tk.cache_write, tk.cache_read), s.subagents, s.loops.len())
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("0.05".into(), "aaaaaaaa".into(), "Heavy lifting".into(), Some("claude-sonnet-5".into()),
             "cache-heavy", (36, 1020, 10500, 83988), 1, 0),
            ("0.02".into(), "bbbbbbbb".into(), "try the new model".into(), Some("claude-sonnet-5".into()),
             "cache-heavy", (12, 340, 3500, 27996), 0, 0),
        ]
    );
    assert!(tt.sessions.iter().all(|s| s.last_turn.is_some()));
}

/// The cost view is served from the Derived Cache, so it inherits the cache's
/// contract as well as its speed: a pure accelerator never changes output
/// (ADR 0001 § the Derived Cache). Compared at the level of everything the
/// view prints from.
#[test]
fn the_view_is_byte_identical_warm_cold_and_deleted() {
    let home = FakeHome::new();
    golden_universe(&home.projects_dir());
    let run = || {
        let mut c = cache::open_cache_at(&home.cache_path());
        let projects = golden_projects(&home, c.as_mut());
        c.flush();
        projects
    };

    let cold = run();
    assert!(home.standup_root().join("cache").is_dir(), "nothing was cached");
    let warm = run();
    fs::remove_dir_all(home.standup_root().join("cache")).unwrap();
    let deleted = run();

    assert_eq!(cold, warm);
    assert_eq!(cold, deleted);
}

/// Every figure of the frozen `--json` payload (the payload itself is
/// `cli._cost_json`'s): costs rounded to 4 places as the payload rounds them.
#[test]
fn the_json_payload_is_what_it_was() {
    let home = FakeHome::new();
    golden_universe(&home.projects_dir());

    let projects = golden_projects(&home, &mut NullCache);

    let total: f64 = projects.iter().map(ProjectCost::cost).sum();
    assert_eq!(round4(total), 3.0838);
    let payload: Vec<Value> = projects
        .iter()
        .map(|p| {
            json!({
                "name": p.name, "path": p.path, "cost": round4(p.cost()),
                "brief_overhead": round4(p.brief_overhead), "brief_count": p.brief_count,
                "audit_overhead": round4(p.audit_overhead), "audit_count": p.audit_count,
                "by_model": p.by_model().iter().map(|(m, c)| (m.clone(), json!(round4(*c)))).collect::<Map<_, _>>(),
                "sessions": p.sessions.iter().map(|s| json!({
                    "handle": s.handle(), "session_id": s.session.session_id, "title": s.title(),
                    "brief": Value::Null, "cost": round4(s.cost()),
                    "by_model": s.by_model().iter().map(|(m, c)| (m.clone(), json!(round4(*c)))).collect::<Map<_, _>>(),
                    "tokens": {"input": s.tokens().input, "output": s.tokens().output,
                               "cache_write": s.tokens().cache_write, "cache_read": s.tokens().cache_read},
                    "turns": s.turns(), "unpriced_turns": s.unpriced_turns(), "subagents": s.subagents,
                    "why": s.why(), "loop_cost": round4(s.loop_cost()), "loops": Value::Array(vec![]),
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    assert!(projects.iter().all(|p| p.last_turn().is_some() && !p.key.is_empty()));
    assert!(projects.iter().all(|p| p.sessions.iter().all(|s| s.session.brief.is_none() && s.loops.is_empty())));

    assert_eq!(
        Value::Array(payload),
        json!([
            {
                "name": "other", "path": "/tmp/other", "cost": 3.0128,
                "brief_overhead": 0.0, "brief_count": 0, "audit_overhead": 0.0, "audit_count": 0,
                "by_model": {"claude-opus-5": 3.0128},
                "sessions": [{
                    "handle": "cccccccc", "session_id": "cccccccc-0000-4000-8000-000000000003",
                    "title": "Long output", "brief": null, "cost": 3.0128,
                    "by_model": {"claude-opus-5": 3.0128},
                    "tokens": {"input": 900, "output": 120000, "cache_write": 1000, "cache_read": 4000},
                    "turns": 1, "unpriced_turns": 0, "subagents": 0, "why": "out-heavy",
                    "loop_cost": 0.0, "loops": [],
                }],
            },
            {
                "name": "tt", "path": "/tmp/tt", "cost": 0.0711,
                "brief_overhead": 0.0, "brief_count": 0, "audit_overhead": 0.0, "audit_count": 0,
                "by_model": {"claude-sonnet-5": 0.0711},
                "sessions": [
                    {
                        "handle": "aaaaaaaa", "session_id": "aaaaaaaa-0000-4000-8000-000000000001",
                        "title": "Heavy lifting", "brief": null, "cost": 0.0533,
                        "by_model": {"claude-sonnet-5": 0.0533},
                        "tokens": {"input": 36, "output": 1020, "cache_write": 10500, "cache_read": 83988},
                        "turns": 3, "unpriced_turns": 0, "subagents": 1, "why": "cache-heavy",
                        "loop_cost": 0.0, "loops": [],
                    },
                    {
                        "handle": "bbbbbbbb", "session_id": "bbbbbbbb-0000-4000-8000-000000000002",
                        "title": "try the new model", "brief": null, "cost": 0.0178,
                        "by_model": {"claude-sonnet-5": 0.0178},
                        "tokens": {"input": 12, "output": 340, "cache_write": 3500, "cache_read": 27996},
                        "turns": 1, "unpriced_turns": 1, "subagents": 0, "why": "cache-heavy",
                        "loop_cost": 0.0, "loops": [],
                    },
                ],
            },
        ])
    );
}

// --- extra: overhead and the why-tag, verified against Python ----------------

/// A Brief's generation usage is Brief Overhead: counted and priced apart,
/// never folded into `cost` (ADR 0003 § the Session Brief).
#[test]
fn a_brief_is_attached_and_priced_apart() {
    let home = FakeHome::new();
    let log = session_log("/tmp/tt");
    log.save(&home.projects_dir());
    let store = brief::STORE.rooted_at(home.standup_root());
    let mut b = Brief::new(log.session_id.clone(), "teach the inbox");
    b.model = Some("claude-sonnet-5".into());
    b.generated = Some(clock::now().into());
    b.gen_usage = Some(obj(&json!({"input_tokens": 1000, "output_tokens": 200})).clone());
    brief::save_in(&store, &b).unwrap();

    let scs = scan_session_costs(home.projects_dir(), yesterday(), &mut NullCache);
    let before = scs[0].cost();
    let mut projects = group_by_project(scs, Order::Cost);
    cost::attach_briefs_in(&mut projects, &store);

    assert_eq!(projects[0].brief_count, 1);
    assert!(approx(projects[0].brief_overhead, brief::overhead_cost(&b)));
    assert!(projects[0].brief_overhead > 0.0);
    assert_eq!(projects[0].cost(), before);
    let attached = projects[0].sessions[0].session.brief.as_ref().unwrap();
    assert_eq!(attached.objective, "teach the inbox");
}

#[test]
fn an_empty_row_has_no_why_and_no_dominant_model() {
    let sc = SessionCost::new(standup::models::Session::new("s", "/x/s.jsonl"));
    assert_eq!(sc.why(), "");
    assert_eq!(sc.dominant_model(), None);
    assert_eq!(sc.loop_cost(), 0.0);
    assert_eq!(Order::default().name(), "cost");
}
