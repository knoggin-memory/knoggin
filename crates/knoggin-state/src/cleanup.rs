// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot maintenance state keyed by the store's stable ID. The snapshot partition
//! is already resealed and erased with the store. Snapshot text readers skip sort keys
//! that are not snapshot names, including readers from earlier releases.

use std::collections::BTreeSet;

use knoggin_core::StoreId;
use knoggin_core::time::MILLIS_PER_DAY;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::{Cond, StateDb, StateError, Write};
use crate::keys;
use crate::record::{
    CleanupReason, FullCopyRequest, FullCopyResult, Newest, RebaseDue, Record, StoreRecord,
    Versioned,
};
use crate::typed::{put, read};

const CLEANUP: &str = "cleanup";
const REFUSED: &str = "cleanup-refused#";

/// Store-life budget shared by exact refusals and eligible change uploads.
pub const CHANGE_REFUSAL_BUDGET: usize = 32;

/// Receipt vector size understood by earlier writers. New change grants leave
/// room for a standalone copy.
pub(crate) const RECENT_SNAPSHOT_GRANTS: usize = 8;

// A writer opened before admission accounted for refusals may already hold eight
// links at the budget. Honour those exact receipts before switching to full copies.
pub(crate) const MAX_REJECTED_CHANGES: usize = CHANGE_REFUSAL_BUDGET + RECENT_SNAPSHOT_GRANTS;

/// Cleanup state that survives ordinary store writes, a writer change or a transfer.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotCleanup {
    /// The latest request. An in-progress request is joined by a retry.
    pub full_copy: Option<CopyRequest>,
    notice: Option<CleanupNotice>,
}

impl Record for SnapshotCleanup {}

/// A request and the time through which a later request must preserve its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyRequest {
    pub request: FullCopyRequest,
    pub retain_until_ms: i64,
}

impl CopyRequest {
    /// Records the terminal answer and keeps it available to retrying pollers.
    pub fn finish(&mut self, result: FullCopyResult, now_ms: i64) {
        self.request.result = Some(result);
        self.retain_until_ms = self
            .retain_until_ms
            .max(now_ms.saturating_add(MILLIS_PER_DAY));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupNotice {
    epoch: u64,
    since_ms: i64,
    pub alerted_ms: Option<i64>,
    pub reason: Option<CleanupReason>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct CopyResult {
    result: FullCopyResult,
}

impl Record for CopyResult {}

#[derive(Serialize, Deserialize)]
struct RefusedChange {
    point: Newest,
}

impl Record for RefusedChange {}

pub(crate) async fn rejected_changes(
    db: &dyn StateDb,
    store: StoreId,
) -> Result<BTreeSet<Newest>, StateError> {
    let rows = db
        .query(
            &keys::snapshot_texts(store),
            REFUSED,
            MAX_REJECTED_CHANGES + 1,
            None,
        )
        .await?;
    if rows.len() > MAX_REJECTED_CHANGES {
        return Err(StateError::Corrupt("a store has too many refused changes"));
    }
    rows.into_iter()
        .map(|item| crate::record::decode::<RefusedChange>(None, item).map(|r| r.value.point))
        .collect()
}

pub(crate) fn rejection_writes(
    old: &StoreRecord,
    new: &StoreRecord,
) -> Result<Vec<Write>, StateError> {
    if new.refused_snapshots.len() > MAX_REJECTED_CHANGES {
        return Err(StateError::Corrupt("a store has too many refused changes"));
    }
    new.refused_snapshots
        .difference(&old.refused_snapshots)
        .map(|&point| {
            let name = point
                .name()
                .ok_or(StateError::Invalid("a refused snapshot has no name"))?;
            put(
                None,
                keys::snapshot_texts(old.id),
                format!("{REFUSED}{name}"),
                &RefusedChange { point },
                None,
                Cond::Absent,
                None,
            )
        })
        .collect()
}

impl SnapshotCleanup {
    /// The notice belongs to the exact wait and forget epoch.
    pub fn notice(&self, record: &StoreRecord) -> Option<CleanupNotice> {
        let wait = record.rebase?;
        self.notice
            .filter(|n| n.epoch == record.forget_epoch && n.since_ms == wait.since_ms)
    }

    /// The outstanding wait including its current reason.
    pub fn wait(&self, record: &StoreRecord) -> Option<RebaseDue> {
        let mut wait = record.rebase?;
        wait.reason = self.notice(record).and_then(|n| n.reason);
        Some(wait)
    }

    /// Sets details for the supplied wait. Its authoritative identity is on the store.
    pub fn notice_mut(&mut self, epoch: u64, since_ms: i64) -> &mut CleanupNotice {
        self.notice = self
            .notice
            .filter(|n| n.epoch == epoch && n.since_ms == since_ms);
        self.notice.get_or_insert(CleanupNotice {
            epoch,
            since_ms,
            alerted_ms: None,
            reason: None,
        })
    }

    pub(crate) fn from_store(record: &StoreRecord, read: Option<&Versioned<Self>>) -> Self {
        if let Some(read) = read {
            return read.value.clone();
        }
        let notice = record.rebase.and_then(|wait| {
            (record.cleanup_alerted_ms.is_some() || wait.reason.is_some()).then_some(
                CleanupNotice {
                    epoch: record.forget_epoch,
                    since_ms: wait.since_ms,
                    reason: wait.reason,
                    alerted_ms: record.cleanup_alerted_ms,
                },
            )
        });
        Self {
            full_copy: record.full_copy_request.map(|request| CopyRequest {
                request,
                retain_until_ms: 0,
            }),
            notice,
        }
    }
}

pub(crate) async fn read_cleanup(
    db: &dyn StateDb,
    store: StoreId,
) -> Result<Option<Versioned<SnapshotCleanup>>, StateError> {
    read(db, None, &keys::snapshot_texts(store), CLEANUP).await
}

pub(crate) async fn read_result(
    db: &dyn StateDb,
    store: StoreId,
    request: Uuid,
) -> Result<Option<FullCopyResult>, StateError> {
    Ok(
        read::<CopyResult>(db, None, &keys::snapshot_texts(store), &result_key(request))
            .await?
            .map(|r| r.value.result),
    )
}

fn result_key(request: Uuid) -> String {
    format!("cleanup-result#{request}")
}

pub(crate) fn writes(
    store: StoreId,
    prior: Option<&Versioned<SnapshotCleanup>>,
    old: &SnapshotCleanup,
    next: &SnapshotCleanup,
) -> Result<Vec<Write>, StateError> {
    let pk = keys::snapshot_texts(store);
    let mut writes = Vec::new();
    if let Some(copy) = old.full_copy
        && let Some(result) = copy.request.result
        && let Some(replacement) = next
            .full_copy
            .filter(|entry| entry.request.id != copy.request.id)
    {
        // Legacy requests did not have a polling deadline. Give such a result the
        // replacement's window once. The old result has its own independent expiry.
        let expires = if copy.retain_until_ms == 0 {
            replacement.retain_until_ms
        } else {
            copy.retain_until_ms
        };
        writes.push(put(
            None,
            pk.clone(),
            result_key(copy.request.id),
            &CopyResult { result },
            None,
            Cond::Absent,
            Some(expires),
        )?);
    }
    if next != old || prior.is_none() && next != &SnapshotCleanup::default() {
        writes.push(put(
            None,
            pk,
            CLEANUP.into(),
            next,
            prior,
            crate::record::cond_of(prior),
            None,
        )?);
    }
    Ok(writes)
}
