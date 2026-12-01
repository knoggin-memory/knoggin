# knoggin-core: the foundation contract

What each module holds, and the rules the store code keeps.

## Modules

| Module | Holds |
| --- | --- |
| `id` | `StoreId`, `MemoryId`, `UserId` (UUID newtypes, `Default` = nil), `NamespaceId(u32)` |
| `time` | `Timestamp` (ms; serde as RFC 3339 with ms, `MIN_API`/`MAX_API`), `elapsed_days`, `MILLIS_PER_DAY` |
| `sensitive` | `Sensitive<T>`. In a derived utoipa schema mark the field `#[schema(inline)]` |
| `error` | `EngineError` (six variants), `ErrorCode`. `Debug` prints code and field only |
| `model` | `Memory`, `Namespace`, `NamespacePolicy`, `PhaseThresholds`, `Edge`, `EdgeKey`, `EdgeType`, `Tag`, `Labels`, `Phase`, `EmbeddingState`, `AccessEvent`, `AccessKind`, `tag_terms` |
| `model::limits` | Every limit, default and engine constant; `validate_content` (the checks of a save that need no store), `validate_tags`, `validate_labels`, `validate_namespace_name`, `validate_created_at`, `truncate_summary` |
| `model::markup` | `scan_client_markup`, `reject_client_markup` |
| `ops` | Request and result types of every operation (see the file header for the rules) |
| `embed` | `EmbeddingProvider`, `ModelIdentity`, `EmbedError`, `document_text`, `document_text_from_parts`, `QUERY_PREFIX`, `query_text` |
| `decay::fsrs` | `retrievability`, `stability_increase`, `review_stability` (quality 1 rule included), `effective_retrievability` |
| `graph` | `Graph` (edges by key, adjacency, `degree`, `joined`), `spreading_edge_factor`, `fan_strength` |
| `graph::bonus` | `Store::raw_strength`, `strengths` (raw and effective, used by the pipeline and the sweep), `connection_bonus` |
| `graph::activation` | `Store::spreading_activation` (seeds, namespace, depth, now) -> `Spread` (activated, trace seeds and spreads) |
| `rif` | `rif_edge_factor`, `rif_activation`, `plasticity_multiplier`; `Store::rif_suppressions` |
| `search::pipeline` | `Store::recall`, `resolve_namespace` (name or `default`), `successors` (supersedes walk), `compact_hits`, `HardFilter` |
| `store::read` | `get_memory`, `find_similar`, `list_memories`, `list_namespaces`, `list_tags`, `namespace_stats`, `context` |
| `search::vector` | `VectorTable` (`insert`, `remove` = swap-remove, `get`, `iter`, `top_k`), `dot`, `is_valid_vector` |
| `search::fts` | `FtsIndex` (`upsert`, `remove`, `set_namespace`, `search`, `docs`), `match_query`, `FtsError`. The tags column holds plain tags only, no label terms (as recalld's native path; the ranking fixture needs it) |
| `search::entity` | `canonicalize_entity`, `entity_overlap` (Jaccard), `EntityIndex` |
| `search::tags` | `TagIndex` (plain tags only; `counts`) |
| `store` | `Store` (fields `pub(crate)`), `Store::create(id, model, now)`, accessors, `memory_view`, `summary`, `changes`, `estimated_bytes`, `IdempotencyEntry`, `NamespaceCounts` |
| `store::index` | The index-maintenance helpers below, `rebuild_indexes_for_test`, `index_snapshot_for_test` |
| `store::write` | `store_memory`, `store_memories`, `supersede_memory`, `reinforce_memory`, `forget_memory(s)`, `move_memories`, `record_access`; `pub(crate) note_client_write` |
| `store::namespaces` | `create_namespace`, `update_namespace_policy`, `delete_namespace`; `pub(crate) namespace_view` |
| `store::queue` | `pending_embeddings`, `apply_embedding`, `fail_embedding`, `adopt_model`, `on_open` |
| `store::idempotency` | `run_idempotent`; `request_hash_input` (re-exported as `store::request_hash_input`: the host SHA-256es it with aws-lc-rs) |
| `graph::links` | Automatic entity, temporal and semantic links; the duplicate report |
| `decay::sweep` | `plan_phase`, `PhaseStep`, `Store::sweep`, `would_change` (policy dry run) |
| `snapshot` | `Store::encode` / `encode_as` (hidden, for frozen fixtures) / `decode(content_format, bytes)` (content format 1, rebuilds every index via `rebuild_indexes`), `WRITE`/`MIN`/`MAX_CONTENT_FORMAT`, `check_content_format`, `SnapshotError` (`Corrupt`, `FormatTooNew`; `lock_reason`), `SnapshotName`, `SnapshotObject { name, prev, last_modified, size_bytes }` (`prev` is `None` for a full copy), `RetainedBecause`, `thin(objects, &ThinRules { newest, restore, floor, pending, marks, abandoned, retention_days }, now)` (a path from at or above the floor that crosses below it is not a point; only the recorded newest's walk protects ancestors below the floor. Retained points and protected walks give their ancestors `chain` where no label applies. A non-point that would top a retention window is `waiting` for that window up to the retention horizon, with the window's points keeping their labels; other non-points wait up to 24 hours unless a rule removes them; the caller deletes highest name first; `abandoned` lists the uploads of restores cleared without their commit, as `AbandonedName { name, remove_at_ms }`: removed at that time, never `newest`, never an undo point), `Mark { name, kind, kept, keep_until_ms, delete_due_ms }`, `MarkKind` (`Auto`, `Manual`, `BeforeRestore`), `BEFORE_RESTORE_HELD`, `HOUR_MS`, `UNDO_WINDOW_MS`. A new derived index needs no change here as long as `rebuild_indexes` builds it |
| `transfer` | `TransferRecord` and its line types, `ExportCursor`, `ExportPage`, `OnConflict`, `ImportOutcome`, `export_page`, `import_record` |
| `testing` | `FakeProvider` (`new` = `fake-64`, `with_dim(768)` = `fake-768`), `StoreBuilder` (namespaces, memories, vectors, edges as given; no linking), `memory` (a plain `Full` memory for tests) |

## Index maintenance (`store/index.rs`, all `pub(crate)`)

Change memories, edges, vectors, namespaces and idempotency entries only through these.
They keep the tag, entity and full-text indexes, the per-namespace creation-time index
(`by_created`: the candidates of automatic links and duplicate reports), the vector table,
the graph, the per-namespace counts, `estimated_bytes` and the idempotency purge in step.

- `insert_memory(memory, Option<&[f32]>) -> bool`
- `update_memory(id, |m| ...) -> Option<R>`: any change; reindexes what changed, drops the
  vector when the embedding is no longer `Ready`, purges idempotency when it becomes a ghost
- `fade_to_summary(id, now)`, `fade_to_ghost(id, now)`, `move_memory(id, ns)`, `remove_memory(id) -> (Memory, edges)`
- `attach_vector(id, &[f32])` (sets `Ready`, failures 0), `reset_vectors(model)` (model change: all vectors go, non-ghosts `Pending`)
- `insert_edge(edge)`, `remove_edges_where(pred)`
- `allocate_namespace_id()`, `insert_namespace(ns)`, `remove_namespace(id)` (empty only)
- `insert_idempotency(key, entry)`, `remove_idempotency(key)`
- `rebuild_indexes()` (load path), `estimate_from_scratch()`

Invariants: a vector exists exactly when the embedding is `Ready`; a ghost has no text, tags,
labels, vector or index entries; an edge joins two existing memories; `counts` has an entry
per namespace. The index-equivalence test takes `index_snapshot_for_test(queries)` (which
includes the entity postings and the vector table's ID-to-slot map), calls
`rebuild_indexes_for_test()`, takes another and asserts equality; then it asserts that
`invariant_violations_for_test()` is empty, since a rebuild cannot restore those rules.

Not done by the helpers: change counters, `last_write_at`/`last_write_client`, and the
automatic links. The operations set those.

## Adding to the store

Add files with their own `impl Store` blocks and one `mod` line in the parent. The snapshot
round-trip property test is `tests/snapshot_round_trip.rs`, sharing the generator in
`tests/support/`.

Reads record nothing. `recall` returns `hits` (kind per hit) for `record_access`; for
`get_memory` the host passes the memory as `direct`, for `find_similar` the items as
`associative`. Every read takes `now` as its last argument.

Every write takes `now` (and a client write `ctx: &WriteContext`) as its last arguments.
