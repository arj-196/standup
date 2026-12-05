//! The Artifact store: the shape a Session Brief and an Audit share on disk.
//! Port of `tests/test_artifacts.py`.
//!
//! Both are Out-of-Band Artifacts (ADR 0003 § the shared model) — durable-root
//! markdown with a frontmatter contract, written atomically, staled rather
//! than refreshed, pruned with the session log. These tests pin that one
//! shape.
//!
//! The real adapters (`brief`, `audit`) are wave B. Until they land, the
//! cases that need them run against `LocalBrief` / `LocalAudit` below — test-
//! local kinds that transcribe `brief.py` / `audit.py`'s save and load. Every
//! test marked `RE-RUN (wave B)` must be re-pointed at the real kinds; those
//! marked `PARTIAL` also drop a rendering assertion that needs wave C/D.

#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, FixedOffset, NaiveDate, TimeDelta, TimeZone, Utc};
use serde_json::{json, Map, Value};
use standup::artifacts::*;
use standup::clock::Timestamp;
use tempfile::TempDir;

// ── harness: a fake home, two kinds, a session log ─────────────────────────

const BRIEFS: Store = Store::new("briefs", ".brief.md");
const AUDITS: Store = Store::new("audits", ".audit.md");

/// The Rust `fake_home`: a throwaway home whose `.standup` is every store's
/// root — what conftest's rebinding of `artifacts.ROOT` does in Python.
struct Home {
    dir: TempDir,
}

impl Home {
    fn new() -> Self {
        Home { dir: TempDir::new().unwrap() }
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn briefs(&self) -> Store {
        BRIEFS.rooted_at(self.path().join(".standup"))
    }
    fn audits(&self) -> Store {
        AUDITS.rooted_at(self.path().join(".standup"))
    }
    /// A session log whose *mtime* is `when` — the one clock staleness is
    /// measured against (ADR 0003 § the shared model). Its content is
    /// irrelevant to the store; only the mtime is read.
    fn log_written_at(&self, when: DateTime<Utc>) -> PathBuf {
        let dir = self.path().join(".claude/projects/-tmp-tt");
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("1b2c3d4e-0000-0000-0000-000000000000.jsonl");
        fs::write(&log, "{}\n").unwrap();
        set_mtime(&log, when);
        log
    }
}

fn set_mtime(path: &Path, when: DateTime<Utc>) {
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::from(when)).unwrap();
}

/// `datetime.now(timezone.utc)`: microsecond resolution, as Python stamps.
fn py_now() -> DateTime<Utc> {
    DateTime::from_timestamp_micros(Utc::now().timestamp_micros()).unwrap()
}

/// A transcription of `models.Brief` + `brief.save` / `brief.load_one`.
#[derive(Debug, Clone, PartialEq)]
struct LocalBrief {
    session_id: String,
    objective: String,
    status: Option<String>,
    generated: Option<Timestamp>,
    model: Option<String>,
    body: String,
    stale: bool,
    gen_usage: Option<Map<String, Value>>,
}

impl Claim for LocalBrief {
    fn generated(&self) -> Option<Timestamp> {
        self.generated
    }
    fn stale(&self) -> bool {
        self.stale
    }
    fn set_stale(&mut self, stale: bool) {
        self.stale = stale;
    }
}

fn brief(session_id: &str, generated: DateTime<Utc>) -> LocalBrief {
    LocalBrief {
        session_id: session_id.into(),
        objective: "An objective".into(),
        status: None,
        generated: Some(generated.into()),
        model: Some("claude-haiku-4-5".into()),
        body: "body".into(),
        stale: false,
        gen_usage: None,
    }
}

fn save_brief(store: &Store, b: &LocalBrief) -> PathBuf {
    store
        .write(
            &b.session_id,
            [
                ("objective", FieldValue::from(b.objective.clone())),
                ("status", b.status.clone().into()),
                ("generated", b.generated.into()),
                ("model", b.model.clone().into()),
                ("gen_usage", b.gen_usage.clone().into()),
            ],
            &b.body,
        )
        .unwrap()
}

fn load_brief(store: &Store, session_id: &str) -> Option<LocalBrief> {
    let doc = store.read(session_id)?;
    let fm = &doc.frontmatter;
    Some(LocalBrief {
        session_id: session_id.into(),
        objective: fm.text("objective")?, // nothing worth showing
        status: fm.text("status"),
        generated: fm.timestamp("generated"),
        model: fm.text("model"),
        body: doc.body.trim().to_string(),
        stale: false,
        gen_usage: fm.mapping("gen_usage"),
    })
}

/// A transcription of `audit.Audit` + `audit.save` / `audit.load_one`.
#[derive(Debug, Clone, PartialEq)]
struct LocalAudit {
    session_id: String,
    body: String,
    generated: Option<Timestamp>,
    target_title: Option<String>,
    siblings_considered: i64,
    overhead: Vec<Map<String, Value>>,
    stale: bool,
}

impl Claim for LocalAudit {
    fn generated(&self) -> Option<Timestamp> {
        self.generated
    }
    fn stale(&self) -> bool {
        self.stale
    }
    fn set_stale(&mut self, stale: bool) {
        self.stale = stale;
    }
}

fn audit(session_id: &str, generated: DateTime<Utc>) -> LocalAudit {
    LocalAudit {
        session_id: session_id.into(),
        body: "## Verdict\nbody".into(),
        generated: Some(generated.into()),
        target_title: Some("A title".into()),
        siblings_considered: 0,
        overhead: Vec::new(),
        stale: false,
    }
}

fn save_audit(store: &Store, a: &LocalAudit) -> PathBuf {
    // a pass with no recorded usage is not written (Python: `if o.get("usage")`)
    let truthy = |v: Option<&Value>| match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Object(m)) => !m.is_empty(),
        Some(_) => true,
    };
    let overhead: Vec<Value> = a
        .overhead
        .iter()
        .filter(|o| truthy(o.get("usage")))
        .map(|o| json!({"label": o["label"], "model": o["model"], "usage": o["usage"]}))
        .collect();
    store
        .write(
            &a.session_id,
            [
                ("session_id", FieldValue::from(a.session_id.clone())),
                ("target_title", a.target_title.clone().into()),
                ("generated", a.generated.into()),
                ("siblings_considered", a.siblings_considered.into()),
                ("overhead", overhead.into()),
            ],
            &a.body,
        )
        .unwrap()
}

fn load_audit(store: &Store, session_id: &str) -> Option<LocalAudit> {
    let doc = store.read(session_id)?;
    let fm = &doc.frontmatter;
    Some(LocalAudit {
        session_id: session_id.into(),
        body: doc.body.trim().to_string(),
        generated: fm.timestamp("generated"),
        target_title: fm.text("target_title"),
        siblings_considered: fm.count("siblings_considered"),
        overhead: fm.records("overhead"),
        stale: false,
    })
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

// ── the cases of test_artifacts.py ─────────────────────────────────────────

/// Neither artifact is recomputable, so a cache wipe must not destroy them
/// (ADR 0003 § the shared model). RE-RUN (wave B) against `brief::STORE`
/// and `audit::STORE`.
#[test]
fn test_a_store_lives_in_the_durable_root_never_the_cache() {
    let home = Home::new();
    for store in [home.briefs(), home.audits()] {
        let path = store.path_for("sid");
        assert!(path.starts_with(home.path().join(".standup")), "{path:?}");
        assert!(!path.components().any(|c| c.as_os_str() == "cache"), "{path:?}");
    }
    // and the default root is `$HOME/.standup`, read at call time
    assert_eq!(BRIEFS.dir(), default_root().join("briefs"));
    assert!(default_root().ends_with(".standup"));
}

/// What the generator writes is what the reader reads — every value type the
/// two artifacts carry (text, timestamp, count, JSON object, JSON list). One
/// contract, stated once in each direction (ADR 0003 § the Artifact store).
#[test]
fn test_frontmatter_round_trips_through_the_store() {
    let home = Home::new();
    let store = home.briefs();
    let generated = Timestamp::from(Utc.with_ymd_and_hms(2026, 7, 22, 21, 40, 0).unwrap());
    store
        .write(
            "sid",
            [
                ("objective", FieldValue::from("Teach the inbox to read")),
                ("generated", generated.into()),
                ("siblings_considered", 4i64.into()),
                ("gen_usage", obj(json!({"input_tokens": 12, "output_tokens": 340})).into()),
                ("overhead", vec![json!({"label": "loop-expert", "model": "claude-sonnet-5"})].into()),
                ("status", FieldValue::Null), // absent values are omitted, not written empty
            ],
            "the body\n",
        )
        .unwrap();

    let doc = store.read("sid").expect("written");

    assert_eq!(doc.frontmatter.text("objective").as_deref(), Some("Teach the inbox to read"));
    assert_eq!(doc.frontmatter.timestamp("generated"), Some(generated));
    assert_eq!(doc.frontmatter.count("siblings_considered"), 4);
    assert_eq!(
        doc.frontmatter.mapping("gen_usage"),
        Some(obj(json!({"input_tokens": 12, "output_tokens": 340})))
    );
    assert_eq!(
        doc.frontmatter.records("overhead"),
        vec![obj(json!({"label": "loop-expert", "model": "claude-sonnet-5"}))]
    );
    assert_eq!(doc.frontmatter.text("status"), None);
    assert_eq!(doc.body, "the body");
}

// ── staleness: one comparison, one clock ───────────────────────────────────

/// Staled, not refreshed, and not until past the tolerance the generator is
/// allowed to lag by (ADR 0003 § the Artifact store). Parametrised in Python:
/// past tolerance / exactly at tolerance / no lag.
#[test]
fn test_a_session_that_grew_past_the_claim_stales_it() {
    for (lag, stale) in [
        (TimeDelta::minutes(6), true),
        (TOLERANCE, false),        // exactly at tolerance is not yet stale:
        (TimeDelta::zero(), false), // the generator is allowed to lag that far
    ] {
        let home = Home::new();
        let generated = py_now() - TimeDelta::hours(2);
        let log = home.log_written_at(generated + lag);

        assert_eq!(log_advanced_past(Some(generated.into()), Some(&log)), stale, "lag {lag}");
    }
}

/// Every writer stamps UTC, so a naive `generated` is a hand edit that
/// dropped the offset — it is compared, not silently exempted from hedging
/// (ADR 0003 § the Artifact store, which retracts refusing the comparison).
#[test]
fn test_a_naive_generated_timestamp_is_read_as_utc() {
    let home = Home::new();
    let aware = py_now() - TimeDelta::hours(2);
    let log = home.log_written_at(aware + TimeDelta::minutes(6));

    let naive = Timestamp::Naive(aware.naive_utc());
    assert!(log_advanced_past(Some(naive), Some(&log)));
}

/// An undated artifact, or one whose Session log is gone, is left unhedged:
/// silence about staleness is not evidence of it.
#[test]
fn test_nothing_to_compare_against_never_hedges() {
    let home = Home::new();
    let log = home.log_written_at(py_now());
    let now = Timestamp::from(py_now());

    assert!(!log_advanced_past(None, Some(&log)));
    assert!(!log_advanced_past(Some(now), None));
    assert!(!log_advanced_past(Some(now), Some(&log.parent().unwrap().join("gone.jsonl"))));
}

/// Trustworthiness is a property of the artifact (ADR 0003 § the shared
/// model). PARTIAL + RE-RUN (wave B/C): Python loads through
/// `brief.load_for_sessions` over `claude_logs.scan_sessions` and also asserts
/// the Transcript says "may be stale"; this keeps the staleness half — the
/// log's mtime, not its in-file timestamps, says the Session moved on.
#[test]
fn test_every_surface_hedges_the_same_brief() {
    let home = Home::new();
    let store = home.briefs();
    let generated = py_now() - TimeDelta::minutes(30);
    let log = home.log_written_at(py_now());
    let sid = log.file_stem().unwrap().to_str().unwrap().to_string();
    let mut b = brief(&sid, generated);
    b.objective = "Teach the inbox to read".into();
    b.status = Some("in-progress".into());
    b.body = "did some things".into();
    save_brief(&store, &b);

    let mut loaded = load_brief(&store, &sid).unwrap();
    stamp_staleness(Some(&mut loaded), Some(&log));

    assert!(loaded.stale);
}

// ── pruning: an orphan goes the way of a cache row ─────────────────────────

/// An orphan goes the way of a cache row (ADR 0003 § the shared model).
/// Parametrised over briefs and audits. RE-RUN (wave B) with the real kinds.
#[test]
fn test_an_orphan_artifact_is_pruned_and_a_live_one_kept() {
    // briefs
    let home = Home::new();
    let store = home.briefs();
    save_brief(&store, &brief("live", py_now()));
    save_brief(&store, &brief("dead", py_now()));
    store.prune_orphans(["live"]);
    assert!(store.read("live").is_some());
    assert!(store.read("dead").is_none());

    // audits
    let home = Home::new();
    let store = home.audits();
    save_audit(&store, &audit("live", py_now()));
    save_audit(&store, &audit("dead", py_now()));
    store.prune_orphans(["live"]);
    assert!(store.read("live").is_some());
    assert!(store.read("dead").is_none());
}

/// Nothing has ever been generated: pruning is best-effort, never fails.
/// Parametrised over briefs and audits.
#[test]
fn test_pruning_an_absent_store_is_not_an_error() {
    let home = Home::new();
    for store in [home.briefs(), home.audits()] {
        assert!(!store.dir().exists());
        store.prune_orphans(["live"]);
    }
}

/// One inbox run drops the Briefs *and* the Audits of logs that are gone
/// (ADR 0003 § the shared model). PARTIAL + RE-RUN (wave D): Python drives
/// this through `cli.main(["--projects-dir", …, "-j"])`; this pins the store
/// half — the same live set prunes both kinds.
#[test]
fn test_the_inbox_prunes_both_kinds_of_artifact() {
    let home = Home::new();
    let (briefs, audits) = (home.briefs(), home.audits());
    let log = home.log_written_at(py_now());
    let live = log.file_stem().unwrap().to_str().unwrap().to_string();
    for sid in [live.as_str(), "dead"] {
        save_brief(&briefs, &brief(sid, py_now()));
        save_audit(&audits, &audit(sid, py_now()));
    }

    for store in [&briefs, &audits] {
        store.prune_orphans([live.as_str()]);
    }

    assert!(load_brief(&briefs, &live).is_some());
    assert!(load_audit(&audits, &live).is_some());
    assert!(load_brief(&briefs, "dead").is_none());
    assert!(load_audit(&audits, "dead").is_none());
}

/// The `cli` half of the case above, as Python drives it: one
/// `standup --projects-dir … -j` run over a real Session log prunes the
/// Briefs *and* the Audits of logs that are gone.
#[test]
fn test_the_inbox_prunes_both_kinds_of_artifact_through_the_cli() {
    let home = Home::new();
    let scratch = repos::Scratch::new();
    let repo = scratch.repo("tt", repos::RepoOpts::default());
    let projects = home.path().join(".claude").join("projects");
    let log = sessions::fixture_session_with(
        &repo.p(),
        sessions::FixtureOpts::new().start(sessions::an_hour_ago()),
    )
    .save(&projects);
    let live = log.file_stem().unwrap().to_str().unwrap().to_string();
    let (briefs, audits) = (home.briefs(), home.audits());
    for sid in [live.as_str(), "dead"] {
        save_brief(&briefs, &brief(sid, py_now()));
        save_audit(&audits, &audit(sid, py_now()));
    }

    let env = standup::cli::Env::for_home(home.path());
    let argv: Vec<String> = vec!["--projects-dir".into(), projects.to_string_lossy().into_owned(), "-j".into()];
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(standup::cli::run(&argv, &env, &mut out, &mut err), 0, "{}", String::from_utf8_lossy(&err));

    assert!(standup::brief::load_one_in(&briefs, &live).is_some());
    assert!(standup::audit::load_one_in(&audits, &live).is_some());
    assert!(standup::brief::load_one_in(&briefs, "dead").is_none());
    assert!(standup::audit::load_one_in(&audits, "dead").is_none());
}

// ── one tolerance behind both the debounce and the hedge ───────────────────

/// The debounce and the hedge are the same number, so the window where the
/// generator refuses to rewrite sits wholly inside the window where a reader
/// trusts the claim — never the other way round
/// (ADR 0003 § the Artifact store). They read different quantities: the
/// artifact's own mtime against now, and its `generated` against the log.
/// Parametrised in Python: inside / at / past tolerance.
#[test]
fn test_the_generator_never_declines_to_rewrite_what_a_reader_hedges() {
    for (lag, fresh, stale) in [
        (TimeDelta::minutes(4), true, false),
        (TOLERANCE, false, false), // the generator may rewrite here; a
        (TimeDelta::minutes(6), false, true), // reader does not hedge until past it
    ] {
        let home = Home::new();
        let store = home.briefs();
        let now = py_now();
        let generated = now - lag;
        save_brief(&store, &brief("sid", generated));
        set_mtime(&store.path_for("sid"), generated);
        let log = home.log_written_at(now);

        assert_eq!(store.written_within_tolerance("sid"), fresh, "lag {lag}");
        assert_eq!(log_advanced_past(Some(generated.into()), Some(&log)), stale, "lag {lag}");
        assert!(!(fresh && stale)); // the invariant the shared constant buys
    }
}

/// The lock is the first thing a generation writes, and on a machine that has
/// never produced an artifact its directory does not exist yet. The store
/// owns the location, so the store makes the room
/// (ADR 0003 § the Artifact store).
#[test]
fn test_a_generation_lock_can_be_taken_on_a_fresh_install() {
    let home = Home::new();
    let store = home.briefs();
    assert!(!store.dir().exists());

    let lock = store.lock_for("sid");
    // O_CREAT | O_EXCL | O_WRONLY
    drop(OpenOptions::new().write(true).create_new(true).open(&lock).unwrap());

    assert_eq!(lock.parent().unwrap(), store.dir());
    // and the lock is not an artifact: pruning leaves it to its generation
    store.prune_orphans(Vec::<String>::new());
    assert!(lock.exists());
}

// ── the two adapters, over the one store ───────────────────────────────────

/// RE-RUN (wave B) against `brief::save` / `brief::load_one`; the Python case
/// also asserts `brief.overhead_cost(b) > 0` (Brief Overhead, priced by
/// `rates`), which needs the real adapter.
#[test]
fn test_a_saved_brief_reads_back_as_the_brief_the_views_render() {
    let home = Home::new();
    let store = home.briefs();
    let generated = py_now();
    let usage = obj(json!({"input_tokens": 12, "output_tokens": 340}));
    let mut b = brief("sid", generated);
    b.objective = "Teach the inbox to read".into();
    b.status = Some("in-progress".into());
    b.body = "- did a thing".into();
    b.gen_usage = Some(usage.clone());
    save_brief(&store, &b);

    let got = load_brief(&store, "sid").unwrap();

    assert_eq!(
        (got.objective.as_str(), got.status.as_deref(), got.model.as_deref()),
        ("Teach the inbox to read", Some("in-progress"), Some("claude-haiku-4-5"))
    );
    assert_eq!(got.generated, Some(generated.into()));
    assert_eq!(got.body, "- did a thing");
    assert_eq!(got.gen_usage, Some(usage));
    assert!(!got.stale); // a fresh claim is never hedged
}

/// RE-RUN (wave B) against `audit::save` / `audit::load_one`; the Python
/// case also checks `overhead_cost` against the itemisation, which needs
/// `rates` and the real `Audit`.
#[test]
fn test_a_saved_audit_reads_back_with_its_itemised_overhead() {
    let home = Home::new();
    let store = home.audits();
    let generated = py_now();
    let mut a = audit("sid", generated);
    a.target_title = Some("Teach the inbox to read".into());
    a.siblings_considered = 12;
    a.body = "## Verdict\nMostly scriptable.".into();
    a.overhead = vec![
        obj(json!({"label": "loop-expert", "model": "claude-sonnet-5",
                   "usage": {"input_tokens": 900, "output_tokens": 200}})),
        obj(json!({"label": "concluder", "model": "claude-opus-5",
                   "usage": {"input_tokens": 400, "output_tokens": 600}})),
        obj(json!({"label": "no-usage", "model": "claude-sonnet-5", "usage": null})),
    ];
    save_audit(&store, &a);

    let got = load_audit(&store, "sid").unwrap();

    assert_eq!(got.target_title.as_deref(), Some("Teach the inbox to read"));
    assert_eq!(got.siblings_considered, 12);
    assert_eq!(got.body, "## Verdict\nMostly scriptable.");
    assert_eq!(got.generated, Some(generated.into()));
    // a pass with no recorded usage is not written, so it cannot be itemised
    let labels: Vec<&str> = got.overhead.iter().map(|o| o["label"].as_str().unwrap()).collect();
    assert_eq!(labels, ["loop-expert", "concluder"]);
}

/// Neither is a derived fact, so both wear the `~` idiom and say when they are
/// only a status, not a conclusion (CONTEXT.md → Session Brief, Audit). The
/// `cli::render_audit` half; the Transcript half of the Python case is
/// `tests/transcript.rs`' (its `brief · in-progress` header assertions).
#[test]
fn test_both_artifacts_render_as_marked_claims() {
    let home = Home::new();
    let generated = py_now();
    let log = home.log_written_at(generated);
    let sid = log.file_stem().unwrap().to_str().unwrap().to_string();
    let mut a = audit(&sid, generated);
    a.target_title = Some("Teach the inbox to read".into());
    a.siblings_considered = 3;
    a.body = "## Verdict\nMostly scriptable.".into();
    a.overhead = vec![json!({"label": "concluder", "model": "claude-opus-5",
                             "usage": {"input_tokens": 400, "output_tokens": 600}})
        .as_object()
        .unwrap()
        .clone()];
    save_audit(&home.audits(), &a);

    let real = standup::audit::load_one_in(&home.audits(), &sid).unwrap();
    let audit_text = standup::cli::render_audit(&real, &standup::termout::Style::new(false), 100);

    let date = generated.date_naive().format("%Y-%m-%d").to_string();
    assert!(audit_text.contains(&format!("~ audit · {date}")));
    assert!(audit_text.contains("3 siblings considered"));
    assert!(audit_text.contains("concluder $")); // itemised overhead
}

/// One `~`-claim renderer, three surfaces (ADR 0003 § the shared model).
/// PARTIAL + RE-RUN (wave B/C): Python renders the inbox line, Transcript and
/// `audit` view and checks each hedges in `termout`'s words; this keeps the
/// half the store owns — `stamp_staleness` marks both kinds from one log.
#[test]
fn test_every_surface_hedges_a_stale_claim_in_the_same_words() {
    let home = Home::new();
    let generated = py_now() - TimeDelta::minutes(30);
    let log = home.log_written_at(py_now());
    let sid = log.file_stem().unwrap().to_str().unwrap().to_string();
    let mut b = brief(&sid, generated);
    b.objective = "Teach the inbox to read".into();
    save_brief(&home.briefs(), &b);
    save_audit(&home.audits(), &audit(&sid, generated));

    let mut b = load_brief(&home.briefs(), &sid).unwrap();
    let mut a = load_audit(&home.audits(), &sid).unwrap();
    stamp_staleness(Some(&mut b), Some(&log));
    stamp_staleness(Some(&mut a), Some(&log));

    assert!(b.stale && a.stale);
    // the `audit` view's half: it marks the claim and hedges it in the roomy
    // spelling a rule has space for (the inbox and Transcript halves are
    // `render.rs`' and `transcript.rs`')
    let mut real = standup::audit::load_one_in(&home.audits(), &sid).unwrap();
    stamp_staleness(Some(&mut real), Some(&log));
    let audit_text = standup::cli::render_audit(&real, &standup::termout::Style::new(false), 100);
    assert!(audit_text.contains(standup::termout::CLAIM));
    assert!(audit_text.contains(standup::termout::STALE_LONG));
    // never un-stales: a fresh log does not clear it
    let fresh_log = home.log_written_at(generated);
    stamp_staleness(Some(&mut b), Some(&fresh_log));
    assert!(b.stale);
}

/// A hand-edited file the reader cannot make sense of is not an error — the
/// view shows what it showed before the artifact existed
/// (ADR 0003 § the shared model). RE-RUN (wave B) with the real kinds.
#[test]
fn test_an_unreadable_artifact_degrades_to_absent() {
    let home = Home::new();
    let briefs = home.briefs();
    fs::create_dir_all(briefs.path_for("sid").parent().unwrap()).unwrap();
    fs::write(briefs.path_for("sid"), "no frontmatter, no objective\n").unwrap();

    assert!(load_brief(&briefs, "sid").is_none());
    assert!(load_brief(&briefs, "never-generated").is_none());
    assert!(load_audit(&home.audits(), "never-generated").is_none());
}

// ── byte parity with the Python build (ADR 0008 § the parity bar) ──────────

/// `Store.write("sid", fields, body)` as Python 3.14 wrote it — every value
/// type `_render` distinguishes, non-ASCII, floats, an offset with seconds.
/// Generated with `uv run python` against the Python build's `artifacts.py`.
const PYTHON_WRITTEN: &str = r#"---
objective: Teach the inbox to read — café
generated: 2026-07-22T21:40:00.123456+00:00
naive: 2026-07-22T21:40:00
offset: 2026-01-15T14:30:00-02:00:30
siblings_considered: 4
ratio: 0.1
big: 1e+16
flag: True
gen_usage: {"input_tokens":12,"output_tokens":340,"cost":1e-05,"neg":-0.0,"note":"\u00e9\ud83d\ude00\u007f\u0001\"\\/\n\t"}
overhead: [{"label":"loop-expert","model":"claude-sonnet-5","usage":null},{"label":"x","f":[1.0,2.5e-07,123456789.123]}]
empty: {}
nolist: []
---

the body — ünïcode

- line
"#;

#[test]
fn rust_writes_the_bytes_python_writes() {
    let home = Home::new();
    let store = home.briefs();
    let generated = Utc.with_ymd_and_hms(2026, 7, 22, 21, 40, 0).unwrap() + TimeDelta::microseconds(123_456);
    let naive = NaiveDate::from_ymd_opt(2026, 7, 22).unwrap().and_hms_opt(21, 40, 0).unwrap();
    let offset = FixedOffset::west_opt(2 * 3600 + 30).unwrap().with_ymd_and_hms(2026, 1, 15, 14, 30, 0).unwrap();
    let path = store
        .write(
            "sid",
            [
                ("objective", FieldValue::from("Teach the inbox to read — café")),
                ("status", FieldValue::Null),
                ("generated", Timestamp::from(generated).into()),
                ("naive", Timestamp::Naive(naive).into()),
                ("offset", Timestamp::Aware(offset).into()),
                ("siblings_considered", 4i64.into()),
                ("ratio", 0.1f64.into()),
                ("big", 1e16f64.into()),
                ("flag", true.into()),
                (
                    "gen_usage",
                    obj(json!({"input_tokens": 12, "output_tokens": 340, "cost": 1e-05, "neg": -0.0,
                               "note": "é\u{1F600}\u{7f}\u{1}\"\\/\n\t"}))
                    .into(),
                ),
                (
                    "overhead",
                    vec![
                        json!({"label": "loop-expert", "model": "claude-sonnet-5", "usage": null}),
                        json!({"label": "x", "f": [1.0, 2.5e-7, 123456789.123]}),
                    ]
                    .into(),
                ),
                ("empty", Map::new().into()),
                ("nolist", Vec::<Value>::new().into()),
            ],
            "\n  the body — ünïcode\n\n- line\n\n",
        )
        .unwrap();

    assert_eq!(path, store.dir().join("sid.brief.md"));
    assert_eq!(fs::read_to_string(&path).unwrap(), PYTHON_WRITTEN);
    // the per-process scratch file is gone: it was renamed into place
    let names: Vec<_> = fs::read_dir(store.dir()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["sid.brief.md"]);
}

#[test]
fn rust_reads_what_python_wrote_as_python_reads_it() {
    let home = Home::new();
    let store = home.briefs();
    fs::create_dir_all(store.dir()).unwrap();
    fs::write(store.path_for("sid"), PYTHON_WRITTEN).unwrap();

    let doc = store.read("sid").unwrap();
    let fm = &doc.frontmatter;

    // right-hand sides: what Python's Frontmatter accessors returned
    assert_eq!(fm.text("objective").as_deref(), Some("Teach the inbox to read — café"));
    let iso = |k| fm.timestamp(k).map(|t| t.isoformat());
    assert_eq!(iso("generated").as_deref(), Some("2026-07-22T21:40:00.123456+00:00"));
    assert_eq!(iso("naive").as_deref(), Some("2026-07-22T21:40:00"));
    assert_eq!(iso("offset").as_deref(), Some("2026-01-15T14:30:00-02:00:30"));
    assert!(matches!(fm.timestamp("naive"), Some(Timestamp::Naive(_))));
    assert_eq!(fm.count("siblings_considered"), 4);
    assert_eq!(
        fm.mapping("gen_usage"),
        Some(obj(json!({"input_tokens": 12, "output_tokens": 340, "cost": 1e-05, "neg": -0.0,
                        "note": "é\u{1F600}\u{7f}\u{1}\"\\/\n\t"})))
    );
    assert_eq!(
        fm.records("overhead"),
        vec![
            obj(json!({"label": "loop-expert", "model": "claude-sonnet-5", "usage": null})),
            obj(json!({"label": "x", "f": [1.0, 2.5e-7, 123456789.123]})),
        ]
    );
    assert_eq!(doc.body, "the body — ünïcode\n\n- line");

    // and writing what was read writes the same bytes back
    let round: Vec<(String, FieldValue)> = ["objective", "generated", "naive", "offset"]
        .into_iter()
        .map(|k| {
            let v = if k == "objective" { fm.text(k).into() } else { fm.timestamp(k).into() };
            (k.to_string(), v)
        })
        .collect();
    let path = store.write("again", round, "x").unwrap();
    let again = fs::read_to_string(path).unwrap();
    assert!(again.starts_with(
        "---\nobjective: Teach the inbox to read — café\ngenerated: 2026-07-22T21:40:00.123456+00:00\n\
         naive: 2026-07-22T21:40:00\noffset: 2026-01-15T14:30:00-02:00:30\n---\n\nx\n"
    ));
}

/// A hand-edited artifact: CRLF line ends, quoted values, junk lines, an
/// indented closing fence, a lone `\r` in the body. Every expectation is
/// what Python's reader returned for the same bytes.
#[test]
fn a_hand_edited_artifact_reads_as_python_reads_it() {
    let hand = "---\r\nobjective: 'quoted: with colon'\r\nstatus: \"done\"\r\nno separator line\r\n\
                : empty key\r\n  count :  0012 \r\nbad_count: 1.5\r\nunder: 1_000\r\nsigned: -7\r\n\
                when: 2026-01-15 12:00\r\nbadwhen: yesterday\r\nmixed: '\"\r\n\
                recs: [1, {\"a\": 1}, \"x\", {\"b\": [true, null]}]\r\nmap: [1]\r\n  ---  \r\n\r\n\
                body line\rsecond\r\n\r\n";
    let home = Home::new();
    let store = home.briefs();
    fs::create_dir_all(store.dir()).unwrap();
    fs::write(store.path_for("hand"), hand).unwrap();

    let doc = store.read("hand").unwrap();
    let fm = &doc.frontmatter;

    assert_eq!(fm.text("objective").as_deref(), Some("quoted: with colon"));
    assert_eq!(fm.text("status").as_deref(), Some("done"));
    assert_eq!(fm.text("mixed").as_deref(), Some("'\""));
    assert_eq!(fm.text("count").as_deref(), Some("0012"));
    assert_eq!(fm.text("nope"), None);
    for (key, plain, with_default) in [
        ("count", 12, 12),
        ("bad_count", 0, 9),
        ("under", 1000, 1000),
        ("signed", -7, -7),
        ("nope", 0, 9),
    ] {
        assert_eq!((fm.count(key), fm.count_or(key, 9)), (plain, with_default), "{key}");
    }
    assert_eq!(fm.timestamp("when").map(|t| t.isoformat()).as_deref(), Some("2026-01-15T12:00:00"));
    assert_eq!(fm.timestamp("badwhen"), None);
    assert_eq!(fm.records("recs"), vec![obj(json!({"a": 1})), obj(json!({"b": [true, null]}))]);
    assert_eq!(fm.mapping("map"), None);
    assert_eq!(fm.mapping("recs"), None);
    assert_eq!(doc.body, "body line\nsecond");
}

#[test]
fn a_file_without_a_closing_fence_is_all_body() {
    let home = Home::new();
    let store = home.briefs();
    fs::create_dir_all(store.dir()).unwrap();
    fs::write(store.path_for("open"), "---\nobjective: x\n\n  body\n").unwrap();
    fs::write(store.path_for("bytes"), b"---\nobjective: caf\xe9\n---\nb\xffody\n").unwrap();

    let doc = store.read("open").unwrap();
    assert_eq!(doc.frontmatter.text("objective"), None);
    assert_eq!(doc.body, "---\nobjective: x\n\n  body");
    // invalid UTF-8 is replaced, as read_text(errors="replace") does
    let doc = store.read("bytes").unwrap();
    assert_eq!(doc.frontmatter.text("objective").as_deref(), Some("caf\u{fffd}"));
    assert_eq!(doc.body, "b\u{fffd}ody");
}

#[test]
fn pruning_matches_pythons_glob() {
    let home = Home::new();
    let store = home.briefs();
    fs::create_dir_all(store.dir()).unwrap();
    for name in [".brief.md", "live.brief.md", "dead.brief.md", "x.BRIEF.MD", "live.brief.md.lock",
                 "dead.brief.md.123.tmp", "notes.txt"] {
        fs::write(store.dir().join(name), "").unwrap();
    }
    store.prune_orphans(["live"]);
    let mut left: Vec<String> = fs::read_dir(store.dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    // `*.brief.md` matches the dotfile (id "") and is case-sensitive
    assert_eq!(left, ["dead.brief.md.123.tmp", "live.brief.md", "live.brief.md.lock", "notes.txt", "x.BRIEF.MD"]);
}

#[test]
fn a_missing_root_reads_as_absent_and_writes_create_it() {
    let home = Home::new();
    let store = home.briefs();
    assert!(store.read("sid").is_none());
    assert!(!store.written_within_tolerance("sid"));
    save_brief(&store, &brief("sid", py_now()));
    assert!(store.written_within_tolerance("sid"));
}

/// `log_advanced_past` reads the log's mtime as Python does — microseconds,
/// rounded half-even from a float — so a boundary lands on the same side.
#[test]
fn staleness_compares_at_microsecond_resolution() {
    let home = Home::new();
    let generated = Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap() + TimeDelta::microseconds(1);
    // mtime 1 ns past generated + TOLERANCE: Python rounds it away, not stale
    let log = home.log_written_at(generated + TOLERANCE + TimeDelta::nanoseconds(1));
    assert!(!log_advanced_past(Some(generated.into()), Some(&log)));
    let log = home.log_written_at(generated + TOLERANCE + TimeDelta::microseconds(1));
    assert!(log_advanced_past(Some(generated.into()), Some(&log)));
}
