//! `--json`: the payload is derived from the types, not hand-copied from them.
//! Port of `tests/test_json_payload.py`.
//!
//! `standup --json` is the collect layer other tools read. A hand-written key
//! list is how a field added to `models` gets dropped from it silently. Two
//! payloads, two rules:
//!
//! * the **inbox** payload carries *models*: every model field must reach it.
//!   Python derives it with `asdict`; Rust has no reflection, so `cli`'s
//!   serialisers destructure each model without `..` (a new field is a compile
//!   error there) and these tests pin the names against Python's dataclasses.
//! * the **cost** payload carries `cost`'s view types, whose figures live in
//!   properties over a held `UsageTotals`; it stays hand-written, and the
//!   guard is that it names every field *and* property, minus a listed few.

#[path = "support/home.rs"]
mod home;
#[path = "support/pyjson.rs"]
mod pyjson;
#[path = "support/repos.rs"]
mod repos;
#[path = "support/sessions.rs"]
mod sessions;

use std::collections::BTreeSet;

use home::FakeHome;
use repos::{RepoOpts, Scratch, ScratchRepo};
use serde_json::{json, Value};
use sessions::{an_hour_ago, fixture_session_with, FixtureOpts};
use standup::brief;
use standup::cli::{self, Env};
use standup::clock;
use standup::models::Brief;

/// The models the inbox payload serialises, with their fields (Python's
/// `dataclasses.fields`, in declaration order). `Rollup` is absent
/// deliberately: it is a render-time join of a Session against one repo's
/// pending files (`join::rollups`), computed below the payload and never in it.
const PAYLOAD_MODELS: &[(&str, &[&str])] = &[
    ("RepoEntry", &["name", "main_path", "checkouts", "done", "has_remote"]),
    ("Checkout", &["path", "branch", "is_main", "pending", "unpushed"]),
    ("PendingFile", &["code", "path", "attributions"]),
    ("Commit", &["sha", "short", "subject", "when", "author_email", "author_name", "attributions"]),
    ("Attribution", &["tier", "session_id", "title", "when", "agent"]),
    (
        "Session",
        &[
            "session_id", "log_path", "cwd", "agent", "custom_title", "ai_title", "slug", "first_prompt",
            "last_prompt", "last_activity", "brief", "branches", "edited_files", "commit_hashes",
        ],
    ),
    ("Brief", &["session_id", "objective", "status", "generated", "model", "body", "stale", "gen_usage"]),
];
const NOT_SERIALISED: &[&str] = &["Rollup"];

/// `SessionCost` members the cost payload does not name, each because
/// something else in it already says the same thing:
///   session  — expanded in place as `session_id`, `title` and `brief`
///   usage    — expanded in place as `cost`, `by_model`, `tokens`, `turns`
///   dominant_model — `max(by_model)`, which the consumer has
const COST_SESSION_EXEMPT: &[&str] = &["session", "usage", "dominant_model"];

/// `ProjectCost` and `SessionCost`: fields plus properties (Python's
/// `_surface`), as the Python build's `cost.py` declares them.
const PROJECT_COST_SURFACE: &[&str] = &[
    "key", "name", "path", "sessions", "brief_overhead", "brief_count", "audit_overhead", "audit_count", "cost",
    "by_model", "last_turn",
];
const SESSION_COST_SURFACE: &[&str] = &[
    "session", "usage", "subagents", "last_turn", "loops", "cost", "by_model", "tokens", "turns", "unpriced_turns",
    "loop_cost", "title", "handle", "dominant_model", "why",
];

/// A Repo Entry with all three tiers in play, a Session that claims the dirt,
/// and a Brief on that Session — so every model in `PAYLOAD_MODELS` has at
/// least one instance in the payload, `Attribution`, `Commit` and `Brief`
/// included.
fn one_repo_inbox(scratch: &Scratch, home: &FakeHome) -> ScratchRepo {
    let repo = scratch.repo("tt", RepoOpts::remote());
    repo.write("alpha.py", "print('one')\n");
    let sha = repo.commit("Add alpha");
    repo.push();
    repo.write("beta.py", "print('two')\n");
    repo.commit("Add beta");
    repo.write("alpha.py", "print('one, changed')\n");
    let log = fixture_session_with(&repo.p(), FixtureOpts::new().sha(sha).start(an_hour_ago())).save(&home.projects_dir());
    let sid = log.file_stem().unwrap().to_string_lossy().into_owned();
    let mut b = Brief::new(sid, "Teach the inbox to read");
    b.status = Some("in-progress".into());
    b.generated = Some(clock::now().into());
    b.model = Some("claude-haiku-4-5".into());
    b.body = "- read a fixture".into();
    b.gen_usage = json!({"input_tokens": 12, "output_tokens": 340}).as_object().cloned();
    brief::save_in(&brief::STORE.rooted_at(home.standup_root()), &b).unwrap();
    repo
}

fn payload(home: &FakeHome, argv: &[&str]) -> Value {
    let env = Env::for_home(home.path());
    let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(cli::run(&argv, &env, &mut out, &mut err), 0, "{}", String::from_utf8_lossy(&err));
    serde_json::from_slice(&out).unwrap()
}

/// Every dict key anywhere in the tree.
fn keys(node: &Value) -> BTreeSet<String> {
    match node {
        Value::Object(m) => m.keys().cloned().chain(m.values().flat_map(keys)).collect(),
        Value::Array(items) => items.iter().flat_map(keys).collect(),
        _ => BTreeSet::new(),
    }
}

#[test]
fn test_every_model_field_reaches_the_inbox_payload() {
    let (scratch, home) = (Scratch::new(), FakeHome::new());
    one_repo_inbox(&scratch, &home);
    let projects = home.projects_dir().to_string_lossy().into_owned();

    let payload = payload(&home, &["--projects-dir", &projects, "-a", "-j"]);

    let keys = keys(&payload);
    let missing: BTreeSet<String> = PAYLOAD_MODELS
        .iter()
        .flat_map(|(m, fields)| fields.iter().filter(|f| !keys.contains(**f)).map(move |f| format!("{m}.{f}")))
        .collect();
    assert_eq!(missing, BTreeSet::new());
}

/// The list above is only a guard while it is complete: a model added to
/// `models.rs` has to be either serialised or listed as deliberately not.
/// (Python reflects over `models.py`; Rust reads the module's source.)
#[test]
fn test_the_payload_accounts_for_every_model_in_models_py() {
    let source = include_str!("../src/models.rs");
    let declared: BTreeSet<&str> = source
        .lines()
        .filter_map(|l| l.strip_prefix("pub struct "))
        .map(|rest| rest.split(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap())
        .collect();

    let listed: BTreeSet<&str> =
        PAYLOAD_MODELS.iter().map(|(m, _)| *m).chain(NOT_SERIALISED.iter().copied()).collect();
    assert_eq!(declared, listed);
}

/// Names in the payload are not enough — the values have to be the models'.
///
/// Two fields that a hand-written key list used to drop entirely stand in for
/// the rest: a Session's `slug`/`last_prompt` half of the title fallback, and
/// a Commit's `author_name`, which the commit header prints.
#[test]
fn test_a_model_field_round_trips_its_value() {
    let (scratch, home) = (Scratch::new(), FakeHome::new());
    one_repo_inbox(&scratch, &home);
    let projects = home.projects_dir().to_string_lossy().into_owned();

    let payload = payload(&home, &["--projects-dir", &projects, "-a", "-j"]);

    let sessions = payload["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0];
    assert_eq!(session["last_prompt"], "teach the inbox to read a fixture");
    assert_eq!(session["ai_title"], "Teach the inbox to read");
    assert_eq!(session["title"], session["ai_title"]); // the derived property too
    assert!(session["log_path"].as_str().unwrap().ends_with(".jsonl"));

    let repos = payload["repos"].as_array().unwrap();
    let mut commits: Vec<&Value> = repos
        .iter()
        .flat_map(|r| r["checkouts"].as_array().unwrap())
        .flat_map(|co| co["unpushed"].as_array().unwrap())
        .collect();
    commits.extend(repos.iter().flat_map(|r| r["done"].as_array().unwrap()));
    assert!(!commits.is_empty(), "the fixture has an unpushed and a Done commit");
    assert!(commits.iter().all(|c| c["author_name"] == "Standup Tests"));
}

/// The cost payload's guard: hand-written, but not free to omit. A property
/// added to `SessionCost` or `ProjectCost` fails here until it is either in
/// the payload or in the exempt list with a reason.
#[test]
fn test_the_cost_payload_names_every_view_type_member() {
    let home = FakeHome::new();
    // Python's fixture starts an hour ago; the Rust builder's default is fixed
    fixture_session_with("/tmp/tt", FixtureOpts::new().start(an_hour_ago())).save(&home.projects_dir());
    let projects = home.projects_dir().to_string_lossy().into_owned();

    let payload = payload(&home, &["cost", "-s", "30d", "-j", "--projects-dir", &projects]);

    let project = &payload["projects"][0];
    let session = &project["sessions"][0];
    let named = |v: &Value| -> BTreeSet<String> { v.as_object().unwrap().keys().cloned().collect() };
    let (project_keys, session_keys) = (named(project), named(session));
    let unnamed = |surface: &[&str], keys: &BTreeSet<String>| -> BTreeSet<String> {
        surface.iter().filter(|m| !keys.contains(**m)).map(|m| m.to_string()).collect()
    };
    assert_eq!(unnamed(PROJECT_COST_SURFACE, &project_keys), BTreeSet::new());
    assert_eq!(
        unnamed(SESSION_COST_SURFACE, &session_keys),
        COST_SESSION_EXEMPT.iter().map(|m| m.to_string()).collect::<BTreeSet<_>>()
    );
}
