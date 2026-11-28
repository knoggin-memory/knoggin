# SPDX-License-Identifier: Apache-2.0
"""Test helpers: an in-memory Knoggin, and a guard that keeps tests off a real one.

```python
from knoggin.testing import fake

with fake() as memory:                   # every client made inside talks to an in-memory Knoggin
    book_trip("Maya", seat="aisle")
    assert memory.stored[0].summary == "Maya prefers aisle seats"
```

The fake sits behind the real clients, so `Client`, `AsyncClient` and everything built on them run
against it unchanged. Its recall ranks by shared words, not by meaning: seed what a recall should find
and assert on what was stored, never on ranking. Nothing here loads by itself; call
`block_real_clients()` once, in `conftest.py`, to make a client made outside `fake()` raise.
"""

from __future__ import annotations

import contextlib
from collections.abc import Generator, Sequence

from . import _transport
from ._async_client import AsyncClient
from ._client import Client
from ._fake import STATUS, FakeServer, Json, Refused
from .models import Memory, Recalled

__all__ = ["FakeMemory", "block_real_clients", "fake"]


class FakeMemory:
    """One in-memory Knoggin, and what happened to it inside the `with` block."""

    def __init__(self, server: FakeServer) -> None:
        self._server = server
        self.stored: list[Memory] = []
        """Every memory saved inside the block, in order: stores, batch stores and supersedes."""
        self.recalls: list[Recalled] = []
        """Every recall answered inside the block, in order."""
        server.on_store.append(lambda m: self.stored.append(Memory.model_validate(FakeServer.view(m))))
        server.on_recall.append(
            lambda answer, query, namespace: self.recalls.append(
                Recalled.model_validate({**answer, "query": query, "namespace": namespace})
            )
        )
        self.client = Client()
        """A ready client of this fake."""
        self.async_client = AsyncClient()
        """A ready async client of this fake."""

    def seed(
        self,
        summary: str,
        *,
        full_text: str | None = None,
        namespace: str = "default",
        tags: Sequence[str] = (),
        entities: Sequence[str] = (),
    ) -> Memory:
        """Saves a memory that a later recall can find. It is not counted in `stored`. A missing namespace is made."""
        server = self._server
        with server.lock:
            if namespace.lower() not in server.namespaces:
                server.add_namespace(namespace)
            hooks, server.on_store = server.on_store, []
            try:
                item: Json = {"summary": summary, "fullText": full_text, "tags": list(tags), "entities": list(entities)}
                m = server.new_memory(item, namespace)
            finally:
                server.on_store = hooks
        return Memory.model_validate(FakeServer.view(m))

    def fail_next(self, code: str, message: str = "Failed by the test", *, retry_after: int | None = None) -> None:
        """Makes the next request fail with this API error code, for example `rate_limited` or `unavailable`."""
        if code not in STATUS:
            raise ValueError(f"{code!r} is not an API error code; one of: {', '.join(sorted(STATUS))}")
        with self._server.lock:
            self._server.failures.append(Refused(code, message, retry_after=retry_after))


@contextlib.contextmanager
def fake(*, read_only: bool = False) -> Generator[FakeMemory]:
    """An in-memory Knoggin for the `with` block: every client made inside it talks to the fake.

    With `read_only`, it behaves like a read-only key: every write is refused with `permission_denied`.
    Fakes nest; the innermost one serves the clients made inside it.
    """
    server = FakeServer(read_only=read_only)
    _transport.doubles.append(server.handle)
    try:
        memory = FakeMemory(server)
        try:
            yield memory
        finally:
            memory.client.close()
    finally:
        _transport.doubles.remove(server.handle)


def block_real_clients() -> None:
    """From now on, in this process, a client made outside `fake()` raises `ConfigurationError`."""
    _transport.block()
