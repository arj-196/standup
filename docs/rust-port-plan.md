# Rust port — plan and todo ledger

Written 2026-12-03 for an **orchestrator session** that executes this file with
subagents. This file is the single source of progress: tick a box only when its
*Verify* line has been run and passed, and append one line to § Log.

Read first: `CLAUDE.md`, `CONTEXT.md` (vocabulary), `docs/adr/README.md`.
Domain words in **bold** are defined in `CONTEXT.md`.

## 1. Goal and definition of done

Replace the Python implementation (`src/standup/`, 33 modules, 11,766 lines)
with a Rust binary named `standup` that behaves identically.

Done means all of:

- every user-facing subcommand and flag in `standup -h` exists in Rust;
- every plain-stdout view is **byte-identical** to Python on the parity corpus (§ 4);
- the **Watch** passes every row of the key and marking tables in `docs/watch-manual.md`;
- the 268 Python tests have a Rust counterpart or a written reason in § 9;
- README, manuals, ADRs and `CONTEXT.md` describe the Rust build;
- Python source is deleted only in the final phase, after Arj approves.

## 2. Ground rules for the orchestrator

- **Python is the referee.** Never change Python behaviour to make Rust pass. The
  one allowed Python change is the clock seam in P0-4, which must not change output.
- **Never tick a box on a subagent's word.** Re-run the *Verify* command yourself.
- **One writer per file.** Two subagents never edit the same Rust file at once.
  Modules in the same wave (§ 6) are independent and may run in parallel.
- **A subagent brief contains:** the Python file path(s), the Rust target path,
  the Python tests to port, the crates allowed (§ 5), the Verify command, and
  "port behaviour exactly, including edge cases and error text; do not redesign".
- **Port docstrings' ADR citations** as Rust doc comments, section included
  (`ADR 0004 § the Change Run`). The citation check in `docs/adr/README.md`
  § Numbering must cover `rust/` — extend its pinned command in P0-2.
- **Stay offline.** Rust tests never touch the network, the real `~/.claude`,
  `~/.codex` or `~/.standup`, or the `claude` binary. `git` is the one external binary.
- **Stop and ask Arj** only for: § 8 decisions marked *ask*, deleting Python, and
  anything that would change a durable file format.
- Commit per ticked module on a branch `rust-port`; never push without being asked.

## 3. Repo layout

```
rust/
  Cargo.toml            # package `standup`, bin name `standup-rs` until cutover
  src/main.rs           # thin: calls standup::cli::main
  src/lib.rs            # one `pub mod` per Python module, same names
  src/<module>.rs       # 1:1 with src/standup/<module>.py
  tests/                # ported unit + integration tests
  tests/support/        # Rust twins of tests/support/{sessions,codex_sessions,repos,llm}.py
parity/
  build_corpus.py       # uses the Python builders to write fixture homes to disk
  run_parity.sh         # runs both binaries over the corpus, diffs output
  corpus/               # generated; git-ignored
```

Module names stay identical to Python so every ADR citation and doc reference
keeps pointing at something real.

## 4. Verification protocol

Three layers. A module is done when the layers that apply to it pass.

1. **Unit** — the Python test file ported to Rust, same cases, same asserted values.
   `cd rust && cargo test <module>`
2. **Parity** — both binaries run on the same fixture home with the same frozen
   clock and the same terminal width; stdout, stderr and exit code are diffed.
   `parity/run_parity.sh <view>` exits 0 only on zero diff.
3. **Suite still green** — `uv run pytest` (Python must never regress) and
   `cd rust && cargo test && cargo clippy -- -D warnings`.

Parity run requirements:

- `HOME` points at the fixture home; `--projects-dir` and `--codex-dir` exist as
  flags (`universe.py`) but `~/.standup` follows `HOME`.
- Frozen clock via `STANDUP_NOW` (ISO-8601 UTC) honoured by both sides (P0-4).
- Git fixtures built with fixed `GIT_AUTHOR_DATE` / `GIT_COMMITTER_DATE`, name
  and email, so commit hashes are stable.
- Run each case three ways: `NO_COLOR=1` piped, colour forced, and `--json` where it exists.
- Fixed `COLUMNS` at 80 and 120; add 40 for the never-wrap rule.
- Cold cache and warm cache must both match (the **Derived Cache** never changes output).

Parity strength per surface:

| Surface | Bar |
| --- | --- |
| inbox, drill-down, `cost`, `session`, `--json`, errors, `-h` | byte-identical |
| `diff` with `NO_COLOR` | byte-identical |
| `diff` in colour | identical text and structure; token colours may differ (§ 8 D3) |
| `watchstream` Feed Events | identical event sequence on scripted fixtures |
| `watchui` | manual tables in `docs/watch-manual.md`, checked case by case |
| Briefs and Audits on disk | byte-identical files; each side reads the other's |

## 5. Dependency mapping

| Python | Rust crate | Note |
| --- | --- | --- |
| `argparse` | `clap` (derive) | help text must match Python's wording; ordering may need `help_template` |
| `json` | `serde`, `serde_json` | enable `preserve_order`; match Python's key order and float formatting in `--json` |
| `sqlite3` | `rusqlite` (`bundled`) | separate DB file until cutover (§ 8 D2) |
| `zlib` | `flate2` | cache blobs only |
| `re` | `regex` | no look-around; use `fancy-regex` only where a pattern needs it |
| `shlex` | none | `shlex.quote` is a private twin in `codex_logs` (the crate's quoting is not guaranteed to match Python's byte for byte) |
| `subprocess` git | `std::process::Command` | `gitstate` stays the only module that runs git; no `git2` |
| `ThreadPoolExecutor` | `std::thread::scope` or `rayon` | preserve result ordering |
| `datetime` | `jiff` or `chrono` | pick one in P0-1, use it everywhere |
| `difflib.SequenceMatcher` | hand port in `watchstream` | § 8 D4 |
| `rich` Text/Style/Color | own span type in `theme.rs` / `termout.rs` | no direct equivalent needed |
| `pygments` | `syntect` | § 8 D3 |
| `textual` | `ratatui` + `crossterm` | rewrite, § 7 Phase 4 |
| `claude-agent-sdk` | none | § 8 D1 |

## 6. Module ledger

Waves follow the Python import graph: a wave depends only on earlier waves.
Lines are Python lines. Tick when unit tests and, where listed, parity pass.

### Wave A — no internal imports

- [x] `models` (152) — structs for Session, RepoEntry, Commit. Verify: compiles; used by wave B tests
- [x] `rates` (120) — **Rate Card**. Verify: rate cases from `test_cost.py`
- [x] `handles` (193) — **Session Handle** / **Project Handle** matcher. Verify: `test_universe.py` handle cases, `test_cli_grammar.py`
- [x] `termout` (165) — plain-terminal styling, width, `NO_COLOR`. Verify: unit tests for clamp and style
- [x] `toolcalls` (140) — **Call** header rendering. Verify: `test_watch_rows.py` call cases
- [x] `unidiff` (281) — unified-diff parser. Verify: `test_unidiff.py` (14)
- [x] `theme` (167) — roles and colours. Verify: unit tests for role → style
- [x] `artifacts` (275) — durable Artifact store. Verify: `test_artifacts.py` (16)
- [x] `llmpass` (192) — the **LLM Pass** seam as a trait with a fake transport. Verify: `test_llm_passes.py` (8)

### Wave B — readers

- [x] `cache` (454) — **Derived Cache**, `Derivation` protocol, `NullCache`. Verify: `test_cache_protocol.py` (9)
- [x] `logs` (648) — the one log reader and typed reading. Verify: via dialect tests
- [x] `claude_logs` (612). Verify: `test_claude_logs.py` (21)
- [x] `codex_logs` (503). Verify: `test_codex_logs.py` (21)
- [x] `gitstate` (357). Verify: `test_gitstate.py` (17)
- [x] `fragments` (229). Verify: covered by `test_attributed_diff.py`
- [x] `loops` (273) — **Loop** detector. Verify: `test_loops.py` (4)
- [x] `brief` (91), `audit` (93) — artifact models. Verify: `test_artifacts.py` round-trips; files byte-identical to Python's
- [x] `tests/support` twins: sessions, codex_sessions, repos, llm. Verify: `test_harness.py` (15)

### Wave C — joins and views

- [x] `join` (135). Verify: `test_inbox_cache.py`
- [x] `universe` (321) — **Scan Universe**. Verify: `test_universe.py` (15)
- [x] `cost` (299). Verify: `test_cost.py` (14), `test_cost_golden.py` (4)
- [x] `transcript` (327). Verify: `test_transcript.py` (2)
- [x] `render` (464) — inbox and drill-down. Verify: parity `inbox`
- [x] `diffrows` (238) — shared diff row shape. Verify: `test_watch_render.py` row cases
- [x] `diffview` (580) — **Attributed Diff**. Verify: `test_attributed_diff.py` (8)

### Wave D — CLI and generators

- [x] `cli` (1,040) — dispatch, `<repo> <view>` rewrite, pager, `--json`. Verify: `test_cli_grammar.py` (7), `test_json_payload.py` (4), parity `help`
- [x] `briefgen` (209), `auditgen` (252). Verify: `test_generation.py` (14)
- [x] `install` (105) — Stop hook install and doctor check. Verify: unit test against a fake `~/.claude/settings.json`

### Wave E — the Watch

- [x] `watchstream` (1,058) — tailer, git watcher, Feed Events, **Activity State**. Verify: `test_watch_stream.py` (11), `test_watch_claims.py` (7), `test_watch_git.py` (7), `test_watch_worktrees.py` (7), `test_watch_activity.py` (10)
- [x] `watchrow` (262). Verify: `test_watch_rows.py` (22)
- [x] `watchui` (1,531) — ratatui app. Verify: `test_watch_render.py` (8) ported onto `ratatui::backend::TestBackend`; manual tables

## 7. Phases

### Phase 0 — foundations

- [x] P0-1 Install toolchain check (`cargo --version`); if missing, stop and tell Arj. Create `rust/` crate, pin crate versions, choose the datetime crate.
- [x] P0-2 Write ADR `0008-the-rust-port.md`: why, the 1:1 module rule, parity bar (§ 4), rejected alternatives (`git2`, PyO3 hybrid, big-bang rewrite). Add to `docs/adr/README.md`; extend the citation check to `rust/`.
- [x] P0-3 `parity/build_corpus.py`: reuse `tests/support` builders to write at least these fixture homes — empty, claude-only, codex-only, mixed with worktrees, **Remoteless Repo**, unpushed, unattributed dirt, subagent-heavy cost, briefs fresh and stale, audits present.
- [x] P0-4 Clock seam: Python has none (`datetime.now(timezone.utc)` is called directly in `cli`, `artifacts`, `briefgen`, `auditgen`, `logs`, `watchstream`, `watchui`). Add one `clock.now()` honouring `STANDUP_NOW`, route every call through it. Verify: `uv run pytest` green, output unchanged without the variable.
- [x] P0-5 `parity/run_parity.sh` with a `--python-only` self-check that proves the corpus is deterministic (two Python runs diff clean).
- [x] P0-6 Capture `standup -h` and every `standup <sub> -h` as the help baseline.

Exit: both harness layers run; Rust binary prints a version.

### Phase 1 — pure core (wave A)

- [x] All wave A boxes ticked
- [x] `cargo clippy -- -D warnings` clean

### Phase 2 — readers and the read-only views (waves B, C, `cli`)

- [x] All wave B and C boxes ticked, plus `cli`
- [x] Parity byte-identical: `standup`, `standup -a`, `standup --since`, `standup <repo>`, `cost`, `cost <repo>`, `session <handle>` with `--tools`, `--thinking`, `--raw`, every `--json`
- [x] Parity byte-identical: every error path (ambiguous handle, unknown repo, outside the **Scan Universe**, commit hash handed to `session`)
- [x] Parity: `diff`, `diff --stat`, `diff @<hash>`, `-U`, `-W`
- [x] Cold and warm cache both match; corrupt and newer-schema cache DB recover silently

### Phase 3 — LLM passes

- [x] Wave D generators and `install` ticked
- [x] § 8 D1 resolved and recorded in ADR 0003 § the LLM-pass seam
- [x] Brief written by Rust is read by Python and the reverse; same for Audits
- [ ] `_brief` hidden entry point works from the Stop hook; stays out of `-h`
- [ ] One real `standup audit` and one real brief generation run by Arj (paid; *ask* first)

### Phase 4 — the Watch

- [x] `watchstream` and `watchrow` ticked; Feed Event sequences match Python on scripted fixtures
- [ ] `watchui` layout matches the redesign specs referenced in memory (`watch-redesign-specs`); pass 2 (colour) wins over pass 1
- [x] Every key in `docs/watch-manual.md` works; every marking renders
- [x] No modal states: no pause, no buffering; sticky scroll holds the view while data flows
- [x] Staleness bound holds: display never lags the log by more than the bound in ADR 0004
- [x] Code surface stays neutral: selection rides the lane, bodies are never washed
- [ ] Arj runs both Watches side by side on a live session and signs off (*ask*)

### Phase 5 — cutover

- [ ] Rename bin to `standup`; switch the Rust cache to the real path and bump the schema stamp
- [ ] `standup install` re-points the Stop hook at the Rust binary
- [ ] README `Install`, `Use`, `Tests`; `CLAUDE.md` § The test suite; `AGENTS.md`; manuals; ADR 0004 § the stream/UI boundary (Textual → ratatui); `pyproject.toml` comments
- [ ] Citation check passes over `rust/`
- [ ] Delete `src/standup/`, `tests/`, `pyproject.toml`, `uv.lock` — *ask Arj first*; keep the parity corpus outputs as frozen goldens

## 8. Decisions

| # | Question | Default (proceed with this) | Ask? |
| --- | --- | --- | --- |
| D1 | **Expert Panel** fan-out has no Rust Agent SDK. ADR 0003 forbids moving it to plain `claude -p` (no flag turns tools off). | Implement the SDK's wire protocol to the `claude` binary in `llmpass.rs` with the same bounds (`max_turns=1`, no tools, no setting sources). If that is not achievable, keep a Python shim for `audit` only and record it in ADR 0003. Confirm first whether an official Rust SDK now exists. | ask before choosing the shim |
| D2 | Both binaries would share `~/.standup/cache/cache.db`; Python deletes a DB with a schema it does not know. | Rust uses `cache-rs.db` until Phase 5. | no |
| D3 | `syntect` token colours differ from `pygments` monokai. | Accept; require identical text and structure, map `syntect` scopes to the roles in `theme`. | no |
| D4 | `difflib.SequenceMatcher` has no exact Rust twin. | Hand-port the algorithm (junk heuristic included) so Watch blocks match. | no |
| D5 | `clap` help layout differs from `argparse`. | Match wording and completeness, not whitespace; the help baseline diff is reviewed by eye. | no |
| D6 | JSON float and key formatting. | Byte-identical; write a small formatter if `serde_json` differs. | no |

## 9. Tests not ported, with reasons


- `test_watch_rows.py`'s containment case (checks `sys.modules` in a subprocess) is replaced by a source scan: `rust/src/watchrow.rs` names no `ratatui`, `crossterm`, `termout` or `theme`.
- Tests that monkeypatch `parse_log` to prove a warm read: Rust overwrites the log with same-length blanks and restores its mtime instead.
- `docs/watch-manual.md` § 7 (troubleshooting) and § 8 (one-page key reference) have no tests of their own: neither is a key or marking table, and both restate rows already covered.
- `test_module_surfaces.py` (2) checks Python import surfaces; replace with Rust `pub` visibility review rather than a 1:1 port.

## 10. Known traps

- Python `str` slicing is by code point, Rust by byte: width, clamping and the 8-char handle must use char or grapheme logic that matches Python.
- Python `dict` preserves insertion order; use `IndexMap` wherever iteration order reaches output.
- Python `sorted` is stable and so is Rust `sort_by`; `sort_unstable` is not — do not use it on output paths.
- `mtime_ns` and file size key the cache; read them with nanosecond precision.
- Timestamps in logs may lack timezone or fractional seconds; mirror Python's parsing fallbacks exactly, including the "now" fallback in `logs.py`.
- Regexes: Python `re` is Unicode-aware by default and `\d`, `\w`, `\s` differ subtly; check each pattern.
- Pager: `cli.py` honours `PAGER` and sets `LESS`; `-P` and non-tty must behave the same.
- Hidden entry points (`_brief`) stay hidden.

## Log

_(one line per ticked box: date, box, verify command, result)_

- 2026-12-03 P0-1 `cargo build && cargo test && cargo clippy --all-targets -- -D warnings && standup-rs --version` → `standup-rs 0.1.0`. cargo lives in `~/.cargo/bin`, not on PATH. Datetime crate: chrono.
- 2026-12-03 P0-2 pinned citation check in `docs/adr/README.md` § Numbering (now covers `rust/`) → empty diff.
- 2026-12-03 P0-4 `uv run pytest -q` → 339 passed; the only `datetime.now` left is `clock.py`.
- 2026-12-03 P0-3 `parity/build_corpus.py --hash` twice → identical hash (11 fixture homes).
- 2026-12-03 P0-5 `parity/run_parity.sh --python-only` → 148/148 PASS, 0/1776 variants differ; default mode fails cleanly against the unported binary.
- 2026-12-03 P0-6 `parity/help-baseline/` → 9 files (top level + 8 subcommands), `_brief` and `_complete` not captured.
- 2026-12-03 wave A (`models`, `rates`, `handles`, `termout`, `theme`, `toolcalls`, `unidiff`, `artifacts` + new `clock`, `llmpass`) `cargo test && cargo clippy --all-targets -- -D warnings` → 187 passed, clippy clean. `unidiff` has 5 `#[ignore]`d cases waiting on `diffrows`/`diffview`/`watchstream`/`watchui`; `agent_sdk` transport is a stub until § 8 D1.
- 2026-12-03 `gitstate` `cargo test --test gitstate --test harness_repos` → 21 + 5 passed. `Commit` carries `utc_offset_secs` so `--json` can print git's own offset.
- 2026-12-03 wave B (`cache`, `logs`, `claude_logs`, `codex_logs`, `fragments`, `loops`, `brief`, `audit`, support twins `sessions`/`codex_sessions`/`repos`/`llm`/`home`/`pyjson`) `cargo test && cargo clippy --all-targets -- -D warnings` → all green. Brief/Audit files byte-identical to Python's in both directions; 16 builder goldens byte-identical. `codex_logs` keeps 10 `#[ignore]`d cases owed by `transcript`/`universe`/`cost`/`cli`/`watchstream`. Rust cache file: `~/.standup/cache/cache-rs.db`.
- 2026-12-03 `join` `cargo test --test join` → 10 passed, 3 ignored (the byte-identical inbox cases, owed by `cli`). `diffrows` `cargo test --test diffrows` → 16 passed.
- 2026-12-03 `transcript` `cargo test --test transcript` → 27 passed; port agent also matched Python byte for byte on 90 `session-*` corpus variants via a scratch driver.
- 2026-12-03 `universe`, `cost` `cargo test --test universe --test cost` → 19 + 19 passed; cost data equals Python `--json` on 6 fixture homes.
- 2026-12-03 `diffview` `cargo test --test diffview` → 15 passed; NO_COLOR byte-identical on the 22 non-error `diff-*` cases (scratch driver). Colour downgrade (truecolor → 256 → 16) ported from rich.
- 2026-12-03 `render` `cargo test --test render` → 33 passed; 276/276 inbox/drill/cost variants match Python (scratch driver; coloured `cost` needs cli's no-trailing-newline pager write).
- 2026-12-03 `briefgen`, `auditgen`, `install` `cargo test --test briefgen --test auditgen --test install` → 17 + 9 + 9 passed. Stored Audit and every pass prompt byte-identical to Python. Real `audit` fails cleanly until § 8 D1.
- 2026-12-03 `watchstream` `cargo test --test watch_stream --test watch_claims --test watch_git --test watch_worktrees --test watch_activity` → 14 + 7 + 9 + 7 + 10 passed (all 42 Python cases). `SequenceMatcher` hand-port matches CPython on 260 cases (38 where autojunk changes the answer).
- 2026-12-03 `watchrow` `cargo test --test watch_rows` → 25 passed.
- 2026-12-03 `watchui` `cargo test --test watch_render --test watch_manual` → 11 + 61 passed on `TestBackend`; 3 full-screen goldens match the Python app. Not yet run on a real terminal; the Phase 4 boxes stay open until `cli` launches it and Arj signs off. Deliberate deviation: PageDown at the bottom keeps following (Textual released it).
- 2026-12-03 `cli` `cargo test --test cli_grammar --test json_payload` → all cases; `parity/run_parity.sh -j 8` (orchestrator's own run) → `cases: 148 · PASS 148 · FAIL 0 · variants differing: 0/1776`. Help is byte-identical too (a port of CPython 3.14's `HelpFormatter`), so § 8 D5's relaxation was not needed.
- 2026-12-03 Phase 2 parity boxes: the same run covers inbox, `-a`, `--since`, drill-down, `cost`, `session` (`--tools`/`--thinking`/`--raw`), every `--json`, `diff` (+ `--stat`, `@<hash>`, `-U`, `-W`), 26 error paths, cold then warm cache. Corrupt and newer-schema cache recovery: `cargo test --test cache`.
- 2026-12-03 Phase 3: Brief and Audit files byte-identical in both directions (`cargo test --test brief --test audit --test auditgen`). OPEN: § 8 D1 (Agent SDK transport is a stub: a real `standup-rs audit` fails with a named error), `_brief` not yet exercised from a real Stop hook, the paid real runs.
- 2026-12-03 Phase 4: `cargo test --test watch_manual --test watch_render` → 61 + 11 on `TestBackend` (keys, markings, no-pause, staleness bound, selection band in the lane only). Real-terminal smoke on a pty over the `mixed-with-worktrees` fixture: Rust and Python print the same parting snapshot. OPEN: layout vs the redesign specs (not checked against the design project), Arj's side-by-side sign-off.
- 2026-12-03 Full suite at this point: `cargo test` → 743 passed, 0 failed, 0 ignored; `cargo clippy --all-targets -- -D warnings` clean; `uv run pytest -q` → 339 passed; ADR citation check → empty diff.
- 2026-12-03 § 8 D1 decided by Arj: port the wire protocol, no Python shim. `cargo test --test llmpass_sdk` → 17 passed against a fake `claude` script; argv, env and stdin lines byte-identical to a capture of the Python SDK 0.2.128. Recorded in ADR 0003 § the LLM-pass seam. OPEN (Arj to decide): the SDK sends no tool-disabling flag for `allowed_tools=[]`, so neither side turns tools off on the wire; Rust mirrors Python. No real `claude` run has been made yet (paid; ask first).
