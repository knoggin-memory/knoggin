// SPDX-License-Identifier: AGPL-3.0-only
//! The restore and mark methods of the store record: what a restore request checks, how a
//! restore ends, and how marks count toward the kept bytes and leave again.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use knoggin_core::{StoreId, UserId};
use knoggin_state::record::{
    AbandonedRange, Actor, BeginRefused, Keeper, KeeperId, MAX_KEEPERS, MAX_MARKS, Mark, MarkKind,
    MarksFull, NameRange, Newest, NotCommitted, OtherRestore, PendingPurge, RESTORE_GAP_MS,
    RestoreAsk, RestoreDrop, RestoreRefused, RestoreState, StoreKind, StoreRecord,
};
use uuid::Uuid;

const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;
/// 2023-11-14T22:10:00Z.
const T0: i64 = 1_699_999_800_000;

fn n(generation: u64, sequence: u64) -> Newest {
    Newest {
        generation,
        sequence,
    }
}

/// A store whose newest snapshot is 1-9.
fn record() -> StoreRecord {
    let mut r = StoreRecord::new(
        StoreId::from_uuid(Uuid::now_v7()),
        UserId::from_uuid(Uuid::now_v7()),
        StoreKind::Personal,
        "Personal".into(),
        T0,
    );
    r.newest = Some(n(1, 9));
    r
}

fn ask(target: Newest) -> RestoreAsk {
    RestoreAsk {
        id: Uuid::now_v7(),
        target,
        by: Actor::Local,
        person: true,
        undo_forgets: false,
        below_floor: false,
        undoes: None,
        scope_restore: None,
    }
}

fn keeper(by: KeeperId) -> Keeper {
    Keeper {
        by,
        operator: false,
        at_ms: T0,
        until_ms: None,
        request_id: None,
    }
}

#[test]
fn a_restore_request_writes_both_fields_and_refuses_a_second_one() {
    let mut r = record();
    let a = ask(n(1, 3));
    r.begin_restore(&a, T0).unwrap();
    assert_eq!(r.restore.unwrap().target, n(1, 3));
    let last = r.last_restore.clone().unwrap();
    assert_eq!(
        (last.id, last.state, last.at_ms, last.recent_ms),
        (a.id, RestoreState::Waiting, T0, vec![T0])
    );
    let before = r.clone();
    assert_eq!(
        r.begin_restore(&ask(n(1, 4)), T0 + HOUR),
        Err(BeginRefused::Refused(RestoreRefused::Waiting))
    );
    assert_eq!(r, before, "nothing written when refused");
}

#[test]
fn a_store_marked_deleted_takes_no_restore() {
    let mut r = record();
    r.deleted_at_ms = Some(T0);
    assert_eq!(
        r.begin_restore(&ask(n(1, 3)), T0),
        Err(BeginRefused::Deleted)
    );
}

#[test]
fn one_restore_in_five_minutes_and_six_an_hour() {
    let mut r = record();
    let first = ask(n(1, 3));
    r.begin_restore(&first, T0).unwrap();
    r.note_open(n(2, 1), true);
    r.finish_restore(first.id, n(2, 1), Some(n(1, 9)), 0, T0, 7)
        .unwrap();
    assert_eq!(
        r.begin_restore(&ask(n(1, 4)), T0 + MIN),
        Err(BeginRefused::RateLimited {
            retry_after_ms: RESTORE_GAP_MS - MIN
        })
    );
    // The undo of the last restore skips the five minutes.
    let undo = RestoreAsk {
        undoes: Some(first.id),
        ..ask(n(1, 9))
    };
    r.begin_restore(&undo, T0 + MIN).unwrap();
    r.cancel_restore(Some(T0 + MIN));
    for i in 2..6 {
        r.begin_restore(&ask(n(1, 4)), T0 + i * 6 * MIN).unwrap();
        r.cancel_restore(Some(T0 + i * 6 * MIN));
    }
    // Six within the hour: the seventh waits until the first is an hour old.
    let at = T0 + 40 * MIN;
    assert_eq!(
        r.begin_restore(&ask(n(1, 4)), at),
        Err(BeginRefused::RateLimited {
            retry_after_ms: T0 + HOUR - at
        })
    );
    r.begin_restore(&ask(n(1, 4)), T0 + HOUR).unwrap();
    assert_eq!(r.last_restore.unwrap().recent_ms.len(), 6);
}

/// A restore withdrawn before its store was closed never started: the restore it replaced
/// is the store's last again, so a retry right away is not held back and an undo can be
/// asked again. One an open already began loading is not withdrawn: it is cancelled and
/// still counts.
#[test]
fn a_withdrawn_restore_leaves_no_trace() {
    let mut r = record();
    let first = ask(n(1, 3));
    r.begin_restore(&first, T0).unwrap();
    assert!(r.withdraw_restore(first.id, None, T0 + MIN));
    assert_eq!((&r.last_restore, r.restore), (&None, None));
    r.begin_restore(&first, T0 + MIN).unwrap();
    r.note_open(n(2, 1), true);
    r.finish_restore(first.id, n(2, 1), Some(n(1, 9)), 0, T0 + MIN, 7)
        .unwrap();
    let done = r.last_restore.clone();
    let undo = RestoreAsk {
        undoes: Some(first.id),
        ..ask(n(1, 9))
    };
    r.begin_restore(&undo, T0 + 2 * MIN).unwrap();
    // Another restore's ID is left alone.
    assert!(!r.withdraw_restore(first.id, done.clone(), T0 + 2 * MIN));
    assert_eq!(r.last_restore.as_ref().unwrap().id, undo.id);
    assert!(r.withdraw_restore(undo.id, done.clone(), T0 + 2 * MIN));
    assert_eq!((&r.last_restore, r.restore), (&done, None));
    assert_eq!(r.last_restore.as_ref().unwrap().recent_ms, vec![T0 + MIN]);
    // The undo is asked again and opened: it began loading, so it is not withdrawn and
    // still runs; cancelled, it counts.
    r.begin_restore(&undo, T0 + 3 * MIN).unwrap();
    r.note_open(n(3, 1), true);
    let running = r.clone();
    assert!(!r.withdraw_restore(undo.id, done.clone(), T0 + 3 * MIN));
    assert_eq!(r, running);
    assert_eq!(
        r.last_restore.as_ref().map(|l| l.state),
        Some(RestoreState::Running)
    );
    r.cancel_restore(Some(T0 + 3 * MIN));
    let last = r.last_restore.clone().unwrap();
    assert_eq!(
        (
            last.id,
            last.state,
            last.finished_ms,
            last.recent_ms,
            r.restore.is_some()
        ),
        (
            undo.id,
            RestoreState::Cancelled,
            Some(T0 + 3 * MIN),
            vec![T0 + MIN, T0 + 3 * MIN],
            false
        )
    );
    // One that has ended is left alone.
    assert!(!r.withdraw_restore(undo.id, done, T0 + 4 * MIN));
    assert_eq!(r.last_restore.unwrap().id, undo.id);
}

#[test]
fn a_restarted_restore_driver_can_withdraw_and_restore_the_previous_undo() {
    let mut r = record();
    let first = ask(n(1, 3));
    r.begin_restore(&first, T0).unwrap();
    r.note_open(n(2, 1), true);
    r.finish_restore(first.id, n(2, 1), Some(n(1, 9)), 0, T0, 7)
        .unwrap();
    let previous = r.last_restore.clone();
    let undo = RestoreAsk {
        undoes: Some(first.id),
        ..ask(n(1, 9))
    };
    r.begin_restore(&undo, T0 + MIN).unwrap();

    let mut r: StoreRecord = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
    assert!(r.withdraw_restore(undo.id, None, T0 + MIN));
    assert_eq!(r.last_restore, previous);
    assert!(r.restore.is_none());
    r.begin_restore(&undo, T0 + MIN).unwrap();
}

#[test]
fn kept_paths_charge_each_file_once_and_transfers_released_charges() {
    use knoggin_core::Timestamp;
    use knoggin_core::snapshot::SnapshotObject;

    let mut r = record();
    let keeper = keeper(KeeperId::Local);
    let names = [n(1, 1), n(1, 2), n(2, 1)];
    let objects: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, name)| SnapshotObject {
            name: name.name().unwrap(),
            prev: i.checked_sub(1).and_then(|j| names[j].name()),
            last_modified: Timestamp::from_millis(T0),
            size_bytes: 100 + i as u64,
        })
        .collect();
    r.keep(names[1], keeper, 0, T0).unwrap();
    r.keep(names[2], keeper, 0, T0).unwrap();
    r.recount_kept(&objects, T0).unwrap();
    assert_eq!(r.kept_bytes, 303);
    assert_eq!(
        r.marks.iter().map(|m| m.counted_bytes).collect::<Vec<_>>(),
        [201, 102]
    );
    assert!(
        r.recount_kept(&objects[1..], T0).is_none(),
        "missing shared base"
    );
    assert_eq!(r.kept_bytes, 303);
    r.release(names[1], keeper.by, T0);
    r.recount_kept(&objects, T0).unwrap();
    assert_eq!(r.kept_bytes, 303);
    r.release(names[2], keeper.by, T0);
    r.recount_kept(&objects, T0).unwrap();
    assert_eq!(r.kept_bytes, 0);
}

#[test]
fn only_a_person_brings_forgotten_memories_back() {
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    for by in [
        Actor::Key(Uuid::now_v7()),
        Actor::User(UserId::from_uuid(Uuid::now_v7())),
    ] {
        for undo_forgets in [false, true] {
            let key = RestoreAsk {
                by,
                person: false,
                undo_forgets,
                ..ask(n(1, 3))
            };
            assert_eq!(
                r.clone().begin_restore(&key, T0 + MIN),
                Err(BeginRefused::PersonNeeded)
            );
        }
    }
    // A key may restore a snapshot from after the forget.
    let key = RestoreAsk {
        by: Actor::Key(Uuid::now_v7()),
        person: false,
        ..ask(n(1, 6))
    };
    r.clone().begin_restore(&key, T0 + MIN).unwrap();
    // A person must confirm.
    assert_eq!(
        r.clone().begin_restore(&ask(n(1, 3)), T0 + MIN),
        Err(BeginRefused::Refused(RestoreRefused::UndoesForgets))
    );
    let yes = RestoreAsk {
        undo_forgets: true,
        ..ask(n(1, 3))
    };
    r.begin_restore(&yes, T0 + MIN).unwrap();
    assert!(r.last_restore.unwrap().undo_forgets);
}

#[test]
fn below_the_floor_is_refused_before_the_person_check() {
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    let key = RestoreAsk {
        person: false,
        ..ask(n(1, 3))
    };
    assert_eq!(
        r.begin_restore(&key, T0 + 2 * DAY),
        Err(BeginRefused::Refused(RestoreRefused::BelowFloor))
    );
}

#[test]
fn a_restore_finishes_only_by_its_own_id_and_marks_what_it_replaced() {
    let mut r = record();
    let a = ask(n(1, 3));
    r.begin_restore(&a, T0).unwrap();
    r.note_open(n(2, 1), true);
    assert_eq!(
        r.last_restore.as_ref().unwrap().state,
        RestoreState::Running
    );
    assert_eq!(
        r.finish_restore(Uuid::now_v7(), n(2, 1), Some(n(1, 9)), 0, T0 + MIN, 7),
        Err(OtherRestore)
    );
    assert_eq!(
        r.finish_restore(a.id, n(2, 1), Some(n(1, 9)), 0, T0 + MIN, 7),
        Ok(false)
    );
    assert_eq!(r.restore, None);
    let last = r.last_restore.clone().unwrap();
    assert_eq!(
        (last.state, last.before),
        (RestoreState::Done, Some(n(1, 9)))
    );
    let mark = &r.marks[0];
    assert_eq!(
        (mark.name, mark.kind, mark.keep_until_ms),
        (n(1, 9), MarkKind::BeforeRestore, Some(T0 + MIN + 7 * DAY))
    );
    // Finished: a second finish is refused.
    assert_eq!(
        r.finish_restore(a.id, n(2, 2), Some(n(2, 1)), 0, T0 + 2 * MIN, 7),
        Err(OtherRestore)
    );
}

#[test]
fn only_three_before_restore_marks_are_held() {
    let mut r = record();
    let mut now = T0;
    for g in 2..=5 {
        let a = ask(n(1, 3));
        r.begin_restore(&a, now).unwrap();
        let before = r.newest.unwrap();
        r.finish_restore(a.id, n(g, 1), Some(before), 0, now, 7)
            .unwrap();
        r.newest = Some(n(g, 1));
        now += 10 * MIN;
    }
    let mut held: Vec<Newest> = r
        .marks
        .iter()
        .filter(|m| m.kind == MarkKind::BeforeRestore)
        .map(|m| m.name)
        .collect();
    held.sort();
    assert_eq!(held, [n(2, 1), n(3, 1), n(4, 1)]);
    // The oldest went back to an ordinary snapshot that nobody keeps: dropped.
    assert!(r.marks.iter().all(|m| m.name != n(1, 9)));
}

#[test]
fn a_failed_cancelled_or_expired_restore_clears_the_waiting_one() {
    for (end, state, reason) in [
        (0, RestoreState::Failed, Some("snapshot_missing")),
        (1, RestoreState::Cancelled, None),
        (2, RestoreState::Expired, None),
    ] {
        let mut r = record();
        r.begin_restore(&ask(n(1, 3)), T0).unwrap();
        match end {
            0 => r.fail_restore("snapshot_missing", Some(T0)),
            1 => r.cancel_restore(Some(T0)),
            _ => r.expire_restore(Some(T0)),
        }
        assert_eq!(r.restore, None);
        let last = r.last_restore.unwrap();
        assert_eq!((last.state, last.reason.as_deref()), (state, reason));
    }
    // Ending an ended restore changes nothing.
    let mut r = record();
    r.begin_restore(&ask(n(1, 3)), T0).unwrap();
    r.cancel_restore(Some(T0));
    r.fail_restore("snapshot_missing", Some(T0));
    assert_eq!(r.last_restore.unwrap().state, RestoreState::Cancelled);
}

#[test]
fn a_keep_counts_its_bytes_once_and_a_release_gives_them_back() {
    let mut r = record();
    let user = KeeperId::User(UserId::from_uuid(Uuid::now_v7()));
    let set = KeeperId::Set(Uuid::now_v7());
    r.keep(n(1, 4), keeper(user), 100, T0).unwrap();
    assert_eq!(r.kept_bytes, 100);
    // A second keeper of a kept snapshot adds nothing; the same keeper again replaces.
    r.keep(n(1, 4), keeper(set), 100, T0).unwrap();
    r.keep(n(1, 4), keeper(user), 100, T0).unwrap();
    assert_eq!((r.kept_bytes, r.marks[0].keepers.len()), (100, 2));
    r.keep(n(1, 5), keeper(user), 30, T0).unwrap();
    assert_eq!(r.kept_bytes, 130);
    r.release(n(1, 4), user, T0);
    assert_eq!(r.kept_bytes, 130, "the set still keeps it");
    r.release(n(1, 4), set, T0);
    assert_eq!(r.kept_bytes, 30);
    assert!(r.marks.iter().all(|m| m.name != n(1, 4)), "dropped");
    let thin = r.thin_marks(T0);
    assert_eq!((thin.len(), thin[0].kept), (1, true));
}

#[test]
fn a_keep_takes_back_a_delete_marker_and_a_timed_keep_does_not() {
    let mut r = record();
    // Released with nothing else holding it, then kept again.
    let released = r.mark_of(n(1, 2), T0).unwrap();
    released.delete_due_ms = Some(T0 + DAY);
    released.released = true;
    r.keep(n(1, 2), keeper(KeeperId::Local), 10, T0).unwrap();
    let m = r.marks.iter().find(|m| m.name == n(1, 2)).unwrap();
    assert_eq!((m.delete_due_ms, m.released), (None, false));
    // Deleted, then kept: the keep wins.
    r.mark_of(n(1, 3), T0).unwrap().delete_due_ms = Some(T0 + DAY);
    r.keep(n(1, 3), keeper(KeeperId::Local), 10, T0).unwrap();
    let m = r.marks.iter().find(|m| m.name == n(1, 3)).unwrap();
    assert_eq!(m.delete_due_ms, None);
    // A set that holds it for a while leaves the delete in place.
    r.mark_of(n(1, 4), T0).unwrap().delete_due_ms = Some(T0 + DAY);
    let timed = Keeper {
        until_ms: Some(T0 + HOUR),
        ..keeper(KeeperId::Set(Uuid::now_v7()))
    };
    r.keep(n(1, 4), timed, 10, T0).unwrap();
    let m = r.marks.iter().find(|m| m.name == n(1, 4)).unwrap();
    assert_eq!(m.delete_due_ms, Some(T0 + DAY));
}

#[test]
fn a_restore_notes_when_it_finished() {
    let mut r = record();
    r.begin_restore(&ask(n(1, 3)), T0).unwrap();
    r.cancel_restore(Some(T0 + MIN));
    assert_eq!(r.last_restore.unwrap().finished_ms, Some(T0 + MIN));
}

#[test]
fn marks_that_protect_nothing_are_dropped() {
    let mut r = record();
    let user = KeeperId::User(UserId::from_uuid(Uuid::now_v7()));
    // A set that is not kept keeps until its time.
    let until = Keeper {
        until_ms: Some(T0 + HOUR),
        ..keeper(KeeperId::Set(Uuid::now_v7()))
    };
    r.keep(n(1, 2), until, 10, T0).unwrap();
    // Manual until a day from now.
    let manual = r.mark_of(n(1, 3), T0).unwrap();
    manual.kind = MarkKind::Manual;
    manual.keep_until_ms = Some(T0 + DAY);
    // Deleted, due in a day; and kept below a forget.
    r.mark_of(n(1, 6), T0).unwrap().delete_due_ms = Some(T0 + DAY);
    r.keep(n(1, 4), keeper(user), 50, T0).unwrap();
    r.note_forget(n(1, 5), 1, T0, true);
    assert_eq!(r.kept_bytes, 50);
    let timed = r.marks.iter().find(|m| m.name == n(1, 2)).unwrap();
    assert!(timed.kept_at(T0));
    assert_eq!(timed.counted_bytes, 0);
    r.drop_spent_marks(T0 + MIN);
    assert_eq!(r.marks.len(), 4);
    // The timed keeper's mark goes without affecting the independently kept point.
    r.drop_spent_marks(T0 + HOUR);
    assert_eq!(r.kept_bytes, 50);
    assert!(r.marks.iter().all(|m| m.name != n(1, 2)));
    // The forget's day ends: below the floor nothing is kept, kept or not.
    let due = r.pending_purges[0].due_ms.unwrap();
    r.drop_spent_marks(due);
    assert_eq!(r.kept_bytes, 0);
    assert_eq!(
        r.marks.iter().map(|m| m.name).collect::<Vec<_>>(),
        [n(1, 6)]
    );
    // The grace hour protects an in-flight delete. A file on a retained path still
    // needs its marker after that hour, even though it no longer represents a point.
    assert!(r.missing_delete_marks(&[], T0 + DAY + HOUR).is_empty());
    let name = n(1, 6).name().unwrap();
    r.drop_confirmed_delete_marks(&[name], T0 + DAY + HOUR);
    r.drop_spent_marks(T0 + DAY + HOUR);
    assert_eq!(r.marks.len(), 1);
    r.drop_spent_marks(T0 + DAY + HOUR + 1);
    let file = knoggin_core::snapshot::SnapshotObject {
        name,
        prev: Some(n(1, 5).name().unwrap()),
        last_modified: knoggin_core::Timestamp::from_millis(T0),
        size_bytes: 1,
    };
    let later = T0 + DAY + HOUR + 1;
    assert!(r.missing_delete_marks(&[file], later).is_empty());
    let successor = knoggin_core::snapshot::SnapshotObject {
        name: n(1, 7).name().unwrap(),
        prev: Some(name),
        ..file
    };
    assert!(r.missing_delete_marks(&[successor], later).is_empty());
    assert!(r.snapshot_removed(n(1, 6), later));
    assert_eq!(r.missing_delete_marks(&[], later), [name]);
    r.drop_confirmed_delete_marks(&[name], later);
    assert!(r.marks.is_empty());
}

#[test]
fn a_new_mark_past_the_limit_is_refused() {
    let mut r = record();
    for s in 0..MAX_MARKS as u64 {
        r.mark_of(n(1, s + 1), T0).unwrap().keep_until_ms = Some(T0 + HOUR);
    }
    assert_eq!(r.mark_of(n(2, 1), T0).err(), Some(MarksFull));
    assert_eq!(
        r.keep(n(2, 1), keeper(KeeperId::Local), 1, T0),
        Err(MarksFull)
    );
    // An existing mark is still found.
    assert!(r.mark_of(n(1, 1), T0).is_ok());
    // Once those protect nothing, they make room.
    r.mark_of(n(2, 1), T0 + HOUR).unwrap();
    assert_eq!(r.marks.len(), 1);
}

#[test]
fn a_keep_after_an_expired_keeper_counts_only_the_live_keep() {
    let mut r = record();
    let set = Keeper {
        until_ms: Some(T0 + HOUR),
        ..keeper(KeeperId::Set(Uuid::now_v7()))
    };
    r.keep(n(1, 4), set, 10, T0).unwrap();
    assert_eq!(r.kept_bytes, 0);
    assert!(r.marks[0].kept_at(T0));
    assert!(!r.marks[0].counts_at(T0));
    // The set's time is over, and no writer dropped it yet.
    let user = KeeperId::User(UserId::from_uuid(Uuid::now_v7()));
    r.keep(n(1, 4), keeper(user), 50, T0 + 2 * HOUR).unwrap();
    assert_eq!(r.kept_bytes, 50, "only the live keep counts");
    assert_eq!(r.marks[0].keepers.len(), 1);
    r.release(n(1, 4), user, T0 + 2 * HOUR);
    assert_eq!(r.kept_bytes, 0);
    assert!(r.marks.is_empty());
    // A keeper whose time is over already counts nothing.
    let late = Keeper {
        until_ms: Some(T0),
        ..keeper(KeeperId::Set(Uuid::now_v7()))
    };
    r.keep(n(1, 5), late, 70, T0 + MIN).unwrap();
    assert_eq!(r.kept_bytes, 0);
    // The same keeper keeping again for a shorter time that is over gives the bytes back.
    r.keep(n(1, 6), keeper(user), 20, T0).unwrap();
    let ended = Keeper {
        until_ms: Some(T0 + MIN),
        ..keeper(user)
    };
    r.keep(n(1, 6), ended, 20, T0 + 2 * MIN).unwrap();
    assert_eq!(r.kept_bytes, 0);
}

#[test]
fn a_manual_snapshot_stays_manual_through_later_restores() {
    let mut r = record();
    let manual = r.mark_of(n(1, 9), T0).unwrap();
    manual.kind = MarkKind::Manual;
    manual.keep_until_ms = Some(T0 + 7 * DAY);
    let mut now = T0 + MIN;
    for g in 2..=5 {
        let a = ask(n(1, 3));
        r.begin_restore(&a, now).unwrap();
        let before = r.newest.unwrap();
        r.finish_restore(a.id, n(g, 1), Some(before), 0, now, 7)
            .unwrap();
        r.newest = Some(n(g, 1));
        now += 10 * MIN;
    }
    let mark = r.marks.iter().find(|m| m.name == n(1, 9)).unwrap();
    assert_eq!(
        (mark.kind, mark.marked_ms, mark.keep_until_ms),
        (MarkKind::Manual, T0, Some(T0 + MIN + 7 * DAY))
    );
    let mut held: Vec<Newest> = r
        .marks
        .iter()
        .filter(|m| m.kind == MarkKind::BeforeRestore)
        .map(|m| m.name)
        .collect();
    held.sort();
    assert_eq!(held, [n(2, 1), n(3, 1), n(4, 1)]);
}

#[test]
fn an_undo_undoes_only_the_last_done_restore_back_to_its_before() {
    let done = |r: &mut StoreRecord, at: i64| {
        let a = ask(n(1, 3));
        r.begin_restore(&a, at).unwrap();
        r.note_open(n(2, 1), true);
        r.finish_restore(a.id, n(2, 1), Some(n(1, 9)), 0, at, 7)
            .unwrap();
        r.newest = Some(n(2, 1));
        a.id
    };
    let undo = |id, target| RestoreAsk {
        undoes: Some(id),
        ..ask(target)
    };
    // Not done: cancelled.
    let mut r = record();
    let a = ask(n(1, 3));
    r.begin_restore(&a, T0).unwrap();
    r.cancel_restore(Some(T0));
    assert_eq!(
        r.begin_restore(&undo(a.id, n(1, 9)), T0 + MIN),
        Err(BeginRefused::NotAnUndo)
    );
    // Done, but the target is not its before.
    let mut r = record();
    let id = done(&mut r, T0);
    assert_eq!(
        r.clone().begin_restore(&undo(id, n(1, 2)), T0 + MIN),
        Err(BeginRefused::NotAnUndo)
    );
    // Not the store's last: a retry after the undo.
    let first = undo(id, n(1, 9));
    r.begin_restore(&first, T0 + MIN).unwrap();
    r.note_open(n(3, 1), true);
    r.finish_restore(first.id, n(3, 1), Some(n(2, 1)), 0, T0 + MIN, 7)
        .unwrap();
    assert_eq!(
        r.begin_restore(&undo(id, n(1, 9)), T0 + 2 * MIN),
        Err(BeginRefused::NotAnUndo)
    );
    // The undo of the undo is one.
    r.begin_restore(&undo(first.id, n(2, 1)), T0 + 3 * MIN)
        .unwrap();
}

#[test]
fn an_api_key_is_never_a_person() {
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    let key = RestoreAsk {
        by: Actor::Key(Uuid::now_v7()),
        person: true,
        undo_forgets: true,
        ..ask(n(1, 3))
    };
    assert_eq!(
        r.begin_restore(&key, T0 + MIN),
        Err(BeginRefused::PersonNeeded)
    );
    assert_eq!(r.restore, None);
}

#[test]
fn the_operators_restore_and_a_commit_keep_both_fields_together() {
    // The operator's restore is the store's last restore too, and counts toward the rate.
    let mut r = record();
    r.ask_restore(n(1, 3), false, false, T0).unwrap();
    let last = r.last_restore.clone().unwrap();
    assert_eq!(
        (last.by, last.target, last.state, last.recent_ms),
        (Actor::Operator, n(1, 3), RestoreState::Waiting, vec![T0])
    );
    r.note_open(n(2, 1), true);
    // A commit that matches the restore by its target finishes the last restore.
    r.restore_committed(n(1, 3), n(2, 1), 1, T0 + MIN);
    assert_eq!(r.restore, None);
    assert_eq!(r.last_restore.clone().unwrap().state, RestoreState::Done);
    assert!(matches!(
        r.begin_restore(&ask(n(1, 4)), T0 + 2 * MIN),
        Err(BeginRefused::RateLimited { .. })
    ));
    // And an operator's restore is finished by the ID it was given.
    r.ask_restore(n(1, 4), false, false, T0 + HOUR).unwrap();
    let id = r.last_restore.as_ref().unwrap().id;
    r.finish_restore(id, n(3, 1), Some(n(2, 1)), 1, T0 + HOUR, 7)
        .unwrap();
    assert_eq!(r.last_restore.unwrap().state, RestoreState::Done);
}

/// A server operator's restore is not held to the store's restore rate, and still counts
/// toward it for everyone else.
#[test]
fn an_operators_restore_skips_the_rate_and_counts() {
    let mut r = record();
    let operator = |target| RestoreAsk {
        by: Actor::Operator,
        ..ask(target)
    };
    for i in 0..8 {
        r.begin_restore(&operator(n(1, 3)), T0 + i * MIN).unwrap();
        r.cancel_restore(Some(T0 + i * MIN));
    }
    assert_eq!(r.last_restore.as_ref().unwrap().recent_ms.len(), 6);
    assert!(matches!(
        r.begin_restore(&ask(n(1, 3)), T0 + 9 * MIN),
        Err(BeginRefused::RateLimited { .. })
    ));
    r.begin_restore(&operator(n(1, 3)), T0 + 9 * MIN).unwrap();
}

/// A server operator's keep counts against nobody: it adds no kept bytes, a person's keep
/// of the same snapshot does, and once only the operator keeps it again, its bytes are
/// freed while it stays kept.
#[test]
fn an_operators_keep_counts_against_nobody() {
    let mut r = record();
    let person = keeper(KeeperId::User(UserId::from_uuid(Uuid::now_v7())));
    let operator = Keeper {
        operator: true,
        ..keeper(KeeperId::User(UserId::from_uuid(Uuid::now_v7())))
    };
    r.keep(n(1, 3), operator, 100, T0).unwrap();
    assert_eq!(r.kept_bytes, 0);
    assert!(r.marks[0].kept_at(T0) && !r.marks[0].counts_at(T0));
    r.keep(n(1, 3), person, 100, T0).unwrap();
    assert_eq!(r.kept_bytes, 100);
    r.release(n(1, 3), person.by, T0 + MIN);
    assert_eq!(r.kept_bytes, 0);
    assert!(r.marks[0].kept_at(T0 + MIN));
}

#[test]
fn undoing_a_keep_preserves_a_newer_keep_from_the_same_millisecond() {
    let mut r = record();
    let name = n(1, 3);
    let first = Keeper {
        request_id: Some(Uuid::now_v7()),
        ..keeper(KeeperId::Local)
    };
    let newer = Keeper {
        request_id: Some(Uuid::now_v7()),
        ..first
    };
    r.keep(name, first, 100, T0).unwrap();
    r.release(name, first.by, T0);
    r.keep(name, newer, 125, T0).unwrap();

    r.undo_keep(name, first, None, T0);
    assert_eq!(r.marks[0].keepers, [newer]);
    assert_eq!(r.kept_bytes, 125);
}

#[test]
fn undoing_a_keep_restores_the_previous_keeper_and_its_charge() {
    let mut r = record();
    let name = n(1, 3);
    let person = keeper(KeeperId::Local);
    let operator = Keeper {
        operator: true,
        request_id: Some(Uuid::now_v7()),
        ..person
    };
    r.keep(name, person, 100, T0).unwrap();
    let previous = r.marks[0].keep_for_undo(person.by);
    r.keep(name, operator, 100, T0 + MIN).unwrap();
    assert_eq!(r.kept_bytes, 0);
    r.undo_keep(name, operator, previous, T0 + MIN);
    assert_eq!(r.marks[0].keepers, [person]);
    assert_eq!(r.kept_bytes, 100);
    assert_eq!(r.marks[0].owner_charge_id, None);

    r.keep(name, operator, 100, T0 + 2 * MIN).unwrap();
    let previous = r.marks[0].keep_for_undo(operator.by);
    let requested = Keeper {
        request_id: Some(Uuid::now_v7()),
        ..person
    };
    r.keep(name, requested, 125, T0 + 2 * MIN).unwrap();
    assert_eq!(r.kept_bytes, 125);
    assert_eq!(r.marks[0].owner_charge_id, requested.request_id);
    r.undo_keep(name, requested, previous, T0 + 2 * MIN);
    assert_eq!(r.marks[0].keepers, [operator]);
    assert_eq!(r.kept_bytes, 0);
    assert_eq!(r.marks[0].owner_charge_id, None);

    r.keep(name, requested, 125, T0 + 3 * MIN).unwrap();
    let repeat = Keeper {
        request_id: Some(Uuid::now_v7()),
        ..requested
    };
    r.keep(name, repeat, 130, T0 + 3 * MIN).unwrap();
    let previous = r.marks[0].keep_for_undo(repeat.by);
    r.keep(name, operator, 130, T0 + 4 * MIN).unwrap();
    assert_eq!(r.marks[0].owner_charge_id, None);
    r.undo_keep(name, operator, previous, T0 + 4 * MIN);
    assert_eq!(r.marks[0].keepers, [repeat]);
    assert_eq!(r.kept_bytes, 125);
    assert_eq!(r.marks[0].owner_charge_id, requested.request_id);
}

#[test]
fn a_store_record_takes_a_bounded_number_of_keepers() {
    let mut r = record();
    let sets: Vec<KeeperId> = (0..MAX_KEEPERS)
        .map(|_| KeeperId::Set(Uuid::now_v7()))
        .collect();
    for (i, &set) in sets.iter().enumerate() {
        r.keep(n(1, i as u64 % 8 + 1), keeper(set), 10, T0).unwrap();
    }
    let held = |r: &StoreRecord| r.marks.iter().map(|m| m.keepers.len()).sum::<usize>();
    let before = r.clone();
    let user = KeeperId::User(UserId::from_uuid(Uuid::now_v7()));
    assert_eq!(r.keep(n(1, 4), keeper(user), 10, T0), Err(MarksFull));
    assert_eq!(r.keep(n(1, 9), keeper(user), 10, T0), Err(MarksFull));
    assert_eq!(r, before, "nothing written when refused");
    // A keeper already there keeps again; once one goes, a new one has room.
    r.keep(n(1, 1), keeper(sets[0]), 10, T0).unwrap();
    assert_eq!(held(&r), MAX_KEEPERS);
    r.release(n(1, 1), sets[0], T0);
    r.keep(n(1, 9), keeper(user), 10, T0).unwrap();
    assert_eq!((held(&r), r.kept_bytes), (MAX_KEEPERS, 90));
}

#[test]
fn a_failed_restore_stores_only_a_known_reason() {
    for (given, stored) in [
        ("snapshot_missing", "snapshot_missing"),
        ("forgot_meanwhile", "forgot_meanwhile"),
        ("out_of_memory", "out_of_memory"),
        ("not_a_reason", "unknown"),
        ("Snapshot Missing", "unknown"),
        ("", "unknown"),
    ] {
        let mut r = record();
        r.begin_restore(&ask(n(1, 3)), T0).unwrap();
        r.fail_restore(given, Some(T0));
        assert_eq!(r.last_restore.unwrap().reason.as_deref(), Some(stored));
    }
    let mut r = record();
    r.begin_restore(&ask(n(1, 3)), T0).unwrap();
    r.fail_restore(&"a".repeat(400_000), Some(T0));
    assert_eq!(r.last_restore.unwrap().reason.as_deref(), Some("unknown"));
}

/// The widest a time is: ms since 1970 have 13 digits until the year 2286.
const LATEST: i64 = 9_999_999_999_999;

#[test]
fn a_store_record_at_every_limit_stays_well_under_one_item() {
    let mut r = record();
    r.begin_restore(&ask(n(1, 3)), T0).unwrap();
    r.fail_restore(&"a".repeat(400_000), Some(T0));
    let wide = n(u64::MAX, u64::MAX);
    // A restore's undo point may take one place over the limit.
    r.marks = (0..=MAX_MARKS)
        .map(|i| Mark {
            name: wide,
            kind: MarkKind::BeforeRestore,
            marked_ms: LATEST,
            keep_until_ms: Some(LATEST),
            delete_due_ms: Some(LATEST),
            released: true,
            keepers: (0..if i == 0 { MAX_KEEPERS } else { 0 })
                .map(|_| Keeper {
                    by: KeeperId::User(UserId::from_uuid(Uuid::now_v7())),
                    operator: false,
                    at_ms: LATEST,
                    until_ms: Some(LATEST),
                    request_id: Some(Uuid::now_v7()),
                })
                .collect(),
            counted_bytes: u64::MAX,
            owner_charge_id: Some(Uuid::now_v7()),
            by_key: false,
        })
        .collect();
    let purge = PendingPurge {
        first: wide,
        below: wide,
        due_ms: Some(LATEST),
        last_epoch: u64::MAX,
    };
    r.pending_purges = vec![purge; 26];
    r.floor_again = Some(purge);
    r.left_behind = vec![
        NameRange {
            from: wide,
            to: wide
        };
        8
    ];
    r.abandoned = vec![
        AbandonedRange {
            from: wide,
            to: Some(wide),
            target: wide,
            evicted: true,
            evicted_ms: Some(LATEST),
        };
        16
    ];
    let bytes = serde_json::to_vec(&r).unwrap().len();
    // DynamoDB takes items of up to 400 KB; the whole record stays under half of that.
    assert!(bytes < 200 * 1024, "{bytes} bytes");
}

/// A store whose newest snapshot is 5-1, with a mark on each of 1-1 to 1-96, kept by an
/// operator but for those in `unkept`, which are manual for a week.
fn full_record(unkept: &[u64]) -> StoreRecord {
    let mut r = record();
    r.newest = Some(n(5, 1));
    for s in 1..=MAX_MARKS as u64 {
        if unkept.contains(&s) {
            let m = r.mark_of(n(1, s), T0).unwrap();
            m.kind = MarkKind::Manual;
            m.keep_until_ms = Some(T0 + 7 * DAY);
        } else {
            let k = keeper(KeeperId::User(UserId::from_uuid(Uuid::now_v7())));
            r.keep(n(1, s), k, 1, T0).unwrap();
        }
    }
    assert_eq!(r.marks.len(), MAX_MARKS);
    r
}

/// Restores 1-3 at `now` and commits it as `g`-1; the newest until then is marked
/// before-restore.
fn restore_once(r: &mut StoreRecord, g: u64, now: i64) {
    let a = ask(n(1, 3));
    r.begin_restore(&a, now).unwrap();
    let before = r.newest.unwrap();
    r.finish_restore(a.id, n(g, 1), Some(before), 0, now, 7)
        .unwrap();
    r.newest = Some(n(g, 1));
    let mark = r.marks.iter().find(|m| m.name == before).unwrap();
    assert_eq!(mark.kind, MarkKind::BeforeRestore, "the undo point is kept");
}

#[test]
fn a_restore_on_a_full_list_makes_room_with_the_oldest_unkept_mark() {
    let mut r = full_record(&[7, 40]);
    let kept_bytes = r.kept_bytes;
    restore_once(&mut r, 6, T0 + MIN);
    assert_eq!(r.marks.len(), MAX_MARKS);
    assert!(r.marks.iter().all(|m| m.name != n(1, 7)), "the oldest went");
    assert!(r.marks.iter().any(|m| m.name == n(1, 40)));
    assert_eq!(r.kept_bytes, kept_bytes, "kept marks stay");
    // The next one takes the other manual mark, and never an earlier undo point.
    restore_once(&mut r, 7, T0 + 11 * MIN);
    assert_eq!(r.marks.len(), MAX_MARKS);
    assert!(r.marks.iter().all(|m| m.name != n(1, 40)));
    assert!(r.marks.iter().any(|m| m.name == n(5, 1)));
}

#[test]
fn a_restore_on_a_list_of_kept_marks_takes_one_place_more_and_no_further() {
    let mut r = full_record(&[]);
    let kept_bytes = r.kept_bytes;
    restore_once(&mut r, 6, T0 + MIN);
    assert_eq!(r.marks.len(), MAX_MARKS + 1);
    // While the list is over, the extra undo point takes no keep or delete: either would
    // pin it, and no later restore commit could take its place.
    assert_eq!(r.mark_of(n(5, 1), T0 + 2 * MIN).err(), Some(MarksFull));
    assert_eq!(
        r.keep(n(5, 1), keeper(KeeperId::Local), 1, T0 + 2 * MIN),
        Err(MarksFull)
    );
    let mut now = T0 + 11 * MIN;
    for g in 7..=10 {
        restore_once(&mut r, g, now);
        assert_eq!(r.marks.len(), MAX_MARKS + 1);
        now += 11 * MIN;
    }
    assert_eq!(r.kept_bytes, kept_bytes, "kept marks stay");
    // Once a kept mark is released, the list is back at its limit.
    let first = n(1, 1);
    let by = r.marks.iter().find(|m| m.name == first).unwrap().keepers[0].by;
    r.release(first, by, now);
    assert_eq!(r.marks.len(), MAX_MARKS);
    assert!(
        r.mark_of(n(9, 1), now).is_ok(),
        "an existing mark is found again"
    );
}

#[test]
fn a_spent_mark_makes_room_before_a_live_manual_one_goes() {
    let mut r = full_record(&[7]);
    // A set that is not kept held 1-50 until 30 seconds in: from then on it protects nothing.
    let spent = r.marks.iter_mut().find(|m| m.name == n(1, 50)).unwrap();
    spent.keepers[0].until_ms = Some(T0 + 30_000);
    let kept_bytes = r.kept_bytes;
    restore_once(&mut r, 6, T0 + MIN);
    assert_eq!(r.marks.len(), MAX_MARKS);
    assert!(
        r.marks.iter().all(|m| m.name != n(1, 50)),
        "the spent mark went"
    );
    assert!(
        r.marks.iter().any(|m| m.name == n(1, 7)),
        "the manual mark within its week stays"
    );
    assert_eq!(r.kept_bytes, kept_bytes - 1);
}

#[test]
fn one_snapshot_in_every_set_of_a_user_and_the_server_takes_all_their_keepers() {
    let mut r = record();
    // An idle store: 10 sets of its user and 20 of the server all hold its newest snapshot.
    for _ in 0..30 {
        let set = Keeper {
            until_ms: Some(T0 + 7 * DAY),
            ..keeper(KeeperId::Set(Uuid::now_v7()))
        };
        r.keep(n(1, 9), set, 10, T0).unwrap();
    }
    let user = KeeperId::User(UserId::from_uuid(Uuid::now_v7()));
    r.keep(n(1, 9), keeper(user), 10, T0).unwrap();
    r.keep(n(1, 9), keeper(KeeperId::Local), 10, T0).unwrap();
    assert_eq!((r.marks[0].keepers.len(), r.kept_bytes), (32, 10));
}

#[test]
fn undo_delete_works_while_a_restore_holds_a_place_over_the_limit() {
    let mut r = full_record(&[20]);
    r.mark_of(n(1, 20), T0).unwrap().delete_due_ms = Some(T0 + 2 * HOUR);
    restore_once(&mut r, 6, T0 + MIN);
    assert_eq!(r.marks.len(), MAX_MARKS + 1);
    // Undo delete only takes protection away, so it never pins the extra place.
    r.mark_of(n(1, 20), T0 + 2 * MIN).unwrap().delete_due_ms = None;
    // A kept mark may still change; the unprotected undo point may not.
    assert!(r.mark_of(n(1, 1), T0 + 2 * MIN).is_ok());
    assert_eq!(r.mark_of(n(5, 1), T0 + 2 * MIN).err(), Some(MarksFull));
    // The next restore commit takes the place of the undeleted manual mark.
    restore_once(&mut r, 7, T0 + 11 * MIN);
    assert_eq!(r.marks.len(), MAX_MARKS + 1);
    assert!(r.marks.iter().all(|m| m.name != n(1, 20)));
    assert!(r.marks.iter().any(|m| m.name == n(5, 1)));
}

#[test]
fn an_open_loads_a_restore_by_its_id_or_says_why_it_ends() {
    let listed = |_: Newest| true;
    let mut r = record();
    assert_eq!(r.restore_to_load(listed, T0, 7), Ok(None));
    let a = ask(n(1, 3));
    r.begin_restore(&a, T0).unwrap();
    let target = n(1, 3).name().unwrap();
    assert_eq!(r.restore_to_load(listed, T0, 7), Ok(Some((a.id, target))));
    // In this order: the day or the wait is over, a forget came after, the target is gone.
    assert_eq!(
        r.restore_to_load(listed, T0 + 7 * DAY + 1, 7),
        Err(RestoreDrop::Expired)
    );
    let mut forgot = r.clone();
    forgot.forget_epoch += 1;
    assert_eq!(
        forgot.restore_to_load(listed, T0, 7),
        Err(RestoreDrop::ForgotMeanwhile)
    );
    assert_eq!(
        forgot.restore_to_load(listed, T0 + 8 * DAY, 7),
        Err(RestoreDrop::Expired)
    );
    assert_eq!(
        r.restore_to_load(|name| name != n(1, 3), T0, 7),
        Err(RestoreDrop::SnapshotMissing)
    );
    let mut floored = r.clone();
    floored.purge_below = Some(n(1, 5));
    assert_eq!(
        floored.restore_to_load(listed, T0, 7),
        Err(RestoreDrop::Expired)
    );
    // No ID a commit could name: it cannot be committed, so it ends.
    let mut no_id = r.clone();
    no_id.last_restore = None;
    assert_eq!(
        no_id.restore_to_load(listed, T0, 7),
        Err(RestoreDrop::Expired)
    );
    // Each reason ends it as the open writes it.
    for (why, state, reason) in [
        (RestoreDrop::Expired, RestoreState::Expired, None),
        (
            RestoreDrop::ForgotMeanwhile,
            RestoreState::Failed,
            Some("forgot_meanwhile"),
        ),
        (
            RestoreDrop::SnapshotMissing,
            RestoreState::Failed,
            Some("snapshot_missing"),
        ),
    ] {
        let mut ended = r.clone();
        ended.drop_restore(why, Some(T0));
        let last = ended.last_restore.unwrap();
        assert_eq!(ended.restore, None);
        assert_eq!((last.state, last.reason.as_deref()), (state, reason));
    }
}

#[test]
fn a_restore_commit_counts_only_with_the_unfinished_restores_id() {
    let mut r = record();
    let a = ask(n(1, 3));
    r.begin_restore(&a, T0).unwrap();
    assert_eq!(r.restore_commit_check(a.id, n(1, 3), T0), Ok(()));
    // Another ID for the same target, or the same ID for another target: refused.
    assert_eq!(
        r.restore_commit_check(Uuid::now_v7(), n(1, 3), T0),
        Err(NotCommitted::Changed)
    );
    assert_eq!(
        r.restore_commit_check(a.id, n(1, 4), T0),
        Err(NotCommitted::Changed)
    );
    // Cancelled, then asked again for the same target: the first ID no longer counts.
    r.cancel_restore(Some(T0));
    assert_eq!(
        r.restore_commit_check(a.id, n(1, 3), T0),
        Err(NotCommitted::Changed)
    );
    let again = ask(n(1, 3));
    r.begin_restore(&again, T0 + RESTORE_GAP_MS).unwrap();
    assert_eq!(
        r.restore_commit_check(a.id, n(1, 3), T0),
        Err(NotCommitted::Changed)
    );
    assert_eq!(r.restore_commit_check(again.id, n(1, 3), T0), Ok(()));
    // A forget after the request, or a floor over the target: it ends without the commit.
    let mut forgot = r.clone();
    forgot.forget_epoch += 1;
    assert_eq!(
        forgot.restore_commit_check(again.id, n(1, 3), T0),
        Err(NotCommitted::Dropped(RestoreDrop::ForgotMeanwhile))
    );
    let mut floored = r.clone();
    floored.purge_below = Some(n(1, 5));
    assert_eq!(
        floored.restore_commit_check(again.id, n(1, 3), T0),
        Err(NotCommitted::Dropped(RestoreDrop::Expired))
    );
}
