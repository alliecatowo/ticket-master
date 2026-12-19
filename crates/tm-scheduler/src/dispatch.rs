//! [`ExecutorDispatcher`]: turns a [`crate::plan::SchedulerAction::Lease`] into a real
//! executor doing real work, instead of leasing to a placeholder holder id and stopping
//! (`SPEC.md` §24, audit B-01/B-04).
//!
//! [`crate::driver::SchedulerLoop::apply_action`] calls [`ExecutorDispatcher::dispatch`]
//! synchronously and non-blockingly: it picks the executor, checks capabilities, acquires the
//! lease with the executor's *real* participant id, transitions the ticket to `Running`, and
//! then hands the actual run off to a background task on an injected
//! [`tokio::runtime::Handle`] — so a tick stays fast and deterministic (the events it returns
//! are exactly the ones the synchronous portion produced) while execution proceeds
//! independently, with a TTL heartbeat keeping the lease alive while it runs.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tm_core::executor::{validate_return_scope, ExecutorOutcome, ExecutorTask};
use tm_core::store::Store;
use tm_core::ticket::{FailureClass, TicketState, Trigger};
use tm_core::{ArtifactKind, EvidenceKind, Executor, Ticket};
use tm_events::Event;
use tm_types::{LeaseId, ParticipantId, Predicate, Role, TicketId};
use tokio::io::AsyncReadExt;

use crate::select::capabilities_satisfy;

/// Compiles the context pack for `ticket` into the rendered text an [`tm_core::ExecutorTask`]
/// carries. A narrow seam (mirrors `crate::select::ExecutorAvailability`'s pattern) so
/// `tm-scheduler` never depends on `tm-context`; the real implementation lives with whichever
/// caller already has a `tm_context`/`tm_codeintel` handle (`tm-cli`'s `Project`).
pub trait ContextPackSource: Send + Sync {
    /// Compile and render the context pack for `ticket`.
    fn compile(&self, ticket: &TicketId) -> tm_types::Result<String>;
}

/// Which concrete [`Executor`] serves which [`Role`], plus the dedicated human executor for
/// `human_required` tickets (bypassing role lookup entirely, matching
/// `crate::select::executor_matches`'s existing "human is always matchable" rule).
pub struct ExecutorRegistry {
    by_role: BTreeMap<Role, Arc<dyn Executor>>,
    human: Arc<dyn Executor>,
}

impl ExecutorRegistry {
    /// Build a registry with `human` as the dedicated human executor and no role executors yet.
    pub fn new(human: Arc<dyn Executor>) -> Self {
        ExecutorRegistry {
            by_role: BTreeMap::new(),
            human,
        }
    }

    /// Register `executor` to serve `role`. A later call for the same `role` replaces the
    /// earlier registration.
    pub fn register(&mut self, role: Role, executor: Arc<dyn Executor>) {
        self.by_role.insert(role, executor);
    }

    /// The executor that should serve `role`, if any is registered.
    pub fn for_role(&self, role: Role) -> Option<Arc<dyn Executor>> {
        self.by_role.get(&role).cloned()
    }

    /// The dedicated human executor.
    pub fn human(&self) -> Arc<dyn Executor> {
        self.human.clone()
    }
}

/// Why [`ExecutorDispatcher::dispatch`] could not hand a ticket to an executor.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    /// No executor is registered for the ticket's required role.
    #[error("no worker is set up for role {0}")]
    NoExecutorForRole(Role),
    /// A candidate executor's declared capabilities do not satisfy the ticket's requirements.
    #[error("no worker can handle this ticket: {0}")]
    CapabilityMismatch(#[from] crate::select::CapabilityMismatch),
    /// The underlying `tm-core` call failed.
    #[error(transparent)]
    Core(#[from] tm_types::TmError),
}

impl From<DispatchError> for tm_types::TmError {
    fn from(err: DispatchError) -> Self {
        match err {
            DispatchError::Core(e) => e,
            other => tm_types::TmError::AuthorityDenied(other.to_string()),
        }
    }
}

/// Routes leased tickets to real [`Executor`]s and drives them to a `Store::submit`/
/// `record_failure` outcome.
pub struct ExecutorDispatcher {
    store: Arc<Store>,
    handle: tokio::runtime::Handle,
    context: Arc<dyn ContextPackSource>,
    registry: ExecutorRegistry,
    repo_root: Option<PathBuf>,
    shutdown: tokio::sync::watch::Sender<bool>,
    in_flight: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl ExecutorDispatcher {
    /// Build a dispatcher over `store`, spawning background execution/heartbeat tasks onto
    /// `handle`. `repo_root`, when set, is where a turn that produces a real patch also gets a
    /// `git stash create`-style workspace snapshot captured (`crate::snapshot`,
    /// `docs/decisions/D-008-ticket-checkpoint-fork.md`); `None` disables snapshot capture
    /// entirely (e.g. a test harness with no real git working tree to snapshot).
    pub fn new(
        store: Arc<Store>,
        handle: tokio::runtime::Handle,
        context: Arc<dyn ContextPackSource>,
        registry: ExecutorRegistry,
        repo_root: Option<PathBuf>,
    ) -> Self {
        let (shutdown, _rx) = tokio::sync::watch::channel(false);
        ExecutorDispatcher {
            store,
            handle,
            context,
            registry,
            repo_root,
            shutdown,
            in_flight: Mutex::new(Vec::new()),
        }
    }

    /// Signal the dispatcher to stop accepting new dispatches and cancel all in-flight runs.
    ///
    /// Idempotent. Works whether or not any runs are currently tracked.
    pub fn begin_shutdown(&self) {
        self.shutdown.send_if_modified(|stopped| {
            if *stopped {
                false
            } else {
                *stopped = true;
                true
            }
        });
    }

    /// Wait until every tracked in-flight worker task spawned by this dispatcher has finished.
    ///
    /// Never holds the internal task-list mutex across an `.await` point, and is cancel-safe:
    /// if the returned future is dropped before completion (for instance when a shutdown grace
    /// deadline elapses), any still-unfinished handles are returned to `self.in_flight` so a
    /// subsequent [`Self::abort_and_settle`] or [`Self::abort_all`] can still abort them.
    pub async fn wait_until_drained(&self) {
        struct RestoreHandles<'a> {
            in_flight: &'a Mutex<Vec<tokio::task::JoinHandle<()>>>,
            current: Option<tokio::task::JoinHandle<()>>,
            pending: Vec<tokio::task::JoinHandle<()>>,
        }

        impl Drop for RestoreHandles<'_> {
            fn drop(&mut self) {
                if self.current.is_none() && self.pending.is_empty() {
                    return;
                }
                let mut guard = self.in_flight.lock();
                if let Some(handle) = self.current.take() {
                    if !handle.is_finished() {
                        guard.push(handle);
                    }
                }
                guard.extend(self.pending.drain(..).filter(|h| !h.is_finished()));
            }
        }

        let mut restore = RestoreHandles {
            in_flight: &self.in_flight,
            current: None,
            pending: Vec::new(),
        };

        loop {
            {
                let mut guard = self.in_flight.lock();
                guard.retain(|h| !h.is_finished());
                if guard.is_empty() {
                    break;
                }
                restore.pending = std::mem::take(&mut *guard);
            }
            while let Some(handle) = restore.pending.pop() {
                restore.current = Some(handle);
                if let Some(active) = restore.current.as_mut() {
                    let res = active.await;
                    restore.current = None;
                    if let Err(err) = res {
                        if !err.is_cancelled() {
                            tracing::warn!(error = %err, "in-flight worker task exited abnormally");
                        }
                    }
                }
            }
        }
    }

    /// Signal shutdown, abort every tracked in-flight worker task, and wait up to `settle_grace`
    /// for them to unwind and drop their owned resources (including child process groups).
    pub async fn abort_and_settle(&self, settle_grace: Duration) {
        self.begin_shutdown();
        let handles = {
            let mut guard = self.in_flight.lock();
            guard.retain(|h| !h.is_finished());
            for handle in guard.iter() {
                handle.abort();
            }
            std::mem::take(&mut *guard)
        };
        let _ = tokio::time::timeout(settle_grace, async {
            for handle in handles {
                let _ = handle.await;
            }
        })
        .await;
    }

    /// Synchronously signal shutdown and abort every tracked in-flight worker task without
    /// waiting for them to finish. Intended for `Drop` paths.
    pub fn abort_all(&self) {
        self.begin_shutdown();
        let mut guard = self.in_flight.lock();
        for handle in guard.drain(..) {
            handle.abort();
        }
    }

    /// Dispatch `ticket` (already known as `t`) to a real executor for `ttl_seconds`, as
    /// `actor`. Synchronous and non-blocking: it returns as soon as the lease is acquired and
    /// the ticket has moved `Leased -> Running`; the run itself proceeds on a background task.
    ///
    /// # Errors
    /// - [`DispatchError::NoExecutorForRole`] / [`DispatchError::CapabilityMismatch`] if no
    ///   registered executor can take the ticket at all (refuses rather than degrading quietly,
    ///   `SPEC.md` §24.2).
    /// - Whatever `Store::acquire_lease`/`Store::transition` returns for a state race.
    pub fn dispatch(
        &self,
        ticket: &TicketId,
        t: &Ticket,
        ttl_seconds: u32,
        actor: ParticipantId,
    ) -> tm_types::Result<Vec<Event>> {
        self.dispatch_inner(ticket, t, ttl_seconds, actor, None)
    }

    /// Like [`ExecutorDispatcher::dispatch`], but also returns a receiver that resolves once the
    /// spawned run — including [`report_outcome`]'s snapshot capture and patch-artifact storage,
    /// and the executor's own session teardown — has fully finished, not just once the ticket's
    /// own state visibly leaves `Leased`/`Running`. Those two moments differ for real: an
    /// executor that calls `Store::submit` mid-run (`tm-agent`'s `BuiltinExecutor` does, via its
    /// `ticket.submit` tool) can move the ticket to `Submitted` before `Executor::execute`
    /// itself returns, let alone before `report_outcome` runs afterward. `tm run <ticket>
    /// --worktree` needs this: removing the worktree the run executed inside as soon as the
    /// ticket *looks* finished would race `report_outcome` still reading it
    /// (`docs/decisions/D-012-run-worktree-isolation.md`). `dispatch` itself does not pay for an
    /// unused channel — this is opt-in.
    pub fn dispatch_with_completion(
        &self,
        ticket: &TicketId,
        t: &Ticket,
        ttl_seconds: u32,
        actor: ParticipantId,
    ) -> tm_types::Result<(Vec<Event>, tokio::sync::oneshot::Receiver<()>)> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let events = self.dispatch_inner(ticket, t, ttl_seconds, actor, Some(tx))?;
        Ok((events, rx))
    }

    fn dispatch_inner(
        &self,
        ticket: &TicketId,
        t: &Ticket,
        ttl_seconds: u32,
        actor: ParticipantId,
        completion: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> tm_types::Result<Vec<Event>> {
        if *self.shutdown.borrow() {
            return Err(tm_types::TmError::conflict("dispatcher is shutting down"));
        }

        let executor = if t.executor.human_required {
            self.registry.human()
        } else {
            self.registry
                .for_role(t.executor.role)
                .ok_or(DispatchError::NoExecutorForRole(t.executor.role))?
        };
        capabilities_satisfy(&t.executor, &executor.capabilities())
            .map_err(DispatchError::CapabilityMismatch)?;

        let holder = holder_for(&executor, ticket, t.executor.human_required)?;

        let lease_events = self.store.acquire_lease(
            ticket,
            holder.clone(),
            t.authority.clone(),
            t.resources.clone(),
            ttl_seconds,
            actor.clone(),
        )?;
        let lease_id = lease_events
            .iter()
            .find_map(|e| e.payload.as_ticket_leased().map(|p| p.lease.clone()))
            .ok_or_else(|| {
                tm_types::TmError::Invariant("acquire_lease did not emit ticket.leased".to_string())
            })?;

        let mut events = lease_events;
        events.extend(self.store.transition(ticket, Trigger::WorkStarted, actor)?);

        self.spawn_run(
            ticket.clone(),
            t.clone(),
            executor,
            holder,
            lease_id,
            ttl_seconds,
            completion,
        );

        Ok(events)
    }

    /// Hand the actual run to a background task: compile the pack, keep the lease's heartbeat
    /// alive while `executor.execute` runs, route the outcome to `Store::submit` /
    /// `Store::record_failure` when it returns, and — when `completion` is `Some` (see
    /// [`ExecutorDispatcher::dispatch_with_completion`]) — signal it only after all of that is
    /// done.
    #[allow(clippy::too_many_arguments)]
    fn spawn_run(
        &self,
        ticket: TicketId,
        t: Ticket,
        executor: Arc<dyn Executor>,
        holder: ParticipantId,
        lease_id: LeaseId,
        ttl_seconds: u32,
        completion: Option<tokio::sync::oneshot::Sender<()>>,
    ) {
        let store = self.store.clone();
        let context = self.context.clone();
        let repo_root = self.repo_root.clone();
        let shutdown_rx = self.shutdown.subscribe();
        let join_handle = self.handle.spawn(async move {
            run_and_report(
                store,
                context,
                ticket,
                t,
                executor,
                holder,
                lease_id,
                ttl_seconds,
                repo_root,
                shutdown_rx,
            )
            .await;
            if let Some(tx) = completion {
                // The receiver may already be gone (e.g. a caller that dropped it after its own
                // wait timed out); nothing to do about that, the run itself already finished.
                let _ = tx.send(());
            }
        });
        let mut guard = self.in_flight.lock();
        guard.retain(|h| !h.is_finished());
        guard.push(join_handle);
    }
}

/// Aborts an owned background [`tokio::task::JoinHandle`] if dropped before being explicitly
/// stopped and joined, so aborting a worker task never orphans its lease heartbeat task.
struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        AbortOnDrop(Some(handle))
    }

    async fn stop_and_join(mut self, stop_tx: tokio::sync::oneshot::Sender<()>) {
        let _ = stop_tx.send(());
        if let Some(handle) = self.0.as_mut() {
            let _ = handle.await;
            self.0 = None;
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Resolve only when [`ExecutorDispatcher::begin_shutdown`] explicitly sets the shutdown flag to
/// `true`.
///
/// If the dispatcher is dropped without calling `begin_shutdown` (for example, a one-shot
/// `SchedulerLoop::new(...).with_dispatcher(dispatcher).tick(...)` whose dispatched runs are
/// meant to complete in the background), `watch::Receiver::wait_for` returns `Err(RecvError)`
/// while the stored value remains `false`; pending forever in that case avoids spuriously
/// cancelling those runs.
async fn wait_for_shutdown(shutdown_rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    if shutdown_rx.wait_for(|&stopped| stopped).await.is_err() {
        if *shutdown_rx.borrow() {
            return;
        }
        std::future::pending::<()>().await;
    }
}

/// Release an in-flight worker's lease cleanly during cooperative shutdown, returning the ticket
/// from `Leased`/`Running` to `Ready` while tolerating benign races (e.g. if the worker submitted
/// or the lease expired concurrently).
fn release_lease_on_shutdown(
    store: &Store,
    ticket: &TicketId,
    lease_id: &LeaseId,
    holder: ParticipantId,
) {
    match store.release(lease_id, holder) {
        Ok(_) => {
            tracing::info!(%ticket, %lease_id, "released in-flight lease on shutdown");
        }
        Err(tm_types::TmError::NotFound { .. } | tm_types::TmError::InvalidTransition(_)) => {
            tracing::debug!(
                %ticket,
                %lease_id,
                "lease already released or ticket already transitioned on shutdown"
            );
        }
        Err(err) => {
            tracing::warn!(%ticket, %lease_id, error = %err, "failed to release lease on shutdown");
        }
    }
}

/// Real participant id for the executor that was actually chosen — never the deterministic
/// `agent:<role>/<ticket>` placeholder the pre-dispatch driver used, though the shape stays
/// deterministic per `P-09` (`docs/audit-2026-09-18-fable.md`): `agent:<executor id>/<ticket>`,
/// or `human:<ticket>` for the human executor.
fn holder_for(
    executor: &Arc<dyn Executor>,
    ticket: &TicketId,
    human_required: bool,
) -> tm_types::Result<ParticipantId> {
    if human_required {
        ParticipantId::new(format!("human:{ticket}"))
    } else {
        ParticipantId::new(format!("agent:{}/{ticket}", executor.id()))
    }
}

/// How often the heartbeat task refreshes the lease: a third of the TTL, floored at one second,
/// so a lease with any TTL still gets at least a couple of heartbeats before it could expire.
fn heartbeat_interval(ttl_seconds: u32) -> Duration {
    Duration::from_secs(u64::from(ttl_seconds / 3).max(1))
}

/// How often a running worker checks whether its ticket was cancelled, possibly by another
/// process. Much shorter than the heartbeat so `tm ticket cancel` stops the work promptly.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The read runs on the blocking pool, so a busy database cannot stall runtime threads. `None`
/// means the read failed.
async fn read_cancelled(store: &Arc<Store>, ticket: &TicketId) -> Option<bool> {
    let (store, id) = (Arc::clone(store), ticket.clone());
    match tokio::task::spawn_blocking(move || store.is_cancelled(&id)).await {
        Ok(Ok(cancelled)) => Some(cancelled),
        Ok(Err(error)) => {
            tracing::debug!(%ticket, %error, "could not check whether the ticket was cancelled");
            None
        }
        Err(error) => {
            tracing::debug!(%ticket, %error, "cancellation check did not finish");
            None
        }
    }
}

/// A single check, for callers that will look again or whose write is refused anyway.
///
/// An unreadable store counts as "not cancelled" (fail open) on purpose. Cancellation is enforced
/// by the store, not by this read: state changes, artifacts and evidence from a run are all
/// refused for a cancelled ticket inside the writing transaction. A missed read therefore only
/// delays stopping the worker until the next poll, whereas failing closed would throw away the
/// finished work of a ticket nobody cancelled whenever the database was briefly busy.
async fn ticket_cancelled(store: &Arc<Store>, ticket: &TicketId) -> bool {
    read_cancelled(store, ticket).await.unwrap_or(false)
}

/// How many times the check after a run is tried before giving up.
const FINAL_CHECK_ATTEMPTS: u32 = 5;

/// The check made once, after a run: it decides whether the outcome is discarded, so a
/// transient read failure is retried rather than taken as "not cancelled".
async fn cancelled_after_run(store: &Arc<Store>, ticket: &TicketId) -> bool {
    for _ in 0..FINAL_CHECK_ATTEMPTS {
        if let Some(cancelled) = read_cancelled(store, ticket).await {
            return cancelled;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tracing::warn!(%ticket, "could not check for cancellation; reporting the run, which the store refuses if the ticket was cancelled");
    false
}

/// Resolve once `ticket` has been cancelled.
async fn wait_for_cancel(store: &Arc<Store>, ticket: &TicketId) {
    while !ticket_cancelled(store, ticket).await {
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
    }
}

/// The background task body: compile the pack, run the executor while a heartbeat task keeps
/// the lease alive, then report the outcome (or release the lease cleanly if cancelled by
/// cooperative shutdown).
#[allow(clippy::too_many_arguments)]
async fn run_and_report(
    store: Arc<Store>,
    context: Arc<dyn ContextPackSource>,
    ticket: TicketId,
    t: Ticket,
    executor: Arc<dyn Executor>,
    holder: ParticipantId,
    lease_id: LeaseId,
    ttl_seconds: u32,
    repo_root: Option<PathBuf>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    if *shutdown_rx.borrow() {
        release_lease_on_shutdown(&store, &ticket, &lease_id, holder);
        return;
    }

    let harness_epoch = match store.harness_epochs() {
        Ok(epochs) => epochs.last().map_or(0, |epoch| epoch.epoch),
        Err(error) => {
            tracing::warn!(%ticket, error = %error, "could not read promoted harness epoch; using genesis epoch");
            0
        }
    };
    let pack = match context.compile(&ticket) {
        Ok(pack) => pack,
        Err(e) => {
            if *shutdown_rx.borrow() {
                release_lease_on_shutdown(&store, &ticket, &lease_id, holder);
                return;
            }
            if let Err(store_err) = store.record_failure(
                &ticket,
                FailureClass::Other,
                format!("couldn't put together context for this ticket: {e}"),
                holder,
            ) {
                tracing::warn!(%ticket, error = %store_err, "record_failure after pack compilation failure also failed");
            }
            return;
        }
    };

    if *shutdown_rx.borrow() {
        release_lease_on_shutdown(&store, &ticket, &lease_id, holder);
        return;
    }

    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (cancelled_tx, mut cancelled_rx) = tokio::sync::oneshot::channel::<()>();
    let heartbeat_task = AbortOnDrop::new({
        let store = store.clone();
        let holder = holder.clone();
        let lease_id = lease_id.clone();
        let ticket = ticket.clone();
        let interval = heartbeat_interval(ttl_seconds);
        tokio::spawn(async move {
            let mut beat = tokio::time::interval(interval);
            let mut poll = tokio::time::interval(CANCEL_POLL_INTERVAL);
            // An interval's first tick is immediate; `reset` puts it one period out.
            beat.reset();
            poll.reset();
            let mut beating = true;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    _ = poll.tick() => {
                        if ticket_cancelled(&store, &ticket).await {
                            let _ = cancelled_tx.send(());
                            break;
                        }
                    }
                    _ = beat.tick(), if beating => {
                        // Heartbeat the exact lease this run acquired, never one re-derived
                        // from a live view: if ours has ended, a lease now on this ticket
                        // belongs to another run.
                        match store.heartbeat(&lease_id, holder.clone()) {
                            Ok(_) => {}
                            // The lease is gone (expired, released or cancelled); nothing left
                            // to keep alive. The run goes on, so keep watching for a cancel.
                            Err(
                                tm_types::TmError::NotFound { .. }
                                | tm_types::TmError::LeaseExpired(_),
                            ) => beating = false,
                            // Anything else, such as a busy database, may pass: try again.
                            Err(error) => {
                                tracing::warn!(%ticket, %error, "lease heartbeat failed; will retry");
                            }
                        }
                    }
                }
            }
        })
    });

    let task = ExecutorTask {
        ticket: ticket.clone(),
        role: t.executor.role,
        objective: t.objective.clone(),
        context_pack: pack,
        authority: t.authority.clone(),
        budget: t.budget,
        harness_epoch,
        actor: holder.clone(),
        session: None,
    };

    let mut cancel_seen = false;
    let result = {
        let mut exec_fut = executor.execute(task);
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => None,
            // A closed channel only means the heartbeat task ended; only a sent value cancels.
            Ok(()) = &mut cancelled_rx => {
                cancel_seen = true;
                None
            }
            res = &mut exec_fut => Some(res),
        }
    };
    heartbeat_task.stop_and_join(stop_tx).await;

    // Cancelling already released the lease, and whatever the worker returned is discarded.
    // Cancellation is terminal, so once seen it is not read again: a failing read here must not
    // turn a stopped run back into one to report or release.
    if cancel_seen || cancelled_after_run(&store, &ticket).await {
        tracing::info!(%ticket, "ticket was cancelled; discarding the worker's run");
        return;
    }

    let Some(result) = result else {
        release_lease_on_shutdown(&store, &ticket, &lease_id, holder);
        return;
    };

    if matches!(
        report_outcome(
            &store,
            &ticket,
            &t,
            result,
            holder.clone(),
            repo_root.as_deref(),
            &mut shutdown_rx,
        )
        .await,
        OutcomeReport::CancelledOnShutdown
    ) {
        release_lease_on_shutdown(&store, &ticket, &lease_id, holder);
    }
}

/// Whether [`report_outcome`] completed normally or was interrupted by cooperative shutdown during
/// automatic verification.
enum OutcomeReport {
    Completed,
    CancelledOnShutdown,
}

/// Translate an [`Executor::execute`] result into `Store::submit`/`Store::record_failure`,
/// validating a produced diff against the ticket's write authority first (`SPEC.md` §24.3).
///
/// An executor that itself calls `Store::submit` mid-run (`tm-agent`'s `BuiltinExecutor` does,
/// via the `ticket.submit` tool) already left the ticket in `TicketState::Submitted` by the time
/// its `Ok` outcome comes back here; calling `Store::submit` again would fail the ticket's
/// `Running -> Submitted` transition (it is no longer `Running`). So on success this re-checks
/// the ticket's *current* state and only submits on the executor's behalf when it is still
/// `Running` (an executor that produces evidence/a patch without itself submitting, e.g. a
/// future external-harness adapter); when it is already `Submitted`, any extra evidence
/// (a `patch`, most likely) is attached rather than re-submitted.
///
/// When the turn produced a real patch and `repo_root` is set, this also captures a
/// `git stash create`-style workspace snapshot (`crate::snapshot::capture_workspace_snapshot`)
/// and records it as a [`ArtifactKind::WorkspaceSnapshot`] artifact tied to `ticket` — best
/// effort, never load-bearing for the submission itself (see that function's own doc comment for
/// why it cannot fail this path).
async fn report_outcome(
    store: &Arc<Store>,
    ticket: &TicketId,
    t: &Ticket,
    result: tm_types::Result<ExecutorOutcome>,
    holder: ParticipantId,
    repo_root: Option<&std::path::Path>,
    shutdown_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> OutcomeReport {
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(e) => {
            if let Err(store_err) =
                store.record_failure(ticket, FailureClass::ExecutorCrash, e.to_string(), holder)
            {
                tracing::warn!(%ticket, error = %store_err, "record_failure after executor error also failed");
            }
            return OutcomeReport::Completed;
        }
    };

    let Some(failure) = outcome.failure else {
        let mut evidence = outcome.evidence.clone();
        if let Some(diff) = &outcome.patch {
            if let Err(violation) = validate_return_scope(diff, &t.authority.repository.write) {
                if let Err(store_err) = store.record_failure(
                    ticket,
                    FailureClass::AuthorityDenied,
                    format!("the change touched files outside what this ticket is allowed to write: {violation}"),
                    holder,
                ) {
                    tracing::warn!(%ticket, error = %store_err, "record_failure after return-scope violation also failed");
                }
                return OutcomeReport::Completed;
            }
            match store.store_artifact(
                ArtifactKind::Patch,
                "text/x-diff".to_string(),
                diff.clone().into_bytes(),
                serde_json::json!({}),
                Some(ticket.clone()),
                holder.clone(),
            ) {
                Ok(events) => {
                    if let Some(id) = events
                        .iter()
                        .find_map(|e| e.payload.as_artifact_created().map(|p| p.artifact.clone()))
                    {
                        evidence.push(id);
                    }
                    if let Some(root) = repo_root {
                        if let Some(snapshot) = crate::snapshot::capture_workspace_snapshot(root) {
                            let meta = serde_json::json!({
                                "git_ref": snapshot.git_ref,
                                "base_head": snapshot.base_head,
                            });
                            if let Err(e) = store.store_artifact(
                                ArtifactKind::WorkspaceSnapshot,
                                "application/x-git-stash-sha".to_string(),
                                snapshot.sha.clone().into_bytes(),
                                meta,
                                Some(ticket.clone()),
                                holder.clone(),
                            ) {
                                tracing::warn!(%ticket, error = %e, "failed to record workspace snapshot artifact (best-effort, not fatal)");
                            }
                        }
                    }
                }
                Err(e) => {
                    if ticket_cancelled(store, ticket).await {
                        return OutcomeReport::Completed;
                    }
                    if let Err(store_err) = store.record_failure(
                        ticket,
                        FailureClass::Other,
                        format!("couldn't save the patch as evidence: {e}"),
                        holder,
                    ) {
                        tracing::warn!(%ticket, error = %store_err, "record_failure after patch-storage failure also failed");
                    }
                    return OutcomeReport::Completed;
                }
            }
        }

        if evidence.is_empty() {
            if let Err(store_err) = store.record_failure(
                ticket,
                FailureClass::Other,
                "the worker said it finished but left no evidence (patch, summary, etc.)"
                    .to_string(),
                holder,
            ) {
                tracing::warn!(%ticket, error = %store_err, "record_failure for evidence-less success also failed");
            }
            return OutcomeReport::Completed;
        }

        let current_state = store
            .view()
            .ok()
            .and_then(|v| v.tickets.get(ticket).map(|t| t.state));
        if current_state == Some(TicketState::Running) {
            if let Err(store_err) = store.submit(ticket, outcome.summary.clone(), evidence, holder)
            {
                tracing::warn!(%ticket, error = %store_err, "submit after successful execution failed");
            }
        } else {
            // The executor already submitted (e.g. via the `ticket.submit` tool); attach any
            // extra evidence this outcome carried instead of re-submitting.
            for artifact in evidence {
                if let Err(store_err) = store.attach_executor_evidence_if_missing(
                    ticket,
                    &artifact,
                    outcome.summary.clone(),
                    holder.clone(),
                ) {
                    tracing::warn!(%ticket, error = %store_err, "attach_evidence for already-submitted ticket failed");
                }
            }
        }

        // Either branch above may have left the ticket `Submitted` (the common case, since
        // `tm-agent`'s `BuiltinExecutor` submits mid-run via its own `ticket.submit` tool and
        // takes the `else` arm here, not the `store.submit` one). Run the ticket's own automatic
        // verification commands now, still as part of this same report, rather than leaving
        // "did the check ever run" to a separate poller.
        let post_state = store
            .view()
            .ok()
            .and_then(|v| v.tickets.get(ticket).map(|t| t.state));
        if post_state == Some(TicketState::Submitted)
            && matches!(
                run_automatic_verification(store, ticket, t, repo_root, shutdown_rx).await,
                VerificationOutcome::Cancelled
            )
        {
            return OutcomeReport::CancelledOnShutdown;
        }
        return OutcomeReport::Completed;
    };

    if let Err(store_err) = store.record_failure(ticket, failure.class, failure.detail, holder) {
        tracing::warn!(%ticket, error = %store_err, "record_failure for a classified executor failure also failed");
    }
    OutcomeReport::Completed
}

/// The argv of every [`Predicate::CommandSucceeds`] leaf named anywhere in `t.success`
/// (including nested under `AllOf`/`AnyOf`/`Not` — [`Predicate::walk`] finds them regardless of
/// nesting). This is the "first slice" of `u1-automatic-verification-step`: `Predicate::TestsPass`
/// and the other machine-checkable leaves, and a project-wide `harness.toml` `verify_command`,
/// are later work (see that task's own note in `docs/tasks/TASKS.md`).
fn verification_commands(t: &Ticket) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    for p in &t.success {
        p.walk(&mut |leaf| {
            if let Predicate::CommandSucceeds { command } = leaf {
                commands.push(command.clone());
            }
        });
    }
    commands
}

/// Environment variables a verification command may inherit. Everything else (provider API
/// keys, tokens, cloud credentials) is cleared, as in `tm-templates`' verifier.
const VERIFICATION_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "LC_ALL",
    "TERM",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "TZ",
];

/// Send `SIGKILL` to an owned Unix process group headed by `pid` (spawned with
/// `Command::process_group(0)`). Must be called strictly before reaping the direct child so the
/// OS cannot have recycled `pid` or its process group ID.
#[cfg(unix)]
fn signal_owned_process_group_kill(pid: u32) {
    // pid 0 and 1 would make `-PID` mean "my own group" or "every process I may signal".
    if pid <= 1 {
        return;
    }
    let target = format!("-{pid}");
    // `--` is load-bearing so `kill` never parses `-PID` as an option flag.
    let result = std::process::Command::new("kill")
        .args(["-s", "KILL", "--", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let status = match result {
        Ok(status) => Ok(status),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::process::Command::new("/bin/kill")
                .args(["-s", "KILL", "--", &target])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
        }
        Err(err) => Err(err),
    };
    if let Err(err) = status {
        tracing::warn!(pid, error = %err, "failed to invoke kill for verification process group");
    }
}

/// RAII wrapper around a spawned verification [`tokio::process::Child`] in its own Unix process
/// group (`process_group(0)`).
struct OwnedProcessGroupChild {
    child: tokio::process::Child,
}

impl OwnedProcessGroupChild {
    fn new(child: tokio::process::Child) -> Self {
        OwnedProcessGroupChild { child }
    }

    async fn kill(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            signal_owned_process_group_kill(pid);
        }
        let _ = self.child.kill().await;
    }
}

impl Drop for OwnedProcessGroupChild {
    fn drop(&mut self) {
        if let Some(pid) = self.child.id() {
            #[cfg(unix)]
            signal_owned_process_group_kill(pid);
            #[cfg(not(unix))]
            let _ = pid;
            let _ = self.child.start_kill();
            let _ = self.child.try_wait();
        }
    }
}

/// A tokio command for `program args` in `root` with a cleared environment plus
/// [`VERIFICATION_ENV_ALLOWLIST`], isolated in its own Unix process group and killed on drop.
fn verification_command(
    program: &str,
    args: &[String],
    root: &std::path::Path,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .current_dir(root)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    for key in VERIFICATION_ENV_ALLOWLIST {
        if let Ok(value) = std::env::var(key) {
            cmd.env(key, value);
        }
    }
    cmd
}

enum CommandRunOutcome {
    Completed(std::io::Result<std::process::Output>),
    Cancelled,
}

async fn run_verification_command(
    program: &str,
    args: &[String],
    root: &std::path::Path,
    shutdown_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> CommandRunOutcome {
    if *shutdown_rx.borrow() {
        return CommandRunOutcome::Cancelled;
    }
    let mut cmd = verification_command(program, args, root);
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return CommandRunOutcome::Completed(Err(err)),
    };
    let mut guard = OwnedProcessGroupChild::new(child);
    let stdout = guard.child.stdout.take();
    let stderr = guard.child.stderr.take();

    let read_stdout = async move {
        let mut buf = Vec::new();
        if let Some(mut out) = stdout {
            let _ = out.read_to_end(&mut buf).await;
        }
        buf
    };
    let read_stderr = async move {
        let mut buf = Vec::new();
        if let Some(mut err) = stderr {
            let _ = err.read_to_end(&mut buf).await;
        }
        buf
    };

    let wait_outcome = {
        let wait_all = async {
            // Drain stdout and stderr concurrently BEFORE reaping `guard.child`: if the direct
            // child exits while a grandchild still holds stdout/stderr open, leaving the direct
            // child unreaped keeps its PID/PGID pinned by the OS so `guard.kill()` on shutdown
            // can still kill the entire process group safely without PID-reuse risk.
            let (stdout_bytes, stderr_bytes) = tokio::join!(read_stdout, read_stderr);
            let status = guard.child.wait().await;
            status.map(|status| std::process::Output {
                status,
                stdout: stdout_bytes,
                stderr: stderr_bytes,
            })
        };
        tokio::select! {
            biased;
            _ = wait_for_shutdown(shutdown_rx) => None,
            output = wait_all => Some(output),
        }
    };

    match wait_outcome {
        Some(output) => CommandRunOutcome::Completed(output),
        None => {
            guard.kill().await;
            CommandRunOutcome::Cancelled
        }
    }
}

enum VerificationOutcome {
    Completed,
    Cancelled,
}

/// After a submit leaves `ticket` in `Submitted`, run every command
/// [`verification_commands`] finds in `t.success`, directly (never through a shell), in
/// `repo_root`, as [`ParticipantId::system`] (`SPEC.md` §721-724's "verification separation" —
/// this is deterministic machinery, not a worker certifying its own work). A pass is recorded as
/// [`EvidenceKind::CommandOutput`] evidence and moves a passing ticket through `Verifying` into
/// `Auditing`; a failure is routed through
/// [`Store::fail_automatic_verification`], which sends the ticket back through the same
/// `Submitted -> Verifying -> Recovery -> retry` path a human's `tm ticket reject` uses.
///
/// Does nothing (past a `tracing::debug!`) when `t.success` names no `CommandSucceeds` predicate,
/// or when `repo_root` is `None` — there is no checked-out workspace to run a command in (e.g. a
/// test harness with no real git working tree).
///
/// Until separate verification tickets exist, deterministic system machinery records the
/// verification against the work ticket itself. The subsequent human audit remains distinct from
/// the worker that submitted it.
async fn run_automatic_verification(
    store: &Arc<Store>,
    ticket: &TicketId,
    t: &Ticket,
    repo_root: Option<&std::path::Path>,
    shutdown_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> VerificationOutcome {
    let commands = verification_commands(t);
    if commands.is_empty() {
        return VerificationOutcome::Completed;
    }
    let Some(root) = repo_root else {
        tracing::debug!(
            %ticket,
            "ticket names automatic verification commands but no repo root is configured; skipping"
        );
        return VerificationOutcome::Completed;
    };

    let mut all_passed = true;
    let mut transcript = String::new();
    for command in &commands {
        let Some((program, args)) = command.split_first() else {
            continue;
        };
        let rendered = command.join(" ");
        // The same shell-authority check every other shell-out goes through: a ticket whose
        // authority doesn't permit this command (or has shell disabled) cannot get it run by
        // smuggling it into a success predicate.
        if !t.authority.shell.permits(command) {
            all_passed = false;
            transcript.push_str(&format!(
                "$ {rendered}\nnot run: this ticket's shell authority does not permit this command\n"
            ));
            continue;
        }
        // Dropping the command future on cancel uses the same teardown as dropping the run.
        let run = tokio::select! {
            biased;
            () = wait_for_cancel(store, ticket) => return VerificationOutcome::Completed,
            run = run_verification_command(program, args, root, shutdown_rx) => run,
        };
        match run {
            CommandRunOutcome::Cancelled => {
                tracing::info!(
                    %ticket,
                    command = %rendered,
                    "cancelled automatic verification command on shutdown"
                );
                return VerificationOutcome::Cancelled;
            }
            CommandRunOutcome::Completed(Ok(output)) => {
                all_passed &= output.status.success();
                transcript.push_str(&format!(
                    "$ {rendered}\nexit code: {}\n{}{}\n",
                    output.status.code().unwrap_or(-1),
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                ));
            }
            CommandRunOutcome::Completed(Err(e)) => {
                all_passed = false;
                transcript.push_str(&format!("$ {rendered}\ncould not run this check: {e}\n"));
            }
        }
    }

    if ticket_cancelled(store, ticket).await {
        return VerificationOutcome::Completed;
    }

    let artifact_id = match store.store_artifact(
        ArtifactKind::CommandOutput,
        "text/plain".to_string(),
        transcript.clone().into_bytes(),
        serde_json::json!({ "commands": commands, "passed": all_passed }),
        Some(ticket.clone()),
        ParticipantId::system(),
    ) {
        Ok(events) => events
            .iter()
            .find_map(|e| e.payload.as_artifact_created().map(|p| p.artifact.clone())),
        Err(_) if ticket_cancelled(store, ticket).await => {
            return VerificationOutcome::Completed;
        }
        Err(e) => {
            tracing::warn!(%ticket, error = %e, "couldn't store automatic verification output as an artifact");
            None
        }
    };

    if let Some(id) = &artifact_id {
        if let Err(e) = store.attach_evidence(
            ticket,
            EvidenceKind::CommandOutput,
            id,
            format!(
                "checks {}: {}",
                if all_passed { "passed" } else { "failed" },
                commands
                    .iter()
                    .map(|c| c.join(" "))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            ParticipantId::system(),
        ) {
            if ticket_cancelled(store, ticket).await {
                return VerificationOutcome::Completed;
            }
            tracing::warn!(%ticket, error = %e, "couldn't attach automatic verification evidence");
        }
    }

    if all_passed {
        if let Err(e) = store.transition(
            ticket,
            tm_core::Trigger::VerificationStarted,
            ParticipantId::system(),
        ) {
            tracing::warn!(%ticket, error = %e, "couldn't start automatic verification");
            return VerificationOutcome::Completed;
        }
        if let Err(e) = store.verify(ticket, ticket, true, None, ParticipantId::system()) {
            tracing::warn!(%ticket, error = %e, "couldn't record automatic verification pass");
        }
        return VerificationOutcome::Completed;
    }

    let tail: String = transcript
        .chars()
        .rev()
        .take(800)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let first_command = commands.first().map(|c| c.join(" ")).unwrap_or_default();
    let reason = format!("The check `{first_command}` failed:\n{tail}");
    if let Err(e) = store.fail_automatic_verification(ticket, reason) {
        tracing::warn!(%ticket, error = %e, "couldn't send the ticket back to retry after a failed automatic verification");
    }
    VerificationOutcome::Completed
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::TempDir;
    use tm_core::ticket::{ExecutorRequirements, RetryPolicy, TicketKind, TicketState};
    use tm_types::{Authority, Budget, Clock, CounterIds, FixedClock, Spend, Tolerance};

    fn executor_reqs() -> ExecutorRequirements {
        ExecutorRequirements {
            role: Role::CoderFast,
            human_required: false,
            min_capability: Tolerance::Any,
        }
    }

    fn retry_policy() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 3,
            base_delay_seconds: 1,
            backoff_multiplier: 2.0,
            max_delay_seconds: 60,
        }
    }

    fn open_store(clock: Arc<dyn Clock>) -> (TempDir, Arc<Store>) {
        let dir = TempDir::new().expect("tempdir");
        let ids: Arc<dyn tm_types::IdSource> = Arc::new(CounterIds::new());
        let store = Store::open_with(dir.path(), clock, ids).expect("open store");
        (dir, Arc::new(store))
    }

    /// A ready `Work` ticket naming `success` as its verification commands.
    fn create_ready_ticket_with_success(store: &Store, success: Vec<Predicate>) -> TicketId {
        let events = store
            .create_ticket(
                TicketKind::Work,
                "do the thing, then verify it".into(),
                None,
                None,
                Authority::root(),
                vec![],
                executor_reqs(),
                vec![],
                success,
                tm_core::ticket::VerificationPolicy::Single,
                Budget::unlimited(),
                retry_policy(),
                0,
                ParticipantId::system(),
            )
            .expect("create_ticket should succeed");
        let ticket = TicketId::new(events[0].subject.as_str()).expect("ticket id");
        store
            .activate(&ticket, ParticipantId::system())
            .expect("activate should succeed");
        ticket
    }

    /// An [`Executor`] double that always reports success, citing one evidence artifact it
    /// stores itself first — mirroring what a real worker's `ticket.submit` evidence looks like.
    /// When `submits_mid_run` is `false` (the default via [`SucceedingExecutor::new`]),
    /// `report_outcome` reaches its `store.submit` path, the case a future external-harness
    /// adapter would hit. When `true`, `execute` itself calls `Store::submit` first — mirroring
    /// `tm-agent`'s `BuiltinExecutor`, which submits mid-run via its own `ticket.submit` tool —
    /// so `report_outcome` takes its `else` (already-submitted) branch instead, the path nearly
    /// every real run actually takes.
    struct SucceedingExecutor {
        id: String,
        store: Arc<Store>,
        submits_mid_run: bool,
        patch: Option<&'static str>,
    }

    impl SucceedingExecutor {
        fn new(id: &str, store: Arc<Store>) -> Arc<Self> {
            Arc::new(SucceedingExecutor {
                id: id.to_string(),
                store,
                submits_mid_run: false,
                patch: None,
            })
        }

        fn new_submitting_mid_run(id: &str, store: Arc<Store>) -> Arc<Self> {
            Arc::new(SucceedingExecutor {
                id: id.to_string(),
                store,
                submits_mid_run: true,
                patch: None,
            })
        }
    }

    #[async_trait::async_trait]
    impl Executor for SucceedingExecutor {
        fn id(&self) -> &str {
            &self.id
        }

        fn capabilities(&self) -> tm_core::ExecutorCapabilities {
            tm_core::ExecutorCapabilities {
                streaming: false,
                tool_use: true,
                patch_output: false,
                interactive: false,
                accepts_context_pack: true,
                sandboxed: true,
                max_context_tokens: None,
                cost_class: tm_core::CostClass::Cheap,
            }
        }

        async fn execute(&self, task: ExecutorTask) -> tm_types::Result<ExecutorOutcome> {
            let events = self
                .store
                .store_artifact(
                    ArtifactKind::Report,
                    "text/plain".to_string(),
                    b"work done".to_vec(),
                    serde_json::json!({}),
                    Some(task.ticket.clone()),
                    ParticipantId::system(),
                )
                .expect("store_artifact should succeed");
            let artifact = events
                .iter()
                .find_map(|e| e.payload.as_artifact_created().map(|p| p.artifact.clone()))
                .expect("artifact_created event");
            if self.submits_mid_run {
                self.store
                    .submit(
                        &task.ticket,
                        "done (submitted mid-run)".to_string(),
                        vec![artifact.clone()],
                        task.actor.clone(),
                    )
                    .expect("mid-run submit should succeed");
            }
            Ok(ExecutorOutcome {
                ticket: task.ticket.clone(),
                summary: "done".to_string(),
                evidence: vec![artifact],
                patch: self.patch.map(str::to_owned),
                usage: Spend::default(),
                decisions: vec![],
                failure: None,
            })
        }

        async fn cancel(&self, _handle: &tm_core::ExecutionHandle) -> tm_types::Result<()> {
            Ok(())
        }
    }

    /// Always compiles to the same fixed pack text; these tests do not care about pack content.
    struct FixedContextPack;

    impl ContextPackSource for FixedContextPack {
        fn compile(&self, _ticket: &TicketId) -> tm_types::Result<String> {
            Ok("<compiled pack>".to_string())
        }
    }

    /// Lease and dispatch `ticket` to `executor`, and wait for `report_outcome` — including
    /// automatic verification — to fully finish, using
    /// [`ExecutorDispatcher::dispatch_with_completion`] rather than a fixed sleep.
    async fn dispatch_and_wait(
        store: Arc<Store>,
        ticket: &TicketId,
        repo_root: Option<PathBuf>,
        executor: Arc<SucceedingExecutor>,
    ) {
        let mut registry = ExecutorRegistry::new(executor.clone());
        registry.register(Role::CoderFast, executor.clone());
        let dispatcher = ExecutorDispatcher::new(
            store.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(FixedContextPack),
            registry,
            repo_root,
        );
        let t = store
            .view()
            .expect("view")
            .tickets
            .get(ticket)
            .expect("ticket exists")
            .clone();
        let (_events, rx) = dispatcher
            .dispatch_with_completion(ticket, &t, 60, ParticipantId::system())
            .expect("dispatch should succeed");
        tokio::time::timeout(std::time::Duration::from_secs(5), rx)
            .await
            .expect("the run should finish within the timeout")
            .expect("the completion channel should not be dropped");
    }

    #[tokio::test]
    async fn a_passing_verification_command_moves_the_ticket_to_auditing_and_accept_works() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (dir, store) = open_store(clock);
        let ticket = create_ready_ticket_with_success(
            &store,
            vec![Predicate::CommandSucceeds {
                command: vec!["true".to_string()],
            }],
        );

        let executor = SucceedingExecutor::new_submitting_mid_run("verifying-exec", store.clone());
        dispatch_and_wait(
            store.clone(),
            &ticket,
            Some(dir.path().to_path_buf()),
            executor,
        )
        .await;

        let view = store.view().expect("view");
        let t = view.tickets.get(&ticket).expect("ticket exists");
        assert_eq!(
            t.state,
            TicketState::Auditing,
            "a passing automatic check must move the ticket through verification"
        );
        let verification_artifact = view
            .artifacts
            .values()
            .find(|a| a.kind == ArtifactKind::CommandOutput)
            .expect("automatic verification must have stored a CommandOutput artifact");
        assert_eq!(
            verification_artifact.meta.get("passed"),
            Some(&serde_json::Value::Bool(true)),
            "the artifact's meta should record that the check passed: {:?}",
            verification_artifact.meta
        );
        drop(view);

        let human = ParticipantId::new("human:tester").expect("valid participant");
        store
            .accept(&ticket, None, human)
            .expect("tm ticket accept must still work from Auditing after a passing check");
        let view = store.view().expect("view");
        assert_eq!(
            view.tickets.get(&ticket).expect("ticket exists").state,
            TicketState::Closed
        );
    }

    #[tokio::test]
    async fn a_failing_verification_command_rejects_the_ticket_back_onto_the_retry_path() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (dir, store) = open_store(clock);
        let ticket = create_ready_ticket_with_success(
            &store,
            vec![Predicate::CommandSucceeds {
                command: vec!["false".to_string()],
            }],
        );

        let executor = SucceedingExecutor::new_submitting_mid_run("verifying-exec", store.clone());
        dispatch_and_wait(
            store.clone(),
            &ticket,
            Some(dir.path().to_path_buf()),
            executor,
        )
        .await;

        let view = store.view().expect("view");
        let t = view.tickets.get(&ticket).expect("ticket exists");
        assert_eq!(
            t.state,
            TicketState::Ready,
            "a failing automatic check must send the ticket back onto the retry path, as system; got {:?}",
            t.state
        );
        assert_eq!(t.attempts, 1);
        let last_failure = t.failures.last().expect("a failure record was appended");
        assert_eq!(last_failure.class, FailureClass::VerificationFailed);
        assert!(
            last_failure.detail.contains("The check `false` failed"),
            "the failure detail should name the failing command and carry its output: {}",
            last_failure.detail
        );
        let verification_artifact = view
            .artifacts
            .values()
            .find(|a| a.kind == ArtifactKind::CommandOutput)
            .expect(
                "automatic verification must have stored a CommandOutput artifact even on failure",
            );
        assert_eq!(
            verification_artifact.meta.get("passed"),
            Some(&serde_json::Value::Bool(false))
        );
    }

    #[tokio::test]
    async fn no_success_predicates_leaves_verification_untouched() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (dir, store) = open_store(clock);
        let ticket = create_ready_ticket_with_success(&store, vec![]);

        let executor = SucceedingExecutor::new("non-verifying-exec", store.clone());
        dispatch_and_wait(
            store.clone(),
            &ticket,
            Some(dir.path().to_path_buf()),
            executor,
        )
        .await;

        let view = store.view().expect("view");
        let t = view.tickets.get(&ticket).expect("ticket exists");
        assert_eq!(
            t.state,
            TicketState::Submitted,
            "a ticket naming no CommandSucceeds predicate should submit exactly as before"
        );
    }

    #[tokio::test]
    async fn post_submit_outcome_preserves_existing_evidence_and_attaches_the_patch() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (_dir, store) = open_store(clock);
        let ticket = create_ready_ticket_with_success(&store, vec![]);
        let executor = Arc::new(SucceedingExecutor {
            id: "report-exec".to_string(),
            store: store.clone(),
            submits_mid_run: true,
            patch: Some(concat!(
                "diff --git a/fixture.txt b/fixture.txt\n",
                "--- a/fixture.txt\n",
                "+++ b/fixture.txt\n",
                "@@ -1 +1 @@\n",
                "-before\n",
                "+after\n",
            )),
        });
        dispatch_and_wait(store.clone(), &ticket, None, executor).await;

        let view = store.view().expect("view");
        let evidence: Vec<_> = view
            .evidence
            .iter()
            .filter(|item| item.ticket == ticket)
            .collect();
        assert_eq!(evidence.len(), 2);
        let report = evidence
            .iter()
            .find(|item| view.artifacts[&item.artifact].kind == ArtifactKind::Report)
            .expect("report evidence");
        assert_eq!(report.kind, EvidenceKind::Review);
        assert_eq!(report.summary, "submission evidence");
        let patch = evidence
            .iter()
            .find(|item| view.artifacts[&item.artifact].kind == ArtifactKind::Patch)
            .expect("patch evidence");
        assert_eq!(patch.kind, EvidenceKind::Diff);

        let events = store
            .events_for_subject(&ticket.clone().into())
            .expect("ticket events");
        for item in [report, patch] {
            let count = events
                .iter()
                .filter_map(|event| event.payload.as_ticket_updated())
                .filter(|update| {
                    update.fields["evidence_attached"]["artifact"].as_str()
                        == Some(item.artifact.as_str())
                })
                .count();
            assert_eq!(count, 1, "attachments for {}", item.artifact);
        }
    }

    fn create_ticket_with_authority(
        store: &Store,
        authority: Authority,
        success: Vec<Predicate>,
    ) -> TicketId {
        let events = store
            .create_ticket(
                TicketKind::Work,
                "verify".into(),
                None,
                None,
                authority,
                vec![],
                executor_reqs(),
                vec![],
                success,
                tm_core::ticket::VerificationPolicy::Single,
                Budget::unlimited(),
                retry_policy(),
                0,
                ParticipantId::system(),
            )
            .expect("create_ticket");
        let ticket = TicketId::new(events[0].subject.as_str()).expect("ticket id");
        store
            .activate(&ticket, ParticipantId::system())
            .expect("activate");
        ticket
    }

    #[tokio::test]
    async fn a_success_command_the_ticket_may_not_run_is_not_executed() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (dir, store) = open_store(clock);
        let marker = dir.path().join("pwned");
        // Shell authority disabled (Authority::none()), yet the predicate asks for a command.
        let ticket = create_ticket_with_authority(
            &store,
            Authority::none(),
            vec![Predicate::CommandSucceeds {
                command: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!("touch {}", marker.display()),
                ],
            }],
        );
        let executor = SucceedingExecutor::new_submitting_mid_run("verifying-exec", store.clone());
        dispatch_and_wait(
            store.clone(),
            &ticket,
            Some(dir.path().to_path_buf()),
            executor,
        )
        .await;
        assert!(
            !marker.exists(),
            "an unauthorized predicate command must not run"
        );
        let view = store.view().expect("view");
        let artifact = view
            .artifacts
            .values()
            .find(|a| a.kind == ArtifactKind::CommandOutput)
            .expect("denial is recorded as evidence");
        assert_eq!(
            artifact.meta.get("passed"),
            Some(&serde_json::Value::Bool(false))
        );
    }

    #[tokio::test]
    async fn success_commands_do_not_inherit_secret_env() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (dir, store) = open_store(clock);
        std::env::set_var("TM_TEST_SECRET_TOKEN", "hunter2");
        // Exits 0 only when the secret is NOT visible.
        let ticket = create_ready_ticket_with_success(
            &store,
            vec![Predicate::CommandSucceeds {
                command: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "test -z \"$TM_TEST_SECRET_TOKEN\"".to_string(),
                ],
            }],
        );
        let executor = SucceedingExecutor::new_submitting_mid_run("verifying-exec", store.clone());
        dispatch_and_wait(
            store.clone(),
            &ticket,
            Some(dir.path().to_path_buf()),
            executor,
        )
        .await;
        let view = store.view().expect("view");
        assert_eq!(
            view.tickets.get(&ticket).expect("ticket").state,
            TicketState::Auditing,
            "the secret leaked into the verification command's environment"
        );
    }

    struct BlockingExecutor {
        entered: Arc<tokio::sync::Notify>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl Executor for BlockingExecutor {
        fn id(&self) -> &str {
            "blocking-exec"
        }

        fn capabilities(&self) -> tm_core::ExecutorCapabilities {
            tm_core::ExecutorCapabilities {
                streaming: false,
                tool_use: true,
                patch_output: false,
                interactive: false,
                accepts_context_pack: true,
                sandboxed: true,
                max_context_tokens: None,
                cost_class: tm_core::CostClass::Cheap,
            }
        }

        async fn execute(&self, _task: ExecutorTask) -> tm_types::Result<ExecutorOutcome> {
            struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
            impl Drop for DropFlag {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let _flag = DropFlag(Arc::clone(&self.dropped));
            self.entered.notify_one();
            std::future::pending::<tm_types::Result<ExecutorOutcome>>().await
        }

        async fn cancel(&self, _handle: &tm_core::ExecutionHandle) -> tm_types::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn shutdown_cancels_in_flight_executor_releases_lease_and_rejects_new_dispatches() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (_dir, store) = open_store(clock);
        let t1 = create_ready_ticket_with_success(&store, vec![]);
        let t2 = create_ready_ticket_with_success(&store, vec![]);

        let entered = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exec = Arc::new(BlockingExecutor {
            entered: Arc::clone(&entered),
            dropped: Arc::clone(&dropped),
        });
        let mut registry = ExecutorRegistry::new(exec.clone());
        registry.register(Role::CoderFast, exec);
        let dispatcher = ExecutorDispatcher::new(
            store.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(FixedContextPack),
            registry,
            None,
        );

        let ticket1 = store.view().expect("view").tickets[&t1].clone();
        dispatcher
            .dispatch(&t1, &ticket1, 60, ParticipantId::system())
            .expect("dispatch t1");

        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("blocking executor should enter execute");
        {
            let view = store.view().expect("view");
            assert_eq!(view.tickets[&t1].state, TicketState::Running);
            assert_eq!(view.leases.len(), 1);
        }

        dispatcher.begin_shutdown();

        let ticket2 = store.view().expect("view").tickets[&t2].clone();
        let rejected = dispatcher
            .dispatch(&t2, &ticket2, 60, ParticipantId::system())
            .expect_err("dispatch must reject once shutting down");
        assert!(
            matches!(rejected, tm_types::TmError::Conflict(_)),
            "expected Conflict when shutting down, got {rejected:?}"
        );

        tokio::time::timeout(Duration::from_secs(2), dispatcher.wait_until_drained())
            .await
            .expect("dispatcher should drain cleanly once shutdown begins");

        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "in-flight executor future should be dropped on shutdown"
        );
        let view = store.view().expect("view");
        assert_eq!(
            view.tickets[&t1].state,
            TicketState::Ready,
            "cancelled worker's ticket should return to Ready"
        );
        assert!(
            view.leases.is_empty(),
            "cancelled worker's lease should be released cleanly: {:?}",
            view.leases
        );
        assert_eq!(view.tickets[&t2].state, TicketState::Ready);
    }

    #[tokio::test]
    async fn cancelling_a_ticket_stops_its_running_executor() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (dir, store) = open_store(clock);
        let t1 = create_ready_ticket_with_success(&store, vec![]);

        let entered = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exec = Arc::new(BlockingExecutor {
            entered: Arc::clone(&entered),
            dropped: Arc::clone(&dropped),
        });
        let mut registry = ExecutorRegistry::new(exec.clone());
        registry.register(Role::CoderFast, exec);
        let dispatcher = ExecutorDispatcher::new(
            store.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(FixedContextPack),
            registry,
            None,
        );
        let ticket1 = store.view().expect("view").tickets[&t1].clone();
        let (_events, done) = dispatcher
            .dispatch_with_completion(&t1, &ticket1, 3600, ParticipantId::system())
            .expect("dispatch t1");
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("blocking executor should enter execute");

        // A second handle on the same project, as `tm ticket cancel` in another process has.
        let other = Store::open(dir.path()).expect("open second handle");
        let human = ParticipantId::new("human:alice").expect("participant");
        other.cancel(&t1, None, human).expect("cancel");

        tokio::time::timeout(Duration::from_secs(10), done)
            .await
            .expect("the run should end well before the lease's first heartbeat")
            .expect("completion signal");
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
        let view = store.view().expect("view");
        assert_eq!(view.tickets[&t1].state, TicketState::Cancelled);
        assert!(view.leases.is_empty());
        assert!(view.tickets[&t1].failures.is_empty());
        assert!(view.artifacts.is_empty());
    }

    #[tokio::test]
    async fn cancel_still_reaches_a_run_whose_heartbeat_has_failed() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (_dir, store) = open_store(clock);
        let t1 = create_ready_ticket_with_success(&store, vec![]);

        let entered = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exec = Arc::new(BlockingExecutor {
            entered: Arc::clone(&entered),
            dropped: Arc::clone(&dropped),
        });
        let mut registry = ExecutorRegistry::new(exec.clone());
        registry.register(Role::CoderFast, exec);
        let dispatcher = ExecutorDispatcher::new(
            store.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(FixedContextPack),
            registry,
            None,
        );
        let ticket1 = store.view().expect("view").tickets[&t1].clone();
        // A one-second TTL, so the first heartbeat happens within the test.
        let (events, done) = dispatcher
            .dispatch_with_completion(&t1, &ticket1, 1, ParticipantId::system())
            .expect("dispatch t1");
        let lease = events
            .iter()
            .find_map(|e| e.payload.as_ticket_leased().map(|p| p.lease.clone()))
            .expect("ticket.leased");
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("blocking executor should enter execute");

        // Ending the lease makes every later heartbeat fail while the executor keeps running.
        store
            .release(&lease, ParticipantId::system())
            .expect("release");
        // Well past the first heartbeat, with room for a loaded runner.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let human = ParticipantId::new("human:alice").expect("participant");
        store.cancel(&t1, None, human).expect("cancel");

        tokio::time::timeout(Duration::from_secs(20), done)
            .await
            .expect("the cancel should still stop the run")
            .expect("completion signal");
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cancelling_a_ticket_stops_its_verification_command() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (dir, store) = open_store(clock);
        let marker = dir.path().join("started");
        let ticket = create_ready_ticket_with_success(
            &store,
            vec![Predicate::CommandSucceeds {
                command: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    format!("touch '{}'; exec sleep 60", marker.display()),
                ],
            }],
        );
        let executor =
            SucceedingExecutor::new_submitting_mid_run("verify-ticket-cancel", store.clone());
        let mut registry = ExecutorRegistry::new(executor.clone());
        registry.register(Role::CoderFast, executor);
        let dispatcher = ExecutorDispatcher::new(
            store.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(FixedContextPack),
            registry,
            Some(dir.path().to_path_buf()),
        );
        let t = store.view().expect("view").tickets[&ticket].clone();
        let (_events, done) = dispatcher
            .dispatch_with_completion(&ticket, &t, 60, ParticipantId::system())
            .expect("dispatch");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("verification command should start");

        let human = ParticipantId::new("human:alice").expect("participant");
        store.cancel(&ticket, None, human).expect("cancel");

        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .expect("cancel should end the verification command")
            .expect("completion signal");
        let view = store.view().expect("view");
        assert_eq!(view.tickets[&ticket].state, TicketState::Cancelled);
        assert!(view.tickets[&ticket].failures.is_empty());
    }

    #[tokio::test]
    async fn shutdown_with_zero_in_flight_tasks_still_rejects_new_dispatches() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (_dir, store) = open_store(clock);
        let t1 = create_ready_ticket_with_success(&store, vec![]);

        let exec = SucceedingExecutor::new("idle-exec", store.clone());
        let mut registry = ExecutorRegistry::new(exec.clone());
        registry.register(Role::CoderFast, exec);
        let dispatcher = ExecutorDispatcher::new(
            store.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(FixedContextPack),
            registry,
            None,
        );

        dispatcher.begin_shutdown();
        let ticket1 = store.view().expect("view").tickets[&t1].clone();
        let err = dispatcher
            .dispatch(&t1, &ticket1, 60, ParticipantId::system())
            .expect_err("dispatch after idle shutdown must fail");
        assert!(matches!(err, tm_types::TmError::Conflict(_)));
    }

    #[tokio::test]
    async fn dropping_dispatcher_without_begin_shutdown_does_not_cancel_dispatched_run() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (_dir, store) = open_store(clock);
        let t1 = create_ready_ticket_with_success(&store, vec![]);

        let exec = SucceedingExecutor::new("detached-exec", store.clone());
        let mut registry = ExecutorRegistry::new(exec.clone());
        registry.register(Role::CoderFast, exec);
        let dispatcher = ExecutorDispatcher::new(
            store.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(FixedContextPack),
            registry,
            None,
        );
        let ticket1 = store.view().expect("view").tickets[&t1].clone();
        let (_events, rx) = dispatcher
            .dispatch_with_completion(&t1, &ticket1, 60, ParticipantId::system())
            .expect("dispatch");
        drop(dispatcher);

        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("dispatched run should complete after dispatcher drop without begin_shutdown")
            .expect("completion channel resolved");
        let view = store.view().expect("view");
        assert_eq!(view.tickets[&t1].state, TicketState::Submitted);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_cancels_running_verification_command_and_kills_process_group() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (dir, store) = open_store(clock);
        let marker = dir.path().join("verify-pids.txt");
        let tmp_marker = dir.path().join("verify-pids.tmp");
        let script = format!(
            "sleep 60 </dev/null >/dev/null 2>&1 & gpid=$!; printf '%s %s\\n' \"$$\" \"$gpid\" > '{}'; mv '{}' '{}'; wait \"$gpid\"",
            tmp_marker.display(),
            tmp_marker.display(),
            marker.display()
        );
        let ticket = create_ready_ticket_with_success(
            &store,
            vec![Predicate::CommandSucceeds {
                command: vec!["/bin/sh".to_string(), "-c".to_string(), script],
            }],
        );

        let executor =
            SucceedingExecutor::new_submitting_mid_run("verify-cancel-exec", store.clone());
        let mut registry = ExecutorRegistry::new(executor.clone());
        registry.register(Role::CoderFast, executor);
        let dispatcher = ExecutorDispatcher::new(
            store.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(FixedContextPack),
            registry,
            Some(dir.path().to_path_buf()),
        );
        let t = store.view().expect("view").tickets[&ticket].clone();
        dispatcher
            .dispatch(&ticket, &t, 60, ParticipantId::system())
            .expect("dispatch");

        let (child_pid, grand_pid) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(raw) = std::fs::read_to_string(&marker) {
                    let mut parts = raw.split_whitespace();
                    if let (Some(c), Some(g)) = (
                        parts.next().and_then(|s| s.parse::<u32>().ok()),
                        parts.next().and_then(|s| s.parse::<u32>().ok()),
                    ) {
                        break (c, g);
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("verification command should spawn and write pids");

        let pid_alive = |pid: u32| -> bool {
            pid > 1
                && std::process::Command::new("kill")
                    .args(["-0", "--", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
        };
        struct PidCleanup(Vec<u32>);
        impl Drop for PidCleanup {
            fn drop(&mut self) {
                for &pid in &self.0 {
                    if pid > 1 {
                        let _ = std::process::Command::new("kill")
                            .args(["-s", "KILL", "--", &pid.to_string()])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                }
            }
        }
        let _cleanup = PidCleanup(vec![child_pid, grand_pid]);
        assert!(pid_alive(child_pid));
        assert!(pid_alive(grand_pid));

        dispatcher.begin_shutdown();
        tokio::time::timeout(Duration::from_secs(3), dispatcher.wait_until_drained())
            .await
            .expect("dispatcher should cancel verification command and drain");

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if !pid_alive(child_pid) && !pid_alive(grand_pid) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("verification child and grandchild must both be dead");

        let view = store.view().expect("view");
        let after = &view.tickets[&ticket];
        assert_eq!(
            after.state,
            TicketState::Submitted,
            "shutdown-cancelled verification must not record a bogus failure"
        );
        assert!(after.failures.is_empty());
    }

    #[tokio::test]
    async fn abort_on_drop_stop_and_join_aborts_task_if_cancelled_mid_await() {
        let dropped = Arc::new(tokio::sync::Notify::new());
        let dropped_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entered = Arc::new(tokio::sync::Notify::new());

        struct NotifyDrop {
            notify: Arc<tokio::sync::Notify>,
            flag: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Drop for NotifyDrop {
            fn drop(&mut self) {
                self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
                self.notify.notify_one();
            }
        }

        let task_entered = Arc::clone(&entered);
        let task_dropped = Arc::clone(&dropped);
        let task_flag = Arc::clone(&dropped_flag);
        let handle = tokio::spawn(async move {
            let _guard = NotifyDrop {
                notify: task_dropped,
                flag: task_flag,
            };
            task_entered.notify_one();
            std::future::pending::<()>().await;
        });

        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("owned task should start");

        let guard = AbortOnDrop::new(handle);
        let (stop_tx, _stop_rx) = tokio::sync::oneshot::channel::<()>();
        let timed_out =
            tokio::time::timeout(Duration::from_millis(30), guard.stop_and_join(stop_tx))
                .await
                .is_err();
        assert!(timed_out, "stop_and_join should time out while task hangs");

        if !dropped_flag.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::timeout(Duration::from_secs(2), dropped.notified())
                .await
                .expect("cancelling stop_and_join mid-await must abort the owned task on drop");
        }
        assert!(dropped_flag.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_kills_verification_grandchild_holding_stdout_after_direct_child_exits() {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
        let (dir, store) = open_store(clock);
        let marker = dir.path().join("verify-zombie-pids.txt");
        let tmp_marker = dir.path().join("verify-zombie-pids.tmp");
        // Grandchild deliberately inherits stdout/stderr (no redirection) while the direct shell
        // exits immediately, leaving stdout open until the grandchild dies.
        let script = format!(
            "sleep 60 & gpid=$!; printf '%s %s\\n' \"$$\" \"$gpid\" > '{}'; mv '{}' '{}'; exit 0",
            tmp_marker.display(),
            tmp_marker.display(),
            marker.display()
        );
        let ticket = create_ready_ticket_with_success(
            &store,
            vec![Predicate::CommandSucceeds {
                command: vec!["/bin/sh".to_string(), "-c".to_string(), script],
            }],
        );

        let executor =
            SucceedingExecutor::new_submitting_mid_run("verify-zombie-exec", store.clone());
        let mut registry = ExecutorRegistry::new(executor.clone());
        registry.register(Role::CoderFast, executor);
        let dispatcher = ExecutorDispatcher::new(
            store.clone(),
            tokio::runtime::Handle::current(),
            Arc::new(FixedContextPack),
            registry,
            Some(dir.path().to_path_buf()),
        );
        let t = store.view().expect("view").tickets[&ticket].clone();
        dispatcher
            .dispatch(&ticket, &t, 60, ParticipantId::system())
            .expect("dispatch");

        let (child_pid, grand_pid) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(raw) = std::fs::read_to_string(&marker) {
                    let mut parts = raw.split_whitespace();
                    if let (Some(c), Some(g)) = (
                        parts.next().and_then(|s| s.parse::<u32>().ok()),
                        parts.next().and_then(|s| s.parse::<u32>().ok()),
                    ) {
                        break (c, g);
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("verification command should spawn and write pids");

        let pid_alive = |pid: u32| -> bool {
            pid > 1
                && std::process::Command::new("kill")
                    .args(["-0", "--", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
        };
        struct PidCleanup(Vec<u32>);
        impl Drop for PidCleanup {
            fn drop(&mut self) {
                for &pid in &self.0 {
                    if pid > 1 {
                        let _ = std::process::Command::new("kill")
                            .args(["-s", "KILL", "--", &pid.to_string()])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                }
            }
        }
        let _cleanup = PidCleanup(vec![child_pid, grand_pid]);
        assert!(pid_alive(grand_pid));

        // Give the direct shell a moment to exit and become an unreaped zombie while the
        // grandchild holds stdout open.
        tokio::time::sleep(Duration::from_millis(50)).await;

        dispatcher.begin_shutdown();
        tokio::time::timeout(Duration::from_secs(3), dispatcher.wait_until_drained())
            .await
            .expect("dispatcher should cancel verification grandchild and drain");

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if !pid_alive(child_pid) && !pid_alive(grand_pid) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("verification zombie leader and stdout-holding grandchild must both be dead");

        let view = store.view().expect("view");
        let after = &view.tickets[&ticket];
        assert_eq!(after.state, TicketState::Submitted);
        assert!(after.failures.is_empty());
    }
}
