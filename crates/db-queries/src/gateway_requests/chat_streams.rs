use chrono::{DateTime, Utc};
use ids::GatewayRequestId;
use sqlx::{PgExecutor, PgPool, Postgres, Transaction};

use super::{RequestScope, RequestStatus};

pub const PAGE_SIZE: usize = 32;

pub struct Delta {
    pub ordinal: i16,
    pub payload: Vec<u8>,
}

pub struct StreamPage {
    pub status: RequestStatus,
    pub created_at: DateTime<Utc>,
    pub content_removed_at: Option<DateTime<Utc>>,
    pub model: String,
    pub chunks: Vec<Delta>,
    pub plain_completion: Option<CompletedChat>,
}

pub struct ChatProgress {
    pub status: RequestStatus,
    pub content_removed_at: Option<DateTime<Utc>>,
}

pub struct CompletedChat {
    pub created_at: DateTime<Utc>,
    pub succeeded_at: DateTime<Utc>,
    pub payload: Vec<u8>,
    pub model: String,
    pub service_tier: Option<String>,
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
    pub reasoning_tokens: Option<i32>,
    pub cached_input_tokens: Option<i32>,
    pub cache_write_input_tokens: Option<i32>,
    pub response_healing: Option<String>,
}

pub enum ContentAvailability {
    Available,
    Removed,
    Expired,
}

impl ContentAvailability {
    pub(crate) fn from_flags(removed: bool, expired: bool) -> Self {
        match (removed, expired) {
            (true, _) => Self::Removed,
            (false, true) => Self::Expired,
            (false, false) => Self::Available,
        }
    }
}

/// Check current retention without touching or locking the stored deltas.
pub async fn content_availability<'e>(
    exec: impl PgExecutor<'e>,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<Option<ContentAvailability>> {
    let row = sqlx::query!(
        r#"SELECT removed AS "removed!", expired AS "expired!"
           FROM public.gateway_chat_content_availability($1, $2, $3, $4)"#,
        request.as_str(), scope.account.as_str(), scope.project.as_str(), scope.client_ref,
    )
    .fetch_optional(exec)
    .await?;
    Ok(row.map(|row| ContentAvailability::from_flags(row.removed, row.expired)))
}

struct StreamRow {
    position: i64,
    status: RequestStatus,
    created_at: DateTime<Utc>,
    content_removed_at: Option<DateTime<Utc>>,
    model: String,
    ordinal: Option<i16>,
    payload: Option<Vec<u8>>,
    succeeded_at: Option<DateTime<Utc>>,
    response_payload: Option<Vec<u8>>,
    response_healing: Option<String>,
    service_tier: Option<String>,
}

/// Append consecutive deltas under the current lease. A retry must carry
/// exactly the same ciphertext for any ordinals that were already committed.
pub async fn append_batch<'e>(
    exec: impl PgExecutor<'e>,
    request: &str,
    lease: DateTime<Utc>,
    first_ordinal: i16,
    payloads: &[&[u8]],
    upstream_handle: &str,
) -> sqlx::Result<bool> {
    // The payload's NOT NULL constraint makes a conflicting replay fail the
    // entire statement, including any new ordinals in the same batch.
    // Later batches need only append deltas. Keep the first-output marker and
    // handle in the same statement as the first batch that records them.
    let saved = sqlx::query_scalar!(
        r#"WITH live AS (
           SELECT r.id FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
           WHERE r.id = $1 AND r.adapter IN ('openrouter_chat', 'openai_compatible_chat') AND p.lease_until = $2
             AND p.lease_until > clock_timestamp()
             AND (p.upstream_handle IS NULL OR p.upstream_handle = $5)
             AND num_nonnulls(r.succeeded_at, r.failed_at, r.uncertain_at, r.canceled_at) = 0
           FOR UPDATE OF r
         ), saved AS (
           INSERT INTO gateway_chat_deltas (request_id, ordinal, payload)
           SELECT id, ($3::smallint + position - 1)::smallint, delta.payload
           FROM live CROSS JOIN unnest($4::bytea[]) WITH ORDINALITY AS delta(payload, position)
           ON CONFLICT (request_id, ordinal) DO UPDATE SET payload =
               CASE WHEN gateway_chat_deltas.payload = EXCLUDED.payload
                    THEN EXCLUDED.payload ELSE NULL END
           RETURNING request_id, stored_at
         ), marked AS (
           UPDATE gateway_provider_runs p SET stream_started_at = coalesce(p.stream_started_at, first.stored_at),
               upstream_handle = coalesce(p.upstream_handle, $5)
           FROM (SELECT request_id, min(stored_at) AS stored_at FROM saved GROUP BY request_id) first
           WHERE p.request_id = first.request_id
             AND (p.stream_started_at IS NULL OR p.upstream_handle IS NULL)
         )
         SELECT EXISTS (SELECT 1 FROM saved) AS "saved!""#,
        request, lease, first_ordinal, payloads as &[&[u8]], upstream_handle,
    ).fetch_one(exec).await;
    match saved {
        Err(error) if error.as_database_error()
            .and_then(|error| error.try_downcast_ref::<sqlx::postgres::PgDatabaseError>())
            .is_some_and(|error| error.code() == "23502"
                && error.table() == Some("gateway_chat_deltas")
                && error.column() == Some("payload")) => Ok(false),
        result => result,
    }
}

// Both polls share the same lifecycle projection. Only a stream poll touches
// the delta table, and neither poll needs the usage ledger.
macro_rules! select_progress {
    ($row:ident, $before:literal, $after:literal, $($arg:expr),+ $(,)?) => {
        sqlx::query_as!(
            $row,
            $before + r#"CASE
                    WHEN r.uncertain_at IS NOT NULL THEN 'awaiting_reconciliation'
                    WHEN r.failed_at IS NOT NULL THEN 'failed'
                    WHEN r.canceled_at IS NOT NULL THEN 'canceled'
                    WHEN r.succeeded_at IS NOT NULL THEN 'succeeded'
                    WHEN r.dispatched_at IS NOT NULL THEN 'running'
                    ELSE 'queued'
                  END AS "status!: RequestStatus" "# + $after,
            $($arg),+,
        )
    };
}

pub async fn progress<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<Option<ChatProgress>> {
    select_progress!(
        ChatProgress,
        "SELECT ", r#", r.content_removed_at
        FROM gateway_requests r
        WHERE r.id = $1 AND r.account_id = $2 AND r.project_id = $3
          AND ($4::text IS NULL OR r.client_ref = $4)
          AND r.adapter IN ('openrouter_chat', 'openai_compatible_chat')"#,
        request.as_str(), scope.account.as_str(), scope.project.as_str(), scope.client_ref,
    ).fetch_optional(exec).await
}

pub struct StreamRead<'a> {
    pub scope: RequestScope<'a>,
    pub request: &'a GatewayRequestId,
    pub after: i16,
    pub prefetch_plain_completion: bool,
}

pub async fn read<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
    after: i16,
    prefetch_plain_completion: bool,
) -> sqlx::Result<Option<StreamPage>> {
    let input = StreamRead { scope, request, after, prefetch_plain_completion };
    Ok(read_pages(exec, &[input]).await?.pop().flatten())
}

/// Read a bounded page for each scoped cursor, in input order, in one snapshot.
pub async fn read_pages<'e>(
    exec: impl PgExecutor<'e>,
    reads: &[StreamRead<'_>],
) -> sqlx::Result<Vec<Option<StreamPage>>> {
    if reads.is_empty() {
        return Ok(Vec::new());
    }
    let requests: Vec<_> = reads.iter().map(|read| read.request.as_str()).collect();
    let accounts: Vec<_> = reads.iter().map(|read| read.scope.account.as_str()).collect();
    let projects: Vec<_> = reads.iter().map(|read| read.scope.project.as_str()).collect();
    let clients: Vec<_> = reads.iter().map(|read| read.scope.client_ref).collect();
    let cursors: Vec<_> = reads.iter().map(|read| read.after).collect();
    let prefetch: Vec<_> = reads.iter().map(|read| read.prefetch_plain_completion).collect();
    // The final payload belongs in at most one row of the last page. Leave
    // usage reporting out of the stream poll and enforce retention on both reads.
    let rows = select_progress!(
        StreamRow,
        r#"SELECT reads.position AS "position!", "#, r#",
             r.content_removed_at, r.created_at, r.model,
             d.ordinal AS "ordinal?", d.payload AS "payload?",
             c.succeeded_at AS "succeeded_at?", c.response_payload AS "response_payload?",
             c.response_healing AS "response_healing?", c.service_tier AS "service_tier?"
         FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::smallint[], $6::bool[])
              WITH ORDINALITY AS reads(id, account_id, project_id, client_ref, cursor, prefetch, position)
         JOIN gateway_requests r ON r.id = reads.id
           AND r.account_id = reads.account_id AND r.project_id = reads.project_id
           AND (reads.client_ref IS NULL OR r.client_ref = reads.client_ref)
           AND r.adapter IN ('openrouter_chat', 'openai_compatible_chat')
         LEFT JOIN gateway_provider_runs p ON p.request_id = r.id
         LEFT JOIN LATERAL (
           SELECT ordinal, payload FROM gateway_chat_deltas
           WHERE request_id = p.request_id AND ordinal > reads.cursor
             AND r.content_removed_at IS NULL
             AND coalesce(p.result_expires_at,
                 coalesce(r.succeeded_at, r.failed_at, r.uncertain_at, r.canceled_at, statement_timestamp())
                     + interval '1 hour') > statement_timestamp()
           ORDER BY ordinal LIMIT $7
         ) d ON true
         LEFT JOIN LATERAL (
           SELECT r.succeeded_at, p.response_payload, p.response_healing,
                  r.quote #>> '{input,service_tier}' AS service_tier
           WHERE reads.prefetch AND r.succeeded_at IS NOT NULL AND r.content_removed_at IS NULL
             AND p.result_expires_at > statement_timestamp() AND p.response_payload IS NOT NULL
             AND (d.ordinal IS NULL OR d.ordinal = reads.cursor + 1)
             AND NOT EXISTS (
               SELECT 1 FROM gateway_chat_deltas
               WHERE request_id = p.request_id AND ordinal >= reads.cursor + $7
             )
         ) c ON true
         ORDER BY reads.position, d.ordinal"#,
        &requests as &[&str], &accounts as &[&str], &projects as &[&str],
        &clients as &[Option<&str>], &cursors, &prefetch, PAGE_SIZE as i64,
    ).fetch_all(exec).await?;
    let mut pages: Vec<Vec<_>> = (0..reads.len()).map(|_| Vec::new()).collect();
    for row in rows {
        // WITH ORDINALITY numbers each input from 1, even for repeated receipts.
        pages[(row.position - 1) as usize].push(row);
    }
    Ok(pages.into_iter().map(stream_page).collect())
}

fn stream_page(mut rows: Vec<StreamRow>) -> Option<StreamPage> {
    let first = rows.first_mut()?;
    let plain_completion = first.succeeded_at.zip(first.response_payload.take()).map(|(succeeded_at, payload)| {
        CompletedChat {
            created_at: first.created_at,
            succeeded_at,
            payload,
            model: first.model.clone(),
            service_tier: first.service_tier.take(),
            input_tokens: None,
            output_tokens: None,
            reasoning_tokens: None,
            cached_input_tokens: None,
            cache_write_input_tokens: None,
            response_healing: first.response_healing.take(),
        }
    });
    Some(StreamPage {
        status: first.status,
        created_at: first.created_at,
        content_removed_at: first.content_removed_at,
        model: first.model.clone(),
        plain_completion,
        chunks: rows.into_iter().filter_map(|row| {
            row.ordinal.zip(row.payload).map(|(ordinal, payload)| Delta { ordinal, payload })
        }).collect(),
    })
}

pub async fn completed<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
    include_usage: bool,
) -> sqlx::Result<Option<CompletedChat>> {
    macro_rules! select_completion {
        ($counts:literal, $join:literal) => {
            sqlx::query_as!(
                CompletedChat,
                r#"SELECT r.created_at, r.model, r.succeeded_at AS "succeeded_at!", p.response_payload AS "payload!", p.response_healing,
                   r.quote #>> '{input,service_tier}' AS service_tier,
                  "# + $counts + r#"
           FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
           "# + $join + r#"
           WHERE r.id = $1 AND r.account_id = $2 AND r.project_id = $3
             AND ($4::text IS NULL OR r.client_ref = $4)
             AND r.adapter IN ('openrouter_chat', 'openai_compatible_chat')
             AND r.succeeded_at IS NOT NULL AND r.content_removed_at IS NULL
             AND p.result_expires_at > statement_timestamp() AND p.response_payload IS NOT NULL"#,
                request.as_str(), scope.account.as_str(), scope.project.as_str(), scope.client_ref,
            )
        };
    }

    if include_usage {
        select_completion!(
            r#"usage.input_tokens AS "input_tokens?", usage.output_tokens AS "output_tokens?",
               usage.reasoning_tokens AS "reasoning_tokens?",
               usage.cached_input_tokens AS "cached_input_tokens?", usage.cache_write_input_tokens AS "cache_write_input_tokens?""#,
            "LEFT JOIN LATERAL (
             SELECT input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_tokens
             FROM gateway_usage_observations
             WHERE account_id = r.account_id AND request_id = r.id AND attempt_number = 1
               AND source IN ('openrouter_report', 'openrouter_stream_partial',
                              'local_chat_report', 'local_chat_stream_partial')
             ORDER BY source LIMIT 1
           ) usage ON true"
        ).fetch_optional(exec).await
    } else {
        select_completion!(
            r#"NULL::integer AS "input_tokens?", NULL::integer AS "output_tokens?",
               NULL::integer AS "reasoning_tokens?",
               NULL::integer AS "cached_input_tokens?", NULL::integer AS "cache_write_input_tokens?""#,
            ""
        ).fetch_optional(exec).await
    }
}

pub async fn record_detach(pool: &PgPool, request: &GatewayRequestId) -> sqlx::Result<()> {
    let Some(mut tx) = pool.try_begin().await? else {
        return Ok(());
    };
    sqlx::query(
        "SELECT set_config('lock_timeout', '250ms', true),
                set_config('statement_timeout', '500ms', true)",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!(
        "UPDATE gateway_provider_runs SET stream_detached_at = clock_timestamp()
         WHERE request_id = $1 AND stream_detached_at IS NULL",
        request.as_str(),
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

pub async fn purge_expired(tx: &mut Transaction<'_, Postgres>) -> sqlx::Result<()> {
    let due = sqlx::query_scalar!(
        "SELECT r.id FROM gateway_provider_runs p
         JOIN gateway_requests r ON r.id = p.request_id
         WHERE p.stream_cleanup_at <= statement_timestamp()
         ORDER BY p.stream_cleanup_at, p.request_id LIMIT 64
         FOR UPDATE OF r, p SKIP LOCKED",
    )
    .fetch_all(&mut **tx)
    .await?;
    if due.is_empty() {
        return Ok(());
    }

    // Recheck retention under the request locks and cap each pass at 64 chunks.
    // Limit the lookups to those requests even in a generic prepared plan.
    sqlx::query!(
        "DELETE FROM gateway_chat_deltas d USING (
           SELECT chunk.request_id, chunk.ordinal
           FROM unnest($1::text[]) AS due(id)
           CROSS JOIN LATERAL (
             SELECT r.id FROM gateway_requests r
             WHERE r.id = due.id AND r.succeeded_at IS NULL
               AND coalesce(r.failed_at, r.uncertain_at, r.canceled_at) <= statement_timestamp() - interval '1 hour'
             LIMIT 1
           ) terminal
           CROSS JOIN LATERAL (
             SELECT d.request_id, d.ordinal, d.stored_at FROM gateway_chat_deltas d
             WHERE d.request_id = terminal.id AND d.stored_at <= statement_timestamp() - interval '1 hour'
             OFFSET 0
           ) chunk
           ORDER BY chunk.stored_at, chunk.request_id, chunk.ordinal LIMIT 64
           FOR UPDATE OF chunk SKIP LOCKED
         ) expired WHERE (d.request_id, d.ordinal) = (expired.request_id, expired.ordinal)",
        &due,
    )
    .execute(&mut **tx)
    .await?;

    // Keep a schedule for a partial batch, or clear it after a drain or a
    // removal performed by an older worker.
    sqlx::query!(
        "WITH remaining AS (
           SELECT r.id, CASE WHEN r.succeeded_at IS NULL AND d.oldest IS NOT NULL
                                 AND num_nonnulls(r.failed_at, r.uncertain_at, r.canceled_at) > 0
                      THEN greatest(d.oldest, coalesce(r.failed_at, r.uncertain_at, r.canceled_at))
                           + interval '1 hour' END AS eligible_at
           FROM gateway_requests r
           LEFT JOIN LATERAL (
             SELECT min(stored_at) AS oldest FROM gateway_chat_deltas WHERE request_id = r.id GROUP BY request_id
           ) d ON true
           WHERE r.id = ANY($1::text[])
         )
         UPDATE gateway_provider_runs p SET stream_cleanup_at = remaining.eligible_at
         FROM remaining WHERE p.request_id = remaining.id
           AND p.stream_cleanup_at IS DISTINCT FROM remaining.eligible_at",
        &due,
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway_requests::provider_runs::{create_provider_run, NewProviderRun};
    use ids::{AccountId, GatewayProjectId};

    #[tokio::test]
    async fn batch_replay_is_immutable_and_conflicts_commit_no_deltas() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let request = GatewayRequestId::generate();
        let id = request.as_str();
        let digest = format!("{id:0>64}");
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'stream fixture', 'active')")
            .bind(account.as_str()).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'stream fixture')")
            .bind(project.as_str()).bind(account.as_str()).execute(&mut *tx).await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest,
                intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos, dispatched_at)
             VALUES ($1, $2, $3, 'fixture', $4, $4, 'fixture', 'fixture', 'openai', '{}', 'openrouter_chat', 0, now())",
        ).bind(id).bind(account.as_str()).bind(project.as_str()).bind(&digest)
            .execute(&mut *tx).await.unwrap();
        create_provider_run(&mut *tx, NewProviderRun {
            request: &request, binding_digest: &digest, upstream_model: "fixture", payload: b"fixture",
            approved_fallback_targets: None, chat_session_digest: None, tool_quality_cohort: None,
        }).await.unwrap();
        let lease = sqlx::query_scalar::<_, DateTime<Utc>>(
            "UPDATE gateway_provider_runs SET lease_until = clock_timestamp() + interval '1 minute'
             WHERE request_id = $1 RETURNING lease_until",
        ).bind(id).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();

        let [first, second, third] = [[1; 32], [2; 32], [3; 32]];
        let payloads = [first.as_slice(), second.as_slice()];
        let handle = "stream-fixture";
        assert!(append_batch(&pool, id, lease, 1, &payloads, handle).await.unwrap());
        let stamp = || sqlx::query_as::<_, (DateTime<Utc>, String, String)>(
            "SELECT stream_started_at, upstream_handle, ctid::text
             FROM gateway_provider_runs WHERE request_id = $1",
        ).bind(id).fetch_one(&pool);
        let first_stamp = stamp().await.unwrap();
        assert_eq!(first_stamp.1, handle);
        assert!(append_batch(&pool, id, lease, 1, &payloads, handle).await.unwrap());
        assert!(!append_batch(&pool, id, lease, 3, &[], handle).await.unwrap());
        assert!(!append_batch(&pool, id, lease, 2, &[&first, &third], handle).await.unwrap());
        assert!(!append_batch(&pool, id, lease, 3, &[&third], "another-handle").await.unwrap());
        let stale = lease - chrono::Duration::milliseconds(1);
        assert!(!append_batch(&pool, id, stale, 3, &[&third], handle).await.unwrap());

        let rows: Vec<(i16, Vec<u8>)> = sqlx::query_as(
            "SELECT ordinal, payload FROM gateway_chat_deltas WHERE request_id = $1 ORDER BY ordinal",
        ).bind(id).fetch_all(&pool).await.unwrap();
        assert_eq!(rows, [(1, first.to_vec()), (2, second.to_vec())]);
        assert!(append_batch(&pool, id, lease, 3, &[&third], handle).await.unwrap());
        assert_eq!(stamp().await.unwrap(), first_stamp);

        let scope = RequestScope { account: &account, project: &project, client_ref: None };
        let extra = vec![third.as_slice(); PAGE_SIZE - 2];
        assert!(append_batch(&pool, id, lease, 4, &extra, handle).await.unwrap());
        let running = read(&pool, scope, &request, 0, true).await.unwrap().unwrap();
        assert_eq!(running.chunks.len(), PAGE_SIZE);
        assert!(running.plain_completion.is_none());

        let mut tx = pool.begin().await.unwrap();
        sqlx::query("UPDATE gateway_requests SET succeeded_at = now() WHERE id = $1")
            .bind(id).execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE gateway_provider_runs SET response_payload = $2,
                    result_expires_at = now() + interval '1 hour', lease_until = NULL WHERE request_id = $1")
            .bind(id).bind(first.as_slice()).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();

        let full = read(&pool, scope, &request, 0, true).await.unwrap().unwrap();
        assert_eq!(full.chunks.len(), PAGE_SIZE);
        assert!(full.plain_completion.is_none());
        let tail = read(&pool, scope, &request, PAGE_SIZE as i16, true).await.unwrap().unwrap();
        assert_eq!(tail.chunks.len(), 1);
        assert_eq!(tail.plain_completion.unwrap().payload, first);
        let empty = read(&pool, scope, &request, PAGE_SIZE as i16 + 1, true).await.unwrap().unwrap();
        assert!(empty.chunks.is_empty());
        assert_eq!(empty.plain_completion.unwrap().payload, first);
        let regular = read(&pool, scope, &request, PAGE_SIZE as i16, false).await.unwrap().unwrap();
        assert!(regular.plain_completion.is_none());
        let foreign = RequestScope { client_ref: Some("another-client"), ..scope };
        assert!(read(&pool, foreign, &request, PAGE_SIZE as i16, true).await.unwrap().is_none());

        let input = |scope, after, prefetch_plain_completion| StreamRead {
            scope, request: &request, after, prefetch_plain_completion,
        };
        let other_account = AccountId::generate();
        let other_project = GatewayProjectId::generate();
        let pages = read_pages(&pool, &[
            input(scope, 0, true),
            input(foreign, 0, true),
            input(RequestScope { account: &other_account, ..scope }, 0, true),
            input(RequestScope { project: &other_project, ..scope }, 0, true),
            input(scope, PAGE_SIZE as i16, true),
            input(scope, PAGE_SIZE as i16 + 1, false),
        ]).await.unwrap();
        let [full, foreign_client, foreign_account, foreign_project, last, empty] = pages.as_slice()
            else { panic!("expected one result per stream cursor") };
        let full = full.as_ref().unwrap();
        assert_eq!(full.chunks.len(), PAGE_SIZE);
        assert!(full.plain_completion.is_none());
        assert!(foreign_client.is_none());
        assert!(foreign_account.is_none());
        assert!(foreign_project.is_none());
        let last = last.as_ref().unwrap();
        assert_eq!(last.chunks.len(), 1);
        assert_eq!(last.chunks[0].ordinal, PAGE_SIZE as i16 + 1);
        assert_eq!(last.plain_completion.as_ref().unwrap().payload, first);
        let empty = empty.as_ref().unwrap();
        assert!(empty.chunks.is_empty());
        assert!(empty.plain_completion.is_none());

        sqlx::query("UPDATE gateway_provider_runs SET result_expires_at = now() WHERE request_id = $1")
            .bind(id).execute(&pool).await.unwrap();
        let expired = read(&pool, scope, &request, 0, true).await.unwrap().unwrap();
        assert!(expired.chunks.is_empty());
        assert!(expired.plain_completion.is_none());
    }
}
