# SPDX-License-Identifier: Apache-2.0
"""What `Client` and `AsyncClient` share: one request description, the retry rule, and the error mapping."""

from __future__ import annotations

import asyncio
import random
import threading
import time
import uuid
import warnings
from collections.abc import Callable, Mapping, Sequence
from concurrent.futures import Future, wait
from contextvars import copy_context
from dataclasses import dataclass, field
from importlib import metadata
from pathlib import Path
from typing import TYPE_CHECKING, Any, Generic, Literal, TypeVar, cast

import httpcore
import httpx
from httpx._utils import get_environment_proxies

from ._config import NOT_RUNNING, Settings, check_key_socket, check_socket, is_loopback, peer_uid
from .errors import (
    CODE_CLASSES,
    REASON_CLASSES,
    ConfigurationError,
    KnogginConnectionError,
    KnogginError,
    KnogginTimeoutError,
    RateLimitedError,
    ServerError,
    WriteOutcomeUnknown,
)
from .models import Recalled

if TYPE_CHECKING:
    from ssl import SSLContext

T = TypeVar("T")

VERSION = metadata.version("knoggin")

RETRIED_CODES = frozenset({"rate_limited", "unavailable", "upgrading", "timeout"})
# Of those, the two codes Knoggin answers only before it starts on a request, so a write refused with one
# was not applied. A router that sent a request once more after a lost container answers every refusal
# but `invalid_argument` with `unavailable` instead, because the first try may have been applied.
# `unavailable` and `timeout` leave a write unknown.
REFUSED_BEFORE_START = frozenset({"rate_limited", "upgrading"})
BACKOFF_START = 0.5

# Replaced in tests, so that retries do not wait.
sleep: Callable[[float], None] = time.sleep
async_sleep: Callable[[float], Any] = asyncio.sleep
monotonic: Callable[[], float] = time.monotonic


@dataclass
class Op(Generic[T]):
    """One API call: the request, whether it is a write, and how to read a success."""

    method: str
    path: str
    parse: Callable[[Any], T]
    params: httpx.QueryParams | None = None
    json: Any = None
    write: bool = False
    idempotency_key: str = field(default_factory=lambda: str(uuid.uuid4()))
    role: Literal["save", "read", "check"] | None = None
    """How the call names one namespace: a save into it, a read of it, a by-ID call whose namespace is
    only a check (sent in `check_in`), or None for a call across namespaces (the namespace list, a
    move, the namespace routes)."""
    namespaces: tuple[str, ...] = ()
    """The namespaces the call's own arguments name."""
    touches: bool = True
    """Whether the call reads or changes memories (the namespace list does not)."""
    check_in: Literal["params", "json"] | None = None
    empty: Callable[[str], Any] | None = None
    """A read's answer for a namespace that does not exist yet."""
    empty_op: Callable[[str], Op[Any]] | None = None
    """Or the request to send instead, for an answer the client cannot make up alone."""
    deadline: float | None = None
    """A deadline shared with the operation waiting for this read."""
    retry_ambiguous: bool = True
    """Whether to retry a failure that leaves the request outcome unknown."""


def remaining(deadline: float | None) -> float:
    if deadline is None:
        return float("inf")
    seconds = deadline - monotonic()
    if seconds <= 0:
        raise KnogginTimeoutError("Timed out waiting for the restore")
    return seconds


async def async_status_request(
    client: httpx.AsyncClient,
    op: Op[Any],
    headers: dict[str, str],
    timeout: float,
    *,
    check: Callable[[], None] | None = None,
) -> httpx.Response:
    # HTTPX's phase timeouts can renew on every read. Bound the full request, including the body.
    timer = asyncio.timeout(remaining(op.deadline))
    try:
        async with timer:
            if check is not None:
                await asyncio.to_thread(check)
                remaining(op.deadline)
            response = await client.request(
                op.method, op.path, params=op.params, json=op.json, headers=headers, timeout=timeout
            )
    except TimeoutError:
        if timer.expired():
            raise KnogginTimeoutError("Timed out waiting for the restore") from None
        raise
    remaining(op.deadline)
    return response


def sync_status_request(
    client: httpx.Client,
    connection: SyncWire,
    settings: Settings,
    op: Op[Any],
    headers: dict[str, str],
    timeout: float,
) -> httpx.Response:
    """Run a waited status read with cancellable I/O, even on a thread already running an event loop."""
    assert op.deadline is not None
    result: Future[httpx.Response] = Future()

    async def request() -> httpx.Response:
        remaining(op.deadline)
        connection.check(settings)
        if client.is_closed:
            raise RuntimeError("Cannot send a request, as the client has been closed.")
        async with connection.status_client(settings, client) as reader:
            return await async_status_request(reader, op, headers, timeout)

    def read() -> None:
        try:
            result.set_result(asyncio.run(request()))
        except BaseException as e:
            result.set_exception(e)

    # The worker owns and closes its client after cancellation. The caller need not wait
    # for loop shutdown, which can wait for an operating-system DNS lookup to finish.
    thread = threading.Thread(target=copy_context().run, args=(read,), daemon=True)
    thread.start()
    while not result.done():
        wait((result,), timeout=min(remaining(op.deadline), threading.TIMEOUT_MAX))
    remaining(op.deadline)
    return result.result()


def query(**values: Any) -> httpx.QueryParams:
    """Query parameters from camel-case names; None is left out, booleans are `true`/`false`, sequences repeat."""
    out: list[tuple[str, str | int | float | bool | None]] = []
    for name, value in values.items():
        if value is None:
            continue
        seq = cast(Sequence[object], value) if isinstance(value, list | tuple) else (value,)
        out.extend((name, ("true" if v else "false") if isinstance(v, bool) else str(v)) for v in seq)
    return httpx.QueryParams(out)


def body(**values: Any) -> dict[str, Any]:
    """A JSON body from camel-case names; None and empty tuples are left out, so the server's default applies."""
    return {k: list(v) if isinstance(v, tuple) else v for k, v in values.items() if v is not None and v != ()}  # pyright: ignore[reportUnknownArgumentType]


def headers(settings: Settings) -> dict[str, str]:
    """The headers of every request of a client. The namespace goes per request, so `with_options` can change it."""
    h = {"User-Agent": f"knoggin-python/{VERSION}", "Accept": "application/json"}
    if settings.api_key:
        h["Authorization"] = f"Bearer {settings.api_key}"
    return h


def request_headers(settings: Settings) -> dict[str, str]:
    return {"Knoggin-Namespace": settings.namespace} if settings.namespace else {}


def client_args(settings: Settings) -> dict[str, Any]:
    """The arguments of `httpx.Client` and `httpx.AsyncClient`, with the transport of `transport`."""
    return {
        "base_url": settings.base_url or "http://localhost",
        "headers": headers(settings),
        "timeout": settings.timeout,
        "follow_redirects": False,
    }


# The one seam between a client and the wire: `wire` and `async_wire`. Each client asks once,
# when it is made, for its transport and for the check it runs before each send. Inside
# `knoggin.testing.fake()` both come from the in-memory server; after `block_real_clients()`
# a client made outside it is refused. Only an HTTPS address of another host honours HTTPS_PROXY
# and the other proxy settings. Plain HTTP, loopback addresses and Unix sockets always connect directly.

# httpx's own default pool size, which a pool made here keeps.
_LIMITS: dict[str, Any] = {"max_connections": 100, "max_keepalive_connections": 20, "keepalive_expiry": 5.0}


def _direct(settings: Settings) -> bool:
    if settings.base_url is None:
        return True
    url = httpx.URL(settings.base_url)
    return url.scheme == "http" or is_loopback(url.host)


Handler = Callable[[httpx.Request], httpx.Response]
"""A test double: one in-memory server that answers every request a client sends."""

doubles: list[Handler] = []
"""The fakes open now, for the whole process (threads and async tasks alike, as a framework may make a
client on a worker thread); the last one serves the clients made while it is open."""
_blocked = False
BLOCKED = (
    "A real Knoggin client was made outside knoggin.testing.fake(), and block_real_clients() forbids that. "
    "Make the client inside the fake, or use the fake's own clients."
)


@dataclass(frozen=True)
class Wire(Generic[T]):
    """What a client is made with: its transport (None: httpx's own) and the check before each send."""

    transport: T | None
    check: Callable[[Settings], None]


@dataclass(frozen=True)
class SyncWire(Wire[httpx.BaseTransport]):
    """The sync sender and its per-read async client share the trust and proxy settings resolved here."""

    tls: SSLContext | None = None
    proxies: Mapping[str, str | None] = field(default_factory=dict[str, str | None])

    def _tcp_args(self, make_transport: type[httpx.HTTPTransport] | type[httpx.AsyncHTTPTransport]) -> dict[str, Any]:
        if self.tls is None:
            return {}
        return {
            "verify": self.tls,
            "trust_env": False,
            "mounts": {
                pattern: None if url is None else make_transport(verify=self.tls, proxy=url, trust_env=False)
                for pattern, url in self.proxies.items()
            },
        }

    def client(self, settings: Settings) -> httpx.Client:
        return httpx.Client(transport=self.transport, **client_args(settings), **self._tcp_args(httpx.HTTPTransport))

    def status_client(self, settings: Settings, sender: httpx.Client) -> httpx.AsyncClient:
        transport: httpx.AsyncBaseTransport | None = None
        if isinstance(self.transport, httpx.MockTransport):
            transport = self.transport
        elif settings.base_url is None:
            assert self.tls is not None
            transport = async_transport(settings, verify=self.tls)
        args = {**client_args(settings), "headers": sender.headers}
        return httpx.AsyncClient(
            transport=transport, cookies=sender.cookies.jar, **args, **self._tcp_args(httpx.AsyncHTTPTransport)
        )


def _no_check(settings: Settings) -> None:
    pass


def block() -> None:
    global _blocked
    _blocked = True


def _double() -> Handler | None:
    if doubles:
        return doubles[-1]
    if _blocked:
        raise ConfigurationError(BLOCKED)
    return None


def wire(settings: Settings) -> SyncWire:
    if (handler := _double()) is not None:
        return SyncWire(httpx.MockTransport(handler), _no_check)
    tls = httpx.create_ssl_context()
    if settings.base_url is None:
        return SyncWire(transport(settings, verify=tls), before_send, tls)
    proxies = {} if _direct(settings) else get_environment_proxies()
    return SyncWire(None, before_send, tls, proxies)


def async_wire(settings: Settings) -> Wire[httpx.AsyncBaseTransport]:
    if (handler := _double()) is not None:
        return Wire(httpx.MockTransport(handler), _no_check)
    return Wire(async_transport(settings), before_send)


def transport(settings: Settings, *, verify: SSLContext | bool = True) -> httpx.BaseTransport | None:
    if not _direct(settings):
        return None
    if settings.base_url is not None:
        return httpx.HTTPTransport(verify=verify)
    t = httpx.HTTPTransport(uds=str(settings.socket), verify=verify)
    if settings.socket_path is not None:
        # httpx takes no network backend, so its pool is made again with one.
        if type(t._pool) is not httpcore.ConnectionPool:
            raise ConfigurationError("socket_path does not work with this version of httpx")
        t._pool = httpcore.ConnectionPool(uds=str(settings.socket), network_backend=_PeerChecked(), **_LIMITS)
    return t


def async_transport(settings: Settings, *, verify: SSLContext | bool = True) -> httpx.AsyncBaseTransport | None:
    if not _direct(settings):
        return None
    if settings.base_url is not None:
        return httpx.AsyncHTTPTransport(verify=verify)
    t = httpx.AsyncHTTPTransport(uds=str(settings.socket), verify=verify)
    if settings.socket_path is not None:
        if type(t._pool) is not httpcore.AsyncConnectionPool:
            raise ConfigurationError("socket_path does not work with this version of httpx")
        t._pool = httpcore.AsyncConnectionPool(uds=str(settings.socket), network_backend=_AsyncPeerChecked(), **_LIMITS)
    return t


def proxy_error(e: ImportError | ValueError) -> ConfigurationError:
    """httpx refuses the proxy that the environment or the system names when it builds its client."""
    return ConfigurationError(f"The proxy settings cannot be used: {e}")


def check_peer(stream: httpcore.NetworkStream | httpcore.AsyncNetworkStream, path: str) -> None:
    """The process that accepted the connection runs as the socket's owner. Closes nothing: the caller does."""
    owner = check_key_socket(Path(path))
    if peer_uid(stream.get_extra_info("socket")) != owner:
        raise ConfigurationError(f"The process behind {path} does not run as the socket's owner")


class _PeerChecked(httpcore.NetworkBackend):
    """Unix sockets only, each checked for its peer right after it connects."""

    def __init__(self) -> None:
        self._inner = httpcore.SyncBackend()

    def connect_unix_socket(
        self, path: str, timeout: float | None = None, socket_options: Any = None
    ) -> httpcore.NetworkStream:
        stream = self._inner.connect_unix_socket(path, timeout, socket_options)
        try:
            check_peer(stream, path)
        except BaseException:
            stream.close()
            raise
        return stream

    def connect_tcp(self, *args: Any, **kwargs: Any) -> httpcore.NetworkStream:
        raise ConfigurationError("socket_path reaches Knoggin over its Unix socket only")

    def sleep(self, seconds: float) -> None:
        self._inner.sleep(seconds)


class _AsyncPeerChecked(httpcore.AsyncNetworkBackend):
    """`_PeerChecked` for `AsyncClient`, over `inner`: by default httpcore's own backend; the MCP client of
    the OpenAI Agents adapter passes httpcore2's, which has the same methods."""

    def __init__(self, inner: Any = None) -> None:
        # httpcore names AnyIOBackend at its top level through a fallback that type checkers read.
        self._inner = cast(httpcore.AsyncNetworkBackend, inner or httpcore.AnyIOBackend())

    async def connect_unix_socket(
        self, path: str, timeout: float | None = None, socket_options: Any = None
    ) -> httpcore.AsyncNetworkStream:
        stream = await self._inner.connect_unix_socket(path, timeout, socket_options)
        try:
            check_peer(stream, path)
        except BaseException:
            await stream.aclose()
            raise
        return stream

    async def connect_tcp(self, *args: Any, **kwargs: Any) -> httpcore.AsyncNetworkStream:
        raise ConfigurationError("socket_path reaches Knoggin over its Unix socket only")

    async def sleep(self, seconds: float) -> None:
        await self._inner.sleep(seconds)


def before_send(settings: Settings) -> None:
    if _blocked:
        # A real client made before block_real_clients(): it must not reach a real Knoggin either.
        raise ConfigurationError(BLOCKED)
    if settings.base_url is None:
        check_socket(settings)


def api_error(response: httpx.Response) -> KnogginError:
    """The error of an answer that is not a success."""
    err: dict[str, Any] = {}
    try:
        data = response.json()
        if isinstance(data, dict) and isinstance(data.get("error"), dict):  # pyright: ignore[reportUnknownMemberType]
            err = cast(dict[str, Any], data["error"])
    except ValueError:
        pass
    code = err.get("code") if isinstance(err.get("code"), str) else None
    message = str(err.get("message") or f"HTTP {response.status_code}")
    reason = err.get("reason") if isinstance(err.get("reason"), str) else None
    cls = REASON_CLASSES.get((code or "", reason or "")) or CODE_CLASSES.get(
        code or "", ServerError if response.status_code >= 500 else KnogginError
    )
    e = cls(
        message,
        code=code,
        field=err.get("field"),
        reason=reason,
        request_id=err.get("requestId") or response.headers.get("Knoggin-Request-Id"),
        status=response.status_code,
    )
    if isinstance(e, RateLimitedError):
        e.retry_after = retry_after(response)
    return e


def retry_after(response: httpx.Response) -> float | None:
    try:
        return max(0.0, float(response.headers["Retry-After"]))
    except (KeyError, ValueError):
        return None


def no_answer(e: httpx.TransportError, settings: Settings) -> KnogginError:
    if settings.base_url is None and isinstance(e, httpx.ConnectError):
        # The socket file is there, but nothing accepts on it.
        return ConfigurationError(NOT_RUNNING)
    if isinstance(e, httpx.TimeoutException):
        return KnogginTimeoutError(f"no answer in time: {type(e).__name__}")
    return KnogginConnectionError(f"no answer: {e}")


_expiry_warned = False


def note_expiry(response: httpx.Response) -> None:
    """Warn once per process when the server says the API key expires soon."""
    global _expiry_warned
    expires = response.headers.get("Knoggin-Key-Expires")
    if expires and not _expiry_warned:
        _expiry_warned = True
        warnings.warn(f"The Knoggin API key expires at {expires}. Rotate it before then.", stacklevel=4)


@dataclass
class Attempt:
    """The state of one call across its attempts."""

    op: Op[Any]
    max_retries: int
    number: int = 0
    last: KnogginError | None = None
    unanswered: bool = False
    """Whether an attempt got no answer, or a retryable error that a server may give after it started on the
    request (`unavailable`, `timeout`), so a write may have been applied."""

    def request_headers(self) -> dict[str, str]:
        h: dict[str, str] = {}
        if self.op.write:
            h["Idempotency-Key"] = self.op.idempotency_key
        return h

    def no_response(self, error: httpx.TransportError, settings: Settings) -> tuple[bool, float]:
        before_send = isinstance(
            error, httpx.ConnectError | httpx.ConnectTimeout | httpx.PoolTimeout | httpx.ProxyError
        )
        return self.outcome(None, no_answer(error, settings), before_send=before_send)

    def outcome(
        self, response: httpx.Response | None, error: KnogginError | None, *, before_send: bool = False
    ) -> tuple[bool, float]:
        """After one attempt: whether to try again, and how long to wait first."""
        if response is not None:
            note_expiry(response)
            error = api_error(response)
        assert error is not None
        self.last = error
        retryable = isinstance(error, KnogginConnectionError | KnogginTimeoutError) or error.code in RETRIED_CODES
        # A gateway can return a 5xx after the daemon accepted a write it cannot deduplicate.
        unstructured_server_error = response is not None and response.is_server_error and not error.code
        ambiguous = (retryable and error.code not in REFUSED_BEFORE_START) or (
            not self.op.retry_ambiguous and unstructured_server_error
        )
        self.unanswered |= ambiguous and (self.op.retry_ambiguous or not before_send)
        if not retryable or self.number >= self.max_retries or (self.unanswered and not self.op.retry_ambiguous):
            return False, 0.0
        self.number += 1
        wait = BACKOFF_START * 2 ** (self.number - 1) * random.uniform(0.5, 1.5)  # noqa: S311 - jitter, not a secret
        if response is not None and (after := retry_after(response)) is not None:
            wait = after
        return True, wait

    def failure(self) -> KnogginError:
        """The error to raise once no attempt is left.

        A write is unknown when any attempt went unanswered, even if a later one was refused for good: the
        earlier one may have been applied. The last error stays the cause.
        """
        last = self.last
        assert last is not None
        if self.op.write and self.unanswered:
            e = WriteOutcomeUnknown(
                f"The write may or may not have been applied: {last.message}",
                code=last.code,
                field=last.field,
                reason=last.reason,
                request_id=last.request_id,
                status=last.status,
            )
            e.__cause__ = last
            return e
        return last


def parse(op: Op[T], response: httpx.Response, namespace: str | None) -> T:
    """Reads a success. `namespace` is the one the call used when its arguments named none."""
    note_expiry(response)
    result = op.parse(response.json() if response.content else None)
    if isinstance(result, Recalled):
        # The namespace the recall asked for: its own argument, else the scope's or the client's default.
        update = {"namespace": result.namespace or namespace}
        if request_id := response.headers.get("Knoggin-Request-Id"):
            update["request_id"] = request_id
        return cast(T, result.model_copy(update=update))
    return result


def items(data: Mapping[str, Any]) -> list[Any]:
    return list(data["items"])
