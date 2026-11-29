# SPDX-License-Identifier: Apache-2.0
"""Whose memory: `user_namespace`, `for_user`, `forget_user`, `scope`, the precedence line, `require_scope`, `use`."""

from __future__ import annotations

import asyncio
import concurrent.futures
import inspect
import json
import random
import string
from collections.abc import Callable
from pathlib import Path
from typing import Any

import httpx
import pytest
import respx

import knoggin
from knoggin import AsyncClient, Client, ConfigurationError, NewMemory, NotFoundError, _scope
from knoggin.models import NamespacePolicy

from .conftest import BASE, COMPACT, CONTEXT, ID, MEMORY, NAMESPACE, POLICY, STORED, error, requests

ANY = "0193a1f2-7c3e-7b1a-9f00-2b6f3c1d9e11"


def run(result: Any) -> Any:
    return asyncio.run(result) if inspect.iscoroutine(result) else result


def make(kind: str, **kwargs: Any) -> Client | AsyncClient:
    return (Client if kind == "sync" else AsyncClient)(base_url=BASE, **kwargs)


# --- user_namespace ---------------------------------------------------------------------------------


@pytest.mark.parametrize(
    ("id", "expected"),
    [
        ("u_123", "u-u_123"),
        ("maya-7", "u-maya-7"),
        ("a" * 60, "u-" + "a" * 60),
    ],
)
def test_a_plain_id_keeps_its_name(id: str, expected: str) -> None:
    assert knoggin.user_namespace(id) == expected


@pytest.mark.parametrize("id", ["Bob", "maya@example.com", "a" * 61, "with space", "ünïcode"])
def test_any_other_id_is_hashed(id: str) -> None:
    name = knoggin.user_namespace(id)
    assert name.startswith("uh-") and len(name) == 43
    assert all(c in "0123456789abcdef" for c in name[3:])


def test_ids_that_differ_only_in_case_never_share_a_namespace() -> None:
    assert len({knoggin.user_namespace(i) for i in ("bob", "Bob", "BOB")}) == 3


def test_the_two_forms_never_collide() -> None:
    rng = random.Random(7)
    alphabet = string.ascii_letters + string.digits + "_-@. "
    seen: dict[str, str] = {}
    for _ in range(5000):
        uid = "".join(rng.choice(alphabet) for _ in range(rng.randint(1, 70)))
        name = knoggin.user_namespace(uid)
        # One name is one ID, in the letter case the server compares by.
        assert seen.setdefault(name.lower(), uid) == uid
        assert name.startswith("u-") != name.startswith("uh-")
    # `u-` is followed by the ID's own first character; `uh-` never follows `u-`.
    assert knoggin.user_namespace("h-x") == "u-h-x" != knoggin.user_namespace("H-x")


def test_an_empty_id_is_refused() -> None:
    with pytest.raises(ConfigurationError):
        knoggin.user_namespace("")
    with pytest.raises(ConfigurationError):
        Client(base_url=BASE).for_user("")


# --- for_user ---------------------------------------------------------------------------------------

USER = "u-maya"


def where(request: httpx.Request) -> dict[str, Any]:
    """Where a request names its namespace: the header, the query and the body."""
    body: dict[str, Any] = json.loads(request.content) if request.content else {}
    return {
        "header": request.headers.get("knoggin-namespace"),
        "create": request.headers.get("knoggin-create-namespace"),
        "query": request.url.params.get("namespace"),
        "body": body.get("namespace"),
    }


# (name, call, method, path, answer, header, query, body, create)
CASES: list[tuple[str, Callable[[Any], Any], str, str, Any, bool, bool, bool, bool]] = [
    ("store", lambda c: c.memories.store("s"), "POST", "/v1/memories", STORED, True, False, False, True),
    (
        "store_many",
        lambda c: c.memories.store_many([NewMemory(summary="a")]),
        "POST",
        "/v1/memories/batch",
        {"results": [{"index": 0, "status": "ok", "memory": STORED}], "stored": 1, "errors": 0},
        True,
        False,
        False,
        True,
    ),
    (
        "recall",
        lambda c: c.memories.recall("q"),
        "POST",
        "/v1/recall",
        {"memories": [], "count": 0},
        True,
        False,
        False,
        False,
    ),
    (
        "list",
        lambda c: c.memories.list(),
        "GET",
        "/v1/memories",
        {"items": [], "nextCursor": None},
        True,
        False,
        False,
        False,
    ),
    ("tags", lambda c: c.tags.list(), "GET", "/v1/tags", {"items": [], "nextCursor": None}, True, False, False, False),
    ("context", lambda c: c.context(), "GET", "/v1/context", CONTEXT, True, False, False, False),
    ("get", lambda c: c.memories.get(ID), "GET", f"/v1/memories/{ID}", MEMORY, True, True, False, False),
    (
        "forget",
        lambda c: c.memories.forget(ID),
        "DELETE",
        f"/v1/memories/{ID}",
        {"id": ID, "deleted": True},
        True,
        True,
        False,
        False,
    ),
    (
        "supersede",
        lambda c: c.memories.supersede(ID, "s"),
        "POST",
        f"/v1/memories/{ID}/supersede",
        STORED,
        True,
        False,
        True,
        False,
    ),
    (
        "reinforce",
        lambda c: c.memories.reinforce(ID),
        "POST",
        f"/v1/memories/{ID}/reinforce",
        {"id": ID, "strength": 1.0, "stability": 9.0, "phase": "full", "isPermastore": False},
        True,
        False,
        True,
        False,
    ),
    (
        "similar",
        lambda c: c.memories.similar(ID),
        "POST",
        f"/v1/memories/{ID}/similar",
        {"items": []},
        True,
        False,
        True,
        False,
    ),
    (
        "forget_many",
        lambda c: c.memories.forget_many([ID]),
        "POST",
        "/v1/memories/forget",
        {"results": [], "deleted": 0},
        True,
        False,
        True,
        False,
    ),
]


async def drain(value: Any) -> Any:
    if inspect.isasyncgen(value):
        return [x async for x in value]
    return await value


def consume(kind: str, value: Any) -> Any:
    if kind == "sync":
        return list(value) if inspect.isgenerator(value) else value
    return asyncio.run(drain(value))


@pytest.mark.parametrize("kind", ["sync", "async"])
@pytest.mark.parametrize("case", CASES, ids=[c[0] for c in CASES])
def test_a_user_client_sends_its_namespace_on_every_call(
    api: respx.MockRouter, kind: str, case: tuple[str, Callable[[Any], Any], str, str, Any, bool, bool, bool, bool]
) -> None:
    _, call, method, path, answer, header, in_query, in_body, create = case
    route = api.request(method, path).respond(200, json=answer)
    consume(kind, call(make(kind, namespace="other").for_user("maya")))
    sent = where(requests(route)[-1])
    assert sent == {
        "header": USER if header else None,
        "create": "true" if create else None,
        "query": USER if in_query else None,
        "body": USER if in_body else None,
    }
    if path == "/v1/context":
        assert requests(route)[-1].url.params.get("namespaces") == "false"


SPANNING: list[tuple[str, Callable[[Any], Any]]] = [
    ("namespaces.list", lambda c: c.namespaces.list()),
    ("namespaces.create", lambda c: c.namespaces.create("x")),
    ("namespaces.stats", lambda c: c.namespaces.stats(USER)),
    ("namespaces.update_policy", lambda c: c.namespaces.update_policy(USER, NamespacePolicy.model_validate(POLICY))),
    ("namespaces.delete", lambda c: c.namespaces.delete(USER)),
    ("move", lambda c: c.memories.move([ID], USER)),
    ("for_user", lambda c: c.for_user("other")),
    ("forget_user", lambda c: c.forget_user("other")),
    ("with_options", lambda c: c.with_options(namespace="other")),
    ("store elsewhere", lambda c: c.memories.store("s", namespace="other")),
    ("recall elsewhere", lambda c: c.memories.recall("q", namespace="other")),
    ("get elsewhere", lambda c: c.memories.get(ID, namespace="other")),
    ("batch elsewhere", lambda c: c.memories.store_many([NewMemory(summary="a", namespace="other")])),
    ("context elsewhere", lambda c: c.context(namespace="other")),
]


@pytest.mark.parametrize("kind", ["sync", "async"])
@pytest.mark.parametrize("case", SPANNING, ids=[c[0] for c in SPANNING])
def test_a_user_client_refuses_calls_that_span_users_and_sends_nothing(
    api: respx.MockRouter, kind: str, case: tuple[str, Callable[[Any], Any]]
) -> None:
    route = api.route().respond(200, json={})
    with pytest.raises(ConfigurationError, match="one end user"):
        consume(kind, case[1](make(kind).for_user("maya")))
    assert route.call_count == 0


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_user_client_refuses_export_and_import(api: respx.MockRouter, kind: str, tmp_path: Path) -> None:
    route = api.route().respond(200, json={})
    c = make(kind).for_user("maya")
    with pytest.raises(ConfigurationError):
        run(c.export(tmp_path / "x.jsonl"))
    (tmp_path / "in.jsonl").write_text("{}\n")
    with pytest.raises(ConfigurationError):
        run(c.import_(tmp_path / "in.jsonl"))
    assert route.call_count == 0
    assert not (tmp_path / "x.jsonl").exists()


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_its_own_namespace_named_in_another_case_is_fine(api: respx.MockRouter, kind: str) -> None:
    route = api.post("/v1/memories").respond(201, json=STORED)
    consume(kind, make(kind).for_user("maya").memories.store("s", namespace="U-MAYA"))
    assert where(requests(route)[-1])["body"] == "U-MAYA"


MISSING = error("not_found", "namespace 'u-maya' not found", field="namespace")


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_new_user_reads_as_empty(api: respx.MockRouter, kind: str) -> None:
    api.post("/v1/recall").respond(404, json=MISSING)
    api.get("/v1/memories").respond(404, json=MISSING)
    api.get("/v1/tags").respond(404, json=MISSING)
    fallback = api.get("/v1/context", params={"namespace": "default"}).respond(json=CONTEXT)
    api.get("/v1/context").respond(404, json=MISSING)
    c = make(kind).for_user("maya")
    got = consume(kind, c.memories.recall("q"))
    assert (len(got), got.namespace, got.query) == (0, USER, "q")
    assert consume(kind, c.memories.list()) == []
    assert consume(kind, c.tags.list()) == []
    ctx = consume(kind, c.context())
    assert (ctx.default_namespace, ctx.memories, ctx.namespaces) == (USER, [], [])
    assert ctx.model.name == "Fake model"
    sent = requests(fallback)[-1].url.params
    assert (sent.get("namespaces"), sent.get("limit")) == ("false", "1")


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_memory_that_is_not_there_still_raises(api: respx.MockRouter, kind: str) -> None:
    api.get(f"/v1/memories/{ID}").respond(404, json=error("not_found", "memory not found"))
    api.post("/v1/recall").respond(404, json=error("not_found", "memory not found"))
    with pytest.raises(NotFoundError):
        consume(kind, make(kind).for_user("maya").memories.get(ID))
    with pytest.raises(NotFoundError):
        consume(kind, make(kind).for_user("maya").memories.recall("q"))
    # And a missing namespace raises for a client that is not one user's.
    api.post("/v1/recall").respond(404, json=MISSING)
    with pytest.raises(NotFoundError):
        consume(kind, make(kind).memories.recall("q", namespace="nope"))


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_forget_user_deletes_one_namespace(api: respx.MockRouter, kind: str) -> None:
    route = api.delete(f"/v1/namespaces/{USER}").respond(
        json={"name": USER, "deleted": True, "memoriesDeleted": 2, "edgesRemoved": 1}
    )
    got = consume(kind, make(kind).forget_user("maya"))
    assert (got.name, got.deleted, got.memories_deleted) == (USER, True, 2)
    assert requests(route)[-1].url.params.get("force") == "true"
    api.delete(f"/v1/namespaces/{USER}").respond(404, json=MISSING)
    gone = consume(kind, make(kind).forget_user("maya"))
    assert (gone.name, gone.deleted, gone.memories_deleted) == (USER, False, 0)


# --- scope and the precedence line ------------------------------------------------------------------


def sent_namespace(api: respx.MockRouter, call: Callable[[], Any]) -> dict[str, Any]:
    route = api.post("/v1/recall").respond(json={"memories": [], "count": 0})
    call()
    return where(requests(route)[-1])


def test_the_precedence_line(api: respx.MockRouter, monkeypatch: pytest.MonkeyPatch) -> None:
    plain = Client(base_url=BASE)
    own = Client(base_url=BASE, namespace="own")
    # The server's default: nothing named.
    assert sent_namespace(api, lambda: plain.memories.recall("q"))["header"] is None
    # KNOGGIN_NAMESPACE, read when the client is made.
    monkeypatch.setenv("KNOGGIN_NAMESPACE", "env")
    assert sent_namespace(api, lambda: Client(base_url=BASE).memories.recall("q"))["header"] == "env"
    # The client's own default beats the environment.
    assert sent_namespace(api, lambda: Client(base_url=BASE, namespace="own").memories.recall("q"))["header"] == "own"
    with knoggin.scope(namespace="scoped"):
        # The open scope beats the client's default.
        assert sent_namespace(api, lambda: own.memories.recall("q"))["header"] == "scoped"
        # A call's own namespace beats the scope.
        assert sent_namespace(api, lambda: own.memories.recall("q", namespace="mine"))["body"] == "mine"
        # A client for one end user beats the scope.
        assert sent_namespace(api, lambda: own.for_user("maya").memories.recall("q"))["header"] == USER
        with knoggin.scope(user="bo"):
            # The inner scope wins.
            assert sent_namespace(api, lambda: own.memories.recall("q"))["header"] == "u-bo"
            with knoggin.scope():
                # A scope with neither only records: the one around it still applies.
                assert sent_namespace(api, lambda: own.memories.recall("q"))["header"] == "u-bo"
        assert sent_namespace(api, lambda: own.memories.recall("q"))["header"] == "scoped"
    assert sent_namespace(api, lambda: own.memories.recall("q"))["header"] == "own"


def test_a_user_scope_creates_on_the_first_save_and_a_namespace_scope_does_not(api: respx.MockRouter) -> None:
    route = api.post("/v1/memories").respond(201, json=STORED)
    c = Client(base_url=BASE)
    with knoggin.scope(user="maya"):
        c.memories.store("s")
    with knoggin.scope(namespace="work"):
        c.memories.store("s")
    first, second = requests(route)
    assert (where(first)["create"], where(second)["create"]) == ("true", None)


def test_a_scope_takes_a_user_or_a_namespace_not_both() -> None:
    with pytest.raises(ConfigurationError, match="not both"), knoggin.scope(user="a", namespace="b"):
        pass


def test_a_scope_records_what_was_recalled_and_stored_also_on_outer_scopes(api: respx.MockRouter) -> None:
    other = {**COMPACT, "id": ANY, "summary": "other"}
    api.post("/v1/recall").mock(
        side_effect=[
            httpx.Response(200, json={"memories": [COMPACT], "count": 1}),
            httpx.Response(200, json={"memories": [other, COMPACT], "count": 2}),
        ]
    )
    api.post("/v1/memories").respond(201, json=STORED)
    api.post("/v1/memories/batch").respond(
        json={"results": [{"index": 0, "status": "ok", "memory": STORED}], "stored": 1, "errors": 0}
    )
    c = Client(base_url=BASE)
    with knoggin.scope(user="maya") as outer:
        c.memories.recall("seats")
        with knoggin.scope() as inner:
            c.memories.recall("trips")
            c.memories.store("s")
        c.memories.store_many([NewMemory(summary="a")])
    assert outer.recalled.ids == [ID, ANY]  # each memory once, in order
    assert inner.recalled.ids == [ANY, ID]
    assert ([m.id for m in outer.stored], [m.id for m in inner.stored]) == ([ID, ID], [ID])
    assert knoggin.Recalled() == knoggin.Recalled()  # recording leaves the type alone


def test_a_scope_follows_async_code(api: respx.MockRouter) -> None:
    route = api.post("/v1/recall").respond(json={"memories": [], "count": 0})

    async def flow() -> None:
        c = AsyncClient(base_url=BASE)
        with knoggin.scope(user="maya"):
            await asyncio.gather(c.memories.recall("a"), asyncio.create_task(c.memories.recall("b")))
            await asyncio.to_thread(lambda: Client(base_url=BASE).memories.recall("c"))

    asyncio.run(flow())
    assert [r.headers.get("knoggin-namespace") for r in requests(route)] == [USER, USER, USER]


# --- require_scope ----------------------------------------------------------------------------------


@pytest.mark.parametrize("how", ["argument", "environment"])
def test_require_scope_refuses_an_unscoped_memory_call(
    api: respx.MockRouter, monkeypatch: pytest.MonkeyPatch, how: str
) -> None:
    batch = api.post("/v1/memories/batch").respond(
        json={"results": [{"index": 0, "status": "ok", "memory": STORED}], "stored": 1, "errors": 0}
    )
    route = api.route().respond(200, json={"memories": [], "count": 0, "items": []})
    if how == "environment":
        monkeypatch.setenv("KNOGGIN_REQUIRE_SCOPE", "1")
        c = Client(base_url=BASE, namespace="default-is-not-enough")
    else:
        c = Client(base_url=BASE, namespace="default-is-not-enough", require_scope=True)
    for call in (
        lambda: c.memories.recall("q"),
        lambda: c.memories.store("s"),
        lambda: c.memories.get(ID),
        lambda: list(c.memories.list()),
        lambda: c.context(),
        lambda: c.memories.store_many([NewMemory(summary="a"), NewMemory(summary="b", namespace="x")]),
    ):
        with pytest.raises(ConfigurationError, match="require_scope"):
            call()
    assert route.call_count == batch.call_count == 0
    # Named, scoped, or one user's: allowed. Calls across namespaces are not memory calls.
    c.memories.recall("q", namespace="x")
    c.memories.store_many([NewMemory(summary="a", namespace="x")])
    with knoggin.scope(user="maya"):
        c.memories.recall("q")
    c.for_user("maya").memories.recall("q")
    c.namespaces.list()
    assert (route.call_count, batch.call_count) == (4, 1)


def test_a_scope_lost_in_a_bare_thread_pool_raises_under_require_scope(api: respx.MockRouter) -> None:
    route = api.post("/v1/recall").respond(json={"memories": [], "count": 0})
    c = Client(base_url=BASE, require_scope=True)
    with knoggin.scope(user="maya"), concurrent.futures.ThreadPoolExecutor(1) as pool:
        future = pool.submit(lambda: c.memories.recall("q"))
        with pytest.raises(ConfigurationError, match="require_scope"):
            future.result()
    assert route.call_count == 0


# --- use --------------------------------------------------------------------------------------------


def test_use_sets_the_default_client_once(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(_scope, "_default", None)
    first, second = Client(base_url=BASE), Client(base_url=BASE)
    assert _scope.default_client() is None
    knoggin.use(first)
    knoggin.use(first)  # the same client again is fine
    assert _scope.default_client() is first
    with pytest.raises(ConfigurationError, match="already"):
        knoggin.use(second)
    with knoggin.scope(client=second):
        assert _scope.default_client() is second
    assert _scope.default_client() is first


def test_the_namespace_list_needs_no_scope(api: respx.MockRouter) -> None:
    api.get("/v1/namespaces").respond(json={"items": [NAMESPACE]})
    assert Client(base_url=BASE, require_scope=True).namespaces.list()[0].name == "work"
