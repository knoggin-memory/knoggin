// SPDX-License-Identifier: AGPL-3.0-only
//! The `meta` partition (schema, field key, rollout, the identity provider's event
//! cursor), the reconcile leader, and a key rotation's steps on the field key and the
//! schema record.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use knoggin_core::StoreId;
use knoggin_crypto::{KeyProvider, KeyScope, WrappedKey};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::{Cond, StateDb, StateError};
use crate::keys;
use crate::record::{
    FieldKeyRecord, Leader, Record, Rollout, RotationMarker, Schema, Versioned, WrappedFieldKey,
};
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

/// One admission that is reserved before its container is known, then bound before
/// execution. An expired bound job holds its permit until it is settled or the worker
/// is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemJob {
    pub id: Uuid,
    pub store: StoreId,
    pub container: Option<Uuid>,
    pub until_ms: i64,
    /// The worker claimed this admission before starting the store operation.
    #[serde(default)]
    pub started: bool,
    /// Once set, an undelivered call can no longer start.
    pub reaping: bool,
}

/// The deployment-wide admissions for store maintenance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemJobs {
    pub jobs: Vec<SystemJob>,
}

impl Record for SystemJobs {}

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
    /// state key. A record that does not open is `Corrupt`; a missing one is fine. A key
    /// rotation that did not finish is `RotationUnfinished`.
    pub async fn schema_opens(&self) -> Result<(), StateError> {
        self.db.get(keys::META, keys::SCHEMA).await?;
        if self.rotation_unfinished().await? {
            return Err(StateError::RotationUnfinished);
        }
        Ok(())
    }

    /// Whether a key rotation did not finish: the field key record holds the key before.
    pub async fn rotation_unfinished(&self) -> Result<bool, StateError> {
        Ok(self
            .field_key_record()
            .await?
            .is_some_and(|r| r.value.previous.is_some()))
    }

    /// The `kek_id` of the master key that wraps the field key, if there is a field key.
    pub async fn field_key_kek_id(&self) -> Result<Option<String>, StateError> {
        Ok(self.field_key_record().await?.map(|r| r.value.key.kek_id))
    }

    async fn schema_exists(&self) -> Result<bool, StateError> {
        match read::<Schema>(&*self.db, None, keys::META, keys::SCHEMA).await? {
            Some(s) if s.value.version > SCHEMA_VERSION => {
                Err(StateError::SchemaTooNew(s.value.version))
            }
            schema => Ok(schema.is_some()),
        }
    }

    /// Writes the schema record if it is missing, and refuses a newer schema.
    pub async fn check_schema(&self) -> Result<(), StateError> {
        for _ in 0..2 {
            if self.schema_exists().await? {
                return Ok(());
            }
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
        Err(StateError::Unavailable(
            "the schema record kept changing".into(),
        ))
    }

    /// Unwraps the field key. On an empty deployment (no user yet) it first makes one with
    /// `KeyProvider::generate` under `KeyScope::STATE` and writes it with `Absent`; if users
    /// exist without it, `FieldKeyMissing`. During a key rotation, when records may be
    /// sealed with either of two field keys, `RotationUnfinished`.
    pub async fn field_keys(&self, provider: &dyn KeyProvider) -> Result<FieldKeys, StateError> {
        for _ in 0..2 {
            if let Some(r) = self.field_key_record().await? {
                let wrapped = current_field_key(&r.value)?;
                let key = provider.unwrap(KeyScope::STATE, &wrapped).await?;
                return Ok(FieldKeys::new(&key));
            }
            if !self.db.query(keys::USERS, "", 1, None).await?.is_empty() {
                return Err(StateError::FieldKeyMissing);
            }
            let (key, wrapped) = provider.generate(KeyScope::STATE).await?;
            let record = FieldKeyRecord {
                key: field_key_of(&wrapped),
                previous: None,
            };
            match self
                .db
                .write(vec![field_write(&record, Cond::Absent)?])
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

    /// Checks the existing schema and field-key records and refuses unfinished rotation.
    /// Lifecycle can do this without permission to unwrap the field key.
    pub async fn require_initialized(&self) -> Result<(), StateError> {
        self.initialized_field_key().await.map(drop)
    }

    /// Opens the current field key after validating existing state. Never generates keys
    /// or writes metadata. For a backend-managed state key, also checks its current row.
    pub async fn initialized_field_keys(
        &self,
        provider: &dyn KeyProvider,
    ) -> Result<FieldKeys, StateError> {
        let wrapped = self.initialized_field_key().await?;
        self.db.validate_state_key(provider).await?;
        let key = provider.unwrap(KeyScope::STATE, &wrapped).await?;
        Ok(FieldKeys::new(&key))
    }

    async fn initialized_field_key(&self) -> Result<WrappedKey, StateError> {
        if !self.schema_exists().await? {
            return Err(StateError::SchemaMissing);
        }
        if read::<RotationMarker>(&*self.db, None, keys::META, keys::ROTATION)
            .await?
            .is_some_and(|r| !r.value.targets.is_empty())
        {
            return Err(StateError::RotationUnfinished);
        }
        let record = self
            .field_key_record()
            .await?
            .ok_or(StateError::FieldKeyMissing)?;
        current_field_key(&record.value)
    }

    async fn field_key_record(&self) -> Result<Option<Versioned<FieldKeyRecord>>, StateError> {
        read(&*self.db, None, keys::META, keys::FIELD_KEY).await
    }

    /// A key rotation's field keys. The first call makes a new field key with `provider`
    /// (under its current master key) and writes it with the old one as `previous`; while
    /// `previous` is there, a call unwraps both and writes nothing.
    pub async fn replace_field_key(
        &self,
        provider: &dyn KeyProvider,
    ) -> Result<FieldKeyRotation, StateError> {
        let record = self
            .field_key_record()
            .await?
            .ok_or(StateError::FieldKeyMissing)?;
        let unwrap = |w: &WrappedFieldKey| {
            let wrapped = field_wrapped(w);
            async move { Ok::<_, StateError>(provider.unwrap(KeyScope::STATE, &wrapped?).await?) }
        };
        if let Some(previous) = &record.value.previous {
            return Ok(FieldKeyRotation {
                old: FieldKeys::new(&unwrap(previous).await?),
                new: FieldKeys::new(&unwrap(&record.value.key).await?),
                kek_id: record.value.key.kek_id.clone(),
            });
        }
        let old = unwrap(&record.value.key).await?;
        let (new, wrapped) = provider.generate(KeyScope::STATE).await?;
        let next = FieldKeyRecord {
            key: field_key_of(&wrapped),
            previous: Some(record.value.key.clone()),
        };
        self.db
            .write(vec![field_write(&next, record.cond())?])
            .await?;
        Ok(FieldKeyRotation {
            old: FieldKeys::new(&old),
            new: FieldKeys::new(&new),
            kek_id: wrapped.kek_id,
        })
    }

    /// Near the end of a key rotation: writes the schema record and the field key record
    /// again and empties the rotation marker, in one write, so that the three open under
    /// the current state key only. Until then a database whose state key was replaced does
    /// not open for the routers. The field key record is written too because a run that
    /// finished an earlier one may have found it under a key that only the marker named.
    pub async fn reseal_schema(&self) -> Result<(), StateError> {
        let schema = read::<Schema>(&*self.db, None, keys::META, keys::SCHEMA)
            .await?
            .ok_or(StateError::SchemaMissing)?;
        let field = self
            .field_key_record()
            .await?
            .ok_or(StateError::FieldKeyMissing)?;
        let marker = read::<RotationMarker>(&*self.db, None, keys::META, keys::ROTATION).await?;
        let mut writes = vec![
            put(
                None,
                keys::META.into(),
                keys::SCHEMA.into(),
                &schema.value,
                None,
                schema.cond(),
                None,
            )?,
            field_write(&field.value, field.cond())?,
        ];
        if let Some(marker) = marker {
            writes.push(put(
                None,
                keys::META.into(),
                keys::ROTATION.into(),
                &RotationMarker::default(),
                None,
                marker.cond(),
                None,
            )?);
        }
        self.db.write(writes).await
    }

    /// The last step of a key rotation: the field key record forgets the key before.
    pub async fn end_field_key_rotation(&self) -> Result<(), StateError> {
        let record = self
            .field_key_record()
            .await?
            .ok_or(StateError::FieldKeyMissing)?;
        if record.value.previous.is_none() {
            return Ok(());
        }
        let next = FieldKeyRecord {
            key: record.value.key.clone(),
            previous: None,
        };
        self.db
            .write(vec![field_write(&next, record.cond())?])
            .await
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

    /// The deployment-wide maintenance admissions, absent in older databases.
    pub async fn system_jobs(&self) -> Result<Option<Versioned<SystemJobs>>, StateError> {
        read(&*self.db, None, keys::META, keys::SYSTEM_JOBS).await
    }

    /// Replaces admissions conditionally. No database TTL is used: a bound worker may
    /// still run after its deadline until the launcher confirms it is gone.
    pub async fn put_system_jobs(&self, jobs: &SystemJobs, cond: Cond) -> Result<(), StateError> {
        let w = put(
            None,
            keys::META.into(),
            keys::SYSTEM_JOBS.into(),
            jobs,
            None,
            cond,
            None,
        )?;
        self.db.write(vec![w]).await
    }

    /// Claims an exact bound admission before its worker starts the store operation.
    pub async fn start_system_job(
        &self,
        id: Uuid,
        container: Uuid,
        store: StoreId,
    ) -> Result<bool, StateError> {
        for _ in 0..crate::typed::RETRIES {
            let Some(read) = self.system_jobs().await? else {
                return Ok(false);
            };
            let mut jobs = read.value.clone();
            let Some(job) = jobs
                .jobs
                .iter_mut()
                .find(|j| j.id == id && j.container == Some(container) && j.store == store)
            else {
                return Ok(false);
            };
            if job.started || job.reaping {
                return Ok(false);
            }
            job.started = true;
            match self.put_system_jobs(&jobs, read.cond()).await {
                Ok(()) => return Ok(true),
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable(
            "the system jobs kept changing".into(),
        ))
    }

    /// Releases a bound job only when its authenticated worker has completed the call.
    pub async fn finish_system_job(&self, id: Uuid, container: Uuid) -> Result<(), StateError> {
        for _ in 0..crate::typed::RETRIES {
            let Some(read) = self.system_jobs().await? else {
                return Ok(());
            };
            let mut jobs = read.value.clone();
            jobs.jobs
                .retain(|j| j.id != id || j.container != Some(container));
            if jobs == read.value {
                return Ok(());
            }
            match self.put_system_jobs(&jobs, read.cond()).await {
                Ok(()) => return Ok(()),
                Err(StateError::Conflict) => {}
                Err(e) => return Err(e),
            }
        }
        Err(StateError::Unavailable(
            "the system jobs kept changing".into(),
        ))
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

/// The two field keys of a key rotation, and the master key that wraps the new one.
#[derive(Debug)]
pub struct FieldKeyRotation {
    /// The field key before.
    pub old: FieldKeys,
    /// The new field key.
    pub new: FieldKeys,
    /// The `kek_id` of the master key that wraps the new one.
    pub kek_id: String,
}

fn current_field_key(record: &FieldKeyRecord) -> Result<WrappedKey, StateError> {
    if record.previous.is_some() {
        return Err(StateError::RotationUnfinished);
    }
    field_wrapped(&record.key)
}

fn field_wrapped(r: &WrappedFieldKey) -> Result<WrappedKey, StateError> {
    Ok(WrappedKey {
        kek_id: r.kek_id.clone(),
        blob: URL_SAFE_NO_PAD
            .decode(&r.wrapped_key)
            .map_err(|_| StateError::Corrupt("the field key record"))?,
    })
}

fn field_key_of(wrapped: &WrappedKey) -> WrappedFieldKey {
    WrappedFieldKey {
        wrapped_key: URL_SAFE_NO_PAD.encode(&wrapped.blob),
        kek_id: wrapped.kek_id.clone(),
    }
}

fn field_write(record: &FieldKeyRecord, cond: Cond) -> Result<crate::db::Write, StateError> {
    put(
        None,
        keys::META.into(),
        keys::FIELD_KEY.into(),
        record,
        None,
        cond,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalFileDb, Write, system_clock, testing::StopsAfter};
    use knoggin_crypto::{LocalKeyProvider, MasterKeySet, testing::test_provider};
    use serde_json::json;

    #[tokio::test]
    async fn initialized_state_requires_the_schema_key_and_finished_rotation_without_writes() {
        let db: Arc<dyn StateDb> = Arc::new(LocalFileDb::in_memory(system_clock()));
        let meta = Meta::new(db.clone());
        let read_only = Meta::new(StopsAfter::new(db.clone(), 0));
        let provider = test_provider();
        assert!(matches!(
            read_only.initialized_field_keys(&provider).await,
            Err(StateError::SchemaMissing)
        ));
        assert!(db.get(keys::META, keys::SCHEMA).await.unwrap().is_none());

        meta.check_schema().await.unwrap();
        assert!(matches!(
            read_only.initialized_field_keys(&provider).await,
            Err(StateError::FieldKeyMissing)
        ));
        assert!(db.get(keys::META, keys::FIELD_KEY).await.unwrap().is_none());
        meta.field_keys(&provider).await.unwrap();
        read_only.initialized_field_keys(&provider).await.unwrap();

        let wrong = LocalKeyProvider::new(MasterKeySet::generate().unwrap());
        assert!(matches!(
            read_only.initialized_field_keys(&wrong).await,
            Err(StateError::Key(_))
        ));

        db.write(vec![Write::put(
            crate::Item::new(
                keys::META,
                keys::ROTATION,
                json!({ "targets": ["pending"] }),
            ),
            Cond::Absent,
        )])
        .await
        .unwrap();
        assert!(matches!(
            read_only.require_initialized().await,
            Err(StateError::RotationUnfinished)
        ));
        db.write(vec![Write::delete(keys::META, keys::ROTATION, Cond::Any)])
            .await
            .unwrap();
        meta.replace_field_key(&provider).await.unwrap();
        assert!(matches!(
            read_only.initialized_field_keys(&provider).await,
            Err(StateError::RotationUnfinished)
        ));
        meta.end_field_key_rotation().await.unwrap();
        read_only.initialized_field_keys(&provider).await.unwrap();

        db.write(vec![Write::put(
            crate::Item::new(
                keys::META,
                keys::SCHEMA,
                json!({ "version": SCHEMA_VERSION + 1 }),
            ),
            Cond::Any,
        )])
        .await
        .unwrap();
        assert!(matches!(
            read_only.require_initialized().await,
            Err(StateError::SchemaTooNew(version)) if version == SCHEMA_VERSION + 1
        ));
    }
}
