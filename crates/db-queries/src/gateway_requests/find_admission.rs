use ids::GatewayRequestId;
use sqlx::{PgConnection, PgExecutor};

use super::{Admission, RequestScope};

#[derive(Clone, Copy)]
pub struct AdmissionKey<'a> {
    pub scope: RequestScope<'a>,
    pub actor_id: &'a str,
    pub idempotency_digest: &'a str,
}

/// Serialize attempts for the same unique admission key across API replicas.
pub async fn lock_admission_key(
    conn: &mut PgConnection,
    key: AdmissionKey<'_>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "SELECT pg_advisory_xact_lock(hashtextextended(
            'gateway_request_admission:' || jsonb_build_array($1::text, $2::text, $3::text, $4::text)::text, 0))",
        key.scope.account.as_str(),
        key.scope.project.as_str(),
        key.actor_id,
        key.idempotency_digest,
    )
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn find_admission<'e, E: PgExecutor<'e>>(
    exec: E,
    key: AdmissionKey<'_>,
) -> sqlx::Result<Option<Admission>> {
    sqlx::query_as!(
        Admission,
        r#"SELECT id AS "id: GatewayRequestId", intent_digest, trace_id, quote->>'resolved_model' AS resolved_model,
                  quote->'context_compression' AS "context_compression?", quote->'tool_result_clipping' AS "tool_result_clipping?"
           FROM gateway_requests WHERE account_id = $1 AND project_id = $2 AND actor_id = $3 AND idempotency_digest = $4
             AND ($5::text IS NULL OR client_ref = $5)"#,
        key.scope.account.as_str(), key.scope.project.as_str(), key.actor_id, key.idempotency_digest, key.scope.client_ref,
    ).fetch_optional(exec).await
}

/// Use the writer's admission lock identity. Every multi-key reader takes
/// distinct locks in the same global order, even for reversed inputs.
pub async fn lock_receipt_keys(
    conn: &mut PgConnection,
    scope: RequestScope<'_>,
    actor_id: &str,
    digests: &[String],
) -> sqlx::Result<()> {
    sqlx::query!(
        r#"SELECT pg_advisory_xact_lock(locks.lock_id)
           FROM (
             SELECT DISTINCT hashtextextended(
               'gateway_request_admission:' || jsonb_build_array($1::text, $2::text, $3::text, digest)::text, 0
             ) AS lock_id FROM unnest($4::text[]) AS requested(digest)
           ) AS locks ORDER BY locks.lock_id"#,
        scope.account.as_str(), scope.project.as_str(), actor_id, digests,
    ).execute(conn).await?;
    Ok(())
}

/// Issue separately after the lock wait and authority recheck. READ COMMITTED
/// takes a new snapshot here, including a just-committed admission.
pub async fn find_receipt_keys(
    conn: &mut PgConnection,
    scope: RequestScope<'_>,
    actor_id: &str,
    digests: &[String],
) -> sqlx::Result<Vec<(String, GatewayRequestId)>> {
    let rows = sqlx::query!(
        r#"SELECT id AS "id!: GatewayRequestId", idempotency_digest AS "idempotency_digest!"
           FROM gateway_requests WHERE account_id = $1 AND project_id = $2 AND actor_id = $3
             AND idempotency_digest = ANY($4::text[]) AND ($5::text IS NULL OR client_ref = $5)"#,
        scope.account.as_str(), scope.project.as_str(), actor_id, digests, scope.client_ref,
    ).fetch_all(conn).await?;
    Ok(rows.into_iter().map(|row| (row.idempotency_digest, row.id)).collect())
}

pub enum KeyAdmission {
    Inactive,
    Existing,
    Paused,
    Open,
}

/// The caller still checks submission authority on replay and on new writes.
pub async fn open_key_admission(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    key: AdmissionKey<'_>,
) -> sqlx::Result<KeyAdmission> {
    let state = sqlx::query_scalar!(
        r#"SELECT public.gateway_open_key_admission($1, $2, $3, $4, $5) AS "state!""#,
        key.scope.account.as_str(), key.scope.project.as_str(), key.actor_id,
        key.idempotency_digest, key.scope.client_ref,
    ).fetch_one(&mut **tx).await?;
    match state.as_str() {
        "inactive" => Ok(KeyAdmission::Inactive),
        "existing" => Ok(KeyAdmission::Existing),
        "paused" => Ok(KeyAdmission::Paused),
        "open" => Ok(KeyAdmission::Open),
        _ => Err(sqlx::Error::Protocol("unknown key admission state".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ids::{AccountId, GatewayProjectId};
    use std::time::Duration;

    #[tokio::test]
    async fn receipt_group_waits_for_admission_and_keeps_scope() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let id = GatewayRequestId::generate();
        let digests = ["a", "b", "c", "d"].map(|c| c.repeat(64));
        let scope = RequestScope { account: &account, project: &project, client_ref: Some("alpha") };
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'batch fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'batch fixture')")
            .bind(project.as_str()).bind(account.as_str()).execute(&pool).await.unwrap();
        for commit in [false, true] {
            let mut writer = pool.begin().await.unwrap();
            let key = AdmissionKey { scope, actor_id: "fixture", idempotency_digest: &digests[2] };
            lock_admission_key(&mut writer, key).await.unwrap();
            sqlx::query(
                "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, client_ref,
                    idempotency_digest, intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
                 VALUES ($1, $2, $3, 'fixture', 'alpha', $4, $4, 'fixture', 'fixture', 'openai', '{}',
                         'openai_compatible_chat', 0)",
            ).bind(id.as_str()).bind(account.as_str()).bind(project.as_str()).bind(&digests[2])
                .execute(&mut *writer).await.unwrap();
            let mut reader = pool.begin().await.unwrap();
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *reader).await.unwrap();
            let (locks, ()) = tokio::join!(lock_receipt_keys(&mut reader, scope, "fixture", &digests), async {
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let blocked: bool = sqlx::query_scalar("SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))")
                            .bind(pid).fetch_one(&mut *writer).await.unwrap();
                        if blocked {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.unwrap();
                if commit {
                    writer.commit().await.unwrap();
                } else {
                    writer.rollback().await.unwrap();
                }
            });
            locks.unwrap();
            let matches = find_receipt_keys(&mut reader, scope, "fixture", &digests).await.unwrap();
            if commit {
                assert_eq!(matches, vec![(digests[2].clone(), id.clone())]);
                let other = GatewayProjectId::generate();
                for stranger in [RequestScope { project: &other, ..scope }, RequestScope { client_ref: Some("beta"), ..scope }] {
                    assert!(find_receipt_keys(&mut reader, stranger, "fixture", &digests).await.unwrap().is_empty());
                }
                assert!(find_receipt_keys(&mut reader, scope, "another", &digests).await.unwrap().is_empty());
            } else {
                assert!(matches.is_empty());
            }
            reader.rollback().await.unwrap();
        }
    }

    #[tokio::test]
    async fn key_admission_sees_a_legacy_writers_commit_after_waiting() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let id = GatewayRequestId::generate();
        let digest = format!("{:0>64}", id.as_str());
        let key = AdmissionKey {
            scope: RequestScope { account: &account, project: &project, client_ref: Some("alpha") },
            actor_id: "fixture",
            idempotency_digest: &digest,
        };
        let mut writer = pool.begin().await.unwrap();
        assert!(matches!(open_key_admission(&mut writer, key).await.unwrap(), KeyAdmission::Inactive));
        writer.rollback().await.unwrap();

        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'key fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'key fixture')")
            .bind(project.as_str()).bind(account.as_str()).execute(&pool).await.unwrap();
        let mut writer = pool.begin().await.unwrap();
        lock_admission_key(&mut writer, key).await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, client_ref,
                idempotency_digest, intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
             VALUES ($1, $2, $3, 'fixture', 'alpha', $4, $4, 'fixture', 'fixture', 'openai', '{}',
                     'openai_compatible_chat', 0)",
        ).bind(id.as_str()).bind(account.as_str()).bind(project.as_str()).bind(&digest)
            .execute(&mut *writer).await.unwrap();
        let mut retry = pool.begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *retry).await.unwrap();
        let (result, ()) = tokio::join!(open_key_admission(&mut retry, key), async {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let blocked: bool = sqlx::query_scalar("SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))")
                        .bind(pid).fetch_one(&mut *writer).await.unwrap();
                    if blocked {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap();
            writer.commit().await.unwrap();
        });
        assert!(matches!(result.unwrap(), KeyAdmission::Existing));
        assert_eq!(find_admission(&mut *retry, key).await.unwrap().unwrap().id, id);
        let other = AdmissionKey { scope: RequestScope { client_ref: Some("beta"), ..key.scope }, ..key };
        assert!(matches!(open_key_admission(&mut retry, other).await.unwrap(), KeyAdmission::Open));
        assert!(find_admission(&mut *retry, other).await.unwrap().is_none());
        retry.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn project_inputs_see_a_legacy_writers_commit_after_waiting() {
        use crate::gateway_routing_policies::{open_project_inputs, ProjectOpening};
        let principal = ids::GatewayPrincipalId::generate();
        let credential = ids::GatewayProjectKeyId::generate();
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let id = GatewayRequestId::generate();
        let digest = format!("{:0>64}", id.as_str());
        let key = AdmissionKey {
            scope: RequestScope { account: &account, project: &project, client_ref: Some("alpha") },
            actor_id: "fixture",
            idempotency_digest: &digest,
        };
        let mut writer = pool.begin().await.unwrap();
        assert!(matches!(open_project_inputs(&mut writer, key, &principal, &credential, true).await.unwrap(), ProjectOpening::Inactive));
        writer.rollback().await.unwrap();

        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'key fixture', 'active')")
            .bind(account.as_str()).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'key fixture')")
            .bind(project.as_str()).bind(account.as_str()).execute(&pool).await.unwrap();
        let mut writer = pool.begin().await.unwrap();
        lock_admission_key(&mut writer, key).await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, client_ref,
                idempotency_digest, intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
             VALUES ($1, $2, $3, 'fixture', 'alpha', $4, $4, 'fixture', 'fixture', 'openai', '{}',
                     'openai_compatible_chat', 0)",
        ).bind(id.as_str()).bind(account.as_str()).bind(project.as_str()).bind(&digest)
            .execute(&mut *writer).await.unwrap();
        let mut retry = pool.begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *retry).await.unwrap();
        let (result, ()) = tokio::join!(open_project_inputs(&mut retry, key, &principal, &credential, true), async {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let blocked: bool = sqlx::query_scalar("SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))")
                        .bind(pid).fetch_one(&mut *writer).await.unwrap();
                    if blocked {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap();
            writer.commit().await.unwrap();
        });
        assert!(matches!(result.unwrap(), ProjectOpening::Existing));
        assert_eq!(find_admission(&mut *retry, key).await.unwrap().unwrap().id, id);
        let other = AdmissionKey { scope: RequestScope { client_ref: Some("beta"), ..key.scope }, ..key };
        assert!(matches!(open_project_inputs(&mut retry, other, &principal, &credential, false).await.unwrap(), ProjectOpening::Open((_, _, _, false))));
        assert!(find_admission(&mut *retry, other).await.unwrap().is_none());
        retry.rollback().await.unwrap();
    }
}
