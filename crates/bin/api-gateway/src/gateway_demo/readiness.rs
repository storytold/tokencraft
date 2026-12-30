use std::{
    sync::{atomic::{AtomicUsize, Ordering}, Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{Query, Request, State},
    http::{header::{CACHE_CONTROL, RETRY_AFTER}, HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Extension, Json,
};
use enums::MemberRole;
use serde::Serialize;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use utoipa::ToSchema;

use super::{process::{ProcessRole, WorkerLanes}, projects::OrganizationQuery};
use crate::{
    authz::require_account_role, error::{ApiError, ApiResult}, middleware::AuthContext, state::AppState,
};

const CHECK_INTERVAL: Duration = Duration::from_secs(5);
const EXPIRE_AFTER: Duration = Duration::from_secs(15);
const DB_TIMEOUT: Duration = Duration::from_secs(2);
const FIRST_WRITER_RETRY: Duration = Duration::from_millis(250);
const READ_ONLY_CHECK_INTERVAL: Duration = Duration::from_millis(500);

fn writer_probe_delay(retry: &mut Duration, writable: Option<bool>, schema: Option<bool>) -> Duration {
    match (writable, schema) {
        (Some(true), Some(_)) => {
            *retry = FIRST_WRITER_RETRY;
            CHECK_INTERVAL
        }
        (Some(false), _) => {
            *retry = FIRST_WRITER_RETRY;
            READ_ONLY_CHECK_INTERVAL
        }
        _ => {
            let delay = *retry;
            *retry = (delay * 2).min(CHECK_INTERVAL);
            delay
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum CheckStatus {
    Checking,
    Ready,
    Unavailable,
    NotConfigured,
    External,
}

impl From<bool> for CheckStatus {
    fn from(ready: bool) -> Self {
        if ready {
            Self::Ready
        } else {
            Self::Unavailable
        }
    }
}

struct Observation(Mutex<(Instant, CheckStatus)>);

impl Observation {
    fn new() -> Self {
        Self(Mutex::new((Instant::now(), CheckStatus::Checking)))
    }

    fn record(&self, ready: bool) {
        if let Ok(mut state) = self.0.lock() {
            *state = (Instant::now(), ready.into());
        }
    }

    fn status(&self) -> CheckStatus {
        match self.0.lock().ok().map(|state| *state) {
            Some((observed, status)) if observed.elapsed() < EXPIRE_AFTER => status,
            _ => CheckStatus::Unavailable,
        }
    }
}

// One consistent snapshot per replica. The writer probe already runs for
// readiness. Observing it adds no query and never participates in readiness.
#[derive(Clone, Copy, Default, Serialize)]
pub(super) struct Activity {
    writer_samples: u64,
    writer_failures: u64,
    checkout_us: u64,
    writer_query_us: u64,
    claims: [ClaimActivity; 4],
    // Pool checkouts consumed a second time, indexed like claims.
    reused_claim_checkouts: [u64; 4],
    connector_permit_checkouts: u64,
    connector_permit_reused: u64,
    connector_permit_from_claim: u64,
    // Chat, then connector submission.
    submissions: [SubmissionStages; 2],
    early_chat_releases: u64,
    early_chat_slots: u64,
    // Cumulative batch sizes for chat and media. Rows cover the initial
    // reservation, pool checkout, pre-selection freeze and committed jobs.
    batch_sizes: [[[u64; 13]; 4]; 2],
}

#[derive(Clone, Copy, Default, Serialize)]
struct ClaimActivity {
    calls: u64,
    failures: u64,
    reserved: u64,
    claimed: u64,
    elapsed_us: u64,
}

/// Cumulative, successful SQL calls only. No tenant or request identifiers.
#[derive(Clone, Copy, Default, Serialize)]
struct SubmissionStages {
    samples: u64,
    checkout_us: u64,
    begin_us: u64,
    select_us: u64,
    finish_us: u64,
    initial_slots: u64,
    checkout_slots: u64,
    selection_slots: u64,
    jobs: u64,
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

pub(super) struct Readiness {
    activity: Mutex<Activity>,
    role: ProcessRole,
    worker_lanes: WorkerLanes,
    database: Observation,
    schema: Observation,
    queue: Observation,
    provider: Option<Observation>,
    provider_tasks: AtomicUsize,
    workflow_capacity: Option<usize>,
    workflow_tasks: AtomicUsize,
    artifact: Option<Observation>,
    artifact_backend: &'static str,
    shutdown: Shutdown,
}

#[derive(Clone, Default)]
pub(crate) struct Shutdown {
    stop: CancellationToken,
    tasks: TaskTracker,
}

impl Shutdown {
    pub(crate) fn begin(&self) {
        self.stop.cancel();
        self.tasks.close();
    }

    pub(crate) async fn wait(&self) {
        self.tasks.wait().await;
    }
}

impl Readiness {
    pub(super) fn new(
        role: ProcessRole,
        worker_lanes: WorkerLanes,
        provider_enabled: bool,
        workflow_capacity: Option<usize>,
        artifact_backend: &'static str,
    ) -> Self {
        Self {
            role,
            worker_lanes,
            database: Observation::new(),
            activity: Mutex::new(Activity::default()),
            schema: Observation::new(),
            queue: Observation::new(),
            provider: provider_enabled.then(Observation::new),
            provider_tasks: AtomicUsize::new(0),
            workflow_capacity,
            workflow_tasks: AtomicUsize::new(0),
            artifact: (artifact_backend != "postgresql").then(Observation::new),
            artifact_backend,
            shutdown: Shutdown::default(),
        }
    }

    pub(super) fn role(&self) -> ProcessRole {
        self.role
    }

    pub(super) fn worker_lanes(&self) -> Option<WorkerLanes> {
        self.role.runs_workers().then_some(self.worker_lanes)
    }

    pub(super) fn runs_request_workers(&self) -> bool {
        self.role.runs_workers() && self.worker_lanes != WorkerLanes::Workflows
    }

    pub(super) fn workflow_capacity(&self) -> Option<usize> {
        self.workflow_capacity
    }

    pub(super) fn workflow_tasks(&self) -> usize {
        self.workflow_tasks.load(Ordering::Relaxed)
    }

    pub(super) fn set_workflow_tasks(&self, active: usize) {
        self.workflow_tasks.store(active, Ordering::Relaxed);
    }

    pub(super) fn workflow_observed(&self, success: bool) {
        if self.worker_lanes == WorkerLanes::Workflows {
            self.queue_observed(success);
        }
    }

    pub(super) fn activity(&self) -> Activity {
        *self.activity.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn record_probe(&self, successful: Option<(Duration, Duration)>) {
        let mut stats = self.activity.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((checkout, query)) = successful {
            stats.writer_samples = stats.writer_samples.saturating_add(1);
            stats.checkout_us = stats.checkout_us.saturating_add(micros(checkout));
            stats.writer_query_us = stats.writer_query_us.saturating_add(micros(query));
        } else {
            stats.writer_failures = stats.writer_failures.saturating_add(1);
        }
    }

    pub(super) fn record_submission_stages(
        &self,
        connector: bool,
        checkout: Duration,
        timing: db_queries::gateway_requests::SubmissionClaimTiming,
        slots: [usize; 3],
        jobs: usize,
    ) {
        let mut stats = self.activity.lock().unwrap_or_else(|error| error.into_inner());
        let row = &mut stats.submissions[usize::from(connector)];
        row.samples = row.samples.saturating_add(1);
        row.checkout_us = row.checkout_us.saturating_add(micros(checkout));
        row.begin_us = row.begin_us.saturating_add(micros(timing.begin));
        row.select_us = row.select_us.saturating_add(micros(timing.select));
        row.finish_us = row.finish_us.saturating_add(micros(timing.finish));
        row.initial_slots = row.initial_slots.saturating_add(slots[0] as u64);
        row.checkout_slots = row.checkout_slots.saturating_add(slots[1] as u64);
        row.selection_slots = row.selection_slots.saturating_add(slots[2] as u64);
        row.jobs = row.jobs.saturating_add(jobs as u64);
        let sizes = &mut stats.batch_sizes[usize::from(connector)];
        for (buckets, n) in sizes.iter_mut().zip([slots[0], slots[1], slots[2], jobs]) {
            let count = &mut buckets[n.min(12)];
            *count = count.saturating_add(1);
        }
    }

    pub(super) fn record_early_chat_release(&self, count: usize) {
        let mut stats = self.activity.lock().unwrap_or_else(|error| error.into_inner());
        stats.early_chat_releases = stats.early_chat_releases.saturating_add(1);
        stats.early_chat_slots = stats.early_chat_slots.saturating_add(count as u64);
    }

    pub(super) fn record_connector_checkout(&self, reused: bool, from_claim: bool) {
        let mut stats = self.activity.lock().unwrap_or_else(|error| error.into_inner());
        stats.connector_permit_checkouts = stats.connector_permit_checkouts.saturating_add(1);
        stats.connector_permit_reused = stats.connector_permit_reused.saturating_add(u64::from(reused));
        stats.connector_permit_from_claim = stats.connector_permit_from_claim.saturating_add(u64::from(from_claim));
    }

    pub(super) fn record_claim_reuse(&self, group: usize) {
        let mut stats = self.activity.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(counter) = stats.reused_claim_checkouts.get_mut(group) {
            *counter = counter.saturating_add(1);
        }
    }

    pub(super) fn record_claim(&self, group: usize, reserved: usize, claimed: Option<usize>, elapsed: Duration) {
        let mut stats = self.activity.lock().unwrap_or_else(|error| error.into_inner());
        let Some(row) = stats.claims.get_mut(group) else { return };
        row.calls = row.calls.saturating_add(1);
        row.failures = row.failures.saturating_add(u64::from(claimed.is_none()));
        row.reserved = row.reserved.saturating_add(reserved as u64);
        row.claimed = row.claimed.saturating_add(claimed.unwrap_or(0) as u64);
        row.elapsed_us = row.elapsed_us.saturating_add(micros(elapsed));
    }

    pub(super) fn set_provider_tasks(&self, active: usize) {
        self.provider_tasks.store(active, Ordering::Relaxed);
    }

    pub(super) fn provider_tasks(&self) -> usize {
        self.provider_tasks.load(Ordering::Relaxed)
    }

    pub(super) fn queue_observed(&self, success: bool) {
        self.queue.record(success);
    }

    pub(super) fn provider_observed(&self, success: bool) {
        if let Some(provider) = &self.provider {
            provider.record(success);
        }
    }

    pub(super) fn artifact_observed(&self, success: bool) {
        if let Some(artifact) = &self.artifact {
            artifact.record(success);
        }
    }

    pub(super) fn database_schema_ready(&self) -> bool {
        self.database.status() == CheckStatus::Ready && self.schema.status() == CheckStatus::Ready
    }

    pub(super) fn shutdown(&self) -> Shutdown {
        self.shutdown.clone()
    }

    pub(super) fn tasks(&self) -> TaskTracker {
        self.shutdown.tasks.clone()
    }

    pub(super) fn accepts_work(&self) -> bool {
        !self.shutdown.stop.is_cancelled() && self.database_schema_ready()
    }

    pub(super) async fn shutdown_started(&self) {
        self.shutdown.stop.cancelled().await;
    }

    pub(super) async fn tick_until_shutdown(&self, timer: &mut tokio::time::Interval) -> bool {
        tokio::select! {
            biased;
            _ = self.shutdown.stop.cancelled() => false,
            _ = timer.tick() => true,
        }
    }

    pub(super) async fn work_tick(&self, timer: &mut tokio::time::Interval) -> bool {
        while self.tick_until_shutdown(timer).await {
            if self.database_schema_ready() {
                return true;
            }
        }
        false
    }

    pub(super) fn observe_database(self: Arc<Self>, pool: db::PgPool) {
        tokio::spawn(async move {
            let mut next_probe = tokio::time::Instant::now();
            let mut writer_retry = FIRST_WRITER_RETRY;
            loop {
                tokio::select! {
                    biased;
                    _ = self.shutdown_started() => return,
                    _ = tokio::time::sleep_until(next_probe) => {}
                }
                let started = tokio::time::Instant::now();
                let checked = tokio::time::timeout(DB_TIMEOUT, async {
                    let mut conn = pool.acquire().await?;
                    let acquired = tokio::time::Instant::now();
                    let writable = db::is_writable_primary(&mut conn).await?;
                    Ok::<_, sqlx::Error>((conn, writable, (acquired - started, acquired.elapsed())))
                })
                .await;
                self.record_probe(match &checked {
                    Ok(Ok((_, true, timing))) => Some(*timing),
                    _ => None,
                });
                let (writable, schema) = match checked {
                    Ok(Ok((mut conn, true, _))) => {
                        let schema = tokio::time::timeout(DB_TIMEOUT, db::migrations_current(&mut conn))
                            .await.ok().and_then(Result::ok);
                        (Some(true), schema)
                    }
                    Ok(Ok((_, false, _))) => (Some(false), None),
                    _ => (None, None),
                };
                self.schema.record(schema == Some(true));
                self.database.record(writable == Some(true));

                // A writer can answer the first statement and lose the
                // connection before the schema check completes.
                let delay = writer_probe_delay(&mut writer_retry, writable, schema);
                next_probe = if writable == Some(true) && schema.is_some() {
                    started + delay
                } else {
                    tokio::time::Instant::now() + delay
                };
            }
        });
    }

    fn worker_status(&self, worker: &Observation) -> CheckStatus {
        if self.role.runs_workers() {
            worker.status()
        } else {
            CheckStatus::External
        }
    }

    pub(super) fn traffic_ready(&self) -> bool {
        // Every replica depends on the same bucket. Keep API routes that only
        // need PostgreSQL reachable during a shared storage outage.
        let require_artifact_storage = self.artifact_backend != "s3" || !self.role.serves_api();
        self.snapshot(require_artifact_storage).ready
    }

    pub(super) fn snapshot(&self, require_artifact_storage: bool) -> SetupChecks {
        let database = self.database.status();
        let migrations = self.schema.status();
        let worker = self.worker_status(&self.queue);
        let provider_worker = self
            .provider
            .as_ref()
            .map_or(CheckStatus::NotConfigured, |provider| {
                if self.runs_request_workers() {
                    provider.status()
                } else {
                    CheckStatus::External
                }
            });
        let artifact_storage = self.artifact.as_ref().map_or(migrations, Observation::status);
        let ready = [database, migrations, worker, provider_worker]
            .iter()
            .all(|status| {
                matches!(
                    status,
                    CheckStatus::Ready | CheckStatus::NotConfigured | CheckStatus::External
                )
            })
            && (!require_artifact_storage || artifact_storage == CheckStatus::Ready)
            && !self.shutdown.stop.is_cancelled();
        SetupChecks {
            ready,
            database,
            migrations,
            worker,
            provider_worker,
            artifact_storage,
            artifact_backend: self.artifact_backend,
        }
    }
}

pub(super) async fn require_database_schema(
    State(readiness): State<Arc<Readiness>>,
    request: Request,
    next: Next,
) -> Response {
    if readiness.database_schema_ready() {
        return next.run(request).await;
    }
    let mut response = ApiError::ServiceUnavailable("gateway database or schema is not ready".into())
        .into_response();
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(RETRY_AFTER, HeaderValue::from(CHECK_INTERVAL.as_secs()));
    response
}

#[derive(Serialize, ToSchema)]
pub(super) struct ReadyResponse {
    ready: bool,
}

#[derive(Serialize, ToSchema)]
pub(super) struct SetupChecks {
    ready: bool,
    database: CheckStatus,
    migrations: CheckStatus,
    worker: CheckStatus,
    provider_worker: CheckStatus,
    artifact_storage: CheckStatus,
    artifact_backend: &'static str,
}

#[utoipa::path(
    get, path = "/ready", tag = "meta",
    responses(
        (status = 200, description = "The scoped gateway is ready.", body = ReadyResponse),
        (status = 503, description = "One or more gateway readiness checks have not passed.", body = ReadyResponse),
    ),
)]
pub(super) async fn ready(
    Extension(readiness): Extension<Arc<Readiness>>,
) -> (StatusCode, HeaderMap, Json<ReadyResponse>) {
    let ready = readiness.traffic_ready();
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let mut headers = HeaderMap::new();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (status, headers, Json(ReadyResponse { ready }))
}

#[utoipa::path(
    get, path = "/v1/setup/status", tag = "meta", security(("session_cookie" = [])),
    params(("account_id" = String, Query, description = "Organization whose administrator is requesting setup status.")),
    responses((status = 200, description = "Recent setup checks for this gateway instance.", body = SetupChecks)),
)]
pub(super) async fn setup(
    State(state): State<AppState>,
    Extension(readiness): Extension<Arc<Readiness>>,
    auth: AuthContext,
    Query(query): Query<OrganizationQuery>,
) -> ApiResult<Json<SetupChecks>> {
    let account = query.account()?;
    require_account_role(&state.pool, &auth.user.id, &account, MemberRole::ADMINS).await?;
    Ok(Json(readiness.snapshot(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_probe_retries_back_off_and_reset_after_recovery() {
        let mut retry = FIRST_WRITER_RETRY;
        for milliseconds in [250, 500, 1_000, 2_000, 4_000, 5_000, 5_000] {
            assert_eq!(writer_probe_delay(&mut retry, None, None), Duration::from_millis(milliseconds));
        }
        assert_eq!(writer_probe_delay(&mut retry, Some(false), None), READ_ONLY_CHECK_INTERVAL);
        assert_eq!(writer_probe_delay(&mut retry, Some(false), None), READ_ONLY_CHECK_INTERVAL);
        assert_eq!(writer_probe_delay(&mut retry, None, None), FIRST_WRITER_RETRY);
        assert_eq!(writer_probe_delay(&mut retry, Some(true), Some(true)), CHECK_INTERVAL);
        assert_eq!(writer_probe_delay(&mut retry, Some(true), None), FIRST_WRITER_RETRY);
        assert_eq!(writer_probe_delay(&mut retry, Some(true), None), Duration::from_millis(500));
        assert_eq!(writer_probe_delay(&mut retry, Some(true), Some(false)), CHECK_INTERVAL);
        assert_eq!(writer_probe_delay(&mut retry, None, None), FIRST_WRITER_RETRY);
    }

    #[test]
    fn probe_separates_checkout_from_query_and_preserves_failures() {
        let ready = initialized(ProcessRole::Api, "postgresql");
        ready.record_probe(Some((Duration::from_millis(12), Duration::from_millis(4))));
        ready.record_probe(None);
        ready.record_probe(Some((Duration::from_micros(350), Duration::from_millis(8))));
        let s = ready.activity();
        assert_eq!((s.writer_samples, s.writer_failures), (2, 1));
        assert_eq!((s.checkout_us, s.writer_query_us), (12350, 12000));
        assert_eq!(micros(Duration::MAX), u64::MAX);
    }

    #[test]
    fn submission_timing_distinguishes_checkout_from_selection() {
        use db_queries::gateway_requests::SubmissionClaimTiming;
        let ready = initialized(ProcessRole::Worker, "postgresql");
        let timing = SubmissionClaimTiming {
            begin: Duration::from_micros(7),
            select: Duration::from_micros(11),
            finish: Duration::from_micros(13),
        };
        ready.record_submission_stages(true, Duration::from_micros(5), timing, [1, 2, 4], 3);
        ready.record_submission_stages(true, Duration::from_micros(6), timing, [1, 1, 1], 0);
        ready.record_early_chat_release(3);
        ready.record_early_chat_release(1);
        let activity = ready.activity();
        assert_eq!((activity.early_chat_releases, activity.early_chat_slots), (2, 4));
        let sizes = activity.batch_sizes[1];
        assert!(sizes.iter().all(|row| row.iter().sum::<u64>() == 2));
        assert_eq!((sizes[0][1], sizes[1][2], sizes[2][4], sizes[3][0], sizes[3][3]), (2, 1, 1, 1, 1));
        assert_eq!(activity.batch_sizes[0], [[0; 13]; 4]);
        let observed = activity.submissions;
        assert_eq!(observed[0].samples, 0);
        let row = observed[1];
        assert_eq!((row.samples, row.checkout_us, row.begin_us, row.select_us, row.finish_us),
            (2, 11, 14, 22, 26));
        assert_eq!((row.initial_slots, row.checkout_slots, row.selection_slots, row.jobs), (2, 3, 5, 3));
    }

    #[test]
    fn claim_counts_include_empty_reservations_and_failures_per_lane() {
        let ready = initialized(ProcessRole::Worker, "postgresql");
        ready.record_claim(2, 12, Some(7), Duration::from_millis(8));
        ready.record_claim(2, 4, Some(0), Duration::from_millis(2));
        ready.record_claim(2, 5, None, Duration::from_millis(13));
        let stats = ready.activity();
        let x = stats.claims[2];
        assert_eq!((x.calls, x.reserved, x.claimed, x.failures, x.elapsed_us), (3, 21, 7, 1, 23000));
        assert_eq!(stats.claims[1].calls, 0);
        assert_eq!(initialized(ProcessRole::Api, "postgresql").activity().claims[2].calls, 0);
    }

    fn initialized(role: ProcessRole, backend: &'static str) -> Readiness {
        let readiness = Readiness::new(role, WorkerLanes::All, true, None, backend);
        readiness.database.record(true);
        readiness.schema.record(true);
        readiness.queue_observed(true);
        readiness.provider_observed(true);
        readiness.artifact_observed(true);
        readiness
    }

    #[test]
    fn api_traffic_survives_shared_bucket_failure_and_setup_reports_it() {
        for role in [ProcessRole::Api, ProcessRole::Combined] {
            let readiness = initialized(role, "s3");
            assert!(readiness.snapshot(true).ready);
            readiness.artifact_observed(false);
            assert!(readiness.traffic_ready());
            let setup = readiness.snapshot(true);
            assert!(!setup.ready);
            assert!(matches!(setup.artifact_storage, CheckStatus::Unavailable));

            readiness.database.record(false);
            assert!(!readiness.traffic_ready());
        }
    }

    #[test]
    fn worker_and_replica_local_storage_keep_their_readiness_gate() {
        for (role, backend) in [(ProcessRole::Worker, "s3"), (ProcessRole::Api, "filesystem")] {
            let readiness = initialized(role, backend);
            assert!(readiness.traffic_ready());
            readiness.artifact_observed(false);
            assert!(!readiness.traffic_ready());
        }
    }

    #[test]
    fn workflow_only_worker_checks_its_own_queue() {
        let readiness = Readiness::new(ProcessRole::Worker, WorkerLanes::Workflows, true, Some(16), "s3");
        readiness.database.record(true);
        readiness.schema.record(true);
        readiness.artifact_observed(true);
        assert!(!readiness.traffic_ready());
        assert!(!readiness.runs_request_workers());
        assert_eq!(readiness.workflow_capacity(), Some(16));

        readiness.workflow_observed(true);
        readiness.provider_observed(false);
        assert!(readiness.traffic_ready());
        readiness.workflow_observed(false);
        assert!(!readiness.traffic_ready());
    }

    #[test]
    fn background_work_requires_database_and_schema_checks() {
        let readiness = Readiness::new(ProcessRole::Worker, WorkerLanes::All, true, None, "s3");
        assert!(!readiness.database_schema_ready());
        readiness.database.record(true);
        readiness.schema.record(true);
        readiness.artifact_observed(false);
        assert!(readiness.database_schema_ready());
        readiness.schema.record(false);
        assert!(!readiness.database_schema_ready());
        readiness.schema.record(true);
        readiness.database.record(false);
        assert!(!readiness.database_schema_ready());
    }

    #[tokio::test]
    async fn operational_routes_wait_for_schema_compatibility() {
        use axum::{body::Body, routing::post, Router};
        use tower::ServiceExt;

        let readiness = Arc::new(initialized(ProcessRole::Api, "s3"));
        readiness.schema.record(false);
        let router = Router::new()
            .route("/submit", post(|| async { StatusCode::CREATED }))
            .route_layer(axum::middleware::from_fn_with_state(
                Arc::clone(&readiness), require_database_schema,
            ));
        let request = || axum::http::Request::post("/submit").body(Body::empty()).unwrap();
        let blocked = router.clone().oneshot(request()).await.unwrap();
        assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(blocked.headers()[CACHE_CONTROL], "no-store");
        assert_eq!(blocked.headers()[RETRY_AFTER], "5");

        readiness.schema.record(true);
        readiness.artifact_observed(false);
        let admitted = router.oneshot(request()).await.unwrap();
        assert_eq!(admitted.status(), StatusCode::CREATED);
    }
}
