# SPDX-License-Identifier: Apache-2.0
"""The asynchronous client: the same methods as `Client`, as coroutines."""

from __future__ import annotations

import asyncio
import builtins
import copy as _copy
import functools
import os
import threading
from collections.abc import AsyncIterator, Callable, Coroutine, Mapping, Sequence
from datetime import datetime
from pathlib import Path
from types import TracebackType
from typing import Any, BinaryIO, Concatenate, Literal, ParamSpec, Self, TypeVar, cast, overload

import httpx
from pydantic import BaseModel

from . import _flows, _ops, _tools, _transport, typed
from ._config import UNSET, Settings, _Unset, resolve, with_options
from ._flows import Model
from ._scope import (
    OPEN,
    SPANS,
    Target,
    _Open,
    missing_namespace,
    place,
    record,
    user_namespace,
    whole_store,
)
from ._scope import resolve as resolve_target
from ._transport import (
    Attempt,
    Op,
    api_error,
    async_wire,
    client_args,
    no_answer,
    note_expiry,
    parse,
    proxy_error,
    query,
    request_headers,
)
from .errors import ConfigurationError, NotFoundError, WriteOutcomeUnknown
from .models import (
    ExtractedMemory,
    ImportResult,
    Memory,
    NamespaceDeleted,
    Restore,
    ScopeRestore,
    Snapshot,
    SnapshotSet,
    StoredMemory,
    TagCount,
)

P = ParamSpec("P")
T = TypeVar("T")
M = TypeVar("M", bound=BaseModel)


class _Runner:
    async def _run(self, op: Op[T], fixed: Target | _Open | None = OPEN) -> T:
        raise NotImplementedError


def _call(build: Callable[P, Op[T]]) -> Callable[Concatenate[_Runner, P], Coroutine[Any, Any, T]]:
    """Turns a request builder of `_ops` into a coroutine method that sends it."""

    @functools.wraps(build)
    async def method(self: _Runner, /, *args: P.args, **kwargs: P.kwargs) -> T:
        return await self._run(build(*args, **kwargs))

    return method


class _Part(_Runner):
    def __init__(self, client: AsyncClient) -> None:
        self._client = client

    async def _run(self, op: Op[T], fixed: Target | _Open | None = OPEN) -> T:
        return await self._client._run(op, fixed)  # pyright: ignore[reportPrivateUsage]

    def _resolve(self, op: Op[Any]) -> Target | None:
        return self._client._resolve(op)  # pyright: ignore[reportPrivateUsage]


class AsyncMemories(_Part):
    """`client.memories`: save, recall, read, change and forget memories."""

    store = _call(_ops.store)
    store_many = _call(_ops.store_many)
    supersede = _call(_ops.supersede)
    recall = _call(_ops.recall)
    get = _call(_ops.get)
    reinforce = _call(_ops.reinforce)
    forget = _call(_ops.forget)
    forget_many = _call(_ops.forget_many)
    move = _call(_ops.move)
    similar = _call(_ops.similar)
    store_model = _call(typed.store_model)

    async def recall_models(self, query: str, as_: type[M], **kwargs: Any) -> builtins.list[M]:
        """Recalls memories saved with `store_model` from class `as_`, parsed into it."""
        return typed.parse_models(await self._run(typed.recall_models_op(query, as_, **kwargs)), as_)

    def list(
        self,
        *,
        namespace: str | None = None,
        tags: Sequence[str] = (),
        phase: Literal["full", "summary", "ghost"] | None = None,
        created_after: datetime | None = None,
        created_before: datetime | None = None,
        include_full_text: bool = False,
        limit: int | None = 50,
    ) -> AsyncIterator[Memory]:
        """Every memory that matches, newest first, `limit` per request; follows the cursors.

        Whose memory it lists is settled now, when `list` is called, not when the pages are read.
        """

        def page(cursor: str | None) -> Op[tuple[builtins.list[Memory], str | None]]:
            return _ops.list_page(
                namespace=namespace,
                tags=tags,
                phase=phase,
                created_after=created_after,
                created_before=created_before,
                include_full_text=include_full_text,
                limit=limit,
                cursor=cursor,
            )

        fixed = self._resolve(page(None))

        async def pages() -> AsyncIterator[Memory]:
            cursor = None
            while True:
                items, cursor = await self._run(page(cursor), fixed)
                for m in items:
                    yield m
                if not cursor:
                    return

        return pages()


class AsyncNamespaces(_Part):
    """`client.namespaces`."""

    list = _call(_ops.namespaces_list)
    create = _call(_ops.namespaces_create)
    stats = _call(_ops.namespaces_stats)
    update_policy = _call(_ops.namespaces_update_policy)
    delete = _call(_ops.namespaces_delete)


class AsyncTags(_Part):
    """`client.tags`."""

    def list(self, *, namespace: str | None = None, prefix: str | None = None) -> AsyncIterator[TagCount]:
        """Every plain tag with its count, by count then tag; follows the cursors. Whose tags is settled now."""

        def page(cursor: str | None) -> Op[Any]:
            return _ops.tags_page(namespace=namespace, prefix=prefix, cursor=cursor)

        fixed = self._resolve(page(None))

        async def pages() -> AsyncIterator[TagCount]:
            cursor = None
            while True:
                data = await self._run(page(cursor), fixed)
                for t in data["items"]:
                    yield TagCount.model_validate(t)
                cursor = data.get("nextCursor")
                if not cursor:
                    return

        return pages()


async def _chunks(f: BinaryIO) -> AsyncIterator[bytes]:
    while chunk := await asyncio.to_thread(f.read, 65536):
        yield chunk


class AsyncSnapshots(_Part):
    """Capture, manage and restore points in time."""

    list = _call(_ops.snapshots_list)
    update = _call(_ops.snapshot_update)
    keep = _call(_ops.snapshot_keep)
    release = _call(_ops.snapshot_release)
    delete = _call(_ops.snapshot_delete)
    undelete = _call(_ops.snapshot_undelete)
    cancel_restore = _call(_ops.restore_cancel)

    @overload
    async def create(
        self, name: str | None = None, note: str | None = None, *, keep: bool = False, scope: None = None
    ) -> Snapshot: ...

    @overload
    async def create(
        self, name: str | None = None, note: str | None = None, *, keep: bool = False, scope: Literal["account"]
    ) -> SnapshotSet: ...

    async def create(
        self, name: str | None = None, note: str | None = None, *, keep: bool = False, scope: _ops.SnapshotScope = None
    ) -> Snapshot | SnapshotSet:
        """Captures a restore point, or starts a snapshot set for the account."""
        return await self._run(_ops.snapshot_create(name, note, keep=keep, scope=scope))

    @overload
    async def restore(
        self,
        id: str | None = None,
        *,
        at: datetime | None = None,
        dry_run: bool = False,
        undo_forgets: bool = False,
        wait: bool = True,
        timeout: float = 180.0,
        scope: None = None,
    ) -> Restore: ...

    @overload
    async def restore(
        self,
        id: str | None = None,
        *,
        at: datetime | None = None,
        dry_run: bool = False,
        undo_forgets: bool = False,
        wait: bool = True,
        timeout: float = 180.0,
        scope: Literal["account"],
    ) -> ScopeRestore: ...

    async def restore(
        self,
        id: str | None = None,
        *,
        at: datetime | None = None,
        dry_run: bool = False,
        undo_forgets: bool = False,
        wait: bool = True,
        timeout: float = 180.0,
        scope: _ops.SnapshotScope = None,
    ) -> Restore | ScopeRestore:
        """Restores a snapshot, or the point at or before `at`. For an account, the ID names a snapshot set."""
        return await _flows.arun(
            self._client,
            _flows.restore(
                id, at=at, dry_run=dry_run, undo_forgets=undo_forgets, wait=wait, timeout=timeout, scope=scope
            ),
        )

    @overload
    async def undo_restore(self, *, wait: bool = True, timeout: float = 180.0, scope: None = None) -> Restore: ...

    @overload
    async def undo_restore(
        self, *, wait: bool = True, timeout: float = 180.0, scope: Literal["account"]
    ) -> ScopeRestore: ...

    async def undo_restore(
        self, *, wait: bool = True, timeout: float = 180.0, scope: _ops.SnapshotScope = None
    ) -> Restore | ScopeRestore:
        """Undoes the latest restore, identified by its ID."""
        return await _flows.arun(self._client, _flows.undo_restore(wait=wait, timeout=timeout, scope=scope))

    async def restore_status(self) -> Restore | None:
        """Reads this store's last restore, if there is one."""
        return await _flows.arun(self._client, _flows.restore_status())


class AsyncClient(_Runner):
    """The asynchronous Knoggin client. Without `base_url` it talks to the local daemon over its Unix socket.

    Arguments win over the environment variables `KNOGGIN_BASE_URL`, `KNOGGIN_API_KEY` and
    `KNOGGIN_NAMESPACE`. `namespace` is the default namespace of every request. `socket_path` is a
    key-only local socket that another OS account serves; it needs `api_key`.
    """

    def __init__(
        self,
        base_url: str | None = None,
        api_key: str | None = None,
        *,
        namespace: str | None = None,
        socket_path: str | os.PathLike[str] | None = None,
        timeout: float = 30.0,
        max_retries: int = 2,
        require_scope: bool = False,
    ) -> None:
        self._open(resolve(base_url, api_key, namespace, timeout, max_retries, socket_path, require_scope))

    @classmethod
    def _of(cls, settings: Settings) -> Self:
        """A client of exactly these settings, which reads nothing from the environment."""
        client = cls.__new__(cls)
        client._open(settings)
        return client

    def _open(self, settings: Settings) -> None:
        self._settings = settings
        self._pin: Target | None = None
        # Set once a save of the model's tool was refused as read-only; shared with every copy of this
        # client, so later tool saves send nothing.
        self._read_only = threading.Event()
        self._wire = async_wire(settings)
        try:
            self._http = httpx.AsyncClient(transport=self._wire.transport, **client_args(settings))
        except (ImportError, ValueError) as e:
            raise proxy_error(e) from None
        self._attach()

    def _attach(self) -> None:
        self.memories = AsyncMemories(self)
        self.namespaces = AsyncNamespaces(self)
        self.tags = AsyncTags(self)
        self.snapshots = AsyncSnapshots(self)

    def with_options(
        self,
        *,
        namespace: str | _Unset | None = UNSET,
        timeout: float | _Unset = UNSET,
        max_retries: int | _Unset = UNSET,
    ) -> Self:
        """A copy with other settings. It shares this client's connection pool, so it is cheap, and closing either closes both."""
        if self._pin is not None and not isinstance(namespace, _Unset):
            raise ConfigurationError(SPANS.format(what="another default namespace"))
        copy = _copy.copy(self)
        copy._settings = with_options(self._settings, namespace, timeout, max_retries)
        copy._attach()
        return copy

    context = _call(_ops.context)
    session = _call(_ops.session)

    def for_user(self, id: str) -> Self:
        """The same client, pinned to one end user's memory: namespace `knoggin.user_namespace(id)`.

        Every call carries that namespace, by-ID calls as a check; the first save creates it, and a read
        before then answers empty. Calls that span users (the namespace routes, a move, export, import,
        another `for_user`, a call naming another namespace) raise `ConfigurationError` and send nothing.
        """
        if self._pin is not None:
            raise ConfigurationError(SPANS.format(what="for_user"))
        copy = _copy.copy(self)
        copy._pin = Target(user_namespace(id), user=True)
        copy._attach()
        return copy

    async def forget_user(self, id: str) -> NamespaceDeleted:
        """Deletes one end user's namespace and every memory in it. A user with no namespace answers
        `deleted=False`."""
        if self._pin is not None:
            raise ConfigurationError(SPANS.format(what="forget_user"))
        name = user_namespace(id)
        try:
            return await self.namespaces.delete(name, force=True)
        except NotFoundError as e:
            if not missing_namespace(e):
                raise
            return NamespaceDeleted(name=name, deleted=False, memories_deleted=0, edges_removed=0)

    def tools(self, *, limit: int = 5, save: bool = True) -> list[Callable[..., Coroutine[Any, Any, str]]]:
        """The model's two tools, `recall_memories` and `store_memory`, as plain typed functions for a
        framework's `tools=`; with `save=False` only `recall_memories`.

        They use this client, so `client.for_user(id).tools()` gives one end user's tools. `recall_memories`
        answers the notes block of up to `limit` memories (1 to 100); `store_memory` saves at once. Neither raises: a
        failure answers a fixed sentence and is logged. `knoggin.INSTRUCTIONS` tells a model when to call them.
        """
        return _tools.async_tools(self, limit=limit, save=save)

    async def extract(
        self,
        messages: Sequence[Mapping[str, Any]],
        *,
        model: Model,
        at: datetime | None = None,
        prompt: str | None = None,
        max_memories: int = 10,
    ) -> list[ExtractedMemory]:
        """Turns a conversation into up to `max_memories` candidate memories with your own model. Saves nothing.

        `messages` are `{"role": "user" | "assistant", "content": ...}` dicts. `model` is a LiteLLM model name
        (needs `knoggin[litellm]`), or a function, plain or async, given the messages and answering the model's
        text. Knoggin's notes blocks are taken out of the messages, up to 10 existing memories are recalled
        (not counted as use) by the last user message, and the model is called once with the conversation as
        data, those memories by number and `prompt` (by default `knoggin.INGEST_PROMPT`). It may only add a
        memory or replace one it was shown, which sets `supersedes`. `at` is when the conversation happened
        (default now); given, it is each memory's `created_at`. An answer that is not the JSON asked for is
        asked for once more, then raises `IngestError` with the answer in `raw`.
        """
        return await _flows.arun(
            self, _flows.extract(messages, model=model, at=at, prompt=prompt, max_memories=max_memories)
        )

    async def ingest(
        self,
        messages: Sequence[Mapping[str, Any]],
        *,
        model: Model,
        at: datetime | None = None,
        conversation_id: str | None = None,
        prompt: str | None = None,
        max_memories: int = 10,
    ) -> list[StoredMemory]:
        """`extract`, then saves each memory at once: `supersede` for one that replaces a memory, else `store`.

        With `conversation_id`, each save's idempotency key comes from it, the number of messages, the
        memory's place and where it is saved, so ingesting the same conversation at the same length again
        within 24 hours saves nothing new: a save worded the same is answered as before, and one worded
        differently is skipped as already ingested. Without it every call saves again.
        """
        return await _flows.arun(
            self,
            _flows.ingest(
                messages,
                model=model,
                at=at,
                conversation_id=conversation_id,
                prompt=prompt,
                max_memories=max_memories,
                namespace=_flows.where(self),
            ),
        )

    async def export(self, path: str | os.PathLike[str]) -> None:
        """Streams the whole store to a new file at `path`, with mode 0600. An existing file is never overwritten."""
        whole_store("export", pin=self._pin, require_scope=self._settings.require_scope)
        target = Path(path)
        fd = os.open(target, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        try:
            with os.fdopen(fd, "wb") as f:
                attempt = Attempt(Op("GET", "/v1/export", lambda d: None), self._settings.max_retries)
                while True:
                    self._wire.check(self._settings)
                    try:
                        async with self._http.stream(
                            "GET", "/v1/export", headers=request_headers(self._settings), timeout=self._long_timeout()
                        ) as r:
                            if r.is_success:
                                note_expiry(r)
                                f.seek(0)
                                f.truncate()
                                async for chunk in r.aiter_bytes():
                                    f.write(chunk)
                                return
                            await r.aread()
                            again, wait = attempt.outcome(r, None)
                    except httpx.TransportError as e:
                        again, wait = attempt.outcome(None, no_answer(e, self._settings))
                    if not again:
                        raise attempt.failure()
                    await _transport.async_sleep(wait)
        except BaseException:
            target.unlink(missing_ok=True)
            raise

    async def import_(
        self, path: str | os.PathLike[str], *, on_conflict: Literal["skip", "error"] = "skip"
    ) -> ImportResult:
        """Streams an export file into the store. Sent once and never retried; sending the same file again skips what is there."""
        whole_store("import_", pin=self._pin, require_scope=self._settings.require_scope)
        self._wire.check(self._settings)
        with open(path, "rb") as f:
            try:
                r = await self._http.post(
                    "/v1/import",
                    params=query(onConflict=on_conflict),
                    content=_chunks(f),
                    headers={**request_headers(self._settings), "Content-Type": "application/x-ndjson"},
                    timeout=self._long_timeout(),
                )
            except httpx.TransportError as e:
                err = no_answer(e, self._settings)
                if isinstance(e, httpx.ConnectError | httpx.ConnectTimeout):
                    raise err from None  # no connection was made, so nothing was sent
                raise WriteOutcomeUnknown(f"The import may or may not have been applied: {err.message}") from err
        if r.is_success:
            return parse(Op("POST", "/v1/import", ImportResult.model_validate), r, None)
        note_expiry(r)
        raise api_error(r)

    async def aclose(self) -> None:
        await self._http.aclose()

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(self, *exc: type[BaseException] | BaseException | TracebackType | None) -> None:
        await self.aclose()

    def _long_timeout(self) -> httpx.Timeout:
        return httpx.Timeout(self._settings.timeout, read=None)

    def _resolve(self, op: Op[Any]) -> Target | None:
        """The target of a call by the precedence line, read now."""
        return resolve_target(op, pin=self._pin, require_scope=self._settings.require_scope)

    async def _run(self, op: Op[T], fixed: Target | _Open | None = OPEN) -> T:
        placed = place(op, pin=self._pin, require_scope=self._settings.require_scope, fixed=fixed)
        target = placed.target
        namespace = target.namespace if target is not None else self._settings.namespace
        try:
            result: T = await self._send(placed.op, placed.headers, namespace)
        except NotFoundError as e:
            # An end user with no namespace yet has no memories.
            if not (target is not None and target.user and placed.own and missing_namespace(e)):
                raise
            if op.empty_op is not None:
                result = cast(T, await self._send(op.empty_op(target.namespace), {}, namespace))
            elif op.empty is not None:
                result = cast(T, op.empty(target.namespace))
            else:
                raise
        record(result)
        return result

    async def _send(self, op: Op[T], extra: dict[str, str], namespace: str | None) -> T:
        attempt = Attempt(op, self._settings.max_retries)
        while True:
            if op.deadline is None:
                self._wire.check(self._settings)
            headers = {**request_headers(self._settings), **extra, **attempt.request_headers()}
            timeout = min(self._settings.timeout, _transport.remaining(op.deadline))
            try:
                if op.deadline is None:
                    r = await self._http.request(
                        op.method, op.path, params=op.params, json=op.json, headers=headers, timeout=timeout
                    )
                else:
                    r = await _transport.async_status_request(
                        self._http, op, headers, timeout, check=lambda: self._wire.check(self._settings)
                    )
            except httpx.TransportError as e:
                again, wait = attempt.no_response(e, self._settings)
            else:
                if r.is_success:
                    result = parse(op, r, namespace)
                    _transport.remaining(op.deadline)
                    return result
                again, wait = attempt.outcome(r, None)
            remaining = _transport.remaining(op.deadline)
            if not again:
                raise attempt.failure()
            await _transport.async_sleep(min(wait, remaining))
