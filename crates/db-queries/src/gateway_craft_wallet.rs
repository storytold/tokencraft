pub async fn subject<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    user: &ids::UserId,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar!(
        r#"SELECT linked_subject AS "subject!" FROM gateway_wallet_subjects WHERE user_id = $1"#,
        user.as_str()
    ).fetch_optional(exec).await
}

use sqlx::{PgConnection, PgPool, Postgres, Transaction};

pub async fn contains_sandbox_jobs(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM public.gateway_craft_wallet_jobs)")
        .fetch_one(pool)
        .await
}

pub async fn enqueue(
    connection: &mut PgConnection,
    request: &str,
    user: &str,
    subject: &str,
) -> sqlx::Result<()> {
    // Workers never hold a database transaction over a wallet call. Keep the
    // request outside the ordinary dispatch window until a receipt is committed.
    sqlx::query(
        "WITH queued AS (
           INSERT INTO public.gateway_craft_wallet_jobs (request_id, local_user_id, linked_subject,
             amount_usd_units, original_dispatch_after)
           SELECT id, $2, $3, public.gateway_craft_wallet_quote_units(quote, estimated_usd_nanos),
             dispatch_after FROM public.gateway_requests WHERE id = $1
           RETURNING request_id
         )
         UPDATE public.gateway_requests r SET dispatch_after = greatest(r.dispatch_after,
           statement_timestamp() + interval '15 minutes')
         FROM queued WHERE r.id = queued.request_id",
    )
    .bind(request)
    .bind(user)
    .bind(subject)
    .execute(connection)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
pub struct Job {
    pub request_id: String,
    pub local_user_id: String,
    pub linked_subject: String,
    pub amount_usd_units: String,
    pub lease: i64,
    pub action: String,
}

pub async fn claim(pool: &PgPool) -> sqlx::Result<Option<Job>> {
    sqlx::query_as(
        "WITH due AS (
           SELECT w.request_id, CASE
               WHEN w.state = 'held' AND r.succeeded_at IS NOT NULL THEN 'capture'
               WHEN r.canceled_at IS NOT NULL OR r.failed_at IS NOT NULL THEN 'release'
               WHEN w.state = 'pending' AND (
                 r.created_at <= statement_timestamp() - interval '14 minutes'
                 OR NOT EXISTS (SELECT 1 FROM public.gateway_wallet_subjects s
                   WHERE s.user_id = w.local_user_id AND s.linked_subject = w.linked_subject)) THEN 'decline'
               ELSE 'reserve' END AS action
           FROM public.gateway_craft_wallet_jobs w JOIN public.gateway_requests r ON r.id = w.request_id
           WHERE w.retry_after <= statement_timestamp() AND (w.state = 'pending'
             OR (w.state = 'held' AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) > 0))
           ORDER BY w.retry_after, w.request_id
           LIMIT 1 FOR UPDATE OF w SKIP LOCKED
         )
         UPDATE public.gateway_craft_wallet_jobs w SET retry_after = statement_timestamp() + interval '45 seconds',
           lease = lease + 1 FROM due WHERE w.request_id = due.request_id
         RETURNING w.request_id, w.local_user_id, w.linked_subject, w.amount_usd_units::text AS amount_usd_units, w.lease, due.action",
    )
    .fetch_optional(pool)
    .await
}

pub async fn finish(
    tx: &mut Transaction<'_, Postgres>,
    job: &Job,
    state: &str,
) -> sqlx::Result<()> {
    // Claim routines lock the request before the provider payload. Keep that
    // order here when applying a reservation or clearing a denied job.
    sqlx::query("SELECT id FROM public.gateway_requests WHERE id = $1 FOR UPDATE")
        .bind(&job.request_id)
        .execute(&mut **tx)
        .await?;
    let saved: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "UPDATE public.gateway_craft_wallet_jobs SET state = $3, updated_at = statement_timestamp(),
          retry_after = statement_timestamp() WHERE request_id = $1 AND lease = $2
         RETURNING original_dispatch_after",
    )
    .bind(&job.request_id)
    .bind(job.lease)
    .bind(state)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(dispatch_after) = saved else {
        return Ok(());
    };
    if state == "held" {
        sqlx::query(
            "UPDATE public.gateway_requests SET dispatch_after = greatest($2, statement_timestamp())
             WHERE id = $1 AND num_nonnulls(succeeded_at, failed_at, canceled_at) = 0",
        )
        .bind(&job.request_id)
        .bind(dispatch_after)
        .execute(&mut **tx)
        .await?;
    } else if state == "declined" {
        sqlx::query(
            "WITH failed AS (
              UPDATE public.gateway_requests SET failed_at = statement_timestamp()
              WHERE id = $1 AND num_nonnulls(succeeded_at, failed_at, canceled_at) = 0 RETURNING id
            )
            UPDATE public.gateway_provider_runs p SET request_payload = NULL, error_code = 'craft_wallet_declined'
            FROM failed WHERE p.request_id = failed.id",
        )
        .bind(&job.request_id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}
