# SPDX-License-Identifier: Apache-2.0
"""`knoggin.pydantic_ai` against the real Pydantic AI: an `Agent` with a scripted `FunctionModel` and the fake Knoggin.

Approval is Pydantic AI's own (`requires_approval`, `DeferredToolRequests`), and the clock of `knoggin._pending`
is moved by the tests.
"""

from __future__ import annotations

import asyncio
import json
import logging
import subprocess
import sys
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from types import SimpleNamespace
from typing import Any

import pytest
from pydantic_ai import Agent, RunContext
from pydantic_ai.messages import (
    ModelMessage,
    ModelMessagesTypeAdapter,
    ModelRequest,
    ModelResponse,
    ModelResponsePart,
    TextPart,
    ToolCallPart,
    ToolReturnPart,
    UserPromptPart,
)
from pydantic_ai.models.function import AgentInfo, FunctionModel
from pydantic_ai.tools import DeferredToolRequests, DeferredToolResults, ToolApproved, ToolDenied

import knoggin
from knoggin import _pending, _tools
from knoggin._fake import FakeServer
from knoggin.errors import ConfigurationError
from knoggin.pydantic_ai import KnogginCapability, NotesPart, _requested_at, recalled
from knoggin.testing import FakeMemory, fake

TEXT = "Maya is vegetarian"
T0 = datetime(2026, 11, 29, 12, 0, tzinfo=UTC)
ASK = "Remember that Maya is vegetarian"


@dataclass
class Deps:
    user_id: str | None = None


class Script:
    """A scripted model: it answers with the given response parts in turn, then with "Done.", and keeps the
    tool names it was offered and the messages it was shown."""

    def __init__(self, *calls: list[ModelResponsePart]) -> None:
        self.calls = list(calls)
        self.offered: list[list[str]] = []
        self.shown: list[list[ModelMessage]] = []
        self.model = FunctionModel(self._answer)

    def _answer(self, messages: list[ModelMessage], info: AgentInfo) -> ModelResponse:
        self.offered.append([t.name for t in info.function_tools])
        self.shown.append(list(messages))
        if self.calls:
            return ModelResponse(parts=self.calls.pop(0), timestamp=_pending._now())
        return ModelResponse(parts=[TextPart("Done.")], timestamp=_pending._now())


def call(name: str, call_id: str = "call-1", **args: Any) -> list[ModelResponsePart]:
    return [ToolCallPart(name, args, tool_call_id=call_id)]


def saving(summary: str = TEXT) -> Script:
    """A model that saves one memory, then answers."""
    return Script(call("store_memory", summary=summary))


def agent(script: Script, *caps: KnogginCapability, **kwargs: Any) -> Agent[Any, Any]:
    return Agent(script.model, capabilities=list(caps), deps_type=Deps, **kwargs)


def held(memory: FakeMemory, script: Script, **options: Any) -> Agent[Any, Any]:
    """An agent whose `store_memory` waits for Pydantic AI's own approval."""
    cap = KnogginCapability(client=memory.async_client, requires_approval=True, **options)
    return agent(script, cap, output_type=[str, DeferredToolRequests])


def run(kind: str, a: Agent[Any, Any], prompt: str | None = ASK, **kwargs: Any) -> Any:
    if kind == "sync":
        return a.run_sync(prompt, **kwargs)
    return asyncio.run(a.run(prompt, **kwargs))


def tool_returns(result: Any) -> list[str]:
    return [
        str(p.content)
        for m in result.all_messages()
        if isinstance(m, ModelRequest)
        for p in m.parts
        if isinstance(p, ToolReturnPart)
    ]


def resume(kind: str, a: Agent[Any, Any], paused: Any, approval: Any = None) -> Any:
    (c,) = paused.output.approvals
    results = DeferredToolResults(approvals={c.tool_call_id: ToolApproved() if approval is None else approval})
    return run(kind, a, None, message_history=paused.all_messages(), deferred_tool_results=results)


class Clock:
    now = T0


@pytest.fixture
def clock(monkeypatch: pytest.MonkeyPatch) -> Clock:
    c = Clock()
    monkeypatch.setattr(_pending, "_now", lambda: c.now)
    return c


@pytest.fixture
def memory() -> Iterator[FakeMemory]:
    with fake() as m:
        yield m


@pytest.fixture
def writes(monkeypatch: pytest.MonkeyPatch) -> list[str]:
    """Every request that could change the fake: anything but a read."""
    seen: list[str] = []
    route = FakeServer.route

    def recording(self: FakeServer, request: Any, headers: dict[str, str]) -> Any:
        if request.method != "GET" and request.url.path != "/v1/recall":
            seen.append(f"{request.method} {request.url.path}")
        return route(self, request, headers)

    monkeypatch.setattr(FakeServer, "route", recording)
    return seen


# --- The checks of every adapter ----------------------------------------------------------------------


def test_the_two_tools_have_the_shared_names_and_docstrings() -> None:
    toolset = KnogginCapability().get_toolset()
    assert toolset.id == "knoggin" and KnogginCapability().id == "knoggin"
    recall, store = toolset.tools["recall_memories"], toolset.tools["store_memory"]
    assert list(toolset.tools) == ["recall_memories", "store_memory"]
    assert recall.description == _tools.RECALL_DOC.split("\n")[0]
    assert store.description == _tools.STORE_DOC.split("\n")[0]
    for tool, doc in ((recall, _tools.RECALL_DOC), (store, _tools.STORE_DOC)):
        for name, field in tool.function_schema.json_schema["properties"].items():
            assert f"    {name}: {field['description']}\n" in doc
    assert list(store.function_schema.json_schema["properties"]) == ["summary", "full_text", "tags", "entities"]
    assert not recall.requires_approval and not store.requires_approval


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_the_printed_one_liner_runs_and_a_save_is_made_at_once(kind: str, memory: FakeMemory) -> None:
    script = saving()
    result = run(kind, agent(script, KnogginCapability(client=memory.async_client)))
    assert result.output == "Done."  # the run did not pause
    assert [m.summary for m in memory.stored] == [TEXT]
    assert tool_returns(result) == ["Saved."]
    assert script.offered[0] == ["recall_memories", "store_memory"]
    instructions = [m.instructions for m in script.shown[0] if isinstance(m, ModelRequest)]
    assert instructions == [_tools.INSTRUCTIONS]  # the instruction text, in the instructions: never in a memory


def test_without_a_client_the_default_client_is_used(memory: FakeMemory) -> None:
    agent(saving(), KnogginCapability()).run_sync(ASK)
    assert [m.summary for m in memory.stored] == [TEXT]


def test_a_wrong_environment_is_one_error_line_and_the_run_goes_on(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    # The key rule holds for the adapter's own client: a key over plain http is refused.
    monkeypatch.setenv("KNOGGIN_BASE_URL", "http://memory.example.com")
    monkeypatch.setenv("KNOGGIN_API_KEY", "kn_test_key")
    script = saving()
    with caplog.at_level(logging.WARNING, logger="knoggin"):
        result = agent(script, KnogginCapability()).run_sync(ASK)
    assert tool_returns(result) == [_tools.UNAVAILABLE]
    assert result.output == "Done."
    assert [r.levelno for r in caplog.records] == [logging.ERROR]


def test_save_false_offers_the_model_no_save_tool(memory: FakeMemory) -> None:
    script = Script()
    agent(script, KnogginCapability(client=memory.async_client, save=False)).run_sync("Hello")
    assert script.offered == [["recall_memories"]]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_the_user_comes_from_the_run_and_never_from_the_model(kind: str, memory: FakeMemory, writes: list[str]) -> None:
    for tool in KnogginCapability().get_toolset().tools.values():
        assert not {"user", "namespace", "ctx"} & set(tool.function_schema.json_schema["properties"])
    whose = KnogginCapability(client=memory.async_client, user=lambda ctx: ctx.deps.user_id)
    run(kind, agent(saving(), whose), deps=Deps("maya"))
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", TEXT)]
    # A model that names a user is not heard: the tool takes no such argument, so Pydantic AI refuses the call.
    writes.clear()
    run(kind, agent(Script(call("store_memory", summary=TEXT, user="other")), whose), deps=Deps("maya"))
    assert [m.namespace for m in memory.stored] == ["u-maya"] and writes == []
    # No user means no memory: no request at all.
    writes.clear()
    recalling = Script(call("recall_memories", query="Maya"), call("store_memory", "call-2", summary=TEXT))
    result = run(kind, agent(recalling, whose), deps=Deps(None))
    assert tool_returns(result) == [_tools.NO_IDENTITY, _tools.NO_IDENTITY]
    assert writes == [] and len(memory.stored) == 1 and memory.recalls == []


def test_a_namespace_function_picks_the_namespace_and_beats_an_open_scope(memory: FakeMemory) -> None:
    memory.seed("team note", namespace="team")
    by_team = KnogginCapability(client=memory.async_client, namespace=lambda ctx: ctx.deps.user_id)
    with knoggin.scope(user="maya") as s:
        agent(saving(), by_team).run_sync(ASK, deps=Deps("team"))
    assert [(m.namespace, m.summary) for m in memory.stored] == [("team", TEXT)]
    assert [m.namespace for m in s.stored] == ["team"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_failing_recall_or_a_read_only_key_never_fails_the_run(kind: str, caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    with fake() as memory:
        memory.fail_next("permission_denied", reason="account_removed")  # a refused key, never retried
        script = Script(call("recall_memories", query="Maya"))
        result = run(kind, agent(script, KnogginCapability(client=memory.async_client)))
        assert tool_returns(result) == [_tools.UNAVAILABLE] and result.output == "Done."
    with fake(read_only=True) as memory:
        result = run(kind, agent(saving(), KnogginCapability(client=memory.async_client)))
        assert tool_returns(result) == [_tools.READ_ONLY]
        assert result.output == "Done." and memory.stored == []
    assert [r.levelname for r in caplog.records] == ["ERROR", "WARNING"]
    assert all(TEXT not in r.getMessage() for r in caplog.records)


def test_a_failing_user_function_is_an_error_every_time_and_the_run_goes_on(
    memory: FakeMemory, caplog: pytest.LogCaptureFixture
) -> None:
    broken = KnogginCapability(client=memory.async_client, user=lambda ctx: ctx.deps.missing)
    for _ in range(2):
        result = agent(saving(), broken).run_sync(ASK, deps=Deps("maya"))
        assert tool_returns(result) == [_tools.UNAVAILABLE]
    assert [r.levelname for r in caplog.records] == ["ERROR", "ERROR"]
    assert memory.stored == []


@pytest.mark.parametrize(
    "options",
    [
        {"user": "maya", "namespace": "team"},
        {"user": ""},
        {"namespace": 3},
        {"limit": 0},
        {"limit": 101},
        {"save": "yes"},
        {"inject": 1},
        {"requires_approval": "yes"},
        {"ingest": 3},
        {"ingest": ""},
        {"client": "https://memory.example.com"},
        {"pending_timeout": 59},
        {"pending_timeout": 86_401},
    ],
)
def test_a_wrong_option_fails_when_the_capability_is_made(options: dict[str, Any]) -> None:
    with pytest.raises(ConfigurationError):
        KnogginCapability(**options)


def test_a_client_of_one_end_user_takes_no_other(memory: FakeMemory) -> None:
    with pytest.raises(ConfigurationError, match="one end user"):
        KnogginCapability(client=memory.async_client.for_user("maya"), user="bob")
    assert KnogginCapability(client=memory.async_client.for_user("maya"), pending_timeout=60).limit == 5


def test_a_sync_client_serves_the_async_tools(memory: FakeMemory) -> None:
    agent(saving(), KnogginCapability(client=memory.client)).run_sync(ASK)
    assert [m.summary for m in memory.stored] == [TEXT]


# --- What the recall tool and `inject` show -----------------------------------------------------------------


def test_the_recall_tool_keeps_what_it_found_in_the_return_parts_metadata(memory: FakeMemory) -> None:
    seeded = memory.seed(TEXT)
    script = Script(
        call("recall_memories", query="Is Maya vegetarian?"), call("recall_memories", "call-2", query="Maya")
    )
    result = agent(script, KnogginCapability(client=memory.async_client)).run_sync("What does Maya eat?")
    returns = [
        p
        for m in result.all_messages()
        if isinstance(m, ModelRequest)
        for p in m.parts
        if isinstance(p, ToolReturnPart)
    ]
    assert isinstance(returns[0].metadata, knoggin.Recalled) and returns[0].metadata.ids == [seeded.id]
    assert returns[0].content == returns[0].metadata.as_prompt()  # the model saw the notes, not the metadata
    assert recalled(result).ids == [seeded.id]  # each memory once
    assert recalled(result.all_messages()).ids == [seeded.id]
    # Read back from a serialised history, where the metadata comes back as its fields.
    again = ModelMessagesTypeAdapter.validate_json(ModelMessagesTypeAdapter.dump_json(result.all_messages()))
    assert recalled(again).ids == [seeded.id]
    assert recalled([]) == knoggin.Recalled()


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_inject_adds_the_notes_to_the_users_turn_once_per_turn(kind: str, memory: FakeMemory) -> None:
    seeded = memory.seed(TEXT)
    script = saving("Maya eats no meat")
    a = agent(script, KnogginCapability(client=memory.async_client, inject=True))
    first = run(kind, a, "What is Maya vegetarian about?")
    one, two = script.shown  # the model ran twice in the turn: the notes were added once

    def sent(shown: list[ModelMessage]) -> int:
        """How many notes blocks the model was shown, in the user channel."""
        return sum(repr(m).count("<memories source") for m in shown if isinstance(m, ModelRequest))

    assert (sent(one), sent(two)) == (1, 1)
    # The history holds one part for the turn, with the `Recalled` in its metadata.
    (block,) = [
        p for m in first.all_messages() if isinstance(m, ModelRequest) for p in m.parts if isinstance(p, NotesPart)
    ]
    assert "Maya is vegetarian" in block.content and "<memories" in block.content
    assert block.metadata is not None and block.metadata["knoggin"].ids == [seeded.id]
    assert all(
        "<memories" not in (m.instructions or "") for m in two if isinstance(m, ModelRequest)
    )  # not the system text
    assert memory.client.memories.get(seeded.id, record_access=False).access_count == 0  # recall is not use
    assert recalled(first).ids == [seeded.id]
    # The next turn gets notes of its own; the earlier turn keeps the one block it had.
    script.calls.append(call("store_memory", "call-2", summary="x"))
    run(kind, a, "And Maya again?", message_history=first.all_messages())
    assert sent(script.shown[-1]) == 2


def test_inject_recalls_once_for_a_run_of_many_requests_even_when_nothing_is_found(memory: FakeMemory) -> None:
    memory.seed("The office is in Lisbon")
    script = Script(call("recall_memories", "c1", query="x"), call("recall_memories", "c2", query="y"))
    agent(script, KnogginCapability(client=memory.async_client, inject=True)).run_sync("Weather tomorrow?")
    assert len(script.shown) == 3
    assert len(memory.recalls) == 3  # the two tool recalls and one injected recall, not one per model request


def test_inject_leaves_the_turn_alone_when_nothing_is_found_or_it_is_off(memory: FakeMemory) -> None:
    memory.seed(TEXT)
    script = Script()
    agent(script, KnogginCapability(client=memory.async_client, inject=True)).run_sync("Weather tomorrow?")
    agent(script, KnogginCapability(client=memory.async_client)).run_sync("Is Maya vegetarian?")
    assert [
        p
        for shown in script.shown
        for m in shown
        if isinstance(m, ModelRequest)
        for p in m.parts
        if isinstance(p, NotesPart)
    ] == []


def test_inject_with_no_user_or_an_outage_goes_on_without_notes(
    memory: FakeMemory, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    memory.seed(TEXT)
    whose = KnogginCapability(client=memory.async_client, user=lambda ctx: ctx.deps.user_id, inject=True)
    script = Script()
    agent(script, whose).run_sync("Is Maya vegetarian?", deps=Deps(None))
    memory.fail_next("rate_limited")  # automatic recall is never retried
    agent(script, whose).run_sync("Is Maya vegetarian?", deps=Deps("maya"))
    assert [
        type(p).__name__ for shown in script.shown for m in shown if isinstance(m, ModelRequest) for p in m.parts
    ] == ["UserPromptPart"] * 2
    assert memory.recalls == []
    assert [r.levelname for r in caplog.records] == ["DEBUG", "WARNING"]


# --- `ingest`: each finished run's new turn, saved at once ---------------------------------------------------


def extracted(*summaries: str) -> str:
    """An extraction model's answer that adds each summary as a memory."""
    memories: list[dict[str, Any]] = [
        {"summary": s, "full_text": None, "entities": [], "tags": [], "replaces": None} for s in summaries
    ]
    return json.dumps({"memories": memories})


def extractor(kind: str, answer: str) -> tuple[list[list[dict[str, str]]], Callable[..., Any]]:
    """An extraction model, plain or async to match the run, and the conversation it was shown each time."""
    shown: list[list[dict[str, str]]] = []

    def model(messages: list[dict[str, str]]) -> str:
        shown.append(json.loads(messages[-1]["content"])["conversation"])
        return answer

    async def amodel(messages: list[dict[str, str]]) -> str:
        return model(messages)

    return shown, model if kind == "sync" else amodel


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_ingest_saves_each_finished_runs_new_turn_after_the_run(kind: str, memory: FakeMemory) -> None:
    shown, model = extractor(kind, extracted("Maya flies on Fridays"))
    script = Script(call("store_memory", summary=TEXT), [TextPart("Done.")], [TextPart("Booked.")])
    a = agent(script, KnogginCapability(client=memory.async_client, user="maya", ingest=model))
    first = run(kind, a, "Maya is vegetarian and flies on Fridays")
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", TEXT), ("u-maya", "Maya flies on Fridays")]
    run(kind, a, "Book Maya a seat", message_history=first.all_messages())
    # Each run sends its own turn once: the user's message and the model's answers, without tool calls.
    assert shown == [
        [
            {"role": "user", "content": "Maya is vegetarian and flies on Fridays"},
            {"role": "assistant", "content": "Done."},
        ],
        [{"role": "user", "content": "Book Maya a seat"}, {"role": "assistant", "content": "Booked."}],
    ]
    assert len(memory.stored) == 3


def test_ingest_waits_for_the_run_that_is_not_paused(memory: FakeMemory, clock: Clock) -> None:
    shown, model = extractor("sync", extracted("Maya flies on Fridays"))
    a = held(memory, saving(), ingest=model)
    paused = a.run_sync(ASK)
    assert shown == [] and memory.stored == []  # a run that ends for approvals has no turn to keep yet
    resume("sync", a, paused)
    assert [m.summary for m in memory.stored] == [TEXT, "Maya flies on Fridays"] and len(shown) == 1


def test_ingest_saves_in_the_capabilitys_namespace_inside_an_open_scope(memory: FakeMemory) -> None:
    memory.seed("team note", namespace="team")
    _, model = extractor("sync", extracted("Maya flies on Fridays"))
    by_team = KnogginCapability(client=memory.async_client, namespace=lambda ctx: ctx.deps.user_id, ingest=model)
    with knoggin.scope(user="maya") as s:
        agent(Script(), by_team).run_sync("Hi", deps=Deps("team"))
    assert [(m.namespace, m.summary) for m in memory.stored] == [("team", "Maya flies on Fridays")]
    assert [m.namespace for m in s.stored] == ["team"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_ingest_with_a_read_only_key_stops_calling_its_model_after_one_warning(
    kind: str, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.WARNING, "knoggin")
    shown, model = extractor(kind, extracted("Maya flies on Fridays"))
    with fake(read_only=True) as memory:
        a = agent(Script(), KnogginCapability(client=memory.async_client, ingest=model))
        for _ in range(3):
            assert run(kind, a, "Hi").output == "Done."
        assert memory.stored == []
    assert len(shown) == 1
    assert [r.levelname for r in caplog.records] == ["WARNING"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_ingest_with_no_user_does_nothing(
    kind: str, memory: FakeMemory, writes: list[str], caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    shown, model = extractor(kind, extracted("Maya flies on Fridays"))
    whose = KnogginCapability(client=memory.async_client, user=lambda ctx: ctx.deps.user_id, ingest=model)
    result = run(kind, agent(Script(), whose), "Hi", deps=Deps(None))
    assert result.output == "Done."
    assert shown == [] and writes == [] and memory.recalls == []
    assert [r.levelname for r in caplog.records] == ["DEBUG"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_failing_ingest_is_logged_and_the_run_stands(
    kind: str, memory: FakeMemory, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    shown, model = extractor(kind, f"not the JSON: {TEXT}")
    a = agent(Script(), KnogginCapability(client=memory.async_client, ingest=model))
    assert run(kind, a, "Hi").output == "Done."
    assert len(shown) == 2  # asked once more, then given up
    memory.fail_next("unavailable")  # the recall before the model call; automatic memory is never retried
    assert run(kind, a, "Hi").output == "Done."
    assert len(shown) == 2 and memory.stored == []
    assert [r.levelname for r in caplog.records] == ["ERROR", "WARNING"]
    assert all(TEXT not in r.getMessage() for r in caplog.records)


# --- Approval: Pydantic AI's own, and the time limit ----------------------------------------------------------


def test_requires_approval_goes_onto_the_save_tool_only() -> None:
    tools = KnogginCapability(requires_approval=True).get_toolset().tools
    assert tools["store_memory"].requires_approval and not tools["recall_memories"].requires_approval


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_held_save_sends_nothing_until_it_is_approved_in_time(
    kind: str, memory: FakeMemory, clock: Clock, writes: list[str]
) -> None:
    a = held(memory, saving())
    paused = run(kind, a)
    assert isinstance(paused.output, DeferredToolRequests) and memory.stored == [] and writes == []
    assert [c.tool_name for c in paused.output.approvals] == ["store_memory"]
    clock.now += timedelta(minutes=59)
    result = resume(kind, a, paused)
    assert [m.summary for m in memory.stored] == [TEXT]
    assert "Saved." in tool_returns(result)


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_denied_save_sends_nothing(kind: str, memory: FakeMemory, writes: list[str]) -> None:
    a = held(memory, saving())
    result = resume(kind, a, run(kind, a), ToolDenied("Not that."))
    assert result.output == "Done." and memory.stored == [] and writes == []


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_an_approval_after_the_limit_saves_nothing(
    kind: str, memory: FakeMemory, clock: Clock, writes: list[str], caplog: pytest.LogCaptureFixture
) -> None:
    a = held(memory, saving(), pending_timeout=900)
    paused = run(kind, a)
    clock.now += timedelta(seconds=901)
    caplog.set_level(logging.DEBUG, "knoggin")
    result = resume(kind, a, paused)
    assert _tools.TOO_LATE in tool_returns(result)
    assert memory.stored == [] and writes == []
    (line,) = caplog.records
    assert line.levelname == "WARNING" and "901" in line.getMessage() and "900" in line.getMessage()
    assert TEXT not in line.getMessage()


@pytest.mark.parametrize(("wait", "saved"), [(timedelta(minutes=59), [TEXT]), (timedelta(hours=1, seconds=1), [])])
def test_the_default_limit_is_one_hour(memory: FakeMemory, clock: Clock, wait: timedelta, saved: list[str]) -> None:
    a = held(memory, saving())
    paused = a.run_sync(ASK)
    clock.now += wait
    resume("sync", a, paused)
    assert [m.summary for m in memory.stored] == saved


def test_the_time_travels_with_the_message_history_to_a_new_agent(memory: FakeMemory, clock: Clock) -> None:
    paused = held(memory, saving()).run_sync(ASK)
    # The paused run's history, serialised and read back, is resumed by a new agent with a new capability.
    history = ModelMessagesTypeAdapter.validate_json(ModelMessagesTypeAdapter.dump_json(paused.all_messages()))
    (c,) = paused.output.approvals
    clock.now += timedelta(hours=1, seconds=1)
    result = held(memory, Script()).run_sync(
        None,
        message_history=history,
        deferred_tool_results=DeferredToolResults(approvals={c.tool_call_id: ToolApproved()}),
    )
    assert _tools.TOO_LATE in tool_returns(result)
    assert memory.stored == []


def test_the_limit_holds_for_the_developers_own_approval_toolset_too(memory: FakeMemory, clock: Clock) -> None:
    cap = KnogginCapability(client=memory.async_client)
    script = saving()
    a = Agent(script.model, toolsets=[cap.get_toolset().approval_required()], output_type=[str, DeferredToolRequests])
    paused = a.run_sync(ASK)
    assert isinstance(paused.output, DeferredToolRequests) and memory.stored == []
    clock.now += timedelta(hours=2)
    (c,) = paused.output.approvals
    result = a.run_sync(
        None,
        message_history=paused.all_messages(),
        deferred_tool_results=DeferredToolResults(approvals={c.tool_call_id: ToolApproved()}),
    )
    assert _tools.TOO_LATE in tool_returns(result) and memory.stored == []


def test_an_unknown_age_is_not_too_late(clock: Clock) -> None:
    # A history that does not hold the call (or a naive time) gives no age, which is never too late.
    stub: Any = SimpleNamespace(messages=[], tool_call_id="call-1")
    assert _requested_at(stub) is None
    naive = ModelResponse(parts=call("store_memory"), timestamp=datetime(2026, 11, 29, 12, 0))
    stub.messages = [ModelRequest(parts=[UserPromptPart("x")]), naive]
    assert _requested_at(stub) == T0  # a naive time is read as UTC
    stub.messages = []
    clock.now += timedelta(days=2)
    assert _pending.too_late(_requested_at(stub), 3600) is False


def test_a_called_tool_reads_its_time_from_the_model_response() -> None:
    seen: list[datetime | None] = []

    def spy(ctx: RunContext[Any]) -> str:
        seen.append(_requested_at(ctx))
        return "x"

    script = Script(call("spy"))
    Agent(script.model, tools=[spy]).run_sync(ASK)
    assert seen and seen[0] is not None and abs((seen[0] - datetime.now(UTC)).total_seconds()) < 60


CHILD = """
import json, sys
from pydantic_ai import Agent
from pydantic_ai.messages import ModelMessagesTypeAdapter, ModelRequest, ModelResponse, TextPart, ToolReturnPart
from pydantic_ai.models.function import FunctionModel
from pydantic_ai.tools import DeferredToolRequests, DeferredToolResults, ToolApproved
from knoggin.pydantic_ai import KnogginCapability
from knoggin.testing import fake

history = ModelMessagesTypeAdapter.validate_json(open(sys.argv[1], "rb").read())
with fake() as m:
    cap = KnogginCapability(client=m.async_client, requires_approval=True)
    a = Agent(
        FunctionModel(lambda msgs, info: ModelResponse(parts=[TextPart("Done.")])),
        capabilities=[cap],
        output_type=[str, DeferredToolRequests],
    )
    r = a.run_sync(
        None,
        message_history=history,
        deferred_tool_results=DeferredToolResults(approvals={sys.argv[2]: ToolApproved()}),
    )
    returns = [str(p.content) for x in r.all_messages() if isinstance(x, ModelRequest)
               for p in x.parts if isinstance(p, ToolReturnPart)]
    print(json.dumps({"stored": [x.summary for x in m.stored], "returns": returns}))
"""


@pytest.mark.parametrize(("age", "saved"), [(timedelta(hours=2), False), (timedelta(minutes=1), True)])
def test_a_paused_run_resumed_in_another_process_keeps_the_limit(
    memory: FakeMemory, clock: Clock, tmp_path: Any, age: timedelta, saved: bool
) -> None:
    clock.now = datetime.now(UTC) - age
    paused = held(memory, saving()).run_sync(ASK)
    (c,) = paused.output.approvals
    path = tmp_path / "history.json"
    path.write_bytes(ModelMessagesTypeAdapter.dump_json(paused.all_messages()))
    out = subprocess.run(
        [sys.executable, "-c", CHILD, str(path), c.tool_call_id], capture_output=True, text=True, check=True
    )
    done = json.loads(out.stdout)
    assert done["stored"] == ([TEXT] if saved else [])
    assert done["returns"] == [_tools.SAVED if saved else _tools.TOO_LATE]
    assert memory.stored == []  # the first process saved nothing
