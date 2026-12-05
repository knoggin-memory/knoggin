// SPDX-License-Identifier: AGPL-3.0-only
//! Sealed state checks for the real old/new router fixture against an isolated database.
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::Arc;

use knoggin_core::time::MILLIS_PER_DAY;
use knoggin_core::{StoreId, UserId};
use knoggin_crypto::LocalKeyProvider;
use knoggin_crypto::source::{FileRule, read_key_file};
use knoggin_state::db::{StateDb, StateError, system_clock};
use knoggin_state::postgres::PostgresDb;
use knoggin_state::record::FullCopyRequest;
use knoggin_state::{Meta, Stores};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires the mixed-version process fixture's isolated database"]
async fn mixed_state() {
    let env = |name: &str| std::env::var(format!("KNOGGIN_MIXED_{name}")).unwrap();
    let keys = |name: &str| read_key_file(Path::new(&env(name)), FileRule::Private).unwrap();
    let clock = system_clock();
    let db = Arc::new(
        PostgresDb::connect(&env("DATABASE"), &keys("STATE_KEY"), clock.clone())
            .await
            .unwrap(),
    );
    let master = LocalKeyProvider::new(keys("MASTER_KEY"));
    let fields = Meta::new(db.clone()).field_keys(&master).await.unwrap();
    let stores = Stores::new(db.clone(), Arc::new(fields));
    let owner = UserId::from_uuid(Uuid::parse_str(&env("OWNER")).unwrap());
    let store = StoreId::from_uuid(Uuid::parse_str(&env("STORE")).unwrap());
    let request = FullCopyRequest {
        id: Uuid::parse_str(&env("REQUEST")).unwrap(),
        result: None,
    };
    match env("ACTION").as_str() {
        "stage" => stores
            .update_cleanup::<_, StateError>(owner, store, |_, cleanup| {
                assert!(cleanup.full_copy.is_none());
                cleanup.full_copy = Some(knoggin_state::cleanup::CopyRequest {
                    request,
                    retain_until_ms: clock().saturating_add(MILLIS_PER_DAY),
                });
                Ok(())
            })
            .await
            .unwrap(),
        "verify" => {
            let row = stores.get_of(owner, store).await.unwrap().unwrap();
            assert!(row.value.full_copy_request.is_none());
            assert!(row.value.rebase.is_none());
            assert_eq!(
                stores
                    .snapshot_cleanup(&row.value)
                    .await
                    .unwrap()
                    .full_copy
                    .unwrap()
                    .request,
                request
            );
            assert!(db.get("meta", "system-jobs").await.unwrap().is_none());
        }
        _ => panic!("the fixture must request stage or verify"),
    }
}
