use std::net::IpAddr;

use ids::{AccountId, GatewayPrincipalId, GatewayProjectId, GatewayProjectKeyId, GatewayRequestId};
use sqlx::PgExecutor;

use super::CredentialScope;
use crate::gateway_requests::{chat_streams::ContentAvailability, RequestScope};

macro_rules! select_credential {
    ($columns:literal, $joins:literal, $($args:expr),+ $(,)?) => {
        select_credential!(batch "$1", "$2::text", $columns, $joins, $($args),+)
    };
    (batch $digest:literal, $address:literal, $columns:literal, $joins:literal, $($args:expr),+ $(,)?) => {
        sqlx::query!(
            r#"SELECT k.id AS "key_id: GatewayProjectKeyId",
                 p.account_id AS "account_id: AccountId", p.project_id AS "project_id: GatewayProjectId",
                 p.id AS "principal_id: GatewayPrincipalId", p.scopes, p.client_ref,
                 p.name AS label, k.created_at, k.expires_at,
                 (cardinality(a.gateway_key_networks) = 0 OR
                  coalesce("# + $address + r#"::inet <<= ANY(a.gateway_key_networks), false)) AS "source_allowed!"
               "# + $columns + r#"
               FROM gateway_project_keys k JOIN gateway_service_principals p
                 ON p.account_id = k.account_id AND p.project_id = k.project_id AND p.id = k.principal_id
               JOIN accounts a ON a.id = k.account_id
               "# + $joins + r#"
               WHERE k.key_hash = "# + $digest + r#" AND k.revoked_at IS NULL AND p.revoked_at IS NULL AND k.expires_at > now()
                 AND a.status = 'active' AND a.deleted_at IS NULL
                 AND public.gateway_key_lifetime_permits(a.gateway_key_lifetime_days, k.created_at, k.expires_at)"#,
            $($args),+
        )
    };
}

macro_rules! credential_scope {
    ($row:ident) => {
        CredentialScope {
            source_allowed: $row.source_allowed,
            key_id: $row.key_id,
            account_id: $row.account_id,
            project_id: $row.project_id,
            principal_id: $row.principal_id,
            scopes: $row.scopes,
            client_ref: $row.client_ref,
            label: $row.label,
            created_at: $row.created_at,
            expires_at: $row.expires_at,
        }
    };
}

pub async fn find_credential<'e, E: PgExecutor<'e>>(
    exec: E,
    hash: &str,
) -> sqlx::Result<Option<CredentialScope>> {
    find_credential_for_source(exec, hash, None).await
}

pub async fn find_credential_for_source<'e, E: PgExecutor<'e>>(
    exec: E,
    hash: &str,
    source: Option<IpAddr>,
) -> sqlx::Result<Option<CredentialScope>> {
    let row = select_credential!("", "", hash, source.map(|ip| ip.to_string()))
        .fetch_optional(exec).await?;
    Ok(row.map(|row| credential_scope!(row)))
}

/// At most eight independent lookups using the same statement snapshot.
/// The input position carries both the digest and the original network address.
/// Missing and revoked keys leave holes. Database result order never identifies a caller.
pub async fn find_project_credentials<'e>(
    exec: impl PgExecutor<'e>,
    requests: &[(&str, Option<IpAddr>)],
) -> sqlx::Result<Vec<Option<CredentialScope>>> {
    if requests.len() > 8 {
        return Err(sqlx::Error::Protocol("too many project reads".into()));
    }
    let mut result: Vec<Option<CredentialScope>> = (0..requests.len()).map(|_| None).collect();
    if requests.is_empty() {
        return Ok(result);
    }
    let hashes: Vec<&str> = requests.iter().map(|r| r.0).collect();
    let sources: Vec<String> = requests
        .iter()
        .map(|r| r.1.map(|ip| ip.to_string()).unwrap_or_default())
        .collect();
    let rows = select_credential!(
        batch "q.digest", "NULLIF(q.address, '')",
        r#", q.ordinal AS "ordinal!""#,
        r#"JOIN unnest($1::text[], $2::text[]) WITH ORDINALITY
              AS q(digest, address, ordinal) ON k.key_hash = q.digest"#,
        &hashes as &[&str], &sources,
    )
    .fetch_all(exec)
    .await?;
    for row in rows {
        let slot = usize::try_from(row.ordinal)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| result.get_mut(n))
            .filter(|slot| slot.is_none())
            .ok_or_else(|| sqlx::Error::Protocol("invalid project read position".into()))?;
        *slot = Some(credential_scope!(row));
    }
    Ok(result)
}
/// Read authority and retention after the stream has fetched an output page.
pub async fn find_credential_with_chat_content<'e>(
    exec: impl PgExecutor<'e>,
    hash: &str,
    source: Option<IpAddr>,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<Option<(CredentialScope, Option<ContentAvailability>)>> {
    let row = select_credential!(
        r#", content.removed AS "removed?", content.expired AS "expired?""#,
        r#"LEFT JOIN LATERAL public.gateway_chat_content_availability(
            CASE WHEN p.account_id = $4 AND p.project_id = $5
                  AND (p.client_ref IS NULL OR p.client_ref = $6)
                  AND 'requests:read' = ANY(p.scopes)
                 THEN $3::text END, $4, $5, $6
           ) content ON true"#,
        hash, source.map(|ip| ip.to_string()), request.as_str(),
        scope.account.as_str(), scope.project.as_str(), scope.client_ref,
    ).fetch_optional(exec).await?;
    Ok(row.map(|row| {
        let content = row.removed.zip(row.expired)
            .map(|(removed, expired)| ContentAvailability::from_flags(removed, expired));
        (credential_scope!(row), content)
    }))
}

/// One post-fetch check, including the caller's original network and read scope.
/// Idle stream checks require fresh authority without a content lookup.
#[derive(Clone, Copy)]
pub struct DeliveryRead<'a> {
    pub hash: &'a str,
    pub source: Option<IpAddr>,
    pub scope: RequestScope<'a>,
    pub request: Option<&'a GatewayRequestId>,
}

pub const MAX_DELIVERY_READS: usize = 8;

pub async fn delivery_checks<'e>(
    exec: impl PgExecutor<'e>,
    reads: &[DeliveryRead<'_>],
) -> sqlx::Result<Vec<Option<(CredentialScope, Option<ContentAvailability>)>>> {
    if reads.len() > MAX_DELIVERY_READS {
        return Err(sqlx::Error::Protocol("too many delivery checks".into()));
    }
    if reads.is_empty() {
        return Ok(Vec::new());
    }
    if let [read] = reads {
        let value = match read.request {
            Some(id) => {
                find_credential_with_chat_content(exec, read.hash, read.source, read.scope, id)
                    .await?
            }
            None => find_credential_for_source(exec, read.hash, read.source)
                .await?
                .map(|key| (key, None)),
        };
        return Ok(vec![value]);
    }
    // Derive all six arrays from this same slice. Even repeated key hashes
    // can have distinct source IPs, projects, client scopes or receipts.
    let hashes: Vec<_> = reads.iter().map(|r| r.hash).collect();
    let sources: Vec<_> = reads
        .iter()
        .map(|r| r.source.map(|ip| ip.to_string()))
        .collect();
    let requests: Vec<_> = reads
        .iter()
        .map(|r| r.request.map(|id| id.as_str()))
        .collect();
    let accounts: Vec<_> = reads.iter().map(|r| r.scope.account.as_str()).collect();
    let projects: Vec<_> = reads.iter().map(|r| r.scope.project.as_str()).collect();
    let clients: Vec<_> = reads.iter().map(|r| r.scope.client_ref).collect();
    let rows = select_credential!(
        batch "q.digest", "q.address",
        r#", q.ordinal AS "ordinal!", content.removed AS "removed?", content.expired AS "expired?""#,
        r#"JOIN unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[])
                  WITH ORDINALITY AS q(digest, address, request_id, account_id, project_id, client_ref, ordinal)
                  ON k.key_hash = q.digest
           LEFT JOIN LATERAL public.gateway_chat_content_availability(
             CASE WHEN p.account_id = q.account_id AND p.project_id = q.project_id
                   AND (p.client_ref IS NULL OR p.client_ref = q.client_ref)
                   AND 'requests:read' = ANY(p.scopes)
                  THEN q.request_id END, q.account_id, q.project_id, q.client_ref
           ) content ON true"#,
        &hashes as &[&str], &sources as &[Option<String>], &requests as &[Option<&str>],
        &accounts as &[&str], &projects as &[&str], &clients as &[Option<&str>],
    ).fetch_all(exec).await?;
    let mut results: Vec<_> = (0..reads.len()).map(|_| None).collect();
    for row in rows {
        let slot = usize::try_from(row.ordinal)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| results.get_mut(n))
            .filter(|slot| slot.is_none())
            .ok_or_else(|| sqlx::Error::Protocol("invalid delivery read position".into()))?;
        let content = row
            .removed
            .zip(row.expired)
            .map(|(removed, expired)| ContentAvailability::from_flags(removed, expired));
        *slot = Some((credential_scope!(row), content));
    }
    Ok(results)
}

#[cfg(test)]
mod project_batch_tests {
    use super::*;

    #[tokio::test]
    async fn batch_matches_individual_policy_for_distinct_accounts_and_sources() {
        let pool = db::test_fixtures::create_test_pool().await;
        let mut keys = vec![];
        for client in ["alpha", "beta"] {
            let account = AccountId::generate();
            let project = GatewayProjectId::generate();
            let principal = GatewayPrincipalId::generate();
            let key = GatewayProjectKeyId::generate();
            let hash = format!("{:0>64}", key.as_str());
            sqlx::query(
                "INSERT INTO accounts (id, placeholder_business_name, status, gateway_key_networks)
                         VALUES ($1, 'project reads', 'active', ARRAY['192.0.2.0/24','2001:db8::/32']::cidr[])",
            )
            .bind(account.as_str())
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'project read')")
                .bind(project.as_str())
                .bind(account.as_str())
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO gateway_service_principals (id, account_id, project_id, name, scopes, client_ref)
                         VALUES ($1, $2, $3, 'fixture', ARRAY['requests:submit'], $4)",
            )
            .bind(principal.as_str())
            .bind(account.as_str())
            .bind(project.as_str())
            .bind(client)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO gateway_project_keys (id, account_id, project_id, principal_id, key_prefix, key_hash, expires_at)
                         VALUES ($1, $2, $3, $4, 'fixture', $5, now() + interval '1 hour')")
                .bind(key.as_str()).bind(account.as_str()).bind(project.as_str()).bind(principal.as_str())
                .bind(&hash).execute(&pool).await.unwrap();
            keys.push((hash, key, principal, account, project));
        }
        let allowed = Some("192.0.2.30".parse().unwrap());
        let denied = Some("198.51.100.30".parse().unwrap());
        let v6 = Some("2001:db8::10".parse().unwrap());
        let a = keys[0].0.as_str();
        let b = keys[1].0.as_str();
        let reads = [
            (b, v6),
            ("missing", allowed),
            (a, denied),
            (b, None),
            (a, allowed),
            (b, denied),
            (a, None),
            (b, v6),
        ];
        let got = find_project_credentials(&pool, &reads).await.unwrap();
        assert_eq!(got.len(), reads.len());
        for (row, (hash, source)) in got.iter().zip(reads) {
            let single = find_credential_for_source(&pool, hash, source).await.unwrap();
            match (row, single) {
                (None, None) => assert_eq!(hash, "missing"),
                (Some(x), Some(y)) => {
                    assert_eq!(x.key_id, y.key_id);
                    assert_eq!(x.account_id, y.account_id);
                    assert_eq!(x.project_id, y.project_id);
                    assert_eq!(x.principal_id, y.principal_id);
                    assert_eq!(x.scopes, y.scopes);
                    assert_eq!(x.client_ref, y.client_ref);
                    assert_eq!(x.expires_at, y.expires_at);
                    assert_eq!(x.source_allowed, y.source_allowed);
                    assert_eq!(x.source_allowed, source == allowed || source == v6);
                }
                _ => panic!("scope mismatch"),
            }
        }
        // The same credential may authorize delivery for just one of the
        // scopes in a batch. Check missing credentials and missing content separately.
        let id = GatewayRequestId::generate();
        let digest = format!("{:0>64}", id.as_str());
        let project = &keys[0].4;
        let account = &keys[0].3;
        use crate::gateway_requests::{NewProviderRun, create_provider_run};
        sqlx::query(
            "UPDATE gateway_service_principals SET scopes=ARRAY['requests:read'] WHERE id=$1",
        )
        .bind(keys[0].2.as_str())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, client_ref, idempotency_digest,
                intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos, dispatched_at)
             VALUES ($1, $2, $3, 'fixture', 'alpha', $4, $4, 'fixture', 'fixture', 'openai', '{}', 'openrouter_chat', 0, now())",
        ).bind(id.as_str()).bind(account.as_str()).bind(project.as_str()).bind(&digest)
            .execute(&pool).await.unwrap();
        create_provider_run(
            &pool,
            NewProviderRun {
                request: &id,
                binding_digest: &digest,
                upstream_model: "fixture",
                payload: b"fixture",
                approved_fallback_targets: None,
                chat_session_digest: None,
                tool_quality_cohort: None,
            },
        )
        .await
        .unwrap();
        let scope = RequestScope {
            account,
            project,
            client_ref: Some("alpha"),
        };
        let eligible = DeliveryRead {
            hash: a,
            source: allowed,
            scope,
            request: Some(&id),
        };
        let probes = [
            DeliveryRead {
                hash: "missing",
                ..eligible
            },
            eligible,
            DeliveryRead {
                source: denied,
                ..eligible
            },
            DeliveryRead {
                hash: b,
                source: v6,
                ..eligible
            },
            DeliveryRead {
                scope: RequestScope {
                    client_ref: Some("beta"),
                    ..scope
                },
                ..eligible
            },
            DeliveryRead {
                request: None,
                ..eligible
            },
            DeliveryRead {
                source: None,
                ..eligible
            },
            DeliveryRead {
                scope: RequestScope {
                    project: &keys[1].4,
                    ..scope
                },
                ..eligible
            },
        ];
        for count in 0..=8 {
            let batch = delivery_checks(&pool, &probes[..count]).await.unwrap();
            assert_eq!(batch.len(), count);
            for (i, item) in batch.into_iter().enumerate() {
                let read = probes[i];
                let mut scalar = delivery_checks(&pool, &[read]).await.unwrap();
                match (item, scalar.pop().unwrap()) {
                    (Some((k, c)), Some((one, expected))) => {
                        assert_eq!(k.key_id, one.key_id);
                        assert_eq!(k.client_ref, one.client_ref);
                        assert_eq!(k.source_allowed, one.source_allowed);
                        assert_eq!(k.source_allowed, !matches!(i, 2 | 6));
                        assert_eq!(c.is_some(), expected.is_some());
                        assert_eq!(
                            matches!(c, Some(ContentAvailability::Available)),
                            matches!(i, 1 | 2 | 6)
                        );
                    }
                    (None, None) => assert_eq!(i, 0),
                    _ => panic!("delivery result changed for slot {i}"),
                }
            }
        }
        assert!(delivery_checks(&pool, &[eligible; 9]).await.is_err());
        sqlx::query(
            "UPDATE gateway_requests SET failed_at=now(),content_removed_at=now() WHERE id=$1",
        )
        .bind(id.as_str())
        .execute(&pool)
        .await
        .unwrap();
        let fresh = delivery_checks(&pool, &probes).await.unwrap();
        assert!(matches!(
            fresh[1],
            Some((_, Some(ContentAvailability::Removed)))
        ));
        sqlx::query("UPDATE gateway_project_keys SET revoked_at = now() WHERE id = $1")
            .bind(keys[0].1.as_str())
            .execute(&pool)
            .await
            .unwrap();
        let retired = delivery_checks(&pool, &probes).await.unwrap();
        assert!(retired[1].is_none() && retired[3].is_some());
        let next = find_project_credentials(&pool, &reads).await.unwrap();
        assert!(next[4].is_none() && next[0].as_ref().unwrap().source_allowed);
        sqlx::query("UPDATE gateway_service_principals SET revoked_at = now() WHERE id = $1")
            .bind(keys[1].2.as_str())
            .execute(&pool)
            .await
            .unwrap();
        assert!(find_project_credentials(&pool, &reads)
            .await
            .unwrap()
            .iter()
            .all(Option::is_none));
        assert!(find_project_credentials(&pool, &[]).await.unwrap().is_empty());
        assert!(find_project_credentials(&pool, &[(a, allowed); 9]).await.is_err());
    }
}
