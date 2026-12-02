// SPDX-License-Identifier: AGPL-3.0-only
//! The forget rules on the store record: when older snapshots are purged after a forget,
//! and how a restore that undoes a forget changes that.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use knoggin_core::snapshot::AbandonedName;
use knoggin_core::{StoreId, UserId};
use knoggin_state::record::{
    AbandonedRange, EVICTED_UPLOAD_MARGIN_MS, NameRange, Newest, PendingPurge, Restore,
    RestoreRefused, StoreKind, StoreRecord,
};
use uuid::Uuid;

const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;
/// 2023-11-14T22:10:00Z: ten minutes into an hour.
const T0: i64 = 1_699_999_800_000;
/// The upload-link lifetime the router signs with by default.
const LINK_TTL_MS: i64 = 300_000;

fn n(generation: u64, sequence: u64) -> Newest {
    Newest {
        generation,
        sequence,
    }
}

fn record() -> StoreRecord {
    StoreRecord::new(
        StoreId::from_uuid(Uuid::now_v7()),
        UserId::from_uuid(Uuid::now_v7()),
        StoreKind::Personal,
        "Personal".into(),
        T0,
    )
}

#[test]
fn a_purge_that_waits_for_its_full_copy_is_never_due_and_can_be_undone() {
    let mut r = record();
    r.newest = Some(n(1, 6));
    r.pending_purges.push(PendingPurge {
        first: n(1, 4),
        below: n(1, 5),
        due_ms: None,
        last_epoch: 1,
    });
    r.forget_epoch = 1;
    let later = T0 + 30 * DAY;
    assert!(!r.pending_purges[0].due_by(later));
    assert_eq!(r.floor_at(later), None);
    assert_eq!(r.not_due_firsts(later), [n(1, 4).name().unwrap()]);
    assert_eq!(r.newest_forget(), Some(n(1, 5)));
    assert!(r.holds_forgotten(n(1, 3)));
    assert_eq!(r.remove_at(n(1, 3), later), None);
    // Folding keeps it; a restore below it needs a person's yes, and its commit undoes it.
    assert_eq!(r.fold_due(later), None);
    assert_eq!(r.pending_purges.len(), 1);
    assert_eq!(
        r.clone().ask_restore(n(1, 3), false, false, later),
        Err(RestoreRefused::UndoesForgets)
    );
    r.ask_restore(n(1, 3), true, false, later).unwrap();
    assert!(r.restore_committed(n(1, 3), n(2, 1), 2, later));
    assert!(r.pending_purges.is_empty());
}

#[test]
fn only_a_full_copy_that_contains_all_waiting_forgets_arms_the_purge() {
    let mut r = record();
    r.note_forget(n(1, 2), 1, T0, false);
    r.newest = Some(n(1, 2));
    r.note_forget(n(1, 4), 2, T0 + MIN, false);
    r.newest = Some(n(1, 4));
    let waiting = r.rebase.unwrap();
    assert_eq!(waiting.since_ms, T0);
    assert_eq!(
        r.pending_purges,
        [PendingPurge {
            first: n(1, 2),
            below: n(1, 4),
            due_ms: None,
            last_epoch: 2
        }]
    );
    assert_eq!(r.newest_forget_full_copy(), None);
    assert_eq!(r.floor_at(T0 + 30 * DAY), None);
    r.note_forget(n(1, 3), 2, T0 + MIN, true);
    r.note_forget(n(1, 5), 1, T0 + 2 * MIN, true);
    assert_eq!(r.rebase, Some(waiting), "a stale copy cannot arm the purge");

    let copied = T0 + 2 * HOUR;
    r.note_forget(n(2, 1), 2, copied, true);
    assert_eq!(r.rebase, None);
    assert_eq!(r.newest_forget_full_copy(), Some(n(2, 1)));
    let purge = r.pending_purges[0];
    assert_eq!((purge.first, purge.below), (n(1, 2), n(2, 1)));
    let due = purge.due_ms.unwrap();
    assert!(due > copied + DAY && due <= copied + DAY + HOUR);
    assert_eq!(r.floor_at(due - 1), None);
    assert_eq!(r.floor_at(due), Some(n(2, 1)));
    r.note_forget(n(2, 1), 2, copied + HOUR, true);
    assert_eq!(
        r.pending_purges,
        [purge],
        "a retry keeps the original due time"
    );
}

#[test]
fn a_restore_that_undoes_an_unarmed_forget_clears_its_full_copy_wait() {
    let mut r = record();
    r.note_forget(n(1, 4), 1, T0, false);
    r.ask_restore(n(1, 3), true, false, T0).unwrap();
    assert!(r.restore_committed(n(1, 3), n(2, 1), 2, T0));
    assert!(r.pending_purges.is_empty());
    assert_eq!(r.rebase, None);
    r.ask_restore(n(1, 4), true, false, T0 + MIN).unwrap();
    r.restore_committed(n(1, 4), n(3, 1), 3, T0 + MIN);
    assert_eq!(r.pending_purges[0].below, n(3, 1));
    assert!(r.pending_purges[0].due_ms.is_some());
}

#[test]
fn full_copy_jobs_wait_an_hour_and_back_off_to_a_day() {
    use knoggin_state::record::CleanupReason;
    let mut r = record();
    r.note_forget(n(1, 2), 1, T0, false);
    let mut wait = r.rebase.unwrap();
    assert!(!wait.overdue(T0 + 15 * MIN - 1));
    assert!(wait.overdue(T0 + 15 * MIN));
    assert!(!wait.job_due(T0 + HOUR));
    let mut now = T0 + HOUR + 1;
    for (attempt, hours) in [1, 2, 4, 8, 16, 24, 24].into_iter().enumerate() {
        assert!(wait.job_due(now));
        wait.back_off(now, CleanupReason::UploadBudget);
        assert_eq!(usize::from(wait.attempts), attempt + 1);
        assert_eq!(wait.next_try_ms, now + hours * HOUR);
        assert!(!wait.job_due(wait.next_try_ms - 1));
        now = wait.next_try_ms;
    }
    assert_eq!(wait.since_ms, T0);
    assert_eq!(
        wait.cleanup_reason(true, false),
        CleanupReason::UploadBudget
    );
    assert_eq!(
        wait.cleanup_reason(false, false),
        CleanupReason::WaitingForStore
    );
    assert_eq!(wait.cleanup_reason(true, true), CleanupReason::StoreLocked);
}

#[test]
fn t0_is_ten_minutes_into_an_hour() {
    assert_eq!(T0.rem_euclid(HOUR), 10 * MIN);
}

#[test]
fn a_higher_forget_counter_schedules_a_purge_a_day_later() {
    let mut r = record();
    r.note_forget(n(1, 2), 1, T0, true);
    assert_eq!(r.forget_epoch, 1);
    assert_eq!(r.pending_purges.len(), 1);
    let p = r.pending_purges[0];
    assert_eq!((p.first, p.below), (n(1, 2), n(1, 2)));
    assert!(
        p.due_ms.unwrap() > T0 + DAY && p.due_ms.unwrap() <= T0 + DAY + HOUR,
        "{}",
        p.due_ms.unwrap() - T0
    );
    assert_eq!(
        p.due_ms.unwrap().rem_euclid(HOUR),
        0,
        "due at the end of an hour"
    );
    // A lower or equal counter changes nothing, also on a higher name.
    let before = r.clone();
    r.note_forget(n(1, 3), 1, T0 + MIN, true);
    r.note_forget(n(1, 4), 0, T0 + MIN, true);
    assert_eq!(r, before);
}

#[test]
fn forgets_in_one_hour_share_an_entry_and_the_next_hour_adds_one() {
    let mut r = record();
    r.note_forget(n(1, 2), 1, T0, true);
    r.note_forget(n(1, 5), 2, T0 + 20 * MIN, true);
    assert_eq!(r.pending_purges.len(), 1);
    assert_eq!(
        (r.pending_purges[0].first, r.pending_purges[0].below),
        (n(1, 2), n(1, 5))
    );
    // A late lower name in the same hour lowers `first` and keeps `below`.
    r.note_forget(n(1, 1), 3, T0 + 30 * MIN, true);
    assert_eq!(
        (r.pending_purges[0].first, r.pending_purges[0].below),
        (n(1, 1), n(1, 5))
    );
    r.note_forget(n(1, 7), 4, T0 + HOUR, true);
    assert_eq!(r.pending_purges.len(), 2);
    assert_eq!(
        r.pending_purges[1].due_ms.unwrap() - r.pending_purges[0].due_ms.unwrap(),
        HOUR
    );
}

#[test]
fn the_floor_is_set_from_the_due_time_on() {
    let mut r = record();
    assert_eq!(r.floor_at(T0), None);
    r.note_forget(n(1, 4), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    assert_eq!(r.floor_at(due - 1), None);
    assert_eq!(r.floor_at(due), Some(n(1, 4)));
    assert_eq!(r.floor_at(due + DAY), Some(n(1, 4)));
    assert_eq!(r.newest_forget(), Some(n(1, 4)));
    assert_eq!(r.not_due_firsts(due - 1).len(), 1);
    assert!(r.not_due_firsts(due).is_empty());
}

#[test]
fn due_purges_fold_into_one_floor() {
    let mut r = record();
    r.note_forget(n(1, 4), 1, T0, true);
    r.note_forget(n(1, 6), 2, T0 + 2 * HOUR, true);
    let first_due = r.pending_purges[0].due_ms.unwrap();
    // The next forget comes after the first purge is due: it folds into `purge_below`.
    r.note_forget(n(1, 9), 3, first_due + MIN, true);
    assert_eq!(r.purge_below, Some(n(1, 4)));
    assert_eq!(r.pending_purges.len(), 2, "the second and the new one");
    assert_eq!(r.floor_at(first_due + MIN), Some(n(1, 4)));
    assert_eq!(r.newest_forget(), Some(n(1, 9)));
}

#[test]
fn a_restore_removes_the_purges_of_forgets_after_its_target_and_keeps_the_rest() {
    let mut r = record();
    r.note_forget(n(1, 2), 1, T0, true);
    r.note_forget(n(1, 6), 2, T0 + HOUR, true);
    assert_eq!(r.pending_purges.len(), 2);
    r.restore = Some(Restore {
        target: n(1, 4),
        forget_epoch: 2,
        undo_forgets: true,
        requested_ms: T0 + HOUR,
        opened_after: None,
    });
    let undid = r.restore_committed(n(1, 4), n(2, 1), 3, T0 + 2 * HOUR);
    assert!(undid);
    assert_eq!(r.pending_purges.len(), 1);
    assert_eq!(
        r.pending_purges[0].first,
        n(1, 2),
        "the older forget still holds"
    );
    assert_eq!(
        r.left_behind,
        [NameRange {
            from: n(1, 4),
            to: n(2, 1)
        }]
    );
    assert_eq!(r.forget_epoch, 3);
    assert_eq!(r.restore, None);
}

#[test]
fn a_restore_from_after_every_forget_undoes_nothing() {
    let mut r = record();
    r.note_forget(n(1, 2), 1, T0, true);
    let before = r.pending_purges.clone();
    assert!(!r.restore_committed(n(1, 3), n(2, 1), 2, T0 + HOUR));
    assert_eq!(r.pending_purges, before);
    assert!(r.left_behind.is_empty());
}

#[test]
fn a_restore_between_two_forgets_of_one_hour_keeps_the_purge_and_remembers_the_range() {
    let mut r = record();
    r.note_forget(n(1, 2), 1, T0, true);
    r.note_forget(n(1, 6), 2, T0 + 10 * MIN, true);
    let purge = r.pending_purges.clone();
    assert_eq!(purge.len(), 1);
    // The target holds the second forget's memory: the forget is undone, but the purge
    // also covers the first, so it stays.
    assert!(r.restore_committed(n(1, 4), n(2, 1), 3, T0 + 20 * MIN));
    assert_eq!(r.pending_purges, purge);
    assert_eq!(r.left_behind.len(), 1);
}

#[test]
fn a_restore_into_a_remembered_range_schedules_a_purge_below_its_commit() {
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    assert!(r.restore_committed(n(1, 3), n(2, 1), 2, T0 + MIN));
    assert!(r.pending_purges.is_empty());
    // Back to the forget snapshot, which lies in the range the undo jumped over.
    let now = T0 + 2 * HOUR;
    assert!(!r.restore_committed(n(1, 5), n(3, 1), 3, now));
    assert_eq!(r.pending_purges.len(), 1);
    let p = r.pending_purges[0];
    assert_eq!((p.first, p.below), (n(3, 1), n(3, 1)));
    assert!(p.due_ms.unwrap() > now + DAY && p.due_ms.unwrap() <= now + DAY + HOUR);
    // A target outside every range schedules nothing.
    let mut other = record();
    other.note_forget(n(1, 5), 1, T0, true);
    other.restore_committed(n(1, 3), n(2, 1), 2, T0 + MIN);
    other.restore_committed(n(2, 1), n(3, 1), 3, now);
    assert!(other.pending_purges.is_empty());
}

#[test]
fn a_ninth_range_merges_the_two_oldest() {
    let mut r = record();
    for i in 0..9u64 {
        let base = i * 10;
        r.note_forget(
            n(1, base + 5),
            2 * i + 1,
            T0 + i64::try_from(i).unwrap() * MIN,
            true,
        );
        assert!(r.restore_committed(n(1, base + 1), n(1, base + 8), 2 * i + 2, T0));
        assert!(r.left_behind.len() <= 8);
    }
    assert_eq!(r.left_behind.len(), 8);
    assert_eq!(
        r.left_behind[0],
        NameRange {
            from: n(1, 1),
            to: n(1, 18)
        }
    );
    assert_eq!(
        r.left_behind[7],
        NameRange {
            from: n(1, 81),
            to: n(1, 88)
        }
    );
    // The gap between the two merged ranges now counts as left behind too.
    assert!(!r.restore_committed(n(1, 9), n(2, 1), 99, T0));
    assert_eq!(r.pending_purges.len(), 1);
}

#[test]
fn lowering_the_floor_drops_due_purges_to_the_target_and_never_raises_it() {
    let mut r = record();
    r.note_forget(n(1, 6), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    r.lower_floor(n(1, 2), due);
    assert_eq!(r.purge_below, None, "nothing folded");
    assert_eq!(r.floor_at(due), Some(n(1, 2)));
    assert_eq!(r.floor_at(due - 1), None);
    // The due purge drops to the target at its own time; the old floor comes back a day
    // from now, apart from the purges of forgets.
    assert_eq!(
        r.pending_purges,
        [PendingPurge {
            first: n(1, 2),
            below: n(1, 2),
            due_ms: Some(due),
            last_epoch: 1,
        }]
    );
    let p = r.floor_again.unwrap();
    assert_eq!((p.first, p.below), (n(1, 6), n(1, 6)));
    assert!(p.due_ms.unwrap() > due + DAY && p.due_ms.unwrap() <= due + DAY + HOUR);
    assert_eq!(r.newest_forget(), Some(n(1, 6)));
    assert_eq!(r.not_due_firsts(due), [n(1, 6).name().unwrap()]);
    // A target above the floor leaves it where it is.
    let before = r.clone();
    r.lower_floor(n(1, 9), due);
    assert_eq!(r, before);
    // Lowered again later: one return, of the higher floor, at the later time.
    r.lower_floor(n(1, 1), due + 2 * HOUR);
    let again = r.floor_again.unwrap();
    assert_eq!(again.below, n(1, 6));
    assert_eq!(again.due_ms.unwrap(), p.due_ms.unwrap() + 2 * HOUR);
    let mut none = record();
    none.lower_floor(n(1, 2), T0);
    assert_eq!(none.purge_below, None);
    assert!(none.pending_purges.is_empty() && none.floor_again.is_none());
}

/// A restore above a lowered floor, after the runbook's own restore was cancelled, brings
/// back only what its target holds: what lay below the old floor still goes.
#[test]
fn a_restore_above_a_lowered_floor_leaves_the_old_floor_to_come_back() {
    let mut r = record();
    r.note_forget(n(1, 2), 1, T0, true);
    r.note_forget(n(1, 4), 2, T0 + MIN, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    r.lower_floor(n(1, 1), due);
    // (1, 3) is after the first forget: restoring it undoes only the second.
    assert!(r.restore_committed(n(1, 3), n(2, 1), 3, due + MIN));
    let back = r
        .floor_again
        .expect("the old floor still comes back")
        .due_ms
        .unwrap();
    assert_eq!(r.floor_at(back), Some(n(1, 4)));
}

#[test]
fn a_restore_below_a_lowered_floor_undoes_the_forgets_and_going_back_is_a_forget() {
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    let now = due + HOUR;
    r.lower_floor(n(1, 3), now);
    // The target holds the forgotten memory: it is below the newest forget snapshot.
    assert_eq!(r.newest_forget(), Some(n(1, 5)));
    assert!(r.restore_committed(n(1, 3), n(2, 1), 2, now + MIN));
    assert!(r.pending_purges.is_empty(), "the forget is undone");
    assert_eq!(r.purge_below, Some(n(1, 3)));
    // The older snapshots still go a day later; the restored commit holds the memories.
    assert_eq!(r.floor_again.map(|p| p.below), Some(n(1, 5)));
    assert_eq!(
        r.left_behind,
        [NameRange {
            from: n(1, 3),
            to: n(2, 1)
        }]
    );
    // Back to a snapshot from the time the forget held: a new forget below that commit.
    let later = now + 2 * HOUR;
    assert!(!r.restore_committed(n(1, 6), n(3, 1), 3, later));
    assert_eq!(r.pending_purges.len(), 1);
    let p = r.pending_purges[0];
    assert_eq!((p.first, p.below), (n(3, 1), n(3, 1)));
    assert!(p.due_ms.unwrap() > later + DAY && p.due_ms.unwrap() <= later + DAY + HOUR);
}

#[test]
fn a_restore_below_the_floor_that_never_commits_leaves_its_target_to_go_a_day_later() {
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    let now = r.pending_purges[0].due_ms.unwrap() + HOUR;
    r.lower_floor(n(1, 3), now);
    // Cancelled or dropped: nothing commits. The target is still from before a forget...
    assert!(r.newest_forget().is_some_and(|f| n(1, 3) < f));
    // ...and below the floor again once the day is over.
    let again = r.floor_again.unwrap().due_ms.unwrap();
    assert!(again > now + DAY && again <= now + DAY + HOUR);
    assert_eq!(r.floor_at(again - 1), Some(n(1, 3)));
    assert_eq!(r.floor_at(again), Some(n(1, 5)));
}

#[test]
fn a_restore_that_commits_after_a_purge_fell_due_keeps_the_floor() {
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    // Checked at open before the purge fell due, committed just after.
    assert!(r.restore_committed(n(1, 3), n(2, 1), 2, due + MIN));
    assert_eq!(r.floor_at(due + MIN), Some(n(1, 5)));
    assert_eq!(r.purge_below, Some(n(1, 5)));
    assert!(r.pending_purges.is_empty());
}

/// A floor that passed a remembered range does not end it: the bucket-versions runbook can
/// lower the floor into it again, and a restore there is still a forget.
#[test]
fn a_remembered_range_outlives_the_floor_that_passed_it() {
    for ordinary_forget_after_the_due_time in [false, true] {
        let mut r = record();
        r.note_forget(n(1, 5), 1, T0, true);
        assert!(r.restore_committed(n(1, 3), n(2, 1), 2, T0 + MIN));
        r.note_forget(n(2, 4), 3, T0 + HOUR, true);
        let due = r.pending_purges[0].due_ms.unwrap();
        let mut now = due;
        if ordinary_forget_after_the_due_time {
            now += MIN;
            r.note_forget(n(2, 6), 4, now, true);
            assert_eq!(r.purge_below, Some(n(2, 4)));
        }
        assert_eq!(r.left_behind.len(), 1, "kept: a lowered floor can reach it");
        // (1, 6) is brought back from bucket versions and the floor lowered to it. It lies
        // in the range the undo jumped over: restoring it is a new forget.
        now += MIN;
        r.lower_floor(n(1, 6), now);
        assert_eq!(r.left_behind.len(), 1);
        now += MIN;
        r.restore_committed(n(1, 6), n(3, 1), 5, now);
        let p = r
            .pending_purges
            .iter()
            .find(|p| p.below == n(3, 1))
            .copied()
            .expect("a purge below the commit");
        assert!(p.due_ms.unwrap() > now + DAY && p.due_ms.unwrap() <= now + DAY + HOUR);
        assert_eq!(r.floor_at(p.due_ms.unwrap()), Some(n(3, 1)));
    }
}

#[test]
fn an_undo_restore_leaves_the_purge_of_a_forget_made_after_it_was_asked_for() {
    // The old container commits one more forget, in the same hour, before it parks: the
    // hour's purge holds it, so it stays.
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    r.ask_restore(n(1, 3), true, false, T0 + MIN).unwrap();
    r.note_forget(n(1, 7), 2, T0 + 2 * MIN, true);
    let kept = r.pending_purges.clone();
    assert!(r.restore_committed(n(1, 3), n(2, 1), 3, T0 + 3 * MIN));
    assert_eq!(r.pending_purges, kept, "the later forget keeps its purge");
    assert!(r.holds_forgotten(n(1, 6)));
    // In another hour: only the earlier forget's purge goes.
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    r.ask_restore(n(1, 3), true, false, T0 + HOUR).unwrap();
    r.note_forget(n(1, 7), 2, T0 + HOUR + MIN, true);
    assert_eq!(r.pending_purges.len(), 2);
    assert!(r.restore_committed(n(1, 3), n(2, 1), 3, T0 + HOUR + 2 * MIN));
    assert_eq!(r.pending_purges.len(), 1);
    assert_eq!(
        (r.pending_purges[0].first, r.pending_purges[0].below),
        (n(1, 7), n(1, 7))
    );
    // The order of the commits decides, not the clock: a forget committed after the
    // request keeps its purge at the same millisecond and with a clock gone back, and one
    // committed just before it is undone.
    for later in [T0 + MIN, T0] {
        let mut r = record();
        r.note_forget(n(1, 5), 1, T0 + MIN, true);
        r.ask_restore(n(1, 3), true, false, T0 + MIN).unwrap();
        r.note_forget(n(1, 7), 2, later, true);
        assert!(r.restore_committed(n(1, 3), n(2, 1), 3, T0 + 2 * MIN));
        assert_eq!(r.pending_purges.len(), 1, "{later}");
        assert_eq!(r.pending_purges[0].below, n(1, 7));
    }
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0 + MIN, true);
    r.note_forget(n(1, 7), 2, T0 + MIN, true);
    r.ask_restore(n(1, 3), true, false, T0 + MIN).unwrap();
    assert!(r.restore_committed(n(1, 3), n(2, 1), 3, T0 + 2 * MIN));
    assert!(r.pending_purges.is_empty());
}

#[test]
fn lowering_the_floor_keeps_the_undo_point_of_a_forget_in_the_same_hour() {
    let mut r = record();
    r.note_forget(n(1, 2), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    // A forget in the hour after the first fell due, and the floor lowered in that hour.
    r.note_forget(n(1, 6), 2, due + MIN, true);
    r.lower_floor(n(1, 1), due + 2 * MIN);
    assert_eq!(r.purge_below, Some(n(1, 1)));
    assert_eq!(r.pending_purges.len(), 1);
    let p = r.pending_purges[0];
    assert_eq!(
        (p.first, p.below),
        (n(1, 6), n(1, 6)),
        "the forget's own first stays"
    );
    assert_eq!(
        r.not_due_firsts(due + 2 * MIN),
        [n(1, 6).name().unwrap(), n(1, 2).name().unwrap()]
    );
    // The old floor comes back in the same hour.
    assert_eq!(
        r.floor_again.map(|a| a.due_ms.unwrap()),
        Some(p.due_ms.unwrap())
    );
    assert_eq!(r.floor_at(p.due_ms.unwrap()), Some(n(1, 6)));
}

#[test]
fn an_operators_restore_never_folds_purges_by_the_operators_clock() {
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    let before = r.clone();
    // The operator's machine is an hour past the due time; the routers' clocks are not.
    r.ask_restore(n(1, 5), false, false, due + HOUR).unwrap();
    assert_eq!(r.pending_purges, before.pending_purges);
    assert_eq!(r.purge_below, before.purge_below);
    // Cancelled; an undo asked two hours before the due time is still allowed.
    r.cancel_restore(None);
    assert_eq!(r.ask_restore(n(1, 3), true, false, due - 2 * HOUR), Ok(()));
}

/// The bucket-versions runbook asked by an operator whose clock is past a purge's due time
/// while the routers' clocks are three hours before it: by the routers' clocks nothing is
/// below the floor yet, and nothing goes sooner than it would have.
#[test]
fn a_floor_lowered_by_a_fast_operator_clock_moves_no_purge_sooner() {
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    let router = due - 3 * HOUR;
    let before = r.clone();
    // The operator's clock sees the target below the floor and follows the runbook.
    assert_eq!(
        r.clone().ask_restore(n(1, 3), true, false, due + HOUR),
        Err(RestoreRefused::BelowFloor)
    );
    r.ask_restore(n(1, 3), true, true, due + HOUR).unwrap();
    assert_eq!(r.purge_below, None, "nothing folded");
    assert_eq!(r.pending_purges.len(), 1, "the purge keeps its place");
    assert_eq!(r.pending_purges[0].due_ms.unwrap(), due);
    assert_eq!(r.floor_at(router), None);
    assert_eq!(r.floor_at(due), Some(n(1, 3)));
    for name in [n(1, 1), n(1, 2)] {
        assert_eq!(
            r.remove_at(name, router),
            before.remove_at(name, router),
            "{name:?}"
        );
    }
    assert!(!r.restore_expired(router));
    // Cancelled: the older snapshots still go at the due time, and an undo asked two hours
    // before it is still allowed.
    r.cancel_restore(None);
    assert_eq!(r.floor_at(due), Some(n(1, 3)));
    assert_eq!(r.ask_restore(n(1, 2), true, false, due - 2 * HOUR), Ok(()));
}

/// Two bucket-versions runbooks, both cancelled, the second after the first one's old floor
/// came back and while the store sat idle (nothing folded it). The second lowers the floor
/// to its target at once: the old floor's return does not wait a day longer, and a plain
/// undo of a snapshot whose forget's day is over is still refused.
#[test]
fn a_second_lowered_floor_takes_an_earlier_runbooks_due_floor_with_it() {
    let mut r = record();
    r.note_forget(n(1, 8), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    r.ask_restore(n(1, 2), true, true, due + HOUR).unwrap();
    r.cancel_restore(None);
    let t2 = r.floor_again.unwrap().due_ms.unwrap() + HOUR;
    assert_eq!(r.floor_at(t2), Some(n(1, 8)));
    let before = r.clone();
    r.ask_restore(n(1, 5), true, true, t2).unwrap();
    r.cancel_restore(None);
    for t in (0..60).map(|k| t2 - 2 * HOUR + k * HOUR) {
        assert!(r.floor_at(t) <= before.floor_at(t), "raised at {}", t - t2);
    }
    assert_eq!(r.floor_at(t2), Some(n(1, 5)), "the floor is at the target");
    assert_eq!(
        r.remove_at(n(1, 3), t2),
        Some(t2),
        "n(1, 3) is below the floor"
    );
    assert_eq!(
        r.ask_restore(n(1, 3), true, false, t2),
        Err(RestoreRefused::BelowFloor)
    );
}

#[test]
fn a_clock_that_goes_back_adds_no_entry_and_never_brings_a_purge_forward() {
    let mut r = record();
    r.note_forget(n(1, 2), 1, T0 + 5 * HOUR, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    r.note_forget(n(1, 3), 2, T0, true);
    assert_eq!(r.pending_purges.len(), 1);
    assert_eq!(r.pending_purges[0].due_ms.unwrap(), due);
    assert_eq!(r.pending_purges[0].below, n(1, 3));
}

#[test]
fn the_record_round_trips_with_and_without_the_new_fields() {
    let plain = record();
    let mut doc = serde_json::to_value(&plain).unwrap();
    for field in [
        "restore",
        "forget_epoch",
        "purge_below",
        "pending_purges",
        "floor_again",
        "left_behind",
        "abandoned",
    ] {
        assert!(
            doc.as_object_mut().unwrap().remove(field).is_some(),
            "{field}"
        );
    }
    assert_eq!(serde_json::from_value::<StoreRecord>(doc).unwrap(), plain);
    let mut full = record();
    let later = T0 + DAY + 2 * HOUR;
    full.note_forget(n(1, 2), 4, T0, true);
    full.note_forget(n(2, 2), 6, later, true);
    full.restore_committed(n(2, 1), n(3, 1), 7, later);
    full.note_forget(n(3, 2), 8, later, true);
    full.lower_floor(n(1, 1), later);
    full.restore = Some(restore_of(n(1, 1)));
    full.note_open(n(2, 1), true);
    full.cancel_restore(Some(T0));
    full.restore = Some(Restore {
        undo_forgets: true,
        opened_after: Some(n(3, 0)),
        ..restore_of(n(1, 1))
    });
    assert!(full.purge_below.is_some() && full.floor_again.is_some());
    assert!(!full.left_behind.is_empty() && !full.pending_purges.is_empty());
    assert_eq!(full.abandoned.len(), 1);
    let back: StoreRecord = serde_json::from_value(serde_json::to_value(&full).unwrap()).unwrap();
    assert_eq!(back, full);
    // A record from before a restore noted the open that loaded it: never opened, nothing
    // abandoned, and every purge from before any restore was asked for.
    let mut doc = serde_json::to_value(&full).unwrap();
    doc["restore"]
        .as_object_mut()
        .unwrap()
        .remove("opened_after")
        .unwrap();
    doc.as_object_mut().unwrap().remove("abandoned").unwrap();
    for p in doc["pending_purges"].as_array_mut().unwrap() {
        p.as_object_mut().unwrap().remove("last_epoch").unwrap();
    }
    let old: StoreRecord = serde_json::from_value(doc).unwrap();
    assert_eq!(old.restore.unwrap().opened_after, None);
    assert!(old.abandoned.is_empty());
    assert!(old.pending_purges.iter().all(|p| p.last_epoch == 0));
}

/// A restore of `target` asked for at `T0`, not loaded yet.
fn restore_of(target: Newest) -> Restore {
    Restore {
        target,
        forget_epoch: 0,
        undo_forgets: false,
        requested_ms: T0,
        opened_after: None,
    }
}

#[test]
fn a_restore_cleared_without_its_commit_keeps_exactly_what_its_open_could_write() {
    let mut r = record();
    r.newest = Some(n(2, 3));
    // Never opened: nothing was uploaded for it.
    r.restore = Some(restore_of(n(2, 1)));
    r.cancel_restore(Some(T0));
    assert_eq!(r.restore, None);
    assert!(r.abandoned.is_empty());
    assert!(!r.abandoned(n(2, 4)));
    // Loaded by an open of generation 4 whose own names start at 2 (4-1 was there before),
    // then cleared: open-ended until the store's next open.
    r.restore = Some(restore_of(n(2, 1)));
    r.note_open(n(4, 2), true);
    assert_eq!(r.restore.unwrap().opened_after, Some(n(4, 1)));
    r.cancel_restore(Some(T0));
    assert_eq!(
        r.abandoned,
        [AbandonedRange {
            from: n(4, 1),
            to: None,
            target: n(2, 1),
            evicted: false,
            evicted_ms: None,
        }]
    );
    for name in [n(4, 2), n(4, 9), n(5, 1)] {
        assert!(r.abandoned(name), "{name:?}");
    }
    // Not what was there before its open, however its generation compares.
    for name in [n(4, 1), n(3, 1), n(2, 4), n(2, 3), n(1, 7)] {
        assert!(!r.abandoned(name), "{name:?}");
    }
    // The next open (the same container after a refused commit) closes it at its own first
    // name: what that open writes is the store's own again.
    r.note_open(n(4, 5), false);
    assert_eq!(r.abandoned[0].to, Some(n(4, 5)));
    for name in [n(4, 2), n(4, 4)] {
        assert!(r.abandoned(name), "{name:?}");
    }
    for name in [n(4, 5), n(4, 6), n(5, 1)] {
        assert!(!r.abandoned(name), "{name:?}");
    }
    // An upload counts as the restore's target; anything else as itself.
    assert_eq!(r.counts_as(n(4, 3)), n(2, 1));
    assert_eq!(r.counts_as(n(4, 5)), n(4, 5));
    // A restore loaded by two opens notes the lower one; one of an abandoned upload counts
    // as that upload's own target.
    r.restore = Some(restore_of(n(4, 3)));
    r.note_open(n(6, 1), true);
    r.note_open(n(7, 1), true);
    assert_eq!(r.restore.unwrap().opened_after, Some(n(6, 0)));
    r.cancel_restore(Some(T0));
    assert_eq!(
        r.abandoned[1],
        AbandonedRange {
            from: n(6, 0),
            to: None,
            target: n(2, 1),
            evicted: false,
            evicted_ms: None,
        }
    );
}

#[test]
fn an_open_never_writes_a_name_an_abandoned_range_holds() {
    let mut r = record();
    r.newest = Some(n(1, 4));
    assert_eq!(r.first_sequence(1, Some(2)), 5, "above `newest`");
    assert_eq!(r.first_sequence(2, None), 1);
    // A restore loaded under generation 2 from 3 on, cancelled, then a reopen at 6 whose
    // listing lost everything to thinning: it starts at 6 again, not at 1.
    r.restore = Some(restore_of(n(1, 1)));
    r.note_open(n(2, 3), true);
    assert_eq!(
        r.first_sequence(2, None),
        3,
        "above the waiting restore's open"
    );
    r.cancel_restore(Some(T0));
    assert_eq!(
        r.first_sequence(2, None),
        3,
        "above an open-ended range's start"
    );
    r.note_open(n(2, 6), false);
    assert_eq!(r.first_sequence(2, None), 6, "at a closed range's end");
    assert_eq!(r.first_sequence(2, Some(7)), 8);
    assert_eq!(r.first_sequence(3, None), 1);
}

/// The upload of an undo restore that was cancelled: it holds the forgotten memory, so it
/// is from before the forget for every rule, and it goes when its target would.
#[test]
fn an_abandoned_upload_counts_as_its_target_and_goes_when_its_target_would() {
    let mut r = record();
    r.newest = Some(n(1, 5));
    r.note_forget(n(1, 5), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    r.ask_restore(n(1, 3), true, false, T0 + MIN).unwrap();
    r.note_open(n(2, 1), true);
    r.cancel_restore(Some(T0));
    // The successor opens without writing.
    r.note_open(n(3, 1), false);
    let copy = n(2, 1);
    assert!(r.abandoned(copy));
    assert!(
        r.holds_forgotten(copy),
        "shown as holding a forgotten memory"
    );
    assert!(!r.holds_forgotten(n(1, 5)));
    assert_eq!(r.remove_at(copy, T0 + HOUR), Some(due));
    let names = [n(1, 3), n(1, 5), copy].map(|x| x.name().unwrap());
    assert_eq!(
        r.abandoned_names(&names, T0 + HOUR),
        [AbandonedName {
            name: copy.name().unwrap(),
            remove_at_ms: Some(due)
        }]
    );
    // Restoring it needs the confirmation inside the day, and is refused after it.
    assert_eq!(
        r.clone().ask_restore(copy, false, false, T0 + HOUR),
        Err(RestoreRefused::UndoesForgets)
    );
    assert_eq!(r.clone().ask_restore(copy, true, false, T0 + HOUR), Ok(()));
    assert_eq!(
        r.clone().ask_restore(copy, true, false, due),
        Err(RestoreRefused::BelowFloor)
    );
    // From the due time on it goes at once.
    assert_eq!(r.remove_at(copy, due + DAY), Some(due + DAY));
    assert!(
        r.abandoned_names(&names, due)
            .iter()
            .all(|a| a.remove_at_ms == Some(due))
    );
}

#[test]
fn an_abandoned_range_stays_until_no_rule_needs_it() {
    // An undo restore's upload: kept while `newest` passes it, until the floor does.
    let mut r = record();
    r.newest = Some(n(1, 5));
    r.note_forget(n(1, 5), 1, T0, true);
    r.ask_restore(n(1, 3), true, false, T0).unwrap();
    r.note_open(n(2, 1), true);
    r.cancel_restore(Some(T0));
    r.note_open(n(3, 1), false);
    r.newest = Some(n(3, 1));
    let due = r.pending_purges[0].due_ms.unwrap();
    r.fold_due(due + DAY);
    assert_eq!(
        r.abandoned.len(),
        1,
        "its names still hold the forgotten memory"
    );
    // A later forget above it falls due: everything in it is below the floor.
    r.note_forget(n(3, 2), 2, due + DAY, true);
    let later = r.pending_purges[0].due_ms.unwrap();
    r.fold_due(later - 1);
    assert_eq!(r.abandoned.len(), 1);
    r.fold_due(later);
    assert!(r.abandoned.is_empty());
    // An ordinary restore's upload holds nothing forgotten: kept while open could still
    // reach it, dropped once `newest` passes it.
    let mut r = record();
    r.newest = Some(n(1, 5));
    r.ask_restore(n(1, 3), false, false, T0).unwrap();
    r.note_open(n(2, 1), true);
    r.cancel_restore(Some(T0));
    r.fold_due(T0);
    assert_eq!(r.abandoned.len(), 1, "open-ended");
    r.note_open(n(3, 1), false);
    r.newest = Some(n(2, 9));
    r.fold_due(T0);
    assert_eq!(r.abandoned.len(), 1, "a name above `newest` is still in it");
    r.newest = Some(n(3, 1));
    r.fold_due(T0);
    assert!(r.abandoned.is_empty());
}

/// Nine undo restores in a row, each loaded and cancelled: none is refused. The ninth range
/// evicts the oldest: its copy goes at once, open never loads it meanwhile, and the open
/// whose listing no longer shows it drops the range. A restore of the newest copy works.
#[test]
fn a_ninth_abandoned_range_evicts_the_oldest_and_restores_go_on() {
    let mut r = record();
    r.newest = Some(n(1, 5));
    r.note_forget(n(1, 5), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    for g in 2..11 {
        assert_eq!(r.ask_restore(n(1, 3), true, false, T0), Ok(()), "{g}");
        r.note_open(n(g, 1), true);
        r.cancel_restore(Some(T0));
    }
    r.note_open(n(11, 1), false);
    let evicted: Vec<bool> = r.abandoned.iter().map(AbandonedRange::evicted).collect();
    assert_eq!(evicted, [[true].as_slice(), &[false; 8]].concat());
    let (oldest, newest_copy) = (n(2, 1), n(10, 1));
    assert_eq!(r.remove_at(oldest, T0 + HOUR), Some(T0 + HOUR), "at once");
    assert_eq!(r.remove_at(newest_copy, T0 + HOUR), Some(due));
    assert!(r.abandoned(oldest), "never loaded meanwhile");
    assert_eq!(r.counts_as(oldest), n(1, 3));
    let names = |xs: &[Newest]| -> Vec<_> { xs.iter().map(|x| x.name().unwrap()).collect() };
    assert_eq!(
        r.abandoned_names(&names(&[n(1, 5), oldest, newest_copy]), T0 + HOUR),
        [
            AbandonedName {
                name: oldest.name().unwrap(),
                remove_at_ms: Some(T0 + HOUR)
            },
            AbandonedName {
                name: newest_copy.name().unwrap(),
                remove_at_ms: Some(due)
            }
        ]
    );
    // Kept while an open's listing still shows its copy, and while an upload whose link was
    // signed before the eviction may still land; dropped after that once it does not.
    let wait = LINK_TTL_MS + EVICTED_UPLOAD_MARGIN_MS;
    assert_eq!(r.abandoned[0].evicted_ms, Some(T0));
    r.drop_evicted(
        &names(&[n(1, 3), n(1, 5), oldest, newest_copy]),
        T0 + DAY,
        LINK_TTL_MS,
    );
    assert_eq!(r.abandoned.len(), 9);
    r.drop_evicted(
        &names(&[n(1, 3), n(1, 5), newest_copy]),
        T0 + wait,
        LINK_TTL_MS,
    );
    assert_eq!(r.abandoned.len(), 9, "an upload may still land");
    r.drop_evicted(
        &names(&[n(1, 3), n(1, 5), newest_copy]),
        T0 + wait + 1,
        LINK_TTL_MS,
    );
    assert_eq!(r.abandoned.len(), 8);
    assert!(r.abandoned.iter().all(|a| !a.evicted()));
    assert!(!r.abandoned(oldest));
    // A tenth evicts the next oldest; the newest copy restores as its target.
    r.ask_restore(n(1, 3), true, false, T0).unwrap();
    r.note_open(n(12, 1), true);
    r.cancel_restore(Some(T0));
    assert!(r.abandoned[0].evicted() && r.abandoned[0].from == n(3, 0));
    assert_eq!(r.abandoned.iter().filter(|a| !a.evicted()).count(), 8);
    assert_eq!(
        r.clone().ask_restore(newest_copy, false, false, T0 + HOUR),
        Err(RestoreRefused::UndoesForgets)
    );
    assert_eq!(r.ask_restore(newest_copy, true, false, T0 + HOUR), Ok(()));
    // A range written before eviction existed reads as kept.
    let mut doc = serde_json::to_value(r.abandoned[1]).unwrap();
    doc.as_object_mut().unwrap().remove("evicted").unwrap();
    doc.as_object_mut().unwrap().remove("evicted_ms").unwrap();
    let old: AbandonedRange = serde_json::from_value(doc).unwrap();
    assert!(!old.evicted());
}

/// A ninth range pushed out off the router (the operator's cancel) has no time: it goes at
/// once and is never loaded like any other, and the router's next open stamps it with its
/// own clock and keeps it, whatever time has passed. The wait for an upload on its way
/// counts from that stamp.
#[test]
fn a_range_pushed_out_off_the_router_waits_from_the_routers_next_open() {
    let mut r = record();
    r.newest = Some(n(1, 5));
    r.note_forget(n(1, 5), 1, T0, true);
    for g in 2..11 {
        r.ask_restore(n(1, 3), true, false, T0).unwrap();
        r.note_open(n(g, 1), true);
        r.cancel_restore(None);
    }
    let oldest = n(2, 1);
    assert!(r.abandoned[0].evicted() && r.evicted(oldest));
    assert_eq!(r.abandoned[0].evicted_ms, None);
    assert_eq!(r.remove_at(oldest, T0), Some(T0), "at once");
    assert!(r.abandoned(oldest), "never loaded");
    let listed: Vec<_> = [n(1, 3), n(1, 5), n(10, 1)]
        .iter()
        .map(|x| x.name().unwrap())
        .collect();
    let open = T0 + DAY;
    r.drop_evicted(&listed, open, LINK_TTL_MS);
    assert_eq!(
        r.abandoned.len(),
        9,
        "kept though none of its names is listed"
    );
    assert_eq!(r.abandoned[0].evicted_ms, Some(open), "stamped by the open");
    let wait = LINK_TTL_MS + EVICTED_UPLOAD_MARGIN_MS;
    r.drop_evicted(&listed, open + wait, LINK_TTL_MS);
    assert_eq!(r.abandoned.len(), 9, "an upload may still land");
    r.drop_evicted(&listed, open + wait + 1, LINK_TTL_MS);
    assert_eq!(r.abandoned.len(), 8);
    assert!(!r.abandoned(oldest));
}

/// A copy whose range a ninth one pushed out is never a restore target, whatever the
/// flags: it goes at once, and what it holds is its range's target, which can be restored
/// instead. A restore of such a copy that already waits (written before this refusal) has
/// expired, and the open that drops it sets its uploads apart before it drops the evicted
/// range, so they count as the snapshot from before the forget: shown as holding the
/// forgotten memory, restorable only with the flag inside the day, gone when it is over.
#[test]
fn a_copy_a_ninth_range_pushed_out_is_never_a_restore_target() {
    let mut r = record();
    r.newest = Some(n(1, 5));
    r.note_forget(n(1, 5), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    for g in 2..11 {
        r.ask_restore(n(1, 3), true, false, T0).unwrap();
        r.note_open(n(g, 1), true);
        r.cancel_restore(Some(T0));
    }
    r.note_open(n(11, 1), false);
    let copy = n(2, 1);
    assert!(r.abandoned[0].evicted() && r.evicted(copy));
    assert_eq!(r.counts_as(copy), n(1, 3));
    for (undo, below_floor) in [(false, false), (true, false), (true, true)] {
        assert_eq!(
            r.clone().ask_restore(copy, undo, below_floor, T0 + MIN),
            Err(RestoreRefused::Evicted),
            "{undo} {below_floor}"
        );
    }
    assert_eq!(
        r.clone().ask_restore(n(1, 3), true, false, T0 + MIN),
        Ok(()),
        "its target instead"
    );
    // A waiting restore of the copy, loaded by generation 12, which uploaded (12, 1).
    r.restore = Some(Restore {
        forget_epoch: 1,
        undo_forgets: true,
        opened_after: Some(n(12, 0)),
        ..restore_of(copy)
    });
    assert!(r.restore_expired(T0 + MIN), "expired at once");
    // The next open, an hour later, drops it, then the evicted range its listing no longer
    // shows; its own range pushes out the next oldest, kept until an upload may land.
    let upload = n(12, 1);
    let listed: Vec<_> = [n(1, 3), n(1, 5), n(10, 1), upload]
        .iter()
        .map(|x| x.name().unwrap())
        .collect();
    r.cancel_restore(Some(T0 + HOUR));
    r.drop_evicted(&listed, T0 + HOUR, LINK_TTL_MS);
    r.note_open(n(13, 1), false);
    assert!(!r.evicted(copy) && !r.abandoned(copy), "dropped");
    assert!(r.evicted(n(3, 1)), "pushed out just now, not listed, kept");
    assert!(r.abandoned(upload));
    assert_eq!(r.counts_as(upload), n(1, 3));
    assert!(r.holds_forgotten(upload));
    assert_eq!(r.remove_at(upload, T0 + HOUR), Some(due));
    assert_eq!(
        r.clone().ask_restore(upload, false, false, T0 + HOUR),
        Err(RestoreRefused::UndoesForgets)
    );
    assert_eq!(
        r.ask_restore(upload, true, false, due),
        Err(RestoreRefused::BelowFloor)
    );
}

/// A restore into a remembered range, loaded and cancelled, and its copy then passed by
/// `newest`: the copy still counts as its target, so restoring it goes back and is a new
/// forget, like restoring that target itself.
#[test]
fn a_cancelled_copy_of_a_snapshot_inside_a_remembered_range_still_goes_back() {
    let mut r = record();
    r.newest = Some(n(1, 2));
    r.note_forget(n(1, 2), 1, T0, true);
    r.ask_restore(n(1, 1), true, false, T0 + MIN).unwrap();
    r.note_open(n(2, 1), true);
    r.newest = Some(n(2, 1));
    assert!(r.restore_committed(n(1, 1), n(2, 1), 2, T0 + MIN));
    assert!(r.pending_purges.is_empty());
    r.newest = Some(n(2, 2));
    // A restore of (1, 2), inside the range the undo jumped over, loaded by generation 3
    // and cancelled; the next open saves above its copy.
    r.ask_restore(n(1, 2), false, false, T0 + 2 * MIN).unwrap();
    r.note_open(n(3, 1), true);
    r.cancel_restore(Some(T0));
    r.note_open(n(4, 1), false);
    r.newest = Some(n(4, 1));
    r.fold_due(T0 + 3 * MIN);
    let copy = n(3, 1);
    assert_eq!(r.abandoned.len(), 1, "kept: its target goes back");
    assert_eq!(r.counts_as(copy), n(1, 2));
    for target in [copy, n(1, 2)] {
        let mut r = r.clone();
        let now = T0 + 4 * MIN;
        r.ask_restore(target, false, false, now).unwrap();
        r.note_open(n(5, 1), true);
        r.newest = Some(n(5, 1));
        r.fold_due(now);
        r.restore_committed(target, n(5, 1), 4, now);
        let p = r
            .pending_purges
            .iter()
            .find(|p| p.below == n(5, 1))
            .copied()
            .unwrap_or_else(|| panic!("a purge below the commit of {target:?}"));
        assert!(p.due_ms.unwrap() > now + DAY && p.due_ms.unwrap() <= now + DAY + HOUR);
    }
}

#[test]
fn a_restore_whose_target_fell_below_the_floor_has_expired() {
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    assert!(!r.restore_expired(T0));
    r.ask_restore(n(1, 3), true, false, T0).unwrap();
    assert!(!r.restore_expired(due - 1));
    assert!(r.restore_expired(due));
    // A target above the floor never expires this way.
    let mut r = record();
    r.note_forget(n(1, 5), 1, T0, true);
    r.ask_restore(n(1, 6), false, false, T0).unwrap();
    assert!(!r.restore_expired(due + DAY));
}

#[test]
fn a_restore_asked_for_before_a_forget_was_committed_is_dropped_with_or_without_the_flag() {
    for undo in [false, true] {
        let mut r = record();
        r.note_forget(n(1, 5), 1, T0, true);
        assert!(!r.forgot_meanwhile(), "no restore waits");
        r.ask_restore(n(1, 3), true, false, T0 + MIN).unwrap();
        r.restore.as_mut().unwrap().undo_forgets = undo;
        // A late commit with an equal counter is no forget.
        r.note_forget(n(1, 6), 1, T0 + 2 * MIN, true);
        assert!(!r.forgot_meanwhile());
        r.note_forget(n(1, 7), 2, T0 + 2 * MIN, true);
        assert!(r.forgot_meanwhile(), "{undo}");
    }
}

/// A waiting restore of a cancelled undo restore's copy expires when the copy's own target
/// falls below the floor, though the copy's name lies above it.
#[test]
fn a_restore_of_a_cancelled_copy_expires_with_the_copys_target() {
    let mut r = record();
    r.newest = Some(n(1, 5));
    r.note_forget(n(1, 5), 1, T0, true);
    let due = r.pending_purges[0].due_ms.unwrap();
    r.ask_restore(n(1, 3), true, false, T0 + MIN).unwrap();
    r.note_open(n(2, 1), true);
    r.cancel_restore(Some(T0));
    r.note_open(n(3, 1), false);
    let copy = n(2, 1);
    r.ask_restore(copy, true, false, T0 + 2 * MIN).unwrap();
    assert!(!r.restore_expired(due - 1));
    assert_eq!(r.floor_at(due), Some(n(1, 5)), "below the copy's name");
    assert!(r.restore_expired(due), "its copy holds (1, 3)");
}

/// Checks both bounds at `now` for every forget in `forgets` (its snapshot and its time),
/// whose names rise with time: nothing below a forget goes before 24 hours have passed,
/// and all of it is below the floor after 25.
fn bounds_hold(r: &StoreRecord, forgets: &[(Newest, i64)], now: i64) -> Result<(), String> {
    let floor = r.floor_at(now);
    for &(name, at) in forgets {
        let age = now - at;
        if age < DAY && floor.is_some_and(|f| f >= name) {
            return Err(format!(
                "{name:?}, {age} ms old, is under the floor {floor:?}"
            ));
        }
        if age >= DAY + HOUR && floor.is_none_or(|f| f < name) {
            return Err(format!(
                "{name:?}, {age} ms old, is above the floor {floor:?}"
            ));
        }
    }
    Ok(())
}

#[test]
fn a_forget_every_minute_for_a_week_never_leaves_more_than_26_entries() {
    let mut r = record();
    let mut forgets = Vec::new();
    for i in 0..7 * 24 * 60u64 {
        let now = T0 + i64::try_from(i).unwrap() * MIN;
        let name = n(1, i + 1);
        r.note_forget(name, i + 1, now, true);
        forgets.push((name, now));
        assert!(r.pending_purges.len() <= 26, "{}", r.pending_purges.len());
        bounds_hold(&r, &forgets, now).unwrap();
    }
}

proptest::proptest! {
    #[test]
    fn forgets_at_any_pace_keep_the_list_short_and_the_window_between_24_and_25_hours(
        gaps in proptest::collection::vec(1i64..3 * HOUR, 1..400),
    ) {
        let mut r = record();
        let mut forgets = Vec::new();
        let mut now = T0;
        for (i, gap) in gaps.into_iter().enumerate() {
            now += gap;
            let name = n(1, i as u64 + 1);
            r.note_forget(name, i as u64 + 1, now, true);
            forgets.push((name, now));
            proptest::prop_assert!(r.pending_purges.len() <= 26);
            proptest::prop_assert!(r
                .pending_purges
                .iter()
                .all(|p: &PendingPurge| p.first <= p.below));
            if let Err(e) = bounds_hold(&r, &forgets, now) {
                return Err(proptest::test_runner::TestCaseError::fail(e));
            }
            // Also between forgets: half way to the next one.
            if let Err(e) = bounds_hold(&r, &forgets, now + gap / 2) {
                return Err(proptest::test_runner::TestCaseError::fail(e));
            }
        }
    }
}

/// A store driven through random steps, the way the broker, the operator's command and the
/// lifecycle task drive its record, with every snapshot's memories known.
mod walk {
    use std::collections::{BTreeMap, BTreeSet};

    use knoggin_core::Timestamp;
    use knoggin_core::snapshot::{SnapshotObject, ThinRules, thin};
    use knoggin_state::record::{Newest, StoreRecord};

    use super::{DAY, HOUR, LINK_TTL_MS, T0, n, record};

    /// One step.
    #[derive(Debug, Clone)]
    pub(crate) enum Step {
        /// A new memory, saved and committed.
        Write,
        /// A live memory forgotten, saved and committed: the forget answered.
        Forget(usize),
        /// A live memory forgotten and uploaded, then the container dies before its commit.
        ForgetLost(usize),
        /// A late commit with a forget counter this many below the record's (0: equal).
        Stale(u64),
        /// The clock moves: forward, not at all, or back.
        Clock(i64),
        /// A lifecycle pass.
        Thin,
        /// The due purges folded.
        Fold,
        /// The operator asks for a restore of the `pick`-th listed snapshot, with a clock
        /// `skew` off the routers' clocks.
        Ask {
            pick: usize,
            undo: bool,
            below_floor: bool,
            skew: i64,
        },
        /// `--cancel`.
        Cancel,
        /// An open by a new container that cuts the old one off, or by the same container
        /// after it dropped the store.
        Open { new: bool },
        /// The container that loaded a restore commits its upload.
        CommitRestore,
    }

    struct Object {
        memories: BTreeSet<u32>,
        epoch: u64,
        at: i64,
        /// An ordinary save, not what a restore uploaded before its commit.
        save: bool,
        /// For a restore's upload: the save whose memories it holds, followed through
        /// uploads of uploads. Kept by the walk itself, not read from the record.
        origin: Newest,
    }

    /// A memory whose forget answered: no snapshot may hold it from `gone_by` on.
    struct Forgotten {
        name: Newest,
        /// The record's forget counter after the forget's commit.
        epoch: u64,
        at: i64,
        gone_by: i64,
    }

    pub(crate) struct Walk {
        r: StoreRecord,
        now: i64,
        latest: i64,
        bucket: BTreeMap<Newest, Object>,
        generation: u64,
        next: u64,
        live: BTreeSet<u32>,
        epoch: u64,
        memories: u32,
        /// The container holds the store.
        open: bool,
        dead: bool,
        /// The restore this container loaded: its target, its upload, and the save whose
        /// memories they hold.
        restoring: Option<(Newest, Newest, Newest)>,
        forgotten: BTreeMap<u32, Forgotten>,
        /// Memories a committed undo brought back, with the names it jumped over.
        back: BTreeMap<u32, (Newest, Newest)>,
        /// For each committed undo, the names that lack a memory it brought back: from the
        /// first forget snapshot it undid up to its commit. The record must remember a
        /// range around each for good, as a restore there goes back.
        remembered: Vec<(Newest, Newest)>,
    }

    impl Walk {
        pub(crate) fn new() -> Self {
            Self {
                r: record(),
                now: T0,
                latest: T0,
                bucket: BTreeMap::new(),
                generation: 1,
                next: 1,
                live: BTreeSet::new(),
                epoch: 0,
                memories: 0,
                open: true,
                dead: false,
                restoring: None,
                forgotten: BTreeMap::new(),
                back: BTreeMap::new(),
                remembered: Vec::new(),
            }
        }

        pub(crate) fn run(&mut self, step: &Step) -> Result<(), String> {
            match *step {
                Step::Write => {
                    if self.writable() {
                        self.memories += 1;
                        self.live.insert(self.memories);
                        self.save_and_commit();
                    }
                }
                Step::Forget(i) => self.forget(i)?,
                Step::ForgetLost(i) => {
                    if let Some(m) = self.pick_live(i) {
                        self.live.remove(&m);
                        self.epoch += 1;
                        self.upload(None);
                        self.open = false;
                        self.dead = true;
                    }
                }
                Step::Stale(k) => {
                    if let Some(newest) = self.r.newest {
                        let before = self.r.clone();
                        let epoch = self.r.forget_epoch.saturating_sub(k);
                        self.r.note_forget(newest, epoch, self.now, true);
                        if self.r != before {
                            return Err("an equal or lower counter changed the record".into());
                        }
                    }
                }
                Step::Clock(dt) => {
                    self.now += dt;
                    self.latest = self.latest.max(self.now);
                }
                Step::Thin => self.thin()?,
                Step::Fold => {
                    self.r.fold_due(self.now);
                }
                Step::Ask {
                    pick,
                    undo,
                    below_floor,
                    skew,
                } => self.ask(pick, undo, below_floor, skew)?,
                Step::Cancel => self.r.cancel_restore(None),
                Step::Open { new } => self.open_store(new)?,
                Step::CommitRestore => self.commit_restore()?,
            }
            self.always()
        }

        fn writable(&self) -> bool {
            self.open && self.restoring.is_none()
        }

        fn pick_live(&self, i: usize) -> Option<u32> {
            if !self.writable() || self.live.is_empty() {
                return None;
            }
            self.live.iter().nth(i % self.live.len()).copied()
        }

        /// Uploads the live memories under the next name: a save, or with `restored` the
        /// upload of a restore's container, holding the memories of that save.
        fn upload(&mut self, restored: Option<Newest>) -> Newest {
            let name = n(self.generation, self.next);
            self.next += 1;
            self.bucket.insert(
                name,
                Object {
                    memories: self.live.clone(),
                    epoch: self.epoch,
                    at: self.now,
                    save: restored.is_none(),
                    origin: restored.unwrap_or(name),
                },
            );
            name
        }

        /// The save whose memories snapshot `k` holds: itself, or for a restore's upload
        /// that was never committed, the save its target came from.
        fn held(&self, k: Newest) -> Newest {
            let o = &self.bucket[&k];
            if o.save { k } else { o.origin }
        }

        /// A save and its commit, in the broker's order.
        fn save_and_commit(&mut self) -> Newest {
            let name = self.upload(None);
            self.r.note_forget(name, self.epoch, self.now, true);
            if self.r.newest.is_none_or(|x| name > x) {
                self.r.newest = Some(name);
                self.r.fold_due(self.now);
            }
            name
        }

        fn forget(&mut self, i: usize) -> Result<(), String> {
            let Some(m) = self.pick_live(i) else {
                return Ok(());
            };
            self.live.remove(&m);
            self.back.remove(&m);
            self.epoch += 1;
            let name = self.save_and_commit();
            let gone_by = self.gone_by(name, self.now)?;
            self.forgotten.insert(
                m,
                Forgotten {
                    name,
                    epoch: self.r.forget_epoch,
                    at: self.now,
                    gone_by,
                },
            );
            Ok(())
        }

        /// When everything below `name`, made a forget snapshot at `at`, is purged by the
        /// record: never sooner than 24 hours, and no later than 25 while the clock has not
        /// gone back.
        fn gone_by(&self, name: Newest, at: i64) -> Result<i64, String> {
            let due = self
                .r
                .pending_purges
                .iter()
                .filter(|p| p.below >= name)
                .map(|p| p.due_ms.unwrap())
                .min()
                .ok_or_else(|| format!("no purge below {name:?}"))?;
            if due < at + DAY {
                return Err(format!(
                    "a purge below {name:?} {} ms early",
                    at + DAY - due
                ));
            }
            if self.now >= self.latest && due > at + DAY + HOUR {
                return Err(format!(
                    "a purge below {name:?} {} ms late",
                    due - at - DAY - HOUR
                ));
            }
            Ok(due)
        }

        /// The operator's restore, asked at the operator's clock `self.now + skew`: refused,
        /// or written. A restore is never written for a snapshot that holds a memory whose
        /// forget's day is over, unless the floor was lowered for it. Whatever the operator's
        /// clock, it never raises the floor at any routers' time nor drops a forget, and a
        /// floor it lowers is the target at the operator's time.
        fn ask(
            &mut self,
            pick: usize,
            undo: bool,
            below_floor: bool,
            skew: i64,
        ) -> Result<(), String> {
            if self.bucket.is_empty() {
                return Ok(());
            }
            let op = self.now + skew;
            let target = *self.bucket.keys().nth(pick % self.bucket.len()).unwrap();
            let before = self.r.clone();
            match self.r.ask_restore(target, undo, below_floor, op) {
                // Refused: the update is not written.
                Err(_) => self.r = before,
                Ok(()) => {
                    for t in (-4..76).map(|k| self.now + k * HOUR) {
                        if self.r.floor_at(t) > before.floor_at(t) {
                            return Err(format!(
                                "the floor at now{:+}h raised by a restore asked at now{skew:+}ms",
                                (t - self.now) / HOUR
                            ));
                        }
                    }
                    if self.r.newest_forget() < before.newest_forget() {
                        return Err("a restore request lowered the newest forget".into());
                    }
                    if self.r.floor_at(op) < before.floor_at(op) {
                        let held = self.r.counts_as(target);
                        if self.r.floor_at(op) != Some(held) {
                            return Err(format!(
                                "a floor lowered to {:?}, not the target {held:?}",
                                self.r.floor_at(op)
                            ));
                        }
                        // The bucket-versions runbook: a lowered floor starts the day again.
                        for f in self.forgotten.values_mut() {
                            f.gone_by = f.gone_by.max(op + DAY + HOUR);
                        }
                    } else if let Some(m) = self.bucket[&target]
                        .memories
                        .iter()
                        .find(|m| self.forgotten.get(m).is_some_and(|f| f.gone_by <= op))
                    {
                        return Err(format!(
                            "a restore of {target:?}, which holds {m}, forgotten more than a day ago"
                        ));
                    }
                }
            }
            Ok(())
        }

        /// The broker's open: the restore checks, then the restore target or the highest
        /// name at or above `newest` that no abandoned restore uploaded.
        fn open_store(&mut self, new: bool) -> Result<(), String> {
            if new || self.dead {
                self.generation += 1;
                self.next = 1;
            } else if self.open {
                return Ok(());
            }
            let listed = self
                .bucket
                .keys()
                .filter(|k| k.generation == self.generation)
                .map(|k| k.sequence)
                .max();
            self.next = self.r.first_sequence(self.generation, listed);
            let mut loaded = None;
            if let Some(w) = self.r.restore {
                let dropped = !self.bucket.contains_key(&w.target)
                    || self.r.restore_expired(self.now)
                    || self.now - w.requested_ms > 7 * DAY
                    || self.r.forgot_meanwhile();
                if dropped {
                    self.r.cancel_restore(Some(self.now));
                } else {
                    loaded = Some(w);
                }
            }
            let names: Vec<_> = self.bucket.keys().filter_map(|k| k.name()).collect();
            self.r.drop_evicted(&names, self.now, LINK_TTL_MS);
            self.r
                .note_open(n(self.generation, self.next), loaded.is_some());
            self.open = true;
            self.dead = false;
            self.restoring = None;
            if let Some(w) = loaded {
                self.live = self.bucket[&w.target].memories.clone();
                self.epoch = self.r.forget_epoch + 1;
                for (m, f) in &self.forgotten {
                    if self.live.contains(m)
                        && !(w.undo_forgets && f.epoch <= w.forget_epoch && self.now < f.gone_by)
                    {
                        return Err(format!("a restore loaded memory {m}, never undone"));
                    }
                }
                let held = self.held(w.target);
                let copy = self.upload(Some(held));
                self.restoring = Some((w.target, copy, held));
                return Ok(());
            }
            let newest = self.r.newest;
            let chosen = self
                .bucket
                .iter()
                .rev()
                .find(|(k, _)| newest.is_none_or(|x| **k >= x) && !self.r.abandoned(**k));
            match chosen {
                Some((_, o)) => {
                    self.live = o.memories.clone();
                    self.epoch = o.epoch.max(self.r.forget_epoch);
                }
                None if newest.is_some() => return Err("the newest snapshot is gone".into()),
                None => self.live.clear(),
            }
            if let Some(m) = self.live.iter().find(|m| self.forgotten.contains_key(m)) {
                return Err(format!("open loaded forgotten memory {m}"));
            }
            Ok(())
        }

        /// The broker's commit of a restore, then what the memories become.
        fn commit_restore(&mut self) -> Result<(), String> {
            let Some((target, copy, held)) = self.restoring.filter(|_| self.open) else {
                return Ok(());
            };
            let changed =
                self.r.abandoned(copy) || self.r.restore.map(|w| w.target) != Some(target);
            if changed || self.r.restore_expired(self.now) || self.r.forgot_meanwhile() {
                if !changed {
                    // Dropped as expired or forgot_meanwhile.
                    self.r.cancel_restore(Some(self.now));
                }
                // 409: the container drops the store.
                self.restoring = None;
                self.open = false;
                return Ok(());
            }
            let asked = self.r.restore.unwrap().forget_epoch;
            self.r.newest = Some(copy);
            self.r.fold_due(self.now);
            let undid = self.r.restore_committed(target, copy, self.epoch, self.now);
            self.restoring = None;
            self.bucket.get_mut(&copy).unwrap().save = true;
            // The forgets the restore undid: made after the save its target holds,
            // committed before it was asked for. What the target holds is back, and the
            // names the store jumped over are remembered.
            let undone: Vec<(u32, Newest)> = self
                .forgotten
                .iter()
                .filter(|(_, f)| f.name > held && f.epoch <= asked)
                .map(|(m, f)| (*m, f.name))
                .collect();
            if let Some(first) = undone.iter().map(|(_, name)| *name).min() {
                if !undid {
                    return Err(format!("an undo of {undone:?} was not counted as one"));
                }
                self.remembered.push((first, copy));
            }
            for (m, _) in undone {
                self.forgotten.remove(&m);
                if self.live.contains(&m) {
                    self.back.insert(m, (held, copy));
                }
            }
            if let Some(m) = self.live.iter().find(|m| self.forgotten.contains_key(m)) {
                return Err(format!("a restore brought back memory {m}, never undone"));
            }
            // Back where a memory a restore brought back is forgotten: a new forget.
            let left: Vec<(u32, (Newest, Newest))> = self
                .back
                .iter()
                .filter(|(m, _)| !self.live.contains(m))
                .map(|(m, r)| (*m, *r))
                .collect();
            for (m, (from, to)) in left {
                self.back.remove(&m);
                if from < held && held < to {
                    let gone_by = self.gone_by(copy, self.now)?;
                    self.forgotten.insert(
                        m,
                        Forgotten {
                            name: copy,
                            epoch: self.r.forget_epoch,
                            at: self.now,
                            gone_by,
                        },
                    );
                }
            }
            Ok(())
        }

        /// A lifecycle pass at `now`: nothing a rule needs goes, and every forgotten memory
        /// whose time has come is gone from every snapshot.
        fn thin(&mut self) -> Result<(), String> {
            let now = self.now;
            let names: Vec<_> = self.bucket.keys().filter_map(|k| k.name()).collect();
            let objects: Vec<SnapshotObject> = self
                .bucket
                .iter()
                .map(|(k, o)| SnapshotObject {
                    name: k.name().unwrap(),
                    prev: None,
                    last_modified: Timestamp::from_millis(o.at),
                    size_bytes: 0,
                })
                .collect();
            let pending = self.r.not_due_firsts(now);
            let abandoned = self.r.abandoned_names(&names, now);
            let floor = self.r.floor_at(now);
            let rules = ThinRules {
                newest: self.r.newest.and_then(Newest::name),
                restore: self.r.restore.and_then(|w| w.target.name()),
                floor: floor.and_then(Newest::name),
                pending: &pending,
                abandoned: &abandoned,
                retention_days: 7,
                ..ThinRules::default()
            };
            // What the rules need: the recorded newest, the highest name open may load (not
            // an abandoned upload, nor one of a waiting restore that has expired), a restore
            // target that has not expired, and the undo point of each forget that is not due.
            let loadable: Vec<Newest> = self
                .bucket
                .keys()
                .copied()
                .filter(|k| !abandoned.iter().any(|a| Newest::from(a.name) == *k))
                .collect();
            let mut needed: Vec<Newest> = loadable.iter().max().copied().into_iter().collect();
            needed.extend(self.r.newest.filter(|x| self.bucket.contains_key(x)));
            if let Some(w) = self.r.restore
                && self.bucket.contains_key(&w.target)
                && !self.r.restore_expired(now)
                && !abandoned.iter().any(|a| {
                    a.name == w.target.name().unwrap() && a.remove_at_ms.is_some_and(|t| t <= now)
                })
            {
                needed.push(w.target);
            }
            for first in &pending {
                let first = Newest::from(*first);
                if let Some(u) = loadable.iter().filter(|k| **k < first).max()
                    && floor.is_none_or(|f| *u >= f)
                {
                    needed.push(*u);
                }
            }
            let labels = thin(&objects, &rules, Timestamp::from_millis(now));
            for (name, label) in names.iter().zip(labels) {
                if label.is_none() {
                    self.bucket.remove(&Newest::from(*name));
                }
            }
            if let Some(x) = needed.iter().find(|x| !self.bucket.contains_key(x)) {
                return Err(format!("{x:?} was needed and removed"));
            }
            // The waiting restore's own uploads stay until it is dropped: no open loads
            // them and no restore can be asked for meanwhile.
            let waiting = |k: &Newest| {
                self.r
                    .restore
                    .is_some_and(|w| w.opened_after.is_some_and(|a| *k > a))
                    && self.r.newest.is_none_or(|x| *k > x)
            };
            for (m, f) in &self.forgotten {
                if f.gone_by <= now
                    && let Some((k, _)) = self
                        .bucket
                        .iter()
                        .find(|(k, o)| o.memories.contains(m) && !waiting(k))
                {
                    return Err(format!(
                        "{k:?} still holds memory {m}, forgotten at {}",
                        f.at
                    ));
                }
            }
            Ok(())
        }

        /// What holds after every step: the lists stay short, the names an undo left lacking
        /// a memory stay remembered, an ordinary save is never taken for an abandoned
        /// upload, and a snapshot that holds a forgotten memory is shown as one (so a
        /// restore of it needs a person's yes).
        fn always(&self) -> Result<(), String> {
            let r = &self.r;
            let kept = r.abandoned.iter().filter(|a| !a.evicted()).count();
            if r.pending_purges.len() > 26 || r.left_behind.len() > 8 || kept > 8 {
                return Err(format!(
                    "lists too long: {} purges, {} ranges, {kept} abandoned",
                    r.pending_purges.len(),
                    r.left_behind.len(),
                ));
            }
            if r.pending_purges.iter().any(|p| p.first > p.below) {
                return Err("a purge's first is above its below".into());
            }
            for &(from, to) in &self.remembered {
                if !r.left_behind.iter().any(|x| x.from < from && to <= x.to) {
                    return Err(format!(
                        "the range {from:?}..{to:?} an undo jumped over is lost"
                    ));
                }
            }
            for (k, o) in &self.bucket {
                if o.save && r.abandoned(*k) {
                    return Err(format!("the save {k:?} is taken for an abandoned upload"));
                }
                if let Some(m) = o.memories.iter().find(|m| self.forgotten.contains_key(m))
                    && !r.holds_forgotten(*k)
                {
                    return Err(format!(
                        "{k:?} holds forgotten memory {m} and is not shown so"
                    ));
                }
            }
            Ok(())
        }
    }
}

/// One walk the random ones rarely reach: a restore into a range an undo jumped over,
/// loaded and cancelled, its copy passed by a later save, then restored. Its commit goes
/// back like a restore of that range's snapshot, and the day after, nothing holds the
/// memory the undo brought back.
#[test]
fn a_walk_through_a_cancelled_copy_inside_a_remembered_range_goes_back() {
    use walk::Step::{Ask, Cancel, Clock, CommitRestore, Forget, Open, Thin, Write};
    let ask = |pick: usize, undo: bool| Ask {
        pick,
        undo,
        below_floor: false,
        skew: 0,
    };
    let steps = [
        Write,
        Forget(0),
        ask(0, true),
        Open { new: true },
        CommitRestore,
        Write,
        ask(1, false),
        Open { new: true },
        Cancel,
        Open { new: true },
        Write,
        ask(4, false),
        Open { new: true },
        CommitRestore,
        Clock(DAY + 2 * HOUR),
        Thin,
    ];
    let mut w = walk::Walk::new();
    for (i, s) in steps.iter().enumerate() {
        w.run(s).unwrap_or_else(|e| panic!("step {i} {s:?}: {e}"));
    }
}

/// One walk the random ones reach only now and then: an undo restore loaded, the day of
/// the forget it undoes over before its commit, which drops it as expired. Its upload still
/// holds the forgotten memory, and lies above the floor by name: a restore of it is refused,
/// as it counts as the snapshot below the floor, whatever the flag.
#[test]
fn a_walk_restoring_the_upload_of_a_restore_whose_day_ended_is_refused() {
    use walk::Step::{Ask, Clock, CommitRestore, Forget, Open, Thin, Write};
    let ask = |pick: usize, undo: bool| Ask {
        pick,
        undo,
        below_floor: false,
        skew: 0,
    };
    let steps = [
        Write,
        Forget(0),
        ask(0, true),
        Open { new: true },
        Clock(DAY + 2 * HOUR),
        Thin,
        CommitRestore,
        ask(1, true),
    ];
    let mut w = walk::Walk::new();
    for (i, s) in steps.iter().enumerate() {
        w.run(s).unwrap_or_else(|e| panic!("step {i} {s:?}: {e}"));
    }
}

fn step() -> impl proptest::strategy::Strategy<Value = walk::Step> {
    use proptest::prelude::*;
    use walk::Step;
    prop_oneof![
        4 => Just(Step::Write),
        3 => any::<usize>().prop_map(Step::Forget),
        1 => any::<usize>().prop_map(Step::ForgetLost),
        1 => (0u64..2).prop_map(Step::Stale),
        2 => Just(Step::Clock(0)),
        3 => (1i64..3 * HOUR).prop_map(Step::Clock),
        2 => (DAY - HOUR..DAY + 2 * HOUR).prop_map(Step::Clock),
        1 => (-2 * HOUR..0).prop_map(Step::Clock),
        3 => Just(Step::Thin),
        1 => Just(Step::Fold),
        3 => (
            any::<usize>(),
            any::<bool>(),
            proptest::bool::weighted(0.2),
            prop_oneof![Just(0), -3 * HOUR..3 * HOUR],
        )
            .prop_map(|(pick, undo, below_floor, skew)| Step::Ask {
                pick,
                undo,
                below_floor,
                skew
            }),
        1 => Just(Step::Cancel),
        3 => any::<bool>().prop_map(|new| Step::Open { new }),
        2 => Just(Step::CommitRestore),
    ]
}

proptest::proptest! {
    // 512 cases at least: PROPTEST_CASES can raise it, never lower it.
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(
        std::env::var("PROPTEST_CASES").ok().and_then(|c| c.parse().ok()).unwrap_or(0).max(512)
    ))]
    /// Random sequences of every record method, with equal and lower counters, equal
    /// times, a clock going back, and restores before, inside and after a forget's day: a
    /// forgotten memory is gone from every snapshot once its time has come unless an undo
    /// asked for before its forget named it, open never loads it, no restore is written
    /// for a snapshot that still holds it, the names an undo left lacking a memory stay
    /// remembered, no snapshot a rule needs is removed, and the lists stay short.
    #[test]
    fn the_forget_rules_hold_through_any_walk(steps in proptest::collection::vec(step(), 1..120)) {
        let mut w = walk::Walk::new();
        for (i, s) in steps.iter().enumerate() {
            if let Err(e) = w.run(s) {
                let why = format!("step {i} {s:?}: {e}");
                return Err(proptest::test_runner::TestCaseError::fail(why));
            }
        }
    }
}
