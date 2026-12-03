"""Generate rust/tests/render/*.txt — Python's own Triage Inbox, drill-down and
cost-view text, the expected values of `rust/tests/render.rs`'s golden cases.

    uv run python rust/tests/render/gen_golden.py . rust/tests/render

The fixture is built from the model types directly (`RepoEntry`, `Checkout`,
`PendingFile`, `Commit`, `Attribution`, `Brief`; `ProjectCost`, `SessionCost`,
`UsageTotals`, `Loop`), so a golden pins `render` alone — the scan pipeline
that produces these objects has its own parity cases. `rust/tests/render.rs`
builds the same objects field for field; keep the two in step.

Every render pins its process reads: the style and the width are patched
into `render`, `now` is NOW, and the local timezone is UTC (`humanize`
prints local time).
"""
import os
import sys
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path

os.environ["TZ"] = "UTC"
time.tzset()

ROOT = Path(sys.argv[1]).resolve()
OUT = Path(sys.argv[2])
sys.path.insert(0, str(ROOT / "src"))

from standup import render, termout  # noqa: E402
from standup.cost import ProjectCost, SessionCost  # noqa: E402
from standup.logs import UsageTotals  # noqa: E402
from standup.loops import Loop  # noqa: E402
from standup.models import (Attribution, Brief, Checkout, Commit,  # noqa: E402
                            PendingFile, RepoEntry, Session)

NOW = datetime(2026, 6, 15, 12, 0, 0, tzinfo=timezone.utc)
SINCE = NOW - timedelta(days=7)

LONG = "Réécrire le moteur de rendu — un titre ünïcode bien trop long pour 40 colonnes"


def ago(**kw):
    return NOW - timedelta(**kw)


def att(tier, sid, title, when, agent="claude"):
    return Attribution(tier=tier, session_id=sid, title=title, when=when, agent=agent)


def commit(short, subject, when, attrs=()):
    return Commit(sha=short + "0" * 33, short=short, subject=subject, when=when,
                  attributions=list(attrs))


S1 = "5e55a001-0000-4000-8000-000000000001"
S2 = "c0de0002-0000-4000-8000-000000000002"
S3 = "fade0003-0000-4000-8000-000000000003"
S4 = "b1ef0004-0000-4000-8000-000000000004"


def a1():
    return att("likely", S1, "Gamma module", ago(hours=2))


def a2():
    return att("exact", S2, "Port the rollout reader", ago(days=1, hours=3), "codex")


def a3():
    return att("likely", S3, LONG, ago(days=3))


def a4():
    return att("likely", S4, "Ship the release", ago(days=9))


def entries():
    tt = RepoEntry(
        name="tt", main_path="/srv/code/tt",
        checkouts=[Checkout(path="/srv/code/tt", branch="main", is_main=True,
                            pending=[
                                PendingFile(" M", "alpha.py", [a1()]),
                                PendingFile(" M", "src/beta/gamma.py", [a1(), a2()]),
                                PendingFile("A ", "src/beta/delta.py", [a1(), a2(), a3()]),
                                PendingFile("??", "docs/a/b/c.md", [a1()]),
                                PendingFile(" D", "tests/t.py", [a1()]),
                                PendingFile("M ", "lib/x.rs", [a2()]),
                                PendingFile("", "notes.txt", []),
                            ],
                            unpushed=[commit("854ccbc", "Teach gamma to count", ago(hours=1), [a1()])])],
        done=[commit("1394930", "Health route", ago(days=2), [a1()])],
    )
    app = RepoEntry(
        name="app", main_path="/srv/code/app",
        checkouts=[
            Checkout(path="/srv/code/app", branch="main", is_main=True,
                     pending=[PendingFile(" M", "app.py", [a3()])]),
            Checkout(path="/srv/code/app-wt", branch="feature/long-branch-name", is_main=False,
                     pending=[PendingFile("??", "feature.py", []),
                              PendingFile(" M", "core/engine/run.py", [a3(), a1()])],
                     unpushed=[commit("c7da495", "Scaffold the feature", ago(days=3)),
                               commit("ecdd918", "Bump version", ago(days=3, hours=1),
                                      [a3(), a1(), a2()])]),
        ],
    )
    ship = RepoEntry(
        name="ship", main_path="/srv/code/ship",
        checkouts=[Checkout(path="/srv/code/ship", branch="release", is_main=True,
                            unpushed=[commit("aaaa001", "Cut 1.0", ago(days=4), [a4()]),
                                      commit("aaaa002", "Changelog", ago(days=4, hours=1), [a4()]),
                                      commit("aaaa003", "By hand", ago(days=5)),
                                      commit("aaaa004", "Fix the build", ago(days=6), [a2()])])],
    )
    pm = RepoEntry(
        name="ProjectManagement", main_path="/srv/code/ProjectManagement",
        checkouts=[Checkout(path="/srv/code/ProjectManagement", branch="main", is_main=True,
                            unpushed=[commit("bbbb001", "Plan the quarter", ago(hours=5))])],
    )
    api = RepoEntry(
        name="api", main_path="/srv/code/api",
        checkouts=[Checkout(path="/srv/code/api", branch="main", is_main=True)],
        done=[commit("cccc001", "Add the health route", ago(days=1), [a1(), a2(), a3()]),
              commit("cccc002", "Unattributed tidy", ago(days=2))],
    )
    local = RepoEntry(
        name="local", main_path="/srv/code/local", has_remote=False,
        checkouts=[Checkout(path="/srv/code/local", branch="main", is_main=True)],
        done=[commit("dddd001", "Local only", ago(days=1), [a4()])],
    )
    return [tt, app, ship, pm, api, local]


def briefs():
    return {
        S1: Brief(session_id=S1, objective="Teach gamma to count, then wire it into the inbox",
                  status="in-progress"),
        S2: Brief(session_id=S2, objective="Rollout reader", stale=True),
        S3: Brief(session_id=S3, objective="Rewrite the renderer", status="blocked", stale=True),
        S4: Brief(session_id=S4, objective="", status="done"),
    }


def usage(cost, by_model, tokens, turns=1, unpriced=0):
    return UsageTotals(turns=turns, unpriced_turns=unpriced, cost=cost, by_model=dict(by_model),
                       tokens=dict(zip(("input", "output", "cache_write", "cache_read"), tokens)))


def session(sid, title, agent="claude", brief=None):
    return Session(session_id=sid, log_path=f"/logs/{sid}.jsonl", cwd="/srv/code/tt",
                   agent=agent, custom_title=title, brief=brief)


def projects():
    tt = ProjectCost(key="/srv/code/tt", name="tt", path="/srv/code/tt", sessions=[
        SessionCost(session=session(S1, "Gamma module", brief=briefs()[S1]),
                    usage=usage(1234.5678, [("claude-opus-4-8", 1000.25), ("claude-opus-5", 200.0),
                                            ("claude-sonnet-5", 34.3178)],
                                (1_250_000, 999_500, 12_345, 987), turns=40, unpriced=2),
                    subagents=3, last_turn=ago(hours=2),
                    loops=[Loop(label="Bash pytest", ngram=["Bash pytest"], iterations=6, turns=6,
                                cost=12.5, unpriced_turns=0),
                           Loop(label="Read→Edit src/standup", ngram=["Read", "Edit"], iterations=4,
                                turns=8, cost=3.25, unpriced_turns=2)]),
        SessionCost(session=session(S2, "Port the rollout reader", agent="codex",
                                    brief=briefs()[S3]),
                    usage=usage(0.5, [("gpt-5-codex", 0.5)], (12, 340, 0, 28_000)),
                    subagents=1, last_turn=ago(days=1, hours=3),
                    loops=[Loop(label="Bash cargo test", ngram=["Bash cargo"], iterations=3, turns=3,
                                cost=0.25, unpriced_turns=1)]),
        SessionCost(session=session(S3, LONG),
                    usage=usage(0.0, [], (0, 0, 0, 0), turns=0, unpriced=3),
                    last_turn=None),
    ], brief_overhead=0.42, brief_count=2, audit_overhead=1.5, audit_count=1)
    other = ProjectCost(key="/srv/other", name="other", path="/srv/other", sessions=[
        SessionCost(session=session(S4, "Long output"),
                    usage=usage(3.0128, [("claude-fable-5", 3.0128)], (900, 120_000, 1_000, 4_000)),
                    last_turn=ago(days=9)),
    ])
    return [tt, other]


def write(name, text):
    (OUT / f"{name}.txt").write_text(text, encoding="utf-8")


def pin(color, width):
    st = termout.Style(color)
    render.style = lambda: st
    render.term_width = lambda: width


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    cases = [
        ("overview_plain_80", False, 80, lambda: render.render_overview(
            entries(), SINCE, NOW, briefs=briefs())),
        ("overview_plain_40", False, 40, lambda: render.render_overview(
            entries(), SINCE, NOW, briefs=briefs())),
        ("overview_color_120_all", True, 120, lambda: render.render_overview(
            entries(), SINCE, NOW, show_all=True, window="2w", briefs=briefs())),
        ("overview_plain_80_all_since", False, 80, lambda: render.render_overview(
            entries(), SINCE, NOW, show_all=True, window="yesterday", briefs=None)),
        ("overview_color_40_all", True, 40, lambda: render.render_overview(
            entries(), SINCE, NOW, show_all=True, briefs=briefs())),
        ("overview_empty_plain_80_all", False, 80, lambda: render.render_overview(
            [], SINCE, NOW, show_all=True)),
        ("detail_tt_plain_80", False, 80, lambda: render.render_detail(
            entries()[0], NOW, briefs=briefs(), handle="tt")),
        ("detail_tt_color_40_all", True, 40, lambda: render.render_detail(
            entries()[0], NOW, show_all=True, window="3d", briefs=briefs(), handle="t")),
        ("detail_app_plain_120", False, 120, lambda: render.render_detail(
            entries()[1], NOW, briefs=briefs())),
        ("detail_app_color_80_all", True, 80, lambda: render.render_detail(
            entries()[1], NOW, show_all=True, briefs=briefs(), handle="")),
        ("detail_ship_plain_40", False, 40, lambda: render.render_detail(
            entries()[2], NOW, show_all=True)),
        ("detail_api_plain_80_all", False, 80, lambda: render.render_detail(
            entries()[4], NOW, show_all=True, window="2026-06-01")),
        ("detail_local_plain_80", False, 80, lambda: render.render_detail(
            entries()[5], NOW)),
        ("detail_local_color_80_all", True, 80, lambda: render.render_detail(
            entries()[5], NOW, show_all=True)),
        ("cost_overview_plain_100", False, 100, lambda: render.render_cost_overview(
            projects(), "June 2026", NOW)),
        ("cost_overview_color_40_recent", True, 40, lambda: render.render_cost_overview(
            projects(), "last 30d", NOW, order="recent")),
        ("cost_overview_plain_120_recent", False, 120, lambda: render.render_cost_overview(
            projects(), "all time", NOW, order="recent")),
        ("cost_overview_empty_plain_20", False, 20, lambda: render.render_cost_overview(
            [], "June 2026", NOW)),
        ("cost_detail_plain_100", False, 100, lambda: render.render_cost_detail(
            projects()[0], "June 2026", NOW)),
        ("cost_detail_color_80_recent", True, 80, lambda: render.render_cost_detail(
            projects()[0], "since yesterday", NOW, order="recent")),
        ("cost_detail_plain_40", False, 40, lambda: render.render_cost_detail(
            projects()[0], "June 2026", NOW)),
        ("cost_detail_other_plain_80", False, 80, lambda: render.render_cost_detail(
            projects()[1], "June 2026", NOW)),
        ("cost_footer_plain_120", False, 120, lambda: render.render_cost_footer(
            [s for p in projects() for s in p.sessions], "7d")),
        ("cost_footer_color_60", True, 60, lambda: render.render_cost_footer(
            [s for p in projects() for s in p.sessions], "yesterday")),
        ("cost_footer_plain_30", False, 30, lambda: render.render_cost_footer(
            [s for p in projects() for s in p.sessions], "2w")),
        ("cost_footer_empty_plain_80", False, 80, lambda: render.render_cost_footer([], "7d")),
    ]
    for name, color, width, fn in cases:
        pin(color, width)
        write(name, fn())


main()
