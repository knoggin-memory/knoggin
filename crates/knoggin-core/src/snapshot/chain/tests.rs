// SPDX-License-Identifier: AGPL-3.0-only
use serde_json::json;

use super::*;
use crate::embed::EmbeddingProvider;
use crate::id::{NamespaceId, StoreId};
use crate::model::{Edge, EdgeKey, EdgeType, EmbeddingState, NamespacePolicy};
use crate::ops::{ForgetMemory, UpdatePolicy};
use crate::snapshot::{NameError, path};
use crate::store::IdempotencyEntry;
use crate::store::write::tests::{T0, ctx, mid, namespace, req, save, store, t, vector};
use crate::testing::FakeProvider;
use crate::transfer::{OnConflict, TransferRecord};

const KIB: u64 = 1024;

fn name(sequence: u64) -> SnapshotName {
    SnapshotName::new(1, sequence).unwrap()
}

/// A full copy and the change files saved on it since, as a host keeps them.
struct Chain {
    base: Vec<u8>,
    files: Vec<(SnapshotFile, u32, Vec<u8>)>,
    tip: SnapshotName,
}

impl Chain {
    /// Saves a full copy of `s` as name 1.
    fn begin(s: &mut Store) -> Self {
        let (base, mark) = s.encode_full();
        s.clear_dirty(mark);
        Self {
            base,
            files: Vec::new(),
            tip: name(1),
        }
    }

    /// Saves a change file of `s` on the tip.
    fn save(&mut self, s: &mut Store) {
        let next = name(self.tip.sequence() + 1);
        let (content, mark) = s.encode_changes(self.tip);
        let file = SnapshotFile {
            name: next,
            prev: Some(self.tip),
        };
        self.files.push((file, 1, content));
        s.clear_dirty(mark);
        self.tip = next;
    }

    fn open(&self) -> Result<Store, SnapshotError> {
        Store::decode_chain((name(1), 1, &self.base), self.files.clone())
    }

    /// Opens the chain and requires the same bytes as `live`.
    fn reopens_as(&self, live: &Store) -> Store {
        let opened = self.open().unwrap();
        assert_eq!(opened.encode(), live.encode());
        assert!(opened.invariant_violations_for_test().is_empty());
        opened
    }
}

fn corrupt(result: Result<Store, SnapshotError>) -> &'static str {
    match result {
        Err(SnapshotError::Corrupt(what)) => what,
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

/// What the store has marked since the last cleared save.
#[derive(Debug, Default, PartialEq)]
struct Touched {
    memories: Vec<MemoryId>,
    vectors: Vec<MemoryId>,
    edges: Vec<EdgeKey>,
    namespaces: Vec<u32>,
    idempotency: Vec<String>,
}

fn touched(s: &Store) -> Touched {
    let d = &s.dirty;
    Touched {
        memories: d.memories.keys().copied().collect(),
        vectors: d.vectors.keys().copied().collect(),
        edges: d.edges.keys().copied().collect(),
        namespaces: d.namespaces.keys().map(|n| n.get()).collect(),
        idempotency: d.idempotency.keys().cloned().collect(),
    }
}

/// Clears what is marked so the next step starts from nothing.
fn saved(s: &mut Store) {
    s.clear_dirty(s.dirty_mark());
}

fn edge(a: u16, b: u16) -> Edge {
    Edge {
        source: mid(a),
        target: mid(b),
        edge_type: EdgeType::Entity,
        weight: 0.5,
        auto_created: true,
        created_at: t(T0),
    }
}

fn entry(ids: Vec<MemoryId>) -> IdempotencyEntry {
    IdempotencyEntry {
        request_hash: [1; 32],
        created_at: t(T0),
        response: b"{\"summary\":\"secret text\"}".to_vec(),
        text_ids: ids,
    }
}

fn import_namespace(name: &str, multiplier: f32) -> TransferRecord {
    let policy = NamespacePolicy {
        decay_rate_multiplier: Some(multiplier),
        ..NamespacePolicy::default()
    };
    serde_json::from_value(json!({ "type": "namespace", "name": name, "policy": policy })).unwrap()
}

fn removed(content: &[u8]) -> RemovedV1 {
    let parts = sections(content, &CHANGE_SECTIONS).unwrap();
    postcard::from_bytes(parts[6]).unwrap()
}

#[test]
fn each_mutator_marks_its_records() {
    let mut s = store();
    saved(&mut s);
    s.store_memory(
        req(json!({ "summary": "alpha" })),
        mid(1),
        Some(vector("alpha")),
        &ctx(),
        t(T0),
    )
    .unwrap();
    assert_eq!(
        touched(&s),
        Touched {
            memories: vec![mid(1)],
            vectors: vec![mid(1)],
            ..Touched::default()
        },
        "insert_memory with a vector"
    );
    save(&mut s, 2, "beta");
    saved(&mut s);

    assert!(s.insert_edge(edge(1, 2)));
    assert_eq!(touched(&s).edges, [edge(1, 2).key()], "insert_edge");
    saved(&mut s);

    s.update_memory(mid(2), |m| m.stability = 9.0);
    assert_eq!(touched(&s).memories, [mid(2)], "update_memory");
    saved(&mut s);

    assert!(s.attach_vector(mid(2), &vector("beta")));
    let t2 = touched(&s);
    assert_eq!(
        (t2.memories, t2.vectors),
        (vec![mid(2)], vec![mid(2)]),
        "attach_vector"
    );
    saved(&mut s);

    assert!(s.fade_to_summary(mid(2), t(T0)));
    assert_eq!(touched(&s).memories, [mid(2)], "fade_to_summary");
    saved(&mut s);

    namespace(&mut s, "work");
    let work = s.namespace_by_name("work").unwrap().id;
    assert_eq!(touched(&s).namespaces, [work.get()], "insert_namespace");
    saved(&mut s);

    assert!(s.move_memory(mid(2), work));
    assert_eq!(touched(&s).memories, [mid(2)], "move_memory");
    saved(&mut s);

    let policy = UpdatePolicy {
        name: "work".into(),
        policy: NamespacePolicy {
            decay_rate_multiplier: Some(2.0),
            ..NamespacePolicy::default()
        },
        dry_run: false,
    };
    s.update_namespace_policy(policy, &ctx(), t(T0)).unwrap();
    assert_eq!(touched(&s).namespaces, [work.get()], "the policy write");
    saved(&mut s);

    let record = import_namespace("empty", 3.0);
    s.import_record(record, OnConflict::Error, t(T0)).unwrap();
    saved(&mut s);
    let record = import_namespace("empty", 4.0);
    s.import_record(record, OnConflict::Error, t(T0)).unwrap();
    let empty = s.namespace_by_name("empty").unwrap().id;
    assert_eq!(
        touched(&s).namespaces,
        [empty.get()],
        "the policy write of an import"
    );
    saved(&mut s);

    assert!(s.remove_namespace(empty).is_some());
    assert_eq!(touched(&s).namespaces, [empty.get()], "remove_namespace");
    saved(&mut s);

    s.insert_idempotency("k".into(), entry(vec![]));
    assert_eq!(touched(&s).idempotency, ["k"], "insert_idempotency");
    saved(&mut s);
    assert!(s.remove_idempotency("k").is_some());
    assert_eq!(touched(&s).idempotency, ["k"], "remove_idempotency");
    saved(&mut s);

    let gone = s.remove_edges_where(|e| e.key() == edge(1, 2).key());
    assert_eq!(gone.len(), 1);
    assert_eq!(touched(&s).edges, [edge(1, 2).key()], "remove_edges_where");
    saved(&mut s);

    assert!(s.fade_to_ghost(mid(1), t(T0)));
    let t1 = touched(&s);
    assert_eq!(
        (t1.memories, t1.vectors),
        (vec![mid(1)], vec![mid(1)]),
        "fade_to_ghost"
    );
    saved(&mut s);

    assert!(s.remove_memory(mid(1)).is_some());
    assert_eq!(touched(&s).memories, [mid(1)], "remove_memory");
    saved(&mut s);

    assert!(!s.needs_base());
    s.adopt_model(FakeProvider::with_dim(32).identity().clone());
    assert!(s.needs_base(), "reset_vectors");
}

#[test]
fn a_ghost_drops_the_entries_that_carry_its_text_in_the_change_file() {
    let mut s = store();
    save(&mut s, 1, "secret text");
    s.insert_idempotency("carries".into(), entry(vec![mid(1)]));
    s.insert_idempotency("plain".into(), entry(vec![]));
    let mut chain = Chain::begin(&mut s);
    assert!(s.fade_to_ghost(mid(1), t(T0)));
    assert_eq!(touched(&s).idempotency, ["carries"]);
    chain.save(&mut s);
    assert_eq!(removed(&chain.files[0].2).idempotency, ["carries"]);
    let opened = chain.reopens_as(&s);
    assert!(!opened.idempotency.contains_key("carries"));
    assert!(opened.idempotency.contains_key("plain"));
}

#[test]
fn a_memory_that_is_no_longer_ready_loses_its_vector_in_the_change_file() {
    let mut s = store();
    s.store_memory(
        req(json!({ "summary": "alpha" })),
        mid(1),
        Some(vector("alpha")),
        &ctx(),
        t(T0),
    )
    .unwrap();
    let mut chain = Chain::begin(&mut s);
    s.update_memory(mid(1), |m| m.embedding = EmbeddingState::Failed);
    assert_eq!(touched(&s).vectors, [mid(1)]);
    chain.save(&mut s);
    assert_eq!(removed(&chain.files[0].2).vectors, [*mid(1).as_bytes()]);
    assert!(chain.reopens_as(&s).vector(mid(1)).is_none());
}

#[test]
fn removing_a_memory_lists_each_of_its_edges() {
    let mut s = store();
    for n in 1..=3 {
        save(&mut s, n, "alpha");
    }
    assert!(s.insert_edge(edge(1, 2)));
    assert!(s.insert_edge(edge(3, 1)));
    assert!(s.insert_edge(edge(2, 3)));
    let mut chain = Chain::begin(&mut s);
    let keys: Vec<EdgeKey> = s.graph().edges_of(mid(1)).map(Edge::key).collect();
    assert!(keys.contains(&edge(1, 2).key()) && keys.contains(&edge(3, 1).key()));
    let left = s.graph().len() - keys.len();
    assert!(s.remove_memory(mid(1)).is_some());
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(touched(&s).edges, sorted);
    chain.save(&mut s);
    let gone = removed(&chain.files[0].2);
    assert_eq!(gone.memories, [*mid(1).as_bytes()]);
    assert_eq!(gone.edges.len(), keys.len());
    assert_eq!(chain.reopens_as(&s).graph().len(), left);
}

#[test]
fn forgotten_text_does_not_return_after_a_chain_reopen() {
    let mut s = store();
    namespace(&mut s, "work");
    s.store_memory(
        req(json!({ "summary": "secret text one", "fullText": "secret full text" })),
        mid(1),
        Some(vector("secret text one")),
        &ctx(),
        t(T0),
    )
    .unwrap();
    save(&mut s, 2, "kept memory");
    s.store_memory(
        req(json!({ "summary": "secret text two", "parentId": mid(2) })),
        mid(3),
        Some(vector("secret text two")),
        &ctx(),
        t(T0),
    )
    .unwrap();
    assert!(s.insert_edge(edge(1, 2)));
    s.insert_idempotency("one".into(), entry(vec![mid(1)]));
    s.insert_idempotency("three".into(), entry(vec![mid(3)]));
    let mut chain = Chain::begin(&mut s);
    assert!(chain.base.windows(6).any(|w| w == b"secret"));

    // The forget removes memory 1 with its vector, edge and entry; memory 3 becomes a
    // ghost, which drops its vector and its entry.
    let forget = ForgetMemory {
        id: mid(1),
        namespace: None,
    };
    s.forget_memory(forget, &ctx(), t(T0)).unwrap();
    assert!(s.fade_to_ghost(mid(3), t(T0)));
    chain.save(&mut s);
    let opened = chain.reopens_as(&s);
    assert!(
        !opened.encode().windows(6).any(|w| w == b"secret"),
        "forgotten text is back"
    );
    assert!(opened.memory(mid(1)).is_none() && opened.vector(mid(3)).is_none());
}

#[test]
fn a_record_created_and_removed_between_saves_is_listed_as_removed() {
    let mut s = store();
    let mut chain = Chain::begin(&mut s);
    save(&mut s, 5, "short lived");
    let forget = ForgetMemory {
        id: mid(5),
        namespace: None,
    };
    s.forget_memory(forget, &ctx(), t(T0)).unwrap();
    chain.save(&mut s);
    assert_eq!(removed(&chain.files[0].2).memories, [*mid(5).as_bytes()]);
    chain.reopens_as(&s);
}

#[test]
fn a_model_change_needs_a_full_copy_until_one_is_saved() {
    let mut s = store();
    save(&mut s, 1, "alpha");
    let before = s.dirty_mark();
    s.adopt_model(FakeProvider::with_dim(32).identity().clone());
    s.clear_dirty(before);
    assert!(
        s.needs_base(),
        "a save from before the change does not clear it"
    );
    s.clear_dirty(s.dirty_mark());
    assert!(!s.needs_base());
}

#[test]
fn writes_during_a_save_go_into_the_next_change_file() {
    let mut s = store();
    save(&mut s, 1, "alpha");
    let mut chain = Chain::begin(&mut s);
    save(&mut s, 2, "beta");
    // Encoded under the read lock; the upload runs while memory 1 changes and 3 lands.
    let (content, mark) = s.encode_changes(chain.tip);
    s.update_memory(mid(1), |m| m.stability = 7.0);
    save(&mut s, 3, "gamma");
    s.clear_dirty(mark);
    chain.files.push((
        SnapshotFile {
            name: name(2),
            prev: Some(name(1)),
        },
        1,
        content,
    ));
    chain.tip = name(2);
    assert_eq!(touched(&s).memories, [mid(1), mid(3)]);
    chain.save(&mut s);
    chain.reopens_as(&s);
}

#[test]
fn a_full_copy_carries_the_mark_of_its_own_content() {
    let mut s = store();
    save(&mut s, 1, "alpha");
    // Encoded under one read: memory 2 lands during the upload and is not in the file.
    let (base, mark) = s.encode_full();
    save(&mut s, 2, "beta");
    s.clear_dirty(mark);
    assert_eq!(touched(&s).memories, [mid(2)]);
    let mut chain = Chain {
        base,
        files: Vec::new(),
        tip: name(1),
    };
    chain.save(&mut s);
    chain.reopens_as(&s);
}

#[test]
fn a_mark_older_than_the_last_cleared_one_changes_nothing() {
    let mut s = store();
    save(&mut s, 1, "alpha");
    let mut chain = Chain::begin(&mut s);
    save(&mut s, 2, "beta");
    // A save on the full copy whose answer is late; the next save, on the same file, is
    // cleared first.
    let (_, late) = s.encode_changes(chain.tip);
    save(&mut s, 3, "gamma");
    chain.save(&mut s);
    let after = s.dirty.saved;
    s.clear_dirty(late);
    assert_eq!(s.dirty.saved, after, "saved counters never move back");
    save(&mut s, 4, "delta");
    assert_eq!(touched(&s).memories, [mid(4)]);
    chain.save(&mut s);
    chain.reopens_as(&s);
}

#[test]
fn a_late_mark_of_the_same_touch_with_lower_counters_changes_nothing() {
    let mut s = store();
    save(&mut s, 1, "alpha");
    let mut chain = Chain::begin(&mut s);
    save(&mut s, 2, "beta");
    // Raising the forget counter touches nothing: both marks carry the same touch.
    let (_, early) = s.encode_changes(chain.tip);
    s.raise_forgets(s.changes().forgets + 1);
    chain.save(&mut s);
    let after = s.dirty.saved;
    assert_eq!(after, s.changes());
    s.clear_dirty(early);
    assert_eq!(s.dirty.saved, after, "saved counters never move back");
    // Clearing the same mark again changes nothing either.
    s.clear_dirty(s.dirty_mark());
    assert_eq!(s.dirty.saved, after);
}

#[test]
fn a_change_file_applies_only_in_its_place() {
    let mut s = store();
    save(&mut s, 1, "alpha");
    let mut chain = Chain::begin(&mut s);
    save(&mut s, 2, "beta");
    chain.save(&mut s);
    save(&mut s, 3, "gamma");
    chain.save(&mut s);
    chain.reopens_as(&s);
    let [c1, c2] = [chain.files[0].clone(), chain.files[1].clone()];
    let base = (name(1), 1, chain.base.as_slice());
    let follow = "change file does not follow the state it applies to";
    let link = "change file not built on the file before it";
    assert_eq!(
        corrupt(Store::decode_chain(base, [c2.clone(), c1.clone()])),
        link
    );
    assert_eq!(corrupt(Store::decode_chain(base, [c2.clone()])), link);
    let renamed = |c: &(SnapshotFile, u32, Vec<u8>)| {
        (
            SnapshotFile {
                prev: Some(name(1)),
                ..c.0
            },
            c.1,
            c.2.clone(),
        )
    };
    assert_eq!(
        corrupt(Store::decode_chain(base, [renamed(&c2)])),
        "prev differs from the file name"
    );
    // Named as the file before, the counters still tell.
    let mut skipped = c2.clone();
    let mut parts: Vec<Vec<u8>> = sections(&skipped.2, &CHANGE_SECTIONS)
        .unwrap()
        .map(<[u8]>::to_vec)
        .to_vec();
    let mut meta: ChangeMetaV1 = postcard::from_bytes(&parts[0]).unwrap();
    meta.prev = (1, 1);
    parts[0] = postcard::to_allocvec(&meta).unwrap();
    skipped.2 = write_sections(&CHANGE_SECTIONS, |out, i| out.extend_from_slice(&parts[i]));
    skipped.0.prev = Some(name(1));
    assert_eq!(corrupt(Store::decode_chain(base, [skipped])), follow);
    meta.prev = (1, 2);
    meta.prev_content_changes += 1;
    parts[0] = postcard::to_allocvec(&meta).unwrap();
    let wrong = write_sections(&CHANGE_SECTIONS, |out, i| out.extend_from_slice(&parts[i]));
    assert_eq!(
        corrupt(Store::decode_chain(base, [c1.clone(), (c2.0, 1, wrong)])),
        follow
    );
    assert_eq!(
        corrupt(Store::decode_chain(base, [c1.clone(), c1.clone()])),
        link
    );
    // Built on another full copy of the same state.
    assert_eq!(
        corrupt(Store::decode_chain((name(9), 1, &chain.base), [c1.clone()])),
        link
    );
    // A full copy given as a change file, and the reverse.
    assert_eq!(
        corrupt(Store::decode_chain(base, [(c1.0, 1, chain.base.clone())])),
        "section table"
    );
    assert_eq!(corrupt(Store::decode(1, &c1.2)), "section table");
    // A change file of another store.
    let mut other = Store::create(
        StoreId::from_bytes([9; 16]),
        FakeProvider::new().identity().clone(),
        t(0),
    );
    other.clear_dirty(other.dirty_mark());
    save(&mut other, 1, "alpha");
    let (content, _) = other.encode_changes(name(1));
    assert_eq!(
        corrupt(Store::decode_chain(base, [(c1.0, 1, content)])),
        "change file of another store or model"
    );
    // A newer content format.
    assert_eq!(
        Store::decode_chain(base, [(c1.0, 2, c1.2.clone())]).unwrap_err(),
        SnapshotError::FormatTooNew(2)
    );
}

#[test]
fn a_file_of_another_line_with_the_same_counters_is_refused() {
    let mut s = store();
    save(&mut s, 1, "alpha");
    let mut chain = Chain::begin(&mut s);
    // A stale writer saves one memory on the full copy; the next open saves another.
    let mut stale = chain.open().unwrap();
    save(&mut stale, 9, "late");
    let (content, _) = stale.encode_changes(name(1));
    let side = SnapshotFile {
        name: name(9),
        prev: Some(name(1)),
    };
    save(&mut s, 2, "beta");
    chain.save(&mut s);
    save(&mut s, 3, "gamma");
    chain.save(&mut s);
    chain.reopens_as(&s);
    // Its counters match those the next file names, but it is not that file's prev.
    let next = chain.files[1].clone();
    assert_eq!(
        corrupt(Store::decode_chain(
            (name(1), 1, &chain.base),
            [(side, 1, content.clone()), next]
        )),
        "change file not built on the file before it"
    );
    // On its own it is a valid point of its line.
    let opened = Store::decode_chain((name(1), 1, &chain.base), [(side, 1, content)]).unwrap();
    assert_eq!(opened.encode(), stale.encode());
}

#[test]
fn applying_a_file_twice_or_removing_what_is_gone_changes_nothing() {
    let mut s = store();
    save(&mut s, 1, "alpha");
    let mut chain = Chain::begin(&mut s);
    let forget = ForgetMemory {
        id: mid(1),
        namespace: None,
    };
    s.forget_memory(forget, &ctx(), t(T0)).unwrap();
    save(&mut s, 2, "beta");
    chain.save(&mut s);
    let (file, _, content) = &chain.files[0];
    let mut records = Records::full(&chain.base).unwrap();
    let m = &records.meta;
    let before = (m.content_changes, m.bookkeeping_changes, m.forget_changes);
    records.apply(*file, content).unwrap();
    // With the counters put back, the same file applies again to the same records; the
    // memory it removes is gone by then.
    let m = &mut records.meta;
    (m.content_changes, m.bookkeeping_changes, m.forget_changes) = before;
    records.apply(*file, content).unwrap();
    assert_eq!(records.into_store().unwrap().encode(), s.encode());
}

#[test]
fn a_store_under_512_kib_is_always_saved_whole() {
    for base in [0, 1, 100 * KIB, 512 * KIB - 1, 512 * KIB] {
        let chain = ChainStats {
            base_bytes: base,
            ..ChainStats::default()
        };
        for policy in [ChainPolicy::LOCAL, ChainPolicy::SERVER] {
            assert_eq!(
                must_rebase(&policy, &chain, 1, false),
                Some(RebaseReason::Cost),
                "{base}"
            );
        }
    }
}

#[test]
fn each_rebase_rule_at_its_edge() {
    let mib = 1024 * KIB;
    // Cost: change bytes, the next file and 256 KiB per file up to half the full copy.
    let chain = ChainStats {
        base_bytes: 8 * mib,
        change_bytes: mib,
        change_files: 1,
        generations: 1,
    };
    let room = 4 * mib - mib - 2 * PER_FILE_BYTES;
    assert_eq!(must_rebase(&ChainPolicy::SERVER, &chain, room, false), None);
    assert_eq!(
        must_rebase(&ChainPolicy::SERVER, &chain, room + 1, false),
        Some(RebaseReason::Cost)
    );
    // Files: 256 change files at most.
    let big = ChainStats {
        base_bytes: 1 << 40,
        change_files: 255,
        ..chain
    };
    assert_eq!(must_rebase(&ChainPolicy::LOCAL, &big, 1, false), None);
    let full = ChainStats {
        change_files: 256,
        ..big
    };
    assert_eq!(
        must_rebase(&ChainPolicy::LOCAL, &full, 1, false),
        Some(RebaseReason::Files)
    );
    // Generations: 32 on a server, none locally.
    let old = ChainStats {
        generations: 32,
        ..big
    };
    assert_eq!(must_rebase(&ChainPolicy::SERVER, &old, 1, false), None);
    assert_eq!(
        must_rebase(&ChainPolicy::SERVER, &old, 1, true),
        Some(RebaseReason::Generations)
    );
    let older = ChainStats {
        generations: 1_000,
        ..big
    };
    assert_eq!(must_rebase(&ChainPolicy::LOCAL, &older, 1, true), None);
}

#[test]
fn the_broker_accepts_one_more_file_than_the_host_writes() {
    let mib = 1024 * KIB;
    let edges = [
        // At the cost edge.
        ChainStats {
            base_bytes: 8 * mib,
            change_bytes: 4 * mib - 2 * PER_FILE_BYTES,
            change_files: 1,
            generations: 1,
        },
        // At the file edge.
        ChainStats {
            base_bytes: 1 << 40,
            change_bytes: 0,
            change_files: 256,
            generations: 1,
        },
        // At the generation edge.
        ChainStats {
            base_bytes: 1 << 40,
            change_bytes: 0,
            change_files: 1,
            generations: 32,
        },
    ];
    for chain in edges {
        assert!(
            must_rebase(&ChainPolicy::SERVER, &chain, 1, true).is_some(),
            "{chain:?}"
        );
        assert_eq!(
            must_rebase(&ChainPolicy::BROKER, &chain, 1, true),
            None,
            "{chain:?}"
        );
        // One more file in the same generation still fits the broker limits.
        let after = ChainStats {
            change_bytes: chain.change_bytes + 1,
            change_files: chain.change_files + 1,
            generations: chain.generations + 1,
            ..chain
        };
        assert_eq!(
            must_rebase(&ChainPolicy::BROKER, &after, 1, false),
            None,
            "{chain:?}"
        );
    }
}

#[test]
fn a_thirty_fourth_generation_would_exceed_the_broker_header_limit() {
    let chain = ChainStats {
        base_bytes: 1 << 40,
        change_bytes: 0,
        change_files: 32,
        generations: 33,
    };
    assert_eq!(must_rebase(&ChainPolicy::BROKER, &chain, 1, false), None);
    assert_eq!(
        must_rebase(&ChainPolicy::BROKER, &chain, 1, true),
        Some(RebaseReason::Generations)
    );
}

#[test]
fn file_names_of_both_kinds() {
    let full = SnapshotFile {
        name: SnapshotName::new(3, 42).unwrap(),
        prev: None,
    };
    let change = SnapshotFile {
        name: SnapshotName::new(4, 1).unwrap(),
        prev: Some(SnapshotName::new(3, 42).unwrap()),
    };
    assert_eq!(full.file_name(), "0000000003-0000000042.kgs");
    assert_eq!(
        change.file_name(),
        "0000000004-0000000001.0000000003-0000000042.kgc"
    );
    for f in [full, change] {
        assert_eq!(SnapshotFile::from_file_name(&f.file_name()), Ok(f));
    }
    for bad in [
        "0000000004-0000000001.0000000003-0000000042.kgs",
        "0000000004-0000000001.0000000003-0000000042.kgc.tmp",
        "0000000004-0000000001.kgc",
        "0000000004-0000000001..0000000003-0000000042.kgc",
        "0000000004-0000000001.0000000003-0000000042.0000000003-0000000041.kgc",
        "0000000004-0000000001.3-42.kgc",
        "0000000004-0000000001.0000000003-0000000042.KGC",
        "0000000004-0000000001.0000000003-0000000042%2ekgc",
        "0000000004-0000000001/0000000003-0000000042.kgc",
        "../0000000004-0000000001.0000000003-0000000042.kgc",
        ".0000000003-0000000042.kgc",
        "0000000004-0000000001..kgc",
        ".kgc",
        "0000000003-0000000042.kgs.tmp",
        "0000000003-0000000042",
        "x.kgs",
        "",
    ] {
        assert_eq!(
            SnapshotFile::from_file_name(bad),
            Err(NameError::Malformed),
            "{bad}"
        );
    }
    assert_eq!(
        SnapshotFile::from_file_name("0000000004-0000000001.10000000000-0000000042.kgc"),
        Err(NameError::Malformed)
    );
}

#[test]
fn the_path_of_a_point_follows_prev_from_its_full_copy() {
    let f = |seq: u64, prev: Option<u64>| SnapshotFile {
        name: name(seq),
        prev: prev.map(name),
    };
    // 1 full, 2 and 3 on it; 4 a side file on 2 (a retry after a lost answer), 5 on 3.
    let files = [
        f(1, None),
        f(2, Some(1)),
        f(3, Some(2)),
        f(4, Some(2)),
        f(5, Some(3)),
    ];
    assert_eq!(
        path(&files, name(5)),
        Some(vec![
            f(1, None),
            f(2, Some(1)),
            f(3, Some(2)),
            f(5, Some(3))
        ])
    );
    assert_eq!(
        path(&files, name(4)),
        Some(vec![f(1, None), f(2, Some(1)), f(4, Some(2))])
    );
    assert_eq!(path(&files, name(1)), Some(vec![f(1, None)]));
    assert_eq!(path(&files, name(9)), None, "not listed");
    assert_eq!(path(&files[1..], name(5)), None, "the full copy is missing");
    let twice = [f(1, None), f(2, Some(1)), f(2, None), f(3, Some(2))];
    assert_eq!(path(&twice, name(3)), None, "a name listed twice");
    let upward = [f(1, None), f(2, Some(3)), f(3, Some(1))];
    assert_eq!(path(&upward, name(2)), None, "prev above the name");
    let own = [f(2, Some(2))];
    assert_eq!(path(&own, name(2)), None, "built on itself");
}

#[test]
fn a_new_store_is_marked_from_nothing() {
    let s = Store::create(
        StoreId::default(),
        FakeProvider::new().identity().clone(),
        t(0),
    );
    assert_eq!(s.dirty_mark().changes, ChangeCounters::default());
    assert_eq!(touched(&s).namespaces, [NamespaceId::new(1).get()]);
    let opened = Store::decode(1, &s.encode()).unwrap();
    assert_eq!(touched(&opened), Touched::default());
}
