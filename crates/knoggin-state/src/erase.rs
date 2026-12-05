// SPDX-License-Identifier: AGPL-3.0-only
//! The record side of erasing deleted stores and users, shared by the lifecycle task and
//! the local daemon. It reads and deletes and never changes a record, and it reads no
//! sealed field, so it needs no field key.

use std::future::Future;
use std::sync::Arc;

use knoggin_core::snapshot::{
    AbandonedName, Mark as ThinMark, RetainedBecause, SnapshotName, SnapshotObject,
};
use knoggin_core::time::MILLIS_PER_DAY;
use knoggin_core::{StoreId, Timestamp, UserId};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::db::{Cond, Item, StateDb, StateError, Write};
use crate::keys::{self, ONE};
use crate::leases::lease_deletes;
use crate::record::{
    AbandonedRange, ForgetFields, FullCopyRequest, Holder, Mark, Newest, PendingPurge, RebaseDue,
    Restore, Slot, SnapshotGrant, SnapshotWriter, thin_marks,
};
use crate::sessions::delete_session_pairs;
use crate::stores::read_snapshot_grants;
use crate::typed::{PAGE, read_all};
use crate::users::LOCAL_IDENTITY;

/// An undo is refused once the soft-delete days have passed; erasing waits this much
/// longer, so that two clocks that differ a little never let an erase overtake an undo.
const MARGIN_MS: i64 = 10 * 60 * 1000;

/// What one run did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EraseReport {
    /// Stores whose snapshots and records were erased.
    pub stores_erased: usize,
    /// Users whose records were erased.
    pub users_erased: usize,
    /// Due stores whose snapshots could not be deleted; their records stay for the next run.
    pub stores_failed: usize,
}

#[derive(Deserialize)]
struct UserMarks {
    issuer: String,
    sub_hash: String,
    #[serde(default)]
    email_hash: Option<String>,
    deleted_at_ms: Option<i64>,
}

#[derive(Deserialize)]
struct StoreMarks {
    id: StoreId,
    deleted_at_ms: Option<i64>,
    #[serde(default)]
    shared: bool,
}

/// A store's ID index item: the user it sits under.
#[derive(Deserialize)]
struct IndexMarks {
    user_id: UserId,
}

/// What thinning needs of one store that is not marked deleted. Read without the field
/// key, from the record's unsealed fields.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ThinTarget {
    /// The store.
    #[serde(rename = "id")]
    pub store: StoreId,
    /// Its owner, in whose partition the record lives.
    #[serde(rename = "user_id")]
    pub user: UserId,
    /// The newest committed snapshot the record names.
    pub newest: Option<Newest>,
    /// A restore that waits.
    #[serde(default)]
    pub restore: Option<Restore>,
    /// A forget waiting for its full copy.
    #[serde(default)]
    pub rebase: Option<RebaseDue>,
    /// The last time a router took the store's hourly clean-up alert.
    #[serde(default)]
    pub cleanup_alerted_ms: Option<i64>,
    /// The operator's most recent full-copy request.
    #[serde(default)]
    pub full_copy_request: Option<FullCopyRequest>,
    #[serde(default)]
    shared: bool,
    #[serde(default)]
    isolated: bool,
    #[serde(default)]
    purge_below: Option<Newest>,
    #[serde(default)]
    pending_purges: Vec<PendingPurge>,
    #[serde(default)]
    floor_again: Option<PendingPurge>,
    #[serde(default)]
    abandoned: Vec<AbandonedRange>,
    #[serde(default)]
    marks: Vec<Mark>,
    #[serde(default)]
    holder: Option<Holder>,
    #[serde(skip)]
    grants: Vec<SnapshotGrant>,
    #[serde(default)]
    snapshot_writer: Option<SnapshotWriter>,
    #[serde(skip)]
    refused_snapshots: std::collections::BTreeSet<Newest>,
    deleted_at_ms: Option<i64>,
}

impl ThinTarget {
    /// The routing slot of the store, including apps served in a separate container.
    pub fn slot(&self) -> Slot {
        if self.shared || self.isolated {
            Slot::Store(self.store)
        } else {
            Slot::User(self.user)
        }
    }

    fn fields(&self) -> ForgetFields<'_> {
        ForgetFields {
            newest: self.newest,
            restore: self.restore,
            purge_below: self.purge_below,
            pending: &self.pending_purges,
            floor_again: self.floor_again,
            abandoned: &self.abandoned,
            refused: &self.refused_snapshots,
        }
    }

    /// `StoreRecord::floor_at`.
    pub fn floor_at(&self, now_ms: i64) -> Option<Newest> {
        self.fields().floor_at(now_ms)
    }

    /// `StoreRecord::not_due_firsts`.
    pub fn not_due_firsts(&self, now_ms: i64) -> Vec<SnapshotName> {
        self.fields().not_due_firsts(now_ms)
    }

    /// `StoreRecord::abandoned_names`.
    pub fn abandoned_names(&self, names: &[SnapshotName], now_ms: i64) -> Vec<AbandonedName> {
        self.fields().abandoned_names(names, now_ms)
    }

    /// `StoreRecord::thin_marks`.
    pub fn thin_marks(&self, now_ms: i64) -> Vec<ThinMark> {
        thin_marks(&self.marks, now_ms)
    }

    /// The retention label of each file in listing order.
    pub fn thin_snapshots(
        &self,
        objects: &[SnapshotObject],
        retention_days: u32,
        now: Timestamp,
    ) -> Vec<Option<RetainedBecause>> {
        self.fields().thin_snapshots(
            &self.marks,
            self.snapshot_writer.as_ref(),
            &self.grants,
            objects,
            retention_days,
            now,
        )
    }

    /// Whether the fields and upload receipts used for thinning are still current.
    pub async fn still_current(&self, db: &dyn StateDb, now_ms: i64) -> Result<bool, StateError> {
        Ok(self.read_again(db).await?.is_some_and(|current| {
            current.newest == self.newest
                && current.restore.map(|r| r.target) == self.restore.map(|r| r.target)
                && current.purge_below == self.purge_below
                && current.pending_purges == self.pending_purges
                && current.floor_again == self.floor_again
                && current.abandoned == self.abandoned
                && current.thin_marks(now_ms) == self.thin_marks(now_ms)
                && current.holder == self.holder
                && current.grants == self.grants
                && current.snapshot_writer == self.snapshot_writer
                && current.refused_snapshots == self.refused_snapshots
        }))
    }

    /// The same store's record read again, for a decision right before a delete: `None`
    /// once it is gone or marked deleted.
    pub async fn read_again(&self, db: &dyn StateDb) -> Result<Option<Self>, StateError> {
        let item = db
            .get(&keys::user_stores(self.user), &self.store.to_string())
            .await?;
        let Some(item) = item else {
            return Ok(None);
        };
        let mut target: Self = marks(&item)?;
        if target.deleted_at_ms.is_some() {
            return Ok(None);
        }
        target.refused_snapshots = crate::cleanup::rejected_changes(db, target.store).await?;
        if let Some((holder, writer)) = target.holder.zip(target.snapshot_writer.as_ref()) {
            target.grants = read_snapshot_grants(db, target.store, holder, writer.first).await?;
        }

        Ok(Some(target))
    }
}

/// Every store whose own record carries no deletion mark, for the lifecycle task's
/// thinning step. Like [`erase`] it needs no field key.
pub async fn thin_targets(db: &dyn StateDb) -> Result<Vec<ThinTarget>, StateError> {
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = db.query(keys::USERS, "", PAGE, after.as_deref()).await?;
        for dir in &page {
            let user: UserId = dir
                .sk
                .parse()
                .map(UserId::from_uuid)
                .map_err(|_| StateError::Corrupt("a user directory item"))?;
            for item in read_all(db, &keys::user_stores(user), "").await? {
                let target: ThinTarget = marks(&item)?;
                if target.deleted_at_ms.is_none() {
                    out.push(target);
                }
            }
        }
        match page.last() {
            Some(last) if page.len() == PAGE => after = Some(last.sk.clone()),
            _ => return Ok(out),
        }
    }
}

/// Store IDs to re-read through the current ownership index before maintenance.
pub async fn maintenance_store_ids(db: &dyn StateDb) -> Result<Vec<StoreId>, StateError> {
    let mut ids: Vec<_> = thin_targets(db)
        .await?
        .into_iter()
        .map(|r| r.store)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

#[derive(Deserialize)]
struct KeyMarks {
    hash: String,
}

#[derive(Deserialize)]
struct NameMarks {
    store_id: StoreId,
}

fn marks<T: DeserializeOwned>(item: &Item) -> Result<T, StateError> {
    serde_json::from_value(item.doc.clone()).map_err(|_| StateError::Corrupt("a record"))
}

/// Erases every store whose own deletion mark, or its user's, is more than
/// `soft_delete_days` plus 10 minutes old: first its snapshots through
/// `delete_snapshots`, then its API-key records, then its name item, ID item, record and
/// the lease of its own slot in one write conditional on the record as read. Then erases every user whose mark is
/// that old and who has no store left: sessions, memberships (both copies), lease, sign-in
/// index, email index item and user records.
/// The user with issuer `local` is never erased. A run that stops part-way leaves records
/// that the next run finishes.
///
/// A user whose mark is due but who still has a shared app with no deletion mark of its
/// own has not had it handed on: nothing of that user is erased, and the run counts it in
/// `stores_failed`. Right before a store's snapshots go, its ID index is read again; a
/// store that sits under another user by then was handed on and is left alone.
pub async fn erase<F, Fut, E>(
    db: Arc<dyn StateDb>,
    now: i64,
    soft_delete_days: u32,
    mut delete_snapshots: F,
) -> Result<EraseReport, StateError>
where
    F: FnMut(StoreId) -> Fut,
    Fut: Future<Output = Result<(), E>>,
{
    let grace = i64::from(soft_delete_days)
        .saturating_mul(MILLIS_PER_DAY)
        .saturating_add(MARGIN_MS);
    let due = |mark: Option<i64>| mark.is_some_and(|t| now.saturating_sub(t) > grace);
    let mut report = EraseReport::default();
    let mut after: Option<String> = None;
    loop {
        let page = db.query(keys::USERS, "", PAGE, after.as_deref()).await?;
        for dir in &page {
            let user: UserId = dir
                .sk
                .parse()
                .map(UserId::from_uuid)
                .map_err(|_| StateError::Corrupt("a user directory item"))?;
            let Some(user_item) = db.get(&keys::user(user), ONE).await? else {
                continue;
            };
            let user_marks: UserMarks = marks(&user_item)?;
            let user_due = due(user_marks.deleted_at_ms);
            let stores_pk = keys::user_stores(user);
            let items = read_all(&*db, &stores_pk, "").await?;
            let stores = items
                .iter()
                .map(marks::<StoreMarks>)
                .collect::<Result<Vec<_>, _>>()?;
            if user_due
                && let Some(kept) = stores
                    .iter()
                    .find(|s| s.shared && s.deleted_at_ms.is_none())
            {
                report.stores_failed += 1;
                tracing::error!(
                    kind = "shared_app_not_handed_on",
                    user_id = %user,
                    store_id = %kept.id,
                    "a removed user still owns a shared app that was not handed on; nothing of the user is erased"
                );
                continue;
            }
            let mut left = 0;
            for (item, store) in items.iter().zip(&stores) {
                if !(user_due || due(store.deleted_at_ms)) {
                    left += 1;
                    continue;
                }
                let sits_here = match db.get(&keys::store(store.id), ONE).await? {
                    Some(index) => marks::<IndexMarks>(&index)?.user_id == user,
                    None => false,
                };
                if !sits_here {
                    left += 1;
                    continue;
                }
                if delete_snapshots(store.id).await.is_err() {
                    report.stores_failed += 1;
                    left += 1;
                    continue;
                }
                if erase_store_records(&*db, user, store.id, item.version).await? {
                    report.stores_erased += 1;
                } else {
                    left += 1;
                }
            }
            if user_due && left == 0 && user_marks.issuer != LOCAL_IDENTITY {
                crate::snapshots::erase_user_scope(&*db, user).await?;
                let sessions = read_all(&*db, &keys::user_sessions(user), "").await?;
                delete_session_pairs(&*db, user, sessions.into_iter().map(|i| i.sk)).await?;
                // The person's memberships, both copies of each.
                let mut memberships = Vec::new();
                for app in read_all(&*db, &keys::user_apps(user), "").await? {
                    memberships.push(Write::delete(
                        keys::store_members(&app.sk),
                        user.to_string(),
                        Cond::Any,
                    ));
                    memberships.push(Write::delete(app.pk, app.sk, Cond::Any));
                }
                for chunk in memberships.chunks(24) {
                    db.write(chunk.to_vec()).await?;
                }
                let mut writes = lease_deletes(Slot::User(user));
                if let Some(hash) = &user_marks.email_hash {
                    writes.push(Write::delete(
                        keys::user_emails(hash),
                        user.to_string(),
                        Cond::Any,
                    ));
                }
                writes.extend([
                    Write::delete(keys::sub(&user_marks.sub_hash), ONE, Cond::Any),
                    Write::delete(keys::USERS, user.to_string(), Cond::Any),
                    Write::delete(keys::user(user), keys::OWNER_ALLOWANCE, Cond::Any),
                    Write::delete(keys::user(user), ONE, Cond::Version(user_item.version)),
                ]);
                match db.write(writes).await {
                    Ok(()) => report.users_erased += 1,
                    Err(StateError::Conflict) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        match page.last() {
            Some(last) if page.len() == PAGE => after = Some(last.sk.clone()),
            _ => return Ok(report),
        }
    }
}

/// Deletes a store's key records, snapshot texts, changes and people (both copies of each
/// membership), then its name item, ID item, record and the lease of
/// its own slot (`lease#store:<id>`, there only if it was isolated or shared). Returns false
/// if the record changed since it was read (an undo got in first).
async fn erase_store_records(
    db: &dyn StateDb,
    user: UserId,
    store: StoreId,
    version: u64,
) -> Result<bool, StateError> {
    let key_writes: Vec<Write> = read_all(db, &keys::store_keys(store), "")
        .await?
        .iter()
        .map(|i| {
            let k: KeyMarks = marks(i)?;
            Ok([
                Write::delete(keys::key(&k.hash), ONE, Cond::Any),
                Write::delete(i.pk.clone(), i.sk.clone(), Cond::Any),
            ])
        })
        .collect::<Result<Vec<_>, StateError>>()?
        .into_iter()
        .flatten()
        .collect();
    for chunk in key_writes.chunks(24) {
        db.write(chunk.to_vec()).await?;
    }
    let mut items: Vec<Write> = Vec::new();
    for pk in [keys::snapshot_texts(store), keys::store_events(store)] {
        items.extend(
            read_all(db, &pk, "")
                .await?
                .into_iter()
                .map(|i| Write::delete(i.pk, i.sk, Cond::Any)),
        );
    }
    // Each person's copy of their membership goes with the app's.
    for member in read_all(db, &keys::store_members(store), "").await? {
        items.push(Write::delete(
            keys::user_apps(&member.sk),
            store.to_string(),
            Cond::Any,
        ));
        items.push(Write::delete(member.pk, member.sk, Cond::Any));
    }
    for chunk in items.chunks(24) {
        db.write(chunk.to_vec()).await?;
    }
    let names_pk = keys::user_store_names(user);
    let mut writes = Vec::new();
    for item in read_all(db, &names_pk, "").await? {
        if marks::<NameMarks>(&item)?.store_id == store {
            writes.push(Write::delete(item.pk, item.sk, Cond::Any));
        }
    }
    writes.push(Write::delete(keys::store(store), ONE, Cond::Any));
    writes.push(Write::delete(
        keys::store(store),
        keys::SNAPSHOT_GRANTS,
        Cond::Any,
    ));
    writes.extend(lease_deletes(Slot::Store(store)));
    writes.push(Write::delete(
        keys::user_stores(user),
        store.to_string(),
        Cond::Version(version),
    ));
    match db.write(writes).await {
        Ok(()) => Ok(true),
        Err(StateError::Conflict) => Ok(false),
        Err(e) => Err(e),
    }
}
