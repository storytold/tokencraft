use std::{
    collections::HashMap,
    sync::{Arc, OnceLock, atomic::{AtomicUsize, Ordering}},
    time::{Duration, Instant},
};

use db_queries::gateway_requests::{
    self, chat_recovery, connector_completions, connector_recovery,
    queued_runs::{self, ClaimedQueuePoll, PollBindings, MAX_PROVIDER_POLL_CLAIM},
    ClaimedProviderRun, SubmitBindings, MAX_CHAT_SUBMISSION_CLAIM, MAX_CONNECTOR_SUBMISSION_CLAIM,
};
use tokio::{task::{Id, JoinSet}, time::MissedTickBehavior};
use tracing::Instrument;

use crate::{
    error::database_connection_interrupted,
    gateway_demo::{catalog_refresh::CatalogStore, readiness::Readiness},
    middleware::trace_context::work_span,
};

use super::{completion, dispatch, log_database_error, observe_queue, recover_chat, ProviderRuntime};

const MAX_CONCURRENT_CLAIMS: usize = 2;
const REFILL_TARGET: usize = 4;
// Increase only the opportunistic top-up after a full media submission.
// The initial allocation and all hard limits remain unchanged.
const MEDIA_REFILL_TARGET: usize = 8;
// Under sustained demand, let small reservations grow before taking a connection.
// A full claim is the only demand signal. Never wait with a checked-out connection.
const SUBMIT_GATHER_TARGET: usize = REFILL_TARGET;
// One scheduling window, measured from reservation, never from checkout.
const SUBMIT_GATHER: Duration = Duration::from_millis(24);
const _: () = assert!(SUBMIT_GATHER_TARGET <= MEDIA_REFILL_TARGET
    && MEDIA_REFILL_TARGET <= MAX_CONNECTOR_SUBMISSION_CLAIM
    && REFILL_TARGET <= MAX_CHAT_SUBMISSION_CLAIM && REFILL_TARGET <= MAX_PROVIDER_POLL_CLAIM);
const INDEPENDENT_CLAIM_CAPACITY: usize =
    MAX_CHAT_SUBMISSION_CLAIM + MAX_CONNECTOR_SUBMISSION_CLAIM + MAX_PROVIDER_POLL_CLAIM;
const QUEUE_DISCOVERY_INTERVAL: Duration = Duration::from_millis(250);
const EMPTY_LANE_RETRY: Duration = Duration::from_millis(75);
const PARTIAL_POLL_REFILL_DELAY: Duration = Duration::from_millis(75);
const BUSY_POLL_SLOTS: usize = MAX_PROVIDER_POLL_CLAIM / 2;
const CLAIM_ERROR_RETRY: Duration = Duration::from_secs(2);
const MAX_QUICK_CLAIM_RETRIES: u8 = 2;

fn claim_error_delay(error: &sqlx::Error, quick_retries: &mut u8) -> Duration {
    let code = error.as_database_error().and_then(|error| error.code());
    if *quick_retries < MAX_QUICK_CLAIM_RETRIES && database_connection_interrupted(error, code.as_deref()) {
        *quick_retries += 1;
        return QUEUE_DISCOVERY_INTERVAL;
    }
    CLAIM_ERROR_RETRY
}

pub(super) async fn run(
    pool: db::PgPool,
    runtime: Arc<ProviderRuntime>,
    catalog: Arc<CatalogStore>,
    readiness: Arc<Readiness>,
) {
    let writes = Arc::new(super::QueueWrites::new(pool.clone(), Arc::clone(&readiness)));
    let bindings: [Vec<String>; 4] = [
        runtime.connectors.digests().map(str::to_owned).collect(),
        runtime.connectors.recovery_digests().map(str::to_owned).collect(),
        runtime.local_chat.values().map(|entry| entry.digest.clone()).collect(),
        runtime.connectors.active_digests().map(str::to_owned).collect(),
    ];
    let recovery = Arc::new(bindings[Lane::Lookup as usize].clone());
    let fenced = Arc::new(runtime.connectors.fenced_digests().map(str::to_owned).collect::<Vec<_>>());
    let chat_recovery = Arc::new(runtime.local_chat.values()
        .filter(|binding| binding.client.receipt_lookup_window().is_some())
        .map(|binding| binding.digest.clone()).collect::<Vec<_>>());
    let destinations = runtime.connectors.worker_destinations()
        .chain(runtime.local_chat.values().map(|binding| {
            let destination = binding.client.worker_origin().unwrap_or_else(|| binding.digest.clone());
            (binding.digest.as_str(), destination)
        }));
    let has_chat = !bindings[Lane::Chat as usize].is_empty();
    let independent_claims = has_chat && runtime.task_limit >= INDEPENDENT_CLAIM_CAPACITY;
    let max_concurrent_claims = MAX_CONCURRENT_CLAIMS + usize::from(independent_claims);
    let reserve_chat = has_chat && runtime.artifact_storage.is_some();
    let mut slots = WorkerSlots::new(destinations, reserve_chat, runtime.task_limit);
    let mut tasks = JoinSet::new();
    let mut claims = JoinSet::<(ClaimCursor, sqlx::Result<Vec<Work>>, ClaimTurn)>::new();
    let mut timer = tokio::time::interval(QUEUE_DISCOVERY_INTERVAL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut last_discovery = Instant::now();
    let followup = ClaimGroup::Followup as usize;
    let mut cursors = [
        ClaimCursor { batch_polls: independent_claims, ..ClaimCursor::new(Lane::Poll) },
        ClaimCursor::new(Lane::Chat),
        ClaimCursor::new(Lane::Submit),
        ClaimCursor::new(Lane::Lookup),
    ];
    let mut retry_after = [None; ClaimGroup::ALL.len()];
    let mut quick_retries = [0; ClaimGroup::ALL.len()];
    let mut claim_order = ClaimOrder::new();
    let mut stopping = false;

    loop {
        if stopping && claims.is_empty() && tasks.is_empty() {
            break;
        }
        // This lives for just one scheduling pass. Never park a checkout
        // while waiting for task slots, provider I/O or a discovery timer.
        let mut returned = None;
        let poll_refill_at = cursors[followup].poll_refill_at;
        tokio::select! {
            biased;
            _ = readiness.shutdown_started(), if !stopping => stopping = true,
            Some(result) = claims.join_next_with_id(), if !claims.is_empty() => {
                match result {
                    Ok((id, (cursor, work, turn))) => {
                        let (group, claim) = slots.release_claim(id);
                        if turn.reused {
                            readiness.record_claim_reuse(group);
                        }
                        if work.as_ref().is_ok_and(|jobs| !jobs.is_empty()) {
                            returned = turn.outgoing;
                        }
                        readiness.record_claim(group, claim.reservation.original_tasks(),
                            work.as_ref().ok().map(Vec::len), claim.started.elapsed());
                        tracing::debug!(
                            group = ?ClaimGroup::ALL[group],
                            elapsed_us = claim.started.elapsed().as_micros() as u64,
                            reserved_tasks = claim.reservation.original_tasks(),
                            claimed_tasks = work.as_ref().map_or(0, Vec::len),
                            failed = work.is_err(),
                            "provider claim released its reservation",
                        );
                        cursors[group] = cursor;
                        readiness.provider_observed(work.is_ok());
                        retry_after[group] = None;
                        match work {
                            Ok(work) => {
                                quick_retries[group] = 0;
                                for job in work {
                                    // A claim that committed before shutdown still has an owner.
                                    let active = ActiveTask {
                                        destination: slots.bindings[job.binding_digest()].clone(),
                                        connector: job.uses_connector(),
                                        followup: group == followup,
                                    };
                                    let task = tasks.spawn(job.execute(
                                        pool.clone(), Arc::clone(&writes), Arc::clone(&runtime), Arc::clone(&catalog),
                                    ));
                                    slots.active.insert(task.id(), active);
                                }
                            }
                            Err(error) => {
                                log_database_error(&error);
                                // Retrying acquisition leaves committed leases and provider sends intact.
                                let delay = claim_error_delay(&error, &mut quick_retries[group]);
                                retry_after[group] = Some(Instant::now() + delay);
                            }
                        }
                    }
                    Err(error) => {
                        let (group, claim) = slots.release_claim(error.id());
                        readiness.record_claim(group, claim.reservation.original_tasks(), None, claim.started.elapsed());
                        readiness.provider_observed(false);
                        retry_after[group] = Some(Instant::now() + CLAIM_ERROR_RETRY);
                        tracing::warn!("provider claim stopped before returning its result");
                    }
                }
            }
            Some(result) = tasks.join_next_with_id(), if !tasks.is_empty() => slots.complete(result),
            _ = timer.tick(), if !stopping => last_discovery = Instant::now(),
            _ = async {
                if let Some(at) = poll_refill_at {
                    tokio::time::sleep_until(at.into()).await;
                }
            }, if !stopping && poll_refill_at.is_some() => cursors[followup].poll_refill_at = None,
        }
        while let Some(result) = tasks.try_join_next_with_id() {
            slots.complete(result);
        }
        readiness.set_provider_tasks(tasks.len());
        if stopping || !readiness.accepts_work() {
            continue;
        }
        if tasks.len() >= runtime.task_limit {
            if let Some(clean) = returned {
                writes.offer_claim(clean.connection, clean.checked_out, clean.uses);
            }
            readiness.provider_observed(true);
            continue;
        }
        // Consume selection feedback on an ordinary wake, without waiting
        // for it and without creating another task or database query.
        if let Some(count) = slots.reclaim_surplus(ClaimGroup::Chat) {
            readiness.record_early_chat_release(count);
        }
        slots.reclaim_surplus(ClaimGroup::Connector);
        // A full chat claim signals more work even without artifact storage.
        // Protect the next batch from a burst of media refills. Existing
        // claims keep their reservations and only new allocations are capped.
        let chat = ClaimGroup::Chat as usize;
        let busy = independent_claims && cursors[chat].full_submit && retry_after[chat].is_none();
        slots.connector_limit = connector_budget(runtime.task_limit, reserve_chat, busy);
        let now = Instant::now();
        for group in claim_order.scheduled(independent_claims) {
            if claims.len() >= max_concurrent_claims {
                break;
            }
            let free = slots.free_tasks(runtime.task_limit);
            if free == 0 {
                break;
            }
            let index = group as usize;
            if !slots.can_start_claim(group, has_chat && !independent_claims)
                || retry_after[index].is_some_and(|at| now < at)
            {
                continue;
            }
            let poll_demand = independent_claims && cursors[followup].full_poll
                && retry_after[followup].is_none();
            let limit = slots.claim_limit(group, free, poll_demand);
            if limit == 0 {
                continue;
            }
            let mut cursor = cursors[index];
            let mut eligible: [ClaimCandidates; 4] = std::array::from_fn(|_| ClaimCandidates::default());
            for &lane in group.lanes(cursor.next, independent_claims) {
                if cursor.available(lane, now, last_discovery) {
                    let lane_limit = if matches!(lane, Lane::Lookup) { 1 } else { limit };
                    eligible[lane as usize] = slots.eligible(&bindings[lane as usize], lane.uses_connector(), lane_limit);
                }
            }
            if independent_claims {
                // Each of these cursors has exactly one eligible lane. Recovery
                // always retains its independent one-job ceiling.
                match group {
                    ClaimGroup::Connector => eligible[Lane::Submit as usize]
                        .prepare_submission(group, cursor.full_submit, returned.is_none()),
                    ClaimGroup::Chat => eligible[Lane::Chat as usize]
                        .prepare_submission(group, cursor.full_submit, true),
                    ClaimGroup::Followup if cursor.full_poll => eligible[Lane::Poll as usize].enable_refill(group),
                    _ => {}
                }
            }
            let reservation = slots.reservation(&eligible);
            if reservation.tasks == 0 {
                continue;
            }
            let pool = pool.clone();
            let readiness = Arc::clone(&readiness);
            let recovery = Arc::clone(&recovery);
            let chat_recovery = Arc::clone(&chat_recovery);
            let fenced = Arc::clone(&fenced);
            let started = Instant::now();
            // First reserve the same slots and origins as an ordinary claim.
            // Only the two independent media lanes can exchange a checkout.
            let mut turn = ClaimTurn::start(&mut returned, independent_claims, group);
            let task = claims.spawn(async move {
                let work = cursor.claim(&pool, &readiness, &eligible, &recovery, &chat_recovery, &fenced, &mut turn).await;
                (cursor, work, turn)
            });
            slots.pending[index] = Some(PendingClaim { id: task.id(), reservation, started });
            claim_order.launched(group);
        }
        if independent_claims {
            let poll_demand = cursors[followup].full_poll && retry_after[followup].is_none();
            for group in claim_order.groups() {
                slots.refill_pending(group, runtime.task_limit, poll_demand);
            }
        }
        // Immediate media claims take precedence. An unused checkout can
        // skip the return-to-pool ping before an independent queue write.
        if let Some(clean) = returned {
            writes.offer_claim(clean.connection, clean.checked_out, clean.uses);
        }
        if claims.is_empty() && retry_after.iter().all(Option::is_none) {
            readiness.provider_observed(true);
        }
    }
}

type Checkout = sqlx::pool::PoolConnection<sqlx::Postgres>;

struct ReturnedClaim {
    connection: Checkout,
    checked_out: Instant,
    uses: u8,
}

/// Same worker and pool, at most four claims on one checkout. A fresh database
/// transaction (or a single autocommit poll) is required on every turn.
#[derive(Default)]
struct ClaimTurn {
    enabled: bool,
    incoming: Option<ReturnedClaim>,
    outgoing: Option<ReturnedClaim>,
    reused: bool,
    prior: Option<(Instant, u8)>,
}

impl ClaimTurn {
    const MAX_USES: u8 = 4;
    const MAX_AGE: Duration = Duration::from_millis(120);

    fn start(returned: &mut Option<ReturnedClaim>, independent: bool, group: ClaimGroup) -> Self {
        let enabled = independent && matches!(group, ClaimGroup::Connector | ClaimGroup::Followup);
        let incoming = if enabled { returned.take() } else { None };
        Self { enabled, incoming, ..Self::default() }
    }

    async fn acquire(&mut self, pool: &db::PgPool) -> sqlx::Result<Checkout> {
        use sqlx::Connection;
        if let Some(previous) = self.incoming.take() {
            if !pool.is_closed() && previous.checked_out.elapsed() < Self::MAX_AGE
                && previous.uses < Self::MAX_USES
                && !previous.connection.is_in_transaction()
            {
                self.prior = Some((previous.checked_out, previous.uses));
                self.reused = true;
                return Ok(previous.connection);
            }
            drop(previous);
        }
        pool.acquire().await
    }

    fn committed(&mut self, connection: Checkout, checked_out: Instant) {
        use sqlx::Connection;
        // The original checkout starts the clock. A subsequent claim never
        // renews it, even when the latest statement finished immediately.
        let (checked_out, uses) = self.prior.take().unwrap_or((checked_out, 0));
        let uses = uses + 1;
        if self.enabled && uses < Self::MAX_USES && checked_out.elapsed() < Self::MAX_AGE
            && !connection.is_in_transaction()
        {
            self.outgoing = Some(ReturnedClaim { connection, checked_out, uses });
        }
    }
}

struct ActiveTask {
    destination: String,
    connector: bool,
    followup: bool,
}

struct PendingClaim {
    id: Id,
    reservation: ClaimReservation,
    started: Instant,
}

struct ClaimReservation {
    // A separate signal per claim. Late notifications cannot affect a successor.
    selected: Option<Arc<OnceLock<usize>>>,
    returned: usize,
    gathered: Option<Arc<tokio::sync::Notify>>,
    tasks: usize,
    destinations: HashMap<String, usize>,
    connectors: usize,
    refill: Option<Arc<AtomicUsize>>,
}

impl ClaimReservation {
    fn original_tasks(&self) -> usize {
        self.tasks + self.returned
    }
}

#[derive(Default)]
struct ClaimCandidates {
    gather: Option<(Instant, Arc<tokio::sync::Notify>)>,
    selected: Option<Arc<OnceLock<usize>>>,
    bindings: Vec<String>,
    limit: usize,
    refill: Option<Arc<AtomicUsize>>,
}

impl ClaimCandidates {
    // Independent chat and connector submissions share the same window. A small claim
    // keeps its reservation, but never a connection, while gathering.
    fn prepare_submission(&mut self, group: ClaimGroup, full: bool, fresh_checkout: bool) {
        debug_assert!(matches!(group, ClaimGroup::Chat | ClaimGroup::Connector));
        if self.limit == 0 {
            return;
        }
        self.selected = Some(Arc::new(OnceLock::new()));
        if full {
            self.enable_refill(group);
            if fresh_checkout && self.limit < SUBMIT_GATHER_TARGET {
                self.gather = Some((Instant::now() + SUBMIT_GATHER, Arc::new(tokio::sync::Notify::new())));
            }
        }
    }

    async fn gather_submission(&self, readiness: &Readiness) {
        if let Some((deadline, wake)) = &self.gather {
            if self.current_limit() < SUBMIT_GATHER_TARGET && Instant::now() < *deadline {
                tokio::select! {
                    _ = readiness.shutdown_started() => {},
                    _ = wake.notified() => {},
                    _ = tokio::time::sleep_until((*deadline).into()) => {},
                }
            }
        }
    }

    fn enable_refill(&mut self, group: ClaimGroup) {
        if (1..group.refill_target()).contains(&self.limit) {
            self.refill = Some(Arc::new(AtomicUsize::new(self.limit)));
        }
    }

    fn current_limit(&self) -> usize {
        self.refill.as_ref().map_or(self.limit, |limit| limit.load(Ordering::Relaxed))
    }

    fn freeze_limit(&self) -> usize {
        self.refill.as_ref().map_or(self.limit, |limit| limit.swap(0, Ordering::Relaxed))
    }
}

struct WorkerSlots<'a> {
    bindings: HashMap<&'a str, String>,
    active: HashMap<Id, ActiveTask>,
    pending: [Option<PendingClaim>; ClaimGroup::ALL.len()],
    destination_limit: usize,
    connector_limit: usize,
}

fn connector_budget(tasks: usize, storage_reserve: bool, busy_chat: bool) -> usize {
    let storage = if storage_reserve { tasks.div_ceil(4) } else { 0 };
    let demand = if busy_chat { tasks.div_ceil(3).min(MAX_CHAT_SUBMISSION_CLAIM) } else { 0 };
    tasks - storage.max(demand)
}

impl<'a> WorkerSlots<'a> {
    fn new(destinations: impl Iterator<Item = (&'a str, String)>, reserve_chat: bool, task_limit: usize) -> Self {
        let bindings: HashMap<_, _> = destinations.collect();
        let multiple = bindings
            .values()
            .next()
            .is_some_and(|first| bindings.values().any(|origin| origin != first));
        // Leave a slot for other destinations and keep media from monopolizing
        // the tasks needed by chat while shared artifact storage is blocked.
        let destination_limit = task_limit - usize::from(multiple);
        let connector_limit = connector_budget(task_limit, reserve_chat, false);
        Self {
            bindings,
            active: HashMap::new(),
            pending: std::array::from_fn(|_| None),
            destination_limit,
            connector_limit,
        }
    }

    fn complete(&mut self, result: Result<(Id, ()), tokio::task::JoinError>) {
        let id = match result {
            Ok((id, ())) => id,
            Err(error) => {
                tracing::warn!("provider task stopped before recording its result");
                error.id()
            }
        };
        self.active.remove(&id);
    }

    fn release_claim(&mut self, id: Id) -> (usize, PendingClaim) {
        let index = self.pending.iter().position(|pending| pending.as_ref().is_some_and(|claim| claim.id == id))
            .expect("completed claim has a slot reservation");
        (index, self.pending[index].take().expect("completed claim has a slot reservation"))
    }

    fn can_start_claim(&self, group: ClaimGroup, share_connector_claim: bool) -> bool {
        // With two claim positions on a mixed worker, keep one available for chat.
        self.pending[group as usize].is_none()
            && (!share_connector_claim
                || group == ClaimGroup::Chat
                || (self.pending[ClaimGroup::Followup as usize].is_none()
                    && self.pending[ClaimGroup::Connector as usize].is_none()))
    }

    fn free_tasks(&self, task_limit: usize) -> usize {
        let reserved: usize = self.pending.iter().flatten().map(|claim| claim.reservation.tasks).sum();
        task_limit.saturating_sub(self.active.len() + reserved)
    }

    fn claim_limit(&self, group: ClaimGroup, free: usize, poll_demand: bool) -> usize {
        let mut limit = free;
        if poll_demand && group != ClaimGroup::Followup {
            // Count slots already reserved for or executing follow-up work so
            // other groups can borrow the rest without enlarging any budget.
            let active = self.active.values().filter(|task| task.followup).count();
            let pending = self.pending[ClaimGroup::Followup as usize]
                .as_ref().map_or(0, |claim| claim.reservation.tasks);
            let hold = BUSY_POLL_SLOTS.saturating_sub(active + pending);
            limit = free.saturating_sub(hold);
            if group == ClaimGroup::Connector && hold > 0 {
                limit = limit.min(self.free_connector_tasks().saturating_sub(hold));
            }
        }
        limit.min(group.max_batch())
    }

    fn free_connector_tasks(&self) -> usize {
        let active = self.active.values().filter(|task| task.connector).count();
        let reserved: usize = self.pending.iter().flatten().map(|claim| claim.reservation.connectors).sum();
        self.connector_limit.saturating_sub(active + reserved)
    }

    fn reservation(&self, eligible: &[ClaimCandidates; 4]) -> ClaimReservation {
        // A cursor claims from at most one of its two lanes. Reserve its largest
        // possible batch globally, and the largest batch each origin can receive.
        let mut destinations = HashMap::<String, usize>::new();
        for lane in eligible {
            for binding in &lane.bindings {
                let destination = self.bindings[binding.as_str()].clone();
                let reserved = destinations.entry(destination).or_default();
                *reserved = (*reserved).max(lane.limit);
            }
        }
        ClaimReservation {
            selected: eligible[Lane::Chat as usize].selected.clone()
                .or_else(|| eligible[Lane::Submit as usize].selected.clone()),
            gathered: eligible.iter().find_map(|lane| lane.gather.as_ref().map(|(_, n)| Arc::clone(n))),
            returned: 0,
            refill: eligible.iter().find_map(|lane| lane.refill.clone()),
            tasks: eligible.iter().map(|lane| lane.limit).max().unwrap_or(0),
            destinations,
            connectors: Lane::CONNECTORS.iter().map(|lane| eligible[*lane as usize].limit).max().unwrap_or(0),
        }
    }

    // A completed SELECT fixes the maximum number of jobs even if COMMIT
    // stalls, fails or rolls back. The claim remains pending and keeps every
    // selected slot at every eligible origin until its task has returned.
    fn reclaim_surplus(&mut self, group: ClaimGroup) -> Option<usize> {
        let pending = self.pending[group as usize].as_mut()?;
        let reservation = &mut pending.reservation;
        let selected = *reservation.selected.as_ref()?.get()?;
        let expected = match group {
            ClaimGroup::Chat => 0,
            ClaimGroup::Connector => reservation.tasks,
            _ => return None,
        };
        if reservation.connectors != expected || selected > reservation.tasks
            || reservation.refill.as_ref().is_some_and(|n| n.load(Ordering::Relaxed) != 0)
            || reservation.destinations.values().any(|&n| n != reservation.tasks)
        {
            return None;
        }
        reservation.selected = None;
        let surplus = reservation.tasks - selected;
        if surplus == 0 {
            return None;
        }
        reservation.returned = surplus;
        reservation.tasks = selected;
        if group == ClaimGroup::Connector {
            reservation.connectors = selected;
        }
        for n in reservation.destinations.values_mut() {
            *n = selected;
        }
        Some(surplus)
    }

    // Only the scheduler changes reservations. The claim task freezes the limit
    // before its first lease query. Never wait for slots or extend a lease.
    fn refill_pending(&mut self, group: ClaimGroup, task_limit: usize, poll_demand: bool) {
        let index = group as usize;
        let Some(claim) = &self.pending[index] else { return };
        let reservation = &claim.reservation;
        let Some(limit) = &reservation.refill else { return };
        let current = reservation.tasks;
        let target = group.refill_target();
        if current >= target || limit.load(Ordering::Relaxed) == 0 {
            return;
        }
        // New claims have already had their turn. Leave one additional task
        // free for a different group even on workers without a chat reserve.
        let free = self.free_tasks(task_limit);
        let mut extra = self.claim_limit(group, free, poll_demand)
            .min(free.saturating_sub(1))
            .min(target - current);
        if group != ClaimGroup::Chat {
            extra = extra.min(self.free_connector_tasks());
        }
        for origin in reservation.destinations.keys() {
            if extra == 0 {
                return;
            }
            extra = extra.min(self.remaining_at(origin));
        }
        if extra == 0 {
            return;
        }
        // Zero is a permanent closed state for this one claim. If selection
        // won the race, leave all budgets unchanged. Otherwise update every
        // budget before this single scheduler can launch or release any work.
        let next = current + extra;
        if limit.compare_exchange(current, next, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            let reservation = &mut self.pending[index].as_mut().unwrap().reservation;
            reservation.tasks = next;
            if group != ClaimGroup::Chat {
                reservation.connectors = next;
            }
            for count in reservation.destinations.values_mut() {
                *count = next;
            }
            // Publish all task, connector and origin budgets before waking.
            if next >= SUBMIT_GATHER_TARGET {
                if let Some(wake) = reservation.gathered.take() {
                    wake.notify_one();
                }
            }
        }
    }

    fn remaining_at(&self, destination: &str) -> usize {
        let active = self.active.values().filter(|task| task.destination == destination).count();
        let reserved: usize = self.pending.iter().flatten()
            .filter_map(|claim| claim.reservation.destinations.get(destination)).sum();
        self.destination_limit.saturating_sub(active + reserved)
    }

    fn eligible(&self, bindings: &[String], connector: bool, mut limit: usize) -> ClaimCandidates {
        // Separate connector origins can share the same slow artifact store.
        if connector {
            limit = limit.min(self.free_connector_tasks());
        }
        if limit == 0 {
            return ClaimCandidates::default();
        }
        let mut allowed = Vec::new();
        for binding in bindings {
            let destination = &self.bindings[binding.as_str()];
            let remaining = self.remaining_at(destination);
            if remaining > 0 {
                allowed.push(binding.clone());
                limit = limit.min(remaining);
            }
        }
        if allowed.is_empty() {
            return ClaimCandidates::default();
        }
        ClaimCandidates { bindings: allowed, limit, ..Default::default() }
    }
}

enum Work {
    Submit(ClaimedProviderRun),
    Poll(ClaimedQueuePoll),
    Lookup(connector_completions::Lookup),
    RecoverChat(chat_recovery::Lookup),
    RecoverConnector(connector_recovery::Lookup),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
enum ClaimGroup { Followup = 0, Chat = 1, Connector = 2, Lookup = 3 }

impl ClaimGroup {
    fn refill_target(self) -> usize {
        if self == Self::Connector { MEDIA_REFILL_TARGET } else { REFILL_TARGET }
    }

    const ALL: [Self; 4] = [Self::Followup, Self::Chat, Self::Connector, Self::Lookup];

    fn lanes(self, next: Lane, independent: bool) -> &'static [Lane] {
        match (self, independent) {
            (Self::Followup, true) => &[Lane::Poll],
            (Self::Lookup, true) => &[Lane::Lookup],
            (Self::Lookup, false) => &[],
            _ => next.order(),
        }
    }

    fn max_batch(self) -> usize {
        match self {
            Self::Lookup => 1,
            Self::Followup => MAX_PROVIDER_POLL_CLAIM,
            Self::Chat => MAX_CHAT_SUBMISSION_CLAIM,
            Self::Connector => MAX_CONNECTOR_SUBMISSION_CLAIM,
        }
    }
}

/// Alternate the two connector groups independently of chat. When one task
/// slot becomes free, start with the kind of work that did not just launch.
struct ClaimOrder {
    connector: [ClaimGroup; 2],
    chat_first: bool,
    lookup_first: bool,
}

impl ClaimOrder {
    fn new() -> Self {
        Self { connector: [ClaimGroup::Followup, ClaimGroup::Connector], chat_first: false, lookup_first: false }
    }

    fn groups(&self) -> [ClaimGroup; 3] {
        let [first, second] = self.connector;
        if self.chat_first {
            [ClaimGroup::Chat, first, second]
        } else {
            [first, ClaimGroup::Chat, second]
        }
    }

    // A mixed worker with room for three full batches gives receipt recovery
    // its own one-slot reservation. A slow lookup no longer occupies a full
    // batch of poll slots. The number of concurrent queries stays bounded.
    fn scheduled(&self, independent: bool) -> impl Iterator<Item = ClaimGroup> + use<> {
        let lookup = independent.then_some(ClaimGroup::Lookup);
        lookup.filter(|_| self.lookup_first).into_iter()
            .chain(self.groups())
            .chain(lookup.filter(|_| !self.lookup_first))
    }

    fn launched(&mut self, group: ClaimGroup) {
        self.lookup_first = group != ClaimGroup::Lookup;
        if group == ClaimGroup::Lookup {
            return;
        }
        if group == self.connector[0] {
            self.connector.swap(0, 1);
        }
        self.chat_first = group != ClaimGroup::Chat;
    }
}

#[derive(Clone, Copy, Debug)]
enum Lane { Poll, Lookup, Chat, Submit }

impl Lane {
    const CONNECTORS: [Self; 3] = [Self::Poll, Self::Lookup, Self::Submit];

    fn order(self) -> &'static [Self] {
        match self {
            Self::Poll => &[Self::Poll, Self::Lookup],
            Self::Lookup => &[Self::Lookup, Self::Poll],
            Self::Chat => &[Self::Chat],
            Self::Submit => &[Self::Submit],
        }
    }

    fn rotate(self) -> Self {
        self.order().last().copied().unwrap_or(self)
    }

    fn uses_connector(self) -> bool {
        !matches!(self, Self::Chat)
    }
}

#[derive(Clone, Copy)]
struct ClaimCursor {
    next: Lane,
    empty: [Option<EmptyLane>; 4],
    chat_recovery_empty: Option<Instant>,
    batch_polls: bool,
    full_poll: bool,
    full_submit: bool,
    poll_refill_at: Option<Instant>,
}

#[derive(Clone, Copy)]
struct EmptyLane {
    at: Instant,
    repeated: bool,
}

impl ClaimCursor {
    fn new(next: Lane) -> Self {
        Self {
            next, empty: [None; 4], chat_recovery_empty: None,
            batch_polls: false, full_poll: false, full_submit: false, poll_refill_at: None,
        }
    }

    fn available(&self, lane: Lane, now: Instant, last_discovery: Instant) -> bool {
        if matches!(lane, Lane::Poll) && self.poll_refill_at.is_some_and(|at| now < at) {
            return false;
        }
        self.empty[lane as usize].is_none_or(|empty| {
            let elapsed = now.duration_since(empty.at);
            match lane {
                Lane::Lookup => elapsed >= QUEUE_DISCOVERY_INTERVAL,
                // Completions in a busy lane can wake the loop many times
                // between discovery ticks. Avoid probing quiet connector lanes on each wake.
                Lane::Poll | Lane::Submit if empty.repeated => {
                    elapsed >= EMPTY_LANE_RETRY
                        && (last_discovery > empty.at || elapsed >= QUEUE_DISCOVERY_INTERVAL)
                }
                _ => elapsed >= EMPTY_LANE_RETRY,
            }
        })
    }

    fn mark_empty(&mut self, lane: Lane, now: Instant) {
        let previous = &mut self.empty[lane as usize];
        *previous = Some(EmptyLane { at: now, repeated: previous.is_some() });
        if matches!(lane, Lane::Poll) {
            self.full_poll = false;
        } else if matches!(lane, Lane::Submit | Lane::Chat) {
            self.full_submit = false;
        }
    }

    fn mark_claimed(&mut self, lane: Lane, claimed: usize, limit: usize, now: Instant) {
        self.empty[lane as usize] = None;
        self.next = lane.rotate();
        if matches!(lane, Lane::Submit | Lane::Chat) {
            self.full_submit = claimed == limit;
        }
        if matches!(lane, Lane::Poll) {
            // If the query found fewer rows than it could lease, give new polls time to accumulate.
            self.full_poll = claimed == limit;
            self.poll_refill_at = (self.batch_polls && claimed < limit).then_some(now + PARTIAL_POLL_REFILL_DELAY);
        }
    }

    async fn claim(
        &mut self,
        pool: &db::PgPool,
        readiness: &Readiness,
        eligible: &[ClaimCandidates; 4],
        recovery: &[String],
        chat_recovery_bindings: &[String],
        fenced: &[String],
        turn: &mut ClaimTurn,
    ) -> sqlx::Result<Vec<Work>> {
        // Smaller workers alternate polls and lookups. On a full-size mixed
        // worker only one of those two lanes has eligible bindings per cursor.
        for &lane in self.next.order() {
            if !readiness.accepts_work() {
                break;
            }
            let candidates = &eligible[lane as usize];
            let bindings = &candidates.bindings;
            if bindings.is_empty() {
                continue;
            }
            // An empty recovery probe and its immediate follow-up share a checkout.
            // Each probe still autocommits. The submission lease has its own transaction.
            let mut chat_connection = None;
            let mut limit = candidates.limit;
            if matches!(lane, Lane::Chat) && !chat_recovery_bindings.is_empty()
                && self.chat_recovery_empty.is_none_or(|at| at.elapsed() >= QUEUE_DISCOVERY_INTERVAL)
            {
                let recoverable: Vec<_> = bindings.iter().filter(|digest| chat_recovery_bindings.contains(digest))
                    .cloned().collect();
                if !recoverable.is_empty() {
                    let acquiring = Instant::now();
                    let mut connection = pool.acquire().await?;
                    let checkout = acquiring.elapsed();
                    let at_checkout = candidates.current_limit();
                    if let Some(lookup) = chat_recovery::claim(&mut *connection, &recoverable).await? {
                        candidates.freeze_limit();
                        self.empty[lane as usize] = None;
                        self.chat_recovery_empty = None;
                        self.full_submit = false;
                        self.next = lane.rotate();
                        return Ok(vec![Work::RecoverChat(lookup)]);
                    }
                    self.chat_recovery_empty = Some(Instant::now());
                    chat_connection = Some((connection, checkout, at_checkout));
                }
            }
            let started = Instant::now();
            let tasks: Vec<_> = match lane {
                Lane::Poll => {
                    let connection = turn.acquire(pool).await?;
                    let checked_out = Instant::now();
                    limit = candidates.freeze_limit();
                    if !readiness.accepts_work() {
                        break;
                    }
                    queued_runs::claim_queue_polls_with_return(
                        connection, PollBindings { connectors: bindings }, limit,
                        |clean| turn.committed(clean, checked_out),
                    ).await?.into_iter().map(Work::Poll).collect()
                }
                Lane::Lookup => {
                    let fenced: Vec<_> = bindings.iter().filter(|digest| fenced.contains(digest)).cloned().collect();
                    let mut connection = pool.acquire().await?;
                    if !fenced.is_empty() {
                        if let Some(lookup) = connector_recovery::claim(&mut *connection, &fenced).await? {
                            self.empty[lane as usize] = None;
                            self.next = lane.rotate();
                            return Ok(vec![Work::RecoverConnector(lookup)]);
                        }
                    }
                    connector_completions::claim_lookup(&mut *connection, bindings)
                        .await?.into_iter().map(Work::Lookup).collect()
                }
                Lane::Chat | Lane::Submit => {
                    let submit = SubmitBindings {
                        local_chat: &[],
                        connectors: &[],
                        connector_recovery: recovery,
                    };
                    let selected = match lane {
                        Lane::Chat => SubmitBindings { local_chat: bindings, ..submit },
                        _ => SubmitBindings { connectors: bindings, ..submit },
                    };
                    // Recovery has priority. Its empty probe can hand us a live
                    // checkout, which must go straight to selection.
                    if candidates.gather.is_some() && turn.incoming.is_none() && chat_connection.is_none() {
                        candidates.gather_submission(readiness).await;
                        if !readiness.accepts_work() {
                            break;
                        }
                    }
                    let (connection, checkout, at_checkout) = match chat_connection {
                        Some(reused) => reused,
                        None => {
                            let acquiring = Instant::now();
                            let connection = turn.acquire(pool).await?;
                            (connection, acquiring.elapsed(), candidates.current_limit())
                        }
                    };
                    let checked_out = Instant::now();
                    let (runs, timing) = gateway_requests::claim_provider_runs_observed(
                        connection,
                        selected,
                        || {
                            limit = candidates.freeze_limit();
                            limit
                        },
                        |selected| {
                            if let Some(count) = &candidates.selected {
                                let _ = count.set(selected);
                            }
                        },
                        || readiness.accepts_work(),
                        |clean| turn.committed(clean, checked_out),
                    ).await?;
                    readiness.record_submission_stages(
                        matches!(lane, Lane::Submit), checkout, timing,
                        [candidates.limit, at_checkout, limit], runs.len(),
                    );
                    runs.into_iter().map(Work::Submit).collect()
                }
            };
            tracing::debug!(lane = ?lane, elapsed_us = started.elapsed().as_micros() as u64,
                available_tasks = limit, claimed_tasks = tasks.len(), "provider queue lane checked");
            if !tasks.is_empty() {
                self.mark_claimed(lane, tasks.len(), limit, Instant::now());
                return Ok(tasks);
            }
            self.mark_empty(lane, Instant::now());
        }
        Ok(Vec::new())
    }
}

impl Work {
    fn binding_digest(&self) -> &str {
        match self {
            Self::Submit(run) => &run.binding_digest,
            Self::Poll(run) => &run.binding_digest,
            Self::Lookup(lookup) => &lookup.binding_digest,
            Self::RecoverChat(lookup) => &lookup.binding_digest,
            Self::RecoverConnector(lookup) => &lookup.binding_digest,
        }
    }

    fn uses_connector(&self) -> bool {
        match self {
            Self::Submit(run) => run.adapter == "connector_queue",
            Self::Poll(_) | Self::Lookup(_) | Self::RecoverConnector(_) => true,
            Self::RecoverChat(_) => false,
        }
    }

    async fn execute(
        self, pool: db::PgPool, writes: Arc<super::QueueWrites>,
        runtime: Arc<ProviderRuntime>, catalog: Arc<CatalogStore>,
    ) {
        let span = match &self {
            Self::Submit(run) => work_span(
                "provider_submit", &run.request_id, run.trace_id.as_deref(), run.admission_span_id.as_deref(),
            ),
            Self::Poll(run) => work_span(
                "provider_poll", &run.request_id, run.trace_id.as_deref(), run.admission_span_id.as_deref(),
            ),
            Self::Lookup(lookup) => work_span(
                "connector_completion_lookup", &lookup.request_id, lookup.trace_id.as_deref(),
                lookup.admission_span_id.as_deref(),
            ),
            Self::RecoverChat(lookup) => work_span("chat_receipt_lookup", &lookup.request_id, None, None),
            Self::RecoverConnector(lookup) => work_span("connector_attempt_recovery", &lookup.request_id,
                lookup.trace_id.as_deref(), lookup.admission_span_id.as_deref()),
        };
        async {
            let started = Instant::now();
            let result = match self {
                Self::Submit(run) if run.adapter == "openai_compatible_chat" => {
                    let request = run.request_id.clone();
                    runtime.stream_wakes.wake(&request);
                    let result = dispatch(&pool, &writes, &runtime, &catalog, run).await;
                    runtime.stream_wakes.wake(&request);
                    result
                }
                Self::Submit(run) => dispatch(&pool, &writes, &runtime, &catalog, run).await,
                Self::Poll(task) => observe_queue(&pool, &writes, &runtime, task).await,
                Self::Lookup(lookup) => completion::recover(&pool, &runtime, &lookup).await,
                Self::RecoverConnector(lookup) => completion::recover_fenced(&pool, &runtime, &lookup).await,
                Self::RecoverChat(lookup) => {
                    let result = recover_chat(&pool, &writes, &runtime, &lookup).await;
                    runtime.stream_wakes.wake(&lookup.request_id);
                    result
                }
            };
            if let Err(error) = result {
                log_database_error(&error);
            } else {
                tracing::debug!(elapsed_ms = started.elapsed().as_millis() as u64, "provider worker cycle finished");
            }
        }.instrument(span).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_reserve_tracks_full_partial_and_empty_claims_without_stacking() {
        let now = Instant::now();
        let mut cursor = ClaimCursor::new(Lane::Chat);
        let budget = |cursor: &ClaimCursor, storage| connector_budget(32, storage, cursor.full_submit);
        assert_eq!(budget(&cursor, false), 32);
        cursor.mark_claimed(Lane::Chat, 2, 2, now);
        assert_eq!(budget(&cursor, false), 21);
        assert_eq!(budget(&cursor, true), 21);
        cursor.mark_claimed(Lane::Chat, 1, 2, now);
        assert_eq!(budget(&cursor, true), 24);
        cursor.mark_claimed(Lane::Chat, 1, 1, now);
        cursor.mark_empty(Lane::Chat, now);
        assert_eq!(budget(&cursor, false), 32);
        assert_eq!(connector_budget(128, true, true), 96);
        assert_eq!(connector_budget(128, false, true), 128 - MAX_CHAT_SUBMISSION_CLAIM);
    }

    #[test]
    fn media_gather_is_only_for_a_small_fresh_reservations_after_a_full_batch() {
        for limit in 0..=MAX_CONNECTOR_SUBMISSION_CLAIM {
            for full in [false, true] {
                for fresh in [false, true] {
                    let mut c = ClaimCandidates { limit, ..Default::default() };
                    c.prepare_submission(ClaimGroup::Connector, full, fresh);
                    assert_eq!(c.gather.is_some(), (1..SUBMIT_GATHER_TARGET).contains(&limit) && full && fresh);
                    assert_eq!(c.selected.is_some(), limit > 0);
                    assert_eq!(c.refill.is_some(), full && (1..MEDIA_REFILL_TARGET).contains(&limit));
                }
            }
        }
    }

    #[tokio::test]
    async fn media_feedback_returns_only_unselected_capacity_at_every_origin() {
        let mut tasks = JoinSet::new();
        let mut slots = WorkerSlots::new(
            [("media", "a".into()), ("alias", "a".into()), ("other", "b".into())].into_iter(), true, 32,
        );
        let group = ClaimGroup::Connector;
        let i = Lane::Submit as usize;
        for taken in 0..=MEDIA_REFILL_TARGET {
            let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
            eligible[i] = slots.eligible(&["media".into(), "alias".into(), "other".into()], true, 1);
            eligible[i].prepare_submission(ClaimGroup::Connector, true, true);
            let id = tasks.spawn(std::future::pending::<()>()).id();
            slots.pending[group as usize] = Some(PendingClaim {
                id, reservation: slots.reservation(&eligible), started: Instant::now(),
            });
            assert_eq!(slots.reclaim_surplus(group), None);
            slots.refill_pending(group, 32, false);
            assert_eq!(eligible[i].freeze_limit(), MEDIA_REFILL_TARGET);
            assert_eq!(slots.free_connector_tasks(), 24 - MEDIA_REFILL_TARGET);
            eligible[i].selected.as_ref().unwrap().set(taken).unwrap();
            let expected = MEDIA_REFILL_TARGET - taken;
            assert_eq!(slots.reclaim_surplus(group), (expected > 0).then_some(expected));
            assert_eq!(slots.reclaim_surplus(group), None);
            slots.refill_pending(group, 32, false);
            assert_eq!(slots.free_connector_tasks(), 24 - taken);
            assert_eq!(slots.free_tasks(32), 32 - taken);
            assert_eq!(slots.remaining_at("a"), 31 - taken);
            assert_eq!(slots.remaining_at("b"), 31 - taken);
            assert!(!slots.can_start_claim(group, false));
            let held = slots.release_claim(id).1.reservation;
            assert_eq!((held.original_tasks(), held.tasks), (MEDIA_REFILL_TARGET, taken));
        }
    }

    #[tokio::test]
    async fn chat_gathers_without_consuming_connector_capacity() {
        use crate::gateway_demo::process::{ProcessRole, WorkerLanes};
        let ready = Readiness::new(ProcessRole::Worker, WorkerLanes::Requests, true, None, "postgresql");
        let mut slots = WorkerSlots::new([("chat", "a".into()), ("media", "b".into())].into_iter(), true, 32);
        let mut tasks = JoinSet::new();
        let group = ClaimGroup::Chat;
        let i = Lane::Chat as usize;
        for full in [false, true] {
            for n in 0..=12 {
                let mut c = ClaimCandidates { limit: n, ..Default::default() };
                c.prepare_submission(group, full, true);
                assert_eq!(c.selected.is_some(), n > 0);
                assert_eq!(c.gather.is_some(), full && (1..4).contains(&n));
            }
        }
        let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
        eligible[i] = slots.eligible(&["chat".into()], false, 1);
        eligible[i].prepare_submission(group, true, true);
        eligible[i].gather.as_mut().unwrap().0 = Instant::now() + Duration::from_secs(60);
        let id = tasks.spawn(std::future::pending::<()>()).id();
        slots.pending[group as usize] = Some(PendingClaim {
            id, reservation: slots.reservation(&eligible), started: Instant::now(),
        });
        let mut wait = Box::pin(eligible[i].gather_submission(&ready));
        assert!(tokio::time::timeout(Duration::from_millis(5), &mut wait).await.is_err());
        slots.refill_pending(group, 32, true);
        tokio::time::timeout(Duration::from_secs(1), wait).await.unwrap();
        assert_eq!(eligible[i].freeze_limit(), 4);
        assert_eq!(slots.free_connector_tasks(), 24);
        assert_eq!(slots.release_claim(id).1.reservation.connectors, 0);
        assert_eq!(slots.free_tasks(32), 32);
    }

    #[tokio::test]
    async fn partial_refills_keep_the_original_deadline_and_leave_a_peer_slot() {
        use crate::gateway_demo::process::{ProcessRole, WorkerLanes};
        let ready = Readiness::new(ProcessRole::Worker, WorkerLanes::Requests, true, None, "postgresql");
        let mut slots = WorkerSlots::new([("media", "origin".into())].into_iter(), true, 32);
        let mut tasks = JoinSet::new();
        let i = Lane::Submit as usize;
        let group = ClaimGroup::Connector;
        let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
        eligible[i] = slots.eligible(&["media".into()], true, 2);
        eligible[i].prepare_submission(ClaimGroup::Connector, true, true);
        let deadline = Instant::now() + Duration::from_secs(60);
        eligible[i].gather.as_mut().unwrap().0 = deadline;
        let id = tasks.spawn(std::future::pending::<()>()).id();
        slots.pending[group as usize] = Some(PendingClaim {
            id, reservation: slots.reservation(&eligible), started: Instant::now(),
        });
        let mut wait = Box::pin(eligible[i].gather_submission(&ready));
        assert!(tokio::time::timeout(Duration::from_millis(5), &mut wait).await.is_err());
        slots.refill_pending(group, 4, false);
        assert_eq!(eligible[i].current_limit(), 3);
        assert_eq!(slots.free_tasks(4), 1);
        assert!(tokio::time::timeout(Duration::from_millis(5), &mut wait).await.is_err());
        slots.refill_pending(group, 5, false);
        tokio::time::timeout(Duration::from_secs(1), wait).await.unwrap();
        assert_eq!(eligible[i].gather.as_ref().unwrap().0, deadline);
        assert_eq!(eligible[i].freeze_limit(), 4);
        slots.refill_pending(group, 32, false);
        assert_eq!(slots.release_claim(id).1.reservation.tasks, 4);
    }

    #[tokio::test]
    async fn media_gather_respects_absolute_deadline_and_shutdown() {
        use crate::gateway_demo::process::{ProcessRole, WorkerLanes};
        let ready = Readiness::new(ProcessRole::Worker, WorkerLanes::Requests, true, None, "postgresql");
        let mut c = ClaimCandidates { limit: 1, ..Default::default() };
        c.prepare_submission(ClaimGroup::Connector, true, true);
        let (deadline, _) = c.gather.as_ref().unwrap();
        c.gather_submission(&ready).await;
        assert!(Instant::now() + Duration::from_millis(1) >= *deadline);
        c.gather.as_mut().unwrap().0 = Instant::now() + Duration::from_secs(60);
        ready.shutdown().begin();
        tokio::time::timeout(Duration::from_secs(1), c.gather_submission(&ready)).await.unwrap();
        assert_eq!(c.freeze_limit(), 1);
    }

    #[tokio::test]
    async fn pending_singleton_batches_eight_in_one_committed_transaction_before_checkout() {
        use crate::gateway_demo::process::{ProcessRole, WorkerLanes};
        use gateway_requests::{NewProviderRun, create_provider_run};
        use ids::{AccountId, GatewayProjectId, GatewayRequestId};

        let fixture = db::test_fixtures::create_test_pool().await;
        let readiness = Arc::new(Readiness::new(ProcessRole::Worker, WorkerLanes::Requests, true, None, "postgresql"));
        Arc::clone(&readiness).observe_database(fixture.clone());
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let bindings = [format!("{:064x}", rand::random::<u128>())];
        let binding = &bindings[0];
        let mut tx = fixture.begin().await.unwrap();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'batch', 'active')")
            .bind(account.as_str()).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'batch')")
            .bind(project.as_str()).bind(account.as_str()).execute(&mut *tx).await.unwrap();
        for _ in 0..16 {
            let request = GatewayRequestId::generate();
            sqlx::query(
                "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest,
                 intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
                 VALUES ($1, $2, $3, 'batch', $4, $4, 'fixture', 'open', 'openai', '{}', 'connector_queue', 0)",
            ).bind(request.as_str()).bind(account.as_str()).bind(project.as_str())
                .bind(format!("{:0>64}", request.as_str())).execute(&mut *tx).await.unwrap();
            create_provider_run(&mut *tx, NewProviderRun {
                request: &request, binding_digest: binding, upstream_model: "fixture", payload: b"fixture",
                approved_fallback_targets: None, chat_session_digest: None, tool_quality_cohort: None,
            }).await.unwrap();
        }
        tx.commit().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !readiness.accepts_work() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1)
            .connect_with(fixture.connect_options().as_ref().clone()).await.unwrap();
        let mut slots = WorkerSlots::new([(binding.as_str(), "origin".into())].into_iter(), true, 32);
        let mut tasks = JoinSet::new();
        let mut cursor = ClaimCursor::new(Lane::Submit);
        let i = Lane::Submit as usize;
        let group = ClaimGroup::Connector;
        let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
        eligible[i] = slots.eligible(&bindings, true, 1);
        eligible[i].prepare_submission(ClaimGroup::Connector, true, true);
        // A generous test deadline isolates wakeup from timer expiration.
        eligible[i].gather.as_mut().unwrap().0 = Instant::now() + Duration::from_secs(60);
        let id = tasks.spawn(std::future::pending::<()>()).id();
        slots.pending[group as usize] = Some(PendingClaim {
            id, reservation: slots.reservation(&eligible), started: Instant::now(),
        });
        let mut turn = ClaimTurn::start(&mut None, true, group);
        let mut claim = Box::pin(cursor.claim(&pool, &readiness, &eligible, &bindings, &[], &[], &mut turn));
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut claim).await.is_err());
        // The only database connection is still available to unrelated work.
        let free = tokio::time::timeout(Duration::from_secs(1), pool.acquire()).await.unwrap().unwrap();
        slots.refill_pending(group, 32, false);
        drop(free);
        let work = tokio::time::timeout(Duration::from_secs(5), claim).await.unwrap().unwrap();
        assert_eq!(work.len(), MEDIA_REFILL_TARGET);
        assert_eq!(slots.release_claim(id).1.reservation.tasks, work.len());
        assert_eq!(eligible[i].selected.as_ref().unwrap().get(), Some(&MEDIA_REFILL_TARGET));
        assert_eq!(turn.outgoing.as_ref().unwrap().uses, 1);
        drop(turn);
        let selected = SubmitBindings { local_chat: &[], connectors: &bindings, connector_recovery: &bindings };
        let rest = gateway_requests::claim_provider_runs(&pool, selected, 8, || true).await.unwrap();
        assert_eq!(rest.len() + work.len(), 16);
        assert!(gateway_requests::claim_provider_runs(&pool, selected, 8, || true).await.unwrap().is_empty());
        pool.close().await;
    }


    #[tokio::test]
    async fn a_returned_checkout_is_bounded_across_independent_media_claims() {
        let pool = db::test_fixtures::create_test_pool().await;
        let mut donor = ClaimTurn::start(&mut None, true, ClaimGroup::Connector);
        let mut conn = donor.acquire(&pool).await.unwrap();
        let backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *conn).await.unwrap();
        donor.committed(conn, Instant::now());
        for (independent, group) in [(false, ClaimGroup::Followup), (true, ClaimGroup::Chat), (true, ClaimGroup::Lookup)] {
            let skip = ClaimTurn::start(&mut donor.outgoing, independent, group);
            assert!(!skip.enabled && skip.incoming.is_none() && donor.outgoing.is_some());
        }
        let mut receiver = ClaimTurn::start(&mut donor.outgoing, true, ClaimGroup::Followup);
        let mut conn = receiver.acquire(&pool).await.unwrap();
        assert!(donor.outgoing.is_none() && receiver.reused);
        let second: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *conn).await.unwrap();
        assert_eq!(backend, second);
        let first = receiver.prior.unwrap().0;
        receiver.committed(conn, Instant::now());
        for uses in 2..ClaimTurn::MAX_USES {
            let clean = receiver.outgoing.as_ref().unwrap();
            assert_eq!((clean.checked_out, clean.uses), (first, uses));
            let mut next = ClaimTurn::start(&mut receiver.outgoing, true, ClaimGroup::Connector);
            let mut conn = next.acquire(&pool).await.unwrap();
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *conn).await.unwrap();
            assert!(next.reused);
            assert_eq!(backend, pid);
            next.committed(conn, Instant::now());
            receiver = next;
        }
        assert!(receiver.outgoing.is_none());
    }

    #[tokio::test]
    async fn another_commit_does_not_refresh_the_first_checkout_deadline() {
        let pool = db::test_fixtures::create_test_pool().await;
        let mut donor = ClaimTurn::start(&mut None, true, ClaimGroup::Connector);
        let conn = donor.acquire(&pool).await.unwrap();
        donor.committed(conn, Instant::now());
        let mut next = ClaimTurn::start(&mut donor.outgoing, true, ClaimGroup::Followup);
        let conn = next.acquire(&pool).await.unwrap();
        next.prior.as_mut().unwrap().0 = Instant::now() - ClaimTurn::MAX_AGE;
        next.committed(conn, Instant::now());
        assert!(next.outgoing.is_none());
    }

    #[tokio::test]
    async fn expired_or_cancelled_claim_checkouts_return_to_the_pool() {
        let fixture = db::test_fixtures::create_test_pool().await;
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1)
            .connect_with(fixture.connect_options().as_ref().clone()).await.unwrap();
        let mut donor = ClaimTurn::start(&mut None, true, ClaimGroup::Followup);
        let first = donor.acquire(&pool).await.unwrap();
        donor.committed(first, Instant::now() - ClaimTurn::MAX_AGE);
        assert!(donor.outgoing.is_none());
        let second = donor.acquire(&pool).await.unwrap();
        donor.committed(second, Instant::now());
        donor.outgoing.as_mut().unwrap().checked_out = Instant::now() - ClaimTurn::MAX_AGE;
        let mut receiver = ClaimTurn::start(&mut donor.outgoing, true, ClaimGroup::Connector);
        let fresh = tokio::time::timeout(Duration::from_secs(2), receiver.acquire(&pool)).await.unwrap().unwrap();
        assert!(!receiver.reused);
        receiver.committed(fresh, Instant::now());
        let cancelled = ClaimTurn::start(&mut receiver.outgoing, true, ClaimGroup::Connector);
        assert!(cancelled.incoming.is_some());
        drop(cancelled);
        tokio::time::timeout(Duration::from_secs(2), pool.close()).await.unwrap();
    }

    #[tokio::test]
    async fn pending_chat_returns_only_unselected_slots_once_per_claim() {
        let mut tasks = JoinSet::new();
        let mut slots = WorkerSlots::new(
            [("chat", "a".into()), ("alias", "a".into()), ("other", "b".into())].into_iter(), true, 32,
        );
        let index = Lane::Chat as usize;
        let group = ClaimGroup::Chat;
        for count in [0, 1, 2, 3, 4] {
            let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
            let signal = Arc::new(OnceLock::new());
            eligible[index] = slots.eligible(&["chat".into(), "alias".into(), "other".into()], false, 1);
            eligible[index].selected = Some(signal.clone());
            eligible[index].enable_refill(group);
            let id = tasks.spawn(std::future::pending::<()>()).id();
            slots.pending[group as usize] = Some(PendingClaim {
                id, reservation: slots.reservation(&eligible), started: Instant::now(),
            });
            slots.refill_pending(group, 32, false);
            assert_eq!(slots.reclaim_surplus(ClaimGroup::Chat), None);
            assert_eq!(eligible[index].freeze_limit(), 4);
            assert_eq!(slots.free_tasks(32), 28);
            assert_eq!(slots.reclaim_surplus(ClaimGroup::Chat), None);
            signal.set(count).unwrap();
            assert_eq!(slots.reclaim_surplus(ClaimGroup::Chat), (count < 4).then_some(4 - count));
            assert_eq!(slots.reclaim_surplus(ClaimGroup::Chat), None);
            assert!(!slots.can_start_claim(group, false));
            slots.refill_pending(group, 32, false);
            assert_eq!(slots.free_tasks(32), 32 - count);
            assert_eq!(slots.remaining_at("a"), 31 - count);
            assert_eq!(slots.remaining_at("b"), 31 - count);
            assert_eq!(slots.free_connector_tasks(), 24);
            let held = slots.release_claim(id).1.reservation;
            assert_eq!((held.original_tasks(), held.tasks), (4, count));
            assert_eq!(slots.free_tasks(32), 32);
        }
    }

    #[tokio::test]
    async fn stale_or_inconsistent_feedback_cannot_release_capacity() {
        let mut tasks = JoinSet::new();
        let mut slots = WorkerSlots::new([("chat", "a".into())].into_iter(), false, 32);
        let index = Lane::Chat as usize;
        let group = ClaimGroup::Chat;
        let stale = Arc::new(OnceLock::new());
        let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
        eligible[index] = slots.eligible(&["chat".into()], false, 3);
        eligible[index].selected = Some(stale.clone());
        let old = tasks.spawn(std::future::pending::<()>()).id();
        slots.pending[group as usize] = Some(PendingClaim {
            id: old, reservation: slots.reservation(&eligible), started: Instant::now(),
        });
        slots.release_claim(old);
        let current = Arc::new(OnceLock::new());
        eligible[index].selected = Some(current.clone());
        let id = tasks.spawn(std::future::pending::<()>()).id();
        slots.pending[group as usize] = Some(PendingClaim {
            id, reservation: slots.reservation(&eligible), started: Instant::now(),
        });
        stale.set(0).unwrap();
        assert_eq!(slots.reclaim_surplus(ClaimGroup::Chat), None);
        current.set(4).unwrap();
        assert_eq!(slots.reclaim_surplus(ClaimGroup::Chat), None);
        assert_eq!(slots.free_tasks(32), 29);
        assert_eq!(slots.release_claim(id).1.reservation.tasks, 3);
    }

    #[test]
    fn only_media_submissions_can_top_up_to_eight() {
        for (group, limit) in [(ClaimGroup::Chat, 4), (ClaimGroup::Followup, 4), (ClaimGroup::Connector, 8)] {
            for n in 0..=12 {
                let mut candidate = ClaimCandidates { limit: n, ..Default::default() };
                candidate.enable_refill(group);
                assert_eq!(candidate.refill.is_some(), n > 0 && n < limit);
                assert_eq!(candidate.freeze_limit(), n);
            }
        }
    }

    #[test]
    fn observing_checkout_does_not_consume_the_reservation() {
        let mut candidate = ClaimCandidates { limit: 1, ..Default::default() };
        candidate.enable_refill(ClaimGroup::Connector);
        assert_eq!(candidate.current_limit(), 1);
        let shared = candidate.refill.as_ref().unwrap();
        shared.compare_exchange(1, 3, Ordering::Relaxed, Ordering::Relaxed).unwrap();
        assert_eq!(candidate.current_limit(), 3);
        assert_eq!(candidate.freeze_limit(), 3);
        assert!(shared.compare_exchange(3, 4, Ordering::Relaxed, Ordering::Relaxed).is_err());
        assert_eq!(candidate.current_limit(), 0);
    }

    #[test]
    fn only_small_submit_batches_after_a_full_claim_can_grow() {
        let mut cursor = ClaimCursor::new(Lane::Submit);
        assert!(!cursor.full_submit);
        cursor.mark_claimed(Lane::Submit, 2, 2, Instant::now());
        assert!(cursor.full_submit);
        cursor.mark_claimed(Lane::Submit, 2, 4, Instant::now());
        assert!(!cursor.full_submit);
        cursor.mark_claimed(Lane::Submit, 1, 1, Instant::now());
        cursor.mark_empty(Lane::Submit, Instant::now());
        assert!(!cursor.full_submit);
        for limit in 0..=MAX_CONNECTOR_SUBMISSION_CLAIM {
            let mut candidates = ClaimCandidates { limit, ..Default::default() };
            candidates.enable_refill(ClaimGroup::Connector);
            assert_eq!(candidates.refill.is_some(), (1..8).contains(&limit));
            assert_eq!(candidates.freeze_limit(), limit);
        }
    }

    #[tokio::test]
    async fn a_chat_refill_never_takes_poll_capacity_or_connector_credit() {
        let mut slots = WorkerSlots::new([("chat", "a".into()), ("poll", "b".into())].into_iter(), true, 32);
        let mut tasks = JoinSet::new();
        let mut claims = Vec::new();
        for (lane, group, binding) in [(Lane::Chat, ClaimGroup::Chat, "chat"), (Lane::Poll, ClaimGroup::Followup, "poll")] {
            let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
            eligible[lane as usize] = slots.eligible(&[binding.into()], lane.uses_connector(), 1);
            eligible[lane as usize].enable_refill(group);
            let id = tasks.spawn(std::future::pending::<()>()).id();
            slots.pending[group as usize] = Some(PendingClaim {
                id, reservation: slots.reservation(&eligible), started: Instant::now(),
            });
            claims.push((id, eligible, lane));
        }
        slots.refill_pending(ClaimGroup::Chat, 7, true);
        assert_eq!(slots.free_tasks(7), 3);
        assert_eq!(slots.free_connector_tasks(), 23);
        slots.refill_pending(ClaimGroup::Followup, 32, true);
        slots.refill_pending(ClaimGroup::Chat, 32, true);
        assert_eq!(slots.free_connector_tasks(), 20);
        assert_eq!(slots.free_tasks(32), 24);
        for (id, eligible, lane) in claims {
            assert_eq!(eligible[lane as usize].freeze_limit(), 4);
            let held = slots.release_claim(id).1.reservation;
            assert_eq!(held.tasks, 4);
            assert_eq!(held.connectors, if matches!(lane, Lane::Poll) { 4 } else { 0 });
        }
        assert_eq!(slots.free_tasks(32), 32);
        assert_eq!(slots.free_connector_tasks(), 24);
    }

    #[tokio::test]
    async fn poll_and_chat_refills_freeze_once_even_after_a_recovery_miss() {
        use crate::gateway_demo::process::{ProcessRole, WorkerLanes};
        let fixture = db::test_fixtures::create_test_pool().await;
        let readiness = Arc::new(Readiness::new(ProcessRole::Worker, WorkerLanes::Requests, true, None, "postgresql"));
        Arc::clone(&readiness).observe_database(fixture.clone());
        tokio::time::timeout(Duration::from_secs(5), async {
            while !readiness.accepts_work() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let bindings = [format!("{:064x}", rand::random::<u128>())];
        let mut slots = WorkerSlots::new([(bindings[0].as_str(), "origin".into())].into_iter(), true, 32);
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1)
            .connect_with(fixture.connect_options().as_ref().clone()).await.unwrap();
        let mut tasks = JoinSet::new();
        for (lane, group) in [(Lane::Chat, ClaimGroup::Chat), (Lane::Poll, ClaimGroup::Followup)] {
            let mut cursor = ClaimCursor::new(lane);
            let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
            let index = lane as usize;
            eligible[index] = slots.eligible(&bindings, lane.uses_connector(), 1);
            eligible[index].enable_refill(group);
            let id = tasks.spawn(std::future::pending::<()>()).id();
            slots.pending[group as usize] = Some(PendingClaim {
                id, reservation: slots.reservation(&eligible), started: Instant::now(),
            });
            let held = pool.acquire().await.unwrap();
            let mut turn = ClaimTurn::default();
            let mut claim = Box::pin(cursor.claim(&pool, &readiness, &eligible, &bindings, &bindings, &[], &mut turn));
            assert!(tokio::time::timeout(Duration::from_millis(10), &mut claim).await.is_err());
            slots.refill_pending(group, 32, false);
            let limit = eligible[index].refill.as_ref().unwrap();
            assert_eq!(limit.load(Ordering::Relaxed), 4);
            drop(held);
            assert!(tokio::time::timeout(Duration::from_secs(5), claim).await.unwrap().unwrap().is_empty());
            assert_eq!(limit.load(Ordering::Relaxed), 0);
            assert_eq!(slots.release_claim(id).1.reservation.tasks, 4);
            assert!(cursor.empty[index].is_some());
            if matches!(lane, Lane::Chat) {
                assert!(cursor.chat_recovery_empty.is_some());
            }
        }
        readiness.shutdown().begin();
        pool.close().await;
    }

    #[tokio::test]
    async fn extra_submit_slots_respect_polls_aliases_and_the_frozen_limit() {
        let mut slots = WorkerSlots::new(
            [("media", "a".into()), ("alias", "a".into()), ("other", "b".into())].into_iter(), true, 32,
        );
        let mut tasks = JoinSet::new();
        for _ in 0..18 {
            let id = tasks.spawn(std::future::pending::<()>()).id();
            slots.active.insert(id, ActiveTask { destination: "a".into(), connector: true, followup: false });
        }
        let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
        let submit = Lane::Submit as usize;
        eligible[submit] = slots.eligible(&["media".into(), "alias".into(), "other".into()], true, 1);
        eligible[submit].enable_refill(ClaimGroup::Connector);
        let id = tasks.spawn(std::future::pending::<()>()).id();
        let group = ClaimGroup::Connector as usize;
        slots.pending[group] = Some(PendingClaim { id, reservation: slots.reservation(&eligible), started: Instant::now() });
        slots.refill_pending(ClaimGroup::Connector, 32, true);
        assert_eq!(slots.free_connector_tasks(), BUSY_POLL_SLOTS);
        assert_eq!(slots.pending[group].as_ref().unwrap().reservation.tasks, 2);
        // A tight destination bound applies to the whole batch, even when several bindings share it.
        slots.destination_limit = 21;
        slots.refill_pending(ClaimGroup::Connector, 32, false);
        assert_eq!(slots.eligible(&["alias".into()], true, 3).limit, 0);
        assert_eq!(eligible[submit].freeze_limit(), 3);
        slots.destination_limit = 31;
        slots.refill_pending(ClaimGroup::Connector, 32, false);
        let held = slots.release_claim(id).1.reservation;
        assert_eq!((held.tasks, held.connectors), (3, 3));
        assert_eq!(held.destinations, HashMap::from([("a".into(), 3), ("b".into(), 3)]));
        assert_eq!(slots.free_connector_tasks(), 6);
    }

    #[tokio::test]
    async fn checkout_and_refill_always_agree_on_capacity() {
        let mut slots = WorkerSlots::new([("media", "a".into())].into_iter(), false, 32);
        let mut tasks = JoinSet::new();
        for i in 0..96 {
            let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
            let lane = Lane::Submit as usize;
            eligible[lane] = slots.eligible(&["media".into()], true, 1);
            eligible[lane].enable_refill(ClaimGroup::Connector);
            let reservation = slots.reservation(&eligible);
            let task = tasks.spawn_blocking(move || eligible[lane].freeze_limit());
            slots.pending[ClaimGroup::Connector as usize] = Some(PendingClaim {
                id: task.id(), reservation, started: Instant::now(),
            });
            let budget = if i % 2 == 0 { 4 } else { 32 };
            slots.refill_pending(ClaimGroup::Connector, budget, false);
            assert!(slots.free_tasks(budget) >= 1);
            let limit = tasks.join_next().await.unwrap().unwrap();
            slots.refill_pending(ClaimGroup::Connector, 32, false);
            let held = slots.release_claim(task.id()).1.reservation;
            assert_eq!((held.tasks, held.connectors, held.destinations["a"]), (limit, limit, limit));
            assert!(limit == 1 || limit == (budget - 1).min(MEDIA_REFILL_TARGET));
        }
    }

    #[tokio::test]
    async fn blocked_submit_uses_released_slots_before_sql_and_rolls_back_on_shutdown() {
        use crate::gateway_demo::process::{ProcessRole, WorkerLanes};
        use gateway_requests::{NewProviderRun, create_provider_run};
        use ids::{AccountId, GatewayProjectId, GatewayRequestId};

        let fixture = db::test_fixtures::create_test_pool().await;
        let readiness = Arc::new(Readiness::new(ProcessRole::Worker, WorkerLanes::Requests, true, None, "postgresql"));
        Arc::clone(&readiness).observe_database(fixture.clone());
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let bindings = [format!("{:064x}", rand::random::<u128>())];
        let binding = &bindings[0];
        let mut tx = fixture.begin().await.unwrap();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'batch', 'active')")
            .bind(account.as_str()).execute(&mut *tx).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'batch')")
            .bind(project.as_str()).bind(account.as_str()).execute(&mut *tx).await.unwrap();
        for _ in 0..16 {
            let request = GatewayRequestId::generate();
            sqlx::query(
                "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, idempotency_digest,
                 intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
                 VALUES ($1, $2, $3, 'batch', $4, $4, 'fixture', 'open', 'openai', '{}', 'connector_queue', 0)",
            ).bind(request.as_str()).bind(account.as_str()).bind(project.as_str())
                .bind(format!("{:0>64}", request.as_str())).execute(&mut *tx).await.unwrap();
            create_provider_run(&mut *tx, NewProviderRun {
                request: &request, binding_digest: binding, upstream_model: "fixture", payload: b"fixture",
                approved_fallback_targets: None, chat_session_digest: None, tool_quality_cohort: None,
            }).await.unwrap();
        }
        tx.commit().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !readiness.accepts_work() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new().max_connections(1)
            .connect_with(fixture.connect_options().as_ref().clone()).await.unwrap();
        let mut slots = WorkerSlots::new([(binding.as_str(), "origin".into())].into_iter(), true, 32);
        let mut tasks = JoinSet::new();
        let mut cursor = ClaimCursor::new(Lane::Submit);
        for stopping in [false, true] {
            let held = pool.acquire().await.unwrap();
            let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
            let submit = Lane::Submit as usize;
            eligible[submit] = slots.eligible(&bindings, true, 1);
            eligible[submit].enable_refill(ClaimGroup::Connector);
            let id = tasks.spawn(std::future::pending::<()>()).id();
            slots.pending[ClaimGroup::Connector as usize] = Some(PendingClaim {
                id, reservation: slots.reservation(&eligible), started: Instant::now(),
            });
            let mut turn = ClaimTurn::default();
            let mut claim = Box::pin(cursor.claim(&pool, &readiness, &eligible, &bindings, &[], &[], &mut turn));
            assert!(tokio::time::timeout(Duration::from_millis(10), &mut claim).await.is_err());
            slots.refill_pending(ClaimGroup::Connector, 32, false);
            if stopping {
                readiness.shutdown().begin();
            }
            drop(held);
            let work = tokio::time::timeout(Duration::from_secs(5), claim).await.unwrap().unwrap();
            assert_eq!(slots.release_claim(id).1.reservation.tasks, MEDIA_REFILL_TARGET);
            assert_eq!(work.len(), if stopping { 0 } else { MEDIA_REFILL_TARGET });
        }
        let selected = SubmitBindings { local_chat: &[], connectors: &bindings, connector_recovery: &bindings };
        assert_eq!(gateway_requests::claim_provider_runs(&pool, selected, 8, || true).await.unwrap().len(), 8);
        assert!(gateway_requests::claim_provider_runs(&pool, selected, 8, || true).await.unwrap().is_empty());
        pool.close().await;
    }

    #[tokio::test]
    async fn recovery_misses_use_one_checkout_per_lane_and_stop_on_shutdown() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use crate::gateway_demo::process::{ProcessRole, WorkerLanes};

        let fixture = db::test_fixtures::create_test_pool().await;
        let readiness = Arc::new(Readiness::new(ProcessRole::Worker, WorkerLanes::Requests, true, None, "postgresql"));
        Arc::clone(&readiness).observe_database(fixture.clone());
        tokio::time::timeout(Duration::from_secs(5), async {
            while !readiness.accepts_work() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("test writer ready");

        // Keep readiness on the fixture pool. Count only warm worker checkouts.
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(2))
            .test_before_acquire(false)
            .before_acquire(move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Ok(true) })
            })
            .connect_with(fixture.connect_options().as_ref().clone()).await.unwrap();
        let bindings = [format!("{:064x}", rand::random::<u128>())];
        let mut eligible: [ClaimCandidates; 4] = std::array::from_fn(|_| ClaimCandidates::default());
        for lane in [Lane::Chat, Lane::Lookup] {
            eligible[lane as usize] = ClaimCandidates { bindings: bindings.to_vec(), limit: 1, ..Default::default() };
        }
        let before = count.load(Ordering::Relaxed);
        for lane in [Lane::Chat, Lane::Lookup] {
            let mut cursor = ClaimCursor::new(lane);
            let work = cursor.claim(&pool, &readiness, &eligible, &bindings, &bindings, &bindings, &mut ClaimTurn::default()).await.unwrap();
            assert!(work.is_empty());
            assert!(cursor.empty[lane as usize].is_some());
            if matches!(lane, Lane::Chat) {
                assert!(cursor.chat_recovery_empty.is_some());
            }
        }
        assert_eq!(count.load(Ordering::Relaxed) - before, 2);
        readiness.shutdown().begin();
        let mut cursor = ClaimCursor::new(Lane::Chat);
        assert!(cursor.claim(&pool, &readiness, &eligible, &bindings, &bindings, &bindings, &mut ClaimTurn::default()).await.unwrap().is_empty());
        assert_eq!(count.load(Ordering::Relaxed) - before, 2);
        pool.close().await;
    }

    #[test]
    fn chat_and_connector_claim_order_rotate_independently() {
        use ClaimGroup::{Chat, Connector, Followup};

        let mut order = ClaimOrder::new();
        assert_eq!(order.groups(), [Followup, Chat, Connector]);
        order.launched(Followup);
        assert_eq!(order.groups(), [Chat, Connector, Followup]);
        order.launched(Chat);
        assert_eq!(order.groups(), [Connector, Chat, Followup]);
        order.launched(Connector);
        assert_eq!(order.groups(), [Chat, Followup, Connector]);
        order.launched(Chat);
        assert_eq!(order.groups(), [Followup, Chat, Connector]);
    }

    #[test]
    fn repeated_empty_connector_claims_wait_for_discovery_and_refill_after_work() {
        let started = Instant::now();
        let quick_retry = started + EMPTY_LANE_RETRY;
        let tick = started + QUEUE_DISCOVERY_INTERVAL;
        let mut cursor = ClaimCursor::new(Lane::Poll);
        for lane in [Lane::Poll, Lane::Submit] {
            assert!(cursor.available(lane, started, started));
            cursor.mark_empty(lane, started);
            assert!(cursor.available(lane, quick_retry, started));

            cursor.mark_empty(lane, quick_retry);
            let next_wake = quick_retry + EMPTY_LANE_RETRY;
            assert!(!cursor.available(lane, next_wake, started));
            assert!(cursor.available(lane, tick, tick));
            assert!(cursor.available(lane, quick_retry + QUEUE_DISCOVERY_INTERVAL, started));

            cursor.empty[lane as usize] = None;
            assert!(cursor.available(lane, next_wake, started));
        }
        for lane in [Lane::Chat, Lane::Lookup] {
            cursor.mark_empty(lane, started);
            cursor.mark_empty(lane, quick_retry);
        }
        assert!(cursor.available(Lane::Chat, quick_retry + EMPTY_LANE_RETRY, started));
        assert!(!cursor.available(Lane::Lookup, tick, tick));
        assert!(cursor.available(Lane::Lookup, quick_retry + QUEUE_DISCOVERY_INTERVAL, tick));
    }

    #[test]
    fn partial_poll_batches_wait_to_refill_without_delaying_other_work() {
        let began = Instant::now();
        let refill_at = began + PARTIAL_POLL_REFILL_DELAY;
        let mut cursor = ClaimCursor { batch_polls: true, ..ClaimCursor::new(Lane::Poll) };
        cursor.mark_claimed(Lane::Poll, 2, 8, began);
        assert!(!cursor.full_poll);
        assert_eq!(cursor.poll_refill_at, Some(refill_at));
        assert!(!cursor.available(Lane::Poll, began, began));
        assert!(cursor.available(Lane::Poll, refill_at, began));
        for lane in [Lane::Lookup, Lane::Chat, Lane::Submit] {
            assert!(cursor.available(lane, began, began));
        }
        cursor.mark_claimed(Lane::Poll, 1, 1, refill_at);
        assert!(cursor.full_poll);
        assert!(cursor.available(Lane::Poll, refill_at, began));
        cursor.mark_empty(Lane::Poll, refill_at);
        assert!(!cursor.full_poll);

        let mut shared = ClaimCursor::new(Lane::Poll);
        shared.mark_claimed(Lane::Poll, 2, 8, began);
        assert!(shared.available(Lane::Poll, began, began));
    }

    #[test]
    fn claims_retry_connection_interruptions_quickly_with_a_fixed_limit() {
        let interrupted = sqlx::Error::Io(std::io::ErrorKind::UnexpectedEof.into());
        let mut quick_retries = 0;
        assert_eq!(claim_error_delay(&sqlx::Error::PoolTimedOut, &mut quick_retries), CLAIM_ERROR_RETRY);
        assert_eq!(claim_error_delay(&interrupted, &mut quick_retries), QUEUE_DISCOVERY_INTERVAL);
        assert_eq!(claim_error_delay(&interrupted, &mut quick_retries), QUEUE_DISCOVERY_INTERVAL);
        assert_eq!(claim_error_delay(&interrupted, &mut quick_retries), CLAIM_ERROR_RETRY);
    }

    #[tokio::test]
    async fn aliases_share_capacity_and_a_dedicated_destination_gets_all_slots() {
        let bindings = ["primary", "previous", "alternate"].map(str::to_owned);
        for multiple_destinations in [true, false] {
            let alternate = if multiple_destinations {
                "alternate-origin"
            } else {
                "shared-origin"
            };
            let mut slots = WorkerSlots::new(
                [
                    ("primary", "shared-origin".to_owned()),
                    ("previous", "shared-origin".to_owned()),
                    ("alternate", alternate.to_owned()),
                ]
                .into_iter(),
                false,
                4,
            );
            let mut tasks = JoinSet::new();
            for binding in ["primary", "previous", "primary"] {
                let task = tasks.spawn(std::future::pending::<()>());
                slots.active.insert(
                    task.id(),
                    ActiveTask {
                        destination: slots.bindings[binding].clone(),
                        connector: true,
                        followup: false,
                    },
                );
            }
            let eligible = slots.eligible(&bindings, true, 1);
            if multiple_destinations {
                assert_eq!(eligible.bindings.as_slice(), &bindings[2..]);
            } else {
                assert_eq!(eligible.bindings.as_slice(), &bindings);
            }

            tasks.abort_all();
            let interrupted = tasks.join_next_with_id().await.unwrap().unwrap_err();
            slots.active.remove(&interrupted.id());
            assert_eq!(slots.eligible(&bindings, true, 1).bindings.as_slice(), &bindings);
        }
    }

    #[tokio::test]
    async fn connectors_share_the_budget_that_protects_chat_from_storage_stalls() {
        let bindings = ["one", "two", "chat"].map(str::to_owned);
        let destinations = [
            ("one", "origin-a".to_owned()),
            ("two", "origin-b".to_owned()),
            ("chat", "origin-c".to_owned()),
        ];
        let mut tasks = JoinSet::new();
        let mut slots = WorkerSlots::new(destinations.into_iter(), true, 4);
        let mut ids = Vec::new();
        for binding in ["one", "two", "two"] {
            let task = tasks.spawn(std::future::pending::<()>());
            slots.active.insert(
                task.id(),
                ActiveTask {
                    destination: slots.bindings[binding].clone(),
                    connector: true,
                    followup: false,
                },
            );
            ids.push(task.id());
        }

        assert!(slots.eligible(&bindings[..2], true, 1).bindings.is_empty());
        assert_eq!(
            slots.eligible(&bindings[2..], false, 1).bindings.as_slice(),
            &bindings[2..]
        );

        slots.active.remove(&ids[0]);
        assert_eq!(
            slots.eligible(&bindings[..2], true, 1).bindings.as_slice(),
            &bindings[..2]
        );
    }

    #[tokio::test]
    async fn concurrent_claims_reserve_origin_and_connector_slots_before_the_lease() {
        let destinations = [
            ("media", "shared-origin".to_owned()),
            ("alias", "shared-origin".to_owned()),
            ("alternate-media", "other-origin".to_owned()),
            ("chat", "other-origin".to_owned()),
        ];
        let mut slots = WorkerSlots::new(destinations.into_iter(), true, 4);
        let mut tasks = JoinSet::new();
        for _ in 0..2 {
            let task = tasks.spawn(std::future::pending::<()>());
            slots.active.insert(task.id(), ActiveTask {
                destination: "shared-origin".into(),
                connector: true,
                followup: false,
            });
        }
        let poll = ["media".to_owned()];
        let alias = ["alias".to_owned()];
        let other_media = ["alternate-media".to_owned()];
        let chat = ["chat".to_owned()];
        assert_eq!(slots.eligible(&poll, true, 1).bindings, poll);

        let id = tasks.spawn(std::future::pending::<()>()).id();
        let mut eligible: [ClaimCandidates; 4] = std::array::from_fn(|_| ClaimCandidates::default());
        eligible[Lane::Poll as usize] = slots.eligible(&poll, true, 1);
        slots.pending[ClaimGroup::Followup as usize] = Some(PendingClaim {
            id,
            reservation: slots.reservation(&eligible),
            started: Instant::now(),
        });

        assert!(slots.eligible(&alias, false, 1).bindings.is_empty());
        assert!(slots.eligible(&other_media, true, 1).bindings.is_empty());
        assert_eq!(slots.free_tasks(4), 1);
        assert_eq!(slots.eligible(&chat, false, 1).bindings, chat);

        let chat_id = tasks.spawn(std::future::pending::<()>()).id();
        let mut chat_candidates: [ClaimCandidates; 4] = std::array::from_fn(|_| ClaimCandidates::default());
        chat_candidates[Lane::Chat as usize] = slots.eligible(&chat, false, slots.free_tasks(4));
        slots.pending[ClaimGroup::Chat as usize] = Some(PendingClaim {
            id: chat_id,
            reservation: slots.reservation(&chat_candidates),
            started: Instant::now(),
        });
        assert_eq!(slots.free_tasks(4), 0);
        assert_eq!(slots.release_claim(chat_id).0, ClaimGroup::Chat as usize);
        assert_eq!(slots.release_claim(id).0, ClaimGroup::Followup as usize);
        assert_eq!(slots.eligible(&alias, false, 1).bindings, alias);
        assert_eq!(slots.eligible(&other_media, true, 1).bindings, other_media);
    }

    #[tokio::test]
    async fn mixed_worker_reserves_one_claim_for_chat() {
        use ClaimGroup::{Chat, Connector, Followup};

        let mut slots = WorkerSlots::new(
            [("media", "media-origin".into()), ("chat", "chat-origin".into())].into_iter(),
            true,
            8,
        );
        let media = ["media".to_owned()];
        let mut tasks = JoinSet::new();
        for (first, other, lane) in [(Followup, Connector, Lane::Poll), (Connector, Followup, Lane::Submit)] {
            let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
            eligible[lane as usize] = slots.eligible(&media, true, 2);
            let id = tasks.spawn(std::future::pending::<()>()).id();
            slots.pending[first as usize] = Some(PendingClaim {
                id,
                reservation: slots.reservation(&eligible),
                started: Instant::now(),
            });

            assert!(!slots.can_start_claim(first, true));
            assert!(!slots.can_start_claim(other, true));
            assert!(slots.can_start_claim(Chat, true));
            // With room for all three batches, these claims can run independently.
            assert!(!slots.can_start_claim(first, false));
            assert!(slots.can_start_claim(other, false));
            assert!(slots.can_start_claim(Chat, false));
            assert_eq!(slots.free_tasks(8), 6);

            slots.release_claim(id);
            assert!(slots.can_start_claim(other, true));
        }
    }

    #[tokio::test]
    async fn batch_reservations_bound_each_origin_and_the_shared_artifact_budget() {
        let mut slots = WorkerSlots::new(
            [("media", "origin-a".into()), ("alias", "origin-a".into()), ("chat", "origin-b".into())].into_iter(),
            true,
            4,
        );
        let mut tasks = JoinSet::new();
        let id = tasks.spawn(std::future::pending::<()>()).id();
        let mut eligible: [ClaimCandidates; 4] = std::array::from_fn(|_| ClaimCandidates::default());
        eligible[Lane::Submit as usize] = slots.eligible(&["media".into()], true, MAX_CONNECTOR_SUBMISSION_CLAIM);
        assert_eq!(eligible[Lane::Submit as usize].limit, 3);
        slots.pending[ClaimGroup::Connector as usize] = Some(PendingClaim {
            id,
            reservation: slots.reservation(&eligible),
            started: Instant::now(),
        });
        assert_eq!(slots.free_tasks(4), 1);
        assert_eq!(slots.eligible(&["alias".into()], false, 1).limit, 0);
        assert_eq!(slots.eligible(&["media".into()], true, 1).limit, 0);
        assert_eq!(slots.eligible(&["chat".into()], false, 1).limit, 1);
        slots.release_claim(id);
        assert_eq!(slots.free_tasks(4), 4);
    }

    #[tokio::test]
    async fn busy_polls_keep_room_in_the_task_and_connector_budgets() {
        use ClaimGroup::{Chat, Connector, Followup};

        let mut slots = WorkerSlots::new(
            [("media", "media-origin".into()), ("chat", "chat-origin".into())].into_iter(),
            true,
            32,
        );
        let mut tasks = JoinSet::new();
        for (destination, connector, count) in [("media-origin", true, 20), ("chat-origin", false, 6)] {
            for _ in 0..count {
                let id = tasks.spawn(std::future::pending::<()>()).id();
                slots.active.insert(id, ActiveTask { destination: destination.into(), connector, followup: false });
            }
        }

        let free = slots.free_tasks(32);
        assert_eq!(free, 6);
        assert_eq!(slots.free_connector_tasks(), 4);
        assert_eq!(slots.claim_limit(Connector, free, false), free);
        assert_eq!(slots.claim_limit(Connector, free, true), 0);
        assert_eq!(slots.claim_limit(Chat, free, true), 2);

        let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
        let media = ["media".to_owned()];
        eligible[Lane::Poll as usize] = slots.eligible(&media, true, slots.claim_limit(Followup, free, true));
        assert_eq!(eligible[Lane::Poll as usize].limit, BUSY_POLL_SLOTS);
        let claim = tasks.spawn(std::future::pending::<()>()).id();
        slots.pending[Followup as usize] = Some(PendingClaim {
            id: claim,
            reservation: slots.reservation(&eligible),
            started: Instant::now(),
        });
        assert_eq!(slots.claim_limit(Chat, slots.free_tasks(32), true), 2);
        assert_eq!(slots.free_connector_tasks(), 0);

        slots.release_claim(claim);
        for _ in 0..BUSY_POLL_SLOTS {
            let id = tasks.spawn(std::future::pending::<()>()).id();
            slots.active.insert(id, ActiveTask { destination: "media-origin".into(), connector: true, followup: true });
        }
        assert_eq!(slots.claim_limit(Chat, slots.free_tasks(32), true), 2);
        assert_eq!(slots.free_connector_tasks(), 0);
    }

    #[test]
    fn independent_poll_and_lookup_preserve_the_smaller_worker_rotation() {
        use ClaimGroup::{Chat, Connector, Followup, Lookup};

        let mut order = ClaimOrder::new();
        assert_eq!(order.scheduled(false).collect::<Vec<_>>(), [Followup, Chat, Connector]);
        assert_eq!(order.scheduled(true).collect::<Vec<_>>(), [Followup, Chat, Connector, Lookup]);
        order.launched(Followup);
        assert_eq!(order.scheduled(true).collect::<Vec<_>>(), [Lookup, Chat, Connector, Followup]);
        order.launched(Lookup);
        assert_eq!(order.scheduled(true).collect::<Vec<_>>(), [Chat, Connector, Followup, Lookup]);
        assert_eq!(order.scheduled(false).collect::<Vec<_>>(), [Chat, Connector, Followup]);
        assert!(matches!(Followup.lanes(Lane::Lookup, false), [Lane::Lookup, Lane::Poll]));
        assert!(matches!(Followup.lanes(Lane::Poll, false), [Lane::Poll, Lane::Lookup]));
        assert!(matches!(Followup.lanes(Lane::Lookup, true), [Lane::Poll]));
        assert!(matches!(Lookup.lanes(Lane::Poll, true), [Lane::Lookup]));
        assert!(Lookup.lanes(Lane::Lookup, false).is_empty());
    }

    #[tokio::test]
    async fn independent_lookup_reserves_one_slot_and_does_not_hold_the_poll_batch() {
        use ClaimGroup::{Chat, Connector, Followup, Lookup};

        let mut slots = WorkerSlots::new(
            [("media", "origin-a".into()), ("chat", "origin-b".into())].into_iter(),
            true, INDEPENDENT_CLAIM_CAPACITY,
        );
        let mut tasks = JoinSet::new();
        let mut ids = Vec::new();
        for (group, lane, size) in [
            (Lookup, Lane::Lookup, 1), (Followup, Lane::Poll, MAX_PROVIDER_POLL_CLAIM),
            (Chat, Lane::Chat, MAX_CHAT_SUBMISSION_CLAIM),
        ] {
            assert!(slots.can_start_claim(group, false));
            let limit = slots.claim_limit(group, slots.free_tasks(INDEPENDENT_CLAIM_CAPACITY), false);
            let binding = if matches!(lane, Lane::Chat) { "chat" } else { "media" };
            let mut eligible = std::array::from_fn(|_| ClaimCandidates::default());
            eligible[lane as usize] = slots.eligible(&[binding.to_owned()], lane.uses_connector(), limit);
            let reservation = slots.reservation(&eligible);
            assert_eq!(reservation.tasks, size);
            let id = tasks.spawn(std::future::pending::<()>()).id();
            slots.pending[group as usize] = Some(PendingClaim { id, reservation, started: Instant::now() });
            ids.push(id);
            assert!(!slots.can_start_claim(group, false));
        }
        assert_eq!(slots.free_tasks(INDEPENDENT_CLAIM_CAPACITY), MAX_CONNECTOR_SUBMISSION_CLAIM - 1);
        slots.release_claim(ids[1]);
        assert!(slots.can_start_claim(Followup, false));
        assert!(!slots.can_start_claim(Lookup, false));
        assert!(slots.can_start_claim(Connector, false));
        tasks.abort_all();
        while let Some(result) = tasks.join_next_with_id().await {
            let id = result.unwrap_err().id();
            if id != ids[1] {
                slots.release_claim(id);
            }
        }
        assert_eq!(slots.free_tasks(INDEPENDENT_CLAIM_CAPACITY), INDEPENDENT_CLAIM_CAPACITY);
    }
}
