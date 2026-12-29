use chrono::{DateTime, TimeDelta, Utc};
use sqlx::{postgres::PgConnection, types::Json, Connection};

use super::{report_usage, RequestScope, UsageFilter, UsageRow};

const REPORT_VERSION: i16 = 1;
const BUCKET: TimeDelta = TimeDelta::minutes(5);
const RECENT_BUCKET: TimeDelta = TimeDelta::minutes(1);
const MAX_UNCACHED_RANGES: usize = 4;
const MAX_REPORT_BYTES: i64 = 8 * 1024 * 1024;
pub const WARM_BATCH: i64 = 4;

#[derive(Clone, Copy)]
pub enum BucketSize {
    Historical,
    Recent,
}

fn provider_summary(from: DateTime<Utc>, to: DateTime<Utc>) -> UsageFilter<'static> {
    UsageFilter {
        from,
        to,
        provider: None,
        model: None,
        alternate_model: None,
        app_ref: None,
        api_key_ref: None,
        credential_id: None,
        group_by: "provider",
        secondary_group_by: None,
        after: None,
        classification: None,
    }
}

/// Reuse exact closed-bucket totals inside the caller's repeatable-read
/// transaction. Uncovered intervals use the same ledger query as other reports.
pub async fn report(
    conn: &mut PgConnection, scope: RequestScope<'_>, from: DateTime<Utc>, to: DateTime<Utc>, limit: i64,
) -> sqlx::Result<Vec<UsageRow>> {
    if scope.client_ref.is_some() {
        return report_usage(conn, scope, provider_summary(from, to), limit).await;
    }
    let buckets = sqlx::query!(
        r#"WITH historical AS MATERIALIZED (
             SELECT bucket_start, bucket_start + interval '5 minutes' AS bucket_end, report, report_bytes
             FROM public.gateway_usage_buckets
             WHERE account_id = $1 AND project_id = $2 AND bucket_start >= $3
               AND bucket_start <= $4::timestamptz - interval '5 minutes'
               AND report_version = $5
               AND public.gateway_usage_bucket_fresh(account_id, project_id, bucket_start, captured_snapshot)
           ), ready AS MATERIALIZED (
             SELECT * FROM historical
             UNION ALL
             SELECT r.bucket_start, r.bucket_start + interval '1 minute', r.report, r.report_bytes
             FROM public.gateway_usage_recent_buckets r
             WHERE r.account_id = $1 AND r.project_id = $2 AND r.bucket_start >= $3
               AND r.bucket_start >= statement_timestamp() - interval '15 minutes'
               AND r.bucket_start <= $4::timestamptz - interval '1 minute'
               AND r.report_version = $5
               AND public.gateway_usage_recent_bucket_fresh(r.account_id, r.project_id,
                   r.bucket_start, r.captured_snapshot)
               AND NOT EXISTS (SELECT 1 FROM historical h
                               WHERE h.bucket_start = public.gateway_usage_bucket_start(r.bucket_start))
           ), occupied AS (
             SELECT public.gateway_usage_bucket_start(min(created_at)) AS first_bucket,
                    public.gateway_usage_bucket_start(max(created_at)) + interval '5 minutes' AS after_last_bucket
             FROM public.gateway_requests
             WHERE account_id = $1 AND project_id = $2 AND created_at >= $3 AND created_at < $4
           )
           SELECT bucket_start AS "bucket_start!", bucket_end AS "bucket_end!",
                  report AS "report!: Json<Vec<UsageRow>>", first_bucket, after_last_bucket
           FROM ready CROSS JOIN occupied
           WHERE (SELECT coalesce(sum(report_bytes), 0) FROM ready) <= $6
           ORDER BY bucket_start"#,
        scope.account.as_str(), scope.project.as_str(), from, to, REPORT_VERSION, MAX_REPORT_BYTES,
    ).fetch_all(&mut *conn).await?;
    let (first, last) = buckets.first().map_or((from, to), |row| {
        (row.first_bucket.map_or(from, |bucket| from.max(bucket)),
         row.after_last_bucket.map_or(to, |bucket| to.min(bucket)))
    });
    let open_ranges = uncached_ranges(first, last, buckets.iter()
        .map(|row| (row.bucket_start, row.bucket_end))
        .filter(|(start, _)| *start >= first && *start < last));

    if buckets.is_empty() || open_ranges.len() > MAX_UNCACHED_RANGES {
        return report_usage(conn, scope, provider_summary(from, to), limit).await;
    }

    let mut parts: Vec<_> = buckets.into_iter().map(|row| row.report.0).collect();
    for (start, end) in open_ranges {
        // Keep every provider in a slice. Pagination applies to the combined report.
        parts.push(report_usage(&mut *conn, scope, provider_summary(start, end), i64::MAX).await?);
    }
    // PostgreSQL combines decimal sums before rounding the final average.
    let merged = sqlx::query_file_scalar!(
        "src/gateway_requests/merge_usage_buckets.sql",
        Json(parts) as _, limit,
    ).fetch_one(conn).await?;
    Ok(merged.0)
}

fn uncached_ranges(
    from: DateTime<Utc>, to: DateTime<Utc>,
    buckets: impl IntoIterator<Item = (DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut cursor = from;
    let mut ranges = Vec::new();
    for (start, end) in buckets {
        if cursor < start {
            ranges.push((cursor, start));
        }
        cursor = end;
    }
    if cursor < to {
        ranges.push((cursor, to));
    }
    ranges
}

/// Test a project's positive closed history threshold without aggregating usage.
pub async fn has_closed_history(
    conn: &mut PgConnection, scope: RequestScope<'_>, from: DateTime<Utc>, to: DateTime<Utc>, minimum: i64,
) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (
               SELECT 1 FROM public.gateway_requests
               WHERE account_id = $1 AND project_id = $2 AND created_at >= $3
                 AND created_at < least($4::timestamptz,
                     public.gateway_usage_bucket_start(statement_timestamp() - interval '30 seconds'))
               ORDER BY created_at OFFSET $5 LIMIT 1
           ) AS "present!""#,
        scope.account.as_str(), scope.project.as_str(), from, to, minimum - 1,
    ).fetch_one(conn).await
}

/// Find occupied, closed buckets by stepping through the existing usage-window index.
/// Skip empty stretches and leave recently closed buckets to ongoing provider work.
pub async fn due(
    conn: &mut PgConnection, scope: RequestScope<'_>, from: DateTime<Utc>, to: DateTime<Utc>,
) -> sqlx::Result<Vec<DateTime<Utc>>> {
    sqlx::query_scalar!(
        r#"WITH RECURSIVE bounds AS (
             SELECT least($4::timestamptz,
                 public.gateway_usage_bucket_start(statement_timestamp() - interval '30 seconds')) AS cutoff
           ), occupied(bucket_start) AS (
             SELECT public.gateway_usage_bucket_start(r.created_at)
             FROM bounds CROSS JOIN LATERAL (
               SELECT created_at FROM public.gateway_requests
               WHERE account_id = $1 AND project_id = $2 AND created_at >= $3 AND created_at < bounds.cutoff
               ORDER BY created_at LIMIT 1
             ) r
             UNION ALL
             SELECT public.gateway_usage_bucket_start(r.created_at)
             FROM occupied CROSS JOIN bounds CROSS JOIN LATERAL (
               SELECT created_at FROM public.gateway_requests
               WHERE account_id = $1 AND project_id = $2
                 AND created_at >= occupied.bucket_start + interval '5 minutes' AND created_at < bounds.cutoff
               ORDER BY created_at LIMIT 1
             ) r
           )
           SELECT o.bucket_start AS "bucket_start!" FROM occupied o
           WHERE NOT EXISTS (
             SELECT 1 FROM public.gateway_usage_buckets b
             WHERE b.account_id = $1 AND b.project_id = $2 AND b.bucket_start = o.bucket_start
               AND b.report_version = $5
               AND public.gateway_usage_bucket_fresh(b.account_id, b.project_id, b.bucket_start, b.captured_snapshot)
           )
           LIMIT $6"#,
        scope.account.as_str(), scope.project.as_str(), from, to, REPORT_VERSION, WARM_BATCH,
    ).fetch_all(conn).await
}

/// Prioritize the most recent closed minutes. Older data uses five-minute summaries.
pub async fn due_recent(
    conn: &mut PgConnection, scope: RequestScope<'_>, from: DateTime<Utc>, to: DateTime<Utc>,
) -> sqlx::Result<Vec<DateTime<Utc>>> {
    sqlx::query_scalar!(
        r#"SELECT minute.start AS "bucket_start!" FROM generate_series(
             public.gateway_usage_bucket_start(statement_timestamp() - interval '30 seconds'),
             public.gateway_usage_recent_bucket_start(statement_timestamp() - interval '15 seconds') - interval '1 minute',
             interval '1 minute'
           ) minute(start)
           WHERE minute.start >= $3 AND minute.start + interval '1 minute' <= $4
             AND EXISTS (
               SELECT 1 FROM public.gateway_requests r
               WHERE r.account_id = $1 AND r.project_id = $2
                 AND r.created_at >= minute.start AND r.created_at < minute.start + interval '1 minute'
             )
             AND NOT EXISTS (
               SELECT 1 FROM public.gateway_usage_recent_buckets b
               WHERE b.account_id = $1 AND b.project_id = $2 AND b.bucket_start = minute.start
                 AND b.report_version = $5
                 AND public.gateway_usage_recent_bucket_fresh(b.account_id, b.project_id, b.bucket_start, b.captured_snapshot)
             )
             AND NOT EXISTS (
               SELECT 1 FROM public.gateway_usage_buckets b
               WHERE b.account_id = $1 AND b.project_id = $2
                 AND b.bucket_start = public.gateway_usage_bucket_start(minute.start)
                 AND b.report_version = $5
                 AND public.gateway_usage_bucket_fresh(b.account_id, b.project_id, b.bucket_start, b.captured_snapshot)
             )
           ORDER BY minute.start DESC LIMIT 2"#,
        scope.account.as_str(), scope.project.as_str(), from, to, REPORT_VERSION,
    ).fetch_all(conn).await
}

/// Commit the watch before taking a visibility floor. A read-committed writer
/// that missed the watch already had an XID before the floor was observed.
pub async fn prepare(
    conn: &mut PgConnection, scope: RequestScope<'_>, buckets: &[DateTime<Utc>],
) -> sqlx::Result<()> {
    prepare_for(conn, scope, buckets, BucketSize::Historical).await
}

pub async fn prepare_for(
    conn: &mut PgConnection, scope: RequestScope<'_>, buckets: &[DateTime<Utc>], size: BucketSize,
) -> sqlx::Result<()> {
    macro_rules! watch {
        ($table:literal) => {{
            sqlx::query!(
                "INSERT INTO public." + $table + " (account_id, project_id, bucket_start)
                 SELECT $1, $2, at FROM unnest($3::timestamptz[]) AS watched(at)
                 ON CONFLICT DO NOTHING",
                scope.account.as_str(), scope.project.as_str(), buckets,
            ).execute(&mut *conn).await?;
            sqlx::query!(
                "UPDATE public." + $table + " SET ready_after = pg_current_xact_id()
                 WHERE account_id = $1 AND project_id = $2 AND bucket_start = ANY($3::timestamptz[])
                   AND ready_after IS NULL AND opened_by IS DISTINCT FROM pg_current_xact_id_if_assigned()",
                scope.account.as_str(), scope.project.as_str(), buckets,
            ).execute(conn).await?;
            Ok(())
        }};
    }
    match size {
        BucketSize::Historical => watch!("gateway_usage_buckets"),
        BucketSize::Recent => watch!("gateway_usage_recent_buckets"),
    }
}

/// Publish and prune in one snapshot. Only refreshers take this advisory lock.
/// A concurrent publisher whose row is newer causes a repeatable-read retry.
pub async fn refresh(
    conn: &mut PgConnection, scope: RequestScope<'_>, bucket: DateTime<Utc>,
) -> sqlx::Result<bool> {
    refresh_for(conn, scope, bucket, BucketSize::Historical).await
}

pub async fn refresh_for(
    conn: &mut PgConnection, scope: RequestScope<'_>, bucket: DateTime<Utc>, size: BucketSize,
) -> sqlx::Result<bool> {
    let mut tx = conn.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ").await?;
    sqlx::query(
        "SELECT set_config(name, least(limit_ms, coalesce(nullif(setting::int, 0), limit_ms))::text, true)
         FROM pg_settings
         JOIN (VALUES ('lock_timeout', 150), ('statement_timeout', 2000)) AS limits(name, limit_ms) USING (name)",
    ).execute(&mut *tx).await?;
    macro_rules! publish {
        ($table:literal, $changes:literal, $fresh:literal, $interval:literal, $width:expr) => {{
            let claimed = sqlx::query_scalar!(
                r#"SELECT CASE
                       WHEN ready_after <= pg_snapshot_xmin(pg_current_snapshot())
                           AND bucket_start + interval '"# + $interval + r#"' <= statement_timestamp()
                           AND (report_version IS DISTINCT FROM $4 OR NOT public."# + $fresh + r#"(
                               account_id, project_id, bucket_start, captured_snapshot))
                       THEN pg_try_advisory_xact_lock(hashtextextended(concat_ws(':',
                           '"# + $table + r#"', account_id, project_id, extract(epoch FROM bucket_start)), 0))
                       ELSE false END AS "claimed!"
                   FROM public."# + $table + r#"
                   WHERE account_id = $1 AND project_id = $2 AND bucket_start = $3"#,
                scope.account.as_str(), scope.project.as_str(), bucket, REPORT_VERSION,
            ).fetch_optional(&mut *tx).await?;
            if claimed != Some(true) {
                tx.rollback().await?;
                return Ok(false);
            }

            let rows = report_usage(&mut *tx, scope, provider_summary(bucket, bucket + $width), i64::MAX).await?;
            sqlx::query!(
                "UPDATE public." + $table + " SET captured_snapshot = pg_current_snapshot(),
                     report_version = $4, report = $5
                 WHERE account_id = $1 AND project_id = $2 AND bucket_start = $3",
                scope.account.as_str(), scope.project.as_str(), bucket, REPORT_VERSION, Json(rows) as _,
            ).execute(&mut *tx).await?;
            sqlx::query!(
                "DELETE FROM public." + $changes + "
                 WHERE account_id = $1 AND project_id = $2 AND bucket_start = $3
                   AND writer_xid < pg_snapshot_xmin(pg_current_snapshot())",
                scope.account.as_str(), scope.project.as_str(), bucket,
            ).execute(&mut *tx).await?;
        }};
    }
    match size {
        BucketSize::Historical => publish!("gateway_usage_buckets", "gateway_usage_bucket_changes",
            "gateway_usage_bucket_fresh", "5 minutes", BUCKET),
        BucketSize::Recent => publish!("gateway_usage_recent_buckets", "gateway_usage_recent_bucket_changes",
            "gateway_usage_recent_bucket_fresh", "1 minute", RECENT_BUCKET),
    }
    tx.commit().await?;
    Ok(true)
}

/// Bound cleanup independently of report traffic so inactive tenants do not
/// retain watches indefinitely.
pub async fn prune(conn: &mut PgConnection) -> sqlx::Result<()> {
    macro_rules! prune_table {
        ($table:literal, $changes:literal, $age:literal) => {{
            sqlx::query!(
                "WITH expired AS (
                     SELECT account_id, project_id, bucket_start FROM public." + $table + "
                     WHERE bucket_start < statement_timestamp() - interval '" + $age + "'
                     ORDER BY bucket_start, account_id, project_id LIMIT 256 FOR UPDATE SKIP LOCKED
                 ), removed AS (
                     DELETE FROM public." + $table + " b USING expired e
                     WHERE (b.account_id, b.project_id, b.bucket_start) = (e.account_id, e.project_id, e.bucket_start)
                     RETURNING b.account_id, b.project_id, b.bucket_start
                 ), expired_changes AS (
                     SELECT c.account_id, c.project_id, c.bucket_start, c.writer_xid FROM public." + $changes + " c
                     WHERE c.bucket_start < statement_timestamp() - interval '" + $age + "'
                       AND (EXISTS (SELECT 1 FROM removed r WHERE (r.account_id, r.project_id, r.bucket_start) =
                                  (c.account_id, c.project_id, c.bucket_start))
                            OR NOT EXISTS (SELECT 1 FROM public." + $table + " b WHERE (b.account_id, b.project_id, b.bucket_start) =
                                          (c.account_id, c.project_id, c.bucket_start)))
                     ORDER BY c.bucket_start, c.account_id, c.project_id, c.writer_xid LIMIT 4096 FOR UPDATE OF c SKIP LOCKED
                 )
                 DELETE FROM public." + $changes + " c USING expired_changes e
                 WHERE (c.account_id, c.project_id, c.bucket_start, c.writer_xid) =
                     (e.account_id, e.project_id, e.bucket_start, e.writer_xid)"
            ).execute(&mut *conn).await?;
        }};
    }
    prune_table!("gateway_usage_buckets", "gateway_usage_bucket_changes", "8 days");
    prune_table!("gateway_usage_recent_buckets", "gateway_usage_recent_bucket_changes", "30 minutes");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ids::{AccountId, GatewayProjectId, GatewayRequestId};

    #[tokio::test]
    async fn provider_summary_excludes_interleaved_projects_and_preserves_overflow_attempts() {
        let pool = db::test_fixtures::create_test_pool().await;
        let mut tx = pool.begin().await.unwrap();
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let other = GatewayProjectId::generate();
        let scope = RequestScope { account: &account, project: &project, client_ref: None };
        let mut ids: Vec<_> = (0..257).map(|_| GatewayRequestId::generate().as_str().to_owned()).collect();
        ids.sort_unstable();
        let start = Utc::now() - TimeDelta::minutes(2);
        let end = start + TimeDelta::minutes(1);
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'summary', 'active')")
            .bind(account.as_str()).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $3, 'included'), ($2, $3, 'other')")
            .bind(project.as_str()).bind(other.as_str()).bind(account.as_str()).execute(&mut *tx).await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest,
                intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos, created_at, dispatched_at, succeeded_at)
             SELECT id, $2, CASE WHEN n = 129 THEN $4 ELSE $3 END, 'fixture', lpad(id, 64, '0'),
                    lpad(id, 64, '0'), 'fixture', 'fixture', 'openai', '{}', 'openrouter_chat', 10, $5, $5, $5
             FROM unnest($1::text[]) WITH ORDINALITY AS input(id, n)",
        ).bind(&ids).bind(account.as_str()).bind(project.as_str()).bind(other.as_str()).bind(start)
            .execute(&mut *tx).await.unwrap();

        // The other project is inside the ID interval. Its amount must never enter this report.
        // The second pass reaches exactly 513 observations, forcing the indexed fallback.
        for attempt in [1_i16, 2] {
            sqlx::query(
                "INSERT INTO gateway_usage_observations (account_id, request_id, attempt_number, source,
                     amount_usd_nanos, output_count, reported_at)
                 SELECT account_id, id, $2::smallint, 'local_chat_report', CASE WHEN project_id = $3 THEN 3 ELSE 10000 END,
                        1, clock_timestamp()
                 FROM gateway_requests WHERE account_id = $1 AND ($2::smallint = 1 OR project_id = $3)",
            ).bind(account.as_str()).bind(attempt).bind(project.as_str()).execute(&mut *tx).await.unwrap();
            let rows = report_usage(&mut *tx, scope, provider_summary(start, end), 10).await.unwrap();
            assert_eq!(rows.len(), 2);
            for row in rows {
                assert_eq!(row.requests, 256);
                assert_eq!(row.provider_reported_usd_nanos, Some((768 * i32::from(attempt)).to_string()));
            }
        }
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn bucket_watches_wait_for_older_writers_and_preserve_reader_snapshots() {
        verify_bucket_watches(BucketSize::Historical).await;
        verify_bucket_watches(BucketSize::Recent).await;
    }

    async fn verify_bucket_watches(size: BucketSize) {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let request = GatewayRequestId::generate();
        let scope = RequestScope { account: &account, project: &project, client_ref: None };
        let mut conn = pool.acquire().await.unwrap();
        let bucket: DateTime<Utc> = sqlx::query_scalar(
            "SELECT public.gateway_usage_bucket_start(statement_timestamp() - interval '7 minutes')",
        ).fetch_one(&mut *conn).await.unwrap();

        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'usage bucket fixture', 'active')")
            .bind(account.as_str()).execute(&mut *conn).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'usage bucket fixture')")
            .bind(project.as_str()).bind(account.as_str()).execute(&mut *conn).await.unwrap();
        sqlx::query(
            "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest,
                intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos, created_at, dispatched_at, succeeded_at)
             VALUES ($1, $2, $3, 'fixture', $4, $4, 'fixture', 'fixture', 'openai', '{}',
                     'openrouter_chat', 10, $5, $5, $5 + interval '12.5 milliseconds')",
        ).bind(request.as_str()).bind(account.as_str()).bind(project.as_str())
            .bind(format!("{:0>64}", request.as_str())).bind(bucket)
            .execute(&mut *conn).await.unwrap();

        let end = bucket + BUCKET + BUCKET;
        assert!(has_closed_history(&mut conn, scope, bucket, end, 1).await.unwrap());
        assert!(!has_closed_history(&mut conn, scope, bucket, end, 2).await.unwrap());
        assert!(!has_closed_history(&mut conn, scope, bucket + BUCKET, end, 1).await.unwrap());
        let foreign_account = AccountId::generate();
        let foreign = RequestScope { account: &foreign_account, ..scope };
        assert!(!has_closed_history(&mut conn, foreign, bucket, end, 1).await.unwrap());

        let mut uncommitted_watch = pool.begin().await.unwrap();
        let watch_sql = match size {
            BucketSize::Historical =>
                "INSERT INTO public.gateway_usage_buckets (account_id, project_id, bucket_start) VALUES ($1, $2, $3)",
            BucketSize::Recent =>
                "INSERT INTO public.gateway_usage_recent_buckets (account_id, project_id, bucket_start) VALUES ($1, $2, $3)",
        };
        sqlx::query(watch_sql)
            .bind(account.as_str()).bind(project.as_str()).bind(bucket).execute(&mut *uncommitted_watch).await.unwrap();
        let mut older_writer = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await.unwrap();
        sqlx::query("UPDATE gateway_requests SET estimated_usd_nanos = 19 WHERE id = $1")
            .bind(request.as_str()).execute(&mut *older_writer).await.unwrap();
        uncommitted_watch.commit().await.unwrap();

        prepare_for(&mut conn, scope, &[bucket], size).await.unwrap();
        assert!(!refresh_for(&mut conn, scope, bucket, size).await.unwrap());
        older_writer.commit().await.unwrap();
        assert!(refresh_for(&mut conn, scope, bucket, size).await.unwrap());

        let mut reader = pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await.unwrap();
        let before = report(&mut reader, scope, bucket, end, 52).await.unwrap();
        assert_eq!(before[0].estimated_usd_nanos, "19");
        assert_eq!(before[0].avg_success_latency_ms, Some(13));

        sqlx::query(
            "INSERT INTO gateway_usage_observations (account_id, request_id, attempt_number, source,
                   amount_usd_nanos, output_count, reported_at, input_tokens, cached_input_tokens)
             VALUES ($1, $2, 1, 'local_chat_report', 25, 1, clock_timestamp(), 10, 0)",
        ).bind(account.as_str()).bind(request.as_str()).execute(&mut *conn).await.unwrap();
        let held = report(&mut reader, scope, bucket, end, 52).await.unwrap();
        assert!(held[0].provider_reported_usd_nanos.is_none());
        reader.rollback().await.unwrap();

        let mut reader = pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await.unwrap();
        let latest = report(&mut reader, scope, bucket, end, 52).await.unwrap();
        assert_eq!(latest[0].provider_reported_usd_nanos.as_deref(), Some("25"));
        assert_eq!(latest[0].prompt_cache_requests, 1);
        assert_eq!(latest[0].cached_input_tokens, Some(0));
        reader.rollback().await.unwrap();
        assert!(refresh_for(&mut conn, scope, bucket, size).await.unwrap());

        // The newer observation was incorporated and its marker can be pruned.
        let changes = match size {
            BucketSize::Historical =>
                "SELECT count(*) FROM public.gateway_usage_bucket_changes WHERE account_id = $1 AND project_id = $2",
            BucketSize::Recent =>
                "SELECT count(*) FROM public.gateway_usage_recent_bucket_changes WHERE account_id = $1 AND project_id = $2",
        };
        let marks: i64 = sqlx::query_scalar(changes)
            .bind(account.as_str()).bind(project.as_str()).fetch_one(&mut *conn).await.unwrap();
        assert_eq!(marks, 0);

        if matches!(size, BucketSize::Recent) {
            // A move within the historical bucket must invalidate both minute slices.
            let moved_start = bucket + RECENT_BUCKET;
            prepare_for(&mut conn, scope, &[moved_start], size).await.unwrap();
            assert!(refresh_for(&mut conn, scope, moved_start, size).await.unwrap());
            sqlx::query(
                "UPDATE gateway_requests
                 SET created_at = $2, dispatched_at = $2, succeeded_at = $2 + interval '12.5 milliseconds'
                 WHERE id = $1",
            ).bind(request.as_str()).bind(moved_start).execute(&mut *conn).await.unwrap();
            let marks: i64 = sqlx::query_scalar(changes)
                .bind(account.as_str()).bind(project.as_str()).fetch_one(&mut *conn).await.unwrap();
            assert_eq!(marks, 2);
            assert!(refresh_for(&mut conn, scope, bucket, size).await.unwrap());
            assert!(refresh_for(&mut conn, scope, moved_start, size).await.unwrap());

            // When both widths are fresh the same receipt contributes once.
            prepare(&mut conn, scope, &[bucket]).await.unwrap();
            assert!(refresh(&mut conn, scope, bucket).await.unwrap());
            let mut reader = pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await.unwrap();
            let combined = report(&mut reader, scope, bucket, end, 52).await.unwrap();
            assert_eq!(combined[0].requests, 1);
            assert_eq!(combined[0].provider_reported_usd_nanos.as_deref(), Some("25"));
            assert_eq!(combined[0].avg_success_latency_ms, Some(13));
            let empty = report(&mut reader, foreign, bucket, end, 52).await.unwrap();
            assert_eq!(empty[0].requests, 0);
            reader.rollback().await.unwrap();
        }
    }
}
