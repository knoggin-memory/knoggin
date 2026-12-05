# SPDX-License-Identifier: Apache-2.0
"""Restore waits and account snapshot submissions against loopback HTTP."""

from __future__ import annotations

import asyncio
import json
import select
import socket
import ssl
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler
from pathlib import Path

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

from ..http_fixture import loopback, reply
from .conftest import ID, KEY, error
from .test_snapshots import POINT, RESTORE, SCOPED, SNAPSHOT_SET

pytestmark = pytest.mark.snapshot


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


@pytest.fixture(scope="module")
def private_tls(tmp_path_factory: pytest.TempPathFactory) -> tuple[ssl.SSLContext, Path]:
    folder = tmp_path_factory.mktemp("restore-tls")
    config = folder / "cert.conf"
    config.write_text(
        """[req]
distinguished_name = dn
[dn]
[ca_extensions]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
[server_extensions]
basicConstraints = critical,CA:FALSE
extendedKeyUsage = serverAuth
subjectAltName = DNS:knoggin.test,IP:127.0.0.1
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid
"""
    )

    def openssl(*args: str) -> None:
        subprocess.run(["openssl", *args], cwd=folder, check=True, capture_output=True)

    openssl(
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-days",
        "1",
        "-subj",
        "/CN=Restore test CA",
        "-config",
        config.name,
        "-extensions",
        "ca_extensions",
        "-keyout",
        "ca.key",
        "-out",
        "ca.pem",
    )
    openssl(
        "req",
        "-new",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-subj",
        "/CN=knoggin.test",
        "-config",
        config.name,
        "-keyout",
        "server.key",
        "-out",
        "server.csr",
    )
    openssl(
        "x509",
        "-req",
        "-in",
        "server.csr",
        "-CA",
        "ca.pem",
        "-CAkey",
        "ca.key",
        "-CAcreateserial",
        "-days",
        "1",
        "-extfile",
        config.name,
        "-extensions",
        "server_extensions",
        "-out",
        "server.pem",
    )
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(folder / "server.pem", folder / "server.key")
    return tls, folder / "ca.pem"


@pytest.mark.parametrize("kind", ["sync", "async"])
@pytest.mark.parametrize("proxied", [False, True])
def test_restore_status_retains_the_clients_tls_and_proxy_settings(
    private_tls: tuple[ssl.SSLContext, Path], monkeypatch: pytest.MonkeyPatch, kind: str, proxied: bool
) -> None:
    tls, ca = private_tls
    start = "POST", "/v1/restore"
    status = "GET", "/v1/restore"
    connections: list[object] = []

    def submit(h: BaseHTTPRequestHandler, _: bytes) -> None:
        connections.append(h.client_address)
        # This response must leave the client with a cookie and no reusable connection.
        payload = json.dumps({**RESTORE, "state": "running"}).encode()
        h.send_response(202)
        h.send_header("Content-Length", str(len(payload)))
        h.send_header("Set-Cookie", "restore=sent; Path=/; Secure")
        h.send_header("Connection", "close")
        h.end_headers()
        h.wfile.write(payload)
        h.close_connection = True

    def complete(h: BaseHTTPRequestHandler, body: bytes) -> None:
        connections.append(h.client_address)
        assert h.headers["Authorization"] == f"Bearer {KEY}"
        assert h.headers["Knoggin-Namespace"] == "restore-fixture"
        assert h.headers["Cookie"] == "restore=sent"
        reply(RESTORE)(h, body)

    tunnel_route = "CONNECT", "knoggin.test:443"

    with loopback({start: [submit], status: [complete]}, tls=tls) as (local_url, seen):
        port = int(local_url.rsplit(":", 1)[1])

        def tunnel(h: BaseHTTPRequestHandler, _: bytes) -> None:
            with socket.create_connection(("127.0.0.1", port), timeout=5) as upstream:
                h.send_response(200)
                h.end_headers()
                while ready := select.select([h.connection, upstream], [], [], 5)[0]:
                    for source in ready:
                        chunk = source.recv(65536)
                        if not chunk:
                            return
                        (upstream if source is h.connection else h.connection).sendall(chunk)

        with loopback({tunnel_route: [tunnel, tunnel]}) as (proxy_url, proxy_seen):
            url = "https://knoggin.test" if proxied else local_url
            with monkeypatch.context() as env:
                env.setenv("SSL_CERT_FILE", str(ca))
                env.setenv("https_proxy", proxy_url)
                env.setenv("no_proxy", "")
                sender = (Client if kind == "sync" else AsyncClient)(
                    url, KEY, namespace="restore-fixture", max_retries=0
                )

            # A newly constructed client would use a different trust store and proxy policy.
            monkeypatch.delenv("SSL_CERT_FILE", raising=False)
            monkeypatch.delenv("SSL_CERT_DIR", raising=False)
            monkeypatch.setenv("https_proxy", "http://127.0.0.1:0")

            async def restore(client: AsyncClient) -> Restore:
                async with client:
                    return await client.snapshots.restore(POINT, timeout=3)

            if isinstance(sender, Client):
                with sender:
                    result = sender.snapshots.restore(POINT, timeout=3)
            else:
                result = asyncio.run(restore(sender))
            assert (result.id, result.state) == (ID, "done")
            assert proxy_seen == ([tunnel_route, tunnel_route] if proxied else [])
            with Client(local_url, KEY, max_retries=0) as untrusted, pytest.raises(KnogginConnectionError):
                untrusted.snapshots.restore_status()

    assert seen == [start, status]
    assert len(set(connections)) == 2


@pytest.mark.parametrize("kind", ["sync", "async"])
@pytest.mark.parametrize("rate_first", [False, True])
def test_account_create_sends_at_most_one_accepted_request_when_its_response_is_lost(
    kind: str, rate_first: bool, no_waiting: list[float]
) -> None:
    route = "POST", "/v1/account/snapshots"
    refused = reply(error("rate_limited"), status=429, retry_after="60")
    accepted: list[str] = []

    def accept_then_drop(h: BaseHTTPRequestHandler, _: bytes) -> None:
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
