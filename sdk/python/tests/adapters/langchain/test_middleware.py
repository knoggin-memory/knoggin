# SPDX-License-Identifier: Apache-2.0
"""`knoggin.langchain` against the real LangChain: `create_agent` with a scripted chat model and the fake Knoggin.

The model is LangChain's own fake chat model, answering with the given messages in turn. Approval is
LangChain's own `HumanInTheLoopMiddleware` with an `InMemorySaver`, and the clock of `knoggin._pending` is
moved by the tests.
"""

from __future__ import annotations

import asyncio
import json
import logging
import pickle
from collections.abc import Iterator, Sequence
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from typing import Any

import pytest
from langchain.agents import create_agent  # pyright: ignore[reportUnknownVariableType]  # its checkpointer type is generic
from langchain.agents.middleware import AgentMiddleware, HumanInTheLoopMiddleware
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage, BaseMessage, HumanMessage, ToolMessage
from langchain_core.outputs import ChatResult
from langchain_core.tools import BaseTool
from langgraph.checkpoint.memory import InMemorySaver
from langgraph.graph import END, START, MessagesState, StateGraph  # pyright: ignore[reportMissingTypeStubs]
from langgraph.prebuilt import ToolNode
from langgraph.types import Command
from pydantic import Field

import knoggin
from knoggin import Client, _pending, _render, _tools
from knoggin._fake import FakeServer
from knoggin.errors import ConfigurationError
from knoggin.langchain import STAMP, KnogginMiddleware, memory_tools, recalled
from knoggin.testing import FakeMemory, fake

TEXT = "Maya is vegetarian"
T0 = datetime(2026, 11, 29, 12, 0, tzinfo=UTC)
THREAD = {"configurable": {"thread_id": "t"}}


class Scripted(FakeMessagesListChatModel):
    """LangChain's fake chat model, made to take tools: it keeps the tool names and the messages it was given."""

    offered: list[list[str]] = Field(default_factory=lambda: [])
    shown: list[list[BaseMessage]] = Field(default_factory=lambda: [])

    def bind_tools(self, tools: Sequence[Any], *, tool_choice: str | None = None, **kwargs: Any) -> Any:
        self.offered.append([t.name for t in tools if isinstance(t, BaseTool)])
        return self

    def _generate(self, messages: list[BaseMessage], *args: Any, **kwargs: Any) -> ChatResult:
        self.shown.append(list(messages))
        return super()._generate(messages, *args, **kwargs)


@dataclass
class Context:
    user_id: str | None = None


def arguments(tool: BaseTool) -> dict[str, Any]:
    """The arguments a model is offered for a tool, by name."""
    schema: Any = tool.tool_call_schema
    properties: dict[str, Any] = schema.model_json_schema()["properties"]
    return properties


def calls(name: str, call_id: str = "call-1", **args: Any) -> AIMessage:
    return AIMessage("", tool_calls=[{"name": name, "args": args, "id": call_id}])


def saving(summary: str = TEXT) -> Scripted:
    """A model that saves one memory, then answers."""
    return Scripted(responses=[calls("store_memory", summary=summary), AIMessage("Done.")])


def ask(text: str = "Remember that Maya is vegetarian") -> dict[str, Any]:
    return {"messages": [HumanMessage(text)]}


def run(kind: str, agent: Any, payload: Any, **kwargs: Any) -> Any:
    return agent.invoke(payload, **kwargs) if kind == "sync" else asyncio.run(agent.ainvoke(payload, **kwargs))


def agent(model: Scripted, *middleware: AgentMiddleware[Any, Any, Any], **kwargs: Any) -> Any:
    return create_agent(model, middleware=list(middleware), context_schema=Context, **kwargs)


def held(memory: FakeMemory, **options: Any) -> list[AgentMiddleware[Any, Any, Any]]:
    """The Knoggin middleware and LangChain's own approval of `store_memory`."""
    return [
        KnogginMiddleware(client=memory.client, **options),
        HumanInTheLoopMiddleware(interrupt_on={"store_memory": True}),
    ]


def tool_messages(result: dict[str, Any]) -> list[ToolMessage]:
    return [m for m in result["messages"] if isinstance(m, ToolMessage)]


def approve(kind: str, a: Any, decision: dict[str, Any] | None = None) -> dict[str, Any]:
    out: dict[str, Any] = run(kind, a, Command(resume={"decisions": [decision or {"type": "approve"}]}), config=THREAD)
    return out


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


# --- The checks of every adapter --------------------------------------------------------------------


def test_the_two_tools_have_the_shared_names_and_docstrings() -> None:
    recall, store = KnogginMiddleware().tools
    assert (recall.name, store.name) == ("recall_memories", "store_memory")
    assert recall.description == _tools.RECALL_DOC.split("\n")[0]
    assert store.description == _tools.STORE_DOC.split("\n")[0]
    for tool, doc in ((recall, _tools.RECALL_DOC), (store, _tools.STORE_DOC)):
        for name, field in arguments(tool).items():
            assert f"    {name}: {field['description']}\n" in doc
    assert list(arguments(store)) == ["summary", "full_text", "tags", "entities"]
    assert [t.name for t in memory_tools()] == ["recall_memories", "store_memory"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_by_default_a_save_is_made_at_once_and_the_run_does_not_pause(
    kind: str, memory: FakeMemory, clock: Clock
) -> None:
    model = saving()
    result = run(kind, agent(model, KnogginMiddleware(client=memory.client)), ask())
    assert "__interrupt__" not in result
    assert [m.summary for m in memory.stored] == [TEXT]
    assert [m.content for m in tool_messages(result)] == ["Saved."]
    assert result["messages"][-1].content == "Done."
    assert model.offered[0] == ["recall_memories", "store_memory"]
    # The instruction text follows the system message; the model's save call carries its time.
    assert model.shown[0][0].type == "system" and str(model.shown[0][0].content).endswith(_tools.INSTRUCTIONS)
    assert result["messages"][1].additional_kwargs[STAMP] == T0.isoformat()


def test_the_instruction_text_follows_the_developers_own_system_prompt(memory: FakeMemory) -> None:
    model = Scripted(responses=[AIMessage("Hello.")])
    agent(model, KnogginMiddleware(client=memory.client), system_prompt="Be brief.").invoke(ask())
    assert model.shown[0][0].content == f"Be brief.\n\n{_tools.INSTRUCTIONS}"


def test_save_false_offers_the_model_no_save_tool(memory: FakeMemory) -> None:
    model = Scripted(responses=[AIMessage("Hello.")])
    agent(model, KnogginMiddleware(client=memory.client, save=False)).invoke(ask())
    assert model.offered == [["recall_memories"]]
    assert [t.name for t in memory_tools(save=False)] == ["recall_memories"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_the_user_comes_from_the_run_and_never_from_the_model(kind: str, memory: FakeMemory, writes: list[str]) -> None:
    for tool in KnogginMiddleware().tools:
        assert not {"user", "namespace", "runtime"} & set(arguments(tool))
    whose = KnogginMiddleware(client=memory.client, user=lambda rt: rt.context.user_id)
    run(kind, agent(saving(), whose), ask(), context=Context("maya"))
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", TEXT)]
    # A model that names a user is not heard: the tool takes no such argument.
    model = Scripted(responses=[calls("store_memory", summary=TEXT, user="other"), AIMessage("Done.")])
    run(kind, agent(model, whose), ask(), context=Context("maya"))
    assert [m.namespace for m in memory.stored] == ["u-maya", "u-maya"]
    # No user means no memory: no request at all.
    writes.clear()
    recalling = Scripted(
        responses=[
            calls("recall_memories", query="Maya"),
            calls("store_memory", "call-2", summary=TEXT),
            AIMessage("Done."),
        ]
    )
    result = run(kind, agent(recalling, whose), ask(), context=Context(None))
    assert [m.content for m in tool_messages(result)] == [_tools.NO_IDENTITY, _tools.NO_IDENTITY]
    assert writes == [] and len(memory.stored) == 2 and memory.recalls == []


def test_a_namespace_function_picks_the_namespace_and_beats_an_open_scope(memory: FakeMemory) -> None:
    memory.seed("team note", namespace="team")
    by_team = KnogginMiddleware(client=memory.client, namespace=lambda rt: rt.context.user_id)
    with knoggin.scope(user="maya") as s:
        agent(saving(), by_team).invoke(ask(), context=Context("team"))
    assert [(m.namespace, m.summary) for m in memory.stored] == [("team", TEXT)]
    assert [m.namespace for m in s.stored] == ["team"]


def test_sync_tools_run_inside_the_callers_scope(memory: FakeMemory) -> None:
    with knoggin.scope(user="maya") as s:
        agent(saving(), KnogginMiddleware(client=memory.client)).invoke(ask())
    assert [m.namespace for m in s.stored] == ["u-maya"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_failing_recall_or_a_read_only_key_never_fails_the_run(kind: str, caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    with fake() as memory:
        memory.fail_next("permission_denied", reason="account_removed")  # a refused key, never retried
        model = Scripted(responses=[calls("recall_memories", query="Maya"), AIMessage("Done.")])
        result = run(kind, agent(model, KnogginMiddleware(client=memory.client)), ask())
        assert [m.content for m in tool_messages(result)] == [_tools.UNAVAILABLE]
        assert result["messages"][-1].content == "Done."
    with fake(read_only=True) as memory:
        result = run(kind, agent(saving(), KnogginMiddleware(client=memory.client)), ask())
        assert [m.content for m in tool_messages(result)] == [_tools.READ_ONLY]
        assert result["messages"][-1].content == "Done." and memory.stored == []
    assert [r.levelname for r in caplog.records] == ["ERROR", "WARNING"]
    assert all(TEXT not in r.getMessage() for r in caplog.records)


def test_a_failing_user_function_is_an_error_every_time_and_the_run_goes_on(
    memory: FakeMemory, caplog: pytest.LogCaptureFixture
) -> None:
    broken = KnogginMiddleware(client=memory.client, user=lambda rt: rt.context.missing)
    for _ in range(2):
        result = agent(saving(), broken).invoke(ask(), context=Context("maya"))
        assert [m.content for m in tool_messages(result)] == [_tools.UNAVAILABLE]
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
        {"ingest": 3},
        {"ingest": ""},
        {"client": "https://memory.example.com"},
        {"pending_timeout": 59},
        {"pending_timeout": 86_401},
    ],
)
def test_a_wrong_option_fails_when_the_middleware_is_made(options: dict[str, Any]) -> None:
    with pytest.raises(ConfigurationError):
        KnogginMiddleware(**options)


def test_a_client_of_one_end_user_takes_no_other(memory: FakeMemory) -> None:
    with pytest.raises(ConfigurationError, match="one end user"):
        KnogginMiddleware(client=memory.client.for_user("maya"), user="bob")
    with pytest.raises(ConfigurationError, match="one end user"):
        memory_tools(client=memory.client.for_user("maya"), namespace="team")
    assert len(KnogginMiddleware(client=memory.client.for_user("maya"), pending_timeout=60).tools) == 2


# --- What the recall tool and `inject` show -----------------------------------------------------------


def test_the_recall_tool_keeps_what_it_found_as_the_tool_messages_artifact(memory: FakeMemory) -> None:
    seeded = memory.seed(TEXT)
    model = Scripted(
        responses=[
            calls("recall_memories", query="Is Maya vegetarian?"),
            calls("recall_memories", "call-2", query="Maya"),
            AIMessage("Done."),
        ]
    )
    a = agent(model, KnogginMiddleware(client=memory.client), checkpointer=InMemorySaver())
    result = a.invoke(ask("What does Maya eat?"), THREAD)
    first = tool_messages(result)[0]
    assert isinstance(first.artifact, knoggin.Recalled) and first.artifact.ids == [seeded.id]
    assert first.content == first.artifact.as_prompt()
    assert recalled(result).ids == [seeded.id]  # each memory once
    # Read back from the checkpoint, where the artifact may come back as its fields.
    assert recalled(a.get_state(THREAD).values).ids == [seeded.id]
    assert recalled(result["messages"]).ids == [seeded.id]
    assert recalled({"messages": []}) == knoggin.Recalled()


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_inject_puts_the_notes_in_the_users_turn_once_per_turn(kind: str, memory: FakeMemory) -> None:
    seeded = memory.seed(TEXT)
    model = saving("Maya eats no meat")
    a = agent(model, KnogginMiddleware(client=memory.client, inject=True), checkpointer=InMemorySaver())
    run(kind, a, ask("What is Maya vegetarian about?"), config=THREAD)
    first, second = model.shown  # the model ran twice in the turn: the notes were put in once
    for shown in (first, second):
        assert shown[0].type == "system" and "<memories" not in str(shown[0].content)
        turn = str(shown[1].content)
        assert len(_render.find(turn)) == 1 and turn.endswith("\n\nWhat is Maya vegetarian about?")
    assert memory.client.memories.get(seeded.id, record_access=False).access_count == 0  # recall is not use
    # The next turn gets notes of its own; the earlier turn keeps the one block it had.
    run(kind, a, ask("And Maya again?"), config=THREAD)
    turns = [str(m.content) for m in model.shown[-1] if isinstance(m, HumanMessage)]
    assert [len(_render.find(t)) for t in turns] == [1, 1] and turns[1].endswith("And Maya again?")


def test_inject_leaves_the_turn_alone_when_nothing_is_found_or_it_is_off(memory: FakeMemory) -> None:
    memory.seed(TEXT)
    model = Scripted(responses=[AIMessage("Hello.")])
    agent(model, KnogginMiddleware(client=memory.client, inject=True)).invoke(ask("Weather tomorrow?"))
    agent(model, KnogginMiddleware(client=memory.client)).invoke(ask("Is Maya vegetarian?"))
    assert [str(shown[1].content) for shown in model.shown] == ["Weather tomorrow?", "Is Maya vegetarian?"]


def test_inject_with_no_user_or_an_outage_goes_on_without_notes(
    memory: FakeMemory, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    memory.seed(TEXT)
    whose = KnogginMiddleware(client=memory.client, user=lambda rt: rt.context.user_id, inject=True)
    model = Scripted(responses=[AIMessage("Hello.")])
    agent(model, whose).invoke(ask("Is Maya vegetarian?"), context=Context(None))
    memory.fail_next("rate_limited")  # automatic recall is never retried
    agent(model, whose).invoke(ask("Is Maya vegetarian?"), context=Context("maya"))
    assert [str(shown[1].content) for shown in model.shown] == ["Is Maya vegetarian?"] * 2
    assert memory.recalls == []
    assert [r.levelname for r in caplog.records] == ["DEBUG", "WARNING"]


# --- `ingest`: each finished run's new turn, saved at once ---------------------------------------------


def extracted(*summaries: str) -> str:
    """An extraction model's answer that adds each summary as a memory."""
    memories: list[dict[str, Any]] = [
        {"summary": s, "full_text": None, "entities": [], "tags": [], "replaces": None} for s in summaries
    ]
    return json.dumps({"memories": memories})


def extractor(kind: str, answer: str) -> tuple[list[list[dict[str, str]]], Any]:
    """An extraction model, plain or async to match the run, and the conversation it was shown each time."""
    shown: list[list[dict[str, str]]] = []

    def model(messages: list[dict[str, str]]) -> str:
        shown.append(json.loads(messages[-1]["content"])["conversation"])
        return answer

    async def amodel(messages: list[dict[str, str]]) -> str:
        return model(messages)

    return shown, model if kind == "sync" else amodel


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_ingest_saves_each_finished_runs_new_turn_at_once(kind: str, memory: FakeMemory) -> None:
    shown, model = extractor(kind, extracted("Maya flies on Fridays"))
    chat = Scripted(responses=[calls("store_memory", summary=TEXT), AIMessage("Done."), AIMessage("Booked.")])
    whose = KnogginMiddleware(client=memory.client, user="maya", ingest=model)
    a = agent(chat, whose, checkpointer=InMemorySaver())
    run(kind, a, ask("Maya is vegetarian and flies on Fridays"), config=THREAD)
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", TEXT), ("u-maya", "Maya flies on Fridays")]
    run(kind, a, ask("Book Maya a seat"), config=THREAD)
    # Each run sends its own turn once: the user's message and the model's answers, without tool calls.
    assert shown == [
        [
            {"role": "user", "content": "Maya is vegetarian and flies on Fridays"},
            {"role": "assistant", "content": "Done."},
        ],
        [{"role": "user", "content": "Book Maya a seat"}, {"role": "assistant", "content": "Booked."}],
    ]
    assert len(memory.stored) == 3


def test_ingest_saves_in_the_middlewares_namespace_inside_an_open_scope(memory: FakeMemory) -> None:
    memory.seed("team note", namespace="team")
    _, model = extractor("sync", extracted("Maya flies on Fridays"))
    by_team = KnogginMiddleware(client=memory.client, namespace=lambda rt: rt.context.user_id, ingest=model)
    with knoggin.scope(user="maya") as s:
        agent(Scripted(responses=[AIMessage("Noted.")]), by_team).invoke(ask(), context=Context("team"))
    assert [(m.namespace, m.summary) for m in memory.stored] == [("team", "Maya flies on Fridays")]
    assert [m.namespace for m in s.stored] == ["team"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_ingest_with_a_read_only_key_stops_calling_its_model_after_one_warning(
    kind: str, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.WARNING, "knoggin")
    shown, model = extractor(kind, extracted("Maya flies on Fridays"))
    with fake(read_only=True) as memory:
        a = agent(Scripted(responses=[AIMessage("Noted.")]), KnogginMiddleware(client=memory.client, ingest=model))
        for _ in range(3):
            assert run(kind, a, ask())["messages"][-1].content == "Noted."
        assert memory.stored == []
    assert len(shown) == 1
    assert [r.levelname for r in caplog.records] == ["WARNING"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_ingest_with_no_user_does_nothing(
    kind: str, memory: FakeMemory, writes: list[str], caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    shown, model = extractor(kind, extracted("Maya flies on Fridays"))
    whose = KnogginMiddleware(client=memory.client, user=lambda rt: rt.context.user_id, ingest=model)
    result = run(kind, agent(Scripted(responses=[AIMessage("Noted.")]), whose), ask(), context=Context(None))
    assert result["messages"][-1].content == "Noted."
    assert shown == [] and writes == [] and memory.recalls == []
    assert [r.levelname for r in caplog.records] == ["DEBUG"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_failing_ingest_is_logged_and_the_run_stands(
    kind: str, memory: FakeMemory, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    shown, model = extractor(kind, f"not the JSON: {TEXT}")
    a = agent(Scripted(responses=[AIMessage("Noted.")]), KnogginMiddleware(client=memory.client, ingest=model))
    assert run(kind, a, ask())["messages"][-1].content == "Noted."
    assert len(shown) == 2  # asked once more, then given up
    memory.fail_next("unavailable")  # the recall before the model call; automatic memory is never retried
    assert run(kind, a, ask())["messages"][-1].content == "Noted."
    assert len(shown) == 2 and memory.stored == []
    assert [r.levelname for r in caplog.records] == ["ERROR", "WARNING"]
    assert all(TEXT not in r.getMessage() for r in caplog.records)


# --- Approval: LangChain's own middleware, and the time limit ------------------------------------------


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_held_save_sends_nothing_until_it_is_approved_in_time(
    kind: str, memory: FakeMemory, clock: Clock, writes: list[str]
) -> None:
    a = agent(saving(), *held(memory), checkpointer=InMemorySaver())
    paused = run(kind, a, ask(), config=THREAD)
    assert paused["__interrupt__"] and memory.stored == [] and writes == []
    clock.now += timedelta(minutes=59)
    result = approve(kind, a)
    assert [m.summary for m in memory.stored] == [TEXT]
    assert [m.content for m in tool_messages(result)] == ["Saved."]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_denied_save_sends_nothing(kind: str, memory: FakeMemory, writes: list[str]) -> None:
    a = agent(saving(), *held(memory), checkpointer=InMemorySaver())
    run(kind, a, ask(), config=THREAD)
    result = approve(kind, a, {"type": "reject", "message": "Not that."})
    assert result["messages"][-1].content == "Done." and "__interrupt__" not in result
    assert memory.stored == [] and writes == []


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_an_approval_after_the_limit_saves_nothing(
    kind: str, memory: FakeMemory, clock: Clock, writes: list[str], caplog: pytest.LogCaptureFixture
) -> None:
    a = agent(saving(), *held(memory, pending_timeout=900), checkpointer=InMemorySaver())
    run(kind, a, ask(), config=THREAD)
    clock.now += timedelta(seconds=901)
    caplog.set_level(logging.DEBUG, "knoggin")
    result = approve(kind, a)
    assert [m.content for m in tool_messages(result)] == [_tools.TOO_LATE]
    assert memory.stored == [] and writes == []
    (line,) = caplog.records
    assert line.levelname == "WARNING" and "901" in line.getMessage() and "900" in line.getMessage()
    assert TEXT not in line.getMessage()


@pytest.mark.parametrize(("wait", "saved"), [(timedelta(minutes=59), [TEXT]), (timedelta(hours=1, seconds=1), [])])
def test_one_interrupt_per_call_keeps_the_time_limit(
    memory: FakeMemory, clock: Clock, wait: timedelta, saved: list[str]
) -> None:
    per_call = HumanInTheLoopMiddleware(interrupt_on={"store_memory": True}, interrupt_mode="per_call")
    a = agent(saving(), KnogginMiddleware(client=memory.client), per_call, checkpointer=InMemorySaver())
    paused = a.invoke(ask(), THREAD)
    assert memory.stored == []
    clock.now += wait
    a.invoke(Command(resume={i.id: {"type": "approve"} for i in paused["__interrupt__"]}), THREAD)
    assert [m.summary for m in memory.stored] == saved


def moved(saver: InMemorySaver) -> InMemorySaver:
    """A new saver with what `saver` holds, written out as bytes and read back."""
    storage = {thread: {ns: dict(c) for ns, c in v.items()} for thread, v in saver.storage.items()}
    data = pickle.dumps((storage, dict(saver.writes), dict(saver.blobs)))
    storage, writes, blobs = pickle.loads(data)
    other = InMemorySaver()
    for thread, v in storage.items():
        other.storage[thread].update(v)
    other.writes.update(writes)
    other.blobs.update(blobs)
    return other


def test_the_time_travels_with_the_checkpoint_to_a_new_agent(memory: FakeMemory, clock: Clock) -> None:
    saver = InMemorySaver()
    agent(saving(), *held(memory), checkpointer=saver).invoke(ask(), THREAD)
    # The paused run, serialised and read back, is resumed by a new agent with a new middleware object.
    clock.now += timedelta(hours=1, seconds=1)
    result = agent(saving(), *held(memory), checkpointer=moved(saver)).invoke(
        Command(resume={"decisions": [{"type": "approve"}]}), THREAD
    )
    assert [m.content for m in tool_messages(result)] == [_tools.TOO_LATE]
    assert memory.stored == []


def test_an_edited_save_saves_the_reviewers_text(memory: FakeMemory, clock: Clock) -> None:
    a = agent(saving(), *held(memory), checkpointer=InMemorySaver())
    a.invoke(ask(), THREAD)
    clock.now += timedelta(minutes=10)
    edit = {"type": "edit", "edited_action": {"name": "store_memory", "args": {"summary": "Maya eats no meat"}}}
    approve("sync", a, edit)
    assert [m.summary for m in memory.stored] == ["Maya eats no meat"]


def test_a_late_edit_saves_nothing(memory: FakeMemory, clock: Clock) -> None:
    a = agent(saving(), *held(memory), checkpointer=InMemorySaver())
    a.invoke(ask(), THREAD)
    clock.now += timedelta(hours=2)
    edit = {"type": "edit", "edited_action": {"name": "store_memory", "args": {"summary": "Maya eats no meat"}}}
    result = approve("sync", a, edit)
    assert _tools.TOO_LATE in str(tool_messages(result)[0].content) and memory.stored == []


def raw_graph(tools: Sequence[BaseTool], call: AIMessage) -> Any:
    """A graph with no middleware: a node that makes `call`, then a `ToolNode`, held before the tools run."""

    def model(state: MessagesState) -> dict[str, Any]:
        return {"messages": [call]}

    graph: Any = StateGraph(MessagesState)
    graph.add_node("model", model)
    graph.add_node("tools", ToolNode(list(tools)))
    graph.add_edge(START, "model")
    graph.add_edge("model", "tools")
    graph.add_edge("tools", END)
    return graph.compile(checkpointer=InMemorySaver(), interrupt_before=["tools"])


def test_a_raw_tool_node_has_no_time_so_a_held_call_is_saved_whenever_approved(
    memory: FakeMemory, clock: Clock
) -> None:
    g = raw_graph(memory_tools(client=memory.client), calls("store_memory", summary=TEXT))
    g.invoke(ask(), THREAD)
    assert memory.stored == []
    clock.now += timedelta(days=2)
    g.invoke(None, THREAD)
    assert [m.summary for m in memory.stored] == [TEXT]


def test_the_stamp_is_on_save_calls_only(memory: FakeMemory, clock: Clock) -> None:
    model = Scripted(responses=[calls("recall_memories", query="Maya"), *saving().responses])
    result = agent(model, KnogginMiddleware(client=memory.client)).invoke(ask())
    stamps = [m.additional_kwargs.get(STAMP) for m in result["messages"] if isinstance(m, AIMessage)]
    assert stamps == [None, T0.isoformat(), None]


def test_an_unknown_stamp_is_an_unknown_age_and_is_saved(memory: FakeMemory, clock: Clock) -> None:
    for stamp in ("not a time", 3):
        call = calls("store_memory", summary=TEXT)
        call.additional_kwargs[STAMP] = stamp
        g = raw_graph(KnogginMiddleware(client=memory.client).tools, call)
        g.invoke(ask(), THREAD)
        clock.now += timedelta(days=2)
        assert tool_messages(g.invoke(None, THREAD))[0].content == "Saved."
    assert len(memory.stored) == 2


def test_a_client_made_inside_the_fake_is_the_default(memory: FakeMemory) -> None:
    agent(saving(), KnogginMiddleware()).invoke(ask())
    assert [m.summary for m in memory.stored] == [TEXT]
    assert isinstance(memory.client, Client)
