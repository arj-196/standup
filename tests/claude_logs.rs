//! The one Session log reader (ADR 0001 § the one log reader) — port of
//! `tests/test_claude_logs.py`, plus the cases of `tests/test_harness.py` owed
//! to this module (the inbox scanner reads the fixture; titles follow their
//! precedence; the scan half of pointing a Session at a scratch repo).
//!
//! `claude_logs::parse_log` is the typed reading every consumer is meant to
//! share: edit blocks, prompt text, and per-turn usage out of one pass over
//! one file. These tests pin the readings the views used to re-derive
//! privately — the shapes that drifted when three modules each parsed a
//! `tool_use` block their own way.
//!
//! Two Python monkeypatches have no Rust twin, so their cases pin the same
//! contract another way (see each test): `parse_log` replaced by a function
//! that raises, and `cache.MAX_BLOB_BYTES` set to 1.

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeZone, Utc};
use rusqlite::Connection;
use serde_json::{json, Value};
use standup::cache::{self, Codec, Derivation, DerivedCache, NullCache, Stamp};
use standup::claude_logs::{self, EditBlock, Reader};
use standup::logs::{JsonObject, LineReader, Roots, ToolResult};
use standup::rates;

use home::FakeHome;
use sessions::{
    fixture_session, CallOpts, EditOpts, InterruptOpts, SessionLog, SessionOpts, TurnOpts,
};

fn log_with(cwd: &str) -> SessionLog {
    SessionLog::new(SessionOpts::new().cwd(cwd))
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn keys<V>(m: &indexmap::IndexMap<String, V>) -> BTreeSet<String> {
    m.keys().cloned().collect()
}

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * b.abs().max(1e-12)
}

fn never<T>() -> T {
    panic!("this value should have been served from the cache")
}

// ── the typed reading ───────────────────────────────────────────────────────

/// An Edit records what went in and what came out; a Write records only what
/// went in. Both are one EditBlock, in log order.
#[test]
fn edit_blocks_carry_both_sides_of_every_recorded_edit() {
    let h = FakeHome::new();
    let log = log_with("/tmp/tt")
        .edit_with(
            "/tmp/tt/alpha.py",
            EditOpts::new().input("old_string", json!("x = 1")).input("new_string", json!("x = 2")),
        )
        .edit_with("/tmp/tt/beta.py", EditOpts::new().tool("Write").input("content", json!("print('two')\n")))
        .save(&h.projects_dir());

    let parsed = claude_logs::parse_log(&log);

    let got: Vec<_> =
        parsed.edits.iter().map(|e| (e.tool.as_str(), e.path.as_str(), e.new.as_str(), e.old.as_str())).collect();
    assert_eq!(
        got,
        vec![("Edit", "/tmp/tt/alpha.py", "x = 2", "x = 1"), ("Write", "/tmp/tt/beta.py", "print('two')\n", "")]
    );
}

/// The hunks of a MultiEdit were a single action by the agent, and only the
/// shared `tool_id` remembers that once they are separate blocks.
#[test]
fn a_multiedit_fans_out_to_one_block_per_hunk_under_one_tool_id() {
    let h = FakeHome::new();
    let log = log_with("/tmp/tt")
        .edit_with(
            "/tmp/tt/alpha.py",
            EditOpts::new().tool("MultiEdit").input(
                "edits",
                json!([{"old_string": "a", "new_string": "A"}, {"old_string": "b", "new_string": "B"}]),
            ),
        )
        .save(&h.projects_dir());

    let parsed = claude_logs::parse_log(&log);

    let got: Vec<_> = parsed.edits.iter().map(|e| (e.old.as_str(), e.new.as_str())).collect();
    assert_eq!(got, vec![("a", "A"), ("b", "B")]);
    let ids: BTreeSet<&str> = parsed.edits.iter().map(|e| e.tool_id.as_str()).collect();
    assert_eq!(ids.len(), 1);
}

/// Attribution is path-overlap first (CONTEXT.md → Attribution Tier): the call
/// says the Session touched this file, whatever the reader can make of its
/// hunks. Losing the path here would quietly drop a Session Rollup.
#[test]
fn a_multiedit_with_no_readable_hunks_still_records_the_path() {
    let h = FakeHome::new();
    let log = log_with("/tmp/tt")
        .edit_with("/tmp/tt/alpha.py", EditOpts::new().tool("MultiEdit"))
        .save(&h.projects_dir());

    let parsed = claude_logs::parse_log(&log);

    let got: Vec<_> = parsed.edits.iter().map(|e| (e.path.as_str(), e.new.as_str(), e.old.as_str())).collect();
    assert_eq!(got, vec![("/tmp/tt/alpha.py", "", "")]);
    assert_eq!(keys(&parsed.session.edited_files), set(&["/tmp/tt/alpha.py"]));
    // said in the block, not left to be recognised by its emptiness
    assert!(parsed.edits[0].path_only);
}

/// A NotebookEdit names its target `notebook_path` and its text `new_source`.
/// A relative path attributes nothing, so it is dropped rather than joined to
/// a guess at a repo.
#[test]
fn the_path_alias_and_the_new_text_fallback_read_as_one_shape() {
    let h = FakeHome::new();
    let log = log_with("/tmp/tt")
        .edit_with("/tmp/tt/nb.ipynb", EditOpts::new().tool("NotebookEdit").input("new_source", json!("cell = 1")))
        .edit("beta.py")
        .save(&h.projects_dir());

    let parsed = claude_logs::parse_log(&log);

    let got: Vec<_> = parsed.edits.iter().map(|e| (e.tool.as_str(), e.path.as_str(), e.new.as_str())).collect();
    assert_eq!(got, vec![("NotebookEdit", "/tmp/tt/nb.ipynb", "cell = 1")]);
}

/// System reminders are injected, not typed, and a turn that only carries a
/// tool result is not a prompt at all.
#[test]
fn a_prompt_is_what_you_typed_stripped_of_injected_noise() {
    let h = FakeHome::new();
    let log = log_with("/tmp/tt")
        .prompt("fix the parser<system-reminder>be careful</system-reminder>")
        .turn("on it")
        .commit("abc1234", "Fix the parser") // a tool result rides a user line
        .save(&h.projects_dir());

    let parsed = claude_logs::parse_log(&log);

    let texts: Vec<_> = parsed.prompts.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(texts, vec!["fix the parser"]);
    assert!(parsed.prompts[0].when.is_some());
}

/// Prose makes a prompt whatever else rides the line (ADR 0001 § the one log
/// reader). A result with no prose is still not a prompt.
#[test]
fn prose_beside_a_tool_result_is_a_prompt() {
    let h = FakeHome::new();
    let log = log_with("/tmp/tt")
        .prompt("run the suite")
        .call_with("Bash", CallOpts::new().input("command", json!("pytest")))
        .tool_result("all green")
        .tool_result_with("2 failed", "stop — try the other suite")
        .save(&h.projects_dir());

    let parsed = claude_logs::parse_log(&log);

    let texts: Vec<_> = parsed.prompts.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(texts, vec!["run the suite", "stop — try the other suite"]);
}

/// `[Request interrupted by user]` is the one piece of injected text that
/// reads as ordinary prose (ADR 0001 § the one log reader).
#[test]
fn an_interrupt_is_not_a_prompt() {
    let h = FakeHome::new();
    let log = log_with("/tmp/tt")
        .prompt("fix the parser")
        .call_with("Bash", CallOpts::new().input("command", json!("sleep 600")))
        .interrupt()
        .prompt("never mind, run the suite")
        .interrupt_with(InterruptOpts::new().tagged(true))
        .interrupt_with(InterruptOpts::new().text("[Request interrupted by user for tool use]"))
        .save(&h.projects_dir());

    let parsed = claude_logs::parse_log(&log);

    let texts: Vec<_> = parsed.prompts.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(texts, vec!["fix the parser", "never mind, run the suite"]);
}

/// Every `tool_use` block, silent and file-touching ones included, carrying
/// the id that joins it to its result and the uuid of the turn it lives in.
#[test]
fn every_tool_call_on_a_line_is_read_once_in_order() {
    let h = FakeHome::new();
    let log = log_with("/tmp/tt")
        .call_with("Read", CallOpts::new().input("file_path", json!("/tmp/tt/alpha.py")))
        .edit_with(
            "/tmp/tt/alpha.py",
            EditOpts::new().input("old_string", json!("x = 1")).input("new_string", json!("x = 2")),
        )
        .save(&h.projects_dir());
    let text = fs::read_to_string(&log).unwrap();
    let assistant: Vec<JsonObject> = text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap().as_object().unwrap().clone())
        .filter(|o| o.get("type") == Some(&json!("assistant")))
        .collect();

    let calls: Vec<_> = assistant.iter().flat_map(|o| claude_logs::tool_calls_in(o, None)).collect();

    assert_eq!(calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["Read", "Edit"]);
    assert_eq!(Value::Object(calls[0].input.clone()), json!({"file_path": "/tmp/tt/alpha.py"}));
    assert!(calls.iter().all(|c| !c.tool_id.is_empty() && !c.turn_uuid.is_empty()));
    // the file-touching one is the only one that reads as an edit, and it
    // reads as the block `parse_log` collected (which stamps it with the
    // line's time)
    let shape = |e: &EditBlock| (e.tool.clone(), e.path.clone(), e.new.clone(), e.old.clone(), e.tool_id.clone());
    let from_calls: Vec<_> = calls.iter().flat_map(claude_logs::edits_of).map(|e| shape(&e)).collect();
    let from_parse: Vec<_> = claude_logs::parse_log(&log).edits.iter().map(shape).collect();
    assert_eq!(from_calls, from_parse);
}

/// The command arrives wrapped in tags around a body nobody typed, and the
/// body Claude Code splices in behind it rides an `isMeta` line — neither is a
/// prompt.
#[test]
fn a_slash_command_reads_back_as_the_line_you_typed() {
    let h = FakeHome::new();
    let log = log_with("/tmp/tt")
        .prompt("<command-name>/tdd</command-name><command-args>the parser</command-args>")
        .meta("# Test-Driven Development\nthe injected skill body")
        .save(&h.projects_dir());

    let parsed = claude_logs::parse_log(&log);

    let texts: Vec<_> = parsed.prompts.iter().map(|p| p.text.as_str()).collect();
    assert_eq!(texts, vec!["/tdd the parser"]);
}

/// Notional Cost off the parsed log, with no `claude` binary and no network:
/// the Rate Card prices what the reader typed.
#[test]
fn usage_totals_price_the_fixture_through_the_rate_card() {
    let h = FakeHome::new();
    let session = fixture_session("/tmp/tt");
    let log = session.save(&h.projects_dir());

    let parsed = claude_logs::parse_log(&log);
    let totals = parsed.totals();

    let models: Vec<Option<String>> = session.usages.iter().map(|(m, _)| Some(m.clone())).collect();
    assert_eq!(parsed.turns.iter().map(|t| t.model.clone()).collect::<Vec<_>>(), models);
    assert_eq!(totals.turns, session.usages.len() as i64);
    assert_eq!(totals.unpriced_turns, 0);
    let expected: f64 =
        session.usages.iter().map(|(m, u)| rates::turn_cost(Some(m), u.as_object().unwrap()).unwrap()).sum();
    assert!(approx(totals.cost, expected), "{} != {expected}", totals.cost);
    let output: i64 = session.usages.iter().map(|(_, u)| u["output_tokens"].as_i64().unwrap()).sum();
    assert_eq!(totals.tokens.output, output);
    assert_eq!(totals.by_model.len(), 1);
    assert!(approx(totals.by_model[&session.usages[0].0], totals.cost));
}

/// A model the Rate Card has never heard of is a gap in the card, not a free
/// turn.
#[test]
fn an_unpriced_model_is_counted_never_priced_at_zero() {
    let h = FakeHome::new();
    let log = log_with("/tmp/tt")
        .turn_with("future model", TurnOpts::new().model("claude-nova-6"))
        .turn("a priced one")
        .save(&h.projects_dir());

    let totals = claude_logs::parse_log(&log).totals();

    assert_eq!((totals.turns, totals.unpriced_turns), (1, 1));
    assert!(totals.cost > 0.0);
}

/// Fast mode, the batch tier, US inference geo and web search each move a
/// turn's price, and each rides the turn's own `usage`.
#[test]
fn the_per_turn_pricing_modifiers_survive_the_typed_reading() {
    let h = FakeHome::new();
    let usage = json!({
        "input_tokens": 1_200, "output_tokens": 900,
        "cache_read_input_tokens": 40_000,
        "cache_creation_input_tokens": 3_000,
        "cache_creation": {"ephemeral_5m_input_tokens": 1_000,
                           "ephemeral_1h_input_tokens": 2_000},
        "speed": "fast", "service_tier": "batch", "inference_geo": "us",
        "server_tool_use": {"web_search_requests": 3},
    });
    let log = log_with("/tmp/tt")
        .turn_with("expensive", TurnOpts::new().model("claude-opus-5").usage(usage.clone()))
        .save(&h.projects_dir());

    let turns = claude_logs::parse_log(&log).turns;
    let [turn] = turns.as_slice() else { panic!("one turn expected, got {turns:?}") };

    let u = usage.as_object().unwrap();
    assert!(approx(turn.cost().unwrap(), rates::turn_cost(Some("claude-opus-5"), u).unwrap()));
    assert_eq!(turn.tokens(), rates::turn_tokens(u));
}

/// The typed reading is a superset of the Triage Inbox's scan, not a rival
/// dialect: same cwd, same title, same edited files, same captured hashes.
#[test]
fn the_parsed_log_carries_the_session_the_inbox_scan_reads() {
    let h = FakeHome::new();
    let log = fixture_session("/tmp/tt").save(&h.projects_dir());

    let parsed = claude_logs::parse_log(&log).session;
    let scanned = claude_logs::scan_sessions(&h.projects_dir(), &mut NullCache);
    let [scanned] = scanned.as_slice() else { panic!("one session expected") };

    assert_eq!(parsed.cwd.as_deref(), Some("/tmp/tt"));
    assert_eq!(scanned.cwd, parsed.cwd);
    assert_eq!(parsed.title(), "Teach the inbox to read");
    assert_eq!(scanned.title(), parsed.title());
    assert_eq!(parsed.branches, set(&["main"]));
    assert_eq!(scanned.branches, parsed.branches);
    assert_eq!(parsed.edited_files, scanned.edited_files);
    assert_eq!(keys(&parsed.edited_files), set(&["/tmp/tt/alpha.py", "/tmp/tt/beta.py"]));
    assert_eq!(parsed.commit_hashes, scanned.commit_hashes);
    assert_eq!(keys(&parsed.commit_hashes), set(&["abc1234"]));
}

/// The inbox's sweep only ever parses lines its prefilter admits, so a branch
/// that moved between an edit and a title is invisible to it.
#[test]
fn the_full_reading_sees_branches_the_prefiltered_sweep_misses() {
    let h = FakeHome::new();
    let log = SessionLog::new(SessionOpts::new().cwd("/tmp/tt").branch("main"))
        .edit("/tmp/tt/alpha.py")
        .save(&h.projects_dir());
    let moved = SessionLog::new(SessionOpts::new().cwd("/tmp/tt").branch("feature")).turn("on the branch");
    fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(moved.to_jsonl().as_bytes()).unwrap();

    let scanned = claude_logs::scan_sessions(&h.projects_dir(), &mut NullCache);
    let [scanned] = scanned.as_slice() else { panic!("one session expected") };

    assert_eq!(scanned.branches, set(&["main"]));
    assert_eq!(claude_logs::parse_log(&log).session.branches, set(&["main", "feature"]));
}

/// One meaning on the parsed Session (ADR 0001 § the one log reader): when the
/// log last grew.
#[test]
fn last_activity_means_the_logs_mtime_in_every_reading() {
    let h = FakeHome::new();
    let log = fixture_session("/tmp/tt").save(&h.projects_dir());
    let mtime = Stamp::of(&log).unwrap().mtime;

    let parsed = claude_logs::parse_log(&log);
    let scanned = claude_logs::scan_sessions(&h.projects_dir(), &mut NullCache);
    let [scanned] = scanned.as_slice() else { panic!("one session expected") };

    assert_eq!(parsed.session.last_activity, Some(mtime));
    assert_eq!(scanned.last_activity, Some(mtime));
    assert!(parsed.last_turn().is_some_and(|t| t < mtime));
}

/// The Derived Cache is an accelerator over the *whole* reading
/// (ADR 0001 § the Derived Cache): a warm read reproduces every typed list
/// without opening the file again.
///
/// Python monkeypatches `parse_log` to raise. Here the log's bytes are
/// overwritten with same-length blanks and its mtime put back, so the stamp
/// still matches and a reparse would read an empty Session: equality with the
/// cold reading proves the warm one came from the row.
#[test]
fn an_unchanged_log_is_read_once_and_served_from_the_cache() {
    let h = FakeHome::new();
    let log = fixture_session("/tmp/tt").save(&h.projects_dir());
    let mut c = cache::open_cache_at(&h.cache_path());
    let cold = claude_logs::read_log(&log, c.as_mut());
    c.flush();

    let modified = fs::metadata(&log).unwrap().modified().unwrap();
    let len = fs::metadata(&log).unwrap().len() as usize;
    fs::write(&log, " ".repeat(len)).unwrap();
    fs::File::options().write(true).open(&log).unwrap().set_modified(modified).unwrap();
    assert!(claude_logs::parse_log(&log).edits.is_empty(), "a reparse now reads nothing");

    let warm = claude_logs::read_log(&log, cache::open_cache_at(&h.cache_path()).as_mut());

    assert_eq!(warm.edits, cold.edits);
    assert_eq!(warm.prompts, cold.prompts);
    assert_eq!(warm.turns, cold.turns);
    assert!(approx(warm.totals().cost, cold.totals().cost));
    assert_eq!(warm.session.title(), cold.session.title());
    assert_eq!(warm.session.edited_files, cold.session.edited_files);
    assert_eq!(warm.session.commit_hashes, cold.session.commit_hashes);
    assert_eq!(warm.session.last_activity, cold.session.last_activity);
}

/// Keyed on (size, mtime_ns), so an appended turn is never missed.
#[test]
fn a_log_that_grew_is_read_again() {
    let h = FakeHome::new();
    let session = fixture_session("/tmp/tt");
    let log = session.save(&h.projects_dir());
    let mut c = cache::open_cache_at(&h.cache_path());
    claude_logs::read_log(&log, c.as_mut());
    c.flush();

    let session = session.prompt("and now the second half");
    session.save(&h.projects_dir());

    let reread = claude_logs::read_log(&log, cache::open_cache_at(&h.cache_path()).as_mut());
    assert_eq!(reread.prompts.last().map(|p| p.text.as_str()), Some("and now the second half"));
}

/// The sweep asks the cache about every log in order, parses the misses side
/// by side, and files their rows. Whatever mix of hits (unchanged), misses
/// (new, grown) and logs with no `cwd` it is handed, the Sessions come back as
/// a cache-less sweep would give them, in the same order — and a second sweep
/// is served entirely from the rows the first filed.
#[test]
fn a_sweep_serves_hits_and_parses_misses_to_the_same_sessions_in_the_same_order() {
    let h = FakeHome::new();
    let id = |n: u32| format!("1a2b3c4d-0000-4000-8000-{n:012}");
    let save = |n: u32, cwd: &str, extra: Option<&str>| {
        let mut s = sessions::fixture_session_with(cwd, sessions::FixtureOpts::new().session_id(id(n)));
        if let Some(p) = extra {
            s = s.prompt(p);
        }
        s.save(&h.projects_dir())
    };
    let roots = Roots::from(h.projects_dir());
    for n in 1..=4 {
        save(n, &format!("/tmp/repo{n}"), None);
    }

    let mut c = cache::open_cache_at(&h.cache_path());
    let cold = standup::logs::scan_sessions(&roots, c.as_mut());
    c.flush();
    assert_eq!(cold.len(), 4);

    // one log grows, one is new: a mix of hits and misses
    save(2, "/tmp/repo2", Some("a later turn"));
    save(5, "/tmp/repo5", None);

    let mut c = cache::open_cache_at(&h.cache_path());
    let mixed = standup::logs::scan_sessions(&roots, c.as_mut());
    c.flush();
    let bare = standup::logs::scan_sessions(&roots, &mut NullCache);
    assert_eq!(mixed, bare);
    assert_eq!(mixed.len(), 5);
    assert_eq!(mixed.iter().map(|s| s.session_id.clone()).collect::<Vec<_>>(), bare.iter().map(|s| s.session_id.clone()).collect::<Vec<_>>());

    // everything is a row now: a third sweep is served from the rows the
    // second filed
    let mut c = cache::open_cache_at(&h.cache_path());
    assert_eq!(standup::logs::scan_sessions(&roots, c.as_mut()), bare);
}

/// A cache failure costs a reparse and nothing else — the reading is the same
/// with the cache switched off.
#[test]
fn the_reading_survives_a_cache_that_cannot_hold_it() {
    let h = FakeHome::new();
    let log = fixture_session("/tmp/tt").save(&h.projects_dir());

    assert_eq!(claude_logs::read_log(&log, &mut NullCache), claude_logs::parse_log(&log));
}

/// A row this version cannot read is not an error the user ever sees.
#[test]
fn a_malformed_cached_row_costs_a_reparse_and_nothing_else() {
    let h = FakeHome::new();
    let log = fixture_session("/tmp/tt").save(&h.projects_dir());
    let stem = claude_logs::session_id_of(&log);
    let mut c = cache::open_cache_at(&h.cache_path());
    c.derive_value(&cache::LOGS, &stem, Stamp::of(&log).as_ref(), || json!({"session": {}, "junk": 1}));
    c.flush();

    let parsed = claude_logs::read_log(&log, cache::open_cache_at(&h.cache_path()).as_mut());

    assert_eq!(parsed, claude_logs::parse_log(&log));
}

/// `cache.MAX_BLOB_BYTES = 1`, as the Python test monkeypatches it: a cache
/// whose `logs` codec declines every row. `logs::read_log` names
/// `cache::LOGS` (whose cap is a `const`), so the cap is swapped in at the
/// one place the codec is applied — `record`.
struct TinyBlobCache(Box<dyn DerivedCache>);

impl DerivedCache for TinyBlobCache {
    fn is_null(&self) -> bool {
        self.0.is_null()
    }
    fn lookup(&mut self, spec: &Derivation, key: &str, stamp: Option<&Stamp>) -> Option<Value> {
        self.0.lookup(spec, key, stamp)
    }
    fn record(&mut self, spec: &Derivation, key: &str, stamp: Option<&Stamp>, stored: Value) {
        let tiny = Derivation { codec: Codec::ZlibJson { max_bytes: 1 }, ..*spec };
        let spec = if spec.kind == "logs" { &tiny } else { spec };
        self.0.record(spec, key, stamp, stored)
    }
    fn prune(&mut self, roots: &Roots) {
        self.0.prune(roots)
    }
    fn flush(&mut self) {
        self.0.flush()
    }
}

/// The cache may refuse a row — it is a pure accelerator
/// (ADR 0001 § the Derived Cache) — and refusing changes no output.
#[test]
fn a_reading_too_large_to_store_is_declined_not_truncated() {
    let h = FakeHome::new();
    let log = fixture_session("/tmp/tt").save(&h.projects_dir());
    let mut c = TinyBlobCache(cache::open_cache_at(&h.cache_path()));
    let first = claude_logs::read_log(&log, &mut c);
    c.flush();

    assert_eq!(first, claude_logs::parse_log(&log));
    // nothing was stored, so the next reader is served nothing
    let stem = claude_logs::session_id_of(&log);
    let served = cache::open_cache_at(&h.cache_path()).derive_value(
        &cache::LOGS,
        &stem,
        Stamp::of(&log).as_ref(),
        || json!("recomputed"),
    );
    assert_eq!(served, json!("recomputed"));
}

/// A DB written before the reader had a slot is upgraded in place — and a slot
/// the reader stopped using goes with the upgrade: the fragment index is a
/// projection of this row now (ADR 0007 § Decision).
#[test]
fn an_older_cache_db_gains_the_new_table_and_keeps_its_rows() {
    let h = FakeHome::new();
    let db = h.cache_path();
    let stamp = Stamp { size: 1, mtime_ns: 1, mtime: DateTime::from_timestamp(1, 0).unwrap() };
    let mut old = cache::open_cache_at(&db);
    old.derive_value(&cache::SESSIONS, "sid", Some(&stamp), || json!({"cwd": "/tmp/tt"}));
    old.flush();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "DROP TABLE logs;
         CREATE TABLE fragments (session_id TEXT PRIMARY KEY, data BLOB);
         INSERT INTO fragments VALUES('sid', x'00');
         PRAGMA user_version = 3;",
    )
    .unwrap();
    drop(conn);

    let mut upgraded = cache::open_cache_at(&db);

    assert!(!upgraded.is_null());
    assert_eq!(upgraded.derive_value(&cache::SESSIONS, "sid", Some(&stamp), never), json!({"cwd": "/tmp/tt"}));
    // the dropped table is back, and empty rather than missing
    assert_eq!(upgraded.derive_value(&cache::LOGS, "sid", Some(&stamp), || json!("cold")), json!("cold"));
    let conn = Connection::open(&db).unwrap();
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'").unwrap();
    let tables: BTreeSet<String> = stmt.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert!(tables.contains("logs") && !tables.contains("fragments"));
}

// ── test_harness.py: the cases owed to this module ──────────────────────────

#[test]
fn the_inbox_scanner_reads_the_fixture_session() {
    let h = FakeHome::new();
    fixture_session("/tmp/tt").save(&h.projects_dir());

    let sessions = claude_logs::scan_sessions(&h.projects_dir(), &mut NullCache);

    assert_eq!(sessions.len(), 1);
    let s = &sessions[0];
    assert_eq!(s.cwd.as_deref(), Some("/tmp/tt"));
    assert_eq!(s.title(), "Teach the inbox to read"); // the ai-title
    assert_eq!(s.branches, set(&["main"]));
    assert_eq!(keys(&s.edited_files), set(&["/tmp/tt/alpha.py", "/tmp/tt/beta.py"]));
    assert_eq!(keys(&s.commit_hashes), set(&["abc1234"]));
}

/// custom > ai > slug > last prompt (`models::Session::title`).
#[test]
fn titles_follow_their_precedence() {
    let h = FakeHome::new();
    SessionLog::new(SessionOpts::new().session_id("0".repeat(36)).cwd("/tmp/tt"))
        .prompt("do the thing")
        .ai_title("An AI title")
        .custom_title("What Arj called it")
        .save(&h.projects_dir());

    let sessions = claude_logs::scan_sessions(&h.projects_dir(), &mut NullCache);
    let [s] = sessions.as_slice() else { panic!("one session expected") };
    assert_eq!(s.title(), "What Arj called it");
    assert_eq!(s.ai_title.as_deref(), Some("An AI title"));
    assert_eq!(s.last_prompt.as_deref(), Some("do the thing"));
}

/// The join the whole domain rests on: a Session's `cwd` is a real repo, and
/// the two halves of the harness meet there (the scan half; the builder half
/// is in `harness_sessions.rs`).
#[test]
fn a_session_can_be_pointed_at_a_scratch_repo() {
    let h = FakeHome::new();
    let tmp = repos::Scratch::new();
    let repo = repos::make_repo(tmp.path("tt"), repos::RepoOpts::default());
    let cwd = repo.p();
    fixture_session(&cwd).save(&h.projects_dir());

    let sessions = claude_logs::scan_sessions(&h.projects_dir(), &mut NullCache);
    let [s] = sessions.as_slice() else { panic!("one session expected") };
    assert_eq!(s.cwd.as_deref(), Some(cwd.as_str()));
    let expected: BTreeSet<String> = [format!("{cwd}/alpha.py"), format!("{cwd}/beta.py")].into();
    assert_eq!(keys(&s.edited_files), expected);
}

// ── edge cases, each checked against Python ─────────────────────────────────

fn obj(v: Value) -> JsonObject {
    v.as_object().unwrap().clone()
}

#[test]
fn prompt_text_strips_tags_reminders_and_python_whitespace() {
    let pt = |v: Value| claude_logs::prompt_text(Some(&v));
    assert_eq!(pt(json!("  <command-name>/x</command-name>  \u{1c}")).as_deref(), Some("/x"));
    assert_eq!(
        pt(json!([{"type": "text", "text": "a"}, {"type": "tool_result"}, {"type": "text", "text": ""},
                  {"type": "text", "text": "b<system-reminder>\nz</system-reminder>"}]))
        .as_deref(),
        Some("a\nb")
    );
    assert_eq!(pt(json!("<command-message>hi</command-message> there")).as_deref(), Some("hi there"));
    assert_eq!(pt(json!(5)), None);
    assert_eq!(claude_logs::prompt_text(None), None);
}

#[test]
fn the_activity_state_transitions() {
    let t = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let mut r = Reader::new(Path::new("/p/x.jsonl"));
    let mut sub = Reader::new(Path::new("/p/s/subagents/agent-1.jsonl"));
    assert!(!r.subagent && sub.subagent);
    let tools = obj(json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [
        {"type": "tool_use", "name": "Grep"}, {"type": "tool_use", "name": "mcp__x"}]}}));
    assert_eq!(r.activity(&tools, t), Some("acting")); // parallel: the last one
    let grep = obj(json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [
        {"type": "tool_use", "name": "Grep"}]}}));
    assert_eq!(r.activity(&grep, t), Some("reading"));
    let preamble = obj(json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [
        {"type": "text", "text": "x"}]}}));
    assert_eq!(r.activity(&preamble, t), None);
    let done = obj(json!({"type": "assistant", "message": {"stop_reason": "end_turn"}}));
    assert_eq!(r.activity(&done, t), Some("settled"));
    let side = obj(json!({"type": "user", "isSidechain": true, "message": {"content": "hi"}}));
    assert_eq!(r.activity(&side, t), None);
    assert_eq!(sub.activity(&side, t), Some("thinking"));
    let null_result = obj(json!({"type": "user", "toolUseResult": null, "message": {"content": []}}));
    assert_eq!(r.activity(&null_result, t), None);
    let result = obj(json!({"type": "user", "toolUseResult": "x", "message": {"content": []}}));
    assert_eq!(r.activity(&result, t), Some("thinking"));
    let refused =
        obj(json!({"type": "user", "message": {"content": "[Request interrupted by user for tool use]"}}));
    assert_eq!(r.activity(&refused, t), Some("settled"));
}

#[test]
fn the_reader_reads_results_commits_commands_and_parts() {
    let r = Reader::new(Path::new("/p/x.jsonl"));
    let listy = obj(json!({"type": "user", "toolUseResult": [1, 1234567]}));
    assert_eq!(r.commit_shas_in(&listy), vec!["1234567"]); // json.dumps(list) is read too
    let two = obj(json!({"type": "user",
        "toolUseResult": "[main (root-commit) abcdef0] x\n[b 1234567] y"}));
    assert_eq!(r.commit_shas_in(&two), vec!["abcdef0", "1234567"]);
    let results = obj(json!({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "t1", "is_error": true},
        {"type": "tool_result", "tool_use_id": ""},
        {"type": "tool_result", "tool_use_id": "t2"}]}}));
    assert_eq!(
        r.tool_results_in(&results),
        vec![ToolResult { tool_id: "t1".into(), ok: false }, ToolResult { tool_id: "t2".into(), ok: true }]
    );
    let bash = |cmd: &str| standup::logs::ToolCall {
        name: "Bash".into(),
        input: obj(json!({"command": cmd})),
        ..Default::default()
    };
    assert_eq!(r.shell_command(&bash("  ")), None);
    assert_eq!(r.shell_command(&bash(" ls ")).as_deref(), Some(" ls "));

    let mut r = r;
    let parts = r.assistant_parts(&obj(json!({"type": "assistant", "uuid": "u",
        "timestamp": "2026-01-01T00:00:00Z", "message": {"content": [
            {"type": "text", "text": "  hi "}, {"type": "thinking", "thinking": " "},
            {"type": "tool_use", "name": "Read", "id": "i", "input": [1]}]}})));
    assert_eq!(parts.len(), 2);
    assert_eq!((parts[0].kind.as_str(), parts[0].text.as_str()), ("text", "hi"));
    let call = parts[1].call.as_ref().unwrap();
    assert_eq!((call.name.as_str(), call.tool_id.as_str(), call.turn_uuid.as_str()), ("Read", "i", "u"));
    assert!(call.input.is_empty());
    assert_eq!(call.when, Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()));
}

#[test]
fn a_subagent_transcript_is_qualified_by_its_parent() {
    assert_eq!(claude_logs::cache_id(Path::new("/p/proj/sid/subagents/agent-a1.jsonl")), "sid/agent-a1");
    assert_eq!(claude_logs::cache_id(Path::new("/p/proj/sid.jsonl")), "sid");
}

/// pathlib's `glob` on Python 3.14: hidden entries match, a wildcard does not
/// walk through a directory symlink but a literal component does, the final
/// component matches entries of any type, and the order is component-wise.
#[test]
fn the_globs_match_pathlibs() {
    let tmp = tempfile::TempDir::new().unwrap();
    let r = tmp.path();
    for d in [".hid", "a", "a-b", "a/d.jsonl", "a/s/subagents", "a/s2", "b/s3", "real"] {
        fs::create_dir_all(r.join(d)).unwrap();
    }
    for f in [".hid/x.jsonl", "a/.jsonl", "a/b.jsonl", "a-b/c.jsonl", "a/s/subagents/agent-1.jsonl",
              "a/s/subagents/agent-.jsonl", "top.jsonl", "real/agent-z.jsonl"] {
        fs::write(r.join(f), "").unwrap();
    }
    std::os::unix::fs::symlink("../a", r.join("link")).unwrap();
    std::os::unix::fs::symlink("../../real", r.join("b/s3/subagents")).unwrap();
    std::os::unix::fs::symlink("../a/b.jsonl", r.join("a-b/sym.jsonl")).unwrap();

    let rel = |ps: Vec<PathBuf>| -> Vec<String> {
        ps.iter().map(|p| p.strip_prefix(r).unwrap().to_string_lossy().into_owned()).collect()
    };
    assert_eq!(
        rel(claude_logs::session_logs(r)),
        vec![".hid/x.jsonl", "a/.jsonl", "a/b.jsonl", "a/d.jsonl", "a-b/c.jsonl", "a-b/sym.jsonl",
             "real/agent-z.jsonl"]
    );
    let readable = rel(claude_logs::readable_logs(r));
    assert_eq!(
        readable[7..],
        ["a/s/subagents/agent-.jsonl", "a/s/subagents/agent-1.jsonl", "b/s3/subagents/agent-z.jsonl"]
    );
    assert_eq!(claude_logs::session_log_ids(Roots::none()), BTreeSet::new());
    assert!(claude_logs::readable_log_ids(r).contains("s3/agent-z"));
}

#[test]
fn peek_cwd_reads_the_first_fifty_lines_only() {
    let tmp = tempfile::TempDir::new().unwrap();
    let early = tmp.path().join("early.jsonl");
    let mut text = String::from("{\"cwd\": \"\"}\r\nnot json \"cwd\"\r");
    text.push_str("{\"type\": \"x\", \"cwd\": \"/tmp/tt\"}\n");
    fs::write(&early, &text).unwrap();
    assert_eq!(claude_logs::peek_cwd(&early).as_deref(), Some("/tmp/tt"));

    let late = tmp.path().join("late.jsonl");
    let mut text = "{}\n".repeat(50);
    text.push_str("{\"cwd\": \"/tmp/tt\"}\n");
    fs::write(&late, &text).unwrap();
    assert_eq!(claude_logs::peek_cwd(&late), None);
    assert_eq!(claude_logs::peek_cwd(&tmp.path().join("missing.jsonl")), None);
}
