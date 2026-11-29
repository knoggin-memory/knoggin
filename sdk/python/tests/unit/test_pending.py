# SPDX-License-Identifier: Apache-2.0
"""How long a held save may wait: the range of `pending_timeout`, `too_late`, and the table of first sightings."""

from __future__ import annotations

import math
from datetime import UTC, datetime, timedelta
from typing import Any

import pytest

from knoggin import ConfigurationError, _pending

T0 = datetime(2026, 11, 29, 12, 0, tzinfo=UTC)


class Clock:
    def __init__(self) -> None:
        self.now = T0

    def __call__(self) -> datetime:
        return self.now


@pytest.fixture
def clock(monkeypatch: pytest.MonkeyPatch) -> Clock:
    c = Clock()
    monkeypatch.setattr(_pending, "_now", c)
    return c


@pytest.mark.parametrize("value", [60, 60.0, 3600, 86_400, 86_400.0])
def test_a_timeout_from_one_minute_to_one_day_is_taken(value: float) -> None:
    assert _pending.check_timeout(value) == float(value)


@pytest.mark.parametrize("value", [59.9, 0, -1, 86_400.5, math.nan, math.inf, True, "3600", None])
def test_any_other_timeout_is_a_configuration_error(value: Any) -> None:
    with pytest.raises(ConfigurationError, match="pending_timeout"):
        _pending.check_timeout(value)


def test_the_default_is_one_hour() -> None:
    assert _pending.DEFAULT_TIMEOUT == 3600.0
    assert _pending.check_timeout(_pending.DEFAULT_TIMEOUT) == 3600.0


def test_too_late_is_strictly_over_the_limit(clock: Clock) -> None:
    clock.now = T0 + timedelta(seconds=3600)
    assert not _pending.too_late(T0, 3600)  # at the limit
    clock.now = T0 + timedelta(seconds=3601)
    assert _pending.too_late(T0, 3600)  # one second over
    assert _pending.age(T0) == 3601.0
    assert not _pending.too_late(None, 60)  # an unknown age is never too late


def test_first_seen_keeps_the_first_time_and_forgets_on_pop(clock: Clock) -> None:
    seen = _pending.FirstSeen()
    seen.note("call-1")
    clock.now = T0 + timedelta(minutes=5)
    seen.note("call-1")
    assert seen.pop("call-1") == T0
    assert seen.pop("call-1") is None
    assert seen.pop("never-seen") is None


def test_first_seen_drops_entries_older_than_a_day(clock: Clock) -> None:
    seen = _pending.FirstSeen()
    seen.note("old")
    seen.note("edge")
    clock.now = T0 + timedelta(seconds=_pending.MAX_TIMEOUT)
    seen.note("now")  # "old" and "edge" are exactly a day old: kept
    assert seen.pop("edge") == T0
    clock.now = T0 + timedelta(seconds=_pending.MAX_TIMEOUT + 1)
    seen.note("later")
    assert seen.pop("old") is None
    assert seen.pop("now") == T0 + timedelta(seconds=_pending.MAX_TIMEOUT)
    assert seen.pop("later") == clock.now


def test_first_seen_holds_at_most_ten_thousand(clock: Clock) -> None:
    seen = _pending.FirstSeen()
    for i in range(_pending.FIRST_SEEN_LIMIT + 1):
        seen.note(f"call-{i}")
    assert len(seen._seen) == 10_000
    assert seen.pop("call-0") is None  # the oldest went first
    assert seen.pop("call-1") == T0
    assert seen.pop(f"call-{_pending.FIRST_SEEN_LIMIT}") == T0
