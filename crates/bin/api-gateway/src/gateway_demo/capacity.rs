use std::sync::{Arc, LazyLock, OnceLock};

use axum::{
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    Extension, Json,
};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;
use tokio::sync::Semaphore;

use super::{
    process::ProcessRole,
    providers::ProviderRuntime,
    readiness::{Readiness, SetupChecks},
    read_capacity::{ReadCapacity, ReadSignals},
};

type ProbeMac = Hmac<Sha256>;

const DEFAULT_CONNECTIONS: usize = 10;
static CONNECTIONS: OnceLock<usize> = OnceLock::new();

fn pool_variable(role: ProcessRole) -> &'static str {
    match role {
        ProcessRole::Worker => "TOKENCRAFT_WORKER_DATABASE_CONNECTIONS",
        ProcessRole::Api | ProcessRole::Combined => "TOKENCRAFT_API_DATABASE_CONNECTIONS",
    }
}

// Worker processes admit workflow children through the same bounded lanes.
// Size those lanes from the actual local pool, even when the API runs elsewhere.
pub(crate) fn configure_connections(role: ProcessRole) -> anyhow::Result<u32> {
    let connections = connection_limit(pool_variable(role))?;
    CONNECTIONS.set(connections).map_err(|_| anyhow::anyhow!("gateway database budget already configured"))?;
    Ok(connections as u32)
}

#[test]
fn connection_budgets_follow_the_pool_owner() {
    assert_eq!(pool_variable(ProcessRole::Worker), "TOKENCRAFT_WORKER_DATABASE_CONNECTIONS");
    for role in [ProcessRole::Api, ProcessRole::Combined] {
        assert_eq!(pool_variable(role), "TOKENCRAFT_API_DATABASE_CONNECTIONS");
    }
}

fn connection_limit(name: &str) -> anyhow::Result<usize> {
    match std::env::var(name) {
        Ok(value) => value.parse::<usize>().ok().filter(|value| (10..=24).contains(value))
            .ok_or_else(|| anyhow::anyhow!("{name} must be an integer from 10 through 24")),
        Err(std::env::VarError::NotPresent) => Ok(DEFAULT_CONNECTIONS),
        Err(error) => Err(error.into()),
    }
}

// Preserve one connection each for cancellation and credential checks.
pub(super) fn shared_pool_limit() -> usize {
    CONNECTIONS.get().copied().unwrap_or(DEFAULT_CONNECTIONS) - 2
}

pub(super) static POOL_SLOTS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(shared_pool_limit())));

pub(super) struct Access {
    expected: [u8; 32],
    instance_id: String,
}

impl Access {
    pub(super) fn load() -> anyhow::Result<Option<Arc<Self>>> {
        let Ok(value) = std::env::var("TOKENCRAFT_CAPACITY_TOKEN") else {
            anyhow::ensure!(
                std::env::var_os("TOKENCRAFT_CAPACITY_TOKEN").is_none(),
                "invalid capacity token encoding"
            );
            return Ok(None);
        };
        anyhow::ensure!(
            value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "TOKENCRAFT_CAPACITY_TOKEN must be a generated 32-byte hex value"
        );
        let mut expected = [0; 32];
        expected.copy_from_slice(&Self::mac(&value).finalize().into_bytes());
        Ok(Some(Arc::new(Self {
            expected,
            instance_id: hex::encode(rand::random::<[u8; 16]>()),
        })))
    }

    fn mac(token: &str) -> ProbeMac {
        let mut mac = ProbeMac::new_from_slice(b"TokenCraft capacity probe v1")
            .expect("HMAC accepts fixed keys");
        mac.update(token.as_bytes());
        mac
    }

    fn authorizes(&self, headers: &HeaderMap) -> bool {
        headers.get_all(AUTHORIZATION).iter().count() == 1
            && headers
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
                .is_some_and(|value| {
                    value.len() == 64 && Self::mac(value).verify_slice(&self.expected).is_ok()
                })
    }
}

#[derive(Serialize)]
pub(super) struct Signals {
    role: &'static str,
    worker_lanes: Option<&'static str>,
    instance_id: String,
    ready: bool,
    checks: SetupChecks,
    activity: super::readiness::Activity,
    database_pool_capacity: u32,
    database_pool_connections: u32,
    database_pool_idle: usize,
    sse_readers: Option<usize>,
    sse_capacity: Option<usize>,
    provider_tasks: Option<usize>,
    provider_capacity: Option<usize>,
    workflow_tasks: Option<usize>,
    workflow_capacity: Option<usize>,
    #[serde(flatten)]
    reads: Option<ReadSignals>,
    #[serde(flatten)]
    writes: super::write_capacity::Signals,
    local_bindings: Vec<String>,
    connector_bindings: Vec<String>,
    poll_bindings: Vec<String>,
    lookup_bindings: Vec<String>,
}

pub(super) async fn inspect(
    Extension(access): Extension<Arc<Access>>,
    Extension(pool): Extension<db::PgPool>,
    Extension(readiness): Extension<Arc<Readiness>>,
    Extension(providers): Extension<Option<Arc<ProviderRuntime>>>,
    Extension(read_capacity): Extension<ReadCapacity>,
    headers: HeaderMap,
) -> Result<Json<Signals>, StatusCode> {
    if !access.authorizes(&headers) {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let role = readiness.role();
    let streams = providers.as_ref().filter(|_| role.serves_api());
    let worker = providers.as_ref().filter(|_| readiness.runs_request_workers());
    let workflow_capacity = readiness.workflow_capacity();
    Ok(Json(Signals {
        role: match role {
            ProcessRole::Combined => "combined",
            ProcessRole::Api => "api",
            ProcessRole::Worker => "worker",
        },
        worker_lanes: readiness.worker_lanes().map(super::process::WorkerLanes::as_str),
        instance_id: access.instance_id.clone(),
        ready: readiness.traffic_ready(),
        checks: readiness.snapshot(true),
        activity: readiness.activity(),
        database_pool_capacity: pool.options().get_max_connections(),
        database_pool_connections: pool.size(),
        database_pool_idle: pool.num_idle(),
        sse_readers: streams
            .map(|runtime| runtime.stream_limit.saturating_sub(runtime.streams.available_permits())),
        sse_capacity: streams.map(|runtime| runtime.stream_limit),
        provider_tasks: worker.map(|_| readiness.provider_tasks()),
        provider_capacity: worker.map(|runtime| runtime.task_limit),
        workflow_tasks: workflow_capacity.map(|_| readiness.workflow_tasks()),
        workflow_capacity,
        reads: role.serves_api().then(|| read_capacity.signals()),
        writes: super::write_capacity::signals(),
        local_bindings: worker
            .map(|runtime| runtime.local_binding_digests().map(str::to_owned).collect())
            .unwrap_or_default(),
        connector_bindings: worker
            .map(|runtime| runtime.connector_binding_digests().map(str::to_owned).collect())
            .unwrap_or_default(),
        poll_bindings: worker
            .map(|runtime| runtime.poll_binding_digests().map(str::to_owned).collect())
            .unwrap_or_default(),
        lookup_bindings: worker
            .map(|runtime| runtime.lookup_binding_digests().map(str::to_owned).collect())
            .unwrap_or_default(),
    }))
}
