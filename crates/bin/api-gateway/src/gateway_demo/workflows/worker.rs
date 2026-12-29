use std::sync::Arc;
use std::time::Duration;

use db_queries::workflows as db;
use tokio::{task::{JoinError, JoinSet}, time::{Instant, MissedTickBehavior}};

use super::runner::{self, Runtime};
use crate::error::ApiError;

pub(super) fn spawn(runtime: Runtime) {
    let runtime = Arc::new(runtime);
    let tasks = runtime.readiness.tasks();
    tasks.spawn(expire_due_runs(Arc::clone(&runtime)));
    tasks.spawn(clean_up(Arc::clone(&runtime)));
    tasks.spawn(run(runtime));
}

// A sparse claim leaves room to group completions on a high-concurrency
// worker. Only delay refills triggered by completions, never a discovery tick.
const PARTIAL_REFILL: Duration = Duration::from_millis(50);
// With fewer than four free slots, refill as soon as capacity returns.
const MIN_REFILL_SLOTS: usize = 4;

fn refill_after(available: usize, claimed: usize, now: Instant) -> Option<Instant> {
    (available >= MIN_REFILL_SLOTS && claimed < available).then_some(now + PARTIAL_REFILL)
}

// Do not let missed child wakes depend on sustained traffic. Always reconcile
// on startup, after a discovery tick (even if full at the tick), after errors,
// and after at most three successful ready-only refills.
#[derive(Default)]
struct ClaimSchedule {
    refills_left: u8,
}

impl ClaimSchedule {
    fn reconciliation_due(&self) -> bool {
        self.refills_left == 0
    }

    fn require_reconciliation(&mut self) {
        self.refills_left = 0;
    }

    fn observe(&mut self, success: bool) {
        self.refills_left = match (success, self.refills_left) {
            (false, _) => 0,
            (true, 0) => 3,
            (true, n) => n - 1,
        };
    }
}

async fn run(runtime: Arc<Runtime>) {
    let mut claims = ClaimSchedule::default();
    let tool_pins = runtime.security.tools.worker_pins();
    let mut tasks = JoinSet::new();
    let mut schedule = tokio::time::interval(Duration::from_millis(300));
    schedule.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut refill_at: Option<Instant> = None;
    loop {
        tokio::select! {
            biased;
            _ = runtime.readiness.shutdown_started() => break,
            _ = schedule.tick() => claims.require_reconciliation(),
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                report_advance(result);
                if let Some(at) = refill_at.filter(|at| *at > Instant::now()) {
                    // Running advances stay independent of the claim loop.
                    // More completions cannot extend the original deadline.
                    tokio::select! {
                        biased;
                        _ = runtime.readiness.shutdown_started() => break,
                        _ = schedule.tick() => claims.require_reconciliation(),
                        _ = tokio::time::sleep_until(at) => {},
                    }
                }
            }
        }
        refill_at = None;
        while let Some(result) = tasks.try_join_next() {
            report_advance(result);
        }

        let available = runtime.security.advance_limit.saturating_sub(tasks.len());
        if runtime.readiness.accepts_work() {
            if available == 0 {
                runtime.readiness.workflow_observed(true);
            } else {
                let claimed = if claims.reconciliation_due() {
                    db::claim_runs(&runtime.pool, &tool_pins, runtime.worker_scope(), available).await
                } else {
                    db::claim_ready_runs(&runtime.pool, &tool_pins, runtime.worker_scope(), available).await
                };
                claims.observe(claimed.is_ok());
                runtime.readiness.workflow_observed(claimed.is_ok());
                match claimed {
                    Ok(runs) => {
                        refill_at = refill_after(available, runs.len(), Instant::now());
                        for row in runs {
                            let runtime = Arc::clone(&runtime);
                            tasks.spawn(async move { advance(&runtime, row).await });
                        }
                    }
                    Err(_) => tracing::warn!(category = "storage", "workflow worker could not claim runs"),
                }
            }
        }
        runtime.readiness.set_workflow_tasks(tasks.len());
    }
    while let Some(result) = tasks.join_next().await {
        if !matches!(result, Ok(Ok(()))) {
            tracing::warn!("workflow worker deferred a claimed run");
        }
    }
    runtime.readiness.set_workflow_tasks(0);
}

async fn advance(runtime: &Runtime, mut row: db::Run) -> Result<(), ApiError> {
    let steps = async {
        if let Some(state) = advance_with_lease(runtime, &mut row, None).await? {
            if runtime.readiness.accepts_work() {
                advance_with_lease(runtime, &mut row, Some(state)).await?;
            }
        }
        Ok(())
    };
    match tokio::time::timeout(Duration::from_secs(45), steps).await {
        Ok(result) => result,
        Err(_) => {
            tracing::warn!("workflow advance exceeded its execution budget");
            Ok(())
        }
    }
}

async fn advance_with_lease(
    runtime: &Runtime, row: &mut db::Run, continued: Option<runner::State>,
) -> Result<Option<runner::State>, ApiError> {
    let id = row.id.clone();
    let (lease, revision) = (row.lease, row.revision);
    let keep_lease = async {
        const INTERVAL: Duration = Duration::from_secs(3);
        let mut clock = tokio::time::interval_at(Instant::now() + INTERVAL, INTERVAL);
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            clock.tick().await;
            let renewed = tokio::time::timeout(
                Duration::from_secs(1),
                db::renew_run_lease(&runtime.pool, &id, lease, revision),
            ).await;
            if let Ok(Ok(db::LeaseRenewal::Lost)) = renewed {
                return;
            }
        }
    };

    // Keep short advances on their existing database path. A live advance
    // can renew while it awaits storage or a tool, up to the existing budget.
    tokio::select! {
        biased;
        result = runner::advance(runtime, row, continued) => result,
        _ = keep_lease => Ok(None),
    }
}

fn report_advance(result: Result<Result<(), ApiError>, JoinError>) {
    let category = match result {
        Ok(Ok(())) => return,
        Ok(Err(ApiError::DatabaseWait(_) | ApiError::DatabaseUnavailable | ApiError::Internal(_))) => "storage",
        Ok(Err(_)) => "workflow",
        Err(_) => "task",
    };
    tracing::warn!(category, "workflow worker deferred a claimed run");
}

async fn expire_due_runs(runtime: Arc<Runtime>) {
    let mut schedule = tokio::time::interval(Duration::from_millis(500));
    schedule.set_missed_tick_behavior(MissedTickBehavior::Skip);
    while runtime.readiness.work_tick(&mut schedule).await {
        if db::expire_runs(&runtime.pool, runtime.worker_scope()).await.is_err() {
            tracing::warn!("workflow deadline processing deferred");
        }
    }
}

async fn clean_up(runtime: Arc<Runtime>) {
    let mut schedule = tokio::time::interval(Duration::from_secs(60));
    schedule.set_missed_tick_behavior(MissedTickBehavior::Skip);
    while runtime.readiness.work_tick(&mut schedule).await {
        if db::forget_expired_content(&runtime.pool, runtime.worker_scope()).await.is_err() {
            tracing::warn!("workflow retention cleanup deferred");
        }
        if db::forget_expired_uploads(&runtime.pool, runtime.worker_scope()).await.is_err() {
            tracing::warn!("workflow upload cleanup deferred");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_batches_and_small_refills_have_no_delay() {
        let now = Instant::now();
        for available in 1..=db::MAX_WORKFLOW_CLAIM_BATCH {
            assert_eq!(refill_after(available, available, now), None);
        }
        for available in 1..4 {
            for claimed in 0..available {
                assert_eq!(refill_after(available, claimed, now), None);
            }
        }
    }

    #[test]
    fn sparse_claims_set_one_bounded_refill_deadline() {
        let now = Instant::now();
        for available in 4..=db::MAX_WORKFLOW_CLAIM_BATCH {
            for claimed in 0..available {
                assert_eq!(refill_after(available, claimed, now), Some(now + Duration::from_millis(50)));
            }
        }
    }

    #[test]
    fn every_fourth_claim_reconciles_during_continuous_refills() {
        let mut schedule = ClaimSchedule::default();
        for turn in 0..100 {
            assert_eq!(schedule.reconciliation_due(), turn % 4 == 0);
            schedule.observe(true);
        }
    }

    #[test]
    fn ticks_and_storage_errors_require_a_successful_full_scan() {
        let mut schedule = ClaimSchedule::default();
        schedule.observe(true);
        assert!(!schedule.reconciliation_due());
        schedule.require_reconciliation();
        // No observations while no slots are available.
        assert!(schedule.reconciliation_due());
        schedule.observe(false);
        assert!(schedule.reconciliation_due());
        schedule.observe(true);
        assert!(!schedule.reconciliation_due());
        schedule.observe(false);
        assert!(schedule.reconciliation_due());
    }
}
