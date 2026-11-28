# SPDX-License-Identifier: Apache-2.0
"""An in-memory Knoggin for tests: the REST routes the SDK calls, answered from dicts.

It is written from the public API description (`docs/openapi.json`), not from the server. It keeps the
shapes, the codes and the rules a client can see: namespaces, idempotent writes, the namespace check of
by-ID calls, read-only keys, the list's pages. What it cannot copy, it keeps simple: recall and
`similar` rank by shared words, not by meaning; every memory stays `full`; nothing fades; there are
no links between memories. Its export file is its own and only its own import reads it.
"""

from __future__ import annotations

import json
import re
import threading
import uuid
from collections.abc import Callable
from datetime import UTC, datetime
from typing import Any, cast

import httpx

Json = dict[str, Any]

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
WORD = re.compile(r"[a-z0-9]+")
MEMORY_ID = r"(?P<id>[^/]+)"
NAMESPACE = r"(?P<name>[^/]+)"


class Refused(Exception):
    """One error answer."""

    def __init__(self, code: str, message: str, *, field: str | None = None, retry_after: int | None = None) -> None:
        super().__init__(message)
        self.code, self.message, self.field, self.retry_after = code, message, field, retry_after


def now() -> str:
    return datetime.now(UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def words(*texts: str | None) -> set[str]:
    return {w for t in texts if t for w in WORD.findall(t.lower())}


class FakeServer:
    """The state and the routes. `handle` answers one request; it is safe to call from several threads."""

    def __init__(self, *, read_only: bool = False) -> None:
        self.read_only = read_only
        self.lock = threading.Lock()
        self.namespaces: dict[str, Json] = {}  # by lower-cased name
        self.memories: dict[str, Json] = {}  # the Memory shape, plus "_seq" and "_superseded"
        self.replies: dict[str, tuple[bytes, httpx.Response]] = {}  # idempotency key -> request, answer
        self.failures: list[Refused] = []
        self.seq = 0
        self.on_store: list[Callable[[Json], None]] = []
        self.on_recall: list[Callable[[Json, str, str], None]] = []
        self.add_namespace("default")
        self.routes: list[tuple[str, re.Pattern[str], Callable[..., Any], bool]] = [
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
                return self.route(request, headers)
        except Refused as e:
            if e.retry_after is not None:
                headers["Retry-After"] = str(e.retry_after)
            err: Json = {"code": e.code, "message": e.message, "requestId": request_id}
            if e.field:
                err["field"] = e.field
            if e.code == "permission_denied":
                err["reason"] = "read_only"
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
            fingerprint = request.method.encode() + path.encode() + request.url.query + request.content
            if key and key in self.replies:
                sent, answer = self.replies[key]
                if sent != fingerprint:
                    raise Refused("idempotency_conflict", "This idempotency key was used for another request")
                return answer
            status, body = handler(Request(request), *m.groups())
            if isinstance(body, bytes):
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

    def add_namespace(self, name: str, policy: Json | None = None) -> Json:
        ns = {"name": name, "createdAt": now(), "policy": {**DEFAULT_POLICY, **(policy or {})}}
        self.namespaces[name.lower()] = ns
        return ns

    def namespace(self, name: str) -> Json:
        ns = self.namespaces.get(name.lower())
        if ns is None:
            raise Refused("not_found", f"No namespace {name}", field="namespace")
        return ns

    def live(self, namespace: str | None = None) -> list[Json]:
        """The memories of a namespace (or all), newest first."""
        found = [m for m in self.memories.values() if namespace is None or m["namespace"] == namespace]
        return sorted(found, key=lambda m: m["_seq"], reverse=True)

    def memory(self, memory_id: str, namespace: str | None = None) -> Json:
        m = self.memories.get(memory_id)
        if m is None or (namespace is not None and m["namespace"].lower() != namespace.lower()):
            raise Refused("not_found", "No such memory")
        return m

    def new_memory(self, item: Json, namespace: str) -> Json:
        summary = item.get("summary")
        if not isinstance(summary, str) or not summary.strip() or len(summary.encode()) > 2000:
            raise Refused("invalid_argument", "summary must be 1 to 2,000 bytes", field="summary")
        full_text = item.get("fullText")
        if full_text is not None and (not full_text or len(full_text.encode()) > 65536):
            raise Refused("invalid_argument", "fullText must be 1 to 65,536 bytes", field="fullText")
        ns = self.namespace(item.get("namespace") or namespace)
        self.seq += 1
        m: Json = {
            "id": str(uuid.uuid4()),
            "namespace": ns["name"],
            "createdAt": item.get("createdAt") or now(),
            "summary": summary,
            "fullText": full_text,
            "tags": list(item.get("tags") or []),
            "entities": list(item.get("entities") or []),
            "topics": list(item.get("topics") or []),
            "emotions": list(item.get("emotions") or []),
            "phase": "full",
            "strength": 1.0,
            "effectiveStrength": 1.0,
            "stability": ns["policy"]["initialStability"],
            "isPermastore": False,
            "retrievedAt": None,
            "reinforcedAt": None,
            "accessCount": 0,
            "edgeCount": 0,
            "embedding": "ready",
            "savedBy": "fake",
            "client": None,
            "_seq": self.seq,
            "_superseded": False,
            "_history": [],
        }
        self.memories[m["id"]] = m
        for hook in self.on_store:
            hook(m)
        return m

    @staticmethod
    def stored(m: Json, **extra: Any) -> Json:
        keys = ("id", "namespace", "phase", "strength", "stability", "createdAt", "embedding")
        return {**{k: m[k] for k in keys}, **extra}

    @staticmethod
    def view(m: Json, *, full_text: bool = True, history: bool = False) -> Json:
        out = {k: v for k, v in m.items() if not k.startswith("_")}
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
            if o["id"] not in (m["id"], leave_out) and not o["_superseded"]
        ]
        return {"threshold": 0.9, "matches": [x for x in matches if x["score"] >= 0.9]}

    # --- Routes ---------------------------------------------------------------------------------------

    def context(self, r: Request) -> tuple[int, Json]:
        name = r.query("namespace") or r.default_namespace
        self.namespace(name)
        limit = int(r.query("limit") or 10)
        topic = r.query("topic")
        if topic:
            hits = self.rank(topic, name, {}, limit)
        else:
            hits = [m for m in self.live(name) if not m["_superseded"]][:limit]
        memories = [self.compact(m, with_text=False) for m in hits]
        return 200, {
            "defaultNamespace": name,
            "namespaces": [
                {"name": ns["name"], "memoryCount": len(self.live(ns["name"]))}
                for ns in sorted(self.namespaces.values(), key=lambda n: n["name"])
            ],
            "memories": memories,
            "model": {"state": "ready", "identity": "fake", "name": "In-memory fake"},
            "embedding": {"pending": 0, "total": len(self.memories)},
            "webUrl": None,
        }

    def store(self, r: Request) -> tuple[int, Json]:
        body = r.json()
        m = self.new_memory(body, r.default_namespace)
        if body.get("parentId"):
            self.memory(body["parentId"])
        extra = {"nearDuplicates": self.near_duplicates(m)} if body.get("checkDuplicates") else {}
        return 201, self.stored(m, **extra)

    def store_many(self, r: Request) -> tuple[int, Json]:
        items: list[Json] = r.json().get("memories") or []
        if not 1 <= len(items) <= 100:
            raise Refused("invalid_argument", "memories must hold 1 to 100 items", field="memories")
        results: list[Json] = []
        for i, item in enumerate(items):
            try:
                m = self.new_memory(item, r.default_namespace)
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
        old["_superseded"] = True
        extra = {"nearDuplicates": self.near_duplicates(m, memory_id)} if body.get("checkDuplicates") else {}
        return 201, self.stored(m, supersedes=memory_id, **extra)

    def list_memories(self, r: Request) -> tuple[int, Json]:
        name = r.query("namespace") or r.default_namespace
        self.namespace(name)
        tags = r.queries("tag")
        phase = r.query("phase")
        after, before = r.query("createdAfter"), r.query("createdBefore")
        found = [
            m
            for m in self.live(name)
            if set(tags) <= set(m["tags"])
            and (phase is None or m["phase"] == phase)
            and (after is None or parse_time(m["createdAt"]) > parse_time(after))
            and (before is None or parse_time(m["createdAt"]) < parse_time(before))
        ]
        start = int(r.query("cursor") or 0)
        limit = int(r.query("limit") or 50)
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
        try:
            self.memory(memory_id, r.query("namespace"))
        except Refused:
            return 200, {"id": memory_id, "deleted": False}
        del self.memories[memory_id]
        return 200, {"id": memory_id, "deleted": True}

    def forget_many(self, r: Request) -> tuple[int, Json]:
        body = r.json()
        ids: list[str] = body.get("ids") or []
        if not 1 <= len(ids) <= 100:
            raise Refused("invalid_argument", "ids must hold 1 to 100 IDs", field="ids")
        results: list[Json] = []
        for i, memory_id in enumerate(ids):
            m = self.memories.get(memory_id)
            there = m is not None and (
                body.get("namespace") is None or m["namespace"].lower() == body["namespace"].lower()
            )
            if there and not body.get("dryRun"):
                del self.memories[memory_id]
            results.append({"index": i, "id": memory_id, "deleted": there})
        return 200, {"results": results, "deleted": sum(x["deleted"] for x in results)}

    def move(self, r: Request) -> tuple[int, Json]:
        body = r.json()
        target = self.namespace(body["destinationNamespace"])
        ids: list[str] = body.get("ids") or []
        found = [self.memory(i, body.get("sourceNamespace")) for i in ids]
        for m in found:
            m["namespace"] = target["name"]
        return 200, {"moved": len(found), "destinationNamespace": target["name"]}

    def reinforce(self, r: Request, memory_id: str) -> tuple[int, Json]:
        body = r.json()
        quality = body.get("quality", 3)
        if quality not in (1, 2, 3, 4):
            raise Refused("invalid_argument", "quality must be 1 to 4", field="quality")
        m = self.memory(memory_id, body.get("namespace"))
        m["stability"] = round(m["stability"] * (0.5 if quality == 1 else 1 + quality / 2), 4)
        m["strength"] = m["effectiveStrength"] = 1.0
        m["reinforcedAt"] = now()
        m["_history"].append({"at": m["reinforcedAt"], "kind": "reinforcement"})
        keys = ("id", "strength", "stability", "phase", "isPermastore")
        return 200, {k: m[k] for k in keys}

    def similar(self, r: Request, memory_id: str) -> tuple[int, Json]:
        body = r.json()
        m = self.memory(memory_id, body.get("namespace"))
        mine = words(m["summary"], m["fullText"])
        hits: list[Json] = []
        for o in self.live(m["namespace"]):
            if o["id"] == memory_id or o["_superseded"]:
                continue
            score = len(mine & words(o["summary"], o["fullText"])) / max(len(mine), 1)
            if score > 0 and score >= body.get("minScore", 0):
                hits.append({"memory": self.view(o, full_text=False), "score": round(score, 4)})
        hits.sort(key=lambda h: -h["score"])
        return 200, {"items": hits[: body.get("limit", 10)]}

    def recall(self, r: Request) -> tuple[int, Json]:
        body = r.json()
        query = body.get("query", "")
        if not query.strip() or len(query.encode()) > 4096:
            raise Refused("invalid_argument", "query must be 1 to 4,096 bytes", field="query")
        name = body.get("namespace") or r.default_namespace
        self.namespace(name)
        limit = body.get("limit", 25)
        hits = self.rank(query, name, body, limit)
        if body.get("recordAccess", True) and not self.read_only:
            for m in hits:
                self.touch(m, "direct")
        count = body.get("fullTextCount", min(5, limit))
        if body.get("detail") == "full":
            memories: list[Json] = [
                {**self.view(m, full_text=i < count), "score": s, "related": []}
                for i, (m, s) in enumerate(zip(hits, self.scores(query, hits), strict=True))
            ]
        else:
            memories = [self.compact(m, with_text=i < count) for i, m in enumerate(hits)]
        answer = {"memories": memories, "count": len(memories)}
        for hook in self.on_recall:
            hook(answer, query, name)
        return 200, answer

    def rank(self, query: str, namespace: str, body: Json, limit: int) -> list[Json]:
        """The memories that share a word with `query` and pass the filters, best first."""
        start, end = body.get("timeRangeStart"), body.get("timeRangeEnd")
        entities: list[str] = body.get("entities") or []

        def passes(m: Json) -> bool:
            return (
                not m["_superseded"]
                and set(body.get("tags") or []) <= set(m["tags"])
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
        name = body.get("name", "")
        if not NAME.fullmatch(name):
            raise Refused("invalid_argument", "name must be 1 to 64 letters, digits, - or _", field="name")
        if name.lower() in self.namespaces:
            raise Refused("already_exists", f"The namespace {name} exists", field="name")
        policy = {k: body[k] for k in ("initialStability", "decayRateMultiplier") if body.get(k) is not None}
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
            "edgeCount": 0,
            "embedding": {"ready": len(found), "pending": 0, "failed": 0, "none": 0},
            "textBytes": sum(len(m["summary"].encode()) + len((m["fullText"] or "").encode()) for m in found),
            "oldestCreatedAt": created[0] if created else None,
            "newestCreatedAt": created[-1] if created else None,
            "policy": ns["policy"],
        }

    def namespaces_policy(self, r: Request, name: str) -> tuple[int, Json]:
        ns = self.namespace(name)
        policy = {**DEFAULT_POLICY, **r.json()}
        if r.query("dryRun") == "true":
            return 200, self.namespace_view(ns, wouldChange={"fullToSummary": 0, "summaryToGhost": 0, "deleted": 0})
        ns["policy"] = policy
        return 200, self.namespace_view(ns)

    def namespaces_delete(self, r: Request, name: str) -> tuple[int, Json]:
        if name.lower() == "default":
            raise Refused("invalid_argument", "The default namespace cannot be deleted", field="name")
        ns = self.namespace(name)
        found = self.live(ns["name"])
        if found and r.query("force") != "true":
            raise Refused("namespace_not_empty", f"The namespace {name} holds memories")
        if r.query("dryRun") == "true":
            return 200, {"name": ns["name"], "deleted": False, "memoriesDeleted": len(found), "edgesRemoved": 0}
        for m in found:
            del self.memories[m["id"]]
        del self.namespaces[name.lower()]
        return 200, {"name": ns["name"], "deleted": True, "memoriesDeleted": len(found), "edgesRemoved": 0}

    def tags(self, r: Request) -> tuple[int, Json]:
        name = r.query("namespace") or r.default_namespace
        self.namespace(name)
        prefix = r.query("prefix") or ""
        counts: dict[str, int] = {}
        for m in self.live(name):
            for t in m["tags"]:
                if t.startswith(prefix):
                    counts[t] = counts.get(t, 0) + 1
        ordered = sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))
        start, limit = int(r.query("cursor") or 0), int(r.query("limit") or 200)
        page = ordered[start : start + limit]
        more = start + limit < len(ordered)
        return 200, {
            "items": [{"tag": t, "count": c} for t, c in page],
            "nextCursor": str(start + limit) if more else None,
        }

    def export(self, r: Request) -> tuple[int, bytes]:
        lines: list[Json] = [{"fake": "knoggin.testing", "version": 1}]
        lines += [{"namespace": ns} for ns in self.namespaces.values()]
        lines += [{"memory": {k: v for k, v in m.items() if k != "_history"}} for m in self.live()]
        return 200, b"".join(json.dumps(line).encode() + b"\n" for line in lines)

    def import_(self, r: Request) -> tuple[int, Json]:
        imported = skipped = 0
        errors: list[Json] = []
        clash = r.query("onConflict") == "error"
        for number, raw in enumerate(r.content.splitlines(), start=1):
            if not raw.strip():
                continue
            try:
                line = json.loads(raw)
            except ValueError:
                errors.append({"line": number, "code": "invalid_argument", "message": "not JSON"})
                continue
            if "namespace" in line:
                ns = line["namespace"]
                there = self.namespaces.get(ns["name"].lower())
                if there is None or not self.live(there["name"]):
                    self.add_namespace(ns["name"], ns["policy"])
                    imported += 1
                elif clash:
                    errors.append({"line": number, "code": "already_exists", "message": "the namespace exists"})
                else:
                    skipped += 1
            elif "memory" in line:
                m = line["memory"]
                if m["id"] in self.memories:
                    if clash:
                        errors.append({"line": number, "code": "already_exists", "message": "the memory exists"})
                    else:
                        skipped += 1
                    continue
                self.seq += 1
                self.memories[m["id"]] = {**m, "_seq": self.seq, "_history": []}
                imported += 1
            elif "fake" not in line:
                errors.append({"line": number, "code": "invalid_argument", "message": "not a line of a fake's export"})
        return 200, {"imported": imported, "skipped": skipped, "errors": errors}


def parse_time(value: str) -> datetime:
    t = datetime.fromisoformat(value.replace("Z", "+00:00"))
    return t if t.tzinfo else t.replace(tzinfo=UTC)


class Request:
    """The parts of a request the routes read."""

    def __init__(self, request: httpx.Request) -> None:
        self._r = request
        self.content = request.content
        self.default_namespace = request.headers.get("Knoggin-Namespace") or "default"

    def query(self, name: str) -> str | None:
        value: str | None = self._r.url.params.get(name)
        return value

    def queries(self, name: str) -> list[str]:
        return self._r.url.params.get_list(name)

    def json(self) -> Json:
        if not self.content:
            return {}
        data = json.loads(self.content)
        if not isinstance(data, dict):
            raise Refused("invalid_argument", "The body must be a JSON object")
        return cast(Json, data)
