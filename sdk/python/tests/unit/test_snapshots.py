# SPDX-License-Identifier: Apache-2.0
from __future__ import annotations

import asyncio
import json
from datetime import datetime
from typing import Any

import httpx
import pytest
import respx

from knoggin import (
    AsyncClient,
    Client,
    ConfigurationError,
    KnogginTimeoutError,
    NotFoundError,
    RestoreFailed,
    ScopeRestore,
    WriteOutcomeUnknown,
    _transport,
    scope,
)
from knoggin.testing import fake

from .conftest import BASE, ID, KEY, T, error, requests

pytestmark = pytest.mark.snapshot
POINT = "0000000001-0000000001"
SNAPSHOT: dict[str, Any] = {
    "id": POINT,
    "storeId": ID,
    "name": "First snapshot",
    "nameIsDefault": False,
    "kind": "manual",
    "takenAt": T,
    "restoreBytes": 100,
    "kept": False,
    "canReleaseKeep": False,
    "releaseRemoves": False,
    "setIds": [],
    "stays": "latest",
    "holdsForgotten": False,
    "retainedBecause": [],
    "storage": {"kind": "full", "sizeBytes": 100},
    "unknownField": "ignored",
}
RESTORE: dict[str, Any] = {
    "id": ID,
    "scope": {"kind": "store", "id": ID},
    "target": {"snapshot": POINT},
    "dryRun": False,
    "state": "done",
    "requestedBy": {"kind": "local"},
    "requestedAt": T,
    "bringsBackForgotten": False,
    "before": "0000000001-0000000002",
    "stores": [],
    "totals": {"stores": 1, "restored": 1, "waiting": 0, "unchanged": 0, "skipped": 0, "failed": 0},
}
SCOPED: dict[str, Any] = {
    **RESTORE,
    "scope": {"kind": "user", "id": ID},
    "target": {"set": ID},
    "stores": [{"storeId": ID, "name": "Private", "state": "done", "bringsBackForgotten": False}],
    "totals": {**RESTORE["totals"], "ready": 0, "skippedByReason": {}},
}
SNAPSHOT_SET: dict[str, Any] = {
    "id": ID,
    "scope": SCOPED["scope"],
    "name": "Before",
    "nameIsDefault": False,
    "takenAt": T,
    "createdBy": {"kind": "local"},
    "kept": False,
    "state": "running",
    "stores": 1,
    "failed": 0,
    "failedStores": [],
    "failureVersion": ID,
}


def test_snapshot_builders_send_only_the_expected_fields(api: respx.MockRouter) -> None:
    listing = api.get("/v1/snapshots").respond(json={"items": [SNAPSHOT]})
    create = api.post("/v1/snapshots").respond(201, json={**SNAPSHOT, "created": True})
    path = f"/v1/snapshots/{POINT}"
    patch = api.patch(path).respond(json=SNAPSHOT)
    delete = api.delete(path).respond(204)
    cancel = api.delete("/v1/restore").respond(204)
    with Client(base_url=BASE) as c:
        s = c.snapshots
        assert s.list()[0].taken_at == datetime.fromisoformat(T)
        s.create("first", "note", keep=True)
        s.update(POINT, note="new")
        s.update(POINT, name=None, note=None)
        s.keep(POINT)
        s.release(POINT)
        s.undelete(POINT)
        assert s.delete(POINT) is None
        assert s.cancel_restore() is None
    assert not requests(listing)[0].content
    assert json.loads(requests(create)[0].content) == {"name": "first", "note": "note", "keep": True}
    assert [json.loads(r.content) for r in requests(patch)] == [
        {"note": "new"},
        {"name": None, "note": None},
        {"kept": True},
        {"kept": False},
        {"deleted": False},
    ]
    writes = requests(create) + requests(patch) + requests(delete) + requests(cancel)
    assert len({r.headers["Idempotency-Key"] for r in writes}) == len(writes)


def test_restore_waits_for_its_result_and_undo_names_its_id(
    api: respx.MockRouter, monkeypatch: pytest.MonkeyPatch
) -> None:
    waits: list[float] = []
    monkeypatch.setattr(_transport, "sleep", waits.append)
    start = api.post("/v1/restore").respond(202, json={**RESTORE, "state": "waiting"})
    status = api.get("/v1/restore").mock(
        side_effect=[
            httpx.Response(200, json={**RESTORE, "state": "running"}),
            httpx.Response(200, json=RESTORE),
            httpx.Response(200, json=RESTORE),
        ]
    )
    undo = api.post("/v1/restore/undo").respond(202, json={**RESTORE, "undoes": ID})
    with Client(base_url=BASE) as c:
        result = c.snapshots.restore(POINT)
        assert result.state == "done" and result.id == ID
        assert c.snapshots.undo_restore().undoes == ID
    assert waits == [0.25, 0.25]
    assert len(requests(status)) == 3
    assert json.loads(requests(start)[0].content) == {"snapshot": POINT}
    assert json.loads(requests(undo)[0].content) == {"restore": ID}


def test_dry_run_and_wait_false_send_no_poll(api: respx.MockRouter) -> None:
    start = api.post("/v1/restore").respond(200, json={**RESTORE, "id": None, "dryRun": True, "state": "waiting"})
    with Client(base_url=BASE) as c:
        preview = c.snapshots.restore(at=datetime.fromisoformat(T), dry_run=True, undo_forgets=True)
        assert preview.dry_run and preview.id is None
        start.respond(202, json={**RESTORE, "state": "waiting"})
        assert c.snapshots.restore(POINT, wait=False).state == "waiting"
    assert [json.loads(r.content) for r in requests(start)] == [
        {"at": datetime.fromisoformat(T).isoformat(), "dryRun": True, "undoForgets": True},
        {"snapshot": POINT},
    ]


@pytest.mark.parametrize(
    ("state", "reason", "reported"),
    [
        ("failed", "snapshot_missing", "snapshot_missing"),
        ("expired", None, "expired"),
        ("cancelled", None, "cancelled"),
        ("undone", None, "undone"),
    ],
)
def test_a_restore_that_does_not_finish_raises_with_its_reason(
    api: respx.MockRouter, state: str, reason: str | None, reported: str
) -> None:
    api.post("/v1/restore").respond(202, json={**RESTORE, "state": "waiting"})
    api.get("/v1/restore").respond(json={**RESTORE, "state": state, "reason": reason})
    with Client(base_url=BASE) as c, pytest.raises(RestoreFailed) as caught:
        c.snapshots.restore(POINT)
    assert caught.value.reason == reported


def test_wait_does_not_return_a_different_restore(api: respx.MockRouter) -> None:
    api.post("/v1/restore").respond(202, json={**RESTORE, "state": "running"})
    api.get("/v1/restore").respond(json={**RESTORE, "id": "some-other-restore"})
    with Client(base_url=BASE) as c, pytest.raises(RestoreFailed) as caught:
        c.snapshots.restore(POINT)
    assert caught.value.reason == "replaced"


@pytest.mark.parametrize("refused_poll", [False, True])
def test_wait_stops_at_its_timeout_without_cancelling_the_restore(
    api: respx.MockRouter, monkeypatch: pytest.MonkeyPatch, refused_poll: bool
) -> None:
    api.post("/v1/restore").respond(202, json={**RESTORE, "state": "waiting"})
    status = api.get("/v1/restore")
    if refused_poll:
        status.respond(429, json=error("rate_limited"), headers={"Retry-After": "2"})
    else:
        status.respond(json={**RESTORE, "state": "waiting"})
    elapsed = 0.0

    def advance(seconds: float) -> None:
        nonlocal elapsed
        elapsed += seconds

    async def aadvance(seconds: float) -> None:
        advance(seconds)

    monkeypatch.setattr(_transport, "monotonic", lambda: elapsed)
    monkeypatch.setattr(_transport, "sleep", advance)
    monkeypatch.setattr(_transport, "async_sleep", aadvance)

    async def async_wait() -> None:
        async with AsyncClient(base_url=BASE) as c:
            with pytest.raises(KnogginTimeoutError):
                await c.snapshots.restore(POINT, timeout=0.375)

    with Client(base_url=BASE) as c, pytest.raises(KnogginTimeoutError):
        c.snapshots.restore(POINT, timeout=0.375)
    asyncio.run(async_wait())
    assert elapsed == 0.75
    assert len(requests(status)) == 2


def test_missing_restore_is_none_and_snapshots_are_refused_for_end_users(api: respx.MockRouter) -> None:
    status = api.get("/v1/restore").respond(404, json=error("not_found"))
    with Client(base_url=BASE) as c:
        assert c.snapshots.restore_status() is None
        with pytest.raises(ConfigurationError):
            c.for_user("alice").snapshots.restore_status()
        with scope(user="alice"), pytest.raises(ConfigurationError):
            c.snapshots.restore_status()
    assert len(requests(status)) == 1


def test_account_restore_uses_an_exact_preview_and_polls_the_returned_job(api: respx.MockRouter) -> None:
    execute_id = f"{ID}a"
    preview = {**SCOPED, "dryRun": True}
    execute = {**SCOPED, "id": execute_id, "preview": ID, "state": "running"}
    start = api.post("/v1/account/restores").mock(
        side_effect=[
            httpx.Response(200, json=preview),
            httpx.Response(202, json=execute),
        ]
    )
    created = api.post("/v1/account/snapshots").respond(202, json=SNAPSHOT_SET)
    status = api.get(f"/v1/account/restores/{execute_id}").respond(json={**execute, "state": "done"})
    recent = api.get("/v1/account/snapshots").respond(json={"restores": [{**execute, "state": "done"}]})
    undone = {**SCOPED, "undoes": execute_id}
    undo = api.post(f"/v1/account/restores/{execute_id}/undo").respond(202, json=undone)
    undo_status = api.get(f"/v1/account/restores/{ID}").respond(json=undone)
    with Client(base_url=BASE) as c:
        assert c.snapshots.create("Before", scope="account").id == ID
        assert c.snapshots.restore(ID, scope="account", undo_forgets=True).id == execute_id
        assert c.snapshots.undo_restore(scope="account").undoes == execute_id
    assert json.loads(requests(created)[0].content) == {"name": "Before"}
    assert [json.loads(r.content) for r in requests(start)] == [
        {"set": ID, "dryRun": True, "undoForgets": True},
        {"set": ID, "preview": ID, "undoForgets": True},
    ]
    assert all(route.called for route in (status, recent, undo, undo_status))


@pytest.mark.parametrize("kind", ["sync", "async"])
@pytest.mark.parametrize("undo", [False, True])
def test_waited_account_replay_reads_partial_outcomes_by_execution_id(
    api: respx.MockRouter, monkeypatch: pytest.MonkeyPatch, kind: str, undo: bool
) -> None:
    job_id = f"{ID}-executed"
    totals = {
        **SCOPED["totals"],
        "stores": 3,
        "failed": 1,
        "skipped": 1,
        "skippedByReason": {"would_undo_forget": 1},
    }
    ack: dict[str, Any] = {
        **SCOPED,
        "id": job_id,
        "totals": totals,
        "stores": [],
        **({"undoes": ID} if undo else {"preview": ID}),
    }
    common = {"name": "Private", "bringsBackForgotten": False}
    rows = [
        {**common, "storeId": f"{ID}-0", "state": "done"},
        {**common, "storeId": f"{ID}-1", "state": "failed", "reason": "snapshot_unreadable"},
        {
            **common,
            "storeId": f"{ID}-2",
            "state": "skipped",
            "reason": "would_undo_forget",
            "bringsBackForgotten": True,
        },
    ]
    clock = 0.0
    executed = False

    def accept_replay(request: httpx.Request) -> httpx.Response:
        nonlocal clock, executed
        if request.content and json.loads(request.content).get("dryRun"):
            return httpx.Response(200, json={**SCOPED, "dryRun": True})
        if not executed:
            executed = True
            raise httpx.ReadError("The server applied the request before the response was lost", request=request)
        clock += 8
        return httpx.Response(202, json=ack)

    monkeypatch.setattr(_transport, "monotonic", lambda: clock)
    if undo:
        api.get("/v1/account/snapshots").respond(json={"restores": [SCOPED]})
        submission = api.post(f"/v1/account/restores/{ID}/undo").mock(side_effect=accept_replay)
    else:
        submission = api.post("/v1/account/restores").mock(side_effect=accept_replay)
    path = f"/v1/account/restores/{job_id}"
    cursor = rows[0]["storeId"]
    rest = api.get(path, params={"cursor": cursor}).mock(
        side_effect=[
            httpx.Response(503, json=error("unavailable")),
            httpx.Response(200, json={**ack, "stores": rows[1:]}),
        ]
    )
    exact = api.get(path).respond(json={**ack, "stores": rows[:1], "nextCursor": cursor})

    async def async_result() -> ScopeRestore:
        async with AsyncClient(base_url=BASE) as c:
            if undo:
                return await c.snapshots.undo_restore(scope="account", timeout=1)
            return await c.snapshots.restore(ID, scope="account", timeout=1)

    if kind == "async":
        result = asyncio.run(async_result())
    else:
        with Client(base_url=BASE) as c:
            if undo:
                result = c.snapshots.undo_restore(scope="account", timeout=1)
            else:
                result = c.snapshots.restore(ID, scope="account", timeout=1)
    assert result.id == job_id and result.state == "done"
    assert result.next_cursor is None and result.totals.stores == len(rows)
    assert result.totals.restored == result.totals.failed == result.totals.skipped == 1
    assert result.totals.skipped_by_reason == {"would_undo_forget": 1}
    assert [(row.store_id, row.state, row.reason) for row in result.stores] == [
        (r["storeId"], r["state"], r.get("reason")) for r in rows
    ]
    assert exact.call_count == 1
    assert rest.call_count == 2
    assert submission.call_count == (2 if undo else 3)
    first, repeat = requests(submission)[-2:]
    assert first.headers["Idempotency-Key"] == repeat.headers["Idempotency-Key"]


def test_account_preview_and_no_wait_do_not_read_a_status(api: respx.MockRouter) -> None:
    start = api.post("/v1/account/restores").mock(
        side_effect=[httpx.Response(200, json={**SCOPED, "dryRun": True})] * 2 + [httpx.Response(202, json=SCOPED)]
    )
    api.get("/v1/account/snapshots").respond(json={"restores": [SCOPED]})
    undo = api.post(f"/v1/account/restores/{ID}/undo").respond(202, json=SCOPED)
    with Client(base_url=BASE) as c:
        assert c.snapshots.restore(ID, scope="account", dry_run=True).dry_run
        assert c.snapshots.restore(ID, scope="account", wait=False).id == ID
        assert c.snapshots.undo_restore(scope="account", wait=False).id == ID
    assert start.call_count == 3 and undo.call_count == 1


@pytest.mark.parametrize("kind", ["sync", "async"])
@pytest.mark.parametrize("failure", ["timeout", "not_found", "replaced", "incomplete_results"])
def test_account_result_page_failure_cannot_return_partial_success(
    api: respx.MockRouter, monkeypatch: pytest.MonkeyPatch, kind: str, failure: str
) -> None:
    clock = 0.0
    waits: list[float] = []

    def sleep(seconds: float) -> None:
        nonlocal clock
        waits.append(seconds)
        clock += seconds

    async def asleep(seconds: float) -> None:
        sleep(seconds)

    monkeypatch.setattr(_transport, "monotonic", lambda: clock)
    monkeypatch.setattr(_transport, "sleep", sleep)
    monkeypatch.setattr(_transport, "async_sleep", asleep)
    submitted = {**SCOPED, "totals": {**SCOPED["totals"], "stores": 2, "restored": 2}}
    api.post("/v1/account/restores").mock(
        side_effect=[
            httpx.Response(200, json={**SCOPED, "dryRun": True}),
            httpx.Response(202, json={**submitted, "stores": []}),
        ]
    )

    def first_page(_: httpx.Request) -> httpx.Response:
        nonlocal clock
        clock += 0.625
        return httpx.Response(200, json={**submitted, "nextCursor": ID})

    path = f"/v1/account/restores/{ID}"
    later = api.get(path, params={"cursor": ID})
    if failure == "timeout":
        later.respond(503, headers={"Retry-After": "0.75"}, json=error("unavailable"))
    elif failure == "not_found":
        later.respond(404, json=error("not_found"))
    else:
        later.respond(json={**submitted, "id": f"other-{ID}" if failure == "replaced" else ID, "stores": []})
    api.get(path).mock(side_effect=first_page)

    async def restore() -> None:
        async with AsyncClient(base_url=BASE) as c:
            await c.snapshots.restore(ID, scope="account", timeout=1)

    with pytest.raises(KnogginTimeoutError if failure == "timeout" else RestoreFailed) as caught:
        if kind == "async":
            asyncio.run(restore())
        else:
            with Client(base_url=BASE) as c:
                c.snapshots.restore(ID, scope="account", timeout=1)
    assert later.call_count == 1
    if failure == "timeout":
        assert waits == [0.375] and clock == 1
        assert 0 < requests(later)[0].extensions["timeout"]["read"] <= 0.375
    else:
        assert caught.value.reason == failure


@pytest.mark.parametrize("code", ["unavailable", "timeout"])
def test_account_create_does_not_repeat_an_ambiguous_server_error(api: respx.MockRouter, code: str) -> None:
    route = api.post("/v1/account/snapshots").respond(503 if code == "unavailable" else 504, json=error(code))
    with Client(base_url=BASE) as c, pytest.raises(WriteOutcomeUnknown) as caught:
        c.snapshots.create(scope="account")
    assert caught.value.code == code
    assert route.call_count == 1


def test_account_create_retries_a_pre_send_failure_and_preserves_a_definite_refusal(api: respx.MockRouter) -> None:
    route = api.post("/v1/account/snapshots").mock(
        side_effect=[httpx.ConnectTimeout("No connection"), httpx.Response(404, json=error("not_found"))]
    )
    with Client(base_url=BASE) as c, pytest.raises(NotFoundError):
        c.snapshots.create(scope="account")
    assert route.call_count == 2


@pytest.mark.parametrize("fields", [{}, {"app": {"name": "Travel", "shared": True}, "makerLeft": True, "expiresAt": T}])
def test_session_accepts_older_responses_and_reads_new_fields(api: respx.MockRouter, fields: dict[str, Any]) -> None:
    api.get("/v1/session").respond(
        json={
            "mode": "server",
            "unknown": "ignored",
            "credential": {"kind": "api_key", "storeId": ID, "permissions": ["memory:read"], **fields},
        }
    )
    with Client(base_url=BASE) as c:
        session = c.session()
    assert session.mode == "server" and session.store_id == ID
    assert session.permissions == ["memory:read"] and not session.can_write
    assert session.app == ("Travel" if fields else None)
    assert session.shared is (True if fields else None)
    assert session.maker_left is (True if fields else None)
    assert session.key_expires_at == (datetime.fromisoformat(T) if fields else None)


def test_the_fake_applies_the_keys_manual_limit_without_replacing_an_owners_snapshot() -> None:
    with fake() as server, Client(base_url=BASE, api_key=KEY) as key:
        server.client.memories.store("The owner's entry")
        owner_point = server.client.snapshots.create()
        by_key: list[str] = []
        for n in range(6):
            key.memories.store(f"Key entry {n}")
            by_key.append(key.snapshots.create().id)
        points = {point.id: point.kind for point in key.snapshots.list()}
        assert points[owner_point.id] == "manual"
        assert points[by_key[0]] == "automatic"
        assert all(points[point_id] == "manual" for point_id in by_key[1:])
