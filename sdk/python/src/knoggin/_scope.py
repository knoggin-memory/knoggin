# SPDX-License-Identifier: Apache-2.0
"""Whose memory a call uses: end users, `scope`, the one precedence line, and the default client.

The precedence line, the same for clients, decorators, tools and adapters: a call's own namespace (or a
client made by `for_user`) beats the open `scope`, which beats the client's default namespace, which beats
`KNOGGIN_NAMESPACE` (already folded into the client's default), which beats the server's default
namespace. With `require_scope` the last three are gone: a memory call with neither raises before sending.

A namespace per end user is a convention the SDK keeps, not an access control: the app's key can list and
read every namespace. Namespace names are equal ignoring ASCII case, which `user_namespace` allows for.
"""

from __future__ import annotations

import contextvars
import hashlib
import re
from collections.abc import Generator
from contextlib import contextmanager
from dataclasses import dataclass, field, replace
from typing import TYPE_CHECKING, Any

import httpx

from ._transport import Op
from .errors import ConfigurationError
from .models import BatchResult, CompactHit, FullHit, Recalled, StoredMemory

if TYPE_CHECKING:
    from ._async_client import AsyncClient
    from ._client import Client

__all__ = ["Scope", "Target", "place", "record", "scope", "use", "user_namespace"]

PLAIN_ID = re.compile(r"[a-z0-9_-]{1,60}")


def user_namespace(id: str) -> str:
    """The namespace of one end user of your product.

    An ID of 1 to 60 lower-case letters, digits, `_` and `-` gives `u-<id>`. Any other ID (upper case, an
    e-mail address, a long one) gives `uh-` and the first 40 hex digits of its SHA-256. The two prefixes
    differ, so an ID a user chose can never equal another user's hash; upper case always hashes, because
    namespace names are equal ignoring case and `Bob` and `bob` must not share a namespace.
    """
    if not isinstance(id, str) or not id:  # pyright: ignore[reportUnnecessaryIsInstance]
        raise ConfigurationError("An end user's ID must be a non-empty string")
    if PLAIN_ID.fullmatch(id):
        return f"u-{id}"
    return "uh-" + hashlib.sha256(id.encode()).hexdigest()[:40]


@dataclass(frozen=True)
class Target:
    """The namespace a call uses, and whether it is an end user's: created on the first save, and read as
    empty before it."""

    namespace: str
    user: bool


@dataclass
class Scope:
    """What happened in one `scope` block."""

    target: Target | None
    client: Client | AsyncClient | None = None
    stored: list[StoredMemory] = field(default_factory=lambda: [])
    """Every memory saved in the block, in order."""
    _hits: list[CompactHit | FullHit] = field(default_factory=lambda: [])

    @property
    def recalled(self) -> Recalled:
        """Everything recalled in the block, in order, each memory once."""
        seen: set[str] = set()
        hits: list[CompactHit | FullHit] = []
        for h in self._hits:
            if h.id not in seen:
                seen.add(h.id)
                hits.append(h)
        return Recalled.model_construct(
            memories=hits, count=len(hits), query="", namespace=None, request_id=None, degraded=None
        )


_scopes: contextvars.ContextVar[tuple[Scope, ...]] = contextvars.ContextVar("knoggin_scopes", default=())


@contextmanager
def scope(
    *, user: str | None = None, namespace: str | None = None, client: Client | AsyncClient | None = None
) -> Generator[Scope]:
    """A block of code that belongs to one end user (`user`) or one namespace, and a record of what happened.

    Decorators, tools, adapters and plain client calls inside use that memory, unless a call names its own
    namespace. With neither `user` nor `namespace` the block only records. Scopes nest: the inner one wins,
    and what it records shows on the outer ones too. It is a plain `with` block that works in async code;
    it follows the code across `await`, tasks and `asyncio.to_thread`, but not into a bare thread pool.
    """
    if user is not None and namespace is not None:
        raise ConfigurationError("Give scope() a user or a namespace, not both")
    target = None
    if user is not None:
        target = Target(user_namespace(user), user=True)
    elif namespace is not None:
        target = Target(namespace, user=False)
    s = Scope(target, client)
    token = _scopes.set((*_scopes.get(), s))
    try:
        yield s
    finally:
        _scopes.reset(token)


def open_target() -> Target | None:
    """The target of the innermost open scope that has one."""
    for s in reversed(_scopes.get()):
        if s.target is not None:
            return s.target
    return None


def open_client() -> Client | AsyncClient | None:
    """The client of the innermost open scope that names one."""
    for s in reversed(_scopes.get()):
        if s.client is not None:
            return s.client
    return None


SPANS = "This client belongs to one end user: {what} reaches other users' memories, so it is refused."


@dataclass(frozen=True)
class Placed:
    """An op ready to send: the op itself, the extra request headers, and the target it uses."""

    op: Op[Any]
    headers: dict[str, str]
    target: Target | None


def place(op: Op[Any], *, pin: Target | None, require_scope: bool) -> Placed:
    """Applies the precedence line to one call."""
    if op.role is None:
        if pin is not None:
            raise ConfigurationError(SPANS.format(what=f"{op.method} {op.path}"))
        return Placed(op, {}, None)
    if pin is not None:
        for name in op.namespaces:
            if name.lower() != pin.namespace.lower():
                raise ConfigurationError(SPANS.format(what=f"the namespace {name!r}"))
        target: Target | None = pin
    else:
        target = open_target()
        if target is None and require_scope and not covers(op):
            raise ConfigurationError(
                "require_scope is on: this memory call names no namespace and runs outside a scope. "
                "Open knoggin.scope(user=...) or use client.for_user(...)."
            )
    if target is None:
        return Placed(op, {}, None)
    headers = {"Knoggin-Namespace": target.namespace}
    if op.role == "check" and not op.namespaces:
        op = with_check(op, target.namespace)
    if target.user and op.role == "save":
        headers["Knoggin-Create-Namespace"] = "true"
    if target.user and op.path == "/v1/context" and op.params is not None:
        op = replace(op, params=op.params.set("namespaces", "false"))
    return Placed(op, headers, target)


def covers(op: Op[Any]) -> bool:
    """Whether the call's own arguments name every namespace it uses."""
    if op.path == "/v1/memories/batch":
        items: list[Any] = op.json["memories"]
        return all(i.get("namespace") for i in items)
    return bool(op.namespaces)


def with_check(op: Op[Any], namespace: str) -> Op[Any]:
    """`op` with its namespace check set, where the route takes it."""
    if op.check_in == "params":
        params = op.params if op.params is not None else httpx.QueryParams()
        return replace(op, params=params.set("namespace", namespace), namespaces=(namespace,))
    return replace(op, json={**(op.json or {}), "namespace": namespace}, namespaces=(namespace,))


def missing_namespace(error: Exception) -> bool:
    """Whether an error says the namespace does not exist (not a memory)."""
    return getattr(error, "code", None) == "not_found" and getattr(error, "field", None) == "namespace"


def record(result: object) -> None:
    """Notes a recall's hits and a save's memories on every open scope."""
    scopes = _scopes.get()
    if not scopes:
        return
    if isinstance(result, Recalled):
        hits: list[CompactHit | FullHit] = [*result.memories]
        for s in scopes:
            s._hits.extend(hits)
    elif isinstance(result, StoredMemory):
        for s in scopes:
            s.stored.append(result)
    elif isinstance(result, BatchResult):
        saved = [r.memory for r in result.results if r.memory is not None]
        for s in scopes:
            s.stored.extend(saved)


_default: Client | AsyncClient | None = None


def use(client: Client | AsyncClient) -> None:
    """Sets the default client of the process, for the decorators. Once: a second call with another client
    raises, so two configurations in one process must pass `client=` (or `scope(client=)`) and can never
    reach the wrong store by accident."""
    global _default
    if _default is not None and _default is not client:
        raise ConfigurationError(
            "knoggin.use() was already called with another client. Pass client= where you need a second one."
        )
    _default = client


def default_client() -> Client | AsyncClient | None:
    """The client of the innermost scope that names one, else the one given to `use`, else None (the caller
    then makes one from the environment)."""
    return open_client() or _default
