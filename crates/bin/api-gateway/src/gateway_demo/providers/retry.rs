use std::{future::Future, time::Duration};

use chrono::{DateTime, Utc};
use tokio::time::{self, Instant};

use crate::error::{ApiError, ApiResult};
use super::Policies;

/// Only retry database writes that use identical inputs under the same lease.
pub(super) async fn store<T, F: Future<Output = sqlx::Result<T>>>(
    lease: DateTime<Utc>,
    mut write: impl FnMut() -> F,
) -> sqlx::Result<T> {
    let deadline = Instant::now() + (lease - Utc::now()).to_std().unwrap_or_default();
    let mut delay = Duration::from_millis(100);
    let mut result = write().await;
    while let Err(error) = &result {
        let code = error.as_database_error().and_then(|error| error.code());
        if !(crate::error::database_connection_interrupted(error, code.as_deref())
            || matches!(error, sqlx::Error::PoolTimedOut))
            || Instant::now() + delay >= deadline
        {
            break;
        }
        time::sleep(delay).await;
        let Ok(retried) = time::timeout_at(deadline, write()).await else {
            break;
        };
        result = retried;
        delay = (delay * 2).min(Duration::from_millis(500));
    }
    result
}

/// Retry only the scoped read before dispatch. The caller still evaluates the
/// current catalog and authorizes under the original lease before any send.
pub(super) async fn read_policy<F: Future<Output = ApiResult<Policies>>>(
    lease: DateTime<Utc>,
    mut read: impl FnMut() -> F,
) -> ApiResult<Policies> {
    let mut result = read().await;
    if !matches!(result, Err(ApiError::DatabaseUnavailable)) {
        return result;
    }
    // Reserve half of the original 40s claim for authorization and submission.
    let remaining = (lease - Utc::now()).to_std().unwrap_or_default();
    let budget = remaining.saturating_sub(Duration::from_secs(20)).min(Duration::from_secs(5));
    let deadline = Instant::now() + budget;
    for delay_ms in [250, 500, 1000, 2000] {
        let next = Instant::now() + Duration::from_millis(delay_ms);
        if next >= deadline {
            break;
        }
        tracing::debug!(delay_ms, "retrying interrupted provider policy read");
        time::sleep_until(next).await;
        if Instant::now() >= deadline {
            break;
        }
        let Ok(attempt) = time::timeout_at(deadline, read()).await else {
            break;
        };
        result = attempt;
        if !matches!(result, Err(ApiError::DatabaseUnavailable)) {
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    #[tokio::test]
    async fn interrupted_read_uses_the_recovered_policy() {
        let mut reads = 0;
        let policy = read_policy(Utc::now() + chrono::Duration::seconds(40), || {
            reads += 1;
            ready(if reads == 1 {
                Err(ApiError::from(sqlx::Error::Io(std::io::ErrorKind::ConnectionReset.into())))
            } else {
                let mut changed = Policies::default();
                changed.project.revision = 17;
                Ok(changed)
            })
        }).await.unwrap();
        assert_eq!(reads, 2);
        assert_eq!(policy.project.revision, 17);
    }

    #[tokio::test]
    async fn policy_errors_and_insufficient_lease_do_not_retry() {
        for (seconds, interrupted) in [(40, false), (20, true), (-1, true)] {
            let mut reads = 0;
            let result = read_policy(Utc::now() + chrono::Duration::seconds(seconds), || {
                reads += 1;
                ready(Err(if interrupted { ApiError::DatabaseUnavailable }
                    else { ApiError::ServiceUnavailable("invalid stored policy".into()) }))
            }).await;
            assert!(result.is_err());
            assert_eq!(reads, 1);
        }
    }

    #[tokio::test]
    async fn a_failed_recheck_never_supplies_a_default_policy() {
        let mut reads = 0;
        let result = read_policy(Utc::now() + chrono::Duration::seconds(40), || {
            reads += 1;
            ready(Err(if reads == 1 { ApiError::DatabaseUnavailable }
                else { ApiError::Forbidden("disabled".into()) }))
        }).await;
        assert!(matches!(result, Err(ApiError::Forbidden(_))));
        assert_eq!(reads, 2);
    }

    #[tokio::test]
    async fn writer_interruption_is_bounded_even_with_a_long_lease() {
        let mut reads = 0;
        let result = read_policy(Utc::now() + chrono::Duration::seconds(40), || {
            reads += 1;
            ready(Err(ApiError::DatabaseUnavailable))
        }).await;
        assert!(matches!(result, Err(ApiError::DatabaseUnavailable)));
        assert!((2..=5).contains(&reads));
    }

    #[tokio::test]
    async fn a_database_connection_error_rechecks_the_scoped_policy() {
        use db_queries::gateway_requests::RequestScope;
        let pool = db::test_fixtures::create_test_pool().await;
        let account = ids::AccountId::generate();
        let project = ids::GatewayProjectId::generate();
        let scope = RequestScope { account: &account, project: &project, client_ref: None };
        let mut reads = 0;
        let result = read_policy(Utc::now() + chrono::Duration::seconds(40), || {
            reads += 1;
            let first = reads == 1;
            let pool = &pool;
            async move {
                if first {
                    // Exercise SQLx's error mapping without interrupting other tests.
                    sqlx::query("DO $$ BEGIN RAISE SQLSTATE '08006'; END $$").execute(pool).await?;
                }
                Policies::load(pool, scope).await
            }
        }).await;
        assert!(result.is_ok());
        assert_eq!(reads, 2);
    }
}
