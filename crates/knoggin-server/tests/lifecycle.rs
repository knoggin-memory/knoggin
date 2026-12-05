// SPDX-License-Identifier: AGPL-3.0-only
//! The lifecycle task on `MemoryStorage` and the local state file, with a set clock.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

use std::sync::Arc;

use knoggin_core::snapshot::SnapshotName;
use knoggin_core::time::MILLIS_PER_DAY;
use knoggin_core::{Sensitive, StoreId, Timestamp, UserId};
use knoggin_server::lifecycle::Lifecycle;
use knoggin_server::settings::RetentionSettings;
use knoggin_server::storage::{MemoryStorage, ObjectStorage, names};
use knoggin_state::record::{Keeper, KeeperId, Newest, Restore, StoreRecord};
use knoggin_state::testing::TestClock;
use knoggin_state::{LocalFileDb, NewStore, NewUser, StateDb, StateError, Stores, Users};
use uuid::Uuid;

const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const MARGIN: i64 = 10 * MIN;

struct World {
    clock: TestClock,
    db: Arc<dyn StateDb>,
    users: Users,
    stores: Stores,
    storage: Arc<MemoryStorage>,
    lifecycle: Lifecycle,
}

async fn world() -> World {
    let clock = TestClock::new();
    let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(clock.clock()));
    let fields = Arc::new(knoggin_state::testing::test_field_keys());
    let storage = Arc::new(MemoryStorage::start(clock.clock()).await.unwrap());
    World {
        users: Users::new(db.clone(), fields.clone()),
        stores: Stores::new(db.clone(), fields),
        lifecycle: Lifecycle {
            db: db.clone(),
            postgres: None,
            storage: storage.clone(),
            retention: RetentionSettings {
                days: 3,
                soft_delete_days: 7,
            },
        },
        clock,
        db,
        storage,
    }
}

impl World {
    async fn user(&self) -> (UserId, StoreId) {
        let user = UserId::from_uuid(Uuid::now_v7());
        let store = StoreId::from_uuid(Uuid::now_v7());
        self.users
            .create(
                NewUser {
                    id: user,
                    issuer: "https://issuer.test".into(),
                    subject: Sensitive::new(user.to_string()),
                    email: None,
                    email_verified: false,
                    name: None,
                },
                NewStore {
                    id: store,
                    name: Sensitive::new("Personal".into()),
                },
                self.clock.now(),
            )
            .await
            .unwrap();
        (user, store)
    }

    async fn app(&self, user: UserId) -> StoreId {
        let store = StoreId::from_uuid(Uuid::now_v7());
        self.stores
            .create_app(
                user,
                NewStore {
                    id: store,
                    name: Sensitive::new(format!("app {store}")),
                },
                self.clock.now(),
            )
            .await
            .unwrap();
        store
    }

    fn put(&self, store: StoreId, generation: u64, sequence: u64, at: i64) -> String {
        let key = names::snapshot_key(store, SnapshotName::new(generation, sequence).unwrap());
        self.storage
            .insert(&key, vec![1u8; 4], Timestamp::from_millis(at));
        key
    }

    fn keys_of(&self, store: StoreId) -> Vec<String> {
        let prefix = names::store_prefix(store);
        self.storage
            .keys()
            .into_iter()
            .filter(|k| k.starts_with(&prefix))
            .collect()
    }

    async fn run(&self) -> knoggin_server::lifecycle::LifecycleReport {
        self.lifecycle
            .run_once(Timestamp::from_millis(self.clock.now()))
            .await
            .unwrap()
    }

    async fn mark_store(&self, user: UserId, store: StoreId, at: i64) {
        self.stores
            .update(user, store, |s| {
                s.deleted_at_ms = Some(at);
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn thinning_keeps_the_windows_the_newest_and_the_restore() {
    let w = world().await;
    let (user, store) = w.user().await;
    // A day boundary in the past, so that the windows are easy to see: now is 00:30 UTC.
    let midnight = w.clock.now().div_euclid(MILLIS_PER_DAY) * MILLIS_PER_DAY + MILLIS_PER_DAY;
    w.clock.advance(midnight + 30 * MIN - w.clock.now());
    let now = w.clock.now();
    let g = 1_000;
    // The last hour: two in the 00:20 window (the higher name wins, though it arrived
    // first), one at 00:05.
    let low_late = w.put(store, g, 10, now - 3 * MIN);
    let high_early = w.put(store, g, 11, now - 8 * MIN);
    let early_window = w.put(store, g, 9, now - 25 * MIN);
    // The 23:00 hour of yesterday: two, the higher name kept.
    let hour_low = w.put(store, g, 7, now - 70 * MIN);
    let hour_high = w.put(store, g, 8, now - 80 * MIN);
    // Two days ago: one daily keeper and one that goes.
    let day_keep = w.put(store, g, 5, now - 2 * MILLIS_PER_DAY + HOUR);
    let day_gone = w.put(store, g, 4, now - 2 * MILLIS_PER_DAY);
    // Older than `retention.days`: gone, unless it is the restore.
    let old_gone = w.put(store, g, 2, now - 5 * MILLIS_PER_DAY);
    let restore = w.put(store, g, 1, now - 6 * MILLIS_PER_DAY);
    // Not a snapshot name: left alone.
    let stray = format!("{}stray.txt", names::snapshot_prefix(store));
    w.storage.insert(
        &stray,
        vec![0u8],
        Timestamp::from_millis(now - 9 * MILLIS_PER_DAY),
    );
    // The recorded newest is below junk that was never committed; both stay.
    let junk = w.put(store, g + 5, 1, now - 9 * MILLIS_PER_DAY);
    w.stores
        .update(user, store, |s| {
            s.newest = Some(Newest {
                generation: g,
                sequence: 3,
            });
            s.restore = Some(Restore {
                target: Newest {
                    generation: g,
                    sequence: 1,
                },
                forget_epoch: 0,
                undo_forgets: false,
                requested_ms: now,
                opened_after: None,
            });
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let newest = w.put(store, g, 3, now - 4 * MILLIS_PER_DAY);

    let report = w.run().await;
    assert_eq!(report.stores_thinned, 1);
    let left = w.keys_of(store);
    for kept in [
        &high_early,
        &early_window,
        &hour_high,
        &day_keep,
        &restore,
        &newest,
        &junk,
        &stray,
    ] {
        assert!(left.contains(kept), "{kept} was deleted");
    }
    for gone in [&low_late, &hour_low, &day_gone, &old_gone] {
        assert!(!left.contains(gone), "{gone} was kept");
    }
    assert_eq!(report.snapshots_deleted, 4);
    // A second run deletes nothing more.
    assert_eq!(w.run().await.snapshots_deleted, 0);
}

#[tokio::test]
async fn deleted_stores_and_users_are_erased_after_the_undo_period_and_ten_minutes() {
    let w = world().await;
    let days = 7 * MILLIS_PER_DAY;
    // A deleted app of a live user; the personal store stays.
    let (alice, personal) = w.user().await;
    let app = w.app(alice).await;
    w.put(app, 5, 1, w.clock.now());
    w.put(personal, 5, 1, w.clock.now());
    w.mark_store(alice, app, w.clock.now()).await;
    // A deleted user whose personal store never got a mark of its own.
    let (bob, bob_store) = w.user().await;
    w.put(bob_store, 5, 1, w.clock.now());
    w.users
        .update(bob, |u| {
            u.deleted_at_ms = Some(w.clock.now());
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    // An old self-test object goes; a new one stays.
    let old_test = format!("{}old", names::SELFTEST);
    w.storage
        .insert(&old_test, vec![0u8], Timestamp::from_millis(w.clock.now()));

    // Just past the undo period, but inside the 10 minutes: nothing is erased.
    w.clock.advance(days + MARGIN - MIN);
    let new_test = format!("{}new", names::SELFTEST);
    w.storage
        .insert(&new_test, vec![0u8], Timestamp::from_millis(w.clock.now()));
    let r = w.run().await;
    assert_eq!((r.stores_erased, r.users_erased), (0, 0));
    assert_eq!(r.selftest_deleted, 1);
    assert_eq!(
        w.storage
            .keys()
            .iter()
            .filter(|k| k.starts_with("selftest/"))
            .count(),
        1
    );
    assert!(w.stores.get(app).await.unwrap().is_some());

    // After the 10 minutes: the app and Bob are gone, objects and records alike.
    w.clock.advance(2 * MIN);
    let r = w.run().await;
    assert_eq!(
        (r.stores_erased, r.users_erased, r.stores_failed),
        (2, 1, 0)
    );
    assert!(w.keys_of(app).is_empty());
    assert!(w.keys_of(bob_store).is_empty());
    assert!(w.stores.get(app).await.unwrap().is_none());
    assert!(w.stores.get(bob_store).await.unwrap().is_none());
    assert!(w.users.get(bob).await.unwrap().is_none());
    // Alice and her personal store are untouched.
    assert!(w.users.get(alice).await.unwrap().is_some());
    assert_eq!(w.keys_of(personal).len(), 1);
    assert!(w.stores.get(personal).await.unwrap().is_some());
}

#[tokio::test]
async fn an_erase_that_stopped_after_the_objects_is_finished_by_the_next_run() {
    let w = world().await;
    let (alice, _) = w.user().await;
    let app = w.app(alice).await;
    w.put(app, 5, 1, w.clock.now());
    w.mark_store(alice, app, w.clock.now()).await;
    w.clock.advance(7 * MILLIS_PER_DAY + MARGIN + MIN);
    // An earlier run deleted the objects and then stopped.
    for k in w.keys_of(app) {
        w.storage.remove(&k);
    }
    assert!(w.stores.get(app).await.unwrap().is_some());
    let r = w.run().await;
    assert_eq!(r.stores_erased, 1);
    assert!(w.stores.get(app).await.unwrap().is_none());
}

#[tokio::test]
async fn a_bucket_that_fails_erases_no_record() {
    let w = world().await;
    let (alice, _) = w.user().await;
    let app = w.app(alice).await;
    w.put(app, 5, 1, w.clock.now());
    w.mark_store(alice, app, w.clock.now()).await;
    w.clock.advance(7 * MILLIS_PER_DAY + MARGIN + MIN);
    w.storage
        .set_fault(knoggin_server::storage::Fault::Fail)
        .await
        .unwrap();
    assert!(
        w.lifecycle
            .run_once(Timestamp::from_millis(w.clock.now()))
            .await
            .is_err()
    );
    assert!(w.stores.get(app).await.unwrap().is_some());
    w.storage
        .set_fault(knoggin_server::storage::Fault::None)
        .await
        .unwrap();
    assert_eq!(w.run().await.stores_erased, 1);
    assert!(
        w.storage
            .list(&names::store_prefix(app))
            .await
            .unwrap()
            .is_empty()
    );
}

const DAY: i64 = MILLIS_PER_DAY;

fn at(generation: u64, sequence: u64) -> Newest {
    Newest {
        generation,
        sequence,
    }
}

/// A store with six snapshots: 2 a day old (a daily window keeps it), 1, 3, 4 and 5 a
/// month old (no window keeps them), and 6, now, whose commit held a forget.
async fn forgotten(w: &World) -> (UserId, StoreId, Vec<String>) {
    let (user, store) = w.user().await;
    let now = w.clock.now();
    let keys: Vec<String> = (1..=6)
        .map(|s| {
            let t = match s {
                2 => now - DAY - HOUR,
                6 => now,
                _ => now - 30 * DAY,
            };
            w.put(store, 1, s, t)
        })
        .collect();
    w.stores
        .update(user, store, |r| {
            r.newest = Some(at(1, 6));
            r.note_forget(at(1, 6), 1, now, true);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    (user, store, keys)
}

#[tokio::test]
async fn after_a_forget_the_older_snapshots_stay_a_day_and_then_go() {
    let w = world().await;
    let (_, store, keys) = forgotten(&w).await;
    // At once: the windows keep 2, the undo point 5 stays, 1, 3 and 4 go.
    w.run().await;
    let left = w.keys_of(store);
    assert_eq!(
        left,
        [&keys[1], &keys[4], &keys[5]].map(String::clone),
        "{left:?}"
    );
    // 25 hours later everything below the forget snapshot goes.
    w.clock.advance(25 * HOUR);
    w.run().await;
    assert_eq!(w.keys_of(store), [keys[5].clone()]);
}

#[tokio::test]
async fn the_highest_snapshot_survives_a_floor_above_everything() {
    let w = world().await;
    let (user, store, keys) = forgotten(&w).await;
    w.stores
        .update(user, store, |r| {
            r.purge_below = Some(at(9, 9));
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    w.run().await;
    assert_eq!(w.keys_of(store), [keys[5].clone()]);
}

/// The bucket, and a store record write while a pass lists the store's snapshots: what a
/// restore asked for or a keep in the middle of a pass looks like to the lifecycle task.
struct WritesDuringList {
    inner: Arc<MemoryStorage>,
    stores: Stores,
    store: (UserId, StoreId),
    write: Box<dyn Fn(&mut StoreRecord) + Send + Sync>,
}

#[async_trait::async_trait]
impl ObjectStorage for WritesDuringList {
    async fn list(
        &self,
        prefix: &str,
    ) -> Result<Vec<knoggin_server::storage::ObjectInfo>, knoggin_server::storage::StorageError>
    {
        self.stores
            .update(self.store.0, self.store.1, |r| {
                (self.write)(r);
                Ok::<_, StateError>(())
            })
            .await
            .unwrap();
        self.inner.list(prefix).await
    }
    async fn presign_get(
        &self,
        key: &str,
        ttl: std::time::Duration,
        now: Timestamp,
    ) -> Result<knoggin_server::storage::SignedRequest, knoggin_server::storage::StorageError> {
        self.inner.presign_get(key, ttl, now).await
    }
    async fn presign_put_new(
        &self,
        key: &str,
        len: u64,
        ttl: std::time::Duration,
        now: Timestamp,
    ) -> Result<knoggin_server::storage::SignedRequest, knoggin_server::storage::StorageError> {
        self.inner.presign_put_new(key, len, ttl, now).await
    }
    async fn delete(&self, keys: &[String]) -> Result<(), knoggin_server::storage::StorageError> {
        self.inner.delete(keys).await
    }
}

#[tokio::test]
async fn the_record_is_read_again_before_deleting() {
    let w = world().await;
    let (user, store, keys) = forgotten(&w).await;
    let lifecycle = Lifecycle {
        db: w.db.clone(),
        postgres: None,
        storage: Arc::new(WritesDuringList {
            inner: w.storage.clone(),
            stores: w.stores.clone(),
            store: (user, store),
            write: Box::new(|r| {
                r.restore = Some(Restore {
                    target: at(1, 3),
                    forget_epoch: r.forget_epoch,
                    undo_forgets: true,
                    requested_ms: 0,
                    opened_after: None,
                });
            }),
        }),
        retention: w.lifecycle.retention,
    };
    lifecycle
        .run_once(Timestamp::from_millis(w.clock.now()))
        .await
        .unwrap();
    // The restore written after the pass read its list of stores keeps its target.
    assert!(w.keys_of(store).contains(&keys[2]));
}

/// A keep written while a pass lists the store's snapshots keeps its snapshot: the pass
/// reads the record again before it deletes. Released, the snapshot goes at the next pass.
#[tokio::test]
async fn a_keep_written_during_a_pass_keeps_its_snapshot() {
    let w = world().await;
    let (user, store) = w.user().await;
    let now = w.clock.now();
    let old = w.put(store, 1, 1, now - 30 * DAY);
    let newest = w.put(store, 1, 2, now);
    w.stores
        .update(user, store, |r| {
            r.newest = Some(at(1, 2));
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let keeper = Keeper {
        by: KeeperId::User(user),
        operator: false,
        at_ms: now,
        until_ms: None,
        request_id: None,
    };
    let lifecycle = Lifecycle {
        db: w.db.clone(),
        postgres: None,
        storage: Arc::new(WritesDuringList {
            inner: w.storage.clone(),
            stores: w.stores.clone(),
            store: (user, store),
            write: Box::new(move |r| r.keep(at(1, 1), keeper, 4, now).unwrap()),
        }),
        retention: w.lifecycle.retention,
    };
    lifecycle
        .run_once(Timestamp::from_millis(now))
        .await
        .unwrap();
    assert_eq!(w.keys_of(store), [old.clone(), newest.clone()]);
    w.stores
        .update(user, store, |r| {
            r.release(at(1, 1), KeeperId::User(user), now);
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    w.run().await;
    assert_eq!(w.keys_of(store), [newest]);
}

/// The bucket, recording the keys of each delete call in the order given.
struct RecordsDeletes {
    inner: Arc<MemoryStorage>,
    deleted: std::sync::Mutex<Vec<String>>,
    calls: std::sync::atomic::AtomicUsize,
    fail_first: Option<String>,
    after_delete: std::sync::Mutex<Option<AfterDelete>>,
}

struct AfterDelete {
    stores: Stores,
    user: UserId,
    store: StoreId,
    restore: Option<Newest>,
}

#[async_trait::async_trait]
impl ObjectStorage for RecordsDeletes {
    async fn list(
        &self,
        prefix: &str,
    ) -> Result<Vec<knoggin_server::storage::ObjectInfo>, knoggin_server::storage::StorageError>
    {
        self.inner.list(prefix).await
    }
    async fn presign_get(
        &self,
        key: &str,
        ttl: std::time::Duration,
        now: Timestamp,
    ) -> Result<knoggin_server::storage::SignedRequest, knoggin_server::storage::StorageError> {
        self.inner.presign_get(key, ttl, now).await
    }
    async fn presign_put_new(
        &self,
        key: &str,
        len: u64,
        ttl: std::time::Duration,
        now: Timestamp,
    ) -> Result<knoggin_server::storage::SignedRequest, knoggin_server::storage::StorageError> {
        self.inner.presign_put_new(key, len, ttl, now).await
    }
    async fn delete(&self, keys: &[String]) -> Result<(), knoggin_server::storage::StorageError> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.deleted.lock().unwrap().extend_from_slice(keys);
        if keys.first() == self.fail_first.as_ref() && self.fail_first.is_some() {
            // Model an S3 batch that can finish other keys after the first key failed.
            self.inner.delete(&keys[1..]).await?;
            return Err(knoggin_server::storage::StorageError::Unavailable);
        }
        self.inner.delete(keys).await?;
        let after = self.after_delete.lock().unwrap().take();
        if let Some(AfterDelete {
            stores,
            user,
            store,
            restore,
        }) = after
        {
            stores
                .update(user, store, |r| {
                    r.memory_count += 1;
                    if let Some(target) = restore {
                        r.restore = Some(Restore {
                            target,
                            forget_epoch: r.forget_epoch,
                            undo_forgets: false,
                            requested_ms: 0,
                            opened_after: None,
                        });
                    }
                    Ok::<_, StateError>(())
                })
                .await
                .unwrap();
        }
        Ok(())
    }
}

#[tokio::test]
async fn thinning_deletes_the_highest_name_first() {
    let w = world().await;
    let (_, store) = w.user().await;
    let now = w.clock.now();
    // Out of every window, across two generations; the newest stays.
    let old: Vec<String> = [(1, 1), (1, 2), (1, 10), (2, 1), (2, 3)]
        .into_iter()
        .map(|(g, s)| w.put(store, g, s, now - 30 * DAY))
        .collect();
    let newest = w.put(store, 3, 1, now);
    let storage = Arc::new(RecordsDeletes {
        inner: w.storage.clone(),
        deleted: std::sync::Mutex::new(Vec::new()),
        calls: 0.into(),
        fail_first: None,
        after_delete: std::sync::Mutex::new(None),
    });
    let lifecycle = Lifecycle {
        db: w.db.clone(),
        postgres: None,
        storage: storage.clone(),
        retention: w.lifecycle.retention,
    };
    lifecycle
        .run_once(Timestamp::from_millis(now))
        .await
        .unwrap();
    let mut highest_first = old;
    highest_first.reverse();
    assert_eq!(*storage.deleted.lock().unwrap(), highest_first);
    assert_eq!(w.keys_of(store), [newest]);
}

#[tokio::test]
async fn an_interrupted_delete_leaves_the_remaining_changes_with_their_parents() {
    use knoggin_core::snapshot::SnapshotFile;

    let w = world().await;
    let (_, store) = w.user().await;
    let now = w.clock.now();
    let expired = now - 30 * DAY;
    let base = SnapshotName::new(1, 1).unwrap();
    let base_key = w.put(store, 1, 1, expired);
    let mut prev = base;
    let mut changes = Vec::new();
    for seq in [2, 3, 5] {
        let name = SnapshotName::new(1, seq).unwrap();
        let key = names::file_key(
            store,
            SnapshotFile {
                name,
                prev: Some(prev),
            },
        );
        w.storage
            .insert(&key, vec![0], Timestamp::from_millis(expired));
        changes.push(key);
        prev = name;
    }
    let independent = w.put(store, 1, 4, expired);
    let retained_base = w.put(store, 2, 1, now);
    let newest = names::file_key(
        store,
        SnapshotFile {
            name: SnapshotName::new(2, 2).unwrap(),
            prev: Some(SnapshotName::new(2, 1).unwrap()),
        },
    );
    w.storage
        .insert(&newest, vec![0], Timestamp::from_millis(now));
    let storage = Arc::new(RecordsDeletes {
        inner: w.storage.clone(),
        deleted: std::sync::Mutex::new(Vec::new()),
        calls: 0.into(),
        fail_first: changes.last().cloned(),
        after_delete: std::sync::Mutex::new(None),
    });
    let lifecycle = Lifecycle {
        db: w.db.clone(),
        postgres: None,
        storage: storage.clone(),
        retention: w.lifecycle.retention,
    };
    assert!(
        lifecycle
            .run_once(Timestamp::from_millis(now))
            .await
            .is_err()
    );
    assert_eq!(
        *storage.deleted.lock().unwrap(),
        [changes.last().unwrap().clone(), independent]
    );
    assert_eq!(
        w.keys_of(store),
        [
            base_key,
            changes[0].clone(),
            changes[1].clone(),
            changes[2].clone(),
            retained_base.clone(),
            newest.clone()
        ]
    );
    w.run().await;
    assert_eq!(w.keys_of(store), [retained_base, newest]);
}

#[tokio::test]
async fn dependent_deletes_continue_through_bookkeeping_but_stop_when_retention_changes() {
    use knoggin_core::snapshot::SnapshotFile;

    let w = world().await;
    let now = w.clock.now();
    for change_retention in [false, true] {
        let (user, store) = w.user().await;
        let base = w.put(store, 1, 1, now - 30 * DAY);
        let mut changes = Vec::new();
        for seq in 2..=65 {
            let key = names::file_key(
                store,
                SnapshotFile {
                    name: SnapshotName::new(1, seq).unwrap(),
                    prev: Some(SnapshotName::new(1, seq - 1).unwrap()),
                },
            );
            w.storage
                .insert(&key, vec![0], Timestamp::from_millis(now - 30 * DAY));
            changes.push(key);
        }
        let newest = w.put(store, 2, 1, now);
        let storage = Arc::new(RecordsDeletes {
            inner: w.storage.clone(),
            deleted: std::sync::Mutex::new(Vec::new()),
            calls: 0.into(),
            fail_first: None,
            after_delete: std::sync::Mutex::new(Some(AfterDelete {
                stores: w.stores.clone(),
                user,
                store,
                restore: change_retention.then_some(at(1, 64)),
            })),
        });
        let lifecycle = Lifecycle {
            db: w.db.clone(),
            postgres: None,
            storage: storage.clone(),
            retention: w.lifecycle.retention,
        };
        let report = lifecycle
            .run_once(Timestamp::from_millis(now))
            .await
            .unwrap();
        let deleted = storage.deleted.lock().unwrap();
        let calls = storage.calls.load(std::sync::atomic::Ordering::Relaxed);
        if change_retention {
            assert_eq!(report.snapshots_deleted, 1);
            assert_eq!(calls, 1);
            assert_eq!(deleted.as_slice(), [changes.pop().unwrap()]);
            let mut retained = vec![base];
            retained.extend(changes);
            retained.push(newest);
            assert_eq!(w.keys_of(store), retained);
        } else {
            assert_eq!(report.snapshots_deleted, 65);
            assert_eq!(calls, 65);
            changes.reverse();
            changes.push(base);
            assert_eq!(*deleted, changes);
            assert_eq!(w.keys_of(store), [newest]);
        }
    }
}

#[tokio::test]
async fn a_second_provider_request_for_independent_files_rechecks_retention() {
    let w = world().await;
    let (user, store) = w.user().await;
    let now = w.clock.now();
    let oldest = w.put(store, 1, 1, now - 30 * DAY);
    for seq in 2..=1001 {
        w.put(store, 1, seq, now - 30 * DAY);
    }
    let newest = w.put(store, 2, 1, now);
    let storage = Arc::new(RecordsDeletes {
        inner: w.storage.clone(),
        deleted: std::sync::Mutex::new(Vec::new()),
        calls: 0.into(),
        fail_first: None,
        after_delete: std::sync::Mutex::new(Some(AfterDelete {
            stores: w.stores.clone(),
            user,
            store,
            restore: Some(at(1, 1)),
        })),
    });
    let lifecycle = Lifecycle {
        db: w.db.clone(),
        postgres: None,
        storage: storage.clone(),
        retention: w.lifecycle.retention,
    };
    let report = lifecycle
        .run_once(Timestamp::from_millis(now))
        .await
        .unwrap();
    assert_eq!(report.snapshots_deleted, 1000);
    assert_eq!(storage.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(w.keys_of(store), [oldest, newest]);
}
