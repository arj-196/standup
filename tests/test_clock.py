"""The clock seam: one wall-clock read, freezable with STANDUP_NOW
(ADR 0008 § the parity bar)."""

from __future__ import annotations

from datetime import datetime, timedelta, timezone

import pytest

from standup import clock


def test_unset_is_real_utc_now(monkeypatch):
    monkeypatch.delenv("STANDUP_NOW", raising=False)
    got = clock.now()
    assert got.utcoffset() == timedelta(0)
    assert abs(datetime.now(timezone.utc) - got) < timedelta(seconds=5)


def test_empty_is_treated_as_unset(monkeypatch):
    monkeypatch.setenv("STANDUP_NOW", "")
    assert abs(datetime.now(timezone.utc) - clock.now()) < timedelta(seconds=5)


def test_z_suffix(monkeypatch):
    monkeypatch.setenv("STANDUP_NOW", "2026-01-15T12:00:00Z")
    assert clock.now() == datetime(2026, 1, 15, 12, 0, tzinfo=timezone.utc)


def test_offset_is_converted_to_utc(monkeypatch):
    monkeypatch.setenv("STANDUP_NOW", "2026-01-15T14:30:00+02:00")
    got = clock.now()
    assert got == datetime(2026, 1, 15, 12, 30, tzinfo=timezone.utc)
    assert got.utcoffset() == timedelta(0)


def test_naive_is_taken_as_utc(monkeypatch):
    monkeypatch.setenv("STANDUP_NOW", "2026-01-15T12:00:00")
    got = clock.now()
    assert got == datetime(2026, 1, 15, 12, 0, tzinfo=timezone.utc)
    assert got.tzinfo is not None


def test_garbage_raises_naming_the_variable(monkeypatch):
    monkeypatch.setenv("STANDUP_NOW", "not-a-time")
    with pytest.raises(ValueError, match="STANDUP_NOW"):
        clock.now()
