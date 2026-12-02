# SPDX-License-Identifier: Apache-2.0
"""Pydantic models of the REST shapes, with snake-case fields and camel-case aliases.

Class names are the schema names of `docs/openapi.json`; `tests/test_openapi.py` checks the fields.
Unknown fields in an answer are ignored, so a newer server does not break an older SDK.
"""

from __future__ import annotations

from collections.abc import Iterator
from datetime import UTC, datetime
from typing import Any, Literal

from pydantic import BaseModel, ConfigDict, Field, field_validator
from pydantic.alias_generators import to_camel

from . import _render

__all__ = [
    "AccessEvent",
    "BatchItemResult",
    "BatchResult",
    "CompactHit",
    "Context",
    "EmbeddingCounts",
    "EmbeddingProgress",
    "ExtractedMemory",
    "ForgetItem",
    "ForgetManyResult",
    "Forgotten",
    "FullHit",
    "ImportError",
    "ImportResult",
    "ItemError",
    "Memory",
    "ModelState",
    "Moved",
    "Namespace",
    "NamespaceCount",
    "NamespaceDeleted",
    "NamespacePolicy",
    "NamespaceStats",
    "NearDuplicate",
    "NearDuplicates",
    "NewMemory",
    "PhaseCounts",
    "PhaseThresholds",
    "Recalled",
    "Reinforced",
    "Related",
    "Restore",
    "ScopeRestore",
    "Session",
    "SimilarHit",
    "Snapshot",
    "SnapshotSet",
    "StoredMemory",
    "TagCount",
    "WouldChange",
]

Phase = Literal["full", "summary", "ghost"]
EmbeddingState = Literal["ready", "pending", "failed", "none"]


class _Model(BaseModel):
    model_config = ConfigDict(alias_generator=to_camel, populate_by_name=True, frozen=True)


class SessionApp(_Model):
    name: str
    shared: bool


class SessionCredential(_Model):
    kind: str
    permissions: list[str]
    store_id: str | None = None
    expires_at: datetime | None = None
    app: SessionApp | None = None
    maker_left: bool | None = None


class Session(_Model):
    """The current connection's store and credential."""

    mode: Literal["local", "server"]
    credential: SessionCredential | None = None
    personal_store_id: str | None = Field(default=None, exclude=True, repr=False)

    @property
    def store_id(self) -> str | None:
        if self.credential is None:
            return None
        return self.credential.store_id or self.personal_store_id

    @property
    def app(self) -> str | None:
        return self.credential.app.name if self.credential and self.credential.app else None

    @property
    def shared(self) -> bool | None:
        if self.credential is None or "app" not in self.credential.model_fields_set:
            return None
        return self.credential.app.shared if self.credential.app is not None else False

    @property
    def permissions(self) -> list[str]:
        return self.credential.permissions if self.credential else []

    @property
    def can_write(self) -> bool:
        return "memory:write" in self.permissions

    @property
    def key_expires_at(self) -> datetime | None:
        return self.credential.expires_at if self.credential else None

    @property
    def maker_left(self) -> bool | None:
        return self.credential.maker_left if self.credential else None


class WhoView(_Model):
    kind: str
    name: str | None = None


class StorageView(_Model):
    kind: str
    size_bytes: int
    based_on: str | None = None


class Snapshot(_Model):
    """A restore point for one store."""

    id: str
    store_id: str
    name: str
    name_is_default: bool
    note: str | None = None
    kind: str
    taken_at: datetime
    marked_at: datetime | None = None
    restore_bytes: int
    kept: bool
    kept_by: WhoView | None = None
    kept_at: datetime | None = None
    can_release_keep: bool
    release_removes: bool
    released_keep: bool | None = None
    created_by: WhoView | None = None
    set_ids: list[str]
    stays: str
    stays_until: datetime | None = None
    remove_because: str | None = None
    holds_forgotten: bool
    retained_because: list[str]
    created: bool | None = None
    storage: StorageView


class ScopeView(_Model):
    kind: str
    id: str


class SnapshotScopeView(_Model):
    kind: str
    id: str | None = None


class SetFailedStore(_Model):
    store_id: str
    name: str
    reason: str


class SnapshotSet(_Model):
    """The job that captures a set of restore points across an account."""

    id: str
    scope: SnapshotScopeView
    name: str
    name_is_default: bool
    note: str | None = None
    taken_at: datetime
    created_by: WhoView
    kept: bool
    state: str
    stores: int
    failed: int
    failed_stores: list[SetFailedStore]
    failure_version: str
    next_failure_cursor: str | None = None
    pending_keep: bool | None = None
    stays_until: datetime | None = None


class RestorePick(_Model):
    id: str
    taken_at: datetime | None = None


class RestoreTarget(_Model):
    snapshot: str


class RestoreTotals(_Model):
    stores: int
    restored: int
    waiting: int
    unchanged: int
    skipped: int
    failed: int


class RestoreStore(_Model):
    store_id: str
    name: str
    snapshot: RestorePick
    state: str
    reason: str | None = None


class _RestoreJob(_Model):
    state: str
    dry_run: bool
    reason: str | None = None
    requested_by: WhoView
    requested_at: datetime
    finished_at: datetime | None = None
    undoes: str | None = None
    brings_back_forgotten: bool


class Restore(_RestoreJob):
    """The result of restoring a single store."""

    id: str | None = None
    scope: ScopeView
    target: RestoreTarget
    before: str | None = None
    totals: RestoreTotals
    stores: list[RestoreStore]


class ScopeRestoreTarget(_Model):
    set: str | None = None
    at: datetime | None = None


class ScopeRestoreTotals(RestoreTotals):
    ready: int
    skipped_by_reason: dict[str, int]


class ScopeRestoreStore(_Model):
    store_id: str
    name: str
    snapshot: RestorePick | None = None
    state: str
    reason: str | None = None
    brings_back_forgotten: bool


class ScopeRestore(_RestoreJob):
    """The result of restoring an account, including each store's outcome."""

    id: str
    scope: SnapshotScopeView
    target: ScopeRestoreTarget
    preview: str | None = None
    totals: ScopeRestoreTotals
    stores: list[ScopeRestoreStore]
    next_cursor: str | None = None


class AccessEvent(_Model):
    at: datetime
    kind: Literal["direct", "associative", "reinforcement"]


class Memory(_Model):
    """The full view of a memory. `summary` is None for a ghost; `full_text` is None when the route leaves it out."""

    id: str
    namespace: str
    created_at: datetime
    summary: str | None = None
    full_text: str | None = None
    tags: list[str]
    entities: list[str]
    topics: list[str]
    emotions: list[str]
    phase: Phase
    strength: float
    effective_strength: float
    stability: float
    is_permastore: bool
    retrieved_at: datetime | None = None
    reinforced_at: datetime | None = None
    access_count: int
    edge_count: int
    embedding: EmbeddingState
    saved_by: str
    client: str | None = None
    access_history: list[AccessEvent] | None = None


class NearDuplicate(_Model):
    id: str
    score: float
    summary: str


class NearDuplicates(_Model):
    threshold: float
    matches: list[NearDuplicate]


class StoredMemory(_Model):
    """The answer to a save or a supersede."""

    id: str
    namespace: str
    phase: Phase
    strength: float
    stability: float
    created_at: datetime
    embedding: EmbeddingState
    near_duplicates: NearDuplicates | None = None
    duplicate_check: Literal["skipped"] | None = None
    supersedes: str | None = None


class NewMemory(_Model):
    """One item of `memories.store_many` (schema `StoreMemoryItem`)."""

    summary: str
    full_text: str | None = None
    namespace: str | None = None
    tags: list[str] = []
    entities: list[str] = []
    topics: list[str] = []
    emotions: list[str] = []
    parent_id: str | None = None
    created_at: datetime | None = None


class ExtractedMemory(NewMemory):
    """A memory `client.extract` found in a conversation, not saved yet. `supersedes` is the ID of the
    existing memory it replaces, which `client.ingest` saves it over with `supersede`."""

    supersedes: str | None = None


class ItemError(_Model):
    code: str
    message: str
    field: str | None = None


class BatchItemResult(_Model):
    index: int
    status: Literal["ok", "error"]
    memory: StoredMemory | None = None
    error: ItemError | None = None


class BatchResult(_Model):
    results: list[BatchItemResult]
    stored: int
    errors: int


class CompactHit(_Model):
    """A recall or context hit in the compact form: a short date, the summary, and the full text for the top ones."""

    id: str
    date: str
    summary: str
    full_text: str | None = None
    ref: int = 0
    """Its number in the notes block, from 1; 0 outside an answer."""

    @property
    def day(self) -> str:
        """The UTC date it was made, `YYYY-MM-DD`."""
        return self.date.split()[-1]


class Related(_Model):
    id: str
    edge_type: Literal["parent_child", "associative", "entity", "temporal", "supersedes"]
    weight: float


class FullHit(Memory):
    """A recall hit in the full form: the memory, its score and its edges to other hits."""

    score: float
    related: list[Related]
    explanation: dict[str, Any] | None = None
    ref: int = 0
    """Its number in the notes block, from 1; 0 outside an answer."""

    @property
    def day(self) -> str:
        """The UTC date it was made, `YYYY-MM-DD`."""
        return self.created_at.astimezone(UTC).date().isoformat()


class Recalled(_Model):
    """What a recall found (schemas `CompactRecall` and `FullRecall`): `memories` holds the form `detail` asked for.

    It reads like the list of its hits: iterate over it, index it, take its `len()`, test its truth.
    `Recalled()` is an empty answer. `query` and `namespace` are what the recall asked for, and
    `request_id` is the server's ID of the request. Each hit's `ref` is its number in the notes block.
    """

    memories: list[CompactHit] | list[FullHit] = []
    count: int = 0
    query: str = ""
    namespace: str | None = None
    request_id: str | None = None
    degraded: Literal["model_unavailable", "unavailable"] | None = None
    """`model_unavailable`: the server found these without its model. `unavailable`: an automatic recall
    failed for an outage, so this is empty."""

    @field_validator("memories")
    @classmethod
    def _number(cls, hits: list[CompactHit] | list[FullHit]) -> list[CompactHit] | list[FullHit]:
        return _render.number(hits)  # type: ignore[return-value]  # pyright: ignore[reportReturnType]

    @property
    def ids(self) -> list[str]:
        """The IDs of the hits, in order."""
        return [m.id for m in self.memories]

    def as_prompt(self, *, max_chars: int = 6000, cite: bool = False) -> str:
        """The hits as one notes block for a model to read: summaries only, `<`, `>` and `&` escaped, cut
        at `max_chars` by dropping hits from the end. Empty when there are no hits. With `cite` it asks
        the model to cite the notes it uses by number, like `[2]`, for `cited` to read."""
        return _render.render(self.memories, max_chars=max_chars, cite=cite)

    def __str__(self) -> str:
        return self.as_prompt()

    def cited(self, text: str) -> list[CompactHit | FullHit]:
        """The hits an answer points at by their `[n]` numbers, in their order. This is the model's own
        account: it can be wrong or missing. What was shown is all of the hits."""
        return _render.cited([*self.memories], text)

    def as_search_results(self) -> list[dict[str, Any]]:
        """The hits as Claude `search_result` content blocks (source `knoggin:<id>`, citations on), to put
        in a user message so that Claude's own citations say which memory a sentence used."""
        return _render.search_results(self.memories)

    def __iter__(self) -> Iterator[CompactHit | FullHit]:  # type: ignore[override]  # pyright: ignore[reportIncompatibleMethodOverride]
        return iter(self.memories)

    def __len__(self) -> int:
        return len(self.memories)

    def __getitem__(self, index: int) -> CompactHit | FullHit:
        return self.memories[index]

    def __bool__(self) -> bool:
        return bool(self.memories)


class ModelState(_Model):
    state: Literal["ready", "loading", "downloading", "unavailable"]
    identity: str
    name: str
    bytes_done: int | None = None
    bytes_total: int | None = None
    reason: str | None = None


class EmbeddingProgress(_Model):
    pending: int
    total: int


class NamespaceCount(_Model):
    name: str
    memory_count: int


class Context(_Model):
    """The answer of `GET /v1/context`, the one call an agent makes at the start of a session."""

    default_namespace: str
    namespaces: list[NamespaceCount]
    memories: list[CompactHit]
    model: ModelState
    embedding: EmbeddingProgress
    web_url: str | None = None
    degraded: Literal["model_unavailable"] | None = None

    @field_validator("memories")
    @classmethod
    def _number(cls, hits: list[CompactHit]) -> list[CompactHit]:
        return _render.number(hits)

    def as_prompt(self, *, max_chars: int = 6000, cite: bool = False) -> str:
        """The memories as one notes block, the same as `Recalled.as_prompt`."""
        return _render.render(self.memories, max_chars=max_chars, cite=cite)


class Reinforced(_Model):
    id: str
    strength: float
    stability: float
    phase: Phase
    is_permastore: bool


class Forgotten(_Model):
    id: str
    deleted: bool


class ForgetItem(_Model):
    index: int
    id: str
    deleted: bool


class ForgetManyResult(_Model):
    results: list[ForgetItem]
    deleted: int


class Moved(_Model):
    moved: int
    destination_namespace: str


class SimilarHit(_Model):
    memory: Memory
    score: float


class PhaseThresholds(_Model):
    full_to_summary: float
    summary_to_ghost: float
    ghost_to_delete: float


class NamespacePolicy(_Model):
    """A namespace's decay policy. `namespaces.update_policy` sends all five fields."""

    initial_stability: float
    default_difficulty: float
    phase_thresholds: PhaseThresholds
    permastore_threshold: float
    decay_rate_multiplier: float | None


class WouldChange(_Model):
    full_to_summary: int
    summary_to_ghost: int
    deleted: int


class Namespace(_Model):
    name: str
    created_at: datetime
    memory_count: int
    policy: NamespacePolicy
    would_change: WouldChange | None = None


class PhaseCounts(_Model):
    full: int
    summary: int
    ghost: int


class EmbeddingCounts(_Model):
    ready: int
    pending: int
    failed: int
    none: int


class NamespaceStats(_Model):
    name: str
    memory_count: int
    phase_counts: PhaseCounts
    permastore_count: int
    average_strength: float
    edge_count: int
    embedding: EmbeddingCounts
    text_bytes: int
    oldest_created_at: datetime | None = None
    newest_created_at: datetime | None = None
    policy: NamespacePolicy


class NamespaceDeleted(_Model):
    name: str
    deleted: bool
    memories_deleted: int
    edges_removed: int


class TagCount(_Model):
    tag: str
    count: int


class ImportError(_Model):  # noqa: A001 - the schema's name
    line: int
    code: str
    message: str
    reason: str | None = None


class ImportResult(_Model):
    imported: int
    skipped: int
    errors: list[ImportError]
