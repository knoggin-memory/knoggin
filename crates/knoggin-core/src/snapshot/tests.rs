// SPDX-License-Identifier: AGPL-3.0-only
use serde_json::json;

use super::*;
use crate::embed::EmbeddingProvider;
use crate::ops::{AccessHit, ReinforceMemory};
use crate::store::write::tests::{DAY, T0, ctx, mid, namespace, req, save, store, t, vector};
use crate::testing::FakeProvider;

const QUERIES: [&str; 4] = ["maya", "window", "seats", "maya window"];

/// A store with a vector, an edge, labels, history, a failed embedding and an entry.
fn populated() -> Store {
    let mut s = store();
    namespace(&mut s, "work");
    s.store_memory(
        req(json!({
            "summary": "maya likes window seats", "fullText": "maya likes window seats on trains",
            "tags": ["travel"], "entities": ["Maya"], "topics": ["Seats"], "emotions": ["calm"],
        })),
        mid(1),
        Some(vector("maya likes window seats")),
        &ctx(),
        t(T0),
    )
    .unwrap();
    save(&mut s, 2, "maya likes aisle seats");
    for _ in 0..3 {
        s.fail_embedding(mid(2));
    }
    s.record_access(
        &[AccessHit {
            id: mid(1),
            kind: AccessKind::Direct,
        }],
        t(T0 + 1),
    );
    let mut r: ReinforceMemory = serde_json::from_value(json!({ "quality": 4 })).unwrap();
    r.id = mid(1);
    s.reinforce_memory(r, &ctx(), t(T0 + DAY)).unwrap();
    s.run_idempotent("k1", [7; 32], t(T0), |s: &mut Store| {
        Ok((save(s, 3, "maya again"), vec![mid(1)]))
    })
    .unwrap();
    save(&mut s, 4, "forgotten soon");
    let forget = crate::ops::ForgetMemory {
        id: mid(4),
        namespace: None,
    };
    s.forget_memory(forget, &ctx(), t(T0 + DAY)).unwrap();
    s
}

/// The six sections of format-1 content.
fn split(content: &[u8]) -> [Vec<u8>; 6] {
    sections(content, &SECTIONS).unwrap().map(<[u8]>::to_vec)
}

/// Format-1 content from six sections.
fn join(parts: &[Vec<u8>; 6]) -> Vec<u8> {
    let mut out = (parts.len() as u32).to_le_bytes().to_vec();
    for (id, p) in SECTIONS.iter().zip(parts) {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&(p.len() as u64).to_le_bytes());
    }
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

fn corrupt(content: &[u8]) -> &'static str {
    match Store::decode(1, content) {
        Err(SnapshotError::Corrupt(what)) => what,
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

#[test]
fn empty_store_layout() {
    let s = store();
    let bytes = s.encode();
    assert_eq!(&bytes[..4], &6_u32.to_le_bytes());
    let parts = split(&bytes);
    // An empty store: one namespace, no memories, a vectors header, no edges or entries.
    assert_eq!(parts[2], [0]);
    let mut vectors = 64_u32.to_le_bytes().to_vec();
    vectors.extend_from_slice(&0_u32.to_le_bytes());
    assert_eq!(parts[3], vectors);
    assert_eq!(
        (parts[4].as_slice(), parts[5].as_slice()),
        (&[0][..], &[0][..])
    );
    let back = Store::decode(1, &bytes).unwrap();
    assert_eq!(back.encode(), bytes);
    assert_eq!(back.namespaces().count(), 1);
}

#[test]
fn round_trip_is_byte_exact_and_rebuilds_every_index() {
    let s = populated();
    let bytes = s.encode();
    assert_eq!(bytes, s.encode(), "the same store gives the same bytes");
    let back = Store::decode(1, &bytes).unwrap();
    assert_eq!(back.encode(), bytes);
    assert_eq!(back.invariant_violations_for_test(), Vec::<String>::new());
    assert_eq!(
        back.index_snapshot_for_test(&QUERIES),
        s.index_snapshot_for_test(&QUERIES)
    );
    assert_eq!(back.created_at(), s.created_at());
    assert_eq!(back.changes(), s.changes());
    assert_eq!(back.changes().forgets, 1, "the forget counter is saved");
    assert_eq!(back.estimated_bytes(), s.estimated_bytes());
    let ns = back.namespace_by_name("default").unwrap().id;
    let hits = back.fts().search(ns, "window", 10).unwrap();
    assert_eq!(hits.first().map(|h| h.0), Some(mid(1)));
    let m = back.memory(mid(2)).unwrap();
    assert_eq!((m.embedding, m.embed_failures), (EmbeddingState::Failed, 3));
    assert_eq!(back.vector(mid(1)), s.vector(mid(1)));
    // decode changes nothing: on_open is what queues the failed memory again.
    let mut opened = back;
    opened.on_open(t(T0 + DAY));
    assert_eq!(
        opened.memory(mid(2)).unwrap().embedding,
        EmbeddingState::Pending
    );
}

#[test]
fn streamed_sequences_are_plain_postcard() {
    let s = populated();
    let parts = split(&s.encode());
    let memories: Vec<MemoryV1> = s.memories.values().map(memory_v1).collect();
    assert_eq!(parts[2], postcard::to_allocvec(&memories).unwrap());
    let namespaces: Vec<NamespaceV1> = s.namespaces.values().map(namespace_v1).collect();
    assert_eq!(parts[1], postcard::to_allocvec(&namespaces).unwrap());
}

#[test]
fn format_versions() {
    let bytes = store().encode();
    let err = Store::decode(2, &bytes).unwrap_err();
    assert_eq!(err, SnapshotError::FormatTooNew(2));
    assert_eq!(err.lock_reason(), "format_too_new");
    assert_eq!(corrupt_format(0, &bytes), "unknown content format");
    assert_eq!(
        SnapshotError::Corrupt("x").lock_reason(),
        "snapshot_unreadable"
    );
    assert_eq!(
        (WRITE_CONTENT_FORMAT, MIN_CONTENT_FORMAT, MAX_CONTENT_FORMAT),
        (1, 1, 1)
    );
}

fn corrupt_format(format: u32, content: &[u8]) -> &'static str {
    match Store::decode(format, content) {
        Err(SnapshotError::Corrupt(what)) => what,
        other => panic!("{other:?}"),
    }
}

#[test]
fn table_errors() {
    let good = populated().encode();
    let mut extra = good.clone();
    extra.push(0);
    assert_eq!(corrupt(&extra), "section table");
    assert_eq!(corrupt(&good[..good.len() - 1]), "section table");
    assert_eq!(corrupt(&good[..10]), "section table");
    let mut count = good.clone();
    count[0] = 5;
    assert_eq!(corrupt(&count), "section table");
    // Two section IDs swapped.
    let mut order = good.clone();
    order[4] = 2;
    order[16] = 1;
    assert_eq!(corrupt(&order), "section table");
    // A section with a byte after its value, its length counted.
    let mut parts = split(&good);
    parts[4].push(0);
    assert_eq!(corrupt(&join(&parts)), "edges section");
    assert_eq!(
        Store::decode(1, &join(&split(&good))).unwrap().encode(),
        good
    );
}

/// Decodes one postcard section of `good`, changes it, and puts it back.
fn edit<T: Serialize + DeserializeOwned>(
    good: &[u8],
    at: usize,
    f: impl FnOnce(&mut T),
) -> Vec<u8> {
    let mut parts = split(good);
    let mut value: T = postcard::from_bytes(&parts[at]).unwrap();
    f(&mut value);
    parts[at] = postcard::to_allocvec(&value).unwrap();
    join(&parts)
}

#[test]
fn record_checks() {
    let good = populated().encode();
    let cases: Vec<(Vec<u8>, &str)> = vec![
        (
            edit(&good, 2, |m: &mut Vec<MemoryV1>| m[0].phase = 4),
            "unknown phase",
        ),
        (
            edit(&good, 2, |m: &mut Vec<MemoryV1>| m[0].embedding = 9),
            "unknown embedding state",
        ),
        (
            edit(&good, 2, |m: &mut Vec<MemoryV1>| {
                m[0].access_history[0].kind = 3
            }),
            "unknown access kind",
        ),
        (
            edit(&good, 2, |m: &mut Vec<MemoryV1>| m[0].namespace = 9),
            "memory in an unknown namespace",
        ),
        (
            edit(&good, 2, |m: &mut Vec<MemoryV1>| {
                m[0].tags = vec!["Travel".into()]
            }),
            "tag not in lower case",
        ),
        (
            edit(&good, 2, |m: &mut Vec<MemoryV1>| m.swap(0, 1)),
            "memories not sorted by id",
        ),
        (
            edit(&good, 2, |m: &mut Vec<MemoryV1>| m[0].embedding = 1),
            "vector count differs from ready memories",
        ),
        (
            edit(&good, 2, |m: &mut Vec<MemoryV1>| {
                m[1].phase = 3;
                m[1].embedding = 0;
            }),
            "ghost with content",
        ),
        (
            edit(&good, 2, |m: &mut Vec<MemoryV1>| m[1].embedding = 0),
            "embedding state does not fit the phase",
        ),
        (
            edit(&good, 2, |m: &mut Vec<MemoryV1>| m[0].stability = f32::NAN),
            "lifecycle number not finite",
        ),
        (
            edit(&good, 1, |n: &mut Vec<NamespaceV1>| {
                n[1].name = "DEFAULT".into()
            }),
            "namespace names repeat ignoring case",
        ),
        (
            edit(&good, 1, |n: &mut Vec<NamespaceV1>| {
                n[0].full_to_summary = 2.0
            }),
            "invalid namespace policy",
        ),
        (
            edit(&good, 1, |n: &mut Vec<NamespaceV1>| {
                n[0].name = "home".into()
            }),
            "no default namespace",
        ),
        (
            edit(&good, 0, |m: &mut MetaV1| m.next_namespace_id = 2),
            "namespace id out of range",
        ),
        (
            edit(&good, 4, |e: &mut Vec<EdgeV1>| e[0].edge_type = 3),
            "unknown edge type",
        ),
        (
            edit(&good, 4, |e: &mut Vec<EdgeV1>| e[0].target = [9; 16]),
            "edge to an unknown memory",
        ),
        (
            edit(&good, 4, |e: &mut Vec<EdgeV1>| e[0].target = e[0].source),
            "edge is a loop",
        ),
        (
            edit(&good, 5, |e: &mut Vec<IdempotencyV1>| {
                e[0].key = String::new()
            }),
            "invalid idempotency key",
        ),
        (
            edit(&good, 0, |m: &mut MetaV1| m.dimension = 32),
            "vector dimension differs from meta",
        ),
    ];
    for (bytes, what) in cases {
        assert_eq!(corrupt(&bytes), what);
    }
}

#[test]
fn vector_checks() {
    let good = populated().encode();
    let mut parts = split(&good);
    // A vector value that is not finite.
    let at = parts[3].len() - 4;
    parts[3][at..].copy_from_slice(&f32::NAN.to_le_bytes());
    assert_eq!(corrupt(&join(&parts)), "invalid vector");
    // A vector of another memory than the ready one.
    let mut parts = split(&good);
    parts[3][8..24].copy_from_slice(mid(2).as_bytes());
    assert_eq!(
        corrupt(&join(&parts)),
        "vector of a memory that is not ready"
    );
    // A count that does not match the section length.
    let mut parts = split(&good);
    parts[3][4] = 2;
    assert_eq!(corrupt(&join(&parts)), "vectors section");
}

#[test]
fn a_changed_model_round_trips() {
    let mut s = populated();
    s.adopt_model(FakeProvider::with_dim(32).identity().clone());
    let bytes = s.encode();
    let back = Store::decode(1, &bytes).unwrap();
    assert_eq!(back.model().dimensions, 32);
    assert_eq!(back.encode(), bytes);
}

#[test]
fn names() {
    let n = SnapshotName::new(3, 42).unwrap();
    assert_eq!(n.to_string(), "0000000003-0000000042");
    assert_eq!(n.file_name(), "0000000003-0000000042.kgs");
    assert_eq!(n.temp_file_name(), "0000000003-0000000042.kgs.tmp");
    assert_eq!("0000000003-0000000042".parse(), Ok(n));
    assert_eq!(
        SnapshotName::from_file_name("0000000003-0000000042.kgs"),
        Ok(n)
    );
    for bad in [
        "3-42",
        "0000000003-42",
        "0000000003_0000000042",
        "000000000a-0000000042",
        "+000000003-0000000042",
        "0000000003-0000000042-1",
        "",
    ] {
        assert_eq!(
            bad.parse::<SnapshotName>(),
            Err(NameError::Malformed),
            "{bad}"
        );
    }
    for bad in [
        "0000000003-0000000042.kgs.tmp",
        "0000000003-0000000042",
        "x.kgs",
    ] {
        assert_eq!(SnapshotName::from_file_name(bad), Err(NameError::Malformed));
    }
    let max = SnapshotName::new(9_999_999_999, 9_999_999_999).unwrap();
    assert_eq!(max.to_string().parse(), Ok(max));
    assert_eq!(
        SnapshotName::new(10_000_000_000, 1),
        Err(NameError::TooLarge)
    );
    assert_eq!(
        SnapshotName::new(1, 10_000_000_000),
        Err(NameError::TooLarge)
    );
    // Names sort as text exactly as they sort as numbers.
    let mut names = [(2, 1), (1, 10), (1, 9), (10, 0)]
        .map(|(g, s)| SnapshotName::new(g, s).unwrap())
        .to_vec();
    let mut texts: Vec<String> = names.iter().map(ToString::to_string).collect();
    names.sort();
    texts.sort();
    assert_eq!(
        names.iter().map(ToString::to_string).collect::<Vec<_>>(),
        texts
    );
}

mod thinning {
    use super::*;

    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;
    /// 2023-11-14T12:05:00Z.
    const NOW: i64 = 1_699_963_500_000;

    fn obj(seq: u64, at: i64) -> SnapshotObject {
        SnapshotObject {
            name: SnapshotName::new(1, seq).unwrap(),
            prev: None,
            last_modified: Timestamp::from_millis(at),
            size_bytes: 0,
        }
    }

    fn name(seq: u64) -> SnapshotName {
        SnapshotName::new(1, seq).unwrap()
    }

    fn labels(
        objects: &[SnapshotObject],
        restore: Option<u64>,
        newest: Option<u64>,
        days: u32,
    ) -> Vec<Option<&'static str>> {
        let rules = ThinRules {
            newest: newest.map(name),
            restore: restore.map(name),
            retention_days: days,
            ..ThinRules::default()
        };
        with_rules(objects, &rules, NOW)
    }

    fn with_rules(
        objects: &[SnapshotObject],
        rules: &ThinRules<'_>,
        now: i64,
    ) -> Vec<Option<&'static str>> {
        thin(objects, rules, Timestamp::from_millis(now))
            .into_iter()
            .map(|l| l.map(RetainedBecause::as_str))
            .collect()
    }

    fn mark(seq: u64, kind: MarkKind) -> Mark {
        Mark {
            name: name(seq),
            kind,
            kept: false,
            keep_until_ms: None,
            delete_due_ms: None,
        }
    }

    #[test]
    fn nothing_and_one() {
        assert!(labels(&[], None, None, 7).is_empty());
        // The newest is kept however old it is.
        assert_eq!(labels(&[obj(1, 0)], None, None, 7), [Some("newest")]);
    }

    #[test]
    fn ten_minute_windows_of_the_last_hour() {
        // Now is 12:05. Window 12:00 holds 12:01 and 12:04; window 11:50 holds 11:52 and
        // 11:58; 11:04 is just over an hour ago, and its hour holds the higher 11:58.
        let objects = [
            obj(1, NOW - 61 * MIN),
            obj(2, NOW - 13 * MIN),
            obj(3, NOW - 7 * MIN),
            obj(4, NOW - 4 * MIN),
            obj(5, NOW - MIN),
        ];
        assert_eq!(
            labels(&objects, None, None, 7),
            [None, None, Some("last_hour"), None, Some("newest")]
        );
    }

    #[test]
    fn hourly_and_daily() {
        let objects = [
            obj(1, NOW - 3 * DAY),             // day -3: daily
            obj(2, NOW - 3 * DAY + HOUR),      // same day, higher name: daily wins over 1
            obj(3, NOW - 8 * DAY),             // outside 7 days
            obj(4, NOW - 30 * HOUR),           // yesterday, outside 24 h: daily
            obj(5, NOW - 5 * HOUR - 10 * MIN), // hour 06:00: lower name in its hour
            obj(6, NOW - 5 * HOUR - 20 * MIN), // hour 06:00 too, higher name
            obj(7, NOW - 2 * HOUR),            // hour 10:00
            obj(8, NOW),                       // newest
        ];
        assert_eq!(
            labels(&objects, None, None, 7),
            [
                None,
                Some("daily"),
                None,
                Some("daily"),
                None,
                Some("hourly"),
                Some("hourly"),
                Some("newest"),
            ]
        );
        // Today and the `days - 1` days before: with 1 day only today counts.
        assert_eq!(
            labels(&objects, None, None, 1),
            [
                None,
                None,
                None,
                None,
                None,
                Some("hourly"),
                Some("hourly"),
                Some("newest")
            ]
        );
        // No daily rule at all with 0 days.
        assert_eq!(labels(&objects[..2], None, None, 0), [None, Some("newest")]);
    }

    #[test]
    fn highest_name_wins_whatever_the_times() {
        // Out-of-order times: 3 has the oldest time but the highest name.
        let objects = [
            obj(1, NOW - 30 * MIN),
            obj(2, NOW - 2 * MIN),
            obj(3, NOW - 3 * HOUR),
        ];
        assert_eq!(
            labels(&objects, None, None, 7),
            [Some("last_hour"), Some("last_hour"), Some("newest")]
        );
        // 2 has a newer time than 3 in the same window; the higher name wins it.
        let objects = [obj(2, NOW - 2 * MIN), obj(3, NOW - 4 * MIN)];
        assert_eq!(labels(&objects, None, None, 7), [None, Some("newest")]);
    }

    #[test]
    fn recorded_newest_and_restore() {
        // Junk above the recorded newest: both keep the label `newest`.
        let objects = [
            obj(1, NOW - 9 * DAY),
            obj(2, NOW - 9 * DAY),
            obj(5, NOW - 9 * DAY),
        ];
        assert_eq!(
            labels(&objects, Some(1), Some(2), 7),
            [Some("restore"), Some("newest"), Some("newest")]
        );
        // `newest` comes before `restore`.
        assert_eq!(
            labels(&objects, Some(2), Some(2), 7),
            [None, Some("newest"), Some("newest")]
        );
    }

    #[test]
    fn first_reason_is_given_and_future_times_count_as_now() {
        // A time a day ahead is placed at now: in the 12:00 window, with 1 in it.
        let objects = [obj(1, NOW - 2 * MIN), obj(2, NOW + DAY)];
        assert_eq!(labels(&objects, None, None, 7), [None, Some("newest")]);
        // Kept by the 10-minute, hourly and daily rules at once: labelled `last_hour`.
        let objects = [obj(1, NOW + DAY), obj(2, NOW - 30 * MIN)];
        assert_eq!(
            labels(&objects, None, None, 7),
            [Some("last_hour"), Some("newest")]
        );
    }

    /// Six snapshots of one store, an hour apart, the newest now.
    fn hourly_six() -> Vec<SnapshotObject> {
        (1..=6)
            .map(|s| obj(s, NOW - (6 - s as i64) * HOUR))
            .collect()
    }

    #[test]
    fn nothing_below_the_floor_is_retained() {
        let objects = hourly_six();
        let rules = ThinRules {
            floor: Some(name(4)),
            restore: Some(name(2)),
            retention_days: 7,
            ..ThinRules::default()
        };
        // Below the floor: removed, the restore target too. At and above it: as before.
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [
                None,
                None,
                None,
                Some("hourly"),
                Some("hourly"),
                Some("newest")
            ]
        );
        // A pinned snapshot below the floor is removed as well.
        let mut marks = [mark(3, MarkKind::Auto)];
        marks[0].kept = true;
        let pinned = ThinRules {
            marks: &marks,
            ..rules
        };
        assert_eq!(with_rules(&objects, &pinned, NOW)[2], None);
        assert_eq!(
            with_rules(
                &objects,
                &ThinRules {
                    floor: None,
                    ..pinned
                },
                NOW
            )[2],
            Some("pinned")
        );
    }

    #[test]
    fn the_highest_name_survives_a_floor_above_everything() {
        let objects = hourly_six();
        let rules = ThinRules {
            floor: Some(SnapshotName::new(9, 1).unwrap()),
            newest: Some(name(5)),
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [None, None, None, None, Some("newest"), Some("newest")]
        );
    }

    #[test]
    fn a_purge_that_is_not_due_deletes_nothing_and_keeps_the_undo_point() {
        // Two forgets not due yet, first at 4 and at 6: the highest names below them, 3 and
        // 5, are undo points even where no window keeps them.
        let objects: Vec<SnapshotObject> = (1..=6).map(|s| obj(s, NOW - 30 * DAY)).collect();
        let pending = [name(4), name(6)];
        let rules = ThinRules {
            pending: &pending,
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [None, None, Some("undo"), None, Some("undo"), Some("newest")]
        );
        // A first below every name gives no undo point.
        let low = [name(1)];
        let rules = ThinRules {
            pending: &low,
            ..rules
        };
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [None, None, None, None, None, Some("newest")]
        );
    }

    #[test]
    fn an_abandoned_upload_is_never_newest_nor_an_undo_point_and_goes_at_its_time() {
        // 5 and 6 were uploaded by a restore cleared without its commit, 6 the highest name.
        let objects: Vec<SnapshotObject> = (1..=6).map(|s| obj(s, NOW - 30 * DAY)).collect();
        let abandoned = [
            AbandonedName {
                name: name(5),
                remove_at_ms: Some(NOW + HOUR),
            },
            AbandonedName {
                name: name(6),
                remove_at_ms: Some(NOW + HOUR),
            },
        ];
        // Forgets not due yet whose first names lie above each of them.
        let pending = [name(6), name(7)];
        let rules = ThinRules {
            newest: Some(name(3)),
            pending: &pending,
            abandoned: &abandoned,
            retention_days: 7,
            ..ThinRules::default()
        };
        // 4 is the highest name that is not abandoned, and the undo point of both forgets;
        // the uploads go, as no window keeps them.
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [None, None, Some("newest"), Some("newest"), None, None]
        );
        // Kept as the restore target until its time; then removed, even as the target.
        let restore = ThinRules {
            restore: Some(name(6)),
            ..rules
        };
        assert_eq!(with_rules(&objects, &restore, NOW)[5], Some("restore"));
        assert_eq!(with_rules(&objects, &restore, NOW + HOUR)[5], None);
        // One that holds no forgotten memory is not removed for it.
        let none = [AbandonedName {
            name: name(6),
            remove_at_ms: None,
        }];
        let rules = ThinRules {
            abandoned: &none,
            restore: Some(name(6)),
            ..rules
        };
        assert_eq!(with_rules(&objects, &rules, NOW + DAY)[5], Some("restore"));
    }

    #[test]
    fn a_deleted_snapshot_waits_for_its_time_even_where_a_window_keeps_it() {
        let objects = hourly_six();
        let mut marks = [mark(4, MarkKind::Manual)];
        marks[0].delete_due_ms = Some(NOW + HOUR);
        marks[0].keep_until_ms = Some(NOW + DAY);
        let rules = ThinRules {
            marks: &marks,
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(with_rules(&objects, &rules, NOW)[3], Some("deleted"));
        assert_eq!(with_rules(&objects, &rules, NOW + HOUR)[3], None);
        // A manual mark inside its time keeps a snapshot no window keeps; after, it goes.
        let old: Vec<SnapshotObject> = (1..=3).map(|s| obj(s, NOW - 30 * DAY)).collect();
        let mut manual = [mark(1, MarkKind::Manual), mark(2, MarkKind::BeforeRestore)];
        manual[0].keep_until_ms = Some(NOW + 1);
        manual[1].keep_until_ms = Some(NOW + 1);
        let rules = ThinRules {
            marks: &manual,
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(
            with_rules(&old, &rules, NOW),
            [Some("manual"), Some("before_restore"), Some("newest")]
        );
        assert_eq!(
            with_rules(&old, &rules, NOW + 1),
            [None, None, Some("newest")]
        );
    }

    #[test]
    fn a_restore_target_is_retained_even_when_its_delete_is_due() {
        let objects: Vec<SnapshotObject> = (1..=3).map(|s| obj(s, NOW - 30 * DAY)).collect();
        let mut marks = [mark(2, MarkKind::Auto)];
        marks[0].delete_due_ms = Some(NOW - 1);
        let rules = ThinRules {
            restore: Some(name(2)),
            marks: &marks,
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(with_rules(&objects, &rules, NOW)[1], Some("restore"));
        let no_restore = ThinRules {
            restore: None,
            ..rules
        };
        assert_eq!(with_rules(&objects, &no_restore, NOW)[1], None);
    }

    #[test]
    fn only_the_three_newest_before_restore_marks_retain() {
        let objects: Vec<SnapshotObject> = (1..=6).map(|s| obj(s, NOW - 30 * DAY)).collect();
        let marks: Vec<Mark> = (1..=5)
            .map(|s| Mark {
                keep_until_ms: Some(NOW + DAY),
                ..mark(s, MarkKind::BeforeRestore)
            })
            .collect();
        let rules = ThinRules {
            marks: &marks,
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [
                None,
                None,
                Some("before_restore"),
                Some("before_restore"),
                Some("before_restore"),
                Some("newest")
            ]
        );
    }

    /// A file named `seq` built on `prev` (`None`: a full copy).
    fn file(seq: u64, prev: Option<u64>, at: i64) -> SnapshotObject {
        SnapshotObject {
            prev: prev.map(name),
            ..obj(seq, at)
        }
    }

    #[test]
    fn a_retained_point_keeps_every_file_it_is_built_on() {
        // Full copy 1, changes 2 and 3 on it; full copy 4, change 5 on it. Only 3 is kept
        // by a mark, 5 is the newest; 2 is needed by 3, 1 by both.
        let old = NOW - 30 * DAY;
        let objects = [
            file(1, None, old),
            file(2, Some(1), old),
            file(3, Some(2), old),
            file(4, None, old),
            file(5, Some(4), old),
        ];
        let mut marks = [mark(3, MarkKind::Auto)];
        marks[0].kept = true;
        let rules = ThinRules {
            marks: &marks,
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [
                Some("chain"),
                Some("chain"),
                Some("pinned"),
                Some("chain"),
                Some("newest")
            ]
        );
        // Nobody keeps 3: the old chain goes, highest name first by the caller.
        assert_eq!(
            with_rules(&objects, &ThinRules::default(), NOW),
            [None, None, None, Some("chain"), Some("newest")]
        );
    }

    #[test]
    fn a_file_that_is_not_on_a_complete_path_waits_a_day() {
        // 3 names a missing 2; two files are named 5. Neither is a point. They hold an hour
        // that no point holds, so they wait while it lasts, and one 5 keeps the full copy 1
        // it is built on.
        let objects = [
            file(1, None, NOW - 30 * DAY),
            file(3, Some(2), NOW - HOUR),
            file(5, None, NOW - HOUR),
            file(5, Some(1), NOW - HOUR),
            file(6, None, NOW - 2 * HOUR),
        ];
        let rules = ThinRules {
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [
                Some("chain"),
                Some("waiting"),
                Some("waiting"),
                Some("waiting"),
                Some("newest")
            ]
        );
        // A day later they go; the highest point is still the newest.
        assert_eq!(
            with_rules(&objects, &rules, NOW + DAY),
            [None, None, None, None, Some("newest")]
        );
        // Below the floor nothing waits.
        let floored = ThinRules {
            floor: Some(name(6)),
            ..rules
        };
        assert_eq!(
            with_rules(&objects, &floored, NOW),
            [None, None, None, None, Some("newest")]
        );
    }

    #[test]
    fn what_the_recorded_newest_and_the_restore_target_are_built_on_is_kept() {
        // The recorded newest 5 is listed twice (so it is no point) and built on 4 and 2;
        // the restore target 3 is built on 1.
        let old = NOW - 30 * DAY;
        let objects = [
            file(1, None, old),
            file(2, None, old),
            file(3, Some(1), old),
            file(4, Some(2), old),
            file(5, Some(4), old),
            file(5, None, old),
            file(6, None, old),
        ];
        let rules = ThinRules {
            newest: Some(name(5)),
            restore: Some(name(3)),
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [
                Some("chain"),
                Some("chain"),
                Some("restore"),
                Some("chain"),
                Some("newest"),
                Some("newest"),
                Some("newest")
            ]
        );
        // A restore target below the floor keeps nothing.
        let floored = ThinRules {
            floor: Some(name(4)),
            ..rules
        };
        assert_eq!(
            with_rules(&objects, &floored, NOW)[..3],
            [None, Some("chain"), None]
        );
    }

    #[test]
    fn a_kept_file_whose_full_copy_is_missing_keeps_what_it_is_built_on() {
        // Kept 3 is built on 2 and the full copy 1, which this listing misses: neither 3 nor
        // 2 is a point, but 2 stays with 3 instead of going after its day.
        let old = NOW - 30 * DAY;
        let objects = [
            file(2, Some(1), old),
            file(3, Some(2), old),
            file(4, None, old),
        ];
        let mut marks = [mark(3, MarkKind::Auto)];
        marks[0].kept = true;
        let rules = ThinRules {
            marks: &marks,
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [Some("chain"), Some("pinned"), Some("newest")]
        );
        // Kept no longer: both wait out their day like any file that is not a point.
        assert_eq!(
            with_rules(&objects, &ThinRules::default(), NOW),
            [None, None, Some("newest")]
        );
    }

    #[test]
    fn a_file_built_on_one_below_the_floor_waits_and_keeps_nothing_below_it() {
        // Full copy 1 and change 3 (built on a missing 2) lie below the floor 4. Change 5 is
        // built on 1 and change 6 on 3: their paths reach below the floor, so neither is a
        // point. They wait, and what they are built on below the floor goes in this pass.
        let old = NOW - 30 * DAY;
        let objects = [
            file(1, None, old),
            file(3, Some(2), old),
            file(4, None, NOW - 2 * HOUR),
            file(5, Some(1), NOW - HOUR),
            file(6, Some(3), NOW - 30 * MIN),
            file(7, None, NOW - 10 * MIN),
        ];
        let rules = ThinRules {
            floor: Some(name(4)),
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [
                None,
                None,
                Some("hourly"),
                Some("waiting"),
                Some("waiting"),
                Some("newest")
            ]
        );
        // Kept, 5 is still built on nothing a forget left: 1 goes all the same.
        let mut marks = [mark(5, MarkKind::Auto)];
        marks[0].kept = true;
        let kept = ThinRules {
            marks: &marks,
            ..rules
        };
        assert_eq!(
            with_rules(&objects, &kept, NOW)[..4],
            [None, None, Some("hourly"), Some("pinned")]
        );
        // Without the floor, 5 is a point and keeps its full copy.
        assert_eq!(
            with_rules(
                &objects,
                &ThinRules {
                    floor: None,
                    ..kept
                },
                NOW
            )[..4],
            [Some("chain"), Some("chain"), Some("hourly"), Some("pinned")]
        );
    }

    #[test]
    fn a_chain_missing_its_full_copy_keeps_its_window_points_while_the_windows_last() {
        // Full copy 1, change 2 on it, change 3 on 2: each the daily point of its day and
        // older than a day. Full copy 4 is the recorded newest.
        let objects = [
            file(1, None, NOW - 3 * DAY),
            file(2, Some(1), NOW - 2 * DAY),
            file(3, Some(2), NOW - DAY - HOUR),
            file(4, None, NOW - HOUR),
        ];
        let rules = ThinRules {
            newest: Some(name(4)),
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [Some("daily"), Some("daily"), Some("daily"), Some("newest")]
        );
        // A listing without 1: 2 and 3 are no points, and nothing that was one is removed.
        let listed = &objects[1..];
        assert_eq!(
            with_rules(listed, &rules, NOW),
            [Some("waiting"), Some("waiting"), Some("newest")]
        );
        // 1 is gone for good: each waits as long as its day would have kept it, 2 longer
        // while 3 is built on it, then both go.
        assert_eq!(
            with_rules(listed, &rules, NOW + 4 * DAY),
            [Some("waiting"), Some("waiting"), Some("newest")]
        );
        assert_eq!(
            with_rules(listed, &rules, NOW + 5 * DAY),
            [Some("chain"), Some("waiting"), Some("newest")]
        );
        assert_eq!(
            with_rules(listed, &rules, NOW + 6 * DAY),
            [None, None, Some("newest")]
        );
        // A file that is no point never pushes a point out of its window: 5 is built on a
        // missing file and newer than 4 in 4's hour and day. 4 keeps its label, and 5 waits
        // while it tops a window, then goes.
        let late = [
            file(4, None, NOW - HOUR),
            file(5, Some(3), NOW - HOUR + MIN),
        ];
        assert_eq!(
            with_rules(&late, &rules, NOW),
            [Some("newest"), Some("waiting")]
        );
        assert_eq!(
            with_rules(&late, &rules, NOW + 6 * DAY),
            [Some("newest"), Some("waiting")]
        );
        assert_eq!(
            with_rules(&late, &rules, NOW + 7 * DAY),
            [Some("newest"), None]
        );
    }

    #[test]
    fn a_rebase_in_a_day_keeps_its_daily_point_through_a_listing_fault() {
        // Full copy 1, change 2 on it; then in 2's day the chain starts again with full copy
        // 3 and change 4 on it, the day's point. Full copy 5 is the recorded newest.
        let objects = [
            file(1, None, NOW - 3 * DAY),
            file(2, Some(1), NOW - 2 * DAY),
            file(3, None, NOW - 2 * DAY + HOUR),
            file(4, Some(3), NOW - 2 * DAY + 2 * HOUR),
            file(5, None, NOW - HOUR),
        ];
        let rules = ThinRules {
            newest: Some(name(5)),
            retention_days: 7,
            ..ThinRules::default()
        };
        assert_eq!(
            with_rules(&objects, &rules, NOW),
            [
                Some("daily"),
                None,
                Some("chain"),
                Some("daily"),
                Some("newest")
            ]
        );
        // A listing without 3: 4 is no point but still tops its day, so it waits, and 2,
        // now the day's highest point, keeps its label too.
        let listed = [objects[0], objects[1], objects[3], objects[4]];
        assert_eq!(
            with_rules(&listed, &rules, NOW),
            [
                Some("daily"),
                Some("daily"),
                Some("waiting"),
                Some("newest")
            ]
        );
        // 3 is listed again: 4 is the day's point once more.
        assert_eq!(
            with_rules(&objects, &rules, NOW + MIN),
            [
                Some("daily"),
                None,
                Some("chain"),
                Some("daily"),
                Some("newest")
            ]
        );
        // 3 is gone for good: 4 waits while its day lasts, then goes with 2 and 1.
        assert_eq!(
            with_rules(&listed, &rules, NOW + 4 * DAY),
            [
                Some("chain"),
                Some("daily"),
                Some("waiting"),
                Some("newest")
            ]
        );
        assert_eq!(
            with_rules(&listed, &rules, NOW + 5 * DAY),
            [None, None, None, Some("newest")]
        );
    }

    #[test]
    fn one_full_copy_missing_from_one_listing_deletes_nothing() {
        // Three chains: full copy 1 with 2 and kept 3; full copy 4 with 5 and the recorded
        // newest 6, all of it older than any window; full copy 7 with 8 and 9, the daily
        // points of three days, each older than a day; full copy 10 with 11, and in 11's day
        // a new start, full copy 12 with 13, the day's point. Whichever full copy one listing
        // misses, no file the full listing keeps is removed.
        let old = NOW - 30 * DAY;
        let all = [
            file(1, None, old),
            file(2, Some(1), old),
            file(3, Some(2), old),
            file(4, None, old),
            file(5, Some(4), old),
            file(6, Some(5), old),
            file(7, None, NOW - 3 * DAY),
            file(8, Some(7), NOW - 2 * DAY),
            file(9, Some(8), NOW - DAY - HOUR),
            file(10, None, NOW - 5 * DAY),
            file(11, Some(10), NOW - 4 * DAY),
            file(12, None, NOW - 4 * DAY + HOUR),
            file(13, Some(12), NOW - 4 * DAY + 2 * HOUR),
        ];
        let mut marks = [mark(3, MarkKind::Auto)];
        marks[0].kept = true;
        let rules = ThinRules {
            newest: Some(name(6)),
            marks: &marks,
            retention_days: 7,
            ..ThinRules::default()
        };
        let full = with_rules(&all, &rules, NOW);
        assert_eq!(
            full,
            [
                Some("chain"),
                Some("chain"),
                Some("pinned"),
                Some("chain"),
                Some("chain"),
                Some("newest"),
                Some("daily"),
                Some("daily"),
                Some("daily"),
                Some("daily"),
                None,
                Some("chain"),
                Some("newest"),
            ]
        );
        for missing in [1, 4, 7, 10, 12] {
            let (listed, kept): (Vec<SnapshotObject>, Vec<bool>) = all
                .iter()
                .zip(&full)
                .filter(|(o, _)| o.name != name(missing))
                .map(|(o, l)| (*o, l.is_some()))
                .unzip();
            let labels = with_rules(&listed, &rules, NOW);
            for ((o, kept), label) in listed.iter().zip(kept).zip(&labels) {
                assert!(!kept || label.is_some(), "{missing}: {o:?} in {labels:?}");
            }
        }
    }

    /// The thinning rule as it was before floors, purges and marks: with none of them, the
    /// labels must not change.
    fn before_rules(
        objects: &[SnapshotObject],
        restore: Option<SnapshotName>,
        newest: Option<SnapshotName>,
        days: u32,
        now: i64,
    ) -> Vec<Option<RetainedBecause>> {
        let today = now.div_euclid(DAY);
        let windows = |t: i64| {
            let t = t.min(now);
            let age = now.saturating_sub(t);
            let day = t.div_euclid(DAY);
            [
                (age < HOUR).then(|| (RetainedBecause::LastHour, t.div_euclid(10 * MIN))),
                (age < 24 * HOUR).then(|| (RetainedBecause::Hourly, t.div_euclid(HOUR))),
                (today.saturating_sub(day) < i64::from(days))
                    .then_some((RetainedBecause::Daily, day)),
            ]
        };
        let mut best = std::collections::BTreeMap::new();
        for o in objects {
            for key in windows(o.last_modified.millis()).into_iter().flatten() {
                let top = best.entry(key).or_insert(o.name);
                *top = (*top).max(o.name);
            }
        }
        let highest = objects.iter().map(|o| o.name).max();
        objects
            .iter()
            .map(|o| {
                if Some(o.name) == highest || Some(o.name) == newest {
                    return Some(RetainedBecause::Newest);
                }
                if Some(o.name) == restore {
                    return Some(RetainedBecause::Restore);
                }
                windows(o.last_modified.millis())
                    .into_iter()
                    .flatten()
                    .find(|key| best.get(key) == Some(&o.name))
                    .map(|(why, _)| why)
            })
            .collect()
    }

    proptest::proptest! {
        #[test]
        fn with_empty_rules_the_labels_are_unchanged(
            objects in proptest::collection::vec((1u64..40, -10 * DAY..DAY), 0..30),
            restore in proptest::option::of(1u64..40),
            newest in proptest::option::of(1u64..40),
            days in 0u32..10,
        ) {
            let mut seen = std::collections::BTreeSet::new();
            let objects: Vec<SnapshotObject> = objects
                .into_iter()
                .filter(|(s, _)| seen.insert(*s))
                .map(|(s, at)| obj(s, NOW + at))
                .collect();
            let rules = ThinRules {
                newest: newest.map(name),
                restore: restore.map(name),
                retention_days: days,
                ..ThinRules::default()
            };
            proptest::prop_assert_eq!(
                thin(&objects, &rules, Timestamp::from_millis(NOW)),
                before_rules(&objects, restore.map(name), newest.map(name), days, NOW)
            );
        }
    }
}
