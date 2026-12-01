// SPDX-License-Identifier: AGPL-3.0-only
//! Stores, their ID index and their name items.

use std::sync::Arc;

use knoggin_core::snapshot::SnapshotName;
use knoggin_core::{Sensitive, StoreId, UserId};

use crate::db::{Cond, StateDb, StateError, Write};
use crate::keys::{self, ONE};
use crate::record::{
    Account, SnapshotText, StoreKind, StoreRecord, StoreRef, UserRef, Versioned, decode,
};
use crate::seal::FieldKeys;
use crate::typed::{self, RETRIES, after_put, put, read, read_all};
use crate::users::NewStore;

/// A user has at most this many apps, counting those that are scheduled for deletion.
pub const MAX_APPS: usize = 1000;

/// Typed access to stores.
#[derive(Debug, Clone)]
pub struct Stores {
    db: Arc<dyn StateDb>,
    keys: Arc<FieldKeys>,
}

impl Stores {
    /// Over `db`, sealing with `keys`.
    pub fn new(db: Arc<dyn StateDb>, keys: Arc<FieldKeys>) -> Self {
        Self { db, keys }
    }

    /// A store by ID alone, through its ID index (two reads).
    pub async fn get(&self, id: StoreId) -> Result<Option<Versioned<StoreRecord>>, StateError> {
        let Some(r) = read::<UserRef>(&*self.db, None, &keys::store(id), ONE).await? else {
            return Ok(None);
        };
        self.get_of(r.value.user_id, id).await
    }

    /// A store of a known user (one read).
    pub async fn get_of(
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
        typed::update_with(
            &*self.db,
            Some(&self.keys),
            &keys::user_stores(user),
            &id.to_string(),
            decide,
            |current, new| {
                let old = &current.value;
                if old.id != new.id
                    || old.user_id != new.user_id
                    || old.kind != new.kind
                    || old.name != new.name
                {
                    return Err(StateError::Invalid(
                        "a store's identity or name changed outside rename",
                    ));
                }
                extra(current, new)
            },
        )
        .await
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
            let mut writes = vec![w];
            writes.extend(more);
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
