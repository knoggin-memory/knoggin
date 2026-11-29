# SPDX-License-Identifier: Apache-2.0
"""How long a save may wait for a person's approval.

Knoggin never asks before saving. When a framework itself holds a `store_memory` call for approval, the
call (and so the memory) waits in the framework's own paused run, and nothing reaches Knoggin until it
is approved. When the tool finally runs, a call made longer than `pending_timeout` ago saves nothing.
A call that was never held is a few milliseconds old and always passes; a call whose age cannot be
known is saved, because it looks the same as one that was never held.
"""

from __future__ import annotations

import threading
from datetime import UTC, datetime

from .errors import ConfigurationError

DEFAULT_TIMEOUT = 3600.0
MIN_TIMEOUT, MAX_TIMEOUT = 60.0, 86_400.0
FIRST_SEEN_LIMIT = 10_000


def _now() -> datetime:
    """The one clock of this module; tests replace it."""
    return datetime.now(UTC)


def check_timeout(value: float) -> float:
    """`value` as seconds, or `ConfigurationError` outside 60 to 86,400 (1 minute to 24 hours)."""
    if not isinstance(value, int | float) or not MIN_TIMEOUT <= value <= MAX_TIMEOUT:  # pyright: ignore[reportUnnecessaryIsInstance]
        raise ConfigurationError(
            f"pending_timeout must be from {MIN_TIMEOUT:g} to {MAX_TIMEOUT:g} seconds (1 minute to 24 hours)"
        )
    return float(value)


def age(requested_at: datetime) -> float:
    """Seconds since a tool call was made."""
    return (_now() - requested_at).total_seconds()


def too_late(requested_at: datetime | None, timeout: float) -> bool:
    """True when a save tool call waited longer than `timeout` for its approval. An unknown age is never too late."""
    return requested_at is not None and age(requested_at) > timeout


class FirstSeen:
    """When each waiting tool call was first seen, for a framework whose paused run carries no time.

    Process-local: a run resumed in another process has no entry, and its call is saved. Entries are
    dropped by count only, never by age: the table holds at most 10,000, and a new one pushes out the
    oldest, whose call is then saved. Any other entry stays until it is popped, however old, so a call
    first seen longer ago than the largest limit (24 hours) is still found and is too late. If the framework
    adds a time to its run state, read that instead.
    """

    def __init__(self) -> None:
        self._seen: dict[str, datetime] = {}
        self._lock = threading.Lock()

    def note(self, call_id: str) -> None:
        """Keeps the first time a call was seen; holds at most 10,000, dropping the oldest first."""
        now = _now()
        with self._lock:
            if call_id in self._seen:
                return
            if len(self._seen) >= FIRST_SEEN_LIMIT:
                del self._seen[next(iter(self._seen))]  # noted oldest first
            self._seen[call_id] = now

    def get(self, call_id: str) -> datetime | None:
        """When the call was first seen, or None; keeps it."""
        with self._lock:
            return self._seen.get(call_id)

    def pop(self, call_id: str) -> datetime | None:
        """When the call was first seen, or None; forgets it."""
        with self._lock:
            return self._seen.pop(call_id, None)
