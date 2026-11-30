// SPDX-License-Identifier: AGPL-3.0-only
//! Removing a person. One function does it, whoever asks: an admin on the Users page, the
//! identity provider's event sync, the offboarding command, or the person deleting their
//! own account.

use std::sync::Arc;

use knoggin_core::UserId;

use crate::db::{StateDb, StateError};
use crate::leases::Leases;
use crate::record::{DeletedBy, LeaseState, ParkReason, Slot, StoreRecord, User, Versioned};
use crate::seal::FieldKeys;
use crate::sessions::Sessions;
use crate::stores::Stores;
use crate::users::Users;

/// The typed handles a removal works with.
#[derive(Debug, Clone)]
pub struct Removal {
    users: Users,
    stores: Stores,
    sessions: Sessions,
    leases: Leases,
}

impl Removal {
    /// Over `db`, sealing with `keys`.
    pub fn new(db: Arc<dyn StateDb>, keys: Arc<FieldKeys>) -> Self {
        Self {
            users: Users::new(db.clone(), keys.clone()),
            stores: Stores::new(db.clone(), keys.clone()),
            sessions: Sessions::new(db.clone(), keys),
            leases: Leases::new(db),
        }
    }
}

/// Hands the person's shared apps on to someone who stays, and takes the person out of the
/// apps others share with them. Returns the stores still under the person. No store has
/// other people yet, so there is nobody to hand an app to: every store stays, and is
/// marked deleted with its owner. It can run again after a failure and then does only what
/// is left.
pub async fn hand_over_shared_apps(
    state: &Removal,
    user: UserId,
) -> Result<Vec<Versioned<StoreRecord>>, StateError> {
    state.stores.list(user).await
}

/// Removes `user`: hands their shared apps on, marks them and their stores deleted, ends
/// their sessions (all but `keep`, the session of a person deleting their own account) and
/// asks their containers to park. Returns the deletion time; an earlier mark keeps its
/// time. When the hand-over fails, the person is still marked and signed out, but no store
/// is marked, and the hand-over's error is returned last: a store marked deleted is erased
/// on its own schedule, so a shared app marked now and handed on by a retry would be lost.
pub async fn remove_user(
    state: &Removal,
    user: UserId,
    by: DeletedBy,
    keep: Option<&[u8; 32]>,
    now: i64,
) -> Result<i64, StateError> {
    let handed = hand_over_shared_apps(state, user).await;
    let (at, _) = state
        .users
        .update(user, |u: &mut User| {
            let at = *u.deleted_at_ms.get_or_insert(now);
            if by == DeletedBy::Admin || u.deleted_by.is_none() {
                u.deleted_by = Some(by);
            }
            Ok::<_, StateError>(at)
        })
        .await?;
    // The user's own container parks, and every container that serves or still holds a
    // store marked with this deletion, also one marked by an earlier try that failed
    // part-way (a park request is kept once recorded, so asking again is harmless).
    // Nothing else: a shared app of someone else's that the user only used keeps its
    // container.
    let mut park = vec![Slot::User(user)];
    let handed = match handed {
        Ok(stores) => {
            for store in stores {
                let mut record = store.value;
                if record.deleted_at_ms.is_none() {
                    record = state.stores.mark_deleted(user, record.id, at).await?.value;
                }
                if record.deleted_at_ms == Some(at) {
                    for slot in serving_slots(&state.leases, &record).await? {
                        if !park.contains(&slot) {
                            park.push(slot);
                        }
                    }
                }
            }
            Ok(at)
        }
        Err(e) => Err(e),
    };
    state.sessions.delete_all(user, keep).await?;
    for slot in park {
        request_deleted_park(&state.leases, slot, now).await?;
    }
    handed
}

/// The slots whose containers may hold a store's key: its own container if it has one,
/// and the holder's when that differs and its lease is still the one that opened the
/// store (a store in the middle of a slot change).
pub async fn serving_slots(leases: &Leases, record: &StoreRecord) -> Result<Vec<Slot>, StateError> {
    let mut slots = Vec::new();
    if let slot @ Slot::Store(_) = record.slot() {
        slots.push(slot);
    }
    if let Some(holder) = record.holder
        && holder.slot != record.slot()
        && !slots.contains(&holder.slot)
        && let Some(lease) = leases.get(holder.slot).await?
        && lease.value.state != LeaseState::Parked
        && lease.value.generation == holder.generation
    {
        slots.push(holder.slot);
    }
    Ok(slots)
}

/// Records a park request `deleted` on a slot's lease that is not parked. The reconcile
/// loop delivers it within 30 seconds.
pub async fn request_deleted_park(leases: &Leases, slot: Slot, now: i64) -> Result<(), StateError> {
    if let Some(lease) = leases.get(slot).await?
        && lease.value.state != LeaseState::Parked
    {
        let mut value = lease.value.clone();
        if value.request_park(ParkReason::Deleted, now) {
            // A conflict means the lease moved on; the reconcile loop parks it then.
            let _ = leases.put(slot, &value, lease.cond()).await;
        }
    }
    Ok(())
}
