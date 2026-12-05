# SPDX-License-Identifier: Apache-2.0
from __future__ import annotations

import asyncio
import os
import time
import uuid
from collections import Counter
from collections.abc import Generator
from contextlib import ExitStack, contextmanager
from datetime import datetime
from http.server import BaseHTTPRequestHandler

import httpx
import pytest

from knoggin import (
    AsyncClient,
    Client,
    ConfigurationError,
    ConflictError,
    PermissionDeniedError,
    Restore,
    RestoreFailed,
    ScopeRestore,
    ServerError,
    Snapshot,
    SnapshotLimit,
    SnapshotSet,
    StorageFull,
    StoreUnavailableError,
    WriteOutcomeUnknown,
)

from ..daemon import Daemon, binary
from ..http_fixture import loopback
from .conftest import Live, Target, socket_client
from .test_memories import wait_embedded

pytestmark = pytest.mark.snapshot


@contextmanager
def local_owner(
    backend: str, request: pytest.FixtureRequest, monkeypatch: pytest.MonkeyPatch
) -> Generator[tuple[Client, Daemon | None]]:
    from knoggin.testing import fake

    if backend == "fake":
        with fake() as f:
            yield f.client, None
    else:
        daemon: Daemon = request.getfixturevalue("daemon")
        exe = binary()
        assert exe is not None and daemon.proc.poll() is None
        isolated = Daemon(exe)
        try:
            with socket_client(isolated, monkeypatch) as c:
                yield c, isolated
        finally:
            isolated.remove()


def wait_account_snapshot(d: Daemon | None, created: SnapshotSet, *, timeout: float = 10) -> None:
    if d is None:
        return
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        report = d.control("GET", f"/v1/account/snapshots/{created.id}")
        assert report.status_code == 200, report.text
        if report.json()["state"] != "running":
            assert report.json()["state"] == "done", report.text
            assert report.json()["failed"] == 0, report.text
            return
        time.sleep(0.1)
    pytest.fail(f"Account snapshot {created.id} never finished")


def test_session_names_the_connection_and_store(target: Target, via: str, request: pytest.FixtureRequest) -> None:
    with target.client() as client:
        session = client.session()
        assert session.can_write
        assert session.store_id
        assert set(session.permissions) >= {"memory:read", "memory:write"}
        if via != "url":
            assert session.mode == "local"
            assert (session.app, session.shared, session.key_expires_at, session.maker_left) == (None,) * 4
            return
        live: Live = request.getfixturevalue("live")
        if live.daemon is not None:
            assert session.mode == "local"
            assert session.store_id == live.store_id
            assert session.app == "sdk-contract"
            assert session.shared is False
            assert session.maker_left is False
            assert session.key_expires_at is not None
        else:
            assert session.mode == "server"
            if app := os.environ.get("KNOGGIN_TEST_SHARED_APP"):
                assert session.app == app
                assert session.shared is True
                assert session.maker_left is True
                assert session.key_expires_at == datetime.fromisoformat(os.environ["KNOGGIN_TEST_KEY_EXPIRES_AT"])
                assert "snapshots:manage" in session.permissions
            elif session.key_expires_at is None:
                assert (session.app, session.shared, session.key_expires_at, session.maker_left) == (None,) * 4


def test_snapshots_preview_restore_and_undo_preserve_the_right_memories(client: Client) -> None:
    session = client.session()
    snapshots = client.snapshots
    original = client.memories.store("The first entry at the snapshot point")
    wait_embedded(client, original.id)
    point = snapshots.create("Before updating", "First entry")
    assert isinstance(point, Snapshot)
    assert point.created is True
    assert point.kind == "manual" and point.store_id == session.store_id
    assert point.name == "Before updating" and point.note == "First entry"
    assert point.restore_bytes > 0 and point.storage.size_bytes > 0
    same = snapshots.create()
    assert isinstance(same, Snapshot)
    assert same.id == point.id and same.created is False
    assert any(s.id == point.id for s in snapshots.list())

    if session.key_expires_at is not None:
        for scoped_action in (
            lambda: snapshots.create(scope="account"),
            lambda: snapshots.restore(point.id, scope="account"),
            lambda: snapshots.undo_restore(scope="account"),
        ):
            with pytest.raises(PermissionDeniedError):
                scoped_action()
    if session.credential is not None and session.credential.kind in ("api_key", "oauth"):
        with pytest.raises(PermissionDeniedError) as refused:
            snapshots.restore(point.id, undo_forgets=True)
        assert "web UI" in refused.value.message and "knoggin restore --undo-forgets" in refused.value.message

    if (
        session.credential is not None
        and session.credential.kind in ("api_key", "oauth")
        and "snapshots:manage" not in session.permissions
    ):
        # An access token or a plain write key can create a snapshot and read its status.
        for action in (
            lambda: snapshots.update(point.id, name="Denied"),
            lambda: snapshots.keep(point.id),
            lambda: snapshots.release(point.id),
            lambda: snapshots.delete(point.id),
            lambda: snapshots.undelete(point.id),
            lambda: snapshots.restore(point.id),
            lambda: snapshots.cancel_restore(),
        ):
            with pytest.raises(PermissionDeniedError):
                action()
        return

    with pytest.raises(ConfigurationError):
        client.for_user("alice").snapshots.list()

    edited = snapshots.update(point.id, name="First entry")
    assert edited.name == "First entry" and edited.note == point.note
    reset = snapshots.update(point.id, name=None, note=None)
    assert reset.name_is_default and reset.note is None
    kept = snapshots.keep(point.id)
    assert kept.kept and kept.can_release_keep
    released = snapshots.release(point.id)
    assert not released.kept and released.released_keep

    current = client.memories.store("The second entry after the snapshot point")
    wait_embedded(client, current.id)
    preview = snapshots.restore(at=point.taken_at, dry_run=True)
    assert isinstance(preview, Restore)
    assert preview.dry_run and preview.id is None and preview.target.snapshot == point.id
    assert {m.id for m in client.memories.list()} == {current.id, original.id}

    result = snapshots.restore(point.id)
    assert isinstance(result, Restore)
    assert result.state == "done" and result.before and result.id
    assert result.totals.restored == 1
    assert snapshots.restore_status() == result
    assert [m.id for m in client.memories.list()] == [original.id]

    undone = snapshots.undo_restore()
    assert isinstance(undone, Restore)
    assert undone.state == "done" and undone.undoes == result.id
    assert {m.id for m in client.memories.list()} == {current.id, original.id}
    assert snapshots.delete(point.id) is None
    assert next(s for s in snapshots.list() if s.id == point.id).remove_because == "deleted"
    assert snapshots.undelete(point.id).remove_because is None
    with pytest.raises(ConflictError):
        snapshots.cancel_restore()


def test_async_client_checks_snapshot_read_and_session_contract(target: Target) -> None:
    async def run() -> None:
        async with target.async_client() as c:
            assert (await c.session()).can_write
            assert all(isinstance(s, Snapshot) for s in await c.snapshots.list())
            existing = await c.snapshots.restore_status()
            assert existing is None or isinstance(existing, Restore)

    asyncio.run(run())


@pytest.mark.parametrize("backend", ["daemon", "fake"])
def test_account_restore_previews_the_set_then_applies_and_undoes_it(
    backend: str, request: pytest.FixtureRequest, monkeypatch: pytest.MonkeyPatch
) -> None:
    with local_owner(backend, request, monkeypatch) as (c, d):
        ns = f"ct-scope-{uuid.uuid4().hex[:10]}"
        with c.with_options(namespace=ns) as scoped:
            scoped.namespaces.create(ns)
            first = scoped.memories.store("Access to the first account snapshot")
            wait_embedded(scoped, first.id)
            created = scoped.snapshots.create("My private stores", keep=True, scope="account")
            assert isinstance(created, SnapshotSet)
            assert created.scope.kind == "user" and created.name == "My private stores"
            wait_account_snapshot(d, created)

            second = scoped.memories.store("Access added after the snapshot")
            wait_embedded(scoped, second.id)
            preview = scoped.snapshots.restore(created.id, dry_run=True, scope="account")
            assert isinstance(preview, ScopeRestore)
            assert preview.state == "done" and preview.dry_run and preview.target.set == created.id
            assert {m.id for m in scoped.memories.list()} == {first.id, second.id}
            result = scoped.snapshots.restore(created.id, scope="account")
            assert isinstance(result, ScopeRestore)
            assert result.state == "done" and result.preview and result.target.set == created.id
            assert [m.id for m in scoped.memories.list()] == [first.id]
            undone = scoped.snapshots.undo_restore(scope="account")
            assert isinstance(undone, ScopeRestore)
            assert undone.state == "done" and undone.undoes == result.id
            assert {m.id for m in scoped.memories.list()} == {first.id, second.id}


@pytest.mark.parametrize("backend", ["daemon", "fake"])
def test_forget_user_requires_explicit_permission_to_restore(
    backend: str, request: pytest.FixtureRequest, monkeypatch: pytest.MonkeyPatch
) -> None:
    with local_owner(backend, request, monkeypatch) as (c, _), c.for_user("forgotten-fixture") as user:
        memory = user.memories.store("A memory in the forgotten user's namespace")
        wait_embedded(user, memory.id)
        point = c.snapshots.create()
        deleted = c.forget_user("forgotten-fixture")
        assert deleted.deleted and deleted.memories_deleted == 1
        assert not list(user.memories.list())

        preview = c.snapshots.restore(point.id, dry_run=True)
        assert preview.dry_run and preview.brings_back_forgotten
        with pytest.raises(ConflictError) as denied:
            c.snapshots.restore(point.id)
        assert (denied.value.code, denied.value.reason) == ("conflict", "would_undo_forget")
        assert not list(user.memories.list())

        restored = c.snapshots.restore(point.id, undo_forgets=True)
        assert restored.state == "done" and restored.brings_back_forgotten
        assert [m.id for m in user.memories.list()] == [memory.id]


@pytest.mark.parametrize("backend", ["daemon", "fake"])
def test_account_restore_preserves_a_store_skipped_to_honor_a_forget(
    backend: str, request: pytest.FixtureRequest, monkeypatch: pytest.MonkeyPatch
) -> None:
    with local_owner(backend, request, monkeypatch) as (c, d):
        memory = c.memories.store("A memory that should stay forgotten")
        wait_embedded(c, memory.id)
        snapshot_set = c.snapshots.create(scope="account")
        wait_account_snapshot(d, snapshot_set)
        assert c.memories.forget(memory.id).deleted

        preview = c.snapshots.restore(snapshot_set.id, scope="account", dry_run=True)
        result = c.snapshots.restore(snapshot_set.id, scope="account")
        for job in (preview, result):
            assert job.state == "done"
            assert job.totals.ready == job.totals.restored == job.totals.failed == 0
            assert job.totals.stores == job.totals.skipped == 1
            assert job.totals.skipped_by_reason == {"would_undo_forget": 1}
            (store,) = job.stores
            assert store.store_id == c.session().store_id
            assert store.snapshot is not None and store.brings_back_forgotten
            assert (store.state, store.reason) == ("skipped", "would_undo_forget")
        assert result.stores == preview.stores
        assert not list(c.memories.list())

        undone = c.snapshots.undo_restore(scope="account")
        assert undone.id != result.id and undone.undoes == result.id
        assert undone.state == "done" and undone.target == result.target
        assert not undone.stores and not undone.totals.skipped_by_reason
        assert set(undone.totals.model_dump(exclude={"skipped_by_reason"}).values()) == {0}
        assert not list(c.memories.list())


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_account_restore_and_undo_collect_all_daemon_pages(
    kind: str, request: pytest.FixtureRequest, monkeypatch: pytest.MonkeyPatch
) -> None:
    with local_owner("daemon", request, monkeypatch) as (c, d), ExitStack() as apps:
        assert d is not None
        personal = c.session().store_id
        assert personal is not None
        owned = {personal: c}
        for i in range(100):
            store_id, _, key = d.app_key(f"page-fixture-{i:03}")
            owned[store_id] = apps.enter_context(Client(d.base_url, key))

        for client in owned.values():
            client.memories.store("At the snapshot point")
        snapshot_set = c.snapshots.create(scope="account")
        wait_account_snapshot(d, snapshot_set, timeout=60)
        skipped, _, _ = d.app_key("Created after the snapshot set")
        for client in owned.values():
            client.memories.store("Added after the snapshot point")

        async def async_jobs(daemon: Daemon) -> tuple[ScopeRestore, ScopeRestore]:
            with monkeypatch.context() as env:
                env.setenv("KNOGGIN_HOME", str(daemon.home))
                async_client = AsyncClient()
            async with async_client:
                restored = await async_client.snapshots.restore(snapshot_set.id, scope="account", timeout=90)
                return restored, await async_client.snapshots.undo_restore(scope="account", timeout=90)

        if kind == "sync":
            restored = c.snapshots.restore(snapshot_set.id, scope="account", timeout=90)
            undone = c.snapshots.undo_restore(scope="account", timeout=90)
        else:
            restored, undone = asyncio.run(async_jobs(d))

        assert restored.state == undone.state == "done" and undone.undoes == restored.id
        assert restored.totals.skipped_by_reason == {"not_in_set": 1}
        assert [(row.store_id, row.reason) for row in restored.stores if row.state == "skipped"] == [
            (skipped, "not_in_set")
        ]
        for job, expected in ((restored, {*owned, skipped}), (undone, set(owned))):
            assert job.next_cursor is None and len(job.stores) == job.totals.stores == len(expected)
            assert {row.store_id for row in job.stores} == expected
            counts = Counter(row.state for row in job.stores)
            assert job.totals.failed == counts["failed"] == 0
            assert job.totals.restored == counts["done"] + counts["cancelled"]
            assert job.totals.waiting == counts["waiting"]
            assert job.totals.skipped == counts["skipped"]
            status = f"/v1/account/restores/{job.id}"
            raw = d.control("GET", status)
            assert raw.status_code == 200, raw.text
            first = ScopeRestore.model_validate(raw.json())
            assert first.id == job.id and len(first.stores) == 100 and first.next_cursor
            raw = d.control("GET", f"{status}?cursor={first.next_cursor}")
            assert raw.status_code == 200, raw.text
            second = ScopeRestore.model_validate(raw.json())
            assert second.id == job.id and not second.next_cursor
            assert [row.store_id for row in job.stores] == [row.store_id for row in first.stores + second.stores]

        assert restored.preview is not None
        replay = d.control("POST", "/v1/account/restores", {"set": snapshot_set.id, "preview": restored.preview})
        undo_replay = d.control("POST", f"/v1/account/restores/{restored.id}/undo")
        for response, job in ((replay, restored), (undo_replay, undone)):
            assert response.status_code == 202, response.text
            ack = ScopeRestore.model_validate(response.json())
            assert (ack.id, ack.state, ack.totals.stores, ack.stores) == (job.id, "done", job.totals.stores, [])


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_account_snapshot_reports_unknown_when_gateway_loses_a_daemon_acceptance(
    kind: str, request: pytest.FixtureRequest, monkeypatch: pytest.MonkeyPatch
) -> None:
    route = "POST", "/v1/account/snapshots"
    request_id = str(uuid.uuid4())
    forwarded: list[httpx.Response] = []

    async def create(url: str) -> None:
        async with AsyncClient(url, max_retries=4) as c:
            await c.snapshots.create("Forwarded fixture", scope="account")

    with local_owner("daemon", request, monkeypatch) as (owner, d):
        assert d is not None
        seed = owner.memories.store("The gateway fixture's snapshot point")
        wait_embedded(owner, seed.id)
        with httpx.Client(transport=httpx.HTTPTransport(uds=str(d.socket)), base_url="http://localhost") as daemon:

            def gateway(h: BaseHTTPRequestHandler, body: bytes) -> None:
                forwarded.append(
                    daemon.post(
                        h.path,
                        content=body,
                        headers={
                            "Content-Type": h.headers["Content-Type"],
                            "Idempotency-Key": h.headers["Idempotency-Key"],
                        },
                    )
                )
                h.send_response(504)
                h.send_header("Knoggin-Request-Id", request_id)
                h.send_header("Content-Length", "0")
                h.end_headers()

            with loopback({route: [gateway, gateway]}) as (url, seen):
                with pytest.raises(WriteOutcomeUnknown) as caught:
                    if kind == "sync":
                        with Client(url, max_retries=4) as c:
                            c.snapshots.create("Forwarded fixture", scope="account")
                    else:
                        asyncio.run(create(url))
                assert seen == [route]
                cause = caught.value.__cause__
                assert isinstance(cause, ServerError)
                for failure in (caught.value, cause):
                    assert (failure.status, failure.code, failure.request_id) == (504, None, request_id)

        (accepted,) = forwarded
        assert accepted.status_code == 202, accepted.text
        accepted_set = SnapshotSet.model_validate(accepted.json())
        wait_account_snapshot(d, accepted_set)
        listing = d.control("GET", route[1])
        assert listing.status_code == 200, listing.text
        assert [row["id"] for row in listing.json()["items"]] == [accepted_set.id]


def test_daemon_maps_snapshot_and_storage_caps_to_sdk_errors(daemon: Daemon, monkeypatch: pytest.MonkeyPatch) -> None:
    exe = binary()
    assert exe is not None and daemon.proc.poll() is None
    limited = Daemon(exe, limits={"stored_bytes_per_user": "1048576", "kept_snapshots_per_store": "0"})
    try:
        with socket_client(limited, monkeypatch) as c:
            m = c.memories.store("The snapshot that cannot be kept")
            wait_embedded(c, m.id)
            point = c.snapshots.create()
            assert isinstance(point, Snapshot)
            with pytest.raises(SnapshotLimit) as constrained:
                c.snapshots.keep(point.id)
            assert isinstance(constrained.value, StoreUnavailableError)
            assert (constrained.value.status, constrained.value.reason) == (507, "snapshot_limit")

            with pytest.raises(StorageFull) as full:
                for i in range(200):
                    c.memories.store(f"Storage allowance item {i}", full_text="x" * 60_000)
            assert isinstance(full.value, StoreUnavailableError)
            assert (full.value.status, full.value.reason) == (507, "quota")
    finally:
        limited.remove()


def test_a_daemon_restore_of_an_unreadable_snapshot_raises_with_its_reason(
    daemon: Daemon, monkeypatch: pytest.MonkeyPatch
) -> None:
    exe = binary()
    assert exe is not None and daemon.proc.poll() is None
    isolated = Daemon(exe)
    try:
        with socket_client(isolated, monkeypatch) as c:
            old = c.memories.store("An earlier entry")
            wait_embedded(c, old.id)
            point = c.snapshots.create()
            assert isinstance(point, Snapshot)
            current = c.memories.store("An entry that a failed restore leaves in place")
            wait_embedded(c, current.id)
            # Break a payload while leaving its metadata and its file in the listing.
            (file,) = (isolated.home / "data" / "stores" / point.store_id).glob(f"{point.id}.*")
            with file.open("r+b") as contents:
                contents.seek(-1, os.SEEK_END)
                byte = contents.read(1)[0]
                contents.seek(-1, os.SEEK_END)
                contents.write(bytes([byte ^ 1]))
            with pytest.raises(RestoreFailed) as failed:
                c.snapshots.restore(point.id, timeout=10)
            assert failed.value.reason == "snapshot_unreadable"
            status = c.snapshots.restore_status()
            assert status is not None and status.state == "failed" and status.reason == failed.value.reason
            assert {m.id for m in c.memories.list()} == {old.id, current.id}
    finally:
        isolated.remove()


def test_the_local_owner_can_restore_a_forgotten_memory(daemon: Daemon, monkeypatch: pytest.MonkeyPatch) -> None:
    exe = binary()
    assert exe is not None and daemon.proc.poll() is None
    isolated = Daemon(exe)
    try:
        with socket_client(isolated, monkeypatch) as c:
            memory = c.memories.store("A memory the owner may bring back")
            wait_embedded(c, memory.id)
            point = c.snapshots.create()
            assert c.memories.forget(memory.id).deleted
            assert not list(c.memories.list())
            preview = c.snapshots.restore(point.id, dry_run=True, undo_forgets=True)
            assert preview.brings_back_forgotten
            result = c.snapshots.restore(point.id, undo_forgets=True)
            assert result.state == "done" and result.brings_back_forgotten
            assert [m.id for m in c.memories.list()] == [memory.id]
    finally:
        isolated.remove()
