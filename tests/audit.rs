//! The Audit adapter over the Artifact store (ADR 0003 § the Audit). Port of
//! the Audit-shaped cases of `tests/test_artifacts.py`, re-run against the real
//! `audit` kind (the artifacts agent's `LocalAudit` stood in until now).
//!
//! Still for waves C/D: the `cli._render_audit` / `transcript` halves of
//! `test_both_artifacts_render_as_marked_claims` and
//! `test_every_surface_hedges_a_stale_claim_in_the_same_words`, and the
//! `cli.main` half of `test_the_inbox_prunes_both_kinds_of_artifact`.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use serde_json::{json, Map, Value};
use standup::artifacts::{self, default_root, stamp_staleness};
use standup::audit::{self, Audit, STORE};
use standup::brief;
use standup::clock::Timestamp;
use standup::termout;
use tempfile::TempDir;

struct Home(TempDir);

impl Home {
    fn new() -> Self {
        Home(TempDir::new().unwrap())
    }
    fn root(&self) -> PathBuf {
        self.0.path().join(".standup")
    }
    fn store(&self) -> artifacts::Store {
        STORE.rooted_at(self.root())
    }
    fn log_written_at(&self, when: DateTime<Utc>) -> PathBuf {
        let dir = self.0.path().join(".claude/projects/-tmp-tt");
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("1b2c3d4e-0000-0000-0000-000000000000.jsonl");
        fs::write(&log, "{}\n").unwrap();
        File::options().write(true).open(&log).unwrap().set_modified(SystemTime::from(when)).unwrap();
        log
    }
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

/// Python's `_save_audit` defaults.
fn audit(session_id: &str, generated: DateTime<Utc>) -> Audit {
    Audit {
        session_id: session_id.into(),
        body: "## Verdict\nbody".into(),
        generated: Some(generated.into()),
        target_title: Some("A title".into()),
        ..Audit::default()
    }
}

fn stem(log: &Path) -> String {
    log.file_stem().unwrap().to_str().unwrap().to_string()
}

// ── the cases of test_artifacts.py ─────────────────────────────────────────

#[test]
fn test_a_store_lives_in_the_durable_root_never_the_cache() {
    let home = Home::new();
    let path = home.store().path_for("sid");
    assert!(path.starts_with(home.root()), "{path:?}");
    assert!(!path.components().any(|c| c.as_os_str() == "cache"), "{path:?}");
    assert_eq!(STORE.path_for("sid"), default_root().join("audits/sid.audit.md"));
}

#[test]
fn test_an_orphan_artifact_is_pruned_and_a_live_one_kept() {
    let home = Home::new();
    let store = home.store();
    audit::save_in(&store, &audit("live", py_now())).unwrap();
    audit::save_in(&store, &audit("dead", py_now())).unwrap();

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

/// Store half of `test_the_inbox_prunes_both_kinds_of_artifact`: one live set
/// prunes the Briefs *and* the Audits of logs that are gone.
#[test]
fn test_the_inbox_prunes_both_kinds_of_artifact() {
    let home = Home::new();
    let (briefs, audits) = (brief::STORE.rooted_at(home.root()), home.store());
    let live = stem(&home.log_written_at(py_now()));
    for sid in [live.as_str(), "dead"] {
        brief::save_in(&briefs, &standup::models::Brief::new(sid, "o")).unwrap();
        audit::save_in(&audits, &audit(sid, py_now())).unwrap();
    }

    for store in [&briefs, &audits] {
        store.prune_orphans([live.as_str()]);
    }

    assert!(brief::load_one_in(&briefs, &live).is_some());
    assert!(audit::load_one_in(&audits, &live).is_some());
    assert!(brief::load_one_in(&briefs, "dead").is_none());
    assert!(audit::load_one_in(&audits, "dead").is_none());
}

#[test]
fn test_a_saved_audit_reads_back_with_its_itemised_overhead() {
    let home = Home::new();
    let store = home.store();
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
    audit::save_in(&store, &a).unwrap();

    let got = audit::load_one_in(&store, "sid").unwrap();

    assert_eq!(got.target_title.as_deref(), Some("Teach the inbox to read"));
    assert_eq!(got.siblings_considered, 12);
    assert_eq!(got.body, "## Verdict\nMostly scriptable.");
    assert_eq!(got.generated, Some(generated.into()));
    // a pass with no recorded usage is not written, so it cannot be itemised
    let items = got.overhead_items();
    assert_eq!(items.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(), ["loop-expert", "concluder"]);
    let sum: f64 = items.iter().map(|(_, c)| c).sum();
    assert!((got.overhead_cost() - sum).abs() < 1e-12);
    assert!(got.overhead_cost() > 0.0);
    assert!(!got.stale);
}

#[test]
fn test_every_surface_hedges_a_stale_claim_in_the_same_words() {
    let home = Home::new();
    let store = home.store();
    let generated = py_now() - TimeDelta::minutes(30);
    let log = home.log_written_at(py_now());
    let sid = stem(&log);
    audit::save_in(&store, &audit(&sid, generated)).unwrap();

    let mut a = audit::load_one_in(&store, &sid).unwrap();
    assert!(termout::claim_hedges(&a, false).is_empty());
    stamp_staleness(Some(&mut a), Some(&log));

    // an Audit carries no status, only the staleness hedge
    assert_eq!(termout::claim_hedges(&a, false), [termout::STALE_SHORT]);
    assert_eq!(termout::claim_hedges(&a, true), [termout::STALE_LONG]);
}

/// An Audit is staled by its target Session continuing, not by siblings — and
/// not at all while the log has not advanced past the tolerance.
#[test]
fn an_audit_is_not_stale_until_its_log_passes_the_tolerance() {
    let home = Home::new();
    let generated = py_now() - TimeDelta::hours(1);
    let mut a = audit("sid", generated);
    stamp_staleness(Some(&mut a), Some(&home.log_written_at(generated + artifacts::TOLERANCE)));
    assert!(!a.stale);
    stamp_staleness(Some(&mut a), Some(&home.log_written_at(generated + TimeDelta::minutes(6))));
    assert!(a.stale);
}

#[test]
fn test_an_unreadable_artifact_degrades_to_absent() {
    let home = Home::new();
    assert!(audit::load_one_in(&home.store(), "never-generated").is_none());
}

// ── overhead pricing ───────────────────────────────────────────────────────

/// Python: loading the hand-written file below gave `overhead_cost` 27.0 and
/// `overhead_items` `[('a', 2.0), ('?', 25.0), ('c', 0.0), ('d', 0.0)]` —
/// sonnet 1M input, opus 1M output, a pass with no model, a non-dict usage.
#[test]
fn overhead_pricing_matches_python_on_a_hand_edited_audit() {
    let home = Home::new();
    let store = home.store();
    fs::create_dir_all(store.dir()).unwrap();
    fs::write(
        store.path_for("odd"),
        "---\nsession_id: odd\noverhead: [{\"label\": \"a\", \"model\": \"claude-sonnet-5\", \
         \"usage\": {\"input_tokens\": 1000000}}, {\"model\": \"claude-opus-5\", \"usage\": \
         {\"output_tokens\": 1000000}}, {\"label\": \"c\", \"usage\": {\"input_tokens\": 7}}, \
         {\"label\": \"d\", \"model\": \"claude-sonnet-5\", \"usage\": \"x\"}]\n---\nx\n",
    )
    .unwrap();

    let a = audit::load_one_in(&store, "odd").unwrap();

    assert_eq!(a.overhead_cost(), 27.0);
    assert_eq!(
        a.overhead_items(),
        [("a".to_string(), 2.0), ("?".to_string(), 25.0), ("c".to_string(), 0.0), ("d".to_string(), 0.0)]
    );
}

#[test]
fn saving_a_kept_pass_without_a_label_is_pythons_key_error() {
    let home = Home::new();
    let mut a = audit("sid", py_now());
    a.overhead = vec![obj(json!({"model": "m", "usage": {"input_tokens": 1}}))];
    let err = audit::save_in(&home.store(), &a).unwrap_err();
    assert_eq!(err.to_string(), "KeyError: 'label'");
    // falsy usage is dropped before the key check, as Python filters first
    a.overhead = vec![obj(json!({"usage": {}})), obj(json!({"usage": 0})), obj(json!({}))];
    audit::save_in(&home.store(), &a).unwrap();
}

// ── byte parity with the Python build (ADR 0008 § the parity bar) ──────────

/// `audit.save(Audit(...))` as Python 3.14 wrote it. The empty-usage `{}` pass
/// is dropped; the unpriced model is kept (it has usage).
const PYTHON_AUDIT: &str = "---\nsession_id: sid\ntarget_title: Teach the inbox to read\n\
generated: 2026-07-22T21:40:00.123456+00:00\nsiblings_considered: 12\n\
overhead: [{\"label\":\"loop-expert\",\"model\":\"claude-sonnet-5\",\"usage\":{\"input_tokens\":900,\"output_tokens\":200}},\
{\"label\":\"concluder\",\"model\":\"claude-opus-5\",\"usage\":{\"input_tokens\":400,\"output_tokens\":600}},\
{\"label\":\"unpriced\",\"model\":\"gpt-9\",\"usage\":{\"input_tokens\":5}}]\n\
---\n\n## Verdict\nMostly scriptable. é\n";

/// An Audit with nothing but its id: `overhead: []` is written (a list is not
/// `None`), the optional keys are not.
const PYTHON_BARE_AUDIT: &str = "---\nsession_id: bare\nsiblings_considered: 0\noverhead: []\n---\n\n\n";

fn parity_audit() -> Audit {
    Audit {
        session_id: "sid".into(),
        body: "\n## Verdict\nMostly scriptable. é\n".into(),
        generated: Some((Utc.with_ymd_and_hms(2026, 7, 22, 21, 40, 0).unwrap() + TimeDelta::microseconds(123_456)).into()),
        target_title: Some("Teach the inbox to read".into()),
        siblings_considered: 12,
        overhead: vec![
            obj(json!({"label": "loop-expert", "model": "claude-sonnet-5", "usage": {"input_tokens": 900, "output_tokens": 200}})),
            obj(json!({"label": "concluder", "model": "claude-opus-5", "usage": {"input_tokens": 400, "output_tokens": 600}})),
            obj(json!({"label": "no-usage", "model": "claude-sonnet-5", "usage": null})),
            obj(json!({"label": "empty-usage", "model": "claude-sonnet-5", "usage": {}})),
            obj(json!({"label": "unpriced", "model": "gpt-9", "usage": {"input_tokens": 5}})),
        ],
        stale: false,
    }
}

#[test]
fn rust_writes_the_bytes_python_writes() {
    let home = Home::new();
    let store = home.store();

    let path = audit::save_in(&store, &parity_audit()).unwrap();
    assert_eq!(path, store.dir().join("sid.audit.md"));
    assert_eq!(fs::read_to_string(&path).unwrap(), PYTHON_AUDIT);

    let path = audit::save_in(&store, &Audit::new("bare")).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), PYTHON_BARE_AUDIT);
}

#[test]
fn rust_reads_what_python_wrote_and_prices_it_as_python_does() {
    let home = Home::new();
    let store = home.store();
    fs::create_dir_all(store.dir()).unwrap();
    fs::write(store.path_for("sid"), PYTHON_AUDIT).unwrap();
    fs::write(store.path_for("bare"), PYTHON_BARE_AUDIT).unwrap();

    let got = audit::load_one_in(&store, "sid").unwrap();

    let mut want = parity_audit();
    want.body = "## Verdict\nMostly scriptable. é".into();
    want.overhead.retain(|o| o["label"] != "no-usage" && o["label"] != "empty-usage");
    assert_eq!(got, want);
    assert!(matches!(got.generated, Some(Timestamp::Aware(_))));
    // Python: overhead_cost == 0.020800000000000003 (summed left to right)
    // and overhead_items == [('loop-expert', 0.0038), ('concluder', 0.017),
    // ('unpriced', 0.0)]
    assert_eq!(got.overhead_cost(), 0.020800000000000003);
    assert_eq!(
        got.overhead_items(),
        [("loop-expert".to_string(), 0.0038), ("concluder".to_string(), 0.017), ("unpriced".to_string(), 0.0)]
    );

    assert_eq!(audit::load_one_in(&store, "bare").unwrap(), Audit::new("bare"));
}
