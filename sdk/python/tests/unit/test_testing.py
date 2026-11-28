# SPDX-License-Identifier: Apache-2.0
"""`knoggin.testing`: the in-memory fake behind the real clients, and `block_real_clients`.

The contract suite runs every call against the fake as a third target; these tests cover what only the
fake has: what it records, seeding, failures on demand, read-only, nesting and the guard.
"""

from __future__ import annotations

import asyncio

import httpx
import pytest

from knoggin import (
    AsyncClient,
    Client,
    ConfigurationError,
    NotFoundError,
    PermissionDeniedError,
    RateLimitedError,
    _transport,
)
from knoggin.testing import block_real_clients, fake

from .conftest import BASE


def test_every_client_made_inside_talks_to_the_fake_and_what_happened_is_recorded() -> None:
    with fake() as memory:
        mine = Client()  # no daemon is running: the fake needs none
        saved = mine.memories.store("Maya prefers aisle seats", entities=["Maya"])
        hits = memory.client.memories.recall("Which seats does Maya like?")
        assert isinstance(mine._wire.transport, httpx.MockTransport)
    assert [m.summary for m in memory.stored] == ["Maya prefers aisle seats"]
    assert memory.stored[0].id == saved.id
    assert hits.ids == [saved.id]
    assert [(r.query, r.ids) for r in memory.recalls] == [("Which seats does Maya like?", [saved.id])]


def test_a_seeded_memory_is_found_and_is_not_counted_as_stored() -> None:
    with fake() as memory:
        seeded = memory.seed("Maya is vegetarian", tags=["food"], namespace="u-maya")
        got = Client(namespace="u-maya").memories.recall("vegetarian options", tags=["food"])
    assert got.ids == [seeded.id] and got.namespace == "u-maya"
    assert memory.stored == []


def test_fail_next_fails_one_request_with_that_code() -> None:
    with fake() as memory:
        m = memory.seed("x")
        memory.fail_next("not_found")
        with pytest.raises(NotFoundError):
            memory.client.memories.get(m.id)
        assert memory.client.memories.get(m.id).id == m.id
        memory.fail_next("rate_limited", retry_after=0)  # retried, and the retry is served
        assert memory.client.memories.get(m.id).id == m.id
        for _ in range(3):
            memory.fail_next("rate_limited", retry_after=0)
        with pytest.raises(RateLimitedError):
            memory.client.memories.get(m.id)
        with pytest.raises(ValueError, match="not an API error code"):
            memory.fail_next("nope")


def test_a_read_only_fake_refuses_every_write_and_still_recalls() -> None:
    with fake(read_only=True) as memory:
        seeded = memory.seed("Maya prefers aisle seats")
        with pytest.raises(PermissionDeniedError) as caught:
            memory.client.memories.store("not allowed")
        assert caught.value.code == "permission_denied"
        with pytest.raises(PermissionDeniedError):
            memory.client.memories.forget(seeded.id)
        assert memory.client.memories.recall("aisle seats").ids == [seeded.id]
        assert memory.client.memories.get(seeded.id).access_count == 0  # a read-only key records no access
    assert memory.stored == []


def test_the_async_client_and_with_options_copies_use_the_fake() -> None:
    async def flow() -> list[str]:
        with fake() as memory:
            c = AsyncClient()
            await c.namespaces.create("work")
            await c.with_options(namespace="work").memories.store("in work")
            assert [m.summary async for m in memory.async_client.memories.list(namespace="work")] == ["in work"]
            return [m.namespace for m in memory.stored]

    assert asyncio.run(flow()) == ["work"]


def test_fakes_nest_and_the_innermost_serves() -> None:
    with fake() as outer:
        with fake() as inner:
            Client().memories.store("inner")
        Client().memories.store("outer")
    assert ([m.summary for m in outer.stored], [m.summary for m in inner.stored]) == (["outer"], ["inner"])
    assert _transport.doubles == []


def test_block_real_clients_refuses_a_client_made_outside_the_fake(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(_transport, "_blocked", False)
    Client(base_url=BASE)  # allowed before
    block_real_clients()
    for make in (lambda: Client(base_url=BASE), lambda: AsyncClient(base_url=BASE), Client):
        with pytest.raises(ConfigurationError, match=r"outside knoggin\.testing\.fake"):
            make()
    with fake() as memory:
        memory.client.memories.store("inside is fine")
        Client().memories.store("and so is a client made here")
    assert len(memory.stored) == 2
