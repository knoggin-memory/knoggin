# SPDX-License-Identifier: Apache-2.0
"""The fake's export file is a server's: a live Knoggin imports what the fake exports, and the other way round."""

from __future__ import annotations

import json
import time
import uuid
from pathlib import Path

from knoggin import Client
from knoggin.testing import fake

from .conftest import Live


def server_client(live: Live, namespace: str) -> Client:
    return Client(base_url=live.base_url, api_key=live.api_key, namespace=namespace)


def test_a_server_imports_what_the_fake_exports(live: Live, tmp_path: Path) -> None:
    ns = f"ct-{uuid.uuid4().hex[:12]}"
    out = tmp_path / "fake.jsonl"
    with fake() as memory:
        memory.client.namespaces.create(ns)
        c = memory.client.with_options(namespace=ns)
        parent = c.memories.store("Maya prefers window seats", full_text="Lisbon", tags=["travel"], entities=["Maya"])
        c.memories.store("Maya books trains", parent_id=parent.id)
        newer = c.memories.supersede(parent.id, "Maya prefers aisle seats")
        c.export(out)
    header = json.loads(out.read_text().splitlines()[0])
    assert (header["type"], header["format"], header["version"]) == ("header", "knoggin-export", 1)

    server = server_client(live, ns)
    time.sleep(2)  # an import is never retried, so let the key's rate bucket fill up first
    try:
        result = server.import_(out)
        assert result.errors == []
        assert sorted(m.summary or "" for m in server.memories.list()) == [
            "Maya books trains",
            "Maya prefers aisle seats",
            "Maya prefers window seats",
        ]
        recalled = server.memories.recall("Maya seats", record_access=False)
        assert parent.id not in recalled.ids  # the supersede came along
        assert server.memories.get(newer.id).summary == "Maya prefers aisle seats"
    finally:
        server.namespaces.delete(ns, force=True)


def test_the_fake_imports_what_a_server_exports(live: Live, tmp_path: Path) -> None:
    ns = f"ct-{uuid.uuid4().hex[:12]}"
    server = server_client(live, ns)
    server.namespaces.create(ns, initial_stability=5.0)
    out = tmp_path / "server.jsonl"
    try:
        parent = server.memories.store("Maya prefers window seats", tags=["travel"], entities=["Maya"])
        child = server.memories.store("Maya books trains", parent_id=parent.id)
        newer = server.memories.supersede(parent.id, "Maya prefers aisle seats")
        server.export(out)
    finally:
        server.namespaces.delete(ns, force=True)

    with fake() as memory:
        result = memory.client.import_(out)
        assert result.errors == []
        c = memory.client.with_options(namespace=ns)
        assert {m.id: m.summary for m in c.memories.list()} == {
            parent.id: "Maya prefers window seats",
            child.id: "Maya books trains",
            newer.id: "Maya prefers aisle seats",
        }
        assert c.namespaces.stats(ns).policy.initial_stability == 5.0
        assert parent.id not in c.memories.recall("Maya seats").ids
        assert c.memories.get(child.id).edge_count >= 1
        again = memory.client.import_(out)  # a second import skips what is there
        assert again.errors == [] and again.imported <= 1
