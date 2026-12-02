# SPDX-License-Identifier: Apache-2.0
from __future__ import annotations

import asyncio
import json
import os
import subprocess
import sys
from pathlib import Path

import httpx
import pytest

from knoggin import AsyncClient, AuthenticationError, Client, ConfigurationError, PermissionDeniedError, Snapshot

from ..daemon import Daemon, binary, key_socket_path
from .conftest import TEST_URL


@pytest.fixture
def executable() -> Path:
    if TEST_URL:
        pytest.skip("needs a daemon this run started")
    exe = binary()
    if exe is not None:
        return exe
    if os.environ.get("KNOGGIN_BIN") or os.environ.get("KNOGGIN_CROSS_ACCOUNT") == "1":
        pytest.fail("the configured knoggin daemon binary could not be found")
    pytest.skip("no knoggin binary: run cargo build -p knoggin or set KNOGGIN_BIN")


@pytest.mark.parametrize("public_url", [None, "http://127.0.0.1:17690"])
def test_the_actual_key_socket_serves_localhost_with_or_without_a_public_url(
    executable: Path,
    public_url: str | None,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with key_socket_path() as path:
        daemon = Daemon(executable, key_socket=path, public_url=public_url)
        try:
            assert daemon.address is None
            assert path.is_socket()
            store, _, key = daemon.app_key("sdk-socket")
            personal = daemon.control("GET", "/v1/session").json()["personalStoreId"]
            assert personal != store
            with monkeypatch.context() as env:
                env.setenv("HOME", str(tmp_path))
                env.setenv("KNOGGIN_HOME", str(tmp_path))
                env.delenv("KNOGGIN_API_KEY", raising=False)
                env.delenv("KNOGGIN_BASE_URL", raising=False)
                with pytest.raises(ConfigurationError, match="api_key"):
                    Client(socket_path=path)
                with (
                    Client(api_key="knoggin_live_" + "z" * 43, socket_path=path) as wrong,
                    pytest.raises(AuthenticationError),
                ):
                    wrong.snapshots.list()

                with Client(api_key=key, socket_path=path) as client:
                    assert client.session().store_id == store
                    saved = client.memories.store("The SDK key is scoped to this app")
                    assert [m.id for m in client.memories.list()] == [saved.id]
                    point = client.snapshots.create()
                    assert isinstance(point, Snapshot)
                    assert point.store_id == store
                    with pytest.raises(PermissionDeniedError):
                        client.snapshots.keep(point.id)
                    with pytest.raises(PermissionDeniedError):
                        client.snapshots.create(scope="account")

                async def read() -> None:
                    async with AsyncClient(api_key=key, socket_path=path) as client:
                        assert (await client.session()).app == "sdk-socket"
                        assert [s.id for s in await client.snapshots.list()] == [point.id]

                asyncio.run(read())
            assert list(tmp_path.iterdir()) == []

            with httpx.Client(transport=httpx.HTTPTransport(uds=str(path)), base_url="http://localhost") as raw:
                auth = {"Authorization": f"Bearer {key}"}
                assert raw.get("/v1/snapshots").status_code == 401
                for host in ("localhost", "localhost:80"):
                    assert raw.get("/v1/snapshots", headers={**auth, "Host": host}).status_code == 200
                response = raw.get("/v1/snapshots", headers={**auth, "Host": "127.0.0.1:17690"})
                assert response.status_code == (200 if public_url else 403)
                assert raw.get("/v1/snapshots", headers={**auth, "Host": "localhost:17690"}).status_code == 403
                other = raw.get("/v1/snapshots", headers={**auth, "Knoggin-Store": personal})
                assert other.status_code == 400
                assert other.json()["error"]["code"] == "invalid_argument"
                assert raw.get(f"/v1/stores/{personal}/snapshots", headers=auth).status_code == 403
        finally:
            daemon.remove()
        assert not path.exists()


_AGENT_CHECK = """
import json
import os
import socket
import sys
from knoggin import Client, ConfigurationError, PermissionDeniedError

args = json.load(sys.stdin)
assert os.getuid() != args["owner"]
try:
    Client(socket_path=args["path"])
except ConfigurationError:
    pass
else:
    raise AssertionError("the key socket client accepted a missing key")
with Client(api_key=args["key"], socket_path=args["path"]) as client:
    assert client.session().store_id == args["app"]
    assert [m.summary for m in client.memories.list()] == ["An app memory"]
    assert [point.id for point in client.snapshots.list()] == [args["snapshot"]]
    try:
        client.snapshots.create(scope="account")
    except PermissionDeniedError:
        pass
    else:
        raise AssertionError("the app key took an account snapshot")
with socket.socket(socket.AF_UNIX) as owner:
    try:
        owner.connect(args["private"])
    except PermissionError:
        pass
    else:
        raise AssertionError("the private daemon socket accepted the agent")
"""


@pytest.mark.skipif(os.environ.get("KNOGGIN_CROSS_ACCOUNT") != "1", reason="needs the second OS account in CI")
def test_the_sdk_key_socket_reaches_one_app_from_a_second_account(executable: Path) -> None:
    folder = Path(os.environ["KNOGGIN_CROSS_ACCOUNT_FOLDER"])
    with key_socket_path(folder) as path:
        daemon = Daemon(executable, key_socket=path)
        try:
            assert daemon.address is None
            store, _, key = daemon.app_key("sdk-agent")
            with Client(api_key=key, socket_path=path) as app:
                app.memories.store("An app memory")
                point = app.snapshots.create()
                assert isinstance(point, Snapshot)
            assert daemon.control("POST", "/v1/memories", {"summary": "The owner's memory"}).status_code == 201

            home = path.parent / "empty-home"
            home.mkdir(mode=0o755)
            child = subprocess.run(
                [
                    "sudo",
                    "-n",
                    "-u",
                    "knoggin-agent",
                    "/usr/bin/env",
                    "-i",
                    f"HOME={home}",
                    f"KNOGGIN_HOME={home}",
                    sys.executable,
                    "-B",
                    "-I",
                    "-c",
                    _AGENT_CHECK,
                ],
                cwd="/",
                input=json.dumps(
                    {
                        "owner": os.getuid(),
                        "path": str(path),
                        "private": str(daemon.socket),
                        "key": key,
                        "app": store,
                        "snapshot": point.id,
                    }
                ),
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            assert child.returncode == 0, child.stderr
            assert list(home.iterdir()) == []
        finally:
            daemon.remove()
