//! `termout`: expected values produced by running the Python build's `termout.py`.

use std::sync::Mutex;

use standup::termout::*;

/// Env-mutating tests run one at a time: cargo runs tests on threads, and the
/// process environment is shared.
static ENV: Mutex<()> = Mutex::new(());

fn on() -> Style {
    Style::new(true)
}
fn off() -> Style {
    Style::new(false)
}

#[test]
fn clamp_cases() {
    let cases: &[(&str, i64, &str)] = &[
        ("hello world", 20, "hello world"),
        ("hello world", 11, "hello world"),
        ("hello world", 10, "hello wor…"),
        ("hello   world", 9, "hello…"),
        ("héllo wörld", 6, "héllo…"),
        ("\x1b[1mbold text here\x1b[0m", 8, "bold te…"),
        ("\x1b[1mbold\x1b[0m", 4, "\x1b[1mbold\x1b[0m"),
        ("abc", 0, "…"),
        ("abc", -3, "…"),
        ("ab\x1fcd", 3, "ab…"),
        ("日本語テキスト", 4, "日本語…"),
        ("", 0, ""),
        // Python's rstrip strips U+001C..U+001F and U+3000 / U+00A0 …
        ("a\x1f\x1fbcd", 4, "a…"),
        ("a\u{3000}\u{a0}bcd", 4, "a…"),
        // … but not a zero-width space
        ("a\u{200b}bcd", 3, "a\u{200b}…"),
    ];
    for (line, width, want) in cases {
        assert_eq!(clamp(line, *width), *want, "clamp({line:?}, {width})");
    }
}

#[test]
fn visible_len_strips_sgr_only_and_counts_code_points() {
    assert_eq!(visible_len("\x1b[1;38;5;80mab\x1b[0mc"), 3);
    assert_eq!(visible_len("\x1b[38;2;1;2;3mé\x1b[0m"), 1);
    // not an SGR (`K`), so it stays and counts
    assert_eq!(visible_len("\x1b[1Kx"), 5);
}

#[test]
fn ansi_strip() {
    assert_eq!(ansi_re().replace_all("\x1b[2m~\x1b[0m x", ""), "~ x");
}

#[test]
fn style_codes() {
    assert_eq!(on().bold("a"), "\x1b[1ma\x1b[0m");
    assert_eq!(on().dim("a"), "\x1b[2ma\x1b[0m");
    assert_eq!(on().red("a"), "\x1b[31ma\x1b[0m");
    assert_eq!(on().green("a"), "\x1b[32ma\x1b[0m");
    assert_eq!(on().yellow("a"), "\x1b[33ma\x1b[0m");
    assert_eq!(on().cyan("a"), "\x1b[36ma\x1b[0m");
    assert_eq!(off().cyan("a"), "a");
}

#[test]
fn refs_and_agent_tag() {
    assert_eq!(session_ref("6a4eeef1", &on()), "\x1b[36m6a4eeef1\x1b[0m");
    assert_eq!(commit_ref("abc1234", &on()), "\x1b[2m@abc1234\x1b[0m");
    assert_eq!(commit_ref("abc1234", &off()), "@abc1234");
    assert_eq!(agent_tag("claude", &on()), "");
    assert_eq!(agent_tag("", &on()), "");
    assert_eq!(agent_tag("codex", &on()), "  \x1b[2mcodex\x1b[0m");
    assert_eq!(agent_tag("codex", &off()), "  codex");
}

struct Art {
    status: Option<&'static str>,
    stale: bool,
}
impl Claim for Art {
    fn status(&self) -> Option<&str> {
        self.status
    }
    fn stale(&self) -> bool {
        self.stale
    }
}
/// An Audit-shaped artifact: no status at all, only the defaults.
struct Bare;
impl Claim for Bare {}

#[test]
fn claim_hedges_cases() {
    assert_eq!(
        claim_hedges(
            &Art {
                status: Some("in-progress"),
                stale: true
            },
            false
        ),
        vec!["in-progress", "stale"]
    );
    assert_eq!(
        claim_hedges(
            &Art {
                status: Some("done"),
                stale: true
            },
            true
        ),
        vec!["may be stale — the session continued past it"]
    );
    assert!(claim_hedges(&Bare, false).is_empty());
    assert!(claim_hedges(
        &Art {
            status: Some(""),
            stale: false
        },
        false
    )
    .is_empty());
}

#[test]
fn claim_line_cases() {
    assert_eq!(
        claim_line(
            "Teach the inbox",
            &on(),
            100,
            "  ",
            &["in-progress", "stale"]
        ),
        "  \x1b[2m~\x1b[0m Teach the inbox\x1b[2m  (in-progress, stale)\x1b[0m"
    );
    assert_eq!(
        claim_line("Teach the inbox", &off(), 100, "  ", &["stale"]),
        "  ~ Teach the inbox  (stale)"
    );
    assert_eq!(
        claim_line(
            "Teach the inbox to read a fixture",
            &off(),
            20,
            "  ",
            &["stale"]
        ),
        "  ~ Teach the inbox…"
    );
    assert_eq!(claim_line::<&str>("x", &off(), 100, "", &[]), "~ x");
}

#[test]
fn claim_rule_cases() {
    assert_eq!(
        claim_rule("brief", &off(), 30, &["in-progress"]),
        "── ~ brief · in-progress ─────"
    );
    assert_eq!(
        claim_rule("brief", &on(), 20, &["in-progress", STALE_LONG]),
        "\x1b[2m── ~ brief · in-progress · may be stale — the session continued past it \x1b[0m"
    );
    assert_eq!(
        claim_rule::<&str>("audit · 2026-12-03", &off(), 24, &[]),
        "── ~ audit · 2026-12-03 "
    );
    assert_eq!(claim_rule::<&str>("brief", &off(), 10, &[]), "── ~ brief ");
    assert_eq!(claim_rule::<&str>("brief", &off(), 9, &[]), "── ~ brief ");
    assert_eq!(claim_rule::<&str>("brief", &off(), -1, &[]), "── ~ brief ");
}

#[test]
fn resolve_columns_mirrors_shutil() {
    assert_eq!(resolve_columns(Some("80"), Some(120), 100), 80);
    assert_eq!(resolve_columns(Some(" 8_0 "), None, 100), 80); // Python int()
    assert_eq!(resolve_columns(Some("+7"), None, 100), 7);
    assert_eq!(resolve_columns(Some("-5"), None, 100), 100);
    assert_eq!(resolve_columns(Some("0"), Some(132), 100), 132);
    assert_eq!(resolve_columns(Some("abc"), Some(0), 100), 100); // `size.columns or fallback`
    assert_eq!(resolve_columns(Some("8__0"), None, 100), 100);
    assert_eq!(resolve_columns(None, Some(90), 100), 90);
    assert_eq!(resolve_columns(None, None, 100), 100);
}

#[test]
fn term_width_reads_columns() {
    let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let prev = std::env::var_os("COLUMNS");
    std::env::set_var("COLUMNS", " 8_0 ");
    assert_eq!(term_width(), 80);
    std::env::set_var("COLUMNS", "37");
    assert_eq!(term_width(), 37);
    match prev {
        Some(v) => std::env::set_var("COLUMNS", v),
        None => std::env::remove_var("COLUMNS"),
    }
}

#[test]
fn no_color_disables_style() {
    let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let prev = std::env::var_os("NO_COLOR");
    std::env::set_var("NO_COLOR", "1");
    assert!(!style().enabled);
    match prev {
        Some(v) => std::env::set_var("NO_COLOR", v),
        None => std::env::remove_var("NO_COLOR"),
    }
}
