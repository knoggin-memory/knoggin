# SPDX-License-Identifier: Apache-2.0
"""The model's two tools against every target, and a read-only credential, which is how saving is stopped."""

from __future__ import annotations

import asyncio
import os
import uuid
from collections.abc import Iterator

import pytest

from knoggin import AsyncClient, Client, PermissionDeniedError
from knoggin.testing import fake

from .conftest import Live, Target
from .test_memories import wait_embedded


def test_the_tools_save_and_recall(client: Client) -> None:
    recall_memories, store_memory = client.tools()
    assert store_memory("Maya prefers aisle seats", tags=["travel"], entities=["Maya"]) == "Saved."
    [saved] = client.memories.list()
    assert (saved.summary, saved.tags, saved.entities) == ("Maya prefers aisle seats", ["travel"], ["Maya"])
    wait_embedded(client, saved.id)
    notes = recall_memories("aisle seats")
    assert notes.startswith('<memories source="knoggin">\n') and "Maya prefers aisle seats" in notes
    assert saved.id not in notes


def test_the_async_tools_save_and_recall(target: Target) -> None:
    ns = f"ct-{uuid.uuid4().hex[:12]}"
    sync = target.client(namespace=ns)
    sync.namespaces.create(ns)

    async def flow(c: AsyncClient) -> None:
        recall_memories, store_memory = c.tools()
        assert await store_memory("Maya is vegetarian") == "Saved."
        [saved] = sync.memories.list()
        wait_embedded(sync, saved.id)
        assert "Maya is vegetarian" in await recall_memories("vegetarian")
        await c.aclose()

    try:
        asyncio.run(flow(target.async_client(namespace=ns)))
    finally:
        sync.namespaces.delete(ns, force=True)
        sync.close()


@pytest.fixture(params=["live", "fake"])
def read_only(request: pytest.FixtureRequest) -> Iterator[tuple[Client, str]]:
    """A client with a read-only credential, and the ID of the one memory its store holds."""
    if request.param == "fake":
        with fake(read_only=True) as memory:
            yield memory.client, memory.seed("Maya prefers aisle seats").id
        return
    live: Live = request.getfixturevalue("live")
    if live.daemon is None:
        # Against a stack: its test makes the app, a writer key (the run's key) and a read-only key.
        reader_key = os.environ.get("KNOGGIN_TEST_READ_ONLY_KEY")
        if not reader_key:
            pytest.skip("needs a daemon this run started, or KNOGGIN_TEST_READ_ONLY_KEY")
        with Client(base_url=live.base_url, api_key=live.api_key) as w:
            saved = w.memories.store("Maya prefers aisle seats")
            wait_embedded(w, saved.id)
        with Client(base_url=live.base_url, api_key=reader_key) as reader:
            yield reader, saved.id
        return
    daemon = live.daemon
    store, _, writer = daemon.app_key(f"ro-tools-{uuid.uuid4().hex[:8]}")
    with Client(base_url=daemon.base_url, api_key=writer) as w:
        saved = w.memories.store("Maya prefers aisle seats")
        wait_embedded(w, saved.id)
    ro = daemon.control("POST", f"/v1/stores/{store}/keys", {"name": "ro", "permissions": ["memory:read"]})
    assert ro.status_code == 201, ro.text
    with Client(base_url=daemon.base_url, api_key=ro.json()["secret"]) as reader:
        yield reader, saved.id


def test_a_read_only_credential_saves_nothing_and_still_recalls(read_only: tuple[Client, str]) -> None:
    client, seeded = read_only
    assert client.session().permissions == ["memory:read"]
    assert not client.session().can_write
    assert isinstance(client.snapshots.list(), list)
    assert client.snapshots.restore_status() is None
    with pytest.raises(PermissionDeniedError):
        client.snapshots.create()
    with pytest.raises(PermissionDeniedError):
        client.memories.store("Maya is vegetarian")
    recall_memories, store_memory = client.tools()
    assert store_memory("Maya is vegetarian") == "Not saved: this connection is read-only."
    assert [m.id for m in client.memories.list()] == [seeded]
    assert "Maya prefers aisle seats" in recall_memories("aisle seats")
