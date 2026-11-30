# SPDX-License-Identifier: Apache-2.0
"""`knoggin.litellm` on LiteLLM itself: the drop-ins and `KnogginCallback`, with the scripted model of
`conftest.py` and the fake Knoggin."""

from __future__ import annotations

import asyncio
import json
import logging
from collections.abc import Callable
from typing import Any

import litellm
import pytest
from litellm.exceptions import RateLimitError
from litellm.router import Router

import knoggin
from knoggin import _flows, _render
from knoggin.errors import ConfigurationError
from knoggin.litellm import IDS, SYNC, KnogginCallback, Request, acompletion, completion
from knoggin.testing import FakeMemory, fake

from .conftest import Finished, Scripted

TEXT = "Maya is vegetarian"
ASK = [{"role": "system", "content": "Be brief."}, {"role": "user", "content": "What should Maya eat?"}]


def run(kind: str, call: Callable[..., Any], *args: Any, finished: Finished | None = None, **kwargs: Any) -> Any:
    """A call of a drop-in or of LiteLLM's own, sync or async; with `finished`, after its success events ran."""
    if kind == "sync":
        answer = call(*args, **kwargs)
        if finished is not None:
            finished.wait()
        return answer

    async def go() -> Any:
        answer = await call(*args, **kwargs)
        if finished is not None:
            await asyncio.to_thread(finished.wait)
        return answer

    return asyncio.run(go())


def drop_in(kind: str) -> Callable[..., Any]:
    return completion if kind == "sync" else acompletion


def litellm_call(kind: str) -> Callable[..., Any]:
    call: Callable[..., Any] = litellm.completion if kind == "sync" else litellm.acompletion  # pyright: ignore[reportUnknownMemberType]
    return call


def logs(caplog: pytest.LogCaptureFixture) -> list[str]:
    """The levels of what Knoggin logged."""
    return [r.levelname for r in caplog.records if r.name == "knoggin"]


def notes_of(message: dict[str, Any]) -> list[tuple[int, int]]:
    content = message["content"]
    return _render.find(content if isinstance(content, str) else content[0]["text"])


def extracted(*summaries: str) -> str:
    """An extraction model's answer that adds each summary as a memory."""
    memories: list[dict[str, Any]] = [
        {"summary": s, "full_text": None, "entities": [], "tags": [], "replaces": None} for s in summaries
    ]
    return json.dumps({"memories": memories})


# --- The drop-ins ---------------------------------------------------------------------------------------


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_the_drop_in_puts_the_users_memories_at_the_start_of_the_last_user_message(
    kind: str, scripted: Scripted, memory: FakeMemory, recalls: list[dict[str, Any]]
) -> None:
    seen = memory.seed(TEXT, namespace="u-maya")
    messages = [dict(m) for m in ASK]
    reply = run(kind, drop_in(kind), model="scripted/chat", messages=messages, user="maya")
    assert isinstance(reply, litellm.ModelResponse) and reply.choices[0].message.content == "Done."  # pyright: ignore[reportAttributeAccessIssue, reportUnknownMemberType]
    (call,) = scripted.calls
    system, user = call.messages
    assert system == ASK[0]
    assert user["content"].startswith('<memories source="knoggin">\n') and user["content"].endswith(
        "</memories>\n\nWhat should Maya eat?"
    )
    assert TEXT in user["content"] and len(notes_of(user)) == 1
    assert call.metadata[IDS] == [seen.id]
    assert messages == ASK  # the caller's own list is left as it was
    # Automatic recall: of the user's message, in the user's namespace, never counted as use.
    assert [(b["query"], b["limit"], b["recordAccess"], b["namespace"]) for b in recalls] == [
        ("What should Maya eat?", 5, False, "u-maya")
    ]
    assert memory.stored == []  # recall only: it never saves


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_the_drop_in_takes_messages_by_position_and_parts_of_a_message(
    kind: str, scripted: Scripted, memory: FakeMemory
) -> None:
    memory.seed(TEXT, namespace="u-maya")
    parts = [{"role": "user", "content": [{"type": "text", "text": "What should Maya eat?"}]}]
    run(kind, drop_in(kind), "scripted/chat", parts, user="maya")
    (call,) = scripted.calls
    first, second = call.messages[0]["content"]
    assert first["type"] == "text" and _render.find(first["text"]) and TEXT in first["text"]
    assert second == parts[0]["content"][0]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_the_drop_in_without_a_user_follows_the_open_scope(kind: str, scripted: Scripted, memory: FakeMemory) -> None:
    memory.seed(TEXT, namespace="u-maya")
    memory.seed("Bob is vegan")  # the default namespace
    with knoggin.scope(user="maya"):
        run(kind, drop_in(kind), model="scripted/chat", messages=ASK)
    run(kind, drop_in(kind), model="scripted/chat", messages=ASK)
    assert [TEXT in c.messages[-1]["content"] for c in scripted.calls] == [True, False]
    assert "Bob is vegan" not in scripted.calls[0].messages[-1]["content"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_the_drop_in_goes_ahead_without_memory_when_memory_fails(
    kind: str, scripted: Scripted, memory: FakeMemory, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.WARNING, "knoggin")
    memory.seed(TEXT, namespace="u-maya")
    memory.fail_next("unavailable")  # automatic memory is never retried
    assert run(kind, drop_in(kind), model="scripted/chat", messages=ASK, user="maya").choices[0].message.content
    memory.fail_next("unauthenticated")  # an expired key: an ERROR every time, never quiet
    run(kind, drop_in(kind), model="scripted/chat", messages=ASK, user="maya")
    assert [c.messages == ASK for c in scripted.calls] == [True, True]
    assert logs(caplog) == ["WARNING", "ERROR"]
    assert all("Maya" not in r.getMessage() for r in caplog.records)


# --- KnogginCallback outside the proxy ------------------------------------------------------------------


def using(finished: Finished, **options: Any) -> None:
    """`litellm.callbacks`: one `KnogginCallback`, and the spy that says when its success events ran."""
    litellm.callbacks = [KnogginCallback(**options), finished]


def acall(finished: Finished, *args: Any, **kwargs: Any) -> Any:
    """`litellm.acompletion`, returned once its success events ran."""
    return run("async", litellm.acompletion, *args, finished=finished, **kwargs)  # pyright: ignore[reportUnknownMemberType]


def test_the_callback_gives_an_async_call_the_users_memories(
    scripted: Scripted, memory: FakeMemory, finished: Finished, recalls: list[dict[str, Any]]
) -> None:
    seen = memory.seed(TEXT, namespace="u-maya")
    using(finished, client=memory.client)
    messages = [dict(m) for m in ASK]
    acall(finished, model="scripted/chat", messages=messages, user="maya")
    (call,) = scripted.calls
    assert call.messages[0] == ASK[0] and len(notes_of(call.messages[1])) == 1 and TEXT in call.messages[1]["content"]
    assert call.metadata[IDS] == [seen.id]
    assert messages == ASK
    assert [(b["recordAccess"], b["namespace"]) for b in recalls] == [(False, "u-maya")]


def test_the_callback_injects_once_in_each_attempt_across_a_retry_and_a_fallback(
    scripted: Scripted, memory: FakeMemory, finished: Finished
) -> None:
    memory.seed(TEXT, namespace="u-maya")
    using(finished, client=memory.client)
    deployment = {"model": "scripted/chat", "api_key": "none"}
    router = Router(
        model_list=[
            {"model_name": "first", "litellm_params": deployment},
            {"model_name": "second", "litellm_params": deployment},
        ],
        num_retries=1,
        retry_after=0,
        fallbacks=[{"first": ["second"]}],
    )
    busy = RateLimitError("busy", llm_provider="scripted", model="chat")
    scripted.answers = [busy, busy, "From the fallback."]  # the first try, its retry, then the fallback
    reply = run("async", router.acompletion, model="first", messages=ASK, user="maya", finished=finished)
    assert reply.choices[0].message.content == "From the fallback."
    assert len(scripted.calls) == 3
    assert all(len(notes_of(c.messages[-1])) == 1 and c.messages[-2] == ASK[0] for c in scripted.calls)


def test_the_callback_leaves_a_call_alone_that_passes_its_messages_by_position(
    scripted: Scripted, memory: FakeMemory, finished: Finished
) -> None:
    memory.seed(TEXT, namespace="u-maya")
    using(finished, client=memory.client)
    acall(finished, "scripted/chat", ASK, user="maya")
    assert scripted.calls[0].messages == ASK and memory.recalls == []


def test_a_call_through_the_drop_in_gets_its_memories_once_with_the_callback_on(
    scripted: Scripted, memory: FakeMemory, finished: Finished
) -> None:
    memory.seed(TEXT, namespace="u-maya")
    using(finished, client=memory.client)
    run("async", acompletion, model="scripted/chat", messages=ASK, user="maya", finished=finished)
    assert len(notes_of(scripted.calls[0].messages[-1])) == 1 and len(memory.recalls) == 1


def test_a_sync_call_says_once_that_it_carries_no_memory_and_names_the_drop_in(
    scripted: Scripted, memory: FakeMemory, finished: Finished, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.WARNING, "knoggin")
    memory.seed(TEXT, namespace="u-maya")
    using(finished, client=memory.client)
    for _ in range(2):
        run("sync", litellm.completion, model="scripted/chat", messages=ASK, user="maya", finished=finished)  # pyright: ignore[reportUnknownMemberType]
    run("sync", completion, model="scripted/chat", messages=ASK, user="maya", finished=finished)  # no warning
    assert [r.getMessage() for r in caplog.records if r.name == "knoggin"] == [
        "KnogginCallback cannot change a sync LiteLLM call, so this one and later ones carry no memory: "
        "call knoggin.litellm.completion instead"
    ]
    assert [len(notes_of(c.messages[-1])) for c in scripted.calls] == [0, 0, 1]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_drop_in_call_is_seen_to_once_whatever_its_recall_found(
    kind: str,
    scripted: Scripted,
    memory: FakeMemory,
    finished: Finished,
    recalls: list[dict[str, Any]],
    caplog: pytest.LogCaptureFixture,
) -> None:
    caplog.set_level(logging.WARNING, "knoggin")
    memory.seed(TEXT, namespace="u-maya")
    using(finished, client=memory.client)
    memory.fail_next("unavailable")  # the drop-in's recall fails
    run(kind, drop_in(kind), model="scripted/chat", messages=ASK, user="maya", finished=finished)
    blank = [{"role": "user", "content": " "}]  # nothing to recall by
    run(kind, drop_in(kind), model="scripted/chat", messages=blank, user="maya", finished=finished)
    # The callback recalls no second time, and never says that a drop-in's call carried no memory.
    assert recalls == [] and [c.messages for c in scripted.calls] == [ASK, blank]
    assert [c.metadata[IDS] for c in scripted.calls] == [[], []]
    assert logs(caplog) == ["WARNING"]  # the outage, once


def test_the_sync_warning_is_only_for_a_chat_call(
    scripted: Scripted, memory: FakeMemory, finished: Finished, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.WARNING, "knoggin")
    using(finished, client=memory.client)
    embed: Callable[..., Any] = litellm.embedding  # pyright: ignore[reportUnknownMemberType]
    run(
        "sync",
        embed,
        model="openai/text-embedding-3-small",
        input=["Maya"],
        mock_response=[0.0, 1.0],
        finished=finished,
    )
    assert logs(caplog) == []  # a call type no drop-in serves
    run("sync", litellm.completion, model="scripted/chat", messages=ASK, finished=finished)  # pyright: ignore[reportUnknownMemberType]
    assert [r.getMessage() for r in caplog.records if r.name == "knoggin"] == [SYNC]


def test_the_callback_swallows_what_goes_wrong_and_the_call_goes_ahead(
    scripted: Scripted, memory: FakeMemory, finished: Finished, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.WARNING, "knoggin")

    def broken(request: Any) -> str:
        raise RuntimeError("a bug in the user function")

    using(finished, client=memory.client, user=broken, ingest="scripted/extractor")
    for _ in range(2):
        assert acall(finished, model="scripted/chat", messages=ASK).choices[0].message.content == "Done."
    assert [c.messages for c in scripted.calls] == [ASK, ASK]
    # Every time, never quiet: the recall before each call and `ingest` after it, once each.
    assert logs(caplog) == ["ERROR"] * 4


def test_a_user_function_that_names_no_one_makes_no_request(
    scripted: Scripted,
    memory: FakeMemory,
    finished: Finished,
    recalls: list[dict[str, Any]],
    caplog: pytest.LogCaptureFixture,
) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")

    def nobody(request: Request) -> str | None:
        return None

    using(finished, client=memory.client, user=nobody, ingest="scripted/extractor")
    acall(finished, model="scripted/chat", messages=ASK, user="maya")
    assert recalls == [] and memory.stored == []
    assert [c.model for c in scripted.calls] == ["chat"]  # no extraction call
    assert logs(caplog) == ["DEBUG", "DEBUG"]  # the recall before the call and `ingest` after it, once each


def test_a_user_or_namespace_function_of_the_request_picks_the_memory(
    scripted: Scripted, memory: FakeMemory, finished: Finished
) -> None:
    memory.seed(TEXT, namespace="u-maya")
    memory.seed("Maya should eat with the team", namespace="team")

    def team(request: Request) -> str | None:
        return str(request.data["metadata"]["team"])

    using(finished, client=memory.client, namespace=team, ingest="scripted/extractor")
    scripted.answers = ["Lentils.", extracted("Maya likes lentils")]
    with knoggin.scope(user="maya"):  # the callback's own namespace beats an open scope
        acall(finished, model="scripted/chat", messages=ASK, metadata={"team": "team"})
    content = scripted.calls[0].messages[-1]["content"]
    assert "Maya should eat with the team" in content and TEXT not in content
    # After the answer the function sees the call as before it, and the turn is saved in the same namespace.
    assert [(m.namespace, m.summary) for m in memory.stored] == [("team", "Maya likes lentils")]


@pytest.mark.parametrize(
    "options",
    [
        {"limit": 0},
        {"limit": 101},
        {"user": "maya", "namespace": "team"},
        {"user": ""},
        {"namespace": 3},
        {"client": "http://localhost"},
        {"ingest": 3},
        {"ingest": " "},
    ],
)
def test_a_wrong_option_fails_when_the_callback_is_made(options: dict[str, Any]) -> None:
    with pytest.raises(ConfigurationError):
        KnogginCallback(**options)


def test_a_client_of_one_end_user_takes_no_other(memory: FakeMemory) -> None:
    with pytest.raises(ConfigurationError, match="one end user already"):
        KnogginCallback(client=memory.client.for_user("maya"), user="bob")


# --- `ingest`: each finished call's new turn, saved at once ---------------------------------------------


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_ingest_saves_each_finished_calls_new_turn_at_once(
    kind: str, scripted: Scripted, memory: FakeMemory, finished: Finished
) -> None:
    using(finished, client=memory.client, ingest="scripted/extractor")
    scripted.answers = ["Lentils.", extracted("Maya likes lentils")]
    # A sync call is served by the drop-in, an async one by the callback itself.
    call = completion if kind == "sync" else litellm.acompletion  # pyright: ignore[reportUnknownMemberType]
    run(kind, call, model="scripted/chat", messages=ASK, user="maya", finished=finished)
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", "Maya likes lentils")]
    chat, extraction = scripted.calls
    assert chat.model == "chat" and extraction.model == "extractor"
    # The extraction call is the model's own: marked, never given notes, and not ingested again.
    assert extraction.metadata[_flows.OWN_CALL] is True
    assert not any(_render.find(m["content"]) for m in extraction.messages)
    assert json.loads(extraction.messages[-1]["content"])["conversation"] == [
        {"role": "user", "content": "What should Maya eat?"},
        {"role": "assistant", "content": "Lentils."},
    ]
    assert extraction.optional_params["response_format"] == _flows.RESPONSE_FORMAT


def test_ingest_saves_the_turn_of_a_sync_litellm_call_too(
    scripted: Scripted, memory: FakeMemory, finished: Finished, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.WARNING, "knoggin")
    memory.seed(TEXT, namespace="u-maya")
    using(finished, client=memory.client, ingest="scripted/extractor")
    scripted.answers = ["Lentils.", extracted("Maya likes lentils")]
    run("sync", litellm.completion, model="scripted/chat", messages=ASK, user="maya", finished=finished)  # pyright: ignore[reportUnknownMemberType]
    assert [(m.namespace, m.summary) for m in memory.stored] == [("u-maya", "Maya likes lentils")]
    chat, extraction = scripted.calls
    assert chat.messages == ASK  # LiteLLM lets no hook change a sync call
    assert extraction.metadata[_flows.OWN_CALL] is True
    assert json.loads(extraction.messages[-1]["content"])["conversation"] == [
        {"role": "user", "content": "What should Maya eat?"},
        {"role": "assistant", "content": "Lentils."},
    ]
    assert [r.getMessage() for r in caplog.records if r.name == "knoggin"] == [SYNC]


def test_redacted_messages_are_never_ingested(scripted: Scripted, memory: FakeMemory, finished: Finished) -> None:
    litellm.turn_off_message_logging = True
    using(finished, client=memory.client, ingest="scripted/extractor")
    acall(finished, model="scripted/chat", messages=ASK, user="maya")
    assert [c.model for c in scripted.calls] == ["chat"] and memory.stored == []


def test_ingest_with_a_read_only_key_stops_calling_its_model_after_one_warning(
    scripted: Scripted, finished: Finished, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.WARNING, "knoggin")
    with fake(read_only=True) as memory:
        using(finished, client=memory.client, ingest="scripted/extractor")
        for _ in range(3):
            scripted.answers = ["Lentils.", extracted("Maya likes lentils")]
            acall(finished, model="scripted/chat", messages=ASK, user="maya")
        assert memory.stored == []
    assert [c.model for c in scripted.calls] == ["chat", "extractor", "chat", "chat"]
    assert logs(caplog) == ["WARNING"]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_litellm_takes_the_extraction_call_a_json_schema_and_metadata(kind: str, scripted: Scripted) -> None:
    """The extraction model's call, as `client.extract` makes it with a model name, through LiteLLM itself."""
    scripted.answers = [extracted("Maya likes lentils")]
    with fake() as memory:
        c = memory.client if kind == "sync" else memory.async_client
        found = run(kind, c.extract, [{"role": "user", "content": "Maya likes lentils"}], model="scripted/extractor")
    assert [m.summary for m in found] == ["Maya likes lentils"]
    (call,) = scripted.calls
    assert call.optional_params["response_format"] == _flows.RESPONSE_FORMAT
    assert call.optional_params["response_format"]["json_schema"]["strict"] is True
    assert call.metadata[_flows.OWN_CALL] is True
    # And on LiteLLM's own OpenAI path, which checks the arguments before its mock answers.
    answer = run(
        kind,
        litellm_call(kind),
        model="openai/gpt-4o-mini",
        messages=[{"role": "user", "content": "Maya likes lentils"}],
        response_format=_flows.RESPONSE_FORMAT,
        metadata={_flows.OWN_CALL: True},
        mock_response=extracted("Maya likes lentils"),
    )
    assert _flows._content(answer) == extracted("Maya likes lentils")
