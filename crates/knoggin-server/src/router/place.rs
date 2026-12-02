// SPDX-License-Identifier: AGPL-3.0-only
//! Where the router's snapshot routes find a store's snapshots and how they save, close and
//! open it: the bucket's listing, and the store call to the container that serves the
//! store's slot (`Fleet::store_call`, which claims one as a system job for `open`).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use knoggin_core::StoreId;
use knoggin_core::snapshot::{SnapshotName, SnapshotObject};
use knoggin_http::ApiError;
use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
use knoggin_state::record::{LeaseState, Slot, StoreRecord};

use crate::lease::{Fleet, StoreCallFailed, db_error, peer_of};
use crate::link::api::{StatusAnswer, StoreCallState, StoreVerb as LinkVerb};
use crate::storage::names;

/// How long a Snapshot now waits for a parking container to save the store.
const SAVE_PARK_WAIT: Duration = Duration::from_secs(20);
/// How long a restore's open waits for a parking container to end its park.
const OPEN_PARK_WAIT: Duration = Duration::from_secs(150);
/// How long the status of the store's container may take.
const STATUS_LIMIT: Duration = Duration::from_secs(2);

/// The router's [`SnapshotPlace`].
pub struct RouterPlace {
    fleet: Arc<Fleet>,
}

impl std::fmt::Debug for RouterPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouterPlace").finish_non_exhaustive()
    }
}

impl RouterPlace {
    /// Over the router's fleet.
    pub fn new(fleet: Arc<Fleet>) -> Self {
        Self { fleet }
    }

    async fn record(&self, store: StoreId) -> Result<StoreRecord, ApiError> {
        Ok(self
            .fleet
            .stores
            .get(store)
            .await
            .map_err(db_error)?
            .ok_or_else(|| ApiError::not_found("No such store"))?
            .value)
    }

    /// The generation of the slot's lease while it is warm.
    async fn warm(&self, slot: Slot) -> Result<Option<u64>, ApiError> {
        let lease = self.fleet.leases.get(slot).await.map_err(db_error)?;
        Ok(lease
            .filter(|l| l.value.state == LeaseState::Warm)
            .map(|l| l.value.generation))
    }

    async fn store_status(&self, slot: Slot) -> Result<Option<StatusAnswer>, ApiError> {
        let Some(lease) = self
            .fleet
            .leases
            .get(slot)
            .await
            .map_err(db_error)?
            .filter(|l| l.value.state == LeaseState::Warm)
        else {
            return Ok(None);
        };
        let l = &lease.value;
        let (Some(id), Some(peer)) = (
            l.container_id,
            peer_of(l.address.as_deref(), l.cert_sha256.as_deref()),
        ) else {
            return Err(ApiError::unavailable(2));
        };
        self.fleet
            .status(id, peer, None, STATUS_LIMIT)
            .await
            .filter(|status| status.slot == Some(slot) && status.generation == Some(l.generation))
            .map(Some)
            .ok_or_else(|| ApiError::unavailable(2))
    }

    /// Waits up to `limit` until the slot's lease is no longer warm under `generation`
    /// (it parked, or moved on): the container that held it has saved and gone.
    async fn parked(&self, slot: Slot, generation: u64, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            match self.fleet.leases.get(slot).await {
                Ok(None) => return true,
                Ok(Some(l))
                    if l.value.state != LeaseState::Warm || l.value.generation != generation =>
                {
                    return true;
                }
                Ok(Some(_)) | Err(_) => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// The slots whose container may hold the store open: its own, and in the middle of a
    /// slot change the old holder's while that lease is still warm under the holder's
    /// generation.
    async fn slots(&self, record: &StoreRecord) -> Result<Vec<Slot>, ApiError> {
        let mut slots = vec![record.slot()];
        if let Some(h) = record.holder
            && h.slot != record.slot()
            && self.warm(h.slot).await? == Some(h.generation)
        {
            slots.push(h.slot);
        }
        Ok(slots)
    }

    /// Saves the store in the container of `slot` (`save`).
    async fn save(&self, record: &StoreRecord, slot: Slot) -> Result<(), ApiError> {
        let generation = self.warm(slot).await?;
        match self
            .fleet
            .store_call(slot, record.user_id, record.id, LinkVerb::Save)
            .await
        {
            Ok(answer) if answer.state == StoreCallState::Locked => Err(ApiError::unavailable(5)),
            Ok(_) => Ok(()),
            // A Snapshot now marks the newest snapshot, so it waits until the park has saved
            // it.
            Err(StoreCallFailed::Parking) => match generation {
                Some(g) if self.parked(slot, g, SAVE_PARK_WAIT).await => Ok(()),
                _ => Err(ApiError::unavailable(5)),
            },
            Err(StoreCallFailed::Refused(e)) => Err(e),
        }
    }

    /// Closes the store in the container of `slot`; `Ok(false)` while that container still
    /// parks after `limit`. A parking container saves and closes every store it holds, so it
    /// is asked again until its park has ended. Should the park fail, the container serves
    /// again and the close runs there: a save it refuses for the storage allowance or the
    /// upload budget comes back as that refusal. No park is asked for on the strength of a
    /// park the container began itself: one that fails would stand, and stop the container
    /// with its unsaved changes 2 hours later. Every close but one that ends in a park
    /// takes back a park a close with no answer asked for, for the same reason: the
    /// container answered, whatever it said, so it serves.
    async fn close(
        &self,
        record: &StoreRecord,
        slot: Slot,
        limit: Duration,
    ) -> Result<bool, ApiError> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let Some(generation) = self.warm(slot).await? else {
                return Ok(true);
            };
            let answered = self
                .fleet
                .store_call(slot, record.user_id, record.id, LinkVerb::Close)
                .await;
            if !matches!(answered, Err(StoreCallFailed::Parking)) {
                self.fleet.withdraw_restore_park(slot, generation).await;
            }
            match answered {
                Ok(answer) if answer.state == StoreCallState::Locked => {
                    return Err(ApiError::unavailable(5));
                }
                Ok(_) => return Ok(true),
                Err(StoreCallFailed::Refused(e)) => return Err(e),
                Err(StoreCallFailed::Parking) => {}
            }
            if self.warm(slot).await? != Some(generation) {
                return Ok(true);
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

#[async_trait]
impl SnapshotPlace for RouterPlace {
    async fn cleanup_context(&self, record: &StoreRecord) -> (bool, bool) {
        let Ok(Some(lease)) = self.fleet.leases.get(record.slot()).await else {
            return (false, false);
        };
        if lease.value.state != LeaseState::Warm {
            return (lease.value.state == LeaseState::Claiming, false);
        }
        let lease = lease.value;
        let (Some(id), Some(peer)) = (
            lease.container_id,
            peer_of(lease.address.as_deref(), lease.cert_sha256.as_deref()),
        ) else {
            return (true, false);
        };
        match self
            .fleet
            .status(id, peer, Some(record.id), STATUS_LIMIT)
            .await
        {
            Some(status) => (
                status.opening.contains(&record.id)
                    || status.stores.iter().any(|s| s.store_id == record.id),
                status.locks.iter().any(|lock| lock.store_id == record.id),
            ),
            None => (true, false),
        }
    }

    async fn restore_ended(&self, store: StoreId) {
        let Ok(record) = self.record(store).await else {
            return;
        };
        let Ok(slots) = self.slots(&record).await else {
            return;
        };
        for slot in slots {
            if let Ok(Some(generation)) = self.warm(slot).await {
                self.fleet.withdraw_restore_park(slot, generation).await;
            }
        }
    }

    async fn files(&self, store: StoreId) -> Result<Vec<SnapshotObject>, ApiError> {
        let prefix = names::snapshot_prefix(store);
        let listed = self.fleet.storage.list(&prefix).await.map_err(|_| {
            tracing::warn!(kind = "bucket", "listing a store's snapshots failed");
            ApiError::unavailable(2)
        })?;
        Ok(listed
            .iter()
            .filter_map(|o| names::listed(&prefix, o))
            .collect())
    }

    async fn snapshot_exists(&self, store: StoreId, name: SnapshotName) -> Result<bool, ApiError> {
        names::snapshot_exists(&*self.fleet.storage, store, name)
            .await
            .map_err(|_| ApiError::unavailable(2))
    }

    async fn unsaved(&self, store: StoreId) -> Result<bool, ApiError> {
        let record = self.record(store).await?;
        for slot in self.slots(&record).await? {
            let Some(status) = self.store_status(slot).await? else {
                continue;
            };
            if status
                .stores
                .iter()
                .any(|r| r.store_id == store && r.unsaved)
            {
                return Ok(true);
            }
            if status.opening.contains(&store) {
                return Err(ApiError::unavailable(2));
            }
        }
        let after = self.record(store).await?;
        if record.slot() != after.slot() || record.holder != after.holder {
            return Err(ApiError::unavailable(2));
        }
        Ok(false)
    }

    async fn is_open(&self, store: StoreId) -> Result<bool, ApiError> {
        let record = self.record(store).await?;
        for slot in self.slots(&record).await? {
            if self.store_status(slot).await?.is_some_and(|s| {
                s.opening.contains(&store) || s.stores.iter().any(|r| r.store_id == store)
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn call(&self, store: StoreId, verb: StoreVerb) -> Result<(), ApiError> {
        let record = self.record(store).await?;
        match verb {
            StoreVerb::Save => self.save(&record, record.slot()).await,
            StoreVerb::Compact => Err(ApiError::invalid_argument(
                "full",
                "On a server, use knoggin admin full-copy.",
            )),
            // In the middle of a slot change the old holder may still have the store open:
            // it is closed there too, as the broker lets nobody open the store before. A
            // container that parks closes it with its park; the open waits for that.
            StoreVerb::Close => {
                for slot in self.slots(&record).await? {
                    self.close(&record, slot, Duration::ZERO).await?;
                }
                Ok(())
            }
            // The store is closed first wherever it may be open: the restore is loaded only
            // once the container that held the store has saved it, by the close or by its
            // park.
            StoreVerb::Open => {
                for slot in self.slots(&record).await? {
                    if !self.close(&record, slot, OPEN_PARK_WAIT).await? {
                        return Err(ApiError::unavailable(5));
                    }
                }
                match self
                    .fleet
                    .store_call(record.slot(), record.user_id, record.id, LinkVerb::Open)
                    .await
                {
                    Ok(answer) if answer.state == StoreCallState::Locked => {
                        Err(ApiError::unavailable(5))
                    }
                    Ok(_) => Ok(()),
                    Err(StoreCallFailed::Parking) => Err(ApiError::unavailable(5)),
                    Err(StoreCallFailed::Refused(e)) => Err(e),
                }
            }
        }
    }
}
