use chrono::{DateTime, Utc};
use ids::GatewayRequestId;
use sqlx::{PgConnection, PgExecutor, PgPool, Postgres, Transaction};

use super::{artifacts, connector_completions, RequestScope};

pub struct NewProviderRun<'a> {
    pub request: &'a GatewayRequestId,
    pub binding_digest: &'a str,
    pub upstream_model: &'a str,
    pub payload: &'a [u8],
    pub approved_fallback_targets: Option<&'a serde_json::Value>,
    pub chat_session_digest: Option<&'a str>,
    pub tool_quality_cohort: Option<&'a str>,
}

pub async fn create_provider_run<'e, E: PgExecutor<'e>>(
    exec: E,
    run: NewProviderRun<'_>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "INSERT INTO gateway_provider_runs (request_id, binding_digest, upstream_model, request_payload,
                                            approved_fallback_targets, chat_session_digest, tool_quality_cohort)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
        run.request.as_str(), run.binding_digest, run.upstream_model, run.payload, run.approved_fallback_targets,
        run.chat_session_digest, run.tool_quality_cohort,
    )
    .execute(exec)
    .await?;
    Ok(())
}

/// For a fresh project-key receipt, stage exactly one deferred check only
/// after inserting its provider run. Authorization and debit still happen in
/// the existing commit trigger. A failure rolls back the entire admission.
pub async fn create_provider_run_with_project_credit(
    tx: &mut Transaction<'_, Postgres>,
    run: NewProviderRun<'_>,
    client_ref: Option<&str>,
    source: Option<std::net::IpAddr>,
    deadline: Option<DateTime<Utc>>,
) -> sqlx::Result<()> {
    sqlx::query_scalar!(
        r#"WITH inserted AS (
             INSERT INTO gateway_provider_runs (request_id, binding_digest, upstream_model, request_payload,
                                                approved_fallback_targets, chat_session_digest, tool_quality_cohort)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             RETURNING request_id
           ), staged AS MATERIALIZED (
             SELECT public.gateway_stage_submission_credit(
                 request_id, 'project_key', $8, NULL, $9::text::inet, NULL, $10, false)
             FROM inserted
           )
           SELECT 1 AS "staged!" FROM staged"#,
        run.request.as_str(), run.binding_digest, run.upstream_model, run.payload,
        run.approved_fallback_targets, run.chat_session_digest, run.tool_quality_cohort,
        client_ref, source.map(|ip| ip.to_string()), deadline,
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Clone, Copy)]
pub enum RunOutcome<'a> {
    Completed {
        payload: &'a [u8],
        outputs: i16,
        artifacts: &'a [artifacts::NewArtifact],
    },
    /// Annotations have their own source-bound retention and no chat payload.
    Classified { labels: &'a serde_json::Value },
    /// An accepted provider returned a terminal response that violated the request.
    InvalidCompletion(&'a str),
    Rejected(&'a str),
    Uncertain(&'a str),
}

#[derive(Clone, Copy, Default)]
pub struct UpstreamObservation<'a> {
    pub handle: Option<&'a str>,
    pub model: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub finish_reason: Option<&'a str>,
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
    pub input_image_tokens: Option<i32>,
    pub input_text_tokens: Option<i32>,
    pub reasoning_tokens: Option<i32>,
    pub cached_input_tokens: Option<i32>,
    pub cache_write_input_tokens: Option<i32>,
    pub response_healing: Option<&'a str>,
    pub reported_usd_nanos: Option<i64>,
    pub partial_usage: bool,
    pub tool_quality_outcome: Option<&'a str>,
}

pub async fn finish_provider_run(
    pool: &PgPool,
    request: &str,
    lease: DateTime<Utc>,
    outcome: RunOutcome<'_>,
    observation: UpstreamObservation<'_>,
) -> sqlx::Result<()> {
    if try_finish_completed(pool, request, lease, outcome, observation).await? {
        return Ok(());
    }
    finish_provider_run_transaction(pool, request, lease, outcome, observation).await
}

/// Execute one completion in autocommit mode on a clean checkout. A true
/// result includes a stale lease. Only false permits the transaction fallback.
pub async fn try_finish_completed<'e>(
    exec: impl PgExecutor<'e>,
    request: &str,
    lease: DateTime<Utc>,
    outcome: RunOutcome<'_>,
    observation: UpstreamObservation<'_>,
) -> sqlx::Result<bool> {
    let RunOutcome::Completed { artifacts, .. } = outcome else { return Ok(false) };
    let completion = CompletionWrite::new(outcome, observation);
    if artifacts.is_empty() {
        Ok(completion.write_state(exec, request, lease, true).await?.isolation_supported)
    } else {
        Ok(completion.write_artifacts(exec, request, lease, true).await?.is_some())
    }
}

/// Use the original explicit transaction when the connection default cannot
/// provide READ COMMITTED or additional related writes are required.
pub async fn finish_provider_run_transaction(
    pool: &PgPool,
    request: &str,
    lease: DateTime<Utc>,
    outcome: RunOutcome<'_>,
    observation: UpstreamObservation<'_>,
) -> sqlx::Result<()> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    let outcome = match outcome {
        RunOutcome::Rejected("connector_rejected")
            if connector_completions::lock_request(&mut tx, request).await?
                && connector_completions::received(&mut tx, request).await? =>
        {
            RunOutcome::Uncertain("connector_submission_unconfirmed")
        }
        outcome => outcome,
    };
    finish_provider_run_in(&mut tx, request, lease, outcome, observation).await?;
    tx.commit().await
}

pub(super) async fn finish_provider_run_in(
    conn: &mut PgConnection,
    request: &str,
    lease: DateTime<Utc>,
    outcome: RunOutcome<'_>,
    observation: UpstreamObservation<'_>,
) -> sqlx::Result<bool> {
    let completion = CompletionWrite::new(outcome, observation);
    if !completion.media.is_empty() {
        return Ok(completion.write_artifacts(conn, request, lease, false).await?.unwrap_or(false));
    }
    let row = completion.write_state(&mut *conn, request, lease, false).await?;
    let (Some(account), Some(adapter)) = (row.account, row.adapter) else { return Ok(false) };
    if let Some(labels) = completion.labels {
        super::classifications::save_labels(conn, request, labels).await?;
    }
    if let Some(usage) = completion.usage.as_ref().filter(|_| completion.has_dependent_writes()) {
        sqlx::query!(
            "SELECT public.gateway_record_provider_completion_usage($1, $2, $3, $4)",
            account, request, adapter, usage,
        ).execute(conn).await?;
    }
    Ok(true)
}

struct CompletionWrite<'a> {
    state: &'static str,
    failure_code: Option<&'a str>,
    output: Option<&'a [u8]>,
    media: &'a [artifacts::NewArtifact],
    labels: Option<&'a serde_json::Value>,
    usage: Option<serde_json::Value>,
    observation: UpstreamObservation<'a>,
}

struct CompletionRow {
    isolation_supported: bool,
    account: Option<String>,
    adapter: Option<String>,
}

impl<'a> CompletionWrite<'a> {
    fn new(outcome: RunOutcome<'a>, observation: UpstreamObservation<'a>) -> Self {
        let report_failed_completion = matches!(outcome, RunOutcome::InvalidCompletion(_))
            && (observation.input_tokens.is_some() || observation.output_tokens.is_some()
                || observation.reported_usd_nanos.is_some());
        let labels = match outcome { RunOutcome::Classified { labels } => Some(labels), _ => None };
        let (state, failure_code, output, outputs, media) = match outcome {
            RunOutcome::Completed { payload, outputs, artifacts } => ("succeeded", None, Some(payload), outputs, artifacts),
            RunOutcome::Classified { .. } => ("succeeded", None, None, 1, &[][..]),
            RunOutcome::Rejected(code) | RunOutcome::InvalidCompletion(code) => ("failed", Some(code), None, 0, &[][..]),
            RunOutcome::Uncertain(code) => ("uncertain", Some(code), None, 0, &[][..]),
        };
        let usage = (output.is_some() || labels.is_some() || observation.partial_usage || report_failed_completion)
            .then(|| serde_json::json!({
                "partial": observation.partial_usage,
                "amount_usd_nanos": observation.reported_usd_nanos,
                "output_count": outputs,
                "input_tokens": observation.input_tokens,
                "output_tokens": observation.output_tokens,
                "cached_input_tokens": observation.cached_input_tokens,
                "cache_write_input_tokens": observation.cache_write_input_tokens,
                "reasoning_tokens": observation.reasoning_tokens,
                "input_image_tokens": observation.input_image_tokens,
                "input_text_tokens": observation.input_text_tokens,
            }));
        Self { state, failure_code, output, media, labels, usage, observation }
    }

    fn has_dependent_writes(&self) -> bool {
        self.labels.is_some()
    }

    async fn write_artifacts<'e>(
        &self, exec: impl PgExecutor<'e>, request: &str, lease: DateTime<Utc>, autocommit: bool,
    ) -> sqlx::Result<Option<bool>> {
        use artifacts::ArtifactData;

        // Keep the binary payloads separate from the artifact metadata.
        let mut payloads = Vec::with_capacity(self.media.len());
        let mut metadata = Vec::with_capacity(self.media.len());
        for artifact in self.media {
            let (payload, object_key, bucket_key) = match &artifact.data {
                ArtifactData::Inline(bytes) => (Some(bytes.as_slice()), None, None),
                ArtifactData::File(key) => (None, Some(key.as_str()), None),
                ArtifactData::Bucket(key) => (None, None, Some(key.as_str())),
            };
            payloads.push(payload);
            metadata.push(serde_json::json!({
                "slot": artifact.slot,
                "content_type": artifact.content_type,
                "byte_length": artifact.byte_length,
                "sha256": artifact.sha256,
                "object_key": object_key,
                "bucket_key": bucket_key,
                "image_width": artifact.image_dimensions.map(|(width, _)| width),
                "image_height": artifact.image_dimensions.map(|(_, height)| height),
            }));
        }
        let metadata = serde_json::Value::Array(metadata);
        let observation = self.observation;
        let result = sqlx::query_scalar!(
            r#"SELECT CASE WHEN NOT $13::boolean OR current_setting('transaction_isolation') = 'read committed'
                     THEN public.gateway_finish_provider_artifacts($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
                END AS "finished?""#,
            request, lease, self.output, observation.handle, observation.model, observation.provider,
            observation.finish_reason, observation.response_healing, observation.tool_quality_outcome,
            self.usage.as_ref(), metadata, payloads.as_slice() as _, autocommit,
        ).fetch_one(exec).await;
        match result {
            Err(error) if error.as_database_error().and_then(|error| error.code()).as_deref() == Some("TCA10") =>
                Err(sqlx::Error::RowNotFound),
            result => result,
        }
    }

    async fn write_state<'e>(
        &self, exec: impl PgExecutor<'e>, request: &str, lease: DateTime<Utc>, autocommit: bool,
    ) -> sqlx::Result<CompletionRow> {
        // The pool may default to a stronger isolation level. Leave the lease
        // untouched in that case so the caller can use its READ COMMITTED
        // transaction. Invocations already inside a transaction retain it.
        let inline_usage = self.usage.as_ref().filter(|_| !self.has_dependent_writes());
        let observation = self.observation;
        sqlx::query_as!(
            CompletionRow,
            r#"SELECT mode.isolation_supported AS "isolation_supported!", result.receipt_account AS "account?",
                      result.receipt_adapter AS "adapter?"
               FROM (SELECT NOT $14::boolean OR current_setting('transaction_isolation') = 'read committed'
                     AS isolation_supported) mode
               LEFT JOIN LATERAL public.gateway_finish_provider_state(
                   CASE WHEN mode.isolation_supported THEN $1::text END,
                   $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13
               ) result ON mode.isolation_supported"#,
            request, lease, self.state, self.failure_code, self.output, false,
            observation.handle, observation.model, observation.provider, observation.finish_reason,
            observation.response_healing, observation.tool_quality_outcome, inline_usage, autocommit,
        ).fetch_one(exec).await
    }
}

pub async fn expire_provider_work(tx: &mut Transaction<'_, Postgres>) -> sqlx::Result<()> {
    requeue_unsent_submissions(&mut **tx).await?;
    let expired = sqlx::query_file_scalar!("src/gateway_requests/select_provider_expiries.sql")
        .fetch_all(&mut **tx)
        .await?;
    if expired.is_empty() {
        return Ok(());
    }

    // Recheck deadlines after locking both rows. Requeue only when durable
    // evidence shows the expired claim never reached its send boundary.
    sqlx::query!(
        "WITH current AS MATERIALIZED (
           SELECT r.id, p.accepted_at IS NOT NULL AS acknowledged,
             CASE
               WHEN r.canceled_at IS NOT NULL THEN 'canceled'
               WHEN r.dispatched_at IS NULL THEN 'queue_expired'
               WHEN r.adapter = 'connector_queue' AND r.uncertain_at IS NULL AND r.content_removed_at IS NULL
                 AND p.accepted_at > statement_timestamp() - interval '1 hour' AND p.upstream_handle IS NOT NULL
                 AND p.poll_resumed_at IS NULL AND p.recheck_requested_at IS NULL
                 AND p.poll_after IS NOT NULL AND p.poll_deadline <= statement_timestamp()
                 AND greatest(p.poll_after, p.poll_retry_after, p.lease_until) <= p.poll_deadline - interval '2 minutes'
               THEN 'resume_poll'
               WHEN r.guarded_dispatch_at = r.dispatched_at
                 AND r.uncertain_at IS NULL AND r.content_removed_at IS NULL
                 AND p.accepted_at IS NULL AND p.upstream_handle IS NULL AND p.poll_deadline IS NULL
                 AND p.lease_until <= statement_timestamp() AND p.request_payload IS NOT NULL
                 AND (
                   (r.adapter = 'openai_compatible_chat' AND r.chat_submission_pending
                     AND r.provider_submit_started_at IS NULL
                     AND (r.billable_dispatch_at IS NULL
                          OR (r.billable_dispatch_at < r.dispatched_at
                              AND p.route_retries->-1->>'kind' = 'offer_fallback')))
                   OR (r.adapter = 'connector_queue'
                     AND ((r.connector_submit_started_at IS NULL AND r.billable_dispatch_at IS NULL
                           AND p.route_retries = '[]'::jsonb)
                       OR (r.connector_submit_started_at IS NULL
                           AND p.route_retries->-1->>'kind' = 'offer_fallback')
                       OR (r.connector_submit_started_at < r.dispatched_at AND p.route_retries <> '[]'::jsonb))
                     AND NOT EXISTS (SELECT 1 FROM gateway_connector_completions c
                                     WHERE c.request_id = r.id AND c.received_at IS NOT NULL))
                 )
               THEN CASE WHEN queue.expired THEN 'queue_expired' ELSE 'requeue' END
               ELSE 'uncertain'
             END AS action
           FROM gateway_provider_runs p JOIN gateway_requests r ON r.id = p.request_id
           CROSS JOIN LATERAL (SELECT
               least(r.created_at, r.dispatch_after) <= statement_timestamp() - interval '15 minutes' AS expired
           ) queue
           WHERE r.id = ANY($1::text[]) AND (
             r.canceled_at IS NOT NULL OR (
               num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
               AND (r.uncertain_at IS NULL OR (p.recheck_requested_at IS NOT NULL AND p.poll_deadline IS NOT NULL))
               AND (least(p.poll_deadline, CASE WHEN p.accepted_at IS NULL AND p.chat_recovery_attempt IS NULL
                      AND (p.connector_attempt IS NULL OR p.poll_deadline IS NULL)
                                                THEN p.lease_until END)
                        <= statement_timestamp()
                    OR (r.dispatched_at IS NULL AND p.request_payload IS NOT NULL AND queue.expired))
             )
           )
         ), changed AS (
           UPDATE gateway_requests r SET
               chat_submission_pending = false,
               dispatched_at = CASE WHEN current.action = 'uncertain' THEN r.dispatched_at END,
               failed_at = CASE WHEN current.action = 'queue_expired' THEN clock_timestamp() END,
               uncertain_at = CASE WHEN current.action = 'uncertain' THEN coalesce(r.uncertain_at, clock_timestamp()) END,
               budget_reserved_usd_nanos = CASE
                   WHEN current.action <> 'requeue'
                    AND coalesce(r.quote #> '{input,fallback_offer_ids}' <> '[]'::jsonb, false)
                       THEN r.estimated_usd_nanos ELSE r.budget_reserved_usd_nanos END
           FROM current WHERE r.id = current.id AND current.action IN ('uncertain', 'queue_expired', 'requeue')
           RETURNING r.id
         )
         UPDATE gateway_provider_runs p SET
             request_payload = CASE WHEN current.action = 'requeue' THEN p.request_payload END, lease_until = NULL,
             poll_resumed_at = CASE WHEN current.action = 'resume_poll' THEN statement_timestamp()
                 ELSE p.poll_resumed_at END,
             poll_after = CASE WHEN current.action = 'resume_poll' THEN greatest(p.poll_after, p.poll_retry_after) END,
             poll_deadline = CASE WHEN current.action = 'resume_poll'
                 THEN least(statement_timestamp() + interval '2 minutes', p.accepted_at + interval '1 hour') END,
             poll_retry_after = CASE WHEN current.action = 'resume_poll' OR (
                 current.action = 'uncertain' AND current.acknowledged
                 AND p.recheck_requested_at IS NULL AND p.poll_retry_after > statement_timestamp())
                 THEN p.poll_retry_after END,
             error_code = CASE WHEN current.action IN ('requeue', 'canceled', 'resume_poll') THEN p.error_code
               WHEN current.action = 'queue_expired' THEN 'queued_payload_expired'
               WHEN current.acknowledged THEN 'provider_poll_deadline'
               WHEN p.stream_started_at IS NOT NULL THEN 'provider_stream_interrupted'
               ELSE 'submission_interrupted' END
         FROM current LEFT JOIN changed ON changed.id = current.id
         WHERE p.request_id = current.id AND (
             current.action IN ('canceled', 'resume_poll') OR changed.id IS NOT NULL)",
        &expired,
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn requeue_unsent_submissions(conn: &mut PgConnection) -> sqlx::Result<()> {
    // A committed claim can lose its owner during a writer switch. After
    // eight seconds, release an initial claim that still has pre-send
    // evidence. Holding the request row fences authorization by the previous
    // owner. Authorized, legacy, and expired attempts follow their existing
    // recovery paths. The lease range uses the initial 40-second claim so
    // the lease index can bound the probe.
    sqlx::query!(
        "WITH unsent AS MATERIALIZED (
             SELECT r.id FROM gateway_provider_runs p JOIN gateway_requests r ON r.id = p.request_id
             WHERE p.lease_until > statement_timestamp()
               AND p.lease_until <= statement_timestamp() + interval '32 seconds'
               AND p.request_payload IS NOT NULL AND p.accepted_at IS NULL AND p.upstream_handle IS NULL
               AND p.poll_deadline IS NULL AND p.stream_started_at IS NULL AND p.route_retries = '[]'::jsonb
               AND r.guarded_dispatch_at = r.dispatched_at
               AND (
                 (r.adapter = 'openai_compatible_chat' AND r.chat_submission_pending)
                 OR (r.adapter = 'connector_queue' AND r.connector_submit_started_at IS NULL
                     AND p.connector_attempt IS NULL
                     AND NOT EXISTS (SELECT 1 FROM gateway_connector_completions c
                                     WHERE c.request_id = r.id AND c.received_at IS NOT NULL))
               )
               AND r.dispatched_at <= statement_timestamp() - interval '8 seconds'
               AND r.provider_submit_started_at IS NULL AND r.billable_dispatch_at IS NULL
               AND r.content_removed_at IS NULL
               AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at) = 0
               AND least(r.created_at, r.dispatch_after) > statement_timestamp() - interval '15 minutes'
             ORDER BY p.lease_until, r.id
             LIMIT 32 FOR UPDATE OF r, p SKIP LOCKED
         ), requeued AS (
             UPDATE gateway_requests r SET dispatched_at = NULL, chat_submission_pending = false
             FROM unsent WHERE r.id = unsent.id RETURNING r.id
         )
         UPDATE gateway_provider_runs p SET lease_until = NULL
         FROM requeued WHERE p.request_id = requeued.id",
    ).execute(conn).await?;
    Ok(())
}

pub async fn clear_canceled_provider_work<'e, E: PgExecutor<'e>>(
    exec: E,
    request: &GatewayRequestId,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE gateway_provider_runs SET request_payload = NULL, lease_until = NULL,
             poll_after = NULL, poll_deadline = NULL, poll_retry_after = NULL
         WHERE request_id = $1
           AND num_nonnulls(request_payload, lease_until, poll_after, poll_deadline, poll_retry_after) > 0",
        request.as_str(),
    )
    .execute(exec)
    .await?;
    Ok(())
}

pub struct ProviderResult {
    pub payload: Vec<u8>,
    pub expires_at: DateTime<Utc>,
    pub adapter: String,
}

pub async fn provider_result<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<Option<ProviderResult>> {
    sqlx::query_as!(
        ProviderResult,
        r#"SELECT p.response_payload AS "payload!", p.result_expires_at AS "expires_at!", r.adapter
           FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
           WHERE r.account_id = $1 AND r.project_id = $2 AND ($3::text IS NULL OR r.client_ref = $3)
             AND r.id = $4 AND r.content_removed_at IS NULL
             AND p.result_expires_at > statement_timestamp() AND p.response_payload IS NOT NULL"#,
        scope.account.as_str(), scope.project.as_str(), scope.client_ref, request.as_str(),
    )
    .fetch_optional(exec)
    .await
}

pub async fn provider_result_is_current<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
    expires_at: DateTime<Utc>,
) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (
             SELECT 1 FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
             WHERE r.account_id = $1 AND r.project_id = $2 AND ($3::text IS NULL OR r.client_ref = $3)
               AND r.id = $4 AND r.content_removed_at IS NULL AND p.response_payload IS NOT NULL
               AND p.result_expires_at = $5 AND p.result_expires_at > clock_timestamp()
           ) AS "current!""#,
        scope.account.as_str(), scope.project.as_str(), scope.client_ref, request.as_str(), expires_at,
    )
    .fetch_one(exec)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use artifacts::{ArtifactData, NewArtifact};
    use ids::{AccountId, GatewayProjectId};

    #[tokio::test]
    async fn artifact_completion_requires_current_lease_and_rolls_back_on_a_lost_reservation() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let request = GatewayRequestId::generate();
        let digest = format!("{:0>64}", request.as_str());
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'artifact test', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'artifact test')")
            .bind(project.as_str()).bind(account.as_str()).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest,
                 intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos, dispatched_at)
             VALUES ($1, $2, $3, 'fixture', $4, $4, 'fixture', 'open', 'openai', '{}', 'connector_queue', 0, now())",
        ).bind(request.as_str()).bind(account.as_str()).bind(project.as_str()).bind(&digest)
            .execute(&pool).await.unwrap();
        create_provider_run(&pool, NewProviderRun {
            request: &request, binding_digest: &digest, upstream_model: "fixture", payload: b"fixture",
            approved_fallback_targets: None, chat_session_digest: None, tool_quality_cohort: None,
        }).await.unwrap();
        let id = request.as_str();
        let lease: DateTime<Utc> = sqlx::query_scalar(
            "UPDATE gateway_provider_runs SET lease_until = now() + interval '5 minutes'
             WHERE request_id = $1 RETURNING lease_until",
        ).bind(id).fetch_one(&pool).await.unwrap();
        let key = "a".repeat(32);
        super::super::artifact_objects::reserve(&pool, &request, &key, &format!("s3_{}", "b".repeat(64)))
            .await.unwrap();
        sqlx::query("UPDATE gateway_artifact_objects SET deleting = true WHERE object_key = $1")
            .bind(&key).execute(&pool).await.unwrap();

        let bytes = vec![7; 32];
        let artifacts = [
            NewArtifact {
                slot: 0, content_type: "image/png", byte_length: 4, sha256: "c".repeat(64),
                image_dimensions: Some((32, 32)), data: ArtifactData::Inline(bytes.clone()),
            },
            NewArtifact {
                slot: 1, content_type: "image/png", byte_length: 4, sha256: "d".repeat(64),
                image_dimensions: Some((32, 32)), data: ArtifactData::Bucket(key.clone()),
            },
        ];
        let outcome = RunOutcome::Completed { payload: b"manifest", outputs: 2, artifacts: &artifacts };
        let observation = UpstreamObservation { input_tokens: Some(12), reported_usd_nanos: Some(50), ..Default::default() };
        finish_provider_run(&pool, id, lease - chrono::Duration::seconds(1), outcome, observation).await.unwrap();
        assert!(matches!(finish_provider_run(&pool, id, lease, outcome, observation).await, Err(sqlx::Error::RowNotFound)));
        let before: (bool, bool, bool, bool) = sqlx::query_as(
            "SELECT r.succeeded_at IS NULL, p.lease_until = $2,
                 NOT EXISTS (SELECT 1 FROM gateway_artifacts WHERE request_id = $1),
                 NOT EXISTS (SELECT 1 FROM gateway_usage_observations WHERE request_id = $1)
             FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id WHERE r.id = $1",
        ).bind(id).bind(lease).fetch_one(&pool).await.unwrap();
        assert_eq!(before, (true, true, true, true));

        sqlx::query("UPDATE gateway_artifact_objects SET deleting = false WHERE object_key = $1")
            .bind(&key).execute(&pool).await.unwrap();
        tokio::try_join!(
            finish_provider_run(&pool, id, lease, outcome, observation),
            finish_provider_run(&pool, id, lease, outcome, observation),
        ).unwrap();
        let stored: Vec<(i16, Option<Vec<u8>>, Option<String>, bool)> = sqlx::query_as(
            "SELECT a.slot, a.payload, a.bucket_key, a.expires_at = p.result_expires_at
             FROM gateway_artifacts a JOIN gateway_provider_runs p USING (request_id)
             WHERE a.request_id = $1 ORDER BY a.slot",
        ).bind(id).fetch_all(&pool).await.unwrap();
        assert_eq!(stored, vec![(0, Some(bytes), None, true), (1, None, Some(key.clone()), true)]);
        let published: bool = sqlx::query_scalar(
            "SELECT cleanup_at IS NULL AND NOT deleting FROM gateway_artifact_objects WHERE object_key = $1",
        ).bind(key).fetch_one(&pool).await.unwrap();
        assert!(published);
        let usage: Vec<(i16, i32, i64)> = sqlx::query_as(
            "SELECT output_count, input_tokens, amount_usd_nanos FROM gateway_usage_observations
             WHERE request_id = $1 AND source = 'connector_result'",
        ).bind(id).fetch_all(&pool).await.unwrap();
        assert_eq!(usage, vec![(2, 12, 50)]);
    }
}

#[cfg(test)]
mod project_credit_tests {
    use super::*;
    use ids::{AccountId, GatewayPrincipalId, GatewayProjectId, GatewayProjectKeyId};

    #[tokio::test]
    async fn provider_run_and_receipt_share_the_commit_authority_check() {
        check_commit(false).await;
        check_commit(true).await;
    }

    async fn check_commit(joint: bool) {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let principal = GatewayPrincipalId::generate();
        let key = GatewayProjectKeyId::generate();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'joint write', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'joint write')",
        )
        .bind(project.as_str())
        .bind(account.as_str())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO gateway_service_principals (id, account_id, project_id, name, scopes, client_ref)
                     VALUES ($1, $2, $3, 'fixture', ARRAY['requests:submit'], 'alpha')")
            .bind(principal.as_str()).bind(account.as_str()).bind(project.as_str()).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO gateway_project_keys (id, account_id, project_id, principal_id, key_prefix, key_hash, expires_at)
                     VALUES ($1, $2, $3, $4, 'fixture', $5, now() + interval '1 hour')")
            .bind(key.as_str()).bind(account.as_str()).bind(project.as_str()).bind(principal.as_str())
            .bind(format!("{:0>64}", key.as_str())).execute(&pool).await.unwrap();
        for (case, expected) in [
            ("active", None),
            ("wrong-client", Some("TCA02")),
            ("expired-quote", Some("TCA05")),
            ("revoked-before-commit", Some("TCA02")),
        ] {
            let id = GatewayRequestId::generate();
            let digest = format!("{:0>64}", id.as_str());
            let mut tx = pool.begin().await.unwrap();
            if !joint {
                sqlx::query(
                "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, client_ref, admitting_key_id,
                       idempotency_digest, intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
                 VALUES ($1,$2,$3,$4,'alpha',$5,$6,$6,'fixture','fixture','openai','{}','openai_compatible_chat',0)"
            ).bind(id.as_str()).bind(account.as_str()).bind(project.as_str()).bind(principal.as_str())
                .bind(key.as_str()).bind(&digest).execute(&mut *tx).await.unwrap();
            }
            let run = NewProviderRun {
                request: &id,
                binding_digest: &digest,
                upstream_model: "fixture",
                payload: b"synthetic",
                approved_fallback_targets: None,
                chat_session_digest: None,
                tool_quality_cohort: None,
            };
            let client = if case == "wrong-client" {
                "beta"
            } else {
                "alpha"
            };
            let deadline =
                (case == "expired-quote").then(|| Utc::now() - chrono::Duration::seconds(30));
            if joint {
                use crate::gateway_requests::{
                    AdmissionKey, NewGatewayRequest, RequestCorrelation, RequestScope,
                    insert_project_submission,
                };
                let quote = serde_json::json!({});
                let duplicate = GatewayRequestId::generate();
                let make_receipt = |request| NewGatewayRequest {
                    id: request,
                    key: AdmissionKey {
                        scope: RequestScope {
                            account: &account,
                            project: &project,
                            client_ref: Some(client),
                        },
                        actor_id: principal.as_str(),
                        idempotency_digest: &digest,
                    },
                    client_ref: Some("alpha"),
                    admitting_key_id: Some(key.as_str()),
                    intent_digest: &digest,
                    model: "fixture",
                    offer_id: "fixture",
                    provider: "openai",
                    quote: &quote,
                    adapter: "openai_compatible_chat",
                    estimated_usd_nanos: 0,
                    budget_reserved_usd_nanos: 0,
                    app_ref: None,
                    webhook_subscription: None,
                    mock_latency_ms: None,
                    workflow_budget_month_start: None,
                    workflow_app_id: None,
                    client_budget: None,
                    credential: None,
                    routing_decision_us: None,
                    chat_session_group_id: None,
                    correlation: RequestCorrelation {
                        trace_id: "11111111111111111111111111111111",
                        admission_span_id: "2222222222222222",
                        caller: None,
                    },
                };
                let duplicate_run = NewProviderRun {
                    request: &duplicate,
                    ..run
                };
                assert!(
                    insert_project_submission(&mut tx, make_receipt(&id), run, None, deadline)
                        .await
                        .unwrap()
                );
                // A conflict must bypass both the provider INSERT and the
                // single-use staging function, even inside this transaction.
                assert!(
                    !insert_project_submission(
                        &mut tx,
                        make_receipt(&duplicate),
                        duplicate_run,
                        None,
                        deadline
                    )
                    .await
                    .unwrap()
                );
                let extra: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT FROM gateway_requests WHERE id=$1)
                         OR EXISTS (SELECT FROM gateway_provider_runs WHERE request_id=$1)
                         OR EXISTS (SELECT FROM gateway_submission_commit_checks WHERE receipt_id=$1)",
                ).bind(duplicate.as_str()).fetch_one(&mut *tx).await.unwrap();
                assert!(!extra);
            } else {
                create_provider_run_with_project_credit(&mut tx, run, Some(client), None, deadline)
                    .await
                    .unwrap();
            }

            let staged: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM gateway_submission_commit_checks WHERE receipt_id=$1)",
            )
            .bind(id.as_str())
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            assert!(staged);
            if case == "revoked-before-commit" {
                sqlx::query("UPDATE gateway_project_keys SET revoked_at=now() WHERE id=$1")
                    .bind(key.as_str())
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            match expected {
                Some(code) => {
                    let error = tx.commit().await.unwrap_err();
                    assert_eq!(
                        error.as_database_error().unwrap().code().as_deref(),
                        Some(code),
                        "{case}"
                    );
                }
                None => tx.commit().await.unwrap(),
            }
            let state: (bool, bool, bool) = sqlx::query_as(
                "SELECT EXISTS (SELECT FROM gateway_requests WHERE id=$1),
                        EXISTS (SELECT FROM gateway_provider_runs WHERE request_id=$1),
                        EXISTS (SELECT FROM gateway_submission_commit_checks WHERE receipt_id=$1)",
            )
            .bind(id.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                state,
                (expected.is_none(), expected.is_none(), false),
                "{case}"
            );
        }
    }
}
