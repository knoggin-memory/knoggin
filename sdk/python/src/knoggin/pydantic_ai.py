# SPDX-License-Identifier: Apache-2.0
"""Long-term memory for a Pydantic AI agent (extra `knoggin[pydantic-ai]`).

```python
from pydantic_ai import Agent
from knoggin.pydantic_ai import KnogginCapability
agent = Agent("<model>", capabilities=[KnogginCapability(user=lambda ctx: ctx.deps.user_id)])
```

`KnogginCapability` is a Pydantic AI capability (`id="knoggin"`) that gives the model `recall_memories` and
`store_memory` and the instruction text. A save is made at once and the run never pauses: Knoggin asks nobody.
When a person should approve each save, turn on the framework's own approval with
`KnogginCapability(requires_approval=True)` (or wrap the tools in your own approval-required toolset). The run
then ends with `DeferredToolRequests` (give the agent `output_type=[str, DeferredToolRequests]`), and nothing
reaches Knoggin until the application resumes it with the approvals. The held call waits in the run's message
history. A save approved more than `pending_timeout` seconds after the model asked for it (default 1 hour, 1
minute to 24 hours) is not made: the tool reads when the model made the call from the `timestamp` of the model
response in `ctx.messages` that holds it, which the history keeps, so the limit holds when the run resumes in
another process.

`user` and `namespace` are a string, or a function of the run's `RunContext`. The model never chooses them, and
a function that returns nothing means no memory for that call. `inject=True` also recalls before the first
model request of each user turn and adds the notes to that turn as a framed data part (never to the system
prompt), with the `Recalled` in the part's `metadata["knoggin"]`. `ingest=` (a LiteLLM model name, or a function
given the messages and answering the model's text) turns each finished run's new turn into memories with
`client.ingest`. Both are automatic memory: 2 seconds, no retries, and a failure is logged and never fails the run.
`recalled(result)` gives everything the run recalled, read from the tool returns' and parts' metadata.

Checked against pydantic-ai-slim 2.71: `RunContext` has `tool_call_id` and `messages`, and the `ModelResponse`
holding a tool call has a `timestamp` that survives serialising the message history.
"""

# No `from __future__ import annotations`: Pydantic AI reads the tools' annotations as real types.

from collections.abc import Callable, Sequence
from dataclasses import dataclass, field
from datetime import UTC, datetime
from typing import Any, TypeVar

from pydantic_ai import RunContext
from pydantic_ai.capabilities import AbstractCapability
from pydantic_ai.messages import (
    CapabilityPart,
    DataCapabilityPart,
    ModelMessage,
    ModelRequest,
    ModelResponse,
    TextPart,
    ToolCallPart,
    ToolResultSource,
    ToolReturn,
    ToolReturnPart,
    UserPromptPart,
)
from pydantic_ai.models import ModelRequestContext
from pydantic_ai.run import AgentRunResult
from pydantic_ai.tools import DeferredToolRequests, Tool
from pydantic_ai.toolsets import FunctionToolset

from . import _decorators, _flows, _pending, _render, _scope, _tools
from ._async_client import AsyncClient
from ._client import Client
from ._flows import Model
from .errors import ConfigurationError
from .models import Recalled

__all__ = ["KnogginCapability", "recalled"]

Whose = str | Callable[[RunContext[Any]], str | None] | None
C = TypeVar("C", Client, AsyncClient)
NOTES_KIND = "knoggin.notes"


@dataclass(kw_only=True)
class NotesPart(DataCapabilityPart[str], namespace="knoggin", name="notes", tag="notes"):
    """The notes block `inject=True` adds to a user turn: data on the user channel, never instructions."""


def _requested_at(ctx: RunContext[Any]) -> datetime | None:
    """When the model made this tool call: the `timestamp` of the model response in the history that holds
    it. None when the history does not hold it."""
    for m in reversed(ctx.messages):
        if isinstance(m, ModelResponse) and any(
            isinstance(p, ToolCallPart) and p.tool_call_id == ctx.tool_call_id for p in m.parts
        ):
            return m.timestamp if m.timestamp.tzinfo else m.timestamp.replace(tzinfo=UTC)
    return None


def _text(content: str | Sequence[Any]) -> str:
    """The text of a user prompt: a string, or the strings of a list of content."""
    return content if isinstance(content, str) else "\n".join(str(c) for c in content if isinstance(c, str))


def _turn_start(messages: Sequence[ModelMessage]) -> int:
    """The index of the request that holds the latest user prompt; 0 when no request does."""
    for i in range(len(messages) - 1, -1, -1):
        m = messages[i]
        if isinstance(m, ModelRequest) and any(isinstance(p, UserPromptPart) for p in m.parts):
            return i
    return 0


def _last_turn(messages: Sequence[ModelMessage]) -> list[dict[str, str]]:
    """The run's new turn as `client.ingest` takes it: the last user prompt and the model's answers after it."""
    out: list[dict[str, str]] = []
    for m in messages[_turn_start(messages) :]:
        if isinstance(m, ModelRequest):
            out += [
                {"role": "user", "content": t}
                for p in m.parts
                if isinstance(p, UserPromptPart)
                if (t := _text(p.content))
            ]
        else:
            out += [
                {"role": "assistant", "content": p.content} for p in m.parts if isinstance(p, TextPart) if p.content
            ]
    return out


def _check_who(client: object, user: object, namespace: object) -> None:
    if client is not None and not isinstance(client, Client | AsyncClient):
        raise ConfigurationError("client must be a knoggin Client or AsyncClient")
    if user is not None and namespace is not None:
        raise ConfigurationError("Give a user or a namespace, not both")
    for name, value in (("user", user), ("namespace", namespace)):
        if not (value is None or callable(value) or (isinstance(value, str) and value)):
            raise ConfigurationError(f"{name} must be a non-empty string or a function of the run's context")
    if isinstance(client, Client | AsyncClient) and client._pin is not None and (user, namespace) != (None, None):
        raise ConfigurationError("This client belongs to one end user already: leave out user and namespace")
    if isinstance(user, str):
        _scope.user_namespace(user)  # a wrong ID fails here


@dataclass(kw_only=True)
class KnogginCapability(AbstractCapability[Any]):
    """Gives a Pydantic AI agent long-term memory: the two tools, the instruction text, and with `inject` the
    notes for each user turn.

    - `client`: a `Client` or `AsyncClient`; None, the default client.
    - `user`, `namespace`: whose memory, a string or a function of the run's `RunContext`; not both.
    - `limit`: memories per recall (1 to 100). `save=False`: the model gets the recall tool only.
    - `inject`: also recall before the first model request of each user turn, and add the notes block to it as
      a framed data part. Automatic memory: 2 seconds, no retries, and it never counts as use.
    - `ingest`: a model (a LiteLLM model name, or a function given the messages and answering the model's text)
      that turns each finished run's new turn into memories, saved at once with `client.ingest`. Automatic memory
      too: a failure is logged and the run's result stands, and a read-only key stops it calling the model after
      one WARNING.
    - `requires_approval`: Pydantic AI's own approval switch for `store_memory`, off unless you set it.
    - `pending_timeout`: seconds a `store_memory` call held for approval may wait (60 to 86,400).
    """

    id: str | None = "knoggin"
    client: Client | AsyncClient | None = None
    user: Whose = None
    namespace: Whose = None
    limit: int = 5
    save: bool = True
    inject: bool = False
    ingest: Model | None = None
    requires_approval: bool = False
    pending_timeout: float = _pending.DEFAULT_TIMEOUT
    _tool_set: FunctionToolset[Any] | None = field(default=None, init=False, repr=False)

    def __post_init__(self) -> None:
        _tools.check_options(self.limit, self.save)
        _check_who(self.client, self.user, self.namespace)
        for name in ("inject", "requires_approval"):
            if not isinstance(getattr(self, name), bool):
                raise ConfigurationError(f"{name} must be True or False")
        if self.ingest is not None:
            _flows._check([], self.ingest, None, None, 1)  # a wrong model, or a model name without LiteLLM
        self.pending_timeout = _pending.check_timeout(self.pending_timeout)

    @classmethod
    def get_serialization_name(cls) -> str | None:
        return None  # holds a client and functions, which a spec cannot describe

    def get_instructions(self) -> str:
        return _tools.INSTRUCTIONS

    def _target(self, ctx: RunContext[Any], *, automatic: bool = False) -> tuple[AsyncClient | None, str | None] | None:
        """The client for one call and the namespace it names; no client when a function gave no identity.
        None, after an ERROR line, when that could not be worked out (a wrong setting, a failing function)."""
        try:
            user = self.user(ctx) if callable(self.user) else self.user
            namespace = self.namespace(ctx) if callable(self.namespace) else self.namespace
            if (callable(self.user) and not user) or (callable(self.namespace) and not namespace):
                return None, None
            c = (
                _decorators._automatic(AsyncClient, self.client)
                if automatic
                else _scope.client_of(AsyncClient, self.client)
            )
            return (c.for_user(user) if user else c), namespace
        except Exception as e:
            _tools.log_failure(e, saving=False)
            return None

    def get_toolset(self) -> FunctionToolset[Any]:
        if self._tool_set is not None:
            return self._tool_set

        async def recall_memories(ctx: RunContext[Any], query: str) -> ToolReturn | str:
            if (t := self._target(ctx)) is None:
                return _tools.UNAVAILABLE
            text, found = await _tools.arecalled(t[0], query, limit=self.limit, namespace=t[1])
            # The `Recalled` rides in the tool return's metadata, which the model never sees.
            return text if found is None else ToolReturn(return_value=text, metadata=found)

        async def store_memory(
            ctx: RunContext[Any],
            summary: str,
            full_text: str | None = None,
            tags: list[str] | None = None,
            entities: list[str] | None = None,
        ) -> str:
            if (t := self._target(ctx)) is None:
                return _tools.UNAVAILABLE
            return await _tools.astore(
                t[0],
                summary,
                full_text,
                tags,
                entities,
                requested_at=_requested_at(ctx),
                timeout=self.pending_timeout,
                namespace=t[1],
            )

        recall_memories.__doc__, store_memory.__doc__ = _tools.RECALL_DOC, _tools.STORE_DOC
        tools = [Tool(recall_memories, takes_ctx=True)]
        if self.save:
            tools.append(Tool(store_memory, takes_ctx=True, requires_approval=self.requires_approval))
        self._tool_set = FunctionToolset(tools, id="knoggin")
        return self._tool_set

    async def before_model_request(
        self, ctx: RunContext[Any], request_context: ModelRequestContext
    ) -> ModelRequestContext:
        if not self.inject or ctx.run_step > 1:  # only the run's first model request recalls
            return request_context
        messages = request_context.messages
        start = _turn_start(messages)
        if any(isinstance(p, NotesPart) for m in messages[start:] if isinstance(m, ModelRequest) for p in m.parts):
            return request_context  # this user turn has its notes already
        last = messages[start] if messages else None
        text = (
            "\n".join(_text(p.content) for p in last.parts if isinstance(p, UserPromptPart))
            if isinstance(last, ModelRequest)
            else ""
        )
        query = _decorators._cut(text, _decorators.MAX_QUERY_BYTES)
        if not query.strip() or _render.find(text):
            return request_context
        if (t := self._target(ctx, automatic=True)) is None:
            return request_context
        if t[0] is None:
            _tools._no_user()
            return request_context
        try:
            found = await t[0].memories.recall(query, namespace=t[1], limit=self.limit, record_access=False)
        except Exception as e:
            _tools.log_failure(e, saving=False)
            return request_context
        if block := found.as_prompt():
            ctx.enqueue(
                NotesPart(
                    content=block, source=ToolResultSource(tool_name="recall_memories"), metadata={"knoggin": found}
                )
            )
        return request_context

    async def after_run(self, ctx: RunContext[Any], *, result: AgentRunResult[Any]) -> AgentRunResult[Any]:
        # A run that ends for its approvals has no turn to keep yet: its resumed run ingests the whole turn.
        if self.ingest is None or isinstance(result.output, DeferredToolRequests):
            return result
        if (t := self._target(ctx, automatic=True)) is None:
            return result
        c, namespace = t
        if c is None:
            _tools._no_user()
            return result
        if c._read_only.is_set() or not (turn := _last_turn(result.all_messages())):
            return result
        try:
            with _scope.scope(namespace=namespace):  # the capability's own namespace beats an open scope
                await c.ingest(turn, model=self.ingest)
        except Exception as e:
            _tools._failed(c, e, saving=True)  # a read-only key: one WARNING, and no more model calls
        return result


def recalled(result: Any) -> Recalled:
    """Everything the run recalled, read from the metadata of the `recall_memories` tool returns and of the
    notes `inject=True` added: one `Recalled`, each memory once, numbered across the run. Give the run's result
    (`AgentRunResult`) or its messages."""
    messages: Sequence[ModelMessage] = result.all_messages() if hasattr(result, "all_messages") else result
    scope = _scope.Scope(None)  # the numbering and the one-of-each of `knoggin.scope`
    for m in messages:
        if not isinstance(m, ModelRequest):
            continue
        for p in m.parts:
            found: object = None
            if isinstance(p, ToolReturnPart) and p.tool_name == "recall_memories":
                found = p.metadata
            elif isinstance(p, CapabilityPart) and p.kind == NOTES_KIND and p.metadata:
                found = p.metadata.get("knoggin")
            # A history that was serialised gives the metadata back as its fields.
            if isinstance(found, Recalled | dict):
                scope._hits.extend(Recalled.model_validate(found).memories)
    return scope.recalled
