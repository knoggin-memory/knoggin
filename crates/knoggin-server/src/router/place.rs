// SPDX-License-Identifier: AGPL-3.0-only
//! Where the router's snapshot routes find a store's snapshots and how they save, close and
//! open it: the bucket's listing, and the store call to the container that serves the
//! store's slot (`Fleet::store_call`, which claims one as a system job for `open`).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use knoggin_core::StoreId;
use knoggin_core::snapshot::SnapshotObject;
use knoggin_http::ApiError;
use knoggin_http::edge::snapshots::{SnapshotPlace, StoreVerb};
use knoggin_state::record::{LeaseState, ParkReason, Slot, StoreRecord};

use crate::lease::{Fleet, StoreCallFailed, db_error, peer_of};
use crate::link::api::{StoreCallState, StoreVerb as LinkVerb};
use crate::storage::names;

/// How long a Snapshot now waits for a parking container to save the store.
const SAVE_PARK_WAIT: Duration = Duration::from_secs(20);
/// How long a restore's open waits for a park that was asked for to end.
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

    /// One store call to the container of `slot`.
    async fn send(
        &self,
        record: &StoreRecord,
        slot: Slot,
        verb: StoreVerb,
    ) -> Result<(), ApiError> {
        let generation = self.warm(slot).await?;
        let link = match verb {
            StoreVerb::Save => LinkVerb::Save,
            StoreVerb::Close => LinkVerb::Close,
            StoreVerb::Open => LinkVerb::Open,
        };
        match self
            .fleet
            .store_call(slot, record.user_id, record.id, link)
            .await
        {
            Ok(answer) if answer.state == StoreCallState::Locked => Err(ApiError::unavailable(5)),
            Ok(_) => Ok(()),
            // The container parks, which saves and closes every store it holds.
            Err(StoreCallFailed::Parking) => match (verb, generation) {
                // A close is done once it has. The park is recorded as asked for, whoever
                // began it, so the restore's open waits for it, and the reconcile loop asks
                // again should the park fail and the container serve on.
                (StoreVerb::Close, Some(g)) => {
                    if self.warm(slot).await? == Some(g) {
                        self.fleet.ask_park(slot, ParkReason::Restore).await;
                    }
                    Ok(())
                }
                (StoreVerb::Close, None) => Ok(()),
                // A Snapshot now marks the newest snapshot, so it waits until the park has
                // saved it.
                (StoreVerb::Save, Some(g)) if self.parked(slot, g, SAVE_PARK_WAIT).await => Ok(()),
                _ => Err(ApiError::unavailable(5)),
            },
            Err(StoreCallFailed::Refused(e)) => Err(e),
        }
    }
}

#[async_trait]
impl SnapshotPlace for RouterPlace {
    async fn files(&self, store: StoreId) -> Result<Vec<SnapshotObject>, ApiError> {
        let prefix = names::snapshot_prefix(store);
        let listed = self.fleet.storage.list(&prefix).await.map_err(|_| {
            tracing::warn!(kind = "bucket", "listing a store's snapshots failed");
            ApiError::unavailable(2)
        })?;
        Ok(listed
            .iter()
            .filter_map(|o| {
                Some(SnapshotObject {
                    name: names::name_in(&prefix, &o.key)?,
                    prev: None,
                    last_modified: o.last_modified,
                    size_bytes: o.size,
                })
            })
            .collect())
    }

    async fn unsaved(&self, store: StoreId) -> Result<bool, ApiError> {
        let record = self.record(store).await?;
        let Some(lease) = self
            .fleet
            .leases
            .get(record.slot())
            .await
            .map_err(db_error)?
            .filter(|l| l.value.state == LeaseState::Warm)
        else {
            return Ok(false);
        };
        let l = &lease.value;
        let (Some(id), Some(peer)) = (
            l.container_id,
            peer_of(l.address.as_deref(), l.cert_sha256.as_deref()),
        ) else {
            return Ok(false);
        };
        Ok(self
            .fleet
            .status(id, peer, None, STATUS_LIMIT)
            .await
            .is_some_and(|s| s.stores.iter().any(|r| r.store_id == store && r.unsaved)))
    }

    async fn call(&self, store: StoreId, verb: StoreVerb) -> Result<(), ApiError> {
        let record = self.record(store).await?;
        match verb {
            StoreVerb::Save => self.send(&record, record.slot(), verb).await,
            // In the middle of a slot change the old holder may still have the store open:
            // it is closed there too, as the broker lets nobody open the store before.
            StoreVerb::Close => {
                for slot in self.slots(&record).await? {
                    self.send(&record, slot, verb).await?;
                }
                Ok(())
            }
            StoreVerb::Open => {
                // A park asked for (by a close answered by a parking container, or that got
                // no answer) ends first: the restore is loaded only once the container that
                // held the store has saved it and gone.
                for slot in self.slots(&record).await? {
                    let lease = self.fleet.leases.get(slot).await.map_err(db_error)?;
                    if let Some(l) = lease.filter(|l| {
                        l.value.state == LeaseState::Warm && l.value.park_requested().is_some()
                    }) && !self.parked(slot, l.value.generation, OPEN_PARK_WAIT).await
                    {
                        return Err(ApiError::unavailable(5));
                    }
                }
                self.send(&record, record.slot(), verb).await
            }
        }
    }
}
