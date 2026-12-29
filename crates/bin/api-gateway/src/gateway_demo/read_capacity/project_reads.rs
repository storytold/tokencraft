//! Combine only lookups waiting before the SQL statement. A pool owns its
//! queue. No authorization result survives for a later request.
use std::{
    net::IpAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use db_queries::{
    gateway_projects::{self, CredentialScope, DeliveryRead},
    gateway_requests::{RequestScope, chat_streams::ContentAvailability},
};
use ids::{AccountId, GatewayProjectId, GatewayRequestId};
use tokio::{
    sync::{Mutex, OnceCell, mpsc, oneshot},
    time::{Instant, timeout_at},
};

use super::{
    GatewayReadLane, KEY_READS, RESERVED_KEY_STATEMENTS, SCOPED_QUEUE_WAIT, SCOPED_READ_WAIT,
    SHARED_GATEWAY_READS, STREAM_READS,
};
use crate::{
    error::{ApiError, ApiResult},
    state::GatewayReadPool,
};

// Aggregate completed statements only. Do not record addresses or identifiers.
static PROJECT: Counters = Counters::new();
static DELIVERY: Counters = Counters::new();

struct Counters {
    lookups: AtomicU64,
    statements: AtomicU64,
    groups: AtomicU64,
    wait_us: AtomicU64,
    acquire_us: AtomicU64,
    query_us: AtomicU64,
}

impl Counters {
    const fn new() -> Self {
        Self {
            lookups: AtomicU64::new(0),
            statements: AtomicU64::new(0),
            groups: AtomicU64::new(0),
            wait_us: AtomicU64::new(0),
            acquire_us: AtomicU64::new(0),
            query_us: AtomicU64::new(0),
        }
    }
}

#[derive(serde::Serialize)]
pub(super) struct Totals {
    project_lookups_total: u64,
    project_statements_total: u64,
    project_grouped_statements_total: u64,
    project_queue_micros_total: u64,
    project_checkout_micros_total: u64,
    project_query_micros_total: u64,
    delivery_lookups_total: u64,
    delivery_statements_total: u64,
    delivery_grouped_statements_total: u64,
    delivery_queue_micros_total: u64,
    delivery_checkout_micros_total: u64,
    delivery_query_micros_total: u64,
}

pub(super) fn totals() -> Totals {
    Totals {
        project_lookups_total: PROJECT.lookups.load(Ordering::Relaxed),
        project_statements_total: PROJECT.statements.load(Ordering::Relaxed),
        project_grouped_statements_total: PROJECT.groups.load(Ordering::Relaxed),
        project_queue_micros_total: PROJECT.wait_us.load(Ordering::Relaxed),
        project_checkout_micros_total: PROJECT.acquire_us.load(Ordering::Relaxed),
        project_query_micros_total: PROJECT.query_us.load(Ordering::Relaxed),
        delivery_lookups_total: DELIVERY.lookups.load(Ordering::Relaxed),
        delivery_statements_total: DELIVERY.statements.load(Ordering::Relaxed),
        delivery_grouped_statements_total: DELIVERY.groups.load(Ordering::Relaxed),
        delivery_queue_micros_total: DELIVERY.wait_us.load(Ordering::Relaxed),
        delivery_checkout_micros_total: DELIVERY.acquire_us.load(Ordering::Relaxed),
        delivery_query_micros_total: DELIVERY.query_us.load(Ordering::Relaxed),
    }
}

// These queues never mix. Each lookup type has its own permits, limits,
// metrics, and return type. A delivery must always start a fresh read.
#[axum::async_trait]
trait Lookup: Sized + Send + Sync + 'static {
    type Output: Send;
    const QUEUED: usize;
    const READERS: usize;
    const BATCH: usize;
    fn lane() -> &'static GatewayReadLane;
    fn counters() -> &'static Counters;
    async fn query(
        connection: &mut sqlx::PgConnection,
        batch: &[Self],
    ) -> ApiResult<Vec<Self::Output>>;
}

struct Project {
    hash: String,
    source: Option<IpAddr>,
}

#[axum::async_trait]
impl Lookup for Project {
    type Output = Option<CredentialScope>;
    const QUEUED: usize = 32;
    const READERS: usize = RESERVED_KEY_STATEMENTS - 1;
    const BATCH: usize = 8;
    fn lane() -> &'static GatewayReadLane {
        &KEY_READS
    }
    fn counters() -> &'static Counters {
        &PROJECT
    }
    async fn query(
        connection: &mut sqlx::PgConnection,
        batch: &[Self],
    ) -> ApiResult<Vec<Self::Output>> {
        if let [key] = batch {
            return Ok(vec![
                gateway_projects::find_credential_for_source(connection, &key.hash, key.source)
                    .await?,
            ]);
        }
        let reads: Vec<_> = batch
            .iter()
            .map(|key| (key.hash.as_str(), key.source))
            .collect();
        Ok(gateway_projects::find_project_credentials(connection, &reads).await?)
    }
}

struct Delivery {
    key: Project,
    account: AccountId,
    project: GatewayProjectId,
    client_ref: Option<String>,
    request: Option<GatewayRequestId>,
}

#[axum::async_trait]
impl Lookup for Delivery {
    type Output = Option<(CredentialScope, Option<ContentAvailability>)>;
    const QUEUED: usize = 128;
    const READERS: usize = 2;
    const BATCH: usize = gateway_projects::MAX_DELIVERY_READS;
    fn lane() -> &'static GatewayReadLane {
        &STREAM_READS
    }
    fn counters() -> &'static Counters {
        &DELIVERY
    }
    async fn query(
        connection: &mut sqlx::PgConnection,
        batch: &[Self],
    ) -> ApiResult<Vec<Self::Output>> {
        let reads: Vec<_> = batch
            .iter()
            .map(|read| DeliveryRead {
                hash: &read.key.hash,
                source: read.key.source,
                scope: RequestScope {
                    account: &read.account,
                    project: &read.project,
                    client_ref: read.client_ref.as_deref(),
                },
                request: read.request.as_ref(),
            })
            .collect();
        Ok(gateway_projects::delivery_checks(connection, &reads).await?)
    }
}

#[derive(Default)]
pub(crate) struct ProjectReads {
    queue: OnceCell<mpsc::Sender<Pending<Project>>>,
    deliveries: OnceCell<mpsc::Sender<Pending<Delivery>>>,
}

struct Pending<T: Lookup> {
    input: T,
    deadline: Instant,
    claim: oneshot::Sender<oneshot::Receiver<ApiResult<T::Output>>>,
}

fn rejected<T: Lookup>() -> ApiError {
    T::lane().reserved.rejected.fetch_add(1, Ordering::Relaxed);
    ApiError::DatabaseBusy
}

impl GatewayReadPool {
    pub(in crate::gateway_demo) async fn project_scope(
        &self,
        hash: String,
        source: Option<IpAddr>,
    ) -> ApiResult<Option<CredentialScope>> {
        self.enqueue(&self.projects.queue, Project { hash, source })
            .await
    }

    pub(in crate::gateway_demo) async fn delivery_check(
        &self,
        hash: &str,
        source: Option<IpAddr>,
        scope: RequestScope<'_>,
        request: Option<&GatewayRequestId>,
    ) -> ApiResult<Option<(CredentialScope, Option<ContentAvailability>)>> {
        self.enqueue(
            &self.projects.deliveries,
            Delivery {
                key: Project {
                    hash: hash.to_owned(),
                    source,
                },
                account: scope.account.clone(),
                project: scope.project.clone(),
                client_ref: scope.client_ref.map(str::to_owned),
                request: request.cloned(),
            },
        )
        .await
    }

    async fn enqueue<T: Lookup>(
        &self,
        queue: &OnceCell<mpsc::Sender<Pending<T>>>,
        input: T,
    ) -> ApiResult<T::Output> {
        let queue = queue
            .get_or_init(|| async {
                let (send, receive) = mpsc::channel(T::QUEUED);
                let queue = Arc::new(Mutex::new(receive));
                for _ in 0..T::READERS {
                    tokio::spawn(lookup_batch((**self).clone(), Arc::clone(&queue)));
                }
                send
            })
            .await;
        let (claim, claimed) = oneshot::channel();
        let deadline = Instant::now() + SCOPED_QUEUE_WAIT;
        queue
            .try_send(Pending {
                input,
                deadline,
                claim,
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => rejected::<T>(),
                mpsc::error::TrySendError::Closed(_) => ApiError::DatabaseUnavailable,
            })?;
        // The first channel resolves only after a lane permit is held.
        let result = timeout_at(deadline, claimed)
            .await
            .map_err(|_| rejected::<T>())?
            .map_err(|_| rejected::<T>())?;
        result.await.map_err(|_| ApiError::DatabaseUnavailable)?
    }
}

async fn lookup_batch<T: Lookup>(pool: db::PgPool, queue: Arc<Mutex<mpsc::Receiver<Pending<T>>>>) {
    let lane = T::lane();
    let counters = T::counters();
    loop {
        let first = {
            let mut rx = queue.lock().await;
            let Some(first) = rx.recv().await else { return };
            first
        };
        if first.claim.is_closed() || Instant::now() >= first.deadline {
            continue;
        }
        let permit = timeout_at(first.deadline, lane.acquire(&SHARED_GATEWAY_READS)).await;
        let Ok(Ok(_permit)) = permit else { continue };
        let mut waiting = vec![first];
        // Never wait to fill a batch. A peer can be waiting for the next request.
        if let Ok(mut rx) = queue.try_lock() {
            while waiting.len() < T::BATCH {
                let Ok(next) = rx.try_recv() else { break };
                waiting.push(next);
            }
        }
        let mut active = Vec::with_capacity(waiting.len());
        let mut replies = Vec::with_capacity(waiting.len());
        let mut waited = 0;
        for request in waiting {
            let (send, receive) = oneshot::channel();
            if Instant::now() < request.deadline && request.claim.send(receive).is_ok() {
                waited += SCOPED_QUEUE_WAIT
                    .saturating_sub(request.deadline.saturating_duration_since(Instant::now()))
                    .as_micros() as u64;
                active.push(request.input);
                replies.push(send);
            }
        }
        if active.is_empty() {
            continue;
        }
        let outcome = tokio::time::timeout(SCOPED_READ_WAIT, async {
            let checkout = Instant::now();
            let mut conn = pool.acquire().await?;
            let acquired = checkout.elapsed().as_micros() as u64;
            let started = Instant::now();
            let rows = T::query(&mut conn, &active).await?;
            Ok::<_, ApiError>((rows, acquired, started.elapsed().as_micros() as u64))
        })
        .await;
        let failure: fn() -> ApiError = match outcome {
            Ok(Ok((values, acquired, queried))) if values.len() == active.len() => {
                counters
                    .lookups
                    .fetch_add(active.len() as u64, Ordering::Relaxed);
                counters.statements.fetch_add(1, Ordering::Relaxed);
                if active.len() > 1 {
                    counters.groups.fetch_add(1, Ordering::Relaxed);
                }
                counters.wait_us.fetch_add(waited, Ordering::Relaxed);
                counters.acquire_us.fetch_add(acquired, Ordering::Relaxed);
                counters.query_us.fetch_add(queried, Ordering::Relaxed);
                for (reply, value) in replies.into_iter().zip(values) {
                    let _ = reply.send(Ok(value));
                }
                continue;
            }
            Err(_) | Ok(Err(ApiError::DatabaseWait(_))) => {
                lane.reserved
                    .timed_out
                    .fetch_add(active.len() as u64, Ordering::Relaxed);
                || ApiError::DatabaseBusy
            }
            Ok(Err(ApiError::DatabaseUnavailable)) => || ApiError::DatabaseUnavailable,
            _ => || ApiError::Internal("project credential read failed".into()),
        };
        for reply in replies {
            let _ = reply.send(Err(failure()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;

    #[tokio::test]
    #[ignore = "requires the disposable FOUNDATION_TEST_DATABASE_URL fixture"]
    async fn one_pool_batches_concurrent_callers_and_preserves_sources() {
        use ids::{AccountId, GatewayPrincipalId, GatewayProjectId, GatewayProjectKeyId};
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let principal = GatewayPrincipalId::generate();
        let key = GatewayProjectKeyId::generate();
        let hash = format!("{:0>64}", key.as_str());
        sqlx::query(
            "INSERT INTO accounts (id,placeholder_business_name,status,gateway_key_networks)
                     VALUES ($1,'key queue','active',ARRAY['192.0.2.0/24']::cidr[])",
        )
        .bind(account.as_str())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO gateway_projects (id,account_id,name) VALUES ($1,$2,'key queue')")
            .bind(project.as_str())
            .bind(account.as_str())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO gateway_service_principals (id,account_id,project_id,name,scopes,client_ref)
                     VALUES ($1,$2,$3,'fixture',ARRAY['requests:submit'],'alpha')",
        )
        .bind(principal.as_str())
        .bind(account.as_str())
        .bind(project.as_str())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO gateway_project_keys (id,account_id,project_id,principal_id,key_prefix,key_hash,expires_at)
                     VALUES ($1,$2,$3,$4,'fixture',$5,now() + interval '1 hour')")
            .bind(key.as_str()).bind(account.as_str()).bind(project.as_str()).bind(principal.as_str())
            .bind(&hash).execute(&pool).await.unwrap();
        let readers = AppState::gateway_read_pool(&pool);
        let other = AppState::gateway_read_pool(&pool);
        assert!(!Arc::ptr_eq(&readers.projects, &other.projects));
        assert!(Arc::ptr_eq(&readers.projects, &readers.clone().projects));
        let before = totals();
        let mut tasks = vec![];
        for i in 0..24 {
            let readers = readers.clone();
            let digest = if i % 4 == 0 {
                "missing".to_string()
            } else {
                hash.clone()
            };
            let ip = match i % 4 {
                1 => Some("192.0.2.11".parse().unwrap()),
                2 => Some("198.51.100.11".parse().unwrap()),
                _ => None,
            };
            tasks.push(tokio::spawn(async move {
                crate::middleware::key_network::with_source(ip, async move {
                    readers
                        .project_scope(digest, crate::middleware::key_network::source())
                        .await
                        .unwrap()
                })
                .await
            }));
        }
        for (i, task) in tasks.into_iter().enumerate() {
            let row = task.await.unwrap();
            if i % 4 == 0 {
                assert!(row.is_none());
            } else {
                let row = row.unwrap();
                assert_eq!(row.source_allowed, i % 4 == 1);
                assert_eq!(row.account_id, account);
                assert_eq!(row.client_ref.as_deref(), Some("alpha"));
            }
        }
        let after = totals();
        assert_eq!(
            after.project_lookups_total - before.project_lookups_total,
            24
        );
        assert!(after.project_statements_total - before.project_statements_total < 24);
        assert!(after.project_grouped_statements_total > before.project_grouped_statements_total);
        let mut tasks = vec![];
        for i in 0..24 {
            let readers = readers.clone();
            let account = account.clone();
            let project = project.clone();
            let digest = if i % 4 == 0 {
                String::from("missing")
            } else {
                hash.clone()
            };
            tasks.push(tokio::spawn(async move {
                let source = match i % 4 {
                    1 => Some("192.0.2.11".parse().unwrap()),
                    2 => Some("198.51.100.11".parse().unwrap()),
                    _ => None,
                };
                let scope = RequestScope {
                    account: &account,
                    project: &project,
                    client_ref: Some("alpha"),
                };
                let id = GatewayRequestId::generate();
                readers
                    .delivery_check(&digest, source, scope, (i % 3 == 0).then_some(&id))
                    .await
                    .unwrap()
            }));
        }
        for (i, task) in tasks.into_iter().enumerate() {
            let row = task.await.unwrap();
            if i % 4 == 0 {
                assert!(row.is_none());
            } else {
                let (key, content) = row.unwrap();
                assert_eq!(key.source_allowed, i % 4 == 1);
                assert_eq!(key.account_id, account);
                assert!(content.is_none());
            }
        }
        let delivered = totals();
        assert_eq!(
            delivered.delivery_lookups_total - after.delivery_lookups_total,
            24
        );
        assert!(delivered.delivery_statements_total - after.delivery_statements_total < 24);
        assert!(
            delivered.delivery_grouped_statements_total > after.delivery_grouped_statements_total
        );
        sqlx::query("UPDATE gateway_project_keys SET revoked_at=now() WHERE id=$1")
            .bind(key.as_str())
            .execute(&pool)
            .await
            .unwrap();
        let scope = RequestScope {
            account: &account,
            project: &project,
            client_ref: Some("alpha"),
        };
        assert!(
            readers
                .delivery_check(&hash, Some("192.0.2.11".parse().unwrap()), scope, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            readers
                .project_scope(hash, Some("192.0.2.11".parse().unwrap()))
                .await
                .unwrap()
                .is_none()
        );
        readers.close().await;
        other.close().await;
    }

    #[tokio::test]
    async fn abandoned_and_expired_lookups_do_not_open_connections() {
        let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy_with(Default::default());
        let (send, receive) = mpsc::channel(2);
        let (claim, reply) = oneshot::channel();
        send.try_send(Pending {
            input: Project {
                hash: String::new(),
                source: None,
            },
            deadline: Instant::now(),
            claim,
        })
        .unwrap();
        let (claim, canceled) = oneshot::channel();
        drop(canceled);
        send.try_send(Pending {
            input: Project {
                hash: String::new(),
                source: None,
            },
            deadline: Instant::now() + SCOPED_QUEUE_WAIT,
            claim,
        })
        .unwrap();
        drop(send);
        lookup_batch(pool.clone(), Arc::new(Mutex::new(receive))).await;
        assert!(reply.await.is_err());
        assert_eq!(pool.size(), 0);
    }
}
