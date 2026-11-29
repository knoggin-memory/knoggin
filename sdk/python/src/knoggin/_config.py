# SPDX-License-Identifier: Apache-2.0
"""Settings: constructor arguments win over environment variables. And the two rules checked before anything is sent."""

from __future__ import annotations

import ipaddress
import os
import socket
import stat
import struct
import sys
from dataclasses import dataclass, replace
from pathlib import Path

import httpx

from .errors import ConfigurationError

NOT_RUNNING = "Knoggin is not running. Start it with `knoggin start`."


@dataclass(frozen=True)
class Settings:
    base_url: str | None
    api_key: str | None
    namespace: str | None
    timeout: float
    max_retries: int
    home: Path
    socket_path: Path | None = None
    """The key-only local socket, when given. Without it and without `base_url`: the daemon's own socket."""
    require_scope: bool = False
    """A memory call that names no namespace, outside a scope and not for one end user, raises before sending."""

    @property
    def socket(self) -> Path:
        return self.socket_path or self.home / "run" / "daemon.sock"

    def __repr__(self) -> str:  # never print the key
        return f"Settings(base_url={self.base_url!r}, api_key={'set' if self.api_key else None}, namespace={self.namespace!r})"


class _Unset:
    """The default of an option of `with_options` that keeps its value."""


UNSET = _Unset()


def with_options(
    settings: Settings, namespace: str | _Unset | None, timeout: float | _Unset, max_retries: int | _Unset
) -> Settings:
    return replace(
        settings,
        namespace=settings.namespace if isinstance(namespace, _Unset) else namespace or None,
        timeout=settings.timeout if isinstance(timeout, _Unset) else timeout,
        max_retries=settings.max_retries if isinstance(max_retries, _Unset) else max_retries,
    )


def env_switch(name: str) -> bool:
    """An on/off environment variable: 1, true, yes, on; or 0, false, no, off, empty or unset. Anything
    else is a `ConfigurationError`, so a typo never turns a safety switch off."""
    value = os.environ.get(name, "").strip().lower()
    if value in ("1", "true", "yes", "on"):
        return True
    if value in ("", "0", "false", "no", "off"):
        return False
    raise ConfigurationError(f"{name} must be 1, true, yes or on, or 0, false, no or off")


def resolve(
    base_url: str | None,
    api_key: str | None,
    namespace: str | None,
    timeout: float,
    max_retries: int,
    socket_path: str | os.PathLike[str] | None = None,
    require_scope: bool = False,
) -> Settings:
    if socket_path is not None:
        if not api_key and not os.environ.get("KNOGGIN_API_KEY"):
            raise ConfigurationError("socket_path is the key-only local socket: it needs api_key or KNOGGIN_API_KEY")
        if base_url:
            raise ConfigurationError("Give base_url or socket_path, not both")
        if not Path(socket_path).is_absolute():
            raise ConfigurationError("socket_path must be an absolute path")
    else:
        base_url = base_url or os.environ.get("KNOGGIN_BASE_URL") or None
    settings = Settings(
        base_url=base_url.rstrip("/") if base_url else None,
        api_key=api_key or os.environ.get("KNOGGIN_API_KEY") or None,
        namespace=namespace or os.environ.get("KNOGGIN_NAMESPACE") or None,
        timeout=timeout,
        max_retries=max_retries,
        home=knoggin_home(),
        socket_path=Path(socket_path) if socket_path is not None else None,
        require_scope=require_scope or env_switch("KNOGGIN_REQUIRE_SCOPE"),
    )
    if settings.base_url is None:
        if sys.platform == "win32":
            raise ConfigurationError(
                "There is no local Knoggin daemon on Windows: give base_url or set KNOGGIN_BASE_URL."
            )
    else:
        check_url(settings.base_url, settings.api_key)
    return settings


def knoggin_home() -> Path:
    home = os.environ.get("KNOGGIN_HOME")
    return Path(home) if home else Path.home() / ".knoggin"


def is_loopback(host: str) -> bool:
    """`localhost`, an address in 127.0.0.0/8, or ::1, as written. The name is never resolved."""
    if host.lower() == "localhost":
        return True
    try:
        return ipaddress.ip_address(host.strip("[]")).is_loopback
    except ValueError:
        return False


def check_url(url: str, api_key: str | None) -> None:
    """A key never travels in the clear: plain http only to a loopback address."""
    try:
        parsed = httpx.URL(url)
    except httpx.InvalidURL as e:
        raise ConfigurationError(f"base_url is not a valid address: {e}") from None
    if parsed.scheme not in ("http", "https") or not parsed.host:
        raise ConfigurationError("base_url must be an http or https address")
    if api_key and parsed.scheme == "http" and not is_loopback(parsed.host):
        raise ConfigurationError(
            f"Refusing to send an API key over plain http to {parsed.host}: use https, or a loopback address"
        )


def check_socket(settings: Settings) -> None:
    """The local daemon: `<home>` and `<home>/run` must be this user's and not writable by others, and the socket must exist."""
    if settings.socket_path is not None:
        check_key_socket(settings.socket_path)
        return
    for path in (settings.home, settings.home / "run"):
        try:
            st = path.lstat()
        except FileNotFoundError:
            raise ConfigurationError(NOT_RUNNING) from None
        if not stat.S_ISDIR(st.st_mode) or st.st_uid != os.getuid() or st.st_mode & 0o022:
            raise ConfigurationError(f"{path} must be a folder of this user that group and others cannot write")
    if not settings.socket.exists():
        raise ConfigurationError(NOT_RUNNING)


def check_key_socket(path: Path) -> int:
    """The key-only local socket of another OS account. Returns its owner's user ID, which the peer must have.

    Every folder from `/` down to the socket's own is owned by root or by the socket's owner and is not
    writable by group or others, so nobody else can put another socket in its place. The path holds no
    link: give the real path. The file is a socket, and its owner owns its folder.
    """
    try:
        sock = path.lstat()
    except FileNotFoundError:
        raise ConfigurationError(f"No Knoggin socket at {path}") from None
    if not stat.S_ISSOCK(sock.st_mode):
        raise ConfigurationError(f"{path} is not a socket")
    for folder in reversed(path.parents):
        st = folder.lstat()
        if stat.S_ISLNK(st.st_mode):
            raise ConfigurationError(f"socket_path passes through the link {folder}: give the real path")
        if st.st_uid not in (0, sock.st_uid) or st.st_mode & 0o022:
            raise ConfigurationError(
                f"{folder} must be owned by root or by the socket's owner, and not writable by group or others"
            )
    if path.parent.lstat().st_uid != sock.st_uid:
        raise ConfigurationError(f"The socket {path} and its folder must have the same owner")
    return sock.st_uid


def peer_uid(sock: socket.socket) -> int:
    """The user ID of the process at the other end of a connected Unix socket."""
    if sys.platform == "linux":
        _, uid, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i")))
        return int(uid)
    if sys.platform == "darwin":
        # LOCAL_PEERCRED (1) at level SOL_LOCAL (0) gives a `struct xucred`: version (XUCRED_VERSION, 0),
        # then the user ID.
        version, uid = struct.unpack("Ii", sock.getsockopt(0, 1, struct.calcsize("Ii") + 4 + 16 * 4)[:8])
        if version != 0:
            raise ConfigurationError(f"Unknown peer credential layout (version {version})")
        return int(uid)
    raise ConfigurationError(f"socket_path is not supported on {sys.platform}")
