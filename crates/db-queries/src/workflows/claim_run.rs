use super::{Run, WorkerScope};
use ids::{AccountId, GatewayProjectId, WorkflowId, WorkflowRunId};

pub const MAX_WORKFLOW_CLAIM_BATCH: usize = 16;
pub(super) const WORKFLOW_LEASE_SECONDS: i32 = 8;

// Two static SQLx statements let PostgreSQL choose the partial index even
// with a generic plan. Keep the ownership, scope and tool checks identical.
macro_rules! define_claim {
    ($name:ident, $doc:literal, $eligibility:literal) => {
        #[doc = $doc]
        pub async fn $name<'e, E: sqlx::PgExecutor<'e>>(
            exec: E,
            tool_pins: &serde_json::Value,
            scope: Option<WorkerScope<'_>>,
            available: usize,
        ) -> sqlx::Result<Vec<Run>> {
            let limit = available.min(MAX_WORKFLOW_CLAIM_BATCH) as i64;
            sqlx::query_as!(Run,
                r#"WITH candidate AS (
                    SELECT id
                    FROM workflow_runs run
                    WHERE status IN ('queued', 'running', 'reconciling') AND next_at <= statement_timestamp()
                      AND deadline > statement_timestamp()
                      AND ($2::text IS NULL OR (account_id = $2 AND project_id = $3))
                      AND "# + $eligibility + r#"
                      AND NOT EXISTS (
                        SELECT 1 FROM jsonb_array_elements(
                            CASE WHEN jsonb_typeof(graph->'nodes') = 'array' THEN graph->'nodes' ELSE '[]'::jsonb END
                        ) AS step
                        WHERE step->>'kind' = 'tool'
                          AND ($1::jsonb -> account_id -> project_id ? (step#>>'{tool,binding_revision}')) IS NOT TRUE
                      )
                    ORDER BY next_at, id LIMIT $4 FOR UPDATE SKIP LOCKED
                )
                UPDATE workflow_runs w
                SET lease = w.lease + 1,
                    next_at = least(w.deadline, clock_timestamp() + $5::int * interval '1 second'),
                    waiting_request_id = NULL, waiting_request_lease = NULL
                FROM candidate
                WHERE w.id = candidate.id
                RETURNING w.id AS "id: WorkflowRunId",
                    w.account_id AS "account_id: AccountId", w.project_id AS "project_id: GatewayProjectId",
                    w.workflow_id AS "workflow_id: WorkflowId", w.actor_id, w.client_ref, w.status AS "status!", w.revision AS "revision!",
                    w.lease, w.version, w.draft_revision, w.graph, w.content, w.deadline, w.created_at"#,
                tool_pins,
                scope.map(|scope| scope.account.as_str()),
                scope.map(|scope| scope.project.as_str()),
                limit,
                WORKFLOW_LEASE_SECONDS,
            )
            .fetch_all(exec)
            .await
        }
    };
}

define_claim!(
    claim_runs,
    "Claim due runs, also reconciling missed terminal child wakes.",
    r#"(run.waiting_request_lease IS DISTINCT FROM run.lease OR NOT EXISTS (
                SELECT 1 FROM gateway_requests child
                WHERE child.id = run.waiting_request_id
                  AND child.account_id = run.account_id AND child.project_id = run.project_id
                  AND child.client_ref IS NOT DISTINCT FROM
                      coalesce(run.client_ref, CASE WHEN run.version IS NOT NULL THEN run.actor_id END)
                  AND num_nonnulls(child.succeeded_at, child.failed_at, child.canceled_at, child.uncertain_at) = 0
              ))"#
);

define_claim!(
    claim_ready_runs,
    "Refill between full scans. Never use alone, a locked parent can miss a wake.",
    "run.waiting_request_lease IS DISTINCT FROM run.lease"
);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseRenewal {
    Renewed,
    Busy,
    Lost,
}

/// Extend an active advance, skipping rows locked by concurrent work on the run.
pub async fn renew_run_lease<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    id: &WorkflowRunId,
    lease: i64,
    revision: i64,
) -> sqlx::Result<LeaseRenewal> {
    sqlx::query_scalar!(
        r#"WITH candidate AS MATERIALIZED (
            SELECT id FROM workflow_runs
            WHERE id = $1 AND lease = $2 AND revision = $3
              AND status IN ('queued', 'running', 'reconciling')
              AND next_at > clock_timestamp() AND deadline > clock_timestamp()
            FOR NO KEY UPDATE SKIP LOCKED
        ), renewed AS (
            UPDATE workflow_runs w
            SET next_at = least(w.deadline, clock_timestamp() + $4::int * interval '1 second')
            FROM candidate
            WHERE w.id = candidate.id AND w.next_at > clock_timestamp() AND w.deadline > clock_timestamp()
            RETURNING w.id
        )
        SELECT CASE
            WHEN EXISTS (SELECT 1 FROM renewed) THEN true
            WHEN EXISTS (
                SELECT 1 FROM workflow_runs
                WHERE id = $1 AND lease = $2 AND revision = $3
                  AND status IN ('queued', 'running', 'reconciling')
                  AND next_at > clock_timestamp() AND deadline > clock_timestamp()
            ) THEN NULL
            ELSE false
        END AS "renewed?""#,
        id.as_str(),
        lease,
        revision,
        WORKFLOW_LEASE_SECONDS,
    )
    .fetch_one(exec)
    .await
    .map(|renewed| match renewed {
        Some(true) => LeaseRenewal::Renewed,
        None => LeaseRenewal::Busy,
        Some(false) => LeaseRenewal::Lost,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway_requests::{submission_limits, RequestScope};
    use crate::workflows::{checkpoint_run, expire_runs, forget_expired_content, forget_expired_uploads, Checkpoint};
    use ids::{GatewayRequestId, WorkflowUploadId};
    use serde_json::json;
    use sqlx::PgPool;

    struct Fixture {
        ready: WorkflowRunId,
        due: WorkflowRunId,
        completed: WorkflowRunId,
        upload: WorkflowUploadId,
    }

    async fn fixture(pool: &PgPool, account: &AccountId, project: &GatewayProjectId) -> Fixture {
        let workflow = WorkflowId::generate();
        let fixture = Fixture {
            ready: WorkflowRunId::generate(),
            due: WorkflowRunId::generate(),
            completed: WorkflowRunId::generate(),
            upload: WorkflowUploadId::generate(),
        };
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'fixture')")
            .bind(project.as_str()).bind(account.as_str()).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO workflows (id, account_id, project_id, title, draft, created_by)
                     VALUES ($1, $2, $3, 'fixture', '{}', 'fixture')")
            .bind(workflow.as_str()).bind(account.as_str()).bind(project.as_str()).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO workflow_runs (id, account_id, project_id, workflow_id, actor_id,
                         draft_revision, idempotency_digest, intent_digest, graph, status, content, next_at, deadline, updated_at)
                     VALUES ($1, $4, $5, $6, 'fixture', 1, repeat('1', 64), repeat('1', 64), '{}',
                               'queued', NULL, now(), now() + interval '1 hour', now()),
                            ($2, $4, $5, $6, 'fixture', 1, repeat('2', 64), repeat('2', 64), '{}',
                               'queued', NULL, now(), now() - interval '1 hour', now()),
                            ($3, $4, $5, $6, 'fixture', 1, repeat('3', 64), repeat('3', 64), '{}',
                               'succeeded', convert_to('fixture', 'UTF8'), now(), now(), now() - interval '8 days')")
            .bind(fixture.ready.as_str()).bind(fixture.due.as_str()).bind(fixture.completed.as_str())
            .bind(account.as_str()).bind(project.as_str()).bind(workflow.as_str()).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO workflow_uploads (id, account_id, project_id, workflow_id, actor_id,
                         content_type, sha256, size_bytes, ciphertext, expires_at)
                     VALUES ($1, $2, $3, $4, 'fixture', 'image/png', repeat('0', 64), 1,
                             convert_to(repeat('x', 29), 'UTF8'), now() - interval '1 hour')")
            .bind(fixture.upload.as_str()).bind(account.as_str()).bind(project.as_str())
            .bind(workflow.as_str()).execute(pool).await.unwrap();
        fixture
    }

    async fn maintenance_state(pool: &PgPool, fixture: &Fixture) -> (String, bool, bool) {
        sqlx::query_as("SELECT due.status, completed.content IS NOT NULL,
                              EXISTS (SELECT 1 FROM workflow_uploads WHERE id = $3)
                       FROM workflow_runs due, workflow_runs completed WHERE due.id = $1 AND completed.id = $2")
            .bind(fixture.due.as_str()).bind(fixture.completed.as_str()).bind(fixture.upload.as_str())
            .fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    async fn rehearsal_workflow_worker_claims_and_maintains_only_its_project() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let [project, neighboring_project] = std::array::from_fn(|_| GatewayProjectId::generate());
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        let neighboring = fixture(&pool, &account, &neighboring_project).await;
        let owned = fixture(&pool, &account, &project).await;
        let scope = Some(WorkerScope { account: &account, project: &project });
        let tool_pins = json!({});
        let additional = WorkflowRunId::generate();
        sqlx::query("INSERT INTO workflow_runs (id, account_id, project_id, workflow_id, actor_id,
                         draft_revision, idempotency_digest, intent_digest, graph)
                     SELECT $1, account_id, project_id, workflow_id, actor_id, draft_revision,
                            repeat('4', 64), repeat('4', 64), graph
                     FROM workflow_runs WHERE id = $2")
            .bind(additional.as_str()).bind(owned.ready.as_str()).execute(&pool).await.unwrap();

        assert!(claim_runs(&pool, &tool_pins, scope, 0).await.unwrap().is_empty());
        let (first, second) = tokio::join!(claim_runs(&pool, &tool_pins, scope, 2), claim_runs(&pool, &tool_pins, scope, 2));
        let mut claimed: Vec<_> = first.unwrap().into_iter().chain(second.unwrap()).map(|run| run.id).collect();
        claimed.sort();
        let mut expected = vec![owned.ready.clone(), additional];
        expected.sort();
        assert_eq!(claimed, expected);
        assert!(claim_runs(&pool, &tool_pins, scope, 2).await.unwrap().is_empty());
        let neighboring_runs = claim_runs(&pool, &tool_pins, None, 1).await.unwrap();
        assert_eq!(neighboring_runs.len(), 1);
        assert_eq!(neighboring_runs[0].id, neighboring.ready);

        expire_runs(&pool, scope).await.unwrap();
        forget_expired_content(&pool, scope).await.unwrap();
        forget_expired_uploads(&pool, scope).await.unwrap();
        assert_eq!(maintenance_state(&pool, &owned).await, ("expired".into(), false, false));
        assert_eq!(maintenance_state(&pool, &neighboring).await, ("queued".into(), true, true));

        expire_runs(&pool, None).await.unwrap();
        forget_expired_content(&pool, None).await.unwrap();
        forget_expired_uploads(&pool, None).await.unwrap();
        assert_eq!(maintenance_state(&pool, &neighboring).await, ("expired".into(), false, false));
    }

    #[tokio::test]
    async fn a_pending_child_parks_the_workflow_until_its_status_changes() {
        use crate::gateway_requests::{workflow_child_progress, RequestStatus};

        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        let owned = fixture(&pool, &account, &project).await;
        let child = GatewayRequestId::generate();
        sqlx::query("INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest,
                         intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
                     VALUES ($1, $2, $3, $4, repeat('5', 64), repeat('5', 64),
                             'fixture', 'fixture', 'fixture', '{}', 'connector_queue', 0)")
            .bind(child.as_str()).bind(account.as_str()).bind(project.as_str()).bind(owned.ready.as_str())
            .execute(&pool).await.unwrap();
        let request_scope = RequestScope { account: &account, project: &project, client_ref: None };
        assert_eq!(workflow_child_progress(&pool, request_scope, &owned.ready, &child).await.unwrap(),
                   Some((RequestStatus::Queued, false)));
        assert!(workflow_child_progress(&pool, request_scope, &owned.due, &child).await.unwrap().is_none());
        let sibling = RequestScope { client_ref: Some("sibling"), ..request_scope };
        assert!(workflow_child_progress(&pool, sibling, &owned.ready, &child).await.unwrap().is_none());
        let scope = Some(WorkerScope { account: &account, project: &project });
        let pins = json!({});
        let mut claimed = claim_runs(&pool, &pins, scope, 1).await.unwrap();
        let run = claimed.pop().unwrap();
        assert_eq!(run.id, owned.ready);
        assert!(checkpoint_run(&pool, Checkpoint {
            id: &run.id, lease: run.lease, status: "running", content: b"fixture", delay_seconds: 60,
            waiting_request: Some(&child),
        }).await.unwrap());
        assert!(claim_runs(&pool, &pins, scope, 1).await.unwrap().is_empty());

        sqlx::query("UPDATE gateway_requests SET uncertain_at = now() WHERE id = $1")
            .bind(child.as_str()).execute(&pool).await.unwrap();
        assert_eq!(workflow_child_progress(&pool, request_scope, &owned.ready, &child).await.unwrap(),
                   Some((RequestStatus::AwaitingReconciliation, false)));
        let (left, right) = tokio::join!(claim_runs(&pool, &pins, scope, 1), claim_runs(&pool, &pins, scope, 1));
        let mut resumed: Vec<_> = left.unwrap().into_iter().chain(right.unwrap()).collect();
        assert_eq!(resumed.len(), 1);
        let resumed = resumed.pop().unwrap();
        assert_eq!(resumed.id, run.id);
        assert_eq!(resumed.lease, run.lease + 1);
        assert!(!checkpoint_run(&pool, Checkpoint {
            id: &run.id, lease: run.lease, status: "running", content: b"stale", delay_seconds: 0,
            waiting_request: Some(&child),
        }).await.unwrap());

        // Completion can commit before the worker records the wait. That
        // checkpoint must make the run immediately eligible too.
        assert!(checkpoint_run(&pool, Checkpoint {
            id: &run.id, lease: resumed.lease, status: "running", content: b"fixture", delay_seconds: 60,
            waiting_request: Some(&child),
        }).await.unwrap());
        let resumed = claim_runs(&pool, &pins, scope, 1).await.unwrap().pop().unwrap();
        assert_eq!(resumed.id, run.id);

        sqlx::query("UPDATE gateway_requests SET uncertain_at = NULL WHERE id = $1")
            .bind(child.as_str()).execute(&pool).await.unwrap();
        assert!(checkpoint_run(&pool, Checkpoint {
            id: &run.id, lease: resumed.lease, status: "running", content: b"fixture", delay_seconds: 0,
            waiting_request: Some(&child),
        }).await.unwrap());
        // A schema-224 worker can claim the row without consulting the hint.
        sqlx::query("UPDATE workflow_runs SET lease = lease + 1 WHERE id = $1")
            .bind(run.id.as_str()).execute(&pool).await.unwrap();
        let again = claim_runs(&pool, &pins, scope, 1).await.unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].id, run.id);
        assert_eq!(again[0].lease, resumed.lease + 2);
    }

    #[tokio::test]
    async fn renewals_fence_expired_advances_and_leave_checkpoint_schedules_intact() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        let owned = fixture(&pool, &account, &project).await;
        let scope = Some(WorkerScope { account: &account, project: &project });
        let pins = json!({});
        let run = claim_runs(&pool, &pins, scope, 1).await.unwrap().pop().unwrap();
        let seconds_left = async || {
            sqlx::query_scalar::<_, f64>(
                "SELECT extract(epoch FROM next_at - clock_timestamp())::float8 FROM workflow_runs WHERE id = $1",
            ).bind(run.id.as_str()).fetch_one(&pool).await.unwrap()
        };
        assert!((0.0..=8.0).contains(&seconds_left().await));

        let mut blocker = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM workflow_runs WHERE id = $1 FOR NO KEY UPDATE")
            .bind(run.id.as_str()).fetch_one(&mut *blocker).await.unwrap();
        let renewal = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            renew_run_lease(&pool, &run.id, run.lease, run.revision),
        ).await.expect("a heartbeat must skip a workflow row locked by admission").unwrap();
        assert_eq!(renewal, LeaseRenewal::Busy);
        assert_eq!(
            renew_run_lease(&pool, &run.id, run.lease, run.revision + 1).await.unwrap(),
            LeaseRenewal::Lost,
        );
        blocker.rollback().await.unwrap();

        sqlx::query("UPDATE workflow_runs SET next_at = clock_timestamp() + interval '2 seconds' WHERE id = $1")
            .bind(run.id.as_str()).execute(&pool).await.unwrap();
        assert_eq!(renew_run_lease(&pool, &run.id, run.lease, run.revision).await.unwrap(), LeaseRenewal::Renewed);
        assert!(seconds_left().await > 2.0);
        assert!(claim_runs(&pool, &pins, scope, 1).await.unwrap().is_empty());

        let checkpoint = Checkpoint {
            id: &owned.ready, lease: run.lease, status: "running", content: b"fixture", delay_seconds: 30,
            waiting_request: None,
        };
        assert!(checkpoint_run(&pool, checkpoint).await.unwrap());
        assert_eq!(renew_run_lease(&pool, &run.id, run.lease, run.revision).await.unwrap(), LeaseRenewal::Lost);
        assert!(seconds_left().await > 8.0);

        sqlx::query("UPDATE workflow_runs SET next_at = clock_timestamp() - interval '1 second' WHERE id = $1")
            .bind(run.id.as_str()).execute(&pool).await.unwrap();
        assert_eq!(renew_run_lease(&pool, &run.id, run.lease, run.revision + 1).await.unwrap(), LeaseRenewal::Lost);
        let replacement = claim_runs(&pool, &pins, scope, 1).await.unwrap().pop().unwrap();
        assert_eq!(replacement.id, run.id);
        assert_eq!(replacement.lease, run.lease + 1);
        assert_eq!(renew_run_lease(&pool, &run.id, run.lease, replacement.revision).await.unwrap(), LeaseRenewal::Lost);
    }

    #[tokio::test]
    async fn a_continuation_checkpoints_progress_and_keeps_one_live_owner() {
        use super::super::checkpoint_run_continuation;

        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        fixture(&pool, &account, &project).await;
        let scope = Some(WorkerScope { account: &account, project: &project });
        let pins = json!({});
        let run = claim_runs(&pool, &pins, scope, 1).await.unwrap().pop().unwrap();

        let revision = checkpoint_run_continuation(&pool, &run.id, run.lease, run.revision, b"progress")
            .await.unwrap().unwrap();
        assert_eq!(revision, run.revision + 1);
        assert!(checkpoint_run_continuation(&pool, &run.id, run.lease, run.revision, b"stale")
            .await.unwrap().is_none());
        assert_eq!(renew_run_lease(&pool, &run.id, run.lease, run.revision).await.unwrap(), LeaseRenewal::Lost);
        assert_eq!(renew_run_lease(&pool, &run.id, run.lease, revision).await.unwrap(), LeaseRenewal::Renewed);
        assert!(claim_runs(&pool, &pins, scope, 1).await.unwrap().is_empty());

        sqlx::query("UPDATE workflow_runs SET next_at = clock_timestamp() - interval '1 second' WHERE id = $1")
            .bind(run.id.as_str()).execute(&pool).await.unwrap();
        let replacement = claim_runs(&pool, &pins, scope, 1).await.unwrap().pop().unwrap();
        assert_eq!(replacement.id, run.id);
        assert_eq!(replacement.lease, run.lease + 1);
        assert_eq!(replacement.revision, revision);
        assert_eq!(replacement.content.as_deref(), Some(&b"progress"[..]));
        assert!(checkpoint_run_continuation(&pool, &run.id, run.lease, revision, b"stale")
            .await.unwrap().is_none());
    }

    #[tokio::test]
    async fn child_bundle_commits_once_or_rolls_back_the_entire_write() {
        use crate::gateway_requests::{
            insert_child_submission, AdmissionKey, NewGatewayRequest, NewProviderRun, RequestCorrelation,
        };
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        fixture(&pool, &account, &project).await;
        let worker = Some(WorkerScope { account: &account, project: &project });
        let parent = claim_runs(&pool, &json!({}), worker, 1).await.unwrap().pop().unwrap();
        let scope = RequestScope { account: &account, project: &project, client_ref: None };
        let mut tx = pool.begin().await.unwrap();
        assert_eq!(submission_limits::consume(&mut tx, &account).await.unwrap(), 0);
        tx.commit().await.unwrap();
        sqlx::query("UPDATE gateway_submission_limits SET credit=60000000, refilled_at=now()+interval '1h' WHERE account_id=$1")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        // Every failed commit must release the credit for the next attempt.
        for (case, expected) in [
            ("lease", Some("TCA04")), ("scope", Some("TCA04")), ("expired", Some("TCA04")),
            ("quote", Some("TCA05")), ("valid", None), ("exhausted", Some("TCA01")),
        ] {
            let mut tx = pool.begin().await.unwrap();
            assert!(crate::workflows::lock_child_admission(&mut *tx, scope, &parent.id, parent.lease).await.unwrap().is_some());
            let id = GatewayRequestId::generate();
            let other = GatewayRequestId::generate();
            let digest = format!("{:0>64}", id.as_str());
            let lease = if case == "lease" { parent.lease - 1 } else { parent.lease };
            let child_scope = RequestScope { client_ref: (case == "scope").then_some("wrong-client"), ..scope };
            let quote = json!({});
            let receipt = |request| NewGatewayRequest {
                id: request,
                key: AdmissionKey { scope: child_scope, actor_id: parent.id.as_str(), idempotency_digest: &digest },
                admitting_key_id: None, client_ref: None, intent_digest: &digest,
                model: "fixture", offer_id: "fixture", provider: "openai", quote: &quote,
                adapter: "openai_compatible_chat", estimated_usd_nanos: 0, budget_reserved_usd_nanos: 0,
                app_ref: None, webhook_subscription: None, mock_latency_ms: None, workflow_budget_month_start: None,
                workflow_app_id: None, client_budget: None, credential: None, routing_decision_us: None,
                chat_session_group_id: None,
                correlation: RequestCorrelation {
                    trace_id: "11111111111111111111111111111111", admission_span_id: "2222222222222222", caller: None,
                },
            };
            let job = |request| NewProviderRun {
                request, binding_digest: &digest, upstream_model: "fixture", payload: b"synthetic",
                approved_fallback_targets: None, chat_session_digest: None, tool_quality_cohort: None,
            };
            let deadline = (case == "quote").then(|| chrono::Utc::now() - chrono::Duration::seconds(5));
            let wrong = WorkflowRunId::generate();
            assert!(insert_child_submission(&mut tx, receipt(&id), job(&id), &wrong, lease, deadline).await.is_err());
            assert!(insert_child_submission(&mut tx, receipt(&id), job(&other), &parent.id, lease, deadline).await.is_err());
            assert!(insert_child_submission(&mut tx, receipt(&id), job(&id), &parent.id, lease, deadline).await.unwrap());
            assert!(!insert_child_submission(&mut tx, receipt(&other), job(&other), &parent.id, lease, deadline).await.unwrap());
            if case == "expired" {
                sqlx::query("UPDATE workflow_runs SET next_at=clock_timestamp()-interval '1s' WHERE id=$1")
                    .bind(parent.id.as_str()).execute(&mut *tx).await.unwrap();
            }
            if let Some(code) = expected {
                let error = tx.commit().await.unwrap_err();
                assert_eq!(error.as_database_error().unwrap().code().as_deref(), Some(code), "{case}");
            } else {
                tx.commit().await.unwrap();
            }
            for request in [&id, &other] {
                let saved = expected.is_none() && request == &id;
                let result: (bool, bool, bool) = sqlx::query_as(
                    "SELECT EXISTS(SELECT FROM gateway_requests WHERE id=$1),
                            EXISTS(SELECT FROM gateway_provider_runs WHERE request_id=$1),
                            EXISTS(SELECT FROM gateway_submission_commit_checks WHERE receipt_id=$1)",
                ).bind(request.as_str()).fetch_one(&pool).await.unwrap();
                assert_eq!(result, (saved, saved, false), "{case}");
            }
        }
    }

    #[tokio::test]
    async fn child_admission_debits_credit_only_with_a_committed_live_lease() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        let owned = fixture(&pool, &account, &project).await;
        let scope = RequestScope { account: &account, project: &project, client_ref: None };
        let worker_scope = Some(WorkerScope { account: &account, project: &project });
        let run = claim_runs(&pool, &json!({}), worker_scope, 1).await.unwrap().pop().unwrap();
        assert_eq!(run.id, owned.ready);

        async fn initialize_credit(pool: &PgPool, account: &AccountId) -> i64 {
            let mut tx = pool.begin().await.unwrap();
            let result = submission_limits::consume(&mut tx, account).await.unwrap();
            tx.commit().await.unwrap();
            result
        }
        let (left, right) = tokio::join!(initialize_credit(&pool, &account), initialize_credit(&pool, &account));
        assert_eq!((left, right), (0, 0));
        sqlx::query("UPDATE gateway_submission_limits SET credit = 60000000, refilled_at = now() + interval '1 hour'
                     WHERE account_id = $1").bind(account.as_str()).execute(&pool).await.unwrap();

        for (lease, client_ref) in [(run.lease - 1, None), (run.lease, Some("other-client"))] {
            let mut tx = pool.begin().await.unwrap();
            let mismatched = RequestScope { client_ref, ..scope };
            assert!(crate::workflows::lock_child_admission(&mut *tx, mismatched, &run.id, lease).await.unwrap().is_none());
            assert_eq!(submission_limits::consume_workflow_child(&mut tx, mismatched, &run.id, lease).await.unwrap(), None);
            tx.rollback().await.unwrap();
        }

        let mut tx = pool.begin().await.unwrap();
        assert!(crate::workflows::lock_child_admission(&mut *tx, scope, &run.id, run.lease).await.unwrap().is_some());
        let account_unlocked: Option<String> = sqlx::query_scalar(
            "SELECT id FROM accounts WHERE id = $1 FOR UPDATE SKIP LOCKED",
        ).bind(account.as_str()).fetch_optional(&pool).await.unwrap();
        assert!(account_unlocked.is_none());
        assert_eq!(submission_limits::consume_workflow_child(&mut tx, scope, &run.id, run.lease).await.unwrap(), Some(0));
        tx.commit().await.unwrap();

        let mut tx = pool.begin().await.unwrap();
        assert_eq!(submission_limits::consume_workflow_child(&mut tx, scope, &run.id, run.lease).await.unwrap(), Some(1));
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn ready_claims_respect_scope_and_reconcile_a_missed_child_wake() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        let owned = fixture(&pool, &account, &project).await;
        let child = GatewayRequestId::generate();
        sqlx::query("INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest,
                         intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
                     VALUES ($1, $2, $3, $4, repeat('5', 64), repeat('5', 64),
                             'fixture', 'fixture', 'fixture', '{}', 'connector_queue', 0)")
            .bind(child.as_str()).bind(account.as_str()).bind(project.as_str()).bind(owned.ready.as_str())
            .execute(&pool).await.unwrap();
        let scope = Some(WorkerScope { account: &account, project: &project });
        {
            use crate::gateway_requests::AdmissionKey;
            use crate::gateway_routing_policies::{child_admission, ChildOpening};
            let digest = "5".repeat(64);
            let request_scope = RequestScope { account: &account, project: &project, client_ref: None };
            let key = AdmissionKey { scope: request_scope, actor_id: owned.ready.as_str(), idempotency_digest: &digest };
            let mut tx = pool.begin().await.unwrap();
            assert!(matches!(child_admission(&mut tx, key, true).await.unwrap(), ChildOpening::Existing));
            for other in [
                AdmissionKey { scope: RequestScope { client_ref: Some("other"), ..request_scope }, ..key },
                AdmissionKey { actor_id: "other", ..key },
                AdmissionKey { idempotency_digest: "other", ..key },
            ] {
                assert!(matches!(child_admission(&mut tx, other, true).await.unwrap(), ChildOpening::Open(..)));
            }
            tx.rollback().await.unwrap();
        }
        let neighbor = GatewayProjectId::generate();
        let other = Some(WorkerScope { account: &account, project: &neighbor });
        let pins = json!({});
        assert!(claim_ready_runs(&pool, &pins, other, 1).await.unwrap().is_empty());
        assert!(claim_ready_runs(&pool, &pins, scope, 0).await.unwrap().is_empty());
        let run = claim_ready_runs(&pool, &pins, scope, 1).await.unwrap().pop().unwrap();
        assert_eq!(run.id, owned.ready);
        assert!(checkpoint_run(&pool, Checkpoint {
            id: &run.id, lease: run.lease, status: "running", content: b"fixture", delay_seconds: 0,
            waiting_request: Some(&child),
        }).await.unwrap());
        assert!(claim_ready_runs(&pool, &pins, scope, 1).await.unwrap().is_empty());
        assert!(claim_runs(&pool, &pins, scope, 1).await.unwrap().is_empty());
        let mut blocker = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM workflow_runs WHERE id = $1 FOR UPDATE")
            .bind(run.id.as_str()).fetch_one(&mut *blocker).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2),
            sqlx::query("UPDATE gateway_requests SET uncertain_at = now() WHERE id = $1")
                .bind(child.as_str()).execute(&pool),
        ).await.unwrap().unwrap();
        blocker.rollback().await.unwrap();
        assert!(claim_ready_runs(&pool, &pins, scope, 1).await.unwrap().is_empty());
        let recovered = claim_runs(&pool, &pins, scope, 1).await.unwrap().pop().unwrap();
        assert_eq!(recovered.id, run.id);
        assert_eq!(recovered.lease, run.lease + 1);
        assert!(claim_ready_runs(&pool, &pins, scope, 1).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn terminal_child_wakes_an_overdue_parent_for_one_ready_worker() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        let owned = fixture(&pool, &account, &project).await;
        let child = GatewayRequestId::generate();
        sqlx::query("INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest,
                         intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
                     VALUES ($1, $2, $3, $4, repeat('5', 64), repeat('5', 64),
                             'fixture', 'fixture', 'fixture', '{}', 'connector_queue', 0)")
            .bind(child.as_str()).bind(account.as_str()).bind(project.as_str()).bind(owned.ready.as_str())
            .execute(&pool).await.unwrap();
        let scope = Some(WorkerScope { account: &account, project: &project });
        let pins = json!({});
        let run = claim_runs(&pool, &pins, scope, 1).await.unwrap().pop().unwrap();
        assert!(checkpoint_run(&pool, Checkpoint {
            id: &run.id, lease: run.lease, status: "running", content: b"fixture", delay_seconds: 0,
            waiting_request: Some(&child),
        }).await.unwrap());
        sqlx::query("UPDATE gateway_requests SET uncertain_at = now() WHERE id = $1")
            .bind(child.as_str()).execute(&pool).await.unwrap();
        let (a, b) = tokio::join!(
            claim_ready_runs(&pool, &pins, scope, 1),
            claim_ready_runs(&pool, &pins, scope, 1),
        );
        let mut resumed: Vec<_> = a.unwrap().into_iter().chain(b.unwrap()).collect();
        assert_eq!(resumed.len(), 1);
        let row = resumed.pop().unwrap();
        assert_eq!(row.id, run.id);
        assert_eq!(row.lease, run.lease + 1);
    }
}
