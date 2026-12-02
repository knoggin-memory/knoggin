// SPDX-License-Identifier: AGPL-3.0-only
//! Test helpers and the conformance suite that every backend passes:
//! `conformance(db, &clock)` covers the interface (conditions, all or nothing, the write
//! limit, queries with prefix, limit and `after`, expiry, concurrent writers) and every
//! typed helper's rules. A backend's test builds an empty database whose clock is
//! `TestClock::clock()` and calls it; Postgres and DynamoDB run the same function.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use async_trait::async_trait;

use knoggin_core::snapshot::SnapshotName;
use knoggin_core::time::MILLIS_PER_DAY;
use knoggin_core::{Sensitive, StoreId, UserId};
use knoggin_crypto::{DataKey, LocalKeyProvider, testing::test_key_set, testing::test_provider};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::db::{Clock, Cond, Item, MAX_WRITES, StateDb, StateError, Write};
use crate::keys::{self, ONE};
use crate::meta::ProviderCursor;
use crate::record::{
    AbandonedRange, Account, Actor, AppAction, AppEvent, ChainFigures, Container, ContainerState,
    DeletedBy, EndKind, Holder, Keeper, KeeperId, Leader, Lease, LeaseState, MarkKind, Member,
    MemberRole, NameRange, Newest, ParkReason, PendingPurge, Permission, RebaseDue, RestoreAsk,
    Rollout, Slot, SnapshotText, StopReason, StoreKey, StoreKind, StoreRecord, Versioned, utc_day,
};
use crate::removal::{self, Removal};
use crate::reseal::{self, Report};
use crate::seal::FieldKeys;
use crate::stores::{MAX_APPS, store_writes};
use crate::{
    ApiKeys, Containers, Leases, Members, Meta, NewApiKey, NewStore, NewUser, Sessions, Stores,
    Users, erase,
};

/// Where the suite starts its clock: 2027-01-15.
pub const START_MS: i64 = 1_800_000_000_000;

/// A clock that only moves when a test moves it.
#[derive(Debug, Clone, Default)]
pub struct TestClock(Arc<AtomicI64>);

impl TestClock {
    /// A clock at `START_MS`.
    pub fn new() -> Self {
        Self(Arc::new(AtomicI64::new(START_MS)))
    }
    /// The `Clock` to give a backend.
    pub fn clock(&self) -> Clock {
        let t = self.0.clone();
        Arc::new(move || t.load(Ordering::SeqCst))
    }
    /// The time now.
    pub fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
    /// Moves the clock forward.
    pub fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

/// Field keys over a fixed field key.
pub fn test_field_keys() -> FieldKeys {
    FieldKeys::new(&knoggin_crypto::DataKey::from_bytes([0x42; 32]))
}

/// Takes `user`, whose email is in the email index, out of it and drops their
/// `email_hash`: the user as written before the index existed.
pub async fn unindex_email(db: &dyn StateDb, user: UserId) {
    let item = db.get(&keys::user(user), ONE).await.unwrap().unwrap();
    let mut doc = item.doc;
    let hash = doc.as_object_mut().unwrap().remove("email_hash").unwrap();
    db.write(vec![
        Write::put(
            Item::new(keys::user(user), ONE, doc),
            Cond::Version(item.version),
        ),
        Write::delete(
            keys::user_emails(hash.as_str().unwrap()),
            user.to_string(),
            Cond::Any,
        ),
    ])
    .await
    .unwrap();
}

/// Runs every case on `db`, which must start empty and read its time from `clock`.
pub async fn conformance(db: Arc<dyn StateDb>, clock: &TestClock) {
    // Meta first: the field key may be made only while no user exists.
    let keys = Arc::new(meta_cases(&db).await);
    puts_and_conditions(&*db).await;
    deletes(&*db).await;
    checks(&*db).await;
    all_or_nothing(&*db).await;
    write_limits(&*db).await;
    queries(&*db).await;
    expiry(&*db, clock).await;
    concurrent_writers(&db).await;
    users(&db, &keys, clock).await;
    the_email_index_follows_a_changed_email(&db, &keys, clock).await;
    find_by_email_returns_every_match(&db, &keys, clock).await;
    field_key_missing(&db).await;
    stores(&db, &keys, clock).await;
    api_keys(&db, &keys, clock).await;
    sessions(&db, &keys, clock).await;
    leases_and_containers(&db, clock).await;
    leases_are_kept_per_slot(&db, clock).await;
    a_store_record_names_its_slot(&db, &keys, clock).await;
    marks_restores_and_chain_figures_round_trip(&db, &keys, clock).await;
    a_snapshot_name_and_note_are_sealed(&db, &keys, clock).await;
    a_full_copy_preserves_the_eight_change_receipts_from_an_older_writer(&db, &keys, clock).await;
    leader_and_rollout(&db, clock).await;
    // Before the shared-app cases: its erase runs count every store that is due.
    erase_cases(&db, &keys, clock).await;
    member_copies_are_written_and_removed_together(&db, &keys, clock).await;
    a_member_record_on_an_unshared_store_is_refused(&db, &keys, clock).await;
    erasing_a_store_removes_members_events_and_snapshot_text(&db, &keys, clock).await;
    erasing_a_user_removes_their_memberships_sets_and_email_index(&db, &keys, clock).await;
    a_transfer_moves_the_store_and_swaps_the_roles(&db, &keys, clock).await;
    a_transfer_refuses_a_taken_name(&db, &keys, clock).await;
    a_collision_suffix_fits_in_the_app_name(&db, &keys, clock).await;
    a_transfer_refuses_a_successor_being_removed(&db, &keys, clock).await;
    transfers_share_an_ownership_limit(&db, &keys, clock).await;
    a_transfer_parks_the_lease_it_commits_with(&db, &keys, clock).await;
    a_removal_catches_memberships_added_during_its_first_sweep(&db, &keys, clock).await;
    stale_user_versions_do_not_change_membership_or_ownership(&db, &keys, clock).await;
    a_hand_over_carries_every_field_of_the_store_record(&db, &keys, clock).await;
    a_viewer_never_becomes_owner(&db, &keys, clock).await;
    a_repair_pass_goes_on_past_a_person_it_cannot_repair(&db, &keys, clock).await;
    a_repair_marks_nothing_once_the_removal_is_undone(&db, &keys, clock).await;
    a_repair_checks_the_removal_and_holder_when_it_parks(&db, &keys, clock).await;
    // Last of the shared-app cases: it erases what is due by then.
    a_hand_over_that_fails_forever_erases_nothing(&db, &keys, clock).await;
    field_key_rotation(&db, &keys).await;
}

// ---- small helpers ----

fn item(pk: &str, sk: &str, n: i64) -> Item {
    Item::new(pk, sk, json!({ "n": n }))
}

async fn put(db: &dyn StateDb, pk: &str, sk: &str, cond: Cond) -> Result<(), StateError> {
    db.write(vec![Write::put(item(pk, sk, 0), cond)]).await
}

async fn version(db: &dyn StateDb, pk: &str, sk: &str) -> Option<u64> {
    db.get(pk, sk).await.unwrap().map(|i| i.version)
}

#[track_caller]
fn conflict(r: Result<(), StateError>) {
    assert!(
        matches!(r, Err(StateError::Conflict)),
        "expected Conflict, got {r:?}"
    );
}

#[track_caller]
fn invalid(r: Result<(), StateError>) {
    assert!(
        matches!(r, Err(StateError::Invalid(_))),
        "expected Invalid, got {r:?}"
    );
}

fn sks(items: &[Item]) -> Vec<&str> {
    items.iter().map(|i| i.sk.as_str()).collect()
}

fn s(text: &str) -> Sensitive<String> {
    Sensitive::new(text.to_owned())
}

fn uid() -> UserId {
    UserId::from_uuid(Uuid::now_v7())
}

fn sid() -> StoreId {
    StoreId::from_uuid(Uuid::now_v7())
}

async fn raw(db: &dyn StateDb, pk: &str, sk: &str) -> Value {
    db.get(pk, sk).await.unwrap().expect("item exists").doc
}

fn new_store(name: &str) -> NewStore {
    NewStore {
        id: sid(),
        name: s(name),
    }
}

async fn make_user(
    users: &Users,
    issuer: &str,
    subject: &str,
    now: i64,
) -> Versioned<crate::record::User> {
    let new = NewUser {
        id: uid(),
        issuer: issuer.into(),
        subject: s(subject),
        email: Some(s(&format!("marker-email-{subject}@example.com"))),
        email_verified: true,
        name: Some(s(&format!("marker-name-{subject}"))),
    };
    let (u, created) = users.create(new, new_store("Personal"), now).await.unwrap();
    assert!(created);
    u
}

// ---- the interface ----

async fn meta_cases(db: &Arc<dyn StateDb>) -> FieldKeys {
    let meta = Meta::new(db.clone());
    meta.check_schema().await.unwrap();
    meta.check_schema().await.unwrap();
    assert_eq!(raw(&**db, "meta", "schema").await, json!({ "version": 1 }));
    db.write(vec![Write::put(
        Item::new("meta", "schema", json!({ "version": 2 })),
        Cond::Any,
    )])
    .await
    .unwrap();
    assert!(matches!(
        meta.check_schema().await,
        Err(StateError::SchemaTooNew(2))
    ));
    db.write(vec![Write::put(
        Item::new("meta", "schema", json!({ "version": 1 })),
        Cond::Any,
    )])
    .await
    .unwrap();

    let provider = test_provider();
    let first = meta.field_keys(&provider).await.unwrap();
    let again = meta.field_keys(&provider).await.unwrap();
    let sealed = first.seal_field("p", "s", "f", "value").unwrap();
    assert_eq!(again.open_field("p", "s", "f", &sealed).unwrap(), "value");
    let rec = raw(&**db, "meta", "field-key").await;
    assert_eq!(rec["kek_id"], json!(test_key_set().current_kek_id()));
    first
}

/// After users exist, a missing field key record refuses to start.
async fn field_key_missing(db: &Arc<dyn StateDb>) {
    let meta = Meta::new(db.clone());
    let saved = db.get("meta", "field-key").await.unwrap().unwrap();
    db.write(vec![Write::delete("meta", "field-key", Cond::Any)])
        .await
        .unwrap();
    assert!(matches!(
        meta.field_keys(&test_provider()).await,
        Err(StateError::FieldKeyMissing)
    ));
    db.write(vec![Write::put(saved, Cond::Absent)])
        .await
        .unwrap();
    meta.field_keys(&test_provider()).await.unwrap();
}

async fn puts_and_conditions(db: &dyn StateDb) {
    let pk = "c-put";
    assert!(db.get(pk, "a").await.unwrap().is_none());
    // Any: a new item is version 1, each put adds 1; a version the caller set is ignored.
    let mut it = item(pk, "a", 1);
    it.version = 99;
    db.write(vec![Write::put(it, Cond::Any)]).await.unwrap();
    assert_eq!(version(db, pk, "a").await, Some(1));
    put(db, pk, "a", Cond::Any).await.unwrap();
    assert_eq!(version(db, pk, "a").await, Some(2));
    // The document and the expiry round-trip.
    let doc =
        json!({ "s": "Grüße ✓ \"q\"", "n": -12, "f": 1.5, "a": [1, null, {"x": true}], "z": null });
    let far = START_MS + 1_000 * MILLIS_PER_DAY;
    db.write(vec![Write::put(
        Item::new(pk, "doc", doc.clone()).expiring(Some(far)),
        Cond::Any,
    )])
    .await
    .unwrap();
    let got = db.get(pk, "doc").await.unwrap().unwrap();
    assert_eq!((got.pk.as_str(), got.sk.as_str()), (pk, "doc"));
    assert_eq!(got.doc, doc);
    assert_eq!(got.expires_ms, Some(far));
    // A put without an expiry removes it.
    db.write(vec![Write::put(Item::new(pk, "doc", doc), Cond::Any)])
        .await
        .unwrap();
    assert_eq!(db.get(pk, "doc").await.unwrap().unwrap().expires_ms, None);
    // Absent.
    put(db, pk, "b", Cond::Absent).await.unwrap();
    assert_eq!(version(db, pk, "b").await, Some(1));
    conflict(put(db, pk, "b", Cond::Absent).await);
    assert_eq!(version(db, pk, "b").await, Some(1));
    // Version(n).
    put(db, pk, "b", Cond::Version(1)).await.unwrap();
    assert_eq!(version(db, pk, "b").await, Some(2));
    conflict(put(db, pk, "b", Cond::Version(1)).await);
    conflict(put(db, pk, "b", Cond::Version(3)).await);
    conflict(put(db, pk, "missing", Cond::Version(1)).await);
    assert!(db.get(pk, "missing").await.unwrap().is_none());
    assert_eq!(version(db, pk, "b").await, Some(2));
}

async fn deletes(db: &dyn StateDb) {
    let pk = "c-del";
    put(db, pk, "a", Cond::Any).await.unwrap();
    db.write(vec![Write::delete(pk, "a", Cond::Any)])
        .await
        .unwrap();
    assert!(db.get(pk, "a").await.unwrap().is_none());
    db.write(vec![Write::delete(pk, "a", Cond::Any)])
        .await
        .unwrap();
    put(db, pk, "b", Cond::Any).await.unwrap();
    conflict(
        db.write(vec![Write::delete(pk, "b", Cond::Version(2))])
            .await,
    );
    assert_eq!(version(db, pk, "b").await, Some(1));
    db.write(vec![Write::delete(pk, "b", Cond::Version(1))])
        .await
        .unwrap();
    assert!(db.get(pk, "b").await.unwrap().is_none());
    conflict(
        db.write(vec![Write::delete(pk, "b", Cond::Version(1))])
            .await,
    );
    invalid(db.write(vec![Write::delete(pk, "b", Cond::Absent)]).await);
    // A deleted item starts again at version 1.
    put(db, pk, "b", Cond::Absent).await.unwrap();
    assert_eq!(version(db, pk, "b").await, Some(1));
}

async fn checks(db: &dyn StateDb) {
    let pk = "c-chk";
    put(db, pk, "a", Cond::Any).await.unwrap();
    db.write(vec![
        Write::check(pk, "a", Cond::Version(1)),
        Write::put(item(pk, "b", 0), Cond::Any),
    ])
    .await
    .unwrap();
    assert_eq!(
        version(db, pk, "a").await,
        Some(1),
        "a check changes nothing"
    );
    assert!(db.get(pk, "b").await.unwrap().is_some());
    conflict(
        db.write(vec![
            Write::check(pk, "a", Cond::Version(9)),
            Write::put(item(pk, "c", 0), Cond::Any),
        ])
        .await,
    );
    assert!(db.get(pk, "c").await.unwrap().is_none());
    db.write(vec![
        Write::check(pk, "nothing", Cond::Absent),
        Write::put(item(pk, "d", 0), Cond::Any),
    ])
    .await
    .unwrap();
    conflict(
        db.write(vec![
            Write::check(pk, "a", Cond::Absent),
            Write::put(item(pk, "e", 0), Cond::Any),
        ])
        .await,
    );
    assert!(db.get(pk, "e").await.unwrap().is_none());
    conflict(
        db.write(vec![
            Write::check(pk, "nothing", Cond::Version(1)),
            Write::put(item(pk, "e", 0), Cond::Any),
        ])
        .await,
    );
    invalid(
        db.write(vec![
            Write::check(pk, "a", Cond::Any),
            Write::put(item(pk, "e", 0), Cond::Any),
        ])
        .await,
    );
    assert!(db.get(pk, "e").await.unwrap().is_none());
}

async fn all_or_nothing(db: &dyn StateDb) {
    let pk = "c-aon";
    put(db, pk, "x1", Cond::Any).await.unwrap();
    put(db, pk, "x2", Cond::Any).await.unwrap();
    // The failing condition comes last, then first: neither applies anything.
    for bad_first in [false, true] {
        let mut writes = vec![
            Write::put(item(pk, "x1", 7), Cond::Version(1)),
            Write::delete(pk, "x2", Cond::Any),
            Write::put(item(pk, "x3", 7), Cond::Absent),
        ];
        let bad = Write::put(item(pk, "x4", 7), Cond::Version(5));
        if bad_first {
            writes.insert(0, bad);
        } else {
            writes.push(bad);
        }
        conflict(db.write(writes).await);
        let x1 = db.get(pk, "x1").await.unwrap().unwrap();
        assert_eq!((x1.version, &x1.doc), (1, &json!({ "n": 0 })));
        assert!(db.get(pk, "x2").await.unwrap().is_some());
        assert!(db.get(pk, "x3").await.unwrap().is_none());
        assert!(db.get(pk, "x4").await.unwrap().is_none());
    }
    // The same writes with the condition fixed all apply.
    db.write(vec![
        Write::put(item(pk, "x1", 7), Cond::Version(1)),
        Write::delete(pk, "x2", Cond::Any),
        Write::put(item(pk, "x3", 7), Cond::Absent),
    ])
    .await
    .unwrap();
    assert_eq!(version(db, pk, "x1").await, Some(2));
    assert!(db.get(pk, "x2").await.unwrap().is_none());
    assert!(db.get(pk, "x3").await.unwrap().is_some());
}

async fn write_limits(db: &dyn StateDb) {
    let full: Vec<Write> = (0..MAX_WRITES)
        .map(|i| Write::put(item("c-lim25", &format!("{i:02}"), 0), Cond::Absent))
        .collect();
    db.write(full).await.unwrap();
    assert_eq!(db.query("c-lim25", "", 100, None).await.unwrap().len(), 25);
    let over: Vec<Write> = (0..=MAX_WRITES)
        .map(|i| Write::put(item("c-lim26", &format!("{i:02}"), 0), Cond::Any))
        .collect();
    invalid(db.write(over).await);
    assert!(db.query("c-lim26", "", 100, None).await.unwrap().is_empty());
    invalid(
        db.write(vec![
            Write::put(item("c-lim", "a", 0), Cond::Any),
            Write::check("c-lim", "a", Cond::Absent),
        ])
        .await,
    );
    invalid(
        db.write(vec![Write::put(item("c-lim", "", 0), Cond::Any)])
            .await,
    );
    invalid(
        db.write(vec![Write::put(item("", "a", 0), Cond::Any)])
            .await,
    );
    assert!(db.get("c-lim", "a").await.unwrap().is_none());
    db.write(Vec::new()).await.unwrap();
}

async fn queries(db: &dyn StateDb) {
    let pk = "c-q";
    // Byte order: "A" < "a" < "a#1" < "a#2" < "ab" < "b" < "b#1" < "é" (0xC3).
    let order = ["A", "a", "a#1", "a#2", "ab", "b", "b#1", "\u{e9}"];
    let mut writes: Vec<Write> = order
        .iter()
        .rev()
        .map(|k| Write::put(item(pk, k, 0), Cond::Absent))
        .collect();
    writes.push(Write::put(item("c-q2", "a", 0), Cond::Absent));
    writes.push(Write::put(item("c-q#", "a", 0), Cond::Absent));
    writes.push(Write::put(item("c-", "a", 0), Cond::Absent));
    db.write(writes).await.unwrap();

    let q = |prefix: &'static str, limit: usize, after: Option<&'static str>| async move {
        db.query(pk, prefix, limit, after).await.unwrap()
    };
    assert_eq!(sks(&q("", 100, None).await), order);
    assert_eq!(sks(&q("a", 100, None).await), ["a", "a#1", "a#2", "ab"]);
    assert_eq!(sks(&q("a#", 100, None).await), ["a#1", "a#2"]);
    assert_eq!(sks(&q("a", 2, None).await), ["a", "a#1"]);
    assert_eq!(sks(&q("a", 2, Some("a#1")).await), ["a#2", "ab"]);
    assert_eq!(sks(&q("a", 10, Some("a#15")).await), ["a#2", "ab"]);
    assert_eq!(sks(&q("", 2, Some("ab")).await), ["b", "b#1"]);
    assert_eq!(sks(&q("b", 10, Some("a")).await), ["b", "b#1"]);
    assert!(q("a", 10, Some("ab")).await.is_empty());
    assert!(q("a", 0, None).await.is_empty());
    assert!(q("c", 10, None).await.is_empty());
    assert!(db.query("c-none", "", 10, None).await.unwrap().is_empty());
    assert_eq!(sks(&db.query("c-q2", "", 10, None).await.unwrap()), ["a"]);
    // Paging collects the whole partition in order, ending on a short page.
    let mut all = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = db.query(pk, "", 3, after.as_deref()).await.unwrap();
        let short = page.len() < 3;
        after = page.last().map(|i| i.sk.clone());
        all.extend(page);
        if short {
            break;
        }
    }
    assert_eq!(sks(&all), order);
}

async fn expiry(db: &dyn StateDb, clock: &TestClock) {
    let pk = "c-exp";
    let now = clock.now();
    db.write(vec![Write::put(
        item(pk, "e", 0).expiring(Some(now + 1000)),
        Cond::Absent,
    )])
    .await
    .unwrap();
    db.write(vec![Write::put(item(pk, "live", 0), Cond::Absent)])
        .await
        .unwrap();
    clock.advance(999);
    assert!(
        db.get(pk, "e").await.unwrap().is_some(),
        "live while expires_ms > now"
    );
    clock.advance(1);
    assert!(
        db.get(pk, "e").await.unwrap().is_none(),
        "gone at expires_ms == now"
    );
    assert_eq!(sks(&db.query(pk, "", 10, None).await.unwrap()), ["live"]);
    conflict(put(db, pk, "e", Cond::Version(1)).await);
    conflict(
        db.write(vec![Write::delete(pk, "e", Cond::Version(1))])
            .await,
    );
    conflict(
        db.write(vec![
            Write::check(pk, "e", Cond::Version(1)),
            Write::put(item(pk, "x", 0), Cond::Any),
        ])
        .await,
    );
    db.write(vec![
        Write::check(pk, "e", Cond::Absent),
        Write::put(item(pk, "x", 0), Cond::Any),
    ])
    .await
    .unwrap();
    put(db, pk, "e", Cond::Absent).await.unwrap();
    assert_eq!(
        version(db, pk, "e").await,
        Some(1),
        "a put over an expired item starts at 1"
    );
    // Any over an expired item: 1 or one more than before, by backend.
    let now = clock.now();
    db.write(vec![Write::put(item(pk, "f", 0), Cond::Any)])
        .await
        .unwrap();
    db.write(vec![Write::put(
        item(pk, "f", 0).expiring(Some(now + 1)),
        Cond::Any,
    )])
    .await
    .unwrap();
    clock.advance(1);
    put(db, pk, "f", Cond::Any).await.unwrap();
    let v = version(db, pk, "f").await.unwrap();
    assert!(v == 1 || v == 3, "version {v}");
    // An item written already expired is not there.
    db.write(vec![Write::put(
        item(pk, "past", 0).expiring(Some(now - 5)),
        Cond::Any,
    )])
    .await
    .unwrap();
    assert!(db.get(pk, "past").await.unwrap().is_none());
    // A query keeps going past expired items until it holds `limit` live ones.
    let now = clock.now();
    let writes = (0..10)
        .map(|i| {
            let exp = (i % 2 == 0).then_some(now + 10);
            Write::put(
                item("c-exp-q", &format!("k{i}"), i).expiring(exp),
                Cond::Absent,
            )
        })
        .collect();
    db.write(writes).await.unwrap();
    clock.advance(10);
    assert_eq!(
        sks(&db.query("c-exp-q", "", 3, None).await.unwrap()),
        ["k1", "k3", "k5"]
    );
    assert_eq!(
        sks(&db.query("c-exp-q", "k", 3, Some("k5")).await.unwrap()),
        ["k7", "k9"]
    );
}

async fn concurrent_writers(db: &Arc<dyn StateDb>) {
    let pk = "c-race";
    put(&**db, pk, "one", Cond::Any).await.unwrap();
    for round in 0..5 {
        let v = version(&**db, pk, "one").await.unwrap();
        let tasks: Vec<_> = (0..50)
            .map(|n| {
                let db = db.clone();
                tokio::spawn(async move {
                    db.write(vec![Write::put(item(pk, "one", n), Cond::Version(v))])
                        .await
                })
            })
            .collect();
        let mut won = 0;
        for t in tasks {
            match t.await.unwrap() {
                Ok(()) => won += 1,
                Err(StateError::Conflict) => {}
                Err(e) => panic!("round {round}: {e:?}"),
            }
        }
        assert_eq!(won, 1, "round {round}: exactly one writer wins");
        assert_eq!(version(&**db, pk, "one").await, Some(v + 1));
    }
}

// ---- typed helpers ----

async fn users(db: &Arc<dyn StateDb>, keys: &Arc<FieldKeys>, clock: &TestClock) {
    let users = Users::new(db.clone(), keys.clone());
    let now = clock.now();
    let issuer = "https://issuer.example";
    let alice = make_user(&users, issuer, "marker-sub-alice", now).await;
    let id = alice.value.id;
    let store = alice.value.personal_store_id;

    // Six items, the personal store among them.
    let doc = raw(&**db, &keys::user(id), ONE).await;
    let text = doc.to_string();
    assert!(
        !text.contains("marker"),
        "no personal field in the clear: {text}"
    );
    for f in ["subject", "email", "name"] {
        assert!(doc[f].as_str().unwrap().starts_with("v1."), "{f} is sealed");
    }
    assert_eq!(doc["issuer"], json!(issuer));
    assert_eq!(doc["deleted_by"], Value::Null);
    let sub_hash = doc["sub_hash"].as_str().unwrap().to_owned();
    assert_eq!(sub_hash.len(), 64);
    assert_eq!(
        raw(&**db, &keys::sub(&sub_hash), ONE).await,
        json!({ "user_id": id })
    );
    assert_eq!(raw(&**db, keys::USERS, &id.to_string()).await, json!({}));
    assert_eq!(
        raw(&**db, &keys::store(store), ONE).await,
        json!({ "user_id": id })
    );
    let sdoc = raw(&**db, &keys::user_stores(id), &store.to_string()).await;
    assert_eq!(sdoc["kind"], json!("personal"));
    assert!(sdoc["name"].as_str().unwrap().starts_with("v1."));
    let names = db
        .query(&keys::user_store_names(id), "", 10, None)
        .await
        .unwrap();
    assert_eq!(names.len(), 1);
    assert_eq!(names[0].doc, json!({ "store_id": store }));

    let found = users
        .find(issuer, "marker-sub-alice")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.value, alice.value);
    assert_eq!(
        found.value.email.as_ref().unwrap().expose(),
        "marker-email-marker-sub-alice@example.com"
    );
    assert!(users.find(issuer, "someone-else").await.unwrap().is_none());
    assert!(
        users
            .find("https://other", "marker-sub-alice")
            .await
            .unwrap()
            .is_none()
    );

    // The same person again: the existing user, nothing new written.
    let again = NewUser {
        id: uid(),
        issuer: issuer.into(),
        subject: s("marker-sub-alice"),
        email: None,
        email_verified: false,
        name: None,
    };
    let other = new_store("Personal");
    let other_id = other.id;
    let (got, created) = users.create(again.clone(), other, now).await.unwrap();
    assert!(!created);
    assert_eq!(got.value.id, id);
    assert!(db.get(&keys::user(again.id), ONE).await.unwrap().is_none());
    assert!(db.get(&keys::store(other_id), ONE).await.unwrap().is_none());

    // Two first requests at once create one user.
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let users = users.clone();
        let store = new_store("Personal");
        tasks.push(tokio::spawn(async move {
            let new = NewUser {
                id: uid(),
                issuer: issuer.into(),
                subject: s("marker-sub-bob"),
                email: None,
                email_verified: false,
                name: None,
            };
            users.create(new, store, now).await.unwrap()
        }));
    }
    let a = tasks.remove(0).await.unwrap();
    let b = tasks.remove(0).await.unwrap();
    assert_eq!(a.0.value.id, b.0.value.id);
    assert!(a.1 ^ b.1, "exactly one created");

    // Bookkeeping: only when stale, keeps sealed strings, never undoes a newer write.
    let before = raw(&**db, &keys::user(id), ONE).await;
    users.touch_active(&alice, now).await.unwrap();
    let after = db.get(&keys::user(id), ONE).await.unwrap().unwrap();
    assert_eq!(after.version, alice.version + 1);
    assert_eq!(after.doc["last_active_day"], json!(utc_day(now)));
    for f in ["subject", "email", "name"] {
        assert_eq!(after.doc[f], before[f], "{f} keeps its sealed string");
    }
    let fresh = users.get(id).await.unwrap().unwrap();
    users.touch_active(&fresh, now + 1000).await.unwrap();
    assert_eq!(
        version(&**db, &keys::user(id), ONE).await,
        Some(fresh.version)
    );
    // A stale read conflicts and is ignored.
    users
        .touch_active(&alice, now + MILLIS_PER_DAY)
        .await
        .unwrap();
    let cur = users.get(id).await.unwrap().unwrap();
    assert_eq!(cur.version, fresh.version);
    assert_eq!(cur.value.last_active_day, Some(utc_day(now)));

    // Update: a changed email is sealed again, an unchanged name keeps its string.
    let (_, updated) = users
        .update(id, |u| {
            u.email = Some(s("marker-new@example.com"));
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let doc = raw(&**db, &keys::user(id), ONE).await;
    assert_ne!(doc["email"], before["email"]);
    assert_eq!(doc["name"], before["name"]);
    assert_eq!(
        updated.value.email.unwrap().expose(),
        "marker-new@example.com"
    );
    assert_eq!(
        users
            .get(id)
            .await
            .unwrap()
            .unwrap()
            .value
            .email
            .unwrap()
            .expose(),
        "marker-new@example.com"
    );
    let r = users
        .update(id, |u| {
            u.issuer = "https://evil".into();
            Ok::<_, StateError>(())
        })
        .await;
    assert!(matches!(r, Err(StateError::Invalid(_))));
    let r = users.update(uid(), |_| Ok::<_, StateError>(())).await;
    assert!(matches!(r, Err(StateError::NotFound)));
    // A refusal from the closure ends the loop and writes nothing.
    let v = version(&**db, &keys::user(id), ONE).await;
    let r = users
        .update(id, |_| Err::<(), _>(StateError::StoreDeleted))
        .await;
    assert!(matches!(r, Err(StateError::StoreDeleted)));
    assert_eq!(version(&**db, &keys::user(id), ONE).await, v);

    let listed = users.list(1000, None).await.unwrap();
    assert!(listed.iter().any(|u| u.value.id == id));
    assert!(listed.iter().any(|u| u.value.id == a.0.value.id));
    let first = users.list(1, None).await.unwrap();
    let rest = users.list(1000, Some(first[0].value.id)).await.unwrap();
    assert_eq!(first.len() + rest.len(), listed.len());
}

async fn user_with_email(
    users: &Users,
    subject: &str,
    email: &str,
    verified: bool,
    now: i64,
) -> UserId {
    let new = NewUser {
        id: uid(),
        issuer: "https://issuer.example".into(),
        subject: s(subject),
        email: Some(s(email)),
        email_verified: verified,
        name: None,
    };
    let (u, created) = users.create(new, new_store("Personal"), now).await.unwrap();
    assert!(created);
    u.value.id
}

async fn ids_by_email(users: &Users, email: &str) -> Vec<UserId> {
    let mut ids: Vec<UserId> = users
        .find_by_email(email)
        .await
        .unwrap()
        .into_iter()
        .map(|u| u.value.id)
        .collect();
    ids.sort_by_key(|id| id.uuid());
    ids
}

async fn the_email_index_follows_a_changed_email(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let users = Users::new(db.clone(), keys.clone());
    let now = clock.now();
    let id = user_with_email(&users, "email-ann", "Marker-Ann@Example.com", true, now).await;
    assert_eq!(ids_by_email(&users, "marker-ann@example.com").await, [id]);
    let hash = users
        .get(id)
        .await
        .unwrap()
        .unwrap()
        .value
        .email_hash
        .unwrap();
    assert_eq!(hash.len(), 64);
    assert_eq!(
        raw(&**db, &keys::user_emails(&hash), &id.to_string()).await,
        json!({ "user_id": id }),
        "the index item holds the user only"
    );

    // A changed email moves the item in the same write.
    users
        .update(id, |u| {
            u.email = Some(s("marker-ann-new@example.com"));
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    assert!(
        ids_by_email(&users, "marker-ann@example.com")
            .await
            .is_empty()
    );
    assert!(
        db.get(&keys::user_emails(&hash), &id.to_string())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        ids_by_email(&users, "MARKER-ANN-NEW@example.com").await,
        [id]
    );

    // An email that is no longer verified leaves the index; a newly verified one, noted
    // with a bookkeeping write, comes in.
    users
        .update(id, |u| {
            u.email_verified = false;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    assert!(
        ids_by_email(&users, "marker-ann-new@example.com")
            .await
            .is_empty()
    );
    let current = users.get(id).await.unwrap().unwrap();
    assert_eq!(current.value.email_hash, None);
    users
        .note_email(&current, "marker-ann-again@example.com")
        .await
        .unwrap();
    assert_eq!(
        ids_by_email(&users, "marker-ann-again@example.com").await,
        [id]
    );

    // A user written before the index existed gets the item at the next write of the
    // record, as at a sign-in.
    unindex_email(&**db, id).await;
    assert!(
        ids_by_email(&users, "marker-ann-again@example.com")
            .await
            .is_empty()
    );
    users.update(id, |_| Ok::<_, StateError>(())).await.unwrap();
    assert_eq!(
        ids_by_email(&users, "marker-ann-again@example.com").await,
        [id]
    );
}

async fn find_by_email_returns_every_match(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let users = Users::new(db.clone(), keys.clone());
    let now = clock.now();
    let mut both = vec![
        user_with_email(&users, "email-pat-1", "Marker-Pat@Example.com", true, now).await,
        user_with_email(&users, "email-pat-2", "marker-pat@example.com", true, now).await,
    ];
    both.sort_by_key(|id| id.uuid());
    let unverified =
        user_with_email(&users, "email-pat-3", "marker-pat@example.com", false, now).await;
    user_with_email(&users, "email-other", "marker-other@example.com", true, now).await;
    assert_eq!(ids_by_email(&users, "MARKER-PAT@example.com").await, both);
    assert!(
        ids_by_email(&users, "marker-nobody@example.com")
            .await
            .is_empty()
    );
    // A user marked deleted is still a match: the caller decides.
    users
        .update(both[0], |u| {
            u.deleted_at_ms = Some(now);
            u.deleted_by = Some(crate::record::DeletedBy::Owner);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    assert_eq!(ids_by_email(&users, "marker-pat@example.com").await, both);
    assert!(
        !ids_by_email(&users, "marker-pat@example.com")
            .await
            .contains(&unverified)
    );
    // Undone, so that the erase cases later find no one due.
    users
        .update(both[0], |u| {
            u.deleted_at_ms = None;
            u.deleted_by = None;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
}

async fn stores(db: &Arc<dyn StateDb>, keys: &Arc<FieldKeys>, clock: &TestClock) {
    let users = Users::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let now = clock.now();
    let carol = make_user(&users, "https://issuer.example", "carol", now)
        .await
        .value;

    let notes = new_store("marker-app-Notes");
    let nid = notes.id;
    let created = stores.create_app(carol.id, notes, now).await.unwrap();
    assert_eq!(created.version, 1);
    assert_eq!(created.value.kind, StoreKind::App);
    let by_id = stores.get(nid).await.unwrap().unwrap();
    assert_eq!(by_id.value, created.value);
    assert_eq!(by_id.value.name.expose(), "marker-app-Notes");
    assert!(
        !raw(&**db, &keys::user_stores(carol.id), &nid.to_string())
            .await
            .to_string()
            .contains("marker")
    );
    for dup in ["marker-app-notes", "MARKER-APP-NOTES"] {
        let r = stores.create_app(carol.id, new_store(dup), now).await;
        assert!(matches!(r, Err(StateError::AlreadyExists)), "{dup}: {r:?}");
    }
    let list = stores.list(carol.id).await.unwrap();
    assert_eq!(list.len(), 2);
    assert!(stores.get(sid()).await.unwrap().is_none());

    // Updates keep the sealed name and move the version.
    let name_before =
        raw(&**db, &keys::user_stores(carol.id), &nid.to_string()).await["name"].clone();
    let (_, up) = stores
        .update(carol.id, nid, |r| {
            r.memory_count = 5;
            r.last_write_client = Some(s("marker-client"));
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    assert_eq!(up.version, 2);
    let doc = raw(&**db, &keys::user_stores(carol.id), &nid.to_string()).await;
    assert_eq!(doc["name"], name_before);
    assert!(
        doc["last_write_client"]
            .as_str()
            .unwrap()
            .starts_with("v1.")
    );
    assert_eq!(
        stores
            .get_of(carol.id, nid)
            .await
            .unwrap()
            .unwrap()
            .value
            .last_write_client
            .unwrap()
            .expose(),
        "marker-client"
    );
    let r = stores
        .update(carol.id, nid, |r| {
            r.name = s("other");
            Ok::<_, StateError>(())
        })
        .await;
    assert!(matches!(r, Err(StateError::Invalid(_))));
    // Concurrent writers to one store record all land, through the retry.
    let tasks: Vec<_> = (0..3)
        .map(|_| {
            let stores = stores.clone();
            let user = carol.id;
            tokio::spawn(async move {
                stores
                    .update(user, nid, |r| {
                        r.namespace_count += 1;
                        Ok::<_, StateError>(())
                    })
                    .await
                    .map(|_| ())
            })
        })
        .collect();
    for t in tasks {
        t.await.unwrap().unwrap();
    }
    assert_eq!(
        stores
            .get_of(carol.id, nid)
            .await
            .unwrap()
            .unwrap()
            .value
            .namespace_count,
        3
    );
    // Marking a store deleted gives back its reserved room; its snapshot still counts
    // until it is erased.
    stores
        .update(carol.id, nid, |r| {
            (r.snapshot_bytes, r.reserved_bytes) = (10, 5);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    assert_eq!(stores.used(Account::Owner(carol.id)).await.unwrap(), 15);
    let marked = stores.mark_deleted(carol.id, nid, now).await.unwrap();
    assert_eq!(
        (marked.value.snapshot_bytes, marked.value.reserved_bytes),
        (10, 0)
    );
    assert_eq!(stores.used(Account::Owner(carol.id)).await.unwrap(), 10);
    stores
        .update(carol.id, nid, |r| {
            (r.deleted_at_ms, r.snapshot_bytes) = (None, 0);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();

    // Rename moves the name item; a taken name is refused; a change of case keeps the item.
    let names_pk = keys::user_store_names(carol.id);
    stores.rename(carol.id, nid, s("Journal")).await.unwrap();
    let names = db.query(&names_pk, "", 10, None).await.unwrap();
    assert_eq!(names.len(), 2);
    assert!(
        names
            .iter()
            .any(|n| n.sk == keys::name_hash(keys, "journal"))
    );
    assert!(
        !names
            .iter()
            .any(|n| n.sk == keys::name_hash(keys, "marker-app-notes"))
    );
    let r = stores.rename(carol.id, nid, s("PERSONAL")).await;
    assert!(matches!(r, Err(StateError::AlreadyExists)), "{r:?}");
    let renamed = stores.rename(carol.id, nid, s("JOURNAL")).await.unwrap();
    assert_eq!(renamed.value.name.expose(), "JOURNAL");
    assert_eq!(db.query(&names_pk, "", 10, None).await.unwrap().len(), 2);
    stores
        .create_app(carol.id, new_store("marker-app-Notes"), now)
        .await
        .unwrap();

    // At most 1,000 apps, counting deleted ones; the personal store does not count.
    let dave = make_user(&users, "https://issuer.example", "dave", now)
        .await
        .value;
    let mut seed = Vec::new();
    let mut shared = None;
    for i in 0..MAX_APPS - 1 {
        let new = new_store(&format!("app {i}"));
        let mut rec = StoreRecord::new(new.id, dave.id, StoreKind::App, format!("app {i}"), now);
        if i == 0 {
            // Deleted apps count too. A mark far ahead keeps the erase cases from erasing it.
            rec.deleted_at_ms = Some(now + 1000 * MILLIS_PER_DAY);
        }
        (rec.snapshot_bytes, rec.reserved_bytes, rec.kept_bytes) = (3, 2, 1);
        // A shared app counts only toward its own allowance.
        rec.shared = i == 1;
        let mut writes = store_writes(keys, &rec).unwrap();
        if rec.shared {
            // Its ID index too: a shared app's usage is read by its ID alone.
            shared = Some(rec.id);
            seed.push(writes.remove(1));
        }
        seed.push(writes.remove(0));
    }
    for chunk in seed.chunks(MAX_WRITES) {
        db.write(chunk.to_vec()).await.unwrap();
    }
    // The usage of an account of 1,000 stores (the deleted one among them) is one query;
    // this is what the broker's `room` reads.
    let started = std::time::Instant::now();
    let used = stores.used(Account::Owner(dave.id)).await.unwrap();
    println!("the usage of 1,000 stores took {:?}", started.elapsed());
    assert_eq!(used, (MAX_APPS as u64 - 2) * 6);
    let shared = Account::SharedApp(shared.unwrap());
    assert_eq!(stores.used(shared).await.unwrap(), 6);
    stores
        .create_app(dave.id, new_store("one more"), now)
        .await
        .unwrap();
    let r = stores.create_app(dave.id, new_store("too many"), now).await;
    assert!(matches!(r, Err(StateError::LimitReached)), "{r:?}");
    // Remove the seeded records again, so that the later cases stay small.
    let wipe: Vec<Write> = seed
        .iter()
        .map(|w| {
            let (pk, sk) = w.key();
            Write::delete(pk, sk, Cond::Any)
        })
        .collect();
    for chunk in wipe.chunks(MAX_WRITES) {
        db.write(chunk.to_vec()).await.unwrap();
    }
}

async fn api_keys(db: &Arc<dyn StateDb>, keys: &Arc<FieldKeys>, clock: &TestClock) {
    let users = Users::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let api = ApiKeys::new(db.clone(), keys.clone());
    let now = clock.now();
    let erin = make_user(&users, "https://issuer.example", "erin", now)
        .await
        .value;
    let store = erin.personal_store_id;
    let new_key = |days: i64| {
        let (_, hash, prefix) = knoggin_crypto::token::new_api_key().unwrap();
        NewApiKey {
            id: Uuid::now_v7(),
            hash,
            prefix,
            key_expires_ms: now + days * MILLIS_PER_DAY,
        }
    };
    let both = [Permission::Read, Permission::Write];

    let k1 = new_key(90);
    let created = api
        .create(
            erin.id,
            erin.id,
            store,
            k1.clone(),
            s("marker-key-one"),
            both.to_vec(),
            now,
        )
        .await
        .unwrap();
    let hash = keys::secret_hash(&k1.hash);
    let by_hash = db.get(&keys::key(&hash), ONE).await.unwrap().unwrap();
    let in_store = db
        .get(&keys::store_keys(store), &k1.id.to_string())
        .await
        .unwrap()
        .unwrap();
    let expires = Some(k1.key_expires_ms + 30 * MILLIS_PER_DAY);
    assert_eq!(
        (by_hash.expires_ms, in_store.expires_ms),
        (expires, expires)
    );
    assert_eq!(in_store.doc["hash"], json!(hash));
    assert!(by_hash.doc.get("hash").is_none());
    for d in [&by_hash.doc, &in_store.doc] {
        assert!(!d.to_string().contains("marker"));
        assert_eq!(d["permissions"], json!(["memory:read", "memory:write"]));
    }
    let got = api.get(&k1.hash).await.unwrap().unwrap();
    assert_eq!(got.value, created);
    assert_eq!(got.value.name.expose(), "marker-key-one");
    assert!(got.value.is_active(now));
    assert!(!got.value.is_active(k1.key_expires_ms));
    let listed = api.list(store).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].value.hash.as_str(), &listed[0].value.key),
        (hash.as_str(), &created)
    );

    // Last use goes to both copies, once a day, keeping the sealed names.
    let twin = api.twin(&got.value).await.unwrap();
    assert!(ApiKeys::copies_agree(
        &got.value,
        &k1.hash,
        twin.as_ref().map(|t| &t.value)
    ));
    api.touch_used(&got, &k1.hash, now, twin.as_ref())
        .await
        .unwrap();
    let by_hash2 = db.get(&keys::key(&hash), ONE).await.unwrap().unwrap();
    let in_store2 = db
        .get(&keys::store_keys(store), &k1.id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((by_hash2.version, in_store2.version), (2, 2));
    assert_eq!(by_hash2.doc["last_used_day"], json!(utc_day(now)));
    assert_eq!(in_store2.doc["last_used_day"], json!(utc_day(now)));
    assert_eq!(by_hash2.doc["name"], by_hash.doc["name"]);
    assert_eq!(in_store2.doc["name"], in_store.doc["name"]);
    let fresh = api.get(&k1.hash).await.unwrap().unwrap();
    let twin = api.twin(&fresh.value).await.unwrap();
    api.touch_used(&fresh, &k1.hash, now + 1, twin.as_ref())
        .await
        .unwrap();
    assert_eq!(version(&**db, &keys::key(&hash), ONE).await, Some(2));
    // A stale read never undoes a revocation.
    let revoked = api.revoke(store, k1.id, now + 5).await.unwrap();
    assert_eq!(revoked.revoked_ms, Some(now + 5));
    let twin = api.twin(&fresh.value).await.unwrap();
    assert!(!ApiKeys::copies_agree(
        &fresh.value,
        &k1.hash,
        twin.as_ref().map(|t| &t.value)
    ));
    api.touch_used(&fresh, &k1.hash, now + MILLIS_PER_DAY, twin.as_ref())
        .await
        .unwrap();
    let after = api.get(&k1.hash).await.unwrap().unwrap();
    assert_eq!(after.value.revoked_ms, Some(now + 5));
    assert_eq!(after.value.last_used_day, Some(utc_day(now)));
    assert!(!after.value.is_active(now + 6));
    // Revoked: both copies, records expire 30 days after the revocation.
    let expires = Some(now + 5 + 30 * MILLIS_PER_DAY);
    assert_eq!(after.expires_ms, expires);
    let in_store3 = api.list(store).await.unwrap().remove(0);
    assert_eq!(in_store3.value.key.revoked_ms, Some(now + 5));
    assert_eq!(in_store3.expires_ms, expires);
    let again = api.revoke(store, k1.id, now + 50).await.unwrap();
    assert_eq!(again.revoked_ms, Some(now + 5));
    assert!(matches!(
        api.revoke(store, Uuid::now_v7(), now).await,
        Err(StateError::NotFound)
    ));

    // The maker is kept on both copies, apart from the user the store sits under.
    let maker = UserId::from_uuid(Uuid::now_v7());
    let k2 = new_key(30);
    let made = api
        .create(
            erin.id,
            maker,
            store,
            k2.clone(),
            s("marker-key-two"),
            vec![Permission::Read],
            now,
        )
        .await
        .unwrap();
    assert_eq!((made.user_id, made.created_by), (erin.id, maker));
    assert_eq!(api.get(&k2.hash).await.unwrap().unwrap().value, made);
    let listed = api.list(store).await.unwrap();
    assert!(listed.iter().any(|k| k.value.key == made));

    // Rotation: a new key with the same name and permissions, made by the person rotating,
    // the old one revoked.
    let rotator = UserId::from_uuid(Uuid::now_v7());
    let k3 = new_key(90);
    let rotated = api
        .rotate(erin.id, rotator, store, k2.id, k3.clone(), now + 10)
        .await
        .unwrap();
    assert_eq!(rotated.name.expose(), "marker-key-two");
    assert_eq!(rotated.permissions, vec![Permission::Read]);
    assert_eq!(rotated.created_by, rotator);
    assert_eq!(api.get(&k3.hash).await.unwrap().unwrap().value, rotated);
    let listed = api.list(store).await.unwrap();
    assert!(listed.iter().any(|k| k.value.key == rotated));
    assert!(
        api.get(&k3.hash)
            .await
            .unwrap()
            .unwrap()
            .value
            .is_active(now + 10)
    );
    assert_eq!(
        api.get(&k2.hash).await.unwrap().unwrap().value.revoked_ms,
        Some(now + 10)
    );
    assert_eq!(api.list(store).await.unwrap().len(), 3);
    let r = api
        .rotate(erin.id, erin.id, store, k1.id, new_key(90), now)
        .await;
    assert!(matches!(r, Err(StateError::NotFound)), "{r:?}");

    // A deleted store takes no key.
    stores
        .update(erin.id, store, |r| {
            r.deleted_at_ms = Some(now);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let k4 = new_key(90);
    let r = api
        .create(
            erin.id,
            erin.id,
            store,
            k4.clone(),
            s("k4"),
            both.to_vec(),
            now,
        )
        .await;
    assert!(matches!(r, Err(StateError::StoreDeleted)), "{r:?}");
    assert!(api.get(&k4.hash).await.unwrap().is_none());
    let r = api
        .rotate(erin.id, erin.id, store, k3.id, new_key(90), now)
        .await;
    assert!(matches!(r, Err(StateError::StoreDeleted)), "{r:?}");
    stores
        .update(erin.id, store, |r| {
            r.deleted_at_ms = None;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    api.create(
        erin.id,
        erin.id,
        store,
        k4.clone(),
        s("k4"),
        both.to_vec(),
        now,
    )
    .await
    .unwrap();

    // Revoking every key of a store: each live key's two copies get the time, a revoked
    // key keeps its own, and a second run writes nothing.
    let before = api.list(store).await.unwrap();
    assert!(before.iter().any(|k| k.value.key.revoked_ms.is_none()));
    api.revoke_all(store, now + 20).await.unwrap();
    let after = api.list(store).await.unwrap();
    assert_eq!(after.len(), before.len());
    for (b, a) in before.iter().zip(&after) {
        let want = b.value.key.revoked_ms.or(Some(now + 20));
        assert_eq!(a.value.key.revoked_ms, want, "{}", a.value.key.id);
    }
    for hash in [&k3.hash, &k4.hash] {
        let k = api.get(hash).await.unwrap().unwrap();
        assert_eq!(k.value.revoked_ms, Some(now + 20));
        assert!(!k.value.is_active(now + 20));
    }
    let versions =
        |list: &[Versioned<StoreKey>]| list.iter().map(|k| k.version).collect::<Vec<_>>();
    api.revoke_all(store, now + 30).await.unwrap();
    let again = api.list(store).await.unwrap();
    assert_eq!(versions(&again), versions(&after), "nothing written twice");
    assert_eq!(
        api.get(&k3.hash).await.unwrap().unwrap().value.revoked_ms,
        Some(now + 20)
    );

    // At most 1,000 key records per store, revoked ones included.
    let app = new_store("keys app");
    let app_id = app.id;
    stores.create_app(erin.id, app, now).await.unwrap();
    let seed: Vec<Write> = (0..crate::api_keys::MAX_KEY_RECORDS)
        .map(|i| {
            Write::put(
                item(&keys::store_keys(app_id), &format!("{i:04}"), 0),
                Cond::Absent,
            )
        })
        .collect();
    for chunk in seed.chunks(MAX_WRITES) {
        db.write(chunk.to_vec()).await.unwrap();
    }
    let r = api
        .create(
            erin.id,
            erin.id,
            app_id,
            new_key(90),
            s("one too many"),
            both.to_vec(),
            now,
        )
        .await;
    assert!(matches!(r, Err(StateError::LimitReached)), "{r:?}");
    let r = api
        .rotate(erin.id, erin.id, app_id, Uuid::now_v7(), new_key(90), now)
        .await;
    assert!(matches!(r, Err(StateError::LimitReached)), "{r:?}");
    let wipe: Vec<Write> = (0..crate::api_keys::MAX_KEY_RECORDS)
        .map(|i| Write::delete(keys::store_keys(app_id), format!("{i:04}"), Cond::Any))
        .collect();
    for chunk in wipe.chunks(MAX_WRITES) {
        db.write(chunk.to_vec()).await.unwrap();
    }
}

async fn sessions(db: &Arc<dyn StateDb>, keys: &Arc<FieldKeys>, clock: &TestClock) {
    let users = Users::new(db.clone(), keys.clone());
    let sessions = Sessions::new(db.clone(), keys.clone());
    let now = clock.now();
    let frank = make_user(&users, "https://issuer.example", "frank", now)
        .await
        .value;
    let week = 7 * MILLIS_PER_DAY;
    let hash = |n: u8| [n; 32];

    let s1 = sessions
        .create(&hash(1), frank.id, now, week, None, None)
        .await
        .unwrap();
    assert_eq!(s1.expires_ms, Some(now + week));
    let h1 = keys::secret_hash(&hash(1));
    assert_eq!(
        db.get(&keys::session(&h1), ONE)
            .await
            .unwrap()
            .unwrap()
            .expires_ms,
        Some(now + week)
    );
    let idx = db
        .get(&keys::user_sessions(frank.id), &h1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(idx.doc, json!({ "created_ms": now }));
    // A local session holds whoever signed in, sealed.
    sessions
        .create(
            &hash(2),
            frank.id,
            now + 1,
            week,
            Some(s("marker-email-local")),
            Some(s("marker-name-local")),
        )
        .await
        .unwrap();
    let h2 = keys::secret_hash(&hash(2));
    assert!(
        !raw(&**db, &keys::session(&h2), ONE)
            .await
            .to_string()
            .contains("marker")
    );
    let s2 = sessions.get(&hash(2)).await.unwrap().unwrap();
    assert_eq!(s2.value.email.unwrap().expose(), "marker-email-local");

    // last_seen_ms at most once a minute.
    sessions.touch(&hash(1), &s1, now + 60_000).await.unwrap();
    assert_eq!(version(&**db, &keys::session(&h1), ONE).await, Some(1));
    sessions.touch(&hash(1), &s1, now + 60_001).await.unwrap();
    let s1b = sessions.get(&hash(1)).await.unwrap().unwrap();
    assert_eq!((s1b.version, s1b.value.last_seen_ms), (2, now + 60_001));
    assert_eq!(
        s1b.expires_ms,
        Some(now + week),
        "the touch keeps the expiry"
    );
    sessions.touch(&hash(1), &s1, now + 120_002).await.unwrap();
    assert_eq!(
        sessions
            .get(&hash(1))
            .await
            .unwrap()
            .unwrap()
            .value
            .last_seen_ms,
        now + 60_001
    );

    // The 21st session removes the oldest.
    for n in 3..=21u8 {
        sessions
            .create(&hash(n), frank.id, now + i64::from(n), week, None, None)
            .await
            .unwrap();
    }
    assert_eq!(
        db.query(&keys::user_sessions(frank.id), "", 100, None)
            .await
            .unwrap()
            .len(),
        20
    );
    assert!(sessions.get(&hash(1)).await.unwrap().is_none());
    assert!(
        db.get(&keys::user_sessions(frank.id), &h1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(sessions.get(&hash(2)).await.unwrap().is_some());

    // Logout, then the end of every session but the current one.
    sessions.delete(&hash(2)).await.unwrap();
    assert!(sessions.get(&hash(2)).await.unwrap().is_none());
    assert!(
        db.get(&keys::user_sessions(frank.id), &h2)
            .await
            .unwrap()
            .is_none()
    );
    sessions.delete(&hash(2)).await.unwrap();
    assert_eq!(
        sessions
            .delete_all(frank.id, Some(&hash(21)))
            .await
            .unwrap(),
        18
    );
    let left = db
        .query(&keys::user_sessions(frank.id), "", 100, None)
        .await
        .unwrap();
    assert_eq!(sks(&left), [keys::secret_hash(&hash(21)).as_str()]);
    // A session past its lifetime is gone.
    sessions
        .create(&hash(99), frank.id, clock.now(), 1000, None, None)
        .await
        .unwrap();
    clock.advance(1000);
    assert!(sessions.get(&hash(99)).await.unwrap().is_none());
}

async fn leases_and_containers(db: &Arc<dyn StateDb>, clock: &TestClock) {
    let leases = Leases::new(db.clone());
    let containers = Containers::new(db.clone());
    let now = clock.now();
    let user = Slot::User(uid());
    assert!(leases.get(user).await.unwrap().is_none());
    let mut lease = Lease::default();
    assert_eq!((lease.state, lease.generation), (LeaseState::Parked, 0));
    assert_eq!(
        lease.next_generation(now),
        u64::try_from(now / 1000).unwrap()
    );
    lease.generation = 5_000_000_000;
    assert_eq!(lease.next_generation(now), 5_000_000_001);

    // A container in the pool, then a claim in one write.
    let cid = Uuid::now_v7();
    let mut c = Container::starting(cid, "1.0.0".into(), String::new(), now, now + 1000);
    containers.put(&c, Cond::Absent).await.unwrap();
    c.state = ContainerState::Ready;
    c.address = Some("10.0.0.2:8443".into());
    containers.put(&c, Cond::Version(1)).await.unwrap();
    let ready = containers.get(cid).await.unwrap().unwrap();
    assert_eq!(ready.version, 2);
    assert!(
        containers
            .list()
            .await
            .unwrap()
            .iter()
            .any(|x| x.value.id == cid)
    );

    let mut claimed = ready.value.clone();
    claimed.state = ContainerState::Claimed;
    claimed.slot = Some(user);
    let mut lease = Lease::default();
    lease.generation = lease.next_generation(now);
    lease.set_state(LeaseState::Claiming, now);
    lease.container_id = Some(cid);
    lease.address = ready.value.address.clone();
    let mut writes = Leases::writes(user, &lease, Cond::Absent).unwrap();
    writes.push(Containers::write(&claimed, ready.cond()).unwrap());
    db.write(writes).await.unwrap();
    assert!(
        db.get(keys::ACTIVE_LEASES, &user.to_string())
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(leases.list_active(1000, None).await.unwrap(), vec![user]);
    // A second router with the same reads loses, and changes nothing.
    let other = Slot::User(uid());
    let mut writes = Leases::writes(other, &lease, Cond::Absent).unwrap();
    writes.push(Containers::write(&claimed, ready.cond()).unwrap());
    conflict(db.write(writes).await);
    assert!(leases.get(other).await.unwrap().is_none());
    assert!(
        db.get(keys::ACTIVE_LEASES, &other.to_string())
            .await
            .unwrap()
            .is_none()
    );

    // Park requests: the first one stays; only parking clears it.
    let mut l = leases.get(user).await.unwrap().unwrap();
    l.value.set_state(LeaseState::Warm, now + 1);
    l.value.add_claim(now + 1);
    assert!(l.value.request_park(ParkReason::Upgrade, now + 2));
    assert!(!l.value.request_park(ParkReason::Drain, now + 3));
    leases.put(user, &l.value, l.cond()).await.unwrap();
    let l = leases.get(user).await.unwrap().unwrap();
    assert_eq!(l.value.park_requested(), Some(ParkReason::Upgrade));
    assert_eq!(l.value.park_requested_ms(), Some(now + 2));
    assert_eq!(l.value.claims(now + 1), 1);
    let mut parked = l.value.clone();
    parked.set_state(LeaseState::Parked, now + 4);
    assert_eq!(parked.park_requested(), None);
    assert_eq!(parked.park_requested_ms(), None);
    leases.put(user, &parked, l.cond()).await.unwrap();
    assert!(
        db.get(keys::ACTIVE_LEASES, &user.to_string())
            .await
            .unwrap()
            .is_none()
    );
    conflict(leases.put(user, &parked, l.cond()).await);

    // claims and abnormal ends keep the last 10 minutes.
    let ten = crate::record::LEASE_WINDOW_MS;
    let mut l = Lease::default();
    l.add_claim(now);
    l.add_claim(now + ten / 2);
    l.add_claim(now + ten);
    assert_eq!(l.claims(now + ten), 2);
    l.add_abnormal_end(now, EndKind::Memory);
    l.add_abnormal_end(now + 1, EndKind::Failed);
    assert_eq!(l.abnormal_ends(now + ten).len(), 1);
    l.add_abnormal_end(now + ten + 1, EndKind::Failed);
    assert_eq!(l.abnormal_ends(now + ten + 1).len(), 1);
    leases.put(user, &l, Cond::Any).await.unwrap();
    assert_eq!(leases.get(user).await.unwrap().unwrap().value, l);

    // The first stop reason stays.
    let mut c = containers.get(cid).await.unwrap().unwrap();
    assert!(c.value.set_stop_reason(StopReason::Unresponsive));
    assert!(!c.value.set_stop_reason(StopReason::Rollout));
    containers.put(&c.value, c.cond()).await.unwrap();
    let c2 = containers.get(cid).await.unwrap().unwrap();
    assert_eq!(c2.value.stop_reason(), Some(StopReason::Unresponsive));
    conflict(containers.delete(cid, c.cond()).await);
    containers.delete(cid, c2.cond()).await.unwrap();
    assert!(containers.get(cid).await.unwrap().is_none());
}

/// A user's own lease and the lease of one of their apps are two records with two
/// active-lease items, under `lease#user:<id>` and `lease#store:<id>`.
async fn leases_are_kept_per_slot(db: &Arc<dyn StateDb>, clock: &TestClock) {
    let leases = Leases::new(db.clone());
    let now = clock.now();
    let user = uid();
    let store = StoreId::from_uuid(Uuid::now_v7());
    let (mine, its) = (Slot::User(user), Slot::Store(store));
    assert_eq!(mine.to_string(), format!("user:{user}"));
    assert_eq!(its.to_string(), format!("store:{store}"));
    assert_eq!(mine.to_string().parse::<Slot>().unwrap(), mine);
    assert_eq!(its.to_string().parse::<Slot>().unwrap(), its);
    for (case, bad) in [
        String::new(),
        user.to_string(),
        format!("app:{store}"),
        format!("user:{}", user.uuid().simple()),
        format!("store:{store}x"),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(bad.parse::<Slot>().is_err(), "case {case}");
    }
    assert_eq!(
        serde_json::to_value(mine).unwrap(),
        json!({ "user": user.to_string() })
    );
    assert_eq!(
        serde_json::from_value::<Slot>(json!({ "store": store.to_string() })).unwrap(),
        its
    );

    let mut a = Lease::default();
    a.generation = 10;
    a.set_state(LeaseState::Warm, now);
    let mut b = Lease::default();
    b.generation = 20;
    b.set_state(LeaseState::Claiming, now);
    leases.put(mine, &a, Cond::Absent).await.unwrap();
    leases.put(its, &b, Cond::Absent).await.unwrap();
    assert!(
        db.get(&format!("lease#user:{user}"), ONE)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        db.get(&format!("lease#store:{store}"), ONE)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        leases.get(mine).await.unwrap().unwrap().value.generation,
        10
    );
    assert_eq!(leases.get(its).await.unwrap().unwrap().value.generation, 20);
    let active = leases.list_active(1000, None).await.unwrap();
    assert!(active.contains(&mine) && active.contains(&its));
    // Paging goes on after a slot of either kind.
    let all: Vec<Slot> = {
        let mut out = Vec::new();
        let mut after = None;
        loop {
            let page = leases.list_active(1, after).await.unwrap();
            let Some(&last) = page.last() else { break };
            out.extend(page);
            after = Some(last);
        }
        out
    };
    assert_eq!(all, active);

    // Parking one leaves the other active.
    let read = leases.get(its).await.unwrap().unwrap();
    let mut parked = read.value.clone();
    parked.set_state(LeaseState::Parked, now + 1);
    leases.put(its, &parked, read.cond()).await.unwrap();
    let active = leases.list_active(1000, None).await.unwrap();
    assert!(active.contains(&mine) && !active.contains(&its));

    // A container record names its slot, whom it is charged to and when it was claimed.
    let containers = Containers::new(db.clone());
    let mut c = Container::starting(Uuid::now_v7(), "1.0.0".into(), String::new(), now, now + 1);
    c.state = ContainerState::Claimed;
    c.slot = Some(its);
    c.charged_to = Some(user);
    c.claimed_ms = Some(now);
    containers.put(&c, Cond::Absent).await.unwrap();
    let back = containers.get(c.id).await.unwrap().unwrap().value;
    assert_eq!(back, c);
    let doc = raw(&**db, keys::CONTAINERS, &c.id.to_string()).await;
    assert_eq!(doc["slot"], json!({ "store": store.to_string() }));
    containers.delete(c.id, Cond::Any).await.unwrap();
    leases
        .put(mine, &Lease::default(), Cond::Any)
        .await
        .unwrap();
}

/// Where each kind of store is served, and the holder round-trips.
async fn a_store_record_names_its_slot(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let users = Users::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let now = clock.now();
    let owner = make_user(&users, "https://issuer.example", "slot-owner", now)
        .await
        .value;
    let personal = stores
        .get(owner.personal_store_id)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert!(!personal.isolated && !personal.shared && personal.holder.is_none());
    assert_eq!(personal.slot(), Slot::User(owner.id));
    let mut slots = Vec::new();
    for (name, isolated, shared) in [
        ("slot-normal", false, false),
        ("slot-isolated", true, false),
        ("slot-shared", false, true),
    ] {
        let new = new_store(name);
        let id = new.id;
        stores.create_app(owner.id, new, now).await.unwrap();
        let holder = Holder {
            slot: Slot::Store(id),
            generation: 77,
        };
        stores
            .update(owner.id, id, |r| {
                r.isolated = isolated;
                r.shared = shared;
                r.holder = Some(holder);
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
        let back = stores.get(id).await.unwrap().unwrap().value;
        assert_eq!(
            (back.isolated, back.shared, back.holder),
            (isolated, shared, Some(holder))
        );
        let doc = raw(&**db, &keys::user_stores(owner.id), &id.to_string()).await;
        assert_eq!(
            doc["holder"],
            json!({ "slot": { "store": id.to_string() }, "generation": 77 }),
            "the holder is plain"
        );
        assert_eq!(
            (doc["isolated"].clone(), doc["shared"].clone()),
            (json!(isolated), json!(shared))
        );
        slots.push((back.slot(), id));
    }
    assert_eq!(
        slots[0].0,
        Slot::User(owner.id),
        "a normal app shares the user's container"
    );
    assert_eq!(
        slots[1].0,
        Slot::Store(slots[1].1),
        "an isolated app has its own"
    );
    assert_eq!(
        slots[2].0,
        Slot::Store(slots[2].1),
        "a shared app has its own"
    );
    // A record written before these fields existed reads as a normal store.
    let mut doc = raw(&**db, &keys::user_stores(owner.id), &slots[0].1.to_string()).await;
    for field in ["isolated", "shared", "holder"] {
        doc.as_object_mut().unwrap().remove(field);
    }
    // The sealed fields stay sealed strings here, which still read as text.
    let old: StoreRecord = serde_json::from_value(doc).unwrap();
    assert_eq!(old.slot(), Slot::User(owner.id));
    assert!(old.holder.is_none());
}

async fn leader_and_rollout(db: &Arc<dyn StateDb>, clock: &TestClock) {
    let meta = Meta::new(db.clone());
    let now = clock.now();
    assert!(meta.leader().await.unwrap().is_none());
    let lead = Leader {
        router_id: "r1".into(),
        build: "1.0.0".into(),
        until_ms: now + 30_000,
    };
    meta.put_leader(&lead, Cond::Absent).await.unwrap();
    let held = meta.leader().await.unwrap().unwrap();
    assert_eq!(held.value, lead);
    let rival = Leader {
        router_id: "r2".into(),
        ..lead.clone()
    };
    conflict(meta.put_leader(&rival, Cond::Absent).await);
    clock.advance(30_000);
    assert!(
        meta.leader().await.unwrap().is_none(),
        "an expired leader is absent"
    );
    let rival = Leader {
        until_ms: clock.now() + 30_000,
        ..rival
    };
    meta.put_leader(&rival, Cond::Absent).await.unwrap();
    assert_eq!(meta.leader().await.unwrap().unwrap().value.router_id, "r2");

    assert!(meta.rollout().await.unwrap().is_none());
    let spec = crate::record::BuildSpec {
        build: "1.0.0".into(),
        spec: String::new(),
    };
    let r = Rollout {
        claim: spec.clone(),
        desired: spec,
        retire_before_ms: None,
        launches_stopped: false,
    };
    meta.put_rollout(&r, Cond::Absent).await.unwrap();
    let got = meta.rollout().await.unwrap().unwrap();
    assert_eq!(got.value, r);
    conflict(meta.put_rollout(&r, Cond::Absent).await);
    meta.put_rollout(&r, got.cond()).await.unwrap();

    // The identity provider's event cursor: written under a version, cleared by a write.
    assert!(meta.provider_cursor().await.unwrap().is_none());
    let c = crate::ProviderCursor {
        after: "event_01".into(),
        updated_ms: now,
        event_ms: Some(now - 1_000),
    };
    meta.put_provider_cursor(&c, Cond::Absent).await.unwrap();
    let got = meta.provider_cursor().await.unwrap().unwrap();
    assert_eq!(got.value, c);
    conflict(meta.put_provider_cursor(&c, Cond::Absent).await);
    let empty = crate::ProviderCursor {
        after: String::new(),
        updated_ms: now + 1,
        event_ms: c.event_ms,
    };
    meta.put_provider_cursor(&empty, got.cond()).await.unwrap();
    conflict(meta.put_provider_cursor(&c, got.cond()).await);
    assert_eq!(meta.provider_cursor().await.unwrap().unwrap().value, empty);
}

/// Marks, the last restore, left-behind ranges, chain figures and the full-copy wait
/// round-trip on the store record, and the lifecycle task's view reads the marks and the
/// restore target without the field key.
async fn marks_restores_and_chain_figures_round_trip(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let users = Users::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let now = clock.now();
    let user = make_user(&users, "https://issuer.example", "marks", now)
        .await
        .value;
    let id = user.personal_store_id;
    let at = |sequence| Newest {
        generation: 1,
        sequence,
    };
    let mut expected = stores.get_of(user.id, id).await.unwrap().unwrap().value;
    expected.newest = Some(at(9));
    expected
        .begin_restore(
            &RestoreAsk {
                id: Uuid::now_v7(),
                target: at(3),
                by: Actor::User(user.id),
                person: true,
                undo_forgets: false,
                below_floor: false,
                undoes: None,
                scope_restore: Some(Uuid::now_v7()),
            },
            now,
        )
        .unwrap();
    expected.last_restore.as_mut().unwrap().finished_ms = Some(now);
    let keeper = Keeper {
        by: KeeperId::User(user.id),
        operator: true,
        at_ms: now,
        until_ms: None,
        request_id: None,
    };
    // A key's keep counts the bytes; the operator's beside it counts against nobody.
    let by_key = Keeper {
        by: KeeperId::Key(Uuid::now_v7()),
        operator: false,
        ..keeper
    };
    expected.keep(at(4), by_key, 1234, now).unwrap();
    expected.keep(at(4), keeper, 1234, now).unwrap();
    let manual = expected.mark_of(at(5), now).unwrap();
    manual.kind = MarkKind::Manual;
    manual.keep_until_ms = Some(now + MILLIS_PER_DAY);
    manual.delete_due_ms = Some(now + 2 * MILLIS_PER_DAY);
    manual.released = true;
    manual.by_key = true;
    expected.left_behind.push(NameRange {
        from: at(1),
        to: at(2),
    });
    expected.chain = Some(ChainFigures {
        base: at(6),
        tip: at(9),
        base_bytes: 5000,
        change_bytes: 300,
        change_files: 3,
        generations: 1,
    });
    expected.rebase = Some(RebaseDue {
        since_ms: now,
        attempts: 2,
        next_try_ms: now + 1000,
        reason: Some(crate::record::CleanupReason::UploadBudget),
    });
    // A purge that waits for its full copy has no due time yet.
    expected.pending_purges.push(PendingPurge {
        first: at(7),
        below: at(8),
        due_ms: None,
        last_epoch: 1,
    });
    stores
        .update(user.id, id, |r| {
            *r = expected.clone();
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let read = stores.get_of(user.id, id).await.unwrap().unwrap().value;
    assert_eq!(read, expected);
    assert_eq!(read.kept_bytes, 1234);
    // The lifecycle view: no field key.
    let view = crate::thin_targets(&**db)
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.store == id)
        .unwrap();
    assert_eq!(view.thin_marks(now), expected.thin_marks(now));
    assert_eq!(view.thin_marks(now).len(), 2);
    assert_eq!(view.restore.map(|r| r.target), Some(at(3)));
    // Never due while it waits: no floor, and its undo point is kept.
    assert_eq!(view.floor_at(now + 30 * MILLIS_PER_DAY), None);
    assert_eq!(
        view.not_due_firsts(now + 30 * MILLIS_PER_DAY),
        [at(7).name().unwrap()]
    );
    let again = view.read_again(&**db).await.unwrap().unwrap();
    assert_eq!(again.thin_marks(now), expected.thin_marks(now));
}

/// A snapshot's name and note are sealed, open only with the field key, are listed per
/// store, and go when both are cleared.
async fn a_snapshot_name_and_note_are_sealed(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let users = Users::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let user = make_user(&users, "https://issuer.example", "texts", clock.now())
        .await
        .value;
    let id = user.personal_store_id;
    let name = SnapshotName::new(1, 3).unwrap();
    let text = SnapshotText {
        name: Some(s("marker-snapshot-name")),
        note: Some(s("marker-snapshot-note")),
    };
    stores.set_snapshot_text(id, name, &text).await.unwrap();
    let doc = raw(&**db, &keys::snapshot_texts(id), &name.to_string()).await;
    for field in ["name", "note"] {
        let sealed = doc[field].as_str().unwrap();
        assert!(!sealed.contains("marker"), "{field} is sealed");
    }
    assert_eq!(
        stores.snapshot_text(id, name).await.unwrap().unwrap().value,
        text
    );
    let other = Stores::new(db.clone(), numbered_field_keys(9));
    assert!(other.snapshot_text(id, name).await.is_err());
    // Only a note.
    let later = SnapshotName::new(1, 7).unwrap();
    let note = SnapshotText {
        name: None,
        note: Some(s("marker-only-note")),
    };
    stores.set_snapshot_text(id, later, &note).await.unwrap();
    let listed = stores.snapshot_texts(id).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|(n, t)| (*n, t.value.clone()))
            .collect::<Vec<_>>(),
        [(name, text), (later, note)]
    );
    // Cleared: the item goes.
    let empty = SnapshotText {
        name: None,
        note: None,
    };
    stores.set_snapshot_text(id, name, &empty).await.unwrap();
    stores.set_snapshot_text(id, later, &empty).await.unwrap();
    assert!(stores.snapshot_texts(id).await.unwrap().is_empty());
    assert!(stores.snapshot_text(id, name).await.unwrap().is_none());
}

// ---- shared apps ----

/// An owner with a shared app and a second person, each new.
async fn shared_app(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    now: i64,
    who: &str,
) -> (UserId, StoreId, UserId) {
    let users = Users::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let owner = make_user(
        &users,
        "https://issuer.example",
        &format!("{who}-owner"),
        now,
    )
    .await
    .value
    .id;
    let app = new_store(&format!("marker-app-{who}"));
    let app_id = app.id;
    stores.create_app(owner, app, now).await.unwrap();
    stores
        .update(owner, app_id, |r| {
            r.shared = true;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let person = make_user(
        &users,
        "https://issuer.example",
        &format!("{who}-person"),
        now,
    )
    .await
    .value
    .id;
    (owner, app_id, person)
}

fn app_event(action: AppAction, actor: UserId, subject: UserId, at_ms: i64) -> AppEvent {
    AppEvent {
        id: Uuid::now_v7(),
        at_ms,
        actor: Some(actor),
        actor_key: None,
        as_server_admin: false,
        action,
        subject: Some(subject),
        detail: Some(s(r#"{"role":"marker-detail"}"#)),
    }
}

fn member_of(store: StoreId, user: UserId, role: MemberRole, by: UserId, at: i64) -> Member {
    Member {
        store_id: store,
        user_id: user,
        role,
        joined_ms: at,
        role_since_ms: at,
        added_by: Some(by),
    }
}

fn membership_fixture(members: &Members, member: &Member, event: &AppEvent) -> Vec<Write> {
    let (app, user) = (member.store_id, member.user_id);
    [
        (keys::store_members(app), user.to_string()),
        (keys::user_apps(user), app.to_string()),
    ]
    .into_iter()
    .map(|(pk, sk)| crate::typed::put(None, pk, sk, member, None, Cond::Absent, None).unwrap())
    .chain([members.event_write(app, event).unwrap()])
    .collect()
}

async fn member_copies_are_written_and_removed_together(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let members = Members::new(db.clone(), keys.clone());
    let api = ApiKeys::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, ana) = shared_app(db, keys, now, "copies").await;
    let added = member_of(app, ana, MemberRole::Editor, owner, now);
    members
        .add(&added, &app_event(AppAction::MemberAdded, owner, ana, now))
        .await
        .unwrap();
    assert_eq!(members.get(app, ana).await.unwrap().unwrap().value, added);
    let theirs = members.apps_of(ana).await.unwrap();
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0].value, added);
    assert_eq!(members.list(app).await.unwrap().len(), 1);
    // Someone in it already, and the owner, are refused.
    for user in [ana, owner] {
        let again = member_of(app, user, MemberRole::Viewer, owner, now);
        assert!(matches!(
            members
                .add(&again, &app_event(AppAction::MemberAdded, owner, user, now))
                .await,
            Err(StateError::AlreadyExists)
        ));
    }
    let events = members.events(app, 10, None).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].action, AppAction::MemberAdded);
    assert_eq!(
        events[0].detail.as_ref().unwrap().expose(),
        r#"{"role":"marker-detail"}"#
    );
    let stored = raw(&**db, &keys::store_events(app), &events[0].id.to_string()).await;
    assert!(
        !stored["detail"].as_str().unwrap().contains("marker-detail"),
        "the detail is sealed"
    );
    let entry = db
        .get(&keys::store_events(app), &events[0].id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        entry.expires_ms,
        Some(now + crate::record::APP_EVENT_TTL_MS),
        "an entry expires after a year"
    );

    // A role change moves both copies.
    let later = now + 1000;
    let changed = members
        .set_role(
            app,
            ana,
            MemberRole::Admin,
            &app_event(AppAction::MemberRoleChanged, owner, ana, later),
        )
        .await
        .unwrap();
    assert_eq!(
        (changed.role, changed.role_since_ms),
        (MemberRole::Admin, later)
    );
    assert_eq!(changed.joined_ms, now);
    assert_eq!(members.get(app, ana).await.unwrap().unwrap().value, changed);
    assert_eq!(members.apps_of(ana).await.unwrap()[0].value, changed);

    // A removal takes both copies and revokes the keys it names, in one write.
    let (_, hash, prefix) = knoggin_crypto::token::new_api_key().unwrap();
    let key = api
        .create(
            owner,
            ana,
            app,
            NewApiKey {
                id: Uuid::now_v7(),
                hash,
                prefix,
                key_expires_ms: now + 90 * MILLIS_PER_DAY,
            },
            s("marker-key-ana"),
            vec![Permission::Read],
            now,
        )
        .await
        .unwrap();
    members
        .remove(
            app,
            ana,
            &app_event(AppAction::MemberRemoved, owner, ana, later),
            &[key.id],
            later,
        )
        .await
        .unwrap();
    assert!(members.get(app, ana).await.unwrap().is_none());
    assert!(members.apps_of(ana).await.unwrap().is_empty());
    assert_eq!(
        api.get(&hash).await.unwrap().unwrap().value.revoked_ms,
        Some(later)
    );
    let actions: Vec<_> = members
        .events(app, 10, None)
        .await
        .unwrap()
        .iter()
        .map(|e| e.action)
        .collect();
    assert_eq!(
        actions,
        [
            AppAction::MemberAdded,
            AppAction::MemberRoleChanged,
            AppAction::MemberRemoved
        ]
    );
    assert!(matches!(
        members
            .remove(
                app,
                ana,
                &app_event(AppAction::MemberRemoved, owner, ana, later),
                &[],
                later
            )
            .await,
        Err(StateError::NotFound)
    ));

    // More than 8 keys: all of them are revoked, in writes of their own before the removal,
    // so that a removal that stops part-way leaves the person in and can be asked again.
    members
        .add(
            &added,
            &app_event(AppAction::MemberAdded, owner, ana, later),
        )
        .await
        .unwrap();
    let mut made = Vec::new();
    for i in 0..9 {
        let (_, hash, prefix) = knoggin_crypto::token::new_api_key().unwrap();
        let k = api
            .create(
                owner,
                ana,
                app,
                NewApiKey {
                    id: Uuid::now_v7(),
                    hash,
                    prefix,
                    key_expires_ms: now + 90 * MILLIS_PER_DAY,
                },
                s(&format!("k{i}")),
                vec![Permission::Read],
                now,
            )
            .await
            .unwrap();
        made.push((k.id, hash));
    }
    let ids: Vec<Uuid> = made.iter().map(|(id, _)| *id).collect();
    let stopping = Members::new(StopsAfter::new(db.clone(), 3), keys.clone());
    let stopped = stopping
        .remove(
            app,
            ana,
            &app_event(AppAction::MemberRemoved, owner, ana, later),
            &ids,
            later,
        )
        .await;
    assert!(
        matches!(stopped, Err(StateError::Unavailable(_))),
        "{stopped:?}"
    );
    assert!(members.get(app, ana).await.unwrap().is_some(), "still in");
    members
        .remove(
            app,
            ana,
            &app_event(AppAction::MemberRemoved, owner, ana, later),
            &ids,
            later,
        )
        .await
        .unwrap();
    assert!(members.get(app, ana).await.unwrap().is_none());
    for (_, hash) in &made {
        assert!(
            api.get(hash)
                .await
                .unwrap()
                .unwrap()
                .value
                .revoked_ms
                .is_some()
        );
    }
}

async fn a_member_record_on_an_unshared_store_is_refused(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let members = Members::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, bo) = shared_app(db, keys, now, "unshared").await;
    stores
        .update(owner, app, |r| {
            r.shared = false;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let bo_in = member_of(app, bo, MemberRole::Viewer, owner, now);
    let event = app_event(AppAction::MemberAdded, owner, bo, now);
    assert!(matches!(
        members.add(&bo_in, &event).await,
        Err(StateError::NotShared)
    ));
    assert!(members.get(app, bo).await.unwrap().is_none());
    assert!(members.apps_of(bo).await.unwrap().is_empty());
    assert!(members.events(app, 10, None).await.unwrap().is_empty());
    // Nor a personal store, nor an app marked deleted.
    let personal = Users::new(db.clone(), keys.clone())
        .get(owner)
        .await
        .unwrap()
        .unwrap()
        .value
        .personal_store_id;
    assert!(matches!(
        members
            .add(
                &member_of(personal, bo, MemberRole::Viewer, owner, now),
                &event
            )
            .await,
        Err(StateError::NotShared)
    ));
    stores
        .update(owner, app, |r| {
            r.shared = true;
            r.deleted_at_ms = Some(now);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    assert!(matches!(
        members.add(&bo_in, &event).await,
        Err(StateError::StoreDeleted)
    ));
    assert!(matches!(
        members
            .add(
                &member_of(
                    StoreId::from_uuid(Uuid::now_v7()),
                    bo,
                    MemberRole::Viewer,
                    owner,
                    now
                ),
                &event
            )
            .await,
        Err(StateError::NotFound)
    ));
}

/// Erase runs at this time: past the undo period of anything marked at `at`.
fn past_undo(at: i64) -> i64 {
    at + 7 * MILLIS_PER_DAY + 10 * 60 * 1000 + 1
}

async fn erasing_a_store_removes_members_events_and_snapshot_text(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let members = Members::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, cy) = shared_app(db, keys, now, "erase-store").await;
    members
        .add(
            &member_of(app, cy, MemberRole::Editor, owner, now),
            &app_event(AppAction::MemberAdded, owner, cy, now),
        )
        .await
        .unwrap();
    stores
        .set_snapshot_text(
            app,
            SnapshotName::new(1, 1).unwrap(),
            &SnapshotText {
                name: Some(s("marker-snapshot-erase")),
                note: None,
            },
        )
        .await
        .unwrap();
    use crate::record::{SnapshotGrant, SnapshotWriter};
    let holder = crate::record::Holder {
        slot: Slot::Store(app),
        generation: 1,
    };
    let name = Newest {
        generation: 1,
        sequence: 1,
    };
    stores
        .update(owner, app, |r| {
            r.holder = Some(holder);
            r.snapshot_writer = Some(SnapshotWriter {
                first: name,
                head: None,
                previous: None,
                must_full: false,
                recovered: None,
                recovered_verified: false,
                candidates: Vec::new(),
                rejected_change: None,
            });
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let grant = SnapshotGrant { name, prev: None };
    assert_eq!(
        stores
            .register_snapshot_grant(app, holder, name, grant)
            .await
            .unwrap(),
        crate::stores::SnapshotGrantResult::Granted
    );
    assert_eq!(
        stores
            .register_snapshot_grant(
                app,
                holder,
                name,
                SnapshotGrant {
                    prev: Some(Newest {
                        generation: 0,
                        sequence: 1
                    }),
                    ..grant
                }
            )
            .await
            .unwrap(),
        crate::stores::SnapshotGrantResult::NameTaken
    );
    let opened = stores.get_of(owner, app).await.unwrap().unwrap().value;
    assert_eq!(stores.snapshot_grants(&opened).await.unwrap(), [grant]);
    stores
        .update(owner, app, |r| {
            r.remember_rejected_change(name);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let request = retain_cleanup(&stores, owner, app, now).await;
    stores.mark_deleted(owner, app, now).await.unwrap();
    assert!(matches!(
        stores
            .update_cleanup(owner, app, |_, cleanup| {
                cleanup.full_copy = None;
                Ok::<_, StateError>(())
            })
            .await,
        Err(StateError::StoreDeleted)
    ));
    let deleted = stores.get(app).await.unwrap().unwrap().value;
    assert_eq!(
        stores
            .snapshot_cleanup(&deleted)
            .await
            .unwrap()
            .full_copy
            .unwrap()
            .request
            .id,
        request
    );
    assert!(deleted.snapshot_path_rejected([name.name().unwrap()]));
    erase(db.clone(), past_undo(now), 7, |_| async {
        Ok::<(), ()>(())
    })
    .await
    .unwrap();
    assert!(stores.get(app).await.unwrap().is_none());
    for pk in [
        keys::store_members(app),
        keys::store_events(app),
        keys::snapshot_texts(app),
        keys::store(app),
        keys::user_apps(cy),
    ] {
        assert!(
            db.query(&pk, "", 10, None).await.unwrap().is_empty(),
            "{pk} is empty"
        );
    }
    assert!(
        Users::new(db.clone(), keys.clone())
            .get(cy)
            .await
            .unwrap()
            .is_some(),
        "the person stays"
    );
}

async fn erasing_a_user_removes_their_memberships_sets_and_email_index(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    use crate::snapshots::{
        JobState, PickState, ScopePick, ScopeRestore, ScopeTarget, ScopeTotals, SetState,
        SnapshotScope, SnapshotScopes, SnapshotSet,
    };
    let members = Members::new(db.clone(), keys.clone());
    let users = Users::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, di) = shared_app(db, keys, now, "erase-user").await;
    let personal = users
        .get(di)
        .await
        .unwrap()
        .unwrap()
        .value
        .personal_store_id;
    Stores::new(db.clone(), keys.clone())
        .with_owner_allowance(true)
        .update(di, personal, |r| {
            r.snapshot_bytes = 1;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let user_pk = keys::user(di);
    assert_eq!(raw(&**db, &user_pk, keys::OWNER_ALLOWANCE).await, json!({}));
    let scope = SnapshotScope::User(di);
    let scopes = SnapshotScopes::new(db.clone(), keys.clone());
    let set = SnapshotSet {
        id: Uuid::now_v7(),
        scope,
        name: Some(s("A private set")),
        note: Some(s("Private note")),
        by: crate::record::Actor::User(di),
        at_ms: now,
        changed_ms: now,
        until_ms: now + MILLIS_PER_DAY,
        kept: true,
        state: SetState::Running,
        stores: 0,
        failed: Vec::new(),
        failed_count: 0,
        failure_run: None,
        pending_keep: None,
    };
    scopes.start_set(&set, 10, 60_000).await.unwrap();
    let doc = raw(&**db, &keys::snapshot_sets(scope), &set.id.to_string()).await;
    assert_ne!(doc["name"], "A private set");
    assert_ne!(doc["note"], "Private note");
    assert!(
        SnapshotScopes::new(
            db.clone(),
            Arc::new(FieldKeys::new(&DataKey::from_bytes([87; 32])))
        )
        .set(scope, set.id)
        .await
        .is_err()
    );
    let read = scopes.set(scope, set.id).await.unwrap().unwrap();
    assert_eq!(read.value.name.as_ref().unwrap().expose(), "A private set");
    assert_eq!(read.value.note.as_ref().unwrap().expose(), "Private note");
    let mut set = set;
    set.state = SetState::Done;
    set.failure_run = Some(Uuid::now_v7());
    set.failed_count = 1;
    scopes
        .save_set_batch(
            &set,
            &read,
            &[crate::snapshots::SetFailure {
                store: app,
                reason: "snapshot_limit".into(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(
        scopes.set_failures(&set, None, 10).await.unwrap()[0].store,
        app
    );

    let mut job = ScopeRestore {
        id: Uuid::now_v7(),
        scope,
        target: ScopeTarget::Set(set.id),
        by: set.by,
        at_ms: now,
        dry_run: true,
        undo_forgets: false,
        preview: None,
        undoes: None,
        execution: None,
        worker: Uuid::now_v7(),
        heartbeat_ms: now,
        state: JobState::Running,
        finished_ms: None,
        totals: ScopeTotals::default(),
    };
    let pick = ScopePick {
        store: app,
        point: None,
        taken_ms: None,
        forgotten: false,
        state: PickState::Skipped,
        reason: Some("shared".into()),
        restore: None,
        keeper: None,
    };
    let previous = scopes.save_restore(&job, None).await.unwrap();
    scopes
        .save_batch(&job, &previous, std::slice::from_ref(&pick))
        .await
        .unwrap();
    assert_eq!(scopes.pick(job.id, app).await.unwrap(), Some(pick.clone()));
    clock.advance(knoggin_core::snapshot::HOUR_MS);
    assert!(scopes.restore(scope, job.id).await.unwrap().is_none());
    assert!(scopes.pick(job.id, app).await.unwrap().is_none());
    job.id = Uuid::now_v7();
    job.dry_run = false;
    job.heartbeat_ms = clock.now();
    let previous = scopes.save_restore(&job, None).await.unwrap();
    scopes.save_batch(&job, &previous, &[pick]).await.unwrap();
    members
        .add(
            &member_of(app, di, MemberRole::Viewer, owner, now),
            &app_event(AppAction::MemberAdded, owner, di, now),
        )
        .await
        .unwrap();
    let hash = users
        .get(di)
        .await
        .unwrap()
        .unwrap()
        .value
        .email_hash
        .unwrap();
    users
        .update(di, |u| {
            u.deleted_at_ms = Some(now);
            u.deleted_by = Some(crate::record::DeletedBy::Admin);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    erase(db.clone(), past_undo(now), 7, |_| async {
        Ok::<(), ()>(())
    })
    .await
    .unwrap();
    assert!(users.get(di).await.unwrap().is_none());
    assert!(
        db.get(&user_pk, keys::OWNER_ALLOWANCE)
            .await
            .unwrap()
            .is_none()
    );
    assert!(scopes.set(scope, set.id).await.unwrap().is_none());
    assert!(
        scopes
            .set_failures(&set, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(scopes.restore(scope, job.id).await.unwrap().is_none());
    assert!(scopes.pick(job.id, app).await.unwrap().is_none());
    assert!(members.apps_of(di).await.unwrap().is_empty());
    assert!(members.get(app, di).await.unwrap().is_none());
    assert!(
        db.get(&keys::user_emails(&hash), &di.to_string())
            .await
            .unwrap()
            .is_none()
    );
    // The app and its changes stay with its owner.
    assert!(
        Stores::new(db.clone(), keys.clone())
            .get(app)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(members.events(app, 10, None).await.unwrap().len(), 1);
    assert!(users.get(owner).await.unwrap().is_some());
}

async fn erase_cases(db: &Arc<dyn StateDb>, keys: &Arc<FieldKeys>, clock: &TestClock) {
    let users = Users::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let api = ApiKeys::new(db.clone(), keys.clone());
    let sessions = Sessions::new(db.clone(), keys.clone());
    let leases = Leases::new(db.clone());
    let days = 7u32;
    let grace = i64::from(days) * MILLIS_PER_DAY + 10 * 60 * 1000;
    let t0 = clock.now();

    let gina = make_user(&users, "https://issuer.example", "gina", t0)
        .await
        .value;
    let personal = gina.personal_store_id;
    let app = new_store("marker-app-gina");
    let app_id = app.id;
    stores.create_app(gina.id, app, t0).await.unwrap();
    let (_, hash, prefix) = knoggin_crypto::token::new_api_key().unwrap();
    let key = NewApiKey {
        id: Uuid::now_v7(),
        hash,
        prefix,
        key_expires_ms: t0 + 1000 * MILLIS_PER_DAY,
    };
    api.create(
        gina.id,
        gina.id,
        app_id,
        key.clone(),
        s("k"),
        vec![Permission::Read],
        t0,
    )
    .await
    .unwrap();
    sessions
        .create(&[7; 32], gina.id, t0, 1000 * MILLIS_PER_DAY, None, None)
        .await
        .unwrap();
    let mut lease = Lease::default();
    lease.set_state(LeaseState::Warm, t0);
    leases
        .put(Slot::User(gina.id), &lease, Cond::Absent)
        .await
        .unwrap();
    // The app was isolated once: its own lease is erased with it.
    leases
        .put(Slot::Store(app_id), &lease, Cond::Absent)
        .await
        .unwrap();

    let text = SnapshotText {
        name: Some(s("marker-snapshot-gina")),
        note: None,
    };
    stores
        .set_snapshot_text(app_id, SnapshotName::new(1, 1).unwrap(), &text)
        .await
        .unwrap();
    stores
        .update(gina.id, app_id, |r| {
            r.deleted_at_ms = Some(t0);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();

    // Exactly at the end of the grace period: nothing is due yet.
    let mut called = Vec::new();
    let report = erase(db.clone(), t0 + grace, days, |s| {
        called.push(s);
        async { Ok::<(), ()>(()) }
    })
    .await
    .unwrap();
    assert_eq!(report, crate::EraseReport::default());
    assert!(called.is_empty());

    // A failing snapshot delete leaves every record for the next run.
    let report = erase(db.clone(), t0 + grace + 1, days, |_| async {
        Err::<(), _>("bucket down")
    })
    .await
    .unwrap();
    assert_eq!((report.stores_failed, report.stores_erased), (1, 0));
    assert!(stores.get(app_id).await.unwrap().is_some());

    let report = erase(db.clone(), t0 + grace + 1, days, |s| {
        called.push(s);
        async { Ok::<(), ()>(()) }
    })
    .await
    .unwrap();
    assert_eq!(called, vec![app_id]);
    assert_eq!((report.stores_erased, report.users_erased), (1, 0));
    assert!(
        db.get(&keys::user_stores(gina.id), &app_id.to_string())
            .await
            .unwrap()
            .is_none()
    );
    assert!(db.get(&keys::store(app_id), ONE).await.unwrap().is_none());
    assert!(
        leases.get(Slot::Store(app_id)).await.unwrap().is_none(),
        "the app's own lease is erased with it"
    );
    assert!(
        leases.get(Slot::User(gina.id)).await.unwrap().is_some(),
        "the user's lease stays while the user does"
    );
    assert!(
        db.get(&keys::key(&keys::secret_hash(&key.hash)), ONE)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db.query(&keys::store_keys(app_id), "", 10, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        db.query(&keys::snapshot_texts(app_id), "", 10, None)
            .await
            .unwrap()
            .is_empty(),
        "a snapshot's name and note go with the store"
    );
    assert_eq!(
        db.query(&keys::user_store_names(gina.id), "", 10, None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(stores.get(personal).await.unwrap().is_some());
    assert!(users.get(gina.id).await.unwrap().is_some());

    // The user's mark erases its stores that have none, then the user.
    let t1 = t0 + grace + 2;
    users
        .update(gina.id, |u| {
            u.deleted_at_ms = Some(t1);
            u.deleted_by = Some(crate::record::DeletedBy::Admin);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let gina_now = users.get(gina.id).await.unwrap().unwrap().value;
    let sub_hash = gina_now.sub_hash;
    let email_hash = gina_now.email_hash.unwrap();
    let report = erase(db.clone(), t1 + grace, days, |_| async { Ok::<(), ()>(()) })
        .await
        .unwrap();
    assert_eq!(report, crate::EraseReport::default(), "not due yet");
    // A user with a store left (its snapshots would not delete) stays.
    let report = erase(db.clone(), t1 + grace + 1, days, |_| async {
        Err::<(), _>(())
    })
    .await
    .unwrap();
    assert_eq!((report.stores_failed, report.users_erased), (1, 0));
    assert!(users.get(gina.id).await.unwrap().is_some());
    let report = erase(db.clone(), t1 + grace + 1, days, |_| async {
        Ok::<(), ()>(())
    })
    .await
    .unwrap();
    assert_eq!((report.stores_erased, report.users_erased), (1, 1));
    for (pk, sk) in [
        (keys::user(gina.id), ONE.to_owned()),
        (keys::USERS.to_owned(), gina.id.to_string()),
        (keys::sub(&sub_hash), ONE.to_owned()),
        (keys::user_emails(&email_hash), gina.id.to_string()),
        (keys::lease(Slot::User(gina.id)), ONE.to_owned()),
        (
            keys::ACTIVE_LEASES.to_owned(),
            Slot::User(gina.id).to_string(),
        ),
        (keys::session(&keys::secret_hash(&[7; 32])), ONE.to_owned()),
        (keys::store(personal), ONE.to_owned()),
    ] {
        assert!(
            db.get(&pk, &sk).await.unwrap().is_none(),
            "{pk} {sk} is erased"
        );
    }
    for pk in [
        keys::user_sessions(gina.id),
        keys::user_stores(gina.id),
        keys::user_store_names(gina.id),
    ] {
        assert!(
            db.query(&pk, "", 10, None).await.unwrap().is_empty(),
            "{pk} is empty"
        );
    }
    // The same person signs in again and gets a new user.
    let back = make_user(&users, "https://issuer.example", "gina", t1).await;
    assert_ne!(back.value.id, gina.id);

    // The local user is never erased, only its due stores; it then gets a new personal store.
    let local = make_user(
        &users,
        crate::users::LOCAL_IDENTITY,
        crate::users::LOCAL_IDENTITY,
        t1,
    )
    .await;
    users
        .update(local.value.id, |u| {
            u.deleted_at_ms = Some(t1);
            u.deleted_by = Some(crate::record::DeletedBy::Owner);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let report = erase(db.clone(), t1 + grace + 1, days, |_| async {
        Ok::<(), ()>(())
    })
    .await
    .unwrap();
    assert_eq!((report.stores_erased, report.users_erased), (1, 0));
    let local = users.get(local.value.id).await.unwrap().unwrap();
    assert!(stores.list(local.value.id).await.unwrap().is_empty());
    let fresh = new_store("Personal");
    let fresh_id = fresh.id;
    let local = users
        .replace_personal_store(&local, fresh, t1 + grace + 2)
        .await
        .unwrap();
    assert_eq!(local.value.personal_store_id, fresh_id);
    assert_eq!(local.value.deleted_at_ms, None);
    let stored = users.get(local.value.id).await.unwrap().unwrap();
    assert_eq!(stored.value, local.value);
    assert!(stores.get(fresh_id).await.unwrap().is_some());
}

async fn field_key_rotation(db: &Arc<dyn StateDb>, keys: &Arc<FieldKeys>) {
    let meta = Meta::new(db.clone());
    let mut set = test_key_set();
    set.rotate().unwrap();
    let new_kek = set.current_kek_id();
    let rotated = LocalKeyProvider::new(set);
    assert!(!meta.rotation_unfinished().await.unwrap());
    meta.schema_opens().await.unwrap();
    let before = raw(&**db, "meta", "field-key").await;
    let sealed = keys.seal_field("p", "s", "f", "old key").unwrap();

    let r = meta.replace_field_key(&rotated).await.unwrap();
    assert_eq!(r.kek_id, new_kek);
    assert_eq!(r.old.open_field("p", "s", "f", &sealed).unwrap(), "old key");
    assert!(r.new.open_field("p", "s", "f", &sealed).is_err());
    let rec = raw(&**db, "meta", "field-key").await;
    assert_eq!(rec["kek_id"], json!(new_kek));
    assert_ne!(rec["wrapped_key"], before["wrapped_key"]);
    assert_eq!(rec["previous"]["wrapped_key"], before["wrapped_key"]);
    assert_eq!(rec["previous"]["kek_id"], before["kek_id"]);
    // While it runs, nothing opens the database for use; a second call unwraps the same
    // two keys and writes nothing.
    assert!(meta.rotation_unfinished().await.unwrap());
    assert!(matches!(
        meta.field_keys(&rotated).await,
        Err(StateError::RotationUnfinished)
    ));
    assert!(matches!(
        meta.schema_opens().await,
        Err(StateError::RotationUnfinished)
    ));
    let written = version(&**db, "meta", "field-key").await;
    let again = meta.replace_field_key(&rotated).await.unwrap();
    assert_eq!(version(&**db, "meta", "field-key").await, written);
    let fresh = r.new.seal_field("p", "s", "f", "new key").unwrap();
    assert_eq!(
        again.new.open_field("p", "s", "f", &fresh).unwrap(),
        "new key"
    );
    assert_eq!(
        again.old.open_field("p", "s", "f", &sealed).unwrap(),
        "old key"
    );

    // The end: the schema record and the field key record are written again and the
    // rotation marker is emptied, then the old field key is forgotten.
    db.write(vec![Write::put(
        Item::new("meta", "rotation", json!({ "targets": ["a"] })),
        Cond::Any,
    )])
    .await
    .unwrap();
    let schema = version(&**db, "meta", "schema").await.unwrap();
    let field = version(&**db, "meta", "field-key").await.unwrap();
    let rec = raw(&**db, "meta", "field-key").await;
    meta.reseal_schema().await.unwrap();
    assert_eq!(version(&**db, "meta", "schema").await, Some(schema + 1));
    assert_eq!(raw(&**db, "meta", "schema").await, json!({ "version": 1 }));
    assert_eq!(version(&**db, "meta", "field-key").await, Some(field + 1));
    assert_eq!(raw(&**db, "meta", "field-key").await, rec);
    assert_eq!(
        raw(&**db, "meta", "rotation").await,
        json!({ "targets": [] })
    );
    meta.end_field_key_rotation().await.unwrap();
    let ended = version(&**db, "meta", "field-key").await;
    meta.end_field_key_rotation().await.unwrap();
    assert_eq!(version(&**db, "meta", "field-key").await, ended);
    assert_eq!(
        raw(&**db, "meta", "field-key").await["previous"],
        Value::Null
    );
    assert!(!meta.rotation_unfinished().await.unwrap());
    meta.schema_opens().await.unwrap();
    let reopened = meta.field_keys(&rotated).await.unwrap();
    assert_eq!(
        reopened.open_field("p", "s", "f", &fresh).unwrap(),
        "new key"
    );
}

// ---- the key rotation's walk ----

/// Field keys over the bytes `[n; 32]`.
pub fn numbered_field_keys(n: u8) -> Arc<FieldKeys> {
    Arc::new(FieldKeys::new(&DataKey::from_bytes([n; 32])))
}

/// What the walk's fixture holds.
#[derive(Debug, Clone)]
pub struct WalkFixture {
    user: UserId,
    personal: StoreId,
    app: StoreId,
    key_hash: [u8; 32],
    legacy_set: Uuid,
    timed_set: Uuid,
    scope_job: Uuid,
    scope_expires: i64,
}

const WALK_ISSUER: &str = "https://issuer.example";
const WALK_SUBJECT: &str = "walk-subject";
const WALK_SESSION: [u8; 32] = [7; 32];

/// The walk of a key rotation, on every backend. `fill` writes the fixture; `walk` is the
/// same database in re-seal mode (a backend without an item key passes the same one
/// twice), opened once `fill` has written the schema record, which re-seal mode chooses its
/// keys by; nothing else is there yet. The fixture is walked from `numbered_field_keys(1)`
/// to `(2)`, then once more for each point where a walk can stop. Returns the number of the
/// field keys it ends with: what a backend's own check of its item keys opens the fields
/// with.
pub async fn walk_conformance(
    fill: Arc<dyn StateDb>,
    walk: Arc<dyn StateDb>,
    clock: &TestClock,
) -> u8 {
    let meta = Meta::new(fill.clone());
    meta.check_schema().await.unwrap();
    meta.field_keys(&test_provider()).await.unwrap();
    let fixture = fill_every_kind(&fill, clock).await;
    let user_pk = keys::user(fixture.user);
    assert_eq!(
        version(&*fill, &user_pk, keys::OWNER_ALLOWANCE).await,
        Some(1)
    );
    the_walk_refuses_a_database_without_its_schema_record(&fill, &walk).await;
    an_unknown_partition_stops_the_walk_before_any_write(&walk).await;
    an_item_that_opens_under_no_key_stops_the_walk_before_any_write(&walk).await;
    let report = reseal::run(&*walk, &numbered_field_keys(1), &numbered_field_keys(2))
        .await
        .unwrap();
    assert_eq!(
        report,
        Report {
            items_resealed: 28,
            sessions_ended: 1,
            unclaimed_removed: 3,
        }
    );
    assert_eq!(
        version(&*walk, &user_pk, keys::OWNER_ALLOWANCE).await,
        Some(2)
    );
    after_the_walk_everything_opens_under_the_new_keys_only(&walk, &fixture, 2, 1).await;
    allowance_still_guards_growth_after_the_walk(&walk, &fixture, 2).await;
    the_walk_signs_everyone_out(&walk, 2).await;
    api_keys_still_work_after_the_walk(&walk, &fixture, 2).await;
    let last = an_interrupted_walk_can_be_run_again(&walk, &fixture, clock, 2).await;
    clock.advance(knoggin_core::snapshot::HOUR_MS);
    let scopes = crate::snapshots::SnapshotScopes::new(walk, numbered_field_keys(last));
    let scope = crate::snapshots::SnapshotScope::User(fixture.user);
    assert!(
        scopes
            .set(scope, fixture.legacy_set)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        scopes
            .set(scope, fixture.timed_set)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        scopes
            .restore(scope, fixture.scope_job)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        scopes
            .pick(fixture.scope_job, fixture.app)
            .await
            .unwrap()
            .is_none()
    );
    last
}

/// One of every kind of item, sealed with field keys 1, and two index items that no record
/// claims.
async fn fill_every_kind(db: &Arc<dyn StateDb>, clock: &TestClock) -> WalkFixture {
    let keys = numbered_field_keys(1);
    let now = clock.now();
    let users = Users::new(db.clone(), keys.clone());
    let user = make_user(&users, WALK_ISSUER, WALK_SUBJECT, now)
        .await
        .value;
    Stores::new(db.clone(), keys.clone())
        .with_owner_allowance(true)
        .update(user.id, user.personal_store_id, |r| {
            assert_eq!(r.account(), Account::Owner(user.id));
            r.snapshot_bytes = 7;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let app = Stores::new(db.clone(), keys.clone())
        .create_app(user.id, new_store("Marker App"), now)
        .await
        .unwrap()
        .value
        .id;
    Stores::new(db.clone(), keys.clone())
        .set_snapshot_text(
            app,
            SnapshotName::new(1, 1).unwrap(),
            &SnapshotText {
                name: Some(s("marker-snapshot-name")),
                note: Some(s("marker-snapshot-note")),
            },
        )
        .await
        .unwrap();
    // The app is shared with one more person, with its entry in the app's changes.
    Stores::new(db.clone(), keys.clone())
        .update(user.id, app, |r| {
            r.shared = true;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let other = uid();
    // Keep this fixture to one account while covering both membership copies and the event.
    db.write(membership_fixture(
        &Members::new(db.clone(), keys.clone()),
        &member_of(app, other, MemberRole::Editor, user.id, now),
        &app_event(AppAction::MemberAdded, user.id, other, now),
    ))
    .await
    .unwrap();
    let (_, key_hash, prefix) = knoggin_crypto::token::new_api_key().unwrap();
    ApiKeys::new(db.clone(), keys.clone())
        .create(
            user.id,
            user.id,
            app,
            NewApiKey {
                id: Uuid::now_v7(),
                hash: key_hash,
                prefix,
                key_expires_ms: now + 90 * MILLIS_PER_DAY,
            },
            s("marker-key-name"),
            vec![Permission::Read, Permission::Write],
            now,
        )
        .await
        .unwrap();
    let mut lease = Lease::default();
    lease.set_state(LeaseState::Warm, now);
    Leases::new(db.clone())
        .put(Slot::User(user.id), &lease, Cond::Absent)
        .await
        .unwrap();
    Containers::new(db.clone())
        .put(
            &Container::starting(
                Uuid::now_v7(),
                "1.0.0".into(),
                String::new(),
                now,
                now + 1000,
            ),
            Cond::Absent,
        )
        .await
        .unwrap();
    let meta = Meta::new(db.clone());
    let spec = crate::record::BuildSpec {
        build: "1.0.0".into(),
        spec: String::new(),
    };
    meta.put_rollout(
        &Rollout {
            claim: spec.clone(),
            desired: spec,
            retire_before_ms: None,
            launches_stopped: false,
        },
        Cond::Absent,
    )
    .await
    .unwrap();
    meta.put_provider_cursor(
        &ProviderCursor {
            after: "event_1".into(),
            updated_ms: now,
            event_ms: Some(now),
        },
        Cond::Absent,
    )
    .await
    .unwrap();
    let scope_expires = now + knoggin_core::snapshot::HOUR_MS;
    let (legacy_set, timed_set, scope_job) =
        fill_scope_records(db, keys, user.id, app, now, scope_expires).await;
    let fixture = WalkFixture {
        user: user.id,
        personal: user.personal_store_id,
        app,
        key_hash,
        legacy_set,
        timed_set,
        scope_job,
        scope_expires,
    };
    signed_in_and_leading(db, 1, &fixture, clock).await;
    db.write(vec![
        Write::put(
            Item::new(
                keys::sub(&"0".repeat(64)),
                ONE,
                json!({ "user_id": user.id }),
            ),
            Cond::Absent,
        ),
        Write::put(
            Item::new(
                keys::user_store_names(user.id),
                "f".repeat(64),
                json!({ "store_id": app }),
            ),
            Cond::Absent,
        ),
        Write::put(
            Item::new(
                keys::user_emails(&"e".repeat(64)),
                user.id.to_string(),
                json!({ "user_id": user.id }),
            ),
            Cond::Absent,
        ),
    ])
    .await
    .unwrap();
    fixture
}

async fn fill_scope_records(
    db: &Arc<dyn StateDb>,
    fields: Arc<FieldKeys>,
    owner: UserId,
    app: StoreId,
    now: i64,
    until: i64,
) -> (Uuid, Uuid, Uuid) {
    use crate::snapshots::{
        JobState, PickState, ScopePick, ScopeRestore, ScopeTarget, SetFailure, SetState,
        SnapshotScope, SnapshotScopes, SnapshotSet,
    };
    let scope = SnapshotScope::User(owner);
    let scopes = SnapshotScopes::new(db.clone(), fields);
    let mut set = SnapshotSet {
        id: Uuid::now_v7(),
        scope,
        name: Some(s("marker-set-name")),
        note: Some(s("marker-set-note")),
        by: crate::record::Actor::User(owner),
        at_ms: now,
        changed_ms: now,
        until_ms: until,
        kept: true,
        state: SetState::Done,
        stores: 1,
        failed: vec![app],
        failed_count: 1,
        failure_run: None,
        pending_keep: None,
    };
    let legacy = set.id;
    scopes.start_set(&set, 10, 0).await.unwrap();
    set.id = Uuid::now_v7();
    set.kept = false;
    set.failed.clear();
    set.failure_run = Some(Uuid::now_v7());
    scopes.start_set(&set, 10, 0).await.unwrap();
    let before = scopes.set(scope, set.id).await.unwrap().unwrap();
    scopes
        .save_set_batch(
            &set,
            &before,
            &[SetFailure {
                store: app,
                reason: "quota".into(),
            }],
        )
        .await
        .unwrap();

    let job = ScopeRestore {
        id: Uuid::now_v7(),
        scope,
        target: ScopeTarget::Set(set.id),
        by: set.by,
        at_ms: now,
        dry_run: true,
        undo_forgets: false,
        preview: None,
        undoes: None,
        execution: None,
        worker: Uuid::now_v7(),
        heartbeat_ms: now,
        state: JobState::Done,
        finished_ms: Some(now),
        totals: Default::default(),
    };
    let before = scopes.save_restore(&job, None).await.unwrap();
    scopes
        .save_batch(
            &job,
            &before,
            &[ScopePick {
                store: app,
                point: Some(SnapshotName::new(1, 1).unwrap().into()),
                taken_ms: Some(now),
                forgotten: false,
                state: PickState::Ready,
                reason: None,
                restore: None,
                keeper: None,
            }],
        )
        .await
        .unwrap();
    (legacy, set.id, job.id)
}

/// A session with its index item, and a reconcile leader: what the walk drops.
async fn signed_in_and_leading(
    db: &Arc<dyn StateDb>,
    keys: u8,
    fixture: &WalkFixture,
    clock: &TestClock,
) {
    let now = clock.now();
    Sessions::new(db.clone(), numbered_field_keys(keys))
        .create(
            &WALK_SESSION,
            fixture.user,
            now,
            7 * MILLIS_PER_DAY,
            Some(s("marker-session-email")),
            Some(s("marker-session-name")),
        )
        .await
        .unwrap();
    Meta::new(db.clone())
        .put_leader(
            &Leader {
                router_id: "r1".into(),
                build: "1.0.0".into(),
                until_ms: now + 30_000,
            },
            Cond::Absent,
        )
        .await
        .unwrap();
}

/// Every item's key and version, sorted.
async fn everything(db: &Arc<dyn StateDb>) -> Vec<(String, String, u64)> {
    let mut out: Vec<(String, String, u64)> = Vec::new();
    loop {
        let after = out.last().map(|(p, s, _)| (p.clone(), s.clone()));
        let page = db
            .scan(after.as_ref().map(|(p, s)| (p.as_str(), s.as_str())), 100)
            .await
            .unwrap();
        let done = page.len() < 100;
        out.extend(page.into_iter().map(|i| (i.pk, i.sk, i.version)));
        if done {
            out.sort();
            return out;
        }
    }
}

/// A database that holds items but no schema record: the check a rotation runs first and
/// the walk refuse it, with nothing written. The record is then put back as it was.
async fn the_walk_refuses_a_database_without_its_schema_record(
    fill: &Arc<dyn StateDb>,
    walk: &Arc<dyn StateDb>,
) {
    let schema = walk.get(keys::META, keys::SCHEMA).await.unwrap().unwrap();
    walk.write(vec![Write::delete(keys::META, keys::SCHEMA, Cond::Any)])
        .await
        .unwrap();
    let before = everything(walk).await;
    assert!(matches!(
        reseal::check_schema(&**walk).await,
        Err(StateError::SchemaMissing)
    ));
    let r = reseal::run(&**walk, &numbered_field_keys(1), &numbered_field_keys(9)).await;
    assert!(matches!(r, Err(StateError::SchemaMissing)), "{r:?}");
    assert_eq!(everything(walk).await, before);
    fill.write(vec![Write::put(
        Item::new(keys::META, keys::SCHEMA, schema.doc),
        Cond::Absent,
    )])
    .await
    .unwrap();
    reseal::check_schema(&**walk).await.unwrap();
}

async fn an_unknown_partition_stops_the_walk_before_any_write(db: &Arc<dyn StateDb>) {
    put(&**db, "unknown#1", ONE, Cond::Absent).await.unwrap();
    let before = everything(db).await;
    let r = reseal::run(&**db, &numbered_field_keys(1), &numbered_field_keys(9)).await;
    assert!(matches!(r, Err(StateError::Corrupt(_))), "{r:?}");
    assert_eq!(everything(db).await, before);
    db.write(vec![Write::delete("unknown#1", ONE, Cond::Any)])
        .await
        .unwrap();
}

async fn an_item_that_opens_under_no_key_stops_the_walk_before_any_write(db: &Arc<dyn StateDb>) {
    let pk = keys::key(&"0".repeat(64));
    let name = numbered_field_keys(99)
        .seal_field(&pk, ONE, "name", "sealed with neither key")
        .unwrap();
    db.write(vec![Write::put(
        Item::new(&pk, ONE, json!({ "name": name })),
        Cond::Absent,
    )])
    .await
    .unwrap();
    let before = everything(db).await;
    let r = reseal::run(&**db, &numbered_field_keys(1), &numbered_field_keys(9)).await;
    assert!(matches!(r, Err(StateError::Corrupt(_))), "{r:?}");
    assert_eq!(everything(db).await, before);
    db.write(vec![Write::delete(&pk, ONE, Cond::Any)])
        .await
        .unwrap();
}

async fn after_the_walk_everything_opens_under_the_new_keys_only(
    db: &Arc<dyn StateDb>,
    fixture: &WalkFixture,
    new: u8,
    old: u8,
) {
    let (new, old) = (numbered_field_keys(new), numbered_field_keys(old));
    let mut kinds = Vec::new();
    let mut after: Option<(String, String)> = None;
    loop {
        let page = db
            .scan(after.as_ref().map(|(p, s)| (p.as_str(), s.as_str())), 100)
            .await
            .unwrap();
        let done = page.len() < 100;
        for item in &page {
            kinds.push(item.pk.split('#').next().unwrap_or_default().to_owned());
            for &field in reseal::sealed_fields(item).unwrap_or_default() {
                let Some(Value::String(sealed)) = item.doc.get(field) else {
                    continue;
                };
                assert!(
                    new.open_field(&item.pk, &item.sk, field, sealed).is_ok(),
                    "{item:?} {field}"
                );
                assert!(
                    old.open_field(&item.pk, &item.sk, field, sealed).is_err(),
                    "{item:?} {field}"
                );
            }
        }
        after = page.last().map(|i| (i.pk.clone(), i.sk.clone()));
        if done {
            break;
        }
    }
    kinds.sort();
    kinds.dedup();
    assert_eq!(
        kinds,
        [
            "active-leases",
            "containers",
            "key",
            "lease",
            "meta",
            "restore-picks",
            "restores",
            "set-failures",
            "snapshot-sets",
            "snapshots",
            "store",
            "store-events",
            "store-keys",
            "store-members",
            "sub",
            "user",
            "user-apps",
            "user-emails",
            "user-store-names",
            "user-stores",
            "users"
        ]
    );
    let scope = crate::snapshots::SnapshotScope::User(fixture.user);
    let scopes = crate::snapshots::SnapshotScopes::new(db.clone(), new.clone());
    let legacy = scopes
        .set(scope, fixture.legacy_set)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(legacy.value.note.unwrap().expose(), "marker-set-note");
    assert_eq!(legacy.value.failed, vec![fixture.app]);
    assert_eq!(legacy.expires_ms, None);
    let timed = scopes.set(scope, fixture.timed_set).await.unwrap().unwrap();
    assert_eq!(
        timed.value.name.as_ref().unwrap().expose(),
        "marker-set-name"
    );
    assert_eq!(timed.expires_ms, Some(fixture.scope_expires));
    let failed = scopes.set_failures(&timed.value, None, 1).await.unwrap();
    assert_eq!(
        (failed[0].store, failed[0].reason.as_str()),
        (fixture.app, "quota")
    );
    for part in [
        keys::restore_picks(fixture.scope_job),
        keys::set_failures(scope),
    ] {
        let items = db.query(&part, "", 10, None).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].expires_ms, Some(fixture.scope_expires));
    }
    let job = scopes
        .restore(scope, fixture.scope_job)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.expires_ms, Some(fixture.scope_expires));
    assert_eq!(
        scopes
            .pick(fixture.scope_job, fixture.app)
            .await
            .unwrap()
            .unwrap()
            .point,
        Some(SnapshotName::new(1, 1).unwrap().into())
    );

    // The index items moved to their new names, and the old names lead nowhere.
    let users = Users::new(db.clone(), new.clone());
    let user = users
        .find(WALK_ISSUER, WALK_SUBJECT)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(user.id, fixture.user);
    assert_eq!(user.personal_store_id, fixture.personal);
    assert_eq!(user.issuer, WALK_ISSUER);
    assert_eq!(user.subject.expose(), WALK_SUBJECT);
    assert_eq!(
        user.name.unwrap().expose(),
        &format!("marker-name-{WALK_SUBJECT}")
    );
    assert_eq!(
        user.email.unwrap().expose(),
        &format!("marker-email-{WALK_SUBJECT}@example.com")
    );
    let email = format!("marker-email-{WALK_SUBJECT}@example.com");
    let by_email = users.find_by_email(&email).await.unwrap();
    assert_eq!(by_email.len(), 1);
    assert_eq!(by_email[0].value.id, fixture.user);
    let before = Users::new(db.clone(), old);
    assert!(
        before
            .find(WALK_ISSUER, WALK_SUBJECT)
            .await
            .unwrap()
            .is_none()
    );
    assert!(before.find_by_email(&email).await.unwrap().is_empty());
    let stores = Stores::new(db.clone(), new);
    let mut names: Vec<String> = stores
        .list(fixture.user)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.value.name.expose().clone())
        .collect();
    names.sort();
    assert_eq!(names, ["Marker App", "Personal"]);
    assert_eq!(
        stores.get(fixture.app).await.unwrap().unwrap().value.id,
        fixture.app
    );
    assert!(matches!(
        stores
            .create_app(fixture.user, new_store("marker app"), START_MS)
            .await,
        Err(StateError::AlreadyExists)
    ));
    let names = db
        .query(&keys::user_store_names(fixture.user), "", 10, None)
        .await
        .unwrap();
    assert_eq!(names.len(), 2);
    let allowance = db
        .get(&keys::user(fixture.user), keys::OWNER_ALLOWANCE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(allowance.doc, json!({}));
    assert_eq!(allowance.expires_ms, None);
}

async fn allowance_still_guards_growth_after_the_walk(
    db: &Arc<dyn StateDb>,
    fixture: &WalkFixture,
    new: u8,
) {
    let stores = Stores::new(db.clone(), numbered_field_keys(new));
    let user_pk = keys::user(fixture.user);
    let before = version(&**db, &user_pk, keys::OWNER_ALLOWANCE)
        .await
        .unwrap();
    let grow = |limit| {
        stores.update_with_allowance(
            fixture.user,
            fixture.personal,
            |r| {
                r.snapshot_bytes += 1;
                Ok(())
            },
            |_, _| Ok(Vec::new()),
            move |_, _| Some((limit, StateError::LimitReached)),
        )
    };
    assert!(matches!(grow(7).await, Err(StateError::LimitReached)));
    assert_eq!(
        version(&**db, &user_pk, keys::OWNER_ALLOWANCE).await,
        Some(before)
    );
    grow(8).await.unwrap();
    assert_eq!(
        version(&**db, &user_pk, keys::OWNER_ALLOWANCE).await,
        Some(before + 1)
    );
}

async fn the_walk_signs_everyone_out(db: &Arc<dyn StateDb>, new: u8) {
    let sessions = Sessions::new(db.clone(), numbered_field_keys(new));
    assert!(sessions.get(&WALK_SESSION).await.unwrap().is_none());
    assert!(
        db.get(&keys::session(&keys::secret_hash(&WALK_SESSION)), ONE)
            .await
            .unwrap()
            .is_none()
    );
    assert!(Meta::new(db.clone()).leader().await.unwrap().is_none());
}

async fn api_keys_still_work_after_the_walk(db: &Arc<dyn StateDb>, fixture: &WalkFixture, new: u8) {
    let api = ApiKeys::new(db.clone(), numbered_field_keys(new));
    let key = api.get(&fixture.key_hash).await.unwrap().unwrap().value;
    assert_eq!(key.store_id, fixture.app);
    assert_eq!(key.name.expose(), "marker-key-name");
    let twin = api.twin(&key).await.unwrap().unwrap();
    assert!(ApiKeys::copies_agree(
        &key,
        &fixture.key_hash,
        Some(&twin.value)
    ));
}

/// A walk stopped after each number of writes in turn, then run again, ends as a walk that
/// never stopped. Each round walks from the field keys the last one ended with.
async fn an_interrupted_walk_can_be_run_again(
    db: &Arc<dyn StateDb>,
    fixture: &WalkFixture,
    clock: &TestClock,
    first: u8,
) -> u8 {
    let mut n = first;
    for writes in 0.. {
        assert!(writes < 100, "the walk never finished");
        let (old, new) = (numbered_field_keys(n), numbered_field_keys(n + 1));
        signed_in_and_leading(db, n, fixture, clock).await;
        let stopping = StopsAfter::new(db.clone(), writes);
        let finished = reseal::run(&*stopping, &old, &new).await.is_ok();
        if !finished {
            reseal::run(&**db, &old, &new).await.unwrap();
        }
        after_the_walk_everything_opens_under_the_new_keys_only(db, fixture, n + 1, n).await;
        the_walk_signs_everyone_out(db, n + 1).await;
        api_keys_still_work_after_the_walk(db, fixture, n + 1).await;
        n += 1;
        if finished {
            return n;
        }
    }
    unreachable!()
}

/// A database whose writes fail once a number of them went through: a process that
/// stopped part-way.
#[derive(Debug)]
pub struct StopsAfter {
    inner: Arc<dyn StateDb>,
    left: AtomicUsize,
}

impl StopsAfter {
    /// Over `inner`, letting `writes` writes through.
    pub fn new(inner: Arc<dyn StateDb>, writes: usize) -> Arc<Self> {
        Arc::new(Self {
            inner,
            left: AtomicUsize::new(writes),
        })
    }
}

#[async_trait]
impl StateDb for StopsAfter {
    async fn get(&self, pk: &str, sk: &str) -> Result<Option<Item>, StateError> {
        self.inner.get(pk, sk).await
    }

    async fn query(
        &self,
        pk: &str,
        sk_prefix: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<Item>, StateError> {
        self.inner.query(pk, sk_prefix, limit, after).await
    }

    async fn write(&self, writes: Vec<Write>) -> Result<(), StateError> {
        self.one_more()?;
        self.inner.write(writes).await
    }

    async fn scan(
        &self,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<Item>, StateError> {
        self.inner.scan(after, limit).await
    }

    /// Counts as a write, as it is one where there are item keys.
    async fn mark_rotation(&self) -> Result<(), StateError> {
        self.one_more()?;
        self.inner.mark_rotation().await
    }
}

impl StopsAfter {
    fn one_more(&self) -> Result<(), StateError> {
        self.left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .map(drop)
            .map_err(|_| StateError::Unavailable("the walk stops here".into()))
    }
}

// ---- hand-over and takeover ----

/// The person `user` as read now.
async fn user_of(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    user: UserId,
) -> Versioned<crate::record::User> {
    Users::new(db.clone(), keys.clone())
        .get(user)
        .await
        .unwrap()
        .unwrap()
}

/// Marks `user` deleted by an admin at `now`, as the first step of a removal that went no
/// further.
async fn mark_user(db: &Arc<dyn StateDb>, keys: &Arc<FieldKeys>, user: UserId, now: i64) {
    Users::new(db.clone(), keys.clone())
        .update(user, |u| {
            u.deleted_at_ms = Some(now);
            u.deleted_by = Some(DeletedBy::Admin);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
}

async fn a_transfer_moves_the_store_and_swaps_the_roles(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let stores = Stores::new(db.clone(), keys.clone());
    let members = Members::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, ana) = shared_app(db, keys, now, "transfer").await;
    let request = retain_cleanup(&stores, owner, app, now).await;
    let refused = SnapshotName::new(1, 2).unwrap();
    stores
        .update(owner, app, |r| {
            r.remember_rejected_change(refused.into());
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    // A typed write without knowledge of side fields rewrites the store.
    let pk = keys::user_stores(owner);
    let sk = app.to_string();
    let item = db.get(&pk, &sk).await.unwrap().unwrap();
    let mut doc = item.doc;
    assert!(doc.get("full_copy_request").is_none());
    assert!(doc.get("cleanup_alerted_ms").is_none());
    assert!(doc.get("refused_snapshots").is_none());
    doc["memory_count"] = json!(8);
    db.write(vec![Write::put(
        Item::new(pk, sk, doc),
        Cond::Version(item.version),
    )])
    .await
    .unwrap();
    let added = member_of(app, ana, MemberRole::Admin, owner, now);
    members
        .add(&added, &app_event(AppAction::MemberAdded, owner, ana, now))
        .await
        .unwrap();
    let record = stores.get_of(owner, app).await.unwrap().unwrap();
    let name = record.value.name.clone();
    let successor = members.get(app, ana).await.unwrap().unwrap();
    let stays = member_of(app, owner, MemberRole::Admin, owner, now + 1);
    let event = app_event(AppAction::OwnerChanged, owner, ana, now + 1);
    let after = stores
        .transfer(
            &record,
            &user_of(db, keys, owner).await,
            &successor,
            &user_of(db, keys, ana).await,
            u64::MAX,
            name.clone(),
            Some(&stays),
            false,
            &event,
        )
        .await
        .unwrap();
    assert_eq!(after.value.user_id, ana);
    assert_eq!(after.value.memory_count, 8);
    // The record, its ID index and its name moved.
    assert!(stores.get_of(owner, app).await.unwrap().is_none());
    assert_eq!(
        stores.get_of(ana, app).await.unwrap().unwrap().value,
        after.value
    );
    assert_eq!(stores.get(app).await.unwrap().unwrap().value.user_id, ana);
    let cleanup = stores.snapshot_cleanup(&after.value).await.unwrap();
    assert_eq!(cleanup.full_copy.unwrap().request.id, request);
    assert_eq!(cleanup.notice(&after.value).unwrap().alerted_ms, Some(now));
    assert_eq!(
        cleanup.wait(&after.value).unwrap().reason,
        Some(crate::record::CleanupReason::UploadBudget)
    );
    assert!(after.value.snapshot_path_rejected([refused]));
    assert!(stores.snapshot_texts(app).await.unwrap().is_empty());
    assert!(matches!(
        stores
            .update_cleanup(owner, app, |_, _| Ok::<_, StateError>(()))
            .await,
        Err(StateError::NotFound)
    ));
    let sealed = raw(&**db, &keys::user_stores(ana), &app.to_string()).await;
    assert!(
        !sealed["name"].as_str().unwrap().contains("marker-app"),
        "the name is sealed for its new place"
    );
    // The roles swapped: the new owner has no member record, the old one is an app admin.
    assert!(members.get(app, ana).await.unwrap().is_none());
    assert!(members.apps_of(ana).await.unwrap().is_empty());
    assert_eq!(members.get(app, owner).await.unwrap().unwrap().value, stays);
    assert_eq!(members.apps_of(owner).await.unwrap()[0].value, stays);
    let events = members.events(app, 10, None).await.unwrap();
    assert_eq!(events.last().unwrap().action, AppAction::OwnerChanged);
    // The old owner's name is free; the new owner's is taken.
    let again = NewStore {
        id: sid(),
        name: name.clone(),
    };
    stores.create_app(owner, again, now).await.unwrap();
    let clash = NewStore { id: sid(), name };
    assert!(matches!(
        stores.create_app(ana, clash, now).await,
        Err(StateError::AlreadyExists)
    ));
}

async fn retain_cleanup(stores: &Stores, owner: UserId, store: StoreId, now: i64) -> Uuid {
    use crate::cleanup::CopyRequest;
    use crate::record::{CleanupReason, FullCopyRequest};

    let request = Uuid::now_v7();
    stores
        .update_cleanup(owner, store, |record, cleanup| {
            record.note_forget(
                Newest {
                    generation: 1,
                    sequence: 1,
                },
                1,
                now,
                false,
            );
            cleanup.full_copy = Some(CopyRequest {
                request: FullCopyRequest {
                    id: request,
                    result: None,
                },
                retain_until_ms: now + MILLIS_PER_DAY,
            });
            let notice = cleanup.notice_mut(record.forget_epoch, now);
            notice.alerted_ms = Some(now);
            notice.reason = Some(CleanupReason::UploadBudget);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    request
}

async fn a_full_copy_preserves_the_eight_change_receipts_from_an_older_writer(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    use crate::cleanup::{CHANGE_REFUSAL_BUDGET, MAX_REJECTED_CHANGES, RECENT_SNAPSHOT_GRANTS};
    use crate::record::{Holder, SnapshotGrant, SnapshotWriter};
    use crate::stores::SnapshotGrantResult;

    let users = Users::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let user = make_user(
        &users,
        "https://issuer.example",
        "older-grants",
        clock.now(),
    )
    .await
    .value;
    let id = user.personal_store_id;
    let holder = Holder {
        slot: Slot::User(user.id),
        generation: 2,
    };
    let base = Newest {
        generation: 2,
        sequence: 1,
    };
    stores
        .update(user.id, id, |r| {
            r.holder = Some(holder);
            r.newest = Some(base);
            r.snapshot_writer = Some(SnapshotWriter {
                first: base,
                head: None,
                previous: None,
                must_full: false,
                recovered: None,
                recovered_verified: false,
                candidates: Vec::new(),
                rejected_change: None,
            });
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let change = |sequence| SnapshotGrant {
        name: Newest { sequence, ..base },
        prev: Some(base),
    };
    let old: Vec<_> = (2..=RECENT_SNAPSHOT_GRANTS as u64 + 1)
        .map(change)
        .collect();
    let pk = keys::store(id);
    db.write(vec![Write::put(
        Item::new(
            pk.clone(),
            keys::SNAPSHOT_GRANTS,
            json!({ "holder": holder, "first": base, "grants": old }),
        ),
        Cond::Absent,
    )])
    .await
    .unwrap();
    let existing: Vec<_> = (1..=CHANGE_REFUSAL_BUDGET as u64).collect();
    for batch in existing.chunks(16) {
        stores
            .update(user.id, id, |r| {
                for &sequence in batch {
                    r.remember_rejected_change(Newest {
                        sequence,
                        generation: 1,
                    });
                }
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
    }
    let full = SnapshotGrant {
        name: Newest {
            sequence: 10,
            ..base
        },
        prev: None,
    };
    for (grant, expected) in [
        (change(11), SnapshotGrantResult::NeedsFullCopy),
        (old[0], SnapshotGrantResult::Granted),
        (full, SnapshotGrantResult::Granted),
    ] {
        assert_eq!(
            stores
                .register_snapshot_grant(id, holder, base, grant)
                .await
                .unwrap(),
            expected
        );
    }
    let raw = db
        .get(&pk, keys::SNAPSHOT_GRANTS)
        .await
        .unwrap()
        .unwrap()
        .doc;
    assert_eq!(
        raw["grants"],
        json!(old),
        "the old typed vector stays at eight"
    );
    assert_eq!(raw["fallback_full"], json!(full));
    let record = stores.get(id).await.unwrap().unwrap().value;
    assert_eq!(
        stores.snapshot_grants(&record).await.unwrap(),
        [old.as_slice(), &[full]].concat()
    );

    for grant in &old {
        stores
            .update(user.id, id, |r| {
                r.remember_rejected_change(grant.name);
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
    }
    let record = stores.get(id).await.unwrap().unwrap().value;
    assert_eq!(record.refused_change_count(), MAX_REJECTED_CHANGES);
    assert!(matches!(
        stores
            .update(user.id, id, |r| {
                r.remember_rejected_change(change(11).name);
                Ok::<_, StateError>(())
            })
            .await,
        Err(StateError::Corrupt(_))
    ));
    assert_eq!(stores.get(id).await.unwrap().unwrap().value, record);
}

async fn a_transfer_refuses_a_taken_name(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let stores = Stores::new(db.clone(), keys.clone());
    let members = Members::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, ana) = shared_app(db, keys, now, "taken").await;
    members
        .add(
            &member_of(app, ana, MemberRole::Admin, owner, now),
            &app_event(AppAction::MemberAdded, owner, ana, now),
        )
        .await
        .unwrap();
    // Hers differs only in case.
    stores
        .create_app(ana, new_store("MARKER-APP-TAKEN"), now)
        .await
        .unwrap();
    let record = stores.get_of(owner, app).await.unwrap().unwrap();
    let r = stores
        .transfer(
            &record,
            &user_of(db, keys, owner).await,
            &members.get(app, ana).await.unwrap().unwrap(),
            &user_of(db, keys, ana).await,
            u64::MAX,
            record.value.name.clone(),
            None,
            false,
            &app_event(AppAction::OwnerChanged, owner, ana, now),
        )
        .await;
    assert!(matches!(r, Err(StateError::AlreadyExists)), "{r:?}");
    // Nothing moved.
    assert_eq!(
        stores.get_of(owner, app).await.unwrap().unwrap().value,
        record.value
    );
    assert!(members.get(app, ana).await.unwrap().is_some());
    // A free name of hers goes through.
    let theirs = stores.list(ana).await.unwrap();
    let name = removal::free_name(&theirs, record.value.name.expose());
    assert_eq!(name, "marker-app-taken (2)");
    stores
        .transfer(
            &record,
            &user_of(db, keys, owner).await,
            &members.get(app, ana).await.unwrap().unwrap(),
            &user_of(db, keys, ana).await,
            u64::MAX,
            Sensitive::new(name),
            None,
            false,
            &app_event(AppAction::OwnerChanged, owner, ana, now),
        )
        .await
        .unwrap();
}

async fn a_transfer_refuses_a_successor_being_removed(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let stores = Stores::new(db.clone(), keys.clone());
    let members = Members::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, ana) = shared_app(db, keys, now, "leaving").await;
    members
        .add(
            &member_of(app, ana, MemberRole::Admin, owner, now),
            &app_event(AppAction::MemberAdded, owner, ana, now),
        )
        .await
        .unwrap();
    let record = stores.get_of(owner, app).await.unwrap().unwrap();
    let successor = members.get(app, ana).await.unwrap().unwrap();
    // Read before her removal marked her, as in a batch that removes both.
    let read = user_of(db, keys, ana).await;
    mark_user(db, keys, ana, now).await;
    for to in [read, user_of(db, keys, ana).await] {
        let r = stores
            .transfer(
                &record,
                &user_of(db, keys, owner).await,
                &successor,
                &to,
                u64::MAX,
                record.value.name.clone(),
                None,
                false,
                &app_event(AppAction::OwnerChanged, owner, ana, now),
            )
            .await;
        assert!(matches!(r, Err(StateError::Conflict)), "{r:?}");
    }
    assert_eq!(
        stores.get_of(owner, app).await.unwrap().unwrap().value,
        record.value
    );
    assert!(members.get(app, ana).await.unwrap().is_some());
}

async fn a_collision_suffix_fits_in_the_app_name(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let stores = Stores::new(db.clone(), keys.clone());
    let now = clock.now();
    let (_, _, user) = shared_app(db, keys, now, "long-name").await;
    let name = "é".repeat(64);
    stores
        .create_app(user, new_store(&name.to_uppercase()), now)
        .await
        .unwrap();
    let second = removal::free_name(&stores.list(user).await.unwrap(), &name);
    assert_eq!(second, format!("{} (2)", "é".repeat(60)));
    stores
        .create_app(user, new_store(&second), now)
        .await
        .unwrap();
    let third = removal::free_name(&stores.list(user).await.unwrap(), &name);
    assert_eq!(third, format!("{} (3)", "é".repeat(60)));
    assert_eq!(third.chars().count(), 64);
}

/// Both transfers read the same recipient and reach the write before either commits.
#[derive(Debug)]
struct ConcurrentWrites {
    db: Arc<dyn StateDb>,
    ready: tokio::sync::Barrier,
}

#[async_trait]
impl StateDb for ConcurrentWrites {
    async fn get(&self, pk: &str, sk: &str) -> Result<Option<Item>, StateError> {
        self.db.get(pk, sk).await
    }

    async fn query(
        &self,
        pk: &str,
        prefix: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<Item>, StateError> {
        self.db.query(pk, prefix, limit, after).await
    }

    async fn write(&self, writes: Vec<Write>) -> Result<(), StateError> {
        self.ready.wait().await;
        self.db.write(writes).await
    }
}

async fn transfers_share_an_ownership_limit(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let stores = Stores::new(db.clone(), keys.clone());
    let members = Members::new(db.clone(), keys.clone());
    let now = clock.now();
    for (label, limit) in [("voluntary", 5), ("automatic", 10)] {
        let (first, app, ana) = shared_app(db, keys, now, label).await;
        let (second, other, _) = shared_app(db, keys, now, &format!("{label}-other")).await;
        for n in 1..limit {
            let id = stores
                .create_app(ana, new_store(&format!("already shared {n}")), now)
                .await
                .unwrap()
                .value
                .id;
            stores
                .update(ana, id, |r| {
                    r.shared = true;
                    Ok::<_, StateError>(())
                })
                .await
                .unwrap();
        }
        for (owner, id) in [(first, app), (second, other)] {
            members
                .add(
                    &member_of(id, ana, MemberRole::Admin, owner, now),
                    &app_event(AppAction::MemberAdded, owner, ana, now),
                )
                .await
                .unwrap();
        }
        let racing = Stores::new(
            Arc::new(ConcurrentWrites {
                db: db.clone(),
                ready: tokio::sync::Barrier::new(2),
            }),
            keys.clone(),
        );
        let to = user_of(db, keys, ana).await;
        let (read, moves, membership, recipient) = (&stores, &racing, &members, &to);
        let transfer = |owner, id| async move {
            let store = read.get(id).await.unwrap().unwrap();
            moves
                .transfer(
                    &store,
                    &user_of(db, keys, owner).await,
                    &membership.get(id, ana).await.unwrap().unwrap(),
                    recipient,
                    limit,
                    store.value.name.clone(),
                    None,
                    false,
                    &app_event(AppAction::OwnerChanged, owner, ana, now),
                )
                .await
        };
        let (first_result, second_result) =
            tokio::join!(transfer(first, app), transfer(second, other));
        let losing = match (first_result, second_result) {
            (Ok(_), Err(StateError::Conflict)) => other,
            (Err(StateError::Conflict), Ok(_)) => app,
            results => panic!("expected one transfer to commit: {results:?}"),
        };
        let store = stores.get(losing).await.unwrap().unwrap();
        let from = store.value.user_id;
        let result = stores
            .transfer(
                &store,
                &user_of(db, keys, from).await,
                &members.get(losing, ana).await.unwrap().unwrap(),
                &user_of(db, keys, ana).await,
                limit,
                store.value.name.clone(),
                None,
                false,
                &app_event(AppAction::OwnerChanged, from, ana, now),
            )
            .await;
        assert!(
            matches!(result, Err(StateError::LimitReached)),
            "{label}: {result:?}"
        );
        assert_eq!(
            stores
                .list(ana)
                .await
                .unwrap()
                .iter()
                .filter(|s| s.value.shared)
                .count() as u64,
            limit
        );
    }
}

async fn a_transfer_parks_the_lease_it_commits_with(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let stores = Stores::new(db.clone(), keys.clone());
    let members = Members::new(db.clone(), keys.clone());
    let leases = Leases::new(db.clone());
    let now = clock.now();
    let (from, app, to) = shared_app(db, keys, now, "claim-during-move").await;
    members
        .add(
            &member_of(app, to, MemberRole::Admin, from, now),
            &app_event(AppAction::MemberAdded, from, to, now),
        )
        .await
        .unwrap();
    let store = stores.get(app).await.unwrap().unwrap();
    let slot = Slot::Store(app);
    let mut lease = Lease::default();
    lease.generation = 5;
    lease.set_state(LeaseState::Claiming, now);
    let changing = Stores::new(
        Arc::new(LandsFirst {
            inner: db.clone(),
            before_pk: None,
            first: std::sync::Mutex::new(Some(Leases::writes(slot, &lease, Cond::Absent).unwrap())),
        }),
        keys.clone(),
    );
    let owner = user_of(db, keys, from).await;
    let recipient = user_of(db, keys, to).await;
    let successor = members.get(app, to).await.unwrap().unwrap();
    let event = app_event(AppAction::OwnerChanged, from, to, now);
    let result = changing
        .transfer(
            &store,
            &owner,
            &successor,
            &recipient,
            5,
            store.value.name.clone(),
            None,
            false,
            &event,
        )
        .await;
    assert!(matches!(result, Err(StateError::Conflict)), "{result:?}");
    assert_eq!(stores.get(app).await.unwrap().unwrap().value.user_id, from);
    assert_eq!(
        leases
            .get(slot)
            .await
            .unwrap()
            .unwrap()
            .value
            .park_requested(),
        None
    );
    stores
        .transfer(
            &store,
            &owner,
            &successor,
            &recipient,
            5,
            store.value.name.clone(),
            None,
            false,
            &event,
        )
        .await
        .unwrap();
    assert_eq!(stores.get(app).await.unwrap().unwrap().value.user_id, to);
    let parked = leases.get(slot).await.unwrap().unwrap().value;
    assert_eq!(
        (parked.generation, parked.park_requested()),
        (5, Some(ParkReason::Moved))
    );
}

async fn a_removal_catches_memberships_added_during_its_first_sweep(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let members = Members::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, ana) = shared_app(db, keys, now, "late-membership").await;
    let member = member_of(app, ana, MemberRole::Admin, owner, now);
    let event = app_event(AppAction::MemberAdded, owner, ana, now);
    let add = membership_fixture(&members, &member, &event);
    let changing = Arc::new(LandsFirst {
        inner: db.clone(),
        before_pk: None,
        first: std::sync::Mutex::new(Some(add)),
    });
    let state = Removal::new(changing, keys.clone(), 5);
    assert_eq!(
        removal::remove_user(&state, ana, DeletedBy::Admin, None, now)
            .await
            .unwrap(),
        now
    );
    assert!(members.get(app, ana).await.unwrap().is_none());
    assert!(members.apps_of(ana).await.unwrap().is_empty());
    let entries = members.events(app, 10, None).await.unwrap();
    assert_eq!(
        entries.iter().map(|e| e.action).collect::<Vec<_>>(),
        [AppAction::MemberAdded, AppAction::MemberRemoved]
    );
}

async fn stale_user_versions_do_not_change_membership_or_ownership(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let users = Users::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let members = Members::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, ana) = shared_app(db, keys, now, "account-versions").await;
    let (other, other_app, _) = shared_app(db, keys, now, "account-versions-other").await;
    let old = user_of(db, keys, owner).await;
    members
        .add(
            &member_of(app, ana, MemberRole::Admin, owner, now),
            &app_event(AppAction::MemberAdded, owner, ana, now),
        )
        .await
        .unwrap();
    mark_user(db, keys, owner, now).await;
    let removed = user_of(db, keys, owner).await;
    let store = stores.get(app).await.unwrap().unwrap();
    let ana_member = members.get(app, ana).await.unwrap().unwrap();
    let recipient = user_of(db, keys, ana).await;
    let event = app_event(AppAction::OwnerChanged, owner, ana, now);
    let stays = member_of(app, owner, MemberRole::Admin, owner, now);
    let change = stores
        .transfer(
            &store,
            &old,
            &ana_member,
            &recipient,
            5,
            store.value.name.clone(),
            Some(&stays),
            false,
            &event,
        )
        .await;
    assert!(matches!(change, Err(StateError::Conflict)), "{change:?}");
    users.clear_removal(&removed).await.unwrap();
    let m = member_of(other_app, owner, MemberRole::Editor, other, now);
    let join = app_event(AppAction::MemberAdded, other, owner, now);
    assert!(members.add_for(&m, &old, &join).await.is_err());
    members.add(&m, &join).await.unwrap();
    let change = stores
        .transfer(
            &store,
            &removed,
            &ana_member,
            &recipient,
            10,
            store.value.name.clone(),
            None,
            false,
            &event,
        )
        .await;
    assert!(matches!(change, Err(StateError::Conflict)), "{change:?}");
    let state = Removal::new(db.clone(), keys.clone(), 5);
    assert!(
        removal::drop_memberships(&state, &removed, DeletedBy::Admin, now)
            .await
            .is_err()
    );
    assert_eq!(
        members.get(other_app, owner).await.unwrap().unwrap().value,
        m
    );
    assert_eq!(stores.get(app).await.unwrap().unwrap().value.user_id, owner);
}

/// Every field of the store record set, a hand-over, and the record compared whole: a
/// field added later and not carried fails here, as does one this case does not set.
async fn a_hand_over_carries_every_field_of_the_store_record(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let stores = Stores::new(db.clone(), keys.clone());
    let members = Members::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, ana) = shared_app(db, keys, now, "every-field").await;
    members
        .add(
            &member_of(app, ana, MemberRole::Admin, owner, now),
            &app_event(AppAction::MemberAdded, owner, ana, now),
        )
        .await
        .unwrap();
    let at = |sequence| Newest {
        generation: 1,
        sequence,
    };
    let mut full = stores.get_of(owner, app).await.unwrap().unwrap().value;
    full.memory_count = 12;
    full.namespace_count = 2;
    full.last_write_ms = Some(now);
    full.last_write_client = Some(s("marker-client"));
    full.newest = Some(at(9));
    full.begin_restore(
        &RestoreAsk {
            id: Uuid::now_v7(),
            target: at(3),
            by: Actor::User(owner),
            person: true,
            undo_forgets: true,
            below_floor: false,
            undoes: None,
            scope_restore: Some(Uuid::now_v7()),
        },
        now,
    )
    .unwrap();
    full.restore.as_mut().unwrap().opened_after = Some(at(8));
    let last = full.last_restore.as_mut().unwrap();
    last.undoes = Some(Uuid::now_v7());
    last.before = Some(at(8));
    last.reason = Some("marker_reason".into());
    last.forget_epoch_at_request = 1;
    last.finished_ms = Some(now);
    full.forget_epoch = 2;
    full.purge_below = Some(at(1));
    let purge = PendingPurge {
        first: at(7),
        below: at(8),
        due_ms: Some(now + MILLIS_PER_DAY),
        last_epoch: 2,
    };
    full.pending_purges.push(purge);
    full.floor_again = Some(purge);
    full.left_behind.push(NameRange {
        from: at(1),
        to: at(2),
    });
    full.abandoned.push(AbandonedRange {
        from: at(4),
        to: Some(at(5)),
        target: at(3),
        evicted: true,
        evicted_ms: Some(now),
    });
    full.isolated = true;
    full.holder = Some(Holder {
        slot: Slot::Store(app),
        generation: 3,
    });
    full.snapshot_bytes = 5000;
    full.reserved_bytes = 700;
    // The old owner's keep goes with the app and stays theirs.
    let keeper = Keeper {
        by: KeeperId::User(owner),
        operator: false,
        at_ms: now,
        until_ms: None,
        request_id: None,
    };
    full.keep(at(4), keeper, 1234, now).unwrap();
    let timed = Keeper {
        by: KeeperId::Set(Uuid::now_v7()),
        until_ms: Some(now + MILLIS_PER_DAY),
        ..keeper
    };
    full.keep(at(4), timed, 0, now).unwrap();
    assert_eq!(full.kept_bytes, 1234);
    full.chain = Some(ChainFigures {
        base: at(6),
        tip: at(9),
        base_bytes: 5000,
        change_bytes: 300,
        change_files: 3,
        generations: 1,
    });
    full.rebase = Some(RebaseDue {
        since_ms: now,
        attempts: 2,
        next_try_ms: now + 1000,
        reason: Some(crate::record::CleanupReason::UploadBudget),
    });
    full.full_copy_request = Some(crate::record::FullCopyRequest {
        id: Uuid::now_v7(),
        result: Some(crate::record::FullCopyResult::Failed(
            crate::record::CleanupReason::UploadBudget,
        )),
    });
    full.cleanup_alerted_ms = Some(now);
    full.deleted_at_ms = Some(now);
    stores
        .update(owner, app, |r| {
            *r = full.clone();
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let record = stores.get_of(owner, app).await.unwrap().unwrap();
    assert_eq!(record.value, full);
    let doc = serde_json::to_value(&full).unwrap();
    for (field, value) in doc.as_object().unwrap() {
        let unset = value.is_null()
            || *value == json!(false)
            || *value == json!(0)
            || *value == json!([])
            || *value == json!("");
        assert!(!unset, "this case sets no value for `{field}`");
    }
    let after = stores
        .transfer(
            &record,
            &user_of(db, keys, owner).await,
            &members.get(app, ana).await.unwrap().unwrap(),
            &user_of(db, keys, ana).await,
            u64::MAX,
            s("marker-app-every-field (2)"),
            None,
            false,
            &app_event(AppAction::OwnerChanged, owner, ana, now),
        )
        .await
        .unwrap();
    let mut expected = full;
    expected.user_id = ana;
    expected.name = s("marker-app-every-field (2)");
    assert_eq!(after.value, expected);
    assert_eq!(
        stores.get_of(ana, app).await.unwrap().unwrap().value,
        expected
    );
    assert_eq!(after.value.used_bytes(), 5000 + 700 + 1234);
    assert_eq!(after.value.account(), Account::SharedApp(app));
}

/// A takeover never picks a viewer, nor someone marked deleted, nor someone who owns twice
/// the shared-app limit already; with nobody left the app is marked deleted with its owner.
async fn a_viewer_never_becomes_owner(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let users = Users::new(db.clone(), keys.clone());
    let stores = Stores::new(db.clone(), keys.clone());
    let members = Members::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, viewer) = shared_app(db, keys, now, "viewers").await;
    let busy = make_user(&users, "https://issuer.example", "viewers-busy", now)
        .await
        .value
        .id;
    let leaving = make_user(&users, "https://issuer.example", "viewers-leaving", now)
        .await
        .value
        .id;
    // With a limit of 1, someone who owns two shared apps takes no more.
    let mut theirs = Vec::new();
    for name in ["marker-busy-1", "marker-busy-2"] {
        let id = stores
            .create_app(busy, new_store(name), now)
            .await
            .unwrap()
            .value
            .id;
        stores
            .update(busy, id, |r| {
                r.shared = true;
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
        theirs.push(id);
    }
    for (who, role) in [
        (viewer, MemberRole::Viewer),
        (busy, MemberRole::Admin),
        (leaving, MemberRole::Admin),
    ] {
        members
            .add(
                &member_of(app, who, role, owner, now),
                &app_event(AppAction::MemberAdded, owner, who, now),
            )
            .await
            .unwrap();
    }
    mark_user(db, keys, leaving, now).await;
    let state = Removal::new(db.clone(), keys.clone(), 1);
    let at = removal::remove_user(&state, owner, DeletedBy::Admin, None, now)
        .await
        .unwrap();
    let record = stores.get(app).await.unwrap().unwrap().value;
    assert_eq!(record.user_id, owner, "nobody took it");
    assert_eq!(record.deleted_at_ms, Some(at));
    assert_eq!(
        members.get(app, viewer).await.unwrap().unwrap().value.role,
        MemberRole::Viewer
    );
    assert_eq!(stores.list(busy).await.unwrap().len(), 1 + theirs.len());
}

/// One removed person whose repair fails every time does not hold up the others: the
/// pass logs them, goes on, and a later pass finishes them once it can.
async fn a_repair_pass_goes_on_past_a_person_it_cannot_repair(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let stores = Stores::new(db.clone(), keys.clone());
    let members = Members::new(db.clone(), keys.clone());
    let now = clock.now();
    // IDs are in time order: the pass meets the stuck owner first.
    let (stuck, stuck_app, stuck_admin) = shared_app(db, keys, now, "repair-stuck").await;
    let (owner, app, ana) = shared_app(db, keys, now, "repair-next").await;
    for (app, who, by) in [(stuck_app, stuck_admin, stuck), (app, ana, owner)] {
        members
            .add(
                &member_of(app, who, MemberRole::Admin, by, now),
                &app_event(AppAction::MemberAdded, by, who, now),
            )
            .await
            .unwrap();
    }
    // A membership of the stuck owner that does not decode: their repair fails.
    let bad = Uuid::now_v7().to_string();
    db.write(vec![Write::put(
        item(&keys::user_apps(stuck), &bad, 0),
        Cond::Absent,
    )])
    .await
    .unwrap();
    mark_user(db, keys, stuck, now).await;
    mark_user(db, keys, owner, now).await;
    let state = Removal::new(db.clone(), keys.clone(), 5);
    let done = removal::repair_all(&state, now).await.unwrap();
    assert_eq!(done.failed, 1, "{done:?}");
    assert!(done.people >= 1, "{done:?}");
    assert_eq!(stores.get(app).await.unwrap().unwrap().value.user_id, ana);
    let still = stores.get(stuck_app).await.unwrap().unwrap().value;
    assert_eq!((still.user_id, still.deleted_at_ms), (stuck, None));
    db.write(vec![Write::delete(keys::user_apps(stuck), bad, Cond::Any)])
        .await
        .unwrap();
    let done = removal::repair_all(&state, now).await.unwrap();
    assert_eq!(done.failed, 0, "{done:?}");
    assert_eq!(
        stores.get(stuck_app).await.unwrap().unwrap().value.user_id,
        stuck_admin
    );
}

/// A database that, right before the first write it is asked for, applies `first`: another
/// process's change landing in between a read and a write.
#[derive(Debug)]
struct LandsFirst {
    inner: Arc<dyn StateDb>,
    before_pk: Option<String>,
    first: std::sync::Mutex<Option<Vec<Write>>>,
}

#[async_trait]
impl StateDb for LandsFirst {
    async fn get(&self, pk: &str, sk: &str) -> Result<Option<Item>, StateError> {
        self.inner.get(pk, sk).await
    }

    async fn query(
        &self,
        pk: &str,
        sk_prefix: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<Item>, StateError> {
        self.inner.query(pk, sk_prefix, limit, after).await
    }

    async fn write(&self, writes: Vec<Write>) -> Result<(), StateError> {
        let first = self
            .before_pk
            .as_ref()
            .is_none_or(|pk| {
                writes
                    .iter()
                    .any(|w| matches!(w, Write::Put { item, .. } if &item.pk == pk))
            })
            .then(|| self.first.lock().unwrap().take())
            .flatten();
        if let Some(first) = first {
            self.inner.write(first).await.unwrap();
        }
        self.inner.write(writes).await
    }

    async fn scan(
        &self,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<Item>, StateError> {
        self.inner.scan(after, limit).await
    }

    async fn mark_rotation(&self) -> Result<(), StateError> {
        self.inner.mark_rotation().await
    }
}

/// A repair that read the owner as removed, when the removal is undone before it marks
/// anything: it marks none of the person's stores, which would be erased under a live
/// account.
async fn a_repair_marks_nothing_once_the_removal_is_undone(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let stores = Stores::new(db.clone(), keys.clone());
    let members = Members::new(db.clone(), keys.clone());
    let now = clock.now();
    // Only a viewer: nobody takes the app, so a repair marks it with its owner.
    let (owner, app, ana) = shared_app(db, keys, now, "repair-undone").await;
    members
        .add(
            &member_of(app, ana, MemberRole::Viewer, owner, now),
            &app_event(AppAction::MemberAdded, owner, ana, now),
        )
        .await
        .unwrap();
    mark_user(db, keys, owner, now).await;
    let personal = user_of(db, keys, owner).await.value.personal_store_id;
    let user = db.get(&keys::user(owner), ONE).await.unwrap().unwrap();
    let mut doc = user.doc;
    doc["deleted_at_ms"] = Value::Null;
    doc["deleted_by"] = Value::Null;
    let undo = Write::put(
        Item::new(keys::user(owner), ONE, doc),
        Cond::Version(user.version),
    );
    let landing: Arc<dyn StateDb> = Arc::new(LandsFirst {
        inner: db.clone(),
        before_pk: None,
        first: std::sync::Mutex::new(Some(vec![undo])),
    });
    let state = Removal::new(landing, keys.clone(), 5);
    let record = stores.get(app).await.unwrap().unwrap().value;
    assert!(removal::repair(&state, &record, now).await.is_err());
    assert_eq!(user_of(db, keys, owner).await.value.deleted_at_ms, None);
    for id in [app, personal] {
        let r = stores.get(id).await.unwrap().unwrap().value;
        assert_eq!(r.deleted_at_ms, None, "{id}");
    }
    // A repair now has nothing to do.
    let state = Removal::new(db.clone(), keys.clone(), 5);
    assert!(!removal::repair(&state, &record, now).await.unwrap());
}

async fn a_repair_checks_the_removal_and_holder_when_it_parks(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let stores = Stores::new(db.clone(), keys.clone());
    let leases = Leases::new(db.clone());
    let now = clock.now();
    for undo in [true, false] {
        let name = if undo {
            "undo-after-mark"
        } else {
            "new-holder-lease"
        };
        let (owner, app, _) = shared_app(db, keys, now, name).await;
        let app_slot = Slot::Store(app);
        let old_slot = Slot::User(owner);
        let mut warm = Lease::default();
        warm.generation = 5;
        warm.set_state(LeaseState::Warm, now);
        leases.put(app_slot, &warm, Cond::Absent).await.unwrap();
        let (slot, intervening) = if undo {
            mark_user(db, keys, owner, now).await;
            let user = db.get(&keys::user(owner), ONE).await.unwrap().unwrap();
            let mut doc = user.doc;
            doc["deleted_at_ms"] = Value::Null;
            doc["deleted_by"] = Value::Null;
            (
                app_slot,
                vec![Write::put(
                    Item::new(keys::user(owner), ONE, doc),
                    Cond::Version(user.version),
                )],
            )
        } else {
            leases.put(old_slot, &warm, Cond::Absent).await.unwrap();
            stores
                .update(owner, app, |r| {
                    r.holder = Some(Holder {
                        slot: old_slot,
                        generation: warm.generation,
                    });
                    Ok::<_, StateError>(())
                })
                .await
                .unwrap();
            mark_user(db, keys, owner, now).await;
            let old = leases.get(old_slot).await.unwrap().unwrap();
            let mut next = old.value.clone();
            next.generation += 1;
            (
                old_slot,
                Leases::writes(old_slot, &next, old.cond()).unwrap(),
            )
        };
        let landing = Arc::new(LandsFirst {
            inner: db.clone(),
            before_pk: Some(keys::lease(slot)),
            first: std::sync::Mutex::new(Some(intervening)),
        });
        let state = Removal::new(landing.clone(), keys.clone(), 5);
        let record = stores.get(app).await.unwrap().unwrap().value;
        assert_eq!(record.deleted_at_ms, None);
        assert!(removal::repair(&state, &record, now).await.unwrap());
        assert!(
            landing.first.lock().unwrap().is_none(),
            "the park was attempted"
        );
        assert_eq!(
            stores.get(app).await.unwrap().unwrap().value.deleted_at_ms,
            Some(now)
        );
        assert_eq!(
            leases
                .get(slot)
                .await
                .unwrap()
                .unwrap()
                .value
                .park_requested(),
            None
        );
        if undo {
            assert_eq!(user_of(db, keys, owner).await.value.deleted_at_ms, None);
            stores
                .update(owner, app, |r| {
                    r.deleted_at_ms = None;
                    Ok::<_, StateError>(())
                })
                .await
                .unwrap();
        } else {
            assert_eq!(
                leases
                    .get(old_slot)
                    .await
                    .unwrap()
                    .unwrap()
                    .value
                    .generation,
                6
            );
            assert_eq!(
                leases
                    .get(app_slot)
                    .await
                    .unwrap()
                    .unwrap()
                    .value
                    .park_requested(),
                Some(ParkReason::Deleted),
            );
        }
    }
}

/// A removal whose hand-over never happens: the erase step leaves the shared app and its
/// owner alone however long it waits, and once the hand-over is repaired the app lives on
/// under its new owner while the rest goes.
async fn a_hand_over_that_fails_forever_erases_nothing(
    db: &Arc<dyn StateDb>,
    keys: &Arc<FieldKeys>,
    clock: &TestClock,
) {
    let stores = Stores::new(db.clone(), keys.clone());
    let members = Members::new(db.clone(), keys.clone());
    let users = Users::new(db.clone(), keys.clone());
    let now = clock.now();
    let (owner, app, ana) = shared_app(db, keys, now, "stuck").await;
    members
        .add(
            &member_of(app, ana, MemberRole::Editor, owner, now),
            &app_event(AppAction::MemberAdded, owner, ana, now),
        )
        .await
        .unwrap();
    let personal = user_of(db, keys, owner).await.value.personal_store_id;
    // Marked, and nothing handed on or marked.
    mark_user(db, keys, owner, now).await;
    for days in [8, 30, 365] {
        let mut asked = Vec::new();
        let report = erase(db.clone(), now + days * MILLIS_PER_DAY, 7, |id| {
            asked.push(id);
            async { Ok::<(), ()>(()) }
        })
        .await
        .unwrap();
        assert!(!asked.contains(&app), "after {days} days");
        assert!(!asked.contains(&personal), "after {days} days");
        assert!(report.stores_failed >= 1);
        assert!(stores.get(app).await.unwrap().is_some());
        assert!(users.get(owner).await.unwrap().is_some());
    }
    // The repair hands the app to its editor and marks what stays.
    let state = Removal::new(db.clone(), keys.clone(), 5);
    assert!(removal::repair_all(&state, now).await.unwrap().people >= 1);
    assert_eq!(stores.get(app).await.unwrap().unwrap().value.user_id, ana);
    assert_eq!(
        removal::repair_all(&state, now).await.unwrap(),
        removal::Repaired::default(),
        "nothing left to do"
    );
    let mut asked = Vec::new();
    erase(db.clone(), now + 8 * MILLIS_PER_DAY, 7, |id| {
        asked.push(id);
        async { Ok::<(), ()>(()) }
    })
    .await
    .unwrap();
    assert!(asked.contains(&personal));
    assert!(!asked.contains(&app));
    assert!(users.get(owner).await.unwrap().is_none());
    assert!(stores.get(app).await.unwrap().is_some());
}
