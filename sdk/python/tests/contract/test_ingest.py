# SPDX-License-Identifier: Apache-2.0
"""`client.ingest` against every target: a second ingest of the same conversation saves nothing new."""

from __future__ import annotations

import asyncio
import json
import uuid
from collections.abc import Callable

from knoggin import AsyncClient, Client

from .conftest import Target

MESSAGES = [
    {"role": "user", "content": "Book Maya a seat to Lisbon, she always wants the aisle"},
    {"role": "assistant", "content": "Done: aisle seat 14C."},
]


def model(summary: str) -> Callable[[list[dict[str, str]]], str]:
    """A scripted model that always finds one memory."""

    def answer(messages: list[dict[str, str]]) -> str:
        return json.dumps({"memories": [{"summary": summary, "entities": ["Maya"], "tags": ["travel"]}]})

    return answer


def test_ingest_twice_with_the_same_conversation_stores_once(client: Client) -> None:
    conversation = f"chat-{uuid.uuid4().hex[:8]}"
    first = client.ingest(MESSAGES, model=model("Maya wants aisle seats"), conversation_id=conversation)
    # Worded the same, the server answers as the first time; worded otherwise, it is skipped as already ingested.
    assert client.ingest(MESSAGES, model=model("Maya wants aisle seats"), conversation_id=conversation) == first
    assert client.ingest(MESSAGES, model=model("Maya likes the aisle"), conversation_id=conversation) == []
    [saved] = client.memories.list()
    assert (saved.id, saved.summary, saved.tags, saved.entities) == (
        first[0].id,
        "Maya wants aisle seats",
        ["travel"],
        ["Maya"],
    )
    # A longer conversation is a new one, and so is the same one without an ID.
    client.ingest(
        [*MESSAGES, {"role": "user", "content": "Thanks"}],
        model=model("Maya wants aisle seats"),
        conversation_id=conversation,
    )
    client.ingest(MESSAGES, model=model("Maya wants aisle seats"))
    assert len(list(client.memories.list())) == 3


def test_async_ingest_twice_stores_once(target: Target) -> None:
    ns = f"ct-{uuid.uuid4().hex[:12]}"
    sync = target.client(namespace=ns)
    sync.namespaces.create(ns)

    async def flow(c: AsyncClient) -> None:
        first = await c.ingest(MESSAGES, model=model("Maya wants aisle seats"), conversation_id="chat-1")
        assert await c.ingest(MESSAGES, model=model("Maya wants aisle seats"), conversation_id="chat-1") == first
        await c.aclose()

    try:
        asyncio.run(flow(target.async_client(namespace=ns)))
        assert len(list(sync.memories.list())) == 1
    finally:
        sync.namespaces.delete(ns, force=True)
        sync.close()
