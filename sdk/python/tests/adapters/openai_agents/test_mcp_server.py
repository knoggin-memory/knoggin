# SPDX-License-Identifier: Apache-2.0
"""`mcp_server()` without a Knoggin: where it connects, whose memory it holds, and what it passes through."""

from __future__ import annotations

import asyncio
import importlib
import json
import logging
import os
from collections.abc import Iterator
from importlib import metadata
from pathlib import Path
from typing import Any

import pytest
from agents import RunContextWrapper
from agents.mcp import MCPServerStreamableHttp, MCPUtil
from mcp import Tool as MCPTool

import knoggin
from knoggin import AsyncClient, Client, ConfigurationError, _tools, _transport
from knoggin.openai_agents import TOOLS, mcp_server
from knoggin.testing import fake

from ...unit.conftest import BASE, KEY
from ...unit.test_client import Server
from ...unit.test_client import folder as folder

ALL_TOOLS = [
    "get_context",
    "recall_memories",
    "get_memory",
    "find_similar_memories",
    "list_memories",
    "list_namespaces",
    "list_tags",
    "namespace_stats",
    "store_memory",
    "store_memories",
    "supersede_memory",
    "reinforce_memory",
    "move_memories",
    "create_namespace",
    "update_namespace_policy",
    "forget_memory",
    "forget_memories",
    "delete_namespace",
]


def http_module() -> Any:
    """The HTTP library the installed `mcp` works with."""
    return importlib.import_module("httpx2" if int(metadata.version("mcp").split(".")[0]) >= 2 else "httpx")


@pytest.fixture
def home(folder: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[Server]:
    """A daemon's home whose socket answers every request."""
    run = folder / "k" / "run"
    run.mkdir(parents=True, mode=0o700)
    (folder / "k").chmod(0o700)
    monkeypatch.setenv("KNOGGIN_HOME", str(folder / "k"))
    server = Server(run / "daemon.sock")
    try:
        yield server
    finally:
        server.close()


def send(server: MCPServerStreamableHttp) -> None:
    """One request through the HTTP client the Agents SDK will make for `server`."""

    async def go() -> None:
        factory = server.params["httpx_client_factory"]  # pyright: ignore[reportTypedDictNotRequiredAccess]
        async with factory(headers=server.params.get("headers"), timeout=5.0) as http:
            assert isinstance(http, http_module().AsyncClient)
            await http.post(server.params["url"], content=b"{}")

    asyncio.run(go())


def test_without_an_address_it_reaches_the_daemon_socket_with_the_client_the_installed_mcp_expects(
    home: Server,
) -> None:
    server = mcp_server()
    assert server.params["url"] == "http://localhost/mcp"
    send(server)
    assert home.received.startswith(b"POST /mcp HTTP/1.1\r\n")
    assert b"\r\nknoggin-namespace: default\r\n" in home.received.lower()
    assert b"authorization" not in home.received.lower()


def unavailable(result: Any) -> bool:
    """Whether a tool call's result tells the model only that memory is unavailable."""
    data: dict[str, Any] = result.model_dump(by_alias=True)
    return data["isError"] is True and [c["text"] for c in data["content"]] == [_tools.UNAVAILABLE]


def errors(caplog: pytest.LogCaptureFixture) -> list[str]:
    """Knoggin's log lines, each of which must be an ERROR."""
    lines = [r for r in caplog.records if r.name == "knoggin"]
    assert all(r.levelno == logging.ERROR for r in lines)
    return [r.getMessage() for r in lines]


def connect(server: MCPServerStreamableHttp) -> None:
    async def go() -> None:
        async with server:
            pass

    asyncio.run(go())


def test_the_daemon_folders_are_checked_before_each_request(home: Server, folder: Path) -> None:
    server = mcp_server()
    (folder / "k").chmod(0o777)
    with pytest.raises(ConfigurationError, match="cannot write"):
        send(server)
    assert home.received == b""


def test_a_daemon_that_is_not_running_fails_the_connection_with_its_own_error(
    folder: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (folder / "k").mkdir(mode=0o700)
    monkeypatch.setenv("KNOGGIN_HOME", str(folder / "k"))
    with pytest.raises(ConfigurationError, match="not running"):
        connect(mcp_server(timeout=5))


def test_the_daemon_folders_are_checked_with_their_own_error_before_connecting_listing_and_each_call(
    home: Server, folder: Path, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    sent: list[str] = []

    async def list_tools(self: Any, run_context: Any = None, agent: Any = None) -> list[MCPTool]:
        sent.append("list_tools")
        return []

    async def call_tool(self: Any, tool_name: str, arguments: dict[str, Any] | None, meta: Any = None) -> Any:
        sent.append(tool_name)

    monkeypatch.setattr(MCPServerStreamableHttp, "list_tools", list_tools)
    monkeypatch.setattr(MCPServerStreamableHttp, "call_tool", call_tool)
    server = mcp_server()
    (folder / "k").chmod(0o777)
    with pytest.raises(ConfigurationError, match="cannot write"):
        connect(server)
    with pytest.raises(ConfigurationError, match="cannot write"):
        asyncio.run(server.list_tools())
    # A tool call's error goes to the log, and the model is told only that memory is unavailable.
    assert unavailable(asyncio.run(server.call_tool("recall_memories", {"query": "q"})))
    (line,) = errors(caplog)
    assert "cannot write" in line
    assert sent == [] and home.received == b""


def test_the_model_hears_that_memory_is_unavailable_and_never_the_folder_a_check_refused(
    home: Server, folder: Path, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    sent: list[str] = []

    async def call_tool(self: Any, tool_name: str, arguments: dict[str, Any] | None, meta: Any = None) -> Any:
        sent.append(tool_name)

    monkeypatch.setattr(MCPServerStreamableHttp, "call_tool", call_tool)
    server = mcp_server()
    (folder / "k").chmod(0o777)
    # The Agents SDK's own call of an MCP tool, which answers what the model is shown.
    shown = asyncio.run(
        MCPUtil.invoke_mcp_tool(server, tool("recall_memories"), RunContextWrapper(None), json.dumps({"query": "q"}))
    )
    assert shown == {"type": "text", "text": _tools.UNAVAILABLE}
    (line,) = errors(caplog)
    assert "cannot write" in line and str(folder) in line  # the folder is in the log line only
    assert sent == [] and home.received == b""


def test_inside_a_fake_it_does_not_connect_and_nothing_reaches_a_real_knoggin(home: Server) -> None:
    with fake() as memory:
        for server in (mcp_server(user="maya"), mcp_server(client=memory.async_client)):
            with pytest.raises(ConfigurationError, match="fake"):
                connect(server)
        with pytest.raises(ConfigurationError, match="fake"):
            send(mcp_server())  # a request sent anyway is refused too
        assert memory.stored == []
    assert home.received == b""


def test_the_key_socket_carries_the_key_to_its_owner_and_refuses_another_peer(
    folder: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    sock = Server(folder / "k.sock")
    try:
        send(mcp_server(api_key=KEY, socket_path=folder / "k.sock"))
        assert f"Bearer {KEY}".encode() in sock.received
        sock.received = b""

        def another_user(s: Any) -> int:
            return os.getuid() + 1

        monkeypatch.setattr(_transport, "peer_uid", another_user)
        with pytest.raises(ConfigurationError, match="does not run as the socket's owner"):
            send(mcp_server(api_key=KEY, socket_path=folder / "k.sock"))
        assert sock.received == b""
    finally:
        sock.close()


def test_a_loopback_address_is_reached_directly_never_through_a_proxy(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("HTTP_PROXY", "http://192.0.2.1:9")
    monkeypatch.setenv("ALL_PROXY", "http://192.0.2.1:9")
    local = Server()
    try:
        send(mcp_server(f"http://127.0.0.1:{local.port}", KEY))
    finally:
        local.close()
    assert local.received.startswith(b"POST /mcp HTTP/1.1\r\n")


def test_a_real_client_is_refused_after_block_real_clients(home: Server, monkeypatch: pytest.MonkeyPatch) -> None:
    server = mcp_server()
    monkeypatch.setattr(_transport, "_blocked", True)
    with pytest.raises(ConfigurationError, match="block_real_clients"):
        send(server)
    assert home.received == b""


def test_an_address_keeps_the_key_rule() -> None:
    with pytest.raises(ConfigurationError, match="plain http"):
        mcp_server("http://memory.example.com", KEY)


def test_an_address_gives_the_mcp_url_and_only_the_key_and_namespace_headers() -> None:
    server = mcp_server(BASE, KEY, "w")
    assert server.params["url"] == f"{BASE}/mcp"
    assert server.params.get("headers") == {"Authorization": f"Bearer {KEY}", "Knoggin-Namespace": "w"}
    assert server.name == "knoggin"
    assert mcp_server(BASE, KEY).params.get("headers") == {
        "Authorization": f"Bearer {KEY}",
        "Knoggin-Namespace": "default",
    }


def test_it_sets_no_approval_and_passes_require_approval_through_unchanged() -> None:
    assert mcp_server(BASE, KEY)._needs_approval_policy is False
    policies: list[Any] = ["always", {"always": {"tool_names": ["store_memory"]}}, {"forget_memory": "always"}]
    for policy in policies:
        ours = mcp_server(BASE, KEY, require_approval=policy)
        theirs = MCPServerStreamableHttp(params={"url": BASE}, require_approval=policy)
        assert ours._needs_approval_policy == theirs._needs_approval_policy


def test_the_session_timeout_follows_timeout() -> None:
    server = mcp_server(BASE, KEY)
    assert (server.client_session_timeout_seconds, server.params.get("timeout")) == (30.0, 30.0)
    server = mcp_server(BASE, KEY, timeout=7.5)
    assert (server.client_session_timeout_seconds, server.params.get("timeout")) == (7.5, 7.5)
    server = mcp_server(client=Client(BASE, KEY, timeout=12.0))
    assert server.client_session_timeout_seconds == 12.0
    server = mcp_server(BASE, KEY, client_session_timeout_seconds=60.0)
    assert server.client_session_timeout_seconds == 60.0  # the caller's own value wins


def held(server: MCPServerStreamableHttp) -> str:
    headers = server.params.get("headers") or {}
    return headers["Knoggin-Namespace"]


def test_whose_memory_follows_the_precedence_line(monkeypatch: pytest.MonkeyPatch) -> None:
    assert held(mcp_server(BASE, KEY)) == "default"
    monkeypatch.setenv("KNOGGIN_NAMESPACE", "env")
    assert held(mcp_server(BASE, KEY)) == "env"
    assert held(mcp_server(client=AsyncClient(BASE, KEY, namespace="work"))) == "work"
    with knoggin.scope(namespace="scoped"):
        assert held(mcp_server(BASE, KEY)) == "scoped"
        assert held(mcp_server(BASE, KEY, "named")) == "named"
    with knoggin.scope(user="ann"):
        assert held(mcp_server(BASE, KEY)) == "u-ann"
        assert held(mcp_server(client=Client(BASE, KEY).for_user("bob"))) == "u-bob"
        assert held(mcp_server(BASE, KEY, user="maya")) == "u-maya"
    with knoggin.scope(client=Client(BASE, KEY).for_user("cy")):
        server = mcp_server()
        assert held(server) == "u-cy" and server.params.get("headers", {})["Authorization"] == f"Bearer {KEY}"


def test_a_call_in_a_scope_that_names_other_memory_is_refused_unless_the_memory_was_named(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    calls: list[dict[str, Any]] = []

    async def call_tool(self: Any, tool_name: str, arguments: dict[str, Any] | None, meta: Any = None) -> Any:
        calls.append(arguments or {})

    monkeypatch.setattr(MCPServerStreamableHttp, "call_tool", call_tool)
    outside = mcp_server(BASE, KEY)  # made at start-up, outside any scope: the default namespace
    with knoggin.scope(user="ann"):
        in_ann = mcp_server(BASE, KEY)
    named = [mcp_server(BASE, KEY, user="maya"), mcp_server(BASE, KEY, "team")]
    named.append(mcp_server(client=Client(BASE, KEY).for_user("maya")))

    async def go() -> None:
        for scope in (knoggin.scope(user="bob"), knoggin.scope(client=Client(BASE, KEY).for_user("bob"))):
            with scope:
                for server in (outside, in_ann):
                    assert unavailable(await server.call_tool("store_memory", {"summary": "bob's"}))
                for server in named:
                    await server.call_tool("recall_memories", {"query": "q"})
        with knoggin.scope(user="ann"):
            await in_ann.call_tool("store_memory", {"summary": "ann's"})
        with knoggin.scope(namespace="DEFAULT"):
            await outside.call_tool("recall_memories", {"query": "q"})
        await in_ann.call_tool("recall_memories", {"query": "q"})  # no scope open: the memory it was made for

    asyncio.run(go())
    assert [c["namespace"] for c in calls] == [*["u-maya", "team", "u-maya"] * 2, "u-ann", "default", "u-ann"]
    lines = errors(caplog)
    assert len(lines) == 4 and all("names another" in line for line in lines)


def a_user(ctx: object) -> str:
    return "maya"


@pytest.mark.parametrize(
    ("kwargs", "message"),
    [
        ({"user": "maya", "namespace": "work"}, "not both"),
        ({"client": Client(BASE, KEY).for_user("bob"), "user": "maya"}, "one end user"),
        ({"client": Client(BASE, KEY).for_user("bob"), "namespace": "work"}, "one end user"),
        ({"client": Client(BASE, KEY), "base_url": BASE}, "not both"),
        ({"client": "https://memory.example.com"}, "client"),
        ({"base_url": BASE, "api_key": KEY, "user": a_user}, "one end user's ID"),
    ],
)
def test_a_wrong_option_fails_when_the_server_is_made(kwargs: dict[str, Any], message: str) -> None:
    with pytest.raises(ConfigurationError, match=message):
        mcp_server(**kwargs)


def test_require_scope_with_no_one_named_fails_when_the_server_is_made(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("KNOGGIN_REQUIRE_SCOPE", "1")
    with pytest.raises(ConfigurationError, match="require_scope"):
        mcp_server(BASE, KEY)
    assert held(mcp_server(BASE, KEY, user="maya")) == "u-maya"


def tool(name: str) -> MCPTool:
    properties: dict[str, Any] = {"namespace": {"type": "string"}, "query": {"type": "string"}}
    if name == "get_context":
        properties["namespaces"] = {"type": "boolean"}
    if name == "store_memories":
        item = {"type": "object", "properties": {"summary": {"type": "string"}, "namespace": {"type": "string"}}}
        properties = {"memories": {"type": "array", "items": item}}
    return MCPTool.model_validate({"name": name, "inputSchema": {"type": "object", "properties": properties}})


def test_the_model_sees_only_the_tools_of_one_namespace_and_no_namespace_argument(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    async def every_tool(self: Any, run_context: Any = None, agent: Any = None) -> list[MCPTool]:
        return [tool(n) for n in ALL_TOOLS]

    monkeypatch.setattr(MCPServerStreamableHttp, "list_tools", every_tool)
    tools = asyncio.run(mcp_server(BASE, KEY, user="maya").list_tools())
    assert [t.name for t in tools] == list(TOOLS)
    assert not {"list_namespaces", "move_memories", "create_namespace", "delete_namespace"} & {t.name for t in tools}
    for t in tools:
        assert "namespace" not in str(t.model_dump(by_alias=True)["inputSchema"]), t.name


def test_every_call_is_made_in_the_held_namespace_whatever_the_model_sent(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    calls: list[tuple[str, dict[str, Any] | None]] = []

    async def call_tool(self: Any, tool_name: str, arguments: dict[str, Any] | None, meta: Any = None) -> Any:
        calls.append((tool_name, arguments))

    monkeypatch.setattr(MCPServerStreamableHttp, "call_tool", call_tool)
    server = mcp_server(BASE, KEY, user="maya")

    async def go() -> None:
        await server.call_tool("recall_memories", {"query": "q", "namespace": "u-bob"})
        await server.call_tool("get_memory", {"id": "x"})
        await server.call_tool("get_context", {"namespaces": True, "namespace": "default"})
        await server.call_tool(
            "store_memories", {"memories": [{"summary": "a", "namespace": "u-bob"}, {"summary": "b"}]}
        )
        await server.call_tool("forget_memories", None)
        for name in ("list_namespaces", "move_memories", "create_namespace", "delete_namespace", "unknown"):
            assert unavailable(await server.call_tool(name, {"name": "u-bob"}))

    asyncio.run(go())
    assert calls == [
        ("recall_memories", {"query": "q", "namespace": "u-maya"}),
        ("get_memory", {"id": "x", "namespace": "u-maya"}),
        ("get_context", {"namespaces": False, "namespace": "u-maya"}),
        (
            "store_memories",
            {"memories": [{"summary": "a", "namespace": "u-maya"}, {"summary": "b", "namespace": "u-maya"}]},
        ),
        ("forget_memories", {"namespace": "u-maya"}),
    ]
    lines = errors(caplog)
    assert len(lines) == 5 and all("one namespace" in line for line in lines)
