use std::net::IpAddr;

use super::{Replay, Scope};
use ids::{WorkflowAppId, WorkflowKeyId, WorkflowRunId};
use sqlx::{Postgres, Transaction};

pub struct NewRun<'a> {
    pub scope: Scope<'a>,
    pub id: &'a WorkflowRunId,
    pub actor: &'a str,
    pub version: Option<i32>,
    pub client_ref: Option<&'a str>,
    pub application: Option<&'a WorkflowAppId>,
    pub budget_reserved_usd_nanos: i64,
    pub draft_revision: i64,
    pub idempotency_digest: &'a str,
    pub intent_digest: &'a str,
    pub graph: &'a serde_json::Value,
    pub content: &'a [u8],
}

#[derive(Clone, Copy)]
pub struct AppSubmissionCredit<'a> {
    pub key: &'a WorkflowKeyId,
    pub source: Option<IpAddr>,
    pub reusing: bool,
}

pub enum RunAdmission {
    Created,
    Replayed(Replay),
    Missing,
    DraftChanged,
    Paused,
    VersionChanged,
    AtCapacity,
}

/// Published app credit and credential checks run at commit for a new receipt.
pub async fn create_or_replay_run(
    tx: &mut Transaction<'_, Postgres>,
    args: NewRun<'_>,
    workflow_cap: i64,
    application_cap: i64,
    credit: Option<AppSubmissionCredit<'_>>,
) -> sqlx::Result<RunAdmission> {
    let result = sqlx::query!(
        r#"SELECT outcome AS "outcome!", replay_id AS "replay_id?: WorkflowRunId",
                  replay_version AS "replay_version?", replay_intent AS "replay_intent?"
           FROM public.gateway_admit_workflow_run_at_commit(
               $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18::text::inet,$19
           )"#,
        args.scope.account.as_str(), args.scope.project.as_str(), args.scope.workflow.as_str(),
        args.id.as_str(), args.actor, args.version, args.draft_revision, args.idempotency_digest, args.intent_digest,
        args.graph, args.content, args.application.map(WorkflowAppId::as_str),
        args.budget_reserved_usd_nanos, args.client_ref, workflow_cap, application_cap,
        credit.map(|credit| credit.key.as_str()),
        credit.and_then(|credit| credit.source).map(|source| source.to_string()),
        credit.is_some_and(|credit| credit.reusing),
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(match result.outcome.as_str() {
        "created" => RunAdmission::Created,
        "replayed" => {
            let (id, intent_digest) = result.replay_id.zip(result.replay_intent)
                .ok_or_else(|| sqlx::Error::Protocol("workflow admission replay is incomplete".into()))?;
            RunAdmission::Replayed(Replay { id, version: result.replay_version, intent_digest })
        }
        "missing" => RunAdmission::Missing,
        "draft_changed" => RunAdmission::DraftChanged,
        "paused" => RunAdmission::Paused,
        "version_changed" => RunAdmission::VersionChanged,
        "capacity" => RunAdmission::AtCapacity,
        _ => return Err(sqlx::Error::Protocol("invalid workflow admission outcome".into())),
    })
}
