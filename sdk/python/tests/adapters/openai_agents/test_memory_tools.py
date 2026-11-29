# SPDX-License-Identifier: Apache-2.0
"""`memory_tools()` run by the Agents SDK's own scripted model against the in-memory fake: no model, no server."""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Iterator
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from typing import Any, cast

import httpx
import pytest
from agents import Agent, FunctionTool, RunContextWrapper, Runner, RunResult, RunState, Tool
from agents.testing import ScriptedModel, assistant_message, function_call
from openai.types.responses import ResponseFunctionToolCall

import knoggin
from knoggin import AsyncClient, ConfigurationError, _pending, _tools, _transport, openai_agents
from knoggin.openai_agents import memory_tools
from knoggin.testing import FakeMemory, fake

TEXT = "Maya keeps her passport in the blue drawer"
T0 = datetime(2026, 11, 29, 12, 0, tzinfo=UTC)


@dataclass
class Watched:
    """A fake, a client of it, and every request the client sent."""

    fake: FakeMemory
    client: AsyncClient
    requests: list[httpx.Request]

    @property
    def writes(self) -> list[httpx.Request]:
        return [r for r in self.requests if r.method != "GET" and r.url.path != "/v1/recall"]


def watched(memory: FakeMemory) -> Iterator[Watched]:
    handler = _transport.doubles[-1]
    seen: list[httpx.Request] = []

    def record(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return handler(request)

    _transport.doubles[-1] = record
    try:
        yield Watched(memory, AsyncClient(), seen)  # made while `record` serves
    finally:
        _transport.doubles[-1] = handler


@pytest.fixture
def memory() -> Iterator[Watched]:
    with fake() as f:
        yield from watched(f)


@pytest.fixture
def read_only() -> Iterator[Watched]:
    with fake(read_only=True) as f:
        yield from watched(f)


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


@pytest.fixture(autouse=True)
def first_seen(monkeypatch: pytest.MonkeyPatch) -> None:
    """Each test starts as a new process does: the table of when calls were first seen is empty."""
    monkeypatch.setattr(openai_agents, "_SEEN", _pending.FirstSeen())


def agent(tools: list[Tool], *calls: tuple[str, dict[str, Any]]) -> Agent[Any]:
    """An agent whose model makes each call in turn, then answers "done"."""
    steps: list[Any] = [[function_call(name, args, call_id=f"call-{i}")] for i, (name, args) in enumerate(calls)]
    return Agent(name="assistant", model=ScriptedModel([*steps, [assistant_message("done")]]), tools=list(tools))


def run(a: Agent[Any], start: str | RunState[Any], context: Any = None) -> RunResult:
    return asyncio.run(Runner.run(a, start, context=context))


def held_calls(result: RunResult) -> list[tuple[str | None, str]]:
    """The name and call ID of each call the run is waiting on."""
    return [(i.name, cast(ResponseFunctionToolCall, i.raw_item).call_id) for i in result.interruptions]


def outputs(result: RunResult) -> list[Any]:
    return [item.output for item in result.new_items if item.type == "tool_call_output_item"]


def save(summary: str = TEXT, **kwargs: Any) -> tuple[str, dict[str, Any]]:
    """A `store_memory` call as a model bound to the strict schema makes it: every argument, null when unused."""
    return ("store_memory", {"summary": summary, "full_text": None, "tags": None, "entities": None, **kwargs})


def test_the_two_tools_carry_the_shared_names_and_descriptions() -> None:
    recall, store = memory_tools()
    assert isinstance(recall, FunctionTool) and isinstance(store, FunctionTool)
    assert (recall.name, store.name) == ("recall_memories", "store_memory")
    assert recall.description == _tools.RECALL_DOC.split("\n\n")[0]
    assert store.description == _tools.STORE_DOC.split("\n\n")[0]
    # The model names what to find and what to keep, never whose memory.
    assert set(recall.params_json_schema["properties"]) == {"query"}
    assert set(store.params_json_schema["properties"]) == {"summary", "full_text", "tags", "entities"}
    assert recall.strict_json_schema and store.strict_json_schema
    assert recall.params_json_schema["properties"]["query"]["description"] == "What to look for, in plain words."
    assert store.needs_approval is False  # no approval unless the developer turns it on


def test_save_false_gives_the_model_no_save_tool() -> None:
    assert [t.name for t in memory_tools(save=False)] == ["recall_memories"]


def test_a_model_save_is_made_at_once_and_the_run_does_not_pause(memory: Watched) -> None:
    result = run(agent(memory_tools(client=memory.client), save(tags=["travel"])), "Remember where my passport is")
    assert result.interruptions == []
    assert outputs(result) == [_tools.SAVED]
    assert result.final_output == "done"
    (stored,) = memory.fake.stored
    assert (stored.summary, stored.tags, stored.namespace) == (TEXT, ["travel"], "default")


def test_the_recall_tool_answers_the_notes_block(memory: Watched) -> None:
    memory.fake.seed(TEXT)
    result = run(agent(memory_tools(client=memory.client), ("recall_memories", {"query": "passport drawer"})), "hi")
    (notes,) = outputs(result)
    assert TEXT in notes and "<memories" in notes


def test_the_user_comes_from_the_run_context_and_a_model_cannot_name_another(memory: Watched) -> None:
    tools = memory_tools(client=memory.client, user=lambda ctx: ctx.context["user"])
    run(agent(tools, save(namespace="u-bob", user="bob")), "hi", context={"user": "maya"})
    (stored,) = memory.fake.stored
    assert stored.namespace == "u-maya"
    assert all(r.headers["Knoggin-Namespace"] == "u-maya" for r in memory.requests)


def test_a_user_function_that_returns_nothing_makes_no_request(
    memory: Watched, caplog: pytest.LogCaptureFixture
) -> None:
    tools = memory_tools(client=memory.client, user=lambda ctx: ctx.context.get("user"))
    with caplog.at_level(logging.DEBUG, logger="knoggin"):
        result = run(agent(tools, ("recall_memories", {"query": "passport"}), save()), "hi", context={})
    assert outputs(result) == [_tools.NO_IDENTITY, _tools.NO_IDENTITY]
    assert memory.requests == []
    assert result.final_output == "done"


def test_a_namespace_holds_its_calls_and_an_open_scope_does_not_move_them(memory: Watched) -> None:
    memory.fake.client.namespaces.create("team")
    tools = memory_tools(client=memory.client, namespace=lambda ctx: "team")
    with knoggin.scope(user="maya"):
        run(agent(tools, save()), "hi")
    (stored,) = memory.fake.stored
    assert stored.namespace == "team"


def test_an_open_scope_reaches_the_tools_of_a_run(memory: Watched) -> None:
    with knoggin.scope(user="maya", client=memory.client):
        run(agent(memory_tools(), save()), "hi")
    (stored,) = memory.fake.stored
    assert stored.namespace == "u-maya"


def test_a_failing_recall_does_not_fail_the_run(memory: Watched, caplog: pytest.LogCaptureFixture) -> None:
    for _ in range(3):  # the first try and both retries
        memory.fake.fail_next("unavailable")
    with caplog.at_level(logging.WARNING, logger="knoggin"):
        result = run(agent(memory_tools(client=memory.client), ("recall_memories", {"query": "passport"})), "hi")
    assert outputs(result) == [_tools.UNAVAILABLE]
    assert result.final_output == "done"
    assert [r.levelno for r in caplog.records] == [logging.WARNING]


def test_a_wrong_setting_is_logged_every_time_and_the_run_goes_on(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    monkeypatch.setenv("KNOGGIN_BASE_URL", "ftp://memory.example.com")
    tools = memory_tools()
    with caplog.at_level(logging.WARNING, logger="knoggin"):
        result = run(agent(tools, ("recall_memories", {"query": "passport"}), save()), "hi")
    assert outputs(result) == [_tools.UNAVAILABLE, _tools.UNAVAILABLE]
    assert [r.levelno for r in caplog.records] == [logging.ERROR, logging.ERROR]
    assert result.final_output == "done"


def test_a_read_only_key_answers_the_read_only_sentence_and_the_run_completes(read_only: Watched) -> None:
    result = run(agent(memory_tools(client=read_only.client), save(), save()), "hi")
    assert outputs(result) == [_tools.READ_ONLY, _tools.READ_ONLY]
    assert len(read_only.writes) == 1  # the second save is not sent
    assert read_only.fake.stored == []
    assert result.final_output == "done"


@pytest.mark.parametrize(
    ("options", "message"),
    [
        ({"pending_timeout": 59}, "pending_timeout"),
        ({"pending_timeout": 86_401}, "pending_timeout"),
        ({"limit": 0}, "limit"),
        ({"save": "yes"}, "save"),
        ({"needs_approval": "always"}, "needs_approval"),
        ({"user": "maya", "namespace": "team"}, "not both"),
        ({"user": ""}, "non-empty string"),
        ({"namespace": 3}, "non-empty string"),
        ({"client": "https://memory.example.com"}, "client"),
    ],
)
def test_a_wrong_option_fails_when_the_tools_are_made(options: dict[str, Any], message: str) -> None:
    with pytest.raises(ConfigurationError, match=message):
        memory_tools(**options)


def test_a_client_of_one_end_user_takes_no_other_user(memory: Watched) -> None:
    with pytest.raises(ConfigurationError, match="one end user"):
        memory_tools(client=memory.client.for_user("maya"), user="bob")


# The framework's own approval: off unless asked, honoured when asked, and its wait bounded.


def held(
    memory: Watched, call: tuple[str, dict[str, Any]] | None = None, **options: Any
) -> tuple[Agent[Any], RunResult]:
    a = agent(memory_tools(client=memory.client, needs_approval=True, **options), call or save())
    return a, run(a, "Remember where my passport is")


def test_with_approval_on_the_run_pauses_and_nothing_reaches_knoggin(memory: Watched, clock: Clock) -> None:
    _, result = held(memory)
    assert held_calls(result) == [("store_memory", "call-0")]
    assert memory.writes == [] and memory.fake.stored == []


def test_a_save_approved_in_time_is_made_once(memory: Watched, clock: Clock) -> None:
    a, result = held(memory)
    state = result.to_state()
    clock.now = T0 + timedelta(seconds=3600)  # exactly the limit is still in time
    state.approve(result.interruptions[0])
    resumed = run(a, state)
    assert outputs(resumed) == [_tools.SAVED]
    assert [m.summary for m in memory.fake.stored] == [TEXT]


def test_a_denied_save_is_never_made(memory: Watched, clock: Clock) -> None:
    a, result = held(memory)
    state = result.to_state()
    state.reject(result.interruptions[0])
    resumed = run(a, state)
    assert resumed.final_output == "done"
    assert memory.writes == [] and memory.fake.stored == []


def test_a_save_approved_too_late_is_not_made_and_says_so(
    memory: Watched, clock: Clock, caplog: pytest.LogCaptureFixture
) -> None:
    a, result = held(memory, pending_timeout=900)
    state = result.to_state()
    clock.now = T0 + timedelta(seconds=901)
    state.approve(result.interruptions[0])
    with caplog.at_level(logging.WARNING, logger="knoggin"):
        resumed = run(a, state)
    assert outputs(resumed) == [_tools.TOO_LATE]
    assert memory.writes == [] and memory.fake.stored == []
    (record,) = caplog.records
    assert record.levelno == logging.WARNING and "901" in record.getMessage() and "900" in record.getMessage()
    assert TEXT not in caplog.text


def test_the_same_run_state_approved_again_after_it_came_too_late_is_still_not_saved(
    memory: Watched, clock: Clock
) -> None:
    model = ScriptedModel([[function_call(*save(), call_id="call-0")], *[[assistant_message("done")]] * 2])
    a = Agent(name="assistant", model=model, tools=memory_tools(client=memory.client, needs_approval=True))
    saved = run(a, "Remember where my passport is").to_state().to_json()  # what the app keeps meanwhile
    clock.now = T0 + timedelta(hours=2)
    for _ in range(2):  # a double click, or a retry after a later failure
        state = asyncio.run(RunState.from_json(a, saved))
        state.approve(state.get_interruptions()[0])
        assert outputs(run(a, state)) == [_tools.TOO_LATE]
    assert memory.writes == [] and memory.fake.stored == []


def test_a_held_call_that_left_out_optional_arguments_is_timed_too(memory: Watched, clock: Clock) -> None:
    a, result = held(memory, ("store_memory", {"summary": TEXT}))
    state = result.to_state()
    clock.now = T0 + timedelta(seconds=3601)
    state.approve(result.interruptions[0])
    assert outputs(run(a, state)) == [_tools.TOO_LATE]
    assert memory.writes == []


def test_tools_made_again_in_the_same_process_still_refuse_a_late_approval(memory: Watched, clock: Clock) -> None:
    # An app that builds its agent for every request: one agent's tools first see the call, and the approval
    # comes through another agent built later, with the run state read back from its JSON.
    _, result = held(memory, pending_timeout=900)
    saved = result.to_state().to_json()
    clock.now = T0 + timedelta(seconds=901)
    later = agent(memory_tools(client=memory.client, needs_approval=True, pending_timeout=900))
    state = asyncio.run(RunState.from_json(later, saved))
    state.approve(state.get_interruptions()[0])
    assert outputs(run(later, state)) == [_tools.TOO_LATE]
    assert memory.writes == [] and memory.fake.stored == []


def test_a_run_state_resumed_elsewhere_has_no_age_and_its_save_is_made(
    memory: Watched, clock: Clock, monkeypatch: pytest.MonkeyPatch
) -> None:
    _, result = held(memory)
    saved = result.to_state().to_json()
    # Another process never saw the call: its table is empty and its tools are new. The run state is read
    # back from its JSON.
    monkeypatch.setattr(openai_agents, "_SEEN", _pending.FirstSeen())
    elsewhere = agent(memory_tools(client=memory.client, needs_approval=True))
    state = asyncio.run(RunState.from_json(elsewhere, saved))
    clock.now = T0 + timedelta(days=2)
    state.approve(state.get_interruptions()[0])
    resumed = run(elsewhere, state)
    assert outputs(resumed) == [_tools.SAVED]
    assert [m.summary for m in memory.fake.stored] == [TEXT]


def test_the_developers_own_approval_function_decides_and_gets_the_call(memory: Watched, clock: Clock) -> None:
    asked: list[tuple[dict[str, Any], str]] = []

    async def only_secrets(ctx: RunContextWrapper[Any], arguments: dict[str, Any], call_id: str) -> bool:
        asked.append((arguments, call_id))
        return "password" in arguments["summary"]

    tools = memory_tools(client=memory.client, needs_approval=only_secrets)
    result = run(agent(tools, save(), save("The wifi password is hunter2")), "hi")
    assert asked == [(save()[1], "call-0"), (save("The wifi password is hunter2")[1], "call-1")]
    assert [m.summary for m in memory.fake.stored] == [TEXT]
    assert held_calls(result) == [("store_memory", "call-1")]


def test_a_call_not_filled_in_as_the_tool_takes_it_is_held_without_asking_the_developers_function(
    memory: Watched, clock: Clock
) -> None:
    asked: list[str] = []

    def never(ctx: RunContextWrapper[Any], arguments: dict[str, Any], call_id: str) -> bool:
        asked.append(call_id)
        return False

    tools = memory_tools(client=memory.client, needs_approval=never)
    result = run(agent(tools, ("store_memory", {"summary": TEXT})), "hi")
    assert asked == []
    assert held_calls(result) == [("store_memory", "call-0")]
    assert memory.writes == []
