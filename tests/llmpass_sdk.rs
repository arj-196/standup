//! The Agent SDK transport, spoken over the wire (ADR 0003 § the LLM-pass
//! seam): `llmpass::agent_sdk_with` against a FAKE `claude` — a shell script
//! written into a tempdir per test that records its argv, an env subset, its
//! cwd and every stdin line, then replays a canned stream-json conversation.
//! No test here spawns the real `claude` or touches the network.
//!
//! The captured wire is the referee. The literals marked "Python sent" were
//! captured by driving the real `claude_agent_sdk` 0.2.128 (`query()` exactly
//! as the retired Python build's `llmpass.agent_sdk` called it, `cli_path` pointed at this
//! same script, with the same `pre` and `body` files) on 2026-12-03; every
//! error text asserted here is the text that SDK raised against the same
//! conversation.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use serde_json::json;
use standup::llmpass::{self, agent_sdk_with, Pass, PassError, TransportError, AGENT_SDK_VERSION};
use tempfile::TempDir;

/// The fake `claude`. Control files beside it pick the scenario:
/// `die` (exit with that code right after reading the initialize request),
/// `pre` (lines sent before the initialize answer; `RID` becomes the request
/// id), `noinit` (never answer it), `delay`, `body` (sent once stdin is
/// closed), `stderr`, `sleep` (exec `sleep`, keeping the pid), `code`.
/// `-v` answers the Python SDK's version probe, which Rust skips.
const FAKE: &str = r#"#!/bin/sh
d=$(dirname "$0")
if [ "$1" = "-v" ]; then echo "2.1.0 (Claude Code)"; exit 0; fi
echo $$ > "$d/pid"
for a in "$@"; do printf '%s\n' "$a"; done > "$d/argv"
pwd -P > "$d/cwd"
for v in CLAUDECODE CLAUDE_CODE_ENTRYPOINT CLAUDE_AGENT_SDK_VERSION PWD; do
  if eval "[ -n \"\${$v+x}\" ]"; then eval "printf '%s=%s\n' $v \"\$$v\""; else printf '%s unset\n' $v; fi
done > "$d/env"
IFS= read -r init
printf '%s\n' "$init" > "$d/stdin"
[ -f "$d/die" ] && exit "$(cat "$d/die")"
rid=$(printf '%s\n' "$init" | sed -n 's/.*"request_id": "\([^"]*\)".*/\1/p')
[ -f "$d/pre" ] && sed "s/RID/$rid/" "$d/pre"
[ -f "$d/noinit" ] || printf '{"type": "control_response", "response": {"subtype": "success", "request_id": "%s", "response": {}}}\n' "$rid"
while IFS= read -r line; do printf '%s\n' "$line" >> "$d/stdin"; done
echo eof > "$d/eof"
[ -f "$d/delay" ] && sleep "$(cat "$d/delay")"
[ -f "$d/body" ] && cat "$d/body"
[ -f "$d/stderr" ] && cat "$d/stderr" >&2
[ -f "$d/sleep" ] && exec sleep "$(cat "$d/sleep")"
exit "$(cat "$d/code" 2>/dev/null || echo 0)"
"#;

/// The conversation's success result, Python-literal shaped.
fn ok(result: &str, usage: &str) -> String {
    format!(
        "{{\"type\": \"result\", \"subtype\": \"success\", \"duration_ms\": 1, \"duration_api_ms\": 1, \
         \"is_error\": false, \"num_turns\": 1, \"session_id\": \"s1\", \"result\": {result}, \"usage\": {usage}}}\n"
    )
}

/// The parent environment the SDK must scrub or override: set once, before
/// any test spawns anything (every test calls this first).
fn setup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("CLAUDECODE", "1");
        std::env::set_var("CLAUDE_CODE_ENTRYPOINT", "cli");
        std::env::set_var("CLAUDE_AGENT_SDK_VERSION", "9.9.9");
        std::env::remove_var("CLAUDE_CODE_STREAM_CLOSE_TIMEOUT");
    });
}

struct Fake {
    dir: TempDir,
}

impl Fake {
    fn new() -> Self {
        setup();
        let dir = TempDir::new().unwrap();
        let program = dir.path().join("claude");
        fs::write(&program, FAKE).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        Fake { dir }
    }

    fn with(self, name: &str, content: &str) -> Self {
        fs::write(self.dir.path().join(name), content).unwrap();
        self
    }

    fn program(&self) -> PathBuf {
        self.dir.path().join("claude")
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    fn lines(&self, name: &str) -> Vec<String> {
        self.read(name).lines().map(String::from).collect()
    }

    fn run(&self, p: &Pass) -> Result<llmpass::Result, TransportError> {
        agent_sdk_with(self.program().as_os_str(), p)
    }

    /// The same call through the seam, as `run_all` makes it.
    fn run_guarded(&self, p: &Pass) -> Result<llmpass::Result, PassError> {
        let t = |p: &Pass| agent_sdk_with(self.program().as_os_str(), p);
        llmpass::run(p, Some(&t))
    }
}

fn pass_() -> Pass {
    Pass { timeout: 20.0, ..Pass::new("loop-expert", "claude-sonnet-4-5", "p") }
}

fn other(e: TransportError) -> String {
    match e {
        TransportError::Other(s) => s,
        e => panic!("expected TransportError::Other, got {e:?}"),
    }
}

/// The request id is `req_1_` plus `os.urandom(4).hex()`; everything else on
/// the line is fixed.
fn normalise_request_id(line: &str) -> String {
    let start = line.find("\"req_1_").expect("a request id") + 1;
    let id = &line[start..start + 14];
    assert!(id[6..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "{id}");
    line.replacen(id, "req_1_XXXXXXXX", 1)
}

const HAPPY_PRE: &str = r#"{"type": "control_request", "request_id": "cli_1", "request": {"subtype": "can_use_tool", "tool_name": "Read", "input": {}}}
{"type": "control_request", "request_id": "cli_2", "request": {"subtype": "mcp_message", "server_name": "x", "message": {"id": 7, "method": "tools/list"}}}
{"type": "control_request", "request_id": "cli_3", "request": {"subtype": "hook_callback", "callback_id": "hook_0"}}
{"type": "control_request", "request_id": "cli_4", "request": {"subtype": "bogus"}}
"#;

const HAPPY_BODY: &str = r#"{"type": "system", "subtype": "init", "session_id": "s1"}
not json garbage
{"type": "assistant", "message": {"model": "m", "content": [{"type": "text", "text": "hi"}]}, "session_id": "s1"}
{"type": "control_request", "request_id": "cli_9", "request": {"subtype": "can_use_tool", "tool_name": "Read", "input": {}}}
{"type": "result", "subtype": "success", "duration_ms": 1, "duration_api_ms": 1, "is_error": false, "num_turns": 1, "session_id": "s1", "result": "the answer", "usage": {"input_tokens": 3, "output_tokens": 5}}
"#;

/// The whole wire, against what the Python SDK sent to the same script:
/// argv, the environment it adds and removes, the cwd, and every stdin line in
/// order — the initialize request, the SDK's refusals of the four control
/// requests that arrived before the handshake was answered, then the prompt.
/// The control request that arrives after stdin is closed gets no answer, the
/// garbage stdout line is skipped, and the fake only emits the result after
/// reading stdin to EOF — so stdin is closed before the result, not after it.
#[test]
fn the_wire_is_the_python_sdks_to_the_byte() {
    let wd = TempDir::new().unwrap();
    let fake = Fake::new().with("pre", HAPPY_PRE).with("body", HAPPY_BODY);
    // canonical, so the fake's `sh` does not rewrite PWD (macOS /var → /private/var)
    let cwd = fs::canonicalize(wd.path()).unwrap().to_str().unwrap().to_string();
    let p = Pass {
        prompt: "h\u{e9}llo \"q\" \u{2603} \u{1F600}\ttab\u{7f}".into(),
        context: "EVID".into(),
        cwd: Some(cwd.clone()),
        ..pass_()
    };

    let res = fake.run(&p).unwrap();

    assert_eq!(res.text, "the answer");
    assert_eq!(res.usage, Some(json!({"input_tokens": 3, "output_tokens": 5}).as_object().unwrap().clone()));
    assert_eq!((res.label.as_str(), res.model.as_str()), ("loop-expert", "claude-sonnet-4-5"));

    // Python sent (argv[0] is the program itself, not recorded):
    let python_argv = [
        "--output-format", "stream-json", "--verbose", "--system-prompt", "", "--max-turns", "1",
        "--model", "claude-sonnet-4-5", "--setting-sources=", "--input-format", "stream-json",
    ];
    assert_eq!(fake.lines("argv"), python_argv);
    // FINDING pinned: allowed_tools=[] puts no tool flag on the command line.
    assert!(!fake.read("argv").contains("--tools") && !fake.read("argv").contains("--allowedTools"));

    assert_eq!(fake.read("cwd").trim_end(), cwd);
    // Python sent: CLAUDECODE removed, the entrypoint and version overridden,
    // PWD set to the cwd as given
    assert_eq!(
        fake.lines("env"),
        [
            "CLAUDECODE unset".to_string(),
            "CLAUDE_CODE_ENTRYPOINT=sdk-py".into(),
            format!("CLAUDE_AGENT_SDK_VERSION={AGENT_SDK_VERSION}"),
            format!("PWD={cwd}"),
        ]
    );
    assert_eq!(AGENT_SDK_VERSION, "0.2.128");

    // Python sent (request id normalised):
    let python_stdin = [
        r#"{"type": "control_request", "request_id": "req_1_XXXXXXXX", "request": {"subtype": "initialize", "hooks": null}}"#,
        r#"{"type": "control_response", "response": {"subtype": "error", "request_id": "cli_1", "error": "canUseTool callback is not provided"}}"#,
        r#"{"type": "control_response", "response": {"subtype": "success", "request_id": "cli_2", "response": {"mcp_response": {"jsonrpc": "2.0", "id": 7, "error": {"code": -32601, "message": "Server 'x' not found"}}}}}"#,
        r#"{"type": "control_response", "response": {"subtype": "error", "request_id": "cli_3", "error": "No hook callback found for ID: hook_0"}}"#,
        r#"{"type": "control_response", "response": {"subtype": "error", "request_id": "cli_4", "error": "Unsupported control request subtype: bogus"}}"#,
        r#"{"type": "user", "session_id": "", "message": {"role": "user", "content": "h\u00e9llo \"q\" \u2603 \ud83d\ude00\ttab\u007f\n\nEVID"}, "parent_tool_use_id": null}"#,
    ];
    let mut got = fake.lines("stdin");
    got[0] = normalise_request_id(&got[0]);
    assert_eq!(got, python_stdin);
    assert_eq!(fake.read("eof"), "eof\n", "stdin was closed");
}

/// Without a cwd the child inherits the caller's, and no PWD is forced.
#[test]
fn without_a_cwd_nothing_is_forced() {
    let fake = Fake::new().with("body", &ok("\"t\"", "{}"));
    fake.run(&pass_()).unwrap();
    let env = fake.read("env");
    assert!(!env.contains(&format!("PWD={}", fake.dir.path().display())), "{env}");
}

#[test]
fn a_null_result_reads_as_empty_and_the_seam_fails_it() {
    let fake = Fake::new().with("body", &ok("null", "{\"input_tokens\": 1}"));
    let res = fake.run(&pass_()).unwrap();
    assert_eq!(res.text, "");
    assert_eq!(fake.run_guarded(&pass_()).unwrap_err().0, "loop-expert: empty result from claude-sonnet-4-5");
}

#[test]
fn usage_that_is_not_an_object_is_dropped() {
    let fake = Fake::new().with("body", &ok("\"t\"", "[1, 2]"));
    let res = fake.run(&pass_()).unwrap();
    assert_eq!((res.text.as_str(), res.usage), ("t", None));
}

/// The last result wins, as the Python loop overwrites on each.
#[test]
fn the_last_result_wins() {
    let fake = Fake::new().with("body", &format!("{}{}", ok("\"one\"", "{\"a\": 1}"), ok("\"\"", "null")));
    let res = fake.run(&pass_()).unwrap();
    assert_eq!((res.text.as_str(), res.usage), ("", None));
}

/// An `is_error` result followed by a non-zero exit fails with the CLI's own
/// error text; through the seam it is named by the label.
#[test]
fn an_error_result_fails_with_the_clis_own_text() {
    let fake = Fake::new()
        .with("body", "{\"type\": \"result\", \"subtype\": \"error_max_turns\", \"duration_ms\": 1, \"duration_api_ms\": 1, \"is_error\": true, \"num_turns\": 1, \"session_id\": \"s\", \"result\": null, \"errors\": [\"boom\", \"bang\"]}\n")
        .with("code", "1");
    assert_eq!(other(fake.run(&pass_()).unwrap_err()), "Claude Code returned an error result: boom; bang");
    assert_eq!(
        fake.run_guarded(&pass_()).unwrap_err().0,
        "loop-expert: Claude Code returned an error result: boom; bang"
    );
}

#[test]
fn an_error_result_without_errors_names_its_subtype() {
    let cases = [
        ("\"subtype\": \"error_during_execution\"", "", "Claude Code returned an error result: error_during_execution"),
        ("\"subtype\": null", "", "Claude Code returned an error result: None"),
        ("\"subtype\": \"x\"", ", \"errors\": \"ab\"", "Claude Code returned an error result: a; b"),
        ("\"subtype\": \"x\"", ", \"errors\": [1]", "sequence item 0: expected str instance, int found"),
    ];
    for (subtype, errors, want) in cases {
        let body = format!(
            "{{\"type\": \"result\", {subtype}, \"duration_ms\": 1, \"duration_api_ms\": 1, \"is_error\": true, \"num_turns\": 1, \"session_id\": \"s\"{errors}}}\n"
        );
        let fake = Fake::new().with("body", &body).with("code", "1");
        assert_eq!(other(fake.run(&pass_()).unwrap_err()), want);
    }
}

/// An `is_error` result with exit 0 is still a result; and a message after it
/// means a later crash is a fresh one, reported by its exit code.
#[test]
fn an_error_result_is_only_an_error_when_the_cli_exits_non_zero() {
    let fake = Fake::new().with("body", "{\"type\": \"result\", \"subtype\": \"error_max_turns\", \"duration_ms\": 1, \"duration_api_ms\": 1, \"is_error\": true, \"num_turns\": 1, \"session_id\": \"s\", \"result\": \"partial\"}\n");
    assert_eq!(fake.run(&pass_()).unwrap().text, "partial");

    let fake = Fake::new()
        .with("body", "{\"type\": \"result\", \"subtype\": \"x\", \"duration_ms\": 1, \"duration_api_ms\": 1, \"is_error\": true, \"num_turns\": 1, \"session_id\": \"s\", \"result\": \"r\"}\n{\"type\": \"system\", \"subtype\": \"other\"}\n")
        .with("code", "1");
    assert_eq!(
        other(fake.run(&pass_()).unwrap_err()),
        "Command failed with exit code 1 (exit code: 1)\nError output: Check stderr output for details"
    );
}

/// A non-zero exit fails the pass with the SDK's ProcessError text; stderr is
/// inherited (never piped, so it can never fill), not quoted.
#[test]
fn a_non_zero_exit_fails_with_the_exit_code() {
    let fake = Fake::new().with("body", &ok("\"t\"", "{}")).with("stderr", "something broke\n").with("code", "3");
    assert_eq!(
        other(fake.run(&pass_()).unwrap_err()),
        "Command failed with exit code 3 (exit code: 3)\nError output: Check stderr output for details"
    );
}

/// A line that starts like JSON but is not is corrupt; a cut-off tail at EOF
/// is dropped.
#[test]
fn bad_json_fails_and_a_truncated_tail_is_dropped() {
    let fake = Fake::new().with("body", &format!("{{\"type\": \"assistant\", broken\n{}", ok("\"t\"", "{}")));
    assert_eq!(other(fake.run(&pass_()).unwrap_err()), "Failed to decode JSON: {\"type\": \"assistant\", broken...");

    let fake = Fake::new().with("body", &format!("{}{{\"type\": \"trunc", ok("\"t\"", "{}")));
    assert_eq!(fake.run(&pass_()).unwrap().text, "t");
}

/// `message_parser.parse_message`'s errors, as Python raised them.
#[test]
fn malformed_messages_fail_as_the_sdks_parser_fails() {
    let cases = [
        ("{\"type\": \"result\", \"subtype\": \"success\", \"is_error\": false}", "Missing required field in result message: 'duration_ms'"),
        ("{\"type\": \"assistant\", \"message\": {\"content\": \"str\", \"model\": \"m\"}}", "Invalid assistant content (expected list, got str)"),
        ("{\"type\": \"user\", \"message\": \"x\"}", "string indices must be integers, not 'str'"),
        ("{\"type\": \"result\", \"subtype\": \"success\", \"duration_ms\": 1, \"duration_api_ms\": 1, \"is_error\": false, \"num_turns\": 1, \"session_id\": \"s\", \"deferred_tool_use\": \"abc\"}", "string indices must be integers, not 'str'"),
        ("{\"type\": \"\"}", "Message missing 'type' field"),
        ("{\"type\": \"error\", \"error\": \"kaput\"}", "kaput"),
    ];
    for (line, want) in cases {
        let fake = Fake::new().with("body", &format!("{line}\n{}", ok("\"t\"", "{}")));
        assert_eq!(other(fake.run(&pass_()).unwrap_err()), want, "{line}");
    }
}

/// `{"type": "end"}` ends the stream where it stands; a non-string result
/// fails the pass with the text Python's `_guard` crashes with.
#[test]
fn an_end_message_stops_reading_and_a_non_string_result_fails() {
    let fake = Fake::new().with("body", &format!("{}{{\"type\": \"end\"}}\n{}", ok("\"first\"", "{}"), ok("\"second\"", "{}")));
    assert_eq!(fake.run(&pass_()).unwrap().text, "first");

    let fake = Fake::new().with("body", &ok("5", "{}"));
    assert_eq!(other(fake.run(&pass_()).unwrap_err()), "'int' object has no attribute 'strip'");
}

/// The handshake: an error answer fails with its text; a CLI that dies before
/// answering fails with its exit code.
#[test]
fn the_initialize_handshake_can_fail() {
    let fake = Fake::new()
        .with("pre", "{\"type\": \"control_response\", \"response\": {\"subtype\": \"error\", \"request_id\": \"RID\", \"error\": \"nope\"}}\n")
        .with("noinit", "");
    assert_eq!(other(fake.run(&pass_()).unwrap_err()), "nope");

    let fake = Fake::new().with("die", "2");
    assert_eq!(
        other(fake.run(&pass_()).unwrap_err()),
        "Command failed with exit code 2 (exit code: 2)\nError output: Check stderr output for details"
    );
}

/// The timeout arm: the child is killed and reaped, and the seam names the
/// pass with Python's text — whether the CLI hangs mid-answer or never
/// answers the handshake.
#[test]
fn a_pass_that_outruns_its_timeout_is_killed() {
    for (file, content) in [("sleep", "30"), ("noinit", "")] {
        let fake = Fake::new().with("body", "{\"type\": \"system\", \"subtype\": \"init\"}\n").with(file, content);
        let p = Pass { timeout: 1.0, ..pass_() };
        let started = Instant::now();

        let err = fake.run(&p).unwrap_err();

        assert!(matches!(err, TransportError::Timeout(_)), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid = fake.read("pid").trim().to_string();
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!alive, "the fake claude (pid {pid}) is still running");
        assert_eq!(fake.run_guarded(&p).unwrap_err().0, "loop-expert: timed out after 1s");
    }
}

/// `asyncio.wait_for` with a timeout ≤ 0 never starts the call.
#[test]
fn a_non_positive_timeout_spawns_nothing() {
    let fake = Fake::new();
    let err = fake.run(&Pass { timeout: 0.0, ..pass_() }).unwrap_err();
    assert!(matches!(err, TransportError::Timeout(_)));
    assert!(!fake.dir.path().join("pid").exists());
}

/// Spawn failures read as the SDK's `connect()` errors.
#[test]
fn spawn_failures_read_as_the_sdks() {
    setup();
    let p = pass_();
    let err = agent_sdk_with(Path::new("/nonexistent/claude").as_os_str(), &p).unwrap_err();
    assert_eq!(other(err), "Claude Code not found at: /nonexistent/claude");

    let fake = Fake::new();
    let err = fake.run(&Pass { cwd: Some("/nonexistent-dir".into()), ..pass_() }).unwrap_err();
    assert_eq!(other(err), "Working directory does not exist: /nonexistent-dir");

    let err = agent_sdk_with(Path::new("/etc/hosts").as_os_str(), &p).unwrap_err();
    assert_eq!(other(err), "Failed to start Claude Code: [Errno 13] Permission denied: '/etc/hosts'");
}

/// `run_all` over four passes through the wire: results in the caller's
/// order, `progress` in completion order. Completion runs in reverse,
/// deterministically: each pass, its wire done, waits for the next to land.
#[test]
fn run_all_through_the_wire_keeps_the_callers_order() {
    let labels = ["loop-expert", "llm-as-cpu", "prompt-structure", "recurrence"];
    let fakes: Vec<Fake> = labels
        .iter()
        .enumerate()
        .map(|(i, l)| Fake::new().with("body", &ok(&format!("\"{l} says\""), &format!("{{\"output_tokens\": {i}}}"))))
        .collect();
    let landed = Mutex::new(Vec::<String>::new());
    let t = |p: &Pass| {
        let i = labels.iter().position(|l| *l == p.label).unwrap();
        let res = agent_sdk_with(fakes[i].program().as_os_str(), p);
        if let Some(next) = labels.get(i + 1) {
            let until = Instant::now() + Duration::from_secs(20);
            while !landed.lock().unwrap().iter().any(|l| l == next) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        res
    };
    let passes: Vec<Pass> = labels.iter().map(|l| Pass { label: l.to_string(), ..pass_() }).collect();

    let out = llmpass::run_all(passes, Some(&t), |r| landed.lock().unwrap().push(r.label.clone())).unwrap();

    let texts: Vec<String> = out.iter().map(|r| r.text.clone()).collect();
    assert_eq!(texts, labels.iter().map(|l| format!("{l} says")).collect::<Vec<_>>());
    assert_eq!(out[2].usage, Some(json!({"output_tokens": 2}).as_object().unwrap().clone()));
    assert_eq!(*landed.lock().unwrap(), ["recurrence", "prompt-structure", "llm-as-cpu", "loop-expert"]);
}
