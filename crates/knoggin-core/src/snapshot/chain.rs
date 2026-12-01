// SPDX-License-Identifier: AGPL-3.0-only
//! Change files and chains. A store is saved as a full copy plus change files; each change
//! file holds the current copy of every record that changed since the file it is built on,
//! and the IDs of every record removed since. Opening a point applies the change files of
//! its path to the full copy, in order.
//!
//! A change file's content uses the full copy's section-table layout with its own section
//! IDs (16 to 22), so that neither kind decodes as the other: `change_meta`, `namespaces`,
//! `memories`, `vectors`, `edges`, `idempotency`, `removed`. Every list is sorted by key.
//! `ChangeMetaV1` and `RemovedV1` are wire format like the other `V1` structs: never change
//! them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{
    IdempotencyV1, MemoryV1, MetaV1, NamespaceV1, Records, SnapshotError, SnapshotFile,
    SnapshotName, ascending, check_content_format, edge_id, edge_v1, idempotency_v1, keyed,
    memory_v1, namespace_v1, put, put_seq, put_vectors, read_vectors, require, sections, take,
    write_sections,
};
use crate::id::MemoryId;
use crate::ops::ChangeCounters;
use crate::store::Store;

/// Section IDs of a change file, in the order they are written.
const CHANGE_SECTIONS: [u32; 7] = [16, 17, 18, 19, 20, 21, 22];

#[derive(Serialize, Deserialize)]
struct ChangeMetaV1 {
    /// The store's meta after this file, counters included.
    meta: MetaV1,
    /// The file it is built on; equals the `prev` in its file name.
    prev: (u64, u64),
    /// The counters of the state this file applies to.
    prev_content_changes: u64,
    prev_bookkeeping_changes: u64,
    prev_forget_changes: u64,
}

#[derive(Serialize, Deserialize)]
struct RemovedV1 {
    memories: Vec<[u8; 16]>,
    vectors: Vec<[u8; 16]>,
    edges: Vec<([u8; 16], u8, [u8; 16])>,
    namespaces: Vec<u32>,
    idempotency: Vec<String>,
}

/// What a save read from the store: everything touched up to it, and its counters. After
/// a good save, [`Store::clear_dirty`] forgets what it covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyMark {
    seq: u64,
    changes: ChangeCounters,
}

/// The keys in `touched` whose record `present` says exists, and those whose does not.
fn split_touched<K>(
    touched: impl Iterator<Item = K>,
    present: impl Fn(&K) -> bool,
) -> (Vec<K>, Vec<K>) {
    touched.partition(|k| present(k))
}

impl Store {
    /// What has been touched up to now. Taken with the content it covers, in the same read.
    fn dirty_mark(&self) -> DirtyMark {
        DirtyMark {
            seq: self.dirty.seq,
            changes: self.changes,
        }
    }

    /// The full copy's content ([`Store::encode`]) and the mark to clear after a good save,
    /// taken in the same read so that a write landing between them cannot be cleared
    /// without being in the file.
    pub fn encode_full(&self) -> (Vec<u8>, DirtyMark) {
        (self.encode(), self.dirty_mark())
    }

    /// The change content since the last cleared mark, built on `prev` (the last saved
    /// snapshot), and the mark to clear after a good save. Every record touched since is in
    /// it whole, as it is now, or listed as removed.
    pub fn encode_changes(&self, prev: SnapshotName) -> (Vec<u8>, DirtyMark) {
        let d = &self.dirty;
        let (namespaces, gone_namespaces) = split_touched(d.namespaces.keys().copied(), |id| {
            self.namespaces.contains_key(id)
        });
        let (memories, gone_memories) = split_touched(d.memories.keys().copied(), |id| {
            self.memories.contains_key(id)
        });
        let (vectors, gone_vectors) =
            split_touched(d.vectors.keys().copied(), |id| self.vectors.contains(*id));
        let (edges, gone_edges) =
            split_touched(d.edges.keys().copied(), |k| self.graph.get(k).is_some());
        let (entries, gone_entries) =
            split_touched(d.idempotency.keys(), |k| self.idempotency.contains_key(*k));
        let removed = RemovedV1 {
            memories: gone_memories.iter().map(|id| *id.as_bytes()).collect(),
            vectors: gone_vectors.iter().map(|id| *id.as_bytes()).collect(),
            edges: gone_edges
                .iter()
                .map(|k| {
                    (
                        *k.source.as_bytes(),
                        k.edge_type.as_u8(),
                        *k.target.as_bytes(),
                    )
                })
                .collect(),
            namespaces: gone_namespaces.iter().map(|id| id.get()).collect(),
            idempotency: gone_entries.into_iter().cloned().collect(),
        };
        let saved = d.saved;
        let content = write_sections(&CHANGE_SECTIONS, |out, i| match i {
            0 => put(
                out,
                &ChangeMetaV1 {
                    meta: self.meta_v1(env!("CARGO_PKG_VERSION")),
                    prev: (prev.generation(), prev.sequence()),
                    prev_content_changes: saved.content,
                    prev_bookkeeping_changes: saved.bookkeeping,
                    prev_forget_changes: saved.forgets,
                },
            ),
            1 => put_seq(
                out,
                namespaces.len(),
                namespaces
                    .iter()
                    .filter_map(|id| self.namespaces.get(id))
                    .map(namespace_v1),
            ),
            2 => put_seq(
                out,
                memories.len(),
                memories
                    .iter()
                    .filter_map(|id| self.memories.get(id))
                    .map(memory_v1),
            ),
            3 => {
                let vectors: Vec<(MemoryId, &[f32])> = vectors
                    .iter()
                    .filter_map(|id| Some((*id, self.vectors.get(*id)?)))
                    .collect();
                put_vectors(out, self.model.dimensions, &vectors);
            }
            4 => put_seq(
                out,
                edges.len(),
                edges.iter().filter_map(|k| self.graph.get(k)).map(edge_v1),
            ),
            5 => put_seq(
                out,
                entries.len(),
                entries
                    .iter()
                    .filter_map(|k| Some(idempotency_v1(k, self.idempotency.get(*k)?))),
            ),
            _ => put(out, &removed),
        });
        (content, self.dirty_mark())
    }

    /// Forgets everything touched at or before `mark`, and takes its counters as those of
    /// the last saved snapshot. Called under the write lock after a good save; a failed save
    /// changes nothing, so the next one encodes a superset. A mark older than the last one
    /// cleared changes nothing, so saves cleared out of order never move the saved counters
    /// back. Marks are ordered by touch, then by counters: raising the forget counter
    /// touches nothing, and each counter only rises.
    pub fn clear_dirty(&mut self, mark: DirtyMark) {
        fn keep_after<K: Ord>(touched: &mut BTreeMap<K, u64>, mark: u64) {
            touched.retain(|_, seq| *seq > mark);
        }
        let counters = |c: ChangeCounters| (c.content, c.bookkeeping, c.forgets);
        let d = &mut self.dirty;
        if (mark.seq, counters(mark.changes)) < (d.cleared, counters(d.saved)) {
            return;
        }
        d.cleared = mark.seq;
        keep_after(&mut d.memories, mark.seq);
        keep_after(&mut d.vectors, mark.seq);
        keep_after(&mut d.edges, mark.seq);
        keep_after(&mut d.namespaces, mark.seq);
        keep_after(&mut d.idempotency, mark.seq);
        if d.all.is_some_and(|seq| seq <= mark.seq) {
            d.all = None;
        }
        d.saved = mark.changes;
    }

    /// True after a wholesale change (a model change): the next save must be a full copy.
    pub fn needs_base(&self) -> bool {
        self.dirty.all.is_some()
    }

    /// Opens a full copy (its name, content format and content) and the change files of a
    /// path, in path order: each with its file (whose `prev` the content must name) and its
    /// content format. Every check of [`Store::decode`] runs once, on the final state.
    ///
    /// Each change file must be built on the file before it, the first on the full copy,
    /// and the store's three counters must equal those it names. A wrong order, a missing
    /// or extra file, a file from another line, a file renamed to another `prev`, or a full
    /// copy given as a change file or the reverse fails as `Corrupt`.
    pub fn decode_chain(
        base: (SnapshotName, u32, &[u8]),
        changes: impl IntoIterator<Item = (SnapshotFile, u32, Vec<u8>)>,
    ) -> Result<Store, SnapshotError> {
        let (mut at, format, content) = base;
        check_content_format(format)?;
        let mut records = Records::full(content)?;
        for (file, format, content) in changes {
            check_content_format(format)?;
            require(
                file.prev == Some(at),
                "change file not built on the file before it",
            )?;
            records.apply(file, &content)?;
            at = file.name;
        }
        records.into_store()
    }
}

impl Records {
    /// Applies one change file.
    fn apply(&mut self, file: SnapshotFile, content: &[u8]) -> Result<(), SnapshotError> {
        let [
            meta,
            namespaces,
            memories,
            vectors,
            edges,
            idempotency,
            removed,
        ] = sections(content, &CHANGE_SECTIONS)?;
        let change: ChangeMetaV1 = take(meta, "change meta section")?;
        let prev = SnapshotName::new(change.prev.0, change.prev.1)
            .map_err(|_| SnapshotError::Corrupt("change meta section"))?;
        require(file.prev == Some(prev), "prev differs from the file name")?;
        let (now, next) = (&self.meta, &change.meta);
        require(
            (
                now.store_id,
                now.created_ms,
                &now.model_identity,
                now.dimension,
            ) == (
                next.store_id,
                next.created_ms,
                &next.model_identity,
                next.dimension,
            ),
            "change file of another store or model",
        )?;
        require(
            (
                now.content_changes,
                now.bookkeeping_changes,
                now.forget_changes,
            ) == (
                change.prev_content_changes,
                change.prev_bookkeeping_changes,
                change.prev_forget_changes,
            ),
            "change file does not follow the state it applies to",
        )?;
        let namespaces = keyed(
            take(namespaces, "namespaces section")?,
            |n: &NamespaceV1| n.id,
            "namespaces not sorted by id",
        )?;
        let memories = keyed(
            take(memories, "memories section")?,
            |m: &MemoryV1| m.id,
            "memories not sorted by id",
        )?;
        let vectors = keyed(
            read_vectors(vectors, next.dimension)?,
            |v| v.0,
            "vectors not sorted by id",
        )?;
        let edges = keyed(
            take(edges, "edges section")?,
            edge_id,
            "edges not sorted by key",
        )?;
        let idempotency = keyed(
            take(idempotency, "idempotency section")?,
            |e: &IdempotencyV1| e.key.clone(),
            "entries not sorted by key",
        )?;
        let removed: RemovedV1 = take(removed, "removed section")?;
        ascending(removed.memories.iter(), "removed not sorted")?;
        ascending(removed.vectors.iter(), "removed not sorted")?;
        ascending(removed.edges.iter(), "removed not sorted")?;
        ascending(removed.namespaces.iter(), "removed not sorted")?;
        ascending(removed.idempotency.iter(), "removed not sorted")?;

        // Removing what is not there is no error; nothing cascades.
        for id in &removed.memories {
            self.memories.remove(id);
        }
        for id in removed.vectors {
            self.vectors.remove(&MemoryId::from_bytes(id));
        }
        for key in &removed.edges {
            self.edges.remove(key);
        }
        for id in &removed.namespaces {
            self.namespaces.remove(id);
        }
        for key in &removed.idempotency {
            self.idempotency.remove(key);
        }
        self.namespaces.extend(namespaces);
        self.memories.extend(memories);
        self.vectors
            .extend(vectors.into_iter().map(|(id, (_, values))| (id, values)));
        self.edges.extend(edges);
        self.idempotency.extend(idempotency);
        self.meta = change.meta;
        Ok(())
    }
}

/// Figures of the chain a save would extend.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChainStats {
    /// The full copy's size.
    pub base_bytes: u64,
    /// The sizes of the change files on the path.
    pub change_bytes: u64,
    /// How many change files the path holds.
    pub change_files: u32,
    /// How many generations the path spans.
    pub generations: u32,
}

/// The limits of a chain. Constants per mode, not settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainPolicy {
    /// The change bytes of a chain, with [`PER_FILE_BYTES`] for each file, stay at or below
    /// this percentage of the full copy.
    pub change_percent: u64,
    /// At most this many change files on a path.
    pub max_change_files: u32,
    /// At most this many generations on a path; `None` for no limit.
    pub max_generations: Option<u32>,
}

/// What each change file costs on top of its bytes (a request at open, a list entry). A
/// store under twice this size is always saved whole.
pub const PER_FILE_BYTES: u64 = 256 * 1024;

impl ChainPolicy {
    /// The local daemon: opening a chain unwraps keys locally, so generations are not capped.
    pub const LOCAL: Self = Self {
        change_percent: 50,
        max_change_files: 256,
        max_generations: None,
    };
    /// A server's host.
    pub const SERVER: Self = Self {
        change_percent: 50,
        max_change_files: 256,
        max_generations: Some(32),
    };
    /// The broker doubles the cost and file allowances and allows one extra generation,
    /// the most that an open can unwrap.
    pub const BROKER: Self = Self {
        change_percent: 100,
        max_change_files: 512,
        max_generations: Some(33),
    };
}

/// Why a save must be a full copy instead of a change file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebaseReason {
    /// The change bytes would pass the policy's share of the full copy.
    Cost,
    /// The path would hold too many change files.
    Files,
    /// The path would span too many generations.
    Generations,
}

/// Whether a change file of `next_len` bytes on `chain` breaks `policy`. `new_generation`
/// says the file is the first of a generation that is not on the path yet.
pub fn must_rebase(
    policy: &ChainPolicy,
    chain: &ChainStats,
    next_len: u64,
    new_generation: bool,
) -> Option<RebaseReason> {
    let files = u64::from(chain.change_files) + 1;
    let cost = u128::from(chain.change_bytes)
        + u128::from(next_len)
        + u128::from(PER_FILE_BYTES) * u128::from(files);
    if cost * 100 > u128::from(chain.base_bytes) * u128::from(policy.change_percent) {
        return Some(RebaseReason::Cost);
    }
    if files > u64::from(policy.max_change_files) {
        return Some(RebaseReason::Files);
    }
    let generations = chain.generations.saturating_add(u32::from(new_generation));
    if policy.max_generations.is_some_and(|max| generations > max) {
        return Some(RebaseReason::Generations);
    }
    None
}

#[cfg(test)]
mod tests;
