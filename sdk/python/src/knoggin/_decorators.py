# SPDX-License-Identifier: Apache-2.0
"""`@knoggin.recall` gives a function memories; `@knoggin.remember` keeps what a function returns.

Both are automatic memory: 2 seconds, no retries, and a recall never counts as use (`record_access=False`).
With `on_error="skip"` (the default) an outage never breaks the decorated function: a recall gives empty
memories and a save is dropped, each with one WARNING. A read-only key stops the saves after one WARNING
per process. A memory the server refuses for what it holds is logged at ERROR, and the function's value
still returned. A wrong or expired key and a wrong setting always raise. No log line holds the memory text,
the query or the key.
"""

from __future__ import annotations

import functools
import inspect
import logging
import typing
from collections.abc import Callable, Iterable
from typing import Any, Literal, ParamSpec, TypeVar, cast, overload

from pydantic import BaseModel

from . import _fake, _scope, _tools, typed
from ._async_client import AsyncClient
from ._client import Client
from .errors import CODE_CLASSES, ConfigurationError, InvalidRequestError, KnogginError, WriteOutcomeUnknown
from .models import BatchResult, NewMemory, Recalled

__all__ = ["recall", "remember"]

P = ParamSpec("P")
R = TypeVar("R")
OnError = Literal["skip", "raise"]
Query = str | Callable[..., object] | None

AUTOMATIC_TIMEOUT = 2.0
"""Seconds an automatic call may take (decorators, `inject`, hooks). It is never retried."""
MAX_QUERY_BYTES = 4096
"""An automatic recall cuts its query to this many bytes of UTF-8 instead of failing."""
MAX_SUMMARY_BYTES = 2000
"""A longer str kept by `@remember` is saved with this many bytes as its summary and the whole str as its full text."""
RETURNS = "a str, a knoggin.NewMemory, a Pydantic model, a list of those, or None"
# Under on_error="skip", a save that failed for one of these is logged and the value returned. A memory the
# server refuses for what it holds (too long, too many in one list) is the function's data, not a wrong key
# or setting, so it never costs the caller the value.
_LOGGED = (WriteOutcomeUnknown, InvalidRequestError, *_tools.OUTAGE)

log = logging.getLogger("knoggin")
_warned = False  # whether a decorator said that a read-only key stopped its saves


def _automatic(kind: type[_scope.C], given: Client | AsyncClient | None) -> _scope.C:
    return cast(_scope.C, _scope.client_of(kind, given).with_options(timeout=AUTOMATIC_TIMEOUT, max_retries=0))


def _options(on_error: object, client: object) -> None:
    if on_error not in ("skip", "raise"):
        raise ConfigurationError('on_error must be "skip" or "raise"')
    if client is not None and not isinstance(client, Client | AsyncClient):
        raise ConfigurationError("client must be a knoggin Client or AsyncClient")


def _strings(name: str, value: Iterable[str]) -> tuple[str, ...]:
    """A list of strings given as an option; one string would become one tag per letter."""
    if isinstance(value, str) or not isinstance(value, Iterable):  # pyright: ignore[reportUnnecessaryIsInstance]
        raise ConfigurationError(f"{name} must be a list of strings")
    items = tuple(value)
    if not all(isinstance(v, str) for v in items):  # pyright: ignore[reportUnnecessaryIsInstance]
        raise ConfigurationError(f"{name} must be a list of strings")
    return items


def _function(fn: object, decorator: str) -> None:
    """A decorator on the wrong kind of function fails when it is applied."""
    if not callable(fn):
        raise TypeError(f"@knoggin.{decorator} decorates a function; give its options by name")
    if inspect.isgeneratorfunction(fn) or inspect.isasyncgenfunction(fn):
        raise TypeError(f"@knoggin.{decorator} cannot decorate a generator function")


def _hints(fn: Callable[..., Any]) -> dict[str, Any]:
    """The function's annotations, resolved; if one cannot be (a name only a type checker imports), all
    stay as written."""
    try:
        return typing.get_type_hints(fn)
    except Exception:
        return dict(inspect.get_annotations(fn))


def _is(annotation: object, cls: type) -> bool:
    return annotation is cls or (isinstance(annotation, str) and annotation.rsplit(".", 1)[-1] == cls.__name__)


def _question(query: str | Callable[..., object], bound: inspect.BoundArguments, args: Any, kwargs: Any) -> str | None:
    """The text to recall by, cut to `MAX_QUERY_BYTES`; None when the call gives none."""
    value = query(*args, **kwargs) if callable(query) else bound.arguments[query]
    if not isinstance(value, str) or not value.strip():
        return None
    return _cut(value, MAX_QUERY_BYTES)


def _cut(value: str, limit: int) -> str:
    """`value` cut to `limit` UTF-8 bytes, never inside a character."""
    return value.encode(errors="surrogatepass")[:limit].decode(errors="ignore")


def _degraded(e: Exception, text: str, on_error: OnError) -> Recalled:
    """A recall that failed: empty memories for an outage under "skip", else the error."""
    if on_error == "skip" and isinstance(e, _tools.OUTAGE):
        _tools.log_failure(e, saving=False)
        return Recalled(query=text, degraded="unavailable")
    raise e


@overload
def recall(fn: Callable[P, R], /) -> Callable[P, R]: ...
@overload
def recall(
    *,
    query: Query = None,
    limit: int = 5,
    tags: Iterable[str] = (),
    on_error: OnError = "skip",
    client: Client | AsyncClient | None = None,
) -> Callable[[Callable[P, R]], Callable[P, R]]: ...
def recall(
    fn: Callable[P, R] | None = None,
    /,
    *,
    query: Query = None,
    limit: int = 5,
    tags: Iterable[str] = (),
    on_error: OnError = "skip",
    client: Client | AsyncClient | None = None,
) -> Callable[P, R] | Callable[[Callable[P, R]], Callable[P, R]]:
    """Recalls memories for each call and passes them in the one parameter annotated `knoggin.Recalled`.

    ```python
    @knoggin.recall
    def answer(question: str, memories: knoggin.Recalled = knoggin.Recalled()) -> str:
        return llm(f"{memories}\\n\\n{question}")
    ```

    Callers do not pass `memories`; one who does gets no recall. `query` names the parameter that holds
    the question, or is a function given the call's arguments; left out, it is the first `str` parameter.
    The function decides where the memories go: no prompt is rewritten. Up to `limit` memories (1 to
    100), only those with every tag in `tags`. With `on_error="skip"` an outage gives empty memories with
    `degraded="unavailable"` and one WARNING; with `"raise"` it raises. A wrong or expired key and a wrong
    setting raise either way. A decorator on a function with no `Recalled` parameter, two of them, a
    `query` that names nothing, or a generator function raises `TypeError` when it is applied.
    """
    _tools.check_options(limit, True)
    tags = _strings("tags", tags)
    _options(on_error, client)
    if not (query is None or isinstance(query, str) or callable(query)):  # pyright: ignore[reportUnnecessaryIsInstance]
        raise TypeError("query must name a parameter or be a function of the arguments")

    def decorate(fn: Callable[P, R]) -> Callable[P, R]:
        _function(fn, "recall")
        sig = inspect.signature(fn)
        hints = _hints(fn)
        kinds = (
            inspect.Parameter.POSITIONAL_ONLY,
            inspect.Parameter.POSITIONAL_OR_KEYWORD,
            inspect.Parameter.KEYWORD_ONLY,
        )
        found = [n for n, p in sig.parameters.items() if p.kind in kinds and _is(hints.get(n), Recalled)]
        if len(found) != 1:
            raise TypeError(
                f"@knoggin.recall needs exactly one parameter annotated knoggin.Recalled on {fn.__qualname__}, "
                f"found {len(found)}"
            )
        name = found[0]
        by: str | Callable[..., object]
        if query is None:
            first = next((n for n in sig.parameters if n != name and _is(hints.get(n), str)), None)
            if first is None:
                raise TypeError(f"{fn.__qualname__} has no str parameter to recall by: give query=")
            by = first
        else:
            if isinstance(query, str) and (query not in sig.parameters or query == name):
                raise TypeError(f"query={query!r} names no parameter of {fn.__qualname__} to recall by")
            by = query

        def prepare(args: Any, kwargs: Any) -> tuple[inspect.BoundArguments, str | None] | None:
            """The call's arguments and its question, or None when the caller gave its own memories."""
            bound = sig.bind(*args, **kwargs)
            if name in bound.arguments:
                return None
            bound.apply_defaults()
            return bound, _question(by, bound, args, kwargs)

        if inspect.iscoroutinefunction(fn):

            @functools.wraps(fn)
            async def arun(*args: Any, **kwargs: Any) -> Any:
                if (ready := prepare(args, kwargs)) is None:
                    return await fn(*args, **kwargs)
                bound, text = ready
                memories = Recalled()
                if text is not None:
                    c = _automatic(AsyncClient, client)
                    try:
                        memories = await c.memories.recall(text, limit=limit, tags=tags, record_access=False)
                    except Exception as e:
                        memories = _degraded(e, text, on_error)
                bound.arguments[name] = memories
                return await fn(*bound.args, **bound.kwargs)

            return cast(Callable[P, R], arun)

        @functools.wraps(fn)
        def run(*args: Any, **kwargs: Any) -> Any:
            if (ready := prepare(args, kwargs)) is None:
                return fn(*args, **kwargs)
            bound, text = ready
            memories = Recalled()
            if text is not None:
                c = _automatic(Client, client)
                try:
                    memories = c.memories.recall(text, limit=limit, tags=tags, record_access=False)
                except Exception as e:
                    memories = _degraded(e, text, on_error)
            bound.arguments[name] = memories
            return fn(*bound.args, **bound.kwargs)

        return cast(Callable[P, R], run)

    return decorate if fn is None else decorate(fn)


def _merge(have: list[str], more: tuple[str, ...]) -> list[str]:
    return list(dict.fromkeys((*have, *more)))


def _items(value: object, tags: tuple[str, ...], entities: tuple[str, ...]) -> list[NewMemory]:
    """What a decorated function returned, as the memories to save. A blank str is nothing to save."""
    if value is None:
        return []
    out: list[NewMemory] = []
    for v in cast(list[object], value) if isinstance(value, list) else [value]:
        if isinstance(v, str):
            if not v.strip():
                continue
            if len(v.encode(errors="surrogatepass")) > MAX_SUMMARY_BYTES:  # the whole str stays as the full text
                item = NewMemory(summary=_cut(v, MAX_SUMMARY_BYTES), full_text=v)
            else:
                item = NewMemory(summary=v)
        elif isinstance(v, NewMemory):
            item = v
        elif isinstance(v, BaseModel):
            item = typed.new_memory(v)
        else:
            raise TypeError(f"A function under @knoggin.remember returned {type(v).__name__}: return {RETURNS}")
        out.append(
            item.model_copy(update={"tags": _merge(item.tags, tags), "entities": _merge(item.entities, entities)})
        )
    return out


def _all_saved(result: BatchResult) -> None:
    """Raises the error of the first memory the server refused, in the SDK's own words."""
    refused = [r.error for r in result.results if r.error is not None]
    if refused:
        first = refused[0]
        cls = CODE_CLASSES.get(first.code, KnogginError)
        raise cls(
            f"{len(refused)} of {len(result.results)} memories were not saved", code=first.code, field=first.field
        )


def _stopped(c: Client | AsyncClient) -> None:
    """Notes that the key is read-only: no later save of this client is sent, and one WARNING per process."""
    global _warned
    with _tools.READ_ONLY_LOCK:
        c._read_only.set()
        first, _warned = not _warned, True
    if first:
        log.warning(
            "Knoggin did not save a decorated function's result: this connection is read-only, so later saves are skipped"
        )


def _skips(c: Client | AsyncClient, on_error: OnError) -> bool:
    """Whether to send nothing: under "skip", once the key is known to be read-only."""
    if on_error == "skip" and c._read_only.is_set():
        _stopped(c)
        return True
    return False


def _unsaved(c: Client | AsyncClient, e: Exception, on_error: OnError) -> None:
    """A save that failed: under "skip" a read-only key, a full store, an outage, an unknown outcome and a
    memory refused for what it holds are logged; anything else, and everything under "raise", is raised."""
    if on_error == "skip":
        if _tools.read_only(e):
            _stopped(c)
            return
        if isinstance(e, _LOGGED):
            _tools.log_failure(e, saving=True)
            return
    raise e


@overload
def remember(fn: Callable[P, R], /) -> Callable[P, R]: ...
@overload
def remember(
    *,
    tags: Iterable[str] = (),
    entities: Iterable[str] = (),
    on_error: OnError = "skip",
    client: Client | AsyncClient | None = None,
) -> Callable[[Callable[P, R]], Callable[P, R]]: ...
def remember(
    fn: Callable[P, R] | None = None,
    /,
    *,
    tags: Iterable[str] = (),
    entities: Iterable[str] = (),
    on_error: OnError = "skip",
    client: Client | AsyncClient | None = None,
) -> Callable[P, R] | Callable[[Callable[P, R]], Callable[P, R]]:
    """Saves what the function returns, then returns it unchanged.

    ```python
    @knoggin.remember
    def decide(topic: str) -> str:
        return llm(f"Decide: {topic}")      # what it returns is saved
    ```

    Return a str (the summary), a `knoggin.NewMemory`, a Pydantic model (kept as a typed memory, as
    `store_model` keeps it), a list of those, or None (nothing is saved). A blank str saves nothing. A str
    over 2,000 bytes is saved with its first 2,000 bytes (cut at a character) as the summary and the whole
    str as the full text, which the server limits to 65,536 bytes.
    `tags` and `entities` are added to each. The save is one request with one idempotency key, after the
    function returns and before the caller gets the value. With `on_error="skip"` a read-only key saves
    nothing and says so once per process, then sends no more saves; an outage, a full store, an unknown
    outcome, or a memory the server refuses for what it holds (a str over 65,536 bytes, a list of more
    than 100) is logged at ERROR and the value returned. A wrong or expired key and a wrong setting raise
    either way: `tags` or `entities` the server would refuse, and a generator function, raise when the
    decorator is applied.
    """
    tags = _strings("tags", tags)
    entities = _strings("entities", entities)
    try:  # the server's documented limits, so a refusal at a call is about what the function returned
        _fake.check_labels({"tags": list(tags), "entities": list(entities)})
    except _fake.Refused as e:
        raise ConfigurationError(e.message) from None
    _options(on_error, client)

    def decorate(fn: Callable[P, R]) -> Callable[P, R]:
        _function(fn, "remember")
        if inspect.iscoroutinefunction(fn):

            @functools.wraps(fn)
            async def arun(*args: Any, **kwargs: Any) -> Any:
                value = await fn(*args, **kwargs)
                if items := _items(value, tags, entities):
                    c = _automatic(AsyncClient, client)
                    if not _skips(c, on_error):
                        try:
                            _all_saved(await c.memories.store_many(items))
                        except Exception as e:
                            _unsaved(c, e, on_error)
                return value

            return cast(Callable[P, R], arun)

        @functools.wraps(fn)
        def run(*args: Any, **kwargs: Any) -> Any:
            value = fn(*args, **kwargs)
            if items := _items(value, tags, entities):
                c = _automatic(Client, client)
                if not _skips(c, on_error):
                    try:
                        _all_saved(c.memories.store_many(items))
                    except Exception as e:
                        _unsaved(c, e, on_error)
            return value

        return cast(Callable[P, R], run)

    return decorate if fn is None else decorate(fn)
