use chrono::{DateTime, Utc};
use ids::GatewayRequestId;
use sqlx::{Connection, PgConnection, PgPool};
use std::future::Future;

use super::{chat_recovery, provider_runs::finish_provider_run_in, queue_cooldowns, ClaimedProviderRun, RunOutcome};
use crate::gateway_provider_credentials;

#[derive(Clone, Copy)]
pub struct DispatchAuthorization<'a> {
    pub organization: i32,
    pub project: i32,
    pub alternate_estimated_usd_nanos: Option<i64>,
    pub credential_model: Option<&'a str>,
    pub chat_recovery: Option<chat_recovery::Arm<'a>>,
}

/// Authorize the outgoing call against the current lease, controls, policies,
/// and pinned key. Policy edits and key revocations take the exclusive account
/// lock. Release all locks before returning permission to call the provider.
pub async fn begin_provider_submission(
    pool: &PgPool,
    run: &ClaimedProviderRun,
    authorization: DispatchAuthorization<'_>,
) -> sqlx::Result<bool> {
    begin_provider_submission_with(pool, run, authorization, || pool.acquire(), drop).await
}

/// The checkout must come from this worker's writer pool. Only the single
/// autocommit decision can share a checkout. Drop errors before any fallback.
pub async fn begin_provider_submission_with<T, F>(
    pool: &PgPool,
    run: &ClaimedProviderRun,
    authorization: DispatchAuthorization<'_>,
    acquire: impl FnOnce() -> F, release: impl FnOnce(T),
) -> sqlx::Result<bool>
where
    T: AsMut<PgConnection>,
    F: Future<Output = sqlx::Result<T>>,
{
    if run.adapter == "openai_compatible_chat" && run.credential_version.is_none() {
        let arm = authorization.chat_recovery;
        let mut checkout = acquire().await?;
        if checkout.as_mut().is_in_transaction() {
            return Err(sqlx::Error::Protocol("send permit requires autocommit".into()));
        }
        let permit = sqlx::query_scalar!(
            r#"SELECT public.gateway_chat_send_permit(
                   $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11
               ) AS "permitted!""#,
            run.request_id, run.lease, authorization.organization, authorization.project, run.offer_id,
            authorization.alternate_estimated_usd_nanos, run.account_id.as_str(), run.project_id.as_str(),
            arm.map(|a| a.attempt), arm.map(|a| a.parameters), arm.map(|a| i32::from(a.window_seconds)),
        ).fetch_one(checkout.as_mut()).await;
        if permit.is_ok() { release(checkout); } else { drop(checkout); }
        match permit {
            Ok(permitted) => return Ok(permitted),
            Err(error) => match error.as_database_error().and_then(|error| error.code()).as_deref() {
                // Only this explicit rollback permits a fresh decision. An
                // interrupted commit must never trigger a second send.
                Some("TCA11") => {}
                Some("TCA12") => return Ok(false),
                _ => return Err(error),
            },
        }
    }
    begin(pool, run, authorization, Evidence::Ordinary, false).await.map(|result| result.is_some())
}

pub async fn begin_classifier_submission(
    pool: &PgPool, run: &ClaimedProviderRun, authorization: DispatchAuthorization<'_>,
) -> sqlx::Result<bool> {
    begin(pool, run, authorization, Evidence::Classifier, false).await.map(|result| result.is_some())
}

pub async fn begin_response_continuation(
    pool: &PgPool, run: &ClaimedProviderRun, authorization: DispatchAuthorization<'_>, parent: &GatewayRequestId,
) -> sqlx::Result<bool> {
    begin(pool, run, authorization, Evidence::Response(parent), false).await.map(|result| result.is_some())
}

pub async fn begin_synthesis_submission(
    pool: &PgPool, run: &ClaimedProviderRun, authorization: DispatchAuthorization<'_>, sources: &[GatewayRequestId],
) -> sqlx::Result<bool> {
    begin(pool, run, authorization, Evidence::Synthesis(sources), false).await.map(|result| result.is_some())
}

pub async fn begin_rerank_submission(
    pool: &PgPool, run: &ClaimedProviderRun, authorization: DispatchAuthorization<'_>, uploads: &[String],
) -> sqlx::Result<bool> {
    begin(pool, run, authorization, Evidence::Rerank(uploads), false).await.map(|result| result.is_some())
}

pub async fn begin_fenced_connector_submission(
    pool: &PgPool, run: &ClaimedProviderRun, authorization: DispatchAuthorization<'_>, uploads: Option<&[String]>,
) -> sqlx::Result<Option<FencedConnectorPermit>> {
    begin_fenced_connector_submission_with(pool, run, authorization, uploads, || pool.acquire(), drop).await
}

/// The checkout must come from this worker's writer pool. Only the single
/// autocommit decision can share a checkout. Drop errors before any fallback.
pub async fn begin_fenced_connector_submission_with<T, F>(
    pool: &PgPool, run: &ClaimedProviderRun, authorization: DispatchAuthorization<'_>, uploads: Option<&[String]>,
    acquire: impl FnOnce() -> F, release: impl FnOnce(T),
) -> sqlx::Result<Option<FencedConnectorPermit>>
where
    T: AsMut<PgConnection>,
    F: Future<Output = sqlx::Result<T>>,
{
    if uploads.is_none() && run.credential_version.is_none() && authorization.chat_recovery.is_none() {
        let mut checkout = acquire().await?;
        if checkout.as_mut().is_in_transaction() {
            return Err(sqlx::Error::Protocol("send permit requires autocommit".into()));
        }
        let permit = sqlx::query_as!(
            FencedConnectorPermit,
            r#"SELECT attempt AS "attempt!", lease_until AS "lease!"
               FROM public.gateway_fenced_connector_send_permit($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"#,
            run.request_id, run.lease, authorization.organization, authorization.project, run.offer_id,
            authorization.alternate_estimated_usd_nanos, run.account_id.as_str(), run.project_id.as_str(),
            run.binding_digest, run.upstream_model,
        ).fetch_optional(checkout.as_mut()).await;
        if permit.is_ok() { release(checkout); } else { drop(checkout); }
        match permit {
            Err(error) if error.as_database_error().and_then(|error| error.code()).as_deref() == Some("TCA09") => {}
            result => return result,
        }
    }
    let evidence = uploads.map_or(Evidence::Ordinary, Evidence::Rerank);
    Ok(begin(pool, run, authorization, evidence, true).await?.and_then(|permission| permission.connector))
}

pub struct FencedConnectorPermit {
    pub attempt: i16,
    pub lease: DateTime<Utc>,
}

struct SubmissionPermission {
    connector: Option<FencedConnectorPermit>,
}

enum Evidence<'a> {
    Ordinary,
    Classifier,
    Response(&'a GatewayRequestId),
    Synthesis(&'a [GatewayRequestId]),
    Rerank(&'a [String]),
}

async fn begin(
    pool: &PgPool, run: &ClaimedProviderRun, authorization: DispatchAuthorization<'_>, evidence: Evidence<'_>,
    fenced_connector: bool,
) -> sqlx::Result<Option<SubmissionPermission>> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    let ordinary_chat = matches!(&evidence, Evidence::Ordinary) && run.adapter == "openai_compatible_chat"
        && run.credential_version.is_none();
    let lock_in_database = !ordinary_chat && matches!(&evidence, Evidence::Ordinary) && run.credential_version.is_none();
    if !lock_in_database {
        let active = sqlx::query_scalar!(
            r#"SELECT public.gateway_lock_provider_submission($1, $2, $3) AS "active!""#,
            run.account_id.as_str(), run.request_id, run.lease,
        ).fetch_one(&mut *tx).await?;
        if !active {
            return Ok(None);
        }
        if ordinary_chat {
            let pending = sqlx::query_scalar!(
                r#"SELECT EXISTS (
                    SELECT 1 FROM gateway_requests WHERE id = $1 AND account_id = $2 AND project_id = $3
                      AND adapter = 'openai_compatible_chat' AND provider_credential_version IS NULL
                      AND chat_submission_pending AND content_removed_at IS NULL
                ) AS "pending!""#, run.request_id, run.account_id.as_str(), run.project_id.as_str(),
            ).fetch_one(&mut *tx).await?;
            if !pending {
                return Ok(None);
            }
        }
        if run.credential_version.is_some() && !gateway_provider_credentials::allows_dispatch_model(
            &mut tx, run.request_id.as_str(), &run.binding_digest, authorization.credential_model,
        ).await? {
            finish_provider_run_in(&mut tx, &run.request_id, run.lease,
                RunOutcome::Rejected("provider_credential_model_excluded"), Default::default()).await?;
            tx.commit().await?;
            return Ok(None);
        }
        let rejection = match evidence {
            Evidence::Ordinary => None,
            Evidence::Classifier => (!super::classifications::authorize_dispatch(&mut tx, &run.request_id).await?)
                .then_some("classifier_consent_unavailable"),
            Evidence::Response(parent) => {
                use super::response_context::{self, Owner};
                response_context::load(&mut *tx, Owner::AdmittedChild(&run.request_id), parent, false).await?
                    .is_none().then_some("provider_response_context_unavailable")
            }
            Evidence::Synthesis(sources) => {
                let ids: Vec<_> = sources.iter().map(|id| id.to_string()).collect();
                let retained = sqlx::query_scalar!(
                    r#"SELECT parent.id FROM gateway_requests child
                       JOIN gateway_requests parent ON (parent.account_id, parent.project_id) = (child.account_id, child.project_id)
                         AND parent.client_ref IS NOT DISTINCT FROM child.client_ref
                       JOIN gateway_provider_runs p ON p.request_id = parent.id
                       WHERE child.id = $1 AND parent.id = ANY($2::text[]) AND parent.succeeded_at IS NOT NULL
                         AND parent.content_removed_at IS NULL AND p.response_payload IS NOT NULL
                         AND p.result_expires_at > clock_timestamp()
                       ORDER BY parent.id FOR SHARE OF parent, p"#,
                    run.request_id, &ids,
                ).fetch_all(&mut *tx).await?;
                (retained.len() != sources.len()).then_some("provider_synthesis_evidence_unavailable")
            }
            Evidence::Rerank(uploads) => {
                let scope = super::RequestScope {
                    account: &run.account_id, project: &run.project_id, client_ref: run.client_ref.as_deref(),
                };
                (!super::assets::lock_active(&mut tx, scope, uploads).await?)
                    .then_some("provider_rerank_image_unavailable")
            }
        };
        if let Some(reason) = rejection {
            finish_provider_run_in(&mut tx, &run.request_id, run.lease,
                RunOutcome::Rejected(reason), Default::default()).await?;
            tx.commit().await?;
            return Ok(None);
        }
        if run.adapter == "connector_queue" {
            queue_cooldowns::lock_scope(&mut tx, run, true).await?;
        }
    }
    // Keep ordinary locking and authorization in one exchange with separate
    // statement snapshots. Specialized evidence holds the same locks in Rust.
    let lock_cooldown = lock_in_database && run.adapter == "connector_queue";
    let query = if fenced_connector {
        "SELECT ready, key_available, approval_valid, funding_available, connector_attempt, connector_lease
         FROM public.gateway_authorize_fenced_connector_submission($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"
    } else {
        "SELECT ready, key_available, approval_valid, funding_available, NULL::smallint, NULL::timestamptz
         FROM public.gateway_authorize_provider_submission($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"
    };
    let decision = sqlx::query_as::<_, (bool, bool, bool, bool, Option<i16>, Option<DateTime<Utc>>)>(query)
    .bind(&run.request_id)
    .bind(run.lease)
    .bind(authorization.organization)
    .bind(authorization.project)
    .bind(&run.offer_id)
    .bind(authorization.alternate_estimated_usd_nanos)
    .bind(lock_in_database.then_some(run.account_id.as_str()))
    .bind(lock_cooldown.then_some(run.project_id.as_str()))
    .bind(lock_cooldown.then_some(run.binding_digest.as_str()))
    .bind(lock_cooldown.then_some(run.upstream_model.as_str()))
    .fetch_optional(&mut *tx)
    .await?;
    let rejection = match &decision {
        Some((_, _, false, _, _, _)) => Some("provider_fallback_offer_unavailable"),
        Some((true, false, true, _, _, _)) => Some("provider_credential_unavailable"),
        Some((true, true, true, false, _, _)) => Some("managed_credit_hold_unavailable"),
        _ => None,
    };
    if let Some(reason) = rejection {
        finish_provider_run_in(
            &mut tx, &run.request_id, run.lease,
            RunOutcome::Rejected(reason), Default::default(),
        ).await?;
    }
    let authorized = matches!(decision, Some((true, true, true, true, _, _)));
    if let (true, Some(recovery)) = (authorized, authorization.chat_recovery) {
        // Store the lookup context in the same commit as permission to send.
        if !chat_recovery::arm(&mut tx, run, recovery).await? {
            tx.rollback().await?;
            return Ok(None);
        }
    }
    let connector = if authorized && fenced_connector {
        let Some((_, _, _, _, Some(attempt), Some(lease))) = decision else {
            tx.rollback().await?;
            return Ok(None);
        };
        Some(FencedConnectorPermit { attempt, lease })
    } else {
        None
    };
    tx.commit().await?;
    Ok(authorized.then_some(SubmissionPermission { connector }))
}
