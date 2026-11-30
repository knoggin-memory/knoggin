// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot names (`<generation:010>-<sequence:010>`) and `thin`, the rule for which
//! snapshots of a store are retained.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::Serialize;

use crate::time::{MILLIS_PER_DAY, Timestamp};

/// The largest generation or sequence a name can hold: 10 decimal digits.
const MAX_NUMBER: u64 = 9_999_999_999;
const DIGITS: usize = 10;
/// The extension of a snapshot file or object.
const EXTENSION: &str = ".kgs";
/// The extension of a snapshot file that is still being written.
const TEMP_EXTENSION: &str = ".kgs.tmp";

/// Why a text or a number is not a snapshot name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    /// Not two groups of 10 decimal digits joined by `-` (with `.kgs` for a file name).
    #[error("not a snapshot name")]
    Malformed,
    /// A generation or a sequence of 10,000,000,000 or more.
    #[error("generation and sequence must be below 10,000,000,000")]
    TooLarge,
}

/// `<generation>-<sequence>`, each zero-padded to 10 digits so that names sort as text
/// in the same order as `(generation, sequence)`. The newest snapshot is the highest name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SnapshotName {
    generation: u64,
    sequence: u64,
}

impl SnapshotName {
    /// A name; refuses numbers of 10,000,000,000 or more, as every writer must.
    pub const fn new(generation: u64, sequence: u64) -> Result<Self, NameError> {
        if generation > MAX_NUMBER || sequence > MAX_NUMBER {
            return Err(NameError::TooLarge);
        }
        Ok(Self {
            generation,
            sequence,
        })
    }

    /// Lease generation on the server; open counter locally.
    pub const fn generation(self) -> u64 {
        self.generation
    }

    /// Counts up within a generation.
    pub const fn sequence(self) -> u64 {
        self.sequence
    }

    /// `<name>.kgs`: the local file name, and the last part of the object key
    /// `stores/<store id>/snap/<name>.kgs`.
    pub fn file_name(self) -> String {
        format!("{self}{EXTENSION}")
    }

    /// `<name>.kgs.tmp`: the local file a snapshot is written to before it is linked.
    pub fn temp_file_name(self) -> String {
        format!("{self}{TEMP_EXTENSION}")
    }

    /// Parses `<name>.kgs`; anything else (a `.tmp` file, a stray file) is `Malformed`.
    pub fn from_file_name(file_name: &str) -> Result<Self, NameError> {
        file_name
            .strip_suffix(EXTENSION)
            .ok_or(NameError::Malformed)?
            .parse()
    }
}

impl fmt::Display for SnapshotName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:010}-{:010}", self.generation, self.sequence)
    }
}

impl FromStr for SnapshotName {
    type Err = NameError;

    /// Exactly `dddddddddd-dddddddddd`; a shorter, unpadded form is refused, because it
    /// would not sort correctly as text.
    fn from_str(text: &str) -> Result<Self, NameError> {
        let (g, s) = text.split_once('-').ok_or(NameError::Malformed)?;
        let number = |part: &str| {
            if part.len() == DIGITS && part.bytes().all(|b| b.is_ascii_digit()) {
                part.parse::<u64>().map_err(|_| NameError::Malformed)
            } else {
                Err(NameError::Malformed)
            }
        };
        Self::new(number(g)?, number(s)?)
    }
}

/// One stored snapshot as a listing shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotObject {
    /// Its name.
    pub name: SnapshotName,
    /// When the bucket or the file system last wrote it. Only places it in a window.
    pub last_modified: Timestamp,
}

/// Why `thin` retains a snapshot. When several apply, the first rule in `thin`'s order is
/// given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetainedBecause {
    /// The highest name, or the one the store's record names as newest.
    Newest,
    /// The target of a restore that waits.
    Restore,
    /// A person chose to keep it.
    Pinned,
    /// Taken on request, inside its keep-until time.
    Manual,
    /// The newest snapshot before a restore, inside its keep-until time.
    BeforeRestore,
    /// Deleted, and its 24 hours are not over yet.
    Deleted,
    /// The highest name below a forget that is not due yet: what restoring undoes it from.
    Undo,
    /// Another retained snapshot needs it. Only incremental snapshots give it.
    Chain,
    /// The highest name of a 10-minute window within the last hour.
    LastHour,
    /// The highest name of an hour within the last 24 hours.
    Hourly,
    /// The highest name of a UTC day within the last `retention.days` days.
    Daily,
}

impl RetainedBecause {
    /// The label of the snapshot lists (`retainedBecause`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Newest => "newest",
            Self::Restore => "restore",
            Self::Pinned => "pinned",
            Self::Manual => "manual",
            Self::BeforeRestore => "before_restore",
            Self::Deleted => "deleted",
            Self::Undo => "undo",
            Self::Chain => "chain",
            Self::LastHour => "last_hour",
            Self::Hourly => "hourly",
            Self::Daily => "daily",
        }
    }
}

const MINUTE_MS: i64 = 60_000;
/// One hour in milliseconds.
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
/// How long a forget or a snapshot delete can be undone: older snapshots are removed 24 to
/// 25 hours after it. Not a setting.
pub const UNDO_WINDOW_MS: i64 = 24 * HOUR_MS;

/// What kind of mark a snapshot carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkKind {
    /// A person chose to keep it.
    Pinned,
    /// Taken on request.
    Manual,
    /// The newest snapshot before a restore.
    BeforeRestore,
}

/// A mark a person or the system put on a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    /// The snapshot.
    pub name: SnapshotName,
    /// What kind.
    pub kind: MarkKind,
    /// For `Manual` and `BeforeRestore`: retained until then.
    pub keep_until_ms: Option<i64>,
    /// Set when the snapshot was deleted: removed from then on.
    pub delete_at_ms: Option<i64>,
}

/// A listed snapshot that a restore cleared without its commit uploaded. Open never loads
/// it, so it is never the store's newest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbandonedName {
    /// The snapshot.
    pub name: SnapshotName,
    /// When the forgets its memories hold fall due: removed from then on, whatever else
    /// would keep it. `None` when it holds no forgotten memory.
    pub remove_at_ms: Option<i64>,
}

/// What `thin` needs besides the listing, built from the store's record at the caller's
/// `now`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ThinRules<'a> {
    /// The newest snapshot the record names.
    pub newest: Option<SnapshotName>,
    /// The target of a restore that waits.
    pub restore: Option<SnapshotName>,
    /// The floor (`StoreRecord::floor_at(now)`): nothing below it is retained.
    pub floor: Option<SnapshotName>,
    /// `first` of each purge that is not due yet.
    pub pending: &'a [SnapshotName],
    /// Marks on snapshots.
    pub marks: &'a [Mark],
    /// The listed snapshots that restores cleared without their commit uploaded.
    pub abandoned: &'a [AbandonedName],
    /// `retention.days`.
    pub retention_days: u32,
}

impl ThinRules<'_> {
    /// Rules 0 to 8 of [`thin`] for each of `names`: `Some(Some(label))` retained,
    /// `Some(None)` removed, `None` where none of them decides. The local backend's own
    /// thinning applies the same rules before its own.
    pub fn decide(
        &self,
        names: &[SnapshotName],
        now: Timestamp,
    ) -> Vec<Option<Option<RetainedBecause>>> {
        let now = now.millis();
        let abandoned = |name: SnapshotName| self.abandoned.iter().find(|a| a.name == name);
        // An abandoned upload is never the store's state: neither its newest nor an undo
        // point.
        let kept: Vec<SnapshotName> = names
            .iter()
            .copied()
            .filter(|n| abandoned(*n).is_none())
            .collect();
        let highest = kept.iter().max().copied();
        // The undo point of each pending purge: the highest name below its first forget.
        let undo: Vec<SnapshotName> = self
            .pending
            .iter()
            .filter_map(|first| kept.iter().filter(|n| *n < first).max().copied())
            .collect();
        names
            .iter()
            .map(|&name| {
                let marks = || self.marks.iter().filter(move |m| m.name == name);
                let deleted_at = marks().filter_map(|m| m.delete_at_ms).min();
                if abandoned(name).is_some_and(|a| a.remove_at_ms.is_some_and(|t| t <= now)) {
                    return Some(None);
                }
                if Some(name) == highest || Some(name) == self.newest {
                    return Some(Some(RetainedBecause::Newest));
                }
                if self.floor.is_some_and(|f| name < f) {
                    return Some(None);
                }
                if deleted_at.is_some_and(|t| t <= now) {
                    return Some(None);
                }
                if Some(name) == self.restore {
                    return Some(Some(RetainedBecause::Restore));
                }
                if marks().any(|m| m.kind == MarkKind::Pinned) {
                    return Some(Some(RetainedBecause::Pinned));
                }
                if deleted_at.is_some() {
                    return Some(Some(RetainedBecause::Deleted));
                }
                if undo.contains(&name) {
                    return Some(Some(RetainedBecause::Undo));
                }
                marks()
                    .filter(|m| m.keep_until_ms.is_some_and(|t| now < t))
                    .find_map(|m| match m.kind {
                        MarkKind::Manual => Some(Some(RetainedBecause::Manual)),
                        MarkKind::BeforeRestore => Some(Some(RetainedBecause::BeforeRestore)),
                        MarkKind::Pinned => None,
                    })
            })
            .collect()
    }
}

/// The thinning rule of the server's lifecycle task: one label per object, or `None` for
/// an object the next run deletes. For each object the first rule that applies decides:
///
/// 0. uploaded by a restore cleared without its commit, and the forgets its memories hold
///    are due: removed;
/// 1. the highest name that is not such an upload, or the recorded `newest`: `newest`
///    (even below unrecorded higher names, and even when a floor lies above everything);
/// 2. below the floor: removed, whatever else would keep it;
/// 3. deleted, and its time has come: removed;
/// 4. the restore target: `restore`;
/// 5. pinned: `pinned`;
/// 6. deleted, and its time has not come: `deleted`;
/// 7. the highest name below the first forget of a purge that is not due, uploads of a
///    restore cleared without its commit left out: `undo`;
/// 8. manual or before-restore, inside its keep-until time: `manual`, `before_restore`;
/// 9. the windows: of the last hour (`now - 60 min < t <= now`) the highest name of each
///    10-minute window, of the last 24 hours the highest of each hour, and the highest of
///    each UTC day of today and the `retention_days - 1` days before; else removed.
///
/// Windows follow the UTC clock. `last_modified` only places an object in a window; within
/// a window the highest name wins, so a late upload never pushes out a higher name. A
/// `last_modified` after `now` (a clock ahead) counts as `now`.
pub fn thin(
    objects: &[SnapshotObject],
    rules: &ThinRules<'_>,
    now: Timestamp,
) -> Vec<Option<RetainedBecause>> {
    let names: Vec<SnapshotName> = objects.iter().map(|o| o.name).collect();
    let decided = rules.decide(&names, now);
    let now = now.millis();
    let today = now.div_euclid(MILLIS_PER_DAY);
    let windows = |t: i64| {
        let t = t.min(now);
        let age = now.saturating_sub(t);
        let day = t.div_euclid(MILLIS_PER_DAY);
        [
            (age < HOUR_MS).then(|| (RetainedBecause::LastHour, t.div_euclid(10 * MINUTE_MS))),
            (age < 24 * HOUR_MS).then(|| (RetainedBecause::Hourly, t.div_euclid(HOUR_MS))),
            (today.saturating_sub(day) < i64::from(rules.retention_days))
                .then_some((RetainedBecause::Daily, day)),
        ]
    };
    let mut best: BTreeMap<(RetainedBecause, i64), SnapshotName> = BTreeMap::new();
    for o in objects {
        for key in windows(o.last_modified.millis()).into_iter().flatten() {
            let top = best.entry(key).or_insert(o.name);
            *top = (*top).max(o.name);
        }
    }
    objects
        .iter()
        .zip(decided)
        .map(|(o, decided)| {
            decided.unwrap_or_else(|| {
                windows(o.last_modified.millis())
                    .into_iter()
                    .flatten()
                    .find(|key| best.get(key) == Some(&o.name))
                    .map(|(why, _)| why)
            })
        })
        .collect()
}
