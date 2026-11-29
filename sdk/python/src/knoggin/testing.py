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
from ._config import Settings, knoggin_home
from ._fake import STATUS, FakeServer, Json, Refused
from .errors import CODE_CLASSES
from .models import Memory, Recalled

# The fake's own clients read nothing from the environment: no KNOGGIN_* address, key or namespace.
_OWN = Settings(
    base_url="http://localhost", api_key=None, namespace=None, timeout=30.0, max_retries=2, home=knoggin_home()
)

__all__ = ["FakeMemory", "block_real_clients", "fake"]


class FakeMemory:
    """One in-memory Knoggin, and what happened to it inside the `with` block."""

    def __init__(self, server: FakeServer) -> None:
        self._server = server
        self.stored: list[Memory] = []
        """Every memory saved inside the block, in order: stores, batch stores and supersedes."""
        self.recalls: list[Recalled] = []
        """Every recall answered inside the block, in order."""
        server.on_store.append(lambda m: self.stored.append(Memory.model_validate(server.view(m))))
        server.on_recall.append(
            lambda answer, query, namespace: self.recalls.append(
                Recalled.model_validate({**answer, "query": query, "namespace": namespace})
            )
        )
        self.client = Client._of(_OWN)
        """A ready client of this fake. It ignores the `KNOGGIN_*` variables."""
        self.async_client = AsyncClient._of(_OWN)
        """A ready async client of this fake. It ignores the `KNOGGIN_*` variables."""

    def seed(
        self,
        summary: str,
        *,
        full_text: str | None = None,
        namespace: str = "default",
        tags: Sequence[str] = (),
        entities: Sequence[str] = (),
    ) -> Memory:
        """Saves a memory that a later recall can find. It is not counted in `stored`. A missing namespace is made.

        What a server would refuse raises the SDK's error for it, for example `InvalidRequestError` for an
        empty summary.
        """
        server = self._server
        with server.lock:
            hooks, server.on_store = server.on_store, []
            try:
                if namespace.lower() not in server.namespaces:
                    if not isinstance(namespace, str) or not namespace:  # pyright: ignore[reportUnnecessaryIsInstance]
                        raise Refused("invalid_argument", "namespace must not be empty", field="namespace")
                    server.add_namespace(namespace)
                item: Json = {"summary": summary, "fullText": full_text, "tags": list(tags), "entities": list(entities)}
                m = server.new_memory(item, namespace)
            except Refused as e:
                raise CODE_CLASSES[e.code](e.message, code=e.code, field=e.field, status=STATUS[e.code]) from None
            finally:
                server.on_store = hooks
            return Memory.model_validate(server.view(m))

    def fail_next(
        self,
        code: str,
        message: str = "Failed by the test",
        *,
        reason: str | None = None,
        retry_after: int | None = None,
    ) -> None:
        """Makes the next request fail with this API error code, for example `not_found` or `store_locked`.

        The client retries `rate_limited`, `unavailable`, `upgrading` and `timeout` as it would against a
        server, so one such failure is followed by the retry; queue one per attempt to see it raised.
        """
        if code not in STATUS:
            raise ValueError(f"{code!r} is not an API error code; one of: {', '.join(sorted(STATUS))}")
        with self._server.lock:
            self._server.failures.append(Refused(code, message, reason=reason, retry_after=retry_after))


@contextlib.contextmanager
def fake(*, read_only: bool = False) -> Generator[FakeMemory]:
    """An in-memory Knoggin for the `with` block: every client made inside it talks to the fake.

    With `read_only`, it behaves like a read-only key: every write is refused with `permission_denied`.
    Fakes nest; the innermost one serves the clients made inside it. An open fake serves the whole
    process, threads and async tasks alike, so run tests that open fakes one at a time.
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
    """From now on, in this process, a client made outside `fake()` raises `ConfigurationError`: when it is
    made, or, for a client made earlier, before it sends anything."""
    _transport.block()
