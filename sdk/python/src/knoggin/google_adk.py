# SPDX-License-Identifier: Apache-2.0
"""Long-term memory for a Google ADK agent (extra `knoggin[google-adk]`).

```python
from google.adk.agents import Agent
from google.adk.runners import Runner
from google.adk.sessions import InMemorySessionService
from knoggin.google_adk import KnogginMemoryService, memory_tools

agent = Agent(name="assistant", model="<model>", tools=memory_tools())
runner = Runner(agent=agent, app_name="support", session_service=InMemorySessionService(),
                memory_service=KnogginMemoryService())
```

`KnogginMemoryService` fills ADK's memory slot. Whose memory is ADK's `user_id` of the session: each end
user has a namespace of their own (`client.for_user`), and the model never chooses it; an empty
`user_id` means no memory. `search_memory` recalls (automatic memory: 2 seconds, no retries, never
counted as use, and an outage gives no memories and one WARNING); `add_memory` saves each entry's text
and `delete_memory` forgets one memory of that user, as plain client calls that raise.
`add_session_to_memory` and `add_events_to_memory` turn the conversation into memories with the model
given as `ingest=` (a LiteLLM model name, or a function given the messages and answering the model's
text) through `client.ingest`, and save them at once; without `ingest=` they raise
`ConfigurationError`. ADK adds a session many times: the service sends only the events after the last
one it ingested in this process, and keys each save by the first of those events, so the same events
added again within 24 hours save nothing new. A new process knows no last event and sends the session
from its start; that saves nothing new when the session was added whole within 24 hours. A failure there
(an outage, a model that times out) is logged and the run stands, and the next add of the session sends
those events again. A read-only key stops the calls of the extraction model after one WARNING.

`memory_tools()` gives the model ADK's own `load_memory` and a `store_memory` tool; both reach the
runner's memory service, so the runner needs `KnogginMemoryService`. A save is made at once: Knoggin
asks nobody. `inject=True` adds ADK's own `preload_memory`, which recalls for each model request.
For a person's approval of each save, turn on ADK's own tool confirmation with
`memory_tools(require_confirmation=True)` (or your own function of the call's arguments). The held
call waits in the session's events, and nothing reaches Knoggin until it is confirmed. A save
confirmed more than `pending_timeout` seconds after the model asked for it (default 1 hour, 1 minute
to 24 hours) is not made: the time is the `timestamp` of the session event that holds the call, so the
limit holds wherever the session is resumed. ADK documents tool confirmation as unsupported with
`DatabaseSessionService` and `VertexAiSessionService`.

For `adk web --memory_service_uri="knoggin://"`, put this `services.yaml` next to your agents:

```yaml
services:
  - scheme: knoggin
    type: memory
    class: knoggin.google_adk.KnogginMemoryService
```

The service is then made with the default client, from `KNOGGIN_BASE_URL` and `KNOGGIN_API_KEY` or the
local daemon. Checked against google-adk 2.15: the confirmed call runs again with its own call ID, and
the session event that holds it keeps its `timestamp` when the session is stored and read back.
"""

# No `from __future__ import annotations`: ADK reads the save tool's annotations as real types.

from collections.abc import Callable, Mapping, Sequence
from datetime import UTC, datetime
from typing import Any

from google.adk.events.event import Event
from google.adk.memory.base_memory_service import BaseMemoryService, SearchMemoryResponse
from google.adk.memory.memory_entry import MemoryEntry
from google.adk.sessions.session import Session
from google.adk.tools.base_tool import BaseTool
from google.adk.tools.function_tool import FunctionTool
from google.adk.tools.load_memory_tool import load_memory_tool
from google.adk.tools.preload_memory_tool import preload_memory_tool
from google.adk.tools.tool_context import ToolContext
from google.genai import types

from . import _decorators, _flows, _pending, _render, _scope, _tools
from ._async_client import AsyncClient
from ._client import Client
from ._flows import Model
from .errors import ConfigurationError

__all__ = ["KnogginMemoryService", "memory_tools"]

Confirmation = bool | Callable[..., bool]
NO_MODEL = (
    "KnogginMemoryService(ingest=...) names the model that turns a conversation into memories: without it, "
    "a session is not added, because raw chat lines would crowd recall"
)
NO_SERVICE = "memory_tools() needs the runner's memory service to be KnogginMemoryService"
# ponytail: the last event ingested is kept for the 10,000 sessions added last, in this process only; an
# older session is sent from its start again. Keep it in the session's own state if that ever matters.
SESSIONS = 10_000


class KnogginMemoryService(BaseMemoryService):
    """Knoggin as ADK's memory service: `Runner(..., memory_service=KnogginMemoryService())`.

    - `client`: a `Client` or `AsyncClient`; None, the default client. Not one made by `for_user`: each
      end user comes from ADK's session.
    - `limit`: memories per search (1 to 100).
    - `ingest`: the model that turns a session into memories, for `add_session_to_memory` and
      `add_events_to_memory`.
    - `uri` and other keywords: what ADK's service registry passes (`adk web --memory_service_uri`);
      the other keywords are accepted only with `uri`.
    """

    def __init__(
        self,
        *,
        client: Client | AsyncClient | None = None,
        limit: int = 5,
        ingest: Model | None = None,
        uri: str | None = None,
        **options: Any,
    ) -> None:
        if options and uri is None:
            raise ConfigurationError(f"KnogginMemoryService takes no option {', '.join(sorted(options))}")
        _tools.check_options(limit, True)
        if client is not None and not isinstance(client, Client | AsyncClient):  # pyright: ignore[reportUnnecessaryIsInstance]
            raise ConfigurationError("client must be a knoggin Client or AsyncClient")
        if client is not None and client._pin is not None:
            raise ConfigurationError("Each end user comes from ADK's session: give a client not made by for_user")
        if ingest is not None:
            _flows._check([], ingest, None, None, 1)  # a wrong model, or a model name without LiteLLM
        self.client, self.limit, self.ingest = client, limit, ingest
        self._last: dict[tuple[str, str, str], str] = {}  # the last event ingested, per session

    def _of(self, user_id: str, *, automatic: bool = False) -> AsyncClient | None:
        """The client of one end user; None when ADK names no user."""
        if not user_id:
            return None
        c = (
            _decorators._automatic(AsyncClient, self.client)
            if automatic
            else _scope.client_of(AsyncClient, self.client)
        )
        return c.for_user(user_id)

    async def search_memory(self, *, app_name: str, user_id: str, query: str) -> SearchMemoryResponse:
        query = _decorators._cut(query, _decorators.MAX_QUERY_BYTES)
        try:
            if (c := self._of(user_id, automatic=True)) is None:
                _tools._no_user()
                return SearchMemoryResponse()
            if not query.strip():
                return SearchMemoryResponse()
            found = await c.memories.recall(query, limit=self.limit, record_access=False)
        except Exception as e:
            _tools.log_failure(e, saving=False)
            return SearchMemoryResponse()
        return SearchMemoryResponse(
            memories=[
                MemoryEntry(
                    id=h.id, timestamp=h.day, content=types.Content(parts=[types.Part(text=_render.escape(h.summary))])
                )
                for h in found
                if h.summary  # a ghost has no text to show
            ]
        )

    async def add_memory(
        self,
        *,
        app_name: str,
        user_id: str,
        memories: Sequence[MemoryEntry],
        custom_metadata: Mapping[str, object] | None = None,
    ) -> None:
        items = _decorators._items([_text(m.content) for m in memories], (), ())
        if not items:
            return
        if (c := self._of(user_id)) is None:
            _tools._no_user()
            return
        _decorators._all_saved(await c.memories.store_many(items))

    async def delete_memory(self, *, app_name: str, user_id: str, memory_id: str | None = None) -> None:
        if not memory_id:
            return
        if (c := self._of(user_id)) is None:
            _tools._no_user()
            return
        await c.memories.forget(memory_id)  # only in that user's namespace

    async def add_session_to_memory(self, session: Session) -> None:
        if self.ingest is None:
            raise ConfigurationError(NO_MODEL)
        key = (session.app_name, session.user_id, session.id)
        events = list(session.events)
        last = self._last.get(key)
        start = next((i + 1 for i in range(len(events) - 1, -1, -1) if events[i].id == last), 0)
        if not (new := events[start:]):
            return
        self._mark(key, new[-1].id)  # before the model call: an add of this session meanwhile starts after these
        if (
            not await self._ingest(self.ingest, session.app_name, session.user_id, new)
            and self._last.get(key) == new[-1].id
        ):
            # ponytail: put back only when no later add of the session has moved on, so two adds at once never
            # send the same events twice; the first of two at once failing loses its events. Keep a list of
            # unsent events per session if that ever matters.
            self._mark(key, last)  # the next add sends these events again

    def _mark(self, key: tuple[str, str, str], event_id: str | None) -> None:
        """Notes the last event ingested of one session; None forgets the session."""
        self._last.pop(key, None)
        if event_id is None:
            return
        if len(self._last) >= SESSIONS:
            del self._last[next(iter(self._last))]  # the session added longest ago
        self._last[key] = event_id

    async def add_events_to_memory(
        self,
        *,
        app_name: str,
        user_id: str,
        events: Sequence[Event],
        session_id: str | None = None,
        custom_metadata: Mapping[str, object] | None = None,
    ) -> None:
        if self.ingest is None:
            raise ConfigurationError(NO_MODEL)
        await self._ingest(self.ingest, app_name, user_id, list(events))

    async def _ingest(self, model: Model, app_name: str, user_id: str, events: list[Event]) -> bool:
        """Turns `events` into memories with `model` and saves them; automatic memory, so it never raises.
        False when it failed and logged why, so the events are worth sending again; a read-only key is a stop,
        not a failure."""
        messages = [
            {"role": "user" if e.author == "user" else "assistant", "content": text}
            for e in events
            if not e.partial and (text := _text(e.content))
        ]
        if not messages:
            return True
        try:
            c = self._of(user_id, automatic=True)
        except Exception as e:
            _tools.log_failure(e, saving=True)
            return False
        if c is None:
            _tools._no_user()
            return True
        if c._read_only.is_set():
            return True
        # Keyed by the first event, not the session: the same events added again save nothing new, and the
        # next turn of the session, even one with as many messages, starts at another event, so its saves
        # are never taken for this one's.
        conversation = f"{app_name}/{events[0].id}" if events[0].id else None
        try:
            await c.ingest(messages, model=model, conversation_id=conversation)
        except Exception as e:
            _tools._failed(c, e, saving=True)  # a read-only key: one WARNING, and no more model calls
            return _tools.read_only(e)
        return True

    async def _store(
        self,
        user_id: str,
        summary: str,
        full_text: str | None,
        tags: list[str] | None,
        entities: list[str] | None,
        *,
        requested_at: datetime | None,
        timeout: float,
    ) -> str:
        """The body of `store_memory` for one end user."""
        try:
            c = self._of(user_id)
        except Exception as e:
            _tools.log_failure(e, saving=True)
            return _tools.UNAVAILABLE
        return await _tools.astore(c, summary, full_text, tags, entities, requested_at=requested_at, timeout=timeout)


def _text(content: types.Content | None) -> str:
    """The text of an event or a memory entry, without the model's thoughts."""
    parts = (content.parts or []) if content is not None else []
    return "\n".join(p.text for p in parts if p.text and not p.thought).strip()


def _requested_at(tool_context: ToolContext) -> datetime | None:
    """When the model made this call: the `timestamp` of the session event that holds it. None when the
    event is not in the session."""
    call_id = tool_context.function_call_id
    for event in reversed(tool_context.session.events if call_id else []):
        if any(c.id == call_id for c in event.get_function_calls()):
            return datetime.fromtimestamp(event.timestamp, UTC)
    return None


def memory_tools(
    *,
    save: bool = True,
    inject: bool = False,
    require_confirmation: Confirmation = False,
    pending_timeout: float = _pending.DEFAULT_TIMEOUT,
) -> list[BaseTool]:
    """ADK's `load_memory` and, unless `save=False`, `store_memory`, for `Agent(tools=...)`. Both reach the
    runner's memory service, which must be `KnogginMemoryService`; whose memory and which client are its
    settings.

    `inject=True` adds ADK's `preload_memory`. `require_confirmation` is ADK's own confirmation switch for
    the save tool, `True` or a function of the call's arguments, off by default. `pending_timeout` is how
    long, in seconds, a save may wait for that confirmation (60 to 86,400). A wrong option raises
    `ConfigurationError` here.
    """
    for name, value in (("save", save), ("inject", inject)):
        if not isinstance(value, bool):  # pyright: ignore[reportUnnecessaryIsInstance]
            raise ConfigurationError(f"{name} must be True or False")
    if not isinstance(require_confirmation, bool) and not callable(require_confirmation):  # pyright: ignore[reportUnnecessaryIsInstance]
        raise ConfigurationError("require_confirmation must be True, False, or a function of the call's arguments")
    timeout = _pending.check_timeout(pending_timeout)

    async def store_memory(
        summary: str,
        full_text: str | None = None,
        tags: list[str] | None = None,
        entities: list[str] | None = None,
        *,
        tool_context: ToolContext,
    ) -> str:
        service = tool_context.get_invocation_context().memory_service
        if not isinstance(service, KnogginMemoryService):
            _tools.log_failure(ConfigurationError(NO_SERVICE), saving=True)
            return _tools.UNAVAILABLE
        at = _requested_at(tool_context)
        return await service._store(
            tool_context.user_id, summary, full_text, tags, entities, requested_at=at, timeout=timeout
        )

    store_memory.__doc__ = _tools.STORE_DOC
    tools: list[BaseTool] = [load_memory_tool]
    if inject:
        tools.append(preload_memory_tool)
    if save:
        tools.append(FunctionTool(store_memory, require_confirmation=require_confirmation))
    return tools
