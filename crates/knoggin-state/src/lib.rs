// SPDX-License-Identifier: AGPL-3.0-only
//! The state database: users, stores, API-key hashes, sessions, leases and containers
//! behind one interface, `StateDb`, with typed helpers that are the only code knowing
//! key layouts. It never holds memory content.

pub mod api_keys;
pub mod cleanup;
pub mod db;
pub mod dynamodb;
pub mod erase;
mod keys;
pub mod leases;
pub mod local;
pub mod members;
pub mod meta;
pub mod postgres;
pub mod record;
pub mod removal;
pub mod reseal;
pub mod seal;
pub mod sessions;
pub mod snapshots;
pub mod stores;
pub mod testing;
mod typed;
pub mod users;

pub use api_keys::{ApiKeys, NewApiKey};
pub use db::{Clock, Cond, Item, MAX_WRITES, StateDb, StateError, Write, system_clock};
pub use dynamodb::DynamoDb;
pub use erase::{EraseReport, ThinTarget, erase, thin_targets};
pub use leases::{Containers, Leases};
pub use local::LocalFileDb;
pub use members::Members;
pub use meta::{FieldKeyRotation, Meta, ProviderCursor};
pub use postgres::PostgresDb;
pub use record::Versioned;
pub use removal::{Removal, remove_user};
pub use seal::FieldKeys;
pub use sessions::Sessions;
pub use stores::Stores;
pub use users::{NewStore, NewUser, Users};
