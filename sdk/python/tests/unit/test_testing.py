# SPDX-License-Identifier: Apache-2.0
"""`knoggin.testing`: the in-memory fake behind the real clients, and `block_real_clients`.

The contract suite runs every call against the fake as a third target; these tests cover what only the
fake has: what it records, seeding, failures on demand, read-only, nesting and the guard.
"""

from __future__ import annotations

import asyncio
import uuid
from datetime import UTC, datetime, timedelta
from typing import Any

import httpx
import pytest

from knoggin import (
    AsyncClient,
    Client,
    ConfigurationError,
    InvalidRequestError,
    NotFoundError,
    PermissionDeniedError,
    RateLimitedError,
    StoreUnavailableError,
    _transport,
)
from knoggin.testing import FakeMemory, block_real_clients, fake

from .conftest import BASE, KEY


def test_every_client_made_inside_talks_to_the_fake_and_what_happened_is_recorded() -> None:
    with fake() as memory:
        mine = Client()  # no daemon is running: the fake needs none
        saved = mine.memories.store("Maya prefers aisle seats", entities=["Maya"])
        hits = memory.client.memories.recall("Which seats does Maya like?")
        assert isinstance(mine._wire.transport, httpx.MockTransport)
    assert [m.summary for m in memory.stored] == ["Maya prefers aisle seats"]
    assert memory.stored[0].id == saved.id
    assert hits.ids == [saved.id]
    assert [(r.query, r.ids) for r in memory.recalls] == [("Which seats does Maya like?", [saved.id])]


def test_a_seeded_memory_is_found_and_is_not_counted_as_stored() -> None:
    with fake() as memory:
        seeded = memory.seed("Maya is vegetarian", tags=["food"], namespace="u-maya")
        got = Client(namespace="u-maya").memories.recall("vegetarian options", tags=["food"])
    assert got.ids == [seeded.id] and got.namespace == "u-maya"
    assert memory.stored == []


def test_fail_next_fails_one_request_with_that_code() -> None:
    with fake() as memory:
        m = memory.seed("x")
        memory.fail_next("not_found")
        with pytest.raises(NotFoundError):
            memory.client.memories.get(m.id)
        assert memory.client.memories.get(m.id).id == m.id
        memory.fail_next("rate_limited", retry_after=0)  # retried, and the retry is served
        assert memory.client.memories.get(m.id).id == m.id
        for _ in range(3):
            memory.fail_next("rate_limited", retry_after=0)
        with pytest.raises(RateLimitedError):
            memory.client.memories.get(m.id)
        with pytest.raises(ValueError, match="not an API error code"):
            memory.fail_next("nope")


def test_a_read_only_fake_refuses_every_write_and_still_recalls() -> None:
    with fake(read_only=True) as memory:
        seeded = memory.seed("Maya prefers aisle seats")
        with pytest.raises(PermissionDeniedError) as caught:
            memory.client.memories.store("not allowed")
        assert caught.value.code == "permission_denied"
        with pytest.raises(PermissionDeniedError):
            memory.client.memories.forget(seeded.id)
        assert memory.client.memories.recall("aisle seats").ids == [seeded.id]
        assert memory.client.memories.get(seeded.id).access_count == 0  # a read-only key records no access
    assert memory.stored == []


def test_the_async_client_and_with_options_copies_use_the_fake() -> None:
    async def flow() -> list[str]:
        with fake() as memory:
            c = AsyncClient()
            await c.namespaces.create("work")
            await c.with_options(namespace="work").memories.store("in work")
            assert [m.summary async for m in memory.async_client.memories.list(namespace="work")] == ["in work"]
            return [m.namespace for m in memory.stored]

    assert asyncio.run(flow()) == ["work"]


def test_fakes_nest_and_the_innermost_serves() -> None:
    with fake() as outer:
        with fake() as inner:
            Client().memories.store("inner")
        Client().memories.store("outer")
    assert ([m.summary for m in outer.stored], [m.summary for m in inner.stored]) == (["outer"], ["inner"])
    assert _transport.doubles == []


def test_block_real_clients_refuses_a_client_made_outside_the_fake(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(_transport, "_blocked", False)
    Client(base_url=BASE)  # allowed before
    block_real_clients()
    for make in (lambda: Client(base_url=BASE), lambda: AsyncClient(base_url=BASE), Client):
        with pytest.raises(ConfigurationError, match=r"outside knoggin\.testing\.fake"):
            make()
    with fake() as memory:
        memory.client.memories.store("inside is fine")
        Client().memories.store("and so is a client made here")
    assert len(memory.stored) == 2


def test_a_client_made_before_the_block_is_refused_too(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(_transport, "_blocked", False)
    early = Client(base_url=BASE)
    copy = early.with_options(namespace="work")
    block_real_clients()
    with fake():
        for c in (early, copy):  # made outside the fake: still real, so refused before anything is sent
            with pytest.raises(ConfigurationError, match=r"outside knoggin\.testing\.fake"):
                c.memories.store("x")


def raw(memory: FakeMemory, method: str, path: str, **kwargs: Any) -> httpx.Response:
    """One request straight to the fake, for what the SDK never sends."""
    return memory._server.handle(httpx.Request(method, f"http://localhost{path}", **kwargs))


def error_of(r: httpx.Response) -> tuple[int, str, str | None]:
    e = r.json()["error"]
    return r.status_code, e["code"], e.get("field")


def test_a_store_refused_for_its_parent_saves_nothing() -> None:
    with fake() as memory:
        with pytest.raises(NotFoundError):
            memory.client.memories.store("orphan", parent_id=str(uuid.uuid4()))
        parent = memory.client.memories.store("parent")
        memory.client.memories.store("child", parent_id=parent.id)
        assert [m.summary for m in memory.client.memories.list()] == ["child", "parent"]
    assert [m.summary for m in memory.stored] == ["parent", "child"]


def test_namespace_names_match_whatever_the_letter_case() -> None:
    with fake() as memory:
        memory.client.namespaces.create("Work")
        saved = memory.client.memories.store("in work", namespace="work", tags=["Travel"])
        upper = memory.client.with_options(namespace="WORK")
        assert upper.memories.recall("work").ids == [saved.id]
        assert [m.id for m in memory.client.memories.list(namespace="wOrK")] == [saved.id]
        assert [(t.tag, t.count) for t in upper.tags.list()] == [("travel", 1)]  # tags are lower-cased
        assert [m.id for m in upper.context().memories] == [saved.id]
        assert memory.client.memories.get(saved.id).namespace == "Work"


def test_an_idempotency_key_is_bound_to_its_namespace() -> None:
    with fake() as memory:
        memory.client.namespaces.create("work")
        body = {"summary": "once"}
        first = raw(memory, "POST", "/v1/memories", json=body, headers={"Idempotency-Key": "k1"})
        again = raw(memory, "POST", "/v1/memories", json=body, headers={"Idempotency-Key": "k1"})
        assert (first.status_code, again.json()) == (201, first.json())
        other = raw(
            memory, "POST", "/v1/memories", json=body, headers={"Idempotency-Key": "k1", "Knoggin-Namespace": "work"}
        )
        assert error_of(other) == (409, "idempotency_conflict", None)


@pytest.mark.parametrize(
    ("method", "path", "kwargs", "field"),
    [
        ("POST", "/v1/memories", {"json": {"summary": "s", "tags": ["t"] * 65}}, "tags"),
        ("POST", "/v1/memories", {"json": {"summary": "s", "tags": [""]}}, "tags"),
        ("POST", "/v1/memories", {"json": {"summary": "s", "tags": ["a b"]}}, "tags"),
        ("POST", "/v1/memories", {"json": {"summary": "s", "tags": ["x" * 129]}}, "tags"),
        ("POST", "/v1/memories", {"json": {"summary": "s", "entities": ["e"] * 33}}, "entities"),
        ("POST", "/v1/memories", {"json": {"summary": "s", "entities": ["e" * 122]}}, "entities"),
        ("POST", "/v1/memories", {"json": {"summary": ""}}, "summary"),
        ("POST", "/v1/memories", {"json": {"summary": "s", "parentId": "nope"}}, "parentId"),
        ("POST", "/v1/memories", {"content": b"not json"}, "body"),
        ("POST", "/v1/memories", {"json": ["a list"]}, "body"),
        ("POST", "/v1/recall", {"json": {"query": "q", "limit": 101}}, "limit"),
        ("POST", "/v1/recall", {"json": {"query": "q", "limit": 0}}, "limit"),
        ("POST", "/v1/recall", {"json": {"query": "q", "limit": 5, "fullTextCount": 6}}, "fullTextCount"),
        ("POST", "/v1/recall", {"json": {"query": "q", "depth": 4}}, "depth"),
        ("POST", "/v1/recall", {"json": {"query": "q", "minStrength": 2}}, "minStrength"),
        ("POST", "/v1/recall", {"json": {"query": "  "}}, "query"),
        ("GET", "/v1/memories", {"params": {"limit": 201}}, "limit"),
        ("GET", "/v1/memories", {"params": {"cursor": "zzz"}}, "cursor"),
        ("GET", "/v1/tags", {"params": {"limit": 0}}, "limit"),
        ("GET", "/v1/tags", {"params": {"cursor": "?"}}, "cursor"),
        ("GET", "/v1/context", {"params": {"limit": 26}}, "limit"),
        ("GET", "/v1/memories/not-a-uuid", {}, "id"),
        ("DELETE", "/v1/memories/not-a-uuid", {}, "id"),
        ("POST", "/v1/memories/forget", {"json": {"ids": ["nope"]}}, "ids"),
        ("POST", "/v1/memories/forget", {"json": {"ids": []}}, "ids"),
        ("POST", "/v1/memories/move", {"json": {"ids": []}}, "destinationNamespace"),
        ("POST", "/v1/memories/batch", {"json": {"memories": []}}, "memories"),
        ("POST", "/v1/namespaces", {"json": {"name": "a b"}}, "name"),
    ],
)
def test_the_documented_limits_are_invalid_arguments(
    method: str, path: str, kwargs: dict[str, Any], field: str
) -> None:
    with fake() as memory:
        memory.seed("one memory")
        assert error_of(raw(memory, method, path, **kwargs)) == (400, "invalid_argument", field)
        assert [m.summary for m in memory.client.memories.list()] == ["one memory"]  # nothing was saved


def test_tags_are_lower_cased_and_limits_hold_through_the_sdk() -> None:
    with fake() as memory:
        saved = memory.client.memories.store("s", tags=["Travel", "a.b:c/d_e-f"])
        assert memory.client.memories.get(saved.id).tags == ["travel", "a.b:c/d_e-f"]
        with pytest.raises(InvalidRequestError) as caught:
            memory.client.memories.recall("q", limit=101)
        assert caught.value.field == "limit"
        with pytest.raises(InvalidRequestError):
            list(memory.client.memories.list(limit=201))
        with pytest.raises(InvalidRequestError) as caught:
            memory.client.memories.get("not-a-uuid")
        assert caught.value.field == "id"


def test_a_read_only_refusal_has_no_reason_and_fail_next_gives_the_one_asked_for() -> None:
    with fake(read_only=True) as memory:
        with pytest.raises(PermissionDeniedError) as caught:
            memory.client.memories.store("x")
        assert caught.value.reason is None
        memory.fail_next("store_locked", reason="decrypting")
        with pytest.raises(StoreUnavailableError) as locked:
            memory.client.namespaces.list()
        assert (locked.value.code, locked.value.reason) == ("store_locked", "decrypting")


def test_bad_seeds_raise_the_sdk_error() -> None:
    with fake() as memory:
        with pytest.raises(InvalidRequestError) as caught:
            memory.seed("")
        assert caught.value.field == "summary"
        with pytest.raises(InvalidRequestError):
            memory.seed("s", tags=["no spaces"])
        assert list(memory.client.memories.list()) == []


def test_the_fake_s_own_clients_ignore_the_environment(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("KNOGGIN_BASE_URL", "https://memory.example.com")
    monkeypatch.setenv("KNOGGIN_API_KEY", KEY)
    monkeypatch.setenv("KNOGGIN_NAMESPACE", "nowhere")
    with fake() as memory:
        for c in (memory.client, memory.async_client):
            assert (c._settings.base_url, c._settings.api_key, c._settings.namespace) == (
                "http://localhost",
                None,
                None,
            )
        assert memory.client.memories.store("lands in default").namespace == "default"


def test_an_import_refuses_a_file_without_the_export_header() -> None:
    with fake() as memory:
        r = raw(memory, "POST", "/v1/import", content=b'{"type":"header","format":"other","version":1}\n')
        assert error_of(r) == (400, "invalid_argument", "body")
        header = b'{"type":"header","format":"knoggin-export","version":1}\n'
        r = raw(memory, "POST", "/v1/import", content=header + b'{"type":"wat"}\nnot json\n[1]\n')
        assert r.status_code == 200
        assert [(e["line"], e["code"]) for e in r.json()["errors"]] == [
            (2, "invalid_argument"),
            (3, "invalid_argument"),
            (4, "invalid_argument"),
        ]


@pytest.mark.parametrize(
    ("item", "status", "field"),
    [
        ({"summary": "   "}, 201, None),  # only an empty summary is refused
        ({"summary": ""}, 400, "summary"),
        ({"summary": "s", "entities": ["e" * 121]}, 201, None),
        ({"summary": "s", "entities": ["e" * 122]}, 400, "entities"),
        ({"summary": "s", "topics": ["t" * 122]}, 201, None),
        ({"summary": "s", "topics": ["t" * 123]}, 400, "topics"),
        ({"summary": "s", "emotions": ["m" * 120]}, 201, None),
        ({"summary": "s", "emotions": ["m" * 121]}, 400, "emotions"),
        ({"summary": "s", "createdAt": "1970-01-01T00:00:00Z"}, 201, None),
        ({"summary": "s", "createdAt": "1969-12-31T23:59:59Z"}, 400, "body"),
        ({"summary": "s", "createdAt": "nope"}, 400, "body"),
        ({"summary": "s", "createdAt": "2099-01-01T00:00:00Z"}, 400, "createdAt"),
    ],
)
def test_a_store_at_the_edge_of_each_limit(item: dict[str, Any], status: int, field: str | None) -> None:
    with fake() as memory:
        r = raw(memory, "POST", "/v1/memories", json=item)
        assert r.status_code == status, r.text
        if field:
            assert error_of(r) == (400, "invalid_argument", field)


def test_a_store_dated_up_to_a_day_ahead_is_kept() -> None:
    with fake() as memory:
        soon = (datetime.now(UTC) + timedelta(hours=23)).isoformat()
        assert raw(memory, "POST", "/v1/memories", json={"summary": "s", "createdAt": soon}).status_code == 201


POLICY = {
    "initialStability": 3.7145,
    "defaultDifficulty": 5.0,
    "phaseThresholds": {"fullToSummary": 0.7, "summaryToGhost": 0.3, "ghostToDelete": 0.05},
    "permastoreThreshold": 1500.0,
    "decayRateMultiplier": None,
}


@pytest.mark.parametrize(
    ("change", "field"),
    [
        ({"initialStability": 0.001}, "initialStability"),
        ({"initialStability": 36501}, "initialStability"),
        ({"defaultDifficulty": 11}, "defaultDifficulty"),
        ({"permastoreThreshold": 0}, "permastoreThreshold"),
        ({"decayRateMultiplier": -1}, "decayRateMultiplier"),
        ({"phaseThresholds": {"fullToSummary": 0.2, "summaryToGhost": 0.3, "ghostToDelete": 0.05}}, "phaseThresholds"),
    ],
)
def test_a_policy_outside_its_ranges_is_refused(change: dict[str, Any], field: str) -> None:
    with fake() as memory:
        r = raw(memory, "PUT", "/v1/namespaces/default/policy", json={**POLICY, **change})
        assert error_of(r) == (400, "invalid_argument", field)
        assert raw(memory, "PUT", "/v1/namespaces/default/policy", json=POLICY).status_code == 200


@pytest.mark.parametrize(
    ("change", "field"),
    [({"initialStability": -1}, "initialStability"), ({"decayRateMultiplier": -1}, "decayRateMultiplier")],
)
def test_a_new_namespace_s_policy_is_checked(change: dict[str, Any], field: str) -> None:
    with fake() as memory:
        r = raw(memory, "POST", "/v1/namespaces", json={"name": "n", **change})
        assert error_of(r) == (400, "invalid_argument", field)
        assert "n" not in {n.name for n in memory.client.namespaces.list()}


def test_an_idempotency_key_compares_the_namespace_as_sent() -> None:
    # A server compares the request as sent: the same namespace in another letter case is another request.
    with fake() as memory:
        memory.client.namespaces.create("Work")
        body = {"summary": "dup"}
        first = raw(
            memory, "POST", "/v1/memories", json=body, headers={"Idempotency-Key": "k", "Knoggin-Namespace": "work"}
        )
        again = raw(
            memory, "POST", "/v1/memories", json=body, headers={"Idempotency-Key": "k", "Knoggin-Namespace": "WORK"}
        )
        assert first.status_code == 201
        assert error_of(again) == (409, "idempotency_conflict", None)
