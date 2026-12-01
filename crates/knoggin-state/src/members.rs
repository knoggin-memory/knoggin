// SPDX-License-Identifier: AGPL-3.0-only
//! The people of shared apps, and each app's "Changes to this app". A person is in an app
//! through two copies of one `Member` record, `store-members#<store>/<user>` and
//! `user-apps#<user>/<store>`, always written together with the entry that records the
//! change.

use std::sync::Arc;

use knoggin_core::{StoreId, UserId};
use uuid::Uuid;

use crate::api_keys::ApiKeys;
use crate::db::{Cond, StateDb, StateError, Write};
use crate::keys::{self, ONE};
use crate::record::{
    APP_EVENT_TTL_MS, AppEvent, Member, MemberRole, StoreKind, User, Versioned, decode,
    decode_plain,
};
use crate::seal::FieldKeys;
use crate::stores::Stores;
use crate::typed::{RETRIES, put, read, read_all};
use crate::users::Users;

/// At most this many keys are revoked in the same write as a removal; more go in writes of
/// their own right after it.
const REVOKED_IN_ONE_WRITE: usize = 8;

/// The audit log line of a change: the action and IDs, never a name or an address.
pub fn audit(store: StoreId, e: &AppEvent) {
    let id = |u: Option<UserId>| u.map_or_else(String::new, |u| u.to_string());
    tracing::info!(
        kind = "audit",
        action = e.action.as_str(),
        store_id = %store,
        actor = %id(e.actor),
        actor_key = %e.actor_key.map_or_else(String::new, |k| k.to_string()),
        subject = %id(e.subject),
        as_server_admin = e.as_server_admin,
        "app changed"
    );
}

/// Typed access to the people of shared apps and their changes.
#[derive(Debug, Clone)]
pub struct Members {
    db: Arc<dyn StateDb>,
    keys: Arc<FieldKeys>,
}

impl Members {
    /// Over `db`, sealing with `keys`.
    pub fn new(db: Arc<dyn StateDb>, keys: Arc<FieldKeys>) -> Self {
        Self { db, keys }
    }

    /// The person `user` in app `store`, if they are in it.
    pub async fn get(
        &self,
        store: StoreId,
        user: UserId,
    ) -> Result<Option<Versioned<Member>>, StateError> {
        read(
            &*self.db,
            None,
            &keys::store_members(store),
            &user.to_string(),
        )
        .await
    }

    /// The people in app `store`, in user ID order.
    pub async fn list(&self, store: StoreId) -> Result<Vec<Versioned<Member>>, StateError> {
        read_all(&*self.db, &keys::store_members(store), "")
            .await?
            .into_iter()
            .map(decode_plain)
            .collect()
    }

    /// The shared apps `user` is in, in store ID order.
    pub async fn apps_of(&self, user: UserId) -> Result<Vec<Versioned<Member>>, StateError> {
        read_all(&*self.db, &keys::user_apps(user), "")
            .await?
            .into_iter()
            .map(decode_plain)
            .collect()
    }

    /// The put of `event` into the changes of `store`, to go in the same write as the change.
    pub fn event_write(&self, store: StoreId, event: &AppEvent) -> Result<Write, StateError> {
        put(
            Some(&self.keys),
            keys::store_events(store),
            event.id.to_string(),
            event,
            None,
            Cond::Absent,
            Some(event.at_ms.saturating_add(APP_EVENT_TTL_MS)),
        )
    }

    /// Up to `limit` changes of `store` after the change `after`, oldest first.
    pub async fn events(
        &self,
        store: StoreId,
        limit: usize,
        after: Option<Uuid>,
    ) -> Result<Vec<AppEvent>, StateError> {
        let after = after.map(|a| a.to_string());
        self.db
            .query(&keys::store_events(store), "", limit, after.as_deref())
            .await?
            .into_iter()
            .map(|i| decode(Some(&self.keys), i).map(|e: Versioned<AppEvent>| e.value))
            .collect()
    }

    /// Puts `member` into their app, with `event`. The app must exist, be shared and not be
    /// marked deleted (`NotFound`, `NotShared`, `StoreDeleted`); its owner, and a person in it
    /// already, are `AlreadyExists`. The store record is written again as read in the same
    /// write, so that sharing turned off meanwhile makes the write fail and be decided again.
    pub async fn add(&self, member: &Member, event: &AppEvent) -> Result<(), StateError> {
        let person = Users::new(self.db.clone(), self.keys.clone())
            .get(member.user_id)
            .await?
            .ok_or(StateError::NotFound)?;
        self.add_for(member, &person, event).await
    }

    /// Adds a member only while their account matches the version used to select them.
    pub async fn add_for(
        &self,
        member: &Member,
        person: &Versioned<User>,
        event: &AppEvent,
    ) -> Result<(), StateError> {
        let (store, user) = (member.store_id, member.user_id);
        if person.value.id != user || person.value.deleted_at_ms.is_some() {
            return Err(StateError::NotFound);
        }
        let stores = Stores::new(self.db.clone(), self.keys.clone());
        for _ in 0..RETRIES {
            let (record, index) = stores
                .get_with_index(store)
                .await?
                .ok_or(StateError::NotFound)?;
            let r = &record.value;
            if r.deleted_at_ms.is_some() {
                return Err(StateError::StoreDeleted);
            }
            if !r.shared || r.kind != StoreKind::App {
                return Err(StateError::NotShared);
            }
            if r.user_id == user || self.get(store, user).await?.is_some() {
                return Err(StateError::AlreadyExists);
            }
            let writes = vec![
                put(
                    Some(&self.keys),
                    keys::user_stores(r.user_id),
                    store.to_string(),
                    r,
                    Some(&record),
                    record.cond(),
                    record.expires_ms,
                )?,
                self.copy(member, Cond::Absent, true)?,
                self.copy(member, Cond::Absent, false)?,
                self.event_write(store, event)?,
                Write::check(keys::store(store), ONE, index.cond()),
                Write::check(keys::user(user), ONE, person.cond()),
            ];
            match self.db.write(writes).await {
                Ok(()) => return Ok(()),
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable("the app kept changing".into()))
    }

    /// Gives `user` the role `role` in `store` from `event.at_ms` on, with `event`. Someone
    /// not in the app is `NotFound`. The same role again writes nothing.
    pub async fn set_role(
        &self,
        store: StoreId,
        user: UserId,
        role: MemberRole,
        event: &AppEvent,
    ) -> Result<Member, StateError> {
        for _ in 0..RETRIES {
            let current = self.get(store, user).await?.ok_or(StateError::NotFound)?;
            if current.value.role == role {
                return Ok(current.value);
            }
            let mut member = current.value.clone();
            member.role = role;
            member.role_since_ms = event.at_ms;
            let writes = vec![
                self.copy(&member, current.cond(), true)?,
                self.copy(&member, Cond::Any, false)?,
                self.event_write(store, event)?,
            ];
            match self.db.write(writes).await {
                Ok(()) => return Ok(member),
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable("the member kept changing".into()))
    }

    /// Takes `user` out of `store`, with `event`, and revokes the keys `revoke` of the store.
    /// Up to 8 keys are revoked in the same write; more in writes of their own right before
    /// it, so that a failure leaves the person in and the removal can be asked for again.
    /// Someone not in the app is `NotFound`.
    pub async fn remove(
        &self,
        store: StoreId,
        user: UserId,
        event: &AppEvent,
        revoke: &[Uuid],
        now: i64,
    ) -> Result<Member, StateError> {
        self.remove_with(store, user, event, revoke, now, None)
            .await
    }

    /// Drops membership during an account removal, conditional on the user as read.
    pub(crate) async fn remove_for(
        &self,
        store: StoreId,
        person: &Versioned<User>,
        event: &AppEvent,
        now: i64,
    ) -> Result<Member, StateError> {
        let user = person.value.id;
        let check = Write::check(keys::user(user), ONE, person.cond());
        self.remove_with(store, user, event, &[], now, Some(check))
            .await
    }

    async fn remove_with(
        &self,
        store: StoreId,
        user: UserId,
        event: &AppEvent,
        revoke: &[Uuid],
        now: i64,
        check: Option<Write>,
    ) -> Result<Member, StateError> {
        let api_keys = ApiKeys::new(self.db.clone(), self.keys.clone());
        let together = revoke.len() <= REVOKED_IN_ONE_WRITE;
        if !together {
            self.get(store, user).await?.ok_or(StateError::NotFound)?;
            for key in revoke {
                match api_keys.revoke(store, *key, now).await {
                    Ok(_) | Err(StateError::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        for _ in 0..RETRIES {
            let current = self.get(store, user).await?.ok_or(StateError::NotFound)?;
            let mut writes = vec![
                Write::delete(keys::store_members(store), user.to_string(), current.cond()),
                Write::delete(keys::user_apps(user), store.to_string(), Cond::Any),
                self.event_write(store, event)?,
            ];
            writes.extend(check.clone());
            if together {
                for key in revoke {
                    writes.extend(api_keys.revoke_writes(store, *key, now).await?);
                }
            }
            match self.db.write(writes).await {
                Ok(()) => return Ok(current.value),
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable("the member kept changing".into()))
    }

    /// The put of one copy of `member`: the app's (`store-members`) or the person's
    /// (`user-apps`).
    fn copy(&self, member: &Member, cond: Cond, app_copy: bool) -> Result<Write, StateError> {
        let (pk, sk) = if app_copy {
            (
                keys::store_members(member.store_id),
                member.user_id.to_string(),
            )
        } else {
            (keys::user_apps(member.user_id), member.store_id.to_string())
        };
        put(None, pk, sk, member, None, cond, None)
    }
}
