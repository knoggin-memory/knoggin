// SPDX-License-Identifier: AGPL-3.0-only
//! The state conformance suite against `LocalFileDb`, in memory and on a file.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

use std::sync::Arc;

use knoggin_crypto::testing::test_provider;
use knoggin_state::testing::{TestClock, conformance, walk_conformance};
use knoggin_state::{LocalFileDb, StateDb};

#[tokio::test]
async fn in_memory() {
    let clock = TestClock::new();
    conformance(Arc::new(LocalFileDb::in_memory(clock.clock())), &clock).await;
}

#[tokio::test]
async fn on_a_state_file() {
    let dir = tempfile::tempdir().unwrap();
    let clock = TestClock::new();
    let db = LocalFileDb::create(dir.path(), &test_provider(), clock.clock())
        .await
        .unwrap();
    conformance(Arc::new(db), &clock).await;
    // Everything the suite wrote is in the newest file.
    let reopened = LocalFileDb::open(dir.path(), &test_provider(), clock.clock())
        .await
        .unwrap()
        .unwrap();
    let meta = knoggin_state::Meta::new(Arc::new(reopened));
    meta.check_schema().await.unwrap();
}

#[tokio::test]
async fn the_walk_in_memory() {
    let clock = TestClock::new();
    let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
    walk_conformance(db.clone(), db, &clock).await;
}

#[tokio::test]
async fn the_walk_on_a_state_file() {
    let dir = tempfile::tempdir().unwrap();
    let clock = TestClock::new();
    let db: Arc<dyn StateDb> = Arc::new(
        LocalFileDb::create(dir.path(), &test_provider(), clock.clock())
            .await
            .unwrap(),
    );
    walk_conformance(db.clone(), db, &clock).await;
}

#[tokio::test]
async fn snapshot_cleanup_survives_reseal_and_keeps_only_live_polling_history() {
    use knoggin_core::time::MILLIS_PER_DAY;
    use knoggin_core::{Sensitive, StoreId, UserId};
    use knoggin_state::cleanup::CopyRequest;
    use knoggin_state::record::{CleanupReason, FullCopyRequest, FullCopyResult, Newest};
    use knoggin_state::testing::numbered_field_keys;
    use knoggin_state::{Meta, NewStore, NewUser, Stores, Users, reseal};
    use uuid::Uuid;

    let clock = TestClock::new();
    let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
    let meta = Meta::new(db.clone());
    meta.check_schema().await.unwrap();
    meta.field_keys(&test_provider()).await.unwrap();
    let now = clock.now();
    let old = numbered_field_keys(1);
    let new = numbered_field_keys(2);
    let store = StoreId::from_uuid(Uuid::now_v7());
    let user = UserId::from_uuid(Uuid::now_v7());
    Users::new(db.clone(), old.clone())
        .create(
            NewUser {
                id: user,
                issuer: "https://issuer.example".into(),
                subject: Sensitive::new("cleanup".into()),
                email: None,
                email_verified: false,
                name: None,
            },
            NewStore {
                id: store,
                name: Sensitive::new("Personal".into()),
            },
            now,
        )
        .await
        .unwrap();
    let stores = Stores::new(db.clone(), old.clone());
    let first = Uuid::now_v7();
    let second = Uuid::now_v7();
    let point = Newest {
        generation: 1,
        sequence: 1,
    };
    let refused = Newest {
        sequence: 2,
        ..point
    };
    let expected = FullCopyResult::Done {
        committed: Some(point),
        verified: true,
    };
    stores
        .update(user, store, |r| {
            r.newest = Some(point);
            r.remember_rejected_change(refused);
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    for id in [first, second] {
        stores
            .update_current_cleanup(store, |r, cleanup| {
                if id == first {
                    r.note_forget(point, 1, now, false);
                    let notice = cleanup.notice_mut(r.forget_epoch, now);
                    notice.alerted_ms = Some(now);
                    notice.reason = Some(CleanupReason::UploadBudget);
                }
                let mut entry = CopyRequest {
                    request: FullCopyRequest { id, result: None },
                    retain_until_ms: now,
                };
                if id == first {
                    entry.finish(expected, now);
                }
                cleanup.full_copy = Some(entry);
                Ok(())
            })
            .await
            .unwrap();
    }
    reseal::run(&*db, &old, &new).await.unwrap();
    let stores = Stores::new(db, new);
    let record = stores.get(store).await.unwrap().unwrap().value;
    assert_eq!(
        stores.completed_full_copy(store, first).await.unwrap(),
        Some(expected)
    );
    assert_eq!(
        stores
            .snapshot_cleanup(&record)
            .await
            .unwrap()
            .full_copy
            .unwrap()
            .request
            .id,
        second
    );
    assert!(record.snapshot_path_rejected([refused.name().unwrap()]));
    assert!(stores.snapshot_texts(store).await.unwrap().is_empty());
    let mut later_epoch = record.clone();
    later_epoch.note_forget(point, 2, now, false);
    let cleanup = stores.snapshot_cleanup(&record).await.unwrap();
    assert_eq!(cleanup.notice(&record).unwrap().alerted_ms, Some(now));
    assert!(cleanup.notice(&later_epoch).is_none());
    let mut later_wait = record;
    later_wait.rebase.as_mut().unwrap().since_ms += 1;
    assert!(cleanup.notice(&later_wait).is_none());
    clock.advance(MILLIS_PER_DAY);
    assert!(
        stores
            .completed_full_copy(store, first)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        stores
            .get(store)
            .await
            .unwrap()
            .unwrap()
            .value
            .snapshot_path_rejected([refused.name().unwrap()])
    );
}

#[tokio::test]
async fn an_allowance_checks_owner_stores_together_and_a_shared_app_alone() {
    use knoggin_core::{Sensitive, StoreId, UserId};
    use knoggin_state::record::Account;
    use knoggin_state::testing::test_field_keys;
    use knoggin_state::{NewStore, NewUser, StateError, Stores, Users};
    use uuid::Uuid;

    let clock = TestClock::new();
    let db = Arc::new(LocalFileDb::in_memory(clock.clock()));
    let keys = Arc::new(test_field_keys());
    let users = Users::new(db.clone(), keys.clone());
    let stores = Stores::new(db, keys);
    let user = UserId::from_uuid(Uuid::now_v7());
    let app = |name: &str| NewStore {
        id: StoreId::from_uuid(Uuid::now_v7()),
        name: Sensitive::new(name.to_owned()),
    };
    let personal = app("Personal");
    let first = personal.id;
    users
        .create(
            NewUser {
                id: user,
                issuer: "test".into(),
                subject: Sensitive::new("owner".into()),
                email: None,
                email_verified: false,
                name: None,
            },
            personal,
            clock.now(),
        )
        .await
        .unwrap();
    let other = app("Other");
    let second = other.id;
    stores.create_app(user, other, clock.now()).await.unwrap();
    let charge = |id, bytes| {
        stores.update_with_allowance(
            user,
            id,
            move |r| {
                r.kept_bytes = bytes;
                Ok(())
            },
            |_, _| Ok(Vec::new()),
            |_, _| Some((10, StateError::LimitReached)),
        )
    };
    let (a, b) = tokio::join!(charge(first, 7), charge(second, 7));
    assert_ne!(a.is_ok(), b.is_ok());
    let loser = if a.is_ok() { second } else { first };
    assert_eq!(stores.used(Account::Owner(user)).await.unwrap(), 7);
    let record = stores.get(loser).await.unwrap().unwrap();
    assert_eq!((record.version, record.value.kept_bytes), (1, 0));
    let shared = app("Shared");
    let shared_id = shared.id;
    stores.create_app(user, shared, clock.now()).await.unwrap();
    stores
        .update(user, shared_id, |r| {
            r.shared = true;
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    charge(shared_id, 10).await.unwrap();
    assert!(matches!(
        charge(shared_id, 11).await,
        Err(StateError::LimitReached)
    ));
    assert_eq!(stores.used(Account::Owner(user)).await.unwrap(), 7);
    assert_eq!(
        stores.used(Account::SharedApp(shared_id)).await.unwrap(),
        10
    );
}
