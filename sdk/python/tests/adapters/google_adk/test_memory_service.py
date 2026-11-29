# SPDX-License-Identifier: Apache-2.0
"""`knoggin.google_adk` against the real ADK: a `Runner` with a scripted model, an `InMemorySessionService`
and the fake Knoggin. Approval is ADK's own tool confirmation, and the clock of `knoggin._pending` is moved
by the tests."""

from __future__ import annotations

import asyncio
import json
import logging
from collections.abc import AsyncGenerator, Iterator
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

import httpx
import pytest
from google.adk.agents import Agent
from google.adk.cli.service_registry import load_services_module
from google.adk.cli.utils.service_factory import create_memory_service_from_options
from google.adk.events.event import Event
from google.adk.memory.base_memory_service import BaseMemoryService
from google.adk.memory.in_memory_memory_service import InMemoryMemoryService
from google.adk.memory.memory_entry import MemoryEntry
from google.adk.models.base_llm import BaseLlm
from google.adk.models.llm_request import LlmRequest
from google.adk.models.llm_response import LlmResponse
from google.adk.runners import Runner
from google.adk.sessions.in_memory_session_service import InMemorySessionService
from google.adk.sessions.session import Session
from google.adk.tools.base_tool import BaseTool
from google.adk.tools.function_tool import FunctionTool
from google.adk.tools.load_memory_tool import load_memory_tool
from google.adk.tools.preload_memory_tool import preload_memory_tool
from google.genai import types
from pydantic import Field

from knoggin import ConfigurationError, _pending, _tools
from knoggin._fake import FakeServer
from knoggin.google_adk import KnogginMemoryService, memory_tools
from knoggin.testing import FakeMemory, fake

TEXT = "Maya keeps her passport in the blue drawer"
T0 = datetime(2026, 11, 29, 12, 0, tzinfo=UTC)
APP = "support"


class Scripted(BaseLlm):
    """A model that answers with the given turns in order, and keeps every request it was sent."""

    model: str = "scripted"
    turns: list[types.Content]
    requests: list[LlmRequest] = Field(default_factory=lambda: [])

    async def generate_content_async(
        self, llm_request: LlmRequest, stream: bool = False
    ) -> AsyncGenerator[LlmResponse, None]:
        self.requests.append(llm_request)
        yield LlmResponse(content=self.turns.pop(0))


def calls(name: str, **args: Any) -> types.Content:
    return types.Content(role="model", parts=[types.Part(function_call=types.FunctionCall(name=name, args=args))])


def says(text: str) -> types.Content:
    return types.Content(role="model", parts=[types.Part.from_text(text=text)])


def user_says(text: str) -> types.Content:
    return types.Content(role="user", parts=[types.Part.from_text(text=text)])


def saving(summary: str = TEXT, **args: Any) -> Scripted:
    """A model that saves one memory, then answers."""
    return Scripted(turns=[calls("store_memory", summary=summary, **args), says("Done.")])


@dataclass
class Chat:
    """One runner, and the session it talks in."""

    runner: Runner
    session: Session

    async def send(self, message: types.Content) -> list[Event]:
        events = self.runner.run_async(user_id=self.session.user_id, session_id=self.session.id, new_message=message)
        return [e async for e in events]

    def say(self, text: str = "Remember where my passport is") -> list[Event]:
        return asyncio.run(self.send(user_says(text)))

    def stored_session(self) -> Session:
        found = asyncio.run(
            self.runner.session_service.get_session(
                app_name=APP, user_id=self.session.user_id, session_id=self.session.id
            )
        )
        assert found is not None
        return found


def chat(
    model: Scripted,
    tools: list[BaseTool],
    service: BaseMemoryService | None,
    *,
    user: str = "maya",
    sessions: InMemorySessionService | None = None,
    session: Session | None = None,
) -> Chat:
    """A runner for an agent with `tools`, and a session of `user` (or `session`, put in `sessions`)."""
    sessions = sessions or InMemorySessionService()
    runner = Runner(
        agent=Agent(name="assistant", model=model, tools=list(tools)),
        app_name=APP,
        session_service=sessions,
        memory_service=service,
    )
    if session is None:
        session = asyncio.run(sessions.create_session(app_name=APP, user_id=user))
    return Chat(runner, session)


def parts(events: list[Event]) -> list[types.Part]:
    return [p for e in events if e.content is not None for p in e.content.parts or []]


def answers(events: list[Event], name: str = "store_memory") -> list[Any]:
    """What the tool `name` answered the model, in order."""
    return [
        p.function_response.response
        for p in parts(events)
        if p.function_response is not None and p.function_response.name == name
    ]


def loaded(events: list[Event]) -> list[list[MemoryEntry]]:
    """What each `load_memory` call answered the model."""
    return [a["result"].memories for a in answers(events, "load_memory")]


def said(events: list[Event]) -> list[str]:
    return [p.text for p in parts(events) if p.text]


def levels(caplog: pytest.LogCaptureFixture) -> list[int]:
    """The levels of the lines Knoggin logged; ADK logs lines of its own."""
    return [r.levelno for r in caplog.records if r.name == "knoggin"]


@dataclass
class Sent:
    method: str
    path: str
    body: Any
    namespace: str | None


@pytest.fixture
def memory() -> Iterator[FakeMemory]:
    with fake() as m:
        yield m


@pytest.fixture
def sent(monkeypatch: pytest.MonkeyPatch) -> list[Sent]:
    """Every request the fake was sent."""
    seen: list[Sent] = []
    route = FakeServer.route

    def recording(self: FakeServer, request: httpx.Request, headers: dict[str, str]) -> httpx.Response:
        body = json.loads(request.content) if request.content else None
        seen.append(Sent(request.method, request.url.path, body, request.headers.get("Knoggin-Namespace")))
        return route(self, request, headers)

    monkeypatch.setattr(FakeServer, "route", recording)
    return seen


def writes(sent: list[Sent]) -> list[Sent]:
    return [s for s in sent if s.method != "GET" and s.path != "/v1/recall"]


class Clock:
    now = T0


@pytest.fixture
def clock(monkeypatch: pytest.MonkeyPatch) -> Clock:
    c = Clock()
    monkeypatch.setattr(_pending, "_now", lambda: c.now)
    return c


# --- The checks of every adapter --------------------------------------------------------------------


def test_the_tools_are_adks_own_load_memory_and_the_shared_store_memory() -> None:
    recall, store = memory_tools()
    assert recall is load_memory_tool
    assert isinstance(store, FunctionTool)
    assert store.name == "store_memory" and store.description == _tools.STORE_DOC.strip()
    declaration = store._get_declaration()
    assert declaration is not None
    # The model names what to keep, never whose memory.
    schema: Any = declaration.parameters_json_schema
    assert set(schema["properties"]) == {"summary", "full_text", "tags", "entities"}
    assert schema["required"] == ["summary"]
    assert store._require_confirmation is False  # no confirmation unless the developer turns it on


def test_save_false_gives_no_save_tool_and_inject_adds_adks_preload_memory() -> None:
    assert memory_tools(save=False) == [load_memory_tool]
    assert [t.name for t in memory_tools(inject=True)] == ["load_memory", "preload_memory", "store_memory"]
    assert memory_tools(inject=True)[1] is preload_memory_tool


def test_a_model_save_is_made_at_once_in_the_sessions_users_memory(memory: FakeMemory) -> None:
    c = chat(saving(tags=["travel"]), memory_tools(), KnogginMemoryService(client=memory.client))
    events = c.say()
    assert answers(events) == [{"result": _tools.SAVED}]
    assert said(events) == ["Done."]
    (stored,) = memory.stored
    assert (stored.summary, stored.tags, stored.namespace) == (TEXT, ["travel"], "u-maya")


def test_load_memory_finds_the_users_memories_through_the_service(memory: FakeMemory, sent: list[Sent]) -> None:
    memory.seed("Maya keeps <b>her passport</b> in the blue drawer", namespace="u-maya")
    memory.seed("Bob keeps his passport in the safe", namespace="u-bob")
    model = Scripted(turns=[calls("load_memory", query="passport drawer"), says("Found it.")])
    events = chat(model, memory_tools(), KnogginMemoryService(client=memory.client, limit=3)).say("Where is it?")
    (recall,) = [s for s in sent if s.path == "/v1/recall"]
    assert recall.namespace == "u-maya" and recall.body["limit"] == 3 and recall.body["recordAccess"] is False
    ((entry,),) = loaded(events)
    assert [p.text for p in entry.content.parts or []] == [
        "Maya keeps &lt;b&gt;her passport&lt;/b&gt; in the blue drawer"
    ]
    assert entry.id == memory.client.for_user("maya").memories.recall("passport").ids[0]
    assert entry.timestamp == datetime.now(UTC).date().isoformat()


def test_preload_memory_puts_the_notes_in_the_request(memory: FakeMemory) -> None:
    memory.seed(TEXT, namespace="u-maya")
    model = Scripted(turns=[says("In the blue drawer.")])
    chat(model, memory_tools(inject=True), KnogginMemoryService(client=memory.client)).say("Where is my passport?")
    (request,) = model.requests
    assert any(TEXT in (p.text or "") for content in request.contents for p in content.parts or [])


def test_a_model_cannot_name_another_user(memory: FakeMemory, sent: list[Sent]) -> None:
    model = saving(user="bob", namespace="u-bob")
    chat(model, memory_tools(), KnogginMemoryService(client=memory.client)).say()
    (stored,) = memory.stored
    assert stored.namespace == "u-maya"
    assert {s.namespace for s in sent} == {"u-maya"}


def test_a_session_with_no_user_makes_no_request(
    memory: FakeMemory, sent: list[Sent], caplog: pytest.LogCaptureFixture
) -> None:
    model = Scripted(turns=[calls("load_memory", query="passport"), calls("store_memory", summary=TEXT), says("ok")])
    with caplog.at_level(logging.DEBUG, logger="knoggin"):
        events = chat(model, memory_tools(), KnogginMemoryService(client=memory.client), user="").say()
    assert loaded(events) == [[]]
    assert answers(events) == [{"result": _tools.NO_IDENTITY}]
    assert sent == [] and said(events) == ["ok"]
    assert [logging.getLevelName(n) for n in levels(caplog)] == ["DEBUG", "DEBUG"]


def test_a_failing_recall_does_not_fail_the_run(memory: FakeMemory, caplog: pytest.LogCaptureFixture) -> None:
    memory.fail_next("unavailable")  # automatic memory is never retried
    model = Scripted(turns=[calls("load_memory", query="passport"), says("Nothing found.")])
    with caplog.at_level(logging.WARNING, logger="knoggin"):
        events = chat(model, memory_tools(), KnogginMemoryService(client=memory.client)).say("Where is it?")
    assert loaded(events) == [[]]
    assert said(events) == ["Nothing found."]
    assert levels(caplog) == [logging.WARNING]


def test_a_read_only_key_answers_the_read_only_sentence_and_the_run_completes(sent: list[Sent]) -> None:
    with fake(read_only=True) as memory:
        model = Scripted(turns=[calls("store_memory", summary=TEXT), calls("store_memory", summary=TEXT), says("ok")])
        events = chat(model, memory_tools(), KnogginMemoryService(client=memory.client)).say()
        assert memory.stored == []
    assert answers(events) == [{"result": _tools.READ_ONLY}] * 2
    assert len(writes(sent)) == 1  # the second save is not sent
    assert said(events) == ["ok"]


def test_without_the_service_the_save_tool_says_memory_is_unavailable_every_time(
    caplog: pytest.LogCaptureFixture,
) -> None:
    model = Scripted(turns=[calls("store_memory", summary=TEXT), calls("store_memory", summary=TEXT), says("ok")])
    with caplog.at_level(logging.WARNING, logger="knoggin"):
        events = chat(model, memory_tools(), InMemoryMemoryService()).say()
    assert answers(events) == [{"result": _tools.UNAVAILABLE}] * 2
    assert levels(caplog) == [logging.ERROR, logging.ERROR]


def test_a_wrong_setting_is_logged_every_time_and_the_run_goes_on(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    monkeypatch.setenv("KNOGGIN_BASE_URL", "ftp://memory.example.com")
    model = Scripted(turns=[calls("load_memory", query="passport"), calls("store_memory", summary=TEXT), says("ok")])
    with caplog.at_level(logging.WARNING, logger="knoggin"):
        events = chat(model, memory_tools(), KnogginMemoryService()).say()
    assert answers(events) == [{"result": _tools.UNAVAILABLE}]
    assert levels(caplog) == [logging.ERROR, logging.ERROR]
    assert said(events) == ["ok"]


@pytest.mark.parametrize(
    ("options", "message"),
    [
        ({"pending_timeout": 59}, "pending_timeout"),
        ({"pending_timeout": 86_401}, "pending_timeout"),
        ({"save": "yes"}, "save"),
        ({"inject": 1}, "inject"),
        ({"require_confirmation": "always"}, "require_confirmation"),
    ],
)
def test_a_wrong_tool_option_fails_when_the_tools_are_made(options: dict[str, Any], message: str) -> None:
    with pytest.raises(ConfigurationError, match=message):
        memory_tools(**options)


@pytest.mark.parametrize(
    ("options", "message"),
    [
        ({"limit": 0}, "limit"),
        ({"client": "https://memory.example.com"}, "client"),
        ({"ingest": 3}, "model"),
        ({"ingset": "openai/gpt-5-mini"}, "no option ingset"),
    ],
)
def test_a_wrong_service_option_fails_when_the_service_is_made(options: dict[str, Any], message: str) -> None:
    with pytest.raises(ConfigurationError, match=message):
        KnogginMemoryService(**options)


def test_a_client_of_one_end_user_is_refused(memory: FakeMemory) -> None:
    with pytest.raises(ConfigurationError, match="ADK's session"):
        KnogginMemoryService(client=memory.client.for_user("maya"))


# --- The memory service, called the way ADK and an app call it -------------------------------------------


def test_search_memory_cuts_a_long_query_and_reads_one_users_memory(memory: FakeMemory, sent: list[Sent]) -> None:
    memory.seed(TEXT, namespace="u-maya")
    service = KnogginMemoryService(client=memory.client)
    found = asyncio.run(service.search_memory(app_name=APP, user_id="maya", query="passport " + "é" * 4000))
    assert [m.content.parts[0].text for m in found.memories if m.content.parts] == [TEXT]
    (recall,) = sent
    assert len(recall.body["query"].encode()) <= 4096 and recall.body["query"].startswith("passport é")
    assert asyncio.run(service.search_memory(app_name=APP, user_id="bob", query="passport")).memories == []


def test_add_memory_saves_each_entry_and_delete_memory_forgets_only_in_the_users_memory(memory: FakeMemory) -> None:
    service = KnogginMemoryService(client=memory.client)

    async def go() -> None:
        entries = [MemoryEntry(content=user_says(TEXT)), MemoryEntry(content=user_says("Maya flies on Fridays"))]
        await service.add_memory(app_name=APP, user_id="maya", memories=entries)
        maya = memory.stored[0].id
        await service.delete_memory(app_name=APP, user_id="bob", memory_id=maya)  # not Bob's to forget
        assert len(await memory.async_client.for_user("maya").memories.recall("passport Fridays")) == 2
        await service.delete_memory(app_name=APP, user_id="maya", memory_id=maya)
        found = await service.search_memory(app_name=APP, user_id="maya", query="passport Fridays")
        assert [m.id for m in found.memories] == [memory.stored[1].id]

    asyncio.run(go())
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", TEXT), ("u-maya", "Maya flies on Fridays")]


def test_services_yaml_makes_the_service_for_adk_web(memory: FakeMemory, tmp_path: Path) -> None:
    (tmp_path / "services.yaml").write_text(
        "services:\n  - scheme: knoggin\n    type: memory\n    class: knoggin.google_adk.KnogginMemoryService\n"
    )
    load_services_module(str(tmp_path))
    service = create_memory_service_from_options(base_dir=tmp_path, memory_service_uri="knoggin://")
    assert isinstance(service, KnogginMemoryService)
    asyncio.run(service.add_memory(app_name=APP, user_id="maya", memories=[MemoryEntry(content=user_says(TEXT))]))
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", TEXT)]


# --- Ingesting a session -----------------------------------------------------------------------------------


def extracted(*summaries: str) -> str:
    """An extraction model's answer that adds each summary as a memory."""
    memories: list[dict[str, Any]] = [
        {"summary": s, "full_text": None, "entities": [], "tags": [], "replaces": None} for s in summaries
    ]
    return json.dumps({"memories": memories})


def extractor(*answers: str) -> tuple[list[list[dict[str, str]]], Any]:
    """An extraction model answering each of `answers` in turn (the last one repeats), and the
    conversation it was shown each time."""
    shown: list[list[dict[str, str]]] = []

    async def model(messages: list[dict[str, str]]) -> str:
        shown.append(json.loads(messages[-1]["content"])["conversation"])
        return answers[min(len(shown), len(answers)) - 1]

    return shown, model


def test_adding_a_session_without_an_ingest_model_raises(memory: FakeMemory) -> None:
    service = KnogginMemoryService(client=memory.client)
    c = chat(Scripted(turns=[says("Noted.")]), [], service)
    c.say()
    with pytest.raises(ConfigurationError, match="ingest"):
        asyncio.run(service.add_session_to_memory(c.stored_session()))
    with pytest.raises(ConfigurationError, match="ingest"):
        asyncio.run(service.add_events_to_memory(app_name=APP, user_id="maya", events=c.stored_session().events))


def test_a_session_added_again_sends_only_its_new_events_and_saves_nothing_twice(memory: FakeMemory) -> None:
    shown, model = extractor(extracted(TEXT), extracted("Maya flies on Fridays"))
    service = KnogginMemoryService(client=memory.client, ingest=model)
    model = Scripted(turns=[calls("load_memory", query="passport"), says("Noted."), says("Booked.")])
    c = chat(model, memory_tools(save=False), service)
    c.say("My passport is in the blue drawer")
    asyncio.run(service.add_session_to_memory(c.stored_session()))
    asyncio.run(service.add_session_to_memory(c.stored_session()))  # nothing new: no model call
    c.say("Book me a Friday flight")
    asyncio.run(service.add_session_to_memory(c.stored_session()))
    # Each add sends its new turn once: the user's text and the model's, without tool calls.
    assert shown == [
        [{"role": "user", "content": "My passport is in the blue drawer"}, {"role": "assistant", "content": "Noted."}],
        [{"role": "user", "content": "Book me a Friday flight"}, {"role": "assistant", "content": "Booked."}],
    ]
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", TEXT), ("u-maya", "Maya flies on Fridays")]


def test_a_session_added_again_after_a_restart_saves_nothing_new(memory: FakeMemory) -> None:
    _, model = extractor(extracted(TEXT))
    c = chat(Scripted(turns=[says("Noted.")]), [], None)
    c.say("My passport is in the blue drawer")
    session = c.stored_session()
    asyncio.run(KnogginMemoryService(client=memory.client, ingest=model).add_session_to_memory(session))
    # A new process: the service does not know the session, and the idempotency keys catch the saves.
    asyncio.run(KnogginMemoryService(client=memory.client, ingest=model).add_session_to_memory(session))
    assert [m.summary for m in memory.stored] == [TEXT]
    assert len(memory.client.for_user("maya").memories.recall("passport drawer")) == 1


def test_added_events_are_ingested_as_they_are(memory: FakeMemory) -> None:
    shown, model = extractor(extracted(TEXT))
    service = KnogginMemoryService(client=memory.client, ingest=model)
    c = chat(Scripted(turns=[says("Noted.")]), [], service)
    c.say("My passport is in the blue drawer")
    asyncio.run(service.add_events_to_memory(app_name=APP, user_id="maya", events=c.stored_session().events[-1:]))
    assert shown == [[{"role": "assistant", "content": "Noted."}]]
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", TEXT)]


def test_ingest_with_a_read_only_key_stops_calling_its_model_after_one_warning(
    caplog: pytest.LogCaptureFixture,
) -> None:
    caplog.set_level(logging.WARNING, "knoggin")
    shown, model = extractor(extracted(TEXT))
    with fake(read_only=True) as memory:
        service = KnogginMemoryService(client=memory.client, ingest=model)
        c = chat(Scripted(turns=[says("Noted."), says("Noted."), says("Noted.")]), [], service)
        for _ in range(3):
            c.say()
            asyncio.run(service.add_session_to_memory(c.stored_session()))
        assert memory.stored == []
    assert len(shown) == 1
    assert [logging.getLevelName(n) for n in levels(caplog)] == ["WARNING"]


def test_ingest_with_no_user_does_nothing(
    memory: FakeMemory, sent: list[Sent], caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    shown, model = extractor(extracted(TEXT))
    service = KnogginMemoryService(client=memory.client, ingest=model)
    c = chat(Scripted(turns=[says("Noted.")]), [], service, user="")
    c.say()
    asyncio.run(service.add_session_to_memory(c.stored_session()))
    assert shown == [] and sent == []
    assert [logging.getLevelName(n) for n in levels(caplog)] == ["DEBUG"]


def test_a_failing_ingest_is_logged_and_raises_nothing(memory: FakeMemory, caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    shown, model = extractor(f"not the JSON: {TEXT}")
    service = KnogginMemoryService(client=memory.client, ingest=model)
    c = chat(Scripted(turns=[says("Noted."), says("Noted.")]), [], service)
    c.say()
    asyncio.run(service.add_session_to_memory(c.stored_session()))
    assert len(shown) == 2  # asked once more, then given up
    c.say()
    memory.fail_next("unavailable")  # the recall before the model call; automatic memory is never retried
    asyncio.run(service.add_session_to_memory(c.stored_session()))
    assert len(shown) == 2 and memory.stored == []
    assert [logging.getLevelName(n) for n in levels(caplog)] == ["ERROR", "WARNING"]
    assert all(TEXT not in r.getMessage() for r in caplog.records)


def test_the_events_of_a_failed_ingest_are_sent_again_with_the_next_add(
    memory: FakeMemory, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    shown: list[list[dict[str, str]]] = []

    async def model(messages: list[dict[str, str]]) -> str:
        shown.append(json.loads(messages[-1]["content"])["conversation"])
        if len(shown) == 1:
            raise TimeoutError  # the extraction model times out once
        return extracted(TEXT)

    service = KnogginMemoryService(client=memory.client, ingest=model)
    c = chat(Scripted(turns=[says("Noted."), says("Booked.")]), [], service)
    c.say("My passport is in the blue drawer")
    memory.fail_next("unavailable")  # the recall before the model call: an outage
    asyncio.run(service.add_session_to_memory(c.stored_session()))
    asyncio.run(service.add_session_to_memory(c.stored_session()))  # the model times out
    c.say("Book me a Friday flight")
    asyncio.run(service.add_session_to_memory(c.stored_session()))  # both turns
    asyncio.run(service.add_session_to_memory(c.stored_session()))  # nothing new: no model call
    first = [
        {"role": "user", "content": "My passport is in the blue drawer"},
        {"role": "assistant", "content": "Noted."},
    ]
    second = [{"role": "user", "content": "Book me a Friday flight"}, {"role": "assistant", "content": "Booked."}]
    assert shown == [first, first + second]
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", TEXT)]
    assert [logging.getLevelName(n) for n in levels(caplog)] == ["WARNING", "ERROR"]


# --- Approval: ADK's own tool confirmation, and the time limit ---------------------------------------


def confirmation(events: list[Event]) -> types.FunctionCall:
    (call,) = [
        p.function_call for p in parts(events) if p.function_call and p.function_call.name == "adk_request_confirmation"
    ]
    return call


def confirm(call: types.FunctionCall, confirmed: bool = True) -> types.Content:
    answer = types.FunctionResponse(name="adk_request_confirmation", id=call.id, response={"confirmed": confirmed})
    return types.Content(role="user", parts=[types.Part(function_response=answer)])


def held(memory: FakeMemory, **options: Any) -> tuple[Chat, list[Event]]:
    """A chat whose save waits for confirmation."""
    c = chat(saving(), memory_tools(require_confirmation=True, **options), KnogginMemoryService(client=memory.client))
    return c, c.say()


def test_with_confirmation_on_the_run_pauses_and_nothing_reaches_knoggin(
    memory: FakeMemory, sent: list[Sent], clock: Clock
) -> None:
    _, events = held(memory)
    call = confirmation(events).args or {}
    assert (call["originalFunctionCall"]["name"], call["originalFunctionCall"]["args"]) == (
        "store_memory",
        {"summary": TEXT},
    )
    assert writes(sent) == [] and memory.stored == []


def test_a_save_confirmed_in_time_is_made_once(memory: FakeMemory, clock: Clock) -> None:
    c, events = held(memory)
    clock.now = datetime.now(UTC) + timedelta(seconds=3500)
    resumed = asyncio.run(c.send(confirm(confirmation(events))))
    assert answers(resumed) == [{"result": _tools.SAVED}]
    assert [m.summary for m in memory.stored] == [TEXT]


def test_a_refused_save_is_never_made(memory: FakeMemory, sent: list[Sent], clock: Clock) -> None:
    c, events = held(memory)
    resumed = asyncio.run(c.send(confirm(confirmation(events), confirmed=False)))
    assert answers(resumed) == [{"error": "This tool call is rejected."}]
    assert said(resumed) == ["Done."]
    assert writes(sent) == [] and memory.stored == []


def test_a_save_confirmed_too_late_is_not_made_and_says_so(
    memory: FakeMemory, sent: list[Sent], clock: Clock, caplog: pytest.LogCaptureFixture
) -> None:
    c, events = held(memory, pending_timeout=900)
    clock.now = datetime.now(UTC) + timedelta(seconds=905)
    with caplog.at_level(logging.WARNING, logger="knoggin"):
        resumed = asyncio.run(c.send(confirm(confirmation(events))))
    assert answers(resumed) == [{"result": _tools.TOO_LATE}]
    assert writes(sent) == [] and memory.stored == []
    (record,) = [r for r in caplog.records if r.name == "knoggin"]
    assert record.levelno == logging.WARNING and "900" in record.getMessage()
    assert TEXT not in caplog.text


def test_the_time_travels_with_the_stored_session_to_new_objects(
    memory: FakeMemory, sent: list[Sent], clock: Clock
) -> None:
    c, events = held(memory)
    stored = c.stored_session().model_dump_json()  # what the app keeps meanwhile
    clock.now = datetime.now(UTC) + timedelta(hours=2)
    # Another process: a new session service holding the session read back, a new runner, service and tools.
    session = Session.model_validate_json(stored)
    sessions = InMemorySessionService()

    async def put_back() -> Session:
        new = await sessions.create_session(app_name=APP, user_id=session.user_id, session_id=session.id)
        for event in session.events:
            await sessions.append_event(new, event)
        return new

    later = chat(
        Scripted(turns=[says("Done.")]),
        memory_tools(require_confirmation=True),
        KnogginMemoryService(client=memory.client),
        sessions=sessions,
        session=asyncio.run(put_back()),
    )
    resumed = asyncio.run(later.send(confirm(confirmation(events))))
    assert answers(resumed) == [{"result": _tools.TOO_LATE}]
    assert writes(sent) == [] and memory.stored == []


def test_the_developers_own_confirmation_function_decides_and_gets_the_arguments(
    memory: FakeMemory, clock: Clock
) -> None:
    asked: list[str] = []

    def only_secrets(summary: str, **rest: Any) -> bool:
        asked.append(summary)
        return "password" in summary

    model = Scripted(
        turns=[
            calls("store_memory", summary=TEXT),
            calls("store_memory", summary="The wifi password is hunter2"),
            says("ok"),
        ]
    )
    events = chat(
        model, memory_tools(require_confirmation=only_secrets), KnogginMemoryService(client=memory.client)
    ).say()
    assert set(asked) == {TEXT, "The wifi password is hunter2"}
    assert [m.summary for m in memory.stored] == [TEXT]
    assert (confirmation(events).args or {})["originalFunctionCall"]["args"] == {
        "summary": "The wifi password is hunter2"
    }
