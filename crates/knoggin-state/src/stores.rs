// SPDX-License-Identifier: AGPL-3.0-only
//! Stores, their ID index and their name items.

use std::sync::Arc;

use knoggin_core::snapshot::SnapshotName;
use knoggin_core::{Sensitive, StoreId, UserId};
use uuid::Uuid;

use crate::cleanup::{self, CHANGE_REFUSAL_BUDGET, RECENT_SNAPSHOT_GRANTS, SnapshotCleanup};
use crate::db::{Cond, Item, StateDb, StateError, Write};
use crate::keys::{self, ONE};
use crate::leases::Leases;
use crate::members::Members;
use crate::record::{
    Account, AppEvent, FullCopyResult, Holder, Lease, LeaseState, Member, Newest, ParkReason, Slot,
    SnapshotGrant, SnapshotGrants, SnapshotText, StoreKind, StoreRecord, StoreRef, User, UserRef,
    Versioned, cond_of, decode,
};
use crate::seal::FieldKeys;
use crate::typed::{RETRIES, after_put, put, read, read_all, write_update};
use crate::users::{NewStore, Users};

/// A user has at most this many apps, counting those that are scheduled for deletion.
pub const MAX_APPS: usize = 1000;

/// Maximum number of characters in an app name.
pub const MAX_APP_NAME_CHARS: usize = 64;

/// Admission for an exact snapshot upload link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotGrantResult {
    /// The receipt is registered.
    Granted,
    /// The name already identifies a different or refused upload.
    NameTaken,
    /// A full copy can be issued without spending change-refusal capacity.
    NeedsFullCopy,
}

/// Typed access to stores.
#[derive(Debug, Clone)]
pub struct Stores {
    db: Arc<dyn StateDb>,
    keys: Arc<FieldKeys>,
    owner_allowance: bool,
}

impl Stores {
    /// Over `db`, sealing with `keys`.
    pub fn new(db: Arc<dyn StateDb>, keys: Arc<FieldKeys>) -> Self {
        Self {
            db,
            keys,
            owner_allowance: false,
        }
    }

    /// Enlists quota-relevant growth in the Owner allowance transaction, including
    /// producers that perform their own reservation and rollback checks.
    pub fn with_owner_allowance(mut self, capped: bool) -> Self {
        self.owner_allowance = capped;
        self
    }

    /// A store by ID through its ID index. Retry if it moved while being read.
    pub async fn get(&self, id: StoreId) -> Result<Option<Versioned<StoreRecord>>, StateError> {
        let mut store = self.get_for_access(id).await?;
        if let Some(store) = &mut store {
            self.load_snapshot_refusals(&mut store.value).await?;
        }
        Ok(store)
    }

    /// The store document by ID for authorization, which only needs its owner and marks.
    pub async fn get_for_access(
        &self,
        id: StoreId,
    ) -> Result<Option<Versioned<StoreRecord>>, StateError> {
        Ok(self.get_with_index(id).await?.map(|(store, _)| store))
    }

    pub(crate) async fn get_with_index(
        &self,
        id: StoreId,
    ) -> Result<Option<(Versioned<StoreRecord>, Versioned<UserRef>)>, StateError> {
        let Some(mut index) = self.index(id).await? else {
            return Ok(None);
        };
        for _ in 0..RETRIES {
            if let Some(store) = self.get_of_for_access(index.value.user_id, id).await? {
                return Ok(Some((store, index)));
            }
            match self.index(id).await? {
                Some(next) if next.version != index.version => index = next,
                _ => return Ok(None),
            }
        }
        Err(StateError::Unavailable("the app kept moving".into()))
    }

    async fn index(&self, id: StoreId) -> Result<Option<Versioned<UserRef>>, StateError> {
        read(&*self.db, None, &keys::store(id), ONE).await
    }

    async fn owned_index(
        &self,
        user: UserId,
        id: StoreId,
    ) -> Result<Versioned<UserRef>, StateError> {
        self.index(id)
            .await?
            .filter(|r| r.value.user_id == user)
            .ok_or(StateError::NotFound)
    }

    /// The current owner and the condition a container claim must include to charge them.
    pub async fn claim_owner(&self, id: StoreId) -> Result<Option<(UserId, Write)>, StateError> {
        Ok(self.index(id).await?.map(|r| {
            (
                r.value.user_id,
                Write::check(keys::store(id), ONE, r.cond()),
            )
        }))
    }

    /// A store of a known user, with any exact snapshot refusals.
    pub async fn get_of(
        &self,
        user: UserId,
        id: StoreId,
    ) -> Result<Option<Versioned<StoreRecord>>, StateError> {
        let mut store = self.get_of_for_access(user, id).await?;
        if let Some(store) = &mut store {
            self.load_snapshot_refusals(&mut store.value).await?;
        }
        Ok(store)
    }

    /// The store document for authorization when its owner is known.
    pub async fn get_of_for_access(
        &self,
        user: UserId,
        id: StoreId,
    ) -> Result<Option<Versioned<StoreRecord>>, StateError> {
        read(
            &*self.db,
            Some(&self.keys),
            &keys::user_stores(user),
            &id.to_string(),
        )
        .await
    }

    /// Loads exact refusals after access was authorized using only the store document.
    pub async fn load_snapshot_refusals(&self, record: &mut StoreRecord) -> Result<(), StateError> {
        record.refused_snapshots = cleanup::rejected_changes(&*self.db, record.id).await?;
        Ok(())
    }

    /// The upload receipts belonging to this exact store open.
    pub async fn snapshot_grants(
        &self,
        record: &StoreRecord,
    ) -> Result<Vec<SnapshotGrant>, StateError> {
        let Some((holder, writer)) = record.holder.zip(record.snapshot_writer.as_ref()) else {
            return Ok(Vec::new());
        };
        read_snapshot_grants(&*self.db, record.id, holder, writer.first).await
    }

    /// The grants and their condition for an open that may replace the writer.
    pub async fn guarded_snapshot_grants(
        &self,
        record: &StoreRecord,
    ) -> Result<(Vec<SnapshotGrant>, Option<Write>), StateError> {
        let Some((holder, writer)) = record.holder.zip(record.snapshot_writer.as_ref()) else {
            return Ok((Vec::new(), None));
        };
        let pk = keys::store(record.id);
        let read = read::<SnapshotGrants>(&*self.db, None, &pk, keys::SNAPSHOT_GRANTS).await?;
        let check = Write::check(pk, keys::SNAPSHOT_GRANTS, cond_of(read.as_ref()));
        let grants = read
            .filter(|r| r.value.holder == holder && r.value.first == writer.first)
            .map_or_else(Vec::new, |r| r.value.into_grants());
        Ok((grants, Some(check)))
    }

    /// Registers an exact object before its link is returned. Change receipts that
    /// could still commit reserve a refusal slot until the writer or newest advances.
    pub async fn register_snapshot_grant(
        &self,
        store: StoreId,
        holder: Holder,
        first: Newest,
        grant: SnapshotGrant,
    ) -> Result<SnapshotGrantResult, StateError> {
        self.register_grant(store, holder, first, grant, true).await
    }

    /// Uses the ordinary writer's recent-receipt window while older routers can
    /// still write. No change-refusal capacity is spent in this mode.
    pub async fn register_legacy_snapshot_grant(
        &self,
        store: StoreId,
        holder: Holder,
        first: Newest,
        grant: SnapshotGrant,
    ) -> Result<SnapshotGrantResult, StateError> {
        self.register_grant(store, holder, first, grant, false)
            .await
    }

    async fn register_grant(
        &self,
        store: StoreId,
        holder: Holder,
        first: Newest,
        grant: SnapshotGrant,
        reserve_refusal: bool,
    ) -> Result<SnapshotGrantResult, StateError> {
        let pk = keys::store(store);
        let sk = keys::SNAPSHOT_GRANTS;
        for _ in 0..RETRIES {
            let index = read::<UserRef>(&*self.db, None, &pk, ONE)
                .await?
                .ok_or(StateError::NotFound)?;
            let current = self
                .get_of(index.value.user_id, store)
                .await?
                .ok_or(StateError::NotFound)?;
            if current.value.deleted_at_ms.is_some()
                || current.value.holder != Some(holder)
                || current
                    .value
                    .snapshot_writer
                    .as_ref()
                    .is_none_or(|w| w.first != first)
            {
                return Err(StateError::Conflict);
            }
            let before = read::<SnapshotGrants>(&*self.db, None, &pk, sk).await?;
            if before.as_ref().is_some_and(|r| {
                r.value.first > first || r.value.first == first && r.value.holder != holder
            }) {
                return Err(StateError::Conflict);
            }
            let mut next = before
                .as_ref()
                .filter(|r| r.value.first == first)
                .map_or_else(
                    || SnapshotGrants {
                        holder,
                        first,
                        grants: Vec::new(),
                        fallback_full: None,
                    },
                    |r| r.value.clone(),
                );
            let record = &current.value;
            if record.snapshot_rejected(grant.name) {
                return Ok(SnapshotGrantResult::NameTaken);
            }
            if let Some(old) = next
                .grants
                .iter()
                .chain(next.fallback_full.iter())
                .find(|g| g.name == grant.name)
            {
                return Ok(if *old == grant {
                    SnapshotGrantResult::Granted
                } else {
                    SnapshotGrantResult::NameTaken
                });
            }
            if reserve_refusal {
                next.grants.retain(|g| {
                    g.prev.is_none()
                        || (record.newest.is_none_or(|n| g.name > n)
                            && !record.snapshot_rejected(g.name))
                });
                let changes = next.grants.iter().filter(|g| g.prev.is_some()).count();
                if grant.prev.is_some()
                    && (changes >= RECENT_SNAPSHOT_GRANTS - 1
                        || record.refused_change_count() + changes >= CHANGE_REFUSAL_BUDGET)
                {
                    return Ok(SnapshotGrantResult::NeedsFullCopy);
                }
                if changes == RECENT_SNAPSHOT_GRANTS {
                    // Leave the legacy writer's eight live receipts intact.
                    next.fallback_full = Some(grant);
                } else {
                    next.grants.extend(next.fallback_full.take());
                    if next.grants.len() >= RECENT_SNAPSHOT_GRANTS
                        && let Some(oldest) = next.grants.iter().position(|g| g.prev.is_none())
                    {
                        next.grants.remove(oldest);
                    }
                    next.grants.push(grant);
                }
            } else {
                if next.grants.len() == RECENT_SNAPSHOT_GRANTS {
                    next.grants.remove(0);
                }
                next.grants.push(grant);
            }
            let cond = before.as_ref().map_or(Cond::Absent, Versioned::cond);
            let write = put(
                None,
                pk.clone(),
                sk.to_owned(),
                &next,
                before.as_ref(),
                cond,
                None,
            )?;
            match self
                .db
                .write(vec![
                    Write::check(&pk, ONE, index.cond()),
                    Write::check(
                        keys::user_stores(current.value.user_id),
                        store.to_string(),
                        current.cond(),
                    ),
                    write,
                ])
                .await
            {
                Ok(()) => return Ok(SnapshotGrantResult::Granted),
                Err(StateError::Conflict) => {}
                Err(error) => return Err(error),
            }
        }
        Err(StateError::Conflict)
    }

    /// The name and note set on snapshot `name` of `store`, if any.
    pub async fn snapshot_text(
        &self,
        store: StoreId,
        name: SnapshotName,
    ) -> Result<Option<Versioned<SnapshotText>>, StateError> {
        read(
            &*self.db,
            Some(&self.keys),
            &keys::snapshot_texts(store),
            &name.to_string(),
        )
        .await
    }

    /// The names and notes set on snapshots of `store`, in name order. An item whose key
    /// is no snapshot name is skipped.
    pub async fn snapshot_texts(
        &self,
        store: StoreId,
    ) -> Result<Vec<(SnapshotName, Versioned<SnapshotText>)>, StateError> {
        read_all(&*self.db, &keys::snapshot_texts(store), "")
            .await?
            .into_iter()
            .filter_map(|i| Some((i.sk.parse().ok()?, i)))
            .map(|(name, i)| Ok((name, decode(Some(&self.keys), i)?)))
            .collect()
    }

    /// Sets the name and note of snapshot `name` of `store`; with neither set, the item
    /// is deleted. The last write wins.
    pub async fn set_snapshot_text(
        &self,
        store: StoreId,
        name: SnapshotName,
        text: &SnapshotText,
    ) -> Result<(), StateError> {
        let (pk, sk) = (keys::snapshot_texts(store), name.to_string());
        let write = if text.name.is_none() && text.note.is_none() {
            Write::delete(pk, sk, Cond::Any)
        } else {
            put(Some(&self.keys), pk, sk, text, None, Cond::Any, None)?
        };
        self.db.write(vec![write]).await
    }

    /// Every store of a user, deleted ones included, in ID order.
    pub async fn list(&self, user: UserId) -> Result<Vec<Versioned<StoreRecord>>, StateError> {
        read_all(&*self.db, &keys::user_stores(user), "")
            .await?
            .into_iter()
            .map(|i| decode(Some(&self.keys), i))
            .collect()
    }

    /// An account's usage: the used bytes of its stores, summed. A user's account is every
    /// store of theirs that is not shared, deleted ones included until they are erased (one
    /// query); a shared app's is its own record.
    pub async fn used(&self, account: Account) -> Result<u64, StateError> {
        let records = match account {
            Account::Owner(user) => self.list(user).await?,
            Account::SharedApp(id) => self.get(id).await?.into_iter().collect(),
        };
        Ok(records
            .iter()
            .filter(|r| r.value.account() == account)
            .map(|r| r.value.used_bytes())
            .fold(0, u64::saturating_add))
    }

    /// Creates an app: the store, its ID index and its name item, conditional on the name
    /// being free (`AlreadyExists`). A user's 1,001st app is `LimitReached`.
    pub async fn create_app(
        &self,
        user: UserId,
        new: NewStore,
        now: i64,
    ) -> Result<Versioned<StoreRecord>, StateError> {
        self.create_app_isolated(user, new, false, now).await
    }

    /// [`Self::create_app`], with the app's `isolated` setting in the same write.
    pub async fn create_app_isolated(
        &self,
        user: UserId,
        new: NewStore,
        isolated: bool,
        now: i64,
    ) -> Result<Versioned<StoreRecord>, StateError> {
        // ponytail: two creates at the same moment can both pass the count and end one
        // over the bound; the bound only keeps the partition small, so that is accepted.
        let apps = self
            .list(user)
            .await?
            .iter()
            .filter(|s| s.value.kind == StoreKind::App)
            .count();
        if apps >= MAX_APPS {
            return Err(StateError::LimitReached);
        }
        let mut record = StoreRecord::new(new.id, user, StoreKind::App, new.name.into_inner(), now);
        record.isolated = isolated;
        let writes = store_writes(&self.keys, &record)?;
        let after = after_put(record, &writes[0], None);
        match self.db.write(writes).await {
            Err(StateError::Conflict) => Err(StateError::AlreadyExists),
            other => other.map(|()| after),
        }
    }

    /// Reads the store record, lets `decide` change it and writes it back with
    /// `Version(n)`, retrying at most 5 times, then `Unavailable`. Every write to a store
    /// record goes through here or `rename`. The name cannot change here.
    pub async fn update<R, E: From<StateError>>(
        &self,
        user: UserId,
        id: StoreId,
        decide: impl FnMut(&mut StoreRecord) -> Result<R, E>,
    ) -> Result<(R, Versioned<StoreRecord>), E> {
        self.update_with(user, id, decide, |_, _| Ok(Vec::new()))
            .await
    }

    /// Updates a maintenance target through its current owner. A transfer is retried
    /// from the ID index, and erasure is reported as absence.
    pub async fn update_current<R>(
        &self,
        id: StoreId,
        mut decide: impl FnMut(&mut StoreRecord) -> Result<R, StateError>,
    ) -> Result<Option<R>, StateError> {
        for _ in 0..RETRIES {
            let Some(before) = self.index(id).await? else {
                return Ok(None);
            };
            match self.update(before.value.user_id, id, &mut decide).await {
                Ok((value, _)) => return Ok(Some(value)),
                Err(e @ (StateError::NotFound | StateError::Unavailable(_))) => {
                    let Some(after) = self.index(id).await? else {
                        return Ok(None);
                    };
                    if before.version == after.version {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable("the app kept moving".into()))
    }

    /// Maintenance state for this store, with legacy fields read until the first
    /// maintenance write separates them from the store document.
    pub async fn snapshot_cleanup(
        &self,
        record: &StoreRecord,
    ) -> Result<SnapshotCleanup, StateError> {
        let side = cleanup::read_cleanup(&*self.db, record.id).await?;
        Ok(SnapshotCleanup::from_store(record, side.as_ref()))
    }

    /// The result of an earlier, completed request while its polling window is open.
    pub async fn completed_full_copy(
        &self,
        store: StoreId,
        request: Uuid,
    ) -> Result<Option<FullCopyResult>, StateError> {
        cleanup::read_result(&*self.db, store, request).await
    }

    /// Updates maintenance state and the matching store under one owner and store
    /// version guard. The callback checks the request, holder or wait it is settling.
    pub async fn update_cleanup<R, E: From<StateError>>(
        &self,
        user: UserId,
        id: StoreId,
        mut decide: impl FnMut(&mut StoreRecord, &mut SnapshotCleanup) -> Result<R, E>,
    ) -> Result<R, E> {
        let pk = keys::user_stores(user);
        let sk = id.to_string();
        for _ in 0..RETRIES {
            let index = self.owned_index(user, id).await?;
            let current = self.get_of(user, id).await?.ok_or(StateError::NotFound)?;
            let prior = cleanup::read_cleanup(&*self.db, id).await?;
            let old = SnapshotCleanup::from_store(&current.value, prior.as_ref());
            let mut next = old.clone();
            let mut store = current.value.clone();
            let result = decide(&mut store, &mut next)?;
            if store == current.value && old == next {
                return Ok(result);
            }
            if store.deleted_at_ms.is_some() || current.value.deleted_at_ms.is_some() {
                return Err(StateError::StoreDeleted.into());
            }
            let mut writes = cleanup::writes(id, prior.as_ref(), &old, &next)?;
            store.full_copy_request = None;
            store.cleanup_alerted_ms = None;
            if let Some(wait) = &mut store.rebase {
                wait.reason = None;
            }
            writes.push(Write::check(keys::store(id), ONE, index.cond()));
            match write_update(
                &*self.db,
                Some(&self.keys),
                (&pk, &sk),
                &current,
                store,
                writes,
            )
            .await
            {
                Ok(_) => return Ok(result),
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(StateError::Unavailable("the cleanup record kept changing".into()).into())
    }

    /// Updates a maintenance target through its current owner after a transfer.
    pub async fn update_current_cleanup<R>(
        &self,
        id: StoreId,
        mut decide: impl FnMut(&mut StoreRecord, &mut SnapshotCleanup) -> Result<R, StateError>,
    ) -> Result<Option<R>, StateError> {
        for _ in 0..RETRIES {
            let Some(before) = self.index(id).await? else {
                return Ok(None);
            };
            match self
                .update_cleanup(before.value.user_id, id, &mut decide)
                .await
            {
                Ok(result) => return Ok(Some(result)),
                Err(e @ (StateError::NotFound | StateError::Unavailable(_))) => {
                    let Some(after) = self.index(id).await? else {
                        return Ok(None);
                    };
                    if before.version == after.version {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable("the app kept moving".into()))
    }

    /// [`Self::update`], with the writes `extra` makes from the record as read (with its
    /// version, which the write is made over) and as decided (an entry of a shared app's
    /// changes) in the same write. An error of `extra` ends the update.
    pub async fn update_with<R, E: From<StateError>>(
        &self,
        user: UserId,
        id: StoreId,
        decide: impl FnMut(&mut StoreRecord) -> Result<R, E>,
        extra: impl Fn(&Versioned<StoreRecord>, &StoreRecord) -> Result<Vec<Write>, StateError>,
    ) -> Result<(R, Versioned<StoreRecord>), E> {
        self.update_with_allowance(user, id, decide, extra, |_, _| None)
            .await
    }

    /// Updates a store and optionally checks its candidate account usage against a limit.
    /// `allowance` supplies a limit and the error to return if the candidate exceeds it.
    pub async fn update_with_allowance<R, E: From<StateError>>(
        &self,
        user: UserId,
        id: StoreId,
        mut decide: impl FnMut(&mut StoreRecord) -> Result<R, E>,
        extra: impl Fn(&Versioned<StoreRecord>, &StoreRecord) -> Result<Vec<Write>, StateError>,
        allowance: impl Fn(&StoreRecord, &StoreRecord) -> Option<(u64, E)>,
    ) -> Result<(R, Versioned<StoreRecord>), E> {
        // The item version can start over if ownership moves away and then back.
        let index = self.owned_index(user, id).await?;
        let pk = keys::user_stores(user);
        let sk = id.to_string();
        for _ in 0..RETRIES {
            let current = self.get_of(user, id).await?.ok_or(StateError::NotFound)?;
            let old = &current.value;
            let mut new = old.clone();
            let result = decide(&mut new)?;
            if old.id != new.id
                || old.user_id != new.user_id
                || old.kind != new.kind
                || old.name != new.name
            {
                return Err(StateError::Invalid(
                    "a store's identity or name changed outside rename",
                )
                .into());
            }
            let allowance = allowance(old, &new);
            let mut writes = extra(&current, &new)?;
            writes.extend(cleanup::rejection_writes(old, &new)?);
            writes.push(Write::check(keys::store(id), ONE, index.cond()));
            writes.extend(
                self.owner_growth_guard(old, &new, allowance.is_some())
                    .await?,
            );
            let mut usage = new.used_bytes();
            if let Account::Owner(owner) = new.account()
                && allowance.is_some()
            {
                usage = self
                    .list(owner)
                    .await?
                    .iter()
                    .filter(|r| r.value.id != id && r.value.account() == Account::Owner(owner))
                    .map(|r| r.value.used_bytes())
                    .fold(usage, u64::saturating_add);
            }
            if let Some((limit, refused)) = allowance
                && usage > limit
            {
                return Err(refused);
            }
            match write_update(
                &*self.db,
                Some(&self.keys),
                (&pk, &sk),
                &current,
                new,
                writes,
            )
            .await
            {
                Ok(after) => return Ok((result, after)),
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(StateError::Unavailable("the record kept changing".into()).into())
    }

    /// Read the owner's fence before summing usage. Positive growth and admission
    /// advance it atomically with the store, so sibling growth forces a retry.
    async fn owner_growth_guard(
        &self,
        old: &StoreRecord,
        new: &StoreRecord,
        checking_allowance: bool,
    ) -> Result<Option<Write>, StateError> {
        let Account::Owner(owner) = new.account() else {
            return Ok(None);
        };
        let credited_before = if old.account() == new.account() {
            old.used_bytes()
        } else {
            0
        };
        if !checking_allowance && (!self.owner_allowance || new.used_bytes() <= credited_before) {
            return Ok(None);
        }
        let pk = keys::user(owner);
        let sk = keys::OWNER_ALLOWANCE;
        let cond = self
            .db
            .get(&pk, sk)
            .await?
            .map_or(Cond::Absent, |item| Cond::Version(item.version));
        Ok(Some(Write::put(
            Item::new(pk, sk, serde_json::json!({})),
            cond,
        )))
    }

    /// Marks the store deleted at `at`, keeping an earlier mark, and gives back the room
    /// it had reserved. Deleting a store and removing its owner both mark it through here.
    pub async fn mark_deleted(
        &self,
        user: UserId,
        id: StoreId,
        at: i64,
    ) -> Result<Versioned<StoreRecord>, StateError> {
        self.mark_deleted_with(user, id, at, |_, _| Ok(Vec::new()))
            .await
    }

    /// [`Self::mark_deleted`], with the writes `extra` makes, as in [`Self::update_with`].
    pub async fn mark_deleted_with(
        &self,
        user: UserId,
        id: StoreId,
        at: i64,
        extra: impl Fn(&Versioned<StoreRecord>, &StoreRecord) -> Result<Vec<Write>, StateError>,
    ) -> Result<Versioned<StoreRecord>, StateError> {
        self.update_with(
            user,
            id,
            |s| {
                s.deleted_at_ms.get_or_insert(at);
                s.reserved_bytes = 0;
                Ok::<_, StateError>(())
            },
            extra,
        )
        .await
        .map(|(_, after)| after)
    }

    /// Renames a store and moves its name item in the same write. A name another store
    /// of the user holds is `AlreadyExists`.
    pub async fn rename(
        &self,
        user: UserId,
        id: StoreId,
        name: Sensitive<String>,
    ) -> Result<Versioned<StoreRecord>, StateError> {
        self.rename_with(
            user,
            id,
            name,
            |_| Ok::<_, StateError>(()),
            |_, _| Ok(Vec::new()),
        )
        .await
        .map(|(_, after)| after)
    }

    /// [`Self::rename`], with `decide` changing the record in the same write, as in
    /// [`Self::update`]; it runs again on every retry. `extra` adds writes, as in
    /// [`Self::update_with`].
    pub async fn rename_with<R, E: From<StateError>>(
        &self,
        user: UserId,
        id: StoreId,
        name: Sensitive<String>,
        mut decide: impl FnMut(&mut StoreRecord) -> Result<R, E>,
        extra: impl Fn(&Versioned<StoreRecord>, &StoreRecord) -> Result<Vec<Write>, StateError>,
    ) -> Result<(R, Versioned<StoreRecord>), E> {
        let index = self.owned_index(user, id).await?;
        let names = keys::user_store_names(user);
        for _ in 0..RETRIES {
            let current = self.get_of(user, id).await?.ok_or(StateError::NotFound)?;
            let old_hash = keys::name_hash(&self.keys, current.value.name.expose());
            let new_hash = keys::name_hash(&self.keys, name.expose());
            let mut value = current.value.clone();
            let decided = decide(&mut value)?;
            if (value.id, value.user_id, value.kind) != (id, user, current.value.kind) {
                return Err(StateError::Invalid("a store's identity changed in a rename").into());
            }
            value.name = name.clone();
            let more = extra(&current, &value)?;
            let guard = self
                .owner_growth_guard(&current.value, &value, false)
                .await?;
            let w = put(
                Some(&self.keys),
                keys::user_stores(user),
                id.to_string(),
                &value,
                Some(&current),
                current.cond(),
                current.expires_ms,
            )?;
            let after = after_put(value, &w, Some(current.version));
            let mut writes = vec![w, Write::check(keys::store(id), ONE, index.cond())];
            writes.extend(more);
            writes.extend(guard);
            if old_hash != new_hash {
                writes.push(Write::delete(&names, &old_hash, Cond::Any));
                writes.push(put(
                    None,
                    names.clone(),
                    new_hash.clone(),
                    &StoreRef { store_id: id },
                    None,
                    Cond::Absent,
                    None,
                )?);
            }
            match self.db.write(writes).await {
                Ok(()) => return Ok((decided, after)),
                Err(StateError::Conflict) => {
                    if old_hash != new_hash && self.db.get(&names, &new_hash).await?.is_some() {
                        return Err(StateError::AlreadyExists.into());
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(StateError::Unavailable("the store record kept changing".into()).into())
    }

    /// Hands the shared app `store` to `to`, who is in it as `successor`, under `name`, in
    /// one write with `event`: the record moves to the new owner's partition, cloned whole
    /// with only its owner and name changed and sealed again for its new place (a sealed
    /// value is bound to its key), with its ID index and name item; the successor's member
    /// records go. `old_owner` puts the person handing it over into the app with that
    /// record (a voluntary hand-over); a removed owner gets none. `undelete` clears the
    /// app's deletion mark in the same write (a server admin naming an owner for an app
    /// deleted with its owner).
    ///
    /// Every other field moves as it is: marks with their keepers, so a keep the old owner
    /// made stays theirs until they or an app admin stop it; the restore and chain figures;
    /// and the sizes, which stay on the app's own account. Snapshots are keyed by the store
    /// and do not move.
    ///
    /// The new owner's shared-app count must be below `shared_limit`. Their user version
    /// changes with the move, so another increase cannot commit using the same count.
    /// This write also records a park request if the app has a running or claiming lease.
    ///
    /// `Conflict` if a conditional record changed or the successor is marked deleted,
    /// `LimitReached` at the shared-app bound and `AlreadyExists` on a name collision.
    #[allow(clippy::too_many_arguments)]
    pub async fn transfer(
        &self,
        store: &Versioned<StoreRecord>,
        from_user: &Versioned<User>,
        successor: &Versioned<Member>,
        to: &Versioned<User>,
        shared_limit: u64,
        name: Sensitive<String>,
        old_owner: Option<&Member>,
        undelete: bool,
        event: &AppEvent,
    ) -> Result<Versioned<StoreRecord>, StateError> {
        let (from, id) = (store.value.user_id, store.value.id);
        let new_owner = to.value.id;
        if store.value.kind != StoreKind::App
            || !store.value.shared
            || from != from_user.value.id
            || from == new_owner
            || successor.value.store_id != id
            || successor.value.user_id != new_owner
            || old_owner.is_some_and(|m| m.store_id != id || m.user_id != from)
        {
            return Err(StateError::Invalid(
                "a hand-over names the wrong app or person",
            ));
        }
        if old_owner.is_some() && from_user.value.deleted_at_ms.is_some() {
            return Err(StateError::Conflict);
        }
        let index = self.owned_index(from, id).await.map_err(|e| match e {
            StateError::NotFound => StateError::Conflict,
            e => e,
        })?;
        if !self
            .get_of(from, id)
            .await?
            .is_some_and(|r| r.version == store.version && r.doc == store.doc)
        {
            return Err(StateError::Conflict);
        }
        let owner_write = Users::shared_apps_changed(to)?;
        if self
            .list(new_owner)
            .await?
            .iter()
            .filter(|s| s.value.shared)
            .count() as u64
            >= shared_limit
        {
            return Err(StateError::LimitReached);
        }
        let slot = Slot::Store(id);
        let lease = Leases::new(self.db.clone()).get(slot).await?;
        let mut record = store.value.clone();
        record.user_id = new_owner;
        record.name = name;
        if undelete {
            record.deleted_at_ms = None;
        }
        let new_names = keys::user_store_names(new_owner);
        let new_hash = keys::name_hash(&self.keys, record.name.expose());
        let moved = put(
            Some(&self.keys),
            keys::user_stores(new_owner),
            id.to_string(),
            &record,
            None,
            Cond::Absent,
            store.expires_ms,
        )?;
        let after = after_put(record, &moved, None);
        let mut writes = vec![
            Write::delete(keys::user_stores(from), id.to_string(), store.cond()),
            moved,
            put(
                None,
                keys::store(id),
                ONE.into(),
                &UserRef { user_id: new_owner },
                None,
                index.cond(),
                None,
            )?,
            Write::delete(
                keys::user_store_names(from),
                keys::name_hash(&self.keys, store.value.name.expose()),
                Cond::Any,
            ),
            put(
                None,
                new_names.clone(),
                new_hash.clone(),
                &StoreRef { store_id: id },
                None,
                Cond::Absent,
                None,
            )?,
            Write::delete(
                keys::store_members(id),
                new_owner.to_string(),
                successor.cond(),
            ),
            Write::delete(keys::user_apps(new_owner), id.to_string(), Cond::Any),
            Members::new(self.db.clone(), self.keys.clone()).event_write(id, event)?,
            Write::check(keys::user(from), ONE, from_user.cond()),
            owner_write,
        ];
        match lease {
            Some(read) => {
                let mut lease = read.value.clone();
                if lease.state != LeaseState::Parked
                    && lease.request_park(ParkReason::Moved, event.at_ms)
                {
                    writes.extend(Leases::writes(slot, &lease, read.cond())?);
                } else {
                    writes.push(Write::check(keys::lease(slot), ONE, read.cond()));
                }
            }
            // Inserting the parked lease fences a concurrent first claim on every backend.
            None => writes.extend(Leases::writes(slot, &Lease::default(), Cond::Absent)?),
        }
        if let Some(m) = old_owner {
            for (pk, sk) in [
                (keys::store_members(id), from.to_string()),
                (keys::user_apps(from), id.to_string()),
            ] {
                writes.push(put(None, pk, sk, m, None, Cond::Absent, None)?);
            }
        }
        match self.db.write(writes).await {
            Ok(()) => Ok(after),
            Err(StateError::Conflict) if self.db.get(&new_names, &new_hash).await?.is_some() => {
                Err(StateError::AlreadyExists)
            }
            Err(e) => Err(e),
        }
    }
}

/// The three items of a new store, each conditional on being absent: the record, its ID
/// index and its name item.
pub(crate) fn store_writes(
    keys: &FieldKeys,
    record: &StoreRecord,
) -> Result<Vec<Write>, StateError> {
    Ok(vec![
        put(
            Some(keys),
            keys::user_stores(record.user_id),
            record.id.to_string(),
            record,
            None,
            Cond::Absent,
            None,
        )?,
        put(
            None,
            keys::store(record.id),
            ONE.into(),
            &UserRef {
                user_id: record.user_id,
            },
            None,
            Cond::Absent,
            None,
        )?,
        put(
            None,
            keys::user_store_names(record.user_id),
            keys::name_hash(keys, record.name.expose()),
            &StoreRef {
                store_id: record.id,
            },
            None,
            Cond::Absent,
            None,
        )?,
    ])
}

/// Receipts a keyless lifecycle read can match against its current writer.
pub(crate) async fn read_snapshot_grants(
    db: &dyn StateDb,
    store: StoreId,
    holder: Holder,
    first: Newest,
) -> Result<Vec<SnapshotGrant>, StateError> {
    Ok(
        read::<SnapshotGrants>(db, None, &keys::store(store), keys::SNAPSHOT_GRANTS)
            .await?
            .filter(|r| r.value.holder == holder && r.value.first == first)
            .map_or_else(Vec::new, |r| r.value.into_grants()),
    )
}
