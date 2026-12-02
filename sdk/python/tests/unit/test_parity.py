# SPDX-License-Identifier: Apache-2.0
"""`Client` and `AsyncClient` have the same public names and the same signatures, and no httpx type in any of them."""

from __future__ import annotations

import inspect
from collections.abc import Callable
from typing import Any

import pytest

from knoggin import AsyncClient, Client

from .conftest import BASE

# The only names that differ: closing.
RENAMED = {"close": "aclose", "__enter__": "__aenter__", "__exit__": "__aexit__"}


# The names that are plain functions on both: they send nothing.
# Plain functions on both: they send nothing when called (`list` settles whose memory now, then pages).
SYNC_ON_BOTH = {
    ("client", "with_options"),
    ("client", "for_user"),
    ("client", "tools"),
    ("memories", "list"),
    ("tags", "list"),
}


def public(obj: object) -> dict[str, Any]:
    """The public names of `obj`: methods as the class holds them, so a signature has no bound `self` to drop."""
    return {n: getattr(type(obj), n, None) or getattr(obj, n) for n in dir(obj) if not n.startswith("_")}


def params(fn: Callable[..., Any]) -> list[tuple[str, Any, Any, str]]:
    return [(p.name, p.kind, p.default, str(p.annotation)) for p in inspect.signature(fn).parameters.values()]


PAIRS: list[tuple[Callable[[Any], Any], str]] = [
    (lambda c: c, "client"),
    (lambda c: c.memories, "memories"),
    (lambda c: c.namespaces, "namespaces"),
    (lambda c: c.tags, "tags"),
    (lambda c: c.snapshots, "snapshots"),
]


@pytest.mark.parametrize(("part", "name"), PAIRS, ids=[n for _, n in PAIRS])
def test_the_two_clients_have_the_same_names_and_signatures(part: Callable[[Any], Any], name: str) -> None:
    sync, async_ = public(part(Client(base_url=BASE))), public(part(AsyncClient(base_url=BASE)))
    assert {RENAMED.get(n, n) for n in sync} == set(async_), name
    assert sync, name
    for n, value in sync.items():
        other = async_[RENAMED.get(n, n)]
        if inspect.isfunction(value):
            assert params(value) == params(other), f"{name}.{n}"
            sends = inspect.iscoroutinefunction(other) or inspect.isasyncgenfunction(other)
            assert sends != ((name, n) in SYNC_ON_BOTH), f"{name}.{n}"
    assert params(Client) == params(AsyncClient)


def test_no_public_signature_names_httpx() -> None:
    seen = 0
    for cls in (Client, AsyncClient):
        client = cls(base_url=BASE)
        for part, _ in PAIRS:
            for n, value in public(part(client)).items():
                if inspect.isfunction(value):
                    seen += 1
                    assert "httpx" not in str(inspect.signature(value)), n
        assert "httpx" not in str(inspect.signature(cls))
    assert seen > 30
