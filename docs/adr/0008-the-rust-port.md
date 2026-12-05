# 0008 — The Rust port

Date: 2026-12-03

**Status: in progress.** States what is true *while* the Rust build and the
Python build both exist. Rewritten at cutover (`docs/rust-port-plan.md` § 7
Phase 5), when the sections about two implementations become history.

## Context

Standup is a Python package (`src/standup/`, 33 modules) run through `uv`. It is
being replaced by a Rust binary that behaves identically. The executable plan
and progress ledger is `docs/rust-port-plan.md`; this ADR holds only the rules
that code cites and that outlive any one box in that ledger.

Motive, as far as the repo records it: one static binary, so neither the Stop
hook (`_brief`, ADR 0003 § the Session Brief) nor the **Watch** needs a Python
runtime and virtualenv to start. No other motive is written down; the port adds
no feature and changes no behaviour.

## The 1:1 module rule

**Every Python module has exactly one Rust module of the same name**:
`src/standup/<module>.py` → `rust/src/<module>.rs`, one `pub mod` per module in
`rust/src/lib.rs`. `rust/src/main.rs` is a thin shim into `standup::cli`.
Test helpers follow suit: `tests/support/{sessions,codex_sessions,repos,llm}.py`
→ `rust/tests/support/`.

- **why:** every ADR citation, `CONTEXT.md` entry and manual names modules
  (`gitstate`, `watchstream`, `logs` as the seam of ADR 0001 § two dialects).
  Keeping the names keeps all of them true with no rewrite pass, and lets a
  reviewer diff a Rust module against exactly one Python file.
- **ADR citations port with the code:** a Python docstring citing
  `ADR 0004 § the Change Run` becomes a Rust doc comment with the same citation,
  section included. `rust/` is inside the citation check (README § Numbering).
- **no redesign during the port.** Splitting, merging or renaming a module is a
  post-cutover change with its own ADR edit. Rust idiom inside a module
  (traits, enums, ownership) is free; the module's boundary and public surface
  are not.
- one exception is planned: `difflib.SequenceMatcher` has no Rust twin and is
  hand-ported *inside* `watchstream`, not as a new module (§ the dependency
  mapping).
- the module set grows only when Python's does (`clock`, added for the frozen
  clock below, has a twin like any other module).

## Python is the referee

**When the two disagree, Python is right** until cutover. Rust is changed to
match; Python is never changed to make Rust pass.

- two Python changes are sanctioned, and neither changes output: the clock seam
  (`clock.now()`, honouring `STANDUP_NOW`; no effect when the variable is
  unset), and the startup optimisations mirrored *from* Rust (flat git pool,
  one-spawn `rev-parse`, the macOS stub, `join`'s edit index, `scoped_entry`,
  the lookup-parse-record sweep, the early prune walk, `prof`). The second is a
  measurement, not a fix: the same design in both builds, so the remaining gap
  is the language's (inbox, warm: Python 4.2 s before, 1.2 s after, Rust
  0.45 s; cold cache: 18.1 s, 15.0 s, 1.95 s). Old Python against new Python
  differs on 0 of the parity corpus's 1776 variants.
- `uv run pytest` must stay green throughout; a Python regression blocks the port.
- a Python bug found during the port is ported *as is*; fixing it is a separate
  change made to Python first, then mirrored.
- **why:** the 268 Python tests and the shipped behaviour are the only spec.
  A port that "fixes" things on the way has no oracle left to diff against.

## The parity bar

A module is done when the layers that apply to it pass: (1) its Python tests
ported, same cases and asserted values; (2) parity — both binaries on the same
fixture home, stdout, stderr and exit code diffed by `parity/run_parity.sh`;
(3) `uv run pytest` and `cargo test && cargo clippy -- -D warnings` green.

| Surface | Bar |
| --- | --- |
| inbox, drill-down, `cost`, `session`, `--json`, errors, `-h` | byte-identical (`-h` wording, see § accepted costs) |
| `diff` with `NO_COLOR` | byte-identical |
| `diff` in colour | identical text and structure; token colours may differ |
| `watchstream` Feed Events | identical event sequence on scripted fixtures |
| `watchui` | the key and marking tables of `docs/watch-manual.md`, case by case |
| Briefs and Audits on disk | byte-identical files; each side reads the other's |
| `--json` floats and key order | byte-identical; a hand formatter if `serde_json` differs |

Run requirements — each removes a source of diff that is not a behaviour diff:

- **frozen clock:** `STANDUP_NOW` (ISO-8601; naive is taken as UTC) is the one
  "now" both sides read. Without it every relative age (`3h ago`, stale Brief,
  `--since`) differs by run time.
- `HOME` points at the fixture home, so `~/.claude`, `~/.codex` and
  `~/.standup` all follow it; `--projects-dir` / `--codex-dir` exist but are
  not needed.
- git fixtures use fixed `GIT_AUTHOR_DATE` / `GIT_COMMITTER_DATE`, name and
  email, so commit hashes are stable across builds of the corpus.
- every case runs three ways: `NO_COLOR=1` piped, colour forced, `--json`
  where the view has it; at `COLUMNS` 80 and 120, plus 40 for the never-wrap rule.
- cold cache and warm cache must both match — the **Derived Cache** never
  changes output (ADR 0001 § the Derived Cache), so a warm-only diff is a cache bug.
- the corpus is proven deterministic first: two Python runs diff clean
  (`run_parity.sh --python-only`). A corpus that differs from itself proves nothing.

## The dependency mapping

| Python | Rust | Constraint |
| --- | --- | --- |
| `argparse` | `clap` (derive) | wording and completeness match Python; layout may not |
| `json` | `serde`, `serde_json` (`preserve_order`) | key order and float format as Python's |
| `sqlite3` | `rusqlite` (`bundled`) | § the separate cache file |
| `zlib` | `flate2` | cache blobs only |
| `re` | `regex` | `fancy-regex` only for a pattern needing look-around |
| `shlex` | none | `shlex.quote` is a private twin in `codex_logs` (the crate's quoting is not guaranteed to match Python's byte for byte) |
| `subprocess` git | `std::process::Command` | **only** way git is run; `gitstate` stays the only module that runs it |
| `ThreadPoolExecutor` | `std::thread::scope` or `rayon` | result order preserved |
| `datetime` | **`chrono`** | the one datetime crate, used everywhere; `jiff` not used |
| `dict` (ordered) | `indexmap` | wherever iteration order reaches output |
| `difflib.SequenceMatcher` | hand port in `watchstream` | junk heuristic included, so Watch blocks match |
| `rich` Text/Style | own span type in `theme` / `termout` | |
| `pygments` | `syntect` | scopes mapped onto `theme` roles |
| `textual` | `ratatui` + `crossterm` | a rewrite of `watchui`; ADR 0004 § the stream/UI boundary keeps the seam |
| `claude-agent-sdk` | none yet | open: plan § 8 D1; outcome recorded in ADR 0003 § the LLM-pass seam |

Crate versions are pinned exactly (`=x.y.z`) in `rust/Cargo.toml`. A crate not
in this table needs a line here before it is added.

- **one datetime crate**, because log timestamps arrive naive, offset, with and
  without fractions, and Python's fallbacks must be mirrored exactly; two crates
  would mean two sets of parsing edge cases.
- **git via `std::process::Command` only:** the Python build shells out to the
  `git` binary, so the same binary answering the same porcelain is the only way
  `gitstate` gives byte-identical answers. See § rejected alternatives for `git2`.
- **the git that runs is the git `PATH` names — resolved past macOS's stub.**
  `/usr/bin/git` on macOS is a forwarding stub that looks up the developer
  directory and re-executes the real binary on *every* spawn (a scan makes
  several hundred; measured ~half the inbox's wall time). `gitstate::git_program`
  asks the stub's own question once (`xcode-select -p`) and runs
  `<dir>/usr/bin/git` — the same executable, so the same answers. It applies
  only when `/usr/bin/git` is what `PATH` reaches first; anything else (another
  git, no answer, no binary there, a non-macOS host) leaves plain `git`.
  Likewise `resolve_checkout` asks `rev-parse --show-toplevel --git-common-dir`
  in one spawn when git answers in the plain two-line shape, and in two when it
  does not (a path with a newline), so odd cases read as they always did.

## The separate cache file

**Until cutover, Rust's Derived Cache is `~/.standup/cache/cache-rs.db`;**
Python keeps `~/.standup/cache/cache.db`. Every other durable file — Briefs,
Audits under `~/.standup` — is shared and byte-identical by § the parity bar.

- **why:** Python deletes and rebuilds a cache DB stamped with a schema newer
  than its own, or one whose declared tables fail a sanity read (ADR 0001 § the
  Derived Cache). Two builds sharing one file would each read the other's
  stamp or row encoding as foreign and rebuild, alternately, forever — a
  permanent cold cache for both, invisible in output.
- the cache is derived, never authoritative, so two copies cost only disk and a
  cold first run of the Rust build.
- **at cutover:** the Rust build moves to `cache.db` and bumps the schema stamp
  past Python's, so a leftover Python DB is rebuilt, not half-read.

## Rejected alternatives

- **`git2` (libgit2 bindings)** — a second git implementation with its own
  reading of config, worktrees, upstreams and porcelain output; parity with a
  Python build that shells out to `git` would rest on two git implementations
  agreeing. Adds a C build dependency for no behaviour gain. The test suite
  already treats `git` as the one external binary.
- **PyO3 hybrid** (Rust modules called from Python, migrated piecemeal) — keeps
  the Python runtime in the process, defeating the single-binary motive, and
  puts an FFI boundary across every module mid-port. It also removes the
  referee: there would never be two independent builds to diff.
- **Big-bang rewrite** (port everything, then compare) — no oracle until the
  end, and a diff in a view cannot be traced to a module. Porting in waves that
  follow the Python import graph means each module is verified before anything
  depending on it is written.

## Accepted costs

- **`diff` token colours differ** (plan § 8 D3). `syntect` and `pygments`
  monokai do not tokenise or colour identically. Text and structure must match;
  `syntect` scopes map onto `theme` roles, and `NO_COLOR` output is
  byte-identical.
- **`-h` whitespace differs** (plan § 8 D5). `clap` lays help out differently
  from `argparse`. Wording and completeness must match — `standup -h` remains
  the discovery surface (CLAUDE.md § CLI help must stay complete) — and the
  help-baseline diff is reviewed by eye, not by `diff`.
- **two implementations alive during the port.** A behaviour change shipped to
  Python before cutover must be ported too, or parity breaks; README, manuals and
  `CONTEXT.md` keep describing the Python build until cutover; two cache files
  exist; the Stop hook keeps running Python until `standup install` re-points it.
  The Rust binary is `standup-rs` until cutover, so the two never shadow each
  other on `PATH`.
