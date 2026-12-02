# SPDX-License-Identifier: Apache-2.0
"""The contract tests run against three targets: a live Knoggin, over its socket and over its address, and the
in-memory fake of `knoggin.testing`. The fake passing the same tests is what proves the fake.

With `KNOGGIN_TEST_URL` (and `KNOGGIN_TEST_API_KEY`) the live target is that address, which is how
`stack_sdk.rs` runs them against the one-host stack. Otherwise they start a daemon in test mode in a
temporary home, from `KNOGGIN_BIN` or this repository's debug build, and run each test both over its Unix
socket and over its loopback address with an app's API key. The fake needs neither.
"""

from __future__ import annotations

import os
import uuid
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from typing import Any

import pytest

from knoggin import AsyncClient, Client
from knoggin.testing import fake

from ..daemon import Daemon, binary

TEST_URL = os.environ.get("KNOGGIN_TEST_URL")
TEST_KEY = os.environ.get("KNOGGIN_TEST_API_KEY")


@dataclass
class Live:
    """Where the tests talk to: a daemon this run owns, or the address given."""

    daemon: Daemon | None
    base_url: str
    api_key: str | None
    store_id: str | None = None


@pytest.fixture(scope="session")
def live() -> Iterator[Live]:
    if TEST_URL:
        yield Live(None, TEST_URL.rstrip("/"), TEST_KEY)
        return
    exe = binary()
    if exe is None:
        if os.environ.get("KNOGGIN_BIN"):
            pytest.fail(f"KNOGGIN_BIN={os.environ['KNOGGIN_BIN']} is not a file")
        pytest.skip("no knoggin binary: run `cargo build -p knoggin`, or set KNOGGIN_BIN or KNOGGIN_TEST_URL")
    d = Daemon(exe)
    try:
        store_id, _, key = d.app_key("sdk-contract", ["memory:read", "memory:write", "snapshots:manage"])
        yield Live(d, d.base_url, key, store_id)
    finally:
        d.remove()


@pytest.fixture
def daemon(live: Live) -> Daemon:
    """The daemon itself, for the tests that need its socket or its control routes."""
    if live.daemon is None:
        pytest.skip("needs a daemon this run started")
    return live.daemon


def socket_client(d: Daemon, monkeypatch: pytest.MonkeyPatch, **kwargs: Any) -> Client:
    with monkeypatch.context() as m:
        m.setenv("KNOGGIN_HOME", str(d.home))
        return Client(**kwargs)


@pytest.fixture(params=["socket", "url", "fake"])
def via(request: pytest.FixtureRequest) -> str:
    if request.param != "fake":
        live: Live = request.getfixturevalue("live")
        if request.param == "socket" and live.daemon is None:
            pytest.skip("the socket needs a daemon this run started")
    return str(request.param)


@dataclass
class Target:
    """Makes clients of the target a test runs against."""

    make: Callable[..., Any]

    def client(self, **kwargs: Any) -> Client:
        c: Client = self.make(Client, **kwargs)
        return c

    def async_client(self, **kwargs: Any) -> AsyncClient:
        c: AsyncClient = self.make(AsyncClient, **kwargs)
        return c


@pytest.fixture
def target(via: str, request: pytest.FixtureRequest, monkeypatch: pytest.MonkeyPatch) -> Iterator[Target]:
    """The target of `via`. For the fake, one fake is open for the whole test."""
    if via == "fake":

        def plain(cls: type[Any], **kw: Any) -> Any:
            return cls(**kw)

        with fake():
            yield Target(plain)
        return
    live: Live = request.getfixturevalue("live")
    if via == "socket":
        daemon = live.daemon
        assert daemon is not None

        def over_socket(cls: type[Any], **kw: Any) -> Any:
            with monkeypatch.context() as m:
                m.setenv("KNOGGIN_HOME", str(daemon.home))
                return cls(**kw)

        yield Target(over_socket)
    else:

        def over_address(cls: type[Any], **kw: Any) -> Any:
            return cls(base_url=live.base_url, api_key=live.api_key, **kw)

        yield Target(over_address)


@pytest.fixture
def client(target: Target) -> Iterator[Client]:
    """A client whose default namespace is new for each test, so tests never see each other's memories."""
    ns = f"ct-{uuid.uuid4().hex[:12]}"
    c = target.client(namespace=ns)
    c.namespaces.create(ns)
    yield c
    c.namespaces.delete(ns, force=True)
    c.close()
