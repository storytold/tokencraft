use super::{Scope, Workflow};
use ids::WorkflowId;

pub async fn find_workflow<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    scope: Scope<'_>,
) -> sqlx::Result<Option<Workflow>> {
    sqlx::query_as!(Workflow,
        r#"SELECT id AS "id: WorkflowId", title, draft, revision, active_version, paused FROM workflows WHERE account_id = $1 AND project_id = $2 AND id = $3"#,
        scope.account.as_str(), scope.project.as_str(), scope.workflow.as_str()
    )
    .fetch_optional(exec)
    .await
}

pub struct PublishedEndpoint {
    pub paused: bool,
    pub active_version: Option<i32>,
    pub draft_revision: Option<i64>,
    pub graph: Option<serde_json::Value>,
}

/// Project only the selected release, never the editable draft. Publication
/// can race validation, so create_or_replay_run must still recheck the version.
pub async fn published_endpoint<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    scope: Scope<'_>,
) -> sqlx::Result<Option<PublishedEndpoint>> {
    sqlx::query_as!(
        PublishedEndpoint,
        r#"SELECT w.paused, w.active_version, v.draft_revision AS "draft_revision?", v.graph AS "graph?"
           FROM workflows w
           LEFT JOIN workflow_versions v ON NOT w.paused
             AND (v.account_id, v.project_id, v.workflow_id, v.version)
               = (w.account_id, w.project_id, w.id, w.active_version)
           WHERE w.account_id = $1 AND w.project_id = $2 AND w.id = $3"#,
        scope.account.as_str(), scope.project.as_str(), scope.workflow.as_str(),
    )
    .fetch_optional(exec)
    .await
}

/// Admission already holds the account's shared policy lock. Fetch the
/// latest two revisions with the selected version, without projecting the
/// editable draft or duplicating the graph when both policies exist.
pub async fn published_admission(
    conn: &mut sqlx::PgConnection,
    scope: Scope<'_>,
) -> sqlx::Result<Option<(PublishedEndpoint, Vec<crate::gateway_routing_policies::PolicyRow>)>> {
    use crate::gateway_routing_policies::PolicyRow;
    let row = sqlx::query!(
        r#"SELECT w.paused, w.active_version, v.draft_revision AS "draft_revision?", v.graph AS "graph?",
                  org.revision AS "org_revision?", org.policy AS "org_policy?",
                  project.revision AS "project_revision?", project.policy AS "project_policy?"
           FROM workflows w
           LEFT JOIN workflow_versions v ON NOT w.paused
             AND (v.account_id, v.project_id, v.workflow_id, v.version)
               = (w.account_id, w.project_id, w.id, w.active_version)
           LEFT JOIN LATERAL (
               SELECT revision, policy FROM gateway_routing_policies
               WHERE account_id = w.account_id AND project_id IS NULL ORDER BY revision DESC LIMIT 1
           ) org ON v.version IS NOT NULL
           LEFT JOIN LATERAL (
               SELECT revision, policy FROM gateway_routing_policies
               WHERE account_id = w.account_id AND project_id = w.project_id ORDER BY revision DESC LIMIT 1
           ) project ON v.version IS NOT NULL
           WHERE w.account_id = $1 AND w.project_id = $2 AND w.id = $3"#,
        scope.account.as_str(), scope.project.as_str(), scope.workflow.as_str(),
    ).fetch_optional(conn).await?;
    let Some(row) = row else { return Ok(None) };
    let mut policies = Vec::with_capacity(2);
    for (revision, policy, project_id) in [
        (row.org_revision, row.org_policy, None),
        (row.project_revision, row.project_policy, Some(scope.project.as_str().to_owned())),
    ] {
        match (revision, policy) {
            (Some(revision), Some(policy)) => policies.push(PolicyRow { revision, policy, project_id }),
            (None, None) => {}
            _ => return Err(sqlx::Error::Protocol("incomplete workflow routing policy".into())),
        }
    }
    Ok(Some((PublishedEndpoint {
        paused: row.paused,
        active_version: row.active_version,
        draft_revision: row.draft_revision,
        graph: row.graph,
    }, policies)))
}

pub enum AppOpening {
    Missing,
    Existing(super::Replay),
    Paused,
    Open(PublishedEndpoint, Vec<crate::gateway_routing_policies::PolicyRow>),
}

/// Plain published workflow submissions. Reads are ordered after the account
/// and pause locks. The caller still rechecks write authority on every path.
pub async fn open_workflow_app(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    args: super::ReplayLookup<'_>,
) -> sqlx::Result<AppOpening> {
    use crate::gateway_routing_policies::PolicyRow;
    let row = sqlx::query!(
        r#"SELECT outcome AS "state!", replay_id AS "replay_id?: ids::WorkflowRunId", replay_version, replay_digest,
                  endpoint_paused, selected_version, selected_revision, selected_graph,
                  org_revision, org_policy, project_revision, project_policy
           FROM public.gateway_open_workflow_app($1, $2, $3, $4, $5)"#,
        args.scope.account.as_str(), args.scope.project.as_str(), args.scope.workflow.as_str(),
        args.actor, args.digest,
    ).fetch_one(&mut **tx).await?;
    let invalid = || sqlx::Error::Protocol("incomplete workflow admission inputs".into());
    match row.state.as_str() {
        "missing" => return Ok(AppOpening::Missing),
        "paused" => return Ok(AppOpening::Paused),
        "existing" => return Ok(AppOpening::Existing(super::Replay {
            id: row.replay_id.ok_or_else(invalid)?,
            version: row.replay_version,
            intent_digest: row.replay_digest.ok_or_else(invalid)?,
        })),
        "open" => {}
        _ => return Err(invalid()),
    }
    let mut policies = Vec::with_capacity(2);
    for (revision, policy, project_id) in [
        (row.org_revision, row.org_policy, None),
        (row.project_revision, row.project_policy, Some(args.scope.project.as_str().to_owned())),
    ] {
        match (revision, policy) {
            (Some(revision), Some(policy)) => policies.push(PolicyRow { revision, policy, project_id }),
            (None, None) => {}
            _ => return Err(invalid()),
        }
    }
    Ok(AppOpening::Open(PublishedEndpoint {
        paused: row.endpoint_paused.ok_or_else(invalid)?,
        active_version: row.selected_version,
        draft_revision: row.selected_revision,
        graph: row.selected_graph,
    }, policies))
}

#[cfg(test)]
mod published_tests {
    use super::*;
    use crate::workflows::{configure_endpoint, create_workflow, insert_version, EndpointChange, NewVersion, NewWorkflow};
    use ids::{AccountId, GatewayProjectId};

    #[tokio::test]
    async fn published_graph_is_scoped_and_never_substitutes_a_draft() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let workflow = WorkflowId::generate();
        let scope = Scope { account: &account, project: &project, workflow: &workflow };
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'publish test', 'active')")
            .bind(account.as_str()).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'publish test')")
            .bind(project.as_str()).bind(account.as_str()).execute(&mut *tx).await.unwrap();
        let draft = serde_json::json!({"draft": true});
        create_workflow(&mut *tx, NewWorkflow { scope, title: "test", draft: &draft, actor: "fixture" }).await.unwrap();
        let empty = published_endpoint(&mut *tx, scope).await.unwrap().unwrap();
        assert!(empty.active_version.is_none() && empty.graph.is_none());
        for version in [1, 2] {
            let graph = serde_json::json!({"version": version});
            insert_version(&mut *tx, NewVersion {
                scope, version, revision: i64::from(version), graph: &graph, actor: "fixture",
            }).await.unwrap();
            configure_endpoint(&mut *tx, EndpointChange { scope, version: Some(version), paused: false }).await.unwrap();
            let selected = published_endpoint(&mut *tx, scope).await.unwrap().unwrap();
            assert!(!selected.paused);
            assert_eq!(selected.active_version, Some(version));
            assert_eq!(selected.draft_revision, Some(i64::from(version)));
            assert_eq!(selected.graph, Some(graph));
        }
        let other = Scope { project: &GatewayProjectId::generate(), ..scope };
        assert!(published_endpoint(&mut *tx, other).await.unwrap().is_none());
        let other = Scope { account: &AccountId::generate(), ..scope };
        assert!(published_endpoint(&mut *tx, other).await.unwrap().is_none());
        configure_endpoint(&mut *tx, EndpointChange { scope, version: Some(2), paused: true }).await.unwrap();
        let paused = published_endpoint(&mut *tx, scope).await.unwrap().unwrap();
        assert!(paused.paused && paused.graph.is_none() && paused.draft_revision.is_none());
        assert_eq!(find_workflow(&mut *tx, scope).await.unwrap().unwrap().draft, draft);
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn app_opening_orders_account_replay_and_pause_and_hides_other_scopes() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let workflow = WorkflowId::generate();
        let run = ids::WorkflowRunId::generate();
        let scope = Scope { account: &account, project: &project, workflow: &workflow };
        let digest = "a".repeat(64);
        let lookup = || crate::workflows::ReplayLookup { scope, actor: "fixture", digest: &digest };
        let mut tx = pool.begin().await.unwrap();
        assert!(matches!(open_workflow_app(&mut tx, lookup()).await.unwrap(), AppOpening::Missing));
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1,'fixture','active')")
            .bind(account.as_str()).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'fixture')")
            .bind(project.as_str()).bind(account.as_str()).execute(&mut *tx).await.unwrap();
        create_workflow(&mut *tx, NewWorkflow {
            scope, title: "fixture", draft: &serde_json::json!({}), actor: "fixture",
        }).await.unwrap();
        let AppOpening::Open(empty, _) = open_workflow_app(&mut tx, lookup()).await.unwrap() else { panic!() };
        assert!(empty.graph.is_none() && empty.active_version.is_none());
        for other in [Scope { project: &GatewayProjectId::generate(), ..scope },
                      Scope { workflow: &WorkflowId::generate(), ..scope }] {
            let other = crate::workflows::ReplayLookup { scope: other, ..lookup() };
            assert!(matches!(open_workflow_app(&mut tx, other).await.unwrap(), AppOpening::Missing));
        }
        sqlx::query("INSERT INTO workflow_runs (id, account_id, project_id, workflow_id, actor_id,
                        draft_revision, idempotency_digest, intent_digest, graph)
                     VALUES ($1,$2,$3,$4,'fixture',1,$5,repeat('b',64),'{}')")
            .bind(run.as_str()).bind(account.as_str()).bind(project.as_str()).bind(workflow.as_str())
            .bind(&digest).execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE gateway_admission_control SET paused = TRUE WHERE singleton")
            .execute(&mut *tx).await.unwrap();
        let AppOpening::Existing(replay) = open_workflow_app(&mut tx, lookup()).await.unwrap() else { panic!() };
        assert_eq!(replay.id, run);
        assert_eq!(replay.intent_digest, "b".repeat(64));
        let other = crate::workflows::ReplayLookup { actor: "sibling", ..lookup() };
        assert!(matches!(open_workflow_app(&mut tx, other).await.unwrap(), AppOpening::Paused));
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn published_policy_inputs_match_separate_reads_and_exclude_other_projects() {
        use crate::gateway_routing_policies::{self as policy, PolicyRow};
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let sibling = GatewayProjectId::generate();
        let actor = ids::UserId::generate();
        let workflow = WorkflowId::generate();
        let scope = Scope { account: &account, project: &project, workflow: &workflow };
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'policy test', 'active')")
            .bind(account.as_str()).execute(&mut *tx).await.unwrap();
        for p in [&project, &sibling] {
            sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, $1)")
                .bind(p.as_str()).bind(account.as_str()).execute(&mut *tx).await.unwrap();
        }
        let draft = serde_json::json!({"draft": true});
        let graph = serde_json::json!({"draft": false});
        create_workflow(&mut *tx, NewWorkflow { scope, title: "test", draft: &draft, actor: "fixture" }).await.unwrap();
        let (empty, policies) = published_admission(&mut tx, scope).await.unwrap().unwrap();
        assert!(empty.graph.is_none() && policies.is_empty());
        insert_version(&mut *tx, NewVersion { scope, version: 1, revision: 1, graph: &graph, actor: "fixture" }).await.unwrap();
        configure_endpoint(&mut *tx, EndpointChange { scope, version: Some(1), paused: false }).await.unwrap();
        assert!(published_admission(&mut tx, scope).await.unwrap().unwrap().1.is_empty());
        assert!(published_admission(&mut tx, Scope { project: &sibling, ..scope }).await.unwrap().is_none());
        assert!(published_admission(&mut tx, Scope { account: &AccountId::generate(), ..scope }).await.unwrap().is_none());
        let normalize = |rows: Vec<PolicyRow>| {
            rows.into_iter().map(|r| (r.project_id, (r.revision, r.policy))).collect::<std::collections::BTreeMap<_, _>>()
        };
        let lookup = || crate::workflows::ReplayLookup { scope, actor: "fixture", digest: "probe" };
        for (target, rev, label) in [(Some(&sibling), 7, "other"), (Some(&project), 1, "first"),
                                     (None, 1, "org"), (Some(&project), 2, "new"), (None, 2, "org2")] {
            policy::insert(&mut *tx, &account, target, rev, &serde_json::json!({"label": label}), &actor).await.unwrap();
            let (selected, rows) = published_admission(&mut tx, scope).await.unwrap().unwrap();
            let separate = published_endpoint(&mut *tx, scope).await.unwrap().unwrap();
            let expected = policy::current(&mut *tx, &account, Some(&project)).await.unwrap();
            assert_eq!(selected.graph, Some(graph.clone()));
            assert_eq!(selected.graph, separate.graph);
            assert_eq!(selected.draft_revision, separate.draft_revision);
            assert_eq!(selected.active_version, separate.active_version);
            assert_eq!(rows.len(), expected.len());
            let AppOpening::Open(endpoint, packed) = open_workflow_app(&mut tx, lookup()).await.unwrap() else { panic!() };
            assert_eq!(endpoint.graph, selected.graph);
            assert_eq!(endpoint.draft_revision, selected.draft_revision);
            assert_eq!(endpoint.active_version, selected.active_version);
            let expected = normalize(expected);
            assert_eq!(normalize(packed), expected);
            assert_eq!(normalize(rows), expected);
        }
        configure_endpoint(&mut *tx, EndpointChange { scope, version: Some(1), paused: true }).await.unwrap();
        let (paused, hidden) = published_admission(&mut tx, scope).await.unwrap().unwrap();
        assert!(paused.paused && paused.graph.is_none() && hidden.is_empty());
        let AppOpening::Open(endpoint, hidden) = open_workflow_app(&mut tx, lookup()).await.unwrap() else { panic!() };
        assert!(endpoint.paused && endpoint.graph.is_none() && hidden.is_empty());
        tx.rollback().await.unwrap();
    }
}

#[cfg(test)]
mod pause_exchange_tests {
    use std::time::Duration;

    #[tokio::test]
    #[ignore = "changes admission state in a dedicated disposable test database"]
    async fn pause_waits_for_the_operator_and_holds_until_transaction_end() {
        let pool = db::test_fixtures::create_test_pool().await;
        let mut reader = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *reader).await.unwrap();
        let mut operator = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE public.gateway_admission_control IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *operator).await.unwrap();
        let was: bool = sqlx::query_scalar("SELECT paused FROM public.gateway_admission_control WHERE singleton")
            .fetch_one(&mut *operator).await.unwrap();
        sqlx::query("UPDATE public.gateway_admission_control SET paused = NOT paused WHERE singleton")
            .execute(&mut *operator).await.unwrap();
        let (pause, ()) = tokio::join!(db::admission_control::lock_and_read_pause(&mut reader), async {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let waits: bool = sqlx::query_scalar("SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))")
                        .bind(pid).fetch_one(&mut *operator).await.unwrap();
                    if waits { break; }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap();
            operator.commit().await.unwrap();
        });
        assert_eq!(pause.unwrap(), !was);
        let mut editing = pool.begin().await.unwrap();
        let err = sqlx::query("LOCK TABLE public.gateway_admission_control IN ACCESS EXCLUSIVE MODE NOWAIT")
            .execute(&mut *editing).await.unwrap_err();
        assert_eq!(err.as_database_error().unwrap().code().as_deref(), Some("55P03"));
        editing.rollback().await.unwrap();
        reader.rollback().await.unwrap();
        db::admission_control::set_paused(&pool, was).await.unwrap();
        let mut fresh = pool.begin().await.unwrap();
        assert_eq!(db::admission_control::lock_and_read_pause(&mut fresh).await.unwrap(), was);
        fresh.rollback().await.unwrap();
        let mut missing = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM public.gateway_admission_control WHERE singleton")
            .execute(&mut *missing).await.unwrap();
        assert!(matches!(db::admission_control::lock_and_read_pause(&mut missing).await, Err(sqlx::Error::RowNotFound)));
        missing.rollback().await.unwrap();
    }
}
