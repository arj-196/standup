//! The Session Brief adapter over the Artifact store (ADR 0003 § the Session
//! Brief). Port of the Brief-shaped cases of `tests/test_artifacts.py`, re-run
//! against the real `brief` kind (the artifacts agent's `LocalBrief` stood in
//! until now).
//!
//! Still for waves C/D (need `render`, `transcript`, `cli`, `claude_logs`):
//! `test_both_artifacts_render_as_marked_claims` (all rendered text); the
//! rendering halves of `test_every_surface_hedges_the_same_brief` (the
//! Transcript says "may be stale") and `…_a_stale_claim_in_the_same_words`
//! (inbox line / Transcript / `audit` view spelling); and the `cli.main` half of
//! `test_the_inbox_prunes_both_kinds_of_artifact`. The store halves are here
//! and in `tests/audit.rs`.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use serde_json::{json, Map, Value};
use standup::artifacts::{self, default_root, stamp_staleness};
use standup::brief::{self, STORE};
use standup::clock::Timestamp;
use standup::models::{Brief, Session};
use standup::termout;
use tempfile::TempDir;

// ── harness ────────────────────────────────────────────────────────────────

/// The Rust `fake_home`: the store root is injected, never `$HOME`.
struct Home(TempDir);

impl Home {
    fn new() -> Self {
        Home(TempDir::new().unwrap())
    }
    fn store(&self) -> artifacts::Store {
        STORE.rooted_at(self.0.path().join(".standup"))
    }
    /// A session log whose mtime is `when` — the one staleness clock.
    fn log_written_at(&self, when: DateTime<Utc>) -> PathBuf {
        let dir = self.0.path().join(".claude/projects/-tmp-tt");
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("1b2c3d4e-0000-0000-0000-000000000000.jsonl");
        fs::write(&log, "{}\n").unwrap();
        set_mtime(&log, when);
        log
    }
}

fn set_mtime(path: &Path, when: DateTime<Utc>) {
    File::options().write(true).open(path).unwrap().set_modified(SystemTime::from(when)).unwrap();
}

fn py_now() -> DateTime<Utc> {
    DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap()
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

/// Python's `_save_brief` defaults.
fn brief(session_id: &str, generated: DateTime<Utc>) -> Brief {
    Brief {
        session_id: session_id.into(),
        objective: "An objective".into(),
        generated: Some(generated.into()),
        model: Some("claude-haiku-4-5".into()),
        body: "body".into(),
        ..Brief::default()
    }
}

fn session_for(log: &Path) -> Session {
    let id = log.file_stem().unwrap().to_str().unwrap();
    Session::new(id, log.to_str().unwrap())
}

// ── the cases of test_artifacts.py ─────────────────────────────────────────

/// Neither artifact is recomputable, so a cache wipe must not destroy them
/// (ADR 0003 § the shared model).
#[test]
fn test_a_store_lives_in_the_durable_root_never_the_cache() {
    let home = Home::new();
    let path = home.store().path_for("sid");
    assert!(path.starts_with(home.0.path().join(".standup")), "{path:?}");
    assert!(!path.components().any(|c| c.as_os_str() == "cache"), "{path:?}");
    // the shipped constant, un-rooted: `$HOME/.standup/briefs/<id>.brief.md`
    assert_eq!(STORE.dir(), default_root().join("briefs"));
    assert_eq!(STORE.path_for("sid"), default_root().join("briefs/sid.brief.md"));
}

#[test]
fn test_an_orphan_artifact_is_pruned_and_a_live_one_kept() {
    let home = Home::new();
    let store = home.store();
    brief::save_in(&store, &brief("live", py_now())).unwrap();
    brief::save_in(&store, &brief("dead", py_now())).unwrap();

    store.prune_orphans(["live"]);

    assert!(store.read("live").is_some());
    assert!(store.read("dead").is_none());
}

#[test]
fn test_pruning_an_absent_store_is_not_an_error() {
    let home = Home::new();
    let store = home.store();
    assert!(!store.dir().exists());
    store.prune_orphans(["live"]);
}

/// Store half of `test_the_inbox_prunes_both_kinds_of_artifact` (the Brief
/// side; the Audit side is in `tests/audit.rs`): the live log's Brief survives
/// a prune keyed on the live ids, the dead one does not.
#[test]
fn test_the_inbox_prunes_briefs_of_logs_that_are_gone() {
    let home = Home::new();
    let store = home.store();
    let log = home.log_written_at(py_now());
    let live = session_for(&log).session_id;
    for sid in [live.as_str(), "dead"] {
        brief::save_in(&store, &brief(sid, py_now())).unwrap();
    }

    store.prune_orphans([live.as_str()]);

    assert!(brief::load_one_in(&store, &live).is_some());
    assert!(brief::load_one_in(&store, "dead").is_none());
}

/// Trustworthiness is a property of the artifact (ADR 0003 § the shared
/// model). The fixture's in-file timestamps predate the Brief; only the log's
/// mtime says the Session moved on. PARTIAL: the Transcript's "may be stale"
/// is wave C/D; here the inbox half (`load_for_sessions`) and the shared
/// vocabulary (`termout::claim_hedges`).
#[test]
fn test_every_surface_hedges_the_same_brief() {
    let home = Home::new();
    let store = home.store();
    let generated = py_now() - TimeDelta::minutes(30);
    let log = home.log_written_at(py_now());
    let mut b = brief(&session_for(&log).session_id, generated);
    b.objective = "Teach the inbox to read".into();
    b.status = Some("in-progress".into());
    b.body = "did some things".into();
    brief::save_in(&store, &b).unwrap();
    let mut sessions = vec![session_for(&log)];

    let inbox = brief::load_for_sessions_in(&store, &mut sessions);

    let found = &inbox[&sessions[0].session_id];
    assert!(found.stale);
    // the Session carries the same hedged Brief the map does
    assert_eq!(sessions[0].brief.as_ref(), Some(found));
    assert_eq!(
        termout::claim_hedges(found, false),
        ["in-progress".to_string(), termout::STALE_SHORT.to_string()]
    );
    assert_eq!(
        termout::claim_hedges(found, true),
        ["in-progress".to_string(), termout::STALE_LONG.to_string()]
    );
}

#[test]
fn load_for_sessions_skips_sessions_without_a_brief_and_keeps_order() {
    let home = Home::new();
    let store = home.store();
    let log = home.log_written_at(py_now());
    let (a, b) = ("aaaa", "bbbb");
    brief::save_in(&store, &brief(b, py_now())).unwrap();
    brief::save_in(&store, &brief(a, py_now())).unwrap();
    let log_s = log.to_str().unwrap();
    let mut sessions = vec![Session::new(b, log_s), Session::new("none", log_s), Session::new(a, log_s)];

    let got = brief::load_for_sessions_in(&store, &mut sessions);

    assert_eq!(got.keys().map(String::as_str).collect::<Vec<_>>(), [b, a]);
    assert!(sessions[1].brief.is_none());
    assert!(got.values().all(|x| !x.stale)); // generated just now: nothing moved on
}

/// A staled Brief hedges in `termout`'s words, and a stale claim stays stale.
/// PARTIAL (store + vocabulary half of
/// `test_every_surface_hedges_a_stale_claim_in_the_same_words`).
#[test]
fn test_every_surface_hedges_a_stale_claim_in_the_same_words() {
    let home = Home::new();
    let store = home.store();
    let generated = py_now() - TimeDelta::minutes(30);
    let log = home.log_written_at(py_now());
    let sid = session_for(&log).session_id;
    let mut b = brief(&sid, generated);
    b.objective = "Teach the inbox to read".into();
    brief::save_in(&store, &b).unwrap();

    let mut b = brief::load_one_in(&store, &sid).unwrap();
    assert!(termout::claim_hedges(&b, false).is_empty());
    stamp_staleness(Some(&mut b), Some(&log));

    assert_eq!(termout::claim_hedges(&b, false), [termout::STALE_SHORT]);
    assert_eq!(termout::claim_hedges(&b, true), [termout::STALE_LONG]);
    // never un-stales
    stamp_staleness(Some(&mut b), Some(&home.log_written_at(generated)));
    assert!(b.stale);
}

#[test]
fn test_a_saved_brief_reads_back_as_the_brief_the_views_render() {
    let home = Home::new();
    let store = home.store();
    let generated = py_now();
    let usage = obj(json!({"input_tokens": 12, "output_tokens": 340}));
    let mut b = brief("sid", generated);
    b.objective = "Teach the inbox to read".into();
    b.status = Some("in-progress".into());
    b.body = "- did a thing".into();
    b.gen_usage = Some(usage.clone());
    brief::save_in(&store, &b).unwrap();

    let got = brief::load_one_in(&store, "sid").unwrap();

    assert_eq!(
        (got.objective.as_str(), got.status.as_deref(), got.model.as_deref()),
        ("Teach the inbox to read", Some("in-progress"), Some("claude-haiku-4-5"))
    );
    assert_eq!(got.generated, Some(generated.into()));
    assert_eq!(got.body, "- did a thing");
    assert_eq!(got.gen_usage, Some(usage));
    assert!(brief::overhead_cost(&got) > 0.0); // priced as Brief Overhead
    assert!(!got.stale); // a fresh claim is never hedged
    assert_eq!(got, Brief { stale: false, ..b });
}

/// A hand-edited file the reader cannot make sense of is not an error — the
/// view shows what it showed before the artifact existed.
#[test]
fn test_an_unreadable_artifact_degrades_to_absent() {
    let home = Home::new();
    let store = home.store();
    fs::create_dir_all(store.dir()).unwrap();
    fs::write(store.path_for("sid"), "no frontmatter, no objective\n").unwrap();
    // frontmatter without an objective is just as empty
    fs::write(store.path_for("nobj"), "---\nstatus: done\n---\nbody\n").unwrap();
    fs::write(store.path_for("blank"), "---\nobjective:   \n---\nbody\n").unwrap();

    assert!(brief::load_one_in(&store, "sid").is_none());
    assert!(brief::load_one_in(&store, "nobj").is_none());
    assert!(brief::load_one_in(&store, "blank").is_none());
    assert!(brief::load_one_in(&store, "never-generated").is_none());
}

// ── overhead_cost ──────────────────────────────────────────────────────────

#[test]
fn overhead_cost_is_zero_when_unknown_or_unpriced() {
    let b = Brief::new("sid", "o");
    assert_eq!(brief::overhead_cost(&b), 0.0); // no usage
    let mut b = brief("sid", py_now());
    b.gen_usage = Some(Map::new());
    assert_eq!(brief::overhead_cost(&b), 0.0); // empty usage is falsy
    b.gen_usage = Some(obj(json!({"input_tokens": 5})));
    b.model = Some("gpt-9".into());
    assert_eq!(brief::overhead_cost(&b), 0.0); // unpriced model
    b.model = None;
    assert_eq!(brief::overhead_cost(&b), 0.0);
}

// ── byte parity with the Python build (ADR 0008 § the parity bar) ──────────

/// `brief.save(Brief(...))` as Python 3.14 wrote it (generated with
/// `uv run python`, `artifacts.ROOT` pointed at a temp dir).
const PYTHON_BRIEF: &str = "---\nobjective: Teach the inbox to read — café\nstatus: in-progress\n\
generated: 2026-07-22T21:40:00.123456+00:00\nmodel: claude-haiku-4-5\n\
gen_usage: {\"input_tokens\":12,\"output_tokens\":340,\"cache_read_input_tokens\":1000}\n\
---\n\n- did a thing\n\nsecond ünï\n";

/// A Brief with only the required fields: every optional key is omitted and the
/// empty body leaves a bare blank line, exactly as Python.
const PYTHON_BARE_BRIEF: &str = "---\nobjective: Bare\n---\n\n\n";

fn parity_brief() -> Brief {
    Brief {
        session_id: "sid".into(),
        objective: "Teach the inbox to read — café".into(),
        status: Some("in-progress".into()),
        generated: Some((Utc.with_ymd_and_hms(2026, 7, 22, 21, 40, 0).unwrap() + TimeDelta::microseconds(123_456)).into()),
        model: Some("claude-haiku-4-5".into()),
        body: "\n - did a thing\n\nsecond ünï\n".into(),
        stale: false,
        gen_usage: Some(obj(json!({"input_tokens": 12, "output_tokens": 340, "cache_read_input_tokens": 1000}))),
    }
}

#[test]
fn rust_writes_the_bytes_python_writes() {
    let home = Home::new();
    let store = home.store();

    let path = brief::save_in(&store, &parity_brief()).unwrap();
    assert_eq!(path, store.dir().join("sid.brief.md"));
    assert_eq!(fs::read_to_string(&path).unwrap(), PYTHON_BRIEF);

    let path = brief::save_in(&store, &Brief::new("bare", "Bare")).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), PYTHON_BARE_BRIEF);
}

#[test]
fn rust_reads_what_python_wrote_and_prices_it_as_python_does() {
    let home = Home::new();
    let store = home.store();
    fs::create_dir_all(store.dir()).unwrap();
    fs::write(store.path_for("sid"), PYTHON_BRIEF).unwrap();
    fs::write(store.path_for("bare"), PYTHON_BARE_BRIEF).unwrap();

    let got = brief::load_one_in(&store, "sid").unwrap();

    // body is stripped on read ("- did a thing\n\nsecond ünï")
    assert_eq!(got, Brief { body: "- did a thing\n\nsecond ünï".into(), ..parity_brief() });
    assert!(matches!(got.generated, Some(Timestamp::Aware(_))));
    // Python: brief.overhead_cost(load_one("sid")) == 0.001812 (haiku, 12 in /
    // 340 out / 1000 cache-read); bit-identical because rates keeps Python's
    // operation order
    assert_eq!(brief::overhead_cost(&got), 0.001812);

    let bare = brief::load_one_in(&store, "bare").unwrap();
    assert_eq!(bare, Brief::new("bare", "Bare"));
    assert_eq!(brief::overhead_cost(&bare), 0.0);
}

/// A naive `generated` (a hand edit that dropped the offset) survives the round
/// trip as naive, and is compared as UTC (ADR 0003 § the Artifact store).
#[test]
fn a_naive_generated_round_trips_and_is_hedged_as_utc() {
    let home = Home::new();
    let store = home.store();
    fs::create_dir_all(store.dir()).unwrap();
    fs::write(store.path_for("sid"), "---\nobjective: o\ngenerated: 2026-01-15T12:00:00\n---\nb\n").unwrap();
    let mut b = brief::load_one_in(&store, "sid").unwrap();
    assert!(matches!(b.generated, Some(Timestamp::Naive(_))));
    brief::save_in(&store, &b).unwrap();
    assert!(fs::read_to_string(store.path_for("sid")).unwrap().contains("generated: 2026-01-15T12:00:00\n"));

    let log = home.log_written_at(Utc.with_ymd_and_hms(2026, 1, 15, 12, 6, 0).unwrap());
    stamp_staleness(Some(&mut b), Some(&log));
    assert!(b.stale);
}
