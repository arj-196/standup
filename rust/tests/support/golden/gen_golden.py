"""Generate rust/tests/support/golden/*.txt from the Python builders.

Format per case file: repeated `@@@ <relpath> <nbytes>\n<content>\n`, files sorted
by relpath. `datetime.now()` inside both builders is frozen at 2026-03-04T12:00:00Z.
"""
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

ROOT = Path(sys.argv[1])
OUT = Path(sys.argv[2])
sys.path.insert(0, str(ROOT))

from tests.support import codex_sessions as cx  # noqa: E402
from tests.support import sessions as cl  # noqa: E402

FIXED_NOW = datetime(2026, 3, 4, 12, 0, 0, tzinfo=timezone.utc)


class FixedDT(datetime):
    @classmethod
    def now(cls, tz=None):
        return FIXED_NOW


cl.datetime = FixedDT
cx.datetime = FixedDT

UTC = timezone.utc
CUSTOM = {"input_tokens": 7, "output_tokens": 9, "cache_read_input_tokens": 0,
          "cache_creation_input_tokens": 100,
          "cache_creation": {"ephemeral_5m_input_tokens": 40,
                             "ephemeral_1h_input_tokens": 60},
          "service_tier": "standard", "speed": "fast", "hint": 0.1, "tiny": 1e-7,
          "big": 2.5e16, "whole": 3.0, "neg": -0.25, "note": "café"}


def c_fixture(d):
    cl.fixture_session().save(d)


def c_fixture_unicode(d):
    cl.fixture_session(cwd="/Users/arjun/Café x/repo",
                       session_id="ffff0000-1111-4222-8333-444455556666",
                       sha="deadbee", branch="feat/ü-x").save(d)


def c_thinking_meta(d):
    (cl.SessionLog(cwd="/tmp/tt").prompt('héllo "world"\n\ttab \\ back')
     .meta("skill body\r\nline2").thinking("let me think \U0001f914")
     .thinking("t2", "answer", model="claude-opus-4-1", usage=CUSTOM)
     .turn("plain", model="some-unpriced-model")
     .custom_title("Named").ai_title("AI").save(d))


def c_interrupts(d):
    (cl.SessionLog(cwd="/tmp/tt").prompt("go").turn("working", mid_turn=True)
     .interrupt().interrupt(tagged=True).interrupt(tagged=True, shutdown=True)
     .interrupt(text="[Request interrupted by user for tool use]").save(d))


def c_edits_notebook(d):
    (cl.SessionLog(cwd="/tmp/tt").prompt("edit things")
     .edit("/tmp/tt/nb.ipynb", tool="NotebookEdit", new_source="x=1", cell_id="c1")
     .edit("/tmp/tt/a.py", old_string="a", new_string="b")
     .call("Bash", command="ls -la", description="list")
     .tool_result("total 0")
     .call("Read", file_path="/tmp/tt/a.py", mid_turn=True)
     .tool_result("x", prose="and then")
     .call("Glob")
     .edit("/tmp/tt/z.py", tool="Write", mid_turn=True, content="z")
     .tool_result()
     .save(d))


def c_usage_multi(d):
    (cl.SessionLog(cwd="/tmp/tt", session_id="9" * 36, branch="topic")
     .prompt("many turns").turn("one").turn("two", usage=CUSTOM)
     .turn("three", model="claude-opus-4-1", usage={"input_tokens": 1, "output_tokens": 2})
     .edit("/tmp/tt/a.py", usage=CUSTOM, model="m2")
     .commit("1111111", "One file")
     .commit("2222222", "Many files", branch="other", files=5)
     .commit("3333333", "Zero files", files=0)
     .save(d))


def c_step_ms(d):
    (cl.SessionLog(cwd="/tmp/tt", step=timedelta(milliseconds=1500),
                   start=datetime(2026, 1, 2, 3, 4, 5, 250000, tzinfo=UTC))
     .prompt("fast").call("Bash", command="true").tool_result("")
     .turn("done").save(d))


def c_subagent(d):
    parent = cl.fixture_session()
    agent = (cl.SessionLog(session_id="abc123", cwd="/tmp/tt-wt", sidechain=True)
             .turn("delegated work").edit("/tmp/tt-wt/a.py"))
    plain = cl.SessionLog(session_id="def456", cwd="/tmp/tt", sidechain=True).turn("x")
    parent.save(d)
    agent.save_subagent(d, parent, description="Fix the fixture \U0001f680 — ü",
                        agent_type="Explore")
    plain.save_subagent(d, parent)


def c_short_id(d):
    (cl.SessionLog(session_id="short", cwd="/a b/c.d", version="9.9.9", branch="dev",
                   sidechain=True).turn("x").save(d))


def x_fixture(d):
    cx.fixture_codex_session().save(d)


def x_fixture_args(d):
    cx.fixture_codex_session(cwd="/Users/arjun/Café",
                             session_id="02b00000-0000-7000-8000-000000000002",
                             sha="1234567", branch="topic/ü").save(d)


def x_fork_archived(d):
    mk = lambda: (cx.CodexLog(session_id="01a00000-0000-7000-8000-000000000002",
                              forked_from="01a00000-0000-7000-8000-0000000000aa",
                              thread_source="subagent", branch=None)
                  .environment().prompt("p").turn("t").complete())
    mk().save(d)
    mk().save(d, archived=True)


def x_shell_calls(d):
    (cx.CodexLog().prompt("run stuff")
     .shell("ls -la").result("a\nb")
     .shell("false", workdir="/x").result("boom", exit_code=1)
     .call("read_thing", path="/a/ü", n=3, flag=True, none=None).result("x", exit_code=None)
     .call("search", namespace="mcp__notion", query="q").result("hit")
     .aborted().save(d))


def x_patch_hunks(d):
    (cx.CodexLog().prompt("patch")
     .patch("src/a.py", hunks=[("a\nb", "c\nd\ne"), ("", "new only")]).result("ok", exit_code=None)
     .patch("/abs/b.py", old="1\r\n2", new="").result("ok", exit_code=None)
     .patch("c.py", old="same", new="same2")
     .add_file("c.txt", "").result("ok", exit_code=None)
     .add_file("d.txt", "l1\nl2\n\nl4").result("ok", exit_code=None)
     .patch("e.py", hunks=[]).save(d))


def x_model_switch(d):
    (cx.CodexLog().prompt("models").turn("a", model="gpt-5.5")
     .turn("b", usage={"input_tokens": 100, "cached_input_tokens": 10,
                       "cache_write_input_tokens": 5, "output_tokens": 7,
                       "reasoning_output_tokens": 1, "total_tokens": 107})
     .new_turn(model="gpt-5.4-mini").usage(model="gpt-5.4-mini")
     .usage(model="gpt-5.4-mini").turn("c").save(d))


def x_misc(d):
    (cx.CodexLog(step=timedelta(milliseconds=250),
                 start=datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=UTC), model="gpt-5.5")
     .environment().prompt("injected", injected=("<a>", "<b>"))
     .reasoning("**Hmm** ü \U0001f914")
     .usage(input_tokens=5, cached=1, output_tokens=2, reasoning_tokens=0)
     .commit("aaa", 'subj "q"').commit("bbb", "s", files=3)
     .complete("All ✓").save(d))


CASES = [c_fixture, c_fixture_unicode, c_thinking_meta, c_interrupts, c_edits_notebook,
         c_usage_multi, c_step_ms, c_subagent, c_short_id, x_fixture, x_fixture_args,
         x_fork_archived, x_shell_calls, x_patch_hunks, x_model_switch, x_misc]

OUT.mkdir(parents=True, exist_ok=True)
for fn in CASES:
    with tempfile.TemporaryDirectory() as t:
        d = Path(t)
        fn(d)
        parts = []
        for p in sorted(x for x in d.rglob("*") if x.is_file()):
            data = p.read_bytes()
            parts.append(f"@@@ {p.relative_to(d).as_posix()} {len(data)}\n".encode()
                         + data + b"\n")
        (OUT / f"{fn.__name__}.txt").write_bytes(b"".join(parts))
        print(fn.__name__, len(parts), "files")
