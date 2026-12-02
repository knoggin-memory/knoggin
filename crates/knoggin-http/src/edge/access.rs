// SPDX-License-Identifier: AGPL-3.0-only
//! Who may act on a store. A route that names a store by its ID checks the caller with
//! [`EdgeState::store_access`] and has a row in [`ROLES`]; a route with no store ID acts on
//! the store the credential selects and is listed in [`SELECTED`] (the store layer's) or
//! [`SELECTED_HERE`] (the edge's own). A test walks the routers' real routes against these
//! lists.

use knoggin_core::StoreId;
use knoggin_state::Versioned;
use knoggin_state::record::{MemberRole, StoreRecord};
use knoggin_state::removal;
use serde::Serialize;
use utoipa::ToSchema;

use super::EdgeState;
use super::check::{Caller, state_error};
use crate::error::ApiError;

/// What a person is in a store, lowest first: `viewer`, `editor`, `admin` (an app admin)
/// or `owner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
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

impl From<MemberRole> for StoreRole {
    fn from(role: MemberRole) -> Self {
        match role {
            MemberRole::Viewer => Self::Viewer,
            MemberRole::Editor => Self::Editor,
            MemberRole::Admin => Self::Admin,
        }
    }
}

/// The role table: every route that names a store by `{id}`, by method and path pattern,
/// with the least role it needs there, and whether a server admin who has no role in the
/// store or has a lower role may act as an app admin. Without a role the server admin
/// acts as an operator, with default snapshot names and no notes. API keys and access
/// tokens reach none of these routes.
pub const ROLES: &[(&str, &str, StoreRole, bool)] = &[
    ("GET", "/v1/stores/{id}", StoreRole::Viewer, false),
    ("PATCH", "/v1/stores/{id}", StoreRole::Admin, false),
    ("DELETE", "/v1/stores/{id}", StoreRole::Owner, false),
    ("POST", "/v1/stores/{id}/undelete", StoreRole::Owner, false),
    ("GET", "/v1/stores/{id}/status", StoreRole::Viewer, false),
    ("GET", "/v1/stores/{id}/keys", StoreRole::Viewer, false),
    ("POST", "/v1/stores/{id}/keys", StoreRole::Admin, false),
    (
        "POST",
        "/v1/stores/{id}/keys/{keyId}/rotate",
        StoreRole::Admin,
        false,
    ),
    (
        "DELETE",
        "/v1/stores/{id}/keys/{keyId}",
        StoreRole::Admin,
        false,
    ),
    ("GET", "/v1/stores/{id}/snapshots", StoreRole::Viewer, true),
    ("POST", "/v1/stores/{id}/snapshots", StoreRole::Admin, true),
    (
        "PATCH",
        "/v1/stores/{id}/snapshots/{snapshotId}",
        StoreRole::Admin,
        true,
    ),
    (
        "DELETE",
        "/v1/stores/{id}/snapshots/{snapshotId}",
        StoreRole::Admin,
        true,
    ),
    ("GET", "/v1/stores/{id}/restore", StoreRole::Viewer, true),
    ("POST", "/v1/stores/{id}/restore", StoreRole::Admin, true),
    ("DELETE", "/v1/stores/{id}/restore", StoreRole::Admin, true),
    (
        "POST",
        "/v1/stores/{id}/restore/undo",
        StoreRole::Admin,
        true,
    ),
    ("GET", "/v1/stores/{id}/members", StoreRole::Viewer, false),
    ("POST", "/v1/stores/{id}/members", StoreRole::Admin, false),
    (
        "PATCH",
        "/v1/stores/{id}/members/{userId}",
        StoreRole::Admin,
        false,
    ),
    // Anyone may leave; taking someone else out needs an app admin, which the route checks.
    (
        "DELETE",
        "/v1/stores/{id}/members/{userId}",
        StoreRole::Viewer,
        false,
    ),
    ("GET", "/v1/stores/{id}/changes", StoreRole::Admin, false),
    ("POST", "/v1/stores/{id}/owner", StoreRole::Owner, false),
    // A server admin's repair actions: the people, taking someone out, naming an owner,
    // and the changes. Only server admins reach `/v1/admin/`.
    (
        "GET",
        "/v1/admin/stores/{id}/members",
        StoreRole::Admin,
        true,
    ),
    (
        "DELETE",
        "/v1/admin/stores/{id}/members/{userId}",
        StoreRole::Admin,
        true,
    ),
    (
        "POST",
        "/v1/admin/stores/{id}/owner",
        StoreRole::Admin,
        true,
    ),
    (
        "GET",
        "/v1/admin/stores/{id}/changes",
        StoreRole::Admin,
        true,
    ),
];

/// The routes with no store ID that the edge serves itself rather than the store layer:
/// the snapshots of the store the credential selects, as for [`SELECTED`]. API keys and
/// access tokens reach them, each action by its own permission. Every method of each.
pub const SELECTED_HERE: &[&str] = &[
    "/v1/snapshots",
    "/v1/snapshots/{snapshotId}",
    "/v1/restore",
    "/v1/restore/undo",
];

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
    row(method, pattern).map(|(_, _, role, _)| *role)
}

/// Whether the role table lets a server admin act on any store on `method` `pattern`.
pub fn server_admin_may(method: &str, pattern: &str) -> bool {
    row(method, pattern).is_some_and(|(_, _, _, admin)| *admin)
}

fn row(
    method: &str,
    pattern: &str,
) -> Option<&'static (&'static str, &'static str, StoreRole, bool)> {
    let method = if method == "HEAD" { "GET" } else { method };
    ROLES
        .iter()
        .find(|(m, p, _, _)| *m == method && *p == pattern)
}

impl EdgeState {
    /// The store `id` and what `caller` is in it, at least `least`. The user a store sits
    /// under is its owner (one read); anyone else has the role of their member record, which
    /// counts only while the store is shared. On a route whose row lets server admins act
    /// (`Caller::server_admin_route`), a server admin below `least` acts as an app admin,
    /// and one with no role acts as an operator. Otherwise, no role returns `not_found`
    /// and a role below `least` returns `permission_denied`. Read on every request.
    /// A store marked deleted is returned too: the route decides what that means.
    ///
    /// A shared app with no deletion mark whose owner is marked deleted was not handed on
    /// by the removal: a member's request tries the repair first (`removal::repair`).
    pub async fn store_access(
        &self,
        caller: &Caller,
        id: StoreId,
        least: StoreRole,
    ) -> Result<(Versioned<StoreRecord>, StoreRole), ApiError> {
        self.access_as(caller, id, least)
            .await
            .map(|(store, role, _)| (store, role))
    }

    /// [`EdgeState::store_access`], and whether `caller` is a server admin with no role in
    /// the store: an operator, who sees default names and no notes, cannot rename, and
    /// keeps as an operator.
    pub(crate) async fn access_as(
        &self,
        caller: &Caller,
        id: StoreId,
        least: StoreRole,
    ) -> Result<(Versioned<StoreRecord>, StoreRole, bool), ApiError> {
        let inner = self.inner();
        let mut found = self.role_in(caller, id).await?;
        if let Some((store, role)) = &found
            && *role != StoreRole::Owner
            && repair_attempted(self, &store.value).await
        {
            // A partial repair may have changed the owner, role or deletion mark.
            found = self.role_in(caller, id).await?;
        }
        let admin = caller.server_admin_route;
        let (store, role, operator) = match found {
            // A server admin in the store with a lower role acts as an app admin here.
            Some((store, role)) if admin && role < least => (store, StoreRole::Admin, false),
            Some((store, role)) => (store, role, false),
            None if admin => (
                inner
                    .stores
                    .get_for_access(id)
                    .await
                    .map_err(state_error)?
                    .ok_or_else(no_store)?,
                StoreRole::Admin,
                true,
            ),
            None => return Err(no_store()),
        };
        if role < least {
            return Err(ApiError::permission_denied(match least {
                StoreRole::Viewer | StoreRole::Editor => "This needs an editor",
                StoreRole::Admin => "This needs an app admin",
                StoreRole::Owner => "This needs the owner",
            }));
        }
        Ok((store, role, operator))
    }

    /// The store `id` and the caller's own role in it: owner, or their member record's
    /// while the store is shared. `None` without either.
    async fn role_in(
        &self,
        caller: &Caller,
        id: StoreId,
    ) -> Result<Option<(Versioned<StoreRecord>, StoreRole)>, ApiError> {
        let inner = self.inner();
        let user = caller.user.value.id;
        if let Some(store) = inner
            .stores
            .get_of_for_access(user, id)
            .await
            .map_err(state_error)?
        {
            return Ok(Some((store, StoreRole::Owner)));
        }
        let Some(member) = inner.members.get(id, user).await.map_err(state_error)? else {
            return Ok(None);
        };
        Ok(inner
            .stores
            .get_for_access(id)
            .await
            .map_err(state_error)?
            .filter(|s| s.value.shared)
            .map(|s| (s, member.value.role.into())))
    }
}

fn no_store() -> ApiError {
    ApiError::not_found("No such store")
}

/// Runs the hand-over repair for a shared app reached by someone other than its owner (one
/// read of the owner's record); whether the caller needs to check access again.
async fn repair_attempted(edge: &EdgeState, store: &StoreRecord) -> bool {
    if !store.shared || store.deleted_at_ms.is_some() {
        return false;
    }
    match removal::repair(&edge.inner().removal, store, edge.now()).await {
        Ok(changed) => changed,
        Err(_) => {
            tracing::warn!(kind = "hand_over_failed", store_id = %store.id,
                "an app's ownership repair did not finish");
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_id_is_a_parameter_right_after_stores() {
        assert!(names_a_store("/v1/stores/{id}"));
        assert!(names_a_store("/v1/stores/{id}/keys/{keyId}/rotate"));
        assert!(!names_a_store("/v1/stores"));
        assert!(!names_a_store("/v1/users/{id}/stores"));
        assert!(!names_a_store("/v1/memories/{id}"));
        for (_, pattern, _, _) in ROLES {
            assert!(names_a_store(pattern), "{pattern}");
        }
        for pattern in SELECTED.iter().chain(SELECTED_HERE) {
            assert!(!names_a_store(pattern), "{pattern}");
        }
    }

    #[test]
    fn the_role_table_has_one_row_per_route() {
        for (i, (m, p, role, admin)) in ROLES.iter().enumerate() {
            assert_eq!(role_of(m, p), Some(*role));
            assert_eq!(server_admin_may(m, p), *admin);
            assert!(
                !ROLES[..i].iter().any(|(m2, p2, _, _)| m2 == m && p2 == p),
                "{m} {p} twice"
            );
        }
        assert!(server_admin_may("HEAD", "/v1/stores/{id}/snapshots"));
        assert!(!server_admin_may("GET", "/v1/stores/{id}"));
        assert!(server_admin_may("HEAD", "/v1/admin/stores/{id}/members"));
        assert!(!server_admin_may("GET", "/v1/stores/{id}/members"));
        assert_eq!(
            role_of("HEAD", "/v1/stores/{id}"),
            role_of("GET", "/v1/stores/{id}")
        );
        assert_eq!(role_of("PUT", "/v1/stores/{id}"), None);
        assert!(StoreRole::Viewer < StoreRole::Editor);
        assert!(StoreRole::Admin < StoreRole::Owner);
    }
}
