# 0008 — The Rust port

Date: 2026-12-03 · cutover 2026-12-05

**Status: done.** Standup is one Rust crate at the repo root (`Cargo.toml`,
`src/`, `tests/`), binary `standup`. The Python package it was ported from
(`src/standup/`, `tests/`, `pyproject.toml`, `parity/`) was deleted at cutover;
`git log` before the cutover commit recovers it. This ADR keeps the rules the
code still cites and records what the port's scaffolding was, so the shape it
left behind does not read as accident.

## Context

Motive, as far as the repo records it: one static binary, so neither the Stop
hook (`_brief`, ADR 0003 § the Session Brief) nor the **Watch** needs a Python
runtime and virtualenv to start. The port added no feature and changed no
behaviour; the inbox went from ~4.2 s to ~0.45 s warm (18 s to ~2 s cold).

## The 1:1 module rule

**Every module kept its Python name**: `standup/<module>.py` became
`src/<module>.rs`, one `pub mod` per module in `src/lib.rs`; `src/main.rs` is a
thin shim into `standup::cli`. Test builders likewise:
`tests/support/{sessions,codex_sessions,repos,llm}.rs`, plus `home.rs`
(the throwaway home that replaced the conftest).

- **why:** every ADR citation, `CONTEXT.md` entry and manual names modules
  (`gitstate`, `watchstream`, `logs` as the seam of ADR 0001 § two dialects).
  Keeping the names kept all of them true with no rewrite pass.
- each module's header still says which Python module it ported, and many
  helpers are named for the Python behaviour they reproduce
  (`py_text`, `py_str_splitlines`, `round2_matches_python`). **Those are not
  dead references:** they name the exact byte format the output is pinned to
  (§ the parity bar). Rename one only together with a deliberate format change.
- now that cutover is past, splitting, merging or renaming a module is an
  ordinary change — with its ADR and citation edits in the same change.

## The parity bar

During the port, a module was done when both builds produced byte-identical
stdout, stderr and exit code over a 148-case, 1776-variant fixture corpus
(final run: 0 differing). That harness is gone; **what it pinned is not**:

- **frozen goldens.** `tests/render/`, `tests/transcript/`,
  `tests/support/golden/` and `tests/watchstream/seqmatch_cases.json` were
  written by the Python build (or, for the last, CPython's `difflib`). Their
  generators were deleted with Python. A deliberate output change edits the
  golden by hand in the same change; an accidental diff is a bug.
- **durable files stay readable both ways.** Briefs and Audits under
  `~/.standup` written by the Python build must still load, and files written
  now must be the bytes Python wrote for the same content: frontmatter values
  render as Python's `str()`, `isoformat()` and compact ASCII-escaped
  `json.dumps` did (`artifacts`; pinned in `tests/artifacts.rs`,
  `tests/brief.rs`, `tests/audit.rs`). The Stop hook command
  (`standup _brief`, `install::HOOK_COMMAND`) is unchanged, so a hook the Python
  build installed is recognised as ours.
- **`--json` and `-h` are byte-identical to the Python build's.** `--json`
  through a hand formatter where `serde_json` differs (float repr, key order);
  `-h` through `cli::argparse`, a port of CPython 3.14's `HelpFormatter`, so
  scripts and the help text users learned are unchanged.
- **the frozen clock.** `STANDUP_NOW` (ISO-8601; naive is UTC) is the one
  "now" every module reads through `clock::now()`. Added for parity runs; kept
  because every relative age (`3h ago`, stale Brief, `--since`) is otherwise
  untestable end to end.
- **git fixtures pin `GIT_AUTHOR_DATE` / `GIT_COMMITTER_DATE`**, name and email
  (`tests/support/repos.rs`), so commit hashes in goldens are stable.

## The dependency mapping

| Python had | Rust | Constraint |
| --- | --- | --- |
| `argparse` | `clap` (derive) + `cli::argparse` | help and `error:` text byte-identical (§ the parity bar) |
| `json` | `serde`, `serde_json` (`preserve_order`, `float_roundtrip`) | key order and float format as Python's |
| `sqlite3` | `rusqlite` (`bundled`) | |
| `zlib` | `flate2` | cache blobs only |
| `re` | `regex` | `fancy-regex` only for a pattern needing look-around |
| `shlex` | none | `shlex.quote` is a private twin in `codex_logs` |
| `subprocess` git | `std::process::Command` | **only** way git is run; `gitstate` stays the only module that runs it |
| `ThreadPoolExecutor` | `std::thread::scope` | result order preserved |
| `datetime` | **`chrono`** | the one datetime crate |
| `dict` (ordered) | `indexmap` | wherever iteration order reaches output |
| `difflib.SequenceMatcher` | hand port in `watchstream` | junk heuristic included, so Watch blocks match |
| `rich` Text/Style | own span type in `theme` / `termout` | SGR bytes as rich emitted them |
| `pygments` | `syntect` | scopes mapped onto `theme` roles (§ accepted costs) |
| `textual` | `ratatui` + `crossterm` | `watchui` rewritten; ADR 0004 § the stream/UI boundary keeps the seam |
| `claude-agent-sdk` | none | the wire protocol, ported into `llmpass` (ADR 0003 § the LLM-pass seam) |

Crate versions are pinned exactly (`=x.y.z`) in `Cargo.toml`. A crate not in
this table needs a line here before it is added.

- **one datetime crate**, because log timestamps arrive naive, offset, with and
  without fractions; two crates would mean two sets of parsing edge cases.
- **git via `std::process::Command` only:** the same `git` binary answering the
  same porcelain is what keeps `gitstate`'s answers the ones every golden was
  taken against. See § rejected alternatives for `git2`.
- **the git that runs is the git `PATH` names — resolved past macOS's stub.**
  `/usr/bin/git` on macOS is a forwarding stub that looks up the developer
  directory and re-executes the real binary on *every* spawn (a scan makes
  several hundred; measured ~half the inbox's wall time).
  `gitstate::git_program` asks the stub's own question once
  (`xcode-select -p`) and runs `<dir>/usr/bin/git` — the same executable, so
  the same answers. It applies only when `/usr/bin/git` is what `PATH` reaches
  first; anything else leaves plain `git`. Likewise `resolve_checkout` asks
  `rev-parse --show-toplevel --git-common-dir` in one spawn when git answers in
  the plain two-line shape, and in two when it does not (a path with a newline).

## Rejected alternatives

- **`git2` (libgit2 bindings)** — a second git implementation with its own
  reading of config, worktrees, upstreams and porcelain output; parity would
  have rested on two git implementations agreeing. Adds a C build dependency for
  no behaviour gain. The test suite treats `git` as the one external binary.
- **PyO3 hybrid** (Rust modules called from Python, migrated piecemeal) — keeps
  the Python runtime in the process, defeating the single-binary motive, and
  removes the referee: there would never be two independent builds to diff.
- **Big-bang rewrite** (port everything, then compare) — no oracle until the
  end, and a diff in a view cannot be traced to a module. The port went in
  waves following the Python import graph, each module verified before anything
  depending on it was written.

## Accepted costs

- **`diff` token colours differ from the Python build's.** `syntect` and
  `pygments` monokai do not tokenise identically. Text and structure match;
  `NO_COLOR` output is byte-identical.
- **Python-shaped quirks are kept as shipped.** Bugs found during the port were
  ported as is (e.g. a non-UTF-8 git answer panics with `UnicodeDecodeError`'s
  text, `gitstate::py_text`; a nested repo's `--git-common-dir` joins onto the
  toplevel, pinned in `tests/gitstate.rs`). Fixing one is now an ordinary
  change, with its test and golden edited in the same change.
- **goldens can no longer be regenerated**, only edited.
- **the Watch layout was ported, not re-checked** against the redesign specs;
  it matches the Python app's rendered rows (three full-screen goldens).

## Tried and retracted

Port-time rules, now void. Kept because the code still carries their shape.

- **Python is the referee.** Until cutover, when the builds disagreed Python was
  right and Rust was changed to match; Python changed only for the `clock` seam
  and the startup optimisations mirrored from Rust. Retracted at cutover: there
  is no second build. Its residue is § accepted costs' kept quirks.
- **The separate cache file.** Rust's Derived Cache lived in
  `~/.standup/cache/cache-rs.db` beside Python's `cache.db`, because each build
  would have read the other's schema stamp as foreign and rebuilt the shared
  file forever. At cutover Rust moved to `cache.db` and its stamp to 6, one past
  Python's 5: a leftover Python DB is upgraded in place (ADR 0001 § the Derived
  Cache), and its rows read identically — checked on a real home, warm against
  cold. A leftover `cache-rs.db` is inert; delete it.
- **The `standup-rs` binary name**, so the two builds never shadowed each other
  on `PATH`. Now `standup`.
- **The parity harness** (`parity/`: corpus builder, case list, pty runner,
  help baseline) and the port's plan and ledger (`docs/rust-port-plan.md`).
  Deleted at cutover; § the parity bar says what they pinned.
