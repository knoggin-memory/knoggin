// SPDX-License-Identifier: AGPL-3.0-only
//! The walk of a key rotation. Every item is written again, so that the backend seals it
//! under the current item key; every sealed field is sealed again under the new field key;
//! the index items whose names are HMACs under the field key move to their new names; and
//! every session ends. A dry pass reads everything and plans every write before the first
//! one is sent, so an item of a kind the walk does not know, one that opens under no key,
//! or a database without its schema record stops it with nothing written. A walk that
//! stopped part-way is run again.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::db::{Cond, Item, StateDb, StateError, Write};
use crate::keys::{self, ONE};
use crate::record::{ApiKey, AppEvent, Record, SnapshotText, StoreKey, StoreRecord, User};
use crate::seal::FieldKeys;
use crate::snapshots::SnapshotSet;
use crate::typed::PAGE;

/// What the walk did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    /// Items written again under the new keys.
    pub items_resealed: usize,
    /// Sessions ended.
    pub sessions_ended: usize,
    /// Index items under a name that no record claims, deleted.
    pub unclaimed_removed: usize,
}

/// What the walk does with the items of one kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// Write the same document again; the backend seals it under the current item key.
    Rewrite,
    /// Open each of these fields with the new field key, else the old one, seal it with the
    /// new one, and write the document.
    Reseal(&'static [&'static str]),
    /// An index item named by an HMAC under the field key: it moves to its new name while
    /// the record that names it is walked.
    Rename,
    /// Deleted. Everyone signs in again.
    Drop,
    /// Left for the end of the rotation.
    Last,
}

/// Items whose partition is `kind` (the partition key up to `#`, or all of it) and, when
/// `sk` is given, whose sort key is that.
struct Row {
    kind: &'static str,
    sk: Option<&'static str>,
    /// The record type the items hold, or `{}` for an item with an empty document.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the test of the table reads it")
    )]
    holds: &'static str,
    action: Action,
}

const fn row(kind: &'static str, holds: &'static str, action: Action) -> Row {
    Row {
        kind,
        sk: None,
        holds,
        action,
    }
}

const fn at(kind: &'static str, sk: &'static str, holds: &'static str, action: Action) -> Row {
    Row {
        kind,
        sk: Some(sk),
        holds,
        action,
    }
}

const fn meta(sk: &'static str, holds: &'static str, action: Action) -> Row {
    at(keys::META, sk, holds, action)
}

/// Every kind of item. A record type added later gets its row here; the dry pass refuses
/// any item without one.
const TABLE: &[Row] = &[
    at("user", ONE, "User", Action::Reseal(User::SEALED)),
    at("user", keys::OWNER_ALLOWANCE, "{}", Action::Rewrite),
    row("users", "{}", Action::Rewrite),
    row("sub", "UserRef", Action::Rename),
    row("user-emails", "UserRef", Action::Rename),
    row(
        "user-stores",
        "StoreRecord",
        Action::Reseal(StoreRecord::SEALED),
    ),
    at("store", ONE, "UserRef", Action::Rewrite),
    at(
        "store",
        keys::SNAPSHOT_GRANTS,
        "SnapshotGrants",
        Action::Rewrite,
    ),
    row("user-store-names", "StoreRef", Action::Rename),
    row("key", "ApiKey", Action::Reseal(ApiKey::SEALED)),
    row("store-keys", "StoreKey", Action::Reseal(StoreKey::SEALED)),
    row(
        "snapshots",
        "SnapshotText",
        Action::Reseal(SnapshotText::SEALED),
    ),
    at("snapshot-sets", ONE, "SetGate", Action::Rewrite),
    row(
        "snapshot-sets",
        "SnapshotSet",
        Action::Reseal(SnapshotSet::SEALED),
    ),
    row("set-failures", "SetFailure", Action::Rewrite),
    row("restores", "ScopeRestore", Action::Rewrite),
    row("restore-picks", "ScopePick", Action::Rewrite),
    row("store-members", "Member", Action::Rewrite),
    row("user-apps", "Member", Action::Rewrite),
    row("store-events", "AppEvent", Action::Reseal(AppEvent::SEALED)),
    row("session", "Session", Action::Drop),
    row("user-sessions", "SessionIndex", Action::Drop),
    row("lease", "Lease", Action::Rewrite),
    row("active-leases", "{}", Action::Rewrite),
    row("containers", "Container", Action::Rewrite),
    row("leader", "Leader", Action::Drop),
    meta(keys::SYSTEM_JOBS, "SystemJobs", Action::Rewrite),
    meta(keys::ROLLOUT, "Rollout", Action::Rewrite),
    meta(keys::PROVIDER_EVENTS, "ProviderCursor", Action::Rewrite),
    meta(keys::FIELD_KEY, "FieldKeyRecord", Action::Last),
    meta(keys::SCHEMA, "Schema", Action::Last),
    meta(keys::ROTATION, "RotationMarker", Action::Last),
];

fn row_of(item: &Item) -> Option<&'static Row> {
    let kind = item.pk.split_once('#').map_or(item.pk.as_str(), |(k, _)| k);
    TABLE
        .iter()
        .find(|r| r.kind == kind && r.sk.is_none_or(|sk| sk == item.sk))
}

/// The sealed fields of an item that the walk writes again; `None` for one it drops,
/// moves or leaves for the end of the rotation.
pub(crate) fn sealed_fields(item: &Item) -> Option<&'static [&'static str]> {
    match row_of(item)?.action {
        Action::Rewrite => Some(&[]),
        Action::Reseal(fields) => Some(fields),
        Action::Rename | Action::Drop | Action::Last => None,
    }
}

/// Rewrites every item under the current item key and every sealed field under `new`,
/// except the schema record, the field key record and the rotation marker, which the
/// rotation writes last. `db` is open in re-seal mode, so items sealed under the item keys
/// the database vouches for still open. A database without its schema record is refused.
/// Safe to run again after it stopped part-way.
pub async fn run(db: &dyn StateDb, old: &FieldKeys, new: &FieldKeys) -> Result<Report, StateError> {
    // ponytail: the walk holds the whole state database in memory; page it if a deployment
    // ever holds more than a few hundred thousand items.
    let items = scan_all(db).await?;
    let (writes, report) = plan(&items, old, new)?;
    for w in writes {
        db.write(w).await?;
    }
    Ok(report)
}

/// Refuses (`SchemaMissing`) a database that holds items but no live schema record:
/// nothing says which state key it is under, so a key rotation cannot tell which keys to
/// read with. A rotation checks this before it changes anything; the walk checks it again.
pub async fn check_schema(db: &dyn StateDb) -> Result<(), StateError> {
    if db.get(keys::META, keys::SCHEMA).await?.is_none() && !db.scan(None, 1).await?.is_empty() {
        return Err(StateError::SchemaMissing);
    }
    Ok(())
}

async fn scan_all(db: &dyn StateDb) -> Result<Vec<Item>, StateError> {
    let mut out: Vec<Item> = Vec::new();
    loop {
        let after = out.last().map(|i| (i.pk.clone(), i.sk.clone()));
        let page = db
            .scan(after.as_ref().map(|(p, s)| (p.as_str(), s.as_str())), PAGE)
            .await?;
        let done = page.len() < PAGE;
        out.extend(page);
        if done {
            return Ok(out);
        }
    }
}

/// The dry pass: every write of the walk, each group all or nothing, or the reason the walk
/// cannot run.
fn plan(
    items: &[Item],
    old: &FieldKeys,
    new: &FieldKeys,
) -> Result<(Vec<Vec<Write>>, Report), StateError> {
    if !items.is_empty()
        && !items
            .iter()
            .any(|i| i.pk == keys::META && i.sk == keys::SCHEMA)
    {
        return Err(StateError::SchemaMissing);
    }
    let mut writes = Vec::new();
    let mut report = Report::default();
    // Index items that a record names, by either key: they are moved, not left over.
    let mut claimed: HashSet<(String, String)> = HashSet::new();
    let mut index_items = Vec::new();
    for item in items {
        let row = row_of(item).ok_or(StateError::Corrupt(
            "an item of a kind the key rotation does not know",
        ))?;
        let fields = match row.action {
            Action::Last => continue,
            Action::Rename => {
                index_items.push(item);
                continue;
            }
            Action::Drop => {
                if row.kind == "session" {
                    report.sessions_ended += 1;
                }
                writes.push(vec![Write::delete(&item.pk, &item.sk, Cond::Any)]);
                continue;
            }
            Action::Rewrite => &[][..],
            Action::Reseal(fields) => fields,
        };
        let mut doc = item.doc.clone();
        for &field in fields {
            if let Some(Value::String(sealed)) = item.doc.get(field)
                && new.open_field(&item.pk, &item.sk, field, sealed).is_err()
            {
                let plain = old.open_field(&item.pk, &item.sk, field, sealed)?;
                doc[field] = Value::String(new.seal_field(&item.pk, &item.sk, field, &plain)?);
            }
        }
        let mut group = Vec::new();
        match row.kind {
            "user" if item.sk == ONE => {
                let issuer = text(&item.doc, "issuer")?;
                let subject = open_either(item, "subject", old, new)?;
                let was = text(&item.doc, "sub_hash")?.to_owned();
                let now = keys::sub_hash(new, issuer, &subject);
                doc["sub_hash"] = Value::String(now.clone());
                group.push(index_put(
                    keys::sub(&now),
                    ONE,
                    json!({ "user_id": item.doc["id"] }),
                ));
                if was != now {
                    group.push(Write::delete(keys::sub(&was), ONE, Cond::Any));
                }
                claimed.insert((keys::sub(&was), ONE.to_owned()));
                claimed.insert((keys::sub(&now), ONE.to_owned()));
                if let Some(was) = item.doc.get("email_hash").and_then(Value::as_str) {
                    let email = open_either(item, "email", old, new)?;
                    let now = keys::email_hash(new, &email);
                    let user = text(&item.doc, "id")?;
                    doc["email_hash"] = Value::String(now.clone());
                    group.push(index_put(
                        keys::user_emails(&now),
                        user,
                        json!({ "user_id": item.doc["id"] }),
                    ));
                    if was != now {
                        group.push(Write::delete(keys::user_emails(was), user, Cond::Any));
                    }
                    claimed.insert((keys::user_emails(was), user.to_owned()));
                    claimed.insert((keys::user_emails(&now), user.to_owned()));
                }
            }
            "user-stores" => {
                let user = item
                    .pk
                    .strip_prefix("user-stores#")
                    .ok_or(StateError::Corrupt("a store record"))?;
                let name = open_either(item, "name", old, new)?;
                let names = keys::user_store_names(user);
                let (was, now) = (keys::name_hash(old, &name), keys::name_hash(new, &name));
                group.push(index_put(
                    names.clone(),
                    &now,
                    json!({ "store_id": item.doc["id"] }),
                ));
                if was != now {
                    group.push(Write::delete(&names, &was, Cond::Any));
                }
                claimed.insert((names.clone(), was));
                claimed.insert((names, now));
            }
            _ => {}
        }
        group.insert(
            0,
            Write::put(
                Item::new(&item.pk, &item.sk, doc).expiring(item.expires_ms),
                Cond::Version(item.version),
            ),
        );
        report.items_resealed += group
            .iter()
            .filter(|w| matches!(w, Write::Put { .. }))
            .count();
        writes.push(group);
    }
    for item in index_items {
        if !claimed.contains(&(item.pk.clone(), item.sk.clone())) {
            report.unclaimed_removed += 1;
            writes.push(vec![Write::delete(&item.pk, &item.sk, Cond::Any)]);
        }
    }
    Ok((writes, report))
}

/// The index item at its new name. Written whatever is there: a run that stopped may have
/// written it already.
fn index_put(pk: String, sk: &str, doc: Value) -> Write {
    Write::put(Item::new(pk, sk, doc), Cond::Any)
}

fn text<'a>(doc: &'a Value, field: &str) -> Result<&'a str, StateError> {
    doc.get(field)
        .and_then(Value::as_str)
        .ok_or(StateError::Corrupt("a record"))
}

/// A sealed field of `item`, opened with the new field key, else the old one.
fn open_either(
    item: &Item,
    field: &str,
    old: &FieldKeys,
    new: &FieldKeys,
) -> Result<String, StateError> {
    let sealed = text(&item.doc, field)?;
    new.open_field(&item.pk, &item.sk, field, sealed)
        .or_else(|_| old.open_field(&item.pk, &item.sk, field, sealed))
}

#[cfg(test)]
mod tests {
    use knoggin_crypto::DataKey;

    use super::*;

    /// Each record type that `impl Record for` names in the record sources has a row.
    #[test]
    fn every_record_type_is_walked() {
        let mut found = 0;
        for source in [
            include_str!("record.rs"),
            include_str!("meta.rs"),
            include_str!("snapshots.rs"),
        ] {
            for line in source.lines() {
                let Some(rest) = line.trim().strip_prefix("impl Record for ") else {
                    continue;
                };
                let name = rest.split([' ', '{']).next().unwrap_or_default();
                found += 1;
                assert!(
                    TABLE.iter().any(|r| r.holds == name),
                    "{name} has no row in the walk's table"
                );
            }
        }
        // A change of the source's form must not leave this test checking nothing.
        assert!(found >= 15, "found {found}");
    }

    /// An empty database walks; one that holds anything but not its schema record does
    /// not, whatever it holds.
    #[test]
    fn the_walk_refuses_a_database_without_its_schema_record() {
        let (old, new) = (
            FieldKeys::new(&DataKey::from_bytes([1; 32])),
            FieldKeys::new(&DataKey::from_bytes([2; 32])),
        );
        let (writes, report) = plan(&[], &old, &new).unwrap();
        assert!(writes.is_empty());
        assert_eq!(report, Report::default());
        let users = Item::new("users", "1", json!({}));
        assert!(matches!(
            plan(std::slice::from_ref(&users), &old, &new),
            Err(StateError::SchemaMissing)
        ));
        let schema = Item::new("meta", "schema", json!({ "version": 1 }));
        assert!(plan(&[schema, users], &old, &new).is_ok());
    }

    #[test]
    fn each_item_finds_its_row_by_partition_and_sort_key() {
        let at = |pk: &str, sk: &str| row_of(&Item::new(pk, sk, json!({}))).map(|r| r.holds);
        assert_eq!(at("user#1", "-"), Some("User"));
        assert_eq!(at("user#1", keys::OWNER_ALLOWANCE), Some("{}"));
        assert_eq!(at("users", "1"), Some("{}"));
        assert_eq!(at("user-stores#1", "2"), Some("StoreRecord"));
        assert_eq!(
            at("snapshots#1", "0000000001-0000000002"),
            Some("SnapshotText")
        );
        assert_eq!(at("store#1", ONE), Some("UserRef"));
        assert_eq!(at("store#1", keys::SNAPSHOT_GRANTS), Some("SnapshotGrants"));
        assert_eq!(at("store#1", "unknown"), None);
        assert_eq!(at("snapshot-sets#server", "3"), Some("SnapshotSet"));
        assert_eq!(at("snapshot-sets#server", "-"), Some("SetGate"));
        assert_eq!(at("set-failures#server", "3/2/1"), Some("SetFailure"));
        assert_eq!(at("restores#server", "3"), Some("ScopeRestore"));
        assert_eq!(at("restore-picks#3", "1"), Some("ScopePick"));
        assert_eq!(at("user-store-names#1", "ab"), Some("StoreRef"));
        assert_eq!(at("user-emails#ab", "1"), Some("UserRef"));
        assert_eq!(at("store-members#1", "2"), Some("Member"));
        assert_eq!(at("user-apps#2", "1"), Some("Member"));
        assert_eq!(at("store-events#1", "3"), Some("AppEvent"));
        assert_eq!(at("lease#user:1", "-"), Some("Lease"));
        assert_eq!(at("leader", "reconcile"), Some("Leader"));
        assert_eq!(at("meta", "schema"), Some("Schema"));
        assert_eq!(at("meta", "provider-events"), Some("ProviderCursor"));
        assert_eq!(at("meta", "rotation"), Some("RotationMarker"));
        assert_eq!(at("meta", "other"), None);
        assert_eq!(at("unknown#1", "-"), None);
        assert_eq!(at("userx", "-"), None);
    }
}
