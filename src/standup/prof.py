"""Opt-in phase timing (`STANDUP_PROFILE=1`): a per-phase breakdown on stderr.

A diagnostic, not a feature — it is deliberately absent from `-h`, and with
the variable unset every call is one cheap flag check. Output is never
touched: everything goes to stderr, and only when asked for.

The twin of `rust/src/prof.rs`: same phase names where a phase exists in both
builds, same report line.
"""

from __future__ import annotations

import os
import sys
import threading
from typing import Callable, TypeVar

R = TypeVar("R")

# None = not yet read, False = off, True = on
_state: bool | None = None

# label -> [calls, summed nanoseconds, summed count argument]
_totals: dict[str, list[int]] = {}
_lock = threading.Lock()


def enabled() -> bool:
    global _state
    if _state is None:
        _state = bool(os.environ.get("STANDUP_PROFILE"))
    return _state


def span(label: str, f: Callable[[], R]) -> R:
    """Time `f()` under `label`; the total is added to the end-of-run report."""
    if not enabled():
        return f()
    import time
    start = time.perf_counter_ns()
    r = f()
    add(label, time.perf_counter_ns() - start, 0)
    return r


def add(label: str, nanos: int, n: int = 0) -> None:
    """Add a pre-measured duration and a counter bump to `label`."""
    if not enabled():
        return
    with _lock:
        e = _totals.setdefault(label, [0, 0, 0])
        e[0] += 1
        e[1] += nanos
        e[2] += n


def add_lazy(label: Callable[[], str], nanos: int, n: int = 0) -> None:
    """`add` for a label that has to be built: the callable runs only when
    profiling is on, so the disabled path allocates nothing."""
    if enabled():
        add(label(), nanos, n)


def report() -> None:
    """Print the report (call once, at exit)."""
    if not enabled():
        return
    with _lock:
        rows = sorted(_totals.items())
    for label, (calls, nanos, n) in rows:
        print(f"[prof] {label:<28} calls={calls:<5} total_ms={nanos / 1e6:<9.1f} n={n}",
              file=sys.stderr)
