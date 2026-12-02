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
import threading
import weakref
from collections.abc import Generator
from contextlib import contextmanager
from dataclasses import dataclass, field, replace
from typing import TYPE_CHECKING, Any, TypeVar, cast

import httpx

from . import _render, _transport
from ._transport import Op
from .errors import ConfigurationError
from .models import BatchResult, CompactHit, FullHit, Recalled, StoredMemory

if TYPE_CHECKING:
    from ._async_client import AsyncClient
    from ._client import Client

__all__ = ["Scope", "Target", "client_of", "place", "record", "scope", "use", "user_namespace"]

C = TypeVar("C", bound="Client | AsyncClient")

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
    try:
        raw = id.encode()
    except UnicodeEncodeError:
        raise ConfigurationError("An end user's ID must be text that UTF-8 can encode") from None
    return "uh-" + hashlib.sha256(raw).hexdigest()[:40]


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
        """Everything recalled in the block, in order, each memory once, numbered across the block."""
        seen: set[str] = set()
        hits: list[CompactHit | FullHit] = []
        for h in self._hits:
            if h.id not in seen:
                seen.add(h.id)
                hits.append(h)
        # Numbered across the block, so `cited` reads an answer made from everything recalled in it.
        return Recalled.model_construct(
            memories=_render.number(hits), count=len(hits), query="", namespace=None, request_id=None, degraded=None
        )


_scopes: contextvars.ContextVar[tuple[Scope, ...]] = contextvars.ContextVar("knoggin_scopes", default=())


@contextmanager
def scope(
    *, user: str | None = None, namespace: str | None = None, client: Client | AsyncClient | None = None
) -> Generator[Scope]:
    """A block of code that belongs to one end user (`user`) or one namespace, and a record of what happened.

    Decorators, tools, adapters and plain client calls inside use that memory, unless a call names its own
    namespace. With neither `user` nor `namespace` the block only records. Scopes nest: the inner one wins,
    and what it records shows on the outer ones too, except that a user's scope leaves out other users' namespaces. It is a plain `with` block that works in async code;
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
    _scopes.set((*_scopes.get(), s))
    try:
        yield s
    finally:
        # A generator that yields inside a scope leaves it open in its caller, and other scopes can
        # open and close around it: refuse instead of closing someone else's.
        # Removed, not reset: a reset would bring back whatever was open when this one opened.
        open_now = _scopes.get()
        if open_now and open_now[-1] is s:
            _scopes.set(open_now[:-1])
        else:
            # Close this one wherever it is, so it does not outlive the block, and say why.
            _scopes.set(tuple(x for x in open_now if x is not s))
            raise ConfigurationError(
                "A knoggin.scope() was left in another order than it was opened: never yield inside a scope"
            )


def open_target(*, user: bool = False) -> Target | None:
    """The target of the innermost open scope that has one; with `user`, of the innermost end user's scope."""
    for s in reversed(_scopes.get()):
        if s.target is not None and (s.target.user or not user):
            return s.target
    return None


def open_client() -> Client | AsyncClient | None:
    """The client of the innermost open scope that names one."""
    for s in reversed(_scopes.get()):
        if s.client is not None:
            return s.client
    return None


SPANS = "This client belongs to one end user: {what} reaches other users' memories, so it is refused."
IN_USER_SCOPE = "{what} reaches other users' memories, so it is refused inside knoggin.scope(user=...)."
REQUIRED = (
    "require_scope is on: this call touches memories but names no namespace and runs outside a scope. "
    "Open knoggin.scope(user=...) or use client.for_user(...)."
)


@dataclass(frozen=True)
class Placed:
    """An op ready to send: the op itself, the extra request headers, the target it uses, and whether the
    target's own rules (create on the first save, empty before it) apply to it."""

    op: Op[Any]
    headers: dict[str, str]
    target: Target | None
    own: bool = False


class _Open:
    """`place`'s default: read the open scope now."""


OPEN = _Open()


def resolve(op: Op[Any], *, pin: Target | None, require_scope: bool) -> Target | None:
    """The target of one call by the precedence line, before its own arguments: the user's client, else
    the open scope. Refuses what spans users, and what `require_scope` forbids."""
    if pin is not None:
        if op.role is None:
            raise ConfigurationError(SPANS.format(what=f"{op.method} {op.path}"))
        for name in op.namespaces:
            if name.lower() != pin.namespace.lower():
                raise ConfigurationError(SPANS.format(what=f"the namespace {name!r}"))
        return pin
    target = open_target()
    # A scope opened inside a user's scope picks the memory, but never lifts the user's refusals.
    user = open_target(user=True)
    if user is not None and op.role is None and _unnamed_reach(op, user):
        message = IN_USER_SCOPE.format(what=f"{op.method} {op.path}")
        if op.path == "/v1/memories/move":
            message += " Name source_namespace and the call goes ahead."
        raise ConfigurationError(message)
    if target is None and require_scope and op.touches and not covers(op):
        raise ConfigurationError(REQUIRED)
    return target


def is_user_namespace(name: str) -> bool:
    """Whether a namespace name is an end user's by the `user_namespace` convention."""
    return name.lower().startswith(("u-", "uh-"))


def _unnamed_reach(op: Op[Any], target: Target) -> bool:
    """Whether a call that is not about one memory can reach another end user's memory inside a user's
    scope: a move that names no source namespace, or deleting another end user's namespace. A call that
    names its namespace is the caller's choice, which beats the scope."""
    if op.path == "/v1/memories/move":
        return not op.namespaces
    if op.path.startswith(("/v1/snapshots", "/v1/restore", "/v1/account/")):
        return True
    if op.method == "DELETE" and op.path.startswith("/v1/namespaces/"):
        return any(is_user_namespace(n) and n.lower() != target.namespace.lower() for n in op.namespaces)
    return False


def place(op: Op[Any], *, pin: Target | None, require_scope: bool, fixed: Target | _Open | None = OPEN) -> Placed:
    """Applies the precedence line to one call. `fixed` is a target resolved earlier, for the later pages
    of a list that was started at another time."""
    target = resolve(op, pin=pin, require_scope=require_scope) if isinstance(fixed, _Open) else fixed
    if target is None or op.role is None:
        return Placed(op, {}, None)
    # The target's own rules apply only when the call names no other namespace.
    own = all(name.lower() == target.namespace.lower() for name in op.namespaces)
    headers = {"Knoggin-Namespace": target.namespace}
    if op.role == "check" and not op.namespaces:
        op = with_check(op, target.namespace)
    if own and target.user and op.role == "save":
        headers["Knoggin-Create-Namespace"] = "true"
    if own and target.user and op.path == "/v1/context" and op.params is not None:
        op = replace(op, params=op.params.set("namespaces", "false"))
    return Placed(op, headers, target, own)


def whole_store(what: str, *, pin: Target | None, require_scope: bool) -> None:
    """Refuses a call that reaches the whole store (export, import) where one end user's memory is meant."""
    if pin is not None:
        raise ConfigurationError(SPANS.format(what=what))
    if open_target(user=True) is not None:
        raise ConfigurationError(IN_USER_SCOPE.format(what=what))
    if open_target() is None and require_scope:
        raise ConfigurationError(REQUIRED)


def covers(op: Op[Any]) -> bool:
    """Whether the call's own arguments name every namespace it reads or changes."""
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


def _matches(s: Scope, namespace: str | None) -> bool:
    """Whether a scope notes a result from `namespace`: every scope notes everything, except that a user's
    scope leaves out other end users' namespaces."""
    if s.target is None or not s.target.user or namespace is None:
        return True
    return not is_user_namespace(namespace) or namespace.lower() == s.target.namespace.lower()


def record(result: object) -> None:
    """Notes a recall's hits and a save's memories on every open scope: a user's scope leaves out what
    came from another end user's namespace, so a shared namespace recalled for the user shows and another
    user's memories do not."""
    scopes = _scopes.get()
    if not scopes:
        return
    if isinstance(result, Recalled):
        hits: list[CompactHit | FullHit] = [*result.memories]
        for s in scopes:
            if _matches(s, result.namespace):
                s._hits.extend(hits)
    elif isinstance(result, StoredMemory):
        for s in scopes:
            if _matches(s, result.namespace):
                s.stored.append(result)
    elif isinstance(result, BatchResult):
        saved = [r.memory for r in result.results if r.memory is not None]
        for s in scopes:
            s.stored.extend(m for m in saved if _matches(s, m.namespace))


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


_made: dict[type[Any], tuple[object, Client | AsyncClient]] = {}
_twins: weakref.WeakKeyDictionary[Client | AsyncClient, Client | AsyncClient] = weakref.WeakKeyDictionary()
_lock = threading.Lock()


def client_of(kind: type[C], given: Client | AsyncClient | None = None) -> C:
    """The client a decorator uses, of the kind its function needs (`Client` or `AsyncClient`): `given`,
    else the default client. The default is made from the environment on first use, one per kind, and
    made again inside each `knoggin.testing.fake()`, so the fake serves it there.

    A client of the other kind is stood in for by one of this kind with the same settings, the same end
    user and the same read-only memo, so one `knoggin.use` serves sync and async functions alike.
    """
    client = given if given is not None else default_client()
    with _lock:
        if client is None:
            double = _transport.doubles[-1] if _transport.doubles else None
            made = _made.get(kind)
            if made is None or made[0] is not double:
                made = _made[kind] = (double, kind())
            client = made[1]
        if isinstance(client, kind):
            return client
        twin = _twins.get(client)
        if twin is None:
            twin = _twins[client] = kind._of(client._settings)
            twin._pin, twin._read_only = client._pin, client._read_only
        return cast(C, twin)
