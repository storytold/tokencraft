use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::{Duration, Instant},
};

use ids::AccountId;
use serde::Serialize;
use sqlx::{Postgres, Transaction};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::capacity::{shared_pool_limit, POOL_SLOTS};
use super::transaction_start;
use crate::error::{ApiError, ApiResult};

const QUEUE_WAIT: Duration = Duration::from_millis(250);
// Give a queued admission time for another permit turnover during bursts.
// The account, process, shared pool and 24-waiter limits remain in force.
const ADMISSION_QUEUE_WAIT: Duration = Duration::from_millis(400);
const CONNECTION_WAIT: Duration = Duration::from_secs(1);
macro_rules! timed_write {
    ($lock:literal, $statement:literal) => {
        concat!(
            "BEGIN ISOLATION LEVEL READ COMMITTED;
             SELECT set_config(name,
                 least(limit_ms, coalesce(nullif(
                     (extract(epoch FROM current_setting(name)::interval) * 1000)::int, 0), limit_ms))::text,
                 true)
             FROM (VALUES ('lock_timeout', ", stringify!($lock),
             "), ('statement_timeout', ", stringify!($statement), ")) AS limits(name, limit_ms)"
        )
    };
}

static ADMISSIONS: LazyLock<Lane> = LazyLock::new(|| {
    let process_limit = shared_pool_limit() - 2;
    Lane::new(process_limit, process_limit / 2)
});
static ADMISSION_WAITERS: Semaphore = Semaphore::const_new(24);
static ADMISSION_REJECTIONS: [AtomicU64; RejectionPoint::ALL.len()] =
    [const { AtomicU64::new(0) }; RejectionPoint::ALL.len()];
static CANCELLATIONS: LazyLock<Lane> = LazyLock::new(|| Lane::new(3, 2));
static CONTENT_MUTATIONS: LazyLock<Lane> = LazyLock::new(|| Lane::new(2, 1));
static DEFAULT_PROJECTS: LazyLock<Lane> = LazyLock::new(|| Lane::new(2, 1));
static CANCELLATION_RESERVE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(1)));

// Aggregate only. No account, request or key labels leave the process.
struct Timing {
    samples: AtomicU64,
    micros: AtomicU64,
}

impl Timing {
    const fn new() -> Self {
        Self { samples: AtomicU64::new(0), micros: AtomicU64::new(0) }
    }

    fn start(&'static self, kind: WriteKind) -> Option<Timer> {
        matches!(kind, WriteKind::Admission).then(|| Timer(self, Instant::now()))
    }

    fn snapshot(&self) -> TimingSnapshot {
        TimingSnapshot {
            samples: self.samples.load(Ordering::Relaxed),
            micros: self.micros.load(Ordering::Relaxed),
        }
    }
}

#[derive(Serialize)]
struct TimingSnapshot {
    samples: u64,
    micros: u64,
}

struct Timer(&'static Timing, Instant);

impl Drop for Timer {
    fn drop(&mut self) {
        self.0.micros.fetch_add(self.1.elapsed().as_micros() as u64, Ordering::Relaxed);
        self.0.samples.fetch_add(1, Ordering::Relaxed);
    }
}

// Private aggregate timings for successfully committed submissions. Slots are
// held for failed work too, so do not replace the all-outcome permit timer.
#[derive(Clone, Copy)]
pub(super) enum Submission {
    Text,
    Other,
    Workflow,
    Child,
}

#[derive(Clone, Copy, Default, Serialize)]
struct Committed {
    samples: u64,
    checkout_us: u64,
    begin_us: u64,
    body_us: u64,
    commit_us: u64,
}

static COMMITTED: LazyLock<[Mutex<Committed>; 4]> = LazyLock::new(Default::default);

fn committed() -> BTreeMap<&'static str, Committed> {
    ["text", "other", "workflow", "child"].into_iter().zip(COMMITTED.iter())
        .map(|(label, row)| (label, *row.lock().unwrap_or_else(|e| e.into_inner())))
        .collect()
}

struct Stages {
    kind: Submission,
    acquired: Instant,
    checked_out: Instant,
    begun: Instant,
}

impl Stages {
    fn finish(self, sent: Instant) {
        let done = Instant::now();
        let mut total = COMMITTED[self.kind as usize].lock().unwrap_or_else(|e| e.into_inner());
        total.samples += 1;
        total.checkout_us += (self.checked_out - self.acquired).as_micros() as u64;
        total.begin_us += (self.begun - self.checked_out).as_micros() as u64;
        total.body_us += (sent - self.begun).as_micros() as u64;
        total.commit_us += (done - sent).as_micros() as u64;
    }
}

static QUEUE_TIME: Timing = Timing::new();
static BEGIN_TIME: Timing = Timing::new();
static PERMIT_TIME: Timing = Timing::new();

struct Lane {
    process: Arc<Semaphore>,
    process_limit: usize,
    accounts: Mutex<HashMap<AccountId, Arc<Semaphore>>>,
    account_limit: usize,
    rejected: AtomicU64,
}

#[derive(Clone, Copy)]
enum RejectionPoint {
    WaiterLimit,
    AccountPermit,
    ProcessPermit,
    SharedPoolPermit,
    TransactionStart,
    DatabaseWait,
}

impl RejectionPoint {
    const ALL: [(Self, &'static str); 6] = [
        (Self::WaiterLimit, "waiter_limit"),
        (Self::AccountPermit, "account_permit"),
        (Self::ProcessPermit, "process_permit"),
        (Self::SharedPoolPermit, "shared_pool_permit"),
        (Self::TransactionStart, "transaction_start"),
        (Self::DatabaseWait, "database_wait"),
    ];

    fn counter(self) -> &'static AtomicU64 {
        &ADMISSION_REJECTIONS[self as usize]
    }
}

impl Lane {
    fn new(process_limit: usize, account_limit: usize) -> Self {
        Self {
            process: Arc::new(Semaphore::new(process_limit)),
            process_limit,
            accounts: Mutex::default(),
            account_limit,
            rejected: AtomicU64::new(0),
        }
    }

    fn active(&self) -> usize {
        self.process_limit - self.process.available_permits()
    }
}

#[derive(Serialize)]
pub(super) struct Signals {
    committed_submissions: BTreeMap<&'static str, Committed>,
    admission_active: usize,
    admission_capacity: usize,
    admission_account_capacity: usize,
    admission_rejected_total: u64,
    admission_queue_time: TimingSnapshot,
    admission_begin_time: TimingSnapshot,
    admission_permit_time: TimingSnapshot,
    admission_rejections_by_cause: BTreeMap<&'static str, u64>,
    cancellation_active: usize,
    cancellation_capacity: usize,
    cancellation_account_capacity: usize,
    cancellation_rejected_total: u64,
    content_mutation_active: usize,
    content_mutation_capacity: usize,
    content_mutation_account_capacity: usize,
    content_mutation_rejected_total: u64,
    default_project_active: usize,
    default_project_capacity: usize,
    default_project_rejected_total: u64,
}

pub(super) fn signals() -> Signals {
    Signals {
        committed_submissions: committed(),
        admission_active: ADMISSIONS.active(),
        admission_queue_time: QUEUE_TIME.snapshot(),
        admission_begin_time: BEGIN_TIME.snapshot(),
        admission_permit_time: PERMIT_TIME.snapshot(),
        admission_capacity: ADMISSIONS.process_limit,
        admission_account_capacity: ADMISSIONS.account_limit,
        admission_rejected_total: ADMISSIONS.rejected.load(Ordering::Relaxed),
        admission_rejections_by_cause: RejectionPoint::ALL
            .into_iter()
            .map(|(point, label)| (label, point.counter().load(Ordering::Relaxed)))
            .collect(),
        cancellation_active: CANCELLATIONS.active(),
        cancellation_capacity: CANCELLATIONS.process_limit,
        cancellation_account_capacity: CANCELLATIONS.account_limit,
        cancellation_rejected_total: CANCELLATIONS.rejected.load(Ordering::Relaxed),
        content_mutation_active: CONTENT_MUTATIONS.active(),
        content_mutation_capacity: CONTENT_MUTATIONS.process_limit,
        content_mutation_account_capacity: CONTENT_MUTATIONS.account_limit,
        content_mutation_rejected_total: CONTENT_MUTATIONS.rejected.load(Ordering::Relaxed),
        default_project_active: DEFAULT_PROJECTS.active(),
        default_project_capacity: DEFAULT_PROJECTS.process_limit,
        default_project_rejected_total: DEFAULT_PROJECTS.rejected.load(Ordering::Relaxed),
    }
}

struct AccountSlots {
    lane: &'static Lane,
    id: AccountId,
    slots: Arc<Semaphore>,
}

impl AccountSlots {
    fn for_account(lane: &'static Lane, id: &AccountId) -> Self {
        let mut accounts = lane.accounts.lock().expect("database write accounts");
        let slots = accounts
            .entry(id.clone())
            .or_insert_with(|| Arc::new(Semaphore::new(lane.account_limit)));
        Self {
            lane,
            id: id.clone(),
            slots: Arc::clone(slots),
        }
    }
}

impl Drop for AccountSlots {
    fn drop(&mut self) {
        let mut accounts = self.lane.accounts.lock().expect("database write accounts");
        if Arc::strong_count(&self.slots) == 2 {
            accounts.remove(&self.id);
        }
    }
}

struct Permits {
    _pool: OwnedSemaphorePermit,
    _process: OwnedSemaphorePermit,
    _slot: OwnedSemaphorePermit,
    // Drop the owned permit before checking whether the account has any users left.
    _account: AccountSlots,
    _held: Option<Timer>,
}

impl Permits {
    async fn acquire(kind: WriteKind, account: &AccountId) -> ApiResult<Self> {
        let _queued = QUEUE_TIME.start(kind);
        let _waiting = if matches!(kind, WriteKind::Admission) {
            Some(ADMISSION_WAITERS.try_acquire().map_err(|_| kind.busy(RejectionPoint::WaiterLimit))?)
        } else {
            None
        };
        let lane = kind.lane();
        let account = AccountSlots::for_account(lane, account);
        let mut waiting_on = RejectionPoint::AccountPermit;
        let acquire = async {
            let slot = Arc::clone(&account.slots).acquire_owned().await?;
            waiting_on = RejectionPoint::ProcessPermit;
            let process = Arc::clone(&lane.process).acquire_owned().await?;
            waiting_on = RejectionPoint::SharedPoolPermit;
            let pool = kind.pool_slot().await?;
            Ok::<_, tokio::sync::AcquireError>((slot, process, pool))
        };
        let wait = if matches!(kind, WriteKind::Admission) { ADMISSION_QUEUE_WAIT } else { QUEUE_WAIT };
        let Ok(Ok((slot, process, pool))) = tokio::time::timeout(wait, acquire).await else {
            return Err(kind.busy(waiting_on));
        };
        Ok(Self {
            _pool: pool,
            _process: process,
            _slot: slot,
            _account: account,
            _held: PERMIT_TIME.start(kind),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum WriteKind {
    Admission,
    Cancellation,
    ContentMutation,
    DefaultProject,
}

impl WriteKind {
    fn lane(self) -> &'static Lane {
        match self {
            Self::Admission => &ADMISSIONS,
            Self::Cancellation => &CANCELLATIONS,
            Self::ContentMutation => &CONTENT_MUTATIONS,
            Self::DefaultProject => &DEFAULT_PROJECTS,
        }
    }

    async fn pool_slot(self) -> Result<OwnedSemaphorePermit, tokio::sync::AcquireError> {
        if matches!(self, Self::Cancellation) {
            return tokio::select! {
                biased;
                reserved = Arc::clone(&CANCELLATION_RESERVE).acquire_owned() => reserved,
                shared = Arc::clone(&POOL_SLOTS).acquire_owned() => shared,
            };
        }
        Arc::clone(&POOL_SLOTS).acquire_owned().await
    }

    fn busy(self, point: RejectionPoint) -> ApiError {
        self.lane().rejected.fetch_add(1, Ordering::Relaxed);
        match self {
            Self::Admission => {
                point.counter().fetch_add(1, Ordering::Relaxed);
                ApiError::DatabaseBusy
            }
            Self::DefaultProject => ApiError::DatabaseBusy,
            Self::Cancellation => ApiError::CancellationBusy,
            Self::ContentMutation => ApiError::ContentMutationBusy,
        }
    }

    pub(super) fn backpressure(self, error: ApiError) -> ApiError {
        match error {
            ApiError::DatabaseWait(_) => self.busy(RejectionPoint::DatabaseWait),
            other => other,
        }
    }

    pub(super) async fn begin(
        self,
        pool: &db::PgPool,
        account: &AccountId,
    ) -> ApiResult<WriteTransaction> {
        self.start(pool, account, None).await
    }

    pub(super) async fn submit(
        pool: &db::PgPool, account: &AccountId, operation: Submission,
    ) -> ApiResult<WriteTransaction> {
        Self::Admission.start(pool, account, Some(operation)).await
    }

    async fn start(
        self, pool: &db::PgPool, account: &AccountId, kind: Option<Submission>,
    ) -> ApiResult<WriteTransaction> {
        let permits = Permits::acquire(self, account).await?;
        let acquired = Instant::now();
        // Configure the transaction in the BEGIN exchange while preserving tighter operator limits.
        let statement = match self {
            Self::Admission => timed_write!(20000, 24000),
            Self::Cancellation | Self::ContentMutation => timed_write!(3500, 5000),
            Self::DefaultProject => timed_write!(1500, 2000),
        };
        let _starting = BEGIN_TIME.start(self);
        let open = async {
            let connection = pool.acquire().await?;
            let checked_out = Instant::now();
            let (tx, guard) = transaction_start::begin_on(connection, statement, permits).await?;
            Ok::<_, sqlx::Error>((tx, guard, checked_out))
        };
        let (tx, permits, checked_out) = tokio::time::timeout(CONNECTION_WAIT, open)
            .await
            .map_err(|_| self.busy(RejectionPoint::TransactionStart))??;
        let stages = kind.map(|kind| Stages { kind, acquired, checked_out, begun: Instant::now() });
        Ok(WriteTransaction { tx: Some(tx), permits: Some(permits), stages })
    }
}

pub(super) struct WriteTransaction {
    tx: Option<Transaction<'static, Postgres>>,
    permits: Option<Permits>,
    stages: Option<Stages>,
}

impl WriteTransaction {
    pub(super) fn transaction(&mut self) -> &mut Transaction<'static, Postgres> {
        self.tx.as_mut().expect("active write transaction")
    }

    pub(super) async fn commit(mut self) -> ApiResult<()> {
        // Once commit starts, keep the connection's permits until PostgreSQL responds.
        tokio::spawn(async move {
            let tx = self.tx.take().expect("active write transaction");
            let sent = Instant::now();
            let result = tx.commit().await;
            if result.is_ok() {
                if let Some(stages) = self.stages.take() {
                    stages.finish(sent);
                }
            }
            result
        })
        .await
        .map_err(|error| ApiError::Internal(format!("database commit task failed: {error}")))??;
        Ok(())
    }
}

impl Drop for WriteTransaction {
    fn drop(&mut self) {
        if let (Some(tx), Some(permits)) = (self.tx.take(), self.permits.take()) {
            // A cancelled request can leave an in-flight statement on the connection.
            tokio::spawn(async move {
                let _ = tx.rollback().await;
                drop(permits);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_can_use_its_reserve_while_shared_slots_are_full() {
        let shared = Arc::clone(&POOL_SLOTS)
            .acquire_many_owned(shared_pool_limit() as u32)
            .await
            .unwrap();
        let account = AccountId::generate();
        let cancellation = Permits::acquire(WriteKind::Cancellation, &account)
            .await
            .expect("one reserved slot must remain available");
        assert_eq!(CANCELLATION_RESERVE.available_permits(), 0);
        let rejected = signals().admission_rejections_by_cause["shared_pool_permit"];
        assert!(matches!(
            Permits::acquire(WriteKind::Admission, &account).await,
            Err(ApiError::DatabaseBusy)
        ));
        assert!(signals().admission_rejections_by_cause["shared_pool_permit"] > rejected);
        drop(cancellation);
        assert_eq!(CANCELLATION_RESERVE.available_permits(), 1);
        drop(shared);
    }
}
