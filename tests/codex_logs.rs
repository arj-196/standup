//! The Codex dialect (ADR 0001 § two dialects, one reading) — the Rust port of
//! `tests/test_codex_logs.py`.
//!
//! `codex_logs` is the one module that knows a rollout's schema; everything
//! above it holds the typed reading `logs` defines and cannot tell a Codex
//! Session from a Claude Code one. These tests pin the schema facts that
//! dialect hides — the model on a different line from the usage, cwd-relative
//! patch paths, cached input counted inside `input_tokens`, injected user
//! items, the fork-suffixed file name.
//!
//! The Python cases that read a Codex Session through a view (`universe`,
//! `watchstream`, `cli`, `cost`, `transcript`) are `#[ignore]` placeholders
//! under their Python names until those modules are ported. The reader-level
//! half of the Watch cases is pinned below them, and `the_reader_matches_python_
//! line_by_line` pins every reader method on an edge-case rollout against
//! values read off CPython 3.14.
//!
//! Everything runs over temp rollouts under a temp `~/.codex` (`FakeHome`): no
//! real `~/.codex`, no Derived Cache unless a test is about it.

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

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use chrono::Utc;
use serde_json::{json, Value};
use standup::cache::{self, DerivedCache, NullCache};
use standup::codex_logs;
use standup::logs::{self, LineReader, Roots};
use standup::rates;
use standup::termout::Style;
use standup::transcript;
use standup::{cost, universe};

use codex_sessions::{fixture_codex_session, CodexLog, CodexOpts, TurnOpts, MODEL};
use home::FakeHome;

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * b.abs().max(1e-12)
}

fn log_objects(log: &Path) -> Vec<logs::JsonObject> {
    let text = fs::read_to_string(log).unwrap();
    text.lines().map(|l| logs::json_object(l).unwrap()).collect()
}

// --- the reading ------------------------------------------------------------

/// `logs::parse_log` dispatches by the file's shape and comes back with a
/// `ParsedLog`: the Session tagged `codex`, its cwd and branch from
/// `session_meta`, its edits, prompts and turns.
#[test]
fn a_rollout_is_read_into_the_same_typed_reading_a_claude_log_is() {
    let home = FakeHome::new();
    let log = fixture_codex_session("/tmp/tt").save(&home.codex_dir());

    let parsed = logs::parse_log(&log);

    assert_eq!(logs::dialect_of(&log).name, "codex");
    assert_eq!(parsed.session.agent, "codex");
    assert_eq!(parsed.session.session_id, "01a00000-0000-7000-8000-000000000001");
    assert_eq!(parsed.session.cwd.as_deref(), Some("/tmp/tt"));
    assert_eq!(parsed.session.branches.iter().collect::<Vec<_>>(), ["main"]);
    assert_eq!(parsed.prompts.iter().map(|p| p.text.as_str()).collect::<Vec<_>>(), ["teach the inbox to read a rollout"]);
    assert_eq!(parsed.session.commit_hashes.keys().collect::<Vec<_>>(), ["abc1234"]);
    let mut edited: Vec<&str> = parsed.session.edited_files.keys().map(String::as_str).collect();
    edited.sort();
    assert_eq!(edited, ["/tmp/tt/alpha.py", "/tmp/tt/beta.py"]);
    assert!(parsed.turns.len() == 4 && parsed.totals().unpriced_turns == 0);
}

/// The patch format is cwd-relative by definition, so joining is reading the
/// format; each `@@` section is one block under the call's one tool id, and an
/// added file is a block with nothing taken out.
#[test]
fn apply_patch_hunks_are_edit_blocks_with_paths_joined_to_the_cwd() {
    let home = FakeHome::new();
    let log = CodexLog::new(CodexOpts::new().cwd("/tmp/tt"))
        .prompt("edit two things")
        .patch_hunks("src/alpha.py", &[("x = 1", "x = 2"), ("y = 1", "y = 2")])
        .add_file("/tmp/tt/beta.py", "print('two')\n")
        .save(&home.codex_dir());

    let edits = logs::parse_log(&log).edits;

    let got: Vec<(&str, &str, &str, &str)> =
        edits.iter().map(|e| (e.tool.as_str(), e.path.as_str(), e.new.as_str(), e.old.as_str())).collect();
    assert_eq!(
        got,
        [
            ("apply_patch", "/tmp/tt/src/alpha.py", "x = 2", "x = 1"),
            ("apply_patch", "/tmp/tt/src/alpha.py", "y = 2", "y = 1"),
            ("apply_patch", "/tmp/tt/beta.py", "print('two')", ""),
        ]
    );
    assert_eq!(edits[0].tool_id, edits[1].tool_id);
    assert_ne!(edits[0].tool_id, edits[2].tool_id);
}

#[test]
fn a_deleted_file_is_a_path_only_block() {
    let hunks = codex_logs::parse_patch("*** Begin Patch\n*** Delete File: gone.py\n*** End Patch", Some("/tmp/tt"));
    assert_eq!(hunks, [("/tmp/tt/gone.py".to_string(), String::new(), String::new(), true)]);
}

/// Codex splices its own items into the user's side — an environment block,
/// the plugin list, AGENTS.md instructions, an attachment's closing tag — and
/// none of that is what you typed.
#[test]
fn injected_user_items_are_not_prompts() {
    let home = FakeHome::new();
    let log = CodexLog::new(CodexOpts::new().cwd("/tmp/tt"))
        .environment()
        .prompt_with(
            "fix the thing",
            &[
                "<recommended_plugins>\nHere is a list\u{2026}\n</recommended_plugins>",
                "# AGENTS.md instructions for /tmp/tt\n\n- be nice",
                "\n# Files mentioned by the user:\n\n## shot.png: /tmp/shot.png",
                "<image name=[Image #1] path=\"/tmp/shot.png\">",
                "</image>",
            ],
        )
        .save(&home.codex_dir());

    let parsed = logs::parse_log(&log);

    assert_eq!(parsed.prompts.iter().map(|p| p.text.as_str()).collect::<Vec<_>>(), ["fix the thing"]);
    assert_eq!(parsed.session.title(), "fix the thing");
}

#[test]
fn the_title_is_the_first_prompt_because_the_last_is_usually_y() {
    let home = FakeHome::new();
    let log = CodexLog::new(CodexOpts::new().cwd("/tmp/tt"))
        .prompt("build the exporter")
        .turn("shall I?")
        .prompt("y")
        .save(&home.codex_dir());
    let s = logs::parse_log(&log).session;
    assert_eq!(
        (s.first_prompt.as_deref(), s.last_prompt.as_deref(), s.title().as_str()),
        (Some("build the exporter"), Some("y"), "build the exporter")
    );
}

#[test]
fn an_aborted_turn_is_an_interrupt_and_never_a_prompt() {
    let home = FakeHome::new();
    let log = CodexLog::new(CodexOpts::new().cwd("/tmp/tt"))
        .prompt("run it")
        .shell("sleep 600")
        .aborted()
        .prompt_with("stop", &["<turn_aborted>\nThe user interrupted the previous turn.\n</turn_aborted>"])
        .save(&home.codex_dir());
    let reader = logs::reader(&log);
    let aborted = log_objects(&log).into_iter().filter(|o| reader.is_interrupt(o)).count();
    assert_eq!(aborted, 1);
    assert_eq!(logs::parse_log(&log).prompts.iter().map(|p| p.text.as_str()).collect::<Vec<_>>(), ["run it", "stop"]);
}

/// `input_tokens` includes the cached share in Codex's counts, and the usage
/// line names no model — an earlier `turn_context` did (ADR 0002 § Codex
/// usage). The Rate Card then prices the turn as it prices any other.
#[test]
fn usage_reads_the_uncached_input_and_the_model_from_the_turn_context() {
    let home = FakeHome::new();
    let log = CodexLog::new(CodexOpts::new().cwd("/tmp/tt"))
        .prompt("price me")
        .turn_with(
            "ok",
            TurnOpts::new().model("gpt-5.4").usage(json!({
                "input_tokens": 30_000, "cached_input_tokens": 20_000,
                "cache_write_input_tokens": 0, "output_tokens": 400,
                "reasoning_output_tokens": 100, "total_tokens": 30_400})),
        )
        .save(&home.codex_dir());

    let turns = logs::parse_log(&log).turns;
    let [turn] = turns.as_slice() else { panic!("one turn, got {}", turns.len()) };

    assert_eq!(
        (turn.model.as_deref(), turn.input_tokens, turn.cache_read_tokens, turn.output_tokens),
        (Some("gpt-5.4"), 10_000, 20_000, 400)
    );
    let expected = (10_000.0 * 2.5 + 20_000.0 * 2.5 * rates::CACHE_READ + 400.0 * 15.0) / 1e6;
    assert!(approx(turn.cost().unwrap(), expected), "{:?} vs {expected}", turn.cost());
}

#[test]
fn a_model_the_rate_card_lacks_is_unpriced_never_zero() {
    let home = FakeHome::new();
    let log = CodexLog::new(CodexOpts::new().cwd("/tmp/tt").model("gpt-9-nova"))
        .prompt("hi")
        .turn("hello")
        .save(&home.codex_dir());
    let totals = logs::parse_log(&log).totals();
    assert_eq!((totals.turns, totals.unpriced_turns, totals.cost), (0, 1, 0.0));
}

/// `thread_source` `guardian_review` / `subagent` are Codex reading your
/// session, not you: no cwd, so the scan drops the rollout.
#[test]
fn a_review_thread_is_no_session() {
    let home = FakeHome::new();
    let codex_dir = home.codex_dir();
    CodexLog::new(CodexOpts::new().cwd("/tmp/tt").thread_source("guardian_review"))
        .prompt("review this")
        .turn("looks fine")
        .save(&codex_dir);
    CodexLog::new(CodexOpts::new().cwd("/tmp/tt").session_id("01a00000-0000-7000-8000-000000000002"))
        .prompt("a real one")
        .save(&codex_dir);

    let mut null = NullCache;
    let sessions = logs::scan_sessions(&Roots { claude: None, codex: Some(codex_dir) }, &mut null);

    let last: Vec<char> = sessions.iter().map(|s| s.session_id.chars().last().unwrap()).collect();
    assert_eq!(last, ['2']);
}

/// A resumed thread writes `rollout-<ts>-<parent>_<own>.jsonl` with the
/// parent's id inside; the Session Handle is the file's own, so two files
/// never answer to one handle. (The `transcript::resolve_handle` half of the
/// Python case is the test below.)
#[test]
fn a_forked_rollout_takes_its_own_id_from_the_file_name() {
    let home = FakeHome::new();
    let codex_dir = home.codex_dir();
    let parent = CodexLog::new(CodexOpts::new().cwd("/tmp/tt").session_id("01a00000-0000-7000-8000-00000000aaaa"));
    let parent = parent.prompt("start");
    parent.save(&codex_dir);
    let fork = CodexLog::new(
        CodexOpts::new()
            .cwd("/tmp/tt")
            .session_id("01a00000-0000-7000-8000-00000000bbbb")
            .forked_from(parent.session_id.clone()),
    )
    .prompt("continue");
    fork.save(&codex_dir);

    let roots = Roots { claude: None, codex: Some(codex_dir) };
    let mut ids: Vec<String> = roots.session_logs().iter().map(|p| logs::session_id_of(p)).collect();
    ids.sort();

    assert_eq!(ids, [parent.session_id.clone(), fork.session_id.clone()]);
    assert!(fork.file_name().contains(&format!("{}_{}", parent.session_id, fork.session_id)));
}

/// The `transcript::resolve_handle` half: a handle the fork's own id answers
/// to resolves to the fork's file, never the parent's.
#[test]
fn a_forked_rollout_takes_its_own_id_from_the_file_name_resolve_handle() {
    let home = FakeHome::new();
    let codex_dir = home.codex_dir();
    let parent = CodexLog::new(CodexOpts::new().cwd("/tmp/tt").session_id("01a00000-0000-7000-8000-00000000aaaa"))
        .prompt("start");
    parent.save(&codex_dir);
    let fork = CodexLog::new(
        CodexOpts::new()
            .cwd("/tmp/tt")
            .session_id("01a00000-0000-7000-8000-00000000bbbb")
            .forked_from(parent.session_id.clone()),
    )
    .prompt("continue");
    fork.save(&codex_dir);

    let roots = Roots { claude: None, codex: Some(codex_dir) };
    let found = transcript::resolve_handle(&roots, "01a00000-0000-7000-8000-00000000bb").unwrap();
    assert_eq!(found.file_name().unwrap().to_string_lossy(), fork.file_name());
}

#[test]
fn archived_rollouts_are_sessions_too() {
    let home = FakeHome::new();
    let log = CodexLog::new(CodexOpts::new().cwd("/tmp/tt")).prompt("old").save_archived(&home.codex_dir());
    assert_eq!(Roots { claude: None, codex: Some(home.codex_dir()) }.session_logs(), [log]);
}

// --- the line reader, as the Watch and the Transcript use it -----------------

/// A WatchStream over the Scan Universe (`WatchStream.discover(u,
/// str(repo.path))`), the fake home's Brief store standing in for `~/.standup`.
fn watch_codex(home: &FakeHome, repo: &repos::ScratchRepo, live_window: Option<chrono::Duration>)
               -> standup::watchstream::WatchStream {
    use standup::watchstream::{WatchOpts, WatchStream};
    let u = universe::open_universe_at(Some(&home.projects_dir()), Some(&home.codex_dir()), &home.cache_path())
        .unwrap();
    let mut opts = WatchOpts::new().briefs(standup::brief::STORE.rooted_at(home.standup_root()));
    if let Some(w) = live_window {
        opts = opts.live_window(w);
    }
    WatchStream::discover(&u, &repo.p(), opts).unwrap()
}

/// `CodexLog(cwd=str(repo.path))`, started an hour ago as Python's default is.
fn codex_in(repo: &repos::ScratchRepo) -> CodexOpts {
    CodexOpts::new().cwd(repo.p()).start(codex_sessions::an_hour_ago())
}

/// `exec_command` is Codex's `Bash`: the Call renders `$ …`, and the result
/// line's `Process exited with code N` is the ✓/✗ (ADR 0004 § Calls). An MCP
/// function carries its server, shortened the way Claude's are.
#[test]
fn the_shell_call_carries_its_command_and_its_exit_status() {
    let (tmp, home) = (repos::Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", repos::RepoOpts::default());
    CodexLog::new(codex_in(&repo))
        .prompt("run the suite")
        .shell("pytest -q")
        .result_with("1 failed", Some(1))
        .call_ns(Some("mcp__notion"), "notion-fetch", vec![("id", json!("abc"))])
        .result_with("{\"ok\": true}", None)
        .save(&home.codex_dir());

    let events = watch_codex(&home, &repo, None).start();

    let calls: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "call")
        .map(|e| (e.tool.clone(), e.command.clone(), e.args.clone()))
        .collect();
    assert_eq!(
        calls,
        [
            (Some("exec_command".to_string()), Some("pytest -q".to_string()), String::new()),
            (Some("notion·notion-fetch".to_string()), None, "abc".to_string()),
        ]
    );
    let verdicts: Vec<_> = events.iter().filter(|e| e.kind == "call_result").map(|e| e.ok).collect();
    assert_eq!(verdicts, [Some(false), Some(true)]);
}

#[test]
fn a_patch_is_a_file_event_in_the_watch() {
    let (tmp, home) = (repos::Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", repos::RepoOpts::default());
    repo.write("alpha.py", "one\n");
    CodexLog::new(codex_in(&repo))
        .prompt("teach alpha to count")
        .patch("alpha.py", "one", "two")
        .save(&home.codex_dir());

    let events = watch_codex(&home, &repo, None).start();

    let prompts: Vec<_> =
        events.iter().filter(|e| e.kind == "prompt").map(|e| (e.kind.clone(), e.message.clone())).collect();
    assert_eq!(prompts, [("prompt".to_string(), "teach alpha to count".to_string())]);
    let files: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "file")
        .map(|e| (e.path.clone().unwrap(), e.added.clone(), e.removed.clone()))
        .collect();
    assert_eq!(files, [("alpha.py".to_string(), "two".to_string(), "one".to_string())]);
}

/// Codex states its edges outright: a shell call is `running`, its result
/// leaves the model `thinking`, `task_complete` settles it
/// (ADR 0004 § the Activity State).
#[test]
fn the_activity_state_reads_codexs_turn_edges() {
    let (tmp, home) = (repos::Scratch::new(), FakeHome::new());
    let repo = tmp.repo("tt", repos::RepoOpts::default());
    let running = CodexLog::new(codex_in(&repo)).prompt("go").shell("pytest -q");
    let thinking = CodexLog::new(codex_in(&repo).session_id("01a00000-0000-7000-8000-000000000002"))
        .prompt("go")
        .shell("pytest -q")
        .result("ok");
    let settled = CodexLog::new(codex_in(&repo).session_id("01a00000-0000-7000-8000-000000000003"))
        .prompt("go")
        .turn("done")
        .complete();
    for log in [&running, &thinking, &settled] {
        log.save(&home.codex_dir());
    }

    let mut ws = watch_codex(&home, &repo, Some(chrono::Duration::days(1)));
    ws.start();
    let verbs: std::collections::BTreeMap<char, Option<String>> = ws
        .tailers
        .keys()
        .map(|sid| (sid.chars().last().unwrap(), ws.session_info(sid).unwrap().activity.map(|a| a.verb)))
        .collect();

    assert_eq!(
        verbs,
        std::collections::BTreeMap::from([
            ('1', Some("running".to_string())),
            ('2', Some("thinking".to_string())),
            ('3', None),
        ])
    );
}

/// The reader half of `the_shell_call_carries_its_command_and_its_exit_status`:
/// `exec_command` is Codex's `Bash` (its command is the `$ …`), the result
/// line's `Process exited with code N` is the ✓/✗, and an MCP function carries
/// its server the way Claude's logs spell one (ADR 0004 § Calls).
#[test]
fn the_reader_reads_the_shell_command_the_mcp_name_and_the_exit_status() {
    let home = FakeHome::new();
    let log = CodexLog::new(CodexOpts::new().cwd("/tmp/tt"))
        .prompt("run the suite")
        .shell("pytest -q")
        .result_with("1 failed", Some(1))
        .call_ns(Some("mcp__notion"), "notion-fetch", vec![("id", json!("abc"))])
        .result_with("{\"ok\": true}", None)
        .save(&home.codex_dir());

    let mut reader = logs::reader(&log);
    let (mut calls, mut verdicts) = (Vec::new(), Vec::new());
    for obj in log_objects(&log) {
        let ts = reader.timestamp(&obj);
        for c in reader.tool_calls_in(&obj, ts) {
            calls.push((c.name.clone(), reader.shell_command(&c), c.input.get("id").cloned()));
        }
        verdicts.extend(reader.tool_results_in(&obj).into_iter().map(|r| r.ok));
    }
    assert_eq!(
        calls,
        [
            ("exec_command".to_string(), Some("pytest -q".to_string()), None),
            ("mcp__notion__notion-fetch".to_string(), None, Some(json!("abc"))),
        ]
    );
    assert_eq!(verdicts, [false, true]);
}

/// The reader half of `the_activity_state_reads_codexs_turn_edges`: a shell
/// call is `running`, its result leaves the model `thinking`, `task_complete`
/// settles it (ADR 0004 § the Activity State) — the last verb a line set.
#[test]
fn the_reader_reads_codexs_turn_edges_as_activity() {
    let home = FakeHome::new();
    let codex_dir = home.codex_dir();
    let running = CodexLog::new(CodexOpts::new()).prompt("go").shell("pytest -q");
    let thinking = CodexLog::new(CodexOpts::new().session_id("01a00000-0000-7000-8000-000000000002"))
        .prompt("go")
        .shell("pytest -q")
        .result("ok");
    let settled = CodexLog::new(CodexOpts::new().session_id("01a00000-0000-7000-8000-000000000003"))
        .prompt("go")
        .turn("done")
        .complete();
    let last_verb = |log: &CodexLog| {
        let path = log.save(&codex_dir);
        let mut reader = logs::reader(&path);
        log_objects(&path).iter().filter_map(|o| reader.activity(o, Utc::now())).last()
    };
    assert_eq!(last_verb(&running), Some("running"));
    assert_eq!(last_verb(&thinking), Some("thinking"));
    assert_eq!(last_verb(&settled), Some(logs::SETTLED));
}

// --- the views, over both agents at once -----------------------------------

/// One Scan Universe from two roots: a Claude Code Session and a Codex one in
/// the same repo both claim their files, and the Codex one wears the `codex`
/// tag where it is named.
#[test]
fn the_inbox_shows_a_codex_session_tagged() {
    let scratch = repos::Scratch::new();
    let home = FakeHome::new();
    let repo = scratch.repo("tt", repos::RepoOpts::default());
    repo.write("alpha.py", "print('one')\n");
    repo.write("beta.py", "print('two')\n");
    repo.commit("Add both");
    repo.write("alpha.py", "print('one, changed')\n");
    repo.write("beta.py", "print('two, changed')\n");
    // both builders' Python default: an hour ago
    sessions::SessionLog::new(sessions::SessionOpts::new().cwd(repo.p()).start(sessions::an_hour_ago()))
        .prompt("claude here")
        .edit(&format!("{}/alpha.py", repo.p()))
        .save(&home.projects_dir());
    CodexLog::new(CodexOpts::new().cwd(repo.p()).start(codex_sessions::an_hour_ago()))
        .prompt("codex here")
        .patch("beta.py", "a", "b")
        .save(&home.codex_dir());

    let env = standup::cli::Env::for_home(home.path());
    let argv: Vec<String> = [
        "--projects-dir",
        &home.projects_dir().to_string_lossy(),
        "--codex-dir",
        &home.codex_dir().to_string_lossy(),
        "tt",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(standup::cli::run(&argv, &env, &mut out, &mut err), 0, "{}", String::from_utf8_lossy(&err));
    let out = String::from_utf8(out).unwrap();

    let claude_line = out.lines().find(|l| l.contains("claude here")).unwrap();
    let codex_line = out.lines().find(|l| l.contains("codex here")).unwrap();
    assert!(codex_line.contains("~ \"codex here\"  codex")); // the tag follows the title
    assert!(!claude_line.split("\"claude here\"").nth(1).unwrap().contains("claude")); // no tag
}

#[test]
fn the_cost_view_prices_both_agents_from_one_rate_card() {
    let home = FakeHome::new();
    let claude = sessions::SessionLog::new(sessions::SessionOpts::new().cwd("/tmp/tt")).prompt("a").turn("b");
    claude.save(&home.projects_dir());
    let codex = fixture_codex_session("/tmp/tt");
    codex.save(&home.codex_dir());

    let roots = Roots { claude: Some(home.projects_dir()), codex: Some(home.codex_dir()) };
    // `cli._EPOCH`: `datetime.min` in UTC, the window of `--since all`
    let costs = cost::scan_session_costs(&roots, chrono::DateTime::<Utc>::MIN_UTC, &mut NullCache);

    let mut agents: Vec<&str> = costs.iter().map(|sc| sc.session.agent.as_str()).collect();
    agents.sort();
    assert_eq!(agents, ["claude", "codex"]);
    let codex_cost = costs.iter().find(|sc| sc.session.agent == "codex").unwrap();
    let expected: f64 = codex
        .usages
        .iter()
        .map(|(m, u)| rates::turn_cost(Some(m), u.as_object().unwrap()).unwrap())
        .sum();
    assert!(approx(codex_cost.cost(), expected));
    assert_eq!(codex_cost.dominant_model(), Some(MODEL));
    assert_eq!(codex_cost.title(), "teach the inbox to read a rollout");
}

/// Prompts, the agent's prose under a `codex` rule, tool one-liners through
/// the shared renderer, and the per-turn cost — with the usage read off the
/// line *after* the response it prices.
#[test]
fn the_transcript_renders_a_codex_session() {
    let home = FakeHome::new();
    let log = CodexLog::new(CodexOpts::new().cwd("/tmp/tt"))
        .prompt("say hi then run ls")
        .turn("Hi.")
        .shell("ls -la")
        .result("total 0")
        .usage()
        .complete()
        .save(&home.codex_dir());

    let briefs = standup::brief::STORE.rooted_at(home.standup_root());
    let text = transcript::render_transcript_in(&log, false, false, true, &Style::new(false), 100, &briefs)
        .unwrap();

    assert!(text.contains("── you") && text.contains("say hi then run ls"));
    assert!(text.contains("── codex") && text.contains("Hi."));
    assert!(text.contains("⏺ exec_command ls -la"));
    assert!(text.contains("$0.")); // priced, from the trailing usage lines
    assert!(!text.contains("total 0")); // a result is never shown
}

#[test]
fn the_digest_labels_the_agent() {
    let home = FakeHome::new();
    let log = CodexLog::new(CodexOpts::new().cwd("/tmp/tt")).prompt("hello").turn("hi there").save(&home.codex_dir());
    let text = transcript::digest(&log, 10_000, 5_000, &HashSet::new(), true);
    assert!(text.contains("USER: hello"));
    assert!(text.contains("] CODEX: hi there"));
}

/// The Derived Cache's liveness enumerates every root (ADR 0001 § the
/// accelerator protocol): a Codex reading is live while its rollout is, and a
/// warm run does not reparse it.
///
/// Python monkeypatches `codex_logs.parse_log` to raise; Rust cannot, so the
/// warm read is proven another way: the rollout's bytes are replaced by a
/// same-size blank file with the original mtime restored, which a reparse
/// would read as an empty Session.
#[test]
fn a_codex_row_survives_the_prune_and_is_served_warm() {
    let home = FakeHome::new();
    let log = fixture_codex_session("/tmp/tt").save(&home.codex_dir());
    let roots = Roots { claude: None, codex: Some(home.codex_dir()) };

    let mut c: Box<dyn DerivedCache> = cache::open_cache_at(&home.cache_path());
    assert!(!c.is_null());
    let cold = logs::read_log(&log, c.as_mut());
    logs::scan_sessions(&roots, c.as_mut()); // the sweep is where prune is asked
    c.flush();

    let mtime = fs::metadata(&log).unwrap().modified().unwrap();
    let size = fs::metadata(&log).unwrap().len() as usize;
    fs::write(&log, " ".repeat(size)).unwrap();
    fs::File::options().write(true).open(&log).unwrap().set_modified(mtime).unwrap();
    assert!(logs::parse_log(&log).session.first_prompt.is_none(), "a reparse would see nothing");

    let mut c2 = cache::open_cache_at(&home.cache_path());
    let warm = logs::read_log(&log, c2.as_mut());
    assert_eq!(warm.session.title(), cold.session.title());
    assert_eq!(
        warm.edits.iter().map(|e| &e.path).collect::<Vec<_>>(),
        cold.edits.iter().map(|e| &e.path).collect::<Vec<_>>()
    );
    assert!(approx(warm.totals().cost, cold.totals().cost));
}

#[test]
fn a_universe_with_only_a_codex_root_opens() {
    let home = FakeHome::new();
    fixture_codex_session("/tmp/tt").save(&home.codex_dir());
    let u = universe::open_universe_at(
        Some(&home.path().join("no-claude")),
        Some(&home.codex_dir()),
        &home.cache_path(),
    )
    .unwrap();
    assert_eq!(u.sessions().iter().map(|s| s.agent.as_str()).collect::<Vec<_>>(), ["codex"]);
}

#[test]
fn no_root_at_all_is_one_named_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let err = universe::open_universe_at(
        Some(&tmp.path().join("nowhere")),
        Some(&tmp.path().join("nor-here")),
        &tmp.path().join("cache.db"),
    )
    .err()
    .expect("no root at all must fail");
    assert!(err.0.contains("no Claude Code logs found") && err.0.contains("Codex"), "{err}");
}

// --- extra: parity with CPython on an edge-case rollout ---------------------

/// A hand-built rollout that leans on every corner of the reader: injected
/// items by tag (a `\w` that is `²`) and by header, Python's `\x1c` and U+2003
/// whitespace, an argv shell `command` holding non-strings, a namespaced MCP
/// call with unparseable arguments, a JSON exit code beside `Script failed`,
/// a patch with `..`, Move, Delete, Add, `\r\n` and U+2028 line breaks, the
/// `thread_settings_applied` model switch, a usage line with no ordinal and a
/// null cached count, reasoning, prose, and dict/array `arguments`.
const EDGE_ROLLOUT: &str = r##"{"timestamp": "2026-03-04T11:00:01.000Z", "ordinal": 0, "type": "session_meta", "payload": {"cwd": "/w/r", "thread_source": "user", "git": {"branch": "feat"}}}
{"timestamp": "2026-03-04T11:00:02.000Z", "ordinal": 1, "type": "turn_context", "payload": {"model": "gpt-5.4", "cwd": "/other"}}
{"timestamp": "2026-03-04T11:00:03.000Z", "ordinal": 2, "type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "  <skill>\nx</skill>"}, {"type": "input_text", "text": "\u001c hello  "}, {"type": "input_text", "text": "# Chrome tabs: a"}, {"type": "input_text", "text": "<b²-x>"}, {"type": "input_text", "text": "second"}]}}
{"timestamp": "2026-03-04T11:00:04.000Z", "ordinal": 3, "type": "response_item", "payload": {"type": "function_call", "name": "shell", "arguments": "{\"command\": [\"ls\", \"a b\", 3, true, null, 1.5, \"it's\"]}", "call_id": "c1", "internal_chat_message_metadata_passthrough": {"turn_id": "T1"}}}
{"timestamp": "2026-03-04T11:00:05.000Z", "ordinal": 4, "type": "response_item", "payload": {"type": "function_call_output", "call_id": "c1", "output": [{"type": "input_text", "text": "EXIT CODE: 2"}, {"text": "x"}]}}
{"timestamp": "2026-03-04T11:00:06.000Z", "ordinal": 5, "type": "response_item", "payload": {"type": "function_call", "name": "fetch", "namespace": "srv", "arguments": "not json", "call_id": "c2"}}
{"timestamp": "2026-03-04T11:00:07.000Z", "ordinal": 6, "type": "response_item", "payload": {"type": "custom_tool_call_output", "call_id": "c2", "output": "{\"exit_code\": 0}\n[main (root-commit) abcdef1] x\nScript failed"}}
{"timestamp": "2026-03-04T11:00:08.000Z", "ordinal": 7, "type": "response_item", "payload": {"type": "custom_tool_call", "name": "apply_patch", "call_id": "c3", "input": "*** Begin Patch\n*** Update File:  ../x/a.py \n@@ ctx\n context\n-old1\n+new1\n@@\n+new2\n*** Move to: b.py\n*** Delete File: /abs/gone.py\n@@\n+ignored\n*** Add File: n.txt\r\n+l1 +l2\n*** End Patch\n+after"}}
{"timestamp": "2026-03-04T11:00:09.000Z", "ordinal": 8, "type": "response_item", "payload": {"type": "web_search_call", "id": "ws1", "action": {"query": "q"}}}
{"timestamp": "2026-03-04T11:00:10.000Z", "ordinal": 9, "type": "response_item", "payload": {"type": "tool_search_call", "id": "ts1", "arguments": {"q": "x"}}}
{"timestamp": "2026-03-04T11:00:11.000Z", "ordinal": 10, "type": "event_msg", "payload": {"type": "thread_settings_applied", "thread_settings": {"model": "gpt-5.5"}}}
{"timestamp": "2026-03-04T11:00:12.000Z", "ordinal": 11, "type": "event_msg", "payload": {"type": "token_count", "info": {"last_token_usage": {"input_tokens": 10, "cached_input_tokens": 50, "output_tokens": 3, "cache_write_input_tokens": 7}}}}
{"timestamp": "2026-03-04T11:00:13.000Z", "type": "event_msg", "payload": {"type": "token_count", "info": {"last_token_usage": {"input_tokens": 100, "cached_input_tokens": null}}}}
{"timestamp": "2026-03-04T11:00:14.000Z", "ordinal": 13, "type": "response_item", "payload": {"type": "reasoning", "summary": [{"text": "  "}, {"type": "summary_text", "text": "**Plan**"}]}}
{"timestamp": "2026-03-04T11:00:15.000Z", "ordinal": 14, "type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": " hi "}, {"type": "output_text", "text": " "}, {"type": "input_text", "text": "no"}]}}
{"timestamp": "2026-03-04T11:00:16.000Z", "ordinal": 15, "type": "response_item", "payload": {"type": "function_call", "name": "view_image", "arguments": {"path": "/p"}, "call_id": "c4"}}
{"timestamp": "2026-03-04T11:00:17.000Z", "ordinal": 16, "type": "response_item", "payload": {"type": "function_call", "name": "exec_command", "arguments": "[1,2]", "call_id": "c5"}}
{"timestamp": "2026-03-04T11:00:18.000Z", "ordinal": 17, "type": "event_msg", "payload": {"type": "task_complete"}}
"##;

/// What CPython 3.14 answered for each line of [`EDGE_ROLLOUT`], one reader
/// fed the file in order (`timestamp`, then every other method).
const EDGE_EXPECTED: &str = r##"[
{"prompt": null, "calls": [], "edits": [], "shell": [], "results": [], "shas": [], "usage": null, "parts": [], "activity": null, "interrupt": false, "hint": false},
{"prompt": null, "calls": [], "edits": [], "shell": [], "results": [], "shas": [], "usage": null, "parts": [], "activity": null, "interrupt": false, "hint": false},
{"prompt": "hello\nsecond", "calls": [], "edits": [], "shell": [], "results": [], "shas": [], "usage": null, "parts": [], "activity": "thinking", "interrupt": false, "hint": false},
{"prompt": null, "calls": [["shell", {"command": ["ls", "a b", 3, true, null, 1.5, "it's"]}, "c1", "T1"]], "edits": [], "shell": ["ls 'a b' 3 True None 1.5 'it'\"'\"'s'"], "results": [], "shas": [], "usage": null, "parts": [["call", "", "shell"]], "activity": "running", "interrupt": false, "hint": true},
{"prompt": null, "calls": [], "edits": [], "shell": [], "results": [["c1", false]], "shas": [], "usage": null, "parts": [], "activity": "thinking", "interrupt": false, "hint": false},
{"prompt": null, "calls": [["mcp__srv__fetch", {"arguments": "not json"}, "c2", ""]], "edits": [], "shell": [null], "results": [], "shas": [], "usage": null, "parts": [["call", "", "mcp__srv__fetch"]], "activity": "acting", "interrupt": false, "hint": true},
{"prompt": null, "calls": [], "edits": [], "shell": [], "results": [["c2", true]], "shas": ["abcdef1"], "usage": null, "parts": [], "activity": "thinking", "interrupt": false, "hint": false},
{"prompt": null, "calls": [["apply_patch", {"patch": "*** Begin Patch\n*** Update File:  ../x/a.py \n@@ ctx\n context\n-old1\n+new1\n@@\n+new2\n*** Move to: b.py\n*** Delete File: /abs/gone.py\n@@\n+ignored\n*** Add File: n.txt\r\n+l1 +l2\n*** End Patch\n+after"}, "c3", ""]], "edits": [["/w/x/a.py", "new1", "old1", false, "c3"], ["/w/x/a.py", "new2", "", false, "c3"], ["/abs/gone.py", "", "", true, "c3"], ["/w/r/n.txt", "l1\nl2", "", false, "c3"]], "shell": [null], "results": [], "shas": [], "usage": null, "parts": [["call", "", "apply_patch"]], "activity": "writing", "interrupt": false, "hint": true},
{"prompt": null, "calls": [["web_search", {"query": "q"}, "ws1", ""]], "edits": [], "shell": [null], "results": [], "shas": [], "usage": null, "parts": [["call", "", "web_search"]], "activity": "reading", "interrupt": false, "hint": true},
{"prompt": null, "calls": [["tool_search", {"q": "x"}, "ts1", ""]], "edits": [], "shell": [null], "results": [], "shas": [], "usage": null, "parts": [["call", "", "tool_search"]], "activity": "reading", "interrupt": false, "hint": false},
{"prompt": null, "calls": [], "edits": [], "shell": [], "results": [], "shas": [], "usage": null, "parts": [], "activity": null, "interrupt": false, "hint": false},
{"prompt": null, "calls": [], "edits": [], "shell": [], "results": [], "shas": [], "usage": ["gpt-5.5", "11@2026-03-04T11:00:12.000Z", 0, 3, 50, 7], "parts": [], "activity": null, "interrupt": false, "hint": true},
{"prompt": null, "calls": [], "edits": [], "shell": [], "results": [], "shas": [], "usage": ["gpt-5.5", "@2026-03-04T11:00:13.000Z", 100, 0, 0, 0], "parts": [], "activity": null, "interrupt": false, "hint": true},
{"prompt": null, "calls": [], "edits": [], "shell": [], "results": [], "shas": [], "usage": null, "parts": [["thinking", "**Plan**", null]], "activity": null, "interrupt": false, "hint": false},
{"prompt": null, "calls": [], "edits": [], "shell": [], "results": [], "shas": [], "usage": null, "parts": [["text", " hi ", null]], "activity": null, "interrupt": false, "hint": false},
{"prompt": null, "calls": [["view_image", {"path": "/p"}, "c4", ""]], "edits": [], "shell": [null], "results": [], "shas": [], "usage": null, "parts": [["call", "", "view_image"]], "activity": "reading", "interrupt": false, "hint": true},
{"prompt": null, "calls": [["exec_command", {"arguments": "[1,2]"}, "c5", ""]], "edits": [], "shell": [null], "results": [], "shas": [], "usage": null, "parts": [["call", "", "exec_command"]], "activity": "running", "interrupt": false, "hint": true},
{"prompt": null, "calls": [], "edits": [], "shell": [], "results": [], "shas": [], "usage": null, "parts": [], "activity": "settled", "interrupt": false, "hint": false}
]"##;

fn edge_rollout(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("rollout-2026-03-04T11-00-00-aaa_bbb.jsonl");
    fs::write(&path, EDGE_ROLLOUT).unwrap();
    path
}

#[test]
fn the_reader_matches_python_line_by_line() {
    let tmp = tempfile::tempdir().unwrap();
    let path = edge_rollout(tmp.path());
    let mut r = codex_logs::Reader::new(&path);
    let mut rows = Vec::new();
    for line in EDGE_ROLLOUT.lines() {
        let o = logs::json_object(line).unwrap();
        let ts = r.timestamp(&o);
        let calls = r.tool_calls_in(&o, ts);
        let prompt = r.prompt_in(&o, None);
        let usage = r.turn_usage(&o, ts);
        let parts = r.assistant_parts(&o);
        let activity = r.activity(&o, Utc::now());
        rows.push(json!({
            "prompt": prompt.map(|p| p.text),
            "calls": calls.iter().map(|c| json!([c.name, c.input, c.tool_id, c.turn_uuid])).collect::<Vec<_>>(),
            "edits": calls.iter().flat_map(|c| r.edits_of(c))
                .map(|e| json!([e.path, e.new, e.old, e.path_only, e.tool_id])).collect::<Vec<_>>(),
            "shell": calls.iter().map(|c| r.shell_command(c)).collect::<Vec<_>>(),
            "results": r.tool_results_in(&o).iter().map(|x| json!([x.tool_id, x.ok])).collect::<Vec<_>>(),
            "shas": r.commit_shas_in(&o),
            "usage": usage.map(|u| json!([u.model, u.turn_uuid, u.input_tokens, u.output_tokens,
                                          u.cache_read_tokens, u.cache_write_5m_tokens])),
            "parts": parts.iter().map(|p| json!([p.kind, p.text, p.call.as_ref().map(|c| c.name.clone())]))
                .collect::<Vec<_>>(),
            "activity": activity,
            "interrupt": r.is_interrupt(&o),
            "hint": r.hint(line),
        }));
    }
    let expected: Value = serde_json::from_str(EDGE_EXPECTED).unwrap();
    let expected = expected.as_array().unwrap();
    assert_eq!(rows.len(), expected.len());
    for (i, (got, want)) in rows.iter().zip(expected).enumerate() {
        assert_eq!(got, want, "line {i}");
    }
}

/// The whole-file reading of [`EDGE_ROLLOUT`], and the module-level helpers,
/// as CPython answered them.
#[test]
fn the_file_level_reading_matches_python() {
    let tmp = tempfile::tempdir().unwrap();
    let path = edge_rollout(tmp.path());
    let pl = codex_logs::parse_log(&path);
    let s = &pl.session;
    assert_eq!(s.cwd.as_deref(), Some("/w/r"));
    assert_eq!(s.branches.iter().collect::<Vec<_>>(), ["feat"]);
    assert_eq!((s.first_prompt.as_deref(), s.last_prompt.as_deref()), (Some("hello\nsecond"), Some("hello\nsecond")));
    assert_eq!(s.commit_hashes.keys().collect::<Vec<_>>(), ["abcdef1"]);
    assert_eq!(s.edited_files.keys().collect::<Vec<_>>(), ["/w/x/a.py", "/abs/gone.py", "/w/r/n.txt"]);
    assert_eq!(codex_logs::peek_cwd(&path).as_deref(), Some("/w/r"));
    assert_eq!(codex_logs::session_id_of(&path), "bbb");
    assert_eq!(codex_logs::cache_id(&path), "rollout-2026-03-04T11-00-00-aaa_bbb");
}

/// `peek_cwd` reads only the head: a `session_meta` past the fifth line is
/// not seen, and an internal thread has no cwd to give.
#[test]
fn peek_cwd_reads_the_head_and_skips_internal_threads() {
    let tmp = tempfile::tempdir().unwrap();
    let meta = |src: &str| {
        format!(r#"{{"type": "session_meta", "payload": {{"cwd": "/w", "thread_source": "{src}"}}}}"#)
    };
    let write = |name: &str, lines: &[String]| {
        let p = tmp.path().join(name);
        fs::write(&p, lines.join("\r\n")).unwrap();
        p
    };
    let late = write("late.jsonl", &[vec!["junk".to_string(); 5], vec![meta("user")]].concat());
    let fifth = write("fifth.jsonl", &[vec!["{}".to_string(); 4], vec![meta("user")]].concat());
    let review = write("review.jsonl", &[meta("guardian_review")]);
    assert_eq!(codex_logs::peek_cwd(&late), None);
    assert_eq!(codex_logs::peek_cwd(&fifth).as_deref(), Some("/w"));
    assert_eq!(codex_logs::peek_cwd(&review), None);
    assert_eq!(codex_logs::peek_cwd(&tmp.path().join("missing.jsonl")), None);
}

/// A name that is not a rollout's falls back to the stem, as Claude's do.
#[test]
fn a_non_rollout_name_falls_back_to_the_stem() {
    assert_eq!(codex_logs::session_id_of(Path::new("/x/abc.jsonl")), "abc");
    assert_eq!(codex_logs::session_id_of(Path::new("/x/rollout-2026-01-01T10-00-00-p_q_r.jsonl")), "r");
    assert_eq!(codex_logs::act_verb("apply_patch"), "writing");
    assert_eq!(codex_logs::act_verb("anything"), logs::ACTING);
    assert_eq!(MODEL, "gpt-5.4");
}
