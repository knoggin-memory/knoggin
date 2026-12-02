# SPDX-License-Identifier: Apache-2.0
"""Scripted HTTP and HTTPS replies on a local socket."""

from __future__ import annotations

import json
import threading
import time
from collections.abc import Callable, Generator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from ssl import SSLContext
from typing import Any

Reply = Callable[[BaseHTTPRequestHandler, bytes], None]
Route = tuple[str, str]


@contextmanager
def loopback(replies: dict[Route, list[Reply]], *, tls: SSLContext | None = None) -> Generator[tuple[str, list[Route]]]:
    seen: list[Route] = []

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def dispatch(self) -> None:
            route = self.command, self.path
            seen.append(route)
            body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            if queue := replies.get(route):
                queue.pop(0)(self, body)
            else:
                self.send_error(500, "Unexpected request")

        do_GET = do_POST = do_DELETE = do_CONNECT = dispatch

        def log_message(self, format: str, *args: Any) -> None:
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        scheme = "http"
        if tls is not None:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
            scheme = "https"
        serving = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
        serving.start()
        try:
            yield f"{scheme}://127.0.0.1:{server.server_port}", seen
        finally:
            server.shutdown()
            serving.join()


def reply(
    data: dict[str, Any],
    *,
    status: int = 200,
    retry_after: str | None = None,
    closed: threading.Event | None = None,
) -> Reply:
    payload = json.dumps(data).encode()

    def send(h: BaseHTTPRequestHandler, _: bytes) -> None:
        chunks = 40 if closed is not None else 0
        h.send_response(status)
        h.send_header("Content-Length", str(len(payload) + chunks))
        h.send_header("Content-Type", "application/json")
        if closed is not None:
            h.send_header("Connection", "close")
            h.close_connection = True
        if retry_after is not None:
            h.send_header("Retry-After", retry_after)
        h.end_headers()
        h.wfile.write(payload)
        if closed is not None:
            try:
                for _chunk in range(chunks):
                    time.sleep(0.05)
                    h.wfile.write(b" ")
            except (BrokenPipeError, ConnectionResetError):
                closed.set()

    return send
