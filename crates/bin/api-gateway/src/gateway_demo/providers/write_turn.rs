// The eligible operations are independent, fully consumed autocommit
// statements. Never hold a connection across provider I/O, share transactions,
// or transfer a checkout after a cancellation or database error.
use std::{collections::VecDeque, sync::{Arc, Mutex}, time::{Duration, Instant}};
use crate::gateway_demo::readiness::Readiness;
use sqlx::{Connection, PgConnection, PgPool, Postgres, pool::PoolConnection};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

const PARALLEL: usize = 3;
// On pools of 18+ reserve one reuse slot for a completed media claim.
// This bounds shared checkouts (not the number of concurrent DB writes).
fn write_slots(max_connections: u32) -> (usize, usize) {
    // Leave at least half of a large pool outside reusable turns for
    // claims, recovery and ordinary checkouts. Preserve small pool limits.
    let total = if max_connections >= 20 {
        (max_connections as usize / 2).min(12)
    } else {
        (max_connections as usize / 3).max(PARALLEL)
    };
    let claim = usize::from(total > 5);
    (total - claim, claim)
}

const TURN_LIMIT: u8 = 4;
const MAX_AGE: Duration = Duration::from_millis(120);
// Park only clean connections between closely spaced writes. Each
// checkout remains inside the original parallelism, age and use bounds.
const IDLE_GRACE: Duration = Duration::from_millis(8);
const MAX_WAIT: Duration = Duration::from_millis(12);

pub(super) struct Turn {
    connection: PoolConnection<Postgres>,
    slot: Option<OwnedSemaphorePermit>,
    started: Instant,
    uses: u8,
    from_claim: bool,
}

impl AsMut<PgConnection> for Turn {
    fn as_mut(&mut self) -> &mut PgConnection { &mut self.connection }
}

struct Standby {
    turn: Turn,
    deadline: Instant,
    ticket: Arc<()>,
}

/// Owned by a single worker loop. The pool is fixed for the life of the loop.
/// Park only when another connection is idle. Contending waiters always
/// receive a handoff first. No provider call owns a parked checkout.
pub(super) struct QueueWrites {
    pool: PgPool,
    slots: Arc<Semaphore>,
    claim_slot: Arc<Semaphore>,
    readiness: Arc<Readiness>,
    standby: Arc<Mutex<VecDeque<Standby>>>,
    standby_limit: usize,
    waiting: Mutex<VecDeque<oneshot::Sender<Turn>>>,
}

impl QueueWrites {
    pub(super) fn new(pool: PgPool, readiness: Arc<Readiness>) -> Self {
        let (ordinary, claim) = write_slots(pool.options().get_max_connections());
        Self {
            slots: Arc::new(Semaphore::new(ordinary)),
            claim_slot: Arc::new(Semaphore::new(claim)),
            readiness,
            pool,
            waiting: Mutex::default(),
            standby: Arc::default(),
            standby_limit: if ordinary >= 9 { 3 } else { 1 },
        }
    }

    fn register(&self) -> oneshot::Receiver<Turn> {
        let (send, receive) = oneshot::channel();
        let mut queue = self.waiting.lock().unwrap();
        queue.retain(|sender| !sender.is_closed());
        // Pair with release holding the queue lock through park. A spare
        // may have arrived between the fast path and registration.
        if let Some(turn) = self.take_standby() {
            let _ = send.send(turn);
        } else {
            queue.push_back(send);
        }
        receive
    }

    fn take_standby(&self) -> Option<Turn> {
        let mut parked = self.standby.lock().unwrap();
        while let Some(ready) = parked.pop_front() {
            if Instant::now() < ready.deadline && self.reusable(&ready.turn) {
                return Some(ready.turn);
            }
        }
        None
    }

    fn park(&self, turn: Turn) {
        if self.pool.num_idle() == 0 || self.pool.is_closed() {
            return;
        }
        let deadline = (Instant::now() + IDLE_GRACE).min(turn.started + MAX_AGE);
        let ticket = Arc::new(());
        {
            let mut slot = self.standby.lock().unwrap();
            // Keep spare capacity in the SQLx pool even during bursts.
            if slot.len() >= self.standby_limit || self.pool.num_idle() <= slot.len() {
                return;
            }
            slot.push_back(Standby { turn, deadline, ticket: Arc::clone(&ticket) });
        }
        // A stale timer must never dispose of a subsequent checkout. A weak
        // reference lets worker shutdown release the connection immediately.
        let slot = Arc::downgrade(&self.standby);
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline.into()).await;
            if let Some(slot) = slot.upgrade() {
                slot.lock().unwrap().retain(|ready| !Arc::ptr_eq(&ready.ticket, &ticket));
            }
        });
    }

    async fn checkout(&self) -> sqlx::Result<Option<Turn>> {
        if let Some(turn) = self.take_standby() {
            return Ok(Some(turn));
        }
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
        Ok(Some(Turn { connection, slot: Some(permit), started: Instant::now(), uses: 0, from_claim: false }))
    }

    // Only after the scheduler has declined this clean claim checkout. Keep
    // the original age and use count. No waiting for a slot or new SQL.
    pub(super) fn offer_claim(&self, connection: PoolConnection<Postgres>, started: Instant, uses: u8) {
        let Ok(slot) = Arc::clone(&self.claim_slot).try_acquire_owned() else { return };
        self.handoff(Turn { connection, slot: Some(slot), started, uses, from_claim: true });
    }

    pub(super) async fn acquire_connector(&self) -> sqlx::Result<Turn> {
        let turn = self.acquire().await?;
        self.readiness.record_connector_checkout(turn.uses != 0, turn.from_claim);
        Ok(turn)
    }

    pub(super) async fn acquire(&self) -> sqlx::Result<Turn> {
        if let Some(turn) = self.checkout().await? {
            return Ok(turn);
        }
        let connection = self.pool.acquire().await?;
        Ok(Turn { connection, slot: None, started: Instant::now(), uses: 0, from_claim: false })
    }

    fn reusable(&self, turn: &Turn) -> bool {
        turn.slot.is_some() && turn.uses < TURN_LIMIT && turn.started.elapsed() < MAX_AGE
            && !self.pool.is_closed() && !turn.connection.is_in_transaction()
    }

    pub(super) fn release(&self, mut turn: Turn) {
        turn.uses += 1;
        turn.from_claim = false;
        self.handoff(turn);
    }

    fn handoff(&self, mut turn: Turn) {
        if !self.reusable(&turn) {
            return;
        }
        loop {
            // No await and no I/O under this lock. A canceled receiver may
            // race our send. Try the next live waiter or return to SQLx.
            let mut queue = self.waiting.lock().unwrap();
            let Some(sender) = queue.pop_front() else {
                self.park(turn);
                return;
            };
            drop(queue);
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

    fn test_writes(pool: PgPool) -> QueueWrites {
        use crate::gateway_demo::process::{ProcessRole, WorkerLanes};
        let ready = Readiness::new(ProcessRole::Worker, WorkerLanes::Requests, true, None, "postgresql");
        QueueWrites::new(pool, Arc::new(ready))
    }

    async fn backend(conn: &mut PgConnection) -> sqlx::Result<i32> {
        sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(conn).await
    }

    #[tokio::test]
    async fn unused_claim_connection_serves_a_fresh_write_without_a_pool_return() {
        let fixture = db::test_fixtures::create_test_pool().await;
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(22)
            .connect_with(fixture.connect_options().as_ref().clone()).await.unwrap();
        let writes = test_writes(pool.clone());
        let mut claim = pool.acquire().await.unwrap();
        let sql = "SELECT pg_backend_pid(), txid_current()";
        let mut tx = claim.begin().await.unwrap();
        let (pid, before): (i32, i64) = sqlx::query_as(sql).fetch_one(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let waiting = writes.register();
        let started = Instant::now();
        writes.offer_claim(claim, started, TURN_LIMIT - 1);
        let mut turn = waiting.await.unwrap_or_else(|_| panic!("missing claim handoff"));
        assert_eq!(turn.started, started);
        assert_eq!(turn.uses, TURN_LIMIT - 1);
        assert!(turn.from_claim && !turn.connection.is_in_transaction());
        let (same, after): (i32, i64) = sqlx::query_as(sql).fetch_one(turn.as_mut()).await.unwrap();
        assert_eq!(pid, same);
        assert_ne!(before, after);
        let mut next = writes.register();
        writes.release(turn);
        assert!(next.try_recv().is_err());
        assert_eq!(writes.claim_slot.available_permits(), 1);
        pool.close().await;
    }

    #[tokio::test]
    async fn claim_handoff_rejects_stale_busy_or_uncommitted_checkouts() {
        let fixture = db::test_fixtures::create_test_pool().await;
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(22)
            .connect_with(fixture.connect_options().as_ref().clone()).await.unwrap();
        let writes = test_writes(pool.clone());
        let mut waiting = writes.register();
        writes.offer_claim(pool.acquire().await.unwrap(), Instant::now() - MAX_AGE, 1);
        writes.offer_claim(pool.acquire().await.unwrap(), Instant::now(), TURN_LIMIT);
        let mut uncommitted = pool.acquire().await.unwrap();
        // Use SQLx's transaction manager so its depth counter also sees BEGIN.
        // Discard this test socket instead of recycling an open transaction.
        uncommitted.close_on_drop();
        std::mem::forget(uncommitted.begin().await.unwrap());
        assert!(uncommitted.is_in_transaction());
        writes.offer_claim(uncommitted, Instant::now(), 1);
        let held = writes.claim_slot.try_acquire().unwrap();
        writes.offer_claim(pool.acquire().await.unwrap(), Instant::now(), 1);
        assert!(waiting.try_recv().is_err());
        drop(held);
        drop(waiting);
        pool.close().await;
    }

    #[tokio::test]
    async fn clean_turn_uses_one_checkout_and_stops_at_the_bound() {
        let writes = test_writes(db::test_fixtures::create_test_pool().await);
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
        let writes = test_writes(db::test_fixtures::create_test_pool().await);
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
        let writes = test_writes(db::test_fixtures::create_test_pool().await);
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
        let writes = test_writes(db::test_fixtures::create_test_pool().await);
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
        let writes = test_writes(db::test_fixtures::create_test_pool().await);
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
        wait_for_return(&writes).await;
        assert_eq!(writes.slots.available_permits(), PARALLEL);
    }

    #[tokio::test]
    async fn queued_call_observes_prior_commit_in_a_new_transaction() {
        let writes = test_writes(db::test_fixtures::create_test_pool().await);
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

    async fn wait_for_return(writes: &QueueWrites) {
        let all = writes.slots.clone().acquire_many_owned(PARALLEL as u32);
        let permits = tokio::time::timeout(Duration::from_secs(2), all).await.unwrap().unwrap();
        drop(permits);
    }

    #[test]
    fn worker_reserves_at_most_one_claim_slot_inside_the_reuse_limit() {
        assert_eq!(write_slots(10), (3, 0));
        assert_eq!(write_slots(12), (4, 0));
        assert_eq!(write_slots(15), (5, 0));
        assert_eq!(write_slots(18), (5, 1));
        assert_eq!(write_slots(19), (5, 1));
        assert_eq!(write_slots(20), (9, 1));
        assert_eq!(write_slots(22), (10, 1));
        assert_eq!(write_slots(60), (11, 1));
    }

    #[tokio::test]
    async fn burst_handoffs_are_bounded_and_skip_expired_checkouts() {
        let fixture = db::test_fixtures::create_test_pool().await;
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(22)
            .connect_with(fixture.connect_options().as_ref().clone()).await.unwrap();
        let writes = test_writes(pool.clone());
        let mut turns = Vec::new();
        for _ in 0..4 {
            turns.push(writes.acquire().await.unwrap());
        }
        let mut spare = Vec::new();
        for _ in 0..3 {
            spare.push(pool.acquire().await.unwrap());
        }
        for mut connection in spare {
            connection.return_to_pool().await;
        }
        for mut turn in turns {
            turn.started = Instant::now();
            writes.release(turn);
        }
        {
            let mut parked = writes.standby.lock().unwrap();
            assert_eq!(parked.len(), 3);
            parked[0].deadline = Instant::now();
        }
        assert_eq!(writes.take_standby().unwrap().uses, 1);
        assert_eq!(writes.take_standby().unwrap().uses, 1);
        assert!(writes.take_standby().is_none());
        assert_eq!(writes.slots.available_permits(), 10);
    }

    #[tokio::test]
    async fn standby_uses_fresh_transactions_and_expires_without_new_arrivals() {
        let writes = test_writes(db::test_fixtures::create_test_pool().await);
        let mut first = writes.acquire().await.unwrap();
        let mut spare = writes.pool.acquire().await.unwrap();
        spare.return_to_pool().await;
        let sql = "SELECT pg_backend_pid(), txid_current()";
        let (pid, tx): (i32, i64) = sqlx::query_as(sql).fetch_one(first.as_mut()).await.unwrap();
        first.started = Instant::now();
        writes.release(first);
        let mut next = writes.acquire().await.unwrap();
        assert_eq!(next.uses, 1);
        let (same, other): (i32, i64) = sqlx::query_as(sql).fetch_one(next.as_mut()).await.unwrap();
        assert_eq!(pid, same);
        assert_ne!(tx, other);
        writes.release(next);
        wait_for_return(&writes).await;
        assert!(writes.standby.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn no_parking_without_headroom_and_no_reuse_past_deadline() {
        let writes = test_writes(db::test_fixtures::create_test_pool().await);
        let mut turn = writes.acquire().await.unwrap();
        let mut others = Vec::new();
        for _ in 1..writes.pool.options().get_max_connections() {
            others.push(writes.pool.acquire().await.unwrap());
        }
        turn.started = Instant::now();
        writes.release(turn);
        assert_eq!(writes.slots.available_permits(), PARALLEL);
        let mut turn = writes.acquire().await.unwrap();
        others.pop().unwrap().return_to_pool().await;
        turn.started = Instant::now();
        writes.release(turn);
        writes.standby.lock().unwrap().front_mut().unwrap().deadline = Instant::now();
        assert!(writes.take_standby().is_none());
        assert_eq!(writes.slots.available_permits(), PARALLEL);
    }
}
