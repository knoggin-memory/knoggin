# SPDX-License-Identifier: Apache-2.0
"""Long-term memory for LiteLLM calls and the LiteLLM Proxy (extra `knoggin[litellm]`).

```python
from knoggin.litellm import completion, acompletion
reply = completion(model="gpt-...", messages=messages, user="u_123")
```

`completion` and `acompletion` take LiteLLM's own arguments and give back its own answer. Before the call
they recall the memories of `user=` (without it, of the open `knoggin.scope()` or the default client's
namespace) and put the notes block at the start of the last user message. They only read: they never
save and never call a second model.

`KnogginCallback` does the same for LiteLLM's async calls, its `Router` and frameworks built on LiteLLM,
and on the LiteLLM Proxy:

```python
litellm.callbacks = [KnogginCallback()]
reply = await litellm.acompletion(model="gpt-...", messages=messages, user="u_123")
```

LiteLLM has no hook that can change a sync call's messages, so a sync `litellm.completion` gets no
memories from the callback: it says so in one WARNING, naming `knoggin.litellm.completion`. Nor does a
call that passes its messages by position, since LiteLLM's hooks before a call do not see them. The
callback injects once per attempt, also across retries and fallbacks; the extraction model's own call
(marked in its metadata) is never touched. With `ingest=`, each finished call's new turn, the last user
message and the reply, goes through `client.ingest` and is saved at once, sync calls included, unless
LiteLLM redacted the messages (`turn_off_message_logging`).

On the Proxy, `callbacks: ["knoggin.litellm.callback"]` in `litellm_settings` loads the ready
instance, configured by `KNOGGIN_BASE_URL` and `KNOGGIN_API_KEY`. Whose memory is a function of the
request: `by_user` (the default: the virtual key's `user_id`, set by the proxy admin), `by_team`,
`by_key`, or `by_end_user`, which any holder of a virtual key can set to anything, so use it only when
your own backend sets it. A request with no identity gets no memory. The proxy handles chat, Responses and
Anthropic Messages requests and leaves every other call type alone; the IDs of the memories it put in
front of the model are in the request's metadata under `knoggin_memory_ids`, which loggers such as
Langfuse show, and in the `x-knoggin-memory-ids` response header, streamed answers included.

Checked against LiteLLM 1.110: the async hook that can change a request runs on every `acompletion`,
also through the `Router`, but not on a sync `completion`. The proxy runs `litellm.callbacks` in their
order and adds the `guardrails:` entries after `litellm_settings.callbacks`, so a pre-call guardrail sees
the request with the notes in it. On the proxy the callback must be the instance of this class itself:
the proxy calls only a pre-call hook defined on the callback's own class.
"""

from __future__ import annotations

import logging
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from typing import Any, TypeVar, cast

import litellm
from litellm.constants import REDACTED_BY_LITELLM
from litellm.integrations.custom_logger import CustomLogger
from litellm.proxy._types import UserAPIKeyAuth

from . import _decorators, _flows, _render, _scope, _tools
from ._async_client import AsyncClient
from ._client import Client
from ._flows import Messages, Model
from .errors import ConfigurationError
from .models import Recalled

__all__ = [
    "KnogginCallback",
    "Request",
    "acompletion",
    "by_end_user",
    "by_key",
    "by_team",
    "by_user",
    "callback",
    "completion",
]

IDS = "knoggin_memory_ids"
"""The metadata key that holds the IDs of the memories put in front of the model."""
HEADER = "x-knoggin-memory-ids"
"""The proxy's response header with the same IDs, comma-separated."""
CALL_TYPES = frozenset({"completion", "acompletion", "responses", "aresponses", "anthropic_messages"})
"""The proxy's call types that get memory: chat, Responses and Anthropic Messages."""
SYNC = (
    "KnogginCallback cannot change a sync LiteLLM call, so this one and later ones carry no memory: "
    "call knoggin.litellm.completion instead"
)

log = logging.getLogger("knoggin")
C = TypeVar("C", Client, AsyncClient)


@dataclass(frozen=True)
class Request:
    """One LiteLLM call, as a `user=` or `namespace=` function sees it."""

    data: Mapping[str, Any]
    """The call's arguments: what was passed to LiteLLM, or on the proxy the request body. The caller chooses them."""
    key: UserAPIKeyAuth | None = None
    """On the proxy, the virtual key the call came with, as the proxy admin set it up; None outside the proxy."""


Whose = str | Callable[[Request], str | None] | None


def by_user(request: Request) -> str | None:
    """The virtual key's `user_id`, which the proxy admin sets. The proxy's default."""
    return request.key.user_id if request.key is not None else None


def by_team(request: Request) -> str | None:
    """The virtual key's `team_id`: one memory for the whole team."""
    return request.key.team_id if request.key is not None else None


def by_key(request: Request) -> str | None:
    """The virtual key itself, by its hash (never the key): one memory per key."""
    return request.key.token if request.key is not None else None


def by_end_user(request: Request) -> str | None:
    """The end user the call names in OpenAI's `user` field, as the proxy read it. Any holder of a virtual key
    can send any end-user ID: use it only when your own backend sets it."""
    if request.key is not None:
        return request.key.end_user_id
    user = request.data.get("user")
    return user if isinstance(user, str) and user else None


def _metadatas(data: Mapping[str, Any]) -> list[dict[str, Any]]:
    """The call's LiteLLM metadata, under either of its names, also inside `litellm_params`."""
    params: object = data.get("litellm_params")
    places = [data, cast(Mapping[str, Any], params)] if isinstance(params, Mapping) else [data]
    return [
        cast(dict[str, Any], value)
        for place in places
        for field in ("litellm_metadata", "metadata")
        if isinstance(value := place.get(field), dict)
    ]


def _meta(data: Mapping[str, Any], name: str) -> object:
    """One value of the call's metadata; None without it."""
    return next((m[name] for m in _metadatas(data) if name in m), None)


def _served(data: Mapping[str, Any]) -> bool:
    """Whether Knoggin has seen to the call's memories already: it gave them, found none, or could not reach
    them."""
    return any(IDS in m for m in _metadatas(data))


def _own(data: Mapping[str, Any]) -> bool:
    """Whether the call is the extraction model's own, which Knoggin's hooks leave alone."""
    return _meta(data, _flows.OWN_CALL) is True


def _key(data: Mapping[str, Any]) -> UserAPIKeyAuth | None:
    """The proxy's virtual key in the call's metadata. Only the proxy puts one there: a caller sends JSON,
    which can never be this object."""
    key = _meta(data, "user_api_key_auth")
    return key if isinstance(key, UserAPIKeyAuth) else None


def _on_proxy(data: Mapping[str, Any]) -> bool:
    """Whether the call came through the proxy: it holds the proxy's virtual key or its record of the request."""
    params: object = data.get("litellm_params")
    places = [data, cast(Mapping[str, Any], params)] if isinstance(params, Mapping) else [data]
    return _key(data) is not None or any(p.get("proxy_server_request") is not None for p in places)


def _field(value: object, name: str) -> object:
    """One field of a mapping; None for anything else."""
    return cast(Mapping[str, Any], value).get(name) if isinstance(value, Mapping) else None


def _metadata_field(data: Mapping[str, Any]) -> str:
    """The name of the field the call keeps its metadata in."""
    return "litellm_metadata" if isinstance(data.get("litellm_metadata"), dict) else "metadata"


def _turn(data: Mapping[str, Any], fields: Sequence[str]) -> tuple[str, int | None, Any] | None:
    """Where the last user message is: its field, its place in the list (None for a plain `input` string) and
    its content."""
    for field in fields:
        value: object = data.get(field)
        if field == "input" and isinstance(value, str):
            return field, None, value
        if isinstance(value, list):
            items = cast(list[object], value)
            for i in range(len(items) - 1, -1, -1):
                m = items[i]
                if isinstance(m, Mapping) and cast(Mapping[str, Any], m).get("role") == "user":
                    return field, i, cast(Mapping[str, Any], m).get("content")
            return None
    return None


def _text(content: object) -> str:
    """The text of a message's content: a str, or its text parts."""
    if isinstance(content, str):
        return content
    parts = cast(list[object], content) if isinstance(content, list) else []
    texts = [cast(Mapping[str, Any], p).get("text") for p in parts if isinstance(p, Mapping)]
    return "\n".join(t for t in texts if isinstance(t, str))


def _noted(data: Mapping[str, Any], where: tuple[str, int | None, Any], block: str) -> dict[str, Any]:
    """The change of the call's arguments that puts the notes block at the start of the user's message. The
    caller's own lists and messages are copied, never changed."""
    field, index, content = where
    if isinstance(content, list):
        part = "input_text" if field == "input" else "text"
        content = [{"type": part, "text": block}, *cast(list[object], content)]
    else:
        content = f"{block}\n\n{content}"
    if index is None:
        return {field: content}
    items = list(cast(list[Any], data[field]))
    items[index] = {**items[index], "content": content}
    return {field: items}


def _reply(response: object) -> str:
    """The text of a model's answer: a chat completion's (also what the proxy makes of an Anthropic Messages
    answer), or a Responses answer's."""
    try:
        content = cast(Any, response).choices[0].message.content
        return content if isinstance(content, str) else ""
    except (AttributeError, IndexError, TypeError):
        pass
    texts: list[str] = []
    for item in cast(list[Any], getattr(response, "output", None) or []):
        for part in cast(list[Any], getattr(item, "content", None) or []):
            if isinstance(text := getattr(part, "text", None), str):
                texts.append(text)
    return "\n".join(texts)


Where = tuple[str, int | None, Any]


@dataclass(frozen=True)
class _Memory:
    """Whose memory a call uses, and how much of it a recall brings back."""

    client: Client | AsyncClient | None
    user: Whose
    namespace: Whose
    limit: int

    def target(self, kind: type[C], request: Request, *, proxy: bool) -> tuple[C, str | None] | None:
        """The client for one call and the namespace it names. None when the call names no one: a function
        gave nothing, or on the proxy nothing names the user. Outside the proxy, with neither `user` nor
        `namespace`, the call's own `user=` argument decides, else the precedence line."""
        user = self.user(request) if callable(self.user) else self.user
        namespace = self.namespace(request) if callable(self.namespace) else self.namespace
        if self.user is None and self.namespace is None:
            user = by_user(request) if proxy else by_end_user(request)
            if proxy and not user:
                return None
        elif not user and not namespace:
            return None
        c = _decorators._automatic(kind, self.client)
        return (c.for_user(user) if user else c), namespace or None


def _check(client: object, user: object, namespace: object, limit: int) -> None:
    _tools.check_options(limit, True)
    if client is not None and not isinstance(client, Client | AsyncClient):
        raise ConfigurationError("client must be a knoggin Client or AsyncClient")
    if user is not None and namespace is not None:
        raise ConfigurationError("Give a user or a namespace, not both")
    for name, value in (("user", user), ("namespace", namespace)):
        if not (value is None or callable(value) or (isinstance(value, str) and value)):
            raise ConfigurationError(f"{name} must be a non-empty string or a function of the request")
    if isinstance(client, Client | AsyncClient) and client._pin is not None and (user, namespace) != (None, None):
        raise ConfigurationError("This client belongs to one end user already: leave out user and namespace")


def _query(where: Where | None) -> str | None:
    """What to recall by: the user's message cut to the automatic limit. None when there is nothing to recall
    by, or the message carries its notes already."""
    if where is None:
        return None
    text = _text(where[2])
    if not text.strip() or _render.find(text):
        return None
    return _decorators._cut(text, _decorators.MAX_QUERY_BYTES)


def _notes(found: Recalled, data: Mapping[str, Any], where: Where) -> tuple[dict[str, Any], list[str]]:
    """What a recall found, for the call: the change that puts the notes block in the user's message, and the
    IDs of the memories shown."""
    block = found.as_prompt()
    if not block:
        return {}, []
    return _noted(data, where, block), [h.id for h in found if h.summary and f"\n[{h.ref}] " in block]


def _with_ids(data: Mapping[str, Any], ids: list[str]) -> dict[str, Any]:
    """The change that adds the IDs to a copy of the call's metadata: the caller's own dict is never changed."""
    field = _metadata_field(data)
    current: object = data.get(field)
    return {field: {**(cast(dict[str, Any], current) if isinstance(current, dict) else {}), IDS: ids}}


def _arguments(args: tuple[Any, ...], kwargs: dict[str, Any]) -> dict[str, Any]:
    """The call's arguments by name, with messages given by position (LiteLLM's second) under `messages`."""
    return {**kwargs, "messages": args[1]} if "messages" not in kwargs and len(args) > 1 else kwargs


def _rebuilt(
    args: tuple[Any, ...], kwargs: dict[str, Any], change: dict[str, Any]
) -> tuple[tuple[Any, ...], dict[str, Any]]:
    """The call's arguments with the change applied, messages kept where the caller put them."""
    if "messages" in change and "messages" not in kwargs and len(args) > 1:
        args = (args[0], change.pop("messages"), *args[2:])
    return args, {**kwargs, **change}


def _drop_in(data: dict[str, Any]) -> tuple[str, Where] | None:
    """What a drop-in recalls by, and where the notes go; None when there is nothing to recall by."""
    where = _turn(data, ("messages",))
    query = _query(where)
    return None if where is None or query is None else (query, where)


_DROP_IN = _Memory(None, None, None, 5)


def completion(*args: Any, **kwargs: Any) -> Any:
    """`litellm.completion` with the user's memories, LiteLLM's own arguments and answer.

    The memories of `user=` (without it, of the open `knoggin.scope()` or the default client's namespace)
    are recalled and put at the start of the last user message. It never saves. Memory that cannot be
    reached is logged, and the call goes ahead without it.
    """
    data = _arguments(args, kwargs)
    if not (_own(data) or _served(data)):
        change: dict[str, Any] = {}
        ids: list[str] = []
        if (job := _drop_in(data)) is not None:
            query, where = job
            try:
                t = _DROP_IN.target(Client, Request(data), proxy=False)
                assert t is not None  # outside the proxy, a call without user= takes the precedence line
                found = t[0].memories.recall(query, namespace=t[1], limit=_DROP_IN.limit, record_access=False)
                change, ids = _notes(found, data, where)
            except Exception as e:
                _tools.log_failure(e, saving=False)
        # Marked as served whatever the recall found, so `KnogginCallback` neither recalls again nor warns.
        args, kwargs = _rebuilt(args, kwargs, {**change, **_with_ids(data, ids)})
    return litellm.completion(*args, **kwargs)  # pyright: ignore[reportUnknownMemberType]


async def acompletion(*args: Any, **kwargs: Any) -> Any:
    """`litellm.acompletion` with the user's memories, as `completion` does it."""
    data = _arguments(args, kwargs)
    if not (_own(data) or _served(data)):
        change: dict[str, Any] = {}
        ids: list[str] = []
        if (job := _drop_in(data)) is not None:
            query, where = job
            try:
                t = _DROP_IN.target(AsyncClient, Request(data), proxy=False)
                assert t is not None
                found = await t[0].memories.recall(query, namespace=t[1], limit=_DROP_IN.limit, record_access=False)
                change, ids = _notes(found, data, where)
            except Exception as e:
                _tools.log_failure(e, saving=False)
        args, kwargs = _rebuilt(args, kwargs, {**change, **_with_ids(data, ids)})
    return await litellm.acompletion(*args, **kwargs)  # pyright: ignore[reportUnknownMemberType]


class KnogginCallback(CustomLogger):
    """Memory for LiteLLM's async calls, its `Router`, and the LiteLLM Proxy: `litellm.callbacks = [KnogginCallback()]`.

    - `client`: a `Client` or `AsyncClient`; None, the default client.
    - `user`, `namespace`: whose memory, a string or a function of the `Request`; not both. Left out, the
      call's own `user=` argument decides outside the proxy, and `by_user` on it.
    - `limit`: memories per recall (1 to 100).
    - `ingest`: a model (a LiteLLM model name, on the proxy one of its `model_list`, or a function given the
      messages and answering the model's text) that turns each finished call's new turn into memories, saved
      at once with `client.ingest`, sync calls included. A read-only key stops it calling the model after one
      WARNING.

    Before each call it recalls and puts the notes block at the start of the last user message. It is
    automatic memory: 2 seconds, no retries, never counted as use. It never fails a call: whatever goes
    wrong is logged, and the call goes ahead without memory.
    """

    def __init__(
        self,
        *,
        client: Client | AsyncClient | None = None,
        user: Whose = None,
        namespace: Whose = None,
        limit: int = 5,
        ingest: Model | None = None,
    ) -> None:
        super().__init__()  # pyright: ignore[reportUnknownMemberType]  # LiteLLM leaves its keyword arguments untyped
        _check(client, user, namespace, limit)
        if ingest is not None:
            _flows._check([], ingest, None, None, 1)  # a wrong model, or a model name without LiteLLM
        self._memory = _Memory(client, user, namespace, limit)
        self.ingest = ingest
        self._warned = False

    async def _recall(
        self, data: Mapping[str, Any], key: UserAPIKeyAuth | None, where: Where, query: str, *, proxy: bool
    ) -> tuple[dict[str, Any], list[str]] | None:
        """The change that gives one call its memories, and their IDs; None when the call names no one."""
        if (t := self._memory.target(AsyncClient, Request(data, key), proxy=proxy)) is None:
            _tools._no_user()
            return None
        try:
            found = await t[0].memories.recall(query, namespace=t[1], limit=self._memory.limit, record_access=False)
        except Exception as e:
            _tools.log_failure(e, saving=False)
            return {}, []
        return _notes(found, data, where)

    async def async_pre_call_deployment_hook(self, kwargs: dict[str, Any], call_type: Any) -> dict[str, Any] | None:
        """Each attempt of an async call outside the proxy: the memories go into a copy of its messages."""
        try:
            where = _turn(kwargs, ("messages",))
            query = _query(where)
            if where is None or query is None or "messages" not in kwargs:
                return None
            if _own(kwargs) or _served(kwargs) or _on_proxy(kwargs):
                return None  # on the proxy, its own hook gave the request its memories
            if (found := await self._recall(kwargs, None, where, query, proxy=False)) is None:
                return None
            change, ids = found
            return {**kwargs, **change, **_with_ids(kwargs, ids)}
        except Exception as e:
            _tools.log_failure(e, saving=False)
            return None

    async def async_pre_call_hook(
        self, user_api_key_dict: UserAPIKeyAuth | None, cache: Any, data: dict[str, Any], call_type: Any
    ) -> dict[str, Any] | None:
        """Each request to the proxy, once: the memories of the user its virtual key names."""
        try:
            for m in _metadatas(data):
                m.pop(IDS, None)  # a caller's own: only the IDs this hook sets are shown
            if str(getattr(call_type, "value", call_type)) not in CALL_TYPES or _own(data):
                return None
            where = _turn(data, ("messages", "input"))
            if where is None or (query := _query(where)) is None:
                return None
            if (found := await self._recall(data, user_api_key_dict, where, query, proxy=True)) is None:
                return None
            change, ids = found
            data.update(change)
            field = _metadata_field(data)
            if not isinstance(data.get(field), dict):
                data[field] = {}
            # In place: the proxy's record of the call holds this dict, and the success events read it.
            data[field][IDS] = ids
            return data
        except Exception as e:
            _tools.log_failure(e, saving=False)
            return None

    async def async_post_call_response_headers_hook(
        self,
        data: dict[str, Any],
        user_api_key_dict: UserAPIKeyAuth,
        response: Any,
        request_headers: dict[str, str] | None = None,
        litellm_call_info: dict[str, Any] | None = None,
    ) -> dict[str, str] | None:
        """The proxy's answer: the IDs of the memories the model was shown, in the response header."""
        ids = _meta(data, IDS)
        if isinstance(ids, list) and ids:
            return {HEADER: ",".join(str(i) for i in cast(list[object], ids))}
        return None

    def _ingesting(
        self, kind: type[C], kwargs: Mapping[str, Any], response: object
    ) -> tuple[C, str | None, Messages] | None:
        """What `ingest` saves from: the client, the namespace and the call's new turn. None when there is
        nothing to do: it is the extraction model's own call, it holds no turn or LiteLLM redacted it, there is
        no identity, or the key is known to be read-only. A call that got no memories, such as a sync
        `litellm.completion`, is saved too."""
        if self.ingest is None or _own(kwargs):
            return None
        where = _turn(kwargs, ("messages",))
        turn = [
            {"role": "user", "content": _text(where[2]) if where else ""},
            {"role": "assistant", "content": _reply(response)},
        ]
        if any(not m["content"].strip() or REDACTED_BY_LITELLM in m["content"] for m in turn):
            return None
        # The call as the hooks before it saw it: LiteLLM keeps its metadata under `litellm_params`.
        params: object = kwargs.get("litellm_params")
        shown = {**kwargs, **{f: v for f in ("metadata", "litellm_metadata") if (v := _field(params, f)) is not None}}
        if (t := self._memory.target(kind, Request(shown, _key(kwargs)), proxy=_on_proxy(kwargs))) is None:
            _tools._no_user()
            return None
        if t[0]._read_only.is_set():
            return None
        return t[0], t[1], turn

    def _extractor(self, kwargs: Mapping[str, Any]) -> Model:
        """The extraction model; on the proxy, a model name goes through the proxy's own router."""
        name = self.ingest
        assert name is not None
        if not isinstance(name, str) or not _on_proxy(kwargs):
            return name
        from litellm.proxy import proxy_server

        router: Any = proxy_server.llm_router
        if router is None:
            return name

        async def through_the_proxy(messages: Messages) -> str:
            answer = await router.acompletion(
                model=name, messages=messages, response_format=_flows.RESPONSE_FORMAT, metadata={_flows.OWN_CALL: True}
            )
            return _flows._content(answer)

        return through_the_proxy

    def log_success_event(self, kwargs: dict[str, Any], response_obj: Any, start_time: Any, end_time: Any) -> None:
        """A sync call, after its answer: one WARNING for a chat call that carried no memory, and `ingest`."""
        try:
            chat = str(kwargs.get("call_type")) == "completion"  # what the drop-in would have served
            if chat and not _own(kwargs) and not _served(kwargs) and not self._warned:
                self._warned = True
                log.warning(SYNC)
            if (job := self._ingesting(Client, kwargs, response_obj)) is None:
                return
            c, namespace, turn = job
            try:
                with _scope.scope(namespace=namespace):  # the callback's own namespace beats an open scope
                    c.ingest(turn, model=self._extractor(kwargs))
            except Exception as e:
                _tools._failed(c, e, saving=True)  # a read-only key: one WARNING, and no more model calls
        except Exception as e:
            _tools.log_failure(e, saving=True)

    async def async_log_success_event(
        self, kwargs: dict[str, Any], response_obj: Any, start_time: Any, end_time: Any
    ) -> None:
        """An async call, after its answer: `ingest`."""
        try:
            if (job := self._ingesting(AsyncClient, kwargs, response_obj)) is None:
                return
            c, namespace, turn = job
            try:
                with _scope.scope(namespace=namespace):
                    await c.ingest(turn, model=self._extractor(kwargs))
            except Exception as e:
                _tools._failed(c, e, saving=True)
        except Exception as e:
            _tools.log_failure(e, saving=True)


callback = KnogginCallback()
"""The ready instance for the proxy's `callbacks: ["knoggin.litellm.callback"]`: the default client, `by_user`."""
