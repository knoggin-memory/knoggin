# SPDX-License-Identifier: Apache-2.0
"""An in-memory Knoggin for tests: the REST routes the SDK calls, answered from dicts.

It is written from the public API (`docs/openapi.json`, the docs, and what a server answers), not from
the server's source. It keeps what a client can see: the shapes, the codes, the documented limits,
namespaces that match whatever the letter case, idempotent writes, the namespace check of by-ID calls,
read-only keys, the list's pages and the export file format. Restore points hold copies of the fake's
store and restores finish immediately. Recall and `similar` rank by shared words. Every memory stays
`full` and nothing fades.
"""

from __future__ import annotations

import json
import re
import threading
import uuid
from collections.abc import Callable
from copy import deepcopy
from datetime import UTC, datetime, timedelta
from typing import Any, cast

import httpx

Json = dict[str, Any]
_StoreImage = tuple[dict[str, Json], dict[str, Json], list[Json]]
WOULD_UNDO_FORGET = "would_undo_forget"

DEFAULT_POLICY: Json = {
    "initialStability": 3.7145,
    "defaultDifficulty": 5.0,
    "phaseThresholds": {"fullToSummary": 0.7, "summaryToGhost": 0.3, "ghostToDelete": 0.05},
    "permastoreThreshold": 1500.0,
    "decayRateMultiplier": None,
}
STATUS = {
    "invalid_argument": 400,
    "unauthenticated": 401,
    "permission_denied": 403,
    "not_found": 404,
    "already_exists": 409,
    "conflict": 409,
    "idempotency_conflict": 409,
    "namespace_not_empty": 409,
    "store_deleting": 410,
    "payload_too_large": 413,
    "store_locked": 423,
    "rate_limited": 429,
    "internal": 500,
    "unavailable": 503,
    "upgrading": 503,
    "timeout": 504,
    "resource_exhausted": 507,
}
NAME = re.compile(r"[A-Za-z0-9_-]{1,64}")
TAG = re.compile(r"[a-z0-9][a-z0-9/_.:-]{0,127}")
WORD = re.compile(r"[a-z0-9]+")
MEMORY_ID = r"(?P<id>[^/]+)"
NAMESPACE = r"(?P<name>[^/]+)"
EXPORT_FORMAT = "knoggin-export"
LABELS = {"tags": 64, "entities": 32, "topics": 32, "emotions": 32}
LABEL_BYTES = {"entities": 121, "topics": 122, "emotions": 120}  # each 128 bytes less its label prefix
FULL_TEXT_BYTES = 65536


class Refused(Exception):
    """One error answer."""

    def __init__(
        self,
        code: str,
        message: str,
        *,
        field: str | None = None,
        reason: str | None = None,
        retry_after: int | None = None,
    ) -> None:
        super().__init__(message)
        self.code, self.message, self.field, self.reason, self.retry_after = code, message, field, reason, retry_after


def invalid(message: str, field: str) -> Refused:
    return Refused("invalid_argument", message, field=field)


def now() -> str:
    return datetime.now(UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def words(*texts: str | None) -> set[str]:
    return {w for t in texts if t for w in WORD.findall(t.lower())}


def parse_time(value: str) -> datetime:
    t = datetime.fromisoformat(value.replace("Z", "+00:00"))
    return t if t.tzinfo else t.replace(tzinfo=UTC)


def as_list(value: object) -> list[Any] | None:
    """`value` when it is a JSON array, else None."""
    return cast("list[Any]", value) if isinstance(value, list) else None  # type: ignore[redundant-cast]


def check_id(value: object, field: str) -> str:
    try:
        return str(uuid.UUID(str(value)))
    except ValueError:
        raise invalid(f"{field} must be a UUID", field) from None


def check_int(value: object, field: str, low: int, high: int, default: int) -> int:
    if value is None:
        return default
    try:
        number = int(cast(Any, value))
    except (TypeError, ValueError):
        raise invalid(f"{field} must be a whole number", field) from None
    if not low <= number <= high:
        raise invalid(f"{field} must be between {low} and {high}", field)
    return number


def check_created_at(value: object) -> None:
    """A `createdAt` a client gives lies between 1970-01-01 and one day from now. A time that is not one,
    or before 1970, is refused as the body, the way a server's parser refuses it."""
    try:
        at = parse_time(str(value))
    except ValueError:
        raise invalid("not an RFC 3339 time", "body") from None
    if at < datetime(1970, 1, 1, tzinfo=UTC):
        raise invalid("time is outside 1970-01-01 to 9999-12-31", "body")
    if at > datetime.now(UTC) + timedelta(days=1):
        raise invalid("createdAt must be between 1970-01-01 and one day from now", "createdAt")


def check_policy(policy: Json) -> Json:
    """The documented ranges of a decay policy."""

    def number(field: str) -> float:
        value = policy.get(field)
        if not isinstance(value, int | float) or isinstance(value, bool):
            raise invalid(f"{field} must be a number", field)
        return float(value)

    if not 0.01 <= number("initialStability") <= 36500:
        raise invalid("initialStability must be 0.01 to 36,500 days", "initialStability")
    if not 1 <= number("defaultDifficulty") <= 10:
        raise invalid("defaultDifficulty must be 1 to 10", "defaultDifficulty")
    if not number("permastoreThreshold") > 0:
        raise invalid("permastoreThreshold must be greater than 0", "permastoreThreshold")
    multiplier = policy.get("decayRateMultiplier")
    if multiplier is not None and (not isinstance(multiplier, int | float) or multiplier < 0):
        raise invalid("decayRateMultiplier must be at least 0", "decayRateMultiplier")
    phases = policy.get("phaseThresholds")
    keys = ("ghostToDelete", "summaryToGhost", "fullToSummary")
    if not isinstance(phases, dict) or not all(isinstance(cast(Json, phases).get(k), int | float) for k in keys):
        raise invalid("phaseThresholds needs fullToSummary, summaryToGhost and ghostToDelete", "phaseThresholds")
    g, s, f = (float(cast(Json, phases)[k]) for k in keys)
    if not 0 < g < s < f < 1:
        raise invalid(
            "phaseThresholds must hold 0 < ghostToDelete < summaryToGhost < fullToSummary < 1", "phaseThresholds"
        )
    return policy


def check_labels(item: Json) -> Json:
    """Tags, entities, topics and emotions within the documented limits; tags lower-cased."""
    out: Json = {}
    for field, most in LABELS.items():
        values = as_list(item.get(field) or [])
        if values is None or len(values) > most:
            raise invalid(f"{field} must be a list of at most {most}", field)
        clean: list[str] = []
        for i, value in enumerate(values):
            if not isinstance(value, str) or not value:
                raise invalid(f"{field}[{i}] must not be empty", field)
            if field == "tags":
                value = value.lower()
                if not TAG.fullmatch(value):
                    raise invalid(f"tags[{i}] is invalid: 1 to 128 bytes of a-z 0-9 / _ . : -", field)
            elif len(value.encode()) > LABEL_BYTES[field]:
                raise invalid(f"{field}[{i}] exceeds {LABEL_BYTES[field]} bytes", field)
            clean.append(value)
        out[field] = clean
    return out


class FakeServer:
    """The state and the routes. `handle` answers one request; it is safe to call from several threads."""

    def __init__(self, *, read_only: bool = False) -> None:
        self.read_only = read_only
        self.store_id = str(uuid.uuid4())
        self.user_id = str(uuid.uuid4())
        self.expiry = (datetime.now(UTC) + timedelta(days=30)).isoformat()
        self.lock = threading.Lock()
        self.namespaces: dict[str, Json] = {}  # by lower-cased name
        self.memories: dict[str, Json] = {}  # the Memory shape, plus "_seq" and "_history"
        self.edges: list[Json] = []  # the export file's edge lines
        self.replies: dict[str, tuple[bytes, httpx.Response]] = {}  # idempotency key -> request, answer
        self.failures: list[Refused] = []
        self.snapshots: dict[str, tuple[Json, _StoreImage]] = {}
        self.key_snapshots: set[str] = set()
        self.snapshot_sets: dict[str, tuple[Json, str]] = {}
        self.scope_restores: dict[str, tuple[Json, str | None]] = {}
        self.last_restore: Json | None = None
        self.forgotten: set[str] = set()
        self.snapshot_seq = 0
        self.seq = 0
        self.on_store: list[Callable[[Json], None]] = []
        self.on_recall: list[Callable[[Json, str, str], None]] = []
        self.add_namespace("default")
        self.routes: list[tuple[str, re.Pattern[str], Callable[..., Any], bool]] = [
            ("GET", re.compile("/v1/session"), self.session, False),
            ("GET", re.compile("/v1/snapshots"), self.snapshots_list, False),
            ("POST", re.compile("/v1/snapshots"), self.snapshot_create, True),
            ("PATCH", re.compile(f"/v1/snapshots/{MEMORY_ID}"), self.snapshot_update, True),
            ("DELETE", re.compile(f"/v1/snapshots/{MEMORY_ID}"), self.snapshot_delete, True),
            ("GET", re.compile("/v1/restore"), self.restore_status, False),
            ("POST", re.compile("/v1/restore"), self.restore_start, True),
            ("POST", re.compile("/v1/restore/undo"), self.restore_undo, True),
            ("DELETE", re.compile("/v1/restore"), self.restore_cancel, True),
            ("GET", re.compile("/v1/account/snapshots"), self.account_list, False),
            ("POST", re.compile("/v1/account/snapshots"), self.account_create, True),
            ("POST", re.compile("/v1/account/restores"), self.account_restore, True),
            ("GET", re.compile(f"/v1/account/restores/{MEMORY_ID}"), self.account_status, False),
            ("POST", re.compile(f"/v1/account/restores/{MEMORY_ID}/undo"), self.account_undo, True),
            ("GET", re.compile("/v1/context"), self.context, False),
            ("POST", re.compile("/v1/memories"), self.store, True),
            ("POST", re.compile("/v1/memories/batch"), self.store_many, True),
            ("POST", re.compile("/v1/memories/forget"), self.forget_many, True),
            ("POST", re.compile("/v1/memories/move"), self.move, True),
            ("GET", re.compile("/v1/memories"), self.list_memories, False),
            ("GET", re.compile(f"/v1/memories/{MEMORY_ID}"), self.get, False),
            ("DELETE", re.compile(f"/v1/memories/{MEMORY_ID}"), self.forget, True),
            ("POST", re.compile(f"/v1/memories/{MEMORY_ID}/supersede"), self.supersede, True),
            ("POST", re.compile(f"/v1/memories/{MEMORY_ID}/reinforce"), self.reinforce, True),
            ("POST", re.compile(f"/v1/memories/{MEMORY_ID}/similar"), self.similar, False),
            ("POST", re.compile("/v1/recall"), self.recall, False),
            ("GET", re.compile("/v1/namespaces"), self.namespaces_list, False),
            ("POST", re.compile("/v1/namespaces"), self.namespaces_create, True),
            ("GET", re.compile(f"/v1/namespaces/{NAMESPACE}/stats"), self.namespaces_stats, False),
            ("PUT", re.compile(f"/v1/namespaces/{NAMESPACE}/policy"), self.namespaces_policy, True),
            ("DELETE", re.compile(f"/v1/namespaces/{NAMESPACE}"), self.namespaces_delete, True),
            ("GET", re.compile("/v1/tags"), self.tags, False),
            ("GET", re.compile("/v1/export"), self.export, False),
            ("POST", re.compile("/v1/import"), self.import_, True),
        ]

    # --- The wire -----------------------------------------------------------------------------------

    def handle(self, request: httpx.Request) -> httpx.Response:
        request_id = str(uuid.uuid4())
        headers = {"Knoggin-Request-Id": request_id}
        try:
            with self.lock:
                if self.failures:
                    raise self.failures.pop(0)
                try:
                    return self.route(request, headers)
                except (KeyError, TypeError, ValueError, AttributeError) as e:
                    # Input of a shape the routes do not expect: refused like any bad request.
                    raise invalid(f"The request is not valid: {e}", "body") from None
        except Refused as e:
            if e.retry_after is not None:
                headers["Retry-After"] = str(e.retry_after)
            err: Json = {"code": e.code, "message": e.message, "requestId": request_id}
            if e.field:
                err["field"] = e.field
            if e.reason:
                err["reason"] = e.reason
            return httpx.Response(STATUS[e.code], json={"error": err}, headers=headers)

    def route(self, request: httpx.Request, headers: dict[str, str]) -> httpx.Response:
        path = request.url.path
        for method, pattern, handler, write in self.routes:
            m = pattern.fullmatch(path)
            if m is None or method != request.method:
                continue
            if write and self.read_only:
                raise Refused("permission_denied", "This key can only read")
            key = request.headers.get("Idempotency-Key") if write else None
            # The namespace as the request names it: a server compares the key's request as sent.
            namespace = request.headers.get("Knoggin-Namespace") or "default"
            fingerprint = b"\n".join(
                [request.method.encode(), path.encode(), request.url.query, namespace.encode(), request.content]
            )
            if key and key in self.replies:
                sent, answer = self.replies[key]
                if sent != fingerprint:
                    raise Refused("idempotency_conflict", "The idempotency key was used with a different request")
                return answer
            status, body = handler(Request(request), *m.groups())
            if status == 204:
                answer = httpx.Response(status, headers=headers)
            elif isinstance(body, bytes):
                answer = httpx.Response(
                    status, content=body, headers={**headers, "Content-Type": "application/x-ndjson"}
                )
            else:
                answer = httpx.Response(status, json=body, headers=headers)
            if key:
                self.replies[key] = (fingerprint, answer)
            return answer
        raise Refused("not_found", f"No route {request.method} {path}")

    # --- Shared rules ---------------------------------------------------------------------------------

    def add_namespace(self, name: str, policy: Json | None = None, created_at: str | None = None) -> Json:
        ns = {"name": name, "createdAt": created_at or now(), "policy": {**DEFAULT_POLICY, **(policy or {})}}
        self.namespaces[name.lower()] = ns
        return ns

    def namespace(self, name: str) -> Json:
        ns = self.namespaces.get(name.lower())
        if ns is None:
            raise Refused("not_found", f"No namespace {name}", field="namespace")
        return ns

    def live(self, namespace: str | None = None) -> list[Json]:
        """The memories of a namespace (any letter case), or of all, newest first."""
        found = [m for m in self.memories.values() if namespace is None or m["namespace"].lower() == namespace.lower()]
        return sorted(found, key=lambda m: m["_seq"], reverse=True)

    def superseded(self, memory_id: str) -> bool:
        return any(e["target"] == memory_id and e["edgeType"] == "supersedes" for e in self.edges)

    def link(self, source: str, target: str, kind: str) -> None:
        self.edges.append(
            {
                "source": source,
                "target": target,
                "edgeType": kind,
                "weight": 1.0,
                "autoCreated": False,
                "createdAt": now(),
            }
        )

    def memory(self, memory_id: str, namespace: str | None = None) -> Json:
        m = self.memories.get(check_id(memory_id, "id"))
        if m is None or (namespace is not None and m["namespace"].lower() != namespace.lower()):
            raise Refused("not_found", "No such memory")
        return m

    def remove(self, memory_id: str) -> None:
        del self.memories[memory_id]
        self.edges = [e for e in self.edges if memory_id not in (e["source"], e["target"])]

    # --- Sessions and snapshots -----------------------------------------------------------------------

    def session(self, r: Request) -> tuple[int, Json]:
        permissions = ["memory:read"] if self.read_only else ["memory:read", "memory:write"]
        credential: Json = {"kind": "local", "permissions": permissions, "storeId": None}
        if r.has_key or self.read_only:
            credential.update(kind="api_key", storeId=self.store_id, expiresAt=self.expiry, app=None, makerLeft=False)
        return 200, {"mode": "local", "credential": credential, "personalStoreId": self.store_id}

    def snapshots_list(self, r: Request) -> tuple[int, Json]:
        return 200, {"items": [row for row, _ in reversed(self.snapshots.values())]}

    def _image(self) -> _StoreImage:
        return deepcopy((self.namespaces, self.memories, self.edges))

    def _capture(self, kind: str, body: Json, *, by_key: bool = False) -> Json:
        image = self._image()
        latest = next(reversed(self.snapshots.values()), None)
        if latest is not None and latest[1] == image:
            previous = latest[0]
            if kind == "manual" and previous["kind"] == "manual":
                if body.get("keep"):
                    self._keep(previous, True)
                return {**previous, "created": False}
        self.snapshot_seq += 1
        point_id = f"0000000001-{self.snapshot_seq:010d}"
        taken = now()
        size = len(json.dumps(image).encode())
        row: Json = {
            "id": point_id,
            "storeId": self.store_id,
            "name": body.get("name") or f"Snapshot {taken}",
            "nameIsDefault": not body.get("name"),
            "note": body.get("note"),
            "kind": kind,
            "takenAt": taken,
            "restoreBytes": size,
            "kept": False,
            "canReleaseKeep": False,
            "releaseRemoves": False,
            "setIds": [],
            "stays": "latest",
            "holdsForgotten": False,
            "retainedBecause": [],
            "storage": {"kind": "full", "sizeBytes": size},
        }
        if body.get("keep"):
            self._keep(row, True)
        if kind == "manual":
            manual = [s for s, _ in self.snapshots.values() if s["kind"] == "manual" and not s["kept"]]
            key_made = [s for s in manual if s["id"] in self.key_snapshots]
            if by_key and len(key_made) >= 5:
                oldest = key_made[0]
                oldest["kind"] = "automatic"
                self.key_snapshots.remove(oldest["id"])
            elif len(manual) >= 20:
                raise Refused(
                    "resource_exhausted", "This store already has 20 manual snapshots.", reason="snapshot_limit"
                )
            if by_key:
                self.key_snapshots.add(point_id)
            row.update(markedAt=taken, createdBy={"kind": "key" if by_key else "local"})
        self.snapshots[point_id] = row, image
        return {**row, "created": True}

    def _point(self, id: str) -> Json:
        if id not in self.snapshots:
            raise Refused("not_found", "No such snapshot")
        return self.snapshots[id][0]

    def _may_manage(self, r: Request) -> None:
        if r.has_key or self.read_only:
            raise Refused("permission_denied", "This credential cannot change snapshots or restore.")

    def _keep(self, row: Json, kept: bool) -> None:
        if kept and not row["kept"] and sum(s["kept"] for s, _ in self.snapshots.values()) >= 10:
            raise Refused("resource_exhausted", "This store already keeps 10 snapshots.", reason="snapshot_limit")
        row.update(
            kept=kept,
            canReleaseKeep=kept,
            keptAt=now() if kept else None,
            keptBy={"kind": "local"} if kept else None,
            stays="kept" if kept else "latest",
        )

    def snapshot_create(self, r: Request) -> tuple[int, Json]:
        body = r.json()
        if body.get("keep"):
            self._may_manage(r)
        row = self._capture("manual", body, by_key=r.has_key)
        return (201 if row["created"] else 200), row

    def snapshot_update(self, r: Request, id: str) -> tuple[int, Json]:
        self._may_manage(r)
        row, body = self._point(id), r.json()
        if "name" in body:
            row.update(name=body["name"] or f"Snapshot {row['takenAt']}", nameIsDefault=body["name"] is None)
        if "note" in body:
            row["note"] = body["note"]
        if body.get("deleted") is False and row.get("removeBecause") == "deleted":
            row.update(removeBecause=None, staysUntil=None, stays="latest")
        answer = dict(row)
        if "kept" in body:
            previously_kept = row["kept"]
            self._keep(row, body["kept"])
            answer = dict(row)
            if not body["kept"]:
                answer["releasedKeep"] = previously_kept
        return 200, answer

    def snapshot_delete(self, r: Request, id: str) -> tuple[int, None]:
        self._may_manage(r)
        row = self._point(id)
        if id == next(reversed(self.snapshots)) or row["kept"]:
            raise Refused("conflict", "The newest or a kept snapshot cannot be deleted.")
        row.update(
            removeBecause="deleted", stays="removing", staysUntil=(datetime.now(UTC) + timedelta(days=1)).isoformat()
        )
        return 204, None

    def restore_status(self, r: Request) -> tuple[int, Json]:
        if self.last_restore is None:
            raise Refused("not_found", "The store has no restore yet")
        return 200, self.last_restore

    def _pick(self, point_id: str | None, at: str | None, field: str) -> Json:
        if (point_id is None) == (at is None):
            raise invalid(f"send either {field} or at", field)
        if at is not None:
            point_id = next(
                (s["id"] for s, _ in reversed(self.snapshots.values()) if parse_time(s["takenAt"]) <= parse_time(at)),
                None,
            )
        if point_id is None:
            raise Refused("not_found", "No snapshot at that time")
        return self._point(point_id)

    def _restore(
        self, row: Json, *, dry_run: bool = False, undo_forgets: bool = False, undoes: str | None = None
    ) -> Json:
        point_id = row["id"]
        image = self.snapshots[point_id][1]
        at = now()
        forgotten = self.forgotten.intersection(image[1])
        before = None
        if not dry_run:
            if forgotten and not undo_forgets:
                raise Refused("conflict", "This restore would bring back forgotten memories.", reason=WOULD_UNDO_FORGET)
            before = self._capture("before_restore", {})["id"]
            self.namespaces, self.memories, self.edges = deepcopy(image)
            if undo_forgets:
                self.forgotten.difference_update(forgotten)
        return {
            "id": None if dry_run else str(uuid.uuid4()),
            "scope": {"kind": "store", "id": self.store_id},
            "target": {"snapshot": point_id},
            "dryRun": dry_run,
            "state": "waiting" if dry_run else "done",
            "requestedBy": {"kind": "local"},
            "requestedAt": at,
            "finishedAt": None if dry_run else now(),
            "before": before,
            "undoes": undoes,
            "bringsBackForgotten": bool(forgotten),
            "totals": {
                "stores": 1,
                "restored": int(not dry_run),
                "waiting": int(dry_run),
                "unchanged": 0,
                "skipped": 0,
                "failed": 0,
            },
            "stores": [
                {
                    "storeId": self.store_id,
                    "name": "Personal store",
                    "snapshot": {"id": point_id, "takenAt": row["takenAt"]},
                    "state": "waiting" if dry_run else "done",
                }
            ],
        }

    def restore_start(self, r: Request) -> tuple[int, Json]:
        body = r.json()
        if r.has_key and body.get("undoForgets"):
            raise Refused(
                "permission_denied",
                "To bring back forgotten memories, sign in to the web UI or use knoggin restore --undo-forgets as the local owner.",
            )
        self._may_manage(r)
        row = self._pick(body.get("snapshot"), body.get("at"), "snapshot")
        dry_run = body.get("dryRun", False)
        result = self._restore(row, dry_run=dry_run, undo_forgets=body.get("undoForgets", False))
        if not dry_run:
            self.last_restore = result
        return (200 if dry_run else 202), result

    def restore_undo(self, r: Request) -> tuple[int, Json]:
        self._may_manage(r)
        last = self.last_restore
        if last is None or last["id"] != r.json().get("restore") or last["state"] != "done":
            raise Refused("conflict", "Only the store's last finished restore can be undone.")
        self.last_restore = self._restore(self._point(last["before"]), undoes=last["id"])
        return 202, self.last_restore

    def restore_cancel(self, r: Request) -> tuple[int, None]:
        self._may_manage(r)
        raise Refused("conflict", "No restore of this store is waiting or running.")

    def account_list(self, r: Request) -> tuple[int, Json]:
        self._may_manage(r)
        return 200, {"restores": [job for job, _ in reversed(self.scope_restores.values()) if not job["dryRun"]]}

    def account_create(self, r: Request) -> tuple[int, Json]:
        self._may_manage(r)
        body = r.json()
        row = self._capture("automatic", body)
        set_id = str(uuid.uuid4())
        set_: Json = {
            "id": set_id,
            "scope": {"kind": "user", "id": self.user_id},
            "name": row["name"],
            "nameIsDefault": row["nameIsDefault"],
            "note": row["note"],
            "takenAt": row["takenAt"],
            "createdBy": {"kind": "local"},
            "kept": row["kept"],
            "state": "done",
            "stores": 1,
            "failed": 0,
            "failedStores": [],
            "failureVersion": set_id,
        }
        self.snapshot_sets[set_id] = set_, row["id"]
        return 202, set_

    def _scope_pick(self, row: Json, undo_forgets: bool) -> Json:
        forgotten = not self.forgotten.isdisjoint(self.snapshots[row["id"]][1][1])
        skip = forgotten and not undo_forgets
        return {
            "storeId": self.store_id,
            "name": "Personal store",
            "snapshot": {"id": row["id"], "takenAt": row["takenAt"]},
            "bringsBackForgotten": forgotten,
            "state": "skipped" if skip else "ready",
            "reason": WOULD_UNDO_FORGET if skip else None,
        }

    def _scope_result(
        self,
        pick: Json | None,
        target: Json,
        *,
        dry_run: bool = False,
        preview: str | None = None,
        undo_forgets: bool = False,
        single: Json | None = None,
        undoes: str | None = None,
    ) -> Json:
        state = pick["state"] if pick is not None else None
        if single is not None:
            state = "done"
        skipped = {pick["reason"]: 1} if pick is not None and state == "skipped" else {}
        at = now()
        result: Json = {
            "id": str(uuid.uuid4()),
            "state": "done",
            "scope": {"kind": "user", "id": self.user_id},
            "target": target,
            "dryRun": dry_run,
            "preview": preview,
            "bringsBackForgotten": undo_forgets,
            "requestedBy": {"kind": "local"},
            "requestedAt": at,
            "finishedAt": at,
            "undoes": undoes,
            "totals": {
                "stores": int(pick is not None),
                "restored": int(state == "done"),
                "ready": int(state == "ready"),
                "waiting": 0,
                "unchanged": 0,
                "skipped": len(skipped),
                "skippedByReason": skipped,
                "failed": 0,
            },
            "stores": [{**pick, "state": state}] if pick is not None else [],
        }
        self.scope_restores[result["id"]] = result, single["before"] if single is not None else None
        return result

    def account_restore(self, r: Request) -> tuple[int, Json]:
        self._may_manage(r)
        body = r.json()
        target: Json = {k: body[k] for k in ("set", "at") if k in body}
        set_id = target.get("set")
        if set_id is not None and set_id not in self.snapshot_sets:
            raise Refused("not_found", "No such snapshot set")
        dry_run = body.get("dryRun", False)
        undo_forgets = body.get("undoForgets", False)
        preview = body.get("preview")
        if dry_run:
            row = self._pick(self.snapshot_sets[set_id][1] if set_id else None, target.get("at"), "set")
            return 200, self._scope_result(
                self._scope_pick(row, undo_forgets), target, dry_run=True, undo_forgets=undo_forgets
            )

        saved = self.scope_restores.get(preview) if isinstance(preview, str) else None
        source = saved[0] if saved is not None else None
        if (
            source is None
            or not source["dryRun"]
            or source["target"] != target
            or source["bringsBackForgotten"] != undo_forgets
        ):
            raise invalid("use a completed preview for this restore", "preview")
        selected = source["stores"][0]
        row = self._pick(self.snapshot_sets[set_id][1] if set_id else None, target.get("at"), "set")
        pick = self._scope_pick(row, undo_forgets)
        if pick != selected:
            pick.update(state="skipped", reason="changed_since_preview", snapshot=None, bringsBackForgotten=False)
        single = self._restore(row, undo_forgets=undo_forgets) if pick["state"] == "ready" else None
        return 202, self._scope_result(pick, target, preview=preview, undo_forgets=undo_forgets, single=single)

    def account_status(self, r: Request, id: str) -> tuple[int, Json]:
        self._may_manage(r)
        if id not in self.scope_restores:
            raise Refused("not_found", "No such restore")
        return 200, self.scope_restores[id][0]

    def account_undo(self, r: Request, id: str) -> tuple[int, Json]:
        _, prior = self.account_status(r, id)
        _, before = self.scope_restores[id]
        if prior["dryRun"] or prior["state"] != "done":
            raise Refused("conflict", "This restore cannot be undone yet.")
        if before is None:
            return 202, self._scope_result(None, prior["target"], undoes=id)
        row = self._point(before)
        pick = self._scope_pick(row, False)
        single = self._restore(row, undoes=id)
        return 202, self._scope_result(pick, prior["target"], single=single, undoes=id)

    def new_memory(self, item: Json, namespace: str, *, create: bool = False) -> Json:
        """Checks an item and saves it; nothing is saved when a check fails. With `create`
        (`Knoggin-Create-Namespace: true`), a namespace that does not exist is made, last."""
        summary = item.get("summary")
        if not isinstance(summary, str) or not 1 <= len(summary.encode()) <= 2000:
            raise invalid("summary must be 1 to 2,000 bytes", "summary")
        full_text = item.get("fullText")
        if full_text is not None and (
            not isinstance(full_text, str) or not 1 <= len(full_text.encode()) <= FULL_TEXT_BYTES
        ):
            raise invalid("fullText must be 1 to 65,536 bytes", "fullText")
        labels = check_labels(item)
        name = item.get("namespace") or namespace
        if create and name.lower() not in self.namespaces:
            if not NAME.fullmatch(name):
                raise invalid("namespace must be 1 to 64 bytes of ASCII letters, digits, - and _", "namespace")
            ns: Json = {"name": name, "policy": DEFAULT_POLICY}  # made below, once every check passed
        else:
            ns = self.namespace(name)
        parent = item.get("parentId")
        if parent is not None:
            parent = check_id(parent, "parentId")
            there = self.memories.get(parent)
            if there is None or there["namespace"] != ns["name"]:
                raise Refused("not_found", f"parent memory {parent} not found in the namespace")
        created = item.get("createdAt")
        if created is not None:
            check_created_at(created)
        if name.lower() not in self.namespaces:
            ns = self.add_namespace(name)
        self.seq += 1
        m: Json = {
            "id": str(uuid.uuid4()),
            "namespace": ns["name"],
            "createdAt": created or now(),
            "summary": summary,
            "fullText": full_text,
            **labels,
            "phase": "full",
            "strength": 1.0,
            "effectiveStrength": 1.0,
            "stability": ns["policy"]["initialStability"],
            "isPermastore": False,
            "retrievedAt": None,
            "reinforcedAt": None,
            "accessCount": 0,
            "embedding": "ready",
            "savedBy": "fake",
            "client": None,
            "_seq": self.seq,
            "_history": [],
        }
        self.memories[m["id"]] = m
        if parent is not None:
            self.link(parent, m["id"], "parent_child")
        for hook in self.on_store:
            hook(m)
        return m

    @staticmethod
    def stored(m: Json, **extra: Any) -> Json:
        keys = ("id", "namespace", "phase", "strength", "stability", "createdAt", "embedding")
        return {**{k: m[k] for k in keys}, **extra}

    def view(self, m: Json, *, full_text: bool = True, history: bool = False) -> Json:
        out = {k: v for k, v in m.items() if not k.startswith("_")}
        out["edgeCount"] = sum(m["id"] in (e["source"], e["target"]) for e in self.edges)
        if not full_text:
            out["fullText"] = None
        if history:
            out["accessHistory"] = list(m["_history"])
        return out

    def touch(self, m: Json, kind: str) -> None:
        at = now()
        m["accessCount"] += 1
        m["retrievedAt"] = at
        m["_history"].append({"at": at, "kind": kind})

    def near_duplicates(self, m: Json, leave_out: str | None = None) -> Json:
        mine = words(m["summary"])
        matches = [
            {
                "id": o["id"],
                "score": round(len(mine & words(o["summary"])) / max(len(mine), 1), 4),
                "summary": o["summary"],
            }
            for o in self.live(m["namespace"])
            if o["id"] not in (m["id"], leave_out) and not self.superseded(o["id"])
        ]
        return {"threshold": 0.9, "matches": [x for x in matches if x["score"] >= 0.9]}

    @staticmethod
    def cursor(value: str | None) -> int:
        if value is None:
            return 0
        if not value.isdigit():
            raise invalid("cursor is not one this server gave out", "cursor")
        return int(value)

    # --- Routes ---------------------------------------------------------------------------------------

    def context(self, r: Request) -> tuple[int, Json]:
        ns = self.namespace(r.query("namespace") or r.default_namespace)
        limit = check_int(r.query("limit"), "limit", 1, 25, 10)
        topic = r.query("topic")
        if topic:
            hits = self.rank(topic, ns["name"], {}, limit)
        else:
            hits = [m for m in self.live(ns["name"]) if not self.superseded(m["id"])][:limit]
        return 200, {
            "defaultNamespace": ns["name"],
            "namespaces": [
                {"name": n["name"], "memoryCount": len(self.live(n["name"]))}
                for n in sorted(self.namespaces.values(), key=lambda n: n["name"])
            ]
            if r.query("namespaces") != "false"
            else [],
            "memories": [self.compact(m, with_text=False) for m in hits],
            "model": {"state": "ready", "identity": "fake", "name": "In-memory fake"},
            "embedding": {"pending": 0, "total": len(self.memories)},
            "webUrl": None,
        }

    def store(self, r: Request) -> tuple[int, Json]:
        body = r.json()
        m = self.new_memory(body, r.default_namespace, create=r.create_namespace)
        extra = {"nearDuplicates": self.near_duplicates(m)} if body.get("checkDuplicates") else {}
        return 201, self.stored(m, **extra)

    def store_many(self, r: Request) -> tuple[int, Json]:
        items = as_list(r.json().get("memories"))
        if items is None or not 1 <= len(items) <= 100:
            raise invalid("memories must hold 1 to 100 items", "memories")
        results: list[Json] = []
        for i, item in enumerate(items):
            try:
                m = self.new_memory(item, r.default_namespace, create=r.create_namespace)
                results.append({"index": i, "status": "ok", "memory": self.stored(m)})
            except Refused as e:
                err = {"code": e.code, "message": e.message, **({"field": e.field} if e.field else {})}
                results.append({"index": i, "status": "error", "error": err})
        ok = sum(x["status"] == "ok" for x in results)
        return 200, {"results": results, "stored": ok, "errors": len(results) - ok}

    def supersede(self, r: Request, memory_id: str) -> tuple[int, Json]:
        body = r.json()
        old = self.memory(memory_id, body.get("namespace"))
        m = self.new_memory({**body, "namespace": old["namespace"]}, old["namespace"])
        self.link(m["id"], old["id"], "supersedes")
        extra = {"nearDuplicates": self.near_duplicates(m, old["id"])} if body.get("checkDuplicates") else {}
        return 201, self.stored(m, supersedes=old["id"], **extra)

    def list_memories(self, r: Request) -> tuple[int, Json]:
        ns = self.namespace(r.query("namespace") or r.default_namespace)
        tags = [t.lower() for t in r.queries("tag")]
        phase = r.query("phase")
        after, before = r.query("createdAfter"), r.query("createdBefore")
        found = [
            m
            for m in self.live(ns["name"])
            if set(tags) <= set(m["tags"])
            and (phase is None or m["phase"] == phase)
            and (after is None or parse_time(m["createdAt"]) > parse_time(after))
            and (before is None or parse_time(m["createdAt"]) < parse_time(before))
        ]
        start = self.cursor(r.query("cursor"))
        limit = check_int(r.query("limit"), "limit", 1, 200, 50)
        page = found[start : start + limit]
        more = start + limit < len(found)
        with_text = r.query("includeFullText") == "true"
        return 200, {
            "items": [self.view(m, full_text=with_text) for m in page],
            "nextCursor": str(start + limit) if more else None,
        }

    def get(self, r: Request, memory_id: str) -> tuple[int, Json]:
        m = self.memory(memory_id, r.query("namespace"))
        if r.query("recordAccess") != "false" and not self.read_only:
            self.touch(m, "direct")
        return 200, self.view(m, history=r.query("includeHistory") == "true")

    def forget(self, r: Request, memory_id: str) -> tuple[int, Json]:
        memory_id = check_id(memory_id, "id")
        try:
            self.memory(memory_id, r.query("namespace"))
        except Refused:
            return 200, {"id": memory_id, "deleted": False}
        self.remove(memory_id)
        self.forgotten.add(memory_id)
        return 200, {"id": memory_id, "deleted": True}

    def ids(self, body: Json) -> list[str]:
        ids = as_list(body.get("ids"))
        if ids is None or not 1 <= len(ids) <= 100:
            raise invalid("ids must hold 1 to 100 IDs", "ids")
        return [check_id(i, "ids") for i in ids]

    def forget_many(self, r: Request) -> tuple[int, Json]:
        body = r.json()
        results: list[Json] = []
        for i, memory_id in enumerate(self.ids(body)):
            m = self.memories.get(memory_id)
            there = m is not None and (
                body.get("namespace") is None or m["namespace"].lower() == body["namespace"].lower()
            )
            if there and not body.get("dryRun"):
                self.remove(memory_id)
                self.forgotten.add(memory_id)
            results.append({"index": i, "id": memory_id, "deleted": there})
        return 200, {"results": results, "deleted": sum(x["deleted"] for x in results)}

    def move(self, r: Request) -> tuple[int, Json]:
        body = r.json()
        destination = body.get("destinationNamespace")
        if not isinstance(destination, str):
            raise invalid("missing field `destinationNamespace`", "destinationNamespace")
        ids = self.ids(body)
        if len(set(ids)) != len(ids):
            raise invalid("ids must be unique", "ids")
        target = self.namespace(destination)
        found = [self.memory(i, body.get("sourceNamespace")) for i in ids]
        for m in found:
            m["namespace"] = target["name"]
        return 200, {"moved": len(found), "destinationNamespace": target["name"]}

    def reinforce(self, r: Request, memory_id: str) -> tuple[int, Json]:
        body = r.json()
        quality = check_int(body.get("quality"), "quality", 1, 4, 3)
        m = self.memory(memory_id, body.get("namespace"))
        m["stability"] = round(m["stability"] * (0.5 if quality == 1 else 1 + quality / 2), 4)
        m["strength"] = m["effectiveStrength"] = 1.0
        m["reinforcedAt"] = now()
        m["_history"].append({"at": m["reinforcedAt"], "kind": "reinforcement"})
        keys = ("id", "strength", "stability", "phase", "isPermastore")
        return 200, {k: m[k] for k in keys}

    def similar(self, r: Request, memory_id: str) -> tuple[int, Json]:
        body = r.json()
        limit = check_int(body.get("limit"), "limit", 1, 100, 10)
        m = self.memory(memory_id, body.get("namespace"))
        mine = words(m["summary"], m["fullText"])
        hits: list[Json] = []
        for o in self.live(m["namespace"]):
            if o["id"] == m["id"] or self.superseded(o["id"]):
                continue
            score = len(mine & words(o["summary"], o["fullText"])) / max(len(mine), 1)
            if score > 0 and score >= body.get("minScore", 0):
                hits.append({"memory": self.view(o, full_text=False), "score": round(score, 4)})
        hits.sort(key=lambda h: -h["score"])
        return 200, {"items": hits[:limit]}

    def recall(self, r: Request) -> tuple[int, Json]:
        body = r.json()
        query = body.get("query")
        if not isinstance(query, str) or not query.strip() or len(query.encode()) > 4096:
            raise invalid("query must not be empty after trimming and at most 4,096 bytes", "query")
        ns = self.namespace(body.get("namespace") or r.default_namespace)
        limit = check_int(body.get("limit"), "limit", 1, 100, 25)
        count = check_int(body.get("fullTextCount"), "fullTextCount", 0, limit, min(5, limit))
        check_int(body.get("depth"), "depth", 0, 3, 0)
        strength = body.get("minStrength", 0)
        if not isinstance(strength, int | float) or not 0 <= strength <= 1:
            raise invalid("minStrength must be between 0 and 1", "minStrength")
        if body.get("detail", "compact") not in ("compact", "full"):
            raise invalid("detail must be compact or full", "detail")
        hits = self.rank(query, ns["name"], body, limit)
        if body.get("recordAccess", True) and not self.read_only:
            for m in hits:
                self.touch(m, "direct")
        if body.get("detail") == "full":
            memories: list[Json] = [
                {**self.view(m, full_text=i < count), "score": s, "related": []}
                for i, (m, s) in enumerate(zip(hits, self.scores(query, hits), strict=True))
            ]
        else:
            memories = [self.compact(m, with_text=i < count) for i, m in enumerate(hits)]
        answer = {"memories": memories, "count": len(memories)}
        for hook in self.on_recall:
            hook(answer, query, ns["name"])
        return 200, answer

    def rank(self, query: str, namespace: str, body: Json, limit: int) -> list[Json]:
        """The memories that share a word with `query` and pass the filters, best first."""
        start, end = body.get("timeRangeStart"), body.get("timeRangeEnd")
        tags = [str(t).lower() for t in as_list(body.get("tags")) or []]
        entities: list[str] = body.get("entities") or []

        def passes(m: Json) -> bool:
            return (
                not self.superseded(m["id"])
                and set(tags) <= set(m["tags"])
                and {e.lower() for e in entities} <= {e.lower() for e in m["entities"]}
                and set(body.get("topics") or []) <= set(m["topics"])
                and set(body.get("emotions") or []) <= set(m["emotions"])
                and m["strength"] >= body.get("minStrength", 0)
                and (start is None or parse_time(m["createdAt"]) >= parse_time(start))
                and (end is None or parse_time(m["createdAt"]) <= parse_time(end))
            )

        found = [m for m in self.live(namespace) if passes(m)]
        scored = [(s, m) for m, s in zip(found, self.scores(query, found), strict=True) if s > 0]
        scored.sort(key=lambda x: (-x[0], -x[1]["_seq"]))
        return [m for _, m in scored[:limit]]

    @staticmethod
    def scores(query: str, memories: list[Json]) -> list[float]:
        q = words(query)
        return [
            round(len(q & words(m["summary"], m["fullText"], *m["tags"], *m["entities"])) / max(len(q), 1), 4)
            for m in memories
        ]

    @staticmethod
    def compact(m: Json, *, with_text: bool) -> Json:
        date = parse_time(m["createdAt"]).strftime("%a %Y-%m-%d")
        hit = {"id": m["id"], "date": date, "summary": m["summary"]}
        if with_text and m["fullText"]:
            hit["fullText"] = m["fullText"]
        return hit

    def namespace_view(self, ns: Json, **extra: Any) -> Json:
        return {**ns, "memoryCount": len(self.live(ns["name"])), **extra}

    def namespaces_list(self, r: Request) -> tuple[int, Json]:
        ordered = sorted(self.namespaces.values(), key=lambda n: n["name"])
        return 200, {"items": [self.namespace_view(ns) for ns in ordered]}

    def namespaces_create(self, r: Request) -> tuple[int, Json]:
        body = r.json()
        name = body.get("name")
        if not isinstance(name, str) or not NAME.fullmatch(name):
            raise invalid("name must be 1 to 64 bytes of ASCII letters, digits, - and _", "name")
        if name.lower() in self.namespaces:
            raise Refused("already_exists", f"The namespace {name} exists", field="name")
        policy = check_policy(
            {
                **DEFAULT_POLICY,
                **{k: body[k] for k in ("initialStability", "decayRateMultiplier") if body.get(k) is not None},
            }
        )
        return 201, self.namespace_view(self.add_namespace(name, policy))

    def namespaces_stats(self, r: Request, name: str) -> tuple[int, Json]:
        ns = self.namespace(name)
        found = self.live(ns["name"])
        created = sorted(m["createdAt"] for m in found)
        return 200, {
            "name": ns["name"],
            "memoryCount": len(found),
            "phaseCounts": {"full": len(found), "summary": 0, "ghost": 0},
            "permastoreCount": 0,
            "averageStrength": 1.0 if found else 0.0,
            "edgeCount": sum(e["source"] in {m["id"] for m in found} for e in self.edges),
            "embedding": {"ready": len(found), "pending": 0, "failed": 0, "none": 0},
            "textBytes": sum(len(m["summary"].encode()) + len((m["fullText"] or "").encode()) for m in found),
            "oldestCreatedAt": created[0] if created else None,
            "newestCreatedAt": created[-1] if created else None,
            "policy": ns["policy"],
        }

    def namespaces_policy(self, r: Request, name: str) -> tuple[int, Json]:
        ns = self.namespace(name)
        policy = check_policy(r.json())
        if r.query("dryRun") == "true":
            return 200, self.namespace_view(ns, wouldChange={"fullToSummary": 0, "summaryToGhost": 0, "deleted": 0})
        ns["policy"] = policy
        return 200, self.namespace_view(ns)

    def namespaces_delete(self, r: Request, name: str) -> tuple[int, Json]:
        if name.lower() == "default":
            raise invalid("The default namespace cannot be deleted", "name")
        ns = self.namespace(name)
        found = self.live(ns["name"])
        if found and r.query("force") != "true":
            raise Refused("namespace_not_empty", f"The namespace {name} holds memories")
        edges = sum(any(m["id"] in (e["source"], e["target"]) for m in found) for e in self.edges)
        answer = {"name": ns["name"], "memoriesDeleted": len(found), "edgesRemoved": edges}
        if r.query("dryRun") == "true":
            return 200, {**answer, "deleted": False}
        for m in found:
            self.forgotten.add(m["id"])
            self.remove(m["id"])
        del self.namespaces[ns["name"].lower()]
        return 200, {**answer, "deleted": True}

    def tags(self, r: Request) -> tuple[int, Json]:
        ns = self.namespace(r.query("namespace") or r.default_namespace)
        prefix = r.query("prefix") or ""
        counts: dict[str, int] = {}
        for m in self.live(ns["name"]):
            for t in m["tags"]:
                if t.startswith(prefix):
                    counts[t] = counts.get(t, 0) + 1
        ordered = sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))
        start = self.cursor(r.query("cursor"))
        limit = check_int(r.query("limit"), "limit", 1, 200, 200)
        page = ordered[start : start + limit]
        more = start + limit < len(ordered)
        return 200, {
            "items": [{"tag": t, "count": c} for t, c in page],
            "nextCursor": str(start + limit) if more else None,
        }

    # --- The export file: a header, then namespaces, memories and edges, one JSON object a line ---

    def export(self, r: Request) -> tuple[int, bytes]:
        memories = self.live()
        lines: list[Json] = [
            {
                "type": "header",
                "format": EXPORT_FORMAT,
                "version": 1,
                "exportedAt": now(),
                "model": "fake",
                "counts": {"namespaces": len(self.namespaces), "memories": len(memories), "edges": len(self.edges)},
            }
        ]
        lines += [{"type": "namespace", **ns} for ns in sorted(self.namespaces.values(), key=lambda n: n["name"])]
        for m in reversed(memories):
            ns = self.namespaces[m["namespace"].lower()]
            lines.append(
                {
                    "type": "memory",
                    **{k: m[k] for k in ("id", "namespace", "createdAt", "summary", "fullText")},
                    **{k: m[k] for k in ("tags", "entities", "topics", "emotions", "phase", "stability")},
                    "difficulty": ns["policy"]["defaultDifficulty"],
                    "isPermastore": m["isPermastore"],
                    "decayAnchorAt": m["reinforcedAt"] or m["createdAt"],
                    "retrievedAt": m["retrievedAt"],
                    "reinforcedAt": m["reinforcedAt"],
                    "phaseChangedAt": m["createdAt"],
                    "accessCount": m["accessCount"],
                    "savedBy": m["savedBy"],
                    "client": m["client"],
                    "accessHistory": list(m["_history"]),
                }
            )
        lines += [{"type": "edge", **e} for e in self.edges]
        return 200, b"".join(json.dumps(line).encode() + b"\n" for line in lines)

    def import_(self, r: Request) -> tuple[int, Json]:
        lines = [(n, raw) for n, raw in enumerate(r.content.splitlines(), start=1) if raw.strip()]
        try:
            header = json.loads(lines[0][1]) if lines else None
        except ValueError:
            header = None
        if not (
            isinstance(header, dict)
            and cast(Json, header).get("type") == "header"
            and cast(Json, header).get("format") == EXPORT_FORMAT
            and cast(Json, header).get("version") == 1
        ):
            raise invalid(f"the first line must be a {EXPORT_FORMAT} version 1 header", "body")
        clash = r.query("onConflict") == "error"
        tally = {"imported": 0, "skipped": 0}
        errors: list[Json] = []
        for number, raw in lines[1:]:
            try:
                line = json.loads(raw)
                if not isinstance(line, dict):
                    raise invalid("a line must be a JSON object", "body")
                outcome = self.import_line(cast(Json, line), clash)
                tally[outcome] += 1
            except (Refused, ValueError, KeyError, TypeError) as e:
                code = e.code if isinstance(e, Refused) else "invalid_argument"
                message = e.message if isinstance(e, Refused) else f"line {number}: {e}"
                errors.append({"line": number, "code": code, "message": message})
        return 200, {**tally, "errors": errors}

    def import_line(self, line: Json, clash: bool) -> str:
        kind = line.get("type")
        if kind == "namespace":
            there = self.namespaces.get(line["name"].lower())
            if there is not None and self.live(there["name"]):
                return "skipped"
            self.add_namespace(line["name"], line["policy"], line.get("createdAt"))
            return "imported"
        if kind == "memory":
            memory_id = check_id(line["id"], "id")
            if memory_id in self.memories:
                if clash:
                    raise Refused("already_exists", f"memory {memory_id} already exists")
                return "skipped"
            ns = self.namespace(line["namespace"])
            self.seq += 1
            self.memories[memory_id] = {
                "id": memory_id,
                "namespace": ns["name"],
                "createdAt": line["createdAt"],
                "summary": line["summary"],
                "fullText": line.get("fullText"),
                **{k: list(line.get(k) or []) for k in ("tags", "entities", "topics", "emotions")},
                "phase": line.get("phase", "full"),
                "strength": 1.0,
                "effectiveStrength": 1.0,
                "stability": line.get("stability", ns["policy"]["initialStability"]),
                "isPermastore": bool(line.get("isPermastore")),
                "retrievedAt": line.get("retrievedAt"),
                "reinforcedAt": line.get("reinforcedAt"),
                "accessCount": int(line.get("accessCount") or 0),
                "embedding": "ready",
                "savedBy": line.get("savedBy") or "import",
                "client": line.get("client"),
                "_seq": self.seq,
                "_history": list(line.get("accessHistory") or []),
            }
            return "imported"
        if kind == "edge":
            edge = {k: line[k] for k in ("source", "target", "edgeType", "weight", "autoCreated", "createdAt")}
            if edge["source"] not in self.memories or edge["target"] not in self.memories:
                raise Refused("not_found", "an edge names a memory that is not in the store")
            same = (edge["source"], edge["target"], edge["edgeType"])
            if any((e["source"], e["target"], e["edgeType"]) == same for e in self.edges):
                return "skipped"
            self.edges.append(edge)
            return "imported"
        raise invalid(f"unknown line type {kind!r}: expected header, namespace, memory or edge", "body")


class Request:
    """The parts of a request the routes read."""

    def __init__(self, request: httpx.Request) -> None:
        self._r = request
        self.content = request.content
        self.default_namespace = request.headers.get("Knoggin-Namespace") or "default"
        self.create_namespace = request.headers.get("Knoggin-Create-Namespace") == "true"
        self.has_key = "Authorization" in request.headers

    def query(self, name: str) -> str | None:
        value: str | None = self._r.url.params.get(name)
        return value

    def queries(self, name: str) -> list[str]:
        return self._r.url.params.get_list(name)

    def json(self) -> Json:
        if not self.content:
            return {}
        try:
            data = json.loads(self.content)
        except ValueError:
            raise invalid("The body is not JSON", "body") from None
        if not isinstance(data, dict):
            raise invalid("The body must be a JSON object", "body")
        return cast(Json, data)
