// SPDX-License-Identifier: AGPL-3.0-only
//! Every key layout of the state database. No code outside this crate builds a key.

use std::fmt::Display;

use crate::seal::{FieldKeys, hex};

/// The sort key of a partition with one item.
pub(crate) const ONE: &str = "-";
/// Sort key beside the store's ID index, for its current writer's upload receipts.
pub(crate) const SNAPSHOT_GRANTS: &str = "snapshot-grants";
/// Sort key beside the user record, versioned with growth under their storage allowance.
pub(crate) const OWNER_ALLOWANCE: &str = "storage-allowance";

pub(crate) fn user(id: impl Display) -> String {
    format!("user#{id}")
}
pub(crate) const USERS: &str = "users";
pub(crate) fn sub(hash: &str) -> String {
    format!("sub#{hash}")
}
/// `user-emails#<hash>` / `<user id>`: the email index, one item per user whose verified
/// email has that hash.
pub(crate) fn user_emails(hash: &str) -> String {
    format!("user-emails#{hash}")
}
pub(crate) fn user_stores(user: impl Display) -> String {
    format!("user-stores#{user}")
}
pub(crate) const STORE_PREFIX: &str = "store#";
pub(crate) fn store(id: impl Display) -> String {
    format!("{STORE_PREFIX}{id}")
}
pub(crate) fn user_store_names(user: impl Display) -> String {
    format!("user-store-names#{user}")
}
pub(crate) fn key(hash: &str) -> String {
    format!("key#{hash}")
}
pub(crate) fn store_keys(store: impl Display) -> String {
    format!("store-keys#{store}")
}
/// `store-members#<store id>` / `<user id>`: the people in a shared app.
pub(crate) fn store_members(store: impl Display) -> String {
    format!("store-members#{store}")
}
/// `user-apps#<user id>` / `<store id>`: the shared apps a person is in.
pub(crate) fn user_apps(user: impl Display) -> String {
    format!("user-apps#{user}")
}
/// `store-events#<store id>` / `<event id>`: "Changes to this app".
pub(crate) fn store_events(store: impl Display) -> String {
    format!("store-events#{store}")
}
/// `snapshots#<store id>` / `<snapshot name>`: a snapshot's own name and note.
pub(crate) fn snapshot_texts(store: impl Display) -> String {
    format!("snapshots#{store}")
}
pub(crate) fn snapshot_sets(scope: impl Display) -> String {
    format!("snapshot-sets#{scope}")
}
pub(crate) fn set_failures(scope: impl Display) -> String {
    format!("set-failures#{scope}")
}
pub(crate) fn scope_restores(scope: impl Display) -> String {
    format!("restores#{scope}")
}
pub(crate) fn restore_picks(restore: impl Display) -> String {
    format!("restore-picks#{restore}")
}
pub(crate) fn session(hash: &str) -> String {
    format!("session#{hash}")
}
pub(crate) fn user_sessions(user: impl Display) -> String {
    format!("user-sessions#{user}")
}
/// `lease#user:<id>` or `lease#store:<id>`.
pub(crate) fn lease(slot: crate::record::Slot) -> String {
    format!("lease#{slot}")
}
pub(crate) const ACTIVE_LEASES: &str = "active-leases";
pub(crate) const CONTAINERS: &str = "containers";
pub(crate) const SYSTEM_JOBS: &str = "system-jobs";
pub(crate) const LEADER: (&str, &str) = ("leader", "reconcile");
pub(crate) const META: &str = "meta";
pub(crate) const ROLLOUT: &str = "rollout";
pub(crate) const FIELD_KEY: &str = "field-key";
pub(crate) const SCHEMA: &str = "schema";
pub(crate) const PROVIDER_EVENTS: &str = "provider-events";
pub(crate) const ROTATION: &str = "rotation";

/// Hex HMAC of issuer, a newline and subject: the hash in `sub#<hash>`.
pub(crate) fn sub_hash(keys: &FieldKeys, issuer: &str, subject: &str) -> String {
    keys.index_hmac(format!("{issuer}\n{subject}").as_bytes())
}

/// Hex HMAC of the lower-cased email: the hash in `user-emails#<hash>`.
pub(crate) fn email_hash(keys: &FieldKeys, email: &str) -> String {
    keys.index_hmac(email.to_lowercase().as_bytes())
}

/// Hex HMAC of the lower-cased name: the sort key of a store name item.
pub(crate) fn name_hash(keys: &FieldKeys, name: &str) -> String {
    keys.index_hmac(name.to_lowercase().as_bytes())
}

/// Hex SHA-256 of a key or a cookie value, as the key of its record.
pub(crate) fn secret_hash(hash: &[u8; 32]) -> String {
    hex(hash)
}
