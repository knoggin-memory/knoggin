// SPDX-License-Identifier: AGPL-3.0-only
//! Chain selection from one listing, and the bounded state used to grant writes without
//! scanning the bucket again.

use std::collections::BTreeMap;

use knoggin_core::snapshot::{ChainPolicy, ChainStats, SnapshotFile, SnapshotName, SnapshotObject};
use knoggin_state::record::{ChainFigures, Newest, SnapshotGrant, SnapshotWriter, StoreRecord};

pub(super) const MAX_LINKS: usize = ChainPolicy::BROKER.max_change_files as usize + 1;
pub(super) const MAX_GENERATIONS: u32 = match ChainPolicy::BROKER.max_generations {
    Some(max) => max,
    None => unreachable!(),
};

pub(super) fn file(o: SnapshotObject) -> SnapshotFile {
    SnapshotFile {
        name: o.name,
        prev: o.prev,
    }
}

pub(super) fn grant(file: SnapshotFile) -> SnapshotGrant {
    SnapshotGrant {
        name: file.name.into(),
        prev: file.prev.map(Newest::from),
    }
}

pub(super) type Path = Vec<SnapshotObject>;

pub(super) struct Listing {
    // A name shared by different objects cannot be followed unambiguously.
    by_name: BTreeMap<SnapshotName, Option<SnapshotObject>>,
}

impl Listing {
    pub(super) fn new(objects: &[SnapshotObject]) -> Self {
        let mut by_name = BTreeMap::new();
        for &object in objects {
            by_name
                .entry(object.name)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(object));
        }
        Self { by_name }
    }

    pub(super) fn path(&self, tip: SnapshotName) -> Option<Path> {
        let mut at = tip;
        let mut out = Vec::new();
        let mut generations = 1;
        loop {
            let object = (*self.by_name.get(&at)?)?;
            out.push(object);
            match object.prev {
                None => {
                    out.reverse();
                    return Some(out);
                }
                Some(prev) if prev < at && out.len() < MAX_LINKS => {
                    generations += u32::from(prev.generation() != at.generation());
                    if generations > MAX_GENERATIONS {
                        return None;
                    }
                    at = prev;
                }
                Some(_) => return None,
            }
        }
    }

    pub(super) fn eligible_path(&self, record: &StoreRecord, tip: SnapshotName) -> Option<Path> {
        self.path(tip)
            .filter(|path| !record.snapshot_path_rejected(path.iter().map(|object| object.name)))
    }

    /// A normal open may adopt an exact, uncommitted upload of the previous writer.
    /// Once an open picks its path, the previous writer's other grants stop being
    /// candidates, even if a signed upload lands later. The recovered path stays
    /// eligible across subsequent opens until a newer commit or an explicit fallback.
    pub(super) fn normal(
        &self,
        record: &StoreRecord,
        grants: &[SnapshotGrant],
        after: Option<SnapshotName>,
        now_ms: i64,
    ) -> Result<(Path, Vec<SnapshotGrant>), ()> {
        let newest = record.newest.and_then(Newest::name);
        let floor = record.floor_at(now_ms).and_then(Newest::name);
        let abandoned = |name: SnapshotName| record.abandoned(name.into());
        let committed = newest
            .map(|n| self.eligible_path(record, n).ok_or(()))
            .transpose()?;
        if committed
            .as_ref()
            .is_some_and(|path| path.iter().any(|o| abandoned(o.name)))
        {
            return Err(());
        }
        let writer = record.snapshot_writer.as_ref();
        let before_restore_writes = record.restore.and_then(|r| r.opened_after);
        let mut chosen = None;
        let mut candidates = Vec::new();
        for (&name, &object) in self.by_name.iter().rev() {
            if after.is_some_and(|a| name >= a)
                || newest.is_some_and(|n| name < n)
                || abandoned(name)
            {
                continue;
            }
            if Some(name) == newest {
                if chosen.is_none() {
                    chosen = committed;
                }
                break;
            }
            let Some(object) = object else { continue };
            if before_restore_writes.is_some_and(|boundary| Newest::from(name) > boundary) {
                continue;
            }
            let signed = grant(file(object));
            let eligible = match writer {
                // Standalone files written before upload provenance was recorded.
                None => object.prev.is_none(),
                Some(w) => {
                    w.recovered == Some(signed)
                        || grants.contains(&signed)
                        || w.candidates.contains(&signed)
                }
            };
            if !eligible {
                continue;
            }
            let Some(path) = self.eligible_path(record, name) else {
                continue;
            };
            if floor.is_some_and(|f| path[0].name < f) || path.iter().any(|o| abandoned(o.name)) {
                continue;
            }
            if object.prev.is_some() && newest.is_some_and(|n| !path.iter().any(|o| o.name == n)) {
                continue;
            }
            if chosen.is_none() {
                chosen = Some(path);
            }
            candidates.push(signed);
            // Initial open plus up to three corruption fallbacks. Observe these files
            // now so an old, still-in-flight upload cannot become a fallback later.
            if candidates.len() == 4 {
                break;
            }
        }
        if let Some(path) = chosen {
            return Ok((path, candidates));
        }
        if newest.is_some()
            || floor.is_some()
            || after.is_some()
            || writer.is_none() && self.by_name.iter().any(|(&n, _)| !abandoned(n))
        {
            return Err(());
        }
        Ok((Vec::new(), Vec::new()))
    }
}

pub(super) fn figures(path: &[SnapshotObject]) -> Option<ChainFigures> {
    let (base, changes) = path.split_first()?;
    let mut stats = appended(None, base.name, base.size_bytes);
    for change in changes {
        stats = appended(Some(stats), change.name, change.size_bytes);
    }
    Some(stats)
}

pub(super) fn appended(
    parent: Option<ChainFigures>,
    name: SnapshotName,
    size: u64,
) -> ChainFigures {
    let tip = name.into();
    match parent {
        None => ChainFigures {
            base: tip,
            tip,
            base_bytes: size,
            change_bytes: 0,
            change_files: 0,
            generations: 1,
        },
        Some(p) => ChainFigures {
            tip,
            change_bytes: p.change_bytes.saturating_add(size),
            change_files: p.change_files.saturating_add(1),
            generations: p
                .generations
                .saturating_add(u32::from(p.tip.generation != name.generation())),
            ..p
        },
    }
}

pub(super) fn stats(f: ChainFigures) -> ChainStats {
    ChainStats {
        base_bytes: f.base_bytes,
        change_bytes: f.change_bytes,
        change_files: f.change_files,
        generations: f.generations,
    }
}

pub(super) fn bytes(path: &[SnapshotObject]) -> u64 {
    path.iter()
        .map(|o| o.size_bytes)
        .fold(0, u64::saturating_add)
}

pub(super) fn parent(writer: &SnapshotWriter, prev: SnapshotName) -> Option<ChainFigures> {
    [writer.head, writer.previous]
        .into_iter()
        .flatten()
        .find(|f| f.tip.name() == Some(prev))
}

#[cfg(test)]
mod tests {
    use super::*;
    use knoggin_core::Timestamp;
    use knoggin_state::record::StoreKind;

    #[test]
    fn normal_recovery_keeps_independent_grants_on_both_sides_of_a_refused_change() {
        let name = |g, s| SnapshotName::new(g, s).unwrap();
        let (base, earlier, rejected, dependent, later) =
            (name(1, 1), name(2, 1), name(2, 2), name(2, 3), name(2, 4));
        let object = |name, prev| SnapshotObject {
            name,
            prev,
            last_modified: Timestamp::from_millis(0),
            size_bytes: 1,
        };
        let objects = [
            object(base, None),
            object(earlier, Some(base)),
            object(rejected, Some(base)),
            object(dependent, Some(rejected)),
            object(later, Some(base)),
        ];
        let mut record = StoreRecord::new(
            knoggin_core::StoreId::default(),
            knoggin_core::UserId::default(),
            StoreKind::Personal,
            "personal".into(),
            0,
        );
        record.newest = Some(base.into());
        record.snapshot_writer = Some(SnapshotWriter {
            first: earlier.into(),
            head: figures(&objects[..1]),
            previous: None,
            must_full: false,
            recovered: None,
            recovered_verified: false,
            candidates: Vec::new(),
            rejected_change: Some(rejected.into()),
        });
        record.remember_rejected_change(rejected.into(), 0);
        let grants: Vec<_> = objects[1..].iter().copied().map(file).map(grant).collect();
        let listing = Listing::new(&objects);
        let (path, candidates) = listing.normal(&record, &grants, None, 0).unwrap();
        assert_eq!(path, [objects[0], objects[4]]);
        assert_eq!(candidates, [grants[3], grants[0]]);
        let (path, _) = listing.normal(&record, &grants, Some(later), 0).unwrap();
        assert_eq!(path, [objects[0], objects[1]]);
    }

    #[test]
    fn paths_stop_at_the_generation_and_file_bounds() {
        let name = |g, s| SnapshotName::new(g, s).unwrap();
        let object = |name, prev| SnapshotObject {
            name,
            prev,
            last_modified: Timestamp::from_millis(0),
            size_bytes: 1,
        };
        let generations: Vec<_> = (1..=34)
            .map(|g| object(name(g, 1), (g > 1).then(|| name(g - 1, 1))))
            .collect();
        let listed = Listing::new(&generations);
        assert_eq!(listed.path(name(33, 1)).unwrap().len(), 33);
        assert!(listed.path(name(34, 1)).is_none());
        let files: Vec<_> = (1..=514)
            .map(|s| object(name(1, s), (s > 1).then(|| name(1, s - 1))))
            .collect();
        let listed = Listing::new(&files);
        assert_eq!(listed.path(name(1, 513)).unwrap().len(), 513);
        assert!(listed.path(name(1, 514)).is_none());
    }
}
