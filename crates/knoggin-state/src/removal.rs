// SPDX-License-Identifier: AGPL-3.0-only
//! Removing a person. One function does it, whoever asks: an admin on the Users page, the
//! identity provider's event sync, the offboarding command, or the person deleting their
//! own account.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use knoggin_core::{Sensitive, StoreId, UserId};
use uuid::Uuid;

use crate::db::{StateDb, StateError, Write};
use crate::keys::{self, ONE};
use crate::leases::Leases;
use crate::members::{Members, audit};
use crate::record::{
    AppAction, AppEvent, DeletedBy, LeaseState, Member, MemberRole, ParkReason, Slot, StoreKind,
    StoreRecord, User, Versioned,
};
use crate::seal::FieldKeys;
use crate::sessions::Sessions;
use crate::stores::{MAX_APP_NAME_CHARS, Stores};
use crate::typed::RETRIES;
use crate::users::Users;

/// The typed handles a removal works with.
#[derive(Debug, Clone)]
pub struct Removal {
    users: Users,
    stores: Stores,
    sessions: Sessions,
    leases: Leases,
    members: Members,
    /// `limits.shared_apps_per_user`: a takeover skips someone who owns twice as many.
    shared_apps_per_user: u32,
}

impl Removal {
    /// Over `db`, sealing with `keys`, with the server's `limits.shared_apps_per_user`.
    pub fn new(db: Arc<dyn StateDb>, keys: Arc<FieldKeys>, shared_apps_per_user: u32) -> Self {
        Self {
            users: Users::new(db.clone(), keys.clone()),
            stores: Stores::new(db.clone(), keys.clone()),
            sessions: Sessions::new(db.clone(), keys.clone()),
            members: Members::new(db.clone(), keys),
            leases: Leases::new(db),
            shared_apps_per_user,
        }
    }
}

/// An entry of the app's changes that the system makes: `actor` is the person who left by
/// deleting their own account, else nobody.
fn system_event(
    action: AppAction,
    actor: Option<UserId>,
    subject: UserId,
    detail: Option<String>,
    now: i64,
) -> AppEvent {
    AppEvent {
        id: Uuid::now_v7(),
        at_ms: now,
        actor,
        actor_key: None,
        as_server_admin: false,
        action,
        subject: Some(subject),
        detail: detail.map(Sensitive::new),
    }
}

/// Takes `user` out of every shared app they are in (`member_left` when they delete their
/// own account, else `member_removed` by nobody), then hands each shared app they own to
/// an eligible successor; an app with nobody to take it stays, to be marked deleted
/// with its owner. Returns the stores still under the person. It can run again after a
/// failure and then does only what is left; it stops at the first error.
pub async fn leave_shared_apps(
    state: &Removal,
    owner: &Versioned<User>,
    by: DeletedBy,
    now: i64,
) -> Result<Vec<Versioned<StoreRecord>>, StateError> {
    drop_memberships(state, owner, by, now).await?;
    let user = owner.value.id;
    for store in state.stores.list(user).await? {
        if store.value.shared && store.value.deleted_at_ms.is_none() {
            hand_on(state, owner, &store.value, now).await?;
        }
    }
    state.stores.list(user).await
}

/// Drops all memberships for the user as read. Undo must finish this before clearing
/// a removal mark, even if an earlier pass failed.
pub async fn drop_memberships(
    state: &Removal,
    person: &Versioned<User>,
    by: DeletedBy,
    now: i64,
) -> Result<(), StateError> {
    let user = person.value.id;
    let (action, actor) = match by {
        DeletedBy::Owner => (AppAction::MemberLeft, Some(user)),
        DeletedBy::Admin => (AppAction::MemberRemoved, None),
    };
    for app in state.members.apps_of(user).await? {
        let store = app.value.store_id;
        let event = system_event(action, actor, user, None, now);
        match state.members.remove_for(store, person, &event, now).await {
            Ok(_) => audit(store, &event),
            Err(StateError::NotFound) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Hands the shared app `store` to its successor, if it has one: event `owner_changed` by
/// nobody, and its container is asked to park once, so that it is charged to the new
/// owner from its next claim. On a name the successor has already, the app gets " (2)",
/// " (3)" and so on.
async fn hand_on(
    state: &Removal,
    owner: &Versioned<User>,
    store: &StoreRecord,
    now: i64,
) -> Result<(), StateError> {
    let (from, id) = (store.user_id, store.id);
    for _ in 0..RETRIES {
        let Some(current) = state.stores.get_of(from, id).await? else {
            // Handed on meanwhile.
            return Ok(());
        };
        if !current.value.shared || current.value.deleted_at_ms.is_some() {
            return Ok(());
        }
        let Some((member, to, name)) = successor(state, &current.value, &HashMap::new()).await?
        else {
            return Ok(());
        };
        let detail = serde_json::json!({ "from": from, "to": to.value.id }).to_string();
        let event = system_event(
            AppAction::OwnerChanged,
            None,
            to.value.id,
            Some(detail),
            now,
        );
        match state
            .stores
            .transfer(
                &current,
                owner,
                &member,
                &to,
                state.takeover_limit(),
                name,
                None,
                false,
                &event,
            )
            .await
        {
            Ok(_) => {
                audit(id, &event);
                return Ok(());
            }
            // Something changed, or the name was taken meanwhile: decide again.
            Err(StateError::Conflict | StateError::AlreadyExists | StateError::LimitReached) => {}
            Err(e) => return Err(e),
        }
    }
    Err(StateError::Unavailable("the app kept changing".into()))
}

/// Who takes over `store` from its owner: the app admin who has had that role longest,
/// else the editor who has, never a viewer; skipping anyone marked deleted and anyone who
/// owns twice `limits.shared_apps_per_user` shared apps already. With them, their user
/// record as read (the transfer checks it) and the app's name among their apps.
async fn successor(
    state: &Removal,
    store: &StoreRecord,
    earlier_transfers: &HashMap<UserId, u64>,
) -> Result<Option<(Versioned<Member>, Versioned<User>, Sensitive<String>)>, StateError> {
    let mut people = state.members.list(store.id).await?;
    people.retain(|m| m.value.role != MemberRole::Viewer);
    people.sort_by_key(|m| {
        (
            Reverse(m.value.role),
            m.value.role_since_ms,
            m.value.user_id,
        )
    });
    let most = state.takeover_limit();
    for member in people {
        let Some(user) = state.users.get(member.value.user_id).await? else {
            continue;
        };
        if user.value.deleted_at_ms.is_some() {
            continue;
        }
        let theirs = state.stores.list(user.value.id).await?;
        let owned = theirs.iter().filter(|s| s.value.shared).count() as u64;
        if owned
            + earlier_transfers
                .get(&user.value.id)
                .copied()
                .unwrap_or_default()
            >= most
        {
            continue;
        }
        let name = free_name(&theirs, store.name.expose());
        return Ok(Some((member, user, Sensitive::new(name))));
    }
    Ok(None)
}

impl Removal {
    /// Previews the hand-overs of a removal, in the same order and with the same
    /// eligibility rules. The actual removal checks again against current state.
    pub async fn preview_shared_apps(
        &self,
        owner: UserId,
    ) -> Result<Vec<(StoreRecord, Option<User>)>, StateError> {
        let mut earlier_transfers = HashMap::new();
        let mut apps = Vec::new();
        for store in self.stores.list(owner).await?.into_iter().map(|s| s.value) {
            if !store.shared {
                continue;
            }
            let mut next = None;
            if store.deleted_at_ms.is_none()
                && let Some((_, user, _)) = successor(self, &store, &earlier_transfers).await?
            {
                *earlier_transfers.entry(user.value.id).or_default() += 1;
                next = Some(user.value);
            }
            apps.push((store, next));
        }
        Ok(apps)
    }

    fn takeover_limit(&self) -> u64 {
        2 * u64::from(self.shared_apps_per_user)
    }
}

/// `name`, or the first of "name (2)", "name (3)" and so on that none of `stores` has,
/// ignoring case as names do.
pub fn free_name(stores: &[Versioned<StoreRecord>], name: &str) -> String {
    let taken = |n: &str| {
        stores
            .iter()
            .any(|s| s.value.name.expose().to_lowercase() == n.to_lowercase())
    };
    let mut candidate = name.to_owned();
    let mut n = 2;
    while taken(&candidate) {
        let suffix = format!(" ({n})");
        let stem: String = name
            .chars()
            .take(MAX_APP_NAME_CHARS - suffix.len())
            .collect();
        candidate = format!("{}{suffix}", stem.trim_end());
        n += 1;
    }
    candidate
}

/// Finishes a hand-over that a removal left undone: when the shared app `store` has no
/// deletion mark but its owner is marked deleted, hands it (and the owner's other shared
/// apps) on and marks what stays with its owner, as the removal would have. Run by the
/// credential check of a key, by a person's request to the app, and by the reconcile
/// loop. Returns whether it had anything to do.
pub async fn repair(state: &Removal, store: &StoreRecord, now: i64) -> Result<bool, StateError> {
    if !store.shared || store.deleted_at_ms.is_some() || store.kind != StoreKind::App {
        return Ok(false);
    }
    let Some(owner) = state.users.get(store.user_id).await? else {
        return Ok(false);
    };
    let (Some(at), Some(by)) = (owner.value.deleted_at_ms, owner.value.deleted_by) else {
        return Ok(false);
    };
    let left = leave_shared_apps(state, &owner, by, now).await?;
    let mut park = Vec::new();
    // Each mark checks that the owner is still as read: an undo of the removal meanwhile
    // makes it fail, instead of marking a live person's stores.
    mark_stores(state, &owner, left, at, &mut park).await?;
    park_marked_stores(state, &owner, park, now).await?;
    Ok(true)
}

/// What [`repair_all`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Repaired {
    /// Removed people whose shared apps were handed on or marked.
    pub people: usize,
    /// Removed people whose repair failed; each is logged, and the next pass tries again.
    pub failed: usize,
}

/// [`repair`] for every removed person who still owns a shared app with no deletion mark:
/// one pass over the users. A person whose repair fails is logged and passed over, so that
/// one stuck removal does not hold up the others.
// ponytail: reads every user record; an index of removed users if a server ever has
// hundreds of thousands of them.
pub async fn repair_all(state: &Removal, now: i64) -> Result<Repaired, StateError> {
    let mut done = Repaired::default();
    let mut after = None;
    loop {
        let page = state.users.list(crate::typed::PAGE, after).await?;
        let Some(last) = page.last() else {
            return Ok(done);
        };
        after = Some(last.value.id);
        for user in page.iter().filter(|u| u.value.deleted_at_ms.is_some()) {
            match repair_one(state, user, now).await {
                Ok(true) => done.people += 1,
                Ok(false) => {}
                Err(e) => {
                    done.failed += 1;
                    tracing::warn!(
                        kind = "hand_over_failed",
                        user_id = %user.value.id,
                        error = %e,
                        "a removed person's shared apps were not handed on"
                    );
                }
            }
        }
    }
}

/// Repairs the first app that needs it, or finishes a membership-only removal.
async fn repair_one(state: &Removal, user: &Versioned<User>, now: i64) -> Result<bool, StateError> {
    for store in state.stores.list(user.value.id).await? {
        if repair(state, &store.value, now).await? {
            return Ok(true);
        }
    }
    if let Some(by) = user.value.deleted_by {
        drop_memberships(state, user, by, now).await?;
    }
    Ok(false)
}

/// Marks every store in `stores` deleted at `at`, keeping an earlier mark, and adds to
/// `park` the stores marked with this deletion. Each mark is written only while the
/// user record is still as read.
async fn mark_stores(
    state: &Removal,
    owner: &Versioned<User>,
    stores: Vec<Versioned<StoreRecord>>,
    at: i64,
    park: &mut Vec<StoreRecord>,
) -> Result<(), StateError> {
    let user = owner.value.id;
    let still = |_: &Versioned<StoreRecord>, _: &StoreRecord| {
        Ok(vec![Write::check(keys::user(user), ONE, owner.cond())])
    };
    for store in stores {
        let mut record = store.value;
        if record.deleted_at_ms.is_none() {
            record = state
                .stores
                .mark_deleted_with(user, record.id, at, still)
                .await?
                .value;
        }
        if record.deleted_at_ms == Some(at) {
            park.push(record);
        }
    }
    Ok(())
}

/// Removes `user`: hands their shared apps on, marks them and their stores deleted, ends
/// their sessions (all but `keep`, the session of a person deleting their own account) and
/// asks their containers to park. Returns the deletion time; an earlier mark keeps its
/// time. When the hand-over fails, the person is still marked and signed out, but no store
/// is marked, and the hand-over's error is returned last: a store marked deleted is erased
/// on its own schedule, so a shared app marked now and handed on by a retry would be lost.
/// When marking a store fails, the person is still signed out and their containers asked
/// to park, and that error is returned last. A removal that failed part-way is finished by
/// calling this again; on a removal that is complete it writes nothing.
pub async fn remove_user(
    state: &Removal,
    user: UserId,
    by: DeletedBy,
    keep: Option<&[u8; 32]>,
    now: i64,
) -> Result<i64, StateError> {
    let handed = match state.users.get(user).await {
        Ok(Some(before)) => {
            leave_shared_apps(state, &before, before.value.deleted_by.unwrap_or(by), now).await
        }
        Ok(None) => return Err(StateError::NotFound),
        Err(e) => Err(e),
    };
    let (at, owner) = match state
        .users
        .update(user, |u: &mut User| {
            match u.deleted_at_ms {
                // Marked already as this removal would mark them: nothing to write.
                Some(at) if u.deleted_by == Some(by) || u.deleted_by == Some(DeletedBy::Admin) => {
                    Err(Mark::Already(at))
                }
                _ => {
                    let at = *u.deleted_at_ms.get_or_insert(now);
                    if by == DeletedBy::Admin || u.deleted_by.is_none() {
                        u.deleted_by = Some(by);
                    }
                    Ok(at)
                }
            }
        })
        .await
    {
        Ok(marked) => marked,
        Err(Mark::Already(at)) => {
            let owner = state.users.get(user).await?.ok_or(StateError::NotFound)?;
            if owner.value.deleted_at_ms != Some(at) {
                return Err(StateError::Conflict);
            }
            (at, owner)
        }
        Err(Mark::Failed(e)) => return Err(e),
    };
    // The user's own container parks, and every container that serves or still holds a
    // store marked with this deletion, also one marked by an earlier try that failed
    // part-way (a park request is kept once recorded, so asking again is harmless).
    // Nothing else: a shared app of someone else's that the user only used keeps its
    // container.
    let mut park = Vec::new();
    // Catch memberships and apps that came in before the mark but after the first sweep.
    // Once marked, no new membership or ownership can commit for this user.
    let marked = match handed {
        Ok(_) => match leave_shared_apps(state, &owner, owner.value.deleted_by.unwrap_or(by), now)
            .await
        {
            Ok(stores) => mark_stores(state, &owner, stores, at, &mut park)
                .await
                .map(|()| at),
            Err(e) => Err(e),
        },
        Err(e) => {
            let _ =
                drop_memberships(state, &owner, owner.value.deleted_by.unwrap_or(by), now).await;
            Err(e)
        }
    };
    state.sessions.delete_all(user, keep).await?;
    park_removed(state, &owner, Slot::User(user), None, now).await?;
    park_marked_stores(state, &owner, park, now).await?;
    marked
}

async fn park_marked_stores(
    state: &Removal,
    owner: &Versioned<User>,
    stores: Vec<StoreRecord>,
    now: i64,
) -> Result<(), StateError> {
    for store in stores {
        for slot in serving_slots(&state.leases, &store).await? {
            park_removed(state, owner, slot, Some(store.id), now).await?;
        }
    }
    Ok(())
}

/// Check the removal and, for an app or old holder, what the current lease serves in
/// the same write as the park. Undo can land after the store was marked.
async fn park_removed(
    state: &Removal,
    owner: &Versioned<User>,
    slot: Slot,
    store: Option<StoreId>,
    now: i64,
) -> Result<(), StateError> {
    let user = owner.value.id;
    request_park_with(
        &state.leases,
        slot,
        ParkReason::Deleted,
        now,
        |generation| async move {
            if !state
                .users
                .get(user)
                .await?
                .is_some_and(|current| current.version == owner.version)
            {
                return Ok(None);
            }
            let mut checks = vec![Write::check(keys::user(user), ONE, owner.cond())];
            if let Some(id) = store {
                let Some((store, index)) = state.stores.get_with_index(id).await? else {
                    return Ok(None);
                };
                let serves = store.value.slot() == slot
                    || store
                        .value
                        .holder
                        .is_some_and(|h| h.slot == slot && h.generation == generation);
                if (store.value.user_id, store.value.deleted_at_ms)
                    != (user, owner.value.deleted_at_ms)
                    || !serves
                {
                    return Ok(None);
                }
                checks.push(Write::check(keys::store(id), ONE, index.cond()));
                checks.push(Write::check(
                    keys::user_stores(user),
                    id.to_string(),
                    store.cond(),
                ));
            }
            Ok(Some(checks))
        },
    )
    .await
}

/// Why the user's mark was not written.
enum Mark {
    /// It is there already, with this time.
    Already(i64),
    Failed(StateError),
}

impl From<StateError> for Mark {
    fn from(e: StateError) -> Self {
        Self::Failed(e)
    }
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

/// Records a park request for `reason` on a slot's lease that is not parked. The reconcile
/// loop delivers it within 30 seconds.
pub async fn request_park(
    leases: &Leases,
    slot: Slot,
    reason: ParkReason,
    now: i64,
) -> Result<(), StateError> {
    request_park_with(leases, slot, reason, now, |_| async {
        Ok(Some(Vec::new()))
    })
    .await
}

async fn request_park_with<F>(
    leases: &Leases,
    slot: Slot,
    reason: ParkReason,
    now: i64,
    checks: impl Fn(u64) -> F,
) -> Result<(), StateError>
where
    F: Future<Output = Result<Option<Vec<Write>>, StateError>>,
{
    for _ in 0..RETRIES {
        let Some(lease) = leases.get(slot).await? else {
            return Ok(());
        };
        if lease.value.state == LeaseState::Parked {
            return Ok(());
        }
        let mut value = lease.value.clone();
        if !value.request_park(reason, now) {
            return Ok(());
        }
        let Some(checks) = checks(value.generation).await? else {
            return Ok(());
        };
        match leases.put_with(slot, &value, lease.cond(), checks).await {
            Ok(()) => return Ok(()),
            Err(StateError::Conflict) => {}
            Err(e) => return Err(e),
        }
    }
    Err(StateError::Unavailable("the lease kept changing".into()))
}
