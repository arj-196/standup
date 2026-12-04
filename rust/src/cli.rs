//! The command line: dispatch, the two grammars, every view's flags, the
//! pager, `--json` and the error text. Port of `src/standup/cli.py`.
//!
//! **Rust shape.** Python's `main()` reads the process (argv, `$HOME`,
//! isatty, `COLUMNS`, `$PAGER`) wherever it likes. Here every such read is
//! gathered once into an [`Env`], and [`run`] takes it with the two output
//! streams — so a test drives the whole CLI in-process over a fake home
//! ([`Env::for_home`]) instead of spawning the binary. [`main`] is
//! `run(std::env::args, Env::from_process(), stdout, stderr)`.
//!
//! **argparse.** The views parse with `clap`, but argparse's *words* are the
//! contract (docs/rust-port-plan.md § 8 D5, ADR 0008 § the parity bar): the
//! help text, the usage line and the `error:` messages users and scripts read.
//! So each parser is declared once as an argparse-shaped [`argparse::Parser`];
//! it builds the `clap::Command` that parses, and renders help and errors
//! itself, as a port of CPython 3.14's `HelpFormatter` (its `textwrap`, its
//! usage wrapping and its colour theme included).

use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use chrono::{DateTime, Datelike, FixedOffset, Local, NaiveDate, NaiveDateTime, Offset, TimeDelta, TimeZone, Utc};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};

use crate::artifacts::{self, Store};
use crate::audit::{self as audit_mod, Audit};
use crate::auditgen::{self, GenerateError};
use crate::brief as brief_mod;
use crate::briefgen;
use crate::clock::{self, Timestamp};
use crate::cost::{self, Order, ProjectCost, SessionCost};
use crate::diffview;
use crate::fragments::Matcher;
use crate::handles::{self, Target};
use crate::install;
use crate::logs;
use crate::loops;
use crate::models::{Attribution, Brief, Checkout, Commit, PendingFile, RepoEntry, Session};
use crate::rates;
use crate::render;
use crate::termout::{self, Style};
use crate::theme::{Depth, Theme};
use crate::transcript;
use crate::universe::{self, LookupError, Universe, UniverseError};
use crate::watchstream;
use crate::watchui;

/// the Recent Window (ADR 0001 § the Recent Window); `--since` overrides
pub const RECENT_WINDOW_DAYS: i64 = 7;
/// Python's `datetime.min` in UTC: the window start of `cost --since all`.
const EPOCH: DateTime<Utc> = DateTime::<Utc>::MIN_UTC;

/// Subcommand aliases: a fixed table, so each letter is owned forever and a
/// future subcommand can never quietly steal one (ADR 0005 § the
/// reserved-letter rule). `install` and `uninstall` are deliberately
/// unaliased — a mistyped letter should not be able to rip out the
/// machine-wide Stop hook.
pub const ALIASES: [(&str, &str); 5] =
    [("c", "cost"), ("w", "watch"), ("s", "session"), ("a", "audit"), ("d", "diff")];

pub const SUBCOMMANDS: [&str; 10] =
    ["cost", "watch", "session", "audit", "diff", "completion", "install", "uninstall", "_brief", "_complete"];

// Short option letters, owned across the whole CLI (ADR 0005 § short option
// letters). One letter, one meaning, in every parser that has the flag at all —
// `-s` is `--since` in `standup`, `cost` and `watch`, and can therefore never be
// `--stat` in `diff`:
//
//   -a --all       -s --since     -j --json      -q --quiet     -i --in
//   -t --thinking  -r --raw       -n --stat      -l --recent    -U --context
//   -P --no-pager  -W --no-wrap
//
// Letterless by the same table: `--refresh`, `--projects-dir` and `--codex-dir`,
// plus `session --tools` — `-t` is `--thinking` and `-T` is reserved for a
// negation, so it spends the whole word rather than bending either rule.
//
// Three rules keep the table honest, and each one costs something:
//   * an uppercase *boolean* is the negation of its lowercase, which is why
//     `-p` and `-w` stay unclaimed — a future affirmative `--pager`/`--wrap`
//     must be able to have the obvious letter. `-U` takes a value, so it is not
//     in that class and not an exception to it (it is git's spelling anyway).
//   * dashed and undashed are separate namespaces: `-a` is `--all` while a bare
//     `a` is `audit`. The dash is the separator, so the ALIASES table above and
//     this one never contend.
//   * a flag that spends money gets no letter. `audit --refresh` re-runs the
//     Expert Panel against your subscription, so it costs the whole word — the
//     same reason `install`/`uninstall` are unaliased. `--projects-dir` and
//     `--codex-dir` have none either: hidden entry points, and hidden is a
//     decision.

/// The views reachable object-first — `standup <repo> <view>`
/// (ADR 0005 § two grammars).
///
/// Two axes, and the distinction is the whole rule: a *verb-first* subcommand
/// is a different lens over the whole Scan Universe (`standup cost` prices
/// every project), while a *second positional* is a deeper magnification of
/// one repo's inbox (`standup` -> `standup tt` -> `standup tt diff`). Both
/// spellings reach the same code: the object-first form is rewritten to the
/// verb-first one before dispatch, so there is one implementation and no
/// second dispatcher.
///
/// `audit` is deliberately absent. Every view here is free and read-only;
/// `audit` spawns an Expert Panel against your subscription, and a paid action
/// must name its target explicitly rather than be reachable by a two-word
/// shorthand.
pub const OBJECT_FIRST: [&str; 4] = ["cost", "watch", "session", "diff"];

/// `ALIASES.get(word, word)`.
fn alias(word: &str) -> &str {
    ALIASES.iter().find(|(a, _)| *a == word).map_or(word, |(_, full)| full)
}

// ── failures ───────────────────────────────────────────────────────────────

/// A failure that is a *message to the user*, not a bug: Python's
/// `SystemExit("…")` and the `_USER_ERRORS` a view raises. `main` prints it
/// once on stderr and exits 1, so no view carries its own print-and-return-1
/// (ADR 0001 § one module owns the scan).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fail(pub String);

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Fail {}

macro_rules! fail_from {
    ($($t:ty),*) => {$(
        impl From<$t> for Fail {
            fn from(e: $t) -> Self { Fail(e.to_string()) }
        }
    )*};
}
fail_from!(UniverseError, LookupError, handles::HandleError, transcript::HandleError);

/// What a view returns: an exit code, or a user-facing [`Fail`].
type ViewResult = Result<i32, Fail>;

// ── the process, read once ─────────────────────────────────────────────────

/// Everything Python's `cli` reads off the process, read once.
///
/// [`Env::from_process`] is the real binary; [`Env::for_home`] is a test's
/// fake `$HOME`, piped and colourless. Every root a view touches comes from
/// here, so nothing under `run` reads `$HOME` itself.
#[derive(Debug, Clone)]
pub struct Env {
    /// the hidden `--projects-dir` default (`~/.claude/projects`)
    pub projects_dir: String,
    /// the hidden `--codex-dir` default (`~/.codex`)
    pub codex_dir: String,
    /// the durable root, `~/.standup` (Briefs and Audits)
    pub standup_root: PathBuf,
    /// the Derived Cache's file
    pub cache_path: PathBuf,
    /// `~/.claude/settings.json`, for `install`/`uninstall`
    pub settings_path: PathBuf,
    /// `os.getcwd()`: where `standup session` with no handle looks
    pub cwd: String,
    /// `sys.stdout.isatty()`: decides the pager
    pub stdout_tty: bool,
    /// `termout.style()`
    pub style: Style,
    /// `termout.term_width()`
    pub width: usize,
    /// `diffview`'s `Theme()`
    pub theme: Theme,
    /// argparse's `shutil.get_terminal_size().columns`
    pub help_columns: usize,
    /// argparse's `_colorize.can_colorize()`
    pub help_color: bool,
    /// `$PAGER`
    pub pager: Option<String>,
    /// `$LESS`
    pub less: Option<String>,
}

impl Env {
    /// The real process: `$HOME`, the terminal on stdout, `COLUMNS`,
    /// `NO_COLOR`, `$PAGER`, `$LESS`.
    pub fn from_process() -> Env {
        let stdout_tty = io::stdout().is_terminal();
        let var = |k: &str| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned());
        let width = termout::term_width();
        // shutil's fallback is (80, 24); termout's is 100. They agree whenever
        // COLUMNS is usable or stdout is a terminal, which is every case where
        // a terminal size exists to read.
        let columns_ok = var("COLUMNS").as_deref().and_then(py_int).is_some_and(|c| c > 0);
        let help_columns = if columns_ok || stdout_tty { width } else { 80 };
        Env {
            projects_dir: universe::default_projects_dir(),
            codex_dir: universe::default_codex_dir(),
            standup_root: artifacts::default_root(),
            cache_path: crate::cache::cache_path(),
            settings_path: install::settings(),
            cwd: std::env::current_dir().map(|p| logs::path_str(&p)).unwrap_or_default(),
            stdout_tty,
            style: termout::style(),
            width,
            theme: Theme::default(),
            help_columns,
            help_color: can_colorize(&var, stdout_tty),
            pager: var("PAGER"),
            less: var("LESS"),
        }
    }

    /// A fake `$HOME` for a test: `<home>/.claude/projects`, `<home>/.codex`,
    /// `<home>/.standup`; stdout piped (no pager, no colour), width 100 — what
    /// pytest's captured stdout gives Python.
    pub fn for_home(home: &Path) -> Env {
        let standup_root = home.join(".standup");
        Env {
            projects_dir: logs::path_str(&home.join(".claude").join("projects")),
            codex_dir: logs::path_str(&home.join(".codex")),
            cache_path: standup_root.join("cache").join(crate::cache::CACHE_FILE),
            standup_root,
            settings_path: home.join(".claude").join("settings.json"),
            cwd: std::env::current_dir().map(|p| logs::path_str(&p)).unwrap_or_default(),
            stdout_tty: false,
            style: Style::new(false),
            width: 100,
            theme: Theme::new(false, Some(Depth::None)),
            help_columns: 80,
            help_color: false,
            pager: None,
            less: None,
        }
    }

    fn briefs(&self) -> Store {
        brief_mod::STORE.rooted_at(&self.standup_root)
    }

    fn audits(&self) -> Store {
        audit_mod::STORE.rooted_at(&self.standup_root)
    }

    /// `universe.open_universe(args.projects_dir, args.codex_dir)`.
    fn open(&self, projects_dir: &str, codex_dir: &str) -> Result<Universe, UniverseError> {
        universe::open_universe_at(Some(Path::new(projects_dir)), Some(Path::new(codex_dir)), &self.cache_path)
    }
}

/// CPython 3.14's `_colorize.can_colorize()` for stdout.
fn can_colorize(var: &dyn Fn(&str) -> Option<String>, stdout_tty: bool) -> bool {
    match var("PYTHON_COLORS").as_deref() {
        Some("0") => return false,
        Some("1") => return true,
        _ => {}
    }
    if var("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if var("FORCE_COLOR").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if var("TERM").as_deref() == Some("dumb") {
        return false;
    }
    stdout_tty
}

// ── the two grammars ───────────────────────────────────────────────────────

/// `standup <repo> <view> <rest…>` -> `standup <view> <repo> <rest…>`.
///
/// A pre-dispatch rewrite (ADR 0005 § two grammars), which is why grammar B
/// costs one function rather than a parallel command tree. Nothing here
/// resolves a repo: it finds the one place a view name can sit — directly
/// after a non-option token — which nothing could occupy before, since
/// `standup <repo>` accepted flags and nothing else.
///
/// A *positional scan*, deliberately: `standup -s 2h st watch` has to work now
/// that options have one-letter forms people actually type in front
/// (ADR 0005 § short option letters), and the pair is found by shape rather
/// than by knowing that `-s` swallows the token after it. That ignorance is
/// the point — the alternative is a table of every value-taking flag in six
/// parsers, kept in sync forever, and a silent misparse the day someone
/// forgets. The cost is paid only by input that was already an error:
/// `standup -s 3d diff` names no repo, so `3d` is read as one, `-s` is left
/// stranded without its value, and `diff` refuses the flag it never had.
///
/// Leading options are handed to the view's own parser, because that is the
/// parser that runs — `standup -j st cost` works, and `standup -a st diff`
/// fails on `-a`, which `diff` has never had.
///
/// `session` is the one view whose positional is not a repo (it takes a
/// Session Handle), so the repo is rewritten onto its `--in` flag instead:
/// `standup tt session` means "the newest session in tt", the same
/// generalisation of "here" that bare `standup session` already makes for the
/// current directory.
///
/// `Err` is Python's `SystemExit(message)`: `<repo> audit` is refused.
pub fn normalize(argv: &[String]) -> Result<Vec<String>, Fail> {
    if argv.len() < 2 {
        return Ok(argv.to_vec());
    }
    let Some(lead) = argv.iter().position(|a| !a.starts_with('-')) else {
        return Ok(argv.to_vec()); // options only: the inbox's own flags
    };
    if SUBCOMMANDS.contains(&alias(&argv[lead])) {
        return Ok(argv.to_vec()); // already verb-first
    }
    for i in lead + 1..argv.len() {
        let view = alias(&argv[i]);
        if (!OBJECT_FIRST.contains(&view) && view != "audit") || argv[i - 1].starts_with('-') {
            continue;
        }
        let repo = &argv[i - 1];
        let rest: Vec<String> =
            argv.iter().enumerate().filter(|(j, _)| *j != i - 1 && *j != i).map(|(_, a)| a.clone()).collect();
        if view == "audit" {
            return Err(Fail(format!(
                "standup: `{repo} audit` is not accepted — audit is the one paid view\n  \
                 it runs an Expert Panel against your Claude subscription, so it takes an\n  \
                 explicit Session Handle: standup audit <handle>"
            )));
        }
        let mut out = vec![argv[i].clone()];
        if view == "session" {
            out.push("--in".to_string());
        }
        out.push(repo.clone());
        out.extend(rest);
        return Ok(out);
    }
    Ok(argv.to_vec())
}

// ── windows ────────────────────────────────────────────────────────────────

/// `now.astimezone()`'s fixed offset: the local zone's offset at `now`.
fn local_offset(now: DateTime<Utc>) -> FixedOffset {
    now.with_timezone(&Local).offset().fix()
}

/// Start of the current calendar month, local time, as UTC.
fn month_start(now: DateTime<Utc>) -> DateTime<Utc> {
    let off = local_offset(now);
    let local = now.with_timezone(&off);
    let first = NaiveDate::from_ymd_opt(local.year(), local.month(), 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .expect("the first of a month exists");
    off.from_local_datetime(&first).single().expect("a fixed offset is unambiguous").with_timezone(&Utc)
}

fn since_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([0-9]+)([dhw])$").unwrap())
}

/// `--since` as a point in time: `yesterday`, `3d`/`12h`/`2w`, or an ISO date
/// (a naive one read in the local zone). Keeps the offset Python's datetime
/// keeps, because `--json` prints it.
pub fn parse_since(raw: &str, now: DateTime<Utc>) -> Result<DateTime<FixedOffset>, Fail> {
    if raw == "yesterday" {
        let off = local_offset(now);
        let local = now.with_timezone(&off);
        let day = (local - TimeDelta::days(1)).date_naive().and_hms_opt(0, 0, 0).expect("midnight exists");
        let start = off.from_local_datetime(&day).single().expect("a fixed offset is unambiguous");
        return Ok(start.with_timezone(&Utc).fixed_offset());
    }
    if let Some(c) = since_re().captures(raw) {
        let n: i64 = c[1].parse().map_err(|_| unparsable_since(raw))?;
        let delta = match &c[2] {
            "d" => TimeDelta::try_days(n),
            "h" => TimeDelta::try_hours(n),
            _ => TimeDelta::try_weeks(n),
        };
        let start = delta.and_then(|d| now.checked_sub_signed(d)).ok_or_else(|| unparsable_since(raw))?;
        return Ok(start.fixed_offset());
    }
    match clock::fromisoformat(raw) {
        Some(Timestamp::Aware(dt)) => Ok(dt),
        Some(Timestamp::Naive(naive)) => Ok(as_local(&naive)),
        None => Err(unparsable_since(raw)),
    }
}

fn unparsable_since(raw: &str) -> Fail {
    Fail(format!("standup: cannot parse --since {} (try yesterday, 3d, 12h, 2w, or an ISO date)", py_repr(raw)))
}

/// A naive datetime's `.astimezone()`: read in the local zone (the earlier
/// reading of an ambiguous wall time, as Python's `fold=0`).
fn as_local(naive: &NaiveDateTime) -> DateTime<FixedOffset> {
    match Local.from_local_datetime(naive).earliest() {
        Some(dt) => dt.fixed_offset(),
        // a wall time the zone skips: Python shifts it by the gap; read as UTC
        None => naive.and_utc().fixed_offset(),
    }
}

/// A rolling window as a duration: `45m`, `2h`, `3d`, `1w`.
///
/// Deliberately narrower than [`parse_since`], which resolves a *point* in
/// time. The Watch's Live window is re-read against the clock on every poll,
/// so an absolute date would keep widening as the run goes on — "since 9am"
/// would mean a different span every minute you watched.
pub fn parse_window(raw: &str) -> Result<TimeDelta, Fail> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^([0-9]+)([mhdw])$").unwrap());
    let bad = || Fail(format!("standup: cannot parse --since {} (a window is a duration: 45m, 2h, 3d, 1w)", py_repr(raw)));
    let c = re.captures(py_strip(raw)).ok_or_else(bad)?;
    let n: i64 = c[1].parse().map_err(|_| bad())?;
    if n == 0 {
        return Err(Fail("standup: --since must be a window longer than zero".into()));
    }
    let delta = match &c[2] {
        "m" => TimeDelta::try_minutes(n),
        "h" => TimeDelta::try_hours(n),
        "d" => TimeDelta::try_days(n),
        _ => TimeDelta::try_weeks(n),
    };
    delta.ok_or_else(bad)
}

/// `(window_start, display label)` for the cost view; default = calendar
/// month. `None` is `_EPOCH`, the window of `--since all`.
fn cost_window(since: Option<&str>, now: DateTime<Utc>) -> Result<(Option<DateTime<FixedOffset>>, String), Fail> {
    match since {
        Some("all") => Ok((None, "all time".into())),
        Some(s) if !s.is_empty() => {
            let start = parse_since(s, now)?;
            static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
            let re = RE.get_or_init(|| Regex::new(r"^[0-9]+[dhw]$").unwrap());
            let label = if re.is_match(s) { format!("last {s}") } else { format!("since {s}") };
            Ok((Some(start), label))
        }
        _ => {
            let start = month_start(now);
            let label = now.with_timezone(&local_offset(now)).format("%B %Y").to_string();
            Ok((Some(start.fixed_offset()), label))
        }
    }
}

// ── --json (docs/rust-port-plan.md § 8 D6) ─────────────────────────────────

/// `datetime.isoformat()` of an aware value.
fn iso(t: DateTime<FixedOffset>) -> String {
    Timestamp::Aware(t).isoformat()
}

fn iso_utc(t: DateTime<Utc>) -> Value {
    Value::String(Timestamp::from(t).isoformat())
}

fn iso_opt(t: Option<DateTime<Utc>>) -> Value {
    t.map_or(Value::Null, iso_utc)
}

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn s_opt(v: &Option<String>) -> Value {
    v.as_deref().map_or(Value::Null, s)
}

/// A Python float (`serde_json` keeps it a float even when whole, so
/// `0.0` prints as `0.0`, as Python's `json.dumps` does).
fn float(x: f64) -> Value {
    Value::from(x)
}

/// Python's `round(x, 4)`: the correctly rounded 4-place string, read back.
/// (Rust's `{:.4}` rounds the exact binary value half-to-even, as CPython's
/// `round` does.)
fn py_round4(x: f64) -> f64 {
    format!("{x:.4}").parse().unwrap_or(x)
}

/// `json.dumps(payload, indent=2)`.
fn dumps(payload: &Map<String, Value>) -> String {
    install::dumps_indent2(payload)
}

/// The models, serialised field by field — Python's `_clean(asdict(x))`.
///
/// Each serialiser *destructures* its struct without `..`, so a field added to
/// `models.rs` is a compile error here until it is serialised: the Rust form
/// of the `asdict`-driven property `tests/test_json_payload.py` pins.
mod model_json {
    use super::*;

    pub fn attribution(a: &Attribution) -> Value {
        let Attribution { tier, session_id, title, when, agent } = a;
        let mut m = Map::new();
        m.insert("tier".into(), s(tier));
        m.insert("session_id".into(), s(session_id));
        m.insert("title".into(), s(title));
        m.insert("when".into(), iso_opt(*when));
        m.insert("agent".into(), s(agent));
        Value::Object(m)
    }

    pub fn pending_file(p: &PendingFile) -> Value {
        let PendingFile { code, path, attributions } = p;
        let mut m = Map::new();
        m.insert("code".into(), s(code));
        m.insert("path".into(), s(path));
        m.insert("attributions".into(), Value::Array(attributions.iter().map(attribution).collect()));
        Value::Object(m)
    }

    pub fn commit(c: &Commit) -> Value {
        // `utc_offset_secs` is not a Python field: it is how `when` keeps the
        // offset git wrote, which `isoformat()` prints
        let Commit { sha, short, subject, when: _, utc_offset_secs: _, author_email, author_name, attributions } = c;
        let mut m = Map::new();
        m.insert("sha".into(), s(sha));
        m.insert("short".into(), s(short));
        m.insert("subject".into(), s(subject));
        m.insert("when".into(), Value::String(iso(c.when_as_written())));
        m.insert("author_email".into(), s(author_email));
        m.insert("author_name".into(), s(author_name));
        m.insert("attributions".into(), Value::Array(attributions.iter().map(attribution).collect()));
        Value::Object(m)
    }

    pub fn checkout(co: &Checkout) -> Value {
        let Checkout { path, branch, is_main, pending, unpushed } = co;
        let mut m = Map::new();
        m.insert("path".into(), s(path));
        m.insert("branch".into(), s(branch));
        m.insert("is_main".into(), Value::Bool(*is_main));
        m.insert("pending".into(), Value::Array(pending.iter().map(pending_file).collect()));
        m.insert("unpushed".into(), Value::Array(unpushed.iter().map(commit).collect()));
        Value::Object(m)
    }

    pub fn repo_entry(e: &RepoEntry) -> Value {
        let RepoEntry { name, main_path, checkouts, done, has_remote } = e;
        let mut m = Map::new();
        m.insert("name".into(), s(name));
        m.insert("main_path".into(), s(main_path));
        m.insert("checkouts".into(), Value::Array(checkouts.iter().map(checkout).collect()));
        m.insert("done".into(), Value::Array(done.iter().map(commit).collect()));
        m.insert("has_remote".into(), Value::Bool(*has_remote));
        Value::Object(m)
    }

    pub fn brief(b: &Brief) -> Value {
        let Brief { session_id, objective, status, generated, model, body, stale, gen_usage } = b;
        let mut m = Map::new();
        m.insert("session_id".into(), s(session_id));
        m.insert("objective".into(), s(objective));
        m.insert("status".into(), s_opt(status));
        m.insert("generated".into(), generated.map_or(Value::Null, |g| Value::String(g.isoformat())));
        m.insert("model".into(), s_opt(model));
        m.insert("body".into(), s(body));
        m.insert("stale".into(), Value::Bool(*stale));
        m.insert("gen_usage".into(), gen_usage.clone().map_or(Value::Null, Value::Object));
        Value::Object(m)
    }

    pub fn session(x: &Session) -> Value {
        let Session {
            session_id,
            log_path,
            cwd,
            agent,
            custom_title,
            ai_title,
            slug,
            first_prompt,
            last_prompt,
            last_activity,
            brief: b,
            branches,
            edited_files,
            commit_hashes,
        } = x;
        let mut m = Map::new();
        m.insert("session_id".into(), s(session_id));
        m.insert("log_path".into(), s(log_path));
        m.insert("cwd".into(), s_opt(cwd));
        m.insert("agent".into(), s(agent));
        m.insert("custom_title".into(), s_opt(custom_title));
        m.insert("ai_title".into(), s_opt(ai_title));
        m.insert("slug".into(), s_opt(slug));
        m.insert("first_prompt".into(), s_opt(first_prompt));
        m.insert("last_prompt".into(), s_opt(last_prompt));
        m.insert("last_activity".into(), iso_opt(*last_activity));
        m.insert("brief".into(), b.as_ref().map_or(Value::Null, brief));
        // a set, sorted (`_clean`)
        m.insert("branches".into(), Value::Array(branches.iter().map(|b| s(b)).collect()));
        let edits: Map<String, Value> = edited_files.iter().map(|(k, v)| (k.clone(), iso_utc(*v))).collect();
        m.insert("edited_files".into(), Value::Object(edits));
        let hashes: Map<String, Value> = commit_hashes.iter().map(|(k, v)| (k.clone(), iso_utc(*v))).collect();
        m.insert("commit_hashes".into(), Value::Object(hashes));
        Value::Object(m)
    }
}

/// The collect-layer payload: the models, serialised field by field.
///
/// `asdict`-driven on both halves in Python, deliberately — a hand-written
/// key list is how a field added to `models.py` gets dropped from the payload
/// without anyone noticing (`tests/test_json_payload.py`). Derived
/// *properties* are not fields and are not swept up, so the one a consumer
/// cannot compute for itself — a Session's `title`, which folds four
/// candidate fields in order — is named explicitly beside them.
pub fn to_json(entries: &[RepoEntry], sessions: &[Session], since: DateTime<FixedOffset>, now: DateTime<Utc>) -> String {
    let mut payload = Map::new();
    payload.insert("since".into(), Value::String(iso(since)));
    payload.insert("generated_at".into(), iso_utc(now));
    payload.insert("repos".into(), Value::Array(entries.iter().map(model_json::repo_entry).collect()));
    let sessions: Vec<Value> = sessions
        .iter()
        .filter(|x| !x.edited_files.is_empty() || !x.commit_hashes.is_empty())
        .map(|x| {
            let mut v = model_json::session(x);
            if let Value::Object(m) = &mut v {
                m.insert("title".into(), Value::String(x.title()));
            }
            v
        })
        .collect();
    payload.insert("sessions".into(), Value::Array(sessions));
    dumps(&payload)
}

/// `round(sum(xs), 4)` where Python's `sum` of an empty iterable is the *int*
/// 0 — which `json.dumps` prints as `0`, not `0.0`.
fn rounded_sum(xs: &[f64]) -> Value {
    if xs.is_empty() {
        return Value::from(0);
    }
    float(py_round4(cost::py_sum(xs.iter().copied())))
}

fn by_model_json(by_model: &IndexMap<String, f64>) -> Value {
    Value::Object(by_model.iter().map(|(m, c)| (m.clone(), float(py_round4(*c)))).collect())
}

/// The cost payload.
///
/// Hand-written rather than `asdict`-driven, because `cost`'s view types are
/// not models: almost everything a consumer wants off a `SessionCost` is a
/// *property* over its held `UsageTotals`, and serialising the fields would
/// publish the fold instead of the figures. The guard is therefore a test that
/// the payload names every field *and* property of both view types, minus a
/// listed few — so a new one is a decision here, never an omission.
pub fn cost_json(
    projects: &[ProjectCost],
    window_start: Option<DateTime<FixedOffset>>,
    label: &str,
    now: DateTime<Utc>,
    order: Order,
) -> String {
    let mut payload = Map::new();
    payload.insert("window".into(), s(label));
    payload.insert("window_start".into(), window_start.map_or(Value::Null, |w| Value::String(iso(w))));
    payload.insert("generated_at".into(), iso_utc(now));
    // how the project and session lists below are ranked: "cost" or "recent"
    payload.insert("order".into(), s(order.name()));
    payload.insert(
        "disclaimer".into(),
        s("Notional Cost — API-equivalent load, not money paid. Real spend: claude.ai only."),
    );
    let costs: Vec<f64> = projects.iter().map(ProjectCost::cost).collect();
    payload.insert("total".into(), rounded_sum(&costs));
    payload.insert("projects".into(), Value::Array(projects.iter().map(project_json).collect()));
    dumps(&payload)
}

fn project_json(p: &ProjectCost) -> Value {
    let mut m = Map::new();
    // the Repo Entry identity sessions were bucketed by (worktrees fold into
    // their main checkout), so a consumer can join two windows' payloads on
    // something stabler than a display name
    m.insert("key".into(), s(&p.key));
    m.insert("name".into(), s(&p.name));
    m.insert("path".into(), s(&p.path));
    let costs: Vec<f64> = p.sessions.iter().map(SessionCost::cost).collect();
    m.insert("cost".into(), rounded_sum(&costs));
    m.insert("last_turn".into(), iso_opt(p.last_turn()));
    m.insert("brief_overhead".into(), float(py_round4(p.brief_overhead)));
    m.insert("brief_count".into(), Value::from(p.brief_count));
    m.insert("audit_overhead".into(), float(py_round4(p.audit_overhead)));
    m.insert("audit_count".into(), Value::from(p.audit_count));
    m.insert("by_model".into(), by_model_json(&p.by_model()));
    m.insert("sessions".into(), Value::Array(p.sessions.iter().map(session_cost_json).collect()));
    Value::Object(m)
}

fn session_cost_json(sc: &SessionCost) -> Value {
    let mut m = Map::new();
    m.insert("handle".into(), s(&sc.handle()));
    m.insert("session_id".into(), s(&sc.session.session_id));
    m.insert("title".into(), s(&sc.title()));
    // the Session Brief as a claim, hedges attached: a consumer that reads the
    // objective reads its status and staleness with it, never the bare
    // assertion.
    let brief = sc.session.brief.as_ref().map_or(Value::Null, |b| {
        let mut bm = Map::new();
        bm.insert("objective".into(), s(&b.objective));
        bm.insert("status".into(), s_opt(&b.status));
        bm.insert("stale".into(), Value::Bool(b.stale));
        Value::Object(bm)
    });
    m.insert("brief".into(), brief);
    m.insert("cost".into(), float(py_round4(sc.cost())));
    m.insert("by_model".into(), by_model_json(sc.by_model()));
    let tokens: Map<String, Value> =
        rates::BUCKETS.iter().zip(sc.tokens().as_array()).map(|(b, n)| (b.to_string(), Value::from(n))).collect();
    m.insert("tokens".into(), Value::Object(tokens));
    m.insert("turns".into(), Value::from(sc.turns()));
    // a turn the Rate Card could not price is counted apart, never at $0
    // (ADR 0002) — so the payload states it too, or a consumer reads `turns`
    // as the whole population
    m.insert("unpriced_turns".into(), Value::from(sc.unpriced_turns()));
    // transcripts folded into cost/tokens/turns above (ADR 0002 § subagent usage)
    m.insert("subagents".into(), Value::from(sc.subagents));
    m.insert("why".into(), s(sc.why()));
    let loop_costs: Vec<f64> = sc.loops.iter().map(|l| l.cost).collect();
    m.insert("loop_cost".into(), rounded_sum(&loop_costs));
    let loops: Vec<Value> = sc
        .loops
        .iter()
        .map(|l| {
            let mut lm = Map::new();
            lm.insert("label".into(), s(&l.label));
            lm.insert("iterations".into(), Value::from(l.iterations));
            lm.insert("turns".into(), Value::from(l.turns));
            lm.insert("cost".into(), float(py_round4(l.cost)));
            lm.insert("unpriced_turns".into(), Value::from(l.unpriced_turns));
            Value::Object(lm)
        })
        .collect();
    m.insert("loops".into(), Value::Array(loops));
    // The newest turn this row's figures counted, under its real field name
    // (`SessionCost.last_turn`) — what the view ranks `--recent` by and prints
    // as a row's recency. `last_activity` is the same value under the key this
    // payload has always used, kept because renaming it outright is a compat
    // break for scripts reading it; it means the log's mtime in the *inbox*
    // payload (ADR 0001 § the one log reader), and one key with two meanings
    // is what the honest name retires.
    m.insert("last_turn".into(), iso_opt(sc.last_turn));
    m.insert("last_activity".into(), iso_opt(sc.last_turn));
    Value::Object(m)
}

// ── output ─────────────────────────────────────────────────────────────────

/// Python's `print(text)`. A closed stdout is not an error worth a message.
fn print(out: &mut dyn Write, text: &str) {
    let _ = writeln!(out, "{text}");
}

/// Print through a pager when stdout is a terminal (less by default); plain
/// print otherwise, or if the pager can't be launched. `less_flags` is the
/// fallback when `$LESS` is unset (`-R` keeps colors; add `F` to quit
/// immediately when the content fits one screen).
///
/// The text goes to the pager as is — no trailing newline, unlike `print`.
fn page(text: &str, less_flags: &str, env: &Env, out: &mut dyn Write) {
    if !env.stdout_tty {
        print(out, text);
        return;
    }
    let mut cmd = match env.pager.as_deref().filter(|p| !p.is_empty()) {
        // `shell=True`
        Some(pager) => {
            let mut c = Process::new("/bin/sh");
            c.arg("-c").arg(pager);
            c
        }
        None => match install::which("less") {
            Some(less) => {
                let mut c = Process::new(less);
                c.arg(less_flags);
                c
            }
            None => {
                print(out, text);
                return;
            }
        },
    };
    cmd.env("LESS", env.less.as_deref().unwrap_or(less_flags)).stdin(Stdio::piped());
    let _ = out.flush();
    // the user quit the pager early, or it couldn't start: nothing to say
    if let Ok(mut child) = cmd.spawn() {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

// ── argparse ───────────────────────────────────────────────────────────────

/// The parsers, declared the way `cli.py` declares them, parsed by `clap`,
/// and rendered — help, usage and errors — as CPython 3.14's argparse renders
/// them (docs/rust-port-plan.md § 8 D5).
mod argparse {
    use super::{py_int, py_repr};
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    use clap::{Arg as ClapArg, ArgAction, ArgMatches, Command};
    use std::io::Write;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind {
        /// `action="store_true"`
        Flag,
        /// one string value
        Value,
        /// `type=int`
        Int,
    }

    /// One `add_argument` call.
    #[derive(Debug, Clone)]
    pub struct Arg {
        pub dest: &'static str,
        /// option strings in declaration order; empty for a positional
        pub flags: Vec<&'static str>,
        pub metavar: Option<&'static str>,
        /// `None` is `help=argparse.SUPPRESS`: parsed, never shown
        pub help: Option<String>,
        pub kind: Kind,
        /// a positional's `nargs="?"`
        pub optional: bool,
        pub choices: Vec<&'static str>,
    }

    impl Arg {
        pub fn positional(dest: &'static str, optional: bool, help: &str) -> Arg {
            Arg {
                dest,
                flags: Vec::new(),
                metavar: None,
                help: Some(help.to_string()),
                kind: Kind::Value,
                optional,
                choices: Vec::new(),
            }
        }

        pub fn flag(dest: &'static str, flags: &[&'static str], help: &str) -> Arg {
            Arg {
                dest,
                flags: flags.to_vec(),
                metavar: None,
                help: Some(help.to_string()),
                kind: Kind::Flag,
                optional: true,
                choices: Vec::new(),
            }
        }

        pub fn value(dest: &'static str, flags: &[&'static str], help: &str) -> Arg {
            Arg { kind: Kind::Value, ..Arg::flag(dest, flags, help) }
        }

        pub fn metavar(mut self, m: &'static str) -> Arg {
            self.metavar = Some(m);
            self
        }

        pub fn int(mut self) -> Arg {
            self.kind = Kind::Int;
            self
        }

        pub fn hidden(mut self) -> Arg {
            self.help = None;
            self
        }

        pub fn choices(mut self, c: &[&'static str]) -> Arg {
            self.choices = c.to_vec();
            self
        }

        fn is_positional(&self) -> bool {
            self.flags.is_empty()
        }

        /// `_metavar_formatter`: the metavar, else `{a,b}` for choices, else
        /// the default (`dest` for a positional, `DEST` for an option).
        fn metavar_text(&self) -> String {
            if let Some(m) = self.metavar {
                return m.to_string();
            }
            if !self.choices.is_empty() {
                return format!("{{{}}}", self.choices.join(","));
            }
            if self.is_positional() { self.dest.to_string() } else { self.dest.to_uppercase() }
        }

        /// `_get_action_name`: `-U/--context` for an option, the metavar or
        /// dest for a positional.
        fn action_name(&self) -> String {
            if self.is_positional() {
                self.metavar.unwrap_or(self.dest).to_string()
            } else {
                self.flags.join("/")
            }
        }
    }

    /// One `argparse.ArgumentParser`.
    #[derive(Debug, Clone)]
    pub struct Parser {
        pub prog: String,
        pub description: Option<String>,
        pub epilog: Option<String>,
        /// `RawDescriptionHelpFormatter`: description and epilog kept verbatim
        pub raw: bool,
        /// every `add_argument`, in order; `-h/--help` is implied first
        pub args: Vec<Arg>,
    }

    /// What `parse_args` produced: values, or a finished exit (help printed,
    /// or an error printed).
    pub enum Parsed {
        Args(ArgMatches),
        Exit(i32),
    }

    fn help_arg() -> Arg {
        Arg::flag("help", &["-h", "--help"], "show this help message and exit")
    }

    impl Parser {
        fn all_args(&self) -> Vec<Arg> {
            let mut all = vec![help_arg()];
            all.extend(self.args.iter().cloned());
            all
        }

        fn command(&self) -> Command {
            let mut cmd = Command::new("standup")
                .no_binary_name(true)
                .disable_help_flag(true)
                .disable_version_flag(true)
                .infer_long_args(true)
                .args_override_self(true);
            let mut index = 0;
            for a in self.all_args() {
                let mut c = ClapArg::new(a.dest);
                if a.is_positional() {
                    index += 1;
                    // required-ness is checked after `-h`, as argparse does
                    c = c.index(index).action(ArgAction::Set).allow_negative_numbers(true);
                } else {
                    for f in &a.flags {
                        if let Some(long) = f.strip_prefix("--") {
                            c = c.long(long);
                        } else if let Some(short) = f.strip_prefix('-') {
                            c = c.short(short.chars().next().expect("a short flag has a letter"));
                        }
                    }
                    c = match a.kind {
                        Kind::Flag => c.action(ArgAction::SetTrue),
                        _ => c.action(ArgAction::Set).num_args(1).allow_negative_numbers(true),
                    };
                }
                if a.kind == Kind::Int {
                    c = c.value_parser(|v: &str| py_int(v).ok_or_else(|| "invalid int".to_string()));
                } else if !a.choices.is_empty() {
                    c = c.value_parser(clap::builder::PossibleValuesParser::new(a.choices.clone()));
                }
                if a.help.is_none() {
                    c = c.hide(true);
                }
                cmd = cmd.arg(c);
            }
            cmd
        }

        /// The spec an error names: its first word, brackets stripped, matched
        /// against option strings, then dest, then metavar.
        fn arg_named(&self, word: &str) -> Option<Arg> {
            let word = word.split_whitespace().next().unwrap_or("");
            let bare = word.trim_matches(|c| matches!(c, '<' | '>' | '[' | ']' | '.'));
            let all = self.all_args();
            all.iter()
                .find(|a| a.flags.contains(&bare))
                .or_else(|| all.iter().find(|a| a.dest.eq_ignore_ascii_case(bare)))
                .or_else(|| all.iter().find(|a| a.metavar.is_some_and(|m| m.eq_ignore_ascii_case(bare))))
                .cloned()
        }

        /// argparse's `ambiguous option` check, which `clap`'s prefix
        /// inference reports as an unknown argument instead.
        fn ambiguous(&self, argv: &[String]) -> Option<String> {
            let longs: Vec<&str> =
                self.all_args().iter().flat_map(|a| a.flags.clone()).filter(|f| f.starts_with("--")).collect();
            for arg in argv {
                if arg == "--" {
                    break;
                }
                if !arg.starts_with("--") {
                    continue;
                }
                let name = arg.split('=').next().unwrap_or(arg);
                if longs.contains(&name) {
                    continue;
                }
                let hits: Vec<&str> = longs.iter().copied().filter(|l| l.starts_with(name)).collect();
                if hits.len() > 1 {
                    return Some(format!("ambiguous option: {arg} could match {}", hits.join(", ")));
                }
            }
            None
        }

        /// `parse_args(argv)`: values, or the help / error argparse prints.
        pub fn parse(&self, argv: &[String], columns: usize, color: bool, out: &mut dyn Write, err: &mut dyn Write) -> Parsed {
            if let Some(msg) = self.ambiguous(argv) {
                return self.error(&msg, columns, color, err);
            }
            let mut argv = argv.to_vec();
            // argparse collects every unrecognised token and names them all at
            // the end; clap stops at the first, so drop it and parse again
            let mut extras: Vec<String> = Vec::new();
            loop {
                match self.command().try_get_matches_from(&argv) {
                    Ok(m) => {
                        if m.get_flag("help") {
                            let _ = out.write_all(self.format_help(columns, color).as_bytes());
                            return Parsed::Exit(0);
                        }
                        let missing: Vec<String> = self
                            .args
                            .iter()
                            .filter(|a| a.is_positional() && !a.optional && !m.contains_id(a.dest))
                            .map(Arg::action_name)
                            .collect();
                        if !missing.is_empty() {
                            let msg = format!("the following arguments are required: {}", missing.join(", "));
                            return self.error(&msg, columns, color, err);
                        }
                        if !extras.is_empty() {
                            return self.error(&format!("unrecognized arguments: {}", extras.join(" ")), columns, color, err);
                        }
                        return Parsed::Args(m);
                    }
                    Err(e) => {
                        let invalid_arg = context_str(&e, ContextKind::InvalidArg);
                        match e.kind() {
                            ErrorKind::UnknownArgument => {
                                let bad = invalid_arg.unwrap_or_default();
                                let at = argv.iter().position(|a| *a == bad).or_else(|| {
                                    argv.iter().position(|a| !bad.is_empty() && a.starts_with(&bad))
                                });
                                match at {
                                    Some(i) => extras.push(argv.remove(i)),
                                    None => {
                                        extras.push(bad);
                                        return self.error(
                                            &format!("unrecognized arguments: {}", extras.join(" ")),
                                            columns,
                                            color,
                                            err,
                                        );
                                    }
                                }
                            }
                            ErrorKind::InvalidValue | ErrorKind::ValueValidation => {
                                let value = context_str(&e, ContextKind::InvalidValue).unwrap_or_default();
                                let spec = invalid_arg.as_deref().and_then(|w| self.arg_named(w));
                                let msg = match spec {
                                    Some(a) if value.is_empty() && e.kind() == ErrorKind::InvalidValue => {
                                        format!("argument {}: expected one argument", a.action_name())
                                    }
                                    Some(a) if a.kind == Kind::Int => {
                                        format!("argument {}: invalid int value: {}", a.action_name(), py_repr(&value))
                                    }
                                    Some(a) if !a.choices.is_empty() => {
                                        let choices: Vec<String> = a.choices.iter().map(|c| py_repr(c)).collect();
                                        format!(
                                            "argument {}: invalid choice: {} (choose from {})",
                                            a.action_name(),
                                            py_repr(&value),
                                            choices.join(", ")
                                        )
                                    }
                                    _ => clap_message(&e),
                                };
                                return self.error(&msg, columns, color, err);
                            }
                            // `--json=1`: a value handed to a flag
                            ErrorKind::TooManyValues => {
                                let value = context_str(&e, ContextKind::InvalidValue).unwrap_or_default();
                                let msg = match invalid_arg.as_deref().and_then(|w| self.arg_named(w)) {
                                    Some(a) if a.kind == Kind::Flag => format!(
                                        "argument {}: ignored explicit argument {}",
                                        a.action_name(),
                                        py_repr(&value)
                                    ),
                                    _ => clap_message(&e),
                                };
                                return self.error(&msg, columns, color, err);
                            }
                            _ => return self.error(&clap_message(&e), columns, color, err),
                        }
                    }
                }
            }
        }

        /// `parser.error(message)`: the usage, then `prog: error: message`,
        /// on stderr; exit 2.
        pub fn error(&self, message: &str, columns: usize, color: bool, err: &mut dyn Write) -> Parsed {
            let _ = err.write_all(self.format_usage(columns, color).as_bytes());
            let _ = writeln!(err, "{}: error: {message}", self.prog);
            Parsed::Exit(2)
        }

        pub fn format_usage(&self, columns: usize, color: bool) -> String {
            let f = Formatter::new(self, columns, color);
            finish(&f.usage())
        }

        pub fn format_help(&self, columns: usize, color: bool) -> String {
            let f = Formatter::new(self, columns, color);
            let mut parts = vec![f.usage()];
            if let Some(d) = &self.description {
                parts.push(f.text(d, self.raw));
            }
            let all = self.all_args();
            let shown: Vec<&Arg> = all.iter().filter(|a| a.help.is_some()).collect();
            let positionals: Vec<&Arg> = shown.iter().copied().filter(|a| a.is_positional()).collect();
            let optionals: Vec<&Arg> = shown.iter().copied().filter(|a| !a.is_positional()).collect();
            parts.push(f.section("positional arguments", &positionals));
            parts.push(f.section("options", &optionals));
            if let Some(e) = &self.epilog {
                parts.push(f.text(e, self.raw));
            }
            finish(&parts.concat())
        }
    }

    /// `HelpFormatter.format_help`'s tail: three-plus newlines fold to two,
    /// outer newlines go, one is added.
    fn finish(help: &str) -> String {
        if help.is_empty() {
            return String::new();
        }
        let mut s = help.to_string();
        while s.contains("\n\n\n") {
            s = s.replace("\n\n\n", "\n\n");
        }
        format!("{}\n", s.trim_matches('\n'))
    }

    fn context_str(e: &clap::Error, kind: ContextKind) -> Option<String> {
        match e.get(kind) {
            Some(ContextValue::String(s)) => Some(s.clone()),
            Some(ContextValue::Strings(v)) => v.first().cloned(),
            _ => None,
        }
    }

    /// A clap error argparse has no word for: clap's own first line, its
    /// `error: ` prefix dropped (argparse adds its own).
    fn clap_message(e: &clap::Error) -> String {
        let text = e.render().to_string();
        let first = text.lines().next().unwrap_or("").trim();
        first.strip_prefix("error: ").unwrap_or(first).to_string()
    }

    /// CPython 3.14's `_colorize.Argparse` theme, or all-empty.
    struct Colors {
        usage: &'static str,
        prog: &'static str,
        heading: &'static str,
        summary_long_option: &'static str,
        summary_short_option: &'static str,
        summary_label: &'static str,
        summary_action: &'static str,
        long_option: &'static str,
        short_option: &'static str,
        label: &'static str,
        action: &'static str,
        reset: &'static str,
    }

    impl Colors {
        fn new(on: bool) -> Colors {
            if !on {
                return Colors {
                    usage: "",
                    prog: "",
                    heading: "",
                    summary_long_option: "",
                    summary_short_option: "",
                    summary_label: "",
                    summary_action: "",
                    long_option: "",
                    short_option: "",
                    label: "",
                    action: "",
                    reset: "",
                };
            }
            Colors {
                usage: "\x1b[1;34m",
                prog: "\x1b[1;35m",
                heading: "\x1b[1;34m",
                summary_long_option: "\x1b[36m",
                summary_short_option: "\x1b[32m",
                summary_label: "\x1b[33m",
                summary_action: "\x1b[32m",
                long_option: "\x1b[1;36m",
                short_option: "\x1b[1;32m",
                label: "\x1b[1;33m",
                action: "\x1b[1;32m",
                reset: "\x1b[0m",
            }
        }
    }

    /// `_colorize.decolor`.
    fn decolor(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(i) = rest.find("\x1b[") {
            out.push_str(&rest[..i]);
            let tail = &rest[i + 2..];
            match tail.find(|c: char| !(c.is_ascii_digit() || c == ';')) {
                Some(j) if tail[j..].starts_with('m') => rest = &tail[j + 1..],
                _ => {
                    out.push_str("\x1b[");
                    rest = tail;
                }
            }
        }
        out.push_str(rest);
        out
    }

    fn clen(s: &str) -> i64 {
        decolor(s).chars().count() as i64
    }

    /// `HelpFormatter`, at the top level (indent 0) and one section deep (2).
    struct Formatter<'a> {
        parser: &'a Parser,
        width: i64,
        max_help_position: i64,
        t: Colors,
        action_max_length: i64,
    }

    impl<'a> Formatter<'a> {
        fn new(parser: &'a Parser, columns: usize, color: bool) -> Formatter<'a> {
            let width = columns as i64 - 2;
            let t = Colors::new(color);
            let mut f = Formatter {
                parser,
                width,
                max_help_position: 24.min((width - 20).max(4)),
                t,
                action_max_length: 0,
            };
            // `add_argument`: the longest invocation, at the section indent
            f.action_max_length = parser
                .all_args()
                .iter()
                .filter(|a| a.help.is_some())
                .map(|a| clen(&f.invocation(a)) + 2)
                .max()
                .unwrap_or(0);
            f
        }

        /// `_get_actions_usage_parts`: `(parts, pos_start)`.
        fn usage_parts(&self) -> (Vec<String>, usize) {
            let t = &self.t;
            let all = self.parser.all_args();
            let shown: Vec<&Arg> = all.iter().filter(|a| a.help.is_some()).collect();
            let mut parts = Vec::new();
            for a in shown.iter().filter(|a| !a.is_positional()) {
                let os = a.flags[0];
                let c = if os.chars().count() > 2 { t.summary_long_option } else { t.summary_short_option };
                let part = match a.kind {
                    Kind::Flag => format!("{c}{os}{}", t.reset),
                    _ => format!("{c}{os} {}{}{}", t.summary_label, a.metavar_text(), t.reset),
                };
                parts.push(format!("[{part}]"));
            }
            let pos_start = parts.len();
            for a in shown.iter().filter(|a| a.is_positional()) {
                let args = if a.optional { format!("[{}]", a.metavar_text()) } else { a.metavar_text() };
                parts.push(format!("{}{args}{}", t.summary_action, t.reset));
            }
            (parts, pos_start)
        }

        /// `_format_usage`, prefix `usage: `.
        fn usage(&self) -> String {
            let t = &self.t;
            let prefix = "usage: ";
            let prog = self.parser.prog.as_str();
            let (parts, pos_start) = self.usage_parts();
            let mut usage = std::iter::once(prog.to_string()).chain(parts.iter().cloned()).collect::<Vec<_>>().join(" ");
            let text_width = self.width;
            if prefix.len() as i64 + clen(&usage) > text_width {
                let opt_parts = &parts[..pos_start];
                let pos_parts = &parts[pos_start..];
                let get_lines = |parts: &[String], indent: &str, prefix: Option<&str>| -> Vec<String> {
                    let mut lines: Vec<String> = Vec::new();
                    let mut line: Vec<&str> = Vec::new();
                    let indent_length = indent.chars().count() as i64;
                    let mut line_len = match prefix {
                        Some(p) => p.chars().count() as i64 - 1,
                        None => indent_length - 1,
                    };
                    for part in parts {
                        let part_len = clen(part);
                        if line_len + 1 + part_len > text_width && !line.is_empty() {
                            lines.push(format!("{indent}{}", line.join(" ")));
                            line.clear();
                            line_len = indent_length - 1;
                        }
                        line.push(part);
                        line_len += part_len + 1;
                    }
                    if !line.is_empty() {
                        lines.push(format!("{indent}{}", line.join(" ")));
                    }
                    if prefix.is_some() && !lines.is_empty() {
                        lines[0] = lines[0].chars().skip(indent_length as usize).collect();
                    }
                    lines
                };
                let prog_len = clen(prog);
                let with_prog = |rest: &[String]| -> Vec<String> {
                    std::iter::once(prog.to_string()).chain(rest.iter().cloned()).collect()
                };
                let lines: Vec<String> = if (prefix.len() as i64 + prog_len) as f64 <= 0.75 * text_width as f64 {
                    let indent = " ".repeat((prefix.len() as i64 + prog_len + 1) as usize);
                    if !opt_parts.is_empty() {
                        let mut lines = get_lines(&with_prog(opt_parts), &indent, Some(prefix));
                        lines.extend(get_lines(pos_parts, &indent, None));
                        lines
                    } else if !pos_parts.is_empty() {
                        get_lines(&with_prog(pos_parts), &indent, Some(prefix))
                    } else {
                        vec![prog.to_string()]
                    }
                } else {
                    let indent = " ".repeat(prefix.len());
                    let mut lines = get_lines(&parts, &indent, None);
                    if lines.len() > 1 {
                        lines = get_lines(opt_parts, &indent, None);
                        lines.extend(get_lines(pos_parts, &indent, None));
                    }
                    std::iter::once(prog.to_string()).chain(lines).collect()
                };
                usage = lines.join("\n");
            }
            let rest = usage.strip_prefix(prog).unwrap_or(&usage);
            format!("{}{prefix}{}{}{prog}{}{rest}\n\n", t.usage, t.reset, t.prog, t.reset)
        }

        /// `_format_text` at indent 0.
        fn text(&self, text: &str, raw: bool) -> String {
            let body = if raw {
                text.to_string()
            } else {
                let width = self.width.max(11);
                let collapsed = collapse_ws(text);
                super::textwrap::wrap(&collapsed, width).join("\n")
            };
            format!("{body}\n\n")
        }

        /// A section: heading, then each argument's entry at indent 2.
        fn section(&self, heading: &str, args: &[&Arg]) -> String {
            let items: String = args.iter().map(|a| self.action(a)).collect();
            if items.is_empty() {
                return String::new();
            }
            format!("\n{}{heading}:{}\n{items}\n", self.t.heading, self.t.reset)
        }

        /// `_format_action_invocation`.
        fn invocation(&self, a: &Arg) -> String {
            let t = &self.t;
            if a.is_positional() {
                return format!("{}{}{}", t.action, a.metavar_text(), t.reset);
            }
            let strings: Vec<String> = a
                .flags
                .iter()
                .map(|f| {
                    let c = if f.chars().count() > 2 { t.long_option } else { t.short_option };
                    format!("{c}{f}{}", t.reset)
                })
                .collect();
            let joined = strings.join(", ");
            match a.kind {
                Kind::Flag => joined,
                _ => format!("{joined} {}{}{}", t.label, a.metavar_text(), t.reset),
            }
        }

        /// `_format_action` at indent 2.
        fn action(&self, a: &Arg) -> String {
            let indent = 2_i64;
            let help_position = (self.action_max_length + 2).min(self.max_help_position);
            let help_width = (self.width - help_position).max(11);
            let action_width = help_position - indent - 2;
            let header = self.invocation(a);
            let header_plain = decolor(&header);
            let help = a.help.as_deref().unwrap_or("");
            let pad = |n: i64| " ".repeat(n.max(0) as usize);
            let mut out = String::new();
            let indent_first = if help.is_empty() {
                out.push_str(&format!("{}{header}\n", pad(indent)));
                0
            } else if header_plain.chars().count() as i64 <= action_width {
                let fill = pad(action_width - header_plain.chars().count() as i64);
                out.push_str(&format!("{}{header}{fill}  ", pad(indent)));
                0
            } else {
                out.push_str(&format!("{}{header}\n", pad(indent)));
                help_position
            };
            if !help.trim().is_empty() {
                let lines = super::textwrap::wrap(&collapse_ws(help), help_width);
                if let Some((first, rest)) = lines.split_first() {
                    out.push_str(&format!("{}{first}\n", pad(indent_first)));
                    for line in rest {
                        out.push_str(&format!("{}{line}\n", pad(help_position)));
                    }
                }
            } else if !out.ends_with('\n') {
                out.push('\n');
            }
            out
        }
    }

    /// `re.sub(r'\s+', ' ', text, flags=re.ASCII).strip()`.
    fn collapse_ws(text: &str) -> String {
        text.split([' ', '\t', '\n', '\r', '\x0b', '\x0c'])
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A port of CPython's `textwrap.TextWrapper` with its defaults
/// (`break_on_hyphens`, `break_long_words`, `drop_whitespace`) — what
/// argparse wraps help with. Lengths are code points, as Python's.
mod textwrap {
    fn is_ws(c: char) -> bool {
        matches!(c, '\t' | '\n' | '\x0b' | '\x0c' | '\r' | ' ')
    }

    /// `\w`: alphanumeric or underscore.
    fn is_word(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    /// `[^\d\W]`: a word character that is not a decimal digit.
    fn is_letter(c: char) -> bool {
        is_word(c) && !c.is_numeric()
    }

    /// `[\w!"'&.,?]`
    fn is_word_punct(c: char) -> bool {
        is_word(c) || matches!(c, '!' | '"' | '\'' | '&' | '.' | ',' | '?')
    }

    /// `-{2,}\w` starting at `i`.
    fn em_dash_at(s: &[char], i: usize) -> bool {
        let mut j = i;
        while j < s.len() && s[j] == '-' {
            j += 1;
        }
        j - i >= 2 && j < s.len() && is_word(s[j])
    }

    /// `TextWrapper._split`: `wordsep_re` chunks — whitespace runs, em-dashes
    /// between words, and words broken after a hyphen between two letters.
    pub fn split(text: &str) -> Vec<String> {
        let s: Vec<char> = text.chars().collect();
        let n = s.len();
        let at = |k: usize| s.get(k).copied();
        let letter = |k: usize| at(k).is_some_and(is_letter);
        let mut chunks = Vec::new();
        let mut i = 0;
        while i < n {
            let end = if is_ws(s[i]) {
                let mut j = i;
                while j < n && is_ws(s[j]) {
                    j += 1;
                }
                j
            } else if i > 0 && is_word_punct(s[i - 1]) && em_dash_at(&s, i) {
                let mut j = i;
                while j < n && s[j] == '-' {
                    j += 1;
                }
                j
            } else {
                let mut found = n;
                for j in i + 1..=n {
                    // hyphenated word: `-` after two letters (or letter-hyphen-
                    // letter), before letter, optional hyphen, letter
                    if at(j) == Some('-') {
                        let behind = (j >= 2 && letter(j - 2) && letter(j - 1))
                            || (j >= 3 && letter(j - 3) && at(j - 2) == Some('-') && letter(j - 1));
                        let ahead =
                            letter(j + 1) && (letter(j + 2) || (at(j + 2) == Some('-') && letter(j + 3)));
                        if behind && ahead {
                            found = j + 1;
                            break;
                        }
                    }
                    // end of word
                    if j == n || is_ws(s[j]) {
                        found = j;
                        break;
                    }
                    // em-dash
                    if is_word_punct(s[j - 1]) && em_dash_at(&s, j) {
                        found = j;
                        break;
                    }
                }
                found
            };
            chunks.push(s[i..end].iter().collect());
            i = end;
        }
        chunks
    }

    fn len(s: &str) -> i64 {
        s.chars().count() as i64
    }

    fn is_blank(s: &str) -> bool {
        s.chars().all(|c| c.is_whitespace())
    }

    /// `textwrap.wrap(text, width)`.
    pub fn wrap(text: &str, width: i64) -> Vec<String> {
        let mut chunks: Vec<String> = split(text);
        chunks.reverse();
        let mut lines: Vec<String> = Vec::new();
        while !chunks.is_empty() {
            let mut cur_line: Vec<String> = Vec::new();
            let mut cur_len = 0_i64;
            if chunks.last().is_some_and(|c| is_blank(c)) && !lines.is_empty() {
                chunks.pop();
            }
            while let Some(last) = chunks.last() {
                let l = len(last);
                if cur_len + l <= width {
                    cur_len += l;
                    cur_line.push(chunks.pop().expect("checked above"));
                } else {
                    break;
                }
            }
            if chunks.last().is_some_and(|c| len(c) > width) {
                handle_long_word(&mut chunks, &mut cur_line, cur_len, width);
                cur_len = cur_line.iter().map(|c| len(c)).sum();
            }
            if cur_line.last().is_some_and(|c| is_blank(c)) {
                cur_len -= len(cur_line.last().expect("checked above"));
                cur_line.pop();
            }
            let _ = cur_len;
            if !cur_line.is_empty() {
                lines.push(cur_line.concat());
            }
        }
        lines
    }

    fn handle_long_word(chunks: &mut [String], cur_line: &mut Vec<String>, cur_len: i64, width: i64) {
        let space_left = if width < 1 { 1 } else { width - cur_len };
        let last = chunks.len() - 1;
        let chunk: Vec<char> = chunks[last].chars().collect();
        let mut end = space_left.max(0) as usize;
        if len(&chunks[last]) > space_left {
            // break after the last hyphen, if there are non-hyphens before it
            let limit = end.min(chunk.len());
            if let Some(h) = chunk[..limit].iter().rposition(|c| *c == '-') {
                if h > 0 && chunk[..h].iter().any(|c| *c != '-') {
                    end = h + 1;
                }
            }
        }
        let end = end.min(chunk.len());
        cur_line.push(chunk[..end].iter().collect());
        chunks[last] = chunk[end..].iter().collect();
    }
}

// ── the parsers ────────────────────────────────────────────────────────────

use argparse::{Arg, Parsed, Parser};

/// `universe.add_projects_dir_argument(parser)`: the hidden `--projects-dir`
/// and `--codex-dir` overrides — one per log root (ADR 0001 § two dialects,
/// one reading). Hidden is a decision, not an omission (CLAUDE.md § CLI
/// help).
fn projects_dir_args() -> Vec<Arg> {
    vec![
        Arg::value("projects_dir", &["--projects-dir"], "").hidden(),
        Arg::value("codex_dir", &["--codex-dir"], "").hidden(),
    ]
}

fn with_roots(mut args: Vec<Arg>) -> Vec<Arg> {
    args.extend(projects_dir_args());
    args
}

/// The inbox's epilog: the subcommand list (CLAUDE.md § CLI help must stay
/// complete) and the two-grammar rule (ADR 0005 § two grammars).
const INBOX_EPILOG: &str = "subcommands:
  diff, d [repo]     the Attributed Diff: this repo's Active Work as
                     unified diffs, grouped under the session that
                     authored each hunk. @<hash> reads one commit
  cost, c [repo]     Notional Cost by project/session (not real money);
                     the drill-down flags Loops (repeated tool-call grinds)
  session, s [hdl]   read a session's Transcript (prompts + responses,
                     Claude Code or Codex alike);
                     Loop calls are gutter-marked ⟳. No handle: the newest
                     session in the repo you're standing in
  audit, a <handle>  Expert Panel audit of one session: scriptable Loops,
                     LLM-as-CPU turns, recurrence, and a Handoff Prompt
                     (on-demand; billed to your Claude subscription)
  watch, w [repo]    live feed of a repo while an agent works: edits
                     typed out as they land, commits, prompts, and
                     unattributed changes, plus each session's live
                     Activity State (interactive; q quits)
  completion zsh     print the zsh completion script (see the README)
  install            set up the Session Brief Stop hook (machine-wide)
  uninstall          remove the Session Brief Stop hook

a [repo] is a Project Handle — the underlined letters of a project's name
in the inbox (`pm` for ProjectManagement, `st` for standup) — or a path
(`.`, ../other). An ambiguous handle errors and lists the candidates.

two spellings, one meaning: a repo can lead instead of follow, so
`standup tt diff` == `standup diff tt`, and likewise for cost, watch and
session (`standup tt session` = tt's newest). Verb-first is a lens over
every project (`standup cost` prices them all); repo-first is one repo at
higher magnification. `audit` is verb-first only — it is the one view that
spends, so it always names its session.

run `standup <subcommand> -h` for a subcommand's options.";

fn inbox_parser() -> Parser {
    Parser {
        prog: "standup".into(),
        description: Some(
            "Morning triage inbox for Claude Code and Codex activity across \
             your repos: which repos have pending work, and which session \
             of which agent did it. A Codex session is tagged `codex` \
             wherever it is named; Claude Code sessions carry no tag."
                .into(),
        ),
        epilog: Some(INBOX_EPILOG.into()),
        raw: true,
        args: with_roots(vec![
            Arg::positional(
                "repo",
                true,
                "Project Handle (the underlined letters of a name in the \
                 inbox), full name, or a path, for a drill-down",
            ),
            Arg::flag(
                "all",
                &["-a", "--all"],
                &format!(
                    "also show work done — pushed, or committed in a \
                     repo with no remote — within the recent window \
                     (default {RECENT_WINDOW_DAYS}d)"
                ),
            ),
            Arg::value("since", &["-s", "--since"], "override the recent window (yesterday, 3d, 12h, 2w, ISO date)"),
            Arg::flag("json", &["-j", "--json"], "structured output for scripts/TUI"),
        ]),
    }
}

fn cost_parser() -> Parser {
    Parser {
        prog: "standup cost".into(),
        description: Some(
            "Notional Cost by project and session (not real money), \
             Claude Code and Codex sessions priced side by side from one \
             Rate Card; a model the card has no row for is flagged \
             unpriced, never counted at $0. \
             A session's figure includes the subagents it spawned — their \
             transcripts carry usage the parent log never echoes — marked \
             'incl N subagents' in the drill-down. \
             The per-session drill-down carries each Session's Brief \
             objective when one exists (~-marked as a claim, hedged when \
             stale), and flags Loops — repeated \
             tool-call grinds — with each Loop's share of the session's \
             cost (a measured carve-out, not a projected saving)."
                .into(),
        ),
        epilog: None,
        raw: false,
        args: with_roots(vec![
            Arg::positional(
                "repo",
                true,
                "Project Handle (the underlined letters of a name in the \
                 overview), full name, or a path, for a per-session drill-down",
            ),
            Arg::value(
                "since",
                &["-s", "--since"],
                "window override (3d, 2w, ISO date, or 'all'); default: this calendar month",
            ),
            // `-l` as in *latest first*: the honest letter `-r` is `--raw`
            // globally, and `-R` is reserved as its negation (ADR 0005 § short
            // option letters)
            Arg::flag(
                "recent",
                &["-l", "--recent"],
                "order by recency — newest counted turn first — instead of \
                 cost: sessions in the drill-down, projects in the overview",
            ),
            Arg::flag("json", &["-j", "--json"], "structured output"),
            Arg::flag("no_pager", &["-P", "--no-pager"], "print instead of opening a pager"),
        ]),
    }
}

fn audit_parser() -> Parser {
    Parser {
        prog: "standup audit".into(),
        description: Some(
            "Audit one session for automatable cost \
             (ADR 0003 § the Audit): prints its \
             free deterministic Loops, then a fixed Expert Panel \
             (4 parallel Sonnet Experts + an Opus concluder, billed to \
             your Claude subscription) judges LLM-as-CPU turns, prompt \
             structure, and recurrence across same-repo siblings, ending \
             in a paste-ready Handoff Prompt. Standup never writes the \
             script itself. The Audit is stored durably and re-rendered \
             on later runs; its cost is recorded as Audit Overhead."
                .into(),
        ),
        epilog: None,
        raw: false,
        args: with_roots(vec![
            Arg::positional("handle", false, "any unambiguous session id prefix (from `standup cost <repo>`)"),
            Arg::flag(
                "refresh",
                &["--refresh"],
                "regenerate even if a stored Audit exists (no short form: \
                 it spends your subscription, so it costs the whole word)",
            ),
            Arg::flag("no_pager", &["-P", "--no-pager"], "print instead of paging"),
        ]),
    }
}

fn completion_parser() -> Parser {
    Parser {
        prog: "standup completion".into(),
        description: Some(
            "Print a shell completion script on stdout. It completes \
             subcommands, flags, Project Handles, and Session Handles — \
             the two things worth not typing. See the README for where \
             to install it."
                .into(),
        ),
        epilog: None,
        raw: false,
        args: vec![Arg::positional("shell", false, "the shell to generate for (zsh only)").choices(&["zsh"])],
    }
}

fn session_parser() -> Parser {
    Parser {
        prog: "standup session".into(),
        description: Some(
            "Read a session's Transcript (prompts + responses) — a \
             Claude Code session or a Codex one, whichever the handle \
             names. Leads with the Session Brief when one exists; tool calls \
             collapse to one-liners (--tools prints each one's whole \
             input, never its result), and calls belonging to a detected \
             Loop are gutter-marked ⟳. With no handle: the most recent \
             session in the repo you are standing in — or in the repo \
             you name with --in."
                .into(),
        ),
        epilog: None,
        raw: false,
        args: with_roots(vec![
            Arg::positional(
                "handle",
                true,
                "any unambiguous session id prefix (from `standup cost <repo>`); \
                 omit for the newest session in the current repo",
            ),
            Arg::value(
                "in_repo",
                &["-i", "--in"],
                "the verb-first spelling of `standup <repo> session`: with no \
                 handle, the newest session in this project instead of the \
                 current directory; with a handle, a check that the handle is \
                 one of that project's sessions",
            )
            .metavar("REPO"),
            Arg::flag("thinking", &["-t", "--thinking"], "include hidden thinking blocks"),
            // no short letter: `-t` is `--thinking` globally, and `-T` is
            // reserved for a negation under ADR 0005 § short option letters
            Arg::flag(
                "tools",
                &["--tools"],
                "print each tool call's whole input beneath its one-liner \
                 (never its result)",
            ),
            Arg::flag("raw", &["-r", "--raw"], "dump the untouched session JSONL"),
            Arg::flag("no_pager", &["-P", "--no-pager"], "print instead of opening a pager"),
        ]),
    }
}

fn diff_parser() -> Parser {
    Parser {
        prog: "standup diff".into(),
        description: Some(
            "The Attributed Diff: a repo's Active Work as reviewable \
             unified diffs, grouped under the session that authored \
             each one — the drill-down at one more magnification. Every \
             hunk carries its own attribution, so a file two sessions \
             touched does not silently credit the later one: a hunk that \
             disagrees with the header it sits under is marked (~shared \
             when no single session accounts for it, ~unaccounted when \
             nobody's edits do). Scope is uncommitted change, staged and \
             unstaged both; name a commit with @<hash> to read one that \
             already landed."
                .into(),
        ),
        epilog: None,
        raw: false,
        args: with_roots(vec![
            Arg::positional(
                "repo",
                true,
                "Project Handle (the underlined letters of a name in the \
                 inbox), full name, or a path; defaults to the current directory",
            ),
            Arg::positional(
                "ref",
                true,
                "@<hash> for one commit's diff, or a Session Handle to keep \
                 only the hunks that session accounts for",
            ),
            Arg::flag(
                "stat",
                &["-n", "--stat"],
                "per-file counts only, with each file's attribution digest \
                 instead of hunk bodies",
            ),
            Arg::value(
                "context",
                &["-U", "--context"],
                &format!("lines of context around each hunk (default {})", diffview::CONTEXT_DEFAULT),
            )
            .metavar("N")
            .int(),
            Arg::flag(
                "no_wrap",
                &["-W", "--no-wrap"],
                "clip a body line wider than the terminal at the right edge \
                 instead of folding it onto further rows (marked ↳)",
            ),
            Arg::flag("no_pager", &["-P", "--no-pager"], "print instead of opening a pager"),
        ]),
    }
}

fn watch_parser() -> Parser {
    Parser {
        prog: "standup watch".into(),
        description: Some(
            "Watch a repo live while an agent works in it: an interleaved \
             feed of every Live Session's activity — file edits (typed out \
             as they land; consecutive edits to one file fold into a \
             single Change Run that evolves, marked ×N for the tool calls \
             it folded), Calls (every tool call that changes no file — a \
             shell one-liner (Bash, or Codex's exec_command), an MCP \
             request, a web fetch, a subagent — \
             with its argument and a ✓/✗ when it returns; local reads \
             stay silent), your prompts as chapter \
             rules, commits (with their diff), pushes, branch switches, \
             and Unattributed Changes the \
             moment they appear. The status bar carries the Activity State \
             of every session still mid-turn (thinking / reading / writing \
             / running, with how long); a session that has handed control \
             back shows nothing, so a quiet bar means nothing is working. \
             A Session counts as live if its log was appended within the \
             Live window (30 minutes by default; --since widens it, and \
             each picked-up Session backfills its current chapter). \
             Worktrees are covered natively: one created mid-watch (e.g. \
             Claude Code's .claude/worktrees agents) joins the watched \
             set within seconds, marked in the feed, and an agent \
             working inside one gets its own numbered lane, titled by \
             what it was spawned to do. \
             Session logs — Claude Code's and Codex's alike — are the \
             claim stream; git is the ground truth. Interactive: 1-9/tab filters to one \
             session (repo facts always stay), ↑↓/j/k scrolls back (the \
             view holds still while the feed keeps flowing; G returns to \
             live), [ ] jumps between chapters, enter expands a block or \
             steps a commit through its file list and diff, d toggles \
             stat mode, w toggles wrap (on by default: a body line \
             wider than the terminal folds onto further rows instead of \
             clipping), s opens the transcript, ? shows the key map, \
             q quits with a parting snapshot."
                .into(),
        ),
        epilog: None,
        raw: false,
        args: with_roots(vec![
            Arg::positional(
                "repo",
                true,
                "Project Handle (the underlined letters of a name in the \
                 inbox), full name, or a path to a git checkout; \
                 defaults to the current directory",
            ),
            Arg::flag(
                "quiet",
                &["-q", "--quiet"],
                "files and commits only (no Calls, prompts, or session marks)",
            ),
            Arg::value(
                "since",
                &["-s", "--since"],
                "widen the Live window: a Session whose log was appended \
                 within it is picked up and backfills its current chapter \
                 (45m, 2h, 3d, 1w; default 30m)",
            )
            .metavar("WINDOW"),
            Arg::flag(
                "no_wrap",
                &["-W", "--no-wrap"],
                "start with wrap off: a body line wider than the terminal \
                 clips at the right edge instead of folding onto further \
                 rows (marked ↳), so every event keeps a fixed row \
                 count; w toggles it in the Watch",
            ),
        ]),
    }
}

/// The parsed values of one view, read by name.
struct Args(clap::ArgMatches);

impl Args {
    fn flag(&self, dest: &str) -> bool {
        self.0.get_flag(dest)
    }

    fn value(&self, dest: &str) -> Option<String> {
        self.0.get_one::<String>(dest).cloned()
    }

    fn int(&self, dest: &str) -> Option<i64> {
        self.0.get_one::<i64>(dest).copied()
    }

    /// `args.projects_dir`, defaulted from the [`Env`].
    fn projects_dir(&self, env: &Env) -> String {
        self.value("projects_dir").unwrap_or_else(|| env.projects_dir.clone())
    }

    fn codex_dir(&self, env: &Env) -> String {
        self.value("codex_dir").unwrap_or_else(|| env.codex_dir.clone())
    }

    fn open(&self, env: &Env) -> Result<Universe, UniverseError> {
        env.open(&self.projects_dir(env), &self.codex_dir(env))
    }
}

/// `parser.parse_args(argv)`, or the exit code argparse already printed for.
fn parse(parser: &Parser, argv: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> Result<Args, i32> {
    match parser.parse(argv, env.help_columns, env.help_color, out, err) {
        Parsed::Args(m) => Ok(Args(m)),
        Parsed::Exit(code) => Err(code),
    }
}

macro_rules! parse_or_exit {
    ($parser:expr, $argv:expr, $env:expr, $out:expr, $err:expr) => {
        match parse(&$parser, $argv, $env, $out, $err) {
            Ok(a) => a,
            Err(code) => return Ok(code),
        }
    };
}

/// `{a: v for ...}` keyed by Target, listed: equal Targets collapse onto the
/// first one's place, the *later* value winning (a Python dict comprehension).
fn by_target<T>(items: impl IntoIterator<Item = (Target, T)>) -> IndexMap<Target, T> {
    let mut map = IndexMap::new();
    for (t, v) in items {
        map.insert(t, v);
    }
    map
}

// ── the views ──────────────────────────────────────────────────────────────

fn cmd_cost(argv: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> ViewResult {
    let args = parse_or_exit!(cost_parser(), argv, env, out, err);

    let now = clock::now();
    let since = args.value("since");
    let (window_start, label) = cost_window(since.as_deref(), now)?;
    let order = if args.flag("recent") { Order::Recent } else { Order::Cost };
    let start_utc = window_start.map_or(EPOCH, |w| w.with_timezone(&Utc));

    let text = {
        let u = args.open(env)?;
        let session_costs = cost::scan_session_costs(u.roots.clone(), start_utc, &mut **u.cache());
        let mut projects = cost::group_by_project(session_costs, order);
        cost::attach_briefs_in(&mut projects, &env.briefs());
        cost::attach_audit_overhead_in(&mut projects, &env.audits());
        cost::attach_loops(projects.iter_mut().flat_map(|p| p.sessions.iter_mut()), &mut **u.cache());

        if args.flag("json") {
            print(out, &cost_json(&projects, window_start, &label, now, order));
            return Ok(0);
        }

        if let Some(repo) = args.value("repo").filter(|r| !r.is_empty()) {
            let table = by_target(projects.iter().map(|p| (Target::new(p.name.clone(), p.path.clone()), p)));
            let targets: Vec<Target> = table.keys().cloned().collect();
            let hit = u.resolve_repo(&repo, Some(&targets), "standup cost")?;
            render::render_cost_detail_in(table[&hit], &label, now, order, &env.style, env.width)
        } else {
            render::render_cost_overview_in(&projects, &label, now, order, &env.style, env.width)
        }
    };
    if args.flag("no_pager") {
        print(out, &text);
    } else {
        page(&text, "-RF", env, out); // F: short output prints straight through
    }
    Ok(0)
}

/// `{x:,.2f}`: two decimals, thousands separated by commas.
fn money_commas(x: f64) -> String {
    let fixed = format!("{x:.2}");
    let (sign, body) = match fixed.strip_prefix('-') {
        Some(b) => ("-", b),
        None => ("", fixed.as_str()),
    };
    let (int, frac) = body.split_once('.').unwrap_or((body, "00"));
    let digits: Vec<char> = int.chars().collect();
    let mut grouped = String::new();
    for (i, c) in digits.iter().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(*c);
    }
    format!("{sign}{grouped}.{frac}")
}

/// The stored Audit, headed by its claim rule.
///
/// An Audit is a claim squared — experts, then a concluder judging them — so
/// it wears the `~` mark and its hedges through the one claim renderer the
/// inbox and the Transcript also use (ADR 0003 § the shared model). The
/// generation date leads the header as provenance, not as a hedge; the hedges
/// follow it in their roomy spelling, because a rule across the view has
/// space for them.
pub fn render_audit(a: &Audit, st: &Style, width: i64) -> String {
    let mut hedges: Vec<String> = Vec::new();
    if let Some(g) = a.generated {
        let date = match g {
            Timestamp::Naive(n) => n.date(),
            Timestamp::Aware(dt) => dt.date_naive(),
        };
        hedges.push(date.format("%Y-%m-%d").to_string());
    }
    hedges.extend(termout::claim_hedges(a, true));
    let mut out = vec![termout::claim_rule("audit", st, width, &hedges), String::new()];
    out.push(a.body.clone());
    let items: Vec<String> = a.overhead_items().iter().map(|(lbl, c)| format!("{lbl} ${c:.2}")).collect();
    let siblings = if a.siblings_considered != 0 {
        format!(" · {} siblings considered", a.siblings_considered)
    } else {
        String::new()
    };
    out.push(String::new());
    out.push(st.dim(&format!("audit overhead: ${:.2}  ({}){siblings}", a.overhead_cost(), items.join(" · "))));
    out.join("\n")
}

fn cmd_audit(argv: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> ViewResult {
    let args = parse_or_exit!(audit_parser(), argv, env, out, err);

    let st = env.style;
    let width = env.width;
    let audits = env.audits();

    let (mut existing, log_path) = {
        let u = args.open(env)?;
        let log_path = u.resolve_session(&args.value("handle").unwrap_or_default())?;
        let sid = logs::session_id_of(&log_path);

        // the free layer first — always, generation or not (ADR 0003 § the Audit)
        let scan = loops::for_session(&log_path, &mut **u.cache());
        let sig = loops::significant(&scan);
        let short: String = sid.chars().take(8).collect();
        let mut head = vec![
            st.bold(&short) + &st.dim(&format!("  ${} notional", money_commas(scan.session_cost))),
            String::new(),
        ];
        if sig.is_empty() {
            head.push(st.dim("  no above-floor Loops detected"));
        } else {
            for l in &sig {
                let mut evid = format!("⟳ {}× {} — ${:.2} loop cost", l.iterations, l.label, l.cost);
                if l.unpriced_turns != 0 {
                    evid.push_str(&format!(" (+{} unpriced turns)", l.unpriced_turns));
                }
                head.push(format!("  {evid}"));
            }
        }
        head.push(String::new());
        print(out, &head.join("\n"));

        let mut existing = if args.flag("refresh") { None } else { audit_mod::load_one_in(&audits, &sid) };
        if existing.is_none() {
            let n_experts = 4;
            print(
                out,
                &st.dim(&format!(
                    "running Expert Panel: {n_experts}× sonnet experts + opus concluder (billed to your subscription)…"
                )),
            );
            let progress = |res: &crate::llmpass::Result| {
                let c = res.usage.as_ref().and_then(|u| rates::turn_cost(Some(&res.model), u));
                let tag = c.map_or(String::new(), |c| format!("  ${c:.2}"));
                print(out, &st.dim(&format!("  ✓ {}{tag}", res.label)));
            };
            match auditgen::generate_in(&env.standup_root, &log_path, &u, progress, None) {
                Ok(_) => {}
                Err(GenerateError::Audit(e)) => {
                    let _ = writeln!(err, "standup audit: {e}");
                    return Ok(1);
                }
                Err(GenerateError::Store(e)) => {
                    let _ = writeln!(err, "standup audit: {e}");
                    return Ok(1);
                }
            }
            existing = audit_mod::load_one_in(&audits, &sid);
            if existing.is_none() {
                let _ = writeln!(err, "standup audit: generation produced no readable Audit");
                return Ok(1);
            }
            print(out, "");
        }
        (existing, log_path)
    };

    artifacts::stamp_staleness(existing.as_mut(), Some(&log_path));
    let audit = existing.expect("loaded or generated above");
    let text = render_audit(&audit, &st, width.min(100) as i64);
    if args.flag("no_pager") || !env.stdout_tty {
        print(out, &text);
    } else {
        page(&text, "-R", env, out);
    }
    Ok(0)
}

const ZSH_COMPLETION: &str = r##"#compdef standup
# zsh completion for standup — print with `standup completion zsh`.
# Candidates come from `standup _complete`, so this script stays dumb: new
# projects and sessions need no regeneration, only new flags do.

_standup_projects() {
  local -a items
  items=("${(@f)$(standup _complete projects 2>/dev/null)}")
  _describe -t projects 'project' items
}

_standup_sessions() {
  local -a items
  items=("${(@f)$(standup _complete sessions 2>/dev/null)}")
  _describe -t sessions 'session' items
}

_standup_views() {
  # the views a repo can be followed by (ADR 0005 § two grammars). `audit` is
  # absent on purpose: it is the one paid view and always names its own session.
  local -a views
  views=(
    'diff:the Attributed Diff of this repo (d)'
    'd:the Attributed Diff of this repo'
    'cost:Notional Cost of this repo (c)'
    'c:Notional Cost of this repo'
    'watch:live feed of this repo (w)'
    'w:live feed of this repo'
    'session:this repo newest session Transcript (s)'
    's:this repo newest session Transcript'
  )
  _describe -t views 'view' views
}

_standup() {
  local -a subs
  subs=(
    'diff:the Attributed Diff of a repo Active Work (d)'
    'd:the Attributed Diff of a repo Active Work'
    'cost:Notional Cost by project and session (c)'
    'c:Notional Cost by project and session'
    'session:read a session Transcript (s)'
    's:read a session Transcript'
    'audit:Expert Panel audit of one session (a)'
    'a:Expert Panel audit of one session'
    'watch:live feed of a repo while an agent works (w)'
    'w:live feed of a repo while an agent works'
    'completion:print the shell completion script'
    'install:set up the Session Brief Stop hook'
    'uninstall:remove the Session Brief Stop hook'
  )

  local context state state_descr line
  typeset -A opt_args
  _arguments -C \
    '(-a --all)'{-a,--all}'[also show work done within the recent window]' \
    '(-s --since)'{-s,--since}'[override the recent window]:when (3d, 2w, yesterday, ISO date):' \
    '(-j --json)'{-j,--json}'[structured output for scripts/TUI]' \
    '1: :->first' \
    '*:: :->rest'

  case $state in
    first)
      _describe -t commands 'subcommand' subs
      _standup_projects
      ;;
    rest)
      case $words[1] in
        cost|c)
          _arguments \
            '(-s --since)'{-s,--since}'[window override]:when (3d, 2w, all, ISO date):' \
            '(-l --recent)'{-l,--recent}'[order by recency instead of cost]' \
            '(-j --json)'{-j,--json}'[structured output]' \
            '(-P --no-pager)'{-P,--no-pager}'[print instead of paging]' \
            '1:project:_standup_projects'
          ;;
        session|s)
          _arguments \
            '(-i --in)'{-i,--in}'[newest session in this project instead of here]:project:_standup_projects' \
            '(-t --thinking)'{-t,--thinking}'[include hidden thinking blocks]' \
            '--tools[each tool call'"'"'s whole input, never its result]' \
            '(-r --raw)'{-r,--raw}'[dump the untouched session JSONL]' \
            '(-P --no-pager)'{-P,--no-pager}'[print instead of paging]' \
            '1:session:_standup_sessions'
          ;;
        diff|d)
          _arguments \
            '(-n --stat)'{-n,--stat}'[per-file counts only]' \
            '(-U --context)'{-U,--context}'[lines of context per hunk]:lines:' \
            '(-W --no-wrap)'{-W,--no-wrap}'[clip long body lines instead of folding them]' \
            '(-P --no-pager)'{-P,--no-pager}'[print instead of paging]' \
            '1:project:_standup_projects' \
            '2:session or @commit:_standup_sessions'
          ;;
        audit|a)
          _arguments \
            '--refresh[regenerate even if a stored Audit exists]' \
            '(-P --no-pager)'{-P,--no-pager}'[print instead of paging]' \
            '1:session:_standup_sessions'
          ;;
        watch|w)
          _arguments \
            '(-q --quiet)'{-q,--quiet}'[files and commits only]' \
            '(-s --since)'{-s,--since}'[widen the Live window]:window (45m, 2h, 3d, 1w):' \
            '(-W --no-wrap)'{-W,--no-wrap}'[start with long body lines clipped, not folded]' \
            '1:project:_standup_projects'
          ;;
        completion)
          _values 'shell' zsh
          ;;
        *)
          # a project led: the second word is a view (`standup tt diff`)
          _standup_views
          ;;
      esac
      ;;
  esac
}

_standup "$@"
"##;

fn cmd_completion(argv: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> ViewResult {
    let _args = parse_or_exit!(completion_parser(), argv, env, out, err);
    print(out, ZSH_COMPLETION);
    Ok(0)
}

/// Hidden: the candidate source the completion script shells out to.
///
/// Hidden by decision, like `_brief` — it is a machine interface, and listing
/// it in the help would invite it to be used as one by hand.
fn cmd_complete(argv: &[String], env: &Env, out: &mut dyn Write) -> ViewResult {
    let what = argv.first().map_or("", String::as_str);
    let clean = |s: &str| s.replace([':', '\n'], " ");
    if what != "projects" && what != "sessions" {
        return Ok(2);
    }
    // The cached session scan, never the cost scan: a tab press must not pay
    // for pricing every turn of every log (1.4s vs 0.2s).
    let Ok(u) = env.open(&env.projects_dir, &env.codex_dir) else {
        return Ok(0); // no logs: no candidates, and a tab press says nothing
    };
    if what == "projects" {
        let targets = u.targets(false);
        for t in &targets {
            let h = handles::handle_of(t, &targets);
            let shown = h.map_or_else(|| t.name.clone(), |(h, _)| h);
            print(out, &format!("{shown}:{}", clean(&t.name)));
        }
    } else {
        let mut sessions: Vec<&Session> = u.sessions().iter().collect();
        // `sorted(..., reverse=True)`: stable, equal keys keep their order
        sessions.sort_by_key(|x| std::cmp::Reverse(x.last_activity.unwrap_or(EPOCH)));
        for x in sessions {
            let short: String = x.session_id.chars().take(8).collect();
            print(out, &format!("{short}:{}", clean(&x.title())));
        }
    }
    Ok(0)
}

fn cmd_session(argv: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> ViewResult {
    let args = parse_or_exit!(session_parser(), argv, env, out, err);
    let raw = args.flag("raw");
    let in_repo = args.value("in_repo");

    let mut header = String::new();
    let path = {
        let u = args.open(env)?;
        if let Some(handle) = args.value("handle").filter(|h| !h.is_empty()) {
            let path = u.resolve_session(&handle)?;
            if let Some(repo) = in_repo.as_ref().filter(|r| !r.is_empty()) {
                // a repo was named too: it constrains the handle
                u.check_session_in(&path, repo, "standup session")?;
            }
            path
        } else {
            let (session, place) = u.newest_session_in_at(in_repo.as_deref(), "standup session", &env.cwd)?;
            if !raw {
                // --raw must stay an untouched dump (CONTEXT.md)
                let st = &env.style;
                // the *resolved* project, never the handle typed: the header
                // has to say which repo actually answered
                let where_ = if in_repo.is_none() { "here".to_string() } else { format!("in {place}") };
                // the handle keeps its own colour — nesting it inside the dim
                // would need the reset that ends the dim for the rest of the line
                let short: String = session.session_id.chars().take(8).collect();
                header = termout::session_ref(&short, st)
                    + &st.dim(&format!(
                        "  ~ \"{}\"  — newest session {where_}; name a handle for another",
                        session.title()
                    ))
                    + "\n\n";
            }
            PathBuf::from(&session.log_path)
        }
    };
    let body = transcript::render_transcript_in(
        &path,
        args.flag("thinking"),
        raw,
        args.flag("tools"),
        &env.style,
        env.width,
        &env.briefs(),
    )
    .map_err(|e| Fail(format!("standup session: {e}")))?;
    let text = header + &body;
    if args.flag("no_pager") {
        print(out, &text);
    } else {
        page(&text, "-R", env, out);
    }
    Ok(0)
}

fn cmd_diff(argv: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> ViewResult {
    let args = parse_or_exit!(diff_parser(), argv, env, out, err);

    let mut repo = args.value("repo").unwrap_or_else(|| ".".to_string());
    let mut r#ref = args.value("ref");
    // `@abc1234` in the first slot is a commit, not a project: the sigil is
    // unambiguous (no Project Handle starts with @), so `standup diff @abc1234`
    // reads the commit in the repo you are standing in. A *bare* hex stays a
    // Project Handle — untouched by this (ADR 0005 § Project Handles).
    if r#ref.is_none() && repo.starts_with('@') {
        r#ref = Some(std::mem::replace(&mut repo, ".".to_string()));
    }
    let context = args.int("context").unwrap_or(diffview::CONTEXT_DEFAULT);
    let stat = args.flag("stat");
    let wrap = !args.flag("no_wrap");

    let now = clock::now();
    let since = now - TimeDelta::days(RECENT_WINDOW_DAYS);

    // the cache holds the typed readings this view's attribution asks for,
    // and is flushed on the way out of the block whichever way this goes
    let text = {
        let mut u = args.open(env)?;
        // one repo's git state, not every repo's (`Universe::scoped_entry`)
        let (_, _, entry) =
            u.scoped_entry(since, |targets| u.resolve_repo(&repo, Some(targets), "standup diff"))?;
        let entry = &entry;

        let briefs = brief_mod::load_for_sessions_in(&env.briefs(), u.sessions_mut());
        let sessions = u.sessions();
        let mut sessions_by_id: IndexMap<String, Session> = IndexMap::new();
        let mut titles: IndexMap<String, String> = IndexMap::new();
        for x in sessions {
            sessions_by_id.insert(x.session_id.clone(), x.clone());
            titles.insert(x.session_id.clone(), x.title());
        }

        let mut only_session: Option<String> = None;
        let mut commit_ref: Option<String> = None;
        if let Some(r) = r#ref.filter(|r| !r.is_empty()) {
            if r.starts_with('@') {
                commit_ref = Some(r);
            } else {
                only_session = Some(logs::session_id_of(&u.resolve_session(&r)?));
            }
        }

        let mut cache = u.cache();
        let mut matcher = Matcher::new(Some(&mut **cache));
        let width = env.width as i64;
        let mut opts = diffview::RenderOpts::new(&titles);
        opts.briefs = Some(&briefs);
        opts.width = width;
        opts.stat = stat;
        opts.wrap = wrap;
        opts.only_session = only_session.as_deref();
        if let Some(commit_ref) = commit_ref {
            let (checkout, sha) = match diffview::resolve_commit(entry, &commit_ref) {
                Ok(hit) => hit,
                Err(e) => {
                    let _ = writeln!(err, "{e}");
                    return Ok(1);
                }
            };
            let cd = diffview::build_commit(
                entry,
                &checkout,
                &sha,
                &sessions_by_id,
                &mut matcher,
                context,
                only_session.as_deref(),
            );
            opts.commit = Some(&cd);
            diffview::render_themed(&env.theme, entry, &[], now, &opts)
        } else {
            let groups =
                diffview::build_active(entry, &sessions_by_id, &mut matcher, context, only_session.as_deref());
            diffview::render_themed(&env.theme, entry, &groups, now, &opts)
        }
    };

    if args.flag("no_pager") {
        print(out, &text);
    } else {
        page(&text, "-RF", env, out); // F: a short diff prints straight through
    }
    Ok(0)
}

fn cmd_watch(argv: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> ViewResult {
    let args = parse_or_exit!(watch_parser(), argv, env, out, err);

    if !env.stdout_tty {
        let _ = writeln!(err, "standup watch: needs an interactive terminal");
        return Ok(1);
    }

    let window = match args.value("since") {
        Some(raw) => Some(parse_window(&raw)?),
        None => None,
    };
    let repo = args.value("repo").unwrap_or_else(|| ".".to_string());

    // the Universe closes before the Watch runs: it is read to resolve the
    // repo and pick up the Live Sessions, and a live view must not hold the
    // Derived Cache open for the minutes it stays on screen. The inner block
    // is that `with`: `u` is dropped (and the cache flushed) at its brace.
    let stream = {
        let u = args.open(env)?;
        let opts = watchstream::WatchOpts {
            quiet: args.flag("quiet"),
            live_window: window,
            briefs: env.briefs(),
            ..Default::default()
        };
        match watchstream::WatchStream::discover(&u, &repo, opts) {
            Ok(stream) => stream,
            Err(e) => {
                let _ = writeln!(err, "{e}");
                return Ok(1);
            }
        }
    };
    match watchui::run_watch(stream, !args.flag("no_wrap")) {
        Ok(snapshot) => {
            print(out, &snapshot);
            Ok(0)
        }
        Err(e) => {
            let _ = writeln!(err, "standup watch: {e}");
            Ok(1)
        }
    }
}

fn cmd_install(sub: &str, argv: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> ViewResult {
    if argv.iter().any(|a| a == "-h" || a == "--help") {
        print(out, &format!("usage: standup {sub}\n"));
        if sub == "install" {
            print(
                out,
                "Install the Session Brief Stop hook into ~/.claude/settings.json so\n\
                 every Claude Code session gets an out-of-band objective summary.\n\
                 Idempotent; runs a headless `claude -p` auth check. Takes no options.",
            );
        } else {
            print(
                out,
                "Remove the Session Brief Stop hook from ~/.claude/settings.json.\n\
                 Leaves existing Briefs in ~/.standup/briefs/ in place. Takes no options.",
            );
        }
        return Ok(0);
    }
    if let Some(first) = argv.first() {
        let _ = writeln!(err, "standup {sub}: unexpected argument {} (takes no options)", py_repr(first));
        return Ok(2);
    }
    let result = if sub == "install" {
        install::install_at(&env.settings_path, out, &install::which, None)
    } else {
        install::uninstall_at(&env.settings_path, out)
    };
    match result {
        Ok(code) => Ok(code),
        Err(e) => {
            let _ = writeln!(err, "standup {sub}: {e}");
            Ok(1)
        }
    }
}

/// The default view: the Triage Inbox, and its per-repo drill-down.
///
/// A command function like every other view's, rather than the tail of
/// `main()` — the default view is a view, and dispatch stays one shape.
fn cmd_inbox(argv: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> ViewResult {
    let args = parse_or_exit!(inbox_parser(), argv, env, out, err);

    let now = clock::now();
    let since_arg = args.value("since");
    let since = match since_arg.as_deref() {
        Some(raw) if !raw.is_empty() => parse_since(raw, now)?,
        _ => (now - TimeDelta::days(RECENT_WINDOW_DAYS)).fixed_offset(),
    };
    let window = since_arg.filter(|s| !s.is_empty()).unwrap_or_else(|| format!("{RECENT_WINDOW_DAYS}d"));
    let since_utc = since.with_timezone(&Utc);
    let show_all = args.flag("all");

    let mut u = crate::prof::span("inbox.open", || args.open(env))?;
    // A view of one repo (`standup <repo>`) needs every repo's name but only
    // that repo's git state, so it reads one entry instead of all of them
    // (`Universe::scoped_entry`). `--json` prints every entry whichever repo
    // was named, so it takes the whole pipeline.
    let repo_arg = args.value("repo").filter(|r| !r.is_empty());
    let scoped = match &repo_arg {
        Some(repo) if !args.flag("json") => Some(crate::prof::span("inbox.scoped_entry", || {
            u.scoped_entry(since_utc, |targets| u.resolve_repo(repo, Some(targets), "standup"))
        })),
        _ => None,
    };
    let entries = if scoped.is_none() { Some(crate::prof::span("inbox.entries", || u.entries(since_utc))) } else { None };

    // Session Briefs (ADR 0003 § the Session Brief): read-only join, then drop
    // the artifacts of dead logs — both kinds, through the one store
    // (ADR 0003 § the Artifact store).
    let briefs = crate::prof::span("inbox.briefs", || brief_mod::load_for_sessions_in(&env.briefs(), u.sessions_mut()));
    let live_ids: Vec<String> = u.sessions().iter().map(|x| x.session_id.clone()).collect();
    crate::prof::span("inbox.prune_orphans", || {
        env.briefs().prune_orphans(&live_ids);
        env.audits().prune_orphans(&live_ids);
    });

    if let Some(scoped) = scoped {
        let (targets, hit, entry) = scoped?;
        // the handle the footer hint should echo: what currently resolves to
        // this project, which is not necessarily what the user typed. The
        // element of `targets`, not `hit`: the round trip compares identity.
        let at = targets.iter().position(|t| *t == hit).expect("resolved from these targets");
        let shown = handles::handle_of(&targets[at], &targets);
        let handle = shown.map_or_else(|| hit.name.clone(), |(h, _)| h);
        let text = render::render_detail_in(
            &entry,
            now,
            show_all,
            &window,
            Some(&briefs),
            Some(&handle),
            &env.style,
            env.width,
        );
        print(out, &text);
        return Ok(0);
    }

    let entries = entries.expect("every path without a scoped entry read them all");
    if args.flag("json") {
        print(out, &to_json(&entries, u.sessions(), since, now));
        return Ok(0);
    }

    let text = crate::prof::span("inbox.render", || {
        render::render_overview_in(&entries, since_utc, now, show_all, &window, Some(&briefs), &env.style, env.width)
    });
    print(out, &text);
    if show_all {
        // optional notional-load footer, retrospective only (CONTEXT.md)
        let sc = cost::scan_session_costs(u.roots.clone(), since_utc, &mut **u.cache());
        print(out, &render::render_cost_footer_in(&sc, &window, &env.style, env.width));
    }
    Ok(0)
}

// ── dispatch ───────────────────────────────────────────────────────────────

/// The whole CLI over an explicit [`Env`] and output streams: what [`main`]
/// runs, and what the tests call in-process. Returns the exit code.
///
/// The subcommand table: one entry per user-facing view, plus the two hidden
/// entry points. Dispatch is a lookup, so adding a view is adding a row here
/// and a line to the epilog in [`INBOX_EPILOG`] (CLAUDE.md § CLI help must
/// stay complete).
pub fn run(argv: &[String], env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    // object-first -> verb-first, before anything is dispatched
    // (ADR 0005 § two grammars)
    let result = normalize(argv).and_then(|argv| {
        let sub = argv.first().map(|a| alias(a));
        let rest = argv.get(1..).unwrap_or(&[]);
        match sub {
            Some("cost") => cmd_cost(rest, env, out, err),
            Some("watch") => cmd_watch(rest, env, out, err),
            Some("session") => cmd_session(rest, env, out, err),
            Some("diff") => cmd_diff(rest, env, out, err),
            Some("audit") => cmd_audit(rest, env, out, err),
            Some("completion") => cmd_completion(rest, env, out, err),
            // hidden: the completion script's candidate source
            Some("_complete") => cmd_complete(rest, env, out),
            // hidden: the Stop hook's entry point (ADR 0003 § the Session Brief)
            Some("_brief") => Ok(briefgen::run_from_hook_stdin()),
            Some(sub @ ("install" | "uninstall")) => cmd_install(sub, rest, env, out, err),
            _ => cmd_inbox(&argv, env, out, err),
        }
    });
    match result {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(err, "{e}");
            1
        }
    }
}

/// Run the CLI on the process: `std::env::args`, the real `$HOME`, stdout and
/// stderr.
pub fn main() -> std::process::ExitCode {
    let argv: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let env = Env::from_process();
    let stdout = io::stdout();
    let stderr = io::stderr();
    let mut out = stdout.lock();
    let mut err = stderr.lock();
    let code = crate::prof::span("total", || run(&argv, &env, &mut out, &mut err));
    let _ = out.flush();
    crate::prof::report();
    std::process::ExitCode::from(code.clamp(0, 255) as u8)
}

// ── private twins of Python's string helpers ──────────────────────────────

/// Python's `str.strip()`.
fn py_strip(s: &str) -> &str {
    s.trim_matches(termout::py_isspace)
}

/// Python `int(s)` for a decimal string: surrounding whitespace, one optional
/// sign, digits with single `_` separators.
fn py_int(s: &str) -> Option<i64> {
    let t = py_strip(s);
    let (neg, body) = match t.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    if body.is_empty() || body.starts_with('_') || body.ends_with('_') || body.contains("__") {
        return None;
    }
    if !body.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    let digits: String = body.chars().filter(|c| *c != '_').collect();
    let n: i64 = digits.parse().ok()?;
    Some(if neg { -n } else { n })
}

/// Python's `repr(str)`: single quotes unless the text has `'` and no `"`;
/// backslash and C0 escapes; non-printable code points escaped.
fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c == ' ' || !(c.is_control() || matches!(c as u32, 0x2028 | 0x2029 | 0xFEFF)) => out.push(c),
            c => {
                let n = c as u32;
                if n < 0x100 {
                    out.push_str(&format!("\\x{n:02x}"));
                } else if n < 0x10000 {
                    out.push_str(&format!("\\u{n:04x}"));
                } else {
                    out.push_str(&format!("\\U{n:08x}"));
                }
            }
        }
    }
    out.push(quote);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn textwrap_breaks_on_hyphens_like_python() {
        // textwrap.TextWrapper()._split(...)
        assert_eq!(
            textwrap::split("a paste-ready LLM-as-CPU --tools drill-down"),
            ["a", " ", "paste-", "ready", " ", "LLM-", "as-", "CPU", " ", "--tools", " ", "drill-", "down"]
        );
        assert_eq!(textwrap::split("foo--bar"), ["foo", "--", "bar"]);
        // textwrap.wrap("…", 20)
        assert_eq!(
            textwrap::wrap("Project Handle (the underlined letters of a name in the overview)", 20),
            ["Project Handle (the", "underlined letters", "of a name in the", "overview)"]
        );
        assert_eq!(textwrap::wrap("abcdefghij-klmnop", 8), ["abcdefgh", "ij-", "klmnop"]);
    }

    #[test]
    fn money_has_thousands_separators() {
        assert_eq!(money_commas(1234567.891), "1,234,567.89");
        assert_eq!(money_commas(0.5), "0.50");
        assert_eq!(money_commas(999.999), "1,000.00");
    }

    #[test]
    fn round4_matches_python() {
        // Python: [round(x, 4) for x in (0.03125, 0.00015, 2.67505, 1.0)]
        assert_eq!(py_round4(0.03125), 0.0312);
        assert_eq!(py_round4(0.00015), 0.0001);
        assert_eq!(py_round4(1.0), 1.0);
    }
}
