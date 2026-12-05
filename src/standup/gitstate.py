"""Git state: the Checkout interface, and the Repo Entry built out of it.

Repo identity is `git rev-parse --git-common-dir` (worktrees roll up under
their main checkout; independent clones stay separate).

**One module runs git.** `_git` is the single subprocess call site in Standup,
and every other module — the Attributed Diff, the Watch, the drill-down — asks
a *named question* about a **Checkout** (CONTEXT.md) instead of assembling
argv: `branch()`, `status()`, `head_sha()`, `path_diff()`, `commit_meta()`,
`unpushed_count()`. That is the Checkout interface. What it keeps in one place
is everything a caller would otherwise have to re-decide: the porcelain status
shape and its rename arrow, the `\\x1f`-separated commit-log format and its
parser, the diff flags that make output stable (`--no-color --no-ext-diff
--find-renames`), and the failure convention below.

**A question git cannot answer returns nothing, never an exception.** `None`
(or `""`, or `[]`, per the signature) means "git declined" — a missing object,
a directory that is not a repo, a timeout. Callers poll on timers and render
snapshots; a raised error there would turn a transient failure into a crash.
Where "git declined" and "the answer is empty" must be told apart, the return
type says so: `worktrees()` is `None` on failure and a list otherwise, because
the Watch would otherwise read a failed `worktree list` as every worktree
having been removed.
"""

from __future__ import annotations

import os
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from datetime import datetime

from . import prof
from .models import Checkout, Commit, PendingFile, RepoEntry

SEP = "\x1f"
# One commit, one line, record-separated: the fields every view needs, in the
# only format Standup asks git for. `_parse_commits` is its only reader.
LOG_FORMAT = f"%H{SEP}%h{SEP}%s{SEP}%cI{SEP}%ae{SEP}%an"
LOG_FIELDS = 6
UNPUSHED_CAP = 30
MAX_GIT_WORKERS = 16
# stable diff output: no pager colour, no user's external differ, renames
# detected so a move is not read as a delete plus a create
DIFF_FLAGS = ("--no-color", "--no-ext-diff", "--find-renames")


_GIT_PROGRAM: str | None = None


def _is_exe(p: str) -> bool:
    try:
        return os.path.isfile(p) and bool(os.stat(p).st_mode & 0o111)
    except OSError:
        return False


def _resolve_git_program() -> str | None:
    """The macOS `/usr/bin/git` stub, resolved to the real binary it forwards
    to — or None, which leaves plain `git`.

    On macOS `PATH` usually reaches `/usr/bin/git`, which is not git but a stub
    that looks up the active developer directory and re-executes the real
    binary on every spawn (a scan makes several hundred). Doing that lookup
    ourselves, once, answers the same question the stub answers each time. It is
    the *same executable* the stub would have run, found by asking the stub's own
    question (`xcode-select -p`); anything unexpected — another git first on
    `PATH`, no answer, no git in that directory — leaves plain `git`
    (as the Rust build's `git_program`, ADR 0008 § the dependency mapping).
    """
    if sys.platform != "darwin":
        return None
    path = os.environ.get("PATH")
    if path is None:
        return None
    # what `git` means to a spawn: the first executable of that name on PATH
    on_path = next((os.path.join(d, "git") for d in path.split(os.pathsep)
                    if _is_exe(os.path.join(d, "git"))), None)
    if on_path != "/usr/bin/git":
        return None
    try:
        printed = subprocess.run(["/usr/bin/xcode-select", "-p"], capture_output=True,
                                 text=True, stdin=subprocess.DEVNULL)
    except OSError:
        return None
    if printed.returncode != 0:
        return None
    real = os.path.join(printed.stdout.rstrip("\n"), "usr/bin/git")
    return real if _is_exe(real) else None


def _git_program() -> str:
    """The program every question runs: `git` as `PATH` names it, with the macOS
    stub resolved past once per process (see `_resolve_git_program`)."""
    global _GIT_PROGRAM
    if _GIT_PROGRAM is None:
        _GIT_PROGRAM = _resolve_git_program() or "git"
    return _GIT_PROGRAM


def _git(path: str, *args: str) -> str | None:
    """Run git in `path` and return stdout, or None if it could not answer.

    The one place Standup shells out. Everything above it is a named question.
    """
    t0 = time.perf_counter_ns()
    out = _git_inner(path, args)
    prof.add_lazy(lambda: "git " + " ".join(args[:2]), time.perf_counter_ns() - t0, 1)
    return out


def _git_inner(path: str, args: tuple[str, ...]) -> str | None:
    try:
        res = subprocess.run(
            [_git_program(), "-C", path, *args],
            capture_output=True, text=True, timeout=15,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if res.returncode != 0:
        return None
    return res.stdout


def _parse_commits(out: str | None) -> list[Commit]:
    """`LOG_FORMAT` records -> Commits, in the order git listed them (newest
    first).

    A line that is not that format is dropped rather than guessed at, and so is
    one whose `%cI` will not parse — a Commit without a time cannot be windowed,
    aged or bounded, and every view does at least one of those. `%cI` is
    machine-written ISO-8601, so the drop is a floor, not a path.
    """
    commits = []
    for line in (out or "").splitlines():
        parts = line.split(SEP)
        if len(parts) != LOG_FIELDS:
            continue
        sha, short, subject, ciso, email, name = parts
        try:
            when = datetime.fromisoformat(ciso)
        except ValueError:
            continue
        commits.append(Commit(sha=sha, short=short, subject=subject, when=when,
                              author_email=email, author_name=name))
    return commits


# --------------------------------------------------------------------------
# the Checkout interface: named questions about one checkout
# --------------------------------------------------------------------------


def branch(checkout: str) -> str:
    """The checkout's current branch, or `detached@<short sha>`. `?` when git
    cannot say — the Watch prints this, so it always has to be a string."""
    out = _git(checkout, "symbolic-ref", "--short", "-q", "HEAD")
    if out and out.strip():
        return out.strip()
    sha = _git(checkout, "rev-parse", "--short", "HEAD")
    return f"detached@{sha.strip()}" if sha else "?"


def head_sha(checkout: str) -> str:
    """The full sha at HEAD, `""` when git cannot say."""
    return (_git(checkout, "rev-parse", "HEAD") or "").strip()


def status(checkout: str, *, untracked_all: bool = False) -> dict[str, str]:
    """Pending paths -> their two-letter porcelain code, in git's own order.

    One entry per path, which is what porcelain prints: a rename is a single
    line keyed on its *new* path (git writes `old -> new`), and the quoting git
    applies to unusual names is undone. `untracked_all` asks for `-uall`, which
    lists the files inside an untracked directory individually instead of
    collapsing them to one `dir/` entry.
    """
    args = ["status", "--porcelain"] + (["-uall"] if untracked_all else [])
    out = _git(checkout, *args) or ""
    st: dict[str, str] = {}
    for line in out.splitlines():
        if len(line) < 4:
            continue
        code, p = line[:2], line[3:]
        if " -> " in p:      # rename: keep the new path
            p = p.split(" -> ", 1)[1]
        st[p.strip('"')] = code
    return st


def is_untracked(checkout: str, rel: str) -> bool:
    """Whether git has never seen this path — create vs modify for a `Write`,
    which the file itself can no longer answer by the time a log line is read."""
    out = _git(checkout, "status", "--porcelain", "--", rel)
    return (out or "").startswith("??")


def file_at_head(checkout: str, rel: str) -> str | None:
    """The path's content as HEAD has it; None when there is no such blob (a
    brand-new file, or git could not read it)."""
    return _git(checkout, "show", f"HEAD:{rel}")


def path_diff(checkout: str, rel: str, *, context: int) -> str | None:
    """One path's uncommitted diff, as unified text.

    Against `HEAD`, not the index: the inbox counts staged change as Active
    Work, so a view that showed only unstaged change would go blank the moment
    you `git add`.
    """
    return _git(checkout, "diff", f"-U{context}", *DIFF_FLAGS, "HEAD", "--", rel)


def commit_diff(checkout: str, sha: str, *, context: int) -> str | None:
    """One commit's diff, as unified text with no header lines of its own
    (`--format=`). Empty for a merge commit, which git shows no combined diff
    for by default."""
    return _git(checkout, "show", f"-U{context}", *DIFF_FLAGS, "--format=", sha)


def commit_meta(checkout: str, sha: str) -> Commit | None:
    """One commit's sha, subject, time and author. None when this checkout has
    no such commit."""
    commits = _parse_commits(_git(checkout, "show", "-s",
                                  f"--format={LOG_FORMAT}", sha))
    return commits[0] if commits else None


def commits_between(checkout: str, old_sha: str, new_sha: str) -> list[Commit]:
    """The commits `old_sha..new_sha` adds, newest first. Empty when the range
    is empty or git could not walk it — a rebase, an amend or a reset makes the
    old sha unreachable, and the caller decides what to say about that."""
    return _parse_commits(_git(checkout, "log", f"--format={LOG_FORMAT}",
                               f"{old_sha}..{new_sha}"))


def commit_files(checkout: str, sha: str) -> list[str]:
    """The repo-relative paths one commit touched; `[]` when git declined or
    the commit touched nothing (a merge, an empty commit) — the two are not
    worth telling apart to a caller that lists filenames."""
    out = _git(checkout, "show", "--name-only", "--format=", sha)
    return [l for l in (out or "").splitlines() if l]


def resolve_commit_sha(checkout: str, prefix: str) -> str | None:
    """A hash prefix -> the full sha of the commit it names in this checkout,
    or None. Commits only: a branch name resolves to nothing here."""
    out = _git(checkout, "rev-parse", "--verify", "--quiet",
               f"{prefix}^{{commit}}")
    return out.strip() if out and out.strip() else None


def unpushed_count(checkout: str) -> int:
    """How many commits are not reachable from any remote ref; zero when git
    cannot say.

    A raw count, not the Unpushed tier: with no remotes `--not --remotes`
    excludes nothing, so a Remoteless Repo answers with its *whole* history.
    Only the Watch asks, and only for the *fall* in the number that means a
    push happened — which is why `standup watch` needed no change under
    ADR 0006 § Consequences. The tier itself is `_unpushed`, which is empty
    there by decision.
    """
    out = _git(checkout, "rev-list", "--count", "HEAD", "--not", "--remotes")
    try:
        return int((out or "").strip())
    except ValueError:
        return 0


def worktrees(toplevel: str) -> list[str] | None:
    """Every checkout of the repo containing `toplevel`, main first — or None
    when git could not answer, which callers must not read as "no worktrees".

    Only a caller that *watches* the list for changes needs that distinction;
    everyone else wants `checkout_paths`.
    """
    out = _git(toplevel, "worktree", "list", "--porcelain")
    if out is None:
        return None
    return [line[len("worktree "):] for line in out.splitlines()
            if line.startswith("worktree ")]


def checkout_paths(toplevel: str) -> list[str]:
    """The repo's checkouts that exist on disk, main first — the list to walk.

    Never empty: when git declines, or when every path it named has since been
    removed, the answer is `toplevel` itself. A caller about to read one repo is
    better served by the path it was given than by an empty list it has to
    guard, and every question below already answers safely for a directory that
    is not there.
    """
    listed = [w for w in (worktrees(toplevel) or []) if os.path.isdir(w)]
    return listed or [toplevel]


def has_remote(path: str) -> bool:
    """Whether the repo has any remote configured. Repo-level, never
    branch-level: a branch with no upstream in a repo that *does* have a remote
    is genuinely pending a push, and stays in the Unpushed tier (ADR 0006
    § Decision). Worktrees share `git-common-dir`, so this cannot split across
    a Repo Entry."""
    out = _git(path, "remote")
    return bool(out and out.strip())


# --------------------------------------------------------------------------
# the Repo Entry
# --------------------------------------------------------------------------


def _unpushed(path: str, remote: bool) -> list[Commit]:
    """Committed-but-not-pushed work. Empty for a Remoteless Repo: with nowhere
    to push, committed is already terminal, so those commits are Done, not
    Needs-Decision (ADR 0006 § Decision)."""
    if not remote:
        return []
    out = _git(path, "log", f"--format={LOG_FORMAT}", "@{upstream}..HEAD")
    if out is None:
        # no upstream: anything not reachable from any remote ref
        out = _git(path, "log", f"--format={LOG_FORMAT}", f"-n{UNPUSHED_CAP}",
                   "HEAD", "--not", "--remotes")
    return _parse_commits(out)[:UNPUSHED_CAP]


def _done(path: str, since: datetime, user_email: str | None,
          remote: bool) -> list[Commit]:
    """My commits that reached their terminal state within the Recent Window.

    Terminal is repo-relative (ADR 0006 § Decision): pushed (reachable from a
    remote ref) for a normal repo, merely committed for a Remoteless Repo —
    `--branches` is the local mirror of `--remotes`, "everywhere this repo's
    work has landed". Do not "fix" this back to an early return: a Remoteless
    Repo has no Unpushed tier, so this is the only place its commits are ever
    reported."""
    scope = "--remotes" if remote else "--branches"
    out = _git(path, "log", f"--format={LOG_FORMAT}",
               f"--since={since.isoformat()}", scope)
    commits = _parse_commits(out)
    if user_email:
        commits = [c for c in commits if c.author_email == user_email]
    return commits[:UNPUSHED_CAP]


def resolve_checkout(cwd: str) -> tuple[str, str] | None:
    """Map a cwd to (its checkout's toplevel, realpath of git-common-dir).

    The raw git question. The *domain* question — which Repo Entry owns this
    directory — is `universe.owner_of`, which is what callers outside this
    module want: it promotes a worktree to its main checkout and answers for a
    directory that is not in a repo at all.
    """
    if not os.path.isdir(cwd):
        return None
    # One spawn for both answers. `rev-parse` with two arguments succeeds
    # exactly when each would alone (it stops at the first it cannot answer),
    # so a failure here is the same None the two-spawn form returned. A success
    # with anything but the plain shape — two non-empty lines — is asked the old
    # way, one question per spawn, so odd cases (a path with a newline in it)
    # cannot read differently.
    out = _git(cwd, "rev-parse", "--show-toplevel", "--git-common-dir")
    if out is None:
        return None
    lines = out[:-1].split("\n") if out.endswith("\n") else None
    if lines is not None and len(lines) == 2 and lines[0].strip() and lines[1].strip():
        toplevel, common = lines[0] + "\n", lines[1] + "\n"
    else:
        toplevel = _git(cwd, "rev-parse", "--show-toplevel")
        common = _git(cwd, "rev-parse", "--git-common-dir")
    if not toplevel or not common:
        return None
    toplevel = toplevel.strip()
    common = common.strip()
    if not os.path.isabs(common):
        common = os.path.join(toplevel, common)
    return toplevel, os.path.realpath(common)


@dataclass
class Located:
    """Where one repo's checkouts are: the cheap half of what an entry needs
    (one `git worktree list`), enough to name the repo — its Target is
    `(basename(main), main)` — without asking it anything else."""

    main: str
    # the checkouts to walk, one per distinct realpath, in listing order
    checkouts: list[str]

    @property
    def main_path(self) -> str:
        """The main checkout's path, which is the Repo Entry's `main_path`."""
        return self.main

    @property
    def name(self) -> str:
        """The Repo Entry's name."""
        return os.path.basename(self.main)


def _locate(toplevel: str) -> Located:
    listed = checkout_paths(toplevel)
    seen: set[str] = set()
    checkouts = []
    for wt in listed:
        real = os.path.realpath(wt)
        if real in seen:
            continue
        seen.add(real)
        checkouts.append(wt)
    return Located(main=listed[0], checkouts=checkouts)


@dataclass
class _RepoHead:
    """A `Located` plus the two repo-level facts every per-checkout question
    depends on."""

    at: Located
    user_email: str | None
    remote: bool


def _repo_head(at: Located) -> _RepoHead:
    user_email = (_git(at.main, "config", "user.email") or "").strip() or None
    # asked once at the repo, not once per worktree: remote config is common
    remote = has_remote(at.main)
    return _RepoHead(at=at, user_email=user_email, remote=remote)


def _build_entries(heads: list[_RepoHead], since: datetime) -> list[RepoEntry]:
    """Every Repo Entry for `heads`, in order.

    The per-checkout questions (branch, status, unpushed) and the per-repo
    `done` question are all independent of each other, so they go to the pool as
    one flat list rather than one repo at a time: a repo with thirty worktrees no
    longer serialises its ninety calls behind one worker while the other fifteen
    sit idle. Each answer is filed back by the index its question carried, so the
    entries are exactly what asking them one after another would have produced.
    """
    # (kind, repo index, checkout index)
    asks: list[tuple[str, int, int]] = []
    for repo, head in enumerate(heads):
        asks.append(("done", repo, 0))
        for checkout in range(len(head.at.checkouts)):
            asks.append(("status", repo, checkout))
            asks.append(("unpushed", repo, checkout))
            asks.append(("branch", repo, checkout))

    def ask(a: tuple[str, int, int]):
        kind, repo, checkout = a
        h = heads[repo]
        if kind == "branch":
            return branch(h.at.checkouts[checkout])
        if kind == "status":
            return [PendingFile(code=code, path=p)
                    for p, code in status(h.at.checkouts[checkout]).items()]
        if kind == "unpushed":
            return _unpushed(h.at.checkouts[checkout], h.remote)
        return _done(h.at.main, since, h.user_email, h.remote)

    answers = prof.span("discover.phase2b", lambda: pool(asks, ask))

    entries = []
    for h in heads:
        entry = RepoEntry(name=os.path.basename(h.at.main), main_path=h.at.main,
                          has_remote=h.remote)
        entry.checkouts = [Checkout(path=wt, branch="", is_main=(wt == h.at.main))
                           for wt in h.at.checkouts]
        entries.append(entry)
    for (kind, repo, checkout), answer in zip(asks, answers):
        if kind == "branch":
            entries[repo].checkouts[checkout].branch = answer
        elif kind == "status":
            entries[repo].checkouts[checkout].pending = answer
        elif kind == "unpushed":
            entries[repo].checkouts[checkout].unpushed = answer
        else:
            entries[repo].done = answer

    for entry in entries:
        # drop done commits that are still sitting in an unpushed list (belt & braces)
        unpushed_shas = {c.sha for co in entry.checkouts for c in co.unpushed}
        entry.done = [c for c in entry.done if c.sha not in unpushed_shas]
    return entries


def pool(items, fn):
    """`ThreadPoolExecutor(max_workers=min(MAX_GIT_WORKERS, len(items))).map(fn,
    items)`: run `fn` over `items` on up to 16 threads, results in input order."""
    if not items:
        return []
    with ThreadPoolExecutor(max_workers=min(MAX_GIT_WORKERS, len(items))) as ex:
        return list(ex.map(fn, items))


def locate_repos(cwds: list[str]) -> list[Located]:
    """Where every repo the given cwds fall in keeps its checkouts, one per repo
    (keyed on the realpath of `git-common-dir`), in the order each repo was first
    seen. The cheap half of `discover_repos`: enough to name each repo, and to
    pick the one a view is about before asking it anything more."""
    unique_cwds = list(dict.fromkeys(cwds))  # order-preserving

    # Phase 1: resolve cwds -> repo keys in parallel, then dedup keeping first-seen order.
    resolved = prof.span("discover.phase1", lambda: pool(unique_cwds, resolve_checkout))
    top_of_key: dict[str, str] = {}
    for res in resolved:
        if not res:
            continue
        toplevel, key = res
        top_of_key.setdefault(key, toplevel)

    # Phase 2a: where each repo's checkouts are.
    return prof.span("discover.phase2a", lambda: pool(list(top_of_key.values()), _locate))


def entries_of(located: list[Located], since: datetime) -> list[RepoEntry]:
    """The Repo Entries of the given repos, in order: every question git is
    asked about them, on the worker pool."""
    heads = prof.span("discover.phase2a-facts", lambda: pool(located, _repo_head))
    return _build_entries(heads, since)


def discover_repos(cwds: list[str], since: datetime) -> list[RepoEntry]:
    """Every Repo Entry the given cwds fall in, one per repo (keyed on the
    realpath of `git-common-dir`), in the order each repo was first seen."""
    return entries_of(locate_repos(cwds), since)
