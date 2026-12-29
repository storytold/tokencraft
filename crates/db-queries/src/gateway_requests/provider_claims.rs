use chrono::{DateTime, Utc};
use ids::{AccountId, GatewayProjectId};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use super::queue_turns::QueueLane;

pub const MAX_PROVIDER_SUBMISSION_CLAIM: usize = 6;
pub const MAX_CHAT_SUBMISSION_CLAIM: usize = 12;
pub const MAX_CONNECTOR_SUBMISSION_CLAIM: usize = 12;

pub struct ClaimedProviderRun {
    pub request_id: String,
    pub trace_id: Option<String>,
    pub admission_span_id: Option<String>,
    pub account_id: AccountId,
    pub project_id: GatewayProjectId,
    pub client_ref: Option<String>,
    pub actor_id: String,
    pub admitting_key_id: Option<String>,
    pub model: String,
    pub provider: String,
    pub offer_id: String,
    pub service_tier: Option<String>,
    pub reasoning_effort: Option<String>,
    pub reasoning_max_tokens: Option<String>,
    pub chat_workload: Option<serde_json::Value>,
    pub effective_cost_max_estimate_usd_nanos: Option<i64>,
    pub zero_rated: bool,
    pub auto_code_max_estimate_usd_nanos: Option<i64>,
    pub auto_code_coding_benchmark: Option<serde_json::Value>,
    pub provider_batch_max_estimate_usd_nanos: Option<i64>,
    pub data_requirements: Option<serde_json::Value>,
    pub adapter: String,
    pub binding_digest: String,
    pub upstream_model: String,
    pub request_payload: Vec<u8>,
    pub lease: DateTime<Utc>,
    pub credential_version: Option<i32>,
    pub fallback_requested: bool,
    /// A hint for policy evaluation only. Both revisions are checked again at send.
    pub no_routing_policy_at_claim: bool,
    claim_position: i64,
}

#[derive(Clone, Copy)]
pub struct SubmitBindings<'a> {
    pub local_chat: &'a [String],
    pub connectors: &'a [String],
    pub connector_recovery: &'a [String],
}

pub async fn claim_provider_run(
    pool: &PgPool,
    bindings: SubmitBindings<'_>,
    accepts_work: impl Fn() -> bool,
) -> sqlx::Result<Option<ClaimedProviderRun>> {
    Ok(claim_provider_runs(pool, bindings, 1, accepts_work).await?.pop())
}

pub async fn claim_provider_runs(
    pool: &PgPool,
    bindings: SubmitBindings<'_>,
    limit: usize,
    accepts_work: impl Fn() -> bool,
) -> sqlx::Result<Vec<ClaimedProviderRun>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    claim_provider_runs_on(pool.acquire().await?, bindings, limit, accepts_work).await
}

/// Reuse a worker checkout after an empty recovery probe. Take ownership of
/// the pooled connection so a caller cannot supply an open SQLx transaction.
pub async fn claim_provider_runs_on(
    connection: sqlx::pool::PoolConnection<Postgres>,
    bindings: SubmitBindings<'_>,
    limit: usize,
    accepts_work: impl Fn() -> bool,
) -> sqlx::Result<Vec<ClaimedProviderRun>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let (runs, _) = claim_provider_runs_sized_on(connection, bindings, || limit, accepts_work).await?;
    Ok(runs)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SubmissionClaimTiming {
    pub begin: std::time::Duration,
    pub select: std::time::Duration,
    /// Includes rollback on shutdown, or commit and ordering of the claimed rows.
    pub finish: std::time::Duration,
}

/// Sample available slots exactly once after BEGIN, just before selecting the
/// batch. Sizing is synchronous. Never wait for free slots inside a transaction.
pub async fn claim_provider_runs_sized_on(
    connection: sqlx::pool::PoolConnection<Postgres>,
    bindings: SubmitBindings<'_>,
    freeze: impl FnOnce() -> usize,
    accepts_work: impl FnOnce() -> bool,
) -> sqlx::Result<(Vec<ClaimedProviderRun>, SubmissionClaimTiming)> {
    claim_provider_runs_with_return(connection, bindings, freeze, accepts_work, drop).await
}

/// The optional next claim must start its own transaction. Transfer ownership
/// only after PostgreSQL confirms a nonempty commit. Shutdown, rollback, empty
/// results, errors and cancelled futures all use normal pool cleanup instead.
pub async fn claim_provider_runs_with_return(
    connection: sqlx::pool::PoolConnection<Postgres>,
    bindings: SubmitBindings<'_>,
    freeze: impl FnOnce() -> usize,
    accepts_work: impl FnOnce() -> bool,
    after_commit: impl FnOnce(sqlx::pool::PoolConnection<Postgres>),
) -> sqlx::Result<(Vec<ClaimedProviderRun>, SubmissionClaimTiming)> {
    claim_provider_runs_observed(connection, bindings, freeze, |_| {}, accepts_work, after_commit).await
}

/// Report the selected count before commit so the worker may return only
/// unused capacity. The callback is synchronous. It receives neither a lease
/// nor any row. Only the returned, committed batch can authorize dispatch.
pub async fn claim_provider_runs_observed(
    mut connection: sqlx::pool::PoolConnection<Postgres>,
    bindings: SubmitBindings<'_>,
    freeze: impl FnOnce() -> usize,
    selected: impl FnOnce(usize),
    accepts_work: impl FnOnce() -> bool,
    after_commit: impl FnOnce(sqlx::pool::PoolConnection<Postgres>),
) -> sqlx::Result<(Vec<ClaimedProviderRun>, SubmissionClaimTiming)> {
    use sqlx::Connection;
    use std::time::Instant;

    let max_batch = match (bindings.local_chat.is_empty(), bindings.connectors.is_empty()) {
        (false, true) => MAX_CHAT_SUBMISSION_CLAIM,
        (true, false) => MAX_CONNECTOR_SUBMISSION_CLAIM,
        _ => MAX_PROVIDER_SUBMISSION_CLAIM,
    };
    let started = Instant::now();
    let mut tx = connection.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    let begin = started.elapsed();
    let limit = freeze().min(max_batch) as i64;
    if limit == 0 {
        let closing = Instant::now();
        tx.rollback().await?;
        return Ok((Vec::new(), SubmissionClaimTiming {
            begin, finish: closing.elapsed(), ..Default::default()
        }));
    }
    let selecting = Instant::now();
    let runs = select_claim_batch(&mut tx, bindings, limit).await?;
    let select = selecting.elapsed();
    let closing = Instant::now();
    selected(runs.len());
    let runs = commit_claim(tx, runs, accepts_work).await?;
    let finish = closing.elapsed();
    if !runs.is_empty() {
        after_commit(connection);
    }
    Ok((runs, SubmissionClaimTiming { begin, select, finish }))
}

async fn select_claim_batch(
    conn: &mut PgConnection,
    bindings: SubmitBindings<'_>,
    limit: i64,
) -> sqlx::Result<Vec<ClaimedProviderRun>> {
    // Single-adapter batches can overlap. Legacy chat workers still take
    // their adapter lock exclusively. Dispatch controls use the outer barrier.
    sqlx::query_as!(
        ClaimedProviderRun,
        r#"WITH acquired AS MATERIALIZED (
               SELECT set_config('tokencraft.queue_claim_lane', CASE
                   WHEN cardinality($1::text[]) > 0 AND cardinality($2::text[]) > 0 THEN
                       CASE WHEN pg_try_advisory_xact_lock(hashtext('gateway_queue_claim'), hashtext($5))
                           THEN $5 ELSE '' END
                   WHEN pg_try_advisory_xact_lock_shared(hashtext('gateway_queue_claim'), hashtext($5)) THEN
                       CASE WHEN pg_try_advisory_xact_lock_shared(hashtext('gateway_provider_submission_adapter'),
                           hashtext(CASE WHEN cardinality($1::text[]) > 0 THEN 'chat' ELSE 'connector' END))
                           THEN $5 ELSE '' END
                   ELSE '' END, true) AS lane
           )
           SELECT claim_request_id AS "request_id!", claim_adapter AS "adapter!",
                  claim_binding_digest AS "binding_digest!", claim_upstream_model AS "upstream_model!",
                  claim_account_id AS "account_id!: AccountId", claim_project_id AS "project_id!: GatewayProjectId",
                  claim_client_ref AS "client_ref?", claim_provider AS "provider!",
                  claim_actor_id AS "actor_id!", claim_model AS "model!",
                  claim_admitting_key_id AS "admitting_key_id?", claim_offer_id AS "offer_id!",
                  claim_service_tier AS "service_tier?", claim_reasoning_effort AS "reasoning_effort?",
                  claim_reasoning_max_tokens AS "reasoning_max_tokens?", claim_chat_workload AS "chat_workload?",
                  claim_effective_cost_max_estimate_usd_nanos AS "effective_cost_max_estimate_usd_nanos?", claim_zero_rated AS "zero_rated!",
                  claim_auto_code_max_estimate_usd_nanos AS "auto_code_max_estimate_usd_nanos?", claim_auto_code_coding_benchmark AS "auto_code_coding_benchmark?",
                  claim_provider_batch_max_estimate_usd_nanos AS "provider_batch_max_estimate_usd_nanos?", claim_data_requirements AS "data_requirements?",
                  claim_trace_id AS "trace_id?", claim_admission_span_id AS "admission_span_id?",
                  claim_request_payload AS "request_payload!", claim_lease AS "lease!",
                  claim_fallback_requested AS "fallback_requested!", claim_credential_version AS "credential_version?",
                  (NOT EXISTS (
                       SELECT 1 FROM gateway_routing_policies org
                       WHERE org.account_id = claim_account_id AND org.project_id IS NULL
                   ) AND NOT EXISTS (
                       SELECT 1 FROM gateway_routing_policies project
                       WHERE project.account_id = claim_account_id AND project.project_id = claim_project_id
                   )) AS "no_routing_policy_at_claim!",
                  claim_claim_position AS "claim_position!"
           FROM acquired
           CROSS JOIN LATERAL public.gateway_claim_provider_batch($1, $2, $3,
               CASE WHEN acquired.lane = $5 THEN $4::bigint ELSE 0 END)
           WHERE acquired.lane = $5"#,
        bindings.local_chat, bindings.connectors, bindings.connector_recovery, limit, QueueLane::ProviderSubmit.key(),
    ).fetch_all(conn).await
}

async fn commit_claim(
    tx: Transaction<'_, Postgres>,
    mut runs: Vec<ClaimedProviderRun>,
    accepts_work: impl FnOnce() -> bool,
) -> sqlx::Result<Vec<ClaimedProviderRun>> {
    // The worker may have begun draining while PostgreSQL selected the batch.
    if !runs.is_empty() && !accepts_work() {
        tx.rollback().await?;
        return Ok(Vec::new());
    }
    tx.commit().await?;
    runs.sort_unstable_by_key(|run| run.claim_position);
    Ok(runs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway_dispatch_controls::{self, OfferHold};
    use crate::gateway_requests::{begin_provider_submission, chat_recovery, DispatchAuthorization};
    use crate::gateway_requests::provider_runs::{NewProviderRun, create_provider_run};
    use chrono::Duration;
    use ids::GatewayRequestId;

    async fn enqueue(
        pool: &PgPool, account: &AccountId, project: &GatewayProjectId, binding: &str, offer: &str, adapter: &str,
    ) -> GatewayRequestId {
        let request = GatewayRequestId::generate();
        let idempotency = format!("{:0>64}", request.as_str());
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_requests (id, account_id, project_id, actor_id,
                 idempotency_digest, intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
             VALUES ($1, $2, $3, 'fixture', $4, $4, 'fixture', $5, 'openai', '{}', $6, 0)",
        )
        .bind(request.as_str()).bind(account.as_str()).bind(project.as_str())
        .bind(idempotency).bind(offer).bind(adapter).execute(&mut *tx).await.unwrap();
        create_provider_run(&mut *tx, NewProviderRun {
            request: &request, binding_digest: binding, upstream_model: "fixture", payload: b"fixture",
            approved_fallback_targets: None, chat_session_digest: None, tool_quality_cohort: None,
        }).await.unwrap();
        tx.commit().await.unwrap();
        request
    }

    async fn projects(pool: &PgPool) -> (AccountId, GatewayProjectId, GatewayProjectId) {
        let account = AccountId::generate();
        let [first, second] = std::array::from_fn(|_| GatewayProjectId::generate());
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'claim fixture', 'active')")
            .bind(account.as_str()).execute(pool).await.unwrap();
        for project in [&first, &second] {
            sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'claim fixture')")
                .bind(project.as_str()).bind(account.as_str()).execute(pool).await.unwrap();
        }
        (account, first, second)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Mutation { Acknowledge, Record, Renew, Defer }

    async fn queue_mutation(pool: &PgPool, action: Mutation, expired: bool, poll_expired: bool) -> bool {
        use crate::gateway_requests::queued_runs::{self, ClaimedQueuePoll, PollRetry, ProviderCharge};
        let (account, project, _) = projects(pool).await;
        let binding = format!("{:0>64}", account.as_str());
        let id = enqueue(pool, &account, &project, &binding, "open", "connector_queue").await;
        let request = id.as_str().to_owned();
        let lease = sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
            "UPDATE gateway_provider_runs SET
                 lease_until = clock_timestamp() + $2::int * interval '1 second',
                 upstream_handle = CASE WHEN $3 THEN request_id END,
                 accepted_at = CASE WHEN $3 THEN clock_timestamp() END,
                 poll_deadline = clock_timestamp() + $5::int * interval '1 second',
                 result_observed_at = CASE WHEN $4 THEN clock_timestamp() END
             WHERE request_id = $1 RETURNING lease_until",
        ).bind(&request).bind(if expired { 1 } else { 60 })
            .bind(action != Mutation::Acknowledge).bind(action == Mutation::Renew)
            .bind(if poll_expired { 1 } else { 120 })
            .fetch_one(pool).await.unwrap();
        let expires = sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
            "SELECT least(lease_until, poll_deadline) FROM gateway_provider_runs WHERE request_id = $1",
        ).bind(&request).fetch_one(pool).await.unwrap();
        let mut blocker = pool.begin().await.unwrap();
        let owner = sqlx::query_scalar::<_, i32>(
            "SELECT pg_backend_pid() FROM gateway_provider_runs WHERE request_id = $1 FOR UPDATE",
        ).bind(&request).fetch_one(&mut *blocker).await.unwrap();
        let client = pool.clone();
        let task = ClaimedQueuePoll {
            request_id: request.clone(), trace_id: None, admission_span_id: None,
            adapter: "connector_queue".into(), binding_digest: binding, upstream_model: "fixture".into(),
            handle: request.clone(), expected_outputs: 1, duration_seconds: None, image_width: None,
            image_height: None, image_background: None, image_format: None, image_animation: None,
            workload: None, applied_aspect_ratio: None, lease, credential_version: None,
            result_observed: false, charge_recorded: false,
        };
        let job = tokio::spawn(async move {
            match action {
                Mutation::Acknowledge => queued_runs::acknowledge_queue(
                    &client, &task.request_id, lease, &task.handle, &task.adapter,
                ).await.unwrap(),
                Mutation::Record => {
                    let charge = ProviderCharge { unit: "image".into(), quantity: "1".into() };
                    queued_runs::record_result_observed(&client, &task, Some(&charge)).await.unwrap();
                }
                Mutation::Renew => {
                    queued_runs::renew_publication(&client, &task.request_id, lease).await.unwrap();
                }
                Mutation::Defer => queued_runs::defer_queue_poll(
                    &client, &task, PollRetry::RetryAfter(500),
                ).await.unwrap(),
            }
        });
        // Prove that the query reached the lock before expiry. No competing row update
        // should force PostgreSQL to re-evaluate a guard that ran before the lock.
        let start = std::time::Instant::now();
        loop {
            assert!(start.elapsed().as_secs() < 5, "missing lock wait for {action:?}");
            let (live, waiting) = sqlx::query_as::<_, (bool, bool)>(
                "SELECT clock_timestamp() < $1,
                    EXISTS (SELECT 1 FROM pg_stat_activity WHERE $2 = ANY(pg_blocking_pids(pid)))",
            ).bind(expires).bind(owner).fetch_one(pool).await.unwrap();
            assert!(live && !job.is_finished(), "{action:?} did not block on the provider row");
            if waiting { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        if expired || poll_expired {
            sqlx::query("SELECT pg_sleep(greatest(0, extract(epoch FROM $1::timestamptz - clock_timestamp())))")
                .bind(expires).execute(pool).await.unwrap();
            assert!(sqlx::query_scalar::<_, bool>("SELECT clock_timestamp() >= $1")
                .bind(expires).fetch_one(pool).await.unwrap());
        }
        blocker.commit().await.unwrap();
        job.await.unwrap();
        let (accepted, recorded, renewed, deferred, charges) = sqlx::query_as::<_, (bool, bool, bool, bool, i64)>(
            "SELECT accepted_at IS NOT NULL, result_observed_at IS NOT NULL,
                    lease_until IS DISTINCT FROM $2, poll_retry_after IS NOT NULL,
                    (SELECT count(*) FROM gateway_usage_observations
                     WHERE request_id = $1 AND source = 'connector_charge')
             FROM gateway_provider_runs WHERE request_id = $1",
        ).bind(&request).bind(lease).fetch_one(pool).await.unwrap();
        match action {
            Mutation::Acknowledge => accepted,
            Mutation::Record => { assert_eq!(charges, i64::from(recorded)); recorded }
            Mutation::Renew => renewed,
            Mutation::Defer => { assert_eq!(deferred, renewed); deferred }
        }
    }

    #[tokio::test]
    async fn queue_operations_check_the_lease_after_waiting_for_the_run_lock() {
        use Mutation::*;
        let pool = db::test_fixtures::create_test_pool().await;
        let mut stale = Vec::new();
        for action in [Acknowledge, Record, Renew, Defer] {
            assert!(queue_mutation(&pool, action, false, false).await, "current lease rejected for {action:?}");
            if queue_mutation(&pool, action, true, false).await { stale.push(action); }
        }
        assert!(stale.is_empty(), "expired workers changed state for {stale:?}");
    }

    #[tokio::test]
    async fn poll_deadline_is_rechecked_even_if_the_lease_is_current() {
        let pool = db::test_fixtures::create_test_pool().await;
        for action in [Mutation::Record, Mutation::Renew, Mutation::Defer] {
            assert!(!queue_mutation(&pool, action, false, true).await, "{action:?} ignored poll expiry");
        }
    }

    #[tokio::test]
    async fn poll_batch_includes_project_beyond_a_thousand_earlier_due_handles() {
        use crate::gateway_requests::queued_runs::{claim_queue_polls, PollBindings};

        let pool = db::test_fixtures::create_test_pool().await;
        let (account, hot, peer) = projects(&pool).await;
        let bindings = [format!("{:0>64}", account.as_str())];
        let hot_ids: Vec<_> = (0..1024).map(|_| GatewayRequestId::generate().to_string()).collect();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_requests (id, account_id, project_id, actor_id,
                 idempotency_digest, intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
             SELECT id, $2, $3, 'fixture', lpad(id, 64, '0'), lpad(id, 64, '0'),
                    'fixture', 'open', 'openai', '{}', 'connector_queue', 0
             FROM unnest($1::text[]) AS ids(id)",
        ).bind(&hot_ids).bind(account.as_str()).bind(hot.as_str()).execute(&mut *tx).await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_provider_runs (request_id, binding_digest, upstream_model,
                 upstream_handle, accepted_at, poll_after, poll_deadline)
             SELECT id, $2, 'fixture', id, now() - interval '2 minutes',
                    now() - interval '2 minutes', now() + interval '15 minutes'
             FROM unnest($1::text[]) AS ids(id)",
        ).bind(&hot_ids).bind(&bindings[0]).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let later = enqueue(&pool, &account, &peer, &bindings[0], "open", "connector_queue").await;
        sqlx::query(
            "UPDATE gateway_provider_runs SET upstream_handle = request_id, request_payload = NULL,
                 accepted_at = now() - interval '1 minute', poll_after = now() - interval '1 minute',
                 poll_deadline = now() + interval '15 minutes' WHERE request_id = $1",
        ).bind(later.as_str()).execute(&pool).await.unwrap();
        let batch = claim_queue_polls(&pool, PollBindings { connectors: &bindings }, 2).await.unwrap();
        assert_eq!(batch.len(), 2);
        assert!(hot_ids.contains(&batch[0].request_id));
        assert_eq!(batch[1].request_id, later.as_str());
    }

    #[tokio::test]
    async fn poll_batch_keeps_project_turns_and_only_locks_claimed_runs() {
        use crate::gateway_requests::queued_runs::{claim_queue_polls, PollBindings};

        let pool = db::test_fixtures::create_test_pool().await;
        let (account, hot, peer) = projects(&pool).await;
        let bindings = [format!("{:0>64}", account.as_str())];
        let other_binding = format!("{:0>64}", peer.as_str());
        let mut requests = Vec::new();
        for (project, digest) in [
            (&hot, &bindings[0]), (&hot, &bindings[0]), (&hot, &bindings[0]),
            (&hot, &bindings[0]), (&peer, &bindings[0]), (&peer, &bindings[0]),
            (&peer, &other_binding), (&hot, &bindings[0]),
        ] {
            requests.push(enqueue(&pool, &account, project, digest, "open", "connector_queue").await);
        }
        let ids: Vec<_> = requests.iter().map(|id| id.as_str().to_owned()).collect();
        sqlx::query(
            "UPDATE gateway_provider_runs SET upstream_handle = request_id, request_payload = NULL,
                 accepted_at = statement_timestamp() - interval '1 minute',
                 poll_after = statement_timestamp() - interval '1 minute',
                 poll_deadline = statement_timestamp() + interval '15 minutes',
                 poll_retry_after = CASE WHEN request_id = $2 THEN statement_timestamp() + interval '1 minute' END
             WHERE request_id = ANY($1)",
        ).bind(&ids).bind(&ids[7]).execute(&pool).await.unwrap();

        let mut row_lock = pool.begin().await.unwrap();
        sqlx::query("SELECT request_id FROM gateway_provider_runs WHERE request_id = $1 FOR UPDATE")
            .bind(&ids[0]).execute(&mut *row_lock).await.unwrap();
        let mut batch = pool.begin().await.unwrap();
        let first: Vec<String> = sqlx::query_scalar(
            "SELECT result_request_id FROM public.gateway_claim_provider_polls($1, $2)",
        ).bind(&bindings).bind(2_i64).fetch_all(&mut *batch).await.unwrap();
        assert_eq!(first, [ids[4].as_str(), ids[1].as_str()]);
        // The legacy claim still uses an exclusive lock on the poll lane.
        let legacy: Option<String> = sqlx::query_scalar(
            "SELECT result_request_id FROM public.gateway_claim_provider_poll_batch($1, 4)",
        ).bind(&bindings).fetch_optional(&pool).await.unwrap();
        assert!(legacy.is_none());
        // A second worker can lease other rows in the same projects before the first commits.
        let second = tokio::time::timeout(std::time::Duration::from_secs(2),
            claim_queue_polls(&pool, PollBindings { connectors: &bindings }, 2))
            .await.unwrap().unwrap();
        let parallel: Vec<_> = second.iter().map(|run| run.request_id.as_str()).collect();
        assert_eq!(parallel, [ids[5].as_str(), ids[2].as_str()]);
        assert!(second.iter().all(|run| run.lease > Utc::now() && run.handle == run.request_id));
        // A provider callback can still lock another due run while the first claim is open.
        sqlx::query("SELECT request_id FROM gateway_provider_runs WHERE request_id = $1 FOR UPDATE NOWAIT")
            .bind(&ids[3]).execute(&mut *row_lock).await.unwrap();
        batch.commit().await.unwrap();
        row_lock.rollback().await.unwrap();

        let mut legacy = pool.begin().await.unwrap();
        let fenced: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_xact_lock(hashtext('gateway_queue_claim'), hashtext('provider_poll'))",
        ).fetch_one(&mut *legacy).await.unwrap();
        assert!(fenced);
        assert!(claim_queue_polls(&pool, PollBindings { connectors: &bindings }, 8).await.unwrap().is_empty());
        legacy.rollback().await.unwrap();
        let next = claim_queue_polls(&pool, PollBindings { connectors: &bindings }, usize::MAX).await.unwrap();
        let claimed: Vec<_> = next.iter().map(|run| run.request_id.as_str()).collect();
        assert_eq!(claimed, [ids[0].as_str(), ids[3].as_str()]);
        assert!(next.iter().all(|run| run.lease > Utc::now() && run.handle == run.request_id));
        assert!(claim_queue_polls(&pool, PollBindings { connectors: &bindings }, 4).await.unwrap().is_empty());
    }

    fn chat_authorization(attempt: &str) -> DispatchAuthorization<'_> {
        DispatchAuthorization {
            organization: 0, project: 0, alternate_estimated_usd_nanos: None, credential_model: None,
            chat_recovery: Some(chat_recovery::Arm {
                attempt, parameters: b"parameters", window_seconds: chat_recovery::DEFAULT_WINDOW_SECONDS,
            }),
        }
    }

    #[tokio::test]
    async fn claim_policy_hint_is_scoped_to_the_claimed_account_and_project() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, sibling) = projects(&pool).await;
        let (other, peer, _) = projects(&pool).await;
        let binding = [format!("{:0>64}", account.as_str())];
        let bindings = SubmitBindings { local_chat: &binding, connectors: &[], connector_recovery: &[] };
        sqlx::query(
            "INSERT INTO gateway_routing_policies (account_id, project_id, revision, policy, created_by)
             VALUES ($1, $2, 1, '{}', 'fixture'), ($3, NULL, 1, '{}', 'fixture')",
        ).bind(account.as_str()).bind(project.as_str()).bind(other.as_str()).execute(&pool).await.unwrap();
        for (owner, id) in [(&account, &project), (&account, &sibling), (&other, &peer)] {
            enqueue(&pool, owner, id, &binding[0], "open", "openai_compatible_chat").await;
        }
        let claimed = claim_provider_runs(&pool, bindings, 3, || true).await.unwrap();
        assert_eq!(claimed.len(), 3);
        for run in claimed {
            let current = crate::gateway_routing_policies::current(
                &pool, &run.account_id, Some(&run.project_id),
            ).await.unwrap();
            assert_eq!(run.no_routing_policy_at_claim, current.is_empty());
            assert_eq!(run.no_routing_policy_at_claim, run.project_id == sibling);
        }
    }

    #[tokio::test]
    async fn permit_checkouts_reject_outer_transactions_and_only_release_committed_decisions() {
        use super::super::{begin_provider_submission_with, begin_fenced_connector_submission_with};
        use sqlx::Connection;

        let pool = db::test_fixtures::create_test_pool().await;
        for chat in [true, false] {
            let (account, project, _) = projects(&pool).await;
            let binding = [format!("{:0>64}", account.as_str())];
            let (adapter, bindings) = if chat {
                ("openai_compatible_chat", SubmitBindings {
                    local_chat: &binding, connectors: &[], connector_recovery: &[],
                })
            } else {
                ("connector_queue", SubmitBindings {
                    local_chat: &[], connectors: &binding, connector_recovery: &binding,
                })
            };
            let id = enqueue(&pool, &account, &project, &binding[0], "open", adapter).await;
            let run = claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap();
            assert_eq!(run.request_id, id.as_str());
            let attempt = "b".repeat(32);
            let mut auth = chat_authorization(&attempt);
            if !chat { auth.chat_recovery = None; }

            let tx = pool.begin().await.unwrap();
            let denied = if chat {
                begin_provider_submission_with(&pool, &run, auth, || async { Ok(tx) },
                    |_| panic!("transaction was transferred")).await
            } else {
                begin_fenced_connector_submission_with(&pool, &run, auth, None, || async { Ok(tx) },
                    |_| panic!("transaction was transferred")).await.map(|p| p.is_some())
            };
            assert!(matches!(denied, Err(sqlx::Error::Protocol(_))));
            let mut released = None;
            let permit = if chat {
                begin_provider_submission_with(&pool, &run, auth, || pool.acquire(),
                    |conn| released = Some(conn)).await.unwrap()
            } else {
                begin_fenced_connector_submission_with(&pool, &run, auth, None, || pool.acquire(),
                    |conn| released = Some(conn)).await.unwrap().is_some()
            };
            assert!(permit);
            let connection = released.unwrap();
            assert!(!connection.is_in_transaction());
            // Visibility from a different session proves the decision committed.
            let committed: bool = sqlx::query_scalar(
                "SELECT provider_submit_started_at IS NOT NULL FROM gateway_requests WHERE id = $1",
            ).bind(id.as_str()).fetch_one(&pool).await.unwrap();
            assert!(committed);
        }
    }

    #[tokio::test]
    async fn first_policy_after_claim_fences_stale_chat_and_connector_sends() {
        use super::super::begin_fenced_connector_submission;

        let pool = db::test_fixtures::create_test_pool().await;
        for chat in [true, false] {
            for organization in [true, false] {
                let (account, project, _) = projects(&pool).await;
                let binding = [format!("{:0>64}", account.as_str())];
                let (adapter, bindings) = if chat {
                    ("openai_compatible_chat", SubmitBindings {
                        local_chat: &binding, connectors: &[], connector_recovery: &[],
                    })
                } else {
                    ("connector_queue", SubmitBindings {
                        local_chat: &[], connectors: &binding, connector_recovery: &binding,
                    })
                };
                let id = enqueue(&pool, &account, &project, &binding[0], "open", adapter).await;
                let run = claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap();
                assert!(run.no_routing_policy_at_claim);
                assert_eq!(run.request_id, id.as_str());
                sqlx::query(
                    "INSERT INTO gateway_routing_policies (account_id, project_id, revision, policy, created_by)
                     VALUES ($1, $2, 1, '{}', 'fixture')",
                ).bind(account.as_str()).bind((!organization).then_some(project.as_str()))
                    .execute(&pool).await.unwrap();
                let attempt = "a".repeat(32);
                let mut auth = chat_authorization(&attempt);
                if chat {
                    assert!(!begin_provider_submission(&pool, &run, auth).await.unwrap());
                } else {
                    auth.chat_recovery = None;
                    assert!(begin_fenced_connector_submission(&pool, &run, auth, None).await.unwrap().is_none());
                }
                let released: bool = sqlx::query_scalar(
                    "SELECT r.dispatched_at IS NULL AND r.provider_submit_started_at IS NULL
                        AND p.chat_recovery_attempt IS NULL AND p.lease_until IS NULL
                        AND NOT EXISTS (SELECT 1 FROM gateway_provider_dispatch_evidence WHERE request_id = r.id)
                     FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id WHERE r.id = $1",
                ).bind(id.as_str()).fetch_one(&pool).await.unwrap();
                assert!(released);
                let fresh = claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap();
                assert_eq!(fresh.request_id, id.as_str());
                assert!(!fresh.no_routing_policy_at_claim);
                auth.organization = i32::from(organization);
                auth.project = i32::from(!organization);
                if chat {
                    assert!(begin_provider_submission(&pool, &fresh, auth).await.unwrap());
                } else {
                    assert!(begin_fenced_connector_submission(&pool, &fresh, auth, None).await.unwrap().is_some());
                }
                let evidence: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM gateway_provider_dispatch_evidence WHERE request_id = $1",
                ).bind(id.as_str()).fetch_one(&pool).await.unwrap();
                assert_eq!(evidence, 1);
            }
        }
    }

    #[tokio::test]
    async fn chat_permit_consumes_each_pending_lease_once_with_or_without_recovery() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, other_project) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let bindings = [digest];
        for recover in [false, true] {
            let id = enqueue(&pool, &account, &project, &bindings[0], "fixture", "openai_compatible_chat").await;
            let mut run = claim_provider_run(&pool, SubmitBindings {
                local_chat: &bindings, connectors: &[], connector_recovery: &[],
            }, || true).await.unwrap().unwrap();
            let attempt = "c".repeat(32);
            let mut authorization = chat_authorization(&attempt);
            authorization.chat_recovery.as_mut().unwrap().window_seconds = 0;
            assert!(!begin_provider_submission(&pool, &run, authorization).await.unwrap());
            authorization = chat_authorization(&attempt);
            if !recover {
                authorization.chat_recovery = None;
            }
            run.project_id = other_project.clone();
            assert!(!begin_provider_submission(&pool, &run, authorization).await.unwrap());
            run.project_id = project.clone();
            let (first, second) = tokio::join!(
                begin_provider_submission(&pool, &run, authorization),
                begin_provider_submission(&pool, &run, authorization),
            );
            assert_ne!(first.unwrap(), second.unwrap());
            let evidence: (i64, bool) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM gateway_provider_dispatch_evidence WHERE request_id = $1),
                        chat_recovery_attempt IS NOT NULL FROM gateway_provider_runs WHERE request_id = $1",
            ).bind(id.as_str()).fetch_one(&pool).await.unwrap();
            assert_eq!(evidence, (1, recover));
        }
    }

    #[tokio::test]
    async fn chat_recovery_survives_submission_lease_expiry_and_stops_at_its_deadline() {
        use super::super::expire_provider_work;

        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, _) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let id = enqueue(&pool, &account, &project, &digest, "fixture", "openai_compatible_chat").await;
        let bindings = [digest];
        let run = claim_provider_run(&pool, SubmitBindings {
            local_chat: &bindings, connectors: &[], connector_recovery: &[],
        }, || true).await.unwrap().unwrap();
        assert_eq!(run.request_id, id.as_str());

        let attempt = "a".repeat(32);
        // A conflicting marker prevents this authorization from committing.
        sqlx::query("UPDATE gateway_provider_runs SET chat_recovery_attempt = repeat('b', 32)
                     WHERE request_id = $1")
            .bind(id.as_str()).execute(&pool).await.unwrap();
        let authorization = chat_authorization(&attempt);
        assert!(!begin_provider_submission(&pool, &run, authorization).await.unwrap());
        let denied: (bool, bool) = sqlx::query_as(
            "SELECT provider_submit_started_at IS NULL,
                    NOT EXISTS (SELECT 1 FROM gateway_provider_dispatch_evidence WHERE request_id = $1)
             FROM gateway_requests WHERE id = $1",
        ).bind(id.as_str()).fetch_one(&pool).await.unwrap();
        assert_eq!(denied, (true, true));
        sqlx::query("UPDATE gateway_provider_runs SET chat_recovery_attempt = NULL WHERE request_id = $1")
            .bind(id.as_str()).execute(&pool).await.unwrap();

        // Simulate the worker stopping after this call, before it sends the POST.
        assert!(begin_provider_submission(&pool, &run, authorization).await.unwrap());
        assert!(chat_recovery::claim(&pool, &bindings).await.unwrap().is_none());

        sqlx::query("UPDATE gateway_provider_runs SET lease_until = clock_timestamp() - interval '1 second'
                     WHERE request_id = $1").bind(id.as_str()).execute(&pool).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        expire_provider_work(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(chat_recovery::claim(&pool, &["other-binding".to_owned()]).await.unwrap().is_none());
        let lookup = chat_recovery::claim(&pool, &bindings).await.unwrap().unwrap();
        assert_eq!(lookup.attempt, attempt);
        assert_eq!(lookup.parameters, b"parameters");
        assert!(lookup.lease > Utc::now());
        assert!(chat_recovery::claim(&pool, &bindings).await.unwrap().is_none());
        chat_recovery::defer(&pool, id.as_str(), lookup.lease, &attempt).await.unwrap();
        assert!(chat_recovery::claim(&pool, &bindings).await.unwrap().is_none());

        sqlx::query("UPDATE gateway_provider_runs SET poll_deadline = clock_timestamp() - interval '1 second'
                     WHERE request_id = $1").bind(id.as_str()).execute(&pool).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        expire_provider_work(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(chat_recovery::claim(&pool, &bindings).await.unwrap().is_none());
        let closed: (bool, bool) = sqlx::query_as(
            "SELECT r.uncertain_at IS NOT NULL, num_nonnulls(p.chat_recovery_attempt,
                    p.chat_recovery_parameters, p.poll_deadline, p.lease_until) = 0
             FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id WHERE r.id = $1",
        ).bind(id.as_str()).fetch_one(&pool).await.unwrap();
        assert_eq!(closed, (true, true));
    }

    #[tokio::test]
    async fn longer_chat_recovery_resolves_the_original_attempt_after_sixteen_minutes() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, _) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let id = enqueue(&pool, &account, &project, &digest, "fixture", "openai_compatible_chat").await;
        let bindings = [digest];
        let run = claim_provider_run(&pool, SubmitBindings {
            local_chat: &bindings, connectors: &[], connector_recovery: &[],
        }, || true).await.unwrap().unwrap();
        let attempt = "a".repeat(32);
        let mut authorization = chat_authorization(&attempt);
        authorization.chat_recovery.as_mut().unwrap().window_seconds = chat_recovery::MAX_WINDOW_SECONDS;
        assert!(begin_provider_submission(&pool, &run, authorization).await.unwrap());

        sqlx::query(
            "UPDATE gateway_requests
             SET created_at = created_at - interval '16 minutes', dispatch_after = dispatch_after - interval '16 minutes'
             WHERE id = $1",
        ).bind(id.as_str()).execute(&pool).await.unwrap();
        let remaining: f64 = sqlx::query_scalar(
            "UPDATE gateway_provider_runs
             SET lease_until = clock_timestamp() - interval '1 second',
                 poll_deadline = poll_deadline - interval '16 minutes'
             WHERE request_id = $1
             RETURNING extract(epoch FROM poll_deadline - clock_timestamp())::double precision",
        ).bind(id.as_str()).fetch_one(&pool).await.unwrap();
        assert!((830.0..=840.0).contains(&remaining));
        assert!(!begin_provider_submission(&pool, &run, authorization).await.unwrap());
        let lookup = chat_recovery::claim(&pool, &bindings).await.unwrap().unwrap();
        assert_eq!(lookup.request_id, id.as_str());
        assert_eq!(lookup.attempt, attempt);
        assert!(chat_recovery::claim(&pool, &bindings).await.unwrap().is_none());

        // A durable provider fence can settle the receipt after queue expiry.
        assert!(chat_recovery::close_unaccepted(&pool, &lookup).await.unwrap());
        let status: (bool, bool, Option<String>) = sqlx::query_as(
            "SELECT r.failed_at IS NOT NULL, r.uncertain_at IS NULL, p.error_code
             FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id WHERE r.id = $1",
        ).bind(id.as_str()).fetch_one(&pool).await.unwrap();
        assert_eq!(status, (true, true, Some("provider_submission_closed_before_acceptance".into())));
        assert!(claim_provider_run(&pool, SubmitBindings {
            local_chat: &bindings, connectors: &[], connector_recovery: &[],
        }, || true).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn closed_chat_attempt_requeues_the_same_receipt_once() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, _) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let id = enqueue(&pool, &account, &project, &digest, "fixture", "openai_compatible_chat").await;
        sqlx::query("UPDATE gateway_requests SET estimated_usd_nanos = 1 WHERE id = $1")
            .bind(id.as_str()).execute(&pool).await.unwrap();
        let bindings = [digest];
        for sequence in 1..=2 {
            let run = claim_provider_run(&pool, SubmitBindings {
                local_chat: &bindings, connectors: &[], connector_recovery: &[],
            }, || true).await.unwrap().unwrap();
            assert_eq!(run.request_id, id.as_str());
            let attempt = format!("{sequence:032x}");
            assert!(begin_provider_submission(&pool, &run, chat_authorization(&attempt)).await.unwrap());
            sqlx::query("UPDATE gateway_provider_runs SET lease_until = clock_timestamp() - interval '1 second'
                         WHERE request_id = $1").bind(id.as_str()).execute(&pool).await.unwrap();
            let lookup = chat_recovery::claim(&pool, &bindings).await.unwrap().unwrap();
            assert!(chat_recovery::close_unaccepted(&pool, &lookup).await.unwrap());
            assert!(!chat_recovery::close_unaccepted(&pool, &lookup).await.unwrap());
            let state: (bool, bool, bool) = sqlx::query_as(
                "SELECT dispatched_at IS NULL, failed_at IS NOT NULL, billable_dispatch_at IS NULL
                 FROM gateway_requests WHERE id = $1",
            ).bind(id.as_str()).fetch_one(&pool).await.unwrap();
            assert_eq!(state, (sequence == 1, sequence == 2, true));
        }
    }

    #[tokio::test]
    async fn chat_claim_keeps_policy_guards_fair_turns_and_drain_rollback() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, first, second) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let other_digest = format!("{:0>64}", first.as_str());
        let adapter = "openai_compatible_chat";
        let held = enqueue(&pool, &account, &first, &digest, "held", adapter).await;
        let other_binding = enqueue(&pool, &account, &first, &other_digest, "open", adapter).await;
        let locked = enqueue(&pool, &account, &first, &digest, "open", adapter).await;
        let first_run = enqueue(&pool, &account, &first, &digest, "open", adapter).await;
        let second_run = enqueue(&pool, &account, &second, &digest, "open", adapter).await;
        let bindings = SubmitBindings { local_chat: &[digest], connectors: &[], connector_recovery: &[] };

        let mut tx = pool.begin().await.unwrap();
        gateway_dispatch_controls::save(&mut tx, &account, 0, true, &[]).await.unwrap().unwrap();
        tx.commit().await.unwrap();
        assert!(claim_provider_run(&pool, bindings, || true).await.unwrap().is_none());

        let mut tx = pool.begin().await.unwrap();
        gateway_dispatch_controls::save(&mut tx, &account, 1, false, &[]).await.unwrap().unwrap();
        gateway_dispatch_controls::save_offer_holds(&mut tx, &account, 2, &[OfferHold {
            project_id: Some(first.clone()), offer_id: "held".into(), resume_at: Utc::now() + Duration::minutes(1),
        }]).await.unwrap().unwrap();
        tx.commit().await.unwrap();

        let mut row_lock = pool.begin().await.unwrap();
        sqlx::query("SELECT request_id FROM gateway_provider_runs WHERE request_id = $1 FOR UPDATE")
            .bind(locked.as_str()).execute(&mut *row_lock).await.unwrap();
        assert!(claim_provider_run(&pool, bindings, || false).await.unwrap().is_none());
        let run = claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap();
        assert_eq!(run.request_id, first_run.as_str());
        row_lock.rollback().await.unwrap();

        // A mixed worker still sees the turn advanced by the chat-only claim.
        let mixed = SubmitBindings { connectors: &[format!("{:0>64}", "unused-connector")], ..bindings };
        let mut lane_lock = pool.begin().await.unwrap();
        super::super::queue_turns::lock_submission_lanes(&mut lane_lock).await.unwrap();
        assert!(claim_provider_run(&pool, bindings, || true).await.unwrap().is_none());
        assert!(claim_provider_run(&pool, mixed, || true).await.unwrap().is_none());
        lane_lock.rollback().await.unwrap();

        let run = claim_provider_run(&pool, mixed, || true).await.unwrap().unwrap();
        assert_eq!(run.request_id, second_run.as_str());
        let (left, right) = tokio::join!(
            claim_provider_run(&pool, bindings, || true),
            claim_provider_run(&pool, bindings, || true),
        );
        let claimed: Vec<_> = [left.unwrap(), right.unwrap()].into_iter().flatten()
            .map(|run| run.request_id).collect();
        assert_eq!(claimed, [locked.as_str()]);
        assert!(claim_provider_run(&pool, bindings, || true).await.unwrap().is_none());
        for excluded in [held, other_binding] {
            let dispatched = sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
                "SELECT dispatched_at FROM gateway_requests WHERE id = $1",
            ).bind(excluded.as_str()).fetch_one(&pool).await.unwrap();
            assert!(dispatched.is_none());
        }
    }

    #[tokio::test]
    async fn empty_recovery_probe_reuses_checkout_and_preserves_drain_rollback() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, _) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let request = enqueue(&pool, &account, &project, &digest, "open", "openai_compatible_chat").await;
        let local = [digest];
        let bindings = SubmitBindings { local_chat: &local, connectors: &[], connector_recovery: &[] };
        for accept in [false, true] {
            let mut connection = pool.acquire().await.unwrap();
            assert!(chat_recovery::claim(&mut *connection, &local).await.unwrap().is_none());
            let jobs = claim_provider_runs_on(connection, bindings, 1, || accept).await.unwrap();
            assert_eq!(jobs.len(), usize::from(accept));
            if accept {
                assert_eq!(jobs[0].request_id, request.as_str());
            }
        }
        assert!(claim_provider_runs(&pool, bindings, 1, || true).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn empty_connector_probes_leave_no_open_transaction() {
        use crate::gateway_requests::{connector_completions, connector_recovery};
        use sqlx::Connection;

        let pool = db::test_fixtures::create_test_pool().await;
        let bindings = [format!("{:0>64}", AccountId::generate().as_str())];
        let mut connection = pool.acquire().await.unwrap();
        assert!(connector_recovery::claim(&mut *connection, &bindings).await.unwrap().is_none());
        assert!(!connection.is_in_transaction());
        assert!(connector_completions::claim_lookup(&mut *connection, &bindings).await.unwrap().is_none());
        assert!(!connection.is_in_transaction());
    }

    #[tokio::test]
    async fn only_a_confirmed_nonempty_commit_can_offer_a_clean_checkout() {
        use sqlx::Connection;

        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, _) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let bindings = SubmitBindings {
            local_chat: &[], connectors: std::slice::from_ref(&digest), connector_recovery: &[],
        };
        enqueue(&pool, &account, &project, &digest, "open", "connector_queue").await;
        enqueue(&pool, &account, &project, &digest, "open", "connector_queue").await;
        // Frozen zero, then a real lease rolled back by the drain check.
        for (size, live) in [(0, true), (1, false)] {
            let (runs, _) = claim_provider_runs_with_return(pool.acquire().await.unwrap(), bindings,
                || size, || live, |_| panic!("rollback returned a checkout")).await.unwrap();
            assert!(runs.is_empty());
        }
        let mut conn = pool.acquire().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *conn).await.unwrap();
        let mut ids = Vec::new();
        for _ in 0..2 {
            let mut returned = None;
            let (runs, _) = claim_provider_runs_with_return(conn, bindings, || 1, || true,
                |clean| returned = Some(clean)).await.unwrap();
            assert_eq!(runs.len(), 1);
            ids.push(runs[0].request_id.clone());
            conn = returned.unwrap();
            assert!(!conn.is_in_transaction());
            let (backend, lane): (i32, Option<String>) = sqlx::query_as(
                "SELECT pg_backend_pid(), NULLIF(current_setting('tokencraft.queue_claim_lane', true), '')"
            ).fetch_one(&mut *conn).await.unwrap();
            assert_eq!((backend, lane), (pid, None));
            // A different session sees the lease before the next turn starts.
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM gateway_provider_runs WHERE request_id = $1 AND lease_until IS NOT NULL)"
            ).bind(&runs[0].request_id).fetch_one(&pool).await.unwrap();
            assert!(held);
        }
        assert_ne!(ids[0], ids[1]);
        let (runs, _) = claim_provider_runs_with_return(conn, bindings, || 2, || true,
            |_| panic!("empty claim returned a checkout")).await.unwrap();
        assert!(runs.is_empty());
    }

    #[tokio::test]
    async fn dynamic_batch_preserves_the_lease_bound_and_rolls_back_on_drain() {
        use std::cell::Cell;
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, _) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        for _ in 0..MAX_CONNECTOR_SUBMISSION_CLAIM + 1 {
            enqueue(&pool, &account, &project, &digest, "open", "connector_queue").await;
        }
        let bindings = SubmitBindings {
            local_chat: &[], connectors: std::slice::from_ref(&digest), connector_recovery: &[],
        };
        for (size, allow, expected) in [(0, true, 0), (4, false, 0), (usize::MAX, true, 12), (4, true, 1)] {
            let phase = Cell::new(0);
            let (runs, timing) = claim_provider_runs_sized_on(pool.acquire().await.unwrap(), bindings, || {
                assert_eq!(phase.replace(1), 0);
                size
            }, || {
                assert_eq!(phase.replace(2), 1);
                allow
            }).await.unwrap();
            assert_eq!(phase.get(), if size == 0 { 1 } else { 2 });
            assert_eq!(runs.len(), expected);
            assert_eq!(timing.select.is_zero(), size == 0);
        }
        assert!(claim_provider_runs(&pool, bindings, 4, || true).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn chat_batch_rotates_projects_and_releases_the_entire_batch_on_drain() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, hot, peer) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let adapter = "openai_compatible_chat";
        let mut hot_runs = Vec::new();
        for _ in 0..MAX_CHAT_SUBMISSION_CLAIM - 1 {
            hot_runs.push(enqueue(&pool, &account, &hot, &digest, "open", adapter).await);
        }
        let peer_first = enqueue(&pool, &account, &peer, &digest, "open", adapter).await;
        let peer_second = enqueue(&pool, &account, &peer, &digest, "open", adapter).await;
        let bindings = SubmitBindings { local_chat: std::slice::from_ref(&digest), connectors: &[], connector_recovery: &[] };
        let mut expected = vec![hot_runs[0].as_str(), peer_first.as_str(), hot_runs[1].as_str(), peer_second.as_str()];
        expected.extend(hot_runs[2..].iter().map(|id| id.as_str()));
        let (batch, remaining) = expected.split_at(MAX_CHAT_SUBMISSION_CLAIM);

        assert!(claim_provider_runs(&pool, bindings, usize::MAX, || false).await.unwrap().is_empty());
        let runs = claim_provider_runs(&pool, bindings, usize::MAX, || true).await.unwrap();
        let claimed: Vec<_> = runs.iter().map(|run| run.request_id.as_str()).collect();
        assert_eq!(claimed, batch);
        let rest = claim_provider_runs(&pool, bindings, usize::MAX, || true).await.unwrap();
        assert_eq!(rest.iter().map(|run| run.request_id.as_str()).collect::<Vec<_>>(), remaining);
        assert!(claim_provider_runs(&pool, bindings, usize::MAX, || true).await.unwrap().is_empty());

        for _ in 0..MAX_PROVIDER_SUBMISSION_CLAIM + 1 {
            enqueue(&pool, &account, &hot, &digest, "open", adapter).await;
        }
        let connectors = [format!("{:0>64}", "unused-connector")];
        let mixed = SubmitBindings { connectors: &connectors, ..bindings };
        let mixed_batch = claim_provider_runs(&pool, mixed, usize::MAX, || true).await.unwrap();
        assert_eq!(mixed_batch.len(), MAX_PROVIDER_SUBMISSION_CLAIM);
        assert_eq!(claim_provider_runs(&pool, mixed, usize::MAX, || true).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn chat_claims_overlap_without_waiting_for_project_turns() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, hot, peer) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let mut queued = Vec::new();
        for project in [&hot, &hot, &peer, &peer, &peer] {
            queued.push(enqueue(&pool, &account, project, &digest, "open", "openai_compatible_chat").await);
        }
        let bindings = SubmitBindings { local_chat: std::slice::from_ref(&digest), connectors: &[], connector_recovery: &[] };
        let mut first = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL plan_cache_mode = force_custom_plan").execute(&mut *first).await.unwrap();
        let mut leased = select_claim_batch(&mut first, bindings, 2).await.unwrap();
        let plan_mode: String = sqlx::query_scalar("SHOW plan_cache_mode").fetch_one(&mut *first).await.unwrap();
        assert_eq!(plan_mode, "force_custom_plan");
        leased.sort_unstable_by_key(|run| run.claim_position);
        assert_eq!(leased.iter().map(|r| r.request_id.as_str()).collect::<Vec<_>>(),
                   [queued[0].as_str(), queued[2].as_str()]);

        let second = tokio::time::timeout(std::time::Duration::from_secs(2),
            claim_provider_runs(&pool, bindings, 2, || true)).await.unwrap().unwrap();
        assert_eq!(second.iter().map(|r| r.request_id.as_str()).collect::<Vec<_>>(),
                   [queued[1].as_str(), queued[3].as_str()]);
        let legacy: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_xact_lock(hashtext('gateway_provider_submission_adapter'), hashtext('chat'))",
        ).fetch_one(&pool).await.unwrap();
        assert!(!legacy);
        first.rollback().await.unwrap();
        let remaining = claim_provider_runs(&pool, bindings, 12, || true).await.unwrap();
        assert_eq!(remaining.iter().map(|r| r.request_id.as_str()).collect::<Vec<_>>(),
                   [queued[0].as_str(), queued[2].as_str(), queued[4].as_str()]);
    }

    #[tokio::test]
    async fn chat_contention_leaves_connector_claims_available_and_fences_control_writes() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, _) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let chat = enqueue(&pool, &account, &project, &digest, "open", "openai_compatible_chat").await;
        let media = enqueue(&pool, &account, &project, &digest, "open", "connector_queue").await;
        let binding = [digest];
        let chat_binding = SubmitBindings { local_chat: &binding, connectors: &[], connector_recovery: &[] };
        let media_binding = SubmitBindings { local_chat: &[], connectors: &binding, connector_recovery: &[] };

        let mut chat_claim = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtext('gateway_queue_claim'), hashtext('provider_submit')),
                           pg_advisory_xact_lock(hashtext('gateway_provider_submission_adapter'), hashtext('chat'))")
            .execute(&mut *chat_claim).await.unwrap();

        let (contended, available) = tokio::join!(
            claim_provider_run(&pool, chat_binding, || true),
            claim_provider_run(&pool, media_binding, || true),
        );
        assert!(contended.unwrap().is_none());
        assert_eq!(available.unwrap().unwrap().request_id, media.as_str());
        let control_can_take_lock: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_xact_lock(hashtext('gateway_queue_claim'), hashtext('provider_submit'))")
            .fetch_one(&pool).await.unwrap();
        assert!(!control_can_take_lock);
        chat_claim.rollback().await.unwrap();

        assert_eq!(claim_provider_run(&pool, chat_binding, || true).await.unwrap().unwrap().request_id, chat.as_str());
        assert!(claim_provider_run(&pool, media_binding, || true).await.unwrap().is_none());
        let turns: Vec<String> = sqlx::query_scalar(
            "SELECT lane FROM gateway_queue_turns WHERE project_id = $1 ORDER BY lane")
            .bind(project.as_str()).fetch_all(&pool).await.unwrap();
        assert_eq!(turns, ["provider_chat_submit", "provider_submit"]);
    }

    #[tokio::test]
    async fn connector_batches_lease_distinct_jobs_while_a_peer_holds_the_project_turns() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, primary, peer) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let adapter = "connector_queue";
        let first = enqueue(&pool, &account, &primary, &digest, "open", adapter).await;
        let second = enqueue(&pool, &account, &peer, &digest, "open", adapter).await;
        let third = enqueue(&pool, &account, &primary, &digest, "open", adapter).await;
        let fourth = enqueue(&pool, &account, &peer, &digest, "open", adapter).await;
        let bindings = SubmitBindings {
            local_chat: &[], connectors: std::slice::from_ref(&digest), connector_recovery: &[],
        };

        let mut first_claim = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await.unwrap();
        let held = select_claim_batch(&mut first_claim, bindings, 2).await.unwrap();
        assert_eq!(held.iter().map(|run| run.request_id.as_str()).collect::<Vec<_>>(),
            [first.as_str(), second.as_str()]);
        let next = tokio::time::timeout(
            std::time::Duration::from_secs(2), claim_provider_runs(&pool, bindings, 2, || true),
        ).await.expect("the peer must not wait on project turns").unwrap();
        assert_eq!(next.iter().map(|run| run.request_id.as_str()).collect::<Vec<_>>(),
            [third.as_str(), fourth.as_str()]);

        let control_can_take_lock: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_xact_lock(hashtext('gateway_queue_claim'), hashtext('provider_submit'))",
        ).fetch_one(&pool).await.unwrap();
        assert!(!control_can_take_lock);
        first_claim.commit().await.unwrap();
        let turns: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM gateway_queue_turns WHERE lane = 'provider_submit' AND project_id IN ($1, $2)",
        ).bind(primary.as_str()).bind(peer.as_str()).fetch_one(&pool).await.unwrap();
        assert_eq!(turns, 2);

        let remaining = enqueue(&pool, &account, &peer, &digest, "open", adapter).await;
        let mut older_claim = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('gateway_provider_submission_adapter'), hashtext('connector'))")
            .execute(&mut *older_claim).await.unwrap();
        assert!(claim_provider_run(&pool, bindings, || true).await.unwrap().is_none());
        older_claim.rollback().await.unwrap();
        assert_eq!(claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap().request_id, remaining.as_str());
        assert!(claim_provider_run(&pool, bindings, || true).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn connector_reclaims_an_unsent_first_claim_and_fences_its_old_owner() {
        use super::super::{begin_fenced_connector_submission, expire_provider_work};

        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, _) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let unsent = enqueue(&pool, &account, &project, &digest, "open", "connector_queue").await;
        let authorized = enqueue(&pool, &account, &project, &digest, "open", "connector_queue").await;
        let legacy = enqueue(&pool, &account, &project, &digest, "open", "connector_queue").await;
        let binding = [digest];
        let bindings = SubmitBindings { local_chat: &[], connectors: &binding, connector_recovery: &binding };
        let authorization = DispatchAuthorization {
            organization: 0, project: 0, alternate_estimated_usd_nanos: None, credential_model: None,
            chat_recovery: None,
        };
        let mut claimed = claim_provider_runs(&pool, bindings, 3, || true).await.unwrap();
        assert_eq!(claimed.len(), 3);
        let armed = claimed.iter().find(|run| run.request_id == authorized.as_str()).unwrap();
        assert!(begin_fenced_connector_submission(&pool, armed, authorization, None)
            .await.unwrap().is_some());

        let ids = [unsent.as_str().to_owned(), authorized.as_str().to_owned(), legacy.as_str().to_owned()];
        sqlx::query(
            "UPDATE gateway_requests SET dispatched_at = statement_timestamp() - interval '9 seconds',
                 guarded_dispatch_at = CASE WHEN id <> $2 THEN statement_timestamp() - interval '9 seconds' END
             WHERE id = ANY($1)",
        ).bind(&ids).bind(legacy.as_str()).execute(&pool).await.unwrap();
        let previous = claimed.iter_mut().find(|run| run.request_id == unsent.as_str()).unwrap();
        previous.lease = sqlx::query_scalar(
            "UPDATE gateway_provider_runs SET lease_until = statement_timestamp() + interval '31 seconds'
             WHERE request_id = $1 RETURNING lease_until",
        ).bind(unsent.as_str()).fetch_one(&pool).await.unwrap();
        sqlx::query(
            "UPDATE gateway_provider_runs SET lease_until = statement_timestamp() + interval '31 seconds'
             WHERE request_id = $1",
        ).bind(legacy.as_str()).execute(&pool).await.unwrap();

        let mut tx = pool.begin().await.unwrap();
        expire_provider_work(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        assert!(begin_fenced_connector_submission(&pool, previous, authorization, None).await.unwrap().is_none());

        let next = claim_provider_runs(&pool, bindings, 3, || true).await.unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].request_id, unsent.as_str());
        assert_ne!(next[0].lease, previous.lease);
        assert!(begin_fenced_connector_submission(&pool, &next[0], authorization, None).await.unwrap().is_some());
        let send_permissions = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM gateway_provider_dispatch_evidence WHERE request_id = $1",
        ).bind(unsent.as_str()).fetch_one(&pool).await.unwrap();
        assert_eq!(send_permissions, 1);
    }

    #[tokio::test]
    async fn fenced_send_permit_rolls_back_partial_authorization_and_has_one_owner() {
        use super::super::begin_fenced_connector_submission;

        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, _) = projects(&pool).await;
        let binding = [format!("{:0>64}", account.as_str())];
        let id = enqueue(&pool, &account, &project, &binding[0], "open", "connector_queue").await;
        let bindings = SubmitBindings { local_chat: &[], connectors: &binding, connector_recovery: &binding };
        let claimed = claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap();
        let authorization = DispatchAuthorization {
            organization: 0, project: 0, alternate_estimated_usd_nanos: None, credential_model: None,
            chat_recovery: None,
        };

        // Ready authorization would write dispatch evidence before the fence rejects this row.
        sqlx::query(
            "UPDATE gateway_provider_runs SET poll_deadline = clock_timestamp() + interval '1 minute' WHERE request_id = $1",
        ).bind(id.as_str()).execute(&pool).await.unwrap();
        assert!(begin_fenced_connector_submission(&pool, &claimed, authorization, None).await.unwrap().is_none());
        let submitted: bool = sqlx::query_scalar(
            "SELECT provider_submit_started_at IS NOT NULL FROM gateway_requests WHERE id = $1",
        ).bind(id.as_str()).fetch_one(&pool).await.unwrap();
        assert!(!submitted);
        let count_evidence = || sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM gateway_provider_dispatch_evidence WHERE request_id = $1",
        ).bind(id.as_str()).fetch_one(&pool);
        assert_eq!(count_evidence().await.unwrap(), 0);

        sqlx::query("UPDATE gateway_provider_runs SET poll_deadline = NULL WHERE request_id = $1")
            .bind(id.as_str()).execute(&pool).await.unwrap();
        let (first, second) = tokio::join!(
            begin_fenced_connector_submission(&pool, &claimed, authorization, None),
            begin_fenced_connector_submission(&pool, &claimed, authorization, None),
        );
        let permits: Vec<_> = [first.unwrap(), second.unwrap()].into_iter().flatten().collect();
        assert_eq!(permits.len(), 1);
        let durable: (i16, DateTime<Utc>) = sqlx::query_as(
            "SELECT connector_attempt, lease_until FROM gateway_provider_runs WHERE request_id = $1",
        ).bind(id.as_str()).fetch_one(&pool).await.unwrap();
        assert_eq!(durable, (permits[0].attempt, permits[0].lease));
        assert_eq!(count_evidence().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn single_connector_claim_keeps_project_order_when_its_head_is_locked() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, first_project, peer) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let first = enqueue(&pool, &account, &first_project, &digest, "open", "connector_queue").await;
        let next = enqueue(&pool, &account, &first_project, &digest, "open", "connector_queue").await;
        let peer_job = enqueue(&pool, &account, &peer, &digest, "open", "connector_queue").await;
        let bindings = SubmitBindings { local_chat: &[], connectors: &[digest], connector_recovery: &[] };

        let mut held = pool.begin().await.unwrap();
        sqlx::query("SELECT request_id FROM gateway_provider_runs WHERE request_id = $1 FOR UPDATE")
            .bind(first.as_str()).execute(&mut *held).await.unwrap();
        let claim = claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap();
        assert_eq!(claim.request_id, next.as_str());
        // Advancing the first project's turn gives the peer the next lease.
        let claim = claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap();
        assert_eq!(claim.request_id, peer_job.as_str());
        assert!(claim_provider_run(&pool, bindings, || true).await.unwrap().is_none());
        held.rollback().await.unwrap();
        let claim = claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap();
        assert_eq!(claim.request_id, first.as_str());
    }

    #[tokio::test]
    async fn connector_claim_retries_and_full_scan_keep_the_same_order() {
        let pool = db::test_fixtures::create_test_pool().await;
        for depth in [8, 9, 36, 37] {
            let (account, project, peer) = projects(&pool).await;
            let digest = format!("{:0>64}", account.as_str());
            let mut blocked = Vec::new();
            for _ in 0..depth {
                let id = enqueue(&pool, &account, &project, &digest, "open", "connector_queue").await;
                blocked.push(id.as_str().to_owned());
            }
            let next = enqueue(&pool, &account, &project, &digest, "open", "connector_queue").await;
            let other = enqueue(&pool, &account, &peer, &digest, "open", "connector_queue").await;
            let bindings = SubmitBindings { local_chat: &[], connectors: &[digest], connector_recovery: &[] };

            let mut held = pool.begin().await.unwrap();
            sqlx::query("SELECT request_id FROM gateway_provider_runs WHERE request_id = ANY($1) FOR UPDATE")
                .bind(&blocked).execute(&mut *held).await.unwrap();
            // A draining worker must give back the selected job and the project's turn.
            assert!(claim_provider_run(&pool, bindings, || false).await.unwrap().is_none());
            let first = claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap();
            assert_eq!(first.request_id, next.as_str(), "locked prefix {depth}");
            let second = claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap();
            assert_eq!(second.request_id, other.as_str());
            assert!(claim_provider_run(&pool, bindings, || true).await.unwrap().is_none());
            held.rollback().await.unwrap();
            let released = claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap();
            assert_eq!(released.request_id, blocked[0]);
        }
    }

    #[tokio::test]
    async fn connector_batch_searches_beyond_a_locked_project_prefix() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, project, _) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let mut requests = Vec::new();
        for _ in 0..4 {
            requests.push(enqueue(&pool, &account, &project, &digest, "open", "connector_queue").await);
        }

        let blocked: Vec<_> = requests[..2].iter().map(|id| id.as_str().to_owned()).collect();
        let mut locked = pool.begin().await.unwrap();
        sqlx::query("SELECT request_id FROM gateway_provider_runs WHERE request_id = ANY($1) FOR UPDATE")
            .bind(&blocked).execute(&mut *locked).await.unwrap();

        let bindings = SubmitBindings { local_chat: &[], connectors: &[digest], connector_recovery: &[] };
        let claimed = claim_provider_runs(&pool, bindings, 2, || true).await.unwrap();
        let ids: Vec<_> = claimed.iter().map(|run| run.request_id.as_str()).collect();
        assert_eq!(ids, [requests[2].as_str(), requests[3].as_str()]);
        locked.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn connector_batch_skips_a_cooldown_scope_held_by_another_transaction() {
        let pool = db::test_fixtures::create_test_pool().await;
        let (account, held_project, peer) = projects(&pool).await;
        let digest = format!("{:0>64}", account.as_str());
        let adapter = "connector_queue";
        let held = enqueue(&pool, &account, &held_project, &digest, "open", adapter).await;
        let first = enqueue(&pool, &account, &peer, &digest, "open", adapter).await;
        let second = enqueue(&pool, &account, &peer, &digest, "open", adapter).await;
        let mut lock = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('gateway_queue_cooldown:' ||
             jsonb_build_array($1::text, $2::text, $3::text, 'fixture')::text, 0))")
            .bind(account.as_str()).bind(held_project.as_str()).bind(&digest).execute(&mut *lock).await.unwrap();
        let bindings = SubmitBindings { local_chat: &[], connectors: &[digest], connector_recovery: &[] };
        let runs = claim_provider_runs(&pool, bindings, 3, || true).await.unwrap();
        let claimed: Vec<_> = runs.iter().map(|run| run.request_id.as_str()).collect();
        assert_eq!(claimed, [first.as_str(), second.as_str()]);
        assert!(claim_provider_run(&pool, bindings, || true).await.unwrap().is_none());
        lock.rollback().await.unwrap();
        assert_eq!(claim_provider_run(&pool, bindings, || true).await.unwrap().unwrap().request_id, held.as_str());
    }
}
