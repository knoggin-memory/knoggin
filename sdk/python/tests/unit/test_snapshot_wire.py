# SPDX-License-Identifier: Apache-2.0
"""Restore waits and account snapshot submissions against loopback HTTP."""

from __future__ import annotations

import asyncio
import json
import socket
import threading
import time
from collections.abc import Callable, Generator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest

from knoggin import (
    AsyncClient,
    Client,
    KnogginConnectionError,
    KnogginTimeoutError,
    Restore,
    ScopeRestore,
    WriteOutcomeUnknown,
    _transport,
)

from .conftest import ID, error
from .test_snapshots import POINT, RESTORE, SCOPED, SNAPSHOT_SET

pytestmark = pytest.mark.snapshot

Reply = Callable[[BaseHTTPRequestHandler], None]
Route = tuple[str, str]


@contextmanager
def loopback(replies: dict[Route, list[Reply]]) -> Generator[tuple[str, list[Route]]]:
    seen: list[Route] = []

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def dispatch(self) -> None:
            route = self.command, self.path
            seen.append(route)
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            if queue := replies.get(route):
                queue.pop(0)(self)
            else:
                self.send_error(500, "Unexpected request")

        do_GET = do_POST = do_DELETE = dispatch

        def log_message(self, format: str, *args: Any) -> None:
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        serving = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
        serving.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", seen
        finally:
            server.shutdown()
            serving.join()


def reply(
    data: dict[str, Any],
    *,
    status: int = 200,
    retry_after: str | None = None,
    closed: threading.Event | None = None,
) -> Reply:
    payload = json.dumps(data).encode()

    def send(h: BaseHTTPRequestHandler) -> None:
        chunks = 40 if closed is not None else 0
        h.send_response(status)
        h.send_header("Content-Length", str(len(payload) + chunks))
        h.send_header("Content-Type", "application/json")
        if closed is not None:
            h.send_header("Connection", "close")
            h.close_connection = True
        if retry_after is not None:
            h.send_header("Retry-After", retry_after)
        h.end_headers()
        h.wfile.write(payload)
        if closed is not None:
            try:
                for _ in range(chunks):
                    time.sleep(0.05)
                    h.wfile.write(b" ")
            except (BrokenPipeError, ConnectionResetError):
                closed.set()

    return send


@pytest.mark.parametrize("kind", ["sync", "async"])
@pytest.mark.parametrize("scope", [None, "account"])
@pytest.mark.parametrize("undo", [False, True])
def test_status_deadline_closes_a_trickling_reply_and_leaves_the_restore_running(
    monkeypatch: pytest.MonkeyPatch, kind: str, scope: str | None, undo: bool
) -> None:
    # Keep real poll delays here. The server sends bytes more often than every phase timeout.
    monkeypatch.setattr(_transport, "sleep", time.sleep)
    monkeypatch.setattr(_transport, "async_sleep", asyncio.sleep)
    closed = threading.Event()
    prior = SCOPED if scope else RESTORE
    done = {**prior, "id": f"{ID}-undone" if undo else ID}
    ack = done if scope else {**done, "state": "waiting"}
    if scope:
        status = "GET", f"/v1/account/restores/{done['id']}"
        if undo:
            before = [("GET", "/v1/account/snapshots"), ("POST", f"/v1/account/restores/{ID}/undo")]
            scripted = [[reply({"restores": [prior]})], [reply(ack, status=202)]]
        else:
            before = [("POST", "/v1/account/restores")]
            scripted = [[reply({**prior, "dryRun": True}), reply(ack, status=202)]]
    else:
        status = "GET", "/v1/restore"
        before = [("POST", "/v1/restore/undo" if undo else "/v1/restore")]
        scripted = [[reply(ack, status=202)]]
    preparation = [route for route, queue in zip(before, scripted, strict=True) for _ in queue]
    replies = dict(zip(before, scripted, strict=True))
    if undo and scope is None:
        preparation.insert(0, status)
        replies[status] = [reply(prior)]
    replies.setdefault(status, []).append(reply(done, closed=closed))
    replies[("GET", "/v1/session")] = [
        reply({"mode": "local", "personalStoreId": ID, "credential": {"kind": "local", "permissions": []}})
    ]

    async def async_wait(url: str) -> None:
        async with AsyncClient(base_url=url) as c:
            started = time.monotonic()
            with pytest.raises(KnogginTimeoutError):
                await async_restore(c, scope, undo)
            assert time.monotonic() - started < 1.4
            assert (await c.session()).store_id == ID

    with loopback(replies) as (url, seen):
        if kind == "async":
            asyncio.run(async_wait(url))
        else:
            with Client(base_url=url) as c:
                started = time.monotonic()
                with pytest.raises(KnogginTimeoutError):
                    sync_restore(c, scope, undo)
                assert time.monotonic() - started < 1.4
                assert c.session().store_id == ID
        assert closed.wait(1), "The status connection must close while the server is still streaming"
        assert seen == [*preparation, status, ("GET", "/v1/session")]


def sync_restore(c: Client, scope: str | None, undo: bool) -> Restore | ScopeRestore:
    if scope == "account":
        if undo:
            return c.snapshots.undo_restore(scope="account", timeout=0.7)
        return c.snapshots.restore(ID, scope="account", timeout=0.7)
    if undo:
        return c.snapshots.undo_restore(timeout=0.7)
    return c.snapshots.restore(POINT, timeout=0.7)


async def async_restore(c: AsyncClient, scope: str | None, undo: bool) -> Restore | ScopeRestore:
    if scope == "account":
        if undo:
            return await c.snapshots.undo_restore(scope="account", timeout=0.7)
        return await c.snapshots.restore(ID, scope="account", timeout=0.7)
    if undo:
        return await c.snapshots.undo_restore(timeout=0.7)
    return await c.snapshots.restore(POINT, timeout=0.7)


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_normal_terminal_status_is_accepted_over_loopback(kind: str) -> None:
    start = "POST", "/v1/restore"
    status = "GET", "/v1/restore"

    async def async_wait(url: str) -> Restore | ScopeRestore:
        async with AsyncClient(base_url=url) as c:
            return await async_restore(c, None, False)

    with loopback({start: [reply({**RESTORE, "state": "running"}, status=202)], status: [reply(RESTORE)]}) as (
        url,
        seen,
    ):
        if kind == "async":
            done = asyncio.run(async_wait(url))
        else:
            with Client(base_url=url) as c:
                done = sync_restore(c, None, False)
        assert done.id == ID and done.state == "done"
        assert seen == [start, status]


@pytest.mark.parametrize("kind", ["sync", "async"])
@pytest.mark.parametrize("rate_first", [False, True])
def test_account_create_sends_at_most_one_accepted_request_when_its_response_is_lost(
    kind: str, rate_first: bool, no_waiting: list[float]
) -> None:
    route = "POST", "/v1/account/snapshots"
    refused = reply(error("rate_limited"), status=429, retry_after="60")
    accepted: list[str] = []

    def accept_then_drop(h: BaseHTTPRequestHandler) -> None:
        accepted.append(h.headers["Idempotency-Key"])
        h.close_connection = True
        h.connection.shutdown(socket.SHUT_RDWR)

    # A server may refuse a new submission for a while after the accepted one.
    queue = [accept_then_drop, refused, reply(SNAPSHOT_SET, status=202)]
    if rate_first:
        queue.insert(0, refused)

    async def async_create(url: str) -> None:
        async with AsyncClient(base_url=url, max_retries=4) as c:
            await c.snapshots.create(scope="account")

    with loopback({route: queue}) as (url, seen):
        with pytest.raises(WriteOutcomeUnknown) as caught:
            if kind == "async":
                asyncio.run(async_create(url))
            else:
                with Client(base_url=url, max_retries=4) as c:
                    c.snapshots.create(scope="account")
        assert isinstance(caught.value.__cause__, KnogginConnectionError)
        assert seen == [route] * (2 if rate_first else 1)
        assert len(accepted) == 1
        assert no_waiting == ([60.0] if rate_first else [])
