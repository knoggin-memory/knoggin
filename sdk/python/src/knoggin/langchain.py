# SPDX-License-Identifier: Apache-2.0
"""Long-term memory for a LangChain agent (extra `knoggin[langchain]`).

```python
from langchain.agents import create_agent
from knoggin.langchain import KnogginMiddleware
agent = create_agent("<model>", middleware=[KnogginMiddleware(user=lambda rt: rt.context.user_id)])
```

`KnogginMiddleware` gives the model `recall_memories` and `store_memory` and the instruction text, and
saves at once: Knoggin asks nobody. For a person's approval of each save, add LangChain's own
`HumanInTheLoopMiddleware(interrupt_on={"store_memory": True})` and a checkpointer; approve, edit and
reject then work as LangChain documents. The held call waits in the checkpoint, and an approval later
than `pending_timeout` saves nothing: the middleware stamps the time on the model's message
(`additional_kwargs["knoggin_requested_at"]`), which the checkpoint keeps, so the limit holds in another
process too. A graph without the middleware uses `ToolNode(memory_tools())`; its calls carry no time,
so a held one is saved whenever it is approved.

With `ingest=` (a LiteLLM model name, or a function given the messages and answering the model's text)
each finished run's new turn, the last user message and the answers after it, goes through
`client.ingest` and is saved at once.

`user` and `namespace` are a string, or a function of the run's `Runtime` (the tools get LangChain's
`ToolRuntime`; both carry the `context=` of the run). A function that returns nothing means no memory
for that run. Checked against langchain 1.5 and langgraph 1.2: the stamp is in `ToolRuntime.state`
when the tool runs, also after a reviewer edited the call, and LangGraph runs sync tools on threads
that carry `knoggin.scope`.
"""

# No `from __future__ import annotations`: LangChain reads the tools' annotations as real types.

from collections.abc import Awaitable, Callable, Mapping, Sequence
from dataclasses import dataclass, replace
from datetime import datetime
from typing import Any, TypeVar, cast

from langchain.agents.middleware import AgentMiddleware, AgentState, ModelRequest, ModelResponse
from langchain.tools import ToolRuntime
from langchain_core.messages import AIMessage, BaseMessage, HumanMessage, SystemMessage, ToolMessage
from langchain_core.tools import BaseTool, StructuredTool
from langgraph.runtime import Runtime

from . import _decorators, _flows, _pending, _render, _scope, _tools
from ._async_client import AsyncClient
from ._client import Client
from ._flows import Model
from .errors import ConfigurationError
from .models import Recalled

__all__ = ["KnogginMiddleware", "memory_tools", "recalled"]

STAMP = "knoggin_requested_at"
"""The key in a model message's `additional_kwargs` that holds when the model made its `store_memory` call."""

C = TypeVar("C", Client, AsyncClient)
Whose = str | Callable[[Any], str | None] | None


@dataclass(frozen=True)
class _Memory:
    """Whose memory the tools and the hooks use, and how much of it a recall brings back."""

    client: Client | AsyncClient | None
    user: Whose
    namespace: Whose
    limit: int

    def target(self, kind: type[C], runtime: Any, *, automatic: bool = False) -> tuple[C | None, str | None] | None:
        """The client for one call and the namespace it names; no client when a function gave no identity.
        None, after an ERROR line, when that could not be worked out (a wrong setting, a failing function)."""
        try:
            user = self.user(runtime) if callable(self.user) else self.user
            namespace = self.namespace(runtime) if callable(self.namespace) else self.namespace
            if (callable(self.user) and not user) or (callable(self.namespace) and not namespace):
                return None, None
            c = _decorators._automatic(kind, self.client) if automatic else _scope.client_of(kind, self.client)
            return (c.for_user(user) if user else c), namespace
        except Exception as e:
            _tools.log_failure(e, saving=False)
            return None


def _memory(client: Client | AsyncClient | None, user: Whose, namespace: Whose, limit: int, save: bool) -> _Memory:
    """The options every LangChain surface takes, checked when it is made."""
    _tools.check_options(limit, save)
    if client is not None and not isinstance(client, Client | AsyncClient):  # pyright: ignore[reportUnnecessaryIsInstance]
        raise ConfigurationError("client must be a knoggin Client or AsyncClient")
    if user is not None and namespace is not None:
        raise ConfigurationError("Give a user or a namespace, not both")
    for name, value in (("user", user), ("namespace", namespace)):
        if not (value is None or callable(value) or (isinstance(value, str) and value)):  # pyright: ignore[reportUnnecessaryIsInstance]
            raise ConfigurationError(f"{name} must be a non-empty string or a function of the run's runtime")
    if client is not None and client._pin is not None and (user, namespace) != (None, None):
        raise ConfigurationError("This client belongs to one end user already: leave out user and namespace")
    return _Memory(client, user, namespace, limit)


def _requested_at(runtime: ToolRuntime[Any, Any]) -> datetime | None:
    """When the model made this tool call: the stamp `KnogginMiddleware` put on the model's message. None
    without the middleware, or when the message is not in the state."""
    state: Any = runtime.state  # a dict, a model, or for a ToolNode given one, the list of messages
    found: Sequence[Any] | None = (
        cast(dict[str, Any], state).get("messages") if isinstance(state, dict) else getattr(state, "messages", state)
    )
    for m in reversed(found if isinstance(found, list) else []):
        if isinstance(m, AIMessage) and any(c.get("id") == runtime.tool_call_id for c in m.tool_calls):
            stamp = m.additional_kwargs.get(STAMP)
            try:
                return datetime.fromisoformat(stamp) if isinstance(stamp, str) else None
            except ValueError:
                return None
    return None


def _tools_of(memory: _Memory, *, save: bool, timeout: float) -> list[BaseTool]:
    def recall_memories(query: str, *, runtime: ToolRuntime[Any, Any]) -> tuple[str, Recalled | None]:
        if (t := memory.target(Client, runtime)) is None:
            return _tools.UNAVAILABLE, None
        return _tools.recalled(t[0], query, limit=memory.limit, namespace=t[1])

    async def arecall_memories(query: str, *, runtime: ToolRuntime[Any, Any]) -> tuple[str, Recalled | None]:
        if (t := memory.target(AsyncClient, runtime)) is None:
            return _tools.UNAVAILABLE, None
        return await _tools.arecalled(t[0], query, limit=memory.limit, namespace=t[1])

    def store_memory(
        summary: str,
        full_text: str | None = None,
        tags: list[str] | None = None,
        entities: list[str] | None = None,
        *,
        runtime: ToolRuntime[Any, Any],
    ) -> str:
        if (t := memory.target(Client, runtime)) is None:
            return _tools.UNAVAILABLE
        at = _requested_at(runtime)
        return _tools.store(t[0], summary, full_text, tags, entities, requested_at=at, timeout=timeout, namespace=t[1])

    async def astore_memory(
        summary: str,
        full_text: str | None = None,
        tags: list[str] | None = None,
        entities: list[str] | None = None,
        *,
        runtime: ToolRuntime[Any, Any],
    ) -> str:
        if (t := memory.target(AsyncClient, runtime)) is None:
            return _tools.UNAVAILABLE
        at = _requested_at(runtime)
        return await _tools.astore(
            t[0], summary, full_text, tags, entities, requested_at=at, timeout=timeout, namespace=t[1]
        )

    recall_memories.__doc__, store_memory.__doc__ = _tools.RECALL_DOC, _tools.STORE_DOC
    # The recall tool's artifact is the `Recalled`, so `ToolMessage.artifact` says what the model was shown.
    out: list[BaseTool] = [
        StructuredTool.from_function(
            recall_memories, arecall_memories, parse_docstring=True, response_format="content_and_artifact"
        )
    ]
    if save:
        out.append(StructuredTool.from_function(store_memory, astore_memory, parse_docstring=True))
    return out


def memory_tools(
    *,
    client: Client | AsyncClient | None = None,
    user: Whose = None,
    namespace: Whose = None,
    limit: int = 5,
    save: bool = True,
) -> list[BaseTool]:
    """`recall_memories` and `store_memory` as LangChain tools, for a graph without `KnogginMiddleware`:
    `ToolNode(memory_tools())`. Their calls carry no time, so a call held for approval is saved whenever
    it is approved. `save=False` gives the recall tool only."""
    return _tools_of(_memory(client, user, namespace, limit, save), save=save, timeout=_pending.DEFAULT_TIMEOUT)


def _instructed(request: ModelRequest[Any]) -> ModelRequest[Any]:
    """The request with the instruction text after the developer's own system message."""
    system = request.system_message
    if system is None:
        return request.override(system_message=SystemMessage(_tools.INSTRUCTIONS))
    content: Any = (
        f"{system.content}\n\n{_tools.INSTRUCTIONS}"
        if isinstance(system.content, str)
        else [*system.content, {"type": "text", "text": _tools.INSTRUCTIONS}]
    )
    return request.override(system_message=system.model_copy(update={"content": content}))


def _stamped(response: ModelResponse[Any]) -> ModelResponse[Any]:
    """The response with the time on each model message that calls `store_memory`."""
    now = _pending._now().isoformat()
    return replace(
        response,
        result=[
            m.model_copy(update={"additional_kwargs": {**m.additional_kwargs, STAMP: now}})
            if isinstance(m, AIMessage) and any(c["name"] == "store_memory" for c in m.tool_calls)
            else m
            for m in response.result
        ],
    )


def _last_turn(messages: Sequence[BaseMessage]) -> list[dict[str, str]]:
    """The run's new turn as `client.ingest` takes it: the last user message and the model's answers after it."""
    start = max((i for i, m in enumerate(messages) if isinstance(m, HumanMessage)), default=0)
    return [
        {"role": "user" if isinstance(m, HumanMessage) else "assistant", "content": str(m.text)}
        for m in messages[start:]
        if isinstance(m, HumanMessage | AIMessage)
    ]


def _noted(message: HumanMessage, found: Recalled) -> dict[str, Any] | None:
    """The state update that puts the notes block at the start of the user's turn (the same message, by ID)."""
    block = found.as_prompt()
    if not block:
        return None
    content: Any = (
        f"{block}\n\n{message.content}"
        if isinstance(message.content, str)
        else [{"type": "text", "text": block}, *message.content]
    )
    return {"messages": [message.model_copy(update={"content": content})]}


class KnogginMiddleware(AgentMiddleware[AgentState[Any], Any, Any]):
    """Gives a LangChain agent long-term memory: the two tools, the instruction text, and with `inject`
    the notes for each user turn.

    - `client`: a `Client` or `AsyncClient`; None, the default client.
    - `user`, `namespace`: whose memory, a string or a function of the run's runtime; not both.
    - `limit`: memories per recall (1 to 100). `save=False`: the model gets the recall tool only.
    - `inject`: also recall for each new user turn before the model runs, and put the notes block at the
      start of that turn (once, never in the system message). It is automatic memory: 2 seconds, no
      retries, and it never counts as use.
    - `ingest`: a model (a LiteLLM model name, or a function given the messages and answering the model's
      text) that turns each finished run's new turn into memories, saved at once with `client.ingest`.
      Automatic memory too: a failure is logged and the run's result stands, and a read-only key stops it
      calling the model after one WARNING.
    - `pending_timeout`: seconds a `store_memory` call held for approval may wait (60 to 86,400).

    It raises no interrupt of its own.
    """

    def __init__(
        self,
        *,
        client: Client | AsyncClient | None = None,
        user: Whose = None,
        namespace: Whose = None,
        limit: int = 5,
        save: bool = True,
        inject: bool = False,
        ingest: Model | None = None,
        pending_timeout: float = _pending.DEFAULT_TIMEOUT,
    ) -> None:
        self._memory = _memory(client, user, namespace, limit, save)
        if not isinstance(inject, bool):  # pyright: ignore[reportUnnecessaryIsInstance]
            raise ConfigurationError("inject must be True or False")
        if ingest is not None:
            _flows._check([], ingest, None, None, 1)  # a wrong model, or a model name without LiteLLM
        self.inject, self.ingest = inject, ingest
        self.pending_timeout = _pending.check_timeout(pending_timeout)
        self.tools = _tools_of(self._memory, save=save, timeout=self.pending_timeout)

    def wrap_model_call(
        self, request: ModelRequest[Any], handler: Callable[[ModelRequest[Any]], ModelResponse[Any]]
    ) -> ModelResponse[Any]:
        return _stamped(handler(_instructed(request)))

    async def awrap_model_call(
        self, request: ModelRequest[Any], handler: Callable[[ModelRequest[Any]], Awaitable[ModelResponse[Any]]]
    ) -> ModelResponse[Any]:
        return _stamped(await handler(_instructed(request)))

    def _turn(
        self, state: AgentState[Any], runtime: Runtime[Any], kind: type[C]
    ) -> tuple[C, str | None, HumanMessage, str] | None:
        """What `inject` recalls for: the client, the namespace, the new user turn and its text. None when
        there is nothing to do: `inject` is off, the last message is not a user's, it has its notes already,
        or there is no identity."""
        messages = state["messages"]
        last = messages[-1] if messages else None
        if not self.inject or not isinstance(last, HumanMessage):
            return None
        text = str(last.text)
        query = _decorators._cut(text, _decorators.MAX_QUERY_BYTES)
        if not query.strip() or _render.find(text):
            return None
        if (t := self._memory.target(kind, runtime, automatic=True)) is None:
            return None
        if t[0] is None:
            _tools._no_user()
            return None
        return t[0], t[1], last, query

    def before_agent(self, state: AgentState[Any], runtime: Runtime[Any]) -> dict[str, Any] | None:
        if (turn := self._turn(state, runtime, Client)) is None:
            return None
        c, namespace, last, query = turn
        try:
            found = c.memories.recall(query, namespace=namespace, limit=self._memory.limit, record_access=False)
        except Exception as e:
            _tools.log_failure(e, saving=False)
            return None
        return _noted(last, found)

    async def abefore_agent(self, state: AgentState[Any], runtime: Runtime[Any]) -> dict[str, Any] | None:
        if (turn := self._turn(state, runtime, AsyncClient)) is None:
            return None
        c, namespace, last, query = turn
        try:
            found = await c.memories.recall(query, namespace=namespace, limit=self._memory.limit, record_access=False)
        except Exception as e:
            _tools.log_failure(e, saving=False)
            return None
        return _noted(last, found)

    def _ingesting(
        self, state: AgentState[Any], runtime: Runtime[Any], kind: type[C]
    ) -> tuple[C, str | None, list[dict[str, str]]] | None:
        """What `ingest` saves from: the client, the namespace and the run's new turn. None when there is
        nothing to do: there is no identity, or the key is known to be read-only."""
        if (t := self._memory.target(kind, runtime, automatic=True)) is None:
            return None
        if t[0] is None:
            _tools._no_user()
            return None
        if t[0]._read_only.is_set():
            return None
        return t[0], t[1], _last_turn(state["messages"])

    def after_agent(self, state: AgentState[Any], runtime: Runtime[Any]) -> dict[str, Any] | None:
        if self.ingest is None or (job := self._ingesting(state, runtime, Client)) is None:
            return None
        c, namespace, turn = job
        try:
            with _scope.scope(namespace=namespace):  # the middleware's own namespace beats an open scope
                c.ingest(turn, model=self.ingest)
        except Exception as e:
            _tools._failed(c, e, saving=True)  # a read-only key: one WARNING, and no more model calls
        return None

    async def aafter_agent(self, state: AgentState[Any], runtime: Runtime[Any]) -> dict[str, Any] | None:
        if self.ingest is None or (job := self._ingesting(state, runtime, AsyncClient)) is None:
            return None
        c, namespace, turn = job
        try:
            with _scope.scope(namespace=namespace):
                await c.ingest(turn, model=self.ingest)
        except Exception as e:
            _tools._failed(c, e, saving=True)
        return None


def recalled(result: Mapping[str, Any] | Sequence[BaseMessage]) -> Recalled:
    """Everything `recall_memories` brought back in a run, read from its `ToolMessage.artifact`: one
    `Recalled`, each memory once, numbered across the run. Give the agent's result or its messages."""
    messages = result["messages"] if isinstance(result, Mapping) else result
    scope = _scope.Scope(None)  # the numbering and the one-of-each of `knoggin.scope`
    for m in messages:
        artifact: object = m.artifact if isinstance(m, ToolMessage) and m.name == "recall_memories" else None
        # A checkpointer that refuses unknown types gives the artifact back as its fields.
        if isinstance(artifact, Recalled | dict):
            scope._hits.extend(Recalled.model_validate(artifact).memories)
    return scope.recalled
