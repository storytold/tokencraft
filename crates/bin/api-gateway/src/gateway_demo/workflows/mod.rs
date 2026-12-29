use std::ffi::OsStr;
use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::routing::{delete, get, post};
use axum::{Extension, Router};
use ring::hmac;
use tokio::sync::Semaphore;

use crate::state::AppState;

use super::sealed::SealedBytes;
use super::DemoConfig;

mod activity;
mod budget;
mod contract;
mod date_time;
mod decision;
mod endpoints;
mod execution;
mod graph;
mod logic;
mod input_assets;
pub(super) mod generation_rollout;
mod management;
mod parameters;
mod planner;
mod reuse;
pub(super) mod review;
mod rerank;
pub(super) mod rollout;
mod runner;
mod tool_plugins;
mod tool_execution;
pub(super) use tool_execution::matches_type as asset_matches_type;
mod uploads;
mod worker;
mod web_fetch;
mod web_retrieval;
mod web_search;

const MAX_ACTIVE_RUNS_PER_WORKFLOW: i64 = 10;
const MAX_ACTIVE_RUNS_PER_APP: i64 = 2;
const DEFAULT_WORKFLOW_CONCURRENCY: usize = 2;

pub(super) struct Security {
    payloads: SealedBytes,
    key_mac: hmac::Key,
    tools: tool_plugins::Bindings,
    upload_slots: Semaphore,
    advance_limit: usize,
}

impl Security {
    pub(super) fn advance_limit(&self) -> usize {
        self.advance_limit
    }

    pub fn load() -> anyhow::Result<Option<Arc<Self>>> {
        const WORKFLOW_KEY: &str = "TOKENCRAFT_WORKFLOW_KEY";
        const PAYLOAD_KEY: &str = "TOKENCRAFT_DEMO_PAYLOAD_KEY";
        let secret = if let Some(value) = std::env::var_os(WORKFLOW_KEY) {
            decode_key(&value, WORKFLOW_KEY)?
        } else if let Some(value) = std::env::var_os(PAYLOAD_KEY) {
            derive_workflow_key(&decode_key(&value, PAYLOAD_KEY)?)
        } else {
            anyhow::ensure!(std::env::var_os(tool_plugins::CONFIG).is_none(), "configure a workflow key before attaching workflow tools");
            return Ok(None);
        };
        let mut security = Self::new(&secret);
        security.tools = tool_plugins::Bindings::load()?;
        const CONCURRENCY: &str = "TOKENCRAFT_WORKFLOW_CONCURRENCY";
        if let Some(value) = std::env::var_os(CONCURRENCY) {
            let max = db_queries::workflows::MAX_WORKFLOW_CLAIM_BATCH;
            security.advance_limit = value.to_str().and_then(|value| value.parse::<usize>().ok())
                .filter(|limit| (1..=max).contains(limit))
                .ok_or_else(|| anyhow::anyhow!("{CONCURRENCY} must be an integer between 1 and {max}"))?;
        }
        Ok(Some(Arc::new(security)))
    }

    fn new(secret: &[u8; 32]) -> Self {
        Self {
            payloads: SealedBytes::new(secret, b"tokencraft/workflows/content/1"),
            key_mac: hmac::Key::new(hmac::HMAC_SHA256, secret),
            tools: tool_plugins::Bindings::default(),
            upload_slots: Semaphore::new(uploads::MAX_IN_FLIGHT),
            advance_limit: DEFAULT_WORKFLOW_CONCURRENCY,
        }
    }

    fn digest(&self, value: &[u8]) -> String {
        hex::encode(hmac::sign(&self.key_mac, value))
    }
}

fn decode_key(value: &OsStr, variable: &str) -> anyhow::Result<[u8; 32]> {
    let mut key = [0; 32];
    let value = value
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("{variable} must contain 64 hex digits"))?;
    hex::decode_to_slice(value, &mut key)
        .map_err(|_| anyhow::anyhow!("{variable} must contain 64 hex digits"))?;
    Ok(key)
}

fn derive_workflow_key(payload_key: &[u8; 32]) -> [u8; 32] {
    // Keep the derivation used by the original demo launcher for existing runs and app keys.
    let root = hmac::Key::new(hmac::HMAC_SHA256, payload_key);
    hmac::sign(&root, b"tokencraft/workflows/demo/1")
        .as_ref()
        .try_into()
        .expect("HMAC-SHA256 produces 32 bytes")
}

#[cfg(test)]
mod tests {
    use super::{derive_workflow_key, Security};

    #[test]
    fn derived_demo_key_matches_existing_launcher() {
        let security = Security::new(&derive_workflow_key(&[0x42; 32]));
        assert_eq!(
            security.digest(b"workflow-key-fixture"),
            "b413806fd0f211b9fb105c17e3f1787570069ee858d5ad96db598d062431c589"
        );
    }
}

pub(super) fn router(security: Arc<Security>) -> Router<AppState> {
    Router::new()
        .route("/v1/workflows/capabilities", get(management::capabilities))
        .route("/v1/workflows/plan", post(management::plan))
        .route("/v1/projects/:project/workflow-tools", get(tool_plugins::discover))
        .route(
            "/v1/projects/:project/workflow-activity",
            get(activity::list),
        )
        .route(
            "/v1/projects/:project/workflow-activity/parents/:request",
            get(activity::parent),
        )
        .route(
            "/v1/projects/:project/workflow-activity/runs/:run/children",
            get(activity::children),
        )
        .route(
            "/v1/projects/:project/workflows",
            get(management::list).post(management::create),
        )
        .route(
            "/v1/projects/:project/workflows/:workflow",
            get(management::read).put(management::save),
        )
        .route(
            "/v1/projects/:project/workflows/:workflow/versions",
            get(management::versions).post(management::publish),
        )
        .route(
            "/v1/projects/:project/workflows/:workflow/activation",
            post(management::activation),
        )
        .route(
            "/v1/projects/:project/workflows/:workflow/test-runs",
            post(endpoints::test),
        )
        .route(
            "/v1/projects/:project/workflows/:workflow/test-runs/receipt",
            get(endpoints::test_receipt),
        )
        .route(
            "/v1/projects/:project/workflows/:workflow/runs",
            get(endpoints::list_runs),
        )
        .route(
            "/v1/projects/:project/workflows/:workflow/runs/:run/reviews/:node",
            post(review::decide).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/v1/projects/:project/workflows/:workflow/apps",
            get(endpoints::keys).post(endpoints::create_app),
        )
        .route(
            "/v1/projects/:project/workflows/:workflow/apps/:app/keys",
            post(endpoints::rotate),
        )
        .route(
            "/v1/projects/:project/workflows/:workflow/keys/:key",
            delete(endpoints::revoke),
        )
        .route(
            "/v1/projects/:project/workflow-endpoints/:workflow/uploads",
            post(endpoints::upload),
        )
        .route(
            "/v1/projects/:project/workflow-endpoints/:workflow/runs",
            post(endpoints::invoke),
        )
        .route(
            "/v1/projects/:project/workflow-endpoints/:workflow/openapi.json",
            get(endpoints::contract),
        )
        .route(
            "/v1/projects/:project/workflow-endpoints/:workflow/runs/receipt",
            get(endpoints::app_receipt),
        )
        .route(
            "/v1/projects/:project/workflow-endpoints/:workflow/runs/:run",
            get(endpoints::status),
        )
        .route(
            "/v1/projects/:project/workflow-endpoints/:workflow/runs/:run/cancel",
            post(endpoints::cancel),
        )
        .route(
            "/v1/projects/:project/workflow-endpoints/:workflow/runs/:run/outputs/:name",
            get(endpoints::asset),
        )
        .layer(Extension(security))
        .layer(DefaultBodyLimit::max(64 * 1024))
}

pub(super) fn spawn(pool: db::PgPool, config: &DemoConfig) {
    if let Some(security) = &config.workflows {
        worker::spawn(runner::Runtime {
            pool,
            security: Arc::clone(security),
            catalog: Arc::clone(&config.catalog),
            providers: config.providers.clone(),
            readiness: Arc::clone(&config.readiness),
            rehearsal: config.rehearsal.clone(),
        });
    }
}

pub(super) async fn provision_rehearsal(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    rehearsal: &super::rehearsal::Scope,
    provider_fanout: bool,
) -> anyhow::Result<Vec<serde_json::Value>> {
    use db_queries::workflows as db;
    use ids::{WorkflowAppId, WorkflowId};
    use serde_json::json;

    let security = Security::load()?.ok_or_else(|| anyhow::anyhow!("workflow security is required"))?;
    let actor = "synthetic-rehearsal";
    let (title, count, graph) = if provider_fanout {
        let title = "Synthetic two-image workflow";
        let nodes = ["first", "second"].map(|step| json!({
            "id": step, "title": format!("{step} image"), "kind": "image", "model": "rehearsal-media",
            "max_usd_nanos": 0,
            "settings": {
                "prompt": { "source": "request", "field": format!("{step}_prompt") },
                "aspect_ratio": { "source": "fixed", "value": "1:1" }
            }
        }));
        (title, 16, json!({
            "schema": 1, "title": title, "max_usd_nanos": 0,
            "inputs": {
                "first_prompt": { "title": "First prompt", "kind": "text" },
                "second_prompt": { "title": "Second prompt", "kind": "text" }
            },
            "nodes": nodes,
            "outputs": { "first_image": "first", "second_image": "second" }
        }))
    } else {
        let title = "Synthetic clock";
        (title, 1, json!({
            "schema": 1, "title": title, "max_usd_nanos": 0, "inputs": {},
            "nodes": [{
                "id": "clock", "title": "Clock", "kind": "date_time", "model": "", "max_usd_nanos": 0,
                "settings": {
                    "timezone": { "source": "fixed", "value": "UTC" },
                    "format": { "source": "fixed", "value": "rfc3339" }
                }
            }],
            "outputs": { "time": "clock" }
        }))
    };
    serde_json::from_value::<graph::Graph>(graph.clone())?.compile().map_err(anyhow::Error::msg)?;
    let permissions = ["runs:submit".into(), "runs:read".into()];
    let mut workflows = Vec::with_capacity(count);
    for _ in 0..count {
        let workflow = WorkflowId::generate();
        let scope = db::Scope { account: &rehearsal.account_id, project: &rehearsal.project_id, workflow: &workflow };
        let row = db::create_workflow(&mut **tx, db::NewWorkflow { scope, title, draft: &graph, actor }).await?;
        db::insert_version(&mut **tx, db::NewVersion { scope, version: 1, revision: row.revision, graph: &graph, actor }).await?;
        db::configure_endpoint(&mut **tx, db::EndpointChange { scope, version: Some(1), paused: false }).await?;
        let mut keys = Vec::with_capacity(8);
        for index in 0..8 {
            let app = WorkflowAppId::generate();
            db::insert_app(&mut **tx, db::NewApp {
                scope, id: &app, name: &format!("Synthetic app {}", index + 1), scopes: &permissions, actor,
            }).await?;
            keys.push(endpoints::issue_rehearsal(tx, scope, &security, app, actor, rehearsal.expires_at)
                .await.map_err(|error| anyhow::anyhow!("{}", error.code()))?);
        }
        workflows.push(json!({ "id": workflow, "keys": keys }));
    }
    Ok(workflows)
}
