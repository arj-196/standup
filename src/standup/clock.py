"""The one wall-clock read in Standup: ``now()``.

Every "what time is it" question goes through here, so a frozen instant can be
injected from outside the process: set ``STANDUP_NOW`` to an ISO-8601 instant
(``2026-01-15T12:00:00Z``, an offset form, or a naive value taken as UTC) and
both the Python and the Rust implementation read the same "now"
(ADR 0008 § the parity bar). Unset or empty, it is the real UTC clock.

Not routed here, deliberately: monotonic timers (``time.monotonic``) measure
elapsed time, not the date, and file mtimes are facts about a file.
"""

from __future__ import annotations

import os
from datetime import datetime, timezone

ENV_VAR = "STANDUP_NOW"


def now() -> datetime:
    """The current instant as an aware UTC datetime (``STANDUP_NOW`` wins)."""
    raw = os.environ.get(ENV_VAR, "")
    if not raw.strip():
        return datetime.now(timezone.utc)
    text = raw.strip()
    if text[-1] in "Zz":
        text = text[:-1] + "+00:00"
    try:
        parsed = datetime.fromisoformat(text)
    except ValueError:
        raise ValueError(
            f"{ENV_VAR}={raw!r} is not an ISO-8601 instant "
            f"(try 2026-01-15T12:00:00Z)") from None
    if parsed.tzinfo is None:
        return parsed.replace(tzinfo=timezone.utc)
    return parsed.astimezone(timezone.utc)
