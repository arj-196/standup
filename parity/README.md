# parity/ — Python vs Rust, byte for byte

The harness behind `docs/rust-port-plan.md` § 4 (Parity layer). Python is the
referee: a diff is a Rust bug unless the plan's § 8 says otherwise.

## Files

| Path | What |
| --- | --- |
| `build_corpus.py` | writes the fixture homes to `corpus/<home>/home/` via `tests/support` builders |
| `cases.txt` | the case list: name, home, cwd, flags, argv |
| `run_parity.sh` | runs the cases in the § 4 matrix, diffs, prints PASS/FAIL |
| `ptyrun.py` | puts stdout on a pty: the only way to force Python's colour |
| `capture_help.sh` | regenerates `help-baseline/` (P0-6) |
| `help-baseline/` | committed: `standup -h` and every `standup <sub> -h`, COLUMNS=80 |
| `corpus/`, `out/` | generated, git-ignored |

## Run

```sh
uv run python parity/build_corpus.py          # wipe + rebuild every home (~3 s)
parity/run_parity.sh --python-only            # self-check: Python vs Python, must exit 0
parity/run_parity.sh                          # Python vs rust/target/debug/standup-rs
parity/run_parity.sh diff cost-json           # only diff-* cases and cost-json*
```

- Exit 0 only on zero diff. `-j N` (or `PARITY_JOBS`) caps homes run in parallel (default 6).
- `STANDUP_PY` / `STANDUP_RS` override either binary.
- Rebuild the corpus after editing `build_corpus.py` or `tests/support/`.
  `build_corpus.py --hash` prints a tree hash; two builds must print the same one.

## The matrix

Every case runs 12 variants per side, under `env -i` with `HOME=<home>`,
`STANDUP_NOW=<corpus/now.txt>`, `TZ=UTC`, `LC_ALL=C.UTF-8`, `PAGER=cat`,
`GIT_CONFIG_{GLOBAL,SYSTEM}=/dev/null`, and `GIT_CEILING_DIRECTORIES=corpus/<home>`
(the corpus lives inside the standup checkout; without the ceiling a non-repo
dir would resolve to standup's own repo):

- `plain` — `NO_COLOR=1`, stdout piped;
  `color` — stdout on a pty (`ptyrun.py`), `TERM=xterm-256color`, `COLORTERM=truecolor`.
  Python has no env switch that forces colour when piped, hence the pty; under
  it the pager path runs, and `PAGER=cat` makes that observable;
- `COLUMNS` 80, 120, 40;
- `cold` (`~/.standup/cache` wiped first) then `warm`.

Variant dir: `out/<side>/<case>/<mode>-<width>-<cache>/{stdout,stderr,exit}`.
Under `color`, stderr goes to its own file, not the pty.

## Add a case

One line in `cases.txt`: `name home cwd flags argv…`.

- Prefix the name with its view (`inbox-`, `drill-`, `cost-`, `session-`,
  `diff-`, `error-`, `completion-`, `help-`) so selectors work.
- `cwd` is relative to the home; `.` is the home itself (not a git repo).
- `flags`: `-`, or `sgr` to compare colour variants after stripping SGR
  (§ 4: colour `diff` is held to text and structure only).
- Hashes and handles come from `corpus/<home>/vars.txt` as `{NAME}`; add new
  ones in `build_corpus.py` (`h.vars.update(...)`), never hard-code a hash.
- Never a case that runs an LLM (`audit <handle>`, `_brief`), installs a hook,
  or opens the Watch. Their `-h` is fine.

## Read a failure

The table names the first differing variant and stream, e.g.
`FAIL diff-repo 12/12 differ; first plain-80-cold: stdout stderr exit`. Then:

```sh
diff -u parity/out/python/diff-repo/plain-80-cold/stdout parity/out/rust/diff-repo/plain-80-cold/stdout
```

## Determinism rules (why two builds match)

- Fixed session ids, `start=` instants relative to one `NOW`, fixed git dates,
  name and email; mtimes pinned (logs to their last line, Artifacts to
  `generated`, everything else `NOW - 30d`).
- The corpus is **location-bound**: logs hold absolute cwds, and some outputs
  print them. Identical across builds at the same checkout path; moving the
  checkout needs a rebuild. Both sides always read the same build.
- Runs write only output-neutral state: the Derived Cache, git's index refresh.
  The corpus has no orphan Artifacts, so the inbox's orphan prune never fires.
