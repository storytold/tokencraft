// The eligible operations are independent, fully consumed autocommit
// statements. Never hold a connection across provider I/O, share transactions,
// or transfer a checkout after a cancellation or database error.
use std::{collections::VecDeque, sync::{Arc, Mutex}, time::{Duration, Instant}};
use sqlx::{Connection, PgConnection, PgPool, Postgres, pool::PoolConnection};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

const PARALLEL: usize = 3;
const TURN_LIMIT: u8 = 4;
const MAX_AGE: Duration = Duration::from_millis(120);
const MAX_WAIT: Duration = Duration::from_millis(12);

pub(super) struct Turn {
    connection: PoolConnection<Postgres>,
    slot: Option<OwnedSemaphorePermit>,
    started: Instant,
    uses: u8,
}

impl AsMut<PgConnection> for Turn {
    fn as_mut(&mut self) -> &mut PgConnection { &mut self.connection }
}

/// Owned by a single worker loop. The pool is fixed for the life of the loop.
/// Slots only limit direct reuse. Unrelated claims and reads use the same
/// ordinary pool and can never queue behind an idle checkout here.
pub(super) struct QueueWrites {
    pool: PgPool,
    slots: Arc<Semaphore>,
    waiting: Mutex<VecDeque<oneshot::Sender<Turn>>>,
}

impl QueueWrites {
    pub(super) fn new(pool: PgPool) -> Self {
        Self { pool, slots: Arc::new(Semaphore::new(PARALLEL)), waiting: Mutex::default() }
    }

    fn register(&self) -> oneshot::Receiver<Turn> {
        let (send, receive) = oneshot::channel();
        let mut queue = self.waiting.lock().unwrap();
        queue.retain(|sender| !sender.is_closed());
        queue.push_back(send);
        receive
    }

    async fn checkout(&self) -> sqlx::Result<Option<Turn>> {
        let permit = match Arc::clone(&self.slots).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) if self.pool.num_idle() != 0 => {
                // This count is only a scheduling hint. Use normal acquisition
                // so all connection checks and queue fairness still apply.
                return Ok(None);
            }
            Err(_) => {
                let next = self.register();
                tokio::select! {
                    biased;
                    // A woken waiter may sit unscheduled past the age limit.
                    ready = next => return Ok(ready.ok().filter(|turn| self.reusable(turn))),
                    slot = Arc::clone(&self.slots).acquire_owned() => slot.expect("private semaphore"),
                    // A slow writer must not stall all other receipts. Fall
                    // back to a normal checkout without canceling an acquire.
                    _ = tokio::time::sleep(MAX_WAIT) => return Ok(None),
                }
            }
        };
        let connection = self.pool.acquire().await?;
        Ok(Some(Turn { connection, slot: Some(permit), started: Instant::now(), uses: 0 }))
    }

    pub(super) async fn acquire(&self) -> sqlx::Result<Turn> {
        if let Some(turn) = self.checkout().await? {
            return Ok(turn);
        }
        let connection = self.pool.acquire().await?;
        Ok(Turn { connection, slot: None, started: Instant::now(), uses: 0 })
    }

    fn reusable(&self, turn: &Turn) -> bool {
        turn.slot.is_some() && turn.uses < TURN_LIMIT && turn.started.elapsed() < MAX_AGE
            && !self.pool.is_closed() && !turn.connection.is_in_transaction()
    }

    pub(super) fn release(&self, mut turn: Turn) {
        turn.uses += 1;
        if !self.reusable(&turn) {
            return;
        }
        loop {
            // No await and no I/O under this lock. A canceled receiver may
            // race our send. Try the next live waiter or return to SQLx.
            let Some(sender) = self.waiting.lock().unwrap().pop_front() else { return };
            match sender.send(turn) {
                Ok(()) => return,
                Err(unused) => turn = unused,
            }
        }
    }

    pub(super) async fn write<T>(
        &self, statement: impl AsyncFnOnce(&mut PgConnection) -> sqlx::Result<T>,
    ) -> sqlx::Result<T> {
        let mut turn = self.acquire().await?;
        let value = statement(&mut turn.connection).await?;
        self.release(turn);
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn backend(conn: &mut PgConnection) -> sqlx::Result<i32> {
        sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(conn).await
    }

    #[tokio::test]
    async fn clean_turn_uses_one_checkout_and_stops_at_the_bound() {
        let writes = QueueWrites::new(db::test_fixtures::create_test_pool().await);
        let mut turn = writes.checkout().await.unwrap().unwrap();
        let pid = backend(&mut turn.connection).await.unwrap();
        for uses in 1..TURN_LIMIT {
            let dead = writes.register();
            let mut live = writes.register();
            drop(dead);
            // Test the count bound independently of host scheduling.
            turn.started = Instant::now();
            writes.release(turn);
            turn = live.try_recv().ok().unwrap();
            assert_eq!(turn.uses, uses);
            assert_eq!(backend(&mut turn.connection).await.unwrap(), pid);
            assert!(!turn.connection.is_in_transaction());
        }
        let mut next = writes.register();
        writes.release(turn);
        assert!(next.try_recv().is_err());
        assert_eq!(writes.slots.available_permits(), PARALLEL);
        let mut old = writes.checkout().await.unwrap().unwrap();
        old.started -= MAX_AGE;
        writes.release(old);
        assert!(next.try_recv().is_err());
        assert_eq!(writes.slots.available_permits(), PARALLEL);
    }

    #[tokio::test]
    async fn delayed_handoff_expires_before_reuse_and_direct_checkouts_never_transfer() {
        let writes = QueueWrites::new(db::test_fixtures::create_test_pool().await);
        let mut turn = writes.acquire().await.unwrap();
        let waiting = writes.register();
        turn.started = Instant::now();
        writes.release(turn);
        let mut received = waiting.await.unwrap_or_else(|_| panic!("missing handoff"));
        assert!(writes.reusable(&received));
        received.started -= MAX_AGE;
        assert!(!writes.reusable(&received));
        drop(received);
        let held = Arc::clone(&writes.slots).acquire_many_owned(PARALLEL as u32).await.unwrap();
        let mut spare = writes.pool.acquire().await.unwrap();
        spare.return_to_pool().await;
        let mut next = writes.register();
        let direct = writes.acquire().await.unwrap();
        assert!(direct.slot.is_none());
        writes.release(direct);
        assert!(next.try_recv().is_err());
        drop(held);
    }

    #[tokio::test]
    async fn failed_and_cancelled_writes_do_not_pass_on_the_checkout() {
        let writes = QueueWrites::new(db::test_fixtures::create_test_pool().await);
        let mut pending = writes.register();
        let error = writes.write(async |conn| {
            sqlx::query("SELECT 1 / 0").execute(conn).await
        }).await.unwrap_err();
        assert_eq!(error.as_database_error().unwrap().code().as_deref(), Some("22012"));
        assert!(pending.try_recv().is_err());
        let (started, ready) = oneshot::channel();
        {
            let in_flight = writes.write(async move |conn| {
                backend(conn).await?;
                let _ = started.send(());
                std::future::pending::<sqlx::Result<()>>().await
            });
            tokio::select! {
                _ = in_flight => panic!("write completed before cancellation"),
                result = ready => result.unwrap(),
            }
        }
        assert!(pending.try_recv().is_err());
        assert_eq!(writes.slots.available_permits(), PARALLEL);
        drop(pending);
        assert!(writes.write(backend).await.unwrap() > 0);
        assert!(writes.waiting.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn idle_pool_bypasses_the_wait_when_every_reuse_slot_is_occupied() {
        let writes = QueueWrites::new(db::test_fixtures::create_test_pool().await);
        let held = Arc::clone(&writes.slots).acquire_many_owned(PARALLEL as u32).await.unwrap();
        let mut spare = writes.pool.acquire().await.unwrap();
        spare.return_to_pool().await;
        assert!(writes.pool.num_idle() > 0);
        assert!(writes.checkout().await.unwrap().is_none());
        assert!(writes.waiting.lock().unwrap().is_empty());
        assert!(writes.write(backend).await.unwrap() > 0);
        assert!(writes.waiting.lock().unwrap().is_empty());
        drop(held);
    }

    #[tokio::test]
    async fn blocked_slots_allow_normal_checkout_and_prune_expired_waiters() {
        let writes = QueueWrites::new(db::test_fixtures::create_test_pool().await);
        let held = Arc::clone(&writes.slots).acquire_many_owned(PARALLEL as u32).await.unwrap();
        let mut checked_out = Vec::new();
        for _ in 0..writes.pool.options().get_max_connections() {
            checked_out.push(writes.pool.acquire().await.unwrap());
        }
        assert_eq!(writes.pool.num_idle(), 0);
        for _ in 0..3 {
            assert!(writes.checkout().await.unwrap().is_none());
            let queue = writes.waiting.lock().unwrap();
            assert_eq!(queue.len(), 1);
            assert!(queue[0].is_closed());
        }
        drop(held);
        drop(checked_out);
        assert!(writes.write(backend).await.unwrap() > 0);
        assert!(writes.waiting.lock().unwrap().is_empty());
        assert_eq!(writes.slots.available_permits(), PARALLEL);
    }

    #[tokio::test]
    async fn queued_call_observes_prior_commit_in_a_new_transaction() {
        let writes = QueueWrites::new(db::test_fixtures::create_test_pool().await);
        let held = Arc::clone(&writes.slots).acquire_many_owned((PARALLEL - 1) as u32).await.unwrap();
        let mut turn = writes.checkout().await.unwrap().unwrap();
        let mut others = Vec::new();
        for _ in 1..writes.pool.options().get_max_connections() {
            others.push(writes.pool.acquire().await.unwrap());
        }
        assert_eq!(writes.pool.num_idle(), 0);
        let id: i64 = sqlx::query_scalar("SELECT txid_current()").fetch_one(&mut *turn.connection).await.unwrap();
        let pid = backend(&mut turn.connection).await.unwrap();
        turn.started = Instant::now();
        let read = writes.write(async |conn| {
            sqlx::query_as::<_, (i32, i64)>("SELECT pg_backend_pid(), txid_current()").fetch_one(conn).await
        });
        let release = async {
            assert_eq!(writes.waiting.lock().unwrap().len(), 1);
            writes.release(turn);
        };
        let (answer, ()) = tokio::join!(biased; read, release);
        let (same, new_id) = answer.unwrap();
        assert_eq!(same, pid);
        assert_ne!(new_id, id);
        drop(held);
        assert_eq!(writes.slots.available_permits(), PARALLEL);
    }
}
