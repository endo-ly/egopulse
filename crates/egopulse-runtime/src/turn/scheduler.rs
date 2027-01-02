//! Per-session turn scheduler with concurrency control and runaway prevention.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use egopulse_core::conversation::ConversationScope;
use egopulse_core::observability::metrics;
use egopulse_core::turn_contract::{
    MAX_GLOBAL_QUEUED_TURNS, MAX_QUEUED_TURNS_PER_SESSION, MAX_TRACKED_ORIGINS, ORIGIN_TTL,
    RejectReason, ScheduleResult, ScheduledTurn, StopReason, evaluate_stop_conditions,
};
use egopulse_storage::storage::RecoveredOrigin;

/// In-flight turn tracker used by the sleep scheduler to defer scheduled
/// batches while an agent is actively processing a conversation turn.
#[derive(Debug, Default)]
pub struct ActiveTurnTracker {
    turns: Mutex<HashMap<String, u32>>,
}

impl ActiveTurnTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn begin_turn(&self, agent_id: &str) {
        let mut turns = self.turns.lock().expect("active_turns lock");
        *turns.entry(agent_id.to_string()).or_insert(0) += 1;
        metrics::set_active_turns_gauge(turns.values().map(|&c| c as usize).sum());
    }

    /// Removes the entry when the count reaches zero so `is_active` stays O(1).
    pub(crate) fn end_turn(&self, agent_id: &str) {
        let mut turns = self.turns.lock().expect("active_turns lock");
        if let Some(count) = turns.get_mut(agent_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                turns.remove(agent_id);
            }
        }
        metrics::set_active_turns_gauge(turns.values().map(|&c| c as usize).sum());
    }

    pub(crate) fn is_active(&self, agent_id: &str) -> bool {
        let turns = self.turns.lock().expect("active_turns lock");
        turns.get(agent_id).is_some_and(|&c| c > 0)
    }

    /// Returns the total number of currently in-flight turns across all agents.
    pub fn total_active(&self) -> usize {
        let turns = self.turns.lock().expect("active_turns lock");
        turns.values().map(|&c| c as usize).sum()
    }
}

/// Clock abstraction used by [`TurnTracker`] for TTL pruning.
///
/// Production uses `SystemClock`; tests inject a controllable clock so TTL
/// behaviour can be exercised without wall-clock sleeps.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Per-origin turn counters, terminal stop reason, and expiry for runaway
/// prevention. Each origin is one human-input chain.
pub struct TurnTracker {
    origins: Mutex<HashMap<String, OriginState>>,
    clock: Arc<dyn Clock>,
}

struct OriginState {
    /// Number of turns for this origin that have actually started executing.
    /// This is what the per-chain turn limit is measured against, and it only
    /// advances when a turn begins running — never at acceptance.
    executed_turn_count: usize,
    /// Number of turns reserved at acceptance but not yet executed. Capacity is
    /// reserved up front so a rejected turn is refused before `202 Accepted`,
    /// but reservations must not inflate [`executed_turn_count`].
    pending_reservations: usize,
    /// Number of turns running right now, held by [`OriginExecution`] guards.
    running_turns: usize,
    terminal_reason: Option<StopReason>,
    /// [`ORIGIN_TTL`] after the last activity. Stored instead of the activity
    /// time because activity before a restart can predate the clock's epoch.
    expires_at: Instant,
}

impl OriginState {
    fn new(expires_at: Instant) -> Self {
        Self {
            executed_turn_count: 0,
            pending_reservations: 0,
            running_turns: 0,
            terminal_reason: None,
            expires_at,
        }
    }

    /// Whether forgetting the origin cannot weaken a chain guard: nothing runs
    /// or waits for it, and it holds no stop reason to enforce.
    fn is_idle(&self) -> bool {
        self.running_turns == 0 && self.pending_reservations == 0 && self.terminal_reason.is_none()
    }
}

/// Marks one turn of an origin as running until dropped, which also covers
/// early returns, cancellation and panics.
#[must_use = "the turn counts as running only while this is held"]
pub(crate) struct OriginExecution<'a> {
    tracker: &'a TurnTracker,
    origin_id: String,
}

impl Drop for OriginExecution<'_> {
    fn drop(&mut self) {
        // Dropping during a panic must not panic again on a poisoned lock.
        let mut origins = self
            .tracker
            .origins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(state) = origins.get_mut(&self.origin_id) {
            state.running_turns -= 1;
            state.expires_at = self.tracker.next_expiry();
        }
    }
}

impl TurnTracker {
    pub fn new() -> Self {
        Self {
            origins: Mutex::new(HashMap::new()),
            clock: Arc::new(SystemClock),
        }
    }

    /// Reserves tracker capacity for `origin_id` at turn acceptance.
    ///
    /// Performs the acceptance-time checks atomically in a single lock so a
    /// rejected turn is refused before any `202 Accepted` is returned to the
    /// caller:
    ///
    /// 1. If the origin already has a terminal stop reason, returns
    ///    `Err(ChainTerminated)` — the chain already ended.
    /// 2. Otherwise, for a brand-new origin at [`MAX_TRACKED_ORIGINS`] capacity,
    ///    evicts the oldest idle origin, or returns `Err(OriginTrackerFull)` when
    ///    every tracked origin is still needed. Existing origins are always
    ///    reservable.
    ///
    /// On success the origin's pending reservation count is incremented. The
    /// reservation is independent of the executed turn count (see
    /// `TurnTracker::try_begin_execution`): a turn is only counted as executed
    /// once it actually starts running, so fan-out or burst submissions never
    /// inflate the per-chain turn limit that execution is measured against.
    ///
    /// Call `TurnTracker::release` if the turn is later refused downstream
    /// (e.g. by the scheduler queue) so the reservation does not leak capacity.
    ///
    /// # Errors
    ///
    /// Returns the [`RejectReason`] when the origin must be refused.
    pub fn reserve(&self, origin_id: &str) -> Result<(), RejectReason> {
        let mut origins = self.origins.lock().expect("turn_tracker lock");
        self.prune_stale_locked(&mut origins);
        let expires_at = self.next_expiry();
        if let Some(state) = origins.get_mut(origin_id) {
            if state.terminal_reason.is_some() {
                return Err(RejectReason::ChainTerminated);
            }
            state.pending_reservations += 1;
            state.expires_at = expires_at;
            return Ok(());
        }
        // Rehydration can leave more origins than the capacity, so one eviction
        // is not always enough.
        while origins.len() >= MAX_TRACKED_ORIGINS {
            if !evict_oldest_idle_origin(&mut origins) {
                return Err(RejectReason::OriginTrackerFull);
            }
        }
        let mut state = OriginState::new(expires_at);
        state.pending_reservations = 1;
        origins.insert(origin_id.to_string(), state);
        Ok(())
    }

    fn next_expiry(&self) -> Instant {
        self.clock.now() + ORIGIN_TTL
    }

    /// Releases a reservation made by [`TurnTracker::reserve`].
    ///
    /// Called when a turn that reserved capacity is refused downstream (e.g. by
    /// the scheduler queue). Decrements the origin's pending reservation count
    /// and, for an origin that never executed and has no terminal reason,
    /// removes the entry so it does not occupy tracker capacity.
    pub(crate) fn release(&self, origin_id: &str) {
        let mut origins = self.origins.lock().expect("turn_tracker lock");
        if let Some(state) = origins.get_mut(origin_id) {
            state.pending_reservations = state.pending_reservations.saturating_sub(1);
            if state.is_idle() && state.executed_turn_count == 0 {
                origins.remove(origin_id);
            }
        }
    }

    /// Atomically gates a turn on every stop condition and commits it to
    /// execution, all under a single tracker lock.
    ///
    /// This is the only place a pending reservation is converted into an
    /// executed turn. Performing the per-chain turn-count check and the
    /// executed-count increment inside the same lock guarantees that two
    /// concurrent turns for the same origin (which may run on separate
    /// scheduler sessions, since the session key includes the agent id) cannot
    /// both pass the limit — the second sees the first's increment.
    ///
    /// Steps, all under one lock:
    /// 1. If the origin already has a terminal stop reason, refuse and release
    ///    the reservation.
    /// 2. Evaluate every stop condition (chain depth, per-chain turn count,
    ///    agent validity) against the prospective executed count (`current + 1`).
    /// 3. On failure, record the terminal reason and release the reservation.
    /// 4. On success, decrement `pending_reservations`, increment
    ///    `executed_turn_count` and mark the turn as running.
    ///
    /// Returns the guard to hold for as long as the turn runs, or
    /// `Err(reason)` when it must be rejected. On either path the reservation is
    /// consumed here, so the caller must not call `TurnTracker::release`.
    ///
    /// # Panics
    ///
    /// Panics if the internal tracker lock is poisoned.
    pub(crate) fn try_begin_execution(
        &self,
        origin_id: &str,
        chain_depth: usize,
        agent_id: &str,
        valid_agent_ids: &[&str],
    ) -> Result<OriginExecution<'_>, StopReason> {
        let mut origins = self.origins.lock().expect("turn_tracker lock");
        self.prune_stale_locked(&mut origins);
        let expires_at = self.next_expiry();
        let state = origins
            .entry(origin_id.to_string())
            .or_insert_with(|| OriginState::new(expires_at));
        state.expires_at = expires_at;

        // A chain that already terminated refuses further turns. Release this
        // turn's reservation without incrementing the executed count.
        if let Some(existing) = state.terminal_reason.clone() {
            state.pending_reservations = state.pending_reservations.saturating_sub(1);
            return Err(existing);
        }

        // Evaluate every stop condition against the prospective executed count,
        // atomically with the commit below so the check and the increment
        // cannot be split by a concurrent turn.
        let prospective = state.executed_turn_count + 1;
        if let Some(reason) =
            evaluate_stop_conditions(chain_depth, prospective, agent_id, valid_agent_ids)
        {
            state.terminal_reason = Some(reason.clone());
            state.pending_reservations = state.pending_reservations.saturating_sub(1);
            return Err(reason);
        }

        state.pending_reservations = state.pending_reservations.saturating_sub(1);
        state.executed_turn_count = prospective;
        Ok(self.start_running(origin_id, state))
    }

    /// Counts a turn of `state` as running and returns the guard that ends it.
    fn start_running(&self, origin_id: &str, state: &mut OriginState) -> OriginExecution<'_> {
        state.running_turns += 1;
        OriginExecution {
            tracker: self,
            origin_id: origin_id.to_string(),
        }
    }

    /// Reclaims an execution slot for a Turn that already began before a
    /// process restart and reached a safely resumable boundary.
    ///
    /// The Turn has already been counted in `executed_turn_count`, so this
    /// consumes the reservation restored for it, checks that another Turn has
    /// not terminated the chain while the process was down, and marks the Turn
    /// as running. It deliberately does not increment the count a second time.
    pub(crate) fn try_resume_execution(
        &self,
        origin_id: &str,
    ) -> Result<OriginExecution<'_>, StopReason> {
        let mut origins = self.origins.lock().expect("turn_tracker lock");
        self.prune_stale_locked(&mut origins);
        let expires_at = self.next_expiry();
        let state = origins
            .entry(origin_id.to_string())
            .or_insert_with(|| OriginState::new(expires_at));
        state.expires_at = expires_at;
        state.pending_reservations = state.pending_reservations.saturating_sub(1);
        if let Some(reason) = state.terminal_reason.clone() {
            return Err(reason);
        }
        Ok(self.start_running(origin_id, state))
    }

    /// Records the reason a turn chain stopped for the given origin.
    ///
    /// The reason is stored on the origin's state so later turns can read it via
    /// [`TurnTracker::terminal_reason`]. If the origin is not yet tracked, an
    /// entry is created with this reason and a zero turn count. Stale origins
    /// are pruned before the write so expired chains do not resurface.
    ///
    /// # Panics
    ///
    /// Panics if the internal tracker lock is poisoned.
    pub(crate) fn set_terminal_reason(&self, origin_id: &str, reason: StopReason) {
        let mut origins = self.origins.lock().expect("turn_tracker lock");
        self.prune_stale_locked(&mut origins);
        let expires_at = self.next_expiry();
        let state = origins
            .entry(origin_id.to_string())
            .or_insert_with(|| OriginState::new(expires_at));
        state.terminal_reason = Some(reason);
        state.expires_at = expires_at;
    }

    /// Returns the terminal reason previously recorded for an origin, if any.
    ///
    /// `None` means the origin has no recorded terminal reason: the chain is
    /// still active or never stopped. Callers combine this with the origin's
    /// turn count to decide whether a new turn may start. Stale origins are
    /// pruned before the read.
    ///
    /// # Panics
    ///
    /// Panics if the internal tracker lock is poisoned.
    pub(crate) fn terminal_reason(&self, origin_id: &str) -> Option<StopReason> {
        let mut origins = self.origins.lock().expect("turn_tracker lock");
        self.prune_stale_locked(&mut origins);
        origins
            .get(origin_id)
            .and_then(|s| s.terminal_reason.clone())
    }

    /// Rehydrates per-origin turn counts and terminal reasons from a prior
    /// process.
    ///
    /// Called once at startup before the turn dispatcher begins, so a chain
    /// that had already consumed turns before a crash keeps its per-chain turn
    /// limit enforced instead of resetting to zero, and a chain that already
    /// terminated keeps its terminal stop reason so the dispatcher does not
    /// silently resume it. `accepted` / `input_committed` turns are not included
    /// in the executed counts (see [`egopulse_storage::storage::Database::recover_origin_tracker`]);
    /// the dispatcher re-executes them after startup and they increment the
    /// count live via `TurnTracker::try_begin_execution`. A `tools_completed`
    /// turn is already included because its Tool phase consumed an execution
    /// slot; [`TurnTracker::try_resume_execution`] therefore only reclaims it
    /// without incrementing the count again. Turns the dispatcher will pick up
    /// hold a reservation, so their origin is not evicted before they start.
    ///
    /// Each origin keeps the remainder of its TTL as of its last accepted turn.
    pub(crate) fn rehydrate_executed(&self, origins: &[RecoveredOrigin]) {
        if origins.is_empty() {
            return;
        }
        let mut map = self.origins.lock().expect("turn_tracker lock");
        let now = self.clock.now();
        let wall_now = chrono::Utc::now();
        for recovered in origins {
            // A timestamp in the future means the wall clock was set back since
            // the turn was accepted; treat it as current activity.
            let idle_for = (wall_now - recovered.last_accepted_at)
                .to_std()
                .unwrap_or(Duration::ZERO);
            let Some(remaining_ttl) = ORIGIN_TTL.checked_sub(idle_for) else {
                continue;
            };
            let expires_at = now + remaining_ttl;
            let state = map
                .entry(recovered.origin_id.clone())
                .or_insert_with(|| OriginState::new(expires_at));
            state.executed_turn_count = recovered.executed_turn_count;
            state.pending_reservations = recovered.pending_turn_count;
            state.expires_at = expires_at;
            if let Some(reason_str) = &recovered.terminal_reason {
                match reason_str.parse::<StopReason>() {
                    Ok(reason) => state.terminal_reason = Some(reason),
                    Err(error) => tracing::warn!(
                        error = %error,
                        origin_id = %recovered.origin_id,
                        "failed to parse recovered terminal reason"
                    ),
                }
            }
        }
    }

    /// Removes origins without activity for longer than [`ORIGIN_TTL`].
    ///
    /// An origin with a running turn is kept however long the turn takes.
    /// Reservations alone do not keep it, so one whose turn was cancelled
    /// before it started is reclaimed here. Removed entries with a terminal
    /// reason or non-zero count are logged so operators can distinguish a
    /// genuine stale eviction from a still-active chain.
    fn prune_stale_locked(&self, origins: &mut HashMap<String, OriginState>) {
        let now = self.clock.now();
        origins.retain(|origin_id, state| {
            let stale = state.running_turns == 0 && now > state.expires_at;
            if stale && (state.executed_turn_count > 0 || state.terminal_reason.is_some()) {
                tracing::debug!(
                    origin_id = %origin_id,
                    executed_turn_count = state.executed_turn_count,
                    terminal_reason = ?state.terminal_reason,
                    "pruning stale origin from turn tracker (ttl elapsed)"
                );
            }
            !stale
        });
    }
}

/// Removes the idle origin that has been inactive the longest. Returns `false`
/// when no origin is idle.
fn evict_oldest_idle_origin(origins: &mut HashMap<String, OriginState>) -> bool {
    let Some(oldest) = origins
        .iter()
        .filter(|(_, state)| state.is_idle())
        .min_by_key(|(_, state)| state.expires_at)
        .map(|(origin_id, _)| origin_id.clone())
    else {
        return false;
    };
    origins.remove(&oldest);
    tracing::debug!(origin_id = %oldest, "evicted idle origin from full turn tracker");
    true
}

impl Default for TurnTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Slot state for a single agent session within the scheduler.
struct TurnSlot {
    busy: bool,
    /// `turn_id` of the currently executing turn, so duplicate re-submissions
    /// by the dispatcher are recognized as idempotent no-ops.
    current_turn_id: Option<String>,
    queue: VecDeque<ScheduledTurn>,
}

struct SchedulerInner {
    slots: HashMap<String, TurnSlot>,
    /// Total queued turns across all sessions (excludes the in-progress turn).
    global_queued: usize,
    /// Whether a turn was turned away for capacity since the flag was last taken.
    deferred: bool,
}

/// Per-session busy flag and input queue for ordered turn execution with
/// bounded capacity.
///
/// When a turn is submitted for a session that is already processing a turn,
/// the new turn is enqueued up to `MAX_QUEUED_TURNS_PER_SESSION` per session
/// and `MAX_GLOBAL_QUEUED_TURNS` across the runtime. Beyond those limits the
/// turn is rejected so overload surfaces as an explicit refusal instead of
/// unbounded memory growth. After the current turn completes, the caller
/// invokes `TurnScheduler::on_turn_completed` to drain the next queued turn.
pub struct TurnScheduler {
    inner: Mutex<SchedulerInner>,
    session_locks: SessionLocks,
}

#[derive(Default)]
struct SessionLocks {
    locks: AsyncMutex<HashMap<String, Weak<AsyncMutex<()>>>>,
}

impl SessionLocks {
    async fn lock(&self, scope: ConversationScope, chat_id: i64) -> OwnedMutexGuard<()> {
        let key = format!("{scope}:{chat_id}");
        let lock = {
            let mut locks = self.locks.lock().await;
            locks.retain(|_, lock| lock.upgrade().is_some());
            if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(AsyncMutex::new(()));
                locks.insert(key, Arc::downgrade(&lock));
                lock
            }
        };
        lock.lock_owned().await
    }
}

impl TurnScheduler {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SchedulerInner {
                slots: HashMap::new(),
                global_queued: 0,
                deferred: false,
            }),
            session_locks: SessionLocks::default(),
        }
    }

    /// Serializes Web session input admission and control operations.
    ///
    /// The guard is shared by every WebSocket and REST request in this
    /// runtime. It protects the durable busy check from racing with ordinary
    /// Turn acceptance; execution ordering remains the responsibility of the
    /// scheduler's existing per-session queue.
    pub async fn lock_session(
        &self,
        scope: ConversationScope,
        chat_id: i64,
    ) -> OwnedMutexGuard<()> {
        self.session_locks.lock(scope, chat_id).await
    }

    /// Submits a turn for execution.
    ///
    /// - [`ScheduleResult::Started`] when the slot was idle — the caller should
    ///   begin executing the returned turn immediately.
    /// - [`ScheduleResult::Enqueued`] when the slot is busy and capacity allowed
    ///   buffering the turn for later execution.
    /// - [`ScheduleResult::AlreadyOwned`] when the same `turn_id` is already
    ///   running or queued (idempotent re-dispatch no-op).
    /// - [`ScheduleResult::DeferredCapacity`] when per-session or global
    ///   in-memory capacity is full — the turn is already durably accepted, so
    ///   it defers to the dispatcher rather than being refused.
    ///
    /// Per-session and global limits are checked under a single lock and no
    /// async work runs while the lock is held. Rejection metrics are recorded
    /// by the caller ([`submit_scheduled_turn`](crate::turn)),
    /// not here, so each rejected turn is counted exactly once.
    pub fn submit(&self, turn: ScheduledTurn) -> ScheduleResult {
        let mut inner = self.inner.lock().expect("turn_scheduler lock");
        let session_key = turn.session_key();
        let turn_id = turn.turn_id.clone();

        // Idempotent dedup for non-empty turn IDs: if this turn is already
        // running or queued, treat a repeat submission as a no-op so the
        // dispatcher can re-scan the DB without a separate dedup set and
        // without enqueueing duplicates. Empty turn IDs (e.g. agent_send) are
        // never deduplicated — each is independent.
        if !turn_id.is_empty()
            && let Some(slot) = inner.slots.get(&session_key)
            && (slot.current_turn_id.as_deref() == Some(turn_id.as_str())
                || slot.queue.iter().any(|t| t.turn_id == turn_id))
        {
            return ScheduleResult::AlreadyOwned;
        }

        // Idle (no slot or slot not busy): start immediately.
        let is_idle = inner.slots.get(&session_key).is_none_or(|s| !s.busy);
        if is_idle {
            let slot = inner.slots.entry(session_key).or_insert_with(|| TurnSlot {
                busy: false,
                current_turn_id: None,
                queue: VecDeque::new(),
            });
            slot.busy = true;
            slot.current_turn_id = Some(turn_id);
            // Started turns are not counted in global_queued (only queued are).
            return ScheduleResult::Started(Box::new(turn));
        }

        // Busy: check capacity under the same lock. Each check is a short-lived
        // borrow so they never overlap with the push below; the lock is held
        // continuously, so the decision is race-free.
        let session_full = inner
            .slots
            .get(&session_key)
            .is_some_and(|s| s.queue.len() >= MAX_QUEUED_TURNS_PER_SESSION);
        if session_full || inner.global_queued >= MAX_GLOBAL_QUEUED_TURNS {
            inner.deferred = true;
            return ScheduleResult::DeferredCapacity;
        }

        inner
            .slots
            .get_mut(&session_key)
            .expect("busy slot exists")
            .queue
            .push_back(turn);
        inner.global_queued += 1;
        metrics::set_turn_queue_depth(inner.global_queued);
        ScheduleResult::Enqueued
    }

    /// Called after a turn completes. Returns the next queued turn for this
    /// session, or `None` if the queue is empty (slot becomes idle).
    ///
    /// Always decrements the global queue count when a queued turn is drained.
    pub(crate) fn on_turn_completed(&self, session_key: &str) -> Option<ScheduledTurn> {
        let mut inner = self.inner.lock().expect("turn_scheduler lock");
        let next = inner
            .slots
            .get_mut(session_key)
            .and_then(|slot| slot.queue.pop_front());
        if let Some(next) = next {
            inner.global_queued = inner.global_queued.saturating_sub(1);
            metrics::set_turn_queue_depth(inner.global_queued);
            if let Some(slot) = inner.slots.get_mut(session_key) {
                slot.current_turn_id = Some(next.turn_id.clone());
            }
            return Some(next);
        }
        inner.slots.remove(session_key);
        None
    }

    /// Reports whether a turn was deferred for capacity since the last call.
    ///
    /// Called after capacity frees, so the dispatcher is woken only when a
    /// deferred turn may now fit.
    pub(crate) fn take_deferred(&self) -> bool {
        let mut inner = self.inner.lock().expect("turn_scheduler lock");
        std::mem::take(&mut inner.deferred)
    }
}

impl Default for TurnScheduler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl TurnScheduler {
    pub(crate) fn is_busy(&self, session_key: &str) -> bool {
        let inner = self.inner.lock().expect("turn_scheduler lock");
        inner.slots.get(session_key).is_some_and(|s| s.busy)
    }

    pub(crate) fn queue_len(&self, session_key: &str) -> usize {
        let inner = self.inner.lock().expect("turn_scheduler lock");
        inner.slots.get(session_key).map_or(0, |s| s.queue.len())
    }

    pub(crate) fn global_queued(&self) -> usize {
        let inner = self.inner.lock().expect("turn_scheduler lock");
        inner.global_queued
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl TurnTracker {
        fn executed_count(&self, origin_id: &str) -> usize {
            let origins = self.origins.lock().expect("turn_tracker lock");
            origins
                .get(origin_id)
                .map(|state| state.executed_turn_count)
                .unwrap_or(0)
        }

        /// Runs one turn of `origin_id` to completion and returns the executed
        /// count.
        fn execute_turn(&self, origin_id: &str) -> Result<usize, StopReason> {
            drop(self.begin(origin_id)?);
            Ok(self.executed_count(origin_id))
        }

        fn begin(&self, origin_id: &str) -> Result<OriginExecution<'_>, StopReason> {
            self.try_begin_execution(origin_id, 0, "agent_a", &["agent_a"])
        }

        fn new_with_clock(clock: Arc<dyn Clock>) -> Self {
            Self {
                origins: Mutex::new(HashMap::new()),
                clock,
            }
        }

        fn tracked_len(&self) -> usize {
            let origins = self.origins.lock().expect("turn_tracker lock");
            origins.len()
        }
    }
    use egopulse_core::conversation::SurfaceContext;
    use std::time::Duration;

    fn test_context(agent_id: &str) -> SurfaceContext {
        SurfaceContext::new(
            "discord".to_string(),
            "user".to_string(),
            "ch1".to_string(),
            "discord".to_string(),
            agent_id.to_string(),
        )
    }

    fn test_turn(agent_id: &str, origin_id: &str) -> ScheduledTurn {
        ScheduledTurn {
            turn_id: format!("turn-{agent_id}-{origin_id}"),
            context: test_context(agent_id),
            input: "hello".to_string(),
            input_kind: egopulse_core::turn_contract::TurnInputKind::Direct,
            origin_id: origin_id.to_string(),
            config_snapshot: None,
            received_at: None,
            response_delivery: egopulse_core::turn_contract::ResponseDelivery::Channel,
        }
    }

    /// Submits one started turn plus `queued` additional turns for a session.
    /// Used to fill queues in capacity tests.
    fn fill_session(scheduler: &TurnScheduler, agent: &str, queued: usize) {
        scheduler.submit(test_turn(agent, "started"));
        for i in 0..queued {
            scheduler.submit(test_turn(agent, &format!("queued-{i}")));
        }
    }

    /// A controllable clock for TTL tests.
    struct MockClock {
        now: Mutex<Instant>,
    }

    impl MockClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                now: Mutex::new(Instant::now()),
            })
        }

        fn advance(&self, duration: Duration) {
            *self.now.lock().expect("mock clock") += duration;
        }
    }

    impl Clock for MockClock {
        fn now(&self) -> Instant {
            *self.now.lock().expect("mock clock")
        }
    }

    // ---- ScheduledTurn tests ----

    // ---- TurnScheduler tests ----

    #[test]
    fn turn_scheduler_idle_session_first_turn_is_started() {
        let scheduler = TurnScheduler::new();
        let result = scheduler.submit(test_turn("agent_a", "orig-1"));

        assert!(matches!(result, ScheduleResult::Started(_)));
        let key = "discord:ch1:agent:agent_a";
        assert!(scheduler.is_busy(key));
        assert_eq!(scheduler.queue_len(key), 0);
        assert_eq!(scheduler.global_queued(), 0);
    }

    #[test]
    fn turn_scheduler_busy_session_queues_until_per_session_limit() {
        let scheduler = TurnScheduler::new();
        let key = "discord:ch1:agent:agent_a";

        // First turn starts; the next 32 queue up to the per-session limit.
        fill_session(&scheduler, "agent_a", MAX_QUEUED_TURNS_PER_SESSION);

        assert!(scheduler.is_busy(key));
        assert_eq!(scheduler.queue_len(key), MAX_QUEUED_TURNS_PER_SESSION);
        assert_eq!(scheduler.global_queued(), MAX_QUEUED_TURNS_PER_SESSION);
    }

    #[test]
    fn turn_scheduler_rejects_when_per_session_queue_full() {
        let scheduler = TurnScheduler::new();
        fill_session(&scheduler, "agent_a", MAX_QUEUED_TURNS_PER_SESSION);

        let result = scheduler.submit(test_turn("agent_a", "overflow"));

        assert!(matches!(result, ScheduleResult::DeferredCapacity));
        // Rejected turn is not enqueued.
        assert_eq!(
            scheduler.queue_len("discord:ch1:agent:agent_a"),
            MAX_QUEUED_TURNS_PER_SESSION
        );
        assert_eq!(scheduler.global_queued(), MAX_QUEUED_TURNS_PER_SESSION);
    }

    #[test]
    fn turn_scheduler_rejects_when_global_queue_full() {
        let scheduler = TurnScheduler::new();

        // Fill MAX_GLOBAL_QUEUED_TURNS across sessions, each below its
        // per-session limit (MAX_QUEUED_TURNS_PER_SESSION).
        let sessions_needed = MAX_GLOBAL_QUEUED_TURNS / MAX_QUEUED_TURNS_PER_SESSION;
        for i in 0..sessions_needed {
            fill_session(
                &scheduler,
                &format!("agent_{i}"),
                MAX_QUEUED_TURNS_PER_SESSION,
            );
        }
        assert_eq!(scheduler.global_queued(), MAX_GLOBAL_QUEUED_TURNS);

        // A new session's second turn must be rejected on the global limit.
        scheduler.submit(test_turn("overflow_agent", "started"));
        let result = scheduler.submit(test_turn("overflow_agent", "queued"));
        assert!(matches!(result, ScheduleResult::DeferredCapacity));
        assert_eq!(scheduler.global_queued(), MAX_GLOBAL_QUEUED_TURNS);
    }

    #[test]
    fn turn_scheduler_dequeue_decrements_global_count() {
        let scheduler = TurnScheduler::new();
        let key = "discord:ch1:agent:agent_a";

        fill_session(&scheduler, "agent_a", 3);
        assert_eq!(scheduler.global_queued(), 3);

        let next = scheduler.on_turn_completed(key);
        assert!(next.is_some());
        assert_eq!(scheduler.global_queued(), 2);

        let next = scheduler.on_turn_completed(key);
        assert!(next.is_some());
        assert_eq!(scheduler.global_queued(), 1);
    }

    #[test]
    fn turn_scheduler_drain_empty_removes_slot() {
        let scheduler = TurnScheduler::new();
        let key = "discord:ch1:agent:agent_a";

        scheduler.submit(test_turn("agent_a", "orig-1"));
        let next = scheduler.on_turn_completed(key);

        assert!(next.is_none());
        assert!(!scheduler.is_busy(key));
        assert_eq!(scheduler.global_queued(), 0);
    }

    #[test]
    fn turn_scheduler_drain_after_completion_keeps_slot_busy() {
        let scheduler = TurnScheduler::new();
        let key = "discord:ch1:agent:agent_a";

        scheduler.submit(test_turn("agent_a", "orig-1"));
        scheduler.submit(test_turn("agent_a", "orig-2"));

        let next = scheduler.on_turn_completed(key);
        assert!(next.is_some());
        assert_eq!(next.unwrap().origin_id, "orig-2");
        assert!(scheduler.is_busy(key));
    }

    #[test]
    fn turn_scheduler_different_sessions_independent() {
        let scheduler = TurnScheduler::new();
        let key_a = "discord:ch1:agent:agent_a";
        let key_b = "discord:ch1:agent:agent_b";

        let result_a = scheduler.submit(test_turn("agent_a", "orig-1"));
        let result_b = scheduler.submit(test_turn("agent_b", "orig-1"));

        assert!(matches!(result_a, ScheduleResult::Started(_)));
        assert!(matches!(result_b, ScheduleResult::Started(_)));
        assert!(scheduler.is_busy(key_a));
        assert!(scheduler.is_busy(key_b));
    }

    #[test]
    fn turn_scheduler_dedups_identical_turn_id_as_no_op() {
        // The dispatcher re-scans the DB periodically; without dedup the same
        // turn would be enqueued repeatedly. The scheduler treats a repeat
        // submission as an idempotent no-op.
        let scheduler = TurnScheduler::new();
        let turn = test_turn("agent_a", "orig-1");

        let first = scheduler.submit(turn.clone());
        assert!(matches!(first, ScheduleResult::Started(_)));

        let second = scheduler.submit(turn.clone());
        assert!(
            matches!(second, ScheduleResult::AlreadyOwned),
            "duplicate turn_id must be a no-op, not Started again"
        );

        // After the turn completes and the queue drains, a re-submit is a
        // fresh start attempt (the prior execution is finished).
        scheduler.on_turn_completed("discord:ch1:agent:agent_a");
        let third = scheduler.submit(turn);
        assert!(
            matches!(third, ScheduleResult::Started(_)),
            "after completion a re-submit should be fresh Started"
        );
    }

    // ---- Stop Condition tests ----

    #[test]
    fn stop_condition_chain_depth_exceeded() {
        let result = evaluate_stop_conditions(5, 0, "agent_a", &["agent_a"]);
        assert_eq!(result, Some(StopReason::ChainDepthExceeded));
    }

    #[test]
    fn stop_condition_turn_count_exceeded() {
        let result = evaluate_stop_conditions(0, 13, "agent_a", &["agent_a"]);
        assert_eq!(result, Some(StopReason::TurnCountExceeded));
    }

    #[test]
    fn stop_condition_agent_not_found() {
        let result = evaluate_stop_conditions(0, 0, "unknown", &["agent_a"]);
        assert_eq!(result, Some(StopReason::AgentNotFound));
    }

    // ---- TurnTracker tests ----

    #[test]
    fn turn_tracker_increments_per_origin() {
        let tracker = TurnTracker::new();
        tracker.reserve("orig-1").unwrap();
        assert_eq!(tracker.execute_turn("orig-1"), Ok(1));
        tracker.reserve("orig-1").unwrap();
        assert_eq!(tracker.execute_turn("orig-1"), Ok(2));
        tracker.reserve("orig-1").unwrap();
        assert_eq!(tracker.execute_turn("orig-1"), Ok(3));
    }

    #[test]
    fn turn_tracker_different_origins_independent() {
        let tracker = TurnTracker::new();
        tracker.reserve("orig-1").unwrap();
        assert_eq!(tracker.execute_turn("orig-1"), Ok(1));
        tracker.reserve("orig-1").unwrap();
        assert_eq!(tracker.execute_turn("orig-1"), Ok(2));
        tracker.reserve("orig-2").unwrap();
        assert_eq!(tracker.execute_turn("orig-2"), Ok(1));
    }

    #[test]
    fn turn_tracker_terminal_reason_blocks_future_turns() {
        let tracker = TurnTracker::new();
        assert!(tracker.terminal_reason("orig-1").is_none());
        tracker.set_terminal_reason("orig-1", StopReason::ChainDepthExceeded);
        assert_eq!(
            tracker.terminal_reason("orig-1"),
            Some(StopReason::ChainDepthExceeded)
        );
        // A reserve after a terminal reason is refused.
        assert_eq!(
            tracker.reserve("orig-1"),
            Err(RejectReason::ChainTerminated)
        );
        // try_begin_execution also refuses a terminated chain without executing.
        tracker.reserve("orig-2").unwrap();
        tracker.set_terminal_reason("orig-2", StopReason::TurnCountExceeded);
        assert_eq!(
            tracker.execute_turn("orig-2"),
            Err(StopReason::TurnCountExceeded)
        );
    }

    #[test]
    fn turn_tracker_resume_does_not_increment_executed_count() {
        // Arrange
        let tracker = TurnTracker::new();
        tracker.reserve("orig-1").unwrap();
        assert_eq!(tracker.execute_turn("orig-1"), Ok(1));

        // Act
        let result = tracker.try_resume_execution("orig-1");

        // Assert
        assert!(result.is_ok());
        assert_eq!(tracker.executed_count("orig-1"), 1);
    }

    #[test]
    fn turn_tracker_prunes_stale_origins_after_ttl() {
        let clock = MockClock::new();
        let tracker = TurnTracker::new_with_clock(Arc::clone(&clock) as Arc<dyn Clock>);

        assert_eq!(tracker.reserve("stale"), Ok(()));
        assert_eq!(tracker.execute_turn("stale"), Ok(1));
        assert_eq!(tracker.tracked_len(), 1);

        // Just under TTL: still retained.
        clock.advance(ORIGIN_TTL - Duration::from_secs(1));
        assert_eq!(tracker.reserve("fresh"), Ok(()));
        assert_eq!(tracker.execute_turn("fresh"), Ok(1));
        assert_eq!(tracker.tracked_len(), 2);

        // Past TTL for "stale": pruned on the next operation. "fresh" is
        // retained and its count keeps climbing.
        clock.advance(Duration::from_secs(2));
        assert_eq!(tracker.reserve("fresh"), Ok(()));
        assert_eq!(tracker.execute_turn("fresh"), Ok(2));
        assert_eq!(tracker.tracked_len(), 1);
        // "stale" was evicted, so re-reserving starts fresh.
        assert_eq!(tracker.reserve("stale"), Ok(()));
    }

    #[test]
    fn turn_tracker_rejects_new_origin_at_capacity_but_keeps_existing() {
        let clock = MockClock::new();
        let tracker = TurnTracker::new_with_clock(Arc::clone(&clock) as Arc<dyn Clock>);

        // Fill to capacity with distinct origins.
        for i in 0..MAX_TRACKED_ORIGINS {
            assert_eq!(
                tracker.reserve(&format!("orig-{i}")),
                Ok(()),
                "origin {i} should be tracked"
            );
        }
        assert_eq!(tracker.tracked_len(), MAX_TRACKED_ORIGINS);

        // A brand-new origin is rejected at capacity.
        assert_eq!(
            tracker.reserve("orig-new"),
            Err(RejectReason::OriginTrackerFull)
        );

        // An existing origin is still reservable at capacity.
        assert_eq!(tracker.reserve("orig-0"), Ok(()));
        assert_eq!(tracker.tracked_len(), MAX_TRACKED_ORIGINS);
    }

    #[test]
    fn reserve_does_not_inflate_executed_turn_count() {
        let tracker = TurnTracker::new();
        // 13 turns accepted (reserved) for the same origin/session before any
        // executes. The reservation must NOT count toward the executed-turn
        // limit that execution is measured against.
        for _ in 0..13 {
            tracker.reserve("orig-1").unwrap();
        }
        // Reserving 13 times never advanced the executed count.
        assert_eq!(tracker.executed_count("orig-1"), 0);
        // The first 12 turns begin executing without tripping the limit.
        for executed in 1..=12 {
            assert_eq!(tracker.execute_turn("orig-1"), Ok(executed));
        }
        // The 13th is rejected before it executes, and the executed count stays
        // at 12 — the hard limit is never exceeded.
        assert_eq!(
            tracker.execute_turn("orig-1"),
            Err(StopReason::TurnCountExceeded)
        );
        assert_eq!(tracker.executed_count("orig-1"), 12);
    }

    #[test]
    fn concurrent_try_begin_execution_never_exceeds_turn_limit() {
        let tracker = Arc::new(TurnTracker::new());
        // Reserve and execute 11 turns so the next is the 12th (last allowed).
        for _ in 0..11 {
            tracker.reserve("orig-1").unwrap();
            tracker.execute_turn("orig-1").unwrap();
        }
        // Two more turns reserved for the same origin; both contend for the
        // single remaining slot (the 12th).
        tracker.reserve("orig-1").unwrap();
        tracker.reserve("orig-1").unwrap();

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let tracker = Arc::clone(&tracker);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                tracker.execute_turn("orig-1")
            }));
        }
        let h1 = handles.remove(0);
        let h2 = handles.remove(0);
        let r1 = h1.join().expect("turn thread 1");
        let r2 = h2.join().expect("turn thread 2");

        // Exactly one turn wins the 12th slot; the other is rejected.
        let (winner, loser) = if r1.is_ok() { (r1, r2) } else { (r2, r1) };
        assert_eq!(winner, Ok(12));
        assert_eq!(loser, Err(StopReason::TurnCountExceeded));

        // The hard limit is never exceeded: executed count is 12, not 13.
        assert_eq!(tracker.executed_count("orig-1"), 12);
    }

    // -----------------------------------------------------------------------
    // ActiveTurnTracker tests
    // -----------------------------------------------------------------------

    #[test]
    fn active_turn_tracker_marks_agent_running_during_turn() {
        let tracker = ActiveTurnTracker::new();
        tracker.begin_turn("agent-a");
        assert!(tracker.is_active("agent-a"));
    }

    #[test]
    fn active_turn_tracker_clears_agent_after_turn() {
        let tracker = ActiveTurnTracker::new();
        tracker.begin_turn("agent-a");
        tracker.end_turn("agent-a");
        assert!(!tracker.is_active("agent-a"));
    }

    #[test]
    fn active_turn_tracker_counts_parallel_turns_per_agent() {
        let tracker = ActiveTurnTracker::new();
        tracker.begin_turn("agent-a");
        tracker.begin_turn("agent-a");
        assert!(tracker.is_active("agent-a"));

        tracker.end_turn("agent-a");
        assert!(
            tracker.is_active("agent-a"),
            "still active after one turn ends"
        );

        tracker.end_turn("agent-a");
        assert!(
            !tracker.is_active("agent-a"),
            "inactive after all turns end"
        );
    }

    #[test]
    fn active_turn_tracker_is_agent_scoped() {
        let tracker = ActiveTurnTracker::new();
        tracker.begin_turn("agent-a");
        assert!(!tracker.is_active("agent-b"), "other agent unaffected");
        tracker.end_turn("agent-a");
        assert!(!tracker.is_active("agent-a"));
    }

    #[test]
    fn rehydrate_executed_restores_per_origin_count_after_restart() {
        // Arrange: a fresh tracker has no memory of prior executions.
        let tracker = TurnTracker::new();
        assert_eq!(tracker.executed_count("ORIG1"), 0);

        // Act: rehydrate counts recovered from durable state at startup.
        let origins = vec![
            RecoveredOrigin {
                origin_id: "ORIG1".to_string(),
                executed_turn_count: 3,
                pending_turn_count: 0,
                last_accepted_at: chrono::Utc::now(),
                terminal_reason: None,
            },
            RecoveredOrigin {
                origin_id: "ORIG2".to_string(),
                executed_turn_count: 1,
                pending_turn_count: 0,
                last_accepted_at: chrono::Utc::now(),
                terminal_reason: None,
            },
        ];
        tracker.rehydrate_executed(&origins);

        // Assert: per-origin limits resume from the recovered counts.
        assert_eq!(tracker.executed_count("ORIG1"), 3);
        assert_eq!(tracker.executed_count("ORIG2"), 1);
    }

    #[test]
    fn rehydrate_executed_restores_terminal_reason_after_restart() {
        let tracker = TurnTracker::new();

        let origins = vec![RecoveredOrigin {
            origin_id: "ORIG1".to_string(),
            executed_turn_count: 2,
            pending_turn_count: 0,
            last_accepted_at: chrono::Utc::now(),
            terminal_reason: Some("turn_count_exceeded".to_string()),
        }];
        tracker.rehydrate_executed(&origins);

        // The persisted stop reason (durable across restart) is rehydrated so a
        // later queued turn is rejected with the same reason instead of being
        // re-dispatched.
        assert_eq!(
            tracker.terminal_reason("ORIG1"),
            Some(StopReason::TurnCountExceeded),
            "terminal reason must be rehydrated from durable state"
        );
    }

    fn recovered_origin(
        origin_id: &str,
        pending_turn_count: usize,
        idle_for: chrono::Duration,
    ) -> RecoveredOrigin {
        RecoveredOrigin {
            origin_id: origin_id.to_string(),
            executed_turn_count: 3,
            pending_turn_count,
            last_accepted_at: chrono::Utc::now() - idle_for,
            terminal_reason: None,
        }
    }

    #[test]
    fn rehydrated_origin_expires_ttl_after_its_last_accepted_turn() {
        // Arrange
        let clock = MockClock::new();
        let tracker = TurnTracker::new_with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        tracker.rehydrate_executed(&[
            recovered_origin("old", 0, chrono::Duration::hours(23)),
            recovered_origin("recent", 0, chrono::Duration::hours(1)),
        ]);

        // Act: pass the remaining hour of "old" only.
        clock.advance(Duration::from_secs(2 * 60 * 60));
        tracker.reserve("other").unwrap();

        // Assert
        assert_eq!(tracker.executed_count("old"), 0);
        assert_eq!(tracker.executed_count("recent"), 3);
    }

    #[test]
    fn rehydration_skips_expired_origins_and_accepts_future_timestamps() {
        // Arrange
        let clock = MockClock::new();
        let tracker = TurnTracker::new_with_clock(Arc::clone(&clock) as Arc<dyn Clock>);

        // Act
        tracker.rehydrate_executed(&[
            recovered_origin("expired", 0, chrono::Duration::hours(25)),
            recovered_origin("future", 0, chrono::Duration::hours(-48)),
        ]);

        // Assert: a clock that was set back does not extend the retention.
        assert_eq!(tracker.executed_count("expired"), 0);
        assert_eq!(tracker.executed_count("future"), 3);
        clock.advance(ORIGIN_TTL + Duration::from_secs(1));
        tracker.reserve("other").unwrap();
        assert_eq!(tracker.executed_count("future"), 0);
    }

    /// Fills the tracker up to `free` slots below capacity with origins that
    /// hold a reservation.
    fn fill_with_reserved_origins(tracker: &TurnTracker, free: usize) {
        for i in 0..MAX_TRACKED_ORIGINS - free {
            tracker.reserve(&format!("reserved-{i}")).expect("reserve");
        }
    }

    #[test]
    fn full_tracker_evicts_the_oldest_idle_origin() {
        // Arrange
        let clock = MockClock::new();
        let tracker = TurnTracker::new_with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        for origin_id in ["oldest", "newer"] {
            tracker.execute_turn(origin_id).expect("execute");
            clock.advance(Duration::from_secs(1));
        }
        fill_with_reserved_origins(&tracker, 2);

        // Act
        let result = tracker.reserve("new");

        // Assert
        assert_eq!(result, Ok(()));
        assert_eq!(tracker.executed_count("oldest"), 0);
        assert_eq!(tracker.executed_count("newer"), 1);
        assert_eq!(tracker.tracked_len(), MAX_TRACKED_ORIGINS);
    }

    #[test]
    fn full_tracker_keeps_running_waiting_and_terminated_origins() {
        // Arrange: a running origin, a terminated one, and one whose queued
        // turn was restored after a restart; the rest hold live reservations.
        let tracker = TurnTracker::new();
        let execution = tracker.begin("running").expect("begin");
        tracker.set_terminal_reason("terminated", StopReason::LlmFailure);
        tracker.rehydrate_executed(&[recovered_origin("restored", 1, chrono::Duration::zero())]);
        fill_with_reserved_origins(&tracker, 3);

        // Act
        let while_running = tracker.reserve("new");
        drop(execution);
        let after_completion = tracker.reserve("new");

        // Assert
        assert_eq!(while_running, Err(RejectReason::OriginTrackerFull));
        assert_eq!(after_completion, Ok(()));
        assert_eq!(tracker.executed_count("running"), 0);
        assert_eq!(tracker.executed_count("restored"), 3);
        assert_eq!(
            tracker.terminal_reason("terminated"),
            Some(StopReason::LlmFailure)
        );
    }

    #[test]
    fn resumed_turn_consumes_its_restored_reservation() {
        // Arrange
        let tracker = TurnTracker::new();
        tracker.rehydrate_executed(&[recovered_origin("resumed", 1, chrono::Duration::zero())]);
        fill_with_reserved_origins(&tracker, 1);

        // Act
        drop(tracker.try_resume_execution("resumed").expect("resume"));

        // Assert: nothing holds the origin any more, so it can make room.
        assert_eq!(tracker.reserve("new"), Ok(()));
    }

    #[test]
    fn ttl_keeps_a_running_origin_and_restarts_when_it_finishes() {
        // Arrange
        let clock = MockClock::new();
        let tracker = TurnTracker::new_with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        let execution = tracker.begin("long").expect("begin");

        // Act
        clock.advance(ORIGIN_TTL * 2);
        tracker.reserve("other").unwrap();
        let count_while_running = tracker.executed_count("long");
        drop(execution);
        clock.advance(ORIGIN_TTL - Duration::from_secs(1));
        tracker.reserve("other").unwrap();
        let count_after_completion = tracker.executed_count("long");

        // Assert
        assert_eq!(count_while_running, 1);
        assert_eq!(count_after_completion, 1);
    }

    #[test]
    fn panicking_turn_stops_counting_as_running() {
        // Arrange
        let tracker = TurnTracker::new();

        // Act
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _execution = tracker.begin("panicked").expect("begin");
            panic!("turn failed");
        }));
        fill_with_reserved_origins(&tracker, 1);

        // Assert
        assert!(result.is_err());
        assert_eq!(tracker.reserve("new"), Ok(()));
    }

    #[test]
    fn scheduler_reports_deferred_capacity_once() {
        // Arrange
        let scheduler = TurnScheduler::new();
        fill_session(&scheduler, "agent_a", MAX_QUEUED_TURNS_PER_SESSION);
        let before_overflow = scheduler.take_deferred();

        // Act
        scheduler.submit(test_turn("agent_a", "overflow"));

        // Assert
        assert!(!before_overflow);
        assert!(scheduler.take_deferred());
        assert!(!scheduler.take_deferred());
    }
}
