// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot names (`<generation:010>-<sequence:010>`), the file names of full copies and
//! change files, the path of a point, and `thin`, the rule for which snapshots of a store
//! are retained.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::time::{MILLIS_PER_DAY, Timestamp};

/// The largest generation or sequence a name can hold: 10 decimal digits.
const MAX_NUMBER: u64 = 9_999_999_999;
const DIGITS: usize = 10;
/// The extension of a snapshot file or object.
const EXTENSION: &str = ".kgs";
/// The extension of a snapshot file that is still being written.
const TEMP_EXTENSION: &str = ".kgs.tmp";
/// The extension of a change file.
const CHANGE_EXTENSION: &str = ".kgc";

/// Why a text or a number is not a snapshot name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    /// Not two groups of 10 decimal digits joined by `-` (with `.kgs` for a file name, or
    /// two such names joined by `.` with `.kgc`).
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

/// A snapshot file as its name tells it: a full copy, `<name>.kgs`, or a change file built
/// on `prev`, `<name>.<prev>.kgc`. A listing alone gives every file's place in a chain,
/// without reading anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SnapshotFile {
    /// Its name; unique across both kinds.
    pub name: SnapshotName,
    /// The file it is built on; `None` for a full copy.
    pub prev: Option<SnapshotName>,
}

impl SnapshotFile {
    /// The local file name, and the last part of the object key.
    pub fn file_name(self) -> String {
        match self.prev {
            None => self.name.file_name(),
            Some(prev) => format!("{}.{prev}{CHANGE_EXTENSION}", self.name),
        }
    }

    /// Parses either shape strictly; anything else is `Malformed`. Whether `prev` lies
    /// below the name is for [`path`] to judge.
    pub fn from_file_name(file_name: &str) -> Result<Self, NameError> {
        let Some(rest) = file_name.strip_suffix(CHANGE_EXTENSION) else {
            return Ok(Self {
                name: SnapshotName::from_file_name(file_name)?,
                prev: None,
            });
        };
        let (name, prev) = rest.split_once('.').ok_or(NameError::Malformed)?;
        Ok(Self {
            name: name.parse()?,
            prev: Some(prev.parse()?),
        })
    }
}

/// The path of `point` in `files`, full copy first: the full copy, then each change file up
/// to `point`, in the order they apply. `None` when a file on the way is missing or its
/// name is listed twice, or a `prev` is not below its file's name.
pub fn path(files: &[SnapshotFile], point: SnapshotName) -> Option<Vec<SnapshotFile>> {
    let mut out: Vec<SnapshotFile> = path_indexes(files, &files_by_name(files), point)?
        .into_iter()
        .map(|i| files[i])
        .collect();
    out.reverse();
    Some(out)
}

/// The indexes of a listing's files, by name.
type FilesByName = BTreeMap<SnapshotName, Vec<usize>>;

fn files_by_name(files: &[SnapshotFile]) -> FilesByName {
    let mut by_name = FilesByName::new();
    for (i, f) in files.iter().enumerate() {
        by_name.entry(f.name).or_default().push(i);
    }
    by_name
}

/// The indexes of the path of `point`, from it down to its full copy: the file named
/// `point`, the file it names as `prev`, and so on. `None` under the same conditions as
/// [`path`].
fn path_indexes(
    files: &[SnapshotFile],
    by_name: &FilesByName,
    point: SnapshotName,
) -> Option<Vec<usize>> {
    let one = |name: SnapshotName| match by_name.get(&name).map(Vec::as_slice) {
        Some(&[i]) => Some(i),
        _ => None,
    };
    let mut at = one(point)?;
    let mut out = vec![at];
    while let Some(prev) = files[at].prev {
        if prev >= files[at].name {
            return None;
        }
        at = one(prev)?;
        out.push(at);
    }
    Some(out)
}

/// One stored snapshot file as a listing shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotObject {
    /// Its name.
    pub name: SnapshotName,
    /// The file it was built on; `None` for a full copy, which holds the whole store.
    pub prev: Option<SnapshotName>,
    /// When the bucket or the file system last wrote it. Places it in a window, and dates a
    /// file that `thin` cannot place on a path.
    pub last_modified: Timestamp,
    /// Its size in bytes.
    pub size_bytes: u64,
}

/// Why `thin` retains a snapshot. When several apply, the first rule in `thin`'s order is
/// given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetainedBecause {
    /// The highest name, or the one the store's record names as newest.
    Newest,
    /// The target of a restore that is not finished.
    Restore,
    /// Someone keeps it.
    Pinned,
    /// Taken on request, inside its keep-until time.
    Manual,
    /// The newest snapshot before a restore, inside its keep-until time.
    BeforeRestore,
    /// Deleted, and its 24 hours are not over yet.
    Deleted,
    /// The highest name below a forget that is not due yet: what restoring undoes it from.
    Undo,
    /// A retained snapshot is built on it.
    Chain,
    /// It cannot be placed on a path yet (a file it was built on is missing, or its name is
    /// listed twice), and it is less than 24 hours old or holds a window that no point holds.
    Waiting,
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
            Self::Waiting => "waiting",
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
/// How long a file that cannot be placed on a path waits before it is removed.
const WAITING_MS: i64 = 24 * HOUR_MS;
/// How many before-restore marks retain their snapshot: those of the newest names.
pub const BEFORE_RESTORE_HELD: usize = 3;

/// What kind of mark a snapshot carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkKind {
    /// Made by the store's own saves; marked only to be kept or deleted.
    Auto,
    /// Taken on request.
    Manual,
    /// The newest snapshot before a restore.
    BeforeRestore,
}

/// A mark on a snapshot, as thinning reads it at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    /// The snapshot.
    pub name: SnapshotName,
    /// What kind.
    pub kind: MarkKind,
    /// Someone keeps it.
    pub kept: bool,
    /// For `Manual` and `BeforeRestore`: retained until then.
    pub keep_until_ms: Option<i64>,
    /// Set when the snapshot was deleted: removed from then on.
    pub delete_due_ms: Option<i64>,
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
    /// The target of a restore that is not finished.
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
    /// `Some(None)` removed, `None` where none of them decides. `points[i]` says whether
    /// that file is a point.
    /// Only points are the highest point or an undo point; the other rules read names.
    fn decide_points(
        &self,
        names: &[SnapshotName],
        points: &[bool],
        now: i64,
    ) -> Vec<Option<Option<RetainedBecause>>> {
        let abandoned = |name: SnapshotName| self.abandoned.iter().find(|a| a.name == name);
        // An abandoned upload is never the store's state: neither its newest nor an undo
        // point.
        let own: Vec<SnapshotName> = names
            .iter()
            .zip(points)
            .filter(|&(n, &point)| point && abandoned(*n).is_none())
            .map(|(n, _)| *n)
            .collect();
        let highest = own.iter().max().copied();
        // The undo point of each pending purge: the highest point below its first forget.
        let undo: Vec<SnapshotName> = self
            .pending
            .iter()
            .filter_map(|first| own.iter().filter(|n| *n < first).max().copied())
            .collect();
        // The before-restore marks that still retain: inside their time, the newest few.
        let mut before: Vec<SnapshotName> = self
            .marks
            .iter()
            .filter(|m| m.kind == MarkKind::BeforeRestore)
            .filter(|m| m.keep_until_ms.is_some_and(|t| now < t))
            .map(|m| m.name)
            .collect();
        before.sort_unstable_by(|a, b| b.cmp(a));
        before.dedup();
        before.truncate(BEFORE_RESTORE_HELD);
        names
            .iter()
            .zip(points)
            .map(|(&name, &point)| {
                let marks = || self.marks.iter().filter(move |m| m.name == name);
                let delete_due = marks().filter_map(|m| m.delete_due_ms).min();
                let below_floor = self.floor.is_some_and(|f| name < f);
                if abandoned(name).is_some_and(|a| a.remove_at_ms.is_some_and(|t| t <= now)) {
                    return Some(None);
                }
                if (point && Some(name) == highest) || Some(name) == self.newest {
                    return Some(Some(RetainedBecause::Newest));
                }
                if Some(name) == self.restore && !below_floor {
                    return Some(Some(RetainedBecause::Restore));
                }
                if below_floor || delete_due.is_some_and(|t| t <= now) {
                    return Some(None);
                }
                if marks().any(|m| m.kept) {
                    return Some(Some(RetainedBecause::Pinned));
                }
                if delete_due.is_some() {
                    return Some(Some(RetainedBecause::Deleted));
                }
                if undo.contains(&name) {
                    return Some(Some(RetainedBecause::Undo));
                }
                if marks()
                    .any(|m| m.kind == MarkKind::Manual && m.keep_until_ms.is_some_and(|t| now < t))
                {
                    return Some(Some(RetainedBecause::Manual));
                }
                if before.contains(&name) {
                    return Some(Some(RetainedBecause::BeforeRestore));
                }
                None
            })
            .collect()
    }
}

/// The files of a listing by name, and the path of each file that is a point (see
/// [`path_indexes`]). A file is a point when every file on that path is listed exactly once,
/// each `prev` names a lower name, and the path of a file at or above `floor` stays at or
/// above it.
fn paths(
    objects: &[SnapshotObject],
    floor: Option<SnapshotName>,
) -> (FilesByName, Vec<Option<Vec<usize>>>) {
    let files: Vec<SnapshotFile> = objects
        .iter()
        .map(|o| SnapshotFile {
            name: o.name,
            prev: o.prev,
        })
        .collect();
    let by_name = files_by_name(&files);
    let paths = files
        .iter()
        .map(|f| {
            // Names fall along a path, so its last file, the full copy, is its lowest.
            path_indexes(&files, &by_name, f.name).filter(|p| {
                floor.is_none_or(|floor| {
                    f.name < floor || p.last().is_some_and(|&j| files[j].name >= floor)
                })
            })
        })
        .collect();
    (by_name, paths)
}

/// The thinning rule of the server's lifecycle task: one label per file, or `None` for a
/// file the next run deletes.
///
/// Step 1. For each file the first rule that applies decides:
///
/// 0. uploaded by a restore cleared without its commit, and the forgets its memories hold
///    are due: removed;
/// 1. the highest point that is not such an upload, or the recorded `newest`: `newest`
///    (even below unrecorded higher names, and even when a floor lies above everything);
/// 2. the restore target, and not below the floor: `restore`;
/// 3. below the floor: removed, kept snapshots too (a forget beats a keep);
/// 4. deleted, and its time has come: removed;
/// 5. kept: `pinned`;
/// 6. deleted, and its time has not come: `deleted`;
/// 7. the highest point below the first forget of a purge that is not due, uploads of a
///    restore cleared without its commit left out: `undo`;
/// 8. manual inside its keep-until time: `manual`; one of the 3 newest before-restore
///    marks inside its keep-until time: `before_restore`;
/// 9. for a point, the windows: of the last hour (`now - 60 min < t <= now`) the highest
///    point of each 10-minute window, of the last 24 hours the highest of each hour, and
///    the highest of each UTC day of today and the `retention_days - 1` days before; else
///    removed.
///
/// A point is a file whose path (the file, the file it names as `prev`, and so on down to
/// a full copy) is complete, with every name on it listed once, and, for a file at or above
/// the floor, stays at or above the floor.
///
/// Step 2. Every file on the path of a retained point that has no label gets `chain`.
///
/// Step 3. Safety rules that override "removed", for a file that is not a point and that no
/// rule removed: it gets `waiting` while a window lasts that it would win as a point (it is
/// the highest of the window's points and such files), up to `retention_days`, and otherwise
/// until it is 24 hours old. It pushes out no point: the window's highest point keeps its
/// label. Every listed file the recorded newest, a retained restore
/// target or another retained file that is not a point is built on gets `chain`, whether or
/// not its path is complete; below the floor only the recorded newest's do, so nothing else
/// keeps a file that a forget removes. The caller deletes the removed files highest name
/// first, so a pass that stops half-way leaves no file that a remaining one is built on
/// missing.
///
/// Windows follow the UTC clock. `last_modified` only places a file in a window; within a
/// window the highest name wins, so a late upload never pushes out a higher name. A
/// `last_modified` after `now` (a clock ahead) counts as `now`.
pub fn thin(
    objects: &[SnapshotObject],
    rules: &ThinRules<'_>,
    now: Timestamp,
) -> Vec<Option<RetainedBecause>> {
    thin_protecting(objects, rules, now, &[])
}

/// Thinning with additional in-use paths, all subject to the forget floor.
pub fn thin_protecting(
    objects: &[SnapshotObject],
    rules: &ThinRules<'_>,
    now: Timestamp,
    protected: &[SnapshotName],
) -> Vec<Option<RetainedBecause>> {
    let (by_name, paths) = paths(objects, rules.floor);
    let points: Vec<bool> = paths.iter().map(Option::is_some).collect();
    let names: Vec<SnapshotName> = objects.iter().map(|o| o.name).collect();
    let now = now.millis();
    let decided = rules.decide_points(&names, &points, now);
    let today = now.div_euclid(MILLIS_PER_DAY);
    let age = |t: Timestamp| now.saturating_sub(t.millis().min(now));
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
    for o in objects
        .iter()
        .zip(&points)
        .filter(|(_, p)| **p)
        .map(|(o, _)| o)
    {
        for key in windows(o.last_modified.millis()).into_iter().flatten() {
            let top = best.entry(key).or_insert(o.name);
            *top = (*top).max(o.name);
        }
    }
    // The windows that a file no rule decided, and that is not a point, would win as one: it
    // is the highest of the window's points and such files. It waits while the window
    // lasts, and the window's highest point keeps its label too, so a full copy missing from
    // one listing removes none of its chain's window points, nor the points it pushes back.
    let mut orphans = best.clone();
    for o in objects
        .iter()
        .zip(points.iter().zip(&decided))
        .filter(|(_, (p, d))| !**p && d.is_none())
        .map(|(o, _)| o)
    {
        for key in windows(o.last_modified.millis()).into_iter().flatten() {
            let top = orphans.entry(key).or_insert(o.name);
            *top = (*top).max(o.name);
        }
    }
    let wins = |top: &BTreeMap<(RetainedBecause, i64), SnapshotName>, o: &SnapshotObject| {
        windows(o.last_modified.millis())
            .into_iter()
            .flatten()
            .find(|key| top.get(key) == Some(&o.name))
            .map(|(why, _)| why)
    };
    let mut labels: Vec<Option<RetainedBecause>> = objects
        .iter()
        .zip(&decided)
        .zip(&points)
        .map(|((o, decided), point)| match decided {
            Some(label) => *label,
            None if *point => wins(&best, o),
            None => wins(&orphans, o).map(|_| RetainedBecause::Waiting),
        })
        .collect();
    // Step 2: the paths of retained points.
    let retained: Vec<usize> = (0..objects.len())
        .filter(|&i| labels[i].is_some())
        .collect();
    for i in retained {
        for &j in paths[i].iter().flatten().skip(1) {
            labels[j].get_or_insert(RetainedBecause::Chain);
        }
    }
    // Step 3: what the recorded newest, a retained restore target and every other retained
    // file that is not a point (a kept or waiting one whose full copy is missing from this
    // listing or lies below the floor) are built on. Only the recorded newest's walk passes
    // the floor: the store opens from it.
    let restore = rules.restore.filter(|r| {
        names
            .iter()
            .zip(&labels)
            .any(|(n, l)| n == r && l.is_some())
    });
    let unplaced = (0..objects.len())
        .filter(|&i| !points[i] && labels[i].is_some())
        .map(|i| names[i]);
    let mut todo: Vec<(SnapshotName, bool)> = rules
        .newest
        .map(|n| (n, true))
        .into_iter()
        .chain(
            restore
                .into_iter()
                .chain(unplaced)
                .chain(protected.iter().copied())
                .map(|n| (n, false)),
        )
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    while let Some((name, past_floor)) = todo.pop() {
        let below_floor = rules.floor.is_some_and(|f| name < f);
        if (below_floor && !past_floor) || !seen.insert((name, past_floor)) {
            continue;
        }
        for &i in by_name.get(&name).into_iter().flatten() {
            labels[i].get_or_insert(RetainedBecause::Chain);
            todo.extend(objects[i].prev.map(|p| (p, past_floor)));
        }
    }
    // Step 3: a file that is not a point waits, unless a rule removed it.
    for (i, o) in objects.iter().enumerate() {
        if !points[i]
            && decided[i].is_none()
            && labels[i].is_none()
            && age(o.last_modified) < WAITING_MS
        {
            labels[i] = Some(RetainedBecause::Waiting);
        }
    }
    labels
}
