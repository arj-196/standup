//! Loop detection over a Session log (ADR 0003 § the Audit) — port of
//! `tests/test_loops.py`, plus edge cases whose expected values were taken
//! from the Python detector (`loops.detect` on the same fixtures).
//!
//! A **Loop** is a measured fact: a run of repeated same-shape tool calls,
//! priced by the turns its calls live in. Both halves are read through the one
//! log reader (ADR 0001 § the one log reader) — the tool calls and the
//! per-turn usage — so what is pinned here is that the detector still sees
//! every call, still shapes it the same way, and still prices the run off the
//! same Rate Card the rest of the tool uses.

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/sessions.rs"]
mod sessions;

use std::path::PathBuf;

use serde_json::json;
use standup::cache::{self, NullCache};
use standup::loops::{self, LoopScan};
use standup::rates;

use home::FakeHome;
use sessions::{CallOpts, EditOpts, SessionLog, SessionOpts};

fn log_in(cwd: &str) -> SessionLog {
    SessionLog::new(SessionOpts::new().cwd(cwd))
}

fn edit_in(log: SessionLog, path: &str, i: usize) -> SessionLog {
    log.edit_with(
        path,
        EditOpts::new()
            .input("old_string", json!(format!("x = {i}")))
            .input("new_string", json!(format!("x = {}", i + 1))),
    )
}

/// A Session that reads and edits the same directory over and over — the shape
/// a Loop is made of, at exactly `iterations` repetitions.
fn grinding(cwd: &str, iterations: usize) -> SessionLog {
    let mut log = log_in(cwd).prompt("make the tests pass");
    for i in 0..iterations {
        log = log.call_with("Read", CallOpts::new().input("file_path", json!(format!("{cwd}/alpha.py"))));
        log = edit_in(log, &format!("{cwd}/alpha.py"), i);
    }
    log
}

fn bash(log: SessionLog, command: &str) -> SessionLog {
    log.call_with("Bash", CallOpts::new().input("command", json!(command)))
}

fn read(log: SessionLog, file_path: &str) -> SessionLog {
    log.call_with("Read", CallOpts::new().input("file_path", json!(file_path)))
}

fn detect(log: &SessionLog, home: &FakeHome) -> LoopScan {
    loops::detect(&log.save(&home.projects_dir()))
}

fn labels(scan: &LoopScan) -> Vec<String> {
    scan.loops.iter().map(|l| l.label.clone()).collect()
}

// ── tests/test_loops.py ─────────────────────────────────────────────────────

#[test]
fn a_repeated_ngram_of_tool_calls_is_a_loop_priced_off_its_turns() {
    // `Read→Edit` five times over is one Loop, and its Loop Cost is the summed
    // Notional Cost of the assistant turns those calls live in — a carve-out
    // of the Session's cost, never a projection.
    let home = FakeHome::new();
    let session = grinding("/tmp/tt", 5);
    let scan = detect(&session, &home);

    let sig = loops::significant(&scan);
    assert_eq!(sig.len(), 1);
    let l = &sig[0];
    assert_eq!(l.label, "Read→Edit tmp/tt");
    assert_eq!((l.iterations, l.turns, l.unpriced_turns), (5, 10, 0));
    let expected: f64 =
        session.usages.iter().map(|(m, u)| rates::turn_cost(Some(m), u.as_object().unwrap()).unwrap()).sum();
    assert!((l.cost - expected).abs() < 1e-9);
    assert!((scan.session_cost - l.cost).abs() < 1e-9);
}

#[test]
fn a_loop_names_the_tool_calls_it_is_made_of() {
    // The `tool_use` ids are the evidence a Transcript gutter-marks with, so
    // the detector carries them out of the log rather than leaving a reader to
    // match on labels.
    let home = FakeHome::new();
    let scan = detect(&grinding("/tmp/tt", 5), &home);

    let sig = loops::significant(&scan);
    assert_eq!(sig.len(), 1);
    let ids = &sig[0].tool_ids;
    assert_eq!(ids.len(), 10);
    let unique: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), 10);
    assert!(ids.iter().all(|t| t.starts_with("toolu_")));
}

#[test]
fn calls_of_different_shapes_are_not_a_loop() {
    // Shape is tool name plus argument shape — the directory for a file tool,
    // the command head for Bash. Ten calls that never repeat a shape are ten
    // pieces of work, not a grind.
    let home = FakeHome::new();
    let mut log = log_in("/tmp/tt").prompt("do ten different things");
    for i in 0..10 {
        log = bash(log, &format!("tool-{i} --run"));
    }
    assert!(detect(&log, &home).loops.is_empty());
}

#[test]
fn an_unchanged_log_is_detected_once_and_served_from_the_cache() {
    // Detection is a pure derivation, so it belongs in the Derived Cache
    // (ADR 0001 § the Derived Cache) — and a warm run answers identically.
    let home = FakeHome::new();
    let log = grinding("/tmp/tt", 5).save(&home.projects_dir());
    let db = home.standup_root().join("cache").join("cache.db");
    let mut cache = cache::open_cache_at(&db);
    let cold = loops::for_session(&log, &mut *cache);
    cache.flush();

    let mut warm_cache = cache::open_cache_at(&db);
    let warm = loops::for_session(&log, &mut *warm_cache);

    assert_eq!(warm, cold);
    assert_eq!(warm.loops[0].tool_ids, cold.loops[0].tool_ids);
}

// ── edge cases, checked against the Python detector ────────────────────────

#[test]
fn four_iterations_are_below_the_threshold_five_are_a_loop() {
    // MIN_ITERATIONS is inclusive: 4 x (Read, Edit) is nothing (each tool is
    // seen only 4 times), 5 is a Loop, 7 is one Loop of 7.
    let home = FakeHome::new();
    assert!(detect(&grinding("/tmp/tt", 4), &home).loops.is_empty());

    let five = detect(&grinding("/tmp/tt", 5), &home);
    assert_eq!(five.loops.len(), 1);
    assert_eq!(five.loops[0].ngram, ["Read:/tmp/tt", "Edit:/tmp/tt"]);

    let seven = detect(&grinding("/tmp/tt", 7), &home);
    assert_eq!((seven.loops[0].iterations, seven.loops[0].turns), (7, 14));
}

#[test]
fn loop_cost_is_pythons_compensated_sum_not_a_running_total() {
    // Python 3.12+ `sum()` is Neumaier-compensated; the session total is a
    // plain `+=`. The two differ in the last bits, and both must match.
    let home = FakeHome::new();
    let five = detect(&grinding("/tmp/tt", 5), &home);
    assert_eq!(five.loops[0].cost, 0.177732);
    assert_eq!(five.session_cost, 0.17773199999999997);

    let seven = detect(&grinding("/tmp/tt", 7), &home);
    assert_eq!(seven.loops[0].cost, 0.24882479999999998);
    assert_eq!(seven.session_cost, 0.24882479999999993);
}

#[test]
fn up_to_two_other_calls_between_iterations_do_not_break_a_loop() {
    // GAP_TOLERANCE is 2: Bash x5 with two Greps between each is one Loop
    // covering only the Bash calls; with three between, nothing.
    let home = FakeHome::new();
    let interleaved = |between: usize| {
        let mut log = log_in("/tmp/tt").prompt("go");
        for i in 0..5 {
            log = bash(log, "pytest -x");
            for k in 0..between {
                log = log.call_with(
                    "Grep",
                    CallOpts::new().input("path", json!(format!("/x/{i}/{k}"))).input("pattern", json!("z")),
                );
            }
        }
        log
    };

    let gap2 = detect(&interleaved(2), &home);
    assert_eq!(labels(&gap2), ["Bash pytest"]);
    assert_eq!((gap2.loops[0].iterations, gap2.loops[0].turns, gap2.loops[0].tool_ids.len()), (5, 5, 5));
    assert_eq!(gap2.loops[0].cost, 0.088866);
    assert_eq!(gap2.session_cost, 0.26659799999999995);

    assert!(detect(&interleaved(3), &home).loops.is_empty());
    assert!(detect(&interleaved(0), &home).loops.len() == 1);
}

#[test]
fn a_shell_calls_shape_is_the_basename_of_its_command_head() {
    // `pytest a`, `/usr/bin/pytest b`, `  pytest   c`, `pytest`, `./bin/pytest d`
    // are all `Bash:pytest`; blank commands share the empty head.
    let home = FakeHome::new();
    let mut log = log_in("/tmp/tt").prompt("go");
    for c in ["pytest a", "/usr/bin/pytest b", "  pytest   c", "pytest", "./bin/pytest d"] {
        log = bash(log, c);
    }
    let scan = detect(&log, &home);
    assert_eq!(scan.loops[0].ngram, ["Bash:pytest"]);
    assert_eq!(scan.loops[0].label, "Bash pytest");

    let mut blank = log_in("/tmp/tt").prompt("go");
    for c in ["", "  ", "", "", " "] {
        blank = bash(blank, c);
    }
    let scan = detect(&blank, &home);
    assert_eq!(scan.loops[0].ngram, ["Bash:"]);
    assert_eq!(scan.loops[0].label, "Bash");
}

#[test]
fn file_tools_match_on_the_directory_not_the_file() {
    // Five Reads in five different directories: no Loop. Six Reads of different
    // files in one directory: one Loop labelled with the last two segments.
    let home = FakeHome::new();
    let mut spread = log_in("/tmp/tt").prompt("go");
    for i in 0..5 {
        spread = read(spread, &format!("/a/b/c/d{i}/f.py"));
    }
    assert!(detect(&spread, &home).loops.is_empty());

    let mut same = log_in("/tmp/tt").prompt("go");
    for i in 0..6 {
        same = read(same, &format!("/a/b/c/f{i}.py"));
    }
    let scan = detect(&same, &home);
    assert_eq!(scan.loops.len(), 1);
    assert_eq!(scan.loops[0].label, "Read b/c");
    assert_eq!(scan.loops[0].iterations, 6);
}

#[test]
fn a_gram_over_two_directories_is_labelled_with_the_first_and_a_plus() {
    let home = FakeHome::new();
    let mut log = log_in("/tmp/tt").prompt("go");
    for i in 0..5 {
        log = read(log, &format!("/a/b/c/f{i}.py"));
        log = read(log, &format!("/a/b/e/f{i}.py"));
    }
    let scan = detect(&log, &home);
    assert_eq!(scan.loops.len(), 1);
    assert_eq!(scan.loops[0].label, "Read→Read b/c +");
    assert_eq!((scan.loops[0].iterations, scan.loops[0].turns), (5, 10));
}

#[test]
fn an_mcp_tool_is_labelled_by_its_display_name() {
    // The server id stays in the shape key and drops out of the label
    // (ADR 0004 § Calls).
    let home = FakeHome::new();
    let tool = "mcp__5ac0edc4-c2f3-41b1-9fb1-1cd24eedf2b2__notion-fetch";
    let mut log = log_in("/tmp/tt").prompt("go");
    for i in 0..5 {
        log = log.call_with(tool, CallOpts::new().input("id", json!(i.to_string())));
    }
    let scan = detect(&log, &home);
    assert_eq!(scan.loops[0].label, "notion-fetch");
    assert_eq!(scan.loops[0].ngram, [format!("{tool}:")]);
}

#[test]
fn separate_runs_of_one_gram_are_one_loop_recurring() {
    // Bash make x5, a broken-up run of Reads (4, below threshold), Bash make
    // x5 again: one Loop of 10 iterations.
    let home = FakeHome::new();
    let mut log = log_in("/tmp/tt").prompt("go");
    for _ in 0..5 {
        log = bash(log, "make");
    }
    for _ in 0..4 {
        log = read(log, "/q/r.py");
    }
    for _ in 0..5 {
        log = bash(log, "make");
    }
    let scan = detect(&log, &home);
    assert_eq!(scan.loops.len(), 1);
    let l = &scan.loops[0];
    assert_eq!((l.label.as_str(), l.iterations, l.turns), ("Bash make", 10, 10));
    assert_eq!(l.cost, 0.177732);
}

#[test]
fn a_loop_under_the_display_floor_exists_but_is_not_significant() {
    // The floor is min($1, 10% of the session's cost). A five-call `ls` grind
    // of near-free turns sits beside a 50-call Write loop: both are detected
    // (cost desc), only the expensive one prints.
    let home = FakeHome::new();
    let mut log = log_in("/tmp/tt").prompt("go");
    for _ in 0..5 {
        log = log.call_with(
            "Bash",
            CallOpts::new()
                .input("command", json!("ls"))
                .usage(json!({"input_tokens": 1, "output_tokens": 1})),
        );
    }
    for i in 0..50 {
        log = log.call_with(
            "Write",
            CallOpts::new().input("file_path", json!(format!("/z/{i}.py"))).input("content", json!("x")),
        );
    }
    let scan = detect(&log, &home);
    assert_eq!(labels(&scan), ["Write z", "Bash ls"]);
    assert_eq!(scan.loops[0].cost, 0.88866);
    assert_eq!(scan.loops[1].cost, 6e-05);
    assert_eq!(scan.session_cost, 0.8887200000000007);
    let sig = loops::significant(&scan);
    assert_eq!(sig.iter().map(|l| l.label.as_str()).collect::<Vec<_>>(), ["Write z"]);
}

#[test]
fn significant_uses_a_one_dollar_floor_when_the_session_cost_is_zero() {
    let loop_at = |cost: f64| loops::Loop { label: "x".into(), cost, ..Default::default() };
    let zero = LoopScan { loops: vec![loop_at(1.0), loop_at(0.99)], session_cost: 0.0 };
    assert_eq!(loops::significant(&zero).len(), 1);
    // 10% of a $5 session is $0.50, below the $1 cap: the floor is $0.50, inclusive
    let five = LoopScan { loops: vec![loop_at(0.5), loop_at(0.49)], session_cost: 5.0 };
    assert_eq!(loops::significant(&five).len(), 1);
    // 10% of a $50 session is $5, but the cap is $1
    let fifty = LoopScan { loops: vec![loop_at(1.0), loop_at(0.99)], session_cost: 50.0 };
    assert_eq!(loops::significant(&fifty).len(), 1);
}

#[test]
fn turns_the_rate_card_cannot_price_are_counted_not_zeroed() {
    // An unpriced model gives a Loop with unpriced_turns and a zero cost; the
    // Session costs nothing, so the $1 floor hides it.
    let home = FakeHome::new();
    let mut log = log_in("/tmp/tt").prompt("go");
    for _ in 0..5 {
        log = log.call_with(
            "Bash",
            CallOpts::new().input("command", json!("ls")).model("unknown-model-x"),
        );
    }
    let scan = detect(&log, &home);
    assert_eq!(scan.session_cost, 0.0);
    let l = &scan.loops[0];
    assert_eq!((l.cost, l.turns, l.unpriced_turns), (0.0, 5, 5));
    assert!(loops::significant(&scan).is_empty());
}

#[test]
fn a_session_with_no_tool_calls_has_no_loops_but_still_a_cost() {
    let home = FakeHome::new();
    let scan = detect(&log_in("/tmp/tt").prompt("go").turn("hi"), &home);
    assert!(scan.loops.is_empty());
    assert_eq!(scan.session_cost, 0.0177732);
}

// ── the cache ───────────────────────────────────────────────────────────────

fn rows_in(db: &std::path::Path) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row("SELECT COUNT(*) FROM loops", [], |r| r.get(0)).unwrap()
}

#[test]
fn warm_cold_and_null_caches_give_one_answer() {
    let home = FakeHome::new();
    let log: PathBuf = grinding("/tmp/tt", 6).save(&home.projects_dir());
    let direct = loops::detect(&log);

    let db = home.standup_root().join("cache").join("cache.db");
    let mut cold_cache = cache::open_cache_at(&db);
    let cold = loops::for_session(&log, &mut *cold_cache);
    cold_cache.flush();
    assert_eq!(rows_in(&db), 1);

    let mut warm_cache = cache::open_cache_at(&db);
    let warm = loops::for_session(&log, &mut *warm_cache);
    let null = loops::for_session(&log, &mut NullCache);

    assert_eq!(cold, direct);
    assert_eq!(warm, direct);
    assert_eq!(null, direct);
    assert_eq!(rows_in(&db), 1);
}

#[test]
fn a_changed_log_is_detected_again() {
    let home = FakeHome::new();
    let db = home.standup_root().join("cache").join("cache.db");

    let log = grinding("/tmp/tt", 5).save(&home.projects_dir());
    let mut cache = cache::open_cache_at(&db);
    let first = loops::for_session(&log, &mut *cache);
    cache.flush();
    assert_eq!(first.loops[0].iterations, 5);

    // same path, longer log: the (size, mtime) stamp no longer matches
    grinding("/tmp/tt", 7).save(&home.projects_dir());
    let mut cache = cache::open_cache_at(&db);
    let second = loops::for_session(&log, &mut *cache);
    assert_eq!(second.loops[0].iterations, 7);
}

#[test]
fn a_missing_log_is_an_empty_scan() {
    let home = FakeHome::new();
    let gone = home.projects_dir().join("nope").join("missing.jsonl");
    assert_eq!(loops::for_session(&gone, &mut NullCache), LoopScan::default());
    assert_eq!(loops::detect(&gone), LoopScan::default());
}

#[test]
fn an_unreadable_cached_row_is_recomputed_not_an_error() {
    // The cache is disposable (ADR 0001 § the Derived Cache): a row that does
    // not have a Loop's shape costs a recompute and nothing else.
    let home = FakeHome::new();
    let log = grinding("/tmp/tt", 5).save(&home.projects_dir());
    let db = home.standup_root().join("cache").join("cache.db");
    let stamp = cache::Stamp::of(&log).unwrap();

    let mut cache = cache::open_cache_at(&db);
    cache.record(
        &cache::LOOPS,
        &standup::logs::cache_id(&log),
        Some(&stamp),
        json!({"session_cost": 1.0, "loops": [{"label": 7}]}),
    );
    cache.flush();

    let mut cache = cache::open_cache_at(&db);
    let served = loops::for_session(&log, &mut *cache);
    assert_eq!(served, loops::detect(&log));
}
