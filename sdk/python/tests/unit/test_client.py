# SPDX-License-Identifier: Apache-2.0
"""The client itself: keyword-only options, `with_options`, proxies, the request ID, and the key-only socket."""

from __future__ import annotations

import asyncio
import inspect
import os
import shutil
import socket
import tempfile
import threading
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import httpcore
import httpx
import pytest
import respx

from knoggin import AsyncClient, Client, ConfigurationError, Recalled, _config, _transport

from .conftest import BASE, COMPACT, KEY, requests

ROOT = Path(__file__).resolve().parents[2]


@pytest.mark.parametrize("cls", [Client, AsyncClient])
def test_only_the_address_and_the_key_are_positional(cls: type[Client] | type[AsyncClient]) -> None:
    params = list(inspect.signature(cls).parameters.values())
    assert [p.name for p in params if p.kind is p.POSITIONAL_OR_KEYWORD] == ["base_url", "api_key"]
    assert [p.name for p in params if p.kind is p.KEYWORD_ONLY] == [
        "namespace",
        "socket_path",
        "timeout",
        "max_retries",
    ]
    with pytest.raises(TypeError):
        cls(BASE, KEY, "work")  # type: ignore[call-arg]  # pyright: ignore[reportCallIssue]


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_with_options_shares_the_pool_and_changes_only_the_copy(api: respx.MockRouter, kind: str) -> None:
    route = api.post("/v1/recall").respond(json={"memories": [], "count": 0})
    base = (Client if kind == "sync" else AsyncClient)(base_url=BASE, namespace="work", timeout=30.0)
    copy = base.with_options(namespace="other", timeout=2.0, max_retries=0)
    cleared = base.with_options(namespace=None)
    assert copy._http is base._http and cleared._http is base._http
    assert (copy._settings.timeout, copy._settings.max_retries) == (2.0, 0)
    assert (base._settings.namespace, base._settings.timeout, base._settings.max_retries) == ("work", 30.0, 2)

    async def recall_all() -> None:
        assert isinstance(base, AsyncClient) and isinstance(copy, AsyncClient) and isinstance(cleared, AsyncClient)
        for c in (base, copy, cleared):
            await c.memories.recall("q")

    if kind == "sync":
        assert isinstance(base, Client) and isinstance(copy, Client) and isinstance(cleared, Client)
        for c in (base, copy, cleared):
            c.memories.recall("q")
    else:
        asyncio.run(recall_all())
    sent = requests(route)
    assert [r.headers.get("knoggin-namespace") for r in sent] == ["work", "other", None]
    assert [r.extensions["timeout"]["read"] for r in sent] == [30.0, 2.0, 30.0]
    assert copy.memories is not base.memories


def test_with_options_keeps_what_it_is_not_given() -> None:
    base = Client(base_url=BASE, namespace="work", timeout=5.0, max_retries=1)
    same = base.with_options()
    assert same._settings == base._settings


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_a_server_address_honours_the_proxy_variables(kind: str, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("HTTPS_PROXY", "http://proxy.example.com:3128")
    client = (Client if kind == "sync" else AsyncClient)(base_url=BASE)
    used: Any = client._http._transport_for_url(httpx.URL(BASE + "/v1/recall"))
    assert isinstance(used._pool, httpcore.HTTPProxy | httpcore.AsyncHTTPProxy)


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_the_local_socket_never_goes_through_a_proxy(kind: str, monkeypatch: pytest.MonkeyPatch) -> None:
    for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"):
        monkeypatch.setenv(name, "http://proxy.example.com:3128")
    client = (Client if kind == "sync" else AsyncClient)()
    used: Any = client._http._transport_for_url(httpx.URL("http://localhost/v1/recall"))
    assert isinstance(used, httpx.HTTPTransport | httpx.AsyncHTTPTransport)
    assert isinstance(used._pool, httpcore.ConnectionPool | httpcore.AsyncConnectionPool)


def test_recalled_carries_the_request_id(api: respx.MockRouter) -> None:
    api.post("/v1/recall").respond(
        json={"memories": [COMPACT], "count": 1}, headers={"Knoggin-Request-Id": "0193a1f2-0000-7000-8000-00000000000a"}
    )
    got = Client(base_url=BASE).memories.recall("seats", namespace="travel")
    assert (got.request_id, got.query, got.namespace) == ("0193a1f2-0000-7000-8000-00000000000a", "seats", "travel")


def test_an_empty_recalled_reads_as_an_empty_list() -> None:
    empty = Recalled()
    assert (list(empty), len(empty), bool(empty), empty.ids, empty.count) == ([], 0, False, [], 0)


# --- The key-only local socket ---------------------------------------------------------------------


@pytest.fixture
def folder() -> Iterator[Path]:
    """A folder whose path from `/` only root and this user can change: under this checkout, not /tmp."""
    path = Path(tempfile.mkdtemp(prefix=".sock-", dir=ROOT))
    path.chmod(0o755)
    try:
        yield path
    finally:
        shutil.rmtree(path)


class Server:
    """One Unix socket that answers every request with an empty recall, and keeps what it received."""

    def __init__(self, path: Path) -> None:
        self.received = b""
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.bind(str(path))
        self.sock.listen()
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self) -> None:
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with conn:
                data = b""
                while b"\r\n\r\n" not in data and (chunk := conn.recv(65536)):
                    data += chunk
                head, _, rest = data.partition(b"\r\n\r\n")
                length = next(
                    (
                        int(line.split(b":")[1])
                        for line in head.split(b"\r\n")
                        if line.lower().startswith(b"content-length")
                    ),
                    0,
                )
                while len(rest) < length and (chunk := conn.recv(65536)):
                    rest += chunk
                self.received += data + rest
                if data:
                    out = b'{"memories":[],"count":0}'
                    conn.sendall(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n"
                        + f"Content-Length: {len(out)}\r\n\r\n".encode()
                        + out
                    )

    def close(self) -> None:
        self.sock.close()


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_the_key_socket_carries_the_key_to_a_peer_that_owns_it(folder: Path, kind: str) -> None:
    server = Server(folder / "k.sock")
    try:
        if kind == "sync":
            got = Client(api_key=KEY, socket_path=folder / "k.sock").memories.recall("q")
        else:
            got = asyncio.run(AsyncClient(api_key=KEY, socket_path=folder / "k.sock").memories.recall("q"))
    finally:
        server.close()
    assert isinstance(got, Recalled) and len(got) == 0
    assert f"Authorization: Bearer {KEY}\r\n".encode() in server.received


@pytest.mark.parametrize("kind", ["sync", "async"])
def test_the_key_socket_refuses_a_peer_of_another_user_before_sending(
    folder: Path, kind: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    def another_user(sock: socket.socket) -> int:
        return os.getuid() + 1

    monkeypatch.setattr(_transport, "peer_uid", another_user)
    server = Server(folder / "k.sock")
    try:
        with pytest.raises(ConfigurationError, match="does not run as the socket's owner"):
            if kind == "sync":
                Client(api_key=KEY, socket_path=folder / "k.sock").memories.recall("q")
            else:
                asyncio.run(AsyncClient(api_key=KEY, socket_path=folder / "k.sock").memories.recall("q"))
    finally:
        server.close()
    assert server.received == b""


def test_the_peer_of_a_socket_pair_is_this_user() -> None:
    a, b = socket.socketpair(socket.AF_UNIX)
    with a, b:
        assert _config.peer_uid(a) == os.getuid()


def test_the_key_socket_needs_a_key_an_absolute_path_and_no_address(monkeypatch: pytest.MonkeyPatch) -> None:
    with pytest.raises(ConfigurationError, match="needs api_key"):
        Client(socket_path="/run/knoggin/k.sock")
    with pytest.raises(ConfigurationError, match="not both"):
        Client(BASE, KEY, socket_path="/run/knoggin/k.sock")
    with pytest.raises(ConfigurationError, match="absolute"):
        Client(api_key=KEY, socket_path="k.sock")
    monkeypatch.setenv("KNOGGIN_API_KEY", KEY)
    monkeypatch.setenv("KNOGGIN_BASE_URL", BASE)
    client = Client(socket_path="/run/knoggin/k.sock")  # the environment's address gives way to the socket
    assert (client._settings.base_url, client._settings.socket) == (None, Path("/run/knoggin/k.sock"))


def test_the_key_socket_folders_must_be_closed_to_others(folder: Path) -> None:
    inner = folder / "run"
    inner.mkdir(mode=0o755)
    server = Server(inner / "k.sock")
    try:
        assert _config.check_key_socket(inner / "k.sock") == os.getuid()
        inner.chmod(0o775)
        with pytest.raises(ConfigurationError, match="not writable by group or others"):
            _config.check_key_socket(inner / "k.sock")
        inner.chmod(0o755)
        (folder / "link").symlink_to(inner)
        with pytest.raises(ConfigurationError, match="link"):
            _config.check_key_socket(folder / "link" / "k.sock")
        (inner / "file").write_text("")
        with pytest.raises(ConfigurationError, match="not a socket"):
            _config.check_key_socket(inner / "file")
        with pytest.raises(ConfigurationError, match="No Knoggin socket"):
            _config.check_key_socket(inner / "missing.sock")
    finally:
        server.close()
