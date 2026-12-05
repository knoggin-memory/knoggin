# SPDX-License-Identifier: Apache-2.0
"""One function per API call: each builds the request and says how to read the answer.

`Client` and `AsyncClient` expose these as their methods, so the two have the same signatures.
An argument left at None is not sent, so the server's default applies.
"""

from __future__ import annotations

from collections.abc import Sequence
from datetime import datetime
from typing import Any, Literal
from urllib.parse import quote

from ._config import UNSET, _Unset
from ._transport import Op, body, items, query
from .errors import ConfigurationError
from .models import (
    BatchResult,
    Context,
    ForgetManyResult,
    Forgotten,
    Memory,
    Moved,
    Namespace,
    NamespaceDeleted,
    NamespacePolicy,
    NamespaceStats,
    NewMemory,
    Recalled,
    Reinforced,
    Restore,
    ScopeRestore,
    Session,
    SimilarHit,
    Snapshot,
    SnapshotSet,
    StoredMemory,
)

Strings = Sequence[str]
SnapshotScope = Literal["account"] | None


def _seg(value: str) -> str:
    return quote(value, safe="")


def _time(value: datetime | None, name: str) -> str | None:
    if value is None:
        return None
    if value.tzinfo is None or value.utcoffset() is None:
        raise ValueError(f"{name} needs a time zone")
    return value.isoformat()


def _named(namespace: str | None) -> tuple[str, ...]:
    return (namespace,) if namespace else ()


def session() -> Op[Session]:
    """Reads the current connection's credential and store."""
    return Op("GET", "/v1/session", Session.model_validate, role="read", touches=False)


def snapshots_list() -> Op[list[Snapshot]]:
    """Lists this store's snapshots, newest first."""
    return Op(
        "GET", "/v1/snapshots", lambda data: [Snapshot.model_validate(item) for item in items(data)], touches=False
    )


def snapshot_create(
    name: str | None = None, note: str | None = None, *, keep: bool = False, scope: SnapshotScope = None
) -> Op[Snapshot | SnapshotSet]:
    """Captures a restore point, or starts a snapshot set for the account."""
    payload = body(name=name, note=note, keep=keep or None)
    if account_scope(scope):
        # The server does not deduplicate snapshot sets by idempotency key.
        return Op(
            "POST",
            "/v1/account/snapshots",
            SnapshotSet.model_validate,
            json=payload,
            write=True,
            touches=False,
            retry_ambiguous=False,
        )
    return Op("POST", "/v1/snapshots", Snapshot.model_validate, json=payload, write=True, touches=False)


def account_scope(scope: SnapshotScope) -> bool:
    if scope is None:
        return False
    if scope != "account":  # pyright: ignore[reportUnnecessaryComparison]
        raise ConfigurationError('scope must be "account" or None')
    return True


def _snapshot_patch(id: str, **values: Any) -> Op[Snapshot]:
    return Op("PATCH", f"/v1/snapshots/{_seg(id)}", Snapshot.model_validate, json=values, write=True, touches=False)


def snapshot_update(id: str, *, name: str | _Unset | None = UNSET, note: str | _Unset | None = UNSET) -> Op[Snapshot]:
    """Edits the name or note. Pass None to restore the default name or clear the note."""
    return _snapshot_patch(id, **{k: v for k, v in (("name", name), ("note", note)) if not isinstance(v, _Unset)})


def snapshot_keep(id: str) -> Op[Snapshot]:
    """Keeps a snapshot."""
    return _snapshot_patch(id, kept=True)


def snapshot_release(id: str) -> Op[Snapshot]:
    """Stops keeping a snapshot."""
    return _snapshot_patch(id, kept=False)


def snapshot_undelete(id: str) -> Op[Snapshot]:
    """Undoes a snapshot deletion within its undo window."""
    return _snapshot_patch(id, deleted=False)


def snapshot_delete(id: str) -> Op[None]:
    """Deletes a snapshot, with a 24-hour undo window."""
    return Op("DELETE", f"/v1/snapshots/{_seg(id)}", lambda _: None, write=True, touches=False)


def restore_start(id: str | None, *, at: datetime | None, dry_run: bool, undo_forgets: bool) -> Op[Restore]:
    return Op(
        "POST",
        "/v1/restore",
        Restore.model_validate,
        json=body(snapshot=id, at=_time(at, "at"), dryRun=dry_run or None, undoForgets=undo_forgets or None),
        write=not dry_run,
        touches=False,
    )


def restore_status() -> Op[Restore]:
    return Op("GET", "/v1/restore", Restore.model_validate, touches=False)


def restore_undo(id: str) -> Op[Restore]:
    return Op("POST", "/v1/restore/undo", Restore.model_validate, json={"restore": id}, write=True, touches=False)


def restore_cancel() -> Op[None]:
    """Cancels the store's restore if it is still in progress."""
    return Op("DELETE", "/v1/restore", lambda _: None, write=True, touches=False)


def scope_restore_start(
    id: str | None, *, at: datetime | None, undo_forgets: bool, preview: str | None = None
) -> Op[ScopeRestore]:
    return Op(
        "POST",
        "/v1/account/restores",
        ScopeRestore.model_validate,
        json=body(
            set=id,
            at=_time(at, "at"),
            dryRun=True if preview is None else None,
            preview=preview,
            undoForgets=undo_forgets or None,
        ),
        write=True,
        touches=False,
    )


def scope_restore_status(id: str, *, cursor: str | None = None) -> Op[ScopeRestore]:
    return Op(
        "GET", f"/v1/account/restores/{_seg(id)}", ScopeRestore.model_validate, query(cursor=cursor), touches=False
    )


def scope_latest_restore() -> Op[ScopeRestore | None]:
    def latest(data: dict[str, Any]) -> ScopeRestore | None:
        rows = data["restores"]
        return ScopeRestore.model_validate(rows[0]) if rows else None

    return Op("GET", "/v1/account/snapshots", latest, touches=False)


def scope_restore_undo(id: str) -> Op[ScopeRestore]:
    return Op("POST", f"/v1/account/restores/{_seg(id)}/undo", ScopeRestore.model_validate, write=True, touches=False)


def context(
    topic: str | None = None, *, namespace: str | None = None, limit: int | None = 10, namespaces: bool = True
) -> Op[Context]:
    """The start-of-session call: the namespaces, the newest memories (or a recall for `topic`) and the model's state.

    With `namespaces=False` the answer's namespace list is empty; a client for one end user always asks so.
    """
    return Op(
        "GET",
        "/v1/context",
        Context.model_validate,
        query(topic=topic, namespace=namespace, limit=limit, namespaces=None if namespaces else False),
        role="read",
        namespaces=_named(namespace),
        empty_op=_empty_context,
    )


def _empty_context(namespace: str) -> Op[Context]:
    """The context of a namespace that does not exist yet: the model's state from the default namespace, with
    no memories and no namespace list."""
    return Op(
        "GET",
        "/v1/context",
        lambda d: Context.model_validate({**d, "defaultNamespace": namespace, "memories": [], "namespaces": []}),
        query(namespace="default", limit=1, namespaces=False),
    )


def store(
    summary: str,
    *,
    full_text: str | None = None,
    namespace: str | None = None,
    tags: Strings = (),
    entities: Strings = (),
    topics: Strings = (),
    emotions: Strings = (),
    parent_id: str | None = None,
    check_duplicates: bool = False,
) -> Op[StoredMemory]:
    """Saves one memory."""
    return Op(
        "POST",
        "/v1/memories",
        StoredMemory.model_validate,
        json=body(
            summary=summary,
            fullText=full_text,
            namespace=namespace,
            tags=tuple(tags),
            entities=tuple(entities),
            topics=tuple(topics),
            emotions=tuple(emotions),
            parentId=parent_id,
            checkDuplicates=check_duplicates or None,
        ),
        write=True,
        role="save",
        namespaces=_named(namespace),
    )


def store_many(items: Sequence[NewMemory]) -> Op[BatchResult]:
    """Saves 1 to 100 memories in one call. Each item succeeds or fails on its own."""
    memories = [m.model_dump(mode="json", by_alias=True, exclude_none=True) for m in items]
    return Op(
        "POST",
        "/v1/memories/batch",
        BatchResult.model_validate,
        json={"memories": memories},
        write=True,
        role="save",
        namespaces=tuple(m.namespace for m in items if m.namespace),
    )


def supersede(
    id: str,
    summary: str,
    *,
    namespace: str | None = None,
    full_text: str | None = None,
    tags: Strings = (),
    entities: Strings = (),
    topics: Strings = (),
    emotions: Strings = (),
    check_duplicates: bool = False,
) -> Op[StoredMemory]:
    """Saves a corrected memory that replaces `id` in recall. With `namespace`, `id` must be in it."""
    return Op(
        "POST",
        f"/v1/memories/{_seg(id)}/supersede",
        StoredMemory.model_validate,
        json=body(
            summary=summary,
            fullText=full_text,
            tags=tuple(tags),
            entities=tuple(entities),
            topics=tuple(topics),
            emotions=tuple(emotions),
            checkDuplicates=check_duplicates or None,
            namespace=namespace,
        ),
        write=True,
        role="check",
        namespaces=_named(namespace),
        check_in="json",
    )


def recall(
    query: str,
    *,
    namespace: str | None = None,
    limit: int | None = 25,
    full_text_count: int | None = None,
    tags: Strings = (),
    entities: Strings = (),
    topics: Strings = (),
    emotions: Strings = (),
    min_strength: float | None = None,
    depth: int | None = 0,
    time_range: tuple[datetime, datetime] | None = None,
    detail: Literal["compact", "full"] = "compact",
    record_access: bool | None = None,
) -> Op[Recalled]:
    """Finds memories by meaning. `time_range` is a pair of time-zone-aware datetimes (start, end)."""
    start = end = None
    if time_range is not None:
        if time_range[0] is None or time_range[1] is None:  # pyright: ignore[reportUnnecessaryComparison]
            raise ValueError("time_range needs both a start and an end")
        start, end = _time(time_range[0], "time_range start"), _time(time_range[1], "time_range end")
    return Op(
        "POST",
        "/v1/recall",
        lambda d: Recalled.model_validate({**d, "query": query, "namespace": namespace}),
        role="read",
        namespaces=_named(namespace),
        empty=lambda ns: Recalled(query=query, namespace=ns),
        json=body(
            query=query,
            namespace=namespace,
            limit=limit,
            fullTextCount=full_text_count,
            tags=tuple(tags),
            entities=tuple(entities),
            topics=tuple(topics),
            emotions=tuple(emotions),
            minStrength=min_strength,
            depth=depth,
            timeRangeStart=start,
            timeRangeEnd=end,
            detail=detail,
            recordAccess=record_access,
        ),
    )


def get(
    id: str, *, namespace: str | None = None, record_access: bool | None = None, include_history: bool = False
) -> Op[Memory]:
    """One memory with its full text. With `namespace`, it must be in it."""
    return Op(
        "GET",
        f"/v1/memories/{_seg(id)}",
        Memory.model_validate,
        query(namespace=namespace, recordAccess=record_access, includeHistory=include_history or None),
        role="check",
        namespaces=_named(namespace),
        check_in="params",
    )


def list_page(
    *,
    namespace: str | None = None,
    tags: Strings = (),
    phase: Literal["full", "summary", "ghost"] | None = None,
    created_after: datetime | None = None,
    created_before: datetime | None = None,
    include_full_text: bool = False,
    limit: int | None = 50,
    cursor: str | None = None,
) -> Op[tuple[list[Memory], str | None]]:
    """One page of `GET /v1/memories`, newest first; `memories.list` follows the cursors."""
    return Op(
        "GET",
        "/v1/memories",
        lambda d: ([Memory.model_validate(m) for m in items(d)], d.get("nextCursor")),
        query(
            namespace=namespace,
            tag=tuple(tags),
            phase=phase,
            createdAfter=_time(created_after, "created_after"),
            createdBefore=_time(created_before, "created_before"),
            includeFullText=include_full_text or None,
            limit=limit,
            cursor=cursor,
        ),
        role="read",
        namespaces=_named(namespace),
        empty=lambda ns: ([], None),
    )


def reinforce(id: str, quality: int = 3, *, namespace: str | None = None) -> Op[Reinforced]:
    """Strengthens a memory: quality 1 (forgot) to 4 (easy). With `namespace`, it must be in it."""
    return Op(
        "POST",
        f"/v1/memories/{_seg(id)}/reinforce",
        Reinforced.model_validate,
        json=body(quality=quality, namespace=namespace),
        write=True,
        role="check",
        namespaces=_named(namespace),
        check_in="json",
    )


def forget(id: str, *, namespace: str | None = None) -> Op[Forgotten]:
    """Erases one memory from the live store. `deleted` is False when there was no such memory, or with
    `namespace`, none in it."""
    return Op(
        "DELETE",
        f"/v1/memories/{_seg(id)}",
        Forgotten.model_validate,
        query(namespace=namespace),
        write=True,
        role="check",
        namespaces=_named(namespace),
        check_in="params",
    )


def forget_many(ids: Strings, *, namespace: str | None = None, dry_run: bool = False) -> Op[ForgetManyResult]:
    """Erases 1 to 100 memories. A dry run removes nothing and reports which IDs exist. With `namespace`,
    an ID outside it counts as unknown."""
    return Op(
        "POST",
        "/v1/memories/forget",
        ForgetManyResult.model_validate,
        json=body(ids=tuple(ids), namespace=namespace, dryRun=dry_run or None),
        write=True,
        role="check",
        namespaces=_named(namespace),
        check_in="json",
    )


def move(ids: Strings, destination_namespace: str, *, source_namespace: str | None = None) -> Op[Moved]:
    """Moves 1 to 100 memories to another namespace."""
    return Op(
        "POST",
        "/v1/memories/move",
        Moved.model_validate,
        json=body(ids=tuple(ids), destinationNamespace=destination_namespace, sourceNamespace=source_namespace),
        write=True,
        # Without a source it reaches memories of any namespace.
        namespaces=(source_namespace,) if source_namespace else (),
    )


def similar(
    id: str, *, namespace: str | None = None, limit: int | None = 10, min_score: float | None = None
) -> Op[list[SimilarHit]]:
    """The memories closest in meaning to `id`, without their full text. With `namespace`, `id` must be in it,
    and the hits are from it."""
    return Op(
        "POST",
        f"/v1/memories/{_seg(id)}/similar",
        lambda d: [SimilarHit.model_validate(h) for h in items(d)],
        json=body(namespace=namespace, limit=limit, minScore=min_score),
        role="check",
        namespaces=_named(namespace),
        check_in="json",
    )


def namespaces_list() -> Op[list[Namespace]]:
    """Every namespace of the store, by name."""
    return Op("GET", "/v1/namespaces", lambda d: [Namespace.model_validate(n) for n in items(d)], touches=False)


def namespaces_create(
    name: str, *, initial_stability: float | None = None, decay_rate_multiplier: float | None = None
) -> Op[Namespace]:
    """Creates a namespace."""
    return Op(
        "POST",
        "/v1/namespaces",
        Namespace.model_validate,
        json=body(name=name, initialStability=initial_stability, decayRateMultiplier=decay_rate_multiplier),
        write=True,
        touches=False,
    )


def namespaces_stats(name: str) -> Op[NamespaceStats]:
    """Counts, strength and sizes of one namespace."""
    return Op("GET", f"/v1/namespaces/{_seg(name)}/stats", NamespaceStats.model_validate, namespaces=(name,))


def namespaces_update_policy(name: str, policy: NamespacePolicy, *, dry_run: bool = False) -> Op[Namespace]:
    """Replaces a namespace's decay policy. A dry run changes nothing and reports `would_change`."""
    return Op(
        "PUT",
        f"/v1/namespaces/{_seg(name)}/policy",
        Namespace.model_validate,
        query(dryRun=dry_run or None),
        json=policy.model_dump(mode="json", by_alias=True),
        write=True,
        namespaces=(name,),
    )


def namespaces_delete(name: str, *, force: bool = False, dry_run: bool = False) -> Op[NamespaceDeleted]:
    """Deletes a namespace; one that holds memories needs `force`."""
    return Op(
        "DELETE",
        f"/v1/namespaces/{_seg(name)}",
        NamespaceDeleted.model_validate,
        query(force=force or None, dryRun=dry_run or None),
        write=True,
        namespaces=(name,),
    )


def tags_page(*, namespace: str | None = None, prefix: str | None = None, cursor: str | None = None) -> Op[Any]:
    """One page of `GET /v1/tags`; `tags.list` follows the cursors."""
    return Op(
        "GET",
        "/v1/tags",
        lambda d: d,
        query(namespace=namespace, prefix=prefix, limit=200, cursor=cursor),
        role="read",
        namespaces=_named(namespace),
        empty=lambda ns: {"items": [], "nextCursor": None},
    )
