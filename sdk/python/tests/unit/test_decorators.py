# SPDX-License-Identifier: Apache-2.0
"""`@knoggin.recall` and `@knoggin.remember`: what they send, what fails when they are applied, what fails
open, the read-only key, the default client and whose memory they use."""

from __future__ import annotations

import asyncio
import contextlib
import inspect
import json
import logging
from collections.abc import Callable, Iterator
from datetime import UTC, datetime
from pathlib import Path
from typing import TYPE_CHECKING, Any, assert_type, cast

import httpx
import pytest
import respx
from pydantic import BaseModel

import knoggin
from knoggin import AsyncClient, Client, NewMemory, Recalled, _decorators, _scope, _tools
from knoggin._fake import STATUS
from knoggin.testing import fake

from .conftest import BASE, COMPACT, KEY, STORED, error, requests

TEXT = "Maya keeps her passport in the blue drawer"
QUERY = "where is the passport kept"
HIT = {"memories": [COMPACT], "count": 1}


class Seat(BaseModel):
    person: str
    seat: str


@pytest.fixture(autouse=True)
def fresh(monkeypatch: pytest.MonkeyPatch) -> None:
    """No default client and no read-only warning carried over from another test."""
    monkeypatch.setattr(_scope, "_default", None)
    monkeypatch.setattr(_scope, "_made", {})
    monkeypatch.setattr(_decorators, "_warned", False)


def make(kind: str, **kwargs: Any) -> Any:
    return (Client if kind == "sync" else AsyncClient)(base_url=BASE, api_key=KEY, **kwargs)


def run(result: Any) -> Any:
    return asyncio.run(result) if inspect.iscoroutine(result) else result


def failing(code: str, reason: str | None = None) -> dict[str, Any]:
    """An error answer whose message quotes the memory, the query and the key: none may reach a log line."""
    extra = {"reason": reason} if reason else {}
    return {"status_code": STATUS[code], "json": error(code, f"refused: {TEXT} {QUERY} {KEY}", **extra)}


def answers(route: respx.Route, answer: Any) -> None:
    if isinstance(answer, Exception):
        route.mock(side_effect=answer)
    else:
        route.respond(**answer)


def batch(n: int = 1, namespace: str = "default") -> dict[str, Any]:
    stored = {**STORED, "namespace": namespace}
    return {
        "results": [{"index": i, "status": "ok", "memory": stored} for i in range(n)],
        "stored": n,
        "errors": 0,
    }


def answering(kind: str, **options: Any) -> Callable[..., Any]:
    """A function under @recall that hands back the memories it was given."""
    if kind == "sync":

        def answer(question: str, memories: Recalled = Recalled()) -> Recalled:
            return memories

        return knoggin.recall(**options)(answer) if options else knoggin.recall(answer)

    async def aanswer(question: str, memories: Recalled = Recalled()) -> Recalled:
        return memories

    return knoggin.recall(**options)(aanswer) if options else knoggin.recall(aanswer)


def keeping(kind: str, value: Any, **options: Any) -> Callable[..., Any]:
    """A function under @remember that returns `value`."""
    if kind == "sync":

        def decide(topic: str) -> Any:
            return value

        return knoggin.remember(**options)(decide) if options else knoggin.remember(decide)

    async def adecide(topic: str) -> Any:
        return value

    return knoggin.remember(**options)(adecide) if options else knoggin.remember(adecide)


KINDS = pytest.mark.parametrize("kind", ["sync", "async"])


# --- @recall -----------------------------------------------------------------------------------------


@KINDS
def test_recall_passes_the_memories_in(api: respx.MockRouter, kind: str) -> None:
    route = api.post("/v1/recall").respond(json=HIT, headers={"Knoggin-Request-Id": "r1"})
    got = run(answering(kind, client=make(kind))(QUERY))
    assert isinstance(got, Recalled) and got.ids == [COMPACT["id"]] and got.request_id == "r1"
    [sent] = requests(route)
    # Automatic recall is not use, and it brings back 5 memories by default.
    assert json.loads(sent.content) == {
        "query": QUERY,
        "limit": 5,
        "depth": 0,
        "detail": "compact",
        "recordAccess": False,
    }
    # Two seconds for the whole call.
    assert sent.extensions["timeout"] == {"connect": 2.0, "read": 2.0, "write": 2.0, "pool": 2.0}


@KINDS
def test_recall_options_reach_the_request(api: respx.MockRouter, kind: str) -> None:
    route = api.post("/v1/recall").respond(json=HIT)
    run(answering(kind, client=make(kind), limit=9, tags=["travel", "work"])(QUERY))
    sent = json.loads(requests(route)[0].content)
    assert (sent["limit"], sent["tags"]) == (9, ["travel", "work"])


@KINDS
def test_an_automatic_recall_is_never_retried(api: respx.MockRouter, kind: str) -> None:
    route = api.post("/v1/recall").respond(**failing("unavailable"))
    got = run(answering(kind, client=make(kind, max_retries=5))(QUERY))
    assert got.degraded == "unavailable"
    assert len(requests(route)) == 1


def test_the_question_is_the_first_str_parameter_by_default(api: respx.MockRouter) -> None:
    route = api.post("/v1/recall").respond(json=HIT)

    @knoggin.recall(client=make("sync"))
    def answer(n: int, memories: Recalled = Recalled(), *, topic: str = "seats", question: str = "no") -> Recalled:
        return memories

    answer(3)
    answer(3, topic="passport")
    assert [json.loads(r.content)["query"] for r in requests(route)] == ["seats", "passport"]


def test_query_names_the_parameter_or_is_a_function_of_the_arguments(api: respx.MockRouter) -> None:
    route = api.post("/v1/recall").respond(json=HIT)

    @knoggin.recall(query="question", client=make("sync"))
    def named(topic: str, question: str = "default question", memories: Recalled = Recalled()) -> Recalled:
        return memories

    def both(a: str, b: str) -> str:
        return f"{a} and {b}"

    @knoggin.recall(query=both, client=make("sync"))
    def computed(a: str, b: str, memories: Recalled = Recalled()) -> Recalled:
        return memories

    named("t", "where")
    named("t")
    computed("seats", b="meals")
    assert [json.loads(r.content)["query"] for r in requests(route)] == [
        "where",
        "default question",
        "seats and meals",
    ]


@KINDS
def test_the_query_is_cut_to_4096_bytes(api: respx.MockRouter, kind: str) -> None:
    route = api.post("/v1/recall").respond(json=HIT)
    got = run(answering(kind, client=make(kind))("a" + "é" * 3000))  # 6,001 bytes
    sent = json.loads(requests(route)[0].content)["query"]
    # Cut on a character boundary: the "a" and 2,047 two-byte characters.
    assert sent == "a" + "é" * 2047 and len(sent.encode()) == 4095
    assert got.query == sent


@KINDS
def test_no_question_means_no_recall(api: respx.MockRouter, kind: str) -> None:
    route = api.post("/v1/recall").respond(json=HIT)
    f = answering(kind, client=make(kind))
    for question in ("", "   ", None):
        got = run(f(question))
        assert got == Recalled() and not got
    assert requests(route) == []


@KINDS
def test_memories_the_caller_gives_are_used_as_they_are(api: respx.MockRouter, kind: str) -> None:
    route = api.post("/v1/recall").respond(json=HIT)
    own = Recalled(query="mine")
    f = answering(kind, client=make(kind))
    assert run(f(QUERY, own)) is own
    assert run(f(QUERY, memories=own)) is own
    assert requests(route) == []


def test_recall_on_a_method_and_keyword_only_memories(api: respx.MockRouter) -> None:
    api.post("/v1/recall").respond(json=HIT)

    class Bot:
        @knoggin.recall(client=make("sync"))
        def answer(self, question: str, *, memories: Recalled = Recalled()) -> list[str]:
            return memories.ids

    assert Bot().answer(QUERY) == [COMPACT["id"]]


def test_annotations_that_cannot_be_resolved_still_find_the_parameter(api: respx.MockRouter) -> None:
    api.post("/v1/recall").respond(json=HIT)

    def answer(question: str, other: Missing, memories: knoggin.Recalled = Recalled()) -> list[str]:  # type: ignore[name-defined]  # noqa: F821  # pyright: ignore[reportUndefinedVariable, reportUnknownParameterType]
        return memories.ids

    assert knoggin.recall(client=make("sync"))(cast(Callable[..., list[str]], answer))(QUERY, None) == [COMPACT["id"]]


# A decorator on the wrong kind of function fails when it is applied.


def no_recalled(question: str) -> str:
    return question


def two_recalled(question: str, a: Recalled = Recalled(), b: Recalled = Recalled()) -> str:
    return question


def no_str(n: int, memories: Recalled = Recalled()) -> int:
    return n


def generator(question: str, memories: Recalled = Recalled()) -> Iterator[str]:
    yield question


async def agenerator(question: str, memories: Recalled = Recalled()) -> Any:
    yield question


def plain(question: str, memories: Recalled = Recalled()) -> str:
    return question


WRONG_FUNCTIONS: list[tuple[str, Callable[..., Any], dict[str, Any], str]] = [
    ("no Recalled parameter", no_recalled, {}, "exactly one parameter annotated knoggin.Recalled"),
    ("two Recalled parameters", two_recalled, {}, "found 2"),
    ("no str parameter", no_str, {}, "no str parameter"),
    ("a query that names nothing", plain, {"query": "topic"}, "names no parameter"),
    ("a query that names the memories", plain, {"query": "memories"}, "names no parameter"),
    ("a generator", generator, {}, "generator"),
    ("an async generator", agenerator, {}, "generator"),
]


@pytest.mark.parametrize("row", WRONG_FUNCTIONS, ids=[r[0] for r in WRONG_FUNCTIONS])
def test_recall_on_the_wrong_function_fails_when_applied(
    row: tuple[str, Callable[..., Any], dict[str, Any], str],
) -> None:
    _, fn, options, match = row
    with pytest.raises(TypeError, match=match):
        knoggin.recall(**options)(fn)
    if not options:
        with pytest.raises(TypeError, match=match):
            knoggin.recall(fn)


@pytest.mark.parametrize("fn", [generator, agenerator])
def test_remember_on_a_generator_fails_when_applied(fn: Callable[..., Any]) -> None:
    with pytest.raises(TypeError, match="generator"):
        knoggin.remember(fn)


def test_options_given_by_position_fail_when_applied() -> None:
    with pytest.raises(TypeError, match="by name"):
        knoggin.recall("question")(plain)  # type: ignore[call-overload]  # pyright: ignore[reportCallIssue, reportArgumentType]
    with pytest.raises(TypeError, match="query"):
        knoggin.recall(query=5)  # type: ignore[call-overload]  # pyright: ignore[reportCallIssue, reportArgumentType]


WRONG_OPTIONS: list[dict[str, Any]] = [
    {"on_error": "ignore"},
    {"on_error": None},
    {"client": "https://kg.test"},
    {"tags": "travel"},
    {"tags": [1]},
    {"tags": None},
]


@pytest.mark.parametrize("options", WRONG_OPTIONS, ids=[str(o) for o in WRONG_OPTIONS])
def test_a_wrong_option_fails_when_written(options: dict[str, Any]) -> None:
    with pytest.raises(knoggin.ConfigurationError, match=next(iter(options))):
        knoggin.recall(**options)
    with pytest.raises(knoggin.ConfigurationError, match=next(iter(options))):
        knoggin.remember(**options)


@pytest.mark.parametrize("limit", [0, 101, "5", True])
def test_a_wrong_limit_fails_when_written(limit: Any) -> None:
    with pytest.raises(knoggin.ConfigurationError, match="limit"):
        knoggin.recall(limit=limit)


def test_a_list_of_entities_must_be_strings() -> None:
    with pytest.raises(knoggin.ConfigurationError, match="entities"):
        knoggin.remember(entities="Maya")


REFUSED_LABELS: list[dict[str, Any]] = [
    {"tags": ["Bad Tag!"]},
    {"tags": ["x" * 129]},
    {"tags": [""]},
    {"tags": [f"t{i}" for i in range(65)]},
    {"entities": ["x" * 122]},
    {"entities": [f"e{i}" for i in range(33)]},
]


@pytest.mark.parametrize(
    "options", REFUSED_LABELS, ids=["bad tag", "long tag", "empty tag", "65 tags", "long entity", "33 entities"]
)
def test_labels_the_server_would_refuse_fail_when_written(options: dict[str, Any]) -> None:
    with pytest.raises(knoggin.ConfigurationError, match=next(iter(options))):
        knoggin.remember(**options)
    knoggin.remember(tags=["Travel", "a/b.c:d-e_f"], entities=["x" * 121])  # what the server takes


# Fail open for outages only.

OUTAGES: dict[str, Any] = {
    "down": failing("unavailable"),
    "rate limited": failing("rate_limited"),
    "store locked": failing("store_locked"),
    "store full": failing("resource_exhausted", "quota"),
    "server error": failing("internal"),
    "no answer": httpx.ConnectError("refused"),
    "slow": httpx.ReadTimeout("slow"),
}


@KINDS
@pytest.mark.parametrize("answer", list(OUTAGES.values()), ids=list(OUTAGES))
def test_an_outage_gives_empty_memories_and_one_warning(
    api: respx.MockRouter, kind: str, answer: Any, caplog: pytest.LogCaptureFixture
) -> None:
    answers(api.post("/v1/recall"), answer)
    caplog.set_level(logging.DEBUG, "knoggin")
    got = run(answering(kind, client=make(kind))(QUERY))
    assert isinstance(got, Recalled) and not got
    assert (got.degraded, got.query) == ("unavailable", QUERY)
    assert [r.levelno for r in caplog.records] == [logging.WARNING]


FAULTS: dict[str, tuple[Any, type[Exception]]] = {
    "expired key": (failing("unauthenticated"), knoggin.AuthenticationError),
    "removed account": (failing("permission_denied", "account_removed"), knoggin.PermissionDeniedError),
    "not allowed": (failing("permission_denied"), knoggin.PermissionDeniedError),
    "refused argument": (failing("invalid_argument"), knoggin.InvalidRequestError),
    "unknown namespace": (failing("not_found"), knoggin.NotFoundError),
}


@KINDS
@pytest.mark.parametrize("on_error", ["skip", "raise"])
@pytest.mark.parametrize("fault", list(FAULTS.values()), ids=list(FAULTS))
def test_a_wrong_key_or_request_always_raises(
    api: respx.MockRouter, kind: str, on_error: str, fault: tuple[Any, type[Exception]]
) -> None:
    answer, cls = fault
    answers(api.post("/v1/recall"), answer)
    with pytest.raises(cls):
        run(answering(kind, client=make(kind), on_error=on_error)(QUERY))


@KINDS
@pytest.mark.parametrize("answer", list(OUTAGES.values()), ids=list(OUTAGES))
def test_with_raise_an_outage_raises(api: respx.MockRouter, kind: str, answer: Any) -> None:
    answers(api.post("/v1/recall"), answer)
    with pytest.raises(knoggin.KnogginError):
        run(answering(kind, client=make(kind), on_error="raise")(QUERY))


@KINDS
def test_a_daemon_that_is_not_running_raises(kind: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("KNOGGIN_HOME", str(tmp_path))
    with pytest.raises(knoggin.ConfigurationError, match="knoggin start"):
        run(answering(kind)(QUERY))
    with pytest.raises(knoggin.ConfigurationError, match="knoggin start"):
        run(keeping(kind, TEXT)("t"))


@KINDS
def test_require_scope_without_one_raises(api: respx.MockRouter, kind: str) -> None:
    recalls, saves = api.post("/v1/recall").respond(json=HIT), api.post("/v1/memories/batch").respond(json=batch())
    c = make(kind, require_scope=True)
    with pytest.raises(knoggin.ConfigurationError, match="require_scope"):
        run(answering(kind, client=c)(QUERY))
    with pytest.raises(knoggin.ConfigurationError, match="require_scope"):
        run(keeping(kind, TEXT, client=c)("t"))
    assert requests(recalls) == requests(saves) == []
    with knoggin.scope(user="maya"):
        run(answering(kind, client=c)(QUERY))
        run(keeping(kind, TEXT, client=c)("t"))
    assert len(requests(recalls)) == len(requests(saves)) == 1


# --- @remember ---------------------------------------------------------------------------------------


@KINDS
def test_remember_saves_a_str_and_returns_it(api: respx.MockRouter, kind: str) -> None:
    route = api.post("/v1/memories/batch").respond(json=batch())
    assert run(keeping(kind, TEXT, client=make(kind))("t")) == TEXT
    [sent] = requests(route)
    assert json.loads(sent.content) == {
        "memories": [{"summary": TEXT, "tags": [], "entities": [], "topics": [], "emotions": []}]
    }
    # One request with one idempotency key, in two seconds.
    assert sent.headers["Idempotency-Key"]
    assert sent.extensions["timeout"]["read"] == 2.0


@KINDS
def test_remember_saves_each_kind_of_value_and_passes_it_through(api: respx.MockRouter, kind: str) -> None:
    route = api.post("/v1/memories/batch").respond(json=batch())
    seat = Seat(person="Maya", seat="aisle")
    new = NewMemory(
        summary="Maya is vegetarian",
        full_text="detail",
        tags=["food"],
        created_at=datetime(2026, 11, 2, 10, tzinfo=UTC),
    )
    values: list[Any] = [new, seat, [TEXT, new, seat]]
    for value in values:
        assert run(keeping(kind, value, client=make(kind), tags=["travel", "food"], entities=["Maya"])("t")) is value
    sent = [json.loads(r.content)["memories"] for r in requests(route)]
    as_new = {
        "summary": "Maya is vegetarian",
        "fullText": "detail",
        "tags": ["food", "travel"],
        "entities": ["Maya"],
        "topics": [],
        "emotions": [],
        "createdAt": "2026-11-02T10:00:00Z",
    }
    as_model = {
        "summary": 'Seat {"person":"Maya","seat":"aisle"}',
        "fullText": '{"person":"Maya","seat":"aisle"}',
        "tags": ["type/seat", "travel", "food"],
        "entities": ["Maya"],
        "topics": [],
        "emotions": [],
    }
    as_str = {"summary": TEXT, "tags": ["travel", "food"], "entities": ["Maya"], "topics": [], "emotions": []}
    assert sent == [[as_new], [as_model], [as_str, as_new, as_model]]


@KINDS
@pytest.mark.parametrize("value", [None, [], "", " \n", ["", " "]])
def test_nothing_returned_saves_nothing(api: respx.MockRouter, kind: str, value: Any) -> None:
    route = api.post("/v1/memories/batch").respond(json=batch())
    assert run(keeping(kind, value, client=make(kind))("t")) == value
    assert requests(route) == []


@KINDS
@pytest.mark.parametrize("value", [3, {"summary": TEXT}, (TEXT,), [TEXT, [TEXT]], [TEXT, 3]])
def test_another_return_type_raises(api: respx.MockRouter, kind: str, value: Any) -> None:
    route = api.post("/v1/memories/batch").respond(json=batch())
    with pytest.raises(TypeError, match="returned"):
        run(keeping(kind, value, client=make(kind))("t"))
    assert requests(route) == []


def decide(topic: str, *, detail: int = 1) -> str:
    return f"{topic} {detail}"


async def adecide(topic: str, *, detail: int = 1) -> str:
    return f"{topic} {detail}"


@pytest.mark.parametrize("fn", [decide, adecide])
def test_remember_passes_the_arguments_and_keeps_the_signature(api: respx.MockRouter, fn: Callable[..., Any]) -> None:
    route = api.post("/v1/memories/batch").respond(json=batch())
    f = knoggin.remember(client=make("sync"))(fn)
    assert run(f("seats", detail=2)) == "seats 2"
    assert json.loads(requests(route)[0].content)["memories"][0]["summary"] == "seats 2"
    assert inspect.signature(f) == inspect.signature(fn) and f.__name__ == fn.__name__
    assert inspect.iscoroutinefunction(f) == inspect.iscoroutinefunction(fn)


# Saves that fail: one row per case, under "skip".
SAVE_ROWS: list[tuple[str, Any, int]] = [
    ("store full", failing("resource_exhausted", "quota"), logging.ERROR),
    ("rate limited", failing("rate_limited"), logging.WARNING),
    ("store locked", failing("store_locked"), logging.WARNING),
    ("outcome unknown", failing("unavailable"), logging.WARNING),
    ("no answer", httpx.ConnectError("refused"), logging.WARNING),
    ("refused argument", failing("invalid_argument"), logging.ERROR),
    ("too large", failing("payload_too_large"), logging.ERROR),
]


@KINDS
@pytest.mark.parametrize("row", SAVE_ROWS, ids=[r[0] for r in SAVE_ROWS])
def test_a_save_that_fails_is_logged_and_the_value_returned(
    api: respx.MockRouter, kind: str, row: tuple[str, Any, int], caplog: pytest.LogCaptureFixture
) -> None:
    _, answer, level = row
    route = api.post("/v1/memories/batch")
    answers(route, answer)
    caplog.set_level(logging.DEBUG, "knoggin")
    assert run(keeping(kind, TEXT, client=make(kind, max_retries=3))("t")) == TEXT
    assert len(requests(route)) == 1  # never retried
    assert [r.levelno for r in caplog.records] == [level]


# A save refused with no reason is the read-only key, below; one refused for what it holds is logged, above.
SAVE_FAULTS = {k: v for k, v in FAULTS.items() if k not in ("not allowed", "refused argument")}


@KINDS
@pytest.mark.parametrize("fault", list(SAVE_FAULTS.values()), ids=list(SAVE_FAULTS))
def test_a_save_refused_for_its_key_or_request_raises(
    api: respx.MockRouter, kind: str, fault: tuple[Any, type[Exception]]
) -> None:
    answer, cls = fault
    answers(api.post("/v1/memories/batch"), answer)
    with pytest.raises(cls):
        run(keeping(kind, TEXT, client=make(kind))("t"))


@KINDS
def test_a_memory_the_server_refuses_in_a_list_is_logged_or_raised(
    api: respx.MockRouter, kind: str, caplog: pytest.LogCaptureFixture
) -> None:
    refused = {"code": "invalid_argument", "message": f"too long: {TEXT}", "field": "summary"}
    api.post("/v1/memories/batch").respond(
        json={
            "results": [
                {"index": 0, "status": "ok", "memory": STORED},
                {"index": 1, "status": "error", "error": refused},
            ],
            "stored": 1,
            "errors": 1,
        }
    )
    value = [TEXT, "x" * 70_000]
    caplog.set_level(logging.DEBUG, "knoggin")
    assert run(keeping(kind, value, client=make(kind))("t")) is value
    [record] = caplog.records
    assert record.levelno == logging.ERROR and "1 of 2 memories were not saved" in record.getMessage()
    assert TEXT not in record.getMessage()
    with pytest.raises(knoggin.InvalidRequestError, match="1 of 2 memories were not saved") as e:
        run(keeping(kind, value, client=make(kind), on_error="raise")("t"))
    assert (e.value.code, e.value.field) == ("invalid_argument", "summary")


@KINDS
def test_a_str_over_the_summary_limit_keeps_the_whole_text_as_full_text(kind: str) -> None:
    straddle = "x" * 1999 + "é" * 5  # the second byte of the first é is byte 2,000
    cases = {
        "x" * 2000: ("x" * 2000, None),
        "x" * 2001: ("x" * 2000, "x" * 2001),
        straddle: ("x" * 1999, straddle),
    }
    with fake() as memory:
        for value, _ in cases.items():
            assert run(keeping(kind, value)("t")) is value
        got = [(m.summary, m.full_text) for m in memory.stored]
    assert got == list(cases.values())
    assert len((got[2][0] or "").encode()) == 1999  # valid UTF-8, cut before the character


@KINDS
def test_a_str_over_the_full_text_limit_is_logged_and_saves_nothing(
    kind: str, caplog: pytest.LogCaptureFixture
) -> None:
    value = "x" * 65_537
    caplog.set_level(logging.DEBUG, "knoggin")
    with fake() as memory:
        assert run(keeping(kind, value)("t")) is value
        assert memory.stored == []
    assert [r.levelno for r in caplog.records] == [logging.ERROR]


@KINDS
def test_the_fake_refusing_what_a_function_returned_costs_no_value(kind: str, caplog: pytest.LogCaptureFixture) -> None:
    long, many, blanks = "x" * 70_000, [TEXT] * 101, [" ", TEXT, ""]
    caplog.set_level(logging.DEBUG, "knoggin")
    with fake() as memory:
        assert run(keeping(kind, "")("t")) == ""
        assert run(keeping(kind, long)("t")) is long  # a str over 65,536 bytes
        assert run(keeping(kind, many)("t")) is many  # more than 100 memories in one request
        assert run(keeping(kind, blanks)("t")) is blanks  # the blank ones are left out
        assert [m.summary for m in memory.stored] == [TEXT]
    assert [r.levelno for r in caplog.records] == [logging.ERROR, logging.ERROR]


@KINDS
def test_with_raise_a_failed_save_raises(api: respx.MockRouter, kind: str) -> None:
    route = api.post("/v1/memories/batch")
    answers(route, failing("permission_denied"))
    f = keeping(kind, TEXT, client=make(kind), on_error="raise")
    for _ in range(2):  # a read-only key is not remembered: every call asks and raises
        with pytest.raises(knoggin.PermissionDeniedError):
            run(f("t"))
    assert len(requests(route)) == 2
    answers(route, failing("rate_limited"))
    with pytest.raises(knoggin.RateLimitedError):
        run(f("t"))
    answers(route, failing("invalid_argument"))
    with pytest.raises(knoggin.InvalidRequestError):
        run(f("t"))


@KINDS
def test_a_read_only_key_returns_the_value_warns_once_and_then_sends_nothing(
    api: respx.MockRouter, kind: str, caplog: pytest.LogCaptureFixture
) -> None:
    route = api.post("/v1/memories/batch")
    answers(route, failing("permission_denied"))
    recalls = api.post("/v1/recall").respond(json=HIT)
    caplog.set_level(logging.DEBUG, "knoggin")
    c = make(kind)
    f = keeping(kind, TEXT, client=c)
    for _ in range(3):
        assert run(f("t")) == TEXT
    assert len(requests(route)) == 1
    # Once per process: another read-only client asks once, and says nothing more.
    assert run(keeping(kind, TEXT, client=make(kind))("t")) == TEXT
    assert len(requests(route)) == 2
    assert [r.levelno for r in caplog.records] == [logging.WARNING]
    # The memo holds for copies of the client, and recall still works.
    assert run(keeping(kind, TEXT, client=c.for_user("maya"))("t")) == TEXT
    assert len(requests(route)) == 2
    assert run(answering(kind, client=c)(QUERY)).ids == [COMPACT["id"]]
    assert len(requests(recalls)) == 1


@KINDS
def test_a_tools_read_only_refusal_stops_the_decorators_too(
    api: respx.MockRouter, kind: str, caplog: pytest.LogCaptureFixture
) -> None:
    api.post("/v1/memories").respond(**failing("permission_denied"))
    saves = api.post("/v1/memories/batch").respond(json=batch())
    caplog.set_level(logging.DEBUG, "knoggin")
    c = make(kind)
    store = {f.__name__: f for f in c.tools()}["store_memory"]
    assert run(store(TEXT)) == _tools.READ_ONLY
    assert run(keeping(kind, TEXT, client=c)("t")) == TEXT
    assert requests(saves) == []
    # The tools warn once per client, the decorators once per process.
    assert [r.levelno for r in caplog.records] == [logging.WARNING, logging.WARNING]


# --- Whose memory, and which client ------------------------------------------------------------------


@KINDS
def test_a_users_scope_picks_the_memory_and_records_what_happened(api: respx.MockRouter, kind: str) -> None:
    recalls = api.post("/v1/recall").respond(json=HIT)
    saves = api.post("/v1/memories/batch").respond(json=batch(namespace="u-u_123"))
    c = make(kind, namespace="shared")
    with knoggin.scope(user="u_123") as s:
        run(answering(kind, client=c)(QUERY))
        run(keeping(kind, TEXT, client=c)("t"))
    assert requests(recalls)[0].headers["Knoggin-Namespace"] == "u-u_123"
    assert requests(saves)[0].headers["Knoggin-Namespace"] == "u-u_123"
    assert requests(saves)[0].headers["Knoggin-Create-Namespace"] == "true"
    assert s.recalled.ids == [COMPACT["id"]]
    assert [m.namespace for m in s.stored] == ["u-u_123"]
    assert s.recalled.cited("As noted in [1].") == [*s.recalled]


@KINDS
def test_a_user_client_given_as_client_keeps_its_user(api: respx.MockRouter, kind: str) -> None:
    recalls = api.post("/v1/recall").respond(json=HIT)
    with knoggin.scope(user="bob"):
        run(answering(kind, client=make(kind).for_user("maya"))(QUERY))
    assert requests(recalls)[0].headers["Knoggin-Namespace"] == "u-maya"


@KINDS
def test_the_default_client_is_made_from_the_environment_once(
    api: respx.MockRouter, kind: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("KNOGGIN_BASE_URL", BASE)
    monkeypatch.setenv("KNOGGIN_API_KEY", KEY)
    monkeypatch.setenv("KNOGGIN_NAMESPACE", "env")
    recalls = api.post("/v1/recall").respond(json=HIT)
    f = answering(kind)
    run(f(QUERY))
    run(f(QUERY))
    cls = Client if kind == "sync" else AsyncClient
    made = _scope._made[cls][1]
    assert isinstance(made, cls) and _scope.client_of(cls) is made
    for r in requests(recalls):
        assert (r.headers["Authorization"], r.headers["Knoggin-Namespace"]) == (f"Bearer {KEY}", "env")


@KINDS
def test_a_client_given_beats_the_scope_which_beats_use(api: respx.MockRouter, kind: str) -> None:
    recalls = api.post("/v1/recall").respond(json=HIT)
    used, scoped, given = (make(kind, namespace=n) for n in ("used", "scoped", "given"))
    knoggin.use(used)
    run(answering(kind)(QUERY))
    with knoggin.scope(client=scoped):
        run(answering(kind)(QUERY))
        run(answering(kind, client=given)(QUERY))
    assert [r.headers["Knoggin-Namespace"] for r in requests(recalls)] == ["used", "scoped", "given"]


@KINDS
def test_one_client_serves_sync_and_async_functions(
    api: respx.MockRouter, kind: str, caplog: pytest.LogCaptureFixture
) -> None:
    other = "async" if kind == "sync" else "sync"
    recalls = api.post("/v1/recall").respond(json=HIT)
    saves = api.post("/v1/memories/batch")
    answers(saves, failing("permission_denied"))
    caplog.set_level(logging.DEBUG, "knoggin")
    c = make(kind, namespace="shared").for_user("maya")
    knoggin.use(c)
    # A function of the other kind gets a client of its kind with the same settings, user and memo.
    run(answering(other)(QUERY))
    assert requests(recalls)[0].headers["Knoggin-Namespace"] == "u-maya"
    assert requests(recalls)[0].headers["Authorization"] == f"Bearer {KEY}"
    run(keeping(other, TEXT)("t"))
    assert c._read_only.is_set()
    run(keeping(kind, TEXT)("t"))
    assert len(requests(saves)) == 1
    twin = _scope.client_of(AsyncClient if other == "async" else Client)
    assert twin is _scope.client_of(AsyncClient if other == "async" else Client)
    assert [r.levelno for r in caplog.records] == [logging.WARNING]


def test_the_fake_serves_the_default_client() -> None:
    @knoggin.remember(tags=["travel"])
    def book_trip(person: str, seat: str) -> str:
        return f"{person} prefers {seat} seats"

    @knoggin.recall
    async def answer(question: str, memories: Recalled = Recalled()) -> list[str | None]:
        return [m.summary for m in memories]

    with fake() as memory:
        book_trip("Maya", seat="aisle")
        assert memory.stored[0].summary == "Maya prefers aisle seats"
        assert memory.stored[0].tags == ["travel"]
        assert asyncio.run(answer("Which seats does Maya prefer?")) == ["Maya prefers aisle seats"]
    with fake() as memory:  # a new fake serves a new default client
        book_trip("Ravi", seat="window")
        assert [m.summary for m in memory.stored] == ["Ravi prefers window seats"]


def test_a_read_only_fake_saves_nothing_and_returns_the_value(caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    with fake(read_only=True) as memory:
        assert keeping("sync", TEXT)("t") == TEXT
        assert memory.stored == []
    assert [r.levelno for r in caplog.records] == [logging.WARNING]


@KINDS
def test_no_log_line_holds_the_memory_the_query_or_the_key(
    api: respx.MockRouter, kind: str, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.DEBUG, "knoggin")
    for answer in [*OUTAGES.values(), failing("permission_denied"), failing("invalid_argument")]:
        answers(api.post("/v1/memories/batch"), answer)
        answers(api.post("/v1/recall"), answer)
        c = make(kind)
        with contextlib.suppress(knoggin.KnogginError):  # a refused recall raises
            run(answering(kind, client=c)(QUERY))
        run(keeping(kind, TEXT, client=c)("t"))
    assert caplog.records
    for record in caplog.records:
        line = record.getMessage()
        assert TEXT not in line and QUERY not in line and KEY not in line, line


# --- Types ---------------------------------------------------------------------------------------------


def test_decorated_functions_keep_their_signatures() -> None:
    @knoggin.recall
    def answer(question: str, memories: Recalled = Recalled()) -> str:
        return question

    @knoggin.recall(limit=3)
    async def aanswer(question: str, memories: Recalled = Recalled()) -> str:
        return question

    @knoggin.remember
    def decide(topic: str) -> Seat:
        return Seat(person=topic, seat="aisle")

    @knoggin.remember(tags=["t"])
    async def adecide(topic: str) -> str | None:
        return None

    if TYPE_CHECKING:  # checked by pyright and mypy, never run
        assert_type(answer("q"), str)
        assert_type(answer("q", Recalled()), str)
        assert_type(decide("t"), Seat)
        answer(1)  # type: ignore[arg-type]  # pyright: ignore[reportArgumentType]
        decide()  # type: ignore[call-arg]  # pyright: ignore[reportCallIssue]
        assert_type(asyncio.run(aanswer("q")), str)
        assert_type(asyncio.run(adecide("t")), str | None)
        asyncio.run(aanswer(q=1))  # type: ignore[call-arg]  # pyright: ignore[reportCallIssue]

    assert (answer.__name__, aanswer.__name__, decide.__name__, adecide.__name__) == (
        "answer",
        "aanswer",
        "decide",
        "adecide",
    )
