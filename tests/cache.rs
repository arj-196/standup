//! The Derived Cache's accelerator protocol, and the disposability contract
//! (port of `tests/test_cache_protocol.py`, ADR 0001 § the Derived Cache).
//!
//! * **a declaration is the whole cost of a new derivation** (ADR 0001 § the
//!   accelerator protocol): kind, codec, version and liveness are declared;
//!   the table, the stat key, the invalidation, the buffered write and the
//!   prune all follow from it.
//! * **the cache is disposable**: no writable root, a corrupt DB, a version
//!   its rows were not written for, and a log that no longer exists — none may
//!   change a value served or reach the user as an error.
//!
//! The Python file drives several of these through `cli.main` views. Each
//! case pins the contract at the cache's own surface — the value served cold,
//! warm and deleted is the value computed — and the view-level halves run
//! through `cli::run` at the end of this file. Every path is a temp dir:
//! nothing here reaches `~/.standup`.

#[path = "support/home.rs"]
mod fake_home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde_json::{json, Value};
use standup::cache::{self, Codec, Derivation, Stamp};
use standup::logs::Roots;

fn never<T>() -> T {
    panic!("this value should have been served from the cache")
}

/// The keys a table holds, read straight from the DB — pruning is otherwise
/// unobservable, and the contract is about rows.
fn rows(db: &Path, kind: &str, key_column: &str) -> Vec<String> {
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn.prepare(&format!("SELECT {key_column} FROM {kind}")).unwrap();
    let mut keys: Vec<String> = stmt.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    keys.sort();
    keys
}

fn session_rows(db: &Path, kind: &str) -> Vec<String> {
    rows(db, kind, "session_id")
}

struct Home {
    _dir: tempfile::TempDir,
    projects: PathBuf,
    db: PathBuf,
}

fn home() -> Home {
    let dir = tempfile::tempdir().unwrap();
    let projects = dir.path().join(".claude").join("projects");
    fs::create_dir_all(&projects).unwrap();
    let db = dir.path().join(".standup").join("cache").join(cache::CACHE_FILE);
    Home { _dir: dir, projects, db }
}

/// A minimal Claude Code Session log under `<projects>/-tmp-tt/<id>.jsonl`.
fn save_log(projects: &Path, session_id: &str) -> PathBuf {
    let dir = projects.join("-tmp-tt");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{session_id}.jsonl"));
    fs::write(
        &path,
        concat!(
            r#"{"type":"user","cwd":"/tmp/tt","sessionId":"x","timestamp":"2026-07-22T10:00:00Z","#,
            r#""message":{"role":"user","content":"hello"}}"#,
            "\n"
        ),
    )
    .unwrap();
    path
}

/// A subagent transcript under its parent's directory.
fn save_subagent(projects: &Path, parent: &str, agent: &str) -> PathBuf {
    let dir = projects.join("-tmp-tt").join(parent).join("subagents");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("agent-{agent}.jsonl"));
    fs::write(&path, "{\"type\":\"user\",\"isSidechain\":true}\n").unwrap();
    path
}

fn stem(p: &Path) -> String {
    p.file_stem().unwrap().to_string_lossy().into_owned()
}

/// `claude_logs.session_log_ids`, by hand: every `*/*.jsonl` stem under the
/// Claude root (the dialect port supplies the real one).
fn top_level_ids(roots: &Roots) -> BTreeSet<String> {
    let Some(root) = &roots.claude else {
        return BTreeSet::new();
    };
    let mut ids = BTreeSet::new();
    for proj in fs::read_dir(root).into_iter().flatten().flatten() {
        for f in fs::read_dir(proj.path()).into_iter().flatten().flatten() {
            let p = f.path();
            if p.is_file() && p.extension().is_some_and(|e| e == "jsonl") {
                ids.insert(stem(&p));
            }
        }
    }
    ids
}

/// `claude_logs.readable_log_ids`, by hand: the Session ids plus each
/// subagent transcript qualified by its parent (`<parent>/agent-<id>`).
fn readable_ids(roots: &Roots) -> BTreeSet<String> {
    let mut ids = top_level_ids(roots);
    let Some(root) = &roots.claude else {
        return ids;
    };
    for proj in fs::read_dir(root).into_iter().flatten().flatten() {
        for parent in fs::read_dir(proj.path()).into_iter().flatten().flatten() {
            let subagents = parent.path().join("subagents");
            for f in fs::read_dir(&subagents).into_iter().flatten().flatten() {
                ids.insert(format!("{}/{}", parent.file_name().to_string_lossy(), stem(&f.path())));
            }
        }
    }
    ids
}

fn with(derived: &[Derivation], extra: Derivation) -> Vec<Derivation> {
    let mut all = derived.to_vec();
    all.push(extra);
    all
}

// --- the protocol -----------------------------------------------------------

/// Kind, codec, version, liveness — declared; everything else derived. No
/// method pair on the cache, no branch in `flush`, no table in `prune`.
#[test]
fn a_declaration_is_the_whole_cost_of_a_new_derivation() {
    let h = home();
    let log = save_log(&h.projects, "w1");
    fn widget_version() -> i64 {
        1
    }
    let widgets = Derivation {
        codec: cache::ZLIB_JSON,
        version_column: Some("widget_version"),
        version: Some(widget_version),
        live_keys: Some(top_level_ids),
        ..Derivation::new("widgets")
    };
    let derived = with(cache::DERIVED, widgets);
    let stamp = Stamp::of(&log).unwrap();
    let key = stem(&log);

    let mut cold = cache::open_cache_with(&h.db, &derived); // the table follows from the declaration
    assert_eq!(cold.derive_value(&widgets, &key, Some(&stamp), || json!({"n": 1})), json!({"n": 1}));
    cold.flush();

    let mut warm = cache::open_cache_with(&h.db, &derived);
    assert_eq!(warm.derive_value(&widgets, &key, Some(&stamp), never), json!({"n": 1}));
    warm.prune(&Roots::from(h.projects.as_path())); // its own enumerator, its own rows
    warm.flush();
    assert_eq!(session_rows(&h.db, "widgets"), vec![key.clone()]);

    fs::remove_file(&log).unwrap();
    let mut dead = cache::open_cache_with(&h.db, &derived);
    dead.prune(&Roots::from(h.projects.as_path()));
    dead.flush();
    assert_eq!(session_rows(&h.db, "widgets"), Vec::<String>::new());
}

/// Declining is a right the accelerator has, and taking it changes no output:
/// the value comes back, the row simply is not there next time. (Python
/// monkeypatches `MAX_BLOB_BYTES` to 1; here the declaration carries the cap.)
#[test]
fn a_derivation_declines_a_row_it_cannot_encode() {
    let h = home();
    let log = save_log(&h.projects, "d1");
    let capped = Derivation { codec: Codec::ZlibJson { max_bytes: 1 }, ..cache::LOGS };
    let derived = [cache::SESSIONS, cache::COMMIT_FILES, cache::LOOPS, capped];
    let stamp = Stamp::of(&log).unwrap();
    let key = stem(&log);

    let mut cold = cache::open_cache_with(&h.db, &derived);
    assert_eq!(cold.derive_value(&capped, &key, Some(&stamp), || json!({"n": 1})), json!({"n": 1}));
    cold.flush();

    assert_eq!(session_rows(&h.db, "logs"), Vec::<String>::new());
    let mut again = cache::open_cache_with(&h.db, &derived);
    assert_eq!(again.derive_value(&capped, &key, Some(&stamp), || json!({"n": 2})), json!({"n": 2}));
}

// --- the disposability contract ---------------------------------------------

/// No cache at all is a supported state: values come back the same, and
/// nothing is said about it. (The CLI half — identical stdout, empty stderr —
/// is `a_root_that_cannot_be_written_answers_the_same_through_the_cli`.)
#[test]
fn a_root_that_cannot_be_written_falls_back_to_a_null_cache() {
    let h = home();
    let log = save_log(&h.projects, "n1");
    let stamp = Stamp::of(&log).unwrap();
    let blocked = h.projects.parent().unwrap().join("not-a-directory");
    fs::write(&blocked, "").unwrap();

    let mut null = cache::open_cache_at(&blocked.join("cache").join(cache::CACHE_FILE));
    assert!(null.is_null());

    let mut real = cache::open_cache_at(&h.db);
    assert!(!real.is_null());
    for c in [&mut null, &mut real] {
        let got = c.derive_value(&cache::SESSIONS, "n1", Some(&stamp), || json!({"agent": "claude"}));
        assert_eq!(got, json!({"agent": "claude"}));
        c.prune(&Roots::from(h.projects.as_path()));
        c.flush();
    }
}

/// A file that is not a database at all — the shape a half-written or
/// externally clobbered cache takes — is deleted and rebuilt, silently.
#[test]
fn a_corrupt_db_is_rebuilt_without_a_word() {
    let h = home();
    let log = save_log(&h.projects, "c1");
    let stamp = Stamp::of(&log).unwrap();
    let mut first = cache::open_cache_at(&h.db);
    let good = first.derive_value(&cache::SESSIONS, "c1", Some(&stamp), || json!({"agent": "claude"}));
    first.flush();

    fs::write(&h.db, b"this is not a database".repeat(100)).unwrap();

    let mut rebuilt = cache::open_cache_at(&h.db);
    assert!(!rebuilt.is_null());
    let again = rebuilt.derive_value(&cache::SESSIONS, "c1", Some(&stamp), || json!({"agent": "claude"}));
    assert_eq!(again, good);
    rebuilt.flush();
    assert!(!session_rows(&h.db, "sessions").is_empty(), "the rebuilt DB was not written to");
}

/// The one mismatch the generated DDL cannot repair in place: a DB stamped by
/// a Standup whose columns this one may not know. Rebuilt, not half-read.
#[test]
fn a_db_from_a_newer_schema_is_started_over() {
    let h = home();
    let log = save_log(&h.projects, "s1");
    let stamp = Stamp::of(&log).unwrap();
    let mut first = cache::open_cache_at(&h.db);
    let good = first.derive_value(&cache::SESSIONS, "s1", Some(&stamp), || json!({"agent": "claude"}));
    first.flush();

    let conn = Connection::open(&h.db).unwrap();
    conn.execute_batch(&format!("PRAGMA user_version = {}", cache::SCHEMA_VERSION + 1)).unwrap();
    drop(conn);

    let mut rebuilt = cache::open_cache_at(&h.db);
    assert!(!rebuilt.is_null());
    // the old row went with the old file: this is a recompute, not a read
    let mut computed = false;
    let again = rebuilt.derive_value(&cache::SESSIONS, "s1", Some(&stamp), || {
        computed = true;
        json!({"agent": "claude"})
    });
    assert!(computed, "a newer-schema DB must not be half-read");
    assert_eq!(again, good);
    rebuilt.flush();
    assert!(!session_rows(&h.db, "sessions").is_empty(), "the rebuilt DB was not written to");
    let conn = Connection::open(&h.db).unwrap();
    let stamped: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(stamped, cache::SCHEMA_VERSION);
}

/// Each derivation's version is its owner's, read at query time: bumping the
/// reader's re-reads the logs and leaves the sweep's rows alone. (Python
/// monkeypatches `logs.READER_VERSION`; here the bumped declaration is passed.)
#[test]
fn a_version_bump_invalidates_that_derivations_rows_only() {
    let h = home();
    let log = save_log(&h.projects, "v1");
    let stamp = Stamp::of(&log).unwrap();
    let mut first = cache::open_cache_at(&h.db);
    let swept = first.derive_value(&cache::SESSIONS, "v1", Some(&stamp), || json!({"agent": "claude"}));
    let read = first.derive_value(&cache::LOGS, "v1", Some(&stamp), || json!({"turns": [1, 2]}));
    first.flush();
    let swept_rows = session_rows(&h.db, "sessions");

    fn bumped() -> i64 {
        standup::logs::READER_VERSION + 1
    }
    let logs_next = Derivation { version: Some(bumped), ..cache::LOGS };
    let derived = [cache::SESSIONS, cache::COMMIT_FILES, cache::LOOPS, logs_next];
    let mut next = cache::open_cache_with(&h.db, &derived);
    let mut reads = 0;
    let reread = next.derive_value(&logs_next, "v1", Some(&stamp), || {
        reads += 1;
        json!({"turns": [1, 2]})
    });
    assert_eq!(reread, read);
    assert_eq!(reads, 1, "a bumped reader version must not be served the old rows");
    assert_eq!(next.derive_value(&cache::SESSIONS, "v1", Some(&stamp), never), swept);
    next.flush();
    assert_eq!(session_rows(&h.db, "sessions"), swept_rows);
}

/// Liveness is the declaration's, not the sweep's: every derivation keyed on a
/// log enumerates its own keys, so a Session log that is deleted takes its
/// rows with it — and the subagent transcript's row, which no sweep of
/// Sessions can see, stays (ADR 0002 § subagent usage).
///
/// Pinned here over declarations shaped like `SESSIONS`/`LOOPS`/`LOGS` with
/// hand-written enumerators; the same case over the real declarations is
/// `the_real_declarations_prune_through_the_dialects` below.
#[test]
fn the_rows_of_a_session_that_is_gone_are_pruned() {
    let h = home();
    let sid = "1a2b3c4d-0000-4000-8000-000000000001";
    let log = save_log(&h.projects, sid);
    let sub = save_subagent(&h.projects, sid, "a1");
    let sessions = Derivation { live_keys: Some(top_level_ids), ..cache::SESSIONS };
    let loops = Derivation { live_keys: Some(top_level_ids), ..cache::LOOPS };
    let readings = Derivation { live_keys: Some(readable_ids), ..cache::LOGS };
    let derived = [sessions, cache::COMMIT_FILES, loops, readings];
    let sub_key = format!("{sid}/agent-a1");

    let mut c = cache::open_cache_with(&h.db, &derived);
    let (ls, ss) = (Stamp::of(&log).unwrap(), Stamp::of(&sub).unwrap());
    c.derive_value(&sessions, sid, Some(&ls), || json!({"agent": "claude"}));
    c.derive_value(&loops, sid, Some(&ls), || json!({"loops": []}));
    c.derive_value(&readings, sid, Some(&ls), || json!({"turns": []}));
    c.derive_value(&readings, &sub_key, Some(&ss), || json!({"turns": []}));
    c.prune(&Roots::from(h.projects.as_path()));
    c.flush();
    assert_eq!(session_rows(&h.db, "sessions"), vec![sid.to_string()]);
    assert_eq!(session_rows(&h.db, "loops"), vec![sid.to_string()]);
    assert_eq!(session_rows(&h.db, "logs"), vec![sid.to_string(), sub_key.clone()]);

    fs::remove_file(&log).unwrap();
    let mut c = cache::open_cache_with(&h.db, &derived);
    c.prune(&Roots::from(h.projects.as_path()));
    c.flush();

    assert_eq!(session_rows(&h.db, "sessions"), Vec::<String>::new());
    assert_eq!(session_rows(&h.db, "loops"), Vec::<String>::new());
    assert_eq!(session_rows(&h.db, "logs"), vec![sub_key]);
}

/// The same case over [`cache::DERIVED`] as declared: `SESSIONS`/`LOOPS`
/// enumerate through `logs::session_log_ids`, `LOGS` through
/// `logs::readable_log_ids`, both of which dispatch to the dialects.
#[test]
fn the_real_declarations_prune_through_the_dialects() {
    let h = home();
    let sid = "1a2b3c4d-0000-4000-8000-000000000001";
    let log = save_log(&h.projects, sid);
    let sub = save_subagent(&h.projects, sid, "a1");
    let sub_key = format!("{sid}/agent-a1");
    assert_eq!(standup::logs::cache_id(&sub), sub_key);

    let mut c = cache::open_cache_at(&h.db);
    let (ls, ss) = (Stamp::of(&log).unwrap(), Stamp::of(&sub).unwrap());
    c.derive_value(&cache::SESSIONS, sid, Some(&ls), || json!({"agent": "claude"}));
    c.derive_value(&cache::LOOPS, sid, Some(&ls), || json!({"loops": []}));
    c.derive_value(&cache::LOGS, sid, Some(&ls), || json!({"turns": []}));
    c.derive_value(&cache::LOGS, &sub_key, Some(&ss), || json!({"turns": []}));
    c.prune(&Roots::from(h.projects.as_path()));
    c.flush();
    assert_eq!(session_rows(&h.db, "logs"), vec![sid.to_string(), sub_key.clone()]);

    fs::remove_file(&log).unwrap();
    let mut c = cache::open_cache_at(&h.db);
    c.prune(&Roots::from(h.projects.as_path()));
    c.flush();
    assert_eq!(session_rows(&h.db, "sessions"), Vec::<String>::new());
    assert_eq!(session_rows(&h.db, "loops"), Vec::<String>::new());
    assert_eq!(session_rows(&h.db, "logs"), vec![sub_key]);
}

// --- byte-identity, over every declaration ----------------------------------

/// A value per declaration, shaped like what its owner stores.
fn sample(spec: &Derivation) -> Value {
    match spec.kind {
        "sessions" => json!({"cwd": "/tmp/tt", "agent": "claude", "branches": ["main"]}),
        "commit_files" => json!(["alpha.py", "beta.py"]),
        "loops" => json!({"loops": [], "session_cost": 0.1185}),
        _ => json!({"session": {"agent": "claude"}, "edits": [["Edit", "/a", "x\u{e9}", "", null, "t", false]],
                    "prompts": [["héllo ✓", "2026-07-22T10:00:00+00:00"]], "turns": []}),
    }
}

/// Every declaration serves byte-for-byte the value it computed, warm, cold
/// and with the cache deleted. (Python runs this over seven CLI views; that
/// parametrisation is `every_view_is_byte_identical_warm_cold_and_deleted`.)
#[test]
fn every_declaration_is_byte_identical_warm_cold_and_deleted() {
    let h = home();
    let log = save_log(&h.projects, "b1");
    let stamp = Stamp::of(&log).unwrap();
    let cache_dir = h.db.parent().unwrap().to_path_buf();
    for spec in cache::DERIVED {
        let st = if spec.stat_keyed { Some(&stamp) } else { None };
        let key = if spec.stat_keyed { "b1" } else { "0123456789abcdef" };

        let mut c = cache::open_cache_at(&h.db);
        let cold = c.derive_value(spec, key, st, || sample(spec));
        c.flush();
        assert!(cache_dir.is_dir(), "the first run should have written a cache");
        let mut c = cache::open_cache_at(&h.db);
        let warm = c.derive_value(spec, key, st, never);
        c.flush();
        fs::remove_dir_all(&cache_dir).unwrap();
        let mut c = cache::open_cache_at(&h.db);
        let deleted = c.derive_value(spec, key, st, || sample(spec));
        c.flush();

        let text = |v: &Value| serde_json::to_string(v).unwrap();
        assert_eq!(text(&cold), text(&warm), "{}", spec.kind);
        assert_eq!(text(&cold), text(&deleted), "{}", spec.kind);
    }
}

/// The guard on the case above: a declaration nothing writes a row for is a
/// declaration nothing proves the accelerator's contract for.
#[test]
fn the_cases_above_cover_every_declaration() {
    let h = home();
    let log = save_log(&h.projects, "g1");
    let stamp = Stamp::of(&log).unwrap();
    let mut c = cache::open_cache_at(&h.db);
    for spec in cache::DERIVED {
        let st = if spec.stat_keyed { Some(&stamp) } else { None };
        c.derive_value(spec, "g1", st, || sample(spec));
    }
    c.flush();
    let empty: Vec<&str> =
        cache::DERIVED.iter().filter(|s| rows(&h.db, s.kind, s.key_column).is_empty()).map(|s| s.kind).collect();
    assert_eq!(empty, Vec::<&str>::new());
}

// --- edge cases of the protocol, each checked against cache.py --------------

/// A stat-keyed derivation with no stamp is computed and never stored; a
/// changed stamp misses; the write buffer serves a second ask in one command.
#[test]
fn the_stat_key_and_the_buffer() {
    let h = home();
    let log = save_log(&h.projects, "k1");
    let stamp = Stamp::of(&log).unwrap();
    let mut c = cache::open_cache_at(&h.db);

    let mut computed = 0;
    for _ in 0..2 {
        c.derive_value(&cache::SESSIONS, "k1", None, || {
            computed += 1;
            json!({"agent": "claude"})
        });
    }
    assert_eq!(computed, 2, "no stamp: uncacheable, computed every time");

    assert_eq!(c.derive_value(&cache::SESSIONS, "k1", Some(&stamp), || json!({"a": 1})), json!({"a": 1}));
    assert_eq!(c.derive_value(&cache::SESSIONS, "k1", Some(&stamp), never), json!({"a": 1}), "buffered");
    let moved = Stamp { size: stamp.size + 1, ..stamp.clone() };
    assert_eq!(c.derive_value(&cache::SESSIONS, "k1", Some(&moved), || json!({"a": 2})), json!({"a": 2}));
    c.flush();

    let mut warm = cache::open_cache_at(&h.db);
    assert_eq!(warm.derive_value(&cache::SESSIONS, "k1", Some(&moved), never), json!({"a": 2}));
    assert_eq!(warm.derive_value(&cache::SESSIONS, "k1", Some(&stamp), || json!({"a": 3})), json!({"a": 3}));
}

/// `dump` returning None declines the row (join's empty commit-file list);
/// `load` returning None costs a recompute; a JSON null is never stored.
#[test]
fn load_and_dump_may_bow_out() {
    let h = home();
    let mut c = cache::open_cache_at(&h.db);
    let files: Vec<String> = c.derive(
        &cache::COMMIT_FILES,
        "deadbeef",
        None,
        Vec::new,
        |v| serde_json::from_value(v).ok(),
        |f: &Vec<String>| (!f.is_empty()).then(|| json!(f)),
    );
    assert!(files.is_empty());
    assert_eq!(c.derive_value(&cache::COMMIT_FILES, "nullsha", None, || Value::Null), Value::Null);
    let kept = c.derive_value(&cache::COMMIT_FILES, "cafe", None, || json!(["a.py"]));
    assert_eq!(kept, json!(["a.py"]));
    c.flush();
    assert_eq!(rows(&h.db, "commit_files", "sha"), vec!["cafe".to_string()]);

    let mut warm = cache::open_cache_at(&h.db);
    let reloaded: Vec<String> =
        warm.derive(&cache::COMMIT_FILES, "cafe", None, || vec!["recomputed".into()], |_| None, |f| Some(json!(f)));
    assert_eq!(reloaded, vec!["recomputed".to_string()]);
}

/// With no roots present, nothing is pruned ("everything is dead" would be a
/// lie the empty enumeration tells).
#[test]
fn absent_roots_prune_nothing() {
    let h = home();
    let log = save_log(&h.projects, "p1");
    let stamp = Stamp::of(&log).unwrap();
    let mut c = cache::open_cache_at(&h.db);
    c.derive_value(&cache::SESSIONS, "p1", Some(&stamp), || json!({"agent": "claude"}));
    c.prune(&Roots::from(h.projects.join("missing").as_path()));
    c.flush();
    assert_eq!(session_rows(&h.db, "sessions"), vec!["p1".to_string()]);
}

/// Python's `Stamp.of`: `st_mtime_ns` exact, and `mtime` the float
/// `sec + nsec*1e-9` rounded half-even to microseconds (values from
/// CPython 3.14).
#[test]
fn a_stamp_reads_the_mtime_as_python_does() {
    let h = home();
    let f = h.projects.join("f");
    fs::write(&f, "x").unwrap();
    let cases = [
        (1_700_000_000_123_456_789_u64, "2023-11-14T22:13:20.123457+00:00"),
        (1_700_000_000_999_999_600, "2023-11-14T22:13:21+00:00"),
        (1_700_000_000_000_000_500, "2023-11-14T22:13:20+00:00"),
    ];
    for (ns, want) in cases {
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(ns);
        fs::File::options().write(true).open(&f).unwrap().set_modified(when).unwrap();
        let stamp = Stamp::of(&f).unwrap();
        assert_eq!(stamp.size, 1);
        assert_eq!(stamp.mtime_ns, ns as i64);
        assert_eq!(standup::clock::Timestamp::from(stamp.mtime).isoformat(), want);
        assert_eq!(standup::logs::log_mtime(&f), Some(stamp.mtime));
    }
    assert_eq!(Stamp::of(&h.projects.join("gone")), None);
    assert_eq!(standup::logs::log_mtime(&h.projects.join("gone")), None);
}

/// A row that will not decode (a TEXT row under the zlib codec) is a miss.
#[test]
fn an_unreadable_row_costs_a_recompute() {
    let h = home();
    let log = save_log(&h.projects, "u1");
    let stamp = Stamp::of(&log).unwrap();
    let c = cache::open_cache_at(&h.db);
    drop(c);
    let conn = Connection::open(&h.db).unwrap();
    conn.execute(
        "INSERT INTO logs(session_id,size,mtime_ns,reader_version,data) VALUES(?,?,?,?,?)",
        rusqlite::params!["u1", stamp.size, stamp.mtime_ns, standup::logs::READER_VERSION, "not zlib"],
    )
    .unwrap();
    drop(conn);
    let mut c = cache::open_cache_at(&h.db);
    assert_eq!(c.derive_value(&cache::LOGS, "u1", Some(&stamp), || json!({"ok": true})), json!({"ok": true}));
}

// --- the CLI halves (Python drives the contract through `cli.main`) ---------

/// `test_cache_protocol.py`'s `universe` fixture: one Repo Entry that
/// exercises all four derivations — a Session with edits and a captured
/// commit (`sessions`, `logs`), a commit no Session captured so attribution
/// asks git for its files (`commit_files`), tool calls to detect over
/// (`loops`), and a subagent transcript, whose `logs` row is the one keyed on
/// something the Session sweep never enumerates.
fn cli_universe() -> (repos::Scratch, fake_home::FakeHome) {
    let scratch = repos::Scratch::new();
    let home = fake_home::FakeHome::new();
    let repo = scratch.repo("tt", repos::RepoOpts::remote());
    repo.write("alpha.py", "print('one')\n");
    let sha = repo.commit("Add alpha");
    repo.push();
    repo.write("beta.py", "print('two')\n");
    repo.commit("Add beta by hand");
    repo.write("alpha.py", "print('one, changed')\n");
    let parent = sessions::fixture_session_with(
        &repo.p(),
        sessions::FixtureOpts::new().sha(sha).start(sessions::an_hour_ago()),
    );
    parent.save(&home.projects_dir());
    sessions::SessionLog::new(
        sessions::SessionOpts::new().session_id("a1").cwd(repo.p()).sidechain(true).start(sessions::an_hour_ago()),
    )
    .turn("delegated")
    .save_subagent(&home.projects_dir(), &parent);
    (scratch, home)
}

/// `cli.main([*argv, "--projects-dir", projects])` → (stdout, stderr).
fn cli_run(env: &standup::cli::Env, projects: &Path, argv: &[&str]) -> (String, String) {
    let mut full: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
    full.extend(["--projects-dir".to_string(), projects.to_string_lossy().into_owned()]);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = standup::cli::run(&full, env, &mut out, &mut err);
    let (out, err) = (String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap());
    assert_eq!(code, 0, "{argv:?}: {err}");
    (out, err)
}

const VIEWS: &[&[&str]] = &[
    &[],                                // the Triage Inbox overview
    &["-a"],                            // the retrospective
    &["tt"],                            // the drill-down
    &["tt", "diff", "-P"],              // the Attributed Diff
    &["cost", "-s", "30d", "-P"],
    &["cost", "tt", "-s", "30d", "-P"],
    &["session", "1a2b3c4d", "-P"],
];

/// No cache at all is a supported state: the CLI answers the same, and never
/// says a word about it.
#[test]
fn a_root_that_cannot_be_written_answers_the_same_through_the_cli() {
    let (_scratch, home) = cli_universe();
    let env = standup::cli::Env::for_home(home.path());
    let (with_cache, _) = cli_run(&env, &home.projects_dir(), &[]);

    let blocked = home.path().join("not-a-directory");
    fs::write(&blocked, "").unwrap();
    let mut blocked_env = env.clone();
    blocked_env.cache_path = blocked.join("cache").join(cache::CACHE_FILE);
    assert!(cache::open_cache_at(&blocked_env.cache_path).is_null());

    let (without, err) = cli_run(&blocked_env, &home.projects_dir(), &[]);
    assert_eq!(without, with_cache);
    assert_eq!(err, "");
}

/// Every view prints the same bytes cold, warm and with the cache deleted.
#[test]
fn every_view_is_byte_identical_warm_cold_and_deleted() {
    for argv in VIEWS {
        let (_scratch, home) = cli_universe();
        let env = standup::cli::Env::for_home(home.path()); // width 100: Python's COLUMNS=100
        let cache_dir = env.cache_path.parent().unwrap().to_path_buf();

        let (cold, _) = cli_run(&env, &home.projects_dir(), argv);
        assert!(cache_dir.is_dir(), "{argv:?}: the first run should have written a cache");
        let (warm, _) = cli_run(&env, &home.projects_dir(), argv);
        fs::remove_dir_all(&cache_dir).unwrap();
        let (deleted, _) = cli_run(&env, &home.projects_dir(), argv);

        assert_eq!(cold, warm, "{argv:?}");
        assert_eq!(cold, deleted, "{argv:?}");
    }
}

/// The guard on the views above: a derivation no view exercises is a
/// derivation nothing proves the accelerator's contract for.
#[test]
fn the_views_above_cover_every_declaration() {
    let (_scratch, home) = cli_universe();
    let env = standup::cli::Env::for_home(home.path());
    for argv in VIEWS {
        cli_run(&env, &home.projects_dir(), argv);
    }
    let empty: Vec<&str> = cache::DERIVED
        .iter()
        .filter(|s| rows(&env.cache_path, s.kind, s.key_column).is_empty())
        .map(|s| s.kind)
        .collect();
    assert_eq!(empty, Vec::<&str>::new());
}

/// The prune's live-key walk starts when the sweep calls `prune()` (so it can
/// run beside the view's git work) and is collected at `flush`
/// (ADR 0001 § the accelerator protocol). That makes the live set a snapshot
/// taken *some time between the two*, so a log that appears or disappears in
/// that window may or may not be in it. Either way it is only ever a cache
/// miss, never a wrong answer — and what was on disk throughout is always
/// kept, and what is gone by the next run is always pruned.
#[test]
fn the_prune_snapshot_never_drops_a_live_log_and_a_gone_one_goes_by_the_next_run() {
    let h = home();
    let (kept, gone, born) = (
        "1a2b3c4d-0000-4000-8000-000000000001",
        "1a2b3c4d-0000-4000-8000-000000000002",
        "1a2b3c4d-0000-4000-8000-000000000003",
    );
    let kept_log = save_log(&h.projects, kept);
    let gone_log = save_log(&h.projects, gone);

    let mut c = cache::open_cache_at(&h.db);
    for (sid, log) in [(kept, &kept_log), (gone, &gone_log)] {
        c.derive_value(&cache::SESSIONS, sid, Some(&Stamp::of(log).unwrap()), || json!({"agent": "claude"}));
    }
    c.prune(&Roots::from(h.projects.as_path()));
    // between the sweep and the flush: one log appears and gets a row,
    // another disappears
    let born_log = save_log(&h.projects, born);
    c.derive_value(&cache::SESSIONS, born, Some(&Stamp::of(&born_log).unwrap()), || json!({"agent": "claude"}));
    fs::remove_file(&gone_log).unwrap();
    c.flush();

    let first = session_rows(&h.db, "sessions");
    assert!(first.contains(&kept.to_string()), "a log on disk throughout is never pruned: {first:?}");

    let mut c = cache::open_cache_at(&h.db);
    c.prune(&Roots::from(h.projects.as_path()));
    c.flush();
    let second = session_rows(&h.db, "sessions");
    assert!(second.contains(&kept.to_string()));
    assert!(!second.contains(&gone.to_string()), "a deleted log is pruned by the next run: {second:?}");
}
