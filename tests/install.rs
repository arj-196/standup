//! `standup install` / `standup uninstall` and the doctor probe
//! (ADR 0003 § the Session Brief), against a fake `settings.json` in a
//! tempdir — never the user's real `~/.claude/settings.json`.
//!
//! The doctor cases port `tests/test_generation.py`'s
//! `test_the_doctor_probe_reports_a_failing_pass_and_says_nothing_when_it_works`
//! and `test_the_doctor_pays_for_nothing_when_claude_is_absent`. Everything
//! else is new: Python has no install tests, so the expected stdout, written
//! bytes and exception lines below were captured by running Python's
//! `install.install()` / `install.uninstall()` with `SETTINGS` pointed at a
//! scratch file and `shutil.which` patched to find nothing (so no pass is ever
//! paid for), one fresh file per case. `<SETTINGS>` stands for the path.

#[path = "support/home.rs"]
mod home;
#[path = "support/llm.rs"]
mod llm;

use std::fs;
use std::path::{Path, PathBuf};

use home::FakeHome;
use llm::FakeLLM;
use serde_json::{Map, Value};
use standup::install::{self, doctor_with, install_at, uninstall_at, HOOK_COMMAND};
use standup::llmpass::{PassError, TransportError};

fn found(_: &str) -> Option<PathBuf> {
    Some(PathBuf::from("/usr/bin/claude"))
}

fn absent(_: &str) -> Option<PathBuf> {
    None
}

// ── the doctor probe ───────────────────────────────────────────────────────

/// `standup install`'s doctor runs a real pass through the same seam Brief
/// generation uses — same binary, same flags — so what it verifies is what
/// the hook will do (ADR 0003 § the Session Brief).
#[test]
fn the_doctor_probe_reports_a_failing_pass_and_says_nothing_when_it_works() {
    let ok = FakeLLM::new().reply("OK");
    assert_eq!(doctor_with(&found, Some(&ok)), None);

    let failing =
        FakeLLM::new().raises("doctor", TransportError::Pass(PassError::new("doctor: exited 1")));
    let warning = doctor_with(&found, Some(&failing)).expect("a warning");
    assert!(warning.contains("Briefs won't generate"));
    // byte-for-byte Python's message, the pass error inside it
    assert_eq!(
        warning,
        "a headless `claude -p` pass failed (doctor: exited 1); Briefs won't generate. \
         Try running it once interactively to sign in."
    );
}

/// The probe is one pass on the Brief's own model, labelled `doctor`.
#[test]
fn the_doctor_probes_on_the_briefs_model() {
    let ok = FakeLLM::new().reply("OK");
    doctor_with(&found, Some(&ok));
    let p = ok.pass_for("doctor");
    assert_eq!(p.model, standup::briefgen::MODEL);
    assert_eq!(p.prompt, "reply with exactly: OK");
    assert_eq!(p.context, "");
    assert_eq!(p.cwd, None);
    assert_eq!(p.timeout, install::PROBE_TIMEOUT);
}

/// No binary, no pass: the warning is free, and the probe is not attempted.
#[test]
fn the_doctor_pays_for_nothing_when_claude_is_absent() {
    let fake = FakeLLM::new().reply("OK");
    let warning = doctor_with(&absent, Some(&fake)).expect("a warning");
    assert!(warning.contains("not on PATH"));
    assert_eq!(
        warning,
        "`claude` is not on PATH — the hook can't generate Briefs until Claude Code is installed."
    );
    assert!(fake.passes().is_empty());
}

/// An empty reply is a failed pass (the seam's rule), so the doctor warns.
#[test]
fn the_doctor_warns_on_an_empty_reply() {
    let fake = FakeLLM::new().reply("  ");
    let warning = doctor_with(&found, Some(&fake)).expect("a warning");
    assert_eq!(
        warning,
        "a headless `claude -p` pass failed (doctor: empty result from claude-haiku-4-5); \
         Briefs won't generate. Try running it once interactively to sign in."
    );
}

// ── install / uninstall, against Python's own bytes ────────────────────────

/// Run `cmd` (`install`, `uninstall`, `install_twice`, `install_uninstall`)
/// over a fresh settings file holding `input` (absent if `None`); return
/// (stdout with the path replaced by `<SETTINGS>`, file text, error line).
fn run(cmd: &str, input: Option<&str>, which: &dyn Fn(&str) -> Option<PathBuf>, ok_llm: bool)
       -> (String, Option<String>, Option<String>) {
    let home = FakeHome::new();
    let settings = home.settings_path();
    if let Some(text) = input {
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, text).unwrap();
    }
    let fake = FakeLLM::new().reply("OK");
    let transport: Option<&dyn standup::llmpass::Transport> = if ok_llm { Some(&fake) } else { None };
    let mut out: Vec<u8> = Vec::new();
    let steps: &[&str] = match cmd {
        "install" => &["install"],
        "uninstall" => &["uninstall"],
        "install_twice" => &["install", "install"],
        "install_uninstall" => &["install", "uninstall"],
        other => panic!("unknown command {other}"),
    };
    let mut err = None;
    for step in steps {
        let r = if *step == "install" {
            install_at(&settings, &mut out, which, transport)
        } else {
            uninstall_at(&settings, &mut out)
        };
        match r {
            Ok(code) => assert_eq!(code, 0),
            Err(e) => {
                err = Some(e.to_string());
                break;
            }
        }
    }
    let stdout = String::from_utf8(out).unwrap().replace(&settings.display().to_string(), "<SETTINGS>");
    let file = fs::read_to_string(&settings).ok();
    (stdout, file, err)
}

fn s(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

/// Every case Python was run on: fresh file, file with other hooks and
/// unknown keys (order, unicode, floats, big ints preserved), already
/// installed, malformed JSON, a non-object, missing file, foreign Stop hooks
/// mixed with ours, and each settings shape Python dies on — under install,
/// uninstall, install twice (idempotent) and install-then-uninstall.
#[test]
fn install_and_uninstall_write_pythons_bytes_and_say_pythons_words() {
    let cases: Map<String, Value> = serde_json::from_str(PYTHON).unwrap();
    assert_eq!(cases.len(), 13 * 4);
    for (key, case) in &cases {
        let (_name, cmd) = key.split_once('/').unwrap();
        let input = s(&case["input"]);
        let (stdout, file, err) = run(cmd, input.as_deref(), &absent, false);
        assert_eq!(stdout, case["stdout"].as_str().unwrap(), "stdout of {key}");
        assert_eq!(file, s(&case["file"]), "file of {key}");
        assert_eq!(err, s(&case["err"]), "error of {key}");
    }
}

/// With `claude` found and the probe answering, install says so.
#[test]
fn a_working_probe_is_reported_after_the_install() {
    let (stdout, _file, err) = run("install", None, &found, true);
    assert_eq!(err, None);
    assert_eq!(
        stdout,
        "standup: installed the Session Brief Stop hook in <SETTINGS>\n\
         \x20 it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\
         \x20 ✓ headless `claude -p` authenticated — Briefs will generate.\n"
    );
}

/// The hook's command is Python's today; cutover changes the one const.
#[test]
fn the_hook_command_is_pythons() {
    assert_eq!(HOOK_COMMAND, "standup _brief");
    assert_eq!(
        install::hook_entry().to_string(),
        r#"{"hooks":[{"type":"command","command":"standup _brief","async":true}]}"#
    );
}

/// An absent settings directory is created on install.
#[test]
fn install_creates_the_claude_directory() {
    let home = FakeHome::new();
    let settings: &Path = &home.path().join("fresh/.claude/settings.json");
    assert!(!settings.parent().unwrap().exists());
    install_at(settings, &mut Vec::new(), &absent, None).unwrap();
    assert!(settings.exists());
}

/// Python reads the literal `-0` as the int `0` (serde_json, as `-0.0`); the
/// rewrite touches only bare tokens, never a string or a float. Expected bytes
/// from Python's `json.dumps(json.loads(...), indent=2)`.
#[test]
fn a_negative_zero_integer_round_trips_as_python_writes_it() {
    let home = FakeHome::new();
    let settings = home.settings_path();
    fs::write(&settings, r#"{"a": "x\"-0", "b": [-0, -0.5, -0e1, -0E+2]}"#).unwrap();
    install_at(&settings, &mut Vec::new(), &absent, None).unwrap();
    let text = fs::read_to_string(&settings).unwrap();
    assert!(text.starts_with(
        "{\n  \"a\": \"x\\\"-0\",\n  \"b\": [\n    0,\n    -0.5,\n    -0.0,\n    -0.0\n  ],\n  \"hooks\""
    ));
}

const PYTHON: &str = r###"
{
 "missing/install": {
  "input": null,
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "missing/uninstall": {
  "input": null,
  "stdout": "standup: no Session Brief hook found.\n",
  "file": null,
  "err": null
 },
 "missing/install_twice": {
  "input": null,
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "missing/install_uninstall": {
  "input": null,
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: removed the Session Brief Stop hook from <SETTINGS>\n  (existing Briefs in ~/.standup/briefs/ are left in place)\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": []\n  }\n}\n",
  "err": null
 },
 "fresh_empty_obj/install": {
  "input": "{}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "fresh_empty_obj/uninstall": {
  "input": "{}",
  "stdout": "standup: no Session Brief hook found.\n",
  "file": "{}",
  "err": null
 },
 "fresh_empty_obj/install_twice": {
  "input": "{}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "fresh_empty_obj/install_uninstall": {
  "input": "{}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: removed the Session Brief Stop hook from <SETTINGS>\n  (existing Briefs in ~/.standup/briefs/ are left in place)\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": []\n  }\n}\n",
  "err": null
 },
 "existing_other/install": {
  "input": "{\"model\": \"opus\", \"hooks\": {\"Stop\": [{\"matcher\": \"\", \"hooks\": [{\"type\": \"command\", \"command\": \"say done\"}]}], \"PreToolUse\": []}, \"env\": {\"A\": \"caf\\u00e9 \\ud83d\\ude00\", \"B\": 1.5, \"C\": 1e20, \"D\": -0.0, \"E\": [], \"F\": {}, \"G\": null, \"H\": true, \"I\": -0, \"J\": 12345678901234567890}, \"zlast\": 3}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"model\": \"opus\",\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"matcher\": \"\",\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"say done\"\n          }\n        ]\n      },\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ],\n    \"PreToolUse\": []\n  },\n  \"env\": {\n    \"A\": \"caf\\u00e9 \\ud83d\\ude00\",\n    \"B\": 1.5,\n    \"C\": 1e+20,\n    \"D\": -0.0,\n    \"E\": [],\n    \"F\": {},\n    \"G\": null,\n    \"H\": true,\n    \"I\": 0,\n    \"J\": 12345678901234567890\n  },\n  \"zlast\": 3\n}\n",
  "err": null
 },
 "existing_other/uninstall": {
  "input": "{\"model\": \"opus\", \"hooks\": {\"Stop\": [{\"matcher\": \"\", \"hooks\": [{\"type\": \"command\", \"command\": \"say done\"}]}], \"PreToolUse\": []}, \"env\": {\"A\": \"caf\\u00e9 \\ud83d\\ude00\", \"B\": 1.5, \"C\": 1e20, \"D\": -0.0, \"E\": [], \"F\": {}, \"G\": null, \"H\": true, \"I\": -0, \"J\": 12345678901234567890}, \"zlast\": 3}",
  "stdout": "standup: no Session Brief hook found.\n",
  "file": "{\"model\": \"opus\", \"hooks\": {\"Stop\": [{\"matcher\": \"\", \"hooks\": [{\"type\": \"command\", \"command\": \"say done\"}]}], \"PreToolUse\": []}, \"env\": {\"A\": \"caf\\u00e9 \\ud83d\\ude00\", \"B\": 1.5, \"C\": 1e20, \"D\": -0.0, \"E\": [], \"F\": {}, \"G\": null, \"H\": true, \"I\": -0, \"J\": 12345678901234567890}, \"zlast\": 3}",
  "err": null
 },
 "existing_other/install_twice": {
  "input": "{\"model\": \"opus\", \"hooks\": {\"Stop\": [{\"matcher\": \"\", \"hooks\": [{\"type\": \"command\", \"command\": \"say done\"}]}], \"PreToolUse\": []}, \"env\": {\"A\": \"caf\\u00e9 \\ud83d\\ude00\", \"B\": 1.5, \"C\": 1e20, \"D\": -0.0, \"E\": [], \"F\": {}, \"G\": null, \"H\": true, \"I\": -0, \"J\": 12345678901234567890}, \"zlast\": 3}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"model\": \"opus\",\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"matcher\": \"\",\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"say done\"\n          }\n        ]\n      },\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ],\n    \"PreToolUse\": []\n  },\n  \"env\": {\n    \"A\": \"caf\\u00e9 \\ud83d\\ude00\",\n    \"B\": 1.5,\n    \"C\": 1e+20,\n    \"D\": -0.0,\n    \"E\": [],\n    \"F\": {},\n    \"G\": null,\n    \"H\": true,\n    \"I\": 0,\n    \"J\": 12345678901234567890\n  },\n  \"zlast\": 3\n}\n",
  "err": null
 },
 "existing_other/install_uninstall": {
  "input": "{\"model\": \"opus\", \"hooks\": {\"Stop\": [{\"matcher\": \"\", \"hooks\": [{\"type\": \"command\", \"command\": \"say done\"}]}], \"PreToolUse\": []}, \"env\": {\"A\": \"caf\\u00e9 \\ud83d\\ude00\", \"B\": 1.5, \"C\": 1e20, \"D\": -0.0, \"E\": [], \"F\": {}, \"G\": null, \"H\": true, \"I\": -0, \"J\": 12345678901234567890}, \"zlast\": 3}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: removed the Session Brief Stop hook from <SETTINGS>\n  (existing Briefs in ~/.standup/briefs/ are left in place)\n",
  "file": "{\n  \"model\": \"opus\",\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"matcher\": \"\",\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"say done\"\n          }\n        ]\n      }\n    ],\n    \"PreToolUse\": []\n  },\n  \"env\": {\n    \"A\": \"caf\\u00e9 \\ud83d\\ude00\",\n    \"B\": 1.5,\n    \"C\": 1e+20,\n    \"D\": -0.0,\n    \"E\": [],\n    \"F\": {},\n    \"G\": null,\n    \"H\": true,\n    \"I\": 0,\n    \"J\": 12345678901234567890\n  },\n  \"zlast\": 3\n}\n",
  "err": null
 },
 "already/install": {
  "input": "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\", \"async\": true}]}]}}",
  "stdout": "standup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\", \"async\": true}]}]}}",
  "err": null
 },
 "already/uninstall": {
  "input": "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\", \"async\": true}]}]}}",
  "stdout": "standup: removed the Session Brief Stop hook from <SETTINGS>\n  (existing Briefs in ~/.standup/briefs/ are left in place)\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": []\n  }\n}\n",
  "err": null
 },
 "already/install_twice": {
  "input": "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\", \"async\": true}]}]}}",
  "stdout": "standup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\", \"async\": true}]}]}}",
  "err": null
 },
 "already/install_uninstall": {
  "input": "{\"hooks\": {\"Stop\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\", \"async\": true}]}]}}",
  "stdout": "standup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: removed the Session Brief Stop hook from <SETTINGS>\n  (existing Briefs in ~/.standup/briefs/ are left in place)\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": []\n  }\n}\n",
  "err": null
 },
 "malformed/install": {
  "input": "{\"hooks\": ",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "malformed/uninstall": {
  "input": "{\"hooks\": ",
  "stdout": "standup: no Session Brief hook found.\n",
  "file": "{\"hooks\": ",
  "err": null
 },
 "malformed/install_twice": {
  "input": "{\"hooks\": ",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "malformed/install_uninstall": {
  "input": "{\"hooks\": ",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: removed the Session Brief Stop hook from <SETTINGS>\n  (existing Briefs in ~/.standup/briefs/ are left in place)\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": []\n  }\n}\n",
  "err": null
 },
 "not_object/install": {
  "input": "[1, 2]",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "not_object/uninstall": {
  "input": "[1, 2]",
  "stdout": "standup: no Session Brief hook found.\n",
  "file": "[1, 2]",
  "err": null
 },
 "not_object/install_twice": {
  "input": "[1, 2]",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "not_object/install_uninstall": {
  "input": "[1, 2]",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: removed the Session Brief Stop hook from <SETTINGS>\n  (existing Briefs in ~/.standup/briefs/ are left in place)\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": []\n  }\n}\n",
  "err": null
 },
 "unicode_raw/install": {
  "input": "{\"name\": \"caf\u00e9 \u2603 \ud83d\ude00\", \"tab\": \"a\\tb\\u0001\\u007f\\u001f\"}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"name\": \"caf\\u00e9 \\u2603 \\ud83d\\ude00\",\n  \"tab\": \"a\\tb\\u0001\\u007f\\u001f\",\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "unicode_raw/uninstall": {
  "input": "{\"name\": \"caf\u00e9 \u2603 \ud83d\ude00\", \"tab\": \"a\\tb\\u0001\\u007f\\u001f\"}",
  "stdout": "standup: no Session Brief hook found.\n",
  "file": "{\"name\": \"caf\u00e9 \u2603 \ud83d\ude00\", \"tab\": \"a\\tb\\u0001\\u007f\\u001f\"}",
  "err": null
 },
 "unicode_raw/install_twice": {
  "input": "{\"name\": \"caf\u00e9 \u2603 \ud83d\ude00\", \"tab\": \"a\\tb\\u0001\\u007f\\u001f\"}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"name\": \"caf\\u00e9 \\u2603 \\ud83d\\ude00\",\n  \"tab\": \"a\\tb\\u0001\\u007f\\u001f\",\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "unicode_raw/install_uninstall": {
  "input": "{\"name\": \"caf\u00e9 \u2603 \ud83d\ude00\", \"tab\": \"a\\tb\\u0001\\u007f\\u001f\"}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: removed the Session Brief Stop hook from <SETTINGS>\n  (existing Briefs in ~/.standup/briefs/ are left in place)\n",
  "file": "{\n  \"name\": \"caf\\u00e9 \\u2603 \\ud83d\\ude00\",\n  \"tab\": \"a\\tb\\u0001\\u007f\\u001f\",\n  \"hooks\": {\n    \"Stop\": []\n  }\n}\n",
  "err": null
 },
 "stop_mixed/install": {
  "input": "{\"hooks\": {\"Stop\": [\"junk\", 3, {\"hooks\": \"str\"}, {\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\"}]}, {\"hooks\": [{\"command\": \"other\"}]}]}}",
  "stdout": "standup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\"hooks\": {\"Stop\": [\"junk\", 3, {\"hooks\": \"str\"}, {\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\"}]}, {\"hooks\": [{\"command\": \"other\"}]}]}}",
  "err": null
 },
 "stop_mixed/uninstall": {
  "input": "{\"hooks\": {\"Stop\": [\"junk\", 3, {\"hooks\": \"str\"}, {\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\"}]}, {\"hooks\": [{\"command\": \"other\"}]}]}}",
  "stdout": "standup: removed the Session Brief Stop hook from <SETTINGS>\n  (existing Briefs in ~/.standup/briefs/ are left in place)\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": [\n      \"junk\",\n      3,\n      {\n        \"hooks\": \"str\"\n      },\n      {\n        \"hooks\": [\n          {\n            \"command\": \"other\"\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "stop_mixed/install_twice": {
  "input": "{\"hooks\": {\"Stop\": [\"junk\", 3, {\"hooks\": \"str\"}, {\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\"}]}, {\"hooks\": [{\"command\": \"other\"}]}]}}",
  "stdout": "standup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\"hooks\": {\"Stop\": [\"junk\", 3, {\"hooks\": \"str\"}, {\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\"}]}, {\"hooks\": [{\"command\": \"other\"}]}]}}",
  "err": null
 },
 "stop_mixed/install_uninstall": {
  "input": "{\"hooks\": {\"Stop\": [\"junk\", 3, {\"hooks\": \"str\"}, {\"hooks\": [{\"type\": \"command\", \"command\": \"standup _brief\"}]}, {\"hooks\": [{\"command\": \"other\"}]}]}}",
  "stdout": "standup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: removed the Session Brief Stop hook from <SETTINGS>\n  (existing Briefs in ~/.standup/briefs/ are left in place)\n",
  "file": "{\n  \"hooks\": {\n    \"Stop\": [\n      \"junk\",\n      3,\n      {\n        \"hooks\": \"str\"\n      },\n      {\n        \"hooks\": [\n          {\n            \"command\": \"other\"\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "hooks_list/install": {
  "input": "{\"hooks\": []}",
  "stdout": "",
  "file": "{\"hooks\": []}",
  "err": "AttributeError: 'list' object has no attribute 'setdefault'"
 },
 "hooks_list/uninstall": {
  "input": "{\"hooks\": []}",
  "stdout": "",
  "file": "{\"hooks\": []}",
  "err": "AttributeError: 'list' object has no attribute 'get'"
 },
 "hooks_list/install_twice": {
  "input": "{\"hooks\": []}",
  "stdout": "",
  "file": "{\"hooks\": []}",
  "err": "AttributeError: 'list' object has no attribute 'setdefault'"
 },
 "hooks_list/install_uninstall": {
  "input": "{\"hooks\": []}",
  "stdout": "",
  "file": "{\"hooks\": []}",
  "err": "AttributeError: 'list' object has no attribute 'setdefault'"
 },
 "stop_dict/install": {
  "input": "{\"hooks\": {\"Stop\": {\"a\": 1}}}",
  "stdout": "",
  "file": "{\"hooks\": {\"Stop\": {\"a\": 1}}}",
  "err": "AttributeError: 'dict' object has no attribute 'append'"
 },
 "stop_dict/uninstall": {
  "input": "{\"hooks\": {\"Stop\": {\"a\": 1}}}",
  "stdout": "standup: no Session Brief hook found.\n",
  "file": "{\"hooks\": {\"Stop\": {\"a\": 1}}}",
  "err": null
 },
 "stop_dict/install_twice": {
  "input": "{\"hooks\": {\"Stop\": {\"a\": 1}}}",
  "stdout": "",
  "file": "{\"hooks\": {\"Stop\": {\"a\": 1}}}",
  "err": "AttributeError: 'dict' object has no attribute 'append'"
 },
 "stop_dict/install_uninstall": {
  "input": "{\"hooks\": {\"Stop\": {\"a\": 1}}}",
  "stdout": "",
  "file": "{\"hooks\": {\"Stop\": {\"a\": 1}}}",
  "err": "AttributeError: 'dict' object has no attribute 'append'"
 },
 "stop_null/install": {
  "input": "{\"hooks\": {\"Stop\": null}}",
  "stdout": "",
  "file": "{\"hooks\": {\"Stop\": null}}",
  "err": "TypeError: 'NoneType' object is not iterable"
 },
 "stop_null/uninstall": {
  "input": "{\"hooks\": {\"Stop\": null}}",
  "stdout": "standup: no Session Brief hook found.\n",
  "file": "{\"hooks\": {\"Stop\": null}}",
  "err": null
 },
 "stop_null/install_twice": {
  "input": "{\"hooks\": {\"Stop\": null}}",
  "stdout": "",
  "file": "{\"hooks\": {\"Stop\": null}}",
  "err": "TypeError: 'NoneType' object is not iterable"
 },
 "stop_null/install_uninstall": {
  "input": "{\"hooks\": {\"Stop\": null}}",
  "stdout": "",
  "file": "{\"hooks\": {\"Stop\": null}}",
  "err": "TypeError: 'NoneType' object is not iterable"
 },
 "entry_hooks_int/install": {
  "input": "{\"hooks\": {\"Stop\": [{\"hooks\": 5}]}}",
  "stdout": "",
  "file": "{\"hooks\": {\"Stop\": [{\"hooks\": 5}]}}",
  "err": "TypeError: 'int' object is not iterable"
 },
 "entry_hooks_int/uninstall": {
  "input": "{\"hooks\": {\"Stop\": [{\"hooks\": 5}]}}",
  "stdout": "",
  "file": "{\"hooks\": {\"Stop\": [{\"hooks\": 5}]}}",
  "err": "TypeError: 'int' object is not iterable"
 },
 "entry_hooks_int/install_twice": {
  "input": "{\"hooks\": {\"Stop\": [{\"hooks\": 5}]}}",
  "stdout": "",
  "file": "{\"hooks\": {\"Stop\": [{\"hooks\": 5}]}}",
  "err": "TypeError: 'int' object is not iterable"
 },
 "entry_hooks_int/install_uninstall": {
  "input": "{\"hooks\": {\"Stop\": [{\"hooks\": 5}]}}",
  "stdout": "",
  "file": "{\"hooks\": {\"Stop\": [{\"hooks\": 5}]}}",
  "err": "TypeError: 'int' object is not iterable"
 },
 "dup_keys/install": {
  "input": "{\"a\": 1, \"b\": 2, \"a\": 3}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"a\": 3,\n  \"b\": 2,\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "dup_keys/uninstall": {
  "input": "{\"a\": 1, \"b\": 2, \"a\": 3}",
  "stdout": "standup: no Session Brief hook found.\n",
  "file": "{\"a\": 1, \"b\": 2, \"a\": 3}",
  "err": null
 },
 "dup_keys/install_twice": {
  "input": "{\"a\": 1, \"b\": 2, \"a\": 3}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: Session Brief hook already installed in <SETTINGS>\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\n",
  "file": "{\n  \"a\": 3,\n  \"b\": 2,\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"standup _brief\",\n            \"async\": true\n          }\n        ]\n      }\n    ]\n  }\n}\n",
  "err": null
 },
 "dup_keys/install_uninstall": {
  "input": "{\"a\": 1, \"b\": 2, \"a\": 3}",
  "stdout": "standup: installed the Session Brief Stop hook in <SETTINGS>\n  it fires for every Claude Code session; Briefs land in ~/.standup/briefs/\n\n  \u26a0 `claude` is not on PATH \u2014 the hook can't generate Briefs until Claude Code is installed.\nstandup: removed the Session Brief Stop hook from <SETTINGS>\n  (existing Briefs in ~/.standup/briefs/ are left in place)\n",
  "file": "{\n  \"a\": 3,\n  \"b\": 2,\n  \"hooks\": {\n    \"Stop\": []\n  }\n}\n",
  "err": null
 }
}
"###;
