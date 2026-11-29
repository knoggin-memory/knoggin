# SPDX-License-Identifier: Apache-2.0
"""Long-term memory for an OpenAI Agents SDK agent (extra `knoggin[openai-agents]`).

```python
from agents import Agent
from knoggin.openai_agents import memory_tools
agent = Agent(name="assistant", tools=memory_tools(user=lambda ctx: ctx.context.user_id))
```

`memory_tools()` gives the model `recall_memories` and `store_memory` as `function_tool`s over the default
client: the local daemon's socket, or `KNOGGIN_BASE_URL`. A save is made at once; Knoggin adds no
approval. `user` and `namespace` are a string or a function of the run context. The model never chooses
them, and a function that returns nothing gives the model no memory for that call.

When a person should approve each save, turn on the framework's own approval with
`memory_tools(needs_approval=True)`, or with your own function of the run context, the arguments and the
call ID. The save then shows up in `result.interruptions`, and nothing reaches Knoggin until
`state.approve(...)`. A save approved more than `pending_timeout` seconds after the model asked for it
(default 1 hour, 1 minute to 24 hours) is not made. The Agents SDK keeps no time in its run state, so the
tools note the time when they first see the call, by its call ID, in one table for the whole process, and
keep it until the save is made. The limit holds wherever the run resumes in that process, also through
tools made again (an agent built per request). A run state resumed in another process was never seen
there, so it has no age and its save is made. Tools run on the run's event loop, so `knoggin.scope()`
reaches them.

`mcp_server()` gives an agent Knoggin's MCP tools, held to one namespace:

```python
async with mcp_server(user="u_123") as knoggin:     # one end user's memory, over the local socket
    agent = Agent(name="assistant", mcp_servers=[knoggin])
```

Without an address it reaches the local daemon over its Unix socket. It offers the tools that act on one
namespace's memories, without a namespace argument, and sends every call with that namespace: an end
user's (`user`, a `for_user` client or an open `knoggin.scope(user=...)`), a namespace you name, or the
default one. An open scope is read when the server is made: a call made later inside a scope that names
other memory is refused. A call refused by this or by a wrong setting answers the model `Memory is
unavailable right now.`, and the reason is logged at ERROR. Listing, creating, moving and deleting
namespaces is not offered. It sets no approval: `require_approval=` is passed to the Agents SDK as given.
Inside `knoggin.testing.fake()` it does not connect, because the fake does not serve MCP.
"""

from __future__ import annotations

import contextlib
import importlib
import inspect
import os
from collections.abc import Awaitable, Callable
from dataclasses import replace
from importlib import metadata
from typing import Any

from agents import RunContextWrapper, Tool, function_tool
from agents.mcp import MCPServerStreamableHttp
from agents.tool_context import ToolContext
from mcp import Tool as MCPTool
from mcp.types import CallToolResult

from . import _pending, _scope, _tools, _transport
from ._async_client import AsyncClient
from ._client import Client
from ._config import Settings, resolve
from ._scope import Target
from .errors import ConfigurationError

__all__ = ["TOOLS", "mcp_server", "memory_tools"]

Who = str | Callable[[RunContextWrapper[Any]], str | None] | None
"""An end user's ID or a namespace: a string, or a function of the run context that returns one."""
Approval = bool | Callable[[RunContextWrapper[Any], dict[str, Any], str], bool | Awaitable[bool]]

TOOLS = (
    "get_context",
    "recall_memories",
    "get_memory",
    "find_similar_memories",
    "list_memories",
    "list_tags",
    "namespace_stats",
    "store_memory",
    "store_memories",
    "supersede_memory",
    "reinforce_memory",
    "forget_memory",
    "forget_memories",
)
"""The MCP tools `mcp_server()` offers: those that act on the memories of one namespace."""
DEFAULT_NAMESPACE = "default"
STORE_ARGUMENTS = frozenset({"summary", "full_text", "tags", "entities"})
IN_FAKE = (
    "mcp_server() does not connect inside knoggin.testing.fake(): the fake does not serve MCP. "
    "Test the agent with memory_tools() instead."
)
MOVED = (
    "This MCP server reads its memory from the knoggin.scope() open when it is made, and the scope open now "
    "names another: make the server inside this scope, or give it user= or namespace=."
)

_SEEN = _pending.FirstSeen()
"""When each held `store_memory` call was first seen, by the Agents SDK's call ID. One table for the whole
process, so tools made again for each request still know how long a call has waited."""


def memory_tools(
    *,
    client: Client | AsyncClient | None = None,
    user: Who = None,
    namespace: Who = None,
    limit: int = 5,
    save: bool = True,
    needs_approval: Approval = False,
    pending_timeout: float = _pending.DEFAULT_TIMEOUT,
) -> list[Tool]:
    """`recall_memories` and, unless `save=False`, `store_memory`, for `Agent(tools=...)`.

    `client` is a `Client` or `AsyncClient`; without one, the default client (`knoggin.use`, the open
    scope's, or one from the environment). `user` is an end user's ID and `namespace` a namespace, each a
    string or a function of the run context; give one of them, or neither. `limit` is how many memories a
    recall brings back (1 to 100). `needs_approval` is the Agents SDK's own approval switch for the save tool,
    off by default. `pending_timeout` is how long, in seconds, a save may wait for that approval (60 to
    86,400). A wrong option raises `ConfigurationError` here.
    """
    _tools.check_options(limit, save)
    timeout = _pending.check_timeout(pending_timeout)
    _check_who(client, user, namespace)
    if not isinstance(needs_approval, bool) and not callable(needs_approval):  # pyright: ignore[reportUnnecessaryIsInstance]
        raise ConfigurationError(
            "needs_approval must be True, False, or a function of the run context, arguments and call ID"
        )

    def memory(ctx: RunContextWrapper[Any]) -> AsyncClient | None:
        """The client of this call, or None when the call names no one."""
        c = _scope.client_of(AsyncClient, client)
        if user is not None:
            uid = user(ctx) if callable(user) else user
            return c.for_user(uid) if uid else None
        if namespace is not None:
            name = namespace(ctx) if callable(namespace) else namespace
            return _held(c, name) if name else None
        return c

    async def recall_memories(ctx: ToolContext[Any], query: str) -> str:
        try:
            c = memory(ctx)
        except Exception as e:
            _tools.log_failure(e, saving=False)
            return _tools.UNAVAILABLE
        return await _tools.arecall(c, query, limit=limit)

    async def store_memory(
        ctx: ToolContext[Any],
        summary: str,
        full_text: str | None = None,
        tags: list[str] | None = None,
        entities: list[str] | None = None,
    ) -> str:
        requested_at = _SEEN.get(ctx.tool_call_id)
        try:
            c = memory(ctx)
        except Exception as e:
            _tools.log_failure(e, saving=True)
            return _tools.UNAVAILABLE
        answer = await _tools.astore(c, summary, full_text, tags, entities, requested_at=requested_at, timeout=timeout)
        if answer == _tools.SAVED:
            # Forgotten only once saved: the same run state resumed again after a refusal is still timed.
            _SEEN.pop(ctx.tool_call_id)
        return answer

    async def ask(ctx: RunContextWrapper[Any], arguments: dict[str, Any], call_id: str) -> bool:
        """The framework's approval question: notes when the call was first seen, then answers as asked."""
        _SEEN.note(call_id)
        if isinstance(needs_approval, bool):
            return needs_approval
        if frozenset(arguments) != STORE_ARGUMENTS:
            # A call the model did not fill in exactly as the tool takes it: the Agents SDK holds such a call
            # for approval without asking a function, and so does this one.
            return True
        answer = needs_approval(ctx, arguments, call_id)
        return bool(await answer if inspect.isawaitable(answer) else answer)

    recall_memories.__doc__, store_memory.__doc__ = _tools.RECALL_DOC, _tools.STORE_DOC
    tools: list[Tool] = [function_tool(recall_memories)]
    if save:
        tool = function_tool(store_memory, needs_approval=ask if needs_approval is not False else False)
        if needs_approval is not False:
            # The Agents SDK asks a `function_tool`'s approval function only when the model gave every
            # argument; a call that left out an optional one is held without asking, so its first sight would
            # go unnoted and its wait unbounded. Through a plain invoker the SDK asks for every call.
            invoke = tool.on_invoke_tool

            async def ask_always(ctx: ToolContext[Any], input: str) -> Any:
                return await invoke(ctx, input)

            tool.on_invoke_tool = ask_always
        tools.append(tool)
    return tools


def _check_who(client: object, user: object, namespace: object) -> None:
    if client is not None and not isinstance(client, Client | AsyncClient):
        raise ConfigurationError("client must be a knoggin Client or AsyncClient")
    if user is not None and namespace is not None:
        raise ConfigurationError("Give user or namespace, not both")
    if (
        isinstance(client, Client | AsyncClient)
        and client._pin is not None
        and (user is not None or namespace is not None)
    ):
        raise ConfigurationError("This client belongs to one end user: leave out user and namespace")
    for who in (user, namespace):
        if who is not None and not callable(who) and not (isinstance(who, str) and who):
            raise ConfigurationError("user and namespace are a non-empty string or a function of the run context")
    if isinstance(user, str):
        _scope.user_namespace(user)  # a wrong ID fails here


def _held(client: AsyncClient, namespace: str) -> AsyncClient:
    """A copy of `client` held to one namespace, as `for_user` holds one to an end user's: an open scope does
    not move it, and its by-ID calls check that namespace."""
    if client._pin is not None:
        raise ConfigurationError(_scope.SPANS.format(what=f"the namespace {namespace!r}"))
    held = client.with_options()
    held._pin = Target(namespace, user=False)
    return held


def mcp_server(
    base_url: str | None = None,
    api_key: str | None = None,
    namespace: str | None = None,
    *,
    client: Client | AsyncClient | None = None,
    user: str | None = None,
    socket_path: str | os.PathLike[str] | None = None,
    timeout: float | None = None,
    name: str = "knoggin",
    **kwargs: Any,
) -> MCPServerStreamableHttp:
    """The Agents SDK's MCP server object for Knoggin, held to one namespace.

    Where: `client`'s settings, else `base_url`, `api_key` and `socket_path`, else the open scope's client,
    else `KNOGGIN_BASE_URL` and `KNOGGIN_API_KEY`, else the local daemon's socket. Whose memory: `user` (an
    end user's ID), else `namespace`, else `client`'s end user, else the open scope's, else the client's
    default namespace or `KNOGGIN_NAMESPACE`, else the default namespace. The open scope is read here, once:
    unless `user`, `namespace` or a `for_user` client given as `client` named the memory, a call made later
    inside a scope that names other memory is refused. A tool call refused by that or by a wrong setting
    answers the model `Memory is unavailable right now.` and logs the reason at ERROR; connecting and
    listing the tools raise `ConfigurationError`. `timeout` (default the client's, or 30 seconds) bounds each
    request and the MCP session's wait for an answer. Other keyword arguments, such as `require_approval`, go
    to `MCPServerStreamableHttp` unchanged.
    """
    given = client
    if client is not None:
        if not isinstance(client, Client | AsyncClient):  # pyright: ignore[reportUnnecessaryIsInstance]
            raise ConfigurationError("client must be a knoggin Client or AsyncClient")
        if base_url or api_key or socket_path:
            raise ConfigurationError("Give client, or base_url, api_key and socket_path, not both")
    elif not (base_url or api_key or socket_path):
        client = _scope.default_client()
    settings = client._settings if client is not None else resolve(base_url, api_key, None, 30.0, 0, socket_path)
    if timeout is not None:
        settings = replace(settings, timeout=timeout)
    pin = client._pin if client is not None else None
    if user is not None and namespace is not None:
        raise ConfigurationError("Give user or namespace, not both")
    if pin is not None and (user is not None or namespace is not None):
        raise ConfigurationError("This client belongs to one end user: leave out user and namespace")
    if user is not None:
        if not isinstance(user, str):  # pyright: ignore[reportUnnecessaryIsInstance]
            raise ConfigurationError("mcp_server takes one end user's ID; memory_tools takes a function of the run")
        target: Target | None = Target(_scope.user_namespace(user), user=True)
    elif namespace is not None:
        target = Target(namespace, user=False)
    else:
        default = Target(settings.namespace, user=False) if settings.namespace else None
        target = pin or _scope.open_target() or default
    if target is None and settings.require_scope:
        raise ConfigurationError(_scope.REQUIRED)
    held = target.namespace if target is not None else DEFAULT_NAMESPACE
    headers = {"Knoggin-Namespace": held}
    if settings.api_key:
        headers["Authorization"] = f"Bearer {settings.api_key}"
    return _OneNamespace(
        held,
        settings,
        create=target is not None and target.user,
        named=user is not None or namespace is not None or (given is not None and given._pin is not None),
        params={
            "url": f"{settings.base_url or 'http://localhost'}/mcp",
            "headers": headers,
            "timeout": settings.timeout,
            "httpx_client_factory": _http_client(settings),
        },
        name=name,
        **{"client_session_timeout_seconds": settings.timeout, **kwargs},
    )


class _OneNamespace(MCPServerStreamableHttp):
    """Knoggin's MCP server held to one namespace: only the tools of `TOOLS`, shown without a namespace
    argument, and every call made in that namespace whatever the model sent.

    The client's checks run before each send here too: inside the MCP transport their error would reach the
    caller only as a cancellation or a closed connection. A tool call they refuse answers the model
    `Memory is unavailable right now.` and logs the reason at ERROR. `named`: the namespace came from `user`,
    `namespace` or a `for_user` client, which an open scope does not move."""

    def __init__(self, namespace: str, settings: Settings, *, create: bool, named: bool, **kwargs: Any) -> None:
        super().__init__(**kwargs)
        self._namespace, self._settings, self._create, self._named = namespace, settings, create, named

    async def connect(self) -> None:
        _check(self._settings)
        await super().connect()  # type: ignore[no-untyped-call]
        if self._create:
            # An end user's namespace is made on the first connection, so that reads find it empty and the
            # first save lands. One that exists, or a read-only key, refuses this, and that changes nothing.
            with contextlib.suppress(Exception):
                await super().call_tool("create_namespace", {"name": self._namespace})

    async def list_tools(self, run_context: RunContextWrapper[Any] | None = None, agent: Any = None) -> list[MCPTool]:
        _check(self._settings)
        tools: list[MCPTool] = []
        for tool in await super().list_tools(run_context, agent):
            if tool.name in TOOLS:
                data = tool.model_dump(by_alias=True)
                properties: dict[str, Any] = data["inputSchema"].get("properties", {})
                properties.pop("namespace", None)
                properties.pop("namespaces", None)
                properties.get("memories", {}).get("items", {}).get("properties", {}).pop("namespace", None)
                tools.append(type(tool).model_validate(data))
        return tools

    async def call_tool(
        self, tool_name: str, arguments: dict[str, Any] | None, meta: dict[str, Any] | None = None
    ) -> CallToolResult:
        try:
            if tool_name not in TOOLS:
                raise ConfigurationError(f"{tool_name} is not offered: this connection reaches one namespace")
            if (
                not self._named
                and (now := _scope_now()) is not None
                and now.namespace.lower() != self._namespace.lower()
            ):
                # The server took its memory from the scope open when it was made; a call in another one would
                # land in the wrong memory.
                raise ConfigurationError(MOVED)
            _check(self._settings)
            args = dict(arguments or {})
            if tool_name == "store_memories":
                items: list[Any] = args.get("memories") or []
                args["memories"] = [{**m, "namespace": self._namespace} if isinstance(m, dict) else m for m in items]
            else:
                args["namespace"] = self._namespace
            if tool_name == "get_context":
                args["namespaces"] = False
            return await super().call_tool(tool_name, args, meta)
        except ConfigurationError as e:
            # The developer's to fix, and its words may name a folder: the model hears only that memory is
            # unavailable, as from the other tools, and the reason goes to the log.
            _tools.log_failure(e, saving=False)
            return CallToolResult.model_validate(
                {"content": [{"type": "text", "text": _tools.UNAVAILABLE}], "isError": True}
            )


def _scope_now() -> Target | None:
    """The memory an open scope names now: its client's end user, else its user or namespace."""
    c = _scope.open_client()
    return (c._pin if c is not None else None) or _scope.open_target()


def _check(settings: Settings) -> None:
    """The client's checks before a request, and a refusal inside a fake, which does not serve MCP."""
    if _transport.doubles:
        raise ConfigurationError(IN_FAKE)
    _transport.before_send(settings)


def _http_client(settings: Settings) -> Callable[..., Any]:
    """The `httpx_client_factory` for the installed `mcp`: an `httpx2` client from version 2, an `httpx` one
    before. Like the SDK's own clients, it goes to the daemon's socket, the key-only socket (checking its
    peer), or a loopback or plain-http address directly, never through a proxy; it runs the client's checks
    before each request."""
    v2 = int(metadata.version("mcp").split(".")[0]) >= 2
    http: Any = importlib.import_module("httpx2" if v2 else "httpx")
    core: Any = importlib.import_module("httpcore2" if v2 else "httpcore")

    async def check(request: Any) -> None:
        _check(settings)

    def factory(headers: dict[str, str] | None = None, timeout: Any = None, auth: Any = None) -> Any:
        transport = None
        if settings.base_url is None:
            transport = http.AsyncHTTPTransport(uds=str(settings.socket))
            if settings.socket_path is not None:
                if type(transport._pool) is not core.AsyncConnectionPool:
                    raise ConfigurationError("socket_path does not work with this version of the MCP client")
                transport._pool = core.AsyncConnectionPool(
                    uds=str(settings.socket),
                    network_backend=_transport._AsyncPeerChecked(core.AnyIOBackend()),
                    **_transport._LIMITS,
                )
        elif _transport._direct(settings):
            transport = http.AsyncHTTPTransport()
        return http.AsyncClient(
            transport=transport,
            headers=headers,
            timeout=timeout,
            auth=auth,
            follow_redirects=False,
            event_hooks={"request": [check]},
        )

    return factory
