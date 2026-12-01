// SPDX-License-Identifier: AGPL-3.0-only
//! The identity provider's event sync. With a WorkOS API key, the reconcile leader reads
//! WorkOS's `user.deleted` events at the end of every pass and removes each person they
//! name, so that their sessions and keys stop within about a minute. The cursor, in
//! `meta` / `provider-events`, holds the last event fully handled.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use knoggin_core::Timestamp;
use knoggin_core::time::MILLIS_PER_DAY;
use knoggin_state::record::DeletedBy;
use knoggin_state::removal::{Removal, remove_user};
use knoggin_state::{Clock, Cond, FieldKeys, Meta, ProviderCursor, StateDb, StateError, Users};
use serde::Deserialize;

use crate::settings::{ProviderEventsSettings, SecretText, WORKOS_API_URL};

/// The events that mean "this person is removed". One list, so that adding an event is one
/// change.
pub const EVENTS: &str = "user.deleted";
/// Events per page, the most WorkOS gives.
const LIMIT: &str = "100";
/// Pages per pass at most.
const MAX_PAGES: usize = 10;
const TIMEOUT: Duration = Duration::from_secs(5);
/// The largest page body read.
const MAX_BODY: usize = 1 << 20;
/// Without a cursor, the events of the last 30 days: the most one request may cover.
const FIRST_RANGE_MS: i64 = 30 * MILLIS_PER_DAY;

/// The sync, built once at start when `auth.workos_api_key` is set.
pub struct ProviderEvents {
    events_url: reqwest::Url,
    api_key: SecretText,
    issuer: String,
    http: reqwest::Client,
    users: Users,
    meta: Meta,
    removal: Removal,
    clock: Clock,
    /// When the last event fully handled was made at the provider, as far as this router
    /// knows: the lag metric counts from it.
    last_event_ms: Mutex<Option<i64>>,
}

impl std::fmt::Debug for ProviderEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderEvents")
            .field("events_url", &self.events_url.as_str())
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct Page {
    data: Vec<Event>,
    list_metadata: ListMetadata,
}

#[derive(Deserialize)]
struct ListMetadata {
    after: Option<String>,
}

#[derive(Deserialize)]
struct Event {
    id: String,
    event: String,
    data: EventUser,
    created_at: String,
}

/// The user an event is about; its ID is the subject of that person's tokens.
#[derive(Deserialize)]
struct EventUser {
    id: String,
}

/// Why a page could not be read.
enum Fetch {
    /// The provider refused the cursor: it is older than the provider keeps events.
    CursorExpired,
    /// Unreachable, not 2xx, or not an event list; the status when there was one.
    Failed(Option<u16>),
}

impl ProviderEvents {
    /// The sync for the users of `issuer` (`auth.issuer`), handing a removed person's shared
    /// apps on under `limits.shared_apps_per_user`. `auth.workos_api_url` may differ
    /// from WorkOS's own address, and be plain `http`, only in test mode.
    pub fn new(
        settings: &ProviderEventsSettings,
        issuer: String,
        test_mode: bool,
        db: Arc<dyn StateDb>,
        fields: Arc<FieldKeys>,
        shared_apps_per_user: u32,
        clock: Clock,
    ) -> Result<Self, String> {
        let base = settings.api_url.trim_end_matches('/');
        if !test_mode && base != WORKOS_API_URL {
            return Err(format!(
                "auth.workos_api_url may differ from {WORKOS_API_URL} only in test mode"
            ));
        }
        let events_url = reqwest::Url::parse(&format!("{base}/events"))
            .map_err(|_| format!("auth.workos_api_url {base:?} is not a URL"))?;
        if !(events_url.scheme() == "https" || test_mode && events_url.scheme() == "http") {
            return Err("auth.workos_api_url must be https (plain http only in test mode)".into());
        }
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .https_only(!test_mode)
            .build()
            .map_err(|e| format!("the WorkOS client: {e}"))?;
        Ok(Self {
            events_url,
            api_key: settings.api_key.clone(),
            issuer,
            http,
            users: Users::new(db.clone(), fields.clone()),
            meta: Meta::new(db.clone()),
            removal: Removal::new(db, fields, shared_apps_per_user),
            clock,
            last_event_ms: Mutex::new(None),
        })
    }

    /// One pass: pages through the events after the cursor, at most 10 pages, and removes
    /// each person they name. What goes wrong is logged; the next pass starts again from
    /// the cursor. Every pass, also one that fails, sets the lag metric: now minus when the
    /// last event handled was made, so it keeps growing while the events cannot be read.
    pub async fn pass(&self) {
        if let Err(e) = self.pages().await {
            tracing::warn!(
                kind = "provider_events_failed",
                error = %e,
                "the identity provider's events were not all handled; the next pass tries again"
            );
        }
        if let Some(at) = self.last_event() {
            let lag = (self.now() - at).max(0) as f64 / 1000.0;
            metrics::gauge!("knoggin_provider_events_lag_seconds").set(lag);
        }
    }

    fn last_event(&self) -> Option<i64> {
        *self
            .last_event_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Notes that an event made at `at` was handled, here or by another router.
    fn note_event(&self, at: Option<i64>) {
        let mut last = self
            .last_event_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *last = (*last).max(at);
    }

    async fn pages(&self) -> Result<(), StateError> {
        let cursor = self.meta.provider_cursor().await?;
        let mut cond = knoggin_state::record::cond_of(cursor.as_ref());
        let (mut after, mut event_ms) = cursor
            .map(|c| (c.value.after, c.value.event_ms))
            .unwrap_or_default();
        self.note_event(event_ms);
        for _ in 0..MAX_PAGES {
            let page = match self.fetch(&after).await {
                Ok(page) => page,
                Err(Fetch::CursorExpired) => {
                    tracing::error!(
                        kind = "provider_events_cursor_expired",
                        "the identity provider no longer knows the event cursor; the next pass reads the last 30 days again"
                    );
                    return self.save(String::new(), event_ms, cond).await.map(drop);
                }
                Err(Fetch::Failed(status)) => {
                    tracing::warn!(
                        kind = "provider_events_failed",
                        status,
                        "the identity provider's events could not be read; the cursor stays"
                    );
                    return Ok(());
                }
            };
            let mut handled = after.clone();
            let mut stopped = None;
            for event in &page.data {
                if let Err(e) = self.handle(event).await {
                    stopped = Some(e);
                    break;
                }
                handled.clone_from(&event.id);
                if let Ok(at) = Timestamp::parse_rfc3339(&event.created_at) {
                    event_ms = event_ms.max(Some(at.millis()));
                }
            }
            self.note_event(event_ms);
            let moved = handled != after;
            if moved {
                match self.save(handled.clone(), event_ms, cond).await {
                    Ok(next) => cond = next,
                    // Another router moved the cursor: this pass stops.
                    Err(StateError::Conflict) => return Ok(()),
                    Err(e) => return Err(e),
                }
                after = handled;
            }
            if let Some(e) = stopped {
                return Err(e);
            }
            if !moved || page.list_metadata.after.is_none() {
                break;
            }
        }
        Ok(())
    }

    /// Removes the person an event names, unless nobody here has that subject. A person an
    /// admin removed already goes through the removal again too: it finishes a removal that
    /// failed part-way, and writes nothing on one that is complete.
    async fn handle(&self, event: &Event) -> Result<(), StateError> {
        if event.event != EVENTS {
            return Ok(());
        }
        let Some(user) = self.users.find(&self.issuer, &event.data.id).await? else {
            return Ok(());
        };
        remove_user(
            &self.removal,
            user.value.id,
            DeletedBy::Admin,
            None,
            self.now(),
        )
        .await?;
        if user.value.deleted_by != Some(DeletedBy::Admin) {
            tracing::info!(
                kind = "deprovisioned",
                user_id = %user.value.id,
                "a person deleted at the identity provider was removed"
            );
        }
        Ok(())
    }

    /// Writes the cursor under `cond`; the condition the next write needs.
    async fn save(
        &self,
        after: String,
        event_ms: Option<i64>,
        cond: Cond,
    ) -> Result<Cond, StateError> {
        let cursor = ProviderCursor {
            after,
            updated_ms: self.now(),
            event_ms,
        };
        self.meta.put_provider_cursor(&cursor, cond).await?;
        Ok(Cond::Version(match cond {
            Cond::Version(v) => v + 1,
            _ => 1,
        }))
    }

    /// One page of events after `after`, or without a cursor from 30 days ago.
    async fn fetch(&self, after: &str) -> Result<Page, Fetch> {
        let mut request = self
            .http
            .get(self.events_url.clone())
            .bearer_auth(self.api_key.expose())
            .header(http::header::ACCEPT, "application/json")
            .query(&[("events", EVENTS), ("limit", LIMIT)]);
        request = if after.is_empty() {
            let start = Timestamp::from_millis(self.now() - FIRST_RANGE_MS)
                .to_rfc3339()
                .unwrap_or_default();
            request.query(&[("range_start", start)])
        } else {
            request.query(&[("after", after)])
        };
        let mut response = request.send().await.map_err(|_| Fetch::Failed(None))?;
        let status = response.status();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Fetch::Failed(Some(status.as_u16())))?
        {
            if body.len() + chunk.len() > MAX_BODY {
                return Err(Fetch::Failed(Some(status.as_u16())));
            }
            body.extend_from_slice(&chunk);
        }
        if status.is_success() {
            return serde_json::from_slice(&body).map_err(|_| Fetch::Failed(Some(status.as_u16())));
        }
        // A refusal of the request itself, not of the key or the rate, that names the
        // cursor: the cursor is older than the provider keeps events.
        let names_cursor = || {
            let text = String::from_utf8_lossy(&body);
            text.contains("after") || text.contains(after)
        };
        if !after.is_empty()
            && status.is_client_error()
            && ![401, 403, 408, 429].contains(&status.as_u16())
            && names_cursor()
        {
            return Err(Fetch::CursorExpired);
        }
        Err(Fetch::Failed(Some(status.as_u16())))
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }
}
