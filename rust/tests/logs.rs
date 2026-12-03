//! The shared half of the one log reading (`src/standup/logs.py`, ADR 0001
//! § two dialects, one reading): the typed reading, the walk, the dispatch,
//! `Roots`, and the Derived Cache row shape.
//!
//! Most of Python's coverage of `logs` arrives through the dialect tests
//! (`test_claude_logs.py`, `test_codex_logs.py`), which the dialect ports
//! carry. What is pinned here is what `logs` decides alone — every expected
//! value below was read off CPython 3.14 running `standup.logs`. The walk is
//! driven by a test-local `LineReader`, so it needs no dialect.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use standup::cache::{self, Stamp};
use standup::logs::*;
use standup::models::Session;

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().to_utc()
}

// --- the dispatch -----------------------------------------------------------

/// A rollout is Codex's by its *name* — wherever it sits — and anything else
/// is Claude Code's. Python's `\d` is Unicode, and so is the regex crate's.
#[test]
fn the_dialect_is_read_off_the_file_name() {
    let cases = [
        ("x/rollout-2026-01-01T10-00-00-abc.jsonl", "codex"),
        ("rollout-2026-01-01T10-00-00.jsonl", "claude"), // no id after the stamp
        ("rollout-\u{ff12}\u{ff10}\u{ff12}\u{ff16}-01-01T10-00-00-abc.jsonl", "codex"),
        ("rollout-2026-01-01T10-00-00-x/abc.jsonl", "claude"), // a directory does not count
        ("/p/-tmp-tt/1a2b3c4d.jsonl", "claude"),
        ("", "claude"),
    ];
    for (path, want) in cases {
        assert_eq!(dialect_of(Path::new(path)).name, want, "{path}");
    }
    assert!(std::ptr::eq(dialect_of(Path::new("a.jsonl")), &CLAUDE));
}

/// `str(Path(p))`, as a Session's `log_path` and a message print it.
#[test]
fn a_path_prints_as_pythons_does() {
    let cases =
        [("", "."), ("./a", "a"), ("a/./b", "a/b"), ("//a", "//a"), ("///a", "/a"), ("a/", "a"), ("/a//b/", "/a/b"), (".", ".")];
    for (raw, want) in cases {
        assert_eq!(path_str(Path::new(raw)), want, "{raw:?}");
    }
}

#[test]
fn the_shared_constants() {
    assert_eq!((SETTLED, THINKING, ACTING), ("settled", "thinking", "acting"));
    assert_eq!(READER_VERSION, 4);
    assert_eq!((DEFAULT_PROJECTS_DIR, DEFAULT_CODEX_DIR), ("~/.claude/projects", "~/.codex"));
}

/// The line `git commit` prints, in each spelling, anchored at a line start.
#[test]
fn a_commit_line_names_its_sha() {
    let text = "[main abc1234] x\n[detached HEAD 0123456789] y\n [x 1234567]\n[a [b] 1234567]";
    let shas: Vec<&str> = COMMIT_LINE_RE.captures_iter(text).map(|c| c.get(1).unwrap().as_str()).collect();
    assert_eq!(shas, ["abc1234", "0123456789"]);
    let root = "[main (root-commit) deadbeefcafe] init";
    assert_eq!(&COMMIT_LINE_RE.captures(root).unwrap()[1], "deadbeefcafe");
}

/// `datetime.fromisoformat`, an empty or junk value read as no time; a naive
/// one is read as UTC (Python keeps it naive — see the `logs` module doc).
#[test]
fn a_timestamp_parses_as_fromisoformat_does() {
    assert_eq!(parse_ts(Some("2026-01-01T10:00:00Z")), Some(at("2026-01-01T10:00:00Z")));
    assert_eq!(parse_ts(Some("2026-01-01T10:00:00.5+02:00")), Some(at("2026-01-01T08:00:00.5Z")));
    assert_eq!(parse_ts(Some("2026-01-01T10:00:00")), Some(at("2026-01-01T10:00:00Z")));
    assert_eq!(parse_ts(Some("")), None);
    assert_eq!(parse_ts(Some("junk")), None);
    assert_eq!(parse_ts(None), None);
}

// --- Roots --------------------------------------------------------------------

#[test]
fn roots_describe_themselves_and_keep_only_what_is_there() {
    assert_eq!(Roots::none().describe(), "no log roots");
    assert!(!Roots::none().is_some());
    let claude_only = as_roots(Path::new("/a//b/"));
    assert_eq!(claude_only, Roots { claude: Some(PathBuf::from("/a//b/")), codex: None });
    assert_eq!(claude_only.describe(), "Claude Code logs at /a/b");
    let both = Roots::default(Some(Path::new("/c")), Some(Path::new("/x/")));
    assert_eq!(both.describe(), "Claude Code logs at /c or Codex logs at /x");
    assert_eq!(as_roots(&both), both);

    let dir = tempfile::tempdir().unwrap();
    let roots = Roots::default(Some(dir.path()), Some(&dir.path().join("missing")));
    assert_eq!(roots.present(), Roots { claude: Some(dir.path().to_path_buf()), codex: None });
    assert!(!Roots::from(dir.path().join("missing")).present().is_some());
}

// --- the walk ---------------------------------------------------------------

/// A `LineReader` for a toy schema: `ts`, `cwd`, `edit` (a path), `out` (a
/// shell result), `prompt`, `model`. Records the order it was asked in.
#[derive(Default)]
struct Toy {
    asked: Vec<String>,
}

fn s<'a>(obj: &'a JsonObject, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

impl LineReader for Toy {
    fn edit_tools(&self) -> &'static [&'static str] {
        &["Edit"]
    }
    fn timestamp(&mut self, obj: &JsonObject) -> Option<DateTime<Utc>> {
        self.asked.push(format!("timestamp {}", s(obj, "id").unwrap_or("")));
        parse_ts(s(obj, "ts"))
    }
    fn note_session(&mut self, session: &mut Session, obj: &JsonObject) {
        self.asked.push("note_session".into());
        if session.cwd.is_none() {
            session.cwd = s(obj, "cwd").map(str::to_string);
        }
    }
    fn is_interrupt(&self, _: &JsonObject) -> bool {
        false
    }
    fn prompt_in(&self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Option<Prompt> {
        s(obj, "prompt").map(|p| Prompt::new(p, ts))
    }
    fn tool_calls_in(&mut self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Vec<ToolCall> {
        self.asked.push("tool_calls_in".into());
        s(obj, "edit")
            .map(|p| {
                let mut input = JsonObject::new();
                input.insert("file_path".into(), json!(p));
                vec![ToolCall { name: "Edit".into(), input, tool_id: "t".into(), turn_uuid: String::new(), when: ts }]
            })
            .unwrap_or_default()
    }
    fn edits_of(&self, call: &ToolCall) -> Vec<EditBlock> {
        let path = call.input["file_path"].as_str().unwrap();
        vec![EditBlock::new(&call.name, path, "new", "old", call.when, &call.tool_id)]
    }
    fn shell_command(&self, _: &ToolCall) -> Option<String> {
        None
    }
    fn is_silent(&self, _: &str) -> bool {
        false
    }
    fn tool_results_in(&self, _: &JsonObject) -> Vec<ToolResult> {
        Vec::new()
    }
    fn commit_shas_in(&self, obj: &JsonObject) -> Vec<String> {
        let out = s(obj, "out").unwrap_or("");
        COMMIT_LINE_RE.captures_iter(out).map(|c| c[1].to_string()).collect()
    }
    fn turn_usage(&mut self, obj: &JsonObject, ts: Option<DateTime<Utc>>) -> Option<TurnUsage> {
        self.asked.push("turn_usage".into());
        s(obj, "model").map(|m| TurnUsage { model: Some(m.into()), when: ts, input_tokens: 10, ..Default::default() })
    }
    fn assistant_parts(&mut self, _: &JsonObject) -> Vec<Part> {
        Vec::new()
    }
    fn activity(&mut self, _: &JsonObject, _: DateTime<Utc>) -> Option<&'static str> {
        None
    }
    fn hint(&self, _: &str) -> bool {
        true
    }
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, bytes).unwrap();
    p
}

/// Python's text-mode iteration: universal newlines (`\r` ends a line too),
/// invalid UTF-8 replaced, a non-object line and a bad line skipped, padding
/// tolerated, a last line with no newline still read.
#[test]
fn the_walk_reads_lines_as_python_text_mode_does() {
    let text = "{\"a\":1}\r{\"b\":2}\r\n[1]\n\u{fffd}{\"c\":\"\u{fffd}\"}\n  {\"e\":1}  \n{\"f\":1}";
    assert_eq!(py_lines(text), ["{\"a\":1}", "{\"b\":2}", "[1]", "\u{fffd}{\"c\":\"\u{fffd}\"}", "  {\"e\":1}  ", "{\"f\":1}"]);
    assert_eq!(py_lines("a\n"), ["a"]);
    assert_eq!(py_lines(""), Vec::<&str>::new());
    assert_eq!(py_lines("\n\n"), ["", ""]);

    let dir = tempfile::tempdir().unwrap();
    let raw = b"{\"id\":\"a\"}\r{\"id\":\"b\"}\r\n[1]\n\xff{\"id\":\"c\"}\n  {\"id\":\"e\"}  \nnot json\n{\"id\":\"f\"}";
    let path = write(dir.path(), "x.jsonl", raw);
    assert_eq!(read_text(&path).unwrap(), "{\"id\":\"a\"}\r{\"id\":\"b\"}\r\n[1]\n\u{fffd}{\"id\":\"c\"}\n  {\"id\":\"e\"}  \nnot json\n{\"id\":\"f\"}");
    let mut toy = Toy::default();
    walk(&mut toy, &path, Session::new("x", "x.jsonl"));
    let seen: Vec<&String> = toy.asked.iter().filter(|a| a.starts_with("timestamp")).collect();
    assert_eq!(seen, ["timestamp a", "timestamp b", "timestamp e", "timestamp f"]);
}

/// The questions are asked in Python's order on every line (a stateful
/// reader depends on it), and every reading lands where `ParsedLog` keeps it.
#[test]
fn the_walk_folds_every_reading_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        json!({"id": "1", "ts": "2026-07-22T10:00:00Z", "cwd": "/tmp/tt", "prompt": "hello"}),
        json!({"id": "2", "ts": "2026-07-22T10:01:00Z", "edit": "/tmp/tt/a.py", "model": "claude-opus-5"}),
        json!({"id": "3", "ts": "2026-07-22T10:02:00Z", "out": "[main abc1234] Add a\n"}),
        json!({"id": "4", "ts": "2026-07-22T09:00:00Z", "edit": "/tmp/tt/a.py"}),
    ];
    let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let path = write(dir.path(), "s.jsonl", body.as_bytes());
    let mut toy = Toy::default();
    let parsed = walk(&mut toy, &path, Session::new("s", "s.jsonl"));

    assert_eq!(&toy.asked[..4], ["timestamp 1", "note_session", "tool_calls_in", "turn_usage"]);
    assert_eq!(parsed.session.cwd.as_deref(), Some("/tmp/tt"));
    assert_eq!(parsed.prompts, [Prompt::new("hello", Some(at("2026-07-22T10:00:00Z")))]);
    assert_eq!(parsed.edits.len(), 2);
    // the older second edit does not move the index back
    assert_eq!(parsed.session.edited_files["/tmp/tt/a.py"], at("2026-07-22T10:01:00Z"));
    assert_eq!(parsed.session.commit_hashes["abc1234"], at("2026-07-22T10:02:00Z"));
    assert_eq!(parsed.turns.len(), 1);
    assert_eq!(parsed.last_turn(), Some(at("2026-07-22T10:01:00Z")));
}

/// A log that cannot be opened is an empty reading, never an error.
#[test]
fn a_missing_log_is_an_empty_reading() {
    let dir = tempfile::tempdir().unwrap();
    let session = Session::new("gone", "gone.jsonl");
    let parsed = walk(&mut Toy::default(), &dir.path().join("gone.jsonl"), session.clone());
    assert_eq!(parsed, ParsedLog::new(session.clone()));
    let parsed = walk(&mut Toy::default(), dir.path(), session.clone()); // a directory
    assert_eq!(parsed, ParsedLog::new(session));
}

/// A dated edit moves the index forward only; an undated one stamps `now`
/// only when the path is new, and never overwrites a real stamp.
#[test]
fn note_edits_keeps_the_latest_real_stamp() {
    let mut s = Session::new("s", "p");
    let t1 = at("2026-07-22T10:00:00Z");
    let t2 = at("2026-07-22T11:00:00Z");
    note_edits(&mut s, &[EditBlock::new("Edit", "/a", "", "", Some(t2), "")]);
    note_edits(&mut s, &[EditBlock::new("Edit", "/a", "", "", Some(t1), "")]);
    note_edits(&mut s, &[EditBlock::new("Edit", "/a", "", "", None, "")]);
    assert_eq!(s.edited_files["/a"], t2);

    let before = standup::clock::now();
    note_edits(&mut s, &[EditBlock::new("Edit", "/b", "", "", None, "")]);
    assert!(s.edited_files["/b"] >= before);
    assert_eq!(s.edited_files.keys().collect::<Vec<_>>(), ["/a", "/b"]);
}

#[test]
fn note_commits_keeps_the_latest_sighting_in_first_seen_order() {
    let mut s = Session::new("s", "p");
    let t1 = at("2026-07-22T10:00:00Z");
    let t2 = at("2026-07-22T11:00:00Z");
    note_commits(&mut s, &["bbb".into(), "aaa".into()], Some(t2));
    note_commits(&mut s, &["aaa".into()], Some(t1));
    assert_eq!(s.commit_hashes.iter().map(|(k, v)| (k.as_str(), *v)).collect::<Vec<_>>(), [("bbb", t2), ("aaa", t2)]);
    let before = standup::clock::now();
    note_commits(&mut s, &["ccc".into()], None);
    assert!(s.commit_hashes["ccc"] >= before);
}

// --- usage ------------------------------------------------------------------

fn opus_fast() -> TurnUsage {
    TurnUsage {
        model: Some("claude-opus-5".into()),
        input_tokens: 1000,
        output_tokens: 500,
        cache_read_tokens: 2000,
        cache_write_5m_tokens: 100,
        cache_write_1h_tokens: 50,
        speed: "fast".into(),
        web_search_requests: 2,
        ..Default::default()
    }
}

/// `as_usage` is the shape `rates` reads, keys in Python's order.
#[test]
fn a_turn_round_trips_to_the_usage_shape() {
    let u = opus_fast().as_usage();
    let keys: Vec<&str> = u.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "cache_creation",
            "speed",
            "service_tier",
            "inference_geo",
            "server_tool_use"
        ]
    );
    assert_eq!(u["cache_creation_input_tokens"], json!(150));
    assert_eq!(TurnUsage::default().speed, "standard");
    assert_eq!(TurnUsage::default().service_tier, "standard");
}

/// Priced turn by turn, an unpriced turn counted apart (values from CPython).
#[test]
fn usage_totals_price_turn_by_turn() {
    let t = opus_fast();
    let u = TurnUsage {
        model: Some("gpt-5.4".into()),
        input_tokens: 10,
        output_tokens: 20,
        service_tier: "batch".into(),
        inference_geo: "us".into(),
        ..Default::default()
    };
    let n = TurnUsage { model: None, input_tokens: 5, ..Default::default() };
    assert_eq!(t.cost(), Some(0.05925));
    assert_eq!(u.cost(), Some(0.00017875));
    assert_eq!(n.cost(), None);

    let totals = usage_totals([&t, &u, &n, &t]);
    assert_eq!((totals.turns, totals.unpriced_turns), (3, 1));
    assert_eq!(totals.cost, 0.11867875);
    assert_eq!(totals.by_model.iter().map(|(k, v)| (k.as_str(), *v)).collect::<Vec<_>>(), [("claude-opus-5", 0.1185), ("gpt-5.4", 0.00017875)]);
    assert_eq!(totals.tokens.as_array(), [2010, 1020, 300, 4000]);

    let parsed = ParsedLog { turns: vec![t, n], ..ParsedLog::new(Session::new("s", "p")) };
    assert_eq!(parsed.totals().turns, 1);
    assert_eq!(parsed.last_turn(), None);
}

// --- the Derived Cache row --------------------------------------------------

fn a_reading() -> ParsedLog {
    let mut session = Session::new("s1", "/p/s1.jsonl");
    session.cwd = Some("/tmp/tt".into());
    session.ai_title = Some("A title".into());
    session.branches.extend(["main".to_string(), "feat".to_string()]);
    session.edited_files.insert("/tmp/tt/a.py".into(), at("2026-07-22T10:01:00.250Z"));
    session.commit_hashes.insert("abc1234".into(), at("2026-07-22T10:02:00Z"));
    session.last_activity = Some(at("2026-07-22T10:05:00Z"));
    ParsedLog {
        session,
        edits: vec![
            EditBlock::new("Edit", "/tmp/tt/a.py", "new ✓", "old", Some(at("2026-07-22T10:01:00Z")), "t1"),
            EditBlock { path_only: true, ..EditBlock::new("MultiEdit", "/tmp/tt/b.py", "", "", None, "t2") },
        ],
        prompts: vec![Prompt::new("hello", Some(at("2026-07-22T10:00:00Z"))), Prompt::new("y", None)],
        turns: vec![opus_fast(), TurnUsage { when: Some(at("2026-07-22T10:03:00Z")), ..Default::default() }],
    }
}

/// The typed reading survives its own row; the row's `last_activity` is the
/// stamp's, not the stored one.
#[test]
fn a_reading_round_trips_through_its_cache_row() {
    let parsed = a_reading();
    let row = log_to_cache(&parsed);
    assert_eq!(row["edits"][0], json!(["Edit", "/tmp/tt/a.py", "new ✓", "old", "2026-07-22T10:01:00+00:00", "t1", false]));
    assert_eq!(row["session"]["branches"], json!(["feat", "main"]));
    assert_eq!(row["session"]["edited_files"], json!({"/tmp/tt/a.py": "2026-07-22T10:01:00.250000+00:00"}));
    let back = log_from_cache("s1", "/p/s1.jsonl", parsed.session.last_activity, &row).unwrap();
    assert_eq!(back, parsed);
    let session = session_from_cache("s1", "/p/s1.jsonl", None, &session_to_cache(&parsed.session)).unwrap();
    assert_eq!(session, Session { last_activity: None, ..parsed.session });
}

/// A row this version cannot read is `None` — a reparse, never an error.
/// Fewer turn fields than the dataclass holds take its defaults, as
/// `TurnUsage(model, when, *rest)` does; more is malformed.
#[test]
fn a_malformed_row_is_a_reparse() {
    let ok = |turns: Value| json!({"session": {"agent": "claude"}, "edits": [], "prompts": [], "turns": turns});
    let short = log_from_cache("s", "p", None, &ok(json!([["m", null]]))).unwrap();
    assert_eq!(short.turns, [TurnUsage { model: Some("m".into()), ..Default::default() }]);
    assert_eq!(short.session.agent, "claude");
    assert!(log_from_cache("s", "p", None, &ok(json!([["m", null, "u", 1, 2, 3, 4, 5, 6, "a", "b", "c", "d"]]))).is_none());

    let no_agent = json!({"session": {}, "edits": [], "prompts": [], "turns": []});
    assert!(log_from_cache("s", "p", None, &no_agent).is_none(), "a row without `agent` predates the field");
    let bad_edit = json!({"session": {"agent": "claude"}, "edits": [["Edit"]], "prompts": [], "turns": []});
    assert!(log_from_cache("s", "p", None, &bad_edit).is_none());
    let bad_stamp = json!({"session": {"agent": "claude", "edited_files": {"/a": "junk"}}, "edits": [], "prompts": [], "turns": []});
    assert!(log_from_cache("s", "p", None, &bad_stamp).is_none());
    assert!(log_from_cache("s", "p", None, &json!({"session": {"agent": "claude"}})).is_none());
    assert!(log_from_cache("s", "p", None, &json!([])).is_none());
}

/// Through a real cache, a stored reading is served back equal to the one
/// written; through the null cache it is simply computed.
#[test]
fn a_reading_is_served_from_the_logs_row() {
    let dir = tempfile::tempdir().unwrap();
    let log = write(dir.path(), "s1.jsonl", b"{}\n");
    let stamp = Stamp::of(&log).unwrap();
    let db = dir.path().join("cache").join(cache::CACHE_FILE);
    let parsed = a_reading();
    let load = |row: Value| log_from_cache("s1", "/p/s1.jsonl", parsed.session.last_activity, &row);

    let mut cold = cache::open_cache_at(&db);
    let first = cold.derive(&cache::LOGS, "s1", Some(&stamp), || parsed.clone(), load, |p| Some(log_to_cache(p)));
    cold.flush();
    let mut warm = cache::open_cache_at(&db);
    let served = warm.derive(&cache::LOGS, "s1", Some(&stamp), || panic!("served from the cache"), load, |p| Some(log_to_cache(p)));
    assert_eq!(served, first);
    assert_eq!(served, parsed);
}
