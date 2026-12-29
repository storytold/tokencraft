use ids::{AccountId, GatewayPrincipalId, GatewayProjectId};
use sqlx::{PgConnection, PgExecutor};

use super::PolicyRow;
use crate::gateway_requests::AdmissionKey;
use crate::gateway_projects::principal_budget::BudgetPeriod;

pub async fn current<'e>(
    exec: impl PgExecutor<'e>,
    account: &AccountId,
    project: Option<&GatewayProjectId>,
) -> sqlx::Result<Vec<PolicyRow>> {
    sqlx::query_as!(
        PolicyRow,
        r#"(SELECT revision AS "revision!", policy AS "policy!", project_id FROM gateway_routing_policies
          WHERE account_id = $1 AND project_id IS NULL ORDER BY revision DESC LIMIT 1)
         UNION ALL
         (SELECT revision, policy, project_id FROM gateway_routing_policies
          WHERE account_id = $1 AND project_id = $2 ORDER BY revision DESC LIMIT 1)"#,
        account.as_str(),
        project.map(GatewayProjectId::as_str),
    )
    .fetch_all(exec)
    .await
}

/// Read both inputs while admission holds the account's shared lock.
pub async fn current_for_principal(
    conn: &mut PgConnection,
    account: &AccountId,
    project: &GatewayProjectId,
    principal: &GatewayPrincipalId,
) -> sqlx::Result<(Vec<PolicyRow>, Option<(i64, BudgetPeriod)>)> {
    let rows = sqlx::query!(
        r#"SELECT policies.revision AS "revision?", policies.policy AS "policy?", policies.project_id,
                  budget.monthly_budget_limit_usd_nanos AS "limit?", budget.budget_period AS "period?: BudgetPeriod"
           FROM (VALUES (1)) AS scope(n)
           LEFT JOIN (
             (SELECT revision, policy, project_id FROM gateway_routing_policies
              WHERE account_id = $1 AND project_id IS NULL ORDER BY revision DESC LIMIT 1)
             UNION ALL
             (SELECT revision, policy, project_id FROM gateway_routing_policies
              WHERE account_id = $1 AND project_id = $2 ORDER BY revision DESC LIMIT 1)
           ) policies ON true
           LEFT JOIN gateway_service_principals budget
             ON (budget.account_id, budget.project_id, budget.id) = ($1, $2, $3)
             AND budget.revoked_at IS NULL"#,
        account.as_str(), project.as_str(), principal.as_str(),
    )
    .fetch_all(conn)
    .await?;
    let budget = rows.first().and_then(|row| row.limit.zip(row.period));
    let policies = rows.into_iter().filter_map(|row| {
        Some(PolicyRow { revision: row.revision?, policy: row.policy?, project_id: row.project_id })
    }).collect();
    Ok((policies, budget))
}

#[derive(sqlx::FromRow)]
pub struct ScopedPolicyRow {
    pub account_id: AccountId,
    pub scope_project_id: GatewayProjectId,
    #[sqlx(flatten)]
    pub row: PolicyRow,
}

pub async fn current_for_projects(
    conn: &mut PgConnection,
    projects: &[(&AccountId, &GatewayProjectId)],
) -> sqlx::Result<Vec<ScopedPolicyRow>> {
    let (accounts, projects): (Vec<_>, Vec<_>) = projects.iter()
        .map(|(account, project)| (account.as_str(), project.as_str()))
        .unzip();
    sqlx::query_as(
        r#"SELECT scope.account_id, scope.project_id AS scope_project_id,
                  current.revision, current.policy, current.project_id
             FROM unnest($1::text[], $2::text[]) AS scope(account_id, project_id)
             CROSS JOIN LATERAL (
                 (SELECT revision, policy, project_id FROM gateway_routing_policies
                  WHERE account_id = scope.account_id AND project_id IS NULL
                  ORDER BY revision DESC LIMIT 1)
                 UNION ALL
                 (SELECT revision, policy, project_id FROM gateway_routing_policies
                  WHERE account_id = scope.account_id AND project_id = scope.project_id
                  ORDER BY revision DESC LIMIT 1)
             ) current"#,
    )
    .bind(accounts)
    .bind(projects)
    .fetch_all(conn)
    .await
}

/// Hints for one admission only. Dispatch must still enforce current controls.
pub struct AdmissionRouting {
    pub holds: Vec<crate::gateway_dispatch_controls::HeldOffer>,
    pub cooldowns: Option<Vec<crate::gateway_requests::queue_cooldowns::QueueCooldown>>,
}

pub type ProjectInputs = (Vec<PolicyRow>, Option<(i64, BudgetPeriod)>, AdmissionRouting, bool);

pub enum ProjectOpening {
    Inactive,
    Existing,
    Paused,
    Open(ProjectInputs),
}

/// Serialize an ordinary project-key admission and load its scoped inputs
/// after the lock wait. Replay and final write authorization stay with the API.
pub async fn open_project_inputs(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    key: crate::gateway_requests::AdmissionKey<'_>,
    principal: &GatewayPrincipalId,
    credential: &ids::GatewayProjectKeyId,
    include_queue: bool,
) -> sqlx::Result<ProjectOpening> {
    let rows = sqlx::query!(
        r#"SELECT outcome AS "state!", policy_revision, policy_body, policy_project,
                  principal_limit, principal_period AS "period?: BudgetPeriod", key_uncapped,
                  held_offer, cooldown_binding, cooldown_model, control_until
           FROM public.gateway_open_project_inputs($1,$2,$3,$4,$5,$6,$7,$8)"#,
        key.scope.account.as_str(), key.scope.project.as_str(), key.actor_id,
        key.idempotency_digest, key.scope.client_ref, principal.as_str(), credential.as_str(), include_queue,
    ).fetch_all(&mut **tx).await?;
    if let [row] = &rows[..] {
        match row.state.as_str() {
            "inactive" => return Ok(ProjectOpening::Inactive),
            "existing" => return Ok(ProjectOpening::Existing),
            "paused" => return Ok(ProjectOpening::Paused),
            _ => {}
        }
    }
    let invalid = || sqlx::Error::Protocol("incomplete project admission inputs".into());
    let mut policies = Vec::with_capacity(2);
    let mut routing = AdmissionRouting { holds: Vec::new(), cooldowns: include_queue.then(Vec::new) };
    let mut principal = None;
    for row in rows {
        if row.state != "open" {
            return Err(invalid());
        }
        if let Some(uncapped) = row.key_uncapped {
            if principal.is_some() || (row.principal_limit.is_some() && row.period.is_none()) {
                return Err(invalid());
            }
            principal = Some((row.principal_limit.zip(row.period), uncapped));
        } else if let Some(revision) = row.policy_revision {
            policies.push(PolicyRow {
                revision, project_id: row.policy_project, policy: row.policy_body.ok_or_else(invalid)?,
            });
        } else {
            let until = row.control_until.ok_or_else(invalid)?;
            if let Some(offer_id) = row.held_offer {
                routing.holds.push(crate::gateway_dispatch_controls::HeldOffer { offer_id, resume_at: until });
            } else {
                routing.cooldowns.as_mut().ok_or_else(invalid)?.push(crate::gateway_requests::queue_cooldowns::QueueCooldown {
                    binding_digest: row.cooldown_binding.ok_or_else(invalid)?,
                    upstream_model: row.cooldown_model.ok_or_else(invalid)?,
                    available_after: until,
                });
            }
        }
    }
    let (budget, uncapped) = principal.ok_or_else(invalid)?;
    Ok(ProjectOpening::Open((policies, budget, routing, uncapped)))
}

/// Read the latest scoped policy, principal budget, and routing signals in
/// one snapshot AFTER the admission lock. A union keeps independent rows from
/// multiplying each other. A missing or inactive credential is never uncapped.
pub async fn project_admission(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account: &AccountId,
    project: &GatewayProjectId,
    principal: &GatewayPrincipalId,
    key: &ids::GatewayProjectKeyId,
    include_queue: bool,
) -> sqlx::Result<(Vec<PolicyRow>, Option<(i64, BudgetPeriod)>, AdmissionRouting, bool)> {
    admission_inputs(tx, account, project, Some((principal, key)), None, include_queue).await?
        .ok_or_else(|| sqlx::Error::Protocol("unexpected child replay marker".into()))
}

pub enum ChildOpening {
    Existing,
    Open(Vec<PolicyRow>, AdmissionRouting),
}

/// Issue in a fresh snapshot AFTER locking the policy barrier and parent lease.
/// A positive marker still requires the normal authorized replay and intent check.
/// The common new-child path needs no separate receipt round trip.
pub async fn child_admission(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    key: AdmissionKey<'_>,
    include_queue: bool,
) -> sqlx::Result<ChildOpening> {
    match admission_inputs(tx, key.scope.account, key.scope.project, None, Some(key), include_queue).await? {
        None => Ok(ChildOpening::Existing),
        Some((rows, _, routing, _)) => Ok(ChildOpening::Open(rows, routing)),
    }
}

async fn admission_inputs(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account: &AccountId,
    project: &GatewayProjectId,
    credential: Option<(&GatewayPrincipalId, &ids::GatewayProjectKeyId)>,
    child: Option<AdmissionKey<'_>>,
    include_queue: bool,
) -> sqlx::Result<Option<ProjectInputs>> {
    let rows = sqlx::query!(
        r#"SELECT NULL::int AS "revision?", NULL::jsonb AS "policy?", NULL::text AS "project_id?",
                  p.monthly_budget_limit_usd_nanos AS "cap?", p.budget_period AS "period?: BudgetPeriod",
                  EXISTS (
                    SELECT 1 FROM gateway_project_keys k
                    WHERE (k.account_id, k.project_id, k.principal_id, k.id) =
                          (p.account_id, p.project_id, p.id, $4)
                      AND k.revoked_at IS NULL AND k.expires_at > clock_timestamp()
                      AND k.budget_limit_usd_nanos IS NULL
                  ) AS "uncapped!",
                  NULL::text AS "offer_id?", NULL::text AS "binding?", NULL::text AS "model?",
                  NULL::timestamptz AS "until?", false AS "existing!"
           FROM gateway_service_principals p
           WHERE (p.account_id, p.project_id, p.id) = ($1, $2, $3) AND p.revoked_at IS NULL
           UNION ALL
           SELECT revision, policy, project_id, NULL, NULL, false, NULL, NULL, NULL, NULL, false
           FROM (
             (SELECT revision, policy, project_id FROM gateway_routing_policies
              WHERE account_id = $1 AND project_id IS NULL ORDER BY revision DESC LIMIT 1)
             UNION ALL
             (SELECT revision, policy, project_id FROM gateway_routing_policies
              WHERE account_id = $1 AND project_id = $2 ORDER BY revision DESC LIMIT 1)
           ) policies
           UNION ALL
           SELECT NULL, NULL, NULL, NULL, NULL, false, offer_id, NULL, NULL, max(resume_at), false
           FROM gateway_dispatch_offer_holds
           WHERE account_id = $1 AND (project_id IS NULL OR project_id = $2) AND resume_at > statement_timestamp()
           GROUP BY offer_id
           UNION ALL
           SELECT NULL, NULL, NULL, NULL, NULL, false, NULL, binding_digest, upstream_model, available_after, false
           FROM gateway_queue_cooldowns
           WHERE $5 AND account_id = $1 AND project_id = $2 AND available_after > statement_timestamp()
           UNION ALL
           SELECT NULL, NULL, NULL, NULL, NULL, false, NULL, NULL, NULL, NULL, true
           FROM gateway_requests
           WHERE account_id = $1 AND project_id = $2 AND actor_id = $6 AND idempotency_digest = $7
             AND ($8::text IS NULL OR client_ref = $8)"#,
        account.as_str(), project.as_str(), credential.map(|(p, _)| p.as_str()),
        credential.map(|(_, k)| k.as_str()), include_queue,
        child.map(|k| k.actor_id), child.map(|k| k.idempotency_digest), child.and_then(|k| k.scope.client_ref),
    )
    .fetch_all(&mut **tx)
    .await?;
    if rows.iter().any(|row| row.existing) {
        return Ok(None);
    }
    let mut policies = Vec::new();
    let mut routing = AdmissionRouting { holds: Vec::new(), cooldowns: include_queue.then(Vec::new) };
    let mut budget = None;
    let mut uncapped = false;
    for row in rows {
        if let Some(revision) = row.revision {
            let policy = row.policy.ok_or_else(|| sqlx::Error::Protocol("missing routing policy".into()))?;
            policies.push(PolicyRow { revision, policy, project_id: row.project_id });
        } else if let Some(until) = row.until {
            if let Some(offer_id) = row.offer_id {
                routing.holds.push(crate::gateway_dispatch_controls::HeldOffer { offer_id, resume_at: until });
            } else if let Some((binding_digest, upstream_model)) = row.binding.zip(row.model) {
                routing.cooldowns.get_or_insert_with(Vec::new).push(crate::gateway_requests::queue_cooldowns::QueueCooldown {
                    binding_digest, upstream_model, available_after: until,
                });
            } else {
                return Err(sqlx::Error::Protocol("missing routing control".into()));
            }
        } else {
            budget = row.cap.zip(row.period);
            uncapped = row.uncapped;
        }
    }
    Ok(Some((policies, budget, routing, uncapped)))
}

#[cfg(test)]
mod admission_input_tests {
    use super::*;
    use crate::{gateway_projects::credential_budget::{self, Credential}, gateway_routing_policies as policy};
    use ids::GatewayProjectKeyId;

    #[tokio::test]
    async fn admission_matches_scoped_reads_and_excludes_changes_during_the_lock() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let sibling = GatewayProjectId::generate();
        let principal = GatewayPrincipalId::generate();
        let key = GatewayProjectKeyId::generate();
        let mut setup = pool.begin().await.unwrap();
        let conn = &mut *setup;
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'controls', 'active')")
            .bind(account.as_str()).execute(&mut *conn).await.unwrap();
        for id in [&project, &sibling] {
            sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, $1)")
                .bind(id.as_str()).bind(account.as_str()).execute(&mut *conn).await.unwrap();
        }
        sqlx::query("INSERT INTO gateway_service_principals (id, account_id, project_id, name, scopes)
                     VALUES ($1, $2, $3, 'fixture', ARRAY['requests:submit'])")
            .bind(principal.as_str()).bind(account.as_str()).bind(project.as_str()).execute(&mut *conn).await.unwrap();
        sqlx::query("INSERT INTO gateway_project_keys (id, account_id, project_id, principal_id, key_prefix, key_hash, expires_at)
                     VALUES ($1, $2, $3, $4, 'fixture', $5, now() + interval '1 hour')")
            .bind(key.as_str()).bind(account.as_str()).bind(project.as_str()).bind(principal.as_str())
            .bind(format!("{:0>64}", key.as_str())).execute(&mut *conn).await.unwrap();
        sqlx::query("INSERT INTO gateway_dispatch_controls (account_id, revision, pause_all, paused_providers)
                    VALUES ($1, 1, false, '{}')").bind(account.as_str()).execute(&mut *conn).await.unwrap();
        sqlx::query("INSERT INTO gateway_dispatch_offer_holds (account_id, project_id, offer_id, resume_at)
                    VALUES ($1, NULL, 'a', now() + interval '1h'), ($1, $2, 'a', now() + interval '2h'),
                           ($1, $2, 'b', now() + interval '1h'), ($1, $3, 'c', now() + interval '1h'),
                           ($1, $2, 'd', now() - interval '1h')")
            .bind(account.as_str()).bind(project.as_str()).bind(sibling.as_str()).execute(&mut *conn).await.unwrap();
        sqlx::query("INSERT INTO gateway_queue_cooldowns (account_id, project_id, binding_digest, upstream_model, available_after)
                    VALUES ($1, $2, repeat('a',64), 'one', now() + interval '2h'),
                           ($1, $3, repeat('b',64), 'two', now() + interval '2h'),
                           ($1, $2, repeat('c',64), 'three', now() - interval '2h')")
            .bind(account.as_str()).bind(project.as_str()).bind(sibling.as_str()).execute(&mut *conn).await.unwrap();
        setup.commit().await.unwrap();
        let admission = crate::gateway_requests::AdmissionKey {
            scope: crate::gateway_requests::RequestScope { account: &account, project: &project, client_ref: None },
            actor_id: principal.as_str(), idempotency_digest: "fixture",
        };
        let mut tx = pool.begin().await.unwrap();
        let ProjectOpening::Open((packed_rows, packed_budget, packed, packed_key)) =
            open_project_inputs(&mut tx, admission, &principal, &key, true).await.unwrap() else { panic!() };
        assert!(packed_rows.is_empty() && packed_budget.is_none() && packed_key);
        assert_eq!(packed.cooldowns.unwrap()[0].upstream_model, "one");
        let (rows, budget, inputs, uncapped) = project_admission(&mut tx, &account, &project, &principal, &key, true).await.unwrap();
        assert!(rows.is_empty() && budget.is_none() && uncapped);
        let normalize = |rows: Vec<crate::gateway_dispatch_controls::HeldOffer>| {
            rows.into_iter().map(|h| (h.offer_id, h.resume_at)).collect::<std::collections::BTreeMap<_,_>>()
        };
        for queue in [true, false] {
            let ChildOpening::Open(rows, child) = child_admission(&mut tx, admission, queue).await.unwrap()
                else { panic!("unexpected replay") };
            assert!(rows.is_empty());
            assert_eq!(normalize(child.holds),
                normalize(crate::gateway_dispatch_controls::active_offer_holds(&mut *tx, &account, &project).await.unwrap()));
            if queue {
                let active = child.cooldowns.unwrap();
                assert_eq!(active.len(), 1);
                assert_eq!(active[0].upstream_model, "one");
            } else {
                assert!(child.cooldowns.is_none());
            }
        }
        assert_eq!(normalize(packed.holds),
            normalize(crate::gateway_dispatch_controls::active_offer_holds(&mut *tx, &account, &project).await.unwrap()));
        assert_eq!(inputs.holds.len(), 2);
        assert_eq!(normalize(inputs.holds),
            normalize(crate::gateway_dispatch_controls::active_offer_holds(&mut *tx, &account, &project).await.unwrap()));
        let cooldowns = inputs.cooldowns.unwrap();
        assert_eq!(cooldowns.len(), 1);
        assert_eq!(cooldowns[0].upstream_model, "one");
        assert!(project_admission(&mut tx, &account, &project, &principal, &key, false).await.unwrap().2.cooldowns.is_none());
        for (a, p, owner, k) in [
            (AccountId::generate(), project.clone(), principal.clone(), key.clone()),
            (account.clone(), sibling.clone(), principal.clone(), key.clone()),
            (account.clone(), project.clone(), GatewayPrincipalId::generate(), key.clone()),
            (account.clone(), project.clone(), principal.clone(), GatewayProjectKeyId::generate()),
        ] {
            assert!(!project_admission(&mut tx, &a, &p, &owner, &k, true).await.unwrap().3);
            let other = crate::gateway_requests::AdmissionKey {
                scope: crate::gateway_requests::RequestScope { account: &a, project: &p, client_ref: None },
                ..admission
            };
            let opening = open_project_inputs(&mut tx, other, &owner, &k, true).await.unwrap();
            if a == account {
                assert!(matches!(opening, ProjectOpening::Open((_, _, _, false))));
            } else {
                assert!(matches!(opening, ProjectOpening::Inactive));
            }
        }
        let mut edit = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL lock_timeout='150ms'").execute(&mut *edit).await.unwrap();
        let err = policy::lock_for_update(&mut *edit, &account).await.unwrap_err();
        assert_eq!(err.as_database_error().unwrap().code().as_deref(), Some("55P03"));
        edit.rollback().await.unwrap();
        tx.rollback().await.unwrap();
        let mut edit = pool.begin().await.unwrap();
        policy::lock_for_update(&mut *edit, &account).await.unwrap();
        for (p, rev) in [(None, 1), (Some(&project), 1), (Some(&project), 2), (Some(&sibling), 3)] {
            policy::insert(&mut *edit, &account, p, rev, &serde_json::json!({"number": rev}), &ids::UserId::generate()).await.unwrap();
        }
        let target = Credential::Project(&project, &key);
        let prev = credential_budget::find(&mut *edit, &account, target).await.unwrap().unwrap();
        assert!(credential_budget::update(&mut *edit, &account, target, prev.revision,
            Some(100_000_000), prev.period).await.unwrap());
        edit.commit().await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        policy::lock_for_admission(&mut *tx, &account).await.unwrap();
        let (rows, cap, _, uncapped) = project_admission(&mut tx, &account, &project, &principal, &key, false).await.unwrap();
        assert!(!uncapped);
        let (expected, old_cap) = current_for_principal(&mut tx, &account, &project, &principal).await.unwrap();
        assert_eq!(cap, old_cap);
        assert_eq!(rows.len(), 2);
        let normalize = |rows: Vec<PolicyRow>| rows.into_iter().map(|r| (r.project_id, (r.revision, r.policy)))
            .collect::<std::collections::BTreeMap<_,_>>();
        let ProjectOpening::Open((packed, packed_cap, inputs, packed_key)) =
            open_project_inputs(&mut tx, admission, &principal, &key, false).await.unwrap() else { panic!() };
        assert!(inputs.cooldowns.is_none() && !packed_key);
        assert_eq!(packed_cap, cap);
        let expected = normalize(expected);
        assert_eq!(normalize(packed), expected);
        assert_eq!(normalize(rows), expected);
        tx.rollback().await.unwrap();
    }
}
