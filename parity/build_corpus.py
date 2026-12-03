"""Build the parity corpus: fixture homes the Python and Rust binaries both read.

    uv run python parity/build_corpus.py          # wipe and rebuild every home
    uv run python parity/build_corpus.py --hash   # rebuild, then print the tree hash

Each home is `parity/corpus/<name>/home/` — a whole `$HOME`, with
`.claude/projects`, `.codex`, `.standup` and the git repos the Sessions ran in
under `code/`. The harness (`run_parity.sh`) runs every case with
`HOME=<that dir>`, so neither binary ever sees the real `~/.claude`,
`~/.codex` or `~/.standup`.

Everything is built through the suite's own builders (`tests/support`), so the
corpus speaks the same dialects the tests do (CLAUDE.md § The test suite).

## Determinism

Two builds produce byte-identical trees and identical commit hashes:

- every Session and rollout gets a fixed id and an explicit `start=`, relative
  to one frozen instant (`NOW`, written to `corpus/now.txt`, which the harness
  exports as `STANDUP_NOW`);
- every git commit runs under fixed `GIT_AUTHOR_DATE`/`GIT_COMMITTER_DATE`,
  name and email, with global and system git config cut off;
- every file's mtime is set: a Session log's to its last line's timestamp
  (the inbox's `last_activity`, `cost`'s window gate and Artifact staleness all
  read it), an Artifact's to its `generated`, everything else to `NOW - 30d`.

**Location-bound, deliberately.** Session logs record absolute `cwd`s, git
records absolute remote and worktree paths, and a few outputs print them. The
corpus is built where it lives — `<checkout>/parity/corpus` — and two builds at
the same checkout path are identical. Moving the checkout means rebuilding;
parity is unaffected either way, because both binaries always run against the
same build. `.git/index` files are the one thing outside this rule (they carry
inode/ctime stat data no process can pin), so `--hash` leaves them out.

## Mutation

The views are read-only toward the corpus except for three output-neutral
writes: the Derived Cache under `~/.standup/cache` (the harness wipes it for
every cold run), git's index refresh, and orphan pruning of Artifacts — the
corpus has no orphan Artifacts, so that one never fires.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import os
import shutil
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

PARITY = Path(__file__).resolve().parent
REPO_ROOT = PARITY.parent
CORPUS = PARITY / "corpus"

# Isolation first, before anything from `standup` is imported: modules freeze
# `~/.standup` at import, so point HOME at the corpus — a bug here then writes
# into the corpus, never into the real durable root. Git loses its global and
# system config for the same reason the suite's conftest cuts them.
os.environ["HOME"] = str(CORPUS)
os.environ["GIT_CONFIG_GLOBAL"] = os.devnull
os.environ["GIT_CONFIG_SYSTEM"] = os.devnull
os.environ["GIT_TERMINAL_PROMPT"] = "0"
# the corpus sits inside the standup checkout: without a ceiling, a directory
# under a home that is no repo would resolve to standup's own repository
os.environ["GIT_CEILING_DIRECTORIES"] = str(CORPUS)
os.environ.pop("GIT_DIR", None)
os.environ["TZ"] = "UTC"
sys.path.insert(0, str(REPO_ROOT))

from standup import artifacts                       # noqa: E402
from standup import audit as audit_mod              # noqa: E402
from standup import brief as brief_mod              # noqa: E402
from standup.models import Brief                    # noqa: E402

from tests.support.codex_sessions import CodexLog  # noqa: E402
from tests.support.repos import ScratchRepo, make_repo  # noqa: E402
from tests.support.sessions import SessionLog  # noqa: E402

# The frozen instant every case runs at. A Monday in the middle of a month, so
# the calendar-month cost window, the 7-day Recent Window and `--since 2w` all
# cut the corpus differently.
NOW = datetime(2026, 6, 15, 12, 0, 0, tzinfo=timezone.utc)
STANDUP_NOW = "2026-06-15T12:00:00Z"
DEFAULT_MTIME = NOW - timedelta(days=30)

# usage heavy enough to clear the Loop display floor and move the cost ranking
BIG = {"input_tokens": 900, "output_tokens": 120_000,
       "cache_read_input_tokens": 4_000, "cache_creation_input_tokens": 1_000}
GRIND = {"input_tokens": 2_000, "output_tokens": 30_000,
         "cache_read_input_tokens": 60_000, "cache_creation_input_tokens": 5_000}

# a body line wider than every COLUMNS the harness uses, for `diff -W`
LONG_LINE = ("LONG = '" + "the quick brown fox jumps over the lazy dog; " * 4).rstrip() + "'\n"


def ago(**kw) -> datetime:
    return NOW - timedelta(**kw)


# ── deterministic git ─────────────────────────────────────────────────────


@contextlib.contextmanager
def dated(when: datetime, *, author: tuple[str, str] | None = None):
    """Run git with a fixed author/committer date (and optionally author)."""
    stamp = when.strftime("%Y-%m-%dT%H:%M:%S+0000")
    keys = {"GIT_AUTHOR_DATE": stamp, "GIT_COMMITTER_DATE": stamp}
    if author:
        keys.update(GIT_AUTHOR_NAME=author[0], GIT_AUTHOR_EMAIL=author[1])
    old = {k: os.environ.get(k) for k in keys}
    os.environ.update(keys)
    try:
        yield
    finally:
        for k, v in old.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v


def repo_at(home: Path, name: str, *, remote: bool = True,
            when: datetime | None = None, files: dict[str, str] | None = None) -> ScratchRepo:
    """A repo under `<home>/code/<name>`, initial commit (README plus `files`)
    dated `when` and — with a remote — pushed."""
    with dated(when or ago(days=40)):
        repo = make_repo(home / "code" / name, remote=remote, initial_commit=False)
        repo.write("README.md", f"# {name}\n")
        for rel, text in (files or {}).items():
            repo.write(rel, text)
        repo.commit("Initial commit")
        if remote:
            repo.push()
    return repo


def commit(repo: ScratchRepo, message: str, when: datetime, files: dict[str, str],
           *, author: tuple[str, str] | None = None, push: bool = False) -> str:
    """Write `files`, commit them at `when`; return the short sha."""
    for rel, text in files.items():
        repo.write(rel, text)
    with dated(when, author=author):
        sha = repo.commit(message, files=list(files))
        if push:
            repo.push()
    return sha


# ── Sessions on disk ──────────────────────────────────────────────────────


def _last_stamp(lines: list[dict]) -> datetime:
    stamps = [l["timestamp"] for l in lines if isinstance(l.get("timestamp"), str)]
    return datetime.fromisoformat(max(stamps).replace("Z", "+00:00"))


def set_mtime(path: Path, when: datetime) -> None:
    t = when.timestamp()
    os.utime(path, (t, t))


class Home:
    """One fixture home and the names the case list refers to (`vars.txt`)."""

    def __init__(self, name: str):
        self.name = name
        self.root = CORPUS / name
        self.home = self.root / "home"
        self.projects = self.home / ".claude" / "projects"
        self.codex = self.home / ".codex"
        self.vars: dict[str, str] = {}
        self.mtimes: dict[Path, datetime] = {}
        self.home.mkdir(parents=True)

    def repo(self, name: str, **kw) -> ScratchRepo:
        return repo_at(self.home, name, **kw)

    def cwd(self, rel: str) -> str:
        return str(self.home / rel)

    def save(self, log: SessionLog) -> Path:
        path = log.save(self.projects)
        self.mtimes[path] = _last_stamp(log.lines)
        return path

    def save_subagent(self, log: SessionLog, parent: SessionLog, **kw) -> Path:
        path = log.save_subagent(self.projects, parent, **kw)
        self.mtimes[path] = _last_stamp(log.lines)
        self.mtimes[path.with_name(path.name.replace(".jsonl", ".meta.json"))] = \
            _last_stamp(log.lines)
        return path

    def save_codex(self, log: CodexLog, **kw) -> Path:
        path = log.save(self.codex, **kw)
        self.mtimes[path] = _last_stamp(log.lines)
        return path

    def brief(self, session_id: str, objective: str, *, generated: datetime,
              status: str | None = None, body: str = "", gen_usage: dict | None = None) -> None:
        artifacts.ROOT = self.home / ".standup"
        path = brief_mod.save(Brief(session_id=session_id, objective=objective,
                                    status=status, generated=generated,
                                    model="claude-haiku-4-5", body=body,
                                    gen_usage=gen_usage))
        self.mtimes[path] = generated

    def audit(self, session_id: str, body: str, *, generated: datetime,
              target_title: str, siblings: int = 0, overhead: list[dict]) -> None:
        artifacts.ROOT = self.home / ".standup"
        path = audit_mod.save(audit_mod.Audit(
            session_id=session_id, body=body, generated=generated,
            target_title=target_title, siblings_considered=siblings,
            overhead=overhead))
        self.mtimes[path] = generated

    def finish(self) -> None:
        """Pin every mtime outside `.git`, and write `vars.txt`."""
        for dirpath, dirnames, filenames in os.walk(self.home):
            dirnames[:] = [d for d in dirnames if d != ".git"]
            for f in filenames:
                p = Path(dirpath) / f
                if p.is_symlink():
                    continue
                set_mtime(p, self.mtimes.get(p, DEFAULT_MTIME))
        self.vars["HOME"] = str(self.home)
        (self.root / "vars.txt").write_text(
            "".join(f"{k}={v}\n" for k, v in sorted(self.vars.items())))
        set_mtime(self.root / "vars.txt", DEFAULT_MTIME)


# ── the homes ─────────────────────────────────────────────────────────────


def build_empty() -> None:
    """Claude Code installed, no Session ever recorded."""
    h = Home("empty")
    h.projects.mkdir(parents=True)
    h.finish()


def build_no_logs() -> None:
    """Neither agent's log root exists: the Scan Universe cannot be read."""
    h = Home("no-logs")
    h.finish()


def build_claude_only() -> None:
    """Claude Code alone, over four repos and one non-repo directory.

    `tt` carries the canonical shapes — a claimed unpushed commit, attributed
    dirt, thinking, tools, a meta line, an interrupt — and two Sessions whose
    handles share the prefix `5e55` (the ambiguous-handle error). `api` and
    `app` share the Project Handle prefix `ap`. `api` has pushed work in and
    out of the Recent Window. `untouched` is a repo no Session ran in.
    """
    h = Home("claude-only")
    tt = h.repo("tt", when=ago(days=10), files={"alpha.py": "x = 1\n",
                                                "lib/util.py": "def util():\n    return 0\n"})
    tt_cwd = str(tt.path)
    sha = commit(tt, "Add alpha and beta", ago(hours=4, minutes=50),
                 {"alpha.py": "x = 2\n", "beta.py": "print('two')\n"})
    s1 = (SessionLog(session_id="5e55a001-0000-4000-8000-000000000001", cwd=tt_cwd,
                     start=ago(hours=5))
          .prompt("teach the inbox to read a fixture")
          .ai_title("Teach the inbox to read")
          .thinking("The fixture needs alpha first, then beta.")
          .call("Read", file_path=f"{tt_cwd}/alpha.py")
          .tool_result("x = 1")
          .edit(f"{tt_cwd}/alpha.py", old_string="x = 1", new_string="x = 2")
          .edit(f"{tt_cwd}/beta.py", tool="Write", content="print('two')\n")
          .call("Bash", command="pytest -x tests/", description="Run the tests")
          .tool_result("3 passed")
          .turn("Committing.")
          .commit(sha, "Add alpha and beta", files=2))
    h.save(s1)

    # S2: pending dirt, partly hers (gamma.py, alpha.py), plus a hand file
    tt.write("alpha.py", "x = 3\ny = 4\n")
    tt.write("gamma.py", "def gamma():\n    return 3\n" + LONG_LINE)
    tt.write("notes.txt", "a scratch note nobody's session wrote\n")
    s2 = (SessionLog(session_id="5e55b002-0000-4000-8000-000000000002", cwd=tt_cwd,
                     start=ago(hours=2))
          .prompt("add a gamma module")
          .custom_title("Gamma module")
          .meta("<command-name>/review</command-name> injected skill body")
          .edit(f"{tt_cwd}/gamma.py", tool="Write",
                content="def gamma():\n    return 3\n" + LONG_LINE)
          .interrupt()
          .prompt("and bump alpha while you are there")
          .edit(f"{tt_cwd}/alpha.py", old_string="x = 2", new_string="x = 3\ny = 4")
          .turn("Done — gamma added and alpha bumped."))
    h.save(s2)
    h.vars.update(TT_COMMIT=sha, TT_S1="5e55a001", TT_S2="5e55b002")

    # api: pushed work, one commit inside the 7-day window and one outside it
    api = h.repo("api", when=ago(days=30), files={"server.py": "PORT = 80\n"})
    api_cwd = str(api.path)
    old_sha = commit(api, "Move to port 8000", ago(days=12), {"server.py": "PORT = 8000\n"},
                     push=True)
    h.save(SessionLog(session_id="a9100001-0000-4000-8000-000000000003", cwd=api_cwd,
                      start=ago(days=12, minutes=10))
           .prompt("move the server to 8000").ai_title("Port 8000")
           .edit(f"{api_cwd}/server.py", old_string="PORT = 80", new_string="PORT = 8000")
           .commit(old_sha, "Move to port 8000"))
    new_sha = commit(api, "Add a health route", ago(days=3),
                     {"health.py": "def health():\n    return 'ok'\n"}, push=True)
    h.save(SessionLog(session_id="a9100002-0000-4000-8000-000000000004", cwd=api_cwd,
                      start=ago(days=3, minutes=10))
           .prompt("add a health route").ai_title("Health route")
           .edit(f"{api_cwd}/health.py", tool="Write",
                 content="def health():\n    return 'ok'\n")
           .commit(new_sha, "Add a health route"))
    h.vars.update(API_OLD_COMMIT=old_sha, API_COMMIT=new_sha, API_S="a9100002")

    # app: a pending edit a day old
    app = h.repo("app", when=ago(days=20), files={"app.py": "DEBUG = False\n"})
    app.write("app.py", "DEBUG = True\n")
    h.save(SessionLog(session_id="c0ffee01-0000-4000-8000-000000000005", cwd=str(app.path),
                      start=ago(days=1))
           .prompt("turn debug on").ai_title("Debug on")
           .edit(f"{app.path}/app.py", old_string="DEBUG = False", new_string="DEBUG = True")
           .turn("Debug is on."))

    # untouched: a repo the Scan Universe never saw a Session in
    h.repo("untouched", when=ago(days=5))

    # notes: a directory outside git — cost groups it, the inbox cannot
    (h.home / "notes").mkdir()
    h.save(SessionLog(session_id="0b5e0001-0000-4000-8000-000000000006",
                      cwd=h.cwd("notes"), start=ago(hours=8))
           .prompt("summarise my notes").ai_title("Summarise notes")
           .turn("Here is the summary."))
    h.finish()


def build_codex_only() -> None:
    """Codex alone: a claimed unpushed commit, pending patches, an aborted turn,
    reasoning, and an archived rollout."""
    h = Home("codex-only")
    ro = h.repo("rollout", when=ago(days=9), files={"alpha.py": "x = 1\n"})
    cwd = str(ro.path)
    sha = commit(ro, "Add alpha and beta", ago(hours=6, minutes=40),
                 {"alpha.py": "x = 2\n", "beta.py": "print('two')\n"})
    h.save_codex(CodexLog(session_id="01a00000-0000-7000-8000-000000000001", cwd=cwd,
                          start=ago(hours=7))
                 .environment()
                 .prompt("teach the inbox to read a rollout")
                 .reasoning()
                 .turn("On it.", phase="commentary")
                 .patch("alpha.py", old="x = 1", new="x = 2")
                 .result("Success. Updated the following files:\nM alpha.py", exit_code=None)
                 .usage()
                 .add_file("beta.py", "print('two')\n")
                 .result("Success. Updated the following files:\nA beta.py", exit_code=None)
                 .usage()
                 .commit(sha, "Add alpha and beta", files=2)
                 .turn("Committed.")
                 .complete())
    # pending: a patch to alpha.py and an aborted second turn
    ro.write("alpha.py", "x = 5\n")
    h.save_codex(CodexLog(session_id="01a00000-0000-7000-8000-000000000002", cwd=cwd,
                          start=ago(hours=1))
                 .environment()
                 .prompt("bump alpha to five")
                 .reasoning("**Bumping alpha**")
                 .patch("alpha.py", old="x = 2", new="x = 5")
                 .result("Success. Updated the following files:\nM alpha.py", exit_code=None)
                 .usage(model="gpt-5.5")
                 .shell("pytest -q").result("1 passed")
                 .turn("Bumped.")
                 .prompt("now rename it")
                 .aborted())
    h.save_codex(CodexLog(session_id="01a00000-0000-7000-8000-000000000003", cwd=cwd,
                          start=ago(days=2))
                 .prompt("look around").turn("Read the tree.").complete(),
                 archived=True)
    h.vars.update(RO_COMMIT=sha, RO_S2="01a00000-0000-7000-8000-000000000002")
    h.finish()


def build_mixed_with_worktrees() -> None:
    """Both agents on one Repo Entry: Claude Code in the main checkout, Codex
    and a Claude subagent in a worktree on `feature`."""
    h = Home("mixed-with-worktrees")
    mono = h.repo("mono", when=ago(days=15), files={"core.py": "VERSION = 1\n"})
    main_cwd = str(mono.path)
    with dated(ago(hours=3)):
        wt = mono.add_worktree(h.home / "code" / "mono-wt", branch="feature")
    wt_cwd = str(wt.path)

    sha = commit(mono, "Bump version", ago(hours=2, minutes=50), {"core.py": "VERSION = 2\n"})
    parent = (SessionLog(session_id="3a1a0001-0000-4000-8000-000000000001", cwd=main_cwd,
                         start=ago(hours=3))
              .prompt("bump the version and spin a worktree agent for the feature")
              .ai_title("Version bump + feature agent")
              .edit(f"{main_cwd}/core.py", old_string="VERSION = 1", new_string="VERSION = 2")
              .commit(sha, "Bump version")
              .call("Task", description="Build the feature", prompt="build it",
                    subagent_type="general-purpose")
              .tool_result("agent finished"))
    h.save(parent)
    agent = (SessionLog(session_id="agent0001", cwd=wt_cwd, sidechain=True,
                        start=ago(hours=2, minutes=40))
             .prompt("build it")
             .edit(f"{wt_cwd}/feature.py", tool="Write", content="def feature():\n    pass\n")
             .turn("Feature scaffolded.", model="claude-opus-5"))
    h.save_subagent(agent, parent, description="Build the feature")
    wt.write("feature.py", "def feature():\n    pass\n")
    fsha = commit(wt, "Scaffold the feature", ago(hours=2, minutes=30),
                  {"feature.py": "def feature():\n    pass\n"})

    # Codex in the worktree, pending
    wt.write("feature.py", "def feature():\n    return 42\n")
    h.save_codex(CodexLog(session_id="01b00000-0000-7000-8000-000000000001", cwd=wt_cwd,
                          branch="feature", start=ago(minutes=50))
                 .environment()
                 .prompt("make the feature return the answer")
                 .patch("feature.py", old="    pass", new="    return 42")
                 .result("Success. Updated the following files:\nM feature.py", exit_code=None)
                 .usage()
                 .turn("It returns 42 now.")
                 .complete())
    # Claude in the main checkout, pending
    mono.write("core.py", "VERSION = 3\n")
    h.save(SessionLog(session_id="3a1a0002-0000-4000-8000-000000000002", cwd=main_cwd,
                      start=ago(minutes=30))
           .prompt("bump again").ai_title("Second bump")
           .edit(f"{main_cwd}/core.py", old_string="VERSION = 2", new_string="VERSION = 3"))
    h.vars.update(MONO_COMMIT=sha, WT_COMMIT=fsha, MONO_S1="3a1a0001",
                  WT_CODEX="01b00000")
    h.finish()


def build_remoteless() -> None:
    """A Remoteless Repo (ADR 0006): committed is terminal, so its commits are
    Done and there is no Unpushed tier; plus one pending edit."""
    h = Home("remoteless")
    loc = h.repo("local", remote=False, when=ago(days=8), files={"main.py": "print(1)\n"})
    cwd = str(loc.path)
    a = commit(loc, "Print two", ago(days=2), {"main.py": "print(2)\n"})
    b = commit(loc, "Add docs", ago(days=1, hours=23), {"DOCS.md": "# docs\n"})
    h.save(SessionLog(session_id="10ca1001-0000-4000-8000-000000000001", cwd=cwd,
                      start=ago(days=2, minutes=10))
           .prompt("print two and add docs").ai_title("Print two")
           .edit(f"{cwd}/main.py", old_string="print(1)", new_string="print(2)")
           .commit(a, "Print two")
           .edit(f"{cwd}/DOCS.md", tool="Write", content="# docs\n")
           .commit(b, "Add docs"))
    loc.write("main.py", "print(3)\n")
    h.save(SessionLog(session_id="10ca1002-0000-4000-8000-000000000002", cwd=cwd,
                      start=ago(hours=1))
           .prompt("print three").ai_title("Print three")
           .edit(f"{cwd}/main.py", old_string="print(2)", new_string="print(3)"))
    h.vars.update(LOCAL_COMMIT=a, LOCAL_S="10ca1002")
    h.finish()


def build_unpushed() -> None:
    """Three unpushed commits: two claimed by Sessions, one hand commit by
    another author."""
    h = Home("unpushed")
    ship = h.repo("ship", when=ago(days=14), files={"a.txt": "a\n"})
    cwd = str(ship.path)
    s1 = commit(ship, "Edit a", ago(hours=9), {"a.txt": "a1\n"})
    h.save(SessionLog(session_id="5b1b0001-0000-4000-8000-000000000001", cwd=cwd,
                      start=ago(hours=9, minutes=10))
           .prompt("edit a").ai_title("Edit a")
           .edit(f"{cwd}/a.txt", old_string="a", new_string="a1")
           .commit(s1, "Edit a"))
    hand = commit(ship, "Hand fix", ago(hours=6), {"hand.txt": "by hand\n"},
                  author=("Someone Else", "else@standup.invalid"))
    s2 = commit(ship, "Add b", ago(hours=3), {"b.txt": "b\n"})
    h.save(SessionLog(session_id="5b1b0002-0000-4000-8000-000000000002", cwd=cwd,
                      start=ago(hours=3, minutes=10))
           .prompt("add b").ai_title("Add b")
           .edit(f"{cwd}/b.txt", tool="Write", content="b\n")
           .commit(s2, "Add b"))
    h.vars.update(SHIP_COMMIT=s2, SHIP_HAND=hand, SHIP_S="5b1b0002")
    h.finish()


def build_unattributed_dirt() -> None:
    """Every Attribution verdict in one working tree: likely, shared (two
    Sessions in one hunk), unaccounted (a hand edit in a touched file),
    unattributed (files no Session touched), plus a staged change and a
    deletion."""
    h = Home("unattributed-dirt")
    dirt = h.repo("dirt", when=ago(days=6), files={
        "shared.py": "def one():\n    return 1\n\n\ndef two():\n    return 2\n",
        "touched.py": "a = 0\n" + "".join(f"pad{i} = {i}\n" for i in range(12)) + "b = 0\n",
        "plain.txt": "untouched by agents\n",
        "gone.txt": "to be deleted\n",
    })
    cwd = str(dirt.path)
    dirt.write("shared.py", "def one():\n    return 10\n\n\ndef two():\n    return 20\n")
    dirt.write("touched.py",
               "a = 1\n" + "".join(f"pad{i} = {i}\n" for i in range(12)) + "b = 99\n")
    dirt.write("plain.txt", "edited by hand\n")
    dirt.write("stray.log", "nobody wrote this\n")
    (dirt.path / "gone.txt").unlink()
    dirt.write("staged.py", "STAGED = True\n")
    dirt.git("add", "staged.py")
    h.save(SessionLog(session_id="d1d10001-0000-4000-8000-000000000001", cwd=cwd,
                      start=ago(hours=4))
           .prompt("return ten from one").ai_title("One returns ten")
           .edit(f"{cwd}/shared.py", old_string="    return 1", new_string="    return 10")
           .edit(f"{cwd}/touched.py", old_string="a = 0", new_string="a = 1")
           .edit(f"{cwd}/staged.py", tool="Write", content="STAGED = True\n"))
    h.save(SessionLog(session_id="d1d10002-0000-4000-8000-000000000002", cwd=cwd,
                      start=ago(hours=2))
           .prompt("return twenty from two").ai_title("Two returns twenty")
           .edit(f"{cwd}/shared.py", old_string="    return 2", new_string="    return 20"))
    h.vars.update(DIRT_S1="d1d10001", DIRT_S2="d1d10002")
    h.finish()


def build_subagent_heavy_cost() -> None:
    """Cost's hard cases: a parent with three subagents (one heavy, one on an
    unpriced model), an above-floor Loop, a light second project, a
    non-repo directory, and Sessions before this month and earlier in it."""
    h = Home("subagent-heavy-cost")
    heavy = h.repo("heavy", when=ago(days=40), files={"x.py": "x = 0\n"})
    cwd = str(heavy.path)
    parent = (SessionLog(session_id="beefa001-0000-4000-8000-000000000001", cwd=cwd,
                         start=ago(hours=6))
              .prompt("fan the work out").ai_title("Heavy lifting")
              .call("Task", description="explore", prompt="explore",
                    subagent_type="Explore").tool_result("explored")
              .turn("spawning"))
    for _ in range(6):   # a grind: the same shell command, priced turns, an above-floor Loop
        parent.call("Bash", usage=GRIND, command="pytest -x tests/test_x.py").tool_result("1 failed")
    parent.edit(f"{cwd}/x.py", old_string="x = 0", new_string="x = 1").turn("reporting")
    h.save(parent)
    h.save_subagent(SessionLog(session_id="agentbig1", cwd=cwd, sidechain=True,
                               start=ago(hours=5, minutes=50))
                    .turn("at length", model="claude-opus-5", usage=BIG),
                    parent, description="Write the long report")
    h.save_subagent(SessionLog(session_id="agentnova", cwd=cwd, sidechain=True,
                               start=ago(hours=5, minutes=40))
                    .turn("from the future", model="claude-nova-6"),
                    parent, description="Try the new model", agent_type="Explore")
    h.save_subagent(SessionLog(session_id="agenthaik", cwd=cwd, sidechain=True,
                               start=ago(hours=5, minutes=30))
                    .turn("quick look", model="claude-haiku-4-5"),
                    parent, description="Quick look")
    heavy.write("x.py", "x = 1\n")

    light = h.repo("light", when=ago(days=40))
    h.save(SessionLog(session_id="11e40001-0000-4000-8000-000000000002", cwd=str(light.path),
                      start=ago(days=2))
           .prompt("a small thing").ai_title("Small thing").turn("done"))
    h.save(SessionLog(session_id="11e40002-0000-4000-8000-000000000003", cwd=str(light.path),
                      start=ago(days=10))
           .prompt("earlier this month").ai_title("Earlier this month")
           .turn("done", model="gpt-5.4"))
    h.save(SessionLog(session_id="11e40003-0000-4000-8000-000000000004", cwd=str(light.path),
                      start=datetime(2026, 5, 20, 9, 0, tzinfo=timezone.utc))
           .prompt("last month").ai_title("Last month")
           .turn("done", model="claude-opus-5", usage=BIG))
    (h.home / "scratch").mkdir()
    h.save(SessionLog(session_id="5c7a0001-0000-4000-8000-000000000005",
                      cwd=h.cwd("scratch"), start=ago(hours=20))
           .prompt("think out loud").custom_title("Scratch thinking")
           .turn("thinking", model="claude-fable-5"))
    h.vars.update(HEAVY_S="beefa001")
    h.finish()


def build_briefs_fresh_and_stale() -> None:
    """Session Briefs in every state a reader hedges: fresh, stale, a non-done
    status, a priced generation (Brief Overhead), and a Session with none."""
    h = Home("briefs-fresh-and-stale")
    br = h.repo("brief", when=ago(days=12), files={"one.txt": "1\n", "two.txt": "2\n",
                                                   "three.txt": "3\n", "four.txt": "4\n"})
    cwd = str(br.path)
    usage = {"input_tokens": 4_000, "output_tokens": 300}
    specs = [
        ("b1ef0001-0000-4000-8000-000000000001", "one.txt", ago(hours=5),
         dict(objective="Teach one.txt to count", status="in-progress",
              body="Working through the counting change.", gen_usage=usage), "fresh"),
        ("b1ef0002-0000-4000-8000-000000000002", "two.txt", ago(hours=4),
         dict(objective="Rewrite two.txt", status="done",
              body="Rewrote it.", gen_usage=usage), "stale"),
        ("b1ef0003-0000-4000-8000-000000000003", "three.txt", ago(hours=3),
         dict(objective="Fix three.txt, blocked on review", status="blocked",
              body="Waiting for a reviewer."), "fresh"),
        ("b1ef0004-0000-4000-8000-000000000004", "four.txt", ago(hours=2), None, None),
    ]
    for sid, rel, start, brief, kind in specs:
        br.write(rel, rel.upper() + "\n")
        log = (SessionLog(session_id=sid, cwd=cwd, start=start)
               .prompt(f"change {rel}").ai_title(f"Change {rel}")
               .edit(f"{cwd}/{rel}", tool="Write", content=rel.upper() + "\n")
               .turn("changed"))
        h.save(log)
        if brief is None:
            continue
        end = _last_stamp(log.lines)
        generated = end + timedelta(seconds=30) if kind == "fresh" else end - timedelta(hours=1)
        h.brief(sid, generated=generated, **brief)
    h.vars.update(BRIEF_FRESH="b1ef0001", BRIEF_STALE="b1ef0002", BRIEF_NONE="b1ef0004")
    h.finish()


def build_audits_present() -> None:
    """Stored Audits — one current, one its Session continued past — whose
    Audit Overhead the cost view prices, beside a Brief."""
    h = Home("audits-present")
    au = h.repo("audited", when=ago(days=12), files={"job.sh": "echo 1\n"})
    cwd = str(au.path)
    overhead = [
        {"label": "loop", "model": "claude-sonnet-5",
         "usage": {"input_tokens": 20_000, "output_tokens": 1_500}},
        {"label": "cpu", "model": "claude-sonnet-5",
         "usage": {"input_tokens": 18_000, "output_tokens": 1_200}},
        {"label": "prompt", "model": "claude-sonnet-5",
         "usage": {"input_tokens": 15_000, "output_tokens": 900}},
        {"label": "recurrence", "model": "claude-sonnet-5",
         "usage": {"input_tokens": 25_000, "output_tokens": 1_000}},
        {"label": "concluder", "model": "claude-opus-5",
         "usage": {"input_tokens": 30_000, "output_tokens": 3_000}},
    ]
    a1 = (SessionLog(session_id="a0d10001-0000-4000-8000-000000000001", cwd=cwd,
                     start=ago(hours=6))
          .prompt("run the job until it passes").ai_title("Run the job"))
    for _ in range(5):
        a1.call("Bash", usage=GRIND, command="sh job.sh").tool_result("exit 1")
    a1.edit(f"{cwd}/job.sh", old_string="echo 1", new_string="echo 2").turn("passing now")
    h.save(a1)
    au.write("job.sh", "echo 2\n")
    end1 = _last_stamp(a1.lines)
    h.audit(a1.session_id, "## Verdict\n\nThe job loop is scriptable.\n\n"
            "## Handoff Prompt\n\n```\nWrite a script that reruns job.sh.\n```",
            generated=end1 + timedelta(minutes=1), target_title="Run the job",
            siblings=1, overhead=overhead)
    h.brief(a1.session_id, "Get job.sh passing", status="done",
            generated=end1 + timedelta(seconds=20))

    a2 = (SessionLog(session_id="a0d10002-0000-4000-8000-000000000002", cwd=cwd,
                     start=ago(hours=3))
          .prompt("tidy the job").ai_title("Tidy the job")
          .edit(f"{cwd}/job.sh", old_string="echo 2", new_string="echo 2 # tidy")
          .turn("tidied"))
    h.save(a2)
    au.write("job.sh", "echo 2 # tidy\n")
    h.audit(a2.session_id, "## Verdict\n\nNothing to automate.",
            generated=_last_stamp(a2.lines) - timedelta(hours=1), target_title="Tidy the job",
            overhead=overhead[:1])
    h.vars.update(AUDIT_S1="a0d10001", AUDIT_S2="a0d10002")
    h.finish()


BUILDERS = {
    "empty": build_empty,
    "no-logs": build_no_logs,
    "claude-only": build_claude_only,
    "codex-only": build_codex_only,
    "mixed-with-worktrees": build_mixed_with_worktrees,
    "remoteless": build_remoteless,
    "unpushed": build_unpushed,
    "unattributed-dirt": build_unattributed_dirt,
    "subagent-heavy-cost": build_subagent_heavy_cost,
    "briefs-fresh-and-stale": build_briefs_fresh_and_stale,
    "audits-present": build_audits_present,
}


# ── the tree hash ─────────────────────────────────────────────────────────


def tree_hash(root: Path) -> str:
    """sha256 over every file's path, content and mtime (ns) — `.git/index`
    files excepted, whose stat data no build can pin. Mtimes inside `.git` are
    git's own and are left out; contents (objects, refs, reflogs) are in."""
    h = hashlib.sha256()
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames.sort()
        for f in sorted(filenames):
            p = Path(dirpath) / f
            rel = p.relative_to(root).as_posix()
            in_git = "/.git/" in f"/{rel}" or rel.startswith(".git/")
            if in_git and f == "index":
                continue
            h.update(rel.encode() + b"\0")
            if p.is_symlink():
                h.update(b"L" + os.readlink(p).encode())
                continue
            h.update(p.read_bytes())
            if not in_git:
                h.update(str(p.stat().st_mtime_ns).encode())
            h.update(b"\0")
    return h.hexdigest()


def main() -> int:
    ap = argparse.ArgumentParser(description="Build the parity corpus (wipes it first).")
    ap.add_argument("--hash", action="store_true",
                    help="print the corpus tree hash after building")
    ap.add_argument("--hash-only", action="store_true",
                    help="print the tree hash of the existing corpus; build nothing")
    args = ap.parse_args()
    if args.hash_only:
        print(tree_hash(CORPUS))
        return 0
    if CORPUS.exists():
        shutil.rmtree(CORPUS)
    CORPUS.mkdir(parents=True)
    (CORPUS / "now.txt").write_text(STANDUP_NOW + "\n")
    set_mtime(CORPUS / "now.txt", DEFAULT_MTIME)
    for name, build in BUILDERS.items():
        build()
        print(f"built {name}", file=sys.stderr)
    if args.hash:
        print(tree_hash(CORPUS))
    return 0


if __name__ == "__main__":
    sys.exit(main())
