// SPDX-License-Identifier: AGPL-3.0-only
//! The `meta` partition (schema, field key, rollout, the identity provider's event
//! cursor), the reconcile leader, and re-wrapping the field key under a new master key.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use knoggin_crypto::{KeyProvider, KeyScope, LocalKeyProvider, WrappedKey};
use serde::{Deserialize, Serialize};

use crate::db::{Cond, StateDb, StateError};
use crate::keys;
use crate::record::{FieldKeyRecord, Leader, Record, Rollout, Schema, Versioned};
use crate::seal::FieldKeys;
use crate::typed::{put, read};

/// The schema version this build writes and the highest it runs against.
pub const SCHEMA_VERSION: u64 = 1;

/// `meta` / `provider-events`: how far the identity provider's event sync got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCursor {
    /// The ID of the last event fully handled; empty to start from a time instead.
    pub after: String,
    /// When it was written.
    pub updated_ms: i64,
    /// When the last event fully handled was made at the provider: the sync's lag counts
    /// from it, also on a router that has handled no event since it started.
    #[serde(default)]
    pub event_ms: Option<i64>,
}

impl Record for ProviderCursor {}

/// Typed access to the `meta` partition and the reconcile leader.
#[derive(Debug, Clone)]
pub struct Meta {
    db: Arc<dyn StateDb>,
}

impl Meta {
    /// Over `db`.
    pub fn new(db: Arc<dyn StateDb>) -> Self {
        Self { db }
    }

    /// Reads the schema record and writes nothing: whether the database opens with this
    /// state key. A record that does not open is `Corrupt`; a missing one is fine.
    pub async fn schema_opens(&self) -> Result<(), StateError> {
        self.db.get(keys::META, keys::SCHEMA).await.map(drop)
    }

    /// Writes the schema record if it is missing, and refuses a newer schema. This read
    /// is also the health check.
    pub async fn check_schema(&self) -> Result<(), StateError> {
        for _ in 0..2 {
            match read::<Schema>(&*self.db, None, keys::META, keys::SCHEMA).await? {
                Some(s) if s.value.version > SCHEMA_VERSION => {
                    return Err(StateError::SchemaTooNew(s.value.version));
                }
                Some(_) => return Ok(()),
                None => {
                    let w = put(
                        None,
                        keys::META.into(),
                        keys::SCHEMA.into(),
                        &Schema {
                            version: SCHEMA_VERSION,
                        },
                        None,
                        Cond::Absent,
                        None,
                    )?;
                    match self.db.write(vec![w]).await {
                        Ok(()) => return Ok(()),
                        Err(StateError::Conflict) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        Err(StateError::Unavailable(
            "the schema record kept changing".into(),
        ))
    }

    /// Unwraps the field key. On an empty deployment (no user yet) it first makes one with
    /// `KeyProvider::generate` under `KeyScope::STATE` and writes it with `Absent`; if users
    /// exist without it, `FieldKeyMissing`.
    pub async fn field_keys(&self, provider: &dyn KeyProvider) -> Result<FieldKeys, StateError> {
        for _ in 0..2 {
            if let Some(r) = self.field_key_record().await? {
                let wrapped = field_wrapped(&r.value)?;
                let key = provider.unwrap(KeyScope::STATE, &wrapped).await?;
                return Ok(FieldKeys::new(&key));
            }
            if !self.db.query(keys::USERS, "", 1, None).await?.is_empty() {
                return Err(StateError::FieldKeyMissing);
            }
            let (key, wrapped) = provider.generate(KeyScope::STATE).await?;
            match self
                .db
                .write(vec![field_write(&wrapped, Cond::Absent)?])
                .await
            {
                Ok(()) => return Ok(FieldKeys::new(&key)),
                // Another process made one at the same moment: use theirs.
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable(
            "the field key record kept changing".into(),
        ))
    }

    async fn field_key_record(&self) -> Result<Option<Versioned<FieldKeyRecord>>, StateError> {
        read(&*self.db, None, keys::META, keys::FIELD_KEY).await
    }

    /// The rollout record.
    pub async fn rollout(&self) -> Result<Option<Versioned<Rollout>>, StateError> {
        read(&*self.db, None, keys::META, keys::ROLLOUT).await
    }

    /// Writes the rollout record under `cond`.
    pub async fn put_rollout(&self, rollout: &Rollout, cond: Cond) -> Result<(), StateError> {
        let w = put(
            None,
            keys::META.into(),
            keys::ROLLOUT.into(),
            rollout,
            None,
            cond,
            None,
        )?;
        self.db.write(vec![w]).await
    }

    /// The identity provider's event cursor.
    pub async fn provider_cursor(&self) -> Result<Option<Versioned<ProviderCursor>>, StateError> {
        read(&*self.db, None, keys::META, keys::PROVIDER_EVENTS).await
    }

    /// Writes the event cursor under `cond`. It is never deleted: the router may not delete
    /// in `meta`, so a cursor to start over is written empty.
    pub async fn put_provider_cursor(
        &self,
        cursor: &ProviderCursor,
        cond: Cond,
    ) -> Result<(), StateError> {
        let w = put(
            None,
            keys::META.into(),
            keys::PROVIDER_EVENTS.into(),
            cursor,
            None,
            cond,
            None,
        )?;
        self.db.write(vec![w]).await
    }

    /// The reconcile leader; `None` once its `until_ms` has passed.
    pub async fn leader(&self) -> Result<Option<Versioned<Leader>>, StateError> {
        read(&*self.db, None, keys::LEADER.0, keys::LEADER.1).await
    }

    /// Takes or renews leadership under `cond` (`Absent` when there is no live leader).
    /// The item expires at `until_ms`.
    pub async fn put_leader(&self, leader: &Leader, cond: Cond) -> Result<(), StateError> {
        let w = put(
            None,
            keys::LEADER.0.into(),
            keys::LEADER.1.into(),
            leader,
            None,
            cond,
            Some(leader.until_ms),
        )?;
        self.db.write(vec![w]).await
    }
}

fn field_wrapped(r: &FieldKeyRecord) -> Result<WrappedKey, StateError> {
    Ok(WrappedKey {
        kek_id: r.kek_id.clone(),
        blob: URL_SAFE_NO_PAD
            .decode(&r.wrapped_key)
            .map_err(|_| StateError::Corrupt("the field key record"))?,
    })
}

fn field_write(wrapped: &WrappedKey, cond: Cond) -> Result<crate::db::Write, StateError> {
    put(
        None,
        keys::META.into(),
        keys::FIELD_KEY.into(),
        &FieldKeyRecord {
            wrapped_key: URL_SAFE_NO_PAD.encode(&wrapped.blob),
            kek_id: wrapped.kek_id.clone(),
        },
        None,
        cond,
        None,
    )
}

/// The record side of master-key rotation (`knoggin key rotate`, `knoggin admin
/// rotate-master-key`), with the process stopped: wraps the field key again under the
/// provider's current master key. `provider` holds the new key as `current` and the old
/// ones beside it, so snapshots sealed before still open. Store records hold no key; each
/// open of a store makes a new data key under the current master key.
/// `LocalFileDb::rewrap` does the same for the state file's own key.
pub async fn rewrap_master_key(
    db: Arc<dyn StateDb>,
    provider: &LocalKeyProvider,
) -> Result<(), StateError> {
    let record = Meta::new(db.clone())
        .field_key_record()
        .await?
        .ok_or(StateError::FieldKeyMissing)?;
    let field = provider
        .unwrap(KeyScope::STATE, &field_wrapped(&record.value)?)
        .await?;
    let wrapped = provider.wrap(KeyScope::STATE, &field)?;
    db.write(vec![field_write(&wrapped, record.cond())?]).await
}
