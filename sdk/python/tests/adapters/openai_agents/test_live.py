# SPDX-License-Identifier: Apache-2.0
"""The OpenAI Agents SDK adapter against a live Knoggin, over its socket and over its address. No model is
called: the Agents SDK's scripted model stands in."""

from __future__ import annotations

import asyncio
import json
import uuid
from typing import Any

import pytest
from agents import Agent, Runner
from agents.testing import ScriptedModel, assistant_message, function_call

from knoggin import Client
from knoggin.openai_agents import TOOLS, mcp_server, memory_tools

from ...contract.conftest import Live, Target
from ...daemon import Daemon, binary, key_socket_path


def server(live: Live, via: str, monkeypatch: pytest.MonkeyPatch, **kwargs: Any) -> Any:
    if via == "socket":
        assert live.daemon is not None
        monkeypatch.setenv("KNOGGIN_HOME", str(live.daemon.home))
        return mcp_server(**kwargs)
    return mcp_server(live.base_url, live.api_key, **kwargs)


def test_an_agent_saves_through_mcp_into_one_users_memory_only(
    live: Live, via: str, target: Target, monkeypatch: pytest.MonkeyPatch
) -> None:
    user = f"agents-{uuid.uuid4().hex[:8]}"
    client: Client = target.client()

    async def go() -> tuple[list[str], Any, Any]:
        async with server(live, via, monkeypatch, user=user) as knoggin:
            names = [t.name for t in await knoggin.list_tools()]
            model = ScriptedModel(
                [
                    # The model asks for the default namespace; the call is made in the user's.
                    [
                        function_call(
                            "store_memory",
                            {"summary": "Maya prefers aisle seats", "namespace": "default"},
                            call_id="c1",
                        )
                    ],
                    [function_call("get_context", {"namespaces": True}, call_id="c2")],
                    [assistant_message("done")],
                ]
            )
            agent = Agent(name="assistant", model=model, mcp_servers=[knoggin])
            result = await Runner.run(agent, "Remember that Maya prefers aisle seats")
            outputs = [i.output for i in result.new_items if i.type == "tool_call_output_item"]
            return names, outputs[0], outputs[1]

    try:
        names, stored, context = asyncio.run(go())
        assert names == list(TOOLS)
        assert json.loads(stored["text"])["namespace"] == f"u-{user}"
        assert json.loads(context["text"])["namespaces"] == []
        mine = client.for_user(user)
        assert [m.summary for m in mine.memories.list()] == ["Maya prefers aisle seats"]
        assert "Maya prefers aisle seats" not in [m.summary for m in client.memories.list(namespace="default")]
    finally:
        client.forget_user(user)


def test_memory_tools_save_over_socket_and_address(live: Live, via: str, target: Target) -> None:
    user = f"agents-{uuid.uuid4().hex[:8]}"
    client: Client = target.client()
    model = ScriptedModel(
        [
            [
                function_call(
                    "store_memory",
                    {"summary": "Maya prefers aisle seats", "full_text": None, "tags": None, "entities": None},
                    call_id="c1",
                )
            ],
            [function_call("recall_memories", {"query": "aisle seats"}, call_id="c2")],
            [assistant_message("done")],
        ]
    )
    agent = Agent(
        name="assistant", model=model, tools=memory_tools(client=client, user=lambda ctx: ctx.context["user"])
    )
    try:
        result = asyncio.run(Runner.run(agent, "hi", context={"user": user}))
        outputs = [i.output for i in result.new_items if i.type == "tool_call_output_item"]
        assert outputs[0] == "Saved."
        assert "Maya prefers aisle seats" in outputs[1]
        assert [m.namespace for m in client.for_user(user).memories.list()] == [f"u-{user}"]
    finally:
        client.forget_user(user)


def test_mcp_over_the_actual_key_socket_lists_tools_and_reaches_the_keys_app(live: Live) -> None:
    if live.daemon is None:
        pytest.skip("needs a daemon this run started")
    exe = binary()
    assert exe is not None
    with key_socket_path() as path:
        daemon = Daemon(exe, key_socket=path)
        try:
            assert daemon.address is None
            assert daemon.control("POST", "/v1/memories", {"summary": "Only in the owner's store"}).status_code == 201
            _, _, key = daemon.app_key("mcp-key-socket")
            with Client(socket_path=path, api_key=key) as app:
                memory = app.memories.store("Only in the key's app")

            async def read() -> None:
                async with mcp_server(socket_path=path, api_key=key) as mcp:
                    assert [tool.name for tool in await mcp.list_tools()] == list(TOOLS)
                    result = await mcp.call_tool("list_memories", {})
                    assert result.model_dump(by_alias=True)["isError"] is False
                    (item,) = result.content
                    assert item.type == "text"
                    assert [m["id"] for m in json.loads(item.text)["items"]] == [memory.id]

            asyncio.run(read())
        finally:
            daemon.remove()
