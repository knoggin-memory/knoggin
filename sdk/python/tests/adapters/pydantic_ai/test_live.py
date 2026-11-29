# SPDX-License-Identifier: Apache-2.0
"""The Pydantic AI adapter against a live Knoggin. No model is called: a scripted `FunctionModel` stands in."""

from __future__ import annotations

import pytest
from pydantic_ai import Agent
from pydantic_ai.messages import ModelMessage, ModelRequest, ModelResponse, TextPart, ToolCallPart, ToolReturnPart
from pydantic_ai.models.function import AgentInfo, FunctionModel
from pydantic_ai.tools import DeferredToolRequests, DeferredToolResults, ToolApproved

from knoggin import AsyncClient, Client
from knoggin.pydantic_ai import KnogginCapability

from ...contract.conftest import Live

SAVE = ToolCallPart("store_memory", {"summary": "Maya is vegetarian"}, tool_call_id="c1")


def model(messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
    """Recalls, then saves, then answers."""
    returns = [p for m in messages if isinstance(m, ModelRequest) for p in m.parts if isinstance(p, ToolReturnPart)]
    calls = [ToolCallPart("recall_memories", {"query": "Maya seats"}, tool_call_id="c0"), SAVE]
    return ModelResponse(parts=[calls[len(returns)]] if len(returns) < 2 else [TextPart("Done.")])


def async_client_of(live: Live, client: Client, via: str) -> AsyncClient:
    ns = client._settings.namespace
    if via == "socket":
        assert live.daemon is not None
        with pytest.MonkeyPatch.context() as m:
            m.setenv("KNOGGIN_HOME", str(live.daemon.home))
            return AsyncClient(namespace=ns)
    return AsyncClient(base_url=live.base_url, api_key=live.api_key, namespace=ns)


def test_the_capability_recalls_and_saves_at_once(live: Live, client: Client, via: str) -> None:
    client.memories.store("Maya prefers window seats")
    cap = KnogginCapability(client=async_client_of(live, client, via))
    result = Agent(FunctionModel(model), capabilities=[cap]).run_sync(
        "Which seat does Maya like? Remember she is vegetarian."
    )
    assert result.output == "Done."  # the run did not pause
    recalled = [
        p
        for m in result.all_messages()
        for p in getattr(m, "parts", [])
        if getattr(p, "tool_name", "") == "recall_memories"
    ]
    assert any("window seats" in str(getattr(p, "content", "")) for p in recalled)
    assert sorted(str(m.summary) for m in client.memories.list()) == ["Maya is vegetarian", "Maya prefers window seats"]


def test_a_save_the_framework_holds_reaches_knoggin_only_when_approved(live: Live, client: Client, via: str) -> None:
    cap = KnogginCapability(client=async_client_of(live, client, via), requires_approval=True)
    agent = Agent(FunctionModel(model), capabilities=[cap], output_type=[str, DeferredToolRequests])
    first = agent.run_sync("Which seat does Maya like? Remember she is vegetarian.")
    assert isinstance(first.output, DeferredToolRequests)
    (call,) = first.output.approvals
    assert call.tool_name == "store_memory"
    assert len(list(client.memories.list())) == 0  # nothing saved before the approval

    approved = DeferredToolResults(approvals={call.tool_call_id: ToolApproved()})
    agent.run_sync(message_history=first.all_messages(), deferred_tool_results=approved)
    assert [m.summary for m in client.memories.list()] == ["Maya is vegetarian"]
