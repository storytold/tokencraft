use std::{collections::HashMap, sync::{Arc, Mutex}, time::{Duration, Instant}};

use db::PgPool;
use db_queries::gateway_requests::{usage_buckets, RequestScope};
use tokio::{sync::Semaphore, time::timeout};

use super::{SummaryScope, MAX_SHARED_SUMMARIES};
use crate::gateway_demo::{capacity::POOL_SLOTS, read_capacity::ReadCapacity, readiness::Readiness};

pub(super) const MIN_RECEIPTS: i64 = 8192;
const RETAIN_IDLE: Duration = Duration::from_secs(300);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const IDLE_DELAY: Duration = Duration::from_secs(15);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(8);

struct Project {
    last_seen: Instant,
    next_attempt: Instant,
}

enum Refresh {
    Deferred,
    Published,
    Current,
    BelowThreshold,
}

pub(super) struct BucketWarmers {
    projects: Mutex<HashMap<SummaryScope, Project>>,
    small_reports: Mutex<HashMap<SummaryScope, Instant>>,
    worker: Arc<Semaphore>,
}

impl Default for BucketWarmers {
    fn default() -> Self {
        Self {
            projects: Mutex::default(),
            small_reports: Mutex::default(),
            worker: Arc::new(Semaphore::new(1)),
        }
    }
}

impl BucketWarmers {
    pub(super) fn prefer_snapshot(&self, key: &SummaryScope) -> bool {
        // The durable buckets can already be warm when this replica starts.
        let now = Instant::now();
        self.small_reports.lock().unwrap().get(key).is_none_or(|until| now >= *until)
    }

    pub(super) fn record_small_report(&self, key: &SummaryScope) {
        let now = Instant::now();
        let mut small_reports = self.small_reports.lock().unwrap();
        small_reports.retain(|_, until| *until > now);
        if small_reports.len() < MAX_SHARED_SUMMARIES || small_reports.contains_key(key) {
            small_reports.insert(key.clone(), now + IDLE_DELAY);
        }
    }

    pub(super) fn schedule(
        &self, pool: &PgPool, capacity: &ReadCapacity, readiness: &Arc<Readiness>, key: SummaryScope,
        meets_threshold: bool,
    ) {
        if !readiness.accepts_work() {
            return;
        }

        self.small_reports.lock().unwrap().remove(&key);
        let now = Instant::now();
        let mut projects = self.projects.lock().unwrap();
        if let Some(project) = projects.get_mut(&key) {
            project.last_seen = now;
            if now < project.next_attempt {
                return;
            }
        }
        projects.retain(|_, project| now.duration_since(project.last_seen) < RETAIN_IDLE);
        if !projects.contains_key(&key) && projects.len() >= MAX_SHARED_SUMMARIES {
            return;
        }
        let Ok(worker) = Arc::clone(&self.worker).try_acquire_owned() else { return };
        let Ok(database) = Arc::clone(&POOL_SLOTS).try_acquire_owned() else { return };
        projects.entry(key.clone()).or_insert(Project {
            last_seen: now, next_attempt: now,
        }).next_attempt = now + RETRY_DELAY;
        drop(projects);

        let readiness = Arc::clone(readiness);
        let pool = pool.clone();
        let capacity = capacity.clone();
        readiness.tasks().spawn(async move {
            let (_worker, _database) = (worker, database);
            let result = tokio::select! {
                _ = readiness.shutdown_started() => return,
                result = timeout(REFRESH_TIMEOUT, warm(&pool, &key, meets_threshold)) => result,
            };
            match result {
                Ok(Ok(progress)) => {
                    if let Some(project) = capacity.summaries().buckets.projects.lock().unwrap().get_mut(&key) {
                        project.next_attempt = Instant::now() + match progress {
                            Refresh::Deferred | Refresh::Published => RETRY_DELAY,
                            Refresh::Current | Refresh::BelowThreshold => IDLE_DELAY,
                        };
                    }
                }
                Ok(Err(error)) => {
                    let code = error.as_database_error().and_then(|error| error.code());
                    if !matches!(code.as_deref(), Some("40001" | "55P03")) {
                        tracing::debug!(sqlstate = ?code, "usage bucket refresh deferred");
                    }
                }
                Err(_) => tracing::debug!("usage bucket refresh reached its deadline"),
            }
        });
    }
}

async fn warm(pool: &PgPool, key: &SummaryScope, meets_threshold: bool) -> sqlx::Result<Refresh> {
    let Some(mut conn) = pool.try_acquire() else { return Ok(Refresh::Deferred) };
    let scope = RequestScope { account: &key.account, project: &key.project, client_ref: None };
    let from = key.from.and_time(chrono::NaiveTime::MIN).and_utc();
    let to = key.to.and_time(chrono::NaiveTime::MIN).and_utc();
    // A timed-out cold report can never tell the warmer how large its ledger is.
    // Check the threshold through the receipt index within the background budget.
    if !meets_threshold && !usage_buckets::has_closed_history(&mut conn, scope, from, to, MIN_RECEIPTS).await? {
        return Ok(Refresh::BelowThreshold);
    }
    let recent = usage_buckets::due_recent(&mut conn, scope, from, to).await?;
    let historical = usage_buckets::due(&mut conn, scope, from, to).await?;
    if recent.is_empty() && historical.is_empty() {
        return Ok(Refresh::Current);
    }
    let mut published = false;
    if !recent.is_empty() {
        let size = usage_buckets::BucketSize::Recent;
        usage_buckets::prepare_for(&mut conn, scope, &recent, size).await?;
        for bucket in recent {
            published |= usage_buckets::refresh_for(&mut conn, scope, bucket, size).await?;
        }
    }
    if !historical.is_empty() {
        usage_buckets::prepare(&mut conn, scope, &historical).await?;
    }
    for bucket in historical {
        published |= usage_buckets::refresh(&mut conn, scope, bucket).await?;
    }
    Ok(if published { Refresh::Published } else { Refresh::Deferred })
}
