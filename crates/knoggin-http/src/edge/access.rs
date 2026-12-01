// SPDX-License-Identifier: AGPL-3.0-only
//! Who may act on a store. A route that names a store by its ID checks the caller with
//! [`EdgeState::store_access`] and has a row in [`ROLES`]; a route with no store ID acts on
//! the store the credential selects and is listed in [`SELECTED`]. A test walks the
//! routers' real routes against both lists.

use knoggin_core::StoreId;
use knoggin_state::Versioned;
use knoggin_state::record::StoreRecord;

use super::EdgeState;
use super::check::{Caller, state_error};
use crate::error::ApiError;

/// What a person is in a store, lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum StoreRole {
    /// Reads and exports.
    Viewer,
    /// Reads and writes memories.
    Editor,
    /// An app admin: also keys and the app's settings.
    Admin,
    /// The owner: the user the store sits under.
    Owner,
}

/// The role table: every route that names a store by `{id}`, by method and path pattern,
/// with the least role it needs there. API keys and access tokens reach none of them.
/// A server admin's routes on a store need a row too; [`NO_ROW`] is the one route without.
pub const ROLES: &[(&str, &str, StoreRole)] = &[
    ("GET", "/v1/stores/{id}", StoreRole::Viewer),
    ("PATCH", "/v1/stores/{id}", StoreRole::Admin),
    ("DELETE", "/v1/stores/{id}", StoreRole::Owner),
    ("POST", "/v1/stores/{id}/undelete", StoreRole::Owner),
    ("GET", "/v1/stores/{id}/status", StoreRole::Viewer),
    ("GET", "/v1/stores/{id}/keys", StoreRole::Viewer),
    ("POST", "/v1/stores/{id}/keys", StoreRole::Admin),
    (
        "POST",
        "/v1/stores/{id}/keys/{keyId}/rotate",
        StoreRole::Admin,
    ),
    ("DELETE", "/v1/stores/{id}/keys/{keyId}", StoreRole::Admin),
    ("GET", "/v1/stores/{id}/snapshots", StoreRole::Viewer),
    ("POST", "/v1/stores/{id}/snapshots", StoreRole::Admin),
    (
        "PATCH",
        "/v1/stores/{id}/snapshots/{snapshotId}",
        StoreRole::Admin,
    ),
    (
        "DELETE",
        "/v1/stores/{id}/snapshots/{snapshotId}",
        StoreRole::Admin,
    ),
    ("GET", "/v1/stores/{id}/restore", StoreRole::Viewer),
    ("POST", "/v1/stores/{id}/restore", StoreRole::Admin),
    ("DELETE", "/v1/stores/{id}/restore", StoreRole::Admin),
    ("POST", "/v1/stores/{id}/restore/undo", StoreRole::Admin),
];

/// The one route that names a store and has no row in [`ROLES`]: a server admin reads any
/// store's snapshots there, with no store check.
pub const NO_ROW: (&str, &str) = ("GET", "/v1/admin/stores/{id}/snapshots");

/// The routes with no store ID: they act on the store the credential selects, which is an
/// API key's own store, an access token's personal store, or a session's `Knoggin-Store`
/// header (else its personal store). Besides the session route and the open routes, these
/// are the only routes an API key or an access token reaches. Every method of each.
pub const SELECTED: &[&str] = &[
    "/v1/memories",
    "/v1/memories/batch",
    "/v1/memories/forget",
    "/v1/memories/move",
    "/v1/memories/{id}",
    "/v1/memories/{id}/reinforce",
    "/v1/memories/{id}/supersede",
    "/v1/memories/{id}/similar",
    "/v1/recall",
    "/v1/context",
    "/v1/namespaces",
    "/v1/namespaces/{name}",
    "/v1/namespaces/{name}/stats",
    "/v1/namespaces/{name}/policy",
    "/v1/tags",
    "/v1/export",
    "/v1/import",
    "/v1/ui/graph",
    "/v1/ui/memories",
    "/v1/ui/facets",
    "/v1/ui/memories/{id}/history",
    "/v1/ui/memories/{id}/neighbors",
    "/v1/ui/search",
    "/v1/ui/activity",
    "/v1/ui/health",
    "/v1/ui/system",
    "/v1/ui/events",
    "/mcp",
    "/mcp/plugin",
];

/// Whether the path pattern names a store by its ID: a parameter right after `stores`.
pub fn names_a_store(pattern: &str) -> bool {
    let segments: Vec<&str> = pattern.split('/').collect();
    segments
        .windows(2)
        .any(|w| w[0] == "stores" && w[1].starts_with('{'))
}

/// The least role the role table gives `method` on `pattern`; `HEAD` is `GET`'s.
pub fn role_of(method: &str, pattern: &str) -> Option<StoreRole> {
    let method = if method == "HEAD" { "GET" } else { method };
    ROLES
        .iter()
        .find(|(m, p, _)| *m == method && *p == pattern)
        .map(|(_, _, role)| *role)
}

impl EdgeState {
    /// The store `id` and what `caller` is in it, at least `least`. Someone with no role in
    /// the store gets `not_found`, the answer for a store that does not exist; a role below
    /// `least` is `permission_denied`. Read on every request, with no cache. A store marked
    /// deleted is returned too: the route decides what that means.
    pub async fn store_access(
        &self,
        caller: &Caller,
        id: StoreId,
        least: StoreRole,
    ) -> Result<(Versioned<StoreRecord>, StoreRole), ApiError> {
        let store = self
            .inner()
            .stores
            .get_of(caller.user.value.id, id)
            .await
            .map_err(state_error)?
            .ok_or_else(|| ApiError::not_found("No such store"))?;
        // The user a store sits under is its owner; nothing else gives a role in it yet.
        let role = StoreRole::Owner;
        if role < least {
            return Err(ApiError::permission_denied(match least {
                StoreRole::Viewer | StoreRole::Editor => "This needs an editor",
                StoreRole::Admin => "This needs an app admin",
                StoreRole::Owner => "This needs the owner",
            }));
        }
        Ok((store, role))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_id_is_a_parameter_right_after_stores() {
        assert!(names_a_store("/v1/stores/{id}"));
        assert!(names_a_store("/v1/stores/{id}/keys/{keyId}/rotate"));
        assert!(names_a_store("/v1/admin/stores/{id}/snapshots"));
        assert!(!names_a_store("/v1/stores"));
        assert!(!names_a_store("/v1/users/{id}/stores"));
        assert!(!names_a_store("/v1/memories/{id}"));
        for (_, pattern, _) in ROLES {
            assert!(names_a_store(pattern), "{pattern}");
        }
        for pattern in SELECTED {
            assert!(!names_a_store(pattern), "{pattern}");
        }
    }

    #[test]
    fn the_role_table_has_one_row_per_route() {
        for (i, (m, p, role)) in ROLES.iter().enumerate() {
            assert_eq!(role_of(m, p), Some(*role));
            assert!(
                !ROLES[..i].iter().any(|(m2, p2, _)| m2 == m && p2 == p),
                "{m} {p} twice"
            );
        }
        assert_eq!(
            role_of("HEAD", "/v1/stores/{id}"),
            role_of("GET", "/v1/stores/{id}")
        );
        assert_eq!(role_of("PUT", "/v1/stores/{id}"), None);
        assert!(StoreRole::Viewer < StoreRole::Editor);
        assert!(StoreRole::Admin < StoreRole::Owner);
    }
}
