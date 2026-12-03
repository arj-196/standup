//! The harness testing itself — the Session-log half. Port of the
//! builder-only cases of `tests/test_harness.py` (the `# --- the fixture
//! Session` and `# --- isolation` sections), plus the **byte-parity bar**
//! (ADR 0008 § the parity bar): for fixed inputs the Rust builders
//! (`support/sessions.rs`, `support/codex_sessions.rs`) must write the same
//! bytes at the same relative paths as the Python builders.
//!
//! The expected bytes live in `support/golden/<case>.txt`, generated once by
//! running the *Python* builders with `datetime.now()` frozen at
//! `2026-03-04T12:00:00Z` (tests never shell out to Python). Each file is a
//! sequence of `@@@ <relpath> <nbytes>\n<content>\n`. Regenerating after a
//! deliberate change to a Python builder: run the generator
//! `uv run python rust/tests/support/golden/gen_golden.py "$PWD" rust/tests/support/golden`
//! from the repo root and review the golden diff.
//!
//! Cases that need a scanner are owed by the ports that bring the scanner:
//!
//! * `test_the_inbox_scanner_reads_the_fixture_session`,
//!   `test_titles_follow_their_precedence` — owed by `claude_logs` /
//!   `logs` (scan_sessions);
//! * `test_the_cost_view_prices_the_fixture_turns` — owed by `cost`;
//! * the scan half of `test_a_session_can_be_pointed_at_a_scratch_repo`
//!   (`s.cwd`, `s.edited_files` read back through `scan_sessions`) — owed by
//!   `claude_logs` (the builder half is ported here);
//! * `test_durable_roots_point_inside_the_fake_home[briefs|audits]` and
//!   `test_open_cache_defaults_into_the_fake_home` — owed by `brief`, `audit`
//!   and `cache`, which must take their roots as parameters (this port does
//!   not mutate `HOME`; see `support/home.rs`);
//! * `test_durable_roots_...[settings]` — owed by `install`.

#[path = "support/codex_sessions.rs"]
mod codex_sessions;
#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::{json, Value};

use codex_sessions as cx;
use home::FakeHome;
use sessions as cl;

// --- the fixture Session ------------------------------------------------

#[test]
fn project_dir_name_mimics_claude_code() {
    // Claude Code names a project directory after its cwd, every
    // non-alphanumeric character replaced by a dash.
    assert_eq!(
        cl::project_dir_name("/Users/arjun/Personal/apps/standup"),
        "-Users-arjun-Personal-apps-standup"
    );
    // per code point, ASCII only (Python's `[^A-Za-z0-9]`)
    assert_eq!(cl::project_dir_name("/a b/Caf\u{e9}.d"), "-a-b-Caf--d");
}

fn glob_star_star_jsonl(root: &Path) -> Vec<PathBuf> {
    // `projects_dir.glob("*/*.jsonl")`
    let mut out = Vec::new();
    for d in fs::read_dir(root).unwrap().flatten() {
        if d.path().is_dir() {
            for f in fs::read_dir(d.path()).unwrap().flatten() {
                let p = f.path();
                if p.is_file() && p.extension().is_some_and(|e| e == "jsonl") {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    out
}

#[test]
fn fixture_session_lands_where_the_scanner_globs() {
    let home = FakeHome::new();
    let projects = home.projects_dir();
    let log = cl::fixture_session("/tmp/tt").save(&projects);
    assert_eq!(log.parent().unwrap().parent().unwrap(), projects);
    assert!(glob_star_star_jsonl(&projects).contains(&log));
    assert_eq!(
        log.file_stem().unwrap().to_str().unwrap(),
        cl::fixture_session("/tmp/tt").session_id
    );
}

#[test]
fn a_subagent_transcript_lands_beside_its_parent() {
    // `save_subagent()` writes where Claude Code does — under the *parent's*
    // `<sessionId>/subagents/` directory — so the cost view folds it into the
    // parent (ADR 0002 § subagent usage) and no top-level glob mistakes it for
    // a Session of its own.
    let home = FakeHome::new();
    let projects = home.projects_dir();
    let parent = cl::fixture_session("/tmp/tt");
    let agent = cl::SessionLog::new(
        cl::SessionOpts::new().session_id("abc123").cwd("/tmp/tt").sidechain(true),
    )
    .turn("delegated work");
    let parent_log = parent.save(&projects);
    let agent_log = agent.save_subagent(&projects, &parent);

    assert_eq!(
        agent_log,
        parent_log
            .parent()
            .unwrap()
            .join(parent_log.file_stem().unwrap())
            .join("subagents")
            .join("agent-abc123.jsonl")
    );
    // the Session sweep globs */*.jsonl; the transcript is out of its reach
    assert_eq!(glob_star_star_jsonl(&projects), vec![parent_log]);
    // every line sidechain-marked, like the real ones
    let text = fs::read_to_string(&agent_log).unwrap();
    let line: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(line["isSidechain"], json!(true));
    // the `.meta.json` rides beside it
    let meta = fs::read_to_string(agent_log.with_file_name("agent-abc123.meta.json")).unwrap();
    assert_eq!(
        meta,
        "{\"agentType\": \"general-purpose\", \"description\": \"Fix the fixture\", \
         \"spawnedWithWorktree\": false, \"worktreePath\": \"/tmp/tt\", \"spawnDepth\": 1}"
    );
}

#[test]
fn a_session_can_be_pointed_at_a_scratch_repo() {
    // Builder half of the join the whole domain rests on: a Session's `cwd` is
    // a real repo, and the fixture's edits name files this repo could hold.
    // (The scan half is owed by `claude_logs`; see the module docs.)
    let home = FakeHome::new();
    let tmp = repos::Scratch::new();
    let repo = repos::make_repo(tmp.path("tt"), repos::RepoOpts::default());
    let cwd = repo.p();
    let log = cl::fixture_session(&cwd).save(&home.projects_dir());

    let text = fs::read_to_string(&log).unwrap();
    let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["cwd"], json!(cwd));
    let edited: Vec<String> = text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter_map(|v| {
            v["message"]["content"][0]["input"]["file_path"].as_str().map(str::to_owned)
        })
        .collect();
    assert_eq!(edited, vec![format!("{cwd}/alpha.py"), format!("{cwd}/beta.py")]);
}

#[test]
fn the_fixture_session_records_its_usages_and_commit() {
    // not in Python: pins what the cost/commit-capture tests will read off the
    // builder (`usages`, the commit announcement) so a drift is caught here.
    let log = cl::fixture_session("/tmp/tt");
    assert_eq!(log.usages.len(), 3);
    assert!(log.usages.iter().all(|(m, u)| m == cl::MODEL && *u == cl::default_usage()));
    let last = log.lines.last().unwrap();
    assert_eq!(
        last["toolUseResult"]["stdout"],
        json!("[main abc1234] Add alpha and beta\n 2 files changed, 2 insertion(+)\n")
    );
}

// --- isolation ------------------------------------------------------------

#[test]
fn the_real_home_is_out_of_reach() {
    let home = FakeHome::new();
    let real = std::env::var_os("HOME").map(PathBuf::from);
    assert!(real.is_none_or(|r| !home.path().starts_with(r.join(".claude"))));
    // nothing scanned yet: the projects dir exists and is empty
    assert!(!home.projects_dir().exists() || fs::read_dir(home.projects_dir()).unwrap().count() == 0);
    // `HOME` itself is never mutated
    assert_ne!(std::env::var_os("HOME").map(PathBuf::from), Some(home.path().to_path_buf()));
}

#[test]
fn durable_roots_point_inside_the_fake_home() {
    let home = FakeHome::new();
    for p in [home.cache_path(), home.standup_root(), home.settings_path(),
              home.projects_dir(), home.codex_dir()] {
        assert!(p.starts_with(home.path()), "{p:?}");
    }
    assert!(home.standup_root().is_dir() && home.codex_dir().is_dir());
    assert!(!home.cache_path().exists());
}

// --- pyjson: json.dumps parity, values taken from running Python ---------

#[test]
fn py_json_dumps_matches_python() {
    use pyjson::py_json_dumps as d;
    let v = json!({"a": [1, 2, {}], "b": [], "c": "\u{7f}\u{0}\u{1f}\u{2028}\u{1f600}\u{e9}\"\\/"});
    assert_eq!(
        d(&v),
        "{\"a\": [1, 2, {}], \"b\": [], \"c\": \"\\u007f\\u0000\\u001f\\u2028\\ud83d\\ude00\\u00e9\\\"\\\\/\"}"
    );
    // insertion order, not sorted
    assert_eq!(d(&json!({"z": 1, "a": null, "m": true})), r#"{"z": 1, "a": null, "m": true}"#);
    for (f, want) in [
        (0.1, "0.1"), (1e-7, "1e-07"), (2.5e16, "2.5e+16"), (3.0, "3.0"), (-0.25, "-0.25"),
        (1e16, "1e+16"), (1e15, "1000000000000000.0"), (123456789.125, "123456789.125"),
        (0.0001, "0.0001"), (0.00001, "1e-05"), (1.5e-5, "1.5e-05"), (1e22, "1e+22"),
        (5e-324, "5e-324"), (1.7976931348623157e308, "1.7976931348623157e+308"),
        (100.0, "100.0"), (-0.0, "-0.0"), (12345678901234567.0, "1.2345678901234568e+16"),
        (0.30000000000000004, "0.30000000000000004"),
    ] {
        assert_eq!(pyjson::py_float_repr(f), want, "{f}");
    }
}

#[test]
fn py_splitlines_matches_python() {
    use pyjson::py_splitlines as s;
    assert_eq!(s(""), Vec::<String>::new());
    assert_eq!(s("a\nb"), ["a", "b"]);
    assert_eq!(s("a\n"), ["a"]);
    assert_eq!(s("a\n\nb"), ["a", "", "b"]);
    assert_eq!(s("1\r\n2"), ["1", "2"]);
    assert_eq!(s("a\rb\u{b}c\u{c}d\u{1c}e\u{85}f\u{2028}g"), ["a", "b", "c", "d", "e", "f", "g"]);
    assert_eq!(s("\n"), [""]);
}

// --- byte-parity against the Python builders -------------------------------

fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32, micro: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap() + Duration::microseconds(micro)
}

/// Parse a golden file: `@@@ <relpath> <nbytes>\n<content>\n` repeated.
fn parse_golden(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let (head, body) = rest.split_once('\n').expect("golden header");
        let mut it = head.strip_prefix("@@@ ").expect("golden marker").rsplitn(2, ' ');
        let n: usize = it.next().unwrap().parse().unwrap();
        let path = it.next().unwrap().to_owned();
        out.push((path, body[..n].to_owned()));
        rest = &body[n + 1..];
    }
    out
}

/// Every file under `root`, as `(relpath, content)` sorted by relpath.
fn collect(root: &Path) -> Vec<(String, String)> {
    fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<String, String>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, root, out);
            } else {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                out.insert(rel, fs::read_to_string(&p).unwrap());
            }
        }
    }
    let mut m = BTreeMap::new();
    walk(root, root, &mut m);
    // Python sorts `Path` objects, i.e. component-wise (`a/b` before `a.x`)
    let mut v: Vec<(String, String)> = m.into_iter().collect();
    v.sort_by(|a, b| a.0.split('/').cmp(b.0.split('/')));
    v
}

/// Build `case` into a fresh tempdir and compare it with its golden file.
fn parity(name: &str, golden: &str, build: impl FnOnce(&Path)) {
    let tmp = tempfile::tempdir().unwrap();
    build(tmp.path());
    let got = collect(tmp.path());
    let want = parse_golden(golden);
    assert_eq!(
        got.iter().map(|(p, _)| p).collect::<Vec<_>>(),
        want.iter().map(|(p, _)| p).collect::<Vec<_>>(),
        "{name}: files written"
    );
    for ((path, g), (_, w)) in got.iter().zip(&want) {
        assert_eq!(g, w, "{name}: bytes of {path}");
    }
}

macro_rules! golden {
    ($name:literal) => {
        include_str!(concat!("support/golden/", $name, ".txt"))
    };
}

/// A custom usage object with floats, unicode and nested keys.
fn custom_usage() -> Value {
    json!({"input_tokens": 7, "output_tokens": 9, "cache_read_input_tokens": 0,
           "cache_creation_input_tokens": 100,
           "cache_creation": {"ephemeral_5m_input_tokens": 40,
                              "ephemeral_1h_input_tokens": 60},
           "service_tier": "standard", "speed": "fast", "hint": 0.1, "tiny": 1e-7,
           "big": 2.5e16, "whole": 3.0, "neg": -0.25, "note": "caf\u{e9}"})
}

fn sopts() -> cl::SessionOpts {
    cl::SessionOpts::new()
}

#[test]
fn parity_c_fixture() {
    parity("c_fixture", golden!("c_fixture"), |d| {
        cl::fixture_session("/tmp/tt").save(d);
    });
}

#[test]
fn parity_c_fixture_unicode() {
    parity("c_fixture_unicode", golden!("c_fixture_unicode"), |d| {
        cl::fixture_session_with(
            "/Users/arjun/Caf\u{e9} x/repo",
            cl::FixtureOpts::new()
                .session_id("ffff0000-1111-4222-8333-444455556666")
                .sha("deadbee")
                .branch("feat/\u{fc}-x"),
        )
        .save(d);
    });
}

#[test]
fn parity_c_thinking_meta() {
    parity("c_thinking_meta", golden!("c_thinking_meta"), |d| {
        cl::SessionLog::new(sopts().cwd("/tmp/tt"))
            .prompt("h\u{e9}llo \"world\"\n\ttab \\ back")
            .meta("skill body\r\nline2")
            .thinking("let me think \u{1f914}")
            .thinking_with(
                "t2",
                "answer",
                cl::TurnOpts::new().model("claude-opus-4-1").usage(custom_usage()),
            )
            .turn_with("plain", cl::TurnOpts::new().model("some-unpriced-model"))
            .custom_title("Named")
            .ai_title("AI")
            .save(d);
    });
}

#[test]
fn parity_c_interrupts() {
    parity("c_interrupts", golden!("c_interrupts"), |d| {
        cl::SessionLog::new(sopts().cwd("/tmp/tt"))
            .prompt("go")
            .turn_with("working", cl::TurnOpts::new().mid_turn(true))
            .interrupt()
            .interrupt_with(cl::InterruptOpts::new().tagged(true))
            .interrupt_with(cl::InterruptOpts::new().tagged(true).shutdown(true))
            .interrupt_with(cl::InterruptOpts::new().text("[Request interrupted by user for tool use]"))
            .save(d);
    });
}

#[test]
fn parity_c_edits_notebook() {
    parity("c_edits_notebook", golden!("c_edits_notebook"), |d| {
        cl::SessionLog::new(sopts().cwd("/tmp/tt"))
            .prompt("edit things")
            .edit_with(
                "/tmp/tt/nb.ipynb",
                cl::EditOpts::new()
                    .tool("NotebookEdit")
                    .input("new_source", json!("x=1"))
                    .input("cell_id", json!("c1")),
            )
            .edit_with(
                "/tmp/tt/a.py",
                cl::EditOpts::new().input("old_string", json!("a")).input("new_string", json!("b")),
            )
            .call_with(
                "Bash",
                cl::CallOpts::new()
                    .input("command", json!("ls -la"))
                    .input("description", json!("list")),
            )
            .tool_result("total 0")
            .call_with(
                "Read",
                cl::CallOpts::new().input("file_path", json!("/tmp/tt/a.py")).mid_turn(true),
            )
            .tool_result_with("x", "and then")
            .call("Glob")
            .edit_with(
                "/tmp/tt/z.py",
                cl::EditOpts::new().tool("Write").mid_turn(true).input("content", json!("z")),
            )
            .tool_result("ok")
            .save(d);
    });
}

#[test]
fn parity_c_usage_multi() {
    parity("c_usage_multi", golden!("c_usage_multi"), |d| {
        let log = cl::SessionLog::new(sopts().cwd("/tmp/tt").session_id("9".repeat(36)).branch("topic"))
            .prompt("many turns")
            .turn("one")
            .turn_with("two", cl::TurnOpts::new().usage(custom_usage()))
            .turn_with(
                "three",
                cl::TurnOpts::new()
                    .model("claude-opus-4-1")
                    .usage(json!({"input_tokens": 1, "output_tokens": 2})),
            )
            .edit_with("/tmp/tt/a.py", cl::EditOpts::new().usage(custom_usage()).model("m2"))
            .commit("1111111", "One file")
            .commit_with("2222222", "Many files", cl::CommitOpts::new().branch("other").files(5))
            .commit_with("3333333", "Zero files", cl::CommitOpts::new().files(0));
        // `usages` is what a cost test compares against: one entry per assistant turn
        assert_eq!(log.usages.len(), 4);
        assert_eq!(log.usages[2].0, "claude-opus-4-1");
        log.save(d);
    });
}

#[test]
fn parity_c_step_ms() {
    parity("c_step_ms", golden!("c_step_ms"), |d| {
        cl::SessionLog::new(
            sopts()
                .cwd("/tmp/tt")
                .step(Duration::milliseconds(1500))
                .start(utc(2026, 1, 2, 3, 4, 5, 250_000)),
        )
        .prompt("fast")
        .call_with("Bash", cl::CallOpts::new().input("command", json!("true")))
        .tool_result("")
        .turn("done")
        .save(d);
    });
}

#[test]
fn parity_c_subagent() {
    parity("c_subagent", golden!("c_subagent"), |d| {
        let parent = cl::fixture_session("/tmp/tt");
        let agent = cl::SessionLog::new(
            sopts().session_id("abc123").cwd("/tmp/tt-wt").sidechain(true),
        )
        .turn("delegated work")
        .edit("/tmp/tt-wt/a.py");
        let plain = cl::SessionLog::new(sopts().session_id("def456").cwd("/tmp/tt").sidechain(true))
            .turn("x");
        parent.save(d);
        agent.save_subagent_with(
            d,
            &parent,
            cl::SubagentOpts::new()
                .description("Fix the fixture \u{1f680} \u{2014} \u{fc}")
                .agent_type("Explore"),
        );
        plain.save_subagent(d, &parent);
    });
}

#[test]
fn parity_c_short_id() {
    parity("c_short_id", golden!("c_short_id"), |d| {
        cl::SessionLog::new(
            sopts().session_id("short").cwd("/a b/c.d").version("9.9.9").branch("dev").sidechain(true),
        )
        .turn("x")
        .save(d);
    });
}

fn xopts() -> cx::CodexOpts {
    cx::CodexOpts::new()
}

#[test]
fn parity_x_fixture() {
    parity("x_fixture", golden!("x_fixture"), |d| {
        cx::fixture_codex_session("/tmp/tt").save(d);
    });
}

#[test]
fn parity_x_fixture_args() {
    parity("x_fixture_args", golden!("x_fixture_args"), |d| {
        cx::fixture_codex_session_with(
            "/Users/arjun/Caf\u{e9}",
            cx::FixtureOpts::new()
                .session_id("02b00000-0000-7000-8000-000000000002")
                .sha("1234567")
                .branch("topic/\u{fc}"),
        )
        .save(d);
    });
}

#[test]
fn parity_x_fork_archived() {
    parity("x_fork_archived", golden!("x_fork_archived"), |d| {
        let mk = || {
            cx::CodexLog::new(
                xopts()
                    .session_id("01a00000-0000-7000-8000-000000000002")
                    .forked_from("01a00000-0000-7000-8000-0000000000aa")
                    .thread_source("subagent")
                    .no_branch(),
            )
            .environment()
            .prompt("p")
            .turn("t")
            .complete()
        };
        mk().save(d);
        mk().save_archived(d);
    });
}

#[test]
fn parity_x_shell_calls() {
    parity("x_shell_calls", golden!("x_shell_calls"), |d| {
        cx::CodexLog::new(xopts())
            .prompt("run stuff")
            .shell("ls -la")
            .result("a\nb")
            .shell_in("false", "/x")
            .result_with("boom", Some(1))
            .call(
                "read_thing",
                vec![("path", json!("/a/\u{fc}")), ("n", json!(3)), ("flag", json!(true)),
                     ("none", Value::Null)],
            )
            .result_with("x", None)
            .call_ns(Some("mcp__notion"), "search", vec![("query", json!("q"))])
            .result("hit")
            .aborted()
            .save(d);
    });
}

#[test]
fn parity_x_patch_hunks() {
    parity("x_patch_hunks", golden!("x_patch_hunks"), |d| {
        cx::CodexLog::new(xopts())
            .prompt("patch")
            .patch_hunks("src/a.py", &[("a\nb", "c\nd\ne"), ("", "new only")])
            .result_with("ok", None)
            .patch("/abs/b.py", "1\r\n2", "")
            .result_with("ok", None)
            .patch("c.py", "same", "same2")
            .add_file("c.txt", "")
            .result_with("ok", None)
            .add_file("d.txt", "l1\nl2\n\nl4")
            .result_with("ok", None)
            .patch_hunks("e.py", &[])
            .save(d);
    });
}

#[test]
fn parity_x_model_switch() {
    parity("x_model_switch", golden!("x_model_switch"), |d| {
        let log = cx::CodexLog::new(xopts())
            .prompt("models")
            .turn_with("a", cx::TurnOpts::new().model("gpt-5.5"))
            .turn_with(
                "b",
                cx::TurnOpts::new().usage(json!({"input_tokens": 100, "cached_input_tokens": 10,
                    "cache_write_input_tokens": 5, "output_tokens": 7,
                    "reasoning_output_tokens": 1, "total_tokens": 107})),
            )
            .new_turn_with(Some("gpt-5.4-mini"))
            .usage_with(cx::UsageOpts::new().model("gpt-5.4-mini"))
            .usage_with(cx::UsageOpts::new().model("gpt-5.4-mini"))
            .turn("c");
        // `usages` is the Rate Card's reading: cached input subtracted out of `input_tokens`
        assert_eq!(log.usages[1].1, json!({"input_tokens": 90, "output_tokens": 7,
            "cache_read_input_tokens": 10, "cache_creation_input_tokens": 5}));
        assert_eq!(log.usages[0].0, "gpt-5.5");
        assert_eq!(log.usages[4].0, "gpt-5.4-mini");
        log.save(d);
    });
}

#[test]
fn parity_x_misc() {
    parity("x_misc", golden!("x_misc"), |d| {
        cx::CodexLog::new(
            xopts()
                .step(Duration::milliseconds(250))
                .start(utc(2026, 1, 2, 3, 4, 5, 123_456))
                .model("gpt-5.5"),
        )
        .environment()
        .prompt_with("injected", &["<a>", "<b>"])
        .reasoning_with("**Hmm** \u{fc} \u{1f914}")
        .usage_with(
            cx::UsageOpts::new().input_tokens(5).cached(1).output_tokens(2).reasoning_tokens(0),
        )
        .commit("aaa", "subj \"q\"")
        .commit_files("bbb", "s", 3)
        .complete_with("All \u{2713}")
        .save(d);
    });
}

#[test]
fn the_default_start_is_the_fixed_constant_and_an_hour_ago_is_opt_in() {
    // documented difference from Python: no real-clock default
    assert_eq!(cl::default_start(), utc(2026, 3, 4, 11, 0, 0, 0));
    assert_eq!(cx::default_start(), cl::default_start());
    let log = cl::SessionLog::new(sopts().start(cl::an_hour_ago())).prompt("x");
    let ts = log.lines[0]["timestamp"].as_str().unwrap();
    assert!(ts.ends_with('Z') && ts > "2026-03-04T12:00:00Z", "{ts}");
}
