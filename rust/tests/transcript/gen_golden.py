"""Generate rust/tests/transcript/*.txt — Python's own Transcript and digest
output, the expected values of `rust/tests/transcript.rs`'s golden cases.

    uv run python rust/tests/transcript/gen_golden.py . rust/tests/transcript

Each case builds its log with the Python `tests/support` builders (whose Rust
twins are byte-identical), renders it through `standup.transcript` with the
style, width and Brief store pinned, and writes the result byte for byte to
`<case>.txt`. `datetime.now()` inside both builders is frozen at
2026-03-04T12:00:00Z, the Rust builders' fixed default. Every case here has a
twin of the same name in `transcript.rs` that must make the same builder calls.
"""
import os
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

ROOT = Path(sys.argv[1]).resolve()
OUT = Path(sys.argv[2])
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "src"))

from standup import artifacts, loops, termout, transcript  # noqa: E402
from standup import brief as brief_mod  # noqa: E402
from standup.models import Brief  # noqa: E402
from tests.support import codex_sessions as cx  # noqa: E402
from tests.support import sessions as cl  # noqa: E402

FIXED_NOW = datetime(2026, 3, 4, 12, 0, 0, tzinfo=timezone.utc)


class FixedDT(datetime):
    @classmethod
    def now(cls, tz=None):
        return FIXED_NOW


cl.datetime = FixedDT
cx.datetime = FixedDT

PROSE = ("Here is the plan — first we read the parser, then we fix the "
         "off-by-one in tokenise(); a well-known, long-standing bug.\n"
         "\n"
         "- step one:\tread `src/standup/claude_logs.py` carefully\n"
         "- step two: https://example.com/a/very/long/url/that/cannot/break/anywhere/at/all\n"
         "   indented   line   with   runs   of   spaces   \n"
         "Café naïve — ünïcode words wrap by code point, not by byte -- see?")


def render(log, *, color, width, thinking=False, tools=False, raw=False):
    transcript.style = lambda: termout.Style(color)
    transcript.term_width = lambda: width
    return transcript.render_transcript(log, show_thinking=thinking, raw=raw,
                                        show_tools=tools)


def grinding(cwd="/tmp/tt", iterations=5):
    log = cl.SessionLog(cwd=cwd).prompt("make the tests pass")
    for i in range(iterations):
        log.call("Read", file_path=f"{cwd}/alpha.py")
        log.edit(f"{cwd}/alpha.py", old_string=f"x = {i}", new_string=f"x = {i + 1}")
    return log


def prose_log():
    return (cl.SessionLog(cwd="/Users/arjun/Café x/repo",
                          session_id="5e55a0b1-0000-4000-8000-000000000002")
            .prompt(PROSE)
            .meta("skill body, never shown")
            .thinking("weighing the tokeniser against the reader", PROSE)
            .call("Bash", command="uv run pytest -q tests/test_transcript.py",
                  description="run the suite")
            .tool_result("2 passed")
            .call("Edit", file_path="/Users/arjun/Café x/repo/a.py",
                  old_string="x = 1\ny = 2", new_string="x = 2\ny = 3",
                  replace_all=False, edits=[{"a": 1}, {}], meta={})
            .call("TodoWrite")
            .turn("Done — both fixed.", mid_turn=True)
            .prompt("thanks\n\n\tand one more thing")
            .turn("Sure."))


def interrupt_log():
    return (cl.SessionLog(cwd="/tmp/tt")
            .prompt("fix the parser")
            .turn("starting on it")
            .call("Bash", command="sleep 600")
            .interrupt()
            .prompt("never mind, run the suite"))


def codex_log():
    return (cx.CodexLog(cwd="/tmp/tt")
            .prompt("say hi then run ls")
            .reasoning()
            .turn("Hi.")
            .shell("ls -la").result("total 0")
            .call("search", namespace="mcp__notion", query="standup docs").result("hit")
            .usage()
            .complete()
            .prompt("now explain it in a long paragraph please")
            .turn(PROSE))


def with_brief(home, log, *, stale, **fields):
    generated = datetime(2026, 3, 4, 12, 0, 0, tzinfo=timezone.utc)
    brief_mod.save(Brief(session_id=log.stem, generated=generated, **fields))
    when = generated + (timedelta(minutes=30) if stale else timedelta(0))
    os.utime(log, (when.timestamp(), when.timestamp()))


def case(name, fn):
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        projects = home / ".claude" / "projects"
        codex = home / ".codex"
        projects.mkdir(parents=True)
        codex.mkdir()
        artifacts.ROOT = home / ".standup"
        text = fn(home, projects, codex)
    (OUT / f"{name}.txt").write_text(text, encoding="utf-8", newline="")


CASES = {
    "fixture_plain_80": lambda h, p, c: render(
        cl.fixture_session().save(p), color=False, width=80),
    "fixture_color_120_tools": lambda h, p, c: render(
        cl.fixture_session().save(p), color=True, width=120, tools=True),
    "prose_plain_40_thinking_tools": lambda h, p, c: render(
        prose_log().save(p), color=False, width=40, thinking=True, tools=True),
    "prose_color_80": lambda h, p, c: render(
        prose_log().save(p), color=True, width=80),
    "prose_plain_7": lambda h, p, c: render(
        prose_log().save(p), color=False, width=7, thinking=True),
    "prose_raw": lambda h, p, c: render(
        prose_log().save(p), color=True, width=80, raw=True),
    "loops_color_80_tools": lambda h, p, c: render(
        grinding().save(p), color=True, width=80, tools=True),
    "interrupt_plain_80": lambda h, p, c: render(
        interrupt_log().save(p), color=False, width=80),
    "codex_color_80_thinking_tools": lambda h, p, c: render(
        codex_log().save(c), color=True, width=80, thinking=True, tools=True),
    "codex_plain_40": lambda h, p, c: render(
        codex_log().save(c), color=False, width=40),
    "empty_color": lambda h, p, c: render(
        cl.SessionLog(cwd="/tmp/tt").save(p), color=True, width=80),
    "empty_plain": lambda h, p, c: render(
        cl.SessionLog(cwd="/tmp/tt").save(p), color=False, width=80),
}


def subagent(h, p, c):
    parent = cl.fixture_session()
    agent = (cl.SessionLog(session_id="abc123", cwd="/tmp/tt-wt", sidechain=True)
             .turn("delegated work").edit("/tmp/tt-wt/a.py"))
    parent.save(p)
    log = agent.save_subagent(p, parent, description="Fix the fixture",
                              agent_type="Explore")
    return render(log, color=False, width=80, tools=True)


def brief_fresh(h, p, c):
    log = cl.fixture_session().save(p)
    with_brief(h, log, stale=False, objective="Teach the inbox to read a fixture "
               "end to end, without wrapping the objective into a wall",
               status="in-progress", model="claude-haiku-4-5",
               body="- read a fixture\n- then the second one\n\n" + PROSE)
    return render(log, color=False, width=80)


def brief_stale(h, p, c):
    log = cl.fixture_session().save(p)
    with_brief(h, log, stale=True, objective="Teach the inbox to read",
               status=None, model=None, body="")
    return render(log, color=True, width=100)


def brief_stale_blocked_40(h, p, c):
    log = codex_log().save(c)
    with_brief(h, log, stale=True, objective="Say hi", status="blocked",
               model="claude-haiku-4-5", body="short")
    return render(log, color=False, width=40)


def looped(log):
    return {tid for l in loops.significant(loops.detect(log)) for tid in l.tool_ids}


def digest_loops_numbered(h, p, c):
    log = grinding().save(p)
    return transcript.digest(log, max_chars=10_000, head_chars=5_000,
                             looped_ids=looped(log), numbered=True)


def digest_prose(h, p, c):
    return transcript.digest(prose_log().save(p), max_chars=10_000, head_chars=5_000)


def digest_codex_numbered(h, p, c):
    return transcript.digest(codex_log().save(c), max_chars=10_000,
                             head_chars=5_000, numbered=True)


def digest_elided(h, p, c):
    return transcript.digest(prose_log().save(p), max_chars=300, head_chars=120,
                             numbered=True)


def digest_interrupt(h, p, c):
    return transcript.digest(interrupt_log().save(p), max_chars=10_000,
                             head_chars=5_000, numbered=True)


CASES.update({
    "subagent_plain_80_tools": subagent,
    "brief_fresh_plain_80": brief_fresh,
    "brief_stale_color_100": brief_stale,
    "brief_stale_blocked_plain_40": brief_stale_blocked_40,
    "digest_loops_numbered": digest_loops_numbered,
    "digest_prose": digest_prose,
    "digest_codex_numbered": digest_codex_numbered,
    "digest_elided": digest_elided,
    "digest_interrupt": digest_interrupt,
})

for name, fn in CASES.items():
    case(name, fn)
