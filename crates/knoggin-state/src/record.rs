// SPDX-License-Identifier: AGPL-3.0-only
//! Every record of the state database, field for field, and how a record becomes a sealed
//! document. Field names are the JSON keys, in `snake_case`; a field that is not set is `null`.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

pub use knoggin_core::snapshot::MarkKind;
use knoggin_core::snapshot::{
    AbandonedName, BEFORE_RESTORE_HELD, HOUR_MS, Mark as ThinMark, RetainedBecause, SnapshotName,
    SnapshotObject, ThinRules, UNDO_WINDOW_MS, thin_protecting,
};
use knoggin_core::time::{MILLIS_PER_DAY, Timestamp};
use knoggin_core::{Sensitive, StoreId, UserId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::db::{Cond, Item, StateError};
use crate::seal::FieldKeys;

/// Ten minutes: how long a lease keeps its `claims` and `abnormal_ends`.
pub const LEASE_WINDOW_MS: i64 = 10 * 60 * 1000;

/// A record type: its document is this struct as JSON, with the fields in `SEALED` sealed.
pub trait Record: Serialize + DeserializeOwned {
    /// Fields sealed with the field key. Each is a string or `null`.
    const SEALED: &'static [&'static str] = &[];
}

/// A record as read, with its version. Keeps the stored document so that a write keeps
/// the sealed string of every value that did not change.
#[derive(Clone)]
pub struct Versioned<T> {
    /// The record.
    pub value: T,
    /// The item's version, for `Cond::Version`.
    pub version: u64,
    /// The item's own expiry.
    pub expires_ms: Option<i64>,
    pub(crate) doc: Value,
}

impl<T> Versioned<T> {
    /// The condition that the item is still as read.
    pub fn cond(&self) -> Cond {
        Cond::Version(self.version)
    }
}

impl<T: fmt::Debug> fmt::Debug for Versioned<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Versioned")
            .field("value", &self.value)
            .field("version", &self.version)
            .field("expires_ms", &self.expires_ms)
            .finish_non_exhaustive()
    }
}

/// `Absent` for a record that was not there, else `Version(n)`.
pub fn cond_of<T>(read: Option<&Versioned<T>>) -> Cond {
    read.map_or(Cond::Absent, Versioned::cond)
}

/// The document of `value` for the item `pk`/`sk`. A sealed field whose value equals the
/// one in `prev` keeps `prev`'s sealed string.
pub(crate) fn encode<T: Record>(
    keys: Option<&FieldKeys>,
    pk: &str,
    sk: &str,
    value: &T,
    prev: Option<&Value>,
) -> Result<Value, StateError> {
    let mut doc = serde_json::to_value(value)
        .map_err(|_| StateError::Invalid("a record that is not JSON"))?;
    for &field in T::SEALED {
        let Some(Value::String(plain)) = doc.get(field) else {
            continue;
        };
        let keys = keys.ok_or(StateError::Invalid("sealing without the field key"))?;
        let kept = prev
            .and_then(|p| p.get(field))
            .and_then(Value::as_str)
            .filter(|old| {
                keys.open_field(pk, sk, field, old)
                    .is_ok_and(|o| &o == plain)
            })
            .map(str::to_owned);
        let sealed = match kept {
            Some(s) => s,
            None => keys.seal_field(pk, sk, field, plain)?,
        };
        doc[field] = Value::String(sealed);
    }
    Ok(doc)
}

/// The record in `item`, with its sealed fields opened.
pub(crate) fn decode<T: Record>(
    keys: Option<&FieldKeys>,
    item: Item,
) -> Result<Versioned<T>, StateError> {
    let mut plain = item.doc.clone();
    for &field in T::SEALED {
        let Some(Value::String(sealed)) = plain.get(field) else {
            continue;
        };
        let keys = keys.ok_or(StateError::Invalid("opening without the field key"))?;
        let opened = keys.open_field(&item.pk, &item.sk, field, sealed)?;
        plain[field] = Value::String(opened);
    }
    let value = serde_json::from_value(plain).map_err(|_| StateError::Corrupt("a record"))?;
    Ok(Versioned {
        value,
        version: item.version,
        expires_ms: item.expires_ms,
        doc: item.doc,
    })
}

/// A record whose document is not personal and is read without the field key.
pub(crate) fn decode_plain<T: Record>(item: Item) -> Result<Versioned<T>, StateError> {
    decode(None, item)
}

/// `YYYY-MM-DD` in UTC, the form of every `_day` field.
pub fn utc_day(now_ms: i64) -> String {
    Timestamp::from_millis(now_ms)
        .utc_date()
        .unwrap_or_default()
}

/// Who deleted a user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletedBy {
    /// The user deleted their own account and may undo it.
    #[serde(rename = "self")]
    Owner,
    /// An admin removed the user.
    Admin,
}

/// `user#<user id>` / `-`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct User {
    /// The user's ID.
    pub id: UserId,
    /// The sign-in issuer; `local` for the one user of a local install or a server without sign-in.
    pub issuer: String,
    /// The sign-in subject. Sealed.
    pub subject: Sensitive<String>,
    /// The hash in the key of the sign-in index item, kept so that the lifecycle task can delete it.
    pub sub_hash: String,
    /// Sealed.
    pub email: Option<Sensitive<String>>,
    /// Whether the provider said the email was verified.
    pub email_verified: bool,
    /// The hash in the key of the email index item, kept so that the lifecycle task can
    /// delete it. Set exactly while the email is verified; `Users` keeps it and the item in
    /// step.
    #[serde(default)]
    pub email_hash: Option<String>,
    /// Sealed.
    pub name: Option<Sensitive<String>>,
    /// The user's personal store.
    pub personal_store_id: StoreId,
    /// When the user was created.
    pub created_ms: i64,
    /// `YYYY-MM-DD` of the last request whose credential passed the whole check.
    pub last_active_day: Option<String>,
    /// Set when the account is deleted.
    pub deleted_at_ms: Option<i64>,
    /// Who deleted it.
    pub deleted_by: Option<DeletedBy>,
}

impl Record for User {
    const SEALED: &'static [&'static str] = &["subject", "email", "name"];
}

/// What kind of store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreKind {
    /// The user's personal store; every user has one.
    Personal,
    /// An app.
    App,
}

/// A snapshot name in a record: the newest committed snapshot of a store, a forget
/// snapshot, a restore target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Newest {
    /// Lease generation.
    pub generation: u64,
    /// Sequence within the generation.
    pub sequence: u64,
}

impl Newest {
    /// The snapshot name; `None` for numbers no name can hold (a record changed outside
    /// Knoggin).
    pub fn name(self) -> Option<SnapshotName> {
        SnapshotName::new(self.generation, self.sequence).ok()
    }
}

impl From<SnapshotName> for Newest {
    fn from(name: SnapshotName) -> Self {
        Self {
            generation: name.generation(),
            sequence: name.sequence(),
        }
    }
}

/// A purge that is not due yet: at `due_ms`, everything below `below` goes. One entry per
/// hour of forgets, so every forget gets at least 24 hours and at most 25. A purge with no
/// due time waits for a full copy without the forgotten memories: it is not due, and its
/// forgets can be undone until it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPurge {
    /// The first forget snapshot of this hour. Anything below it is from before the forget.
    pub first: Newest,
    /// The last forget while waiting, then the full copy. Everything below it goes when due.
    pub below: Newest,
    /// When the purge takes effect, in milliseconds; unset while it waits for its full copy.
    pub due_ms: Option<i64>,
    /// The highest forget counter among its forgets. A restore asked for while the
    /// record's counter was below it does not undo it: one of its forgets came after.
    #[serde(default)]
    pub last_epoch: u64,
}

impl PendingPurge {
    /// Whether it is due at `now_ms`; never while it waits for its full copy.
    pub fn due_by(&self, now_ms: i64) -> bool {
        self.due_ms.is_some_and(|d| d <= now_ms)
    }
}

/// Names strictly between `from` and `to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameRange {
    /// The lower end, outside the range.
    pub from: Newest,
    /// The upper end, outside the range.
    pub to: Newest,
}

impl NameRange {
    /// Whether `name` lies strictly between the ends: a restore there goes back to where a
    /// memory an undo brought back is forgotten.
    fn holds(&self, name: Newest) -> bool {
        self.from < name && name < self.to
    }
}

/// A restore that waits for the store's next open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restore {
    /// The snapshot to load.
    pub target: Newest,
    /// The record's forget counter when the restore was asked for.
    pub forget_epoch: u64,
    /// A person confirmed that forgotten memories may come back.
    pub undo_forgets: bool,
    /// When it was asked for.
    pub requested_ms: i64,
    /// Set by each open that loads it: the last name of that open's generation before the
    /// first one it may write, the lowest over every such open. What a container uploads
    /// for the restore lies above it.
    #[serde(default)]
    pub opened_after: Option<Newest>,
}

/// The names a restore cleared without its commit may have uploaded: strictly between
/// `from` and `to`, or above `from` while `to` is unset. They hold the memories of
/// `target`. Open never loads them, and they go when `target` would.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbandonedRange {
    /// `Restore::opened_after` of the restore.
    pub from: Newest,
    /// The first name of the store's next open, set by that open.
    pub to: Option<Newest>,
    /// What the uploads hold: the restore's target, counted as its own target when that
    /// was an abandoned upload too.
    pub target: Newest,
    /// Whether a ninth range pushed it out: its names go at once, whatever their target,
    /// are never a restore target, and the range is dropped once an open's listing shows
    /// none of them and an upload on its way then has landed (`drop_evicted`).
    #[serde(default)]
    pub evicted: bool,
    /// When it was pushed out, in milliseconds of the router's clock. Unset when that
    /// happened off the router (the operator's cancel), until the router's next open stamps
    /// it (`drop_evicted`).
    #[serde(default)]
    pub evicted_ms: Option<i64>,
}

impl AbandonedRange {
    /// Whether a ninth range pushed it out.
    pub fn evicted(&self) -> bool {
        self.evicted
    }

    /// Whether `name` lies in the range.
    fn holds(&self, name: Newest) -> bool {
        self.from < name && self.to.is_none_or(|to| name < to)
    }

    /// A commit refusal uses a closed-off, evicted interval containing just its own
    /// name. A restore's interval starts after the target it loaded.
    fn rejected_change(&self) -> Option<Newest> {
        (self.evicted
            && self.from.generation == self.target.generation
            && self.from.sequence.checked_add(1) == Some(self.target.sequence)
            && self.to.is_some_and(|to| {
                to.generation == self.target.generation
                    && self.target.sequence.checked_add(1) == Some(to.sequence)
            }))
        .then_some(self.target)
    }
}

/// At most this many ranges in `StoreRecord::left_behind`; past it the two oldest merge.
const MAX_LEFT_BEHIND: usize = 8;

/// At most this many ranges in `StoreRecord::abandoned` whose names are kept. Past it the
/// oldest is evicted (`evict_oldest`): its names go at once, as they are never loaded and
/// never needed (their target can be restored itself). Merging two ranges instead would
/// hide the names between them from open.
const MAX_ABANDONED: usize = 8;

/// How long an evicted abandoned range stays past the upload-link lifetime after it was
/// pushed out, for an upload whose link was signed before then to land.
// ponytail: an upload that started in time but outlasts its link by more than this lands
// outside every range; key the wait to the upload's own end if slow uploads matter
pub const EVICTED_UPLOAD_MARGIN_MS: i64 = 60_000;

/// When a purge made at `now_ms` falls due: at the end of the hour that 24 hours from now
/// falls in.
fn due_after(now_ms: i64) -> i64 {
    ((now_ms + UNDO_WINDOW_MS).div_euclid(HOUR_MS) + 1) * HOUR_MS
}

/// The fields of a store record that the forget rules read, from a `StoreRecord` or a
/// `ThinTarget`.
#[derive(Clone, Copy)]
pub(crate) struct ForgetFields<'a> {
    pub(crate) newest: Option<Newest>,
    pub(crate) restore: Option<Restore>,
    pub(crate) purge_below: Option<Newest>,
    pub(crate) pending: &'a [PendingPurge],
    pub(crate) floor_again: Option<PendingPurge>,
    pub(crate) abandoned: &'a [AbandonedRange],
    pub(crate) refused: &'a BTreeSet<Newest>,
}

impl ForgetFields<'_> {
    pub(crate) fn thin_snapshots(
        &self,
        marks: &[Mark],
        writer: Option<&SnapshotWriter>,
        grants: &[SnapshotGrant],
        objects: &[SnapshotObject],
        retention_days: u32,
        now: Timestamp,
    ) -> Vec<Option<RetainedBecause>> {
        let mut rejected: BTreeSet<_> = self
            .abandoned
            .iter()
            .filter_map(AbandonedRange::rejected_change)
            .chain(writer.and_then(|w| w.rejected_change))
            .chain(self.refused.iter().copied())
            .filter_map(Newest::name)
            .collect();
        if rejected.is_empty() {
            return self.thin_eligible(marks, writer, grants, objects, retention_days, now);
        }
        // Propagate even from an absent parent, so a listing that skipped it does not
        // promote a dependent file to a waiting point. Independent branches still thin
        // normally, including branches with names on either side of a refusal.
        let mut linked: Vec<_> = objects
            .iter()
            .filter_map(|o| Some((o.name, o.prev?)))
            .collect();
        linked.sort_unstable();
        for (name, prev) in linked {
            if prev < name && rejected.contains(&prev) {
                rejected.insert(name);
            }
        }
        let eligible: Vec<_> = objects
            .iter()
            .copied()
            .filter(|o| !rejected.contains(&o.name))
            .collect();
        let mut labels = self
            .thin_eligible(marks, writer, grants, &eligible, retention_days, now)
            .into_iter();
        objects
            .iter()
            .map(|o| {
                if rejected.contains(&o.name) {
                    None
                } else {
                    labels.next().flatten()
                }
            })
            .collect()
    }

    fn thin_eligible(
        &self,
        marks: &[Mark],
        writer: Option<&SnapshotWriter>,
        grants: &[SnapshotGrant],
        objects: &[SnapshotObject],
        retention_days: u32,
        now: Timestamp,
    ) -> Vec<Option<RetainedBecause>> {
        let now_ms = now.millis();
        let pending = self.not_due_firsts(now_ms);
        let names: Vec<_> = objects.iter().map(|o| o.name).collect();
        let abandoned = self.abandoned_names(&names, now_ms);
        let marks = thin_marks(marks, now_ms);
        let rules = ThinRules {
            newest: self.newest.and_then(Newest::name),
            restore: self.restore.and_then(|r| r.target.name()),
            floor: self.floor_at(now_ms).and_then(Newest::name),
            pending: &pending,
            marks: &marks,
            abandoned: &abandoned,
            retention_days,
        };
        let protected: Vec<_> = grants
            .iter()
            .map(|g| g.name)
            .filter(|name| self.newest.is_none_or(|newest| *name > newest))
            .chain(writer.into_iter().flat_map(|w| {
                w.candidates.iter().map(|g| g.name).chain(
                    [
                        w.recovered.map(|g| g.name),
                        w.head.map(|f| f.tip),
                        w.previous.map(|f| f.tip),
                    ]
                    .into_iter()
                    .flatten(),
                )
            }))
            .filter_map(Newest::name)
            .filter(|n| !abandoned.iter().any(|a| a.name == *n))
            .collect();
        thin_protecting(objects, &rules, now, &protected)
    }

    /// Every purge that is not folded yet: the pending ones and a lowered floor's return.
    fn purges(&self) -> impl Iterator<Item = &PendingPurge> {
        self.pending.iter().chain(self.floor_again.as_ref())
    }

    /// `StoreRecord::floor_at`.
    pub(crate) fn floor_at(&self, now_ms: i64) -> Option<Newest> {
        self.purges()
            .filter(|p| p.due_by(now_ms))
            .map(|p| p.below)
            .chain(self.purge_below)
            .max()
    }

    /// `StoreRecord::not_due_firsts`.
    pub(crate) fn not_due_firsts(&self, now_ms: i64) -> Vec<SnapshotName> {
        self.purges()
            .filter(|p| !p.due_by(now_ms))
            .filter_map(|p| p.first.name())
            .collect()
    }

    /// `StoreRecord::newest_forget`.
    fn newest_forget(&self) -> Option<Newest> {
        self.purges().map(|p| p.below).chain(self.purge_below).max()
    }

    /// The abandoned range `name` lies in, else, for a name above `newest`, the uploads of
    /// the waiting restore once an open loaded it.
    fn range_of(&self, name: Newest) -> Option<AbandonedRange> {
        if let Some(a) = self.abandoned.iter().find(|a| a.holds(name)) {
            return Some(*a);
        }
        let r = self.restore?;
        let from = r.opened_after?;
        let uploads = AbandonedRange {
            from,
            to: None,
            target: self.abandoned_target(r.target),
            evicted: false,
            evicted_ms: None,
        };
        (uploads.holds(name) && self.newest.is_none_or(|n| name > n)).then_some(uploads)
    }

    /// `target` counted through the abandoned ranges only.
    fn abandoned_target(&self, target: Newest) -> Newest {
        self.abandoned
            .iter()
            .find(|a| a.holds(target))
            .map_or(target, |a| a.target)
    }

    /// `StoreRecord::counts_as`.
    fn counts_as(&self, name: Newest) -> Newest {
        self.range_of(name).map_or(name, |a| a.target)
    }

    /// `StoreRecord::evicted`.
    fn evicted(&self, name: Newest) -> bool {
        self.abandoned.iter().any(|a| a.evicted() && a.holds(name))
    }

    /// `StoreRecord::remove_at`.
    fn remove_at(&self, name: Newest, now_ms: i64) -> Option<i64> {
        if self.evicted(name) {
            return Some(now_ms);
        }
        let held = self.counts_as(name);
        if self.floor_at(now_ms).is_some_and(|f| held < f) {
            return Some(now_ms);
        }
        self.purges()
            .filter(|p| held < p.below && !p.due_by(now_ms))
            .filter_map(|p| p.due_ms)
            .min()
    }

    /// `StoreRecord::restore_expired`.
    fn restore_expired(&self, now_ms: i64) -> bool {
        self.restore.is_some_and(|r| {
            self.evicted(r.target)
                || self
                    .floor_at(now_ms)
                    .is_some_and(|f| self.abandoned_target(r.target) < f)
        })
    }

    /// `StoreRecord::abandoned_names`.
    // ponytail: the uploads of a waiting restore whose day is over stay until its next
    // commit or the store's next open drops it, as a broker clock behind the lifecycle's
    // could still take that commit; remove them after a clock margin if stores that are
    // never opened again matter
    pub(crate) fn abandoned_names(
        &self,
        names: &[SnapshotName],
        now_ms: i64,
    ) -> Vec<AbandonedName> {
        names
            .iter()
            .filter(|&&name| self.abandoned.iter().any(|a| a.holds(Newest::from(name))))
            .map(|&name| AbandonedName {
                name,
                remove_at_ms: self.remove_at(Newest::from(name), now_ms),
            })
            .collect()
    }
}

/// Why `StoreRecord::ask_restore` refuses a restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreRefused {
    /// A restore already waits.
    Waiting,
    /// The target is below the floor.
    BelowFloor,
    /// The target is a copy whose abandoned range a ninth one pushed out: it is being
    /// removed, and what it holds is its range's target, which can be restored instead.
    Evicted,
    /// The target brings forgotten memories back, and nobody confirmed that.
    UndoesForgets,
}

/// Why `StoreRecord::begin_restore` refuses a restore, besides the checks of
/// `ask_restore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginRefused {
    /// The store is marked deleted: undo the deletion first.
    Deleted,
    /// Past one restore in 5 minutes or 6 in an hour; try again after this long.
    RateLimited {
        /// Milliseconds until a restore is taken again.
        retry_after_ms: i64,
    },
    /// The target brings forgotten memories back, and only a person may ask for that.
    PersonNeeded,
    /// It names a restore to undo that is not the store's last, is not done, or whose
    /// `before` is not the target.
    NotAnUndo,
    /// One of the checks of `ask_restore`.
    Refused(RestoreRefused),
}

impl From<RestoreRefused> for BeginRefused {
    fn from(why: RestoreRefused) -> Self {
        Self::Refused(why)
    }
}

/// A restore that `StoreRecord::finish_restore` was asked to finish is not the store's
/// unfinished restore: it was cancelled, ended or replaced since.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtherRestore;

/// Why an open or a commit ends the unfinished restore without loading or committing it
/// (`StoreRecord::restore_to_load`, `StoreRecord::restore_commit_check`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreDrop {
    /// Its day is over or it waited too long: state `Expired`.
    Expired,
    /// A forget was committed after it was asked for: `Failed`, `forgot_meanwhile`.
    ForgotMeanwhile,
    /// Its target is not listed: `Failed`, `snapshot_missing`.
    SnapshotMissing,
}

impl RestoreDrop {
    /// The reason as logged and stored: `expired`, `forgot_meanwhile`, `snapshot_missing`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::ForgotMeanwhile => "forgot_meanwhile",
            Self::SnapshotMissing => "snapshot_missing",
        }
    }
}

/// Why a commit does not complete the restore it names (`StoreRecord::restore_commit_check`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotCommitted {
    /// It names a restore that is not the unfinished one: the commit is refused.
    Changed,
    /// The restore ends without this commit.
    Dropped(RestoreDrop),
}

/// The store record holds `MAX_MARKS` marks already, or `MAX_KEEPERS` keepers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarksFull;

/// At most this many marks on one store record.
pub const MAX_MARKS: usize = 96;
/// At most this many keepers on one store record, over all its marks. The store record is
/// one item, of at most 400 KB in DynamoDB, written whole at every commit. As JSON a keeper
/// takes about 170 bytes with a request ID, and a mark about 300 besides its keepers,
/// so 97 marks (`MAX_MARKS` and a restore's undo point) and 256 keepers take about
/// 97 x 300 + 256 x 170 = 73 KB, and the rest of the record adds a few KB. The count
/// is for the whole record, not per mark: an idle store's newest snapshot can sit in
/// every set of its user and of the server (10 and 20) and still be kept by people besides.
pub const MAX_KEEPERS: usize = 256;
/// The reasons `StoreRecord::fail_restore` stores; any other is stored as
/// `UNKNOWN_FAILURE`.
const RESTORE_FAILURES: &[&str] = &[
    "snapshot_unreadable",
    "snapshot_missing",
    "out_of_memory",
    "format_too_new",
    "key_unavailable",
    "forgot_meanwhile",
];
/// What `fail_restore` stores for a reason it does not know.
const UNKNOWN_FAILURE: &str = "unknown";
/// At most one restore of a store in this long (an undo of its last restore excepted).
pub const RESTORE_GAP_MS: i64 = 5 * 60 * 1000;
/// At most this many restores of a store in an hour.
pub const RESTORES_PER_HOUR: usize = 6;

/// A mark on a snapshot that thinning respects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    /// The snapshot.
    pub name: Newest,
    /// What kind.
    pub kind: MarkKind,
    /// When the mark was made: the click, or the commit.
    pub marked_ms: i64,
    /// `Manual` and `BeforeRestore`: retained until then.
    pub keep_until_ms: Option<i64>,
    /// Set by a delete: the snapshot goes from then on.
    pub delete_due_ms: Option<i64>,
    /// `delete_due_ms` was written by a release that left nothing holding the snapshot,
    /// not by a delete.
    #[serde(default)]
    pub released: bool,
    /// Who keeps it. It is kept while any of them is live.
    pub keepers: Vec<Keeper>,
    /// What this mark adds to the record's `kept_bytes` while it is kept.
    pub counted_bytes: u64,
    /// The request that started this uninterrupted Owner charge, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_charge_id: Option<Uuid>,
    /// A key made this manual mark.
    pub by_key: bool,
}

impl Mark {
    fn past_delete_grace(&self, listed_at_ms: i64) -> bool {
        self.delete_due_ms
            .is_some_and(|due| listed_at_ms > due.saturating_add(HOUR_MS))
    }

    /// Whether someone keeps the snapshot at `now_ms`.
    pub fn kept_at(&self, now_ms: i64) -> bool {
        self.keepers.iter().any(|k| k.live_at(now_ms))
    }

    /// Whether an indefinite, non-operator keep counts toward its account's storage.
    pub fn counts_at(&self, now_ms: i64) -> bool {
        self.keepers
            .iter()
            .any(|k| !k.operator && k.until_ms.is_none() && k.live_at(now_ms))
    }

    /// Saves this actor's keeper and its charge so a failed replacement can restore them.
    pub fn keep_for_undo(&self, by: KeeperId) -> Option<ReplacedKeep> {
        self.keepers
            .iter()
            .find(|k| k.by == by)
            .map(|&keeper| ReplacedKeep {
                keeper,
                counted_bytes: self.counted_bytes,
                owner_charge_id: self.owner_charge_id,
            })
    }
}

/// Someone who keeps a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Keeper {
    /// Who.
    pub by: KeeperId,
    /// A server admin acting on someone else's store or scope.
    pub operator: bool,
    /// When they started keeping it.
    pub at_ms: i64,
    /// `None`: until released. Set for a snapshot set that is not kept.
    pub until_ms: Option<i64>,
    /// The request that wrote this keep, so its cleanup can distinguish a replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<Uuid>,
}

impl Keeper {
    /// Whether it still keeps the snapshot at `now_ms`.
    pub fn live_at(&self, now_ms: i64) -> bool {
        self.until_ms.is_none_or(|t| now_ms < t)
    }
}

/// A keeper and its mark's charge before a request replaced it.
#[derive(Debug, Clone, Copy)]
pub struct ReplacedKeep {
    keeper: Keeper,
    counted_bytes: u64,
    owner_charge_id: Option<Uuid>,
}

/// Who a keeper is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeeperId {
    /// A person.
    User(UserId),
    /// An API key.
    Key(Uuid),
    /// A snapshot set.
    Set(Uuid),
    /// The one user of a local install.
    Local,
}

/// Who asked for a restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    /// A person, or an access token acting for one.
    User(UserId),
    /// An API key.
    Key(Uuid),
    /// The one user of a local install.
    Local,
    /// A server operator (`knoggin admin`).
    Operator,
}

/// Where a restore stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreState {
    /// Asked for; waits for the store's next open.
    Waiting,
    /// An open loaded its target; waits for its commit.
    Running,
    /// Committed.
    Done,
    /// The target could not be used, or a forget landed meanwhile; `reason` says which.
    Failed,
    /// Cancelled before its commit.
    Cancelled,
    /// Its target fell below a forget's floor, or it waited longer than `retention.days`.
    Expired,
    /// Undone by a later restore.
    Undone,
}

impl RestoreState {
    /// Waiting or running: `StoreRecord::restore` is set exactly then.
    pub fn unfinished(self) -> bool {
        matches!(self, Self::Waiting | Self::Running)
    }
}

/// The store's last restore, finished or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRestore {
    /// Its ID, a UUIDv7.
    pub id: Uuid,
    /// The snapshot it loads.
    pub target: Newest,
    /// The snapshot that undoes it: the newest before it, set at its commit.
    pub before: Option<Newest>,
    /// Who asked.
    pub by: Actor,
    /// When it was asked for.
    pub at_ms: i64,
    /// Where it stands.
    pub state: RestoreState,
    /// For `Failed`: a `snake_case` reason.
    pub reason: Option<String>,
    /// The record's forget counter when it was asked for.
    pub forget_epoch_at_request: u64,
    /// A person confirmed that forgotten memories may come back.
    pub undo_forgets: bool,
    /// This restore is the undo of that one.
    pub undoes: Option<Uuid>,
    /// The scope restore it is part of.
    pub scope_restore: Option<Uuid>,
    /// When the last restores of the store (this one included) were asked for, at most 6,
    /// for the rate limit.
    pub recent_ms: Vec<i64>,
    /// When it was committed or ended, where the clock was known.
    #[serde(default)]
    pub finished_ms: Option<i64>,
}

/// A restore as asked for, for `StoreRecord::begin_restore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreAsk {
    /// Its new ID, a UUIDv7.
    pub id: Uuid,
    /// The snapshot to load.
    pub target: Newest,
    /// Who asks.
    pub by: Actor,
    /// A person asks: signed in, or on the local command line. False for an API key and
    /// for an access token, which may never bring forgotten memories back.
    pub person: bool,
    /// The person confirmed that forgotten memories may come back.
    pub undo_forgets: bool,
    /// The operator's restore of a snapshot below the floor (`lower_floor`).
    pub below_floor: bool,
    /// It undoes that restore.
    pub undoes: Option<Uuid>,
    /// The scope restore it is part of.
    pub scope_restore: Option<Uuid>,
}

/// Figures of a store's newest chain, updated at every commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainFigures {
    /// The full copy the chain starts at.
    pub base: Newest,
    /// The chain's newest file.
    pub tip: Newest,
    /// The full copy's size.
    pub base_bytes: u64,
    /// The sizes of the change files on the path from the full copy to the tip.
    pub change_bytes: u64,
    /// How many change files.
    pub change_files: u32,
    /// How many generations the path spans.
    pub generations: u32,
}

/// The exact object for which the current broker holder received a write link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotGrant {
    /// The granted name.
    pub name: Newest,
    /// The granted predecessor, if this is a change file.
    pub prev: Option<Newest>,
}

/// Upload receipts for one open, kept beside the store ID index so a blocked store
/// commit can still leave a recoverable upload. No key or signed address is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SnapshotGrants {
    pub holder: Holder,
    pub first: Newest,
    pub grants: Vec<SnapshotGrant>,
    /// Standalone upload when a pre-existing writer still has eight live changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_full: Option<SnapshotGrant>,
}

impl Record for SnapshotGrants {}

impl SnapshotGrants {
    pub(crate) fn into_grants(mut self) -> Vec<SnapshotGrant> {
        self.grants.extend(self.fallback_full);
        self.grants
    }
}

/// The broker's bounded write and recovery state. No key or signed address is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotWriter {
    /// The first name of this open. An older open may still hold signed links.
    pub first: Newest,
    /// The path the writer loaded or last committed.
    pub head: Option<ChainFigures>,
    /// The latest commit's parent, for one retry after a lost upload answer.
    pub previous: Option<ChainFigures>,
    /// A fresh key in a generation already on the path requires a full copy.
    pub must_full: bool,
    /// The recovered, uncommitted normal point, also the undo point of a restore.
    pub recovered: Option<SnapshotGrant>,
    /// The container authenticated the recovered point before serving it.
    #[serde(default)]
    pub recovered_verified: bool,
    /// Other completed uploads seen at open, eligible for bounded corruption fallback.
    #[serde(default)]
    pub candidates: Vec<SnapshotGrant>,
    /// The last exact change this writer refused at commit. A durable abandoned marker
    /// also fences each refused name across opens. A standalone copy takes a later sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected_change: Option<Newest>,
}

/// A full copy that a forget waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebaseDue {
    /// Since when it waits.
    pub since_ms: i64,
    /// Tries of the full-copy job so far.
    pub attempts: u8,
    /// The job's next try.
    pub next_try_ms: i64,
    /// Why the most recent attempt to make a full copy failed.
    #[serde(default)]
    pub reason: Option<CleanupReason>,
}

/// Reasons a forget is still waiting for its full copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupReason {
    UploadBudget,
    StorageUnavailable,
    StoreLocked,
    WaitingForStore,
    Unknown,
}

impl CleanupReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UploadBudget => "upload_budget",
            Self::StorageUnavailable => "storage_unavailable",
            Self::StoreLocked => "store_locked",
            Self::WaitingForStore => "waiting_for_store",
            Self::Unknown => "unknown",
        }
    }
}

impl RebaseDue {
    pub fn job_due(self, now_ms: i64) -> bool {
        now_ms.saturating_sub(self.since_ms) > HOUR_MS && now_ms >= self.next_try_ms
    }

    pub fn overdue(self, now_ms: i64) -> bool {
        now_ms.saturating_sub(self.since_ms) >= 15 * 60_000
    }

    pub fn cleanup_reason(self, live: bool, locked: bool) -> CleanupReason {
        if locked || self.reason == Some(CleanupReason::StoreLocked) {
            CleanupReason::StoreLocked
        } else if !live {
            CleanupReason::WaitingForStore
        } else {
            self.reason.unwrap_or(CleanupReason::Unknown)
        }
    }

    pub fn back_off(&mut self, now_ms: i64, reason: CleanupReason) {
        let hours = (1_i64 << self.attempts.min(5)).min(24);
        self.attempts = self.attempts.saturating_add(1);
        self.next_try_ms = now_ms.saturating_add(hours * HOUR_MS);
        self.reason = Some(reason);
    }
}

/// An operator's request for the router to compact a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FullCopyRequest {
    pub id: Uuid,
    pub result: Option<FullCopyResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FullCopyResult {
    /// The selected point and whether the broker verified its standalone object.
    Done {
        committed: Option<Newest>,
        #[serde(default)]
        verified: bool,
    },
    Failed(CleanupReason),
}

/// The marks as thinning reads them at `now_ms`; a mark on a name no snapshot can have is
/// left out.
pub(crate) fn thin_marks(marks: &[Mark], now_ms: i64) -> Vec<ThinMark> {
    marks
        .iter()
        .filter_map(|m| {
            Some(ThinMark {
                name: m.name.name()?,
                kind: m.kind,
                kept: m.kept_at(now_ms),
                keep_until_ms: m.keep_until_ms,
                delete_due_ms: m.delete_due_ms,
            })
        })
        .collect()
}

/// What one container serves. Written `user:<uuid>` and `store:<uuid>` in keys, the link
/// header and logs; `{"user": "<uuid>"}` or `{"store": "<uuid>"}` in JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Slot {
    /// A user's own container: the personal store and every app of that user that has no
    /// container of its own.
    User(UserId),
    /// The container of one isolated or shared app.
    Store(StoreId),
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User(u) => write!(f, "user:{u}"),
            Self::Store(s) => write!(f, "store:{s}"),
        }
    }
}

/// A text that is not `user:<uuid>` or `store:<uuid>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not a slot")]
pub struct NotASlot;

impl FromStr for Slot {
    type Err = NotASlot;

    fn from_str(text: &str) -> Result<Self, NotASlot> {
        let (kind, id) = text.split_once(':').ok_or(NotASlot)?;
        // Only the hyphenated form that `Display` writes.
        if id.len() != 36 {
            return Err(NotASlot);
        }
        let id = Uuid::parse_str(id).map_err(|_| NotASlot)?;
        match kind {
            "user" => Ok(Self::User(UserId::from_uuid(id))),
            "store" => Ok(Self::Store(StoreId::from_uuid(id))),
            _ => Err(NotASlot),
        }
    }
}

/// The lease (slot and generation) whose container last opened a store. Only that lease
/// may save the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    /// The container's slot.
    pub slot: Slot,
    /// The lease's generation at that open.
    pub generation: u64,
}

/// `user-stores#<user id>` / `<store id>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreRecord {
    /// The store's ID.
    pub id: StoreId,
    /// Its owner.
    pub user_id: UserId,
    /// Personal or app.
    pub kind: StoreKind,
    /// Sealed. Unique per user, ignoring case; change it only with `Stores::rename`.
    pub name: Sensitive<String>,
    /// When the store was created.
    pub created_ms: i64,
    /// Set when the store is marked deleted.
    pub deleted_at_ms: Option<i64>,
    /// Memories at the last commit.
    pub memory_count: u64,
    /// Namespaces at the last commit.
    pub namespace_count: u64,
    /// The last write's time.
    pub last_write_ms: Option<i64>,
    /// The client of the last write. Sealed.
    pub last_write_client: Option<Sensitive<String>>,
    /// The newest committed snapshot.
    pub newest: Option<Newest>,
    /// A restore that waits for the store's next open.
    #[serde(default)]
    pub restore: Option<Restore>,
    /// The highest forget counter committed. It never goes down.
    #[serde(default)]
    pub forget_epoch: u64,
    /// The floor from purges that are already due.
    #[serde(default)]
    pub purge_below: Option<Newest>,
    /// Purges that are not due yet. At most 26 entries.
    #[serde(default)]
    pub pending_purges: Vec<PendingPurge>,
    /// A floor lowered for a restore from bucket versions (`lower_floor`), back when due.
    /// No restore takes it back: it stands for forgets whose day was over.
    #[serde(default)]
    pub floor_again: Option<PendingPurge>,
    /// Ranges of names the store jumped back over when a restore undid a forget. At most 8.
    #[serde(default)]
    pub left_behind: Vec<NameRange>,
    /// What restores cleared without their commit (cancelled, dropped at open, refused at
    /// commit) may have uploaded. At most 8 whose names are kept, plus evicted ones until
    /// an open sees their names gone and an upload on its way at the eviction has landed.
    #[serde(default)]
    pub abandoned: Vec<AbandonedRange>,
    /// Served by a container of its own. Never true for the personal store.
    #[serde(default)]
    pub isolated: bool,
    /// Shared with other people; always served by a container of its own.
    #[serde(default)]
    pub shared: bool,
    /// The lease whose container last opened the store; written only by the broker's open.
    #[serde(default)]
    pub holder: Option<Holder>,
    /// The size of the newest snapshot, as the bucket (or the snapshot file) reports it.
    /// Under a storage cap it is never below the newest committed snapshot's size, even
    /// when an open loaded a smaller upload above it.
    #[serde(default)]
    pub snapshot_bytes: u64,
    /// Room the store's holder has reserved and not yet saved; it counts as used. Set to 0
    /// at every open and when the store is marked deleted.
    #[serde(default)]
    pub reserved_bytes: u64,
    /// The sizes of the store's kept snapshots; they count as used.
    #[serde(default)]
    pub kept_bytes: u64,
    /// Marks on snapshots that thinning respects. At most `MAX_MARKS`, and one more while a
    /// restore's undo point holds a place over (`StoreRecord::mark_before_restore`).
    #[serde(default)]
    pub marks: Vec<Mark>,
    /// The store's last restore, finished or not. Unfinished exactly while `restore` is
    /// set; only the restore methods write either.
    #[serde(default)]
    pub last_restore: Option<StoreRestore>,
    /// Last restore before a waiting request that may still be withdrawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_restore: Option<StoreRestore>,
    /// Figures of the newest chain, updated at every commit.
    #[serde(default)]
    pub chain: Option<ChainFigures>,
    /// Snapshot links and the write path of the current broker holder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_writer: Option<SnapshotWriter>,
    /// Set while a forget waits for its full copy.
    #[serde(default)]
    pub rebase: Option<RebaseDue>,
    /// The last time a router took the store's hourly clean-up alert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_alerted_ms: Option<i64>,
    /// The operator's most recent explicit full-copy request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_copy_request: Option<FullCopyRequest>,
    // Projection of exact refusals in the store's snapshot partition.
    #[serde(skip)]
    pub(crate) refused_snapshots: BTreeSet<Newest>,
}

/// Whose storage allowance a store counts toward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Account {
    /// The user's own allowance: their personal store and their apps that are not shared.
    Owner(UserId),
    /// A shared app's own allowance.
    SharedApp(StoreId),
}

impl Record for StoreRecord {
    const SEALED: &'static [&'static str] = &["name", "last_write_client"];
}

impl StoreRecord {
    /// A new store with no snapshot yet.
    pub fn new(id: StoreId, user_id: UserId, kind: StoreKind, name: String, now: i64) -> Self {
        Self {
            id,
            user_id,
            kind,
            name: Sensitive::new(name),
            created_ms: now,
            deleted_at_ms: None,
            memory_count: 0,
            namespace_count: 0,
            last_write_ms: None,
            last_write_client: None,
            newest: None,
            restore: None,
            forget_epoch: 0,
            purge_below: None,
            pending_purges: Vec::new(),
            floor_again: None,
            left_behind: Vec::new(),
            abandoned: Vec::new(),
            isolated: false,
            shared: false,
            holder: None,
            snapshot_bytes: 0,
            reserved_bytes: 0,
            kept_bytes: 0,
            marks: Vec::new(),
            last_restore: None,
            previous_restore: None,
            chain: None,
            snapshot_writer: None,
            rebase: None,
            cleanup_alerted_ms: None,
            full_copy_request: None,
            refused_snapshots: BTreeSet::new(),
        }
    }

    /// The account the store counts toward: a shared app its own, any other store its
    /// owner's.
    pub fn account(&self) -> Account {
        if self.shared {
            Account::SharedApp(self.id)
        } else {
            Account::Owner(self.user_id)
        }
    }

    /// The store's counted size: its newest snapshot plus the room reserved for it.
    pub fn counted_bytes(&self) -> u64 {
        self.snapshot_bytes.saturating_add(self.reserved_bytes)
    }

    /// What the store adds to its account's usage: its counted size and its kept snapshots.
    pub fn used_bytes(&self) -> u64 {
        self.counted_bytes().saturating_add(self.kept_bytes)
    }

    /// Where the store is served: a container of its own when it is isolated or shared,
    /// else its owner's container. Every place that needs to know asks this.
    pub fn slot(&self) -> Slot {
        if self.isolated || self.shared {
            Slot::Store(self.id)
        } else {
            Slot::User(self.user_id)
        }
    }

    // The forget rules. Only the broker at commit and the local backend at save write
    // them; the lifecycle task reads them through `ThinTarget`.

    /// The hosted mixed-mode rule: a forget is committed in a standalone copy,
    /// so the undo window starts at that commit.
    pub fn note_legacy_forget(&mut self, name: Newest, epoch: u64, now_ms: i64) {
        if epoch > self.forget_epoch {
            self.forget_epoch = epoch;
            self.schedule_purge(name, now_ms);
        }
    }

    /// A committed snapshot `name` carries forget counter `epoch`. A counter above every
    /// one committed before means it holds a new forget. The undo window starts when a
    /// durable full copy contains that forget.
    pub fn note_forget(&mut self, name: Newest, epoch: u64, now_ms: i64, full: bool) {
        if epoch > self.forget_epoch {
            self.forget_epoch = epoch;
            if full && self.rebase.is_none() {
                self.schedule_purge(name, now_ms);
            } else {
                self.fold_due(now_ms);
                if let Some(wait) = self.pending_purges.iter_mut().find(|p| p.due_ms.is_none()) {
                    wait.first = wait.first.min(name);
                    wait.below = wait.below.max(name);
                    wait.last_epoch = epoch;
                } else {
                    self.pending_purges.push(PendingPurge {
                        first: name,
                        below: name,
                        due_ms: None,
                        last_epoch: epoch,
                    });
                }
                self.rebase.get_or_insert(RebaseDue {
                    since_ms: now_ms,
                    attempts: 0,
                    next_try_ms: now_ms,
                    reason: None,
                });
            }
        }
        if full {
            self.arm_purge(name, epoch, now_ms);
        }
    }

    fn arm_purge(&mut self, name: Newest, epoch: u64, now_ms: i64) {
        let Some(i) = self.pending_purges.iter().position(|p| p.due_ms.is_none()) else {
            self.rebase = None;
            return;
        };
        let waiting = self.pending_purges[i];
        if name < waiting.below
            || epoch < waiting.last_epoch
            || self.newest.is_some_and(|n| name < n)
        {
            return;
        }
        self.fold_due(now_ms);
        self.pending_purges.retain(|p| p.due_ms.is_some());
        let armed = self.purge_entry(name, now_ms);
        armed.first = armed.first.min(waiting.first);
        self.rebase = None;
    }

    /// The base below which writers may no longer build a change file.
    pub fn newest_forget_full_copy(&self) -> Option<Newest> {
        self.fields()
            .purges()
            .filter(|p| p.due_ms.is_some())
            .map(|p| p.below)
            .chain(self.purge_below)
            .max()
    }

    /// Everything below `name` goes 24 to 25 hours from now; `name` is a forget snapshot.
    fn schedule_purge(&mut self, name: Newest, now_ms: i64) {
        self.fold_due(now_ms);
        let p = self.purge_entry(name, now_ms);
        p.first = p.first.min(name);
    }

    /// The purge entry for a forget committed as `name` at `now_ms` under the record's
    /// forget counter, with `below` raised to `name`: the entry due at the end of the hour
    /// that 24 hours from now falls in, else, when the clock went back, the first one due
    /// after that, else a new one. So there is never more than one entry per hour, even
    /// with the clock going back. The caller sets `first`.
    fn purge_entry(&mut self, name: Newest, now_ms: i64) -> &mut PendingPurge {
        let due_ms = due_after(now_ms);
        let found = self
            .pending_purges
            .iter()
            .enumerate()
            .filter(|(_, p)| p.due_ms.is_some_and(|d| d >= due_ms))
            .min_by_key(|(_, p)| p.due_ms)
            .map(|(i, _)| i);
        let epoch = self.forget_epoch;
        let i = found.unwrap_or_else(|| {
            self.pending_purges.push(PendingPurge {
                first: name,
                below: name,
                due_ms: Some(due_ms),
                last_epoch: epoch,
            });
            self.pending_purges.len() - 1
        });
        let p = &mut self.pending_purges[i];
        p.below = p.below.max(name);
        p.last_epoch = p.last_epoch.max(epoch);
        p
    }

    /// Folds the purges that are due at `now_ms` into `purge_below` and drops the abandoned
    /// ranges that no longer matter (`drop_spent`), so the lists stay short. Returns the
    /// floor. The floor in effect does not change, and no remembered left-behind range is
    /// dropped: a lowered floor can reach any of them again.
    pub fn fold_due(&mut self, now_ms: i64) -> Option<Newest> {
        let floor = self.fold_purges(now_ms);
        self.drop_spent(floor);
        floor
    }

    /// Folds the purges that are due at `now_ms` into `purge_below`; returns the floor.
    fn fold_purges(&mut self, now_ms: i64) -> Option<Newest> {
        let floor = self.floor_at(now_ms);
        self.purge_below = floor;
        self.pending_purges.retain(|p| !p.due_by(now_ms));
        self.floor_again = self.floor_again.filter(|p| !p.due_by(now_ms));
        floor
    }

    /// Drops the abandoned ranges whose names all lie below `floor` (thinning removes them
    /// and nothing restores them), and those whose names all lie below `newest` (open never
    /// loads them) and hold no forgotten memory. A range stays while it holds the waiting
    /// restore's target (its commit counts that target as the range's own), and while its
    /// own target lies in a remembered left-behind range: a restore of its copy goes back
    /// like one of that target, so it needs the range to count as one.
    fn drop_spent(&mut self, floor: Option<Newest>) {
        let newest = self.newest;
        let newest_forget = self.newest_forget();
        let target = self.restore.map(|r| r.target);
        let left_behind = &self.left_behind;
        self.abandoned.retain(|a| {
            // A lowered floor or a later commit must not make a refused upload readable.
            if a.rejected_change().is_some() {
                return true;
            }
            let Some(to) = a.to else {
                return true;
            };
            if target.is_some_and(|t| a.holds(t)) || left_behind.iter().any(|r| r.holds(a.target)) {
                return true;
            }
            let below_floor = floor.is_some_and(|f| to <= f);
            let below_newest = newest.is_some_and(|n| to <= n);
            let holds_forgotten = newest_forget.is_some_and(|f| a.target < f);
            !below_floor && !(below_newest && !holds_forgotten)
        });
    }

    /// The floor in effect at `now_ms`: nothing below it is kept. The highest `below` of
    /// the purges that are due (a lowered floor's return included), and `purge_below`.
    pub fn floor_at(&self, now_ms: i64) -> Option<Newest> {
        self.fields().floor_at(now_ms)
    }

    /// `first` of every purge that is not due at `now_ms`, for thinning's undo points.
    pub fn not_due_firsts(&self, now_ms: i64) -> Vec<SnapshotName> {
        self.fields().not_due_firsts(now_ms)
    }

    /// The newest forget snapshot: the highest `below` of any purge, or `purge_below`.
    /// Every snapshot below it holds forgotten memories, or held them until a purge.
    pub fn newest_forget(&self) -> Option<Newest> {
        self.fields().newest_forget()
    }

    /// The fields the forget rules read.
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

    /// Whether open must never load `name`: a restore cleared without its commit may have
    /// uploaded it.
    pub fn abandoned(&self, name: Newest) -> bool {
        self.abandoned.iter().any(|a| a.holds(name))
    }

    /// Exact legacy refusals on the store document and writer.
    fn legacy_refusals(&self) -> impl Iterator<Item = Newest> + '_ {
        self.abandoned
            .iter()
            .filter_map(AbandonedRange::rejected_change)
            .chain(
                self.snapshot_writer
                    .as_ref()
                    .and_then(|w| w.rejected_change),
            )
    }

    /// Whether an otherwise complete path includes a terminally refused upload.
    pub fn snapshot_path_rejected(&self, names: impl IntoIterator<Item = SnapshotName>) -> bool {
        names
            .into_iter()
            .any(|name| self.snapshot_rejected(name.into()))
    }

    pub(crate) fn snapshot_rejected(&self, point: Newest) -> bool {
        self.refused_snapshots.contains(&point)
            || self.legacy_refusals().any(|rejected| rejected == point)
    }

    pub(crate) fn refused_change_count(&self) -> usize {
        let inline: BTreeSet<_> = self.legacy_refusals().collect();
        self.refused_snapshots.union(&inline).count()
    }

    /// Enlists an exact terminal refusal in the store update. A bucket restore
    /// can bring back the object after its active copy was removed.
    pub fn remember_rejected_change(&mut self, point: Newest) {
        self.refused_snapshots.insert(point);
    }

    /// Carries the current legacy writer's refusal and a batch of legacy ranges
    /// to the side rows before replacing the writer.
    pub fn separate_rejected_changes(&mut self) {
        self.refused_snapshots.extend(
            self.snapshot_writer
                .as_ref()
                .and_then(|w| w.rejected_change),
        );
        let room =
            crate::cleanup::MAX_REJECTED_CHANGES.saturating_sub(self.refused_snapshots.len());
        let batch: Vec<_> = self
            .abandoned
            .iter()
            .filter_map(AbandonedRange::rejected_change)
            .filter(|point| !self.refused_snapshots.contains(point))
            .take(16.min(room))
            .collect();
        self.refused_snapshots.extend(batch);
    }

    /// What `name` holds for the forget rules: the target of the restore that may have
    /// uploaded it (one cleared without its commit, or the waiting one once loaded), else
    /// itself.
    pub fn counts_as(&self, name: Newest) -> Newest {
        self.fields().counts_as(name)
    }

    /// Whether snapshot `name` holds memories a forget removed: it counts as a name below
    /// the newest forget snapshot.
    pub fn holds_forgotten(&self, name: Newest) -> bool {
        self.newest_forget()
            .is_some_and(|f| self.counts_as(name) < f)
    }

    /// When the forget rules remove snapshot `name` (`removeAt`): at `now_ms` when it
    /// counts as a name below the floor or lies in an evicted abandoned range, else when
    /// the first purge that covers it falls due; `None` when no purge covers it, or only
    /// purges that wait for their full copy.
    /// Thinning's rule that keeps the highest name comes first, except for an abandoned
    /// upload.
    pub fn remove_at(&self, name: Newest, now_ms: i64) -> Option<i64> {
        if self.refused_snapshots.contains(&name) {
            return Some(now_ms);
        }
        self.fields().remove_at(name, now_ms)
    }

    /// The listed `names` that restores cleared without their commit may have uploaded,
    /// each with when it goes, for `ThinRules::abandoned`.
    pub fn abandoned_names(&self, names: &[SnapshotName], now_ms: i64) -> Vec<AbandonedName> {
        self.fields().abandoned_names(names, now_ms)
    }

    /// Whether `name` lies in an evicted abandoned range: it goes at once and is never a
    /// restore target.
    pub fn evicted(&self, name: Newest) -> bool {
        self.fields().evicted(name)
    }

    /// Whether the waiting restore's target is below the floor at `now_ms` (an abandoned
    /// upload counts as its own target), or lies in an evicted abandoned range: its day is
    /// over, or it is being removed, so the restore is dropped as expired, at open and at
    /// its commit. Open drops it before any evicted range, so what it uploaded still counts
    /// as that range's target (`abandon_restore`).
    pub fn restore_expired(&self, now_ms: i64) -> bool {
        self.fields().restore_expired(now_ms)
    }

    /// Whether a forget was committed after the waiting restore was asked for (the record's
    /// counter is above the one the restore noted). Such a restore is dropped as
    /// `forgot_meanwhile`, at open and at its commit, with or without `undo_forgets`: a
    /// forget that answered is never undone by a restore asked for before it. The person
    /// asks again.
    pub fn forgot_meanwhile(&self) -> bool {
        self.restore
            .is_some_and(|r| self.forget_epoch > r.forget_epoch)
    }

    /// The unfinished restore's ID and target: `restore` and an unfinished `last_restore`
    /// together. A commit completes it only by that ID.
    pub fn waiting_restore(&self) -> Option<(Uuid, Newest)> {
        let r = self.restore?;
        let last = self
            .last_restore
            .as_ref()
            .filter(|l| l.state.unfinished())?;
        Some((last.id, r.target))
    }

    /// The checks of an open (the broker's, or the local backend's) on the unfinished
    /// restore, in this order: its target is below the floor at `now_ms` or lies in an
    /// evicted abandoned range (`restore_expired`), it waited longer than `retention_days`,
    /// or it has no ID a commit could name: `Expired`; a forget was committed after it was
    /// asked for (`forgot_meanwhile`): `ForgotMeanwhile`; its target is not `listed`:
    /// `SnapshotMissing`. Otherwise its ID and target, to load; `None` when no restore
    /// waits. Pass the reason to `drop_restore` in the record update the open writes.
    pub fn restore_to_load(
        &self,
        listed: impl Fn(Newest) -> bool,
        now_ms: i64,
        retention_days: u32,
    ) -> Result<Option<(Uuid, SnapshotName)>, RestoreDrop> {
        let Some(r) = self.restore else {
            return Ok(None);
        };
        let too_old = now_ms.saturating_sub(r.requested_ms)
            > i64::from(retention_days).saturating_mul(MILLIS_PER_DAY);
        let (Some((id, _)), Some(target)) = (self.waiting_restore(), r.target.name()) else {
            return Err(RestoreDrop::Expired);
        };
        if too_old || self.restore_expired(now_ms) {
            return Err(RestoreDrop::Expired);
        }
        if self.forgot_meanwhile() {
            return Err(RestoreDrop::ForgotMeanwhile);
        }
        if !listed(r.target) {
            return Err(RestoreDrop::SnapshotMissing);
        }
        Ok(Some((id, target)))
    }

    /// Whether a commit that carries the restore `id` of `from` may complete it, at
    /// `now_ms`: refused (`NotCommitted::Changed`) when that is not the unfinished restore
    /// (it was cancelled, ended or replaced since its open: the container drops the store
    /// and opens again); ended without the commit (`NotCommitted::Dropped`, to pass to
    /// `drop_restore`) when its target fell below the floor after the open (`Expired`), or a
    /// forget was committed after it was asked for, with or without a person's yes
    /// (`ForgotMeanwhile`), so that forget is never undone.
    pub fn restore_commit_check(
        &self,
        id: Uuid,
        from: Newest,
        now_ms: i64,
    ) -> Result<(), NotCommitted> {
        if self.waiting_restore() != Some((id, from)) {
            return Err(NotCommitted::Changed);
        }
        if self.restore_expired(now_ms) {
            return Err(NotCommitted::Dropped(RestoreDrop::Expired));
        }
        if self.forgot_meanwhile() {
            return Err(NotCommitted::Dropped(RestoreDrop::ForgotMeanwhile));
        }
        Ok(())
    }

    /// Ends the unfinished restore without its commit for `why` (`expire_restore` or
    /// `fail_restore`), at `now_ms` of the router's clock.
    pub fn drop_restore(&mut self, why: RestoreDrop, now_ms: Option<i64>) {
        match why {
            RestoreDrop::Expired => self.expire_restore(now_ms),
            other => self.fail_restore(other.as_str(), now_ms),
        }
    }

    /// The checks of a restore of `target` asked for at `now_ms`, in this order:
    ///
    /// 1. a restore already waits: refused;
    /// 2. the target lies in an evicted abandoned range (`evicted`): refused, whatever the
    ///    flags, as it is being removed; its range's target holds the same and can be
    ///    restored instead;
    /// 3. the target (an abandoned upload counts as its own target) is below the floor:
    ///    refused, except with `below_floor` and `undo_forgets` together (a snapshot
    ///    brought back from bucket versions), which lower the floor to it (`lower_floor`);
    /// 4. it holds forgotten memories: refused without `undo_forgets`;
    /// 5. else the restore is written, with the record's forget counter and the time.
    ///
    /// This is the operator's restore (`knoggin admin restore`): it is written as the
    /// store's last restore too, by `Actor::Operator`, with a new ID, and counts toward
    /// the store's rate. A restore anyone else asks for goes through `begin_restore`.
    pub fn ask_restore(
        &mut self,
        target: Newest,
        undo_forgets: bool,
        below_floor: bool,
        now_ms: i64,
    ) -> Result<(), RestoreRefused> {
        self.write_restore(target, undo_forgets, below_floor, now_ms)?;
        let recent = self.recent_restores(now_ms);
        self.note_asked(
            &RestoreAsk {
                id: Uuid::now_v7(),
                target,
                by: Actor::Operator,
                person: true,
                undo_forgets,
                below_floor,
                undoes: None,
                scope_restore: None,
            },
            recent,
            now_ms,
        );
        Ok(())
    }

    /// The checks of `ask_restore`; writes `restore` only.
    fn write_restore(
        &mut self,
        target: Newest,
        undo_forgets: bool,
        below_floor: bool,
        now_ms: i64,
    ) -> Result<(), RestoreRefused> {
        if self.restore.is_some() {
            return Err(RestoreRefused::Waiting);
        }
        if self.evicted(target) {
            return Err(RestoreRefused::Evicted);
        }
        // No fold: `now_ms` is the operator's clock, and the checks read due purges as
        // they are. The broker's next commit folds them by its own clock.
        let held = self.counts_as(target);
        if self.floor_at(now_ms).is_some_and(|f| held < f) {
            if !(below_floor && undo_forgets) {
                return Err(RestoreRefused::BelowFloor);
            }
            self.lower_floor(held, now_ms);
        }
        if self.holds_forgotten(target) && !undo_forgets {
            return Err(RestoreRefused::UndoesForgets);
        }
        self.restore = Some(Restore {
            target,
            forget_epoch: self.forget_epoch,
            undo_forgets,
            requested_ms: now_ms,
            opened_after: None,
        });
        Ok(())
    }

    /// The first sequence an open under `generation` writes: above the highest one listed,
    /// and above every name of that generation the record still names (`newest`, the
    /// waiting restore's uploads, abandoned ranges). So a name thinning removed is never
    /// written again where an abandoned range holds it.
    pub fn first_sequence(&self, generation: u64, listed: Option<u64>) -> u64 {
        let named = self
            .abandoned
            .iter()
            .flat_map(|a| {
                let last = a.to.map(|to| Newest {
                    sequence: to.sequence.saturating_sub(1),
                    ..to
                });
                [Some(a.from), last]
            })
            .chain([self.newest, self.restore.and_then(|r| r.opened_after)])
            .flatten()
            .chain(self.snapshot_writer.iter().flat_map(|w| {
                std::iter::once(Newest {
                    sequence: w.first.sequence.saturating_sub(1),
                    ..w.first
                })
                .chain(w.candidates.iter().map(|g| g.name))
                .chain(w.rejected_change)
            }))
            .chain(self.refused_snapshots.iter().copied())
            .filter(|x| x.generation == generation)
            .map(|x| x.sequence);
        listed.into_iter().chain(named).max().map_or(1, |s| s + 1)
    }

    /// An open whose own new names start at `first` (its generation, its next sequence).
    /// The abandoned ranges that wait for the store's next open end at `first`: what comes
    /// after is this open's own. When the open loads the waiting restore (`loads_restore`),
    /// the restore notes the name below `first`.
    pub fn note_open(&mut self, first: Newest, loads_restore: bool) {
        for a in &mut self.abandoned {
            a.to = a.to.or(Some(first));
        }
        if loads_restore && let Some(r) = self.restore.as_mut() {
            let after = Newest {
                generation: first.generation,
                sequence: first.sequence.saturating_sub(1),
            };
            r.opened_after = Some(r.opened_after.map_or(after, |a| a.min(after)));
            if let Some(last) = self.last_restore.as_mut().filter(|l| l.state.unfinished()) {
                last.state = RestoreState::Running;
                self.previous_restore = None;
            }
        }
    }

    /// A restore from `target` was committed as `name` with forget counter `epoch`; the
    /// restore is cleared and the store's last restore is done. Returns whether it undid a
    /// forget. An abandoned upload as the
    /// target counts as its own target.
    ///
    /// The purges of forgets made after `target` (`first` above it) and committed before
    /// the restore was asked for (counter at most the restore's `forget_epoch`) are removed:
    /// those memories are back. A purge that also holds a forget committed after the request
    /// keeps its place, so that forget is not undone. When a forget was undone, the names
    /// the store jumped back over are remembered. A restore into a remembered range puts the
    /// store back where a memory is forgotten, so its commit counts as a new forget:
    /// everything below it goes 24 to 25 hours later, with every copy made while the memory
    /// was back.
    ///
    /// A purge that is already due stays: its day is over.
    pub fn restore_committed(
        &mut self,
        target: Newest,
        name: Newest,
        epoch: u64,
        now_ms: i64,
    ) -> bool {
        let target = self.counts_as(target);
        let asked = self.restore.map_or(u64::MAX, |r| r.forget_epoch);
        let undid = self.newest_forget().is_some_and(|f| target < f);
        let back = self.left_behind.iter().any(|r| r.holds(target));
        self.fold_due(now_ms);
        self.pending_purges
            .retain(|p| p.first <= target || p.last_epoch > asked);
        self.forget_epoch = self.forget_epoch.max(epoch);
        self.arm_purge(name, epoch, now_ms);
        if undid {
            self.remember_left_behind(target, name);
        }
        if back {
            // The store is back where a memory is forgotten: this counts as a new forget.
            self.schedule_purge(name, now_ms);
        }
        self.restore = None;
        if let Some(last) = self.last_restore.as_mut().filter(|l| l.state.unfinished()) {
            last.state = RestoreState::Done;
            last.finished_ms = Some(now_ms);
        }
        // Ranges whose forgets this undid may no longer matter.
        self.fold_due(now_ms);
        undid
    }

    /// Clears the waiting restore without its commit, for `end_restore`. If an open loaded
    /// it, the names that open's container may have
    /// uploaded for it become an abandoned range, open-ended until the store's next open; a
    /// ninth range evicts the oldest (`evict_oldest`) at `now_ms`, the router's clock, or
    /// `None` off the router (the operator's cancel).
    fn abandon_restore(&mut self, now_ms: Option<i64>) {
        let Some(r) = self.restore.take() else {
            return;
        };
        if let Some(from) = r.opened_after {
            let target = self.counts_as(r.target);
            self.abandoned.push(AbandonedRange {
                from,
                to: None,
                target,
                evicted: false,
                evicted_ms: None,
            });
            self.evict_oldest(now_ms);
        }
    }

    /// Past 8 abandoned ranges whose names are kept, evicts the oldest one an open has
    /// closed, at `now_ms` (`AbandonedRange::evicted_ms`): thinning removes its names at once
    /// (`remove_at`), open still never loads them, and `drop_evicted` drops it once they are
    /// gone.
    fn evict_oldest(&mut self, now_ms: Option<i64>) {
        let kept = self.abandoned.iter().filter(|a| !a.evicted()).count();
        if kept > MAX_ABANDONED
            && let Some(a) = self
                .abandoned
                .iter_mut()
                .find(|a| !a.evicted() && a.to.is_some())
        {
            a.evicted = true;
            a.evicted_ms = now_ms;
        }
    }

    /// Drops, at `now_ms` by the router's clock, the evicted abandoned ranges of which
    /// `listed`, an open's listing, shows no name (thinning removed them), once more than
    /// the upload-link lifetime `link_ttl_ms` and `EVICTED_UPLOAD_MARGIN_MS` have passed
    /// since the eviction: until then an upload whose link was signed before it may still
    /// land, and the range keeps open skipping it and thinning removing it at once. An
    /// eviction made off the router has no time yet: it is stamped `now_ms` and kept, so
    /// another machine's clock never shortens the wait. Only evicted ones, the oldest of
    /// nine: a recent range may still receive an upload that was on its way when its
    /// restore was cleared. An open calls it after it clears a restore it drops
    /// (`abandon_restore`), so what that restore uploaded counts as its target while every
    /// range still exists.
    pub fn drop_evicted(&mut self, listed: &[SnapshotName], now_ms: i64, link_ttl_ms: i64) {
        let wait = link_ttl_ms.saturating_add(EVICTED_UPLOAD_MARGIN_MS);
        self.abandoned.retain_mut(|a| {
            if let Some(point) = a.rejected_change() {
                return !self.refused_snapshots.contains(&point);
            }
            if !a.evicted {
                return true;
            }
            let Some(evicted_ms) = a.evicted_ms else {
                a.evicted_ms = Some(now_ms);
                return true;
            };
            a.to.is_none()
                || now_ms.saturating_sub(evicted_ms) <= wait
                || listed.iter().any(|&name| a.holds(Newest::from(name)))
        });
    }

    /// Remembers the names strictly between `from` and `to`. Past 8 ranges the two oldest
    /// merge into one that covers both, which can only make more restores count as a
    /// forget, never fewer.
    fn remember_left_behind(&mut self, from: Newest, to: Newest) {
        self.left_behind.push(NameRange { from, to });
        if self.left_behind.len() > MAX_LEFT_BEHIND {
            let second = self.left_behind.remove(1);
            let first = &mut self.left_behind[0];
            first.from = first.from.min(second.from);
            first.to = first.to.max(second.to);
        }
    }

    /// The operator's restore of a snapshot below the floor, brought back from bucket
    /// versions: lowers the floor in effect at `now_ms` to `target`. It never raises the
    /// floor, and folds nothing: `now_ms` is the operator's clock, so `purge_below` and every
    /// purge due by it that lies above `target` only drop to `target`, each keeping its due
    /// time. An earlier lowered floor's return that is due by it joins those purges the
    /// same way. Such a purge the routers do not see as due yet still waits for its own
    /// time, but its undo point moves to just below `target`: only a restore of a snapshot
    /// below `target` undoes it.
    ///
    /// The old floor comes back 24 to 25 hours from now (`floor_again`), like a new forget,
    /// so the restore's commit sees that it undid forgets (and remembers the names it
    /// jumped over), and a restore that is cancelled or dropped leaves the target to go
    /// again a day later. It is kept apart from the purges of forgets: no restore takes it
    /// back, as the forgets it stands for were past their day (a restore above `target`
    /// does not bring back what lies below the old floor), and no forget's undo point
    /// moves for it.
    pub fn lower_floor(&mut self, target: Newest, now_ms: i64) {
        let Some(floor) = self.floor_at(now_ms).filter(|&f| target < f) else {
            return;
        };
        self.purge_below = self.purge_below.map(|b| b.min(target));
        for p in &mut self.pending_purges {
            if p.due_by(now_ms) && p.below > target {
                p.below = target;
                p.first = p.first.min(target);
            }
        }
        if let Some(fa) = self.floor_again.take_if(|p| p.due_by(now_ms)) {
            self.pending_purges.push(PendingPurge {
                first: fa.first.min(target),
                below: fa.below.min(target),
                ..fa
            });
        }
        let due_ms = due_after(now_ms);
        // ponytail: one slot, so an earlier lowered floor's return that is not due yet
        // merges into this one and waits for the later time, even below `target`; never
        // sooner. Keep both if a second runbook restore inside a day matters.
        let again = self.floor_again.get_or_insert(PendingPurge {
            first: floor,
            below: floor,
            due_ms: Some(due_ms),
            last_epoch: self.forget_epoch,
        });
        again.below = again.below.max(floor);
        again.first = again.below;
        again.due_ms = again.due_ms.max(Some(due_ms));
    }

    // The restore methods: `begin_restore`, `finish_restore`, `fail_restore`,
    // `expire_restore`, `cancel_restore` and `withdraw_restore`, with the operator's `ask_restore` and the
    // commit's `restore_committed` under them, are the only writers of `restore` and
    // `last_restore`, always together; `note_open` only marks the last restore running.

    /// A restore asked for at `now_ms`, with the checks of a restore request, in this order:
    /// the store is marked deleted; a restore is unfinished (`RestoreRefused::Waiting`); an
    /// undo that does not undo the store's last restore (`NotAnUndo`); past the rate (one in
    /// 5 minutes, except such an undo, and 6 an hour; a server operator's restore,
    /// `Actor::Operator`, is not held to it, and still counts); then the checks of `ask_restore`,
    /// where a target that brings forgotten memories back is refused to anyone but a person
    /// (never an API key, whatever `RestoreAsk::person` says). Nothing is written when
    /// refused.
    pub fn begin_restore(&mut self, ask: &RestoreAsk, now_ms: i64) -> Result<(), BeginRefused> {
        if self.deleted_at_ms.is_some() {
            return Err(BeginRefused::Deleted);
        }
        if self.restore.is_some() {
            return Err(RestoreRefused::Waiting.into());
        }
        if let Some(undoes) = ask.undoes
            && !self.last_restore.as_ref().is_some_and(|l| {
                l.id == undoes && l.state == RestoreState::Done && l.before == Some(ask.target)
            })
        {
            return Err(BeginRefused::NotAnUndo);
        }
        let recent = self.recent_restores(now_ms);
        let mut wait = 0;
        if ask.by != Actor::Operator
            && ask.undoes.is_none()
            && let Some(last) = recent.iter().max()
        {
            wait = wait.max(last.saturating_add(RESTORE_GAP_MS).saturating_sub(now_ms));
        }
        if ask.by != Actor::Operator
            && recent.len() >= RESTORES_PER_HOUR
            && let Some(first) = recent.iter().min()
        {
            wait = wait.max(first.saturating_add(HOUR_MS).saturating_sub(now_ms));
        }
        if wait > 0 {
            return Err(BeginRefused::RateLimited {
                retry_after_ms: wait,
            });
        }
        let person = ask.person && !matches!(ask.by, Actor::Key(_));
        let mut next = self.clone();
        let asked = next.write_restore(ask.target, ask.undo_forgets, ask.below_floor, now_ms);
        if !person
            && matches!(asked, Ok(()) | Err(RestoreRefused::UndoesForgets))
            && next.holds_forgotten(ask.target)
        {
            return Err(BeginRefused::PersonNeeded);
        }
        asked?;
        next.note_asked(ask, recent, now_ms);
        *self = next;
        Ok(())
    }

    /// The times of the store's restores in the hour before `now_ms`.
    fn recent_restores(&self, now_ms: i64) -> Vec<i64> {
        self.last_restore
            .iter()
            .flat_map(|r| r.recent_ms.iter().copied())
            .filter(|&t| now_ms.saturating_sub(t) < HOUR_MS)
            .collect()
    }

    /// Writes `ask`, just written as `restore`, as the store's last restore, waiting.
    /// `recent` are the times of the restores before it (`recent_restores`).
    fn note_asked(&mut self, ask: &RestoreAsk, mut recent: Vec<i64>, now_ms: i64) {
        recent.push(now_ms);
        recent.drain(..recent.len().saturating_sub(RESTORES_PER_HOUR));
        self.previous_restore.clone_from(&self.last_restore);
        self.last_restore = Some(StoreRestore {
            id: ask.id,
            target: ask.target,
            before: None,
            by: ask.by,
            at_ms: now_ms,
            state: RestoreState::Waiting,
            reason: None,
            forget_epoch_at_request: self.forget_epoch,
            undo_forgets: ask.undo_forgets,
            undoes: ask.undoes,
            scope_restore: ask.scope_restore,
            recent_ms: recent,
            finished_ms: None,
        });
    }

    /// The unfinished restore `id` was committed as `name` with forget counter `epoch`;
    /// `before` is the snapshot that was newest until then. In one update: `before` is
    /// marked before-restore for `retention_days` (only the 3 newest such marks stay; the
    /// oldest goes back to an ordinary snapshot), the restore is done, and the undo rules
    /// of `restore_committed` apply. Returns whether it undid a forget. The before-restore
    /// mark is never refused for a full list. Refused when `id` is not the unfinished
    /// restore.
    pub fn finish_restore(
        &mut self,
        id: Uuid,
        name: Newest,
        before: Option<Newest>,
        epoch: u64,
        now_ms: i64,
        retention_days: u32,
    ) -> Result<bool, OtherRestore> {
        let target = match (self.restore, &self.last_restore) {
            (Some(r), Some(last)) if last.id == id && last.state.unfinished() => r.target,
            _ => return Err(OtherRestore),
        };
        if let Some(before) = before {
            let until =
                now_ms.saturating_add(i64::from(retention_days).saturating_mul(MILLIS_PER_DAY));
            self.mark_before_restore(before, until, now_ms);
        }
        let undid = self.restore_committed(target, name, epoch, now_ms);
        self.previous_restore = None;
        if let Some(last) = self.last_restore.as_mut() {
            last.before = before;
        }
        self.drop_spent_marks(now_ms);
        Ok(undid)
    }

    /// The unfinished restore ends without its commit, as `Failed` with `reason`: one of
    /// `snapshot_unreadable`, `snapshot_missing`, `out_of_memory`, `format_too_new`,
    /// `key_unavailable` or `forgot_meanwhile`, and `unknown` for anything else. The text
    /// given is never stored: a container reports the reason. What the restore may have
    /// uploaded is abandoned (`abandon_restore`, at `now_ms` of the router's clock, `None`
    /// off the router).
    pub fn fail_restore(&mut self, reason: &str, now_ms: Option<i64>) {
        let known = RESTORE_FAILURES.iter().find(|&&r| r == reason);
        let reason = known.copied().unwrap_or(UNKNOWN_FAILURE);
        self.end_restore(RestoreState::Failed, Some(reason), now_ms);
    }

    /// The unfinished restore ends without its commit as `Expired`: its target fell below
    /// a forget's floor, or it waited longer than `retention.days`.
    pub fn expire_restore(&mut self, now_ms: Option<i64>) {
        self.end_restore(RestoreState::Expired, None, now_ms);
    }

    /// The unfinished restore is cancelled. Pending purges are untouched: they change only
    /// at a restore's commit.
    pub fn cancel_restore(&mut self, now_ms: Option<i64>) {
        self.end_restore(RestoreState::Cancelled, None, now_ms);
    }

    /// The restore `id` ends before its store was closed for it: the save before the close
    /// failed, or its snapshot was just removed. While it waits (no open has begun loading
    /// it), it never started and leaves no trace: `earlier`, the last restore
    /// `begin_restore` replaced, is the store's last restore again, so the restore rate is
    /// as it was and that restore can still be undone. Returns whether it was withdrawn.
    /// One an open already began loading (`Running`), another restore, or one that has
    /// ended is left alone: end a running one with `cancel_restore`.
    pub fn withdraw_restore(
        &mut self,
        id: Uuid,
        earlier: Option<StoreRestore>,
        now_ms: i64,
    ) -> bool {
        if !self
            .last_restore
            .as_ref()
            .is_some_and(|l| l.id == id && l.state == RestoreState::Waiting)
        {
            return false;
        }
        let previous = self.previous_restore.take().or(earlier);
        self.cancel_restore(Some(now_ms));
        self.last_restore = previous;
        true
    }

    fn end_restore(&mut self, state: RestoreState, reason: Option<&str>, now_ms: Option<i64>) {
        self.abandon_restore(now_ms);
        self.previous_restore = None;
        if let Some(last) = self.last_restore.as_mut().filter(|l| l.state.unfinished()) {
            last.state = state;
            last.reason = reason.map(str::to_owned);
            last.finished_ms = now_ms;
        }
    }

    // The marks. `kept_bytes` counts what kept marks hold; only these methods change it.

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
            &[],
            objects,
            retention_days,
            now,
        )
    }

    /// The marks as thinning reads them at `now_ms`.
    pub fn thin_marks(&self, now_ms: i64) -> Vec<ThinMark> {
        thin_marks(&self.marks, now_ms)
    }

    /// The mark on `name`, made (`Auto`, marked at `now_ms`) when there is none, after the
    /// marks that protect nothing are dropped (`drop_spent_marks`). Refused when the record
    /// holds `MAX_MARKS` marks or more. While it holds more (a restore's undo point took one
    /// place over, see `mark_before_restore`), a mark that could make room again (`makes_room`)
    /// is refused too, so that it stays able to; a kept or deleted mark still changes (Undo
    /// delete, a second keeper). Change keepers only through `keep` and `release`, which
    /// count `kept_bytes`.
    pub fn mark_of(&mut self, name: Newest, now_ms: i64) -> Result<&mut Mark, MarksFull> {
        self.drop_spent_marks(now_ms);
        let over = self.marks.len() > MAX_MARKS;
        match self.marks.iter().position(|m| m.name == name) {
            Some(i) if over && makes_room(&self.marks[i], now_ms) => Err(MarksFull),
            Some(i) => Ok(&mut self.marks[i]),
            None if self.marks.len() >= MAX_MARKS => Err(MarksFull),
            None => Ok(self.push_mark(name, now_ms)),
        }
    }

    fn push_mark(&mut self, name: Newest, now_ms: i64) -> &mut Mark {
        let i = self.marks.len();
        self.marks.push(Mark {
            name,
            kind: MarkKind::Auto,
            marked_ms: now_ms,
            keep_until_ms: None,
            delete_due_ms: None,
            released: false,
            keepers: Vec::new(),
            counted_bytes: 0,
            owner_charge_id: None,
            by_key: false,
        });
        &mut self.marks[i]
    }

    /// `keeper` keeps snapshot `name` (replacing an earlier keep by the same one); refused
    /// when the record holds `MAX_KEEPERS` other keepers, or there is no room for it. A keep
    /// until released takes back a delete marker (a delete, or a release that left nothing
    /// holding it): a kept snapshot is never removed for one. When it did not count before
    /// (nobody but a server operator kept it; keepers whose time is over are dropped first,
    /// with what they counted) and counts now (`Mark::counts_at`), it counts `counted_bytes`
    /// (what restoring it needs that no other kept snapshot holds already) toward
    /// `kept_bytes` from now on.
    pub fn keep(
        &mut self,
        name: Newest,
        keeper: Keeper,
        counted_bytes: u64,
        now_ms: i64,
    ) -> Result<(), MarksFull> {
        self.drop_spent_marks(now_ms);
        let held: usize = self.marks.iter().map(|m| m.keepers.len()).sum();
        let again = self
            .marks
            .iter()
            .any(|m| m.name == name && m.keepers.iter().any(|k| k.by == keeper.by));
        if held >= MAX_KEEPERS && !again {
            return Err(MarksFull);
        }
        let owner_charge_id = if self.shared { None } else { keeper.request_id };
        let mark = self.mark_of(name, now_ms)?;
        let counted = mark.counts_at(now_ms);
        mark.keepers.retain(|k| k.by != keeper.by);
        mark.keepers.push(keeper);
        if keeper.until_ms.is_none() {
            mark.delete_due_ms = None;
            mark.released = false;
        }
        if !counted && mark.counts_at(now_ms) {
            mark.counted_bytes = counted_bytes;
            mark.owner_charge_id = owner_charge_id;
            self.kept_bytes = self.kept_bytes.saturating_add(counted_bytes);
        }
        // A keeper whose time is over already, or the one it replaced, frees what it counted.
        self.drop_spent_marks(now_ms);
        Ok(())
    }

    /// `by` no longer keeps snapshot `name`; marks that protect nothing now are dropped.
    pub fn release(&mut self, name: Newest, by: KeeperId, now_ms: i64) {
        if let Some(m) = self.marks.iter_mut().find(|m| m.name == name) {
            m.keepers.retain(|k| k.by != by);
        }
        self.drop_spent_marks(now_ms);
    }

    /// Unwinds the exact keep written by a request. If it replaced a live keeper, put
    /// that keeper and the bytes it previously held back. A newer keep is left alone.
    pub fn undo_keep(
        &mut self,
        name: Newest,
        written: Keeper,
        previous: Option<ReplacedKeep>,
        now_ms: i64,
    ) {
        let Some(mark) = self.marks.iter_mut().find(|m| m.name == name) else {
            return;
        };
        let Some(index) = mark.keepers.iter().position(|k| *k == written) else {
            return;
        };
        if let Some(previous) = previous.filter(|p| p.keeper.live_at(now_ms)) {
            let counted = mark.counts_at(now_ms);
            mark.keepers[index] = previous.keeper;
            if !counted && mark.counts_at(now_ms) {
                self.kept_bytes = self
                    .kept_bytes
                    .saturating_sub(mark.counted_bytes)
                    .saturating_add(previous.counted_bytes);
                mark.counted_bytes = previous.counted_bytes;
                mark.owner_charge_id = previous.owner_charge_id;
            }
        } else {
            mark.keepers.remove(index);
        }
        self.drop_spent_marks(now_ms);
    }

    /// Assigns shared path bytes to the first charged mark that reaches each file.
    /// Incomplete listings leave the previous charges intact.
    pub fn recount_kept(&mut self, objects: &[SnapshotObject], now_ms: i64) -> Option<()> {
        use knoggin_core::snapshot::{SnapshotFile, path};
        let files: Vec<_> = objects
            .iter()
            .map(|o| SnapshotFile {
                name: o.name,
                prev: o.prev,
            })
            .collect();
        let sizes: std::collections::BTreeMap<_, _> =
            objects.iter().map(|o| (o.name, o.size_bytes)).collect();
        let mut seen = std::collections::BTreeSet::new();
        let mut charges = Vec::with_capacity(self.marks.len());
        for mark in &self.marks {
            let charge = if mark.counts_at(now_ms) {
                path(&files, mark.name.name()?)?
                    .into_iter()
                    .filter(|file| seen.insert(file.name))
                    .map(|file| sizes[&file.name])
                    .fold(0, u64::saturating_add)
            } else {
                0
            };
            charges.push(charge);
        }
        self.kept_bytes = charges.iter().copied().fold(0, u64::saturating_add);
        for (mark, charge) in self.marks.iter_mut().zip(charges) {
            mark.counted_bytes = charge;
        }
        Some(())
    }

    /// Whether a removal deadline has passed, even when a later point still uses the file.
    pub fn snapshot_removed(&self, name: Newest, now_ms: i64) -> bool {
        self.marks
            .iter()
            .any(|m| m.name == name && m.delete_due_ms.is_some_and(|due| due <= now_ms))
    }

    /// Old removal markers whose files can be checked for absence. A listed successor
    /// naming the file still needs it, even if the listing skipped the file itself.
    /// `listed_at_ms` is the time before the listing was requested.
    pub fn missing_delete_marks(
        &self,
        objects: &[SnapshotObject],
        listed_at_ms: i64,
    ) -> Vec<SnapshotName> {
        self.marks
            .iter()
            .filter_map(|m| {
                let name = m.name.name()?;
                (m.past_delete_grace(listed_at_ms)
                    && !objects
                        .iter()
                        .any(|o| o.name == name || o.prev == Some(name)))
                .then_some(name)
            })
            .collect()
    }

    /// Clears markers for the exact names confirmed absent in a follow-up lookup.
    pub fn drop_confirmed_delete_marks(&mut self, missing: &[SnapshotName], listed_at_ms: i64) {
        let mut freed = 0u64;
        self.marks.retain(|m| {
            let gone = m.past_delete_grace(listed_at_ms)
                && m.name.name().is_some_and(|name| missing.contains(&name));
            if gone {
                freed = freed.saturating_add(m.counted_bytes);
            }
            !gone
        });
        self.kept_bytes = self.kept_bytes.saturating_sub(freed);
    }

    /// Prunes expired timed set keepers without affecting any permanent path charge.
    pub fn drop_expired_set_keepers(&mut self, now_ms: i64) {
        self.marks.retain_mut(|mark| {
            let before = mark.keepers.len();
            mark.keepers
                .retain(|k| !matches!(k.by, KeeperId::Set(_)) || k.live_at(now_ms));
            mark.keepers.len() == before
                || !mark.keepers.is_empty()
                || mark.counted_bytes != 0
                || mark.delete_due_ms.is_some()
                || mark.keep_until_ms.is_some_and(|until| until > now_ms)
        });
    }

    /// Drops the marks that protect nothing at `now_ms`: below the floor, or kept by
    /// nobody and past their keep-until time. A removal marker stays while its file exists,
    /// since a later point may still use that file. Keepers
    /// whose time is over are dropped, and a mark that no longer counts (`Mark::counts_at`:
    /// nobody, or only a server operator, keeps it) no longer counts toward `kept_bytes`.
    /// Every writer of the record calls it.
    pub fn drop_spent_marks(&mut self, now_ms: i64) {
        let floor = self.floor_at(now_ms);
        let mut freed = 0u64;
        self.marks.retain_mut(|m| {
            m.keepers.retain(|k| k.live_at(now_ms));
            let below_floor = floor.is_some_and(|f| m.name < f);
            if below_floor {
                m.keepers.clear();
            }
            let protects = !below_floor
                && (!m.keepers.is_empty() || m.keep_until_ms.is_some_and(|t| now_ms < t));
            if !protects || !m.counts_at(now_ms) {
                freed = freed.saturating_add(m.counted_bytes);
                m.counted_bytes = 0;
                m.owner_charge_id = None;
            }
            protects || m.delete_due_ms.is_some()
        });
        self.kept_bytes = self.kept_bytes.saturating_sub(freed);
    }

    /// Marks `name` before-restore until `until_ms`; past `BEFORE_RESTORE_HELD` such marks
    /// the lowest names go back to `Auto`. A manual snapshot stays manual, with its own
    /// count and retention (held at least until `until_ms`): it never goes back to `Auto`.
    ///
    /// The commit never loses its undo point. Marks that protect nothing are dropped first.
    /// A new mark on a list still full takes the place of the oldest mark that is neither
    /// kept, nor due for delete, nor before-restore (a manual one goes back to thinning like
    /// an automatic one). When there is none, it takes one place over `MAX_MARKS`. While
    /// the list is over, `mark_of` refuses new marks and every change of a mark that could
    /// make room, so the new undo point stays one. The list is back at its limit when a
    /// mark stops protecting anything (any writer drops it), or at the next restore commit,
    /// which takes the place of a mark that could make room (any before-restore mark nobody
    /// keeps or deletes, oldest first, after every other). An ordinary commit does not. So
    /// the list holds at most `MAX_MARKS + 1` marks.
    fn mark_before_restore(&mut self, name: Newest, until_ms: i64, now_ms: i64) {
        // A mark that protects nothing goes first, so it makes room before a live one does.
        self.drop_spent_marks(now_ms);
        let mark = match self.marks.iter().position(|m| m.name == name) {
            Some(i) => &mut self.marks[i],
            None => {
                self.make_room(now_ms);
                self.push_mark(name, now_ms)
            }
        };
        if mark.kind != MarkKind::Manual {
            mark.kind = MarkKind::BeforeRestore;
            mark.marked_ms = now_ms;
        }
        mark.keep_until_ms = Some(mark.keep_until_ms.map_or(until_ms, |t| t.max(until_ms)));
        let mut held: Vec<Newest> = self
            .marks
            .iter()
            .filter(|m| m.kind == MarkKind::BeforeRestore)
            .map(|m| m.name)
            .collect();
        held.sort_unstable_by(|a, b| b.cmp(a));
        for old in held.into_iter().skip(BEFORE_RESTORE_HELD) {
            if let Some(m) = self.marks.iter_mut().find(|m| m.name == old) {
                m.kind = MarkKind::Auto;
                m.keep_until_ms = None;
            }
        }
    }

    /// For `mark_before_restore`: on a full list, drops the oldest mark that nobody keeps,
    /// that is not due for delete and that is not before-restore; over the list's limit,
    /// before-restore marks may go too, after every other.
    fn make_room(&mut self, now_ms: i64) {
        if self.marks.len() < MAX_MARKS {
            return;
        }
        let over = self.marks.len() > MAX_MARKS;
        let oldest = self
            .marks
            .iter()
            .enumerate()
            .filter(|(_, m)| makes_room(m, now_ms))
            .filter(|(_, m)| over || m.kind != MarkKind::BeforeRestore)
            .min_by_key(|(_, m)| (m.kind == MarkKind::BeforeRestore, m.name))
            .map(|(i, _)| i);
        if let Some(i) = oldest {
            let gone = self.marks.remove(i);
            self.kept_bytes = self.kept_bytes.saturating_sub(gone.counted_bytes);
        }
    }
}

/// Whether a restore commit may take the place of `m` on a full list (`make_room`): nobody
/// keeps it and it is not due for delete.
fn makes_room(m: &Mark, now_ms: i64) -> bool {
    !m.kept_at(now_ms) && m.delete_due_ms.is_none()
}

/// `snapshots#<store id>` / `<snapshot name>`: a snapshot's own name and note. The item
/// exists only while either is set. The lifecycle task never reads it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotText {
    /// Sealed.
    pub name: Option<Sensitive<String>>,
    /// Sealed.
    pub note: Option<Sensitive<String>>,
}

impl Record for SnapshotText {
    const SEALED: &'static [&'static str] = &["name", "note"];
}

/// What a person other than the owner is in a shared app, lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberRole {
    /// Reads and exports.
    Viewer,
    /// Also writes memories.
    Editor,
    /// An app admin: also people, keys, snapshots and the app's name.
    Admin,
}

impl MemberRole {
    /// `viewer`, `editor` or `admin`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Editor => "editor",
            Self::Admin => "admin",
        }
    }
}

/// `store-members#<store id>` / `<user id>`, and the same document at
/// `user-apps#<user id>` / `<store id>`: a person in a shared app. Both copies are written
/// in one write. The owner has none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Member {
    /// The app.
    pub store_id: StoreId,
    /// The person.
    pub user_id: UserId,
    /// Their role.
    pub role: MemberRole,
    /// When they were added.
    pub joined_ms: i64,
    /// When they got the role they have now.
    pub role_since_ms: i64,
    /// Who added them.
    pub added_by: Option<UserId>,
}

impl Record for Member {}

/// What an entry of "Changes to this app" records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppAction {
    /// The owner turned sharing on.
    SharingOn,
    /// The owner turned sharing off.
    SharingOff,
    /// Someone was added.
    MemberAdded,
    /// Someone's role changed.
    MemberRoleChanged,
    /// Someone was taken out.
    MemberRemoved,
    /// Someone left.
    MemberLeft,
    /// The app has a new owner.
    OwnerChanged,
    /// A key was made.
    KeyCreated,
    /// A key was rotated.
    KeyRotated,
    /// A key was revoked.
    KeyRevoked,
    /// The app was renamed.
    AppRenamed,
    /// The app was deleted.
    AppDeleted,
    /// The app's deletion was undone.
    AppUndeleted,
    /// A snapshot was kept.
    SnapshotKept,
    /// A snapshot is no longer kept.
    SnapshotReleased,
    /// A snapshot was deleted.
    SnapshotDeleted,
    /// A snapshot's deletion was undone.
    SnapshotUndeleted,
    /// A restore was asked for.
    RestoreStarted,
    /// A restore was undone.
    RestoreUndone,
    /// A restore was cancelled.
    RestoreCancelled,
    /// A forget was undone by a restore.
    ForgetUndone,
}

impl AppAction {
    /// The action's `snake_case` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SharingOn => "sharing_on",
            Self::SharingOff => "sharing_off",
            Self::MemberAdded => "member_added",
            Self::MemberRoleChanged => "member_role_changed",
            Self::MemberRemoved => "member_removed",
            Self::MemberLeft => "member_left",
            Self::OwnerChanged => "owner_changed",
            Self::KeyCreated => "key_created",
            Self::KeyRotated => "key_rotated",
            Self::KeyRevoked => "key_revoked",
            Self::AppRenamed => "app_renamed",
            Self::AppDeleted => "app_deleted",
            Self::AppUndeleted => "app_undeleted",
            Self::SnapshotKept => "snapshot_kept",
            Self::SnapshotReleased => "snapshot_released",
            Self::SnapshotDeleted => "snapshot_deleted",
            Self::SnapshotUndeleted => "snapshot_undeleted",
            Self::RestoreStarted => "restore_started",
            Self::RestoreUndone => "restore_undone",
            Self::RestoreCancelled => "restore_cancelled",
            Self::ForgetUndone => "forget_undone",
        }
    }
}

/// 365 days: an entry of "Changes to this app" expires this long after it was written.
pub const APP_EVENT_TTL_MS: i64 = 365 * MILLIS_PER_DAY;

/// `store-events#<store id>` / `<event id>`: one entry of a shared app's "Changes to this
/// app", written in the same write as the change it records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppEvent {
    /// A UUIDv7, so that the entries of a store sort by time.
    pub id: Uuid,
    /// When.
    pub at_ms: i64,
    /// The person who did it; `None` for the system and for a key.
    pub actor: Option<UserId>,
    /// The key that did it.
    pub actor_key: Option<Uuid>,
    /// A server admin acting on an app they are not in.
    pub as_server_admin: bool,
    /// What.
    pub action: AppAction,
    /// The person it was done to.
    pub subject: Option<UserId>,
    /// Sealed JSON: a key's name, the old and new role or name.
    pub detail: Option<Sensitive<String>>,
}

impl Record for AppEvent {
    const SEALED: &'static [&'static str] = &["detail"];
}

/// The permissions of an API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Permission {
    /// Read memories.
    #[serde(rename = "memory:read")]
    Read,
    /// Write memories.
    #[serde(rename = "memory:write")]
    Write,
    /// Rename, keep, delete and restore the store's snapshots. Only with `Write`.
    #[serde(rename = "snapshots:manage")]
    ManageSnapshots,
}

impl Permission {
    /// As in the API: `memory:read`, `memory:write`, `snapshots:manage`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "memory:read",
            Self::Write => "memory:write",
            Self::ManageSnapshots => "snapshots:manage",
        }
    }
}

/// `key#<hash of the whole key>` / `-`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiKey {
    /// The key's ID.
    pub id: Uuid,
    /// The one store it reaches.
    pub store_id: StoreId,
    /// The user the store sat under when the key was made: a hint for a one-read lookup,
    /// not trusted. The store names its user.
    pub user_id: UserId,
    /// The person who made the key, or last rotated it.
    #[serde(default)]
    pub created_by: UserId,
    /// Sealed.
    pub name: Sensitive<String>,
    /// The first 8 characters of the random part.
    pub prefix: String,
    /// `memory:read`; or with `memory:write`; or both and `snapshots:manage`.
    pub permissions: Vec<Permission>,
    /// When the key was created.
    pub created_ms: i64,
    /// When the key stops working (not the item's own expiry).
    pub key_expires_ms: i64,
    /// `YYYY-MM-DD` of the last use.
    pub last_used_day: Option<String>,
    /// Set when the key is revoked.
    pub revoked_ms: Option<i64>,
}

impl Record for ApiKey {
    const SEALED: &'static [&'static str] = &["name"];
}

/// 30 days: a key's records stay this long after it expired or was revoked.
pub const KEY_RECORD_GRACE_MS: i64 = 30 * 24 * 60 * 60 * 1000;

impl ApiKey {
    /// Whether the key works at `now`: not revoked and not expired.
    pub fn is_active(&self, now: i64) -> bool {
        self.revoked_ms.is_none() && self.key_expires_ms > now
    }

    /// The item's own expiry: 30 days after the key expired, or after it was revoked if sooner.
    pub fn item_expires_ms(&self) -> i64 {
        let end = self
            .revoked_ms
            .map_or(self.key_expires_ms, |r| r.min(self.key_expires_ms));
        end.saturating_add(KEY_RECORD_GRACE_MS)
    }
}

/// `store-keys#<store id>` / `<key id>`: the same document plus `hash`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreKey {
    /// Hex SHA-256 of the whole key, the key of its `key#` copy.
    pub hash: String,
    /// The key.
    #[serde(flatten)]
    pub key: ApiKey,
}

impl Record for StoreKey {
    const SEALED: &'static [&'static str] = &["name"];
}

/// `session#<hash of the cookie value>` / `-`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    /// Whose session.
    pub user_id: UserId,
    /// When it was created.
    pub created_ms: i64,
    /// The last request, at most a minute stale.
    pub last_seen_ms: i64,
    /// On a local install, whoever signed in (verified). Sealed.
    pub email: Option<Sensitive<String>>,
    /// On a local install, whoever signed in. Sealed.
    pub name: Option<Sensitive<String>>,
}

impl Record for Session {
    const SEALED: &'static [&'static str] = &["email", "name"];
}

/// `user-sessions#<user id>` / `<session hash>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SessionIndex {
    pub(crate) created_ms: i64,
}

impl Record for SessionIndex {}

/// A lease's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseState {
    /// No container.
    Parked,
    /// A router is handing a container the slot.
    Claiming,
    /// The container serves the slot.
    Warm,
}

/// Why a router asks a container to park.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParkReason {
    /// An urgent upgrade.
    Upgrade,
    /// The container's lifetime, or a generation that must rise.
    Lifetime,
    /// Its host drains.
    Drain,
    /// An admin restores a store.
    Restore,
    /// The account was deleted.
    Deleted,
    /// The router stops.
    Shutdown,
    /// A store it holds now belongs to another container.
    Moved,
}

/// How a warm container ended abnormally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndKind {
    /// Killed for memory.
    Memory,
    /// Any other failure.
    Failed,
}

/// One abnormal end of a lease's container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbnormalEnd {
    /// When.
    pub at_ms: i64,
    /// How.
    pub kind: EndKind,
}

/// `lease#<slot>` / `-`. A missing lease is `Lease::default()`: parked, generation 0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    /// Parked, claiming or warm.
    pub state: LeaseState,
    /// Rises with every claim; snapshot names carry it.
    pub generation: u64,
    /// The container, copied at claim time with the next four fields.
    pub container_id: Option<Uuid>,
    /// The launcher's handle.
    pub handle: Option<String>,
    /// IPv4 address and port.
    pub address: Option<String>,
    /// The container's certificate pin.
    pub cert_sha256: Option<String>,
    /// The container's build.
    pub build: Option<String>,
    /// When the state last changed.
    pub state_since_ms: i64,
    /// The router that claimed.
    pub claimed_by: Option<String>,
    park_requested: Option<ParkReason>,
    park_requested_ms: Option<i64>,
    claims: Vec<i64>,
    abnormal_ends: Vec<AbnormalEnd>,
}

impl Record for Lease {}

impl Default for Lease {
    fn default() -> Self {
        Self {
            state: LeaseState::Parked,
            generation: 0,
            container_id: None,
            handle: None,
            address: None,
            cert_sha256: None,
            build: None,
            state_since_ms: 0,
            claimed_by: None,
            park_requested: None,
            park_requested_ms: None,
            claims: Vec::new(),
            abnormal_ends: Vec::new(),
        }
    }
}

impl Lease {
    /// The generation of the next claim: the old one plus 1, or the current Unix time in
    /// seconds if that is more, so names keep rising after a restore from a backup.
    pub fn next_generation(&self, now_ms: i64) -> u64 {
        let secs = u64::try_from(now_ms.div_euclid(1000)).unwrap_or(0);
        self.generation.saturating_add(1).max(secs)
    }

    /// Changes the state. Parking also clears the park request; besides that only
    /// `withdraw_park` does.
    pub fn set_state(&mut self, state: LeaseState, now: i64) {
        if state == LeaseState::Parked {
            self.park_requested = None;
            self.park_requested_ms = None;
        }
        self.state = state;
        self.state_since_ms = now;
    }

    /// Asks the container to park. A request already there keeps its reason and time;
    /// returns whether this one was recorded.
    pub fn request_park(&mut self, reason: ParkReason, now: i64) -> bool {
        if self.park_requested.is_some() {
            return false;
        }
        self.park_requested = Some(reason);
        self.park_requested_ms = Some(now);
        true
    }

    /// Takes back a standing park request of `reason`: what it stood for was done another
    /// way. Returns whether one was taken back.
    pub fn withdraw_park(&mut self, reason: ParkReason) -> bool {
        if self.park_requested != Some(reason) {
            return false;
        }
        self.park_requested = None;
        self.park_requested_ms = None;
        true
    }

    /// The standing park request.
    pub fn park_requested(&self) -> Option<ParkReason> {
        self.park_requested
    }

    /// When the standing park request was first made.
    pub fn park_requested_ms(&self) -> Option<i64> {
        self.park_requested_ms
    }

    /// Records that this lease became warm; keeps the last 10 minutes.
    pub fn add_claim(&mut self, now: i64) {
        self.claims.retain(|&t| t > now - LEASE_WINDOW_MS);
        self.claims.push(now);
    }

    /// The claims of the last 10 minutes.
    pub fn claims(&self, now: i64) -> usize {
        self.claims
            .iter()
            .filter(|&&t| t > now - LEASE_WINDOW_MS)
            .count()
    }

    /// Records an abnormal end; keeps the last 10 minutes.
    pub fn add_abnormal_end(&mut self, now: i64, kind: EndKind) {
        self.abnormal_ends
            .retain(|e| e.at_ms > now - LEASE_WINDOW_MS);
        self.abnormal_ends.push(AbnormalEnd { at_ms: now, kind });
    }

    /// The abnormal ends of the last 10 minutes, oldest first.
    pub fn abnormal_ends(&self, now: i64) -> Vec<AbnormalEnd> {
        self.abnormal_ends
            .iter()
            .filter(|e| e.at_ms > now - LEASE_WINDOW_MS)
            .copied()
            .collect()
    }
}

/// A container's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerState {
    /// Launched, loading the model.
    Starting,
    /// In the pool.
    Ready,
    /// Serves one slot.
    Claimed,
    /// Finished; kept an hour for diagnosis.
    Gone,
}

/// Why a router stopped a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// It did not answer `status`.
    Unresponsive,
    /// A park request stood for 2 hours.
    ParkTimeout,
    /// Past its lifetime.
    Lifetime,
    /// Its host drains.
    Drain,
    /// An older build in the pool.
    Rollout,
    /// More ready containers than the target.
    Surplus,
    /// No record names it.
    Stray,
    /// It refused or missed its claim.
    ClaimFailed,
    /// No valid `hello` in time.
    LaunchFailed,
}

/// `containers` / `<container id>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Container {
    /// The Knoggin container ID.
    pub id: Uuid,
    /// The launcher's handle, once `launch` returned.
    pub handle: Option<String>,
    /// IPv4 address and port.
    pub address: Option<String>,
    /// Certificate pin.
    pub cert_sha256: Option<String>,
    /// The build its `hello` reported.
    pub build: String,
    /// What the launcher needed to start it.
    pub spec: String,
    /// Starting, ready, claimed or gone.
    pub state: ContainerState,
    /// The slot, once claimed.
    #[serde(default)]
    pub slot: Option<Slot>,
    /// The user whose container limit it counts toward: the owner of what it serves.
    #[serde(default)]
    pub charged_to: Option<UserId>,
    /// When it was claimed.
    #[serde(default)]
    pub claimed_ms: Option<i64>,
    /// When it was launched.
    pub started_ms: i64,
    /// When it is retired.
    pub retire_at_ms: i64,
    /// The host it runs on.
    pub host: Option<String>,
    stop_reason: Option<StopReason>,
    /// When it became gone.
    pub gone_ms: Option<i64>,
}

impl Record for Container {}

impl Container {
    /// A container about to be launched, in state `starting`.
    pub fn starting(id: Uuid, build: String, spec: String, now: i64, retire_at_ms: i64) -> Self {
        Self {
            id,
            handle: None,
            address: None,
            cert_sha256: None,
            build,
            spec,
            state: ContainerState::Starting,
            slot: None,
            charged_to: None,
            claimed_ms: None,
            started_ms: now,
            retire_at_ms,
            host: None,
            stop_reason: None,
            gone_ms: None,
        }
    }

    /// Records why a router stops it. The first reason stays and is never cleared;
    /// returns whether this one was recorded.
    pub fn set_stop_reason(&mut self, reason: StopReason) -> bool {
        if self.stop_reason.is_some() {
            return false;
        }
        self.stop_reason = Some(reason);
        true
    }

    /// Why a router stopped it, if one did.
    pub fn stop_reason(&self) -> Option<StopReason> {
        self.stop_reason
    }
}

/// `leader` / `reconcile`. The item expires at `until_ms`, so an expired lease is absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Leader {
    /// The leading router.
    pub router_id: String,
    /// Its build.
    pub build: String,
    /// Leadership ends unless renewed by then.
    pub until_ms: i64,
}

impl Record for Leader {}

/// A build and what the launcher needs to start it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildSpec {
    /// The release version.
    pub build: String,
    /// The ECS task definition revision; empty on one host.
    pub spec: String,
}

/// `meta` / `rollout`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rollout {
    /// The build claims use.
    pub claim: BuildSpec,
    /// The build the pool moves to.
    pub desired: BuildSpec,
    /// Containers started before this are retired.
    pub retire_before_ms: Option<i64>,
    /// Set by `admin retire-before --stop-all` while an uninstall stops every user
    /// container: no router launches one until `admin retire-before clear`.
    #[serde(default)]
    pub launches_stopped: bool,
}

impl Record for Rollout {}

/// `meta` / `field-key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FieldKeyRecord {
    #[serde(flatten)]
    pub(crate) key: WrappedFieldKey,
    /// The field key before, only while a key rotation runs.
    #[serde(default)]
    pub(crate) previous: Option<WrappedFieldKey>,
}

/// A wrapped field key: the blob in base64url and the master key that wraps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WrappedFieldKey {
    pub(crate) wrapped_key: String,
    pub(crate) kek_id: String,
}

impl Record for FieldKeyRecord {}

/// `meta` / `schema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Schema {
    pub(crate) version: u64,
}

impl Record for Schema {}

/// `meta` / `rotation`: the state keys that a key rotation which has not finished seals
/// records under, by `seal::item_key_id`. Sealed under the key the database was under when
/// the rotation started, and emptied when the rotation seals the schema record again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RotationMarker {
    #[serde(default)]
    pub(crate) targets: Vec<String>,
}

impl Record for RotationMarker {}

/// `{ "user_id" }`: the sign-in index and the store ID index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UserRef {
    pub(crate) user_id: UserId,
}

impl Record for UserRef {}

/// `{ "store_id" }`: the store name item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoreRef {
    pub(crate) store_id: StoreId,
}

impl Record for StoreRef {}
