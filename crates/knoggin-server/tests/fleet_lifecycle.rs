// SPDX-License-Identifier: AGPL-3.0-only
//! Fleet tests of a store request's life: claim
//! (with races), park under each trigger, crashes, the reconcile loop, and rollout between
//! two builds side by side. Routers run through `router::run_router`; containers run the
//! real container role in the fake launcher.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

mod fleet_support;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use fleet_support::{Deployment, eventually, json, local_user, peer, save, summaries};
use futures_util::StreamExt;
use knoggin_core::{StoreId, UserId};
use knoggin_server::admin::{Admin, RestoreFlags, RestoreOutcome};
use knoggin_server::lease::{Caller, Marked, SYSTEM_JOBS};
use knoggin_server::reconcile::Reconciler;
use knoggin_server::router::run_router;
use knoggin_server::storage::{Fault, ObjectStorage, names};
use knoggin_server::testing::{StubControl, serve_runner, stub_runner};
use knoggin_state::Meta;
use knoggin_state::record::{
    BuildSpec, ContainerState, LeaseState, Newest, ParkReason, Slot, StopReason, StoreRecord,
};
use serde_json::{Value, json};
use uuid::Uuid;

const LIMIT: Duration = Duration::from_secs(20);

async fn job_target(d: &Deployment, owner: UserId) -> StoreId {
    let id = StoreId::from_uuid(Uuid::now_v7());
    d.stores()
        .await
        .create_app(
            owner,
            knoggin_state::NewStore {
                id,
                name: knoggin_core::Sensitive::new(id.to_string()),
            },
            (d.clock)(),
        )
        .await
        .unwrap();
    id
}

async fn worker_call(
    d: &Deployment,
    worker: Uuid,
    method: http::Method,
    path: &str,
    body: String,
) -> http::StatusCode {
    use axum::body::Body;
    use knoggin_server::link::{InternalSecret, router_client, write_router_call};

    let at = peer(&d.containers().get(worker).await.unwrap().unwrap().value);
    let mut request = http::Request::builder()
        .method(method)
        .uri(format!("https://{}{path}", at.address))
        .body(Body::from(body))
        .unwrap();
    write_router_call(
        request.headers_mut(),
        &InternalSecret::from_bytes(d.secret)
            .launch_secret(worker)
            .router_token(),
    );
    let client = router_client(at.pin, None).unwrap();
    tokio::time::timeout(LIMIT, client.request(request))
        .await
        .unwrap()
        .unwrap()
        .status()
}

#[tokio::test]
async fn a_stopped_coordinator_leaves_a_fenced_undelivered_job_and_a_live_sibling() {
    use knoggin_server::link::api::{StoreVerb, paths};
    use knoggin_state::testing::TestClock;

    let clock = TestClock::new();
    clock.advance(knoggin_state::system_clock()() - clock.now());
    let d = Deployment::with_clock(false, "0.1.0", clock.clock()).await;
    let r = d.router("0.1.0").await;
    assert_eq!(save(&r, None, "buffered sibling").await.0, 201);
    let (user, personal) = local_user(&d).await;
    let slot = Slot::User(user);
    let worker = d.lease(user).await.container_id.unwrap();
    let target = job_target(&d, user).await;
    let endpoint = format!("https://{}", r.internal);
    let a = d.fleet("0.1.0", true, &endpoint).await;
    let b = d.fleet("0.1.1", true, &endpoint).await;
    d.lead(&a).await;
    let (bound, never_send) = d.flaky.pause_after_item("meta", "system-jobs", Some(2));
    let caller = {
        let a = a.clone();
        tokio::spawn(async move { a.store_call(slot, user, target, StoreVerb::Open).await })
    };
    tokio::time::timeout(LIMIT, bound).await.unwrap().unwrap();
    let meta = Meta::new(d.db.clone());
    let job = meta.system_jobs().await.unwrap().unwrap().value.jobs[0];
    assert_eq!(
        (job.container, job.store, job.started),
        (Some(worker), target, false)
    );
    a.shutdown().await;
    assert!(caller.await.unwrap().is_err());
    assert!(never_send.send(()).is_err());

    clock.advance(job.until_ms - clock.now() + 1);
    assert!(b.take_leadership().await.unwrap());
    b.store_call(slot, user, personal, StoreVerb::Open)
        .await
        .unwrap();
    assert!(
        meta.system_jobs()
            .await
            .unwrap()
            .unwrap()
            .value
            .jobs
            .is_empty()
    );
    // Deliver the exact old request after recovery. It must be fenced at the worker.
    assert_eq!(
        worker_call(
            &d,
            worker,
            http::Method::POST,
            &format!("{}?job={}", paths::STORE, job.id),
            json!({"storeId": target, "verb": "open"}).to_string()
        )
        .await,
        http::StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(
        d.stores()
            .await
            .get(target)
            .await
            .unwrap()
            .unwrap()
            .value
            .holder
            .is_none()
    );
    assert_eq!(save(&r, None, "still serving").await.0, 201);
    assert_eq!(d.lease(user).await.container_id, Some(worker));
    b.store_call(slot, user, personal, StoreVerb::Save)
        .await
        .unwrap();
    assert_eq!(
        d.stores()
            .await
            .get(personal)
            .await
            .unwrap()
            .unwrap()
            .value
            .memory_count,
        2
    );
}

#[tokio::test]
async fn a_lost_job_reply_and_receipt_recover_on_the_same_warm_worker() {
    use knoggin_server::link::api::{ContainerPhase, StoreVerb};
    use knoggin_state::meta::SystemJob;
    use knoggin_state::testing::TestClock;

    let clock = TestClock::new();
    clock.advance(knoggin_state::system_clock()() - clock.now());
    let d = Deployment::with_clock(false, "0.1.0", clock.clock()).await;
    let r = d.router("0.1.0").await;
    assert_eq!(save(&r, None, "buffered sibling").await.0, 201);
    let (user, personal) = local_user(&d).await;
    let slot = Slot::User(user);
    let worker = d.lease(user).await.container_id.unwrap();
    let at = peer(&d.containers().get(worker).await.unwrap().unwrap().value);
    let target = job_target(&d, user).await;
    let fifth = job_target(&d, user).await;
    let endpoint = format!("https://{}", r.internal);
    let a = d.fleet("0.1.0", true, &endpoint).await;
    let b = d.fleet("0.1.1", true, &endpoint).await;
    d.lead(&a).await;
    let (started, allow_start) = d.flaky.pause_after_item("meta", "system-jobs", Some(3));
    let caller = {
        let a = a.clone();
        tokio::spawn(async move { a.store_call(slot, user, target, StoreVerb::Open).await })
    };
    tokio::time::timeout(LIMIT, started).await.unwrap().unwrap();
    let (loading, load) = d
        .flaky
        .pause_after_item(format!("store#{target}"), "-", None);
    allow_start.send(()).unwrap();
    tokio::time::timeout(LIMIT, loading).await.unwrap().unwrap();
    let meta = Meta::new(d.db.clone());
    let read = meta.system_jobs().await.unwrap().unwrap();
    let job = read.value.jobs[0];
    assert_eq!(
        (job.container, job.store, job.started),
        (Some(worker), target, true)
    );
    let mut occupied = read.value.clone();
    for _ in 1..SYSTEM_JOBS {
        occupied.jobs.push(SystemJob {
            id: Uuid::now_v7(),
            store: job_target(&d, user).await,
            container: None,
            until_ms: job.until_ms + 60_000,
            started: false,
            reaping: false,
        });
    }
    meta.put_system_jobs(&occupied, read.cond()).await.unwrap();
    a.shutdown().await;
    assert!(caller.await.unwrap().is_err());
    clock.advance(job.until_ms - clock.now() + 1);
    assert!(b.take_leadership().await.unwrap());
    assert!(
        b.store_call(slot, user, fifth, StoreVerb::Open)
            .await
            .is_err()
    );
    let held = meta.system_jobs().await.unwrap().unwrap().value.jobs;
    assert_eq!(held.len(), SYSTEM_JOBS);
    assert!(
        held.iter()
            .any(|j| j.id == job.id && j.reaping && j.started)
    );
    let status = b.status(worker, at, Some(personal), LIMIT).await.unwrap();
    assert_eq!(status.state, ContainerPhase::Claimed);
    assert_eq!(status.idle_seconds, 0);
    assert!(status.opening.contains(&target));
    assert!(
        status
            .stores
            .iter()
            .any(|s| s.store_id == personal && s.unsaved)
    );
    assert_eq!(save(&r, None, "during maintenance").await.0, 201);

    // Lose the worker's completion write as well as the coordinator's answer.
    *d.flaky.fail.lock().unwrap() = Some("meta");
    load.send(()).unwrap();
    let path = format!("/internal/v1/system-jobs/{}/{target}", job.id);
    assert!(
        eventually(LIMIT, || async {
            worker_call(&d, worker, http::Method::GET, &path, String::new()).await
                == http::StatusCode::NO_CONTENT
        })
        .await
    );
    assert!(
        meta.system_jobs()
            .await
            .unwrap()
            .unwrap()
            .value
            .jobs
            .iter()
            .any(|j| j.id == job.id)
    );
    assert!(
        b.status(worker, at, Some(target), LIMIT)
            .await
            .unwrap()
            .stores
            .iter()
            .any(|s| s.store_id == target)
    );
    *d.flaky.fail.lock().unwrap() = None;
    b.store_call(slot, user, fifth, StoreVerb::Open)
        .await
        .unwrap();
    let after = meta.system_jobs().await.unwrap().unwrap().value.jobs;
    assert_eq!(after, occupied.jobs[1..]);
    assert_eq!(d.lease(user).await.container_id, Some(worker));
    b.store_call(slot, user, personal, StoreVerb::Save)
        .await
        .unwrap();
    assert_eq!(
        d.stores()
            .await
            .get(personal)
            .await
            .unwrap()
            .unwrap()
            .value
            .memory_count,
        2
    );
}

#[tokio::test]
async fn a_worker_stop_saves_the_warm_sibling_with_a_cold_job_still_loading() {
    use knoggin_server::launcher::Launcher;
    use knoggin_server::link::api::{ContainerPhase, StoreVerb, paths};
    use knoggin_state::{meta::SystemJob, testing::TestClock};

    let clock = TestClock::new();
    clock.advance(knoggin_state::system_clock()() - clock.now());
    let d = Deployment::with_clock(false, "0.1.0", clock.clock()).await;
    let r = d.router("0.1.0").await;
    assert_eq!(save(&r, None, "buffered at stop").await.0, 201);
    let (user, personal) = local_user(&d).await;
    let slot = Slot::User(user);
    let worker = d.lease(user).await.container_id.unwrap();
    let handle = d.launcher.handle_of(worker).unwrap();
    let at = peer(&d.containers().get(worker).await.unwrap().unwrap().value);
    let target = job_target(&d, user).await;
    let fifth = job_target(&d, user).await;
    let endpoint = format!("https://{}", r.internal);
    let fleet = d.fleet("0.1.1", true, &endpoint).await;
    d.lead(&fleet).await;
    let (started, allow_start) = d.flaky.pause_after_item("meta", "system-jobs", Some(3));
    let call = {
        let fleet = fleet.clone();
        tokio::spawn(async move { fleet.store_call(slot, user, target, StoreVerb::Open).await })
    };
    tokio::time::timeout(LIMIT, started).await.unwrap().unwrap();
    let (loading, load) = d
        .flaky
        .pause_after_item(format!("store#{target}"), "-", None);
    allow_start.send(()).unwrap();
    tokio::time::timeout(LIMIT, loading).await.unwrap().unwrap();
    let meta = Meta::new(d.db.clone());
    let read = meta.system_jobs().await.unwrap().unwrap();
    let job = read.value.jobs[0];
    assert_eq!(
        (job.container, job.store, job.started),
        (Some(worker), target, true)
    );
    let mut occupied = read.value.clone();
    for _ in 1..SYSTEM_JOBS {
        occupied.jobs.push(SystemJob {
            id: Uuid::now_v7(),
            store: job_target(&d, user).await,
            container: None,
            until_ms: job.until_ms + 60_000,
            started: false,
            reaping: false,
        });
    }
    meta.put_system_jobs(&occupied, read.cond()).await.unwrap();
    let stores = d.stores().await;
    assert_eq!(
        stores.get(personal).await.unwrap().unwrap().value.newest,
        None
    );
    let stop = {
        let launcher = d.launcher.clone();
        tokio::spawn(async move { launcher.stop(&handle, "test stop").await.unwrap() })
    };

    assert!(
        eventually(LIMIT, || async {
            let record = stores.get(personal).await.unwrap().unwrap().value;
            record.memory_count == 1
                && record.newest.is_some_and(|name| {
                    let key = names::file_key(
                        personal,
                        knoggin_core::snapshot::SnapshotFile {
                            name: name.name().unwrap(),
                            prev: None,
                        },
                    );
                    d.storage.get(&key).is_some()
                })
        })
        .await
    );
    let status = fleet.status(worker, at, None, LIMIT).await.unwrap();
    assert_eq!(status.state, ContainerPhase::Parking);
    assert!(status.opening.contains(&target));
    assert_eq!(status.idle_seconds, 0);
    assert!(!stop.is_finished());
    assert_eq!(d.lease(user).await.state, LeaseState::Warm);
    assert_eq!(
        worker_call(
            &d,
            worker,
            http::Method::POST,
            paths::STORE,
            json!({"storeId": fifth, "verb": "open"}).to_string()
        )
        .await,
        http::StatusCode::SERVICE_UNAVAILABLE
    );

    clock.advance(job.until_ms - clock.now() + 1);
    assert!(
        fleet
            .store_call(slot, user, fifth, StoreVerb::Open)
            .await
            .is_err()
    );
    let held = meta.system_jobs().await.unwrap().unwrap().value.jobs;
    assert_eq!(held.len(), SYSTEM_JOBS);
    assert!(
        held.iter()
            .any(|j| j.id == job.id && j.started && j.reaping)
    );

    load.send(()).unwrap();
    call.await.unwrap().unwrap();
    tokio::time::timeout(LIMIT, stop).await.unwrap().unwrap();
    assert_eq!(d.lease(user).await.state, LeaseState::Parked);
    assert_eq!(
        meta.system_jobs().await.unwrap().unwrap().value.jobs,
        occupied.jobs[1..]
    );
}

#[tokio::test(start_paused = true)]
async fn a_router_retires_its_overdue_gauge_when_a_newer_leader_takes_over() {
    use knoggin_state::{StateError, testing::TestClock};

    let clock = TestClock::new();
    clock.advance(knoggin_state::system_clock()() - clock.now());
    let d = Deployment::with_clock(false, "0.1.0", clock.clock()).await;
    let users = d.users().await;
    let user = knoggin_http::local::ensure_local_user(&users, clock.now())
        .await
        .unwrap();
    let store = users
        .get(user)
        .await
        .unwrap()
        .unwrap()
        .value
        .personal_store_id;
    d.stores()
        .await
        .update(user, store, |r| {
            r.note_forget(
                Newest {
                    generation: 1,
                    sequence: 2,
                },
                1,
                clock.now() - 16 * 60_000,
                false,
            );
            Ok::<_, StateError>(())
        })
        .await
        .unwrap();
    let old = d.fleet("0.1.0", true, "https://127.0.0.1:1").await;
    let new = d.fleet("0.1.1", true, "https://127.0.0.1:1").await;
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let observed = recorder.handle();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let driver = tokio::spawn(knoggin_server::reconcile::run(old, None, None, async {
        let _ = stopped.await;
    }));
    assert!(
        eventually(LIMIT, || async {
            observed
                .render()
                .contains("knoggin_forget_cleanup_overdue 1")
        })
        .await
    );
    assert!(new.take_leadership().await.unwrap());
    tokio::time::advance(knoggin_server::reconcile::RENEW_EVERY).await;
    assert!(
        eventually(LIMIT, || async {
            observed
                .render()
                .contains("knoggin_forget_cleanup_overdue 0")
        })
        .await
    );
    stop.send(()).unwrap();
    driver.await.unwrap();
}

#[tokio::test]
async fn system_jobs_stay_bounded_through_leader_handoff_and_worker_loss() {
    use knoggin_core::Sensitive;
    use knoggin_server::lease::StoreCallFailed;
    use knoggin_server::link::api::StoreVerb;
    use knoggin_server::testing::Behaviour;
    use knoggin_state::{testing::TestClock, users::NewStore};

    let clock = TestClock::new();
    clock.advance(knoggin_state::system_clock()() - clock.now());
    let d = Deployment::with_clock(false, "0.1.0", clock.clock()).await;
    let control = Arc::new(StubControl::default());
    d.launcher
        .set_runner(stub_runner("0.1.0", true, control.clone()));
    let r = d.router("0.1.0").await;
    let (user, personal) = local_user(&d).await;
    let endpoint = format!("https://{}", r.internal);
    let a = d.fleet("0.1.0", true, &endpoint).await;
    let b = d.fleet("0.1.1", true, &endpoint).await;
    let slot = Slot::User(user);
    let worker = a
        .acquire(slot, user, LIMIT)
        .await
        .unwrap()
        .value
        .container_id
        .unwrap();
    let stores = d.stores().await;
    let mut targets = Vec::new();
    for n in 0..SYSTEM_JOBS {
        let id = StoreId::from_uuid(Uuid::now_v7());
        stores
            .create_app(
                user,
                NewStore {
                    id,
                    name: Sensitive::new(format!("app {n}")),
                },
                clock.now(),
            )
            .await
            .unwrap();
        targets.push(id);
    }
    *control.behaviour.lock().unwrap() = Behaviour::Hang;
    let mut callers = Vec::new();
    for target in targets {
        let a = a.clone();
        callers.push(tokio::spawn(async move {
            a.store_call(slot, user, target, StoreVerb::Open).await
        }));
    }
    let meta = Meta::new(d.db.clone());
    assert!(
        eventually(LIMIT, || async {
            meta.system_jobs().await.unwrap().is_some_and(|r| {
                r.value.jobs.len() == SYSTEM_JOBS
                    && r.value.jobs.iter().all(|j| j.container == Some(worker))
            })
        })
        .await
    );
    for caller in callers {
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
    }
    d.lead(&a).await;
    assert!(b.take_leadership().await.unwrap());
    let refused = b
        .store_call(slot, user, personal, StoreVerb::Open)
        .await
        .unwrap_err();
    assert!(
        matches!(refused, StoreCallFailed::Refused(e) if e.code == knoggin_http::Code::Unavailable)
    );
    assert_eq!(
        meta.system_jobs().await.unwrap().unwrap().value.jobs.len(),
        SYSTEM_JOBS
    );

    d.launcher
        .kill(&d.launcher.handle_of(worker).unwrap(), false);
    clock.advance(5 * 60_000 + 1);
    *control.behaviour.lock().unwrap() = Behaviour::Echo;
    // The second router must clear the dead worker before admitting its replacement.
    // Its claim build differs, so use a restarted fleet at the deployment build.
    let restarted = d.fleet("0.1.0", true, &endpoint).await;
    restarted
        .store_call(slot, user, personal, StoreVerb::Open)
        .await
        .unwrap();
    assert!(
        meta.system_jobs()
            .await
            .unwrap()
            .unwrap()
            .value
            .jobs
            .is_empty()
    );
    assert_ne!(d.lease(user).await.container_id, Some(worker));
}

#[tokio::test]
async fn an_old_open_reply_cannot_complete_a_full_copy_request() {
    use knoggin_state::record::{CleanupReason, FullCopyRequest, FullCopyResult};

    let d = Deployment::new(false).await;
    let control = Arc::new(StubControl::default());
    d.launcher.set_runner(stub_runner("0.1.0", true, control));
    let r = d.router("0.1.0").await;
    let (user, store) = local_user(&d).await;
    let fleet = d
        .fleet("0.1.0", true, &format!("https://{}", r.internal))
        .await;
    fleet.acquire(Slot::User(user), user, LIMIT).await.unwrap();
    let meta = Meta::new(d.db.clone());
    let fields = meta.field_keys(&*d.keys).await.unwrap();
    let admin = Admin::new(
        d.db.clone(),
        Arc::new(fields),
        d.storage.clone(),
        d.clock.clone(),
    )
    .with_maintenance(knoggin_server::testing::hosted_maintenance());
    let request = admin.request_full_copies(Some(store)).await.unwrap()[0].1;
    assert_eq!(
        admin.request_full_copies(Some(store)).await.unwrap()[0].1,
        request
    );
    fleet.pass(&mut Reconciler::default()).await.unwrap();
    assert_eq!(admin.full_copy_result(store, request).await.unwrap(), None);
    assert!(
        meta.system_jobs()
            .await
            .unwrap()
            .unwrap()
            .value
            .jobs
            .is_empty()
    );

    // An earlier build wrote the same result for a reported change or a proved copy.
    let legacy_store = job_target(&d, user).await;
    d.stores()
        .await
        .update(user, legacy_store, |r| {
            r.full_copy_request = Some(FullCopyRequest {
                id: request,
                result: Some(
                    serde_json::from_value(json!({
                        "Done": {"committed": {"generation": 1, "sequence": 2}}
                    }))
                    .unwrap(),
                ),
            });
            Ok::<_, knoggin_state::StateError>(())
        })
        .await
        .unwrap();
    assert_eq!(
        admin.full_copy_result(legacy_store, request).await.unwrap(),
        Some(FullCopyResult::Failed(CleanupReason::Unknown))
    );
    assert_ne!(
        admin.request_full_copies(Some(legacy_store)).await.unwrap()[0].1,
        request
    );
    assert_eq!(
        admin.full_copy_result(legacy_store, request).await.unwrap(),
        Some(FullCopyResult::Failed(CleanupReason::Unknown))
    );
}

#[tokio::test]
async fn a_request_claims_a_container_and_the_store_survives_a_park() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (status, _) = save(&r, None, "first").await;
    assert_eq!(status, 201);
    let (user, _) = local_user(&d).await;
    let lease = d.lease(user).await;
    assert_eq!(lease.state, LeaseState::Warm);
    let first = lease.container_id.unwrap();
    // Router-asked park: the container saves through the broker and reports `parked`.
    let fleet = d
        .fleet("9.0.0", true, &format!("https://{}", r.internal))
        .await;
    assert!(
        fleet
            .park(
                first,
                peer(&d.containers().get(first).await.unwrap().unwrap().value),
                ParkReason::Restore
            )
            .await
    );
    assert!(
        eventually(LIMIT, || async {
            d.lease(user).await.state == LeaseState::Parked
        })
        .await
    );
    let c = d.containers().get(first).await.unwrap().unwrap().value;
    assert_eq!(c.state, ContainerState::Gone);
    assert!(
        eventually(LIMIT, || async { d.launcher.running() == 0 }).await,
        "the parked container ended"
    );
    // The next request claims a new container, which loads the snapshot.
    let (status, items) = summaries(&r, None).await;
    assert_eq!((status, items), (200, vec!["first".to_owned()]));
    assert_ne!(d.lease(user).await.container_id, Some(first));
}

#[tokio::test]
async fn two_routers_race_to_claim_one_user_and_both_requests_are_served() {
    let d = Deployment::new(false).await;
    let a = d.router("0.1.0").await;
    let b = d.router("0.1.0").await;
    let (x, y) = tokio::join!(summaries(&a, None), summaries(&b, None));
    assert_eq!((x.0, y.0), (200, 200));
    let (user, _) = local_user(&d).await;
    assert_eq!(d.lease(user).await.claims(d.clock.as_ref()()), 1);
    assert_eq!(d.count(ContainerState::Claimed).await, 1);
}

#[tokio::test]
async fn an_idle_container_parks_by_itself() {
    let d = Deployment::new(false).await;
    let r = d
        .router_with("0.1.0", |t| t.settings.containers.idle_seconds = 1)
        .await
        .unwrap();
    assert_eq!(save(&r, None, "idle").await.0, 201);
    let (user, _) = local_user(&d).await;
    assert!(
        eventually(LIMIT, || async {
            d.lease(user).await.state == LeaseState::Parked
        })
        .await
    );
    assert_eq!(summaries(&r, None).await.1, vec!["idle".to_owned()]);
}

#[tokio::test]
async fn a_crash_loses_what_no_snapshot_holds_and_the_store_still_loads() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, _) = local_user(&d).await;
    assert_eq!(save(&r, None, "saved").await.0, 201);
    let fleet = d
        .fleet("9.0.0", true, &format!("https://{}", r.internal))
        .await;
    let first = d.lease(user).await.container_id.unwrap();
    let c = d.containers().get(first).await.unwrap().unwrap().value;
    assert!(fleet.park(first, peer(&c), ParkReason::Lifetime).await);
    assert!(
        eventually(LIMIT, || async {
            d.lease(user).await.state == LeaseState::Parked
        })
        .await
    );
    // After the snapshot: a new container, a write, then a crash before any snapshot.
    assert_eq!(save(&r, None, "lost").await.0, 201);
    let second = d.lease(user).await.container_id.unwrap();
    d.launcher
        .kill(&d.launcher.handle_of(second).unwrap(), false);
    let (status, items) = summaries(&r, None).await;
    assert_eq!((status, items), (200, vec!["saved".to_owned()]));
    let l = d.lease(user).await;
    assert_eq!(
        l.abnormal_ends(d.clock.as_ref()()).len(),
        1,
        "the crash counts"
    );
}

/// Forgets the memory `id` through the router, with an idempotency key.
async fn forget(r: &fleet_support::RouterHandle, id: &str) -> (u16, Option<String>, Value) {
    let answer = r
        .req(reqwest::Method::DELETE, &format!("/v1/memories/{id}"))
        .header("idempotency-key", format!("forget-{id}"))
        .send()
        .await
        .unwrap();
    let retry = answer
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_owned());
    let (status, body) = json(answer).await;
    (status, retry, body)
}

#[tokio::test]
async fn an_answered_forget_survives_a_container_crash() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, _) = local_user(&d).await;
    assert_eq!(save(&r, None, "kept").await.0, 201);
    let (status, saved) = save(&r, None, "forgotten").await;
    assert_eq!(status, 201);
    let (status, _, body) = forget(&r, saved["id"].as_str().unwrap()).await;
    assert_eq!((status, &body["deleted"]), (200, &Value::Bool(true)));
    // A crash right after the answer: the next request claims a new container.
    let first = d.lease(user).await.container_id.unwrap();
    d.launcher
        .kill(&d.launcher.handle_of(first).unwrap(), false);
    let (status, items) = summaries(&r, None).await;
    assert_eq!((status, items), (200, vec!["kept".to_owned()]));
    assert_ne!(d.lease(user).await.container_id, Some(first));
}

#[tokio::test]
async fn a_forget_the_bucket_does_not_take_answers_not_saved() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, _) = local_user(&d).await;
    let (status, saved) = save(&r, None, "forgotten").await;
    assert_eq!(status, 201);
    let id = saved["id"].as_str().unwrap();
    d.storage.set_fault(Fault::Fail).await.unwrap();
    let (status, retry, body) = forget(&r, id).await;
    assert_eq!(
        (
            status,
            retry.as_deref(),
            &body["error"]["code"],
            &body["error"]["reason"]
        ),
        (503, Some("1"), &json!("unavailable"), &json!("not_saved")),
        "{body}"
    );
    // The bucket heals: the same request gets the first answer once the save lands, and
    // the forget then outlives a crash.
    d.storage.set_fault(Fault::None).await.unwrap();
    let (status, _, body) = forget(&r, id).await;
    assert_eq!((status, &body["deleted"]), (200, &Value::Bool(true)));
    let first = d.lease(user).await.container_id.unwrap();
    d.launcher
        .kill(&d.launcher.handle_of(first).unwrap(), false);
    assert_eq!(summaries(&r, None).await, (200, Vec::new()));
}

#[tokio::test]
async fn a_forgets_full_copy_exceeding_the_upload_budget_is_visible_and_retries() {
    use knoggin_core::snapshot::HOUR_MS;
    use knoggin_server::link::api::StoreVerb;
    use knoggin_state::record::{CleanupReason, FullCopyResult};
    use knoggin_state::testing::TestClock;

    let time = TestClock::new();
    time.advance(knoggin_state::system_clock()() - time.now());
    let d = Deployment::with_clock(false, "0.1.0", time.clock()).await;
    let r = d
        .router_with("0.1.0", |t| {
            t.settings.limits.upload_bytes_per_hour = Some(1_700_000);
            t.edge.limits.body_bytes = 2 * 1024 * 1024;
        })
        .await
        .unwrap();
    let (user, id) = local_user(&d).await;
    let items: Vec<_> = (0..24)
        .map(|i| {
            json!({
                "summary": format!("memory {i}"), "fullText": "x".repeat(50_000),
            })
        })
        .collect();
    let (status, response) = json(
        r.req(reqwest::Method::POST, "/v1/memories/batch")
            .json(&json!({"memories": items}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["stored"], 24);
    let fleet = d
        .fleet("0.1.0", true, &format!("https://{}", r.internal))
        .await;
    fleet_support::settle_embeddings(&d, &fleet, Slot::User(user), id).await;
    fleet
        .store_call(Slot::User(user), user, id, StoreVerb::Save)
        .await
        .unwrap();
    let base = record_of(&d, user, id).await;
    assert!(base.snapshot_bytes > 1_200_000 && base.snapshot_bytes < 1_400_000);
    let (status, marker) = save(&r, None, "remember the marker").await;
    assert_eq!(status, 201);
    fleet_support::settle_embeddings(&d, &fleet, Slot::User(user), id).await;
    fleet
        .store_call(Slot::User(user), user, id, StoreVerb::Save)
        .await
        .unwrap();
    let undo = record_of(&d, user, id).await;
    assert_eq!(undo.chain.unwrap().change_files, 1);
    let (status, _, forgot) = forget(&r, marker["id"].as_str().unwrap()).await;
    assert_eq!(status, 200, "{forgot}");
    let waiting = record_of(&d, user, id).await;
    let chain = waiting.chain.unwrap();
    assert_eq!(chain.base, base.newest.unwrap());
    assert_eq!(chain.change_files, 2);
    assert!(chain.change_bytes < 16 * 1024);
    assert_eq!(waiting.pending_purges[0].due_ms, None);
    assert!(waiting.rebase.is_some());

    let fields = Meta::new(d.db.clone()).field_keys(&*d.keys).await.unwrap();
    let admin = Admin::new(
        d.db.clone(),
        Arc::new(fields),
        d.storage.clone(),
        time.clock(),
    )
    .with_maintenance(knoggin_server::testing::hosted_maintenance());
    let request = admin.request_full_copies(Some(id)).await.unwrap()[0].1;
    assert_eq!(
        admin.request_full_copies(Some(id)).await.unwrap(),
        vec![(id, request)]
    );
    let mut reconcile = Reconciler::default();
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let metrics = recorder.handle();
    let _local = metrics::set_default_local_recorder(&recorder);
    fleet.pass(&mut reconcile).await.unwrap();
    assert_eq!(
        admin.full_copy_result(id, request).await.unwrap(),
        Some(FullCopyResult::Failed(CleanupReason::UploadBudget))
    );
    time.advance(15 * 60_000);
    fleet.pass(&mut reconcile).await.unwrap();
    assert!(
        metrics
            .render()
            .contains("knoggin_forget_cleanup_overdue 1")
    );
    let stores = d.stores().await;
    let record = record_of(&d, user, id).await;
    let cleanup = stores.snapshot_cleanup(&record).await.unwrap();
    let alerted = cleanup.notice(&record).unwrap().alerted_ms;
    assert_eq!(alerted, Some(time.now()));
    time.advance(30_000);
    fleet.pass(&mut Reconciler::default()).await.unwrap();
    let record = record_of(&d, user, id).await;
    let cleanup = stores.snapshot_cleanup(&record).await.unwrap();
    assert_eq!(cleanup.notice(&record).unwrap().alerted_ms, alerted);
    for path in [
        format!("/v1/stores/{id}/status"),
        format!("/v1/stores/{id}/snapshots"),
    ] {
        let (status, response) =
            json(r.req(reqwest::Method::GET, &path).send().await.unwrap()).await;
        assert_eq!(status, 200);
        assert_eq!(
            response["forgetCleanup"],
            json!({
                "pending": true, "removesOlderAt": null, "overdue": true, "reason": "upload_budget",
            })
        );
    }
    let (_, server) = json(
        r.req(reqwest::Method::GET, "/v1/admin/status")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(server["forgetCleanupOverdue"], 1);

    time.advance(HOUR_MS);
    // Presign and listings still work. The bucket refuses the signed PUT itself.
    d.storage.set_fault(Fault::Answer(503)).await.unwrap();
    assert!(
        fleet
            .store_call(Slot::User(user), user, id, StoreVerb::Compact)
            .await
            .is_err()
    );
    let failed = record_of(&d, user, id).await;
    assert_eq!(failed.newest, waiting.newest);
    assert_eq!(
        stores
            .snapshot_cleanup(&failed)
            .await
            .unwrap()
            .wait(&failed)
            .unwrap()
            .reason,
        Some(CleanupReason::StorageUnavailable)
    );
    d.storage.set_fault(Fault::None).await.unwrap();
    // The signed link consumed its upload budget even though the bucket refused it.
    time.advance(HOUR_MS);

    let retry = admin.request_full_copies(Some(id)).await.unwrap()[0].1;
    assert_ne!(retry, request);
    fleet.pass(&mut reconcile).await.unwrap();
    let armed = record_of(&d, user, id).await;
    assert_eq!(armed.rebase, None);
    assert_eq!(armed.chain.unwrap().change_files, 0);
    let purge = armed.pending_purges[0];
    assert_eq!(purge.first, waiting.newest.unwrap());
    assert_eq!(purge.below, armed.newest.unwrap());
    let due = purge.due_ms.unwrap();
    assert!(due > time.now() + 24 * HOUR_MS);
    assert_eq!(
        admin.full_copy_result(id, retry).await.unwrap(),
        Some(FullCopyResult::Done {
            committed: armed.newest,
            verified: true,
        })
    );
    time.advance(30_000);
    fleet.pass(&mut reconcile).await.unwrap();
    assert!(
        metrics
            .render()
            .contains("knoggin_forget_cleanup_overdue 0")
    );
    let cleanup = knoggin_server::lifecycle::Lifecycle {
        db: d.db.clone(),
        postgres: None,
        storage: d.storage.clone(),
        retention: Default::default(),
    };
    cleanup
        .run_once(knoggin_core::Timestamp::from_millis(due - 1))
        .await
        .unwrap();
    let prefix = names::snapshot_prefix(id);
    let kept_names: Vec<Newest> = d
        .storage
        .list(&prefix)
        .await
        .unwrap()
        .iter()
        .filter_map(|o| names::name_in(&prefix, &o.key).map(|f| f.name.into()))
        .collect();
    assert!(kept_names.contains(&base.newest.unwrap()));
    assert!(kept_names.contains(&undo.newest.unwrap()));
    assert!(kept_names.contains(&armed.newest.unwrap()));
    cleanup
        .run_once(knoggin_core::Timestamp::from_millis(due))
        .await
        .unwrap();
    let files = d.storage.list(&prefix).await.unwrap();
    assert_eq!(files.len(), 1);
    let kept = names::name_in(&prefix, &files[0].key).unwrap();
    assert_eq!(
        (kept.name, kept.prev),
        (armed.newest.unwrap().name().unwrap(), None)
    );
}

/// The store's record.
async fn record_of(d: &Deployment, user: UserId, store: StoreId) -> StoreRecord {
    d.stores()
        .await
        .get_of(user, store)
        .await
        .unwrap()
        .unwrap()
        .value
}

/// Whether the bucket lists a snapshot of the store above `name`.
async fn listed_above(d: &Deployment, store: StoreId, name: Newest) -> bool {
    let prefix = names::snapshot_prefix(store);
    d.storage
        .list(&prefix)
        .await
        .unwrap()
        .iter()
        .filter_map(|o| names::name_in(&prefix, &o.key))
        .any(|f| Newest::from(f.name) > name)
}

#[tokio::test]
async fn a_container_killed_between_upload_and_commit_leaves_the_purge_to_its_successor() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, store) = local_user(&d).await;
    assert_eq!(save(&r, None, "kept").await.0, 201);
    let (status, saved) = save(&r, None, "forgotten").await;
    assert_eq!(status, 201);
    assert!(
        eventually(LIMIT, || async {
            record_of(&d, user, store).await.memory_count == 2
        })
        .await
    );
    let committed = record_of(&d, user, store).await.newest.unwrap();
    // From here no store record can be written: the forget's snapshot is uploaded, and
    // its commit fails until the container dies.
    *d.flaky.fail.lock().unwrap() = Some("user-stores#");
    let id = saved["id"].as_str().unwrap();
    let pending = tokio::spawn(
        r.req(reqwest::Method::DELETE, &format!("/v1/memories/{id}"))
            .header("idempotency-key", "forget-once")
            .send(),
    );
    assert!(
        eventually(LIMIT, || listed_above(&d, store, committed)).await,
        "the forget's snapshot was never uploaded"
    );
    let first = d.lease(user).await.container_id.unwrap();
    d.launcher
        .kill(&d.launcher.handle_of(first).unwrap(), false);
    pending.abort();
    *d.flaky.fail.lock().unwrap() = None;
    let record = record_of(&d, user, store).await;
    assert_eq!(record.newest, Some(committed));
    assert!(record.pending_purges.is_empty());
    // The successor loads the uploaded snapshot, which holds the forget.
    assert_eq!(summaries(&r, None).await, (200, vec!["kept".to_owned()]));
    let second = d.lease(user).await;
    assert_ne!(second.container_id, Some(first));
    // The forget sent again answers only once a commit holds it, and that commit carries
    // the higher counter: the purge is scheduled by then.
    let again = r
        .req(reqwest::Method::DELETE, &format!("/v1/memories/{id}"))
        .header("idempotency-key", "forget-once")
        .send()
        .await
        .unwrap();
    let (status, body) = json(again).await;
    assert_eq!((status, &body["deleted"]), (200, &Value::Bool(true)));
    let record = record_of(&d, user, store).await;
    assert_eq!(record.forget_epoch, 1, "{record:?}");
    assert_eq!(record.pending_purges.len(), 1, "{record:?}");
    assert_eq!(save(&r, None, "after").await.0, 201);
    assert!(
        eventually(LIMIT, || async {
            let r = record_of(&d, user, store).await;
            r.forget_epoch == 1
                && r.pending_purges.len() == 1
                && r.pending_purges[0].first.generation == second.generation
        })
        .await,
        "{:?}",
        record_of(&d, user, store).await
    );
}

#[tokio::test]
async fn a_forget_after_an_undo_through_the_operators_restore_has_its_own_purge() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, store) = local_user(&d).await;
    let (status, saved) = save(&r, None, "the marker").await;
    assert_eq!(status, 201);
    assert!(
        eventually(LIMIT, || async {
            record_of(&d, user, store).await.memory_count == 1
        })
        .await
    );
    let before = record_of(&d, user, store).await.newest.unwrap();
    let id = saved["id"].as_str().unwrap();
    let (status, _, body) = forget(&r, id).await;
    assert_eq!((status, &body["deleted"]), (200, &Value::Bool(true)));
    assert_eq!(record_of(&d, user, store).await.pending_purges.len(), 1);

    // The operator undoes the forget; the reconcile loop parks the user's container.
    let fields = Meta::new(d.db.clone()).field_keys(&*d.keys).await.unwrap();
    let admin = Admin::new(
        d.db.clone(),
        Arc::new(fields),
        Arc::new(d.storage.without_delete()),
        d.clock.clone(),
    );
    let undo = RestoreFlags {
        undo_forgets: true,
        below_floor: false,
    };
    let outcome = admin
        .restore(
            store,
            before.name().unwrap(),
            undo,
            Duration::from_millis(10),
        )
        .await
        .unwrap();
    assert_eq!(outcome, RestoreOutcome::Waiting);
    let fleet = d
        .fleet("0.1.0", true, &format!("https://{}", r.internal))
        .await;
    let mut pass = Reconciler::default();
    d.lead(&fleet).await;
    fleet.pass(&mut pass).await.unwrap();
    assert!(
        eventually(LIMIT, || async {
            d.lease(user).await.state == LeaseState::Parked
        })
        .await
    );
    // The next container opens the snapshot from before the forget and commits it.
    assert!(
        eventually(LIMIT, || async {
            summaries(&r, None).await == (200, vec!["the marker".to_owned()])
                && record_of(&d, user, store).await.restore.is_none()
        })
        .await
    );
    assert!(
        record_of(&d, user, store).await.pending_purges.is_empty(),
        "the undone forget has no purge"
    );

    // Forgotten again, once the restore's commit lets writes through.
    let again = || async {
        let answer = r
            .req(reqwest::Method::DELETE, &format!("/v1/memories/{id}"))
            .header("idempotency-key", "forget-again")
            .send()
            .await
            .unwrap();
        answer.status() == 200
    };
    assert!(eventually(LIMIT, again).await);
    let record = record_of(&d, user, store).await;
    let newest = record.newest.unwrap();
    assert_eq!(
        record.pending_purges.len(),
        1,
        "{:?}",
        record.pending_purges
    );
    assert_eq!(
        (
            record.pending_purges[0].first,
            record.pending_purges[0].below
        ),
        (newest, newest),
        "the purge is the second forget's"
    );
    assert_eq!(summaries(&r, None).await, (200, Vec::new()));
}

#[tokio::test]
async fn reconcile_marks_dead_containers_gone_keeps_the_pool_and_asks_for_parks() {
    let d = Deployment::new(false).await;
    let r = d
        .router_with("0.1.0", |t| t.settings.containers.pool_target = 1)
        .await
        .unwrap();
    let (user, _) = local_user(&d).await;
    assert_eq!(save(&r, None, "kept").await.0, 201);
    let fleet = d
        .fleet_with("0.1.0", true, &format!("https://{}", r.internal), |c| {
            c.containers.pool_target = 1;
        })
        .await;
    let mut pass = Reconciler::default();
    // Pool: one ready container beside the claimed one.
    d.lead(&fleet).await;
    fleet.pass(&mut pass).await.unwrap();
    assert!(
        eventually(LIMIT, || async {
            d.count(ContainerState::Ready).await == 1
        })
        .await
    );
    // A dead claimed container is found gone, and its lease parked.
    let claimed = d.lease(user).await.container_id.unwrap();
    d.launcher
        .kill(&d.launcher.handle_of(claimed).unwrap(), true);
    d.lead(&fleet).await;
    fleet.pass(&mut pass).await.unwrap();
    let l = d.lease(user).await;
    assert_eq!(l.state, LeaseState::Parked);
    assert_eq!(l.abnormal_ends(d.clock.as_ref()()).len(), 1);
    // Lifetime: a claimed container past its retirement is asked to park and does.
    assert_eq!(summaries(&r, None).await.0, 200);
    let id = d.lease(user).await.container_id.unwrap();
    let rec = d.containers().get(id).await.unwrap().unwrap();
    let mut old = rec.value.clone();
    old.retire_at_ms = 0;
    d.containers().put(&old, rec.cond()).await.unwrap();
    d.lead(&fleet).await;
    fleet.pass(&mut pass).await.unwrap();
    assert_eq!(
        d.lease(user).await.park_requested(),
        Some(ParkReason::Lifetime)
    );
    d.lead(&fleet).await;
    fleet.pass(&mut pass).await.unwrap();
    assert!(
        eventually(LIMIT, || async {
            d.lease(user).await.state == LeaseState::Parked
        })
        .await
    );
    // Draining: a claimed container on a draining host is asked to park; a ready one stops.
    assert_eq!(summaries(&r, None).await.0, 200);
    let id = d.lease(user).await.container_id.unwrap();
    d.launcher.drain(&d.launcher.handle_of(id).unwrap());
    let ready: Vec<_> = d
        .records()
        .await
        .into_iter()
        .filter(|c| c.state == ContainerState::Ready)
        .collect();
    for c in &ready {
        d.launcher.drain(&d.launcher.handle_of(c.id).unwrap());
    }
    d.lead(&fleet).await;
    fleet.pass(&mut pass).await.unwrap();
    assert_eq!(
        d.lease(user).await.park_requested(),
        Some(ParkReason::Drain)
    );
    for c in &ready {
        let rec = d.containers().get(c.id).await.unwrap().unwrap().value;
        assert_eq!(
            (rec.state, rec.stop_reason()),
            (ContainerState::Gone, Some(StopReason::Drain))
        );
    }
    // The write was killed with its first container before any snapshot: the store
    // loads, empty.
    assert_eq!(summaries(&r, None).await, (200, vec![]));
}

#[tokio::test]
async fn a_stuck_claim_is_resolved_and_a_hung_container_counts_as_failed() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, _) = local_user(&d).await;
    assert_eq!(summaries(&r, None).await.0, 200);
    // A router died after its claim call: the lease is still `claiming` a minute later.
    let read = d.leases().get(Slot::User(user)).await.unwrap().unwrap();
    let mut stuck = read.value.clone();
    stuck.set_state(LeaseState::Claiming, d.clock.as_ref()() - 61_000);
    d.leases()
        .put(Slot::User(user), &stuck, read.cond())
        .await
        .unwrap();
    let fleet = d
        .fleet("0.1.0", true, &format!("https://{}", r.internal))
        .await;
    let mut pass = Reconciler::default();
    d.lead(&fleet).await;
    fleet.pass(&mut pass).await.unwrap();
    assert_eq!(
        d.lease(user).await.state,
        LeaseState::Warm,
        "the container says it is claimed"
    );
    // A container that a router stopped as unresponsive counts as failed, whoever ends it.
    let id = d.lease(user).await.container_id.unwrap();
    assert_eq!(
        fleet
            .mark_gone(id, Some(StopReason::Unresponsive), Caller::Request)
            .await
            .unwrap(),
        Marked::Gone
    );
    assert_eq!(
        d.lease(user).await.abnormal_ends(d.clock.as_ref()()).len(),
        1
    );
}

#[tokio::test]
async fn rollout_between_two_builds_side_by_side() {
    let d = Deployment::new(false).await;
    let old = d
        .router_with("0.1.0", |t| {
            *t.one_host = false;
            t.settings.containers.pool_target = 1;
        })
        .await
        .unwrap();
    let (user, _) = local_user(&d).await;
    assert_eq!(save(&old, None, "before").await.0, 201);
    let first = d.lease(user).await.container_id.unwrap();
    assert_eq!(
        d.containers()
            .get(first)
            .await
            .unwrap()
            .unwrap()
            .value
            .build,
        "0.1.0"
    );
    // A newer router starts beside it: it becomes `desired`, claims stay on the old build.
    d.launcher
        .set_runner(serve_runner("0.2.0", true, fleet_support::timings()));
    let new = d
        .router_with("0.2.0", |t| {
            *t.one_host = false;
            t.settings.containers.pool_target = 1;
        })
        .await
        .unwrap();
    let meta = Meta::new(d.db.clone());
    let record = meta.rollout().await.unwrap().unwrap().value;
    assert_eq!(
        (record.claim.build.as_str(), record.desired.build.as_str()),
        ("0.1.0", "0.2.0")
    );
    // An older router started now leaves the record alone.
    let mut again = d
        .router_with("0.1.0", |t| *t.one_host = false)
        .await
        .unwrap();
    assert_eq!(
        meta.rollout().await.unwrap().unwrap().value.desired.build,
        "0.2.0"
    );
    assert_eq!(again.stop(LIMIT).await, 0);
    // The new build's leader starts a desired-build container; once it is ready, claims
    // switch, and the old ready containers are stopped.
    let leader = d
        .fleet_with("0.2.0", false, &format!("https://{}", new.internal), |c| {
            c.containers.pool_target = 1;
        })
        .await;
    let mut pass = Reconciler::default();
    d.lead(&leader).await;
    leader.pass(&mut pass).await.unwrap();
    assert!(
        eventually(LIMIT, || async {
            d.records()
                .await
                .iter()
                .any(|c| c.build == "0.2.0" && c.state == ContainerState::Ready)
        })
        .await
    );
    d.lead(&leader).await;
    leader.pass(&mut pass).await.unwrap();
    assert_eq!(
        meta.rollout().await.unwrap().unwrap().value.claim.build,
        "0.2.0"
    );
    d.lead(&leader).await;
    leader.pass(&mut pass).await.unwrap();
    let old_ready = d
        .records()
        .await
        .iter()
        .filter(|c| c.build == "0.1.0" && c.state == ContainerState::Ready)
        .count();
    assert_eq!(old_ready, 0);
    // The user's container keeps its build until it parks; the next claim is the new
    // build, through either router, and an old router signs for the new container.
    assert_eq!(
        d.containers()
            .get(first)
            .await
            .unwrap()
            .unwrap()
            .value
            .state,
        ContainerState::Claimed
    );
    let c = d.containers().get(first).await.unwrap().unwrap().value;
    assert!(leader.park(first, peer(&c), ParkReason::Upgrade).await);
    assert!(
        eventually(LIMIT, || async {
            d.lease(user).await.state == LeaseState::Parked
        })
        .await
    );
    assert_eq!(save(&old, None, "after").await.0, 201);
    let second = d.lease(user).await.container_id.unwrap();
    assert_eq!(
        d.containers()
            .get(second)
            .await
            .unwrap()
            .unwrap()
            .value
            .build,
        "0.2.0"
    );
    let mut items = summaries(&new, None).await.1;
    items.sort();
    assert_eq!(items, vec!["after".to_owned(), "before".to_owned()]);
}

#[tokio::test]
async fn kubernetes_rollout_starts_the_candidate_with_the_new_router() {
    let d = Deployment::new(false).await;
    let meta = Meta::new(d.db.clone());
    let shape = |spec: &str| BuildSpec {
        build: "0.1.0".into(),
        spec: spec.into(),
    };
    let old_shape = shape("old-image");
    let new_shape = shape("new-image");
    let fleet = |spec: String| {
        d.fleet_with("0.1.0", false, "https://127.0.0.1:1", move |c| {
            c.spec = spec;
            c.namespace = Some("users".into());
            c.containers.pool_target = 1;
        })
    };
    knoggin_server::rollout::at_start(&meta, &old_shape, false)
        .await
        .unwrap();
    let old = fleet(old_shape.spec.clone()).await;
    d.lead(&old).await;
    let mut passes = Reconciler::default();
    old.pass(&mut passes).await.unwrap();
    assert!(
        eventually(LIMIT, || async {
            d.count(ContainerState::Ready).await == 1
        })
        .await
    );
    let old_id = d.records().await[0].id;

    // The old leader runs a pass after the new router starts, just before it shuts down.
    knoggin_server::rollout::at_start(&meta, &new_shape, false)
        .await
        .unwrap();
    let new = fleet(new_shape.spec.clone()).await;
    assert!(!new.take_leadership().await.unwrap());
    old.pass(&mut passes).await.unwrap();
    old.begin_shutdown();
    old.shutdown().await;
    let candidates: Vec<_> = d
        .records()
        .await
        .into_iter()
        .filter(|c| c.spec == new_shape.spec)
        .map(|c| c.state)
        .collect();
    assert!(
        candidates.is_empty(),
        "the departing router left a rollout candidate behind: {candidates:?}"
    );

    // The new leader can start the candidate immediately, without waiting out a start.
    d.lead(&new).await;
    let mut passes = Reconciler::default();
    new.pass(&mut passes).await.unwrap();
    assert!(
        eventually(LIMIT, || async {
            d.records()
                .await
                .iter()
                .any(|c| c.spec == new_shape.spec && c.state == ContainerState::Ready)
        })
        .await
    );
    new.pass(&mut passes).await.unwrap();
    assert_eq!(
        meta.rollout().await.unwrap().unwrap().value.claim,
        new_shape
    );
    assert_eq!(
        d.containers()
            .get(old_id)
            .await
            .unwrap()
            .unwrap()
            .value
            .state,
        ContainerState::Gone
    );
    new.shutdown().await;
}

#[tokio::test]
async fn a_router_stopping_on_one_host_parks_its_containers_through_its_own_broker() {
    let d = Deployment::new(false).await;
    let mut r = d.router("0.1.0").await;
    let (user, _) = local_user(&d).await;
    assert_eq!(save(&r, None, "stays").await.0, 201);
    assert_eq!(r.stop(Duration::from_secs(60)).await, 0);
    assert_eq!(d.lease(user).await.state, LeaseState::Parked);
    let r2 = d.router("0.1.0").await;
    assert_eq!(summaries(&r2, None).await.1, vec!["stays".to_owned()]);
}

#[tokio::test]
async fn a_stop_asks_hung_containers_at_once_and_leaves_no_task_behind() {
    // The wait is 110 seconds and each `park` call may take 10; this test shortens the wait
    // to 3 seconds, so asking one container after another would take over 30.
    const WAIT: Duration = Duration::from_secs(3);
    let d = Deployment::new(false).await;
    let control = Arc::new(StubControl::default());
    d.launcher
        .set_runner(stub_runner("0.1.0", true, control.clone()));
    let (start, url, internal) = d.router_start("0.1.0", |t| t.timing.shutdown_wait = WAIT);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    // The router runs on a runtime of its own, so that its tasks can be counted.
    let router = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let code = rt.block_on(run_router(start, async {
            let _ = stopped.await;
        }));
        let ended = Instant::now();
        let left = rt.block_on(async {
            let metrics = tokio::runtime::Handle::current().metrics();
            while metrics.num_alive_tasks() > 0 && ended.elapsed() < Duration::from_secs(2) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            metrics.num_alive_tasks()
        });
        (code, ended, left)
    });
    assert!(
        eventually(LIMIT, || async {
            reqwest::get(format!("{url}/healthz"))
                .await
                .is_ok_and(|r| r.status() == 200)
        })
        .await
    );
    // Three users with claimed containers that never answer `park`.
    let fleet = d.fleet("0.1.0", true, &format!("https://{internal}")).await;
    for _ in 0..3 {
        let user = UserId::from_uuid(Uuid::now_v7());
        let lease = fleet.acquire(Slot::User(user), user, LIMIT).await.unwrap();
        assert_eq!(lease.value.state, LeaseState::Warm);
    }
    control.hang_park.store(true, Ordering::Relaxed);
    let asked = Instant::now();
    stop.send(()).unwrap();
    let (code, ended, left) = tokio::task::spawn_blocking(move || router.join().unwrap())
        .await
        .unwrap();
    let took = ended - asked;
    assert_eq!(code, 0);
    assert!(
        took >= WAIT && took < WAIT + Duration::from_secs(3),
        "the stop took {took:?}"
    );
    assert_eq!(left, 0, "tasks outlived run_router");
    fleet.shutdown().await;
}

#[tokio::test]
async fn three_crashes_through_requests_pause_the_user() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, _) = local_user(&d).await;
    assert_eq!(save(&r, None, "x").await.0, 201);
    // Each crash is found by the next request, which a new container serves.
    for _ in 0..2 {
        let id = d.lease(user).await.container_id.unwrap();
        d.launcher.kill(&d.launcher.handle_of(id).unwrap(), false);
        assert_eq!(summaries(&r, None).await.0, 200);
    }
    let id = d.lease(user).await.container_id.unwrap();
    d.launcher.kill(&d.launcher.handle_of(id).unwrap(), false);
    // The third: the user is paused, this request and the next.
    for _ in 0..2 {
        let answer = r
            .req(reqwest::Method::GET, "/v1/memories")
            .send()
            .await
            .unwrap();
        assert_eq!(answer.headers()["retry-after"], "60");
        let (status, v) = json(answer).await;
        assert_eq!(
            (
                status,
                v["error"]["code"].as_str(),
                v["error"]["reason"].as_str()
            ),
            (503, Some("unavailable"), Some("crashed"))
        );
    }
    assert_eq!(
        d.lease(user).await.abnormal_ends(d.clock.as_ref()()).len(),
        3
    );
}

#[tokio::test]
async fn a_long_import_through_the_router_is_not_cut_by_the_request_timeout() {
    // The case is a 40-second import; this test runs a 10-second one against a
    // request timeout of 3 seconds and the fleet's 2 seconds of silence before `status`.
    let d = Deployment::new(false).await;
    let r = d
        .router_with("0.1.0", |t| t.edge.limits.request_timeout_ms = 3_000)
        .await
        .unwrap();
    assert_eq!(save(&r, None, "exported").await.0, 201);
    let text = r
        .req(reqwest::Method::GET, "/v1/export")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let lines: Vec<String> = text.lines().map(|l| format!("{l}\n")).collect();
    assert!(lines.len() >= 2, "{text}");
    // The header at once, then one line a second for 10 seconds.
    let body = futures_util::stream::iter(0..11).then(move |i| {
        let line = if i == 0 {
            lines[0].clone()
        } else {
            lines[1 + (i - 1) % (lines.len() - 1)].clone()
        };
        async move {
            if i > 0 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Ok::<_, std::io::Error>(line)
        }
    });
    let started = Instant::now();
    let answer = r
        .req(reqwest::Method::POST, "/v1/import")
        .header("content-type", "application/x-ndjson")
        .body(reqwest::Body::wrap_stream(body))
        .send()
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(10));
    let (status, v) = json(answer).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["errors"], serde_json::json!([]), "{v}");
    let (user, _) = local_user(&d).await;
    let lease = d.lease(user).await;
    assert_eq!(
        lease.state,
        LeaseState::Warm,
        "the container was not marked gone"
    );
    assert!(lease.abnormal_ends(d.clock.as_ref()()).is_empty());
}

#[tokio::test]
async fn a_container_whose_hello_names_the_other_test_mode_is_stopped() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    d.launcher
        .set_runner(serve_runner("0.1.0", false, fleet_support::timings()));
    let fleet = d
        .fleet("0.1.0", true, &format!("https://{}", r.internal))
        .await;
    assert!(
        fleet
            .launch(BuildSpec {
                build: "0.1.0".into(),
                spec: String::new(),
            })
            .await
            .unwrap()
    );
    assert!(
        eventually(LIMIT, || async {
            d.records().await.iter().any(|c| {
                c.state == ContainerState::Gone && c.stop_reason() == Some(StopReason::LaunchFailed)
            })
        })
        .await
    );
    assert!(eventually(LIMIT, || async { d.launcher.running() == 0 }).await);
    assert_eq!(d.count(ContainerState::Ready).await, 0);
}

#[tokio::test]
async fn a_router_started_with_a_namespace_reports_its_containers_start_check_warnings() {
    // The router's tasks run on this test's thread, so they see the local recorder.
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let metrics = recorder.handle();
    let _local = metrics::set_default_local_recorder(&recorder);
    let logs = fleet_support::Logs::capture();
    let d = Deployment::new(false).await;
    let control = Arc::new(StubControl::default());
    *control.warnings.lock().unwrap() = vec!["cluster_api_reachable".into()];
    d.launcher
        .set_runner(stub_runner("0.1.0", true, control.clone()));
    let r = d
        .router_with("0.1.0", |t| *t.namespace = Some("knoggin-users".into()))
        .await
        .unwrap();
    // A request claims a container, which says hello with the warning first.
    save(&r, None, "kept").await;
    assert!(
        eventually(LIMIT, || async {
            metrics
                .render()
                .contains("knoggin_isolation_warnings_total{check=\"cluster_api_reachable\"} 1")
        })
        .await,
        "{}",
        metrics.render()
    );
    let log = logs.take();
    assert!(
        log.lines().any(|l| l.contains(" WARN ")
            && l.contains("NetworkPolicy is not enforced in namespace knoggin-users")),
        "{log}"
    );
}

#[tokio::test]
async fn a_container_whose_parked_call_fails_still_exits_and_the_loop_frees_its_lease() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, _) = local_user(&d).await;
    assert_eq!(save(&r, None, "kept").await.0, 201);
    let id = d.lease(user).await.container_id.unwrap();
    let fleet = d
        .fleet("9.0.0", true, &format!("https://{}", r.internal))
        .await;
    // The snapshot goes through; the router cannot record the container's end.
    *d.flaky.fail.lock().unwrap() = Some("containers");
    let c = d.containers().get(id).await.unwrap().unwrap().value;
    assert!(fleet.park(id, peer(&c), ParkReason::Restore).await);
    assert!(
        eventually(LIMIT, || async { d.launcher.running() == 0 }).await,
        "the container exited after its tries"
    );
    assert_eq!(d.lease(user).await.state, LeaseState::Warm);
    *d.flaky.fail.lock().unwrap() = None;
    d.lead(&fleet).await;
    fleet.pass(&mut Reconciler::default()).await.unwrap();
    let l = d.lease(user).await;
    assert_eq!(l.state, LeaseState::Parked);
    assert!(
        l.abnormal_ends(d.clock.as_ref()()).is_empty(),
        "it ended cleanly"
    );
    assert_eq!(summaries(&r, None).await.1, vec!["kept".to_owned()]);
}

#[tokio::test]
async fn a_container_that_lost_its_lease_exits_and_its_late_upload_hides_nothing() {
    let d = Deployment::new(false).await;
    let r = d.router("0.1.0").await;
    let (user, _) = local_user(&d).await;
    // The first container holds an acknowledged write it has not saved.
    assert_eq!(save(&r, None, "old").await.0, 201);
    let first = d.lease(user).await.container_id.unwrap();
    let old = d.containers().get(first).await.unwrap().unwrap().value;
    // The launcher loses sight of it, so the lease passes on while it still runs.
    d.launcher.forget(&d.launcher.handle_of(first).unwrap());
    let fleet = d
        .fleet("9.0.0", true, &format!("https://{}", r.internal))
        .await;
    assert_eq!(
        fleet.mark_gone(first, None, Caller::Request).await.unwrap(),
        Marked::Gone
    );
    // A second container takes the user, writes and saves.
    assert_eq!(save(&r, None, "newer").await.0, 201);
    let second = d.lease(user).await.container_id.unwrap();
    assert_ne!(second, first);
    let c = d.containers().get(second).await.unwrap().unwrap().value;
    assert!(fleet.park(second, peer(&c), ParkReason::Restore).await);
    assert!(
        eventually(LIMIT, || async {
            d.lease(user).await.state == LeaseState::Parked
        })
        .await
    );
    // Now the first one tries to save: it gets lease_lost and exits.
    assert!(fleet.park(first, peer(&old), ParkReason::Restore).await);
    assert!(
        eventually(LIMIT, || async { d.launcher.running() == 0 }).await,
        "the first container exited"
    );
    assert_eq!(summaries(&r, None).await.1, vec!["newer".to_owned()]);
}
