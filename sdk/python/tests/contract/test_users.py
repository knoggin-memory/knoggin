# SPDX-License-Identifier: Apache-2.0
"""One namespace per end user, through `for_user`, on every target: what one user's client can reach."""

from __future__ import annotations

import uuid
from collections.abc import Iterator

import pytest

from knoggin import Client, NotFoundError, user_namespace

from .conftest import Target


@pytest.fixture
def base(target: Target) -> Iterator[Client]:
    c = target.client()
    yield c
    c.close()


def fresh() -> str:
    return f"ct-{uuid.uuid4().hex[:10]}"


def test_two_users_cannot_reach_each_other(base: Client) -> None:
    ana_id, bo_id = fresh(), fresh()
    ana, bo = base.for_user(ana_id), base.for_user(bo_id)
    try:
        # A new user reads as empty, before any save.
        assert len(bo.memories.recall("window seats")) == 0
        assert list(bo.memories.list()) == []
        # The first save creates the user's namespace.
        saved = ana.memories.store("Ana prefers window seats", tags=["travel"])
        assert saved.namespace == user_namespace(ana_id)
        assert user_namespace(ana_id) in {n.name for n in base.namespaces.list()}
        assert user_namespace(bo_id) not in {n.name for n in base.namespaces.list()}
        assert [m.id for m in ana.memories.list()] == [saved.id]
        # Bo has a namespace of his own too, so what follows is the namespace check, not a missing one.
        bo.memories.store("Bo prefers aisle seats")
        # The other user sees nothing of it, by query or by ID.
        assert saved.id not in bo.memories.recall("window seats").ids
        assert [m.summary for m in bo.memories.list()] == ["Bo prefers aisle seats"]
        assert list(bo.tags.list()) == []
        for call in (
            lambda: bo.memories.get(saved.id),
            lambda: bo.memories.supersede(saved.id, "Ana prefers aisle seats"),
            lambda: bo.memories.reinforce(saved.id),
            lambda: bo.memories.similar(saved.id),
        ):
            with pytest.raises(NotFoundError):
                call()
        assert not bo.memories.forget(saved.id).deleted
        assert [r.deleted for r in bo.memories.forget_many([saved.id]).results] == [False]
        # So it is all still there for its owner.
        assert ana.memories.get(saved.id).summary == "Ana prefers window seats"
    finally:
        base.forget_user(ana_id)
        base.forget_user(bo_id)


def test_a_user_context_carries_no_namespace_list(base: Client) -> None:
    ana_id = fresh()
    ana = base.for_user(ana_id)
    try:
        empty = ana.context()
        assert (empty.default_namespace, empty.memories, empty.namespaces) == (user_namespace(ana_id), [], [])
        saved = ana.memories.store("Ana is vegetarian")
        ctx = ana.context()
        assert ctx.namespaces == []
        assert [m.id for m in ctx.memories] == [saved.id]
        assert ctx.default_namespace == user_namespace(ana_id)
    finally:
        base.forget_user(ana_id)


def test_forget_user_removes_one_user_and_leaves_the_other(base: Client) -> None:
    ana_id, bo_id = fresh(), fresh()
    ana, bo = base.for_user(ana_id), base.for_user(bo_id)
    try:
        ana.memories.store("Ana's memory")
        kept = bo.memories.store("Bo's memory")
        gone = base.forget_user(ana_id)
        assert (gone.name, gone.deleted, gone.memories_deleted) == (user_namespace(ana_id), True, 1)
        assert list(ana.memories.list()) == []
        assert [m.id for m in bo.memories.list()] == [kept.id]
        again = base.forget_user(ana_id)
        assert (again.deleted, again.memories_deleted) == (False, 0)
    finally:
        base.forget_user(ana_id)
        base.forget_user(bo_id)
