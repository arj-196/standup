//! The two-grammar rewrite (ADR 0005 § two grammars). Port of
//! `tests/test_cli_grammar.py`.
//!
//! `cli::normalize` is the whole of grammar B: `standup <repo> <view>` is
//! rewritten to `standup <view> <repo>` before dispatch, so there is one
//! implementation and no parallel command tree. A table, because the rule is a
//! table — every row is a spelling the ADR either promises or refuses.

#[path = "support/home.rs"]
mod home;

use home::FakeHome;
use standup::cli::{self, Env, OBJECT_FIRST};

fn v(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

/// (name, argv) — spellings the rewrite leaves alone.
const UNCHANGED: &[(&str, &[&str])] = &[
    ("empty", &[]),
    ("bare view", &["cost"]),
    ("verb-first with repo", &["cost", "st"]),
    ("verb-first alias with repo", &["c", "st"]),
    ("verb-first behind an option", &["-j", "cost", "st"]),
    // options only: the inbox's own flags, no view to hand them to
    ("options only", &["-a", "-j"]),
    ("long options only", &["--all"]),
    // audit stays verb-first and is untouched in that spelling
    ("verb-first audit", &["audit", "45e5247"]),
    // a view name whose preceding token is an option is not a repo/view pair:
    // `--in` owns `diff` here, so the rewrite declines and argparse complains
    ("view preceded by an option", &["st", "--in", "diff"]),
    // a bare repo is still the drill-down, not a pair
    ("bare repo", &["st"]),
];

/// (name, argv, expected) — expected is the rewritten argv.
const REWRITTEN: &[(&str, &[&str], &[&str])] = &[
    ("repo then view", &["st", "diff"], &["diff", "st"]),
    ("repo then alias", &["st", "d"], &["d", "st"]),
    ("repo then watch", &["st", "watch"], &["watch", "st"]),
    ("repo then watch alias", &["st", "w"], &["w", "st"]),
    ("repo then cost", &["st", "cost"], &["cost", "st"]),
    // a path is a repo too, recognised by shape (ADR 0005 § Project Handles)
    ("path-shaped repo", &[".", "diff"], &["diff", "."]),
    ("relative path repo", &["../tt", "watch"], &["watch", "../tt"]),
    // the view's own argument rides along after the repo. A bare hex is a
    // Session Handle; only the `@` sigil makes it a commit
    // (ADR 0005 § a commit hash is a scoped reference)
    ("commit hash argument", &["st", "diff", "@abc1234"], &["diff", "st", "@abc1234"]),
    ("session handle argument", &["st", "diff", "45e5247"], &["diff", "st", "45e5247"]),
    ("trailing option", &["st", "watch", "-s", "30m"], &["watch", "st", "-s", "30m"]),
    // `session`'s positional is a Session Handle, so the repo goes onto `--in`
    ("repo then session", &["st", "session"], &["session", "--in", "st"]),
    ("repo then session alias", &["st", "s"], &["s", "--in", "st"]),
    ("repo then session with handle", &["st", "session", "45e5247"], &["session", "--in", "st", "45e5247"]),
    // the option splice: a leading value-taking option in front of the pair.
    // Found by positional scan — the rewrite never learns that `-s` swallows
    // the token after it — and the options are handed to the parser that runs.
    ("option splice", &["-s", "2h", "st", "watch"], &["watch", "st", "-s", "2h"]),
    ("long option splice", &["--since", "2h", "st", "watch"], &["watch", "st", "--since", "2h"]),
    ("boolean option splice", &["-j", "st", "cost"], &["cost", "st", "-j"]),
    ("options both sides", &["-j", "st", "diff", "-n"], &["diff", "st", "-j", "-n"]),
    // the spellings that made the scan positional: the rewrite used to bail
    // on a leading `-`, so these errored with `unrecognized arguments: diff`.
    // The rewrite succeeds and `diff` — which never had `-a` — is left to
    // complain about the flag rather than the view (ADR 0005 § short option
    // letters)
    ("flag the view refuses", &["-a", "st", "diff"], &["diff", "st", "-a"]),
    ("long flag the view refuses", &["--all", "st", "diff"], &["diff", "st", "--all"]),
];

#[test]
fn test_verb_first_is_left_alone() {
    for (name, argv) in UNCHANGED {
        assert_eq!(cli::normalize(&v(argv)).unwrap(), v(argv), "{name}");
    }
}

#[test]
fn test_object_first_is_rewritten() {
    for (name, argv, expected) in REWRITTEN {
        assert_eq!(cli::normalize(&v(argv)).unwrap(), v(expected), "{name}");
    }
}

/// `audit` is the one paid view, so it must name its target explicitly —
/// `standup tt audit` is an error, not a shorthand (ADR 0005 § two grammars).
#[test]
fn test_object_first_audit_is_rejected() {
    for argv in [&["tt", "audit"][..], &["tt", "a"], &["-j", "tt", "audit"]] {
        let msg = cli::normalize(&v(argv)).unwrap_err().0;
        assert!(msg.contains("audit"), "{argv:?}");
        assert!(msg.contains("tt"), "{argv:?}"); // the message quotes what was typed
        assert!(msg.contains("standup audit <handle>"), "{argv:?}"); // and names the spelling that works
    }
}

#[test]
fn test_audit_is_absent_from_the_object_first_table() {
    assert!(!OBJECT_FIRST.contains(&"audit"));
    let mut table = OBJECT_FIRST.to_vec();
    table.sort();
    assert_eq!(table, ["cost", "diff", "session", "watch"]);
}

/// The accepted cost of the positional scan (ADR 0005 § two grammars):
/// `standup -s 3d diff` names no repo, so `3d` is read as one and `-s` is left
/// stranded without its value. Input that was already an error.
#[test]
fn test_no_repo_named_reads_the_option_value_as_one() {
    assert_eq!(cli::normalize(&v(&["-s", "3d", "diff"])).unwrap(), v(&["diff", "3d", "-s"]));
}

/// And the complaint names the flag, not the view: leading options belong to
/// the parser that runs, so `diff` refuses the `-s` it never had.
#[test]
fn test_a_stranded_option_is_refused_by_the_view_that_runs() {
    let home = FakeHome::new();
    let env = Env::for_home(home.path());
    let (mut out, mut err) = (Vec::new(), Vec::new());

    let code = cli::run(&v(&["-s", "3d", "diff"]), &env, &mut out, &mut err);

    assert_eq!(code, 2);
    assert!(String::from_utf8(err).unwrap().contains("unrecognized arguments: -s"));
}

#[test]
fn test_normalize_does_not_mutate_its_argument() {
    let argv = v(&["st", "diff"]);
    let _ = cli::normalize(&argv);
    assert_eq!(argv, v(&["st", "diff"]));
}
