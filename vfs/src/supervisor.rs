//! Starts a server on its first call: one shared connect attempt that every caller waits on,
//! replaced when the connection closes, stopped after a configured idle time, and stopped
//! cleanly at shutdown.

use std::fmt;
use std::ops::{Add, Deref};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures::FutureExt;
use futures::future::BoxFuture;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

/// The connected thing a supervisor keeps alive.
pub(crate) trait Link: Send + Sync + 'static {
    fn is_closed(&self) -> bool;
    fn stop(&self) -> BoxFuture<'_, Result<(), String>>;

    /// Called once after a start installs this link. The lease keeps the link in use for as
    /// long as the work it starts holds it.
    fn ready(self: &Arc<Self>, lease: Lease<Self>)
    where
        Self: Sized,
    {
        drop(lease);
    }

    /// What a running link adds to its `status` row.
    fn note(&self) -> Option<String> {
        None
    }

    /// A notice about the mount that still applies after an idle stop.
    fn cold_note(&self) -> Option<&'static str> {
        None
    }

    /// Why the link must not be stopped for being idle, if it must not.
    fn idle_hold(&self) -> Option<String> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Stopped,
    Starting,
    Running,
    Stopping,
}

pub(crate) struct Snapshot {
    pub(crate) phase: Phase,
    pub(crate) since: SystemTime,
    pub(crate) failure: Option<String>,
    pub(crate) note: Option<String>,
    /// When the next background retry of a failed server is due.
    pub(crate) retry: Option<SystemTime>,
    /// What kept the last idle check from stopping a running server.
    pub(crate) hold: Option<String>,
}

/// Why a start failed: `detail` is what the status shows, `message` replaces the generic
/// "server not running" text for a cause the caller can act on.
#[derive(Clone)]
pub(crate) struct StartFailure {
    detail: String,
    message: Option<String>,
}

impl StartFailure {
    pub(crate) fn new(detail: String) -> Self {
        Self {
            detail,
            message: None,
        }
    }

    pub(crate) fn with_message(mut self, message: String) -> Self {
        self.message = Some(message);
        self
    }
}

#[derive(Debug)]
pub(crate) struct NotRunning {
    message: String,
}

impl NotRunning {
    fn new(detail: impl fmt::Display) -> Self {
        Self {
            message: format!("server not running: {detail}"),
        }
    }

    fn failed(failure: StartFailure) -> Self {
        match failure.message {
            Some(message) => Self { message },
            None => Self::new(failure.detail),
        }
    }
}

impl fmt::Display for NotRunning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NotRunning {}

/// One start attempt: every caller that arrives while it runs waits on it, and it stores its
/// outcome exactly once.
struct Attempt<L: Link> {
    outcome: Mutex<Option<Result<Arc<L>, StartFailure>>>,
    done: Notify,
    cancel: CancellationToken,
}

impl<L: Link> Attempt<L> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            outcome: Mutex::new(None),
            done: Notify::new(),
            cancel: CancellationToken::new(),
        })
    }

    fn outcome(&self) -> Option<Result<Arc<L>, StartFailure>> {
        self.outcome.lock().unwrap().clone()
    }

    fn store(&self, outcome: Result<Arc<L>, StartFailure>) {
        *self.outcome.lock().unwrap() = Some(outcome);
        self.done.notify_waiters();
    }

    // The outcome is stored before the notify and a waiter enables its registration before it
    // checks, so a finished attempt can never be missed.
    async fn result(&self) -> Result<Arc<L>, StartFailure> {
        let notified = self.done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(outcome) = self.outcome() {
            return outcome;
        }
        notified.await;
        self.outcome()
            .expect("the outcome is stored before the notify")
    }
}

/// The leases of one connection: how many are held, how many of those only wait behind the
/// calls, how many have been released, when the last one was, and whether the connection has
/// been replaced.
#[derive(Clone, Copy)]
pub(crate) struct Activity {
    pub(crate) held: usize,
    pub(crate) behind: usize,
    pub(crate) released: u64,
    pub(crate) idle_since: Instant,
    pub(crate) retired: bool,
}

/// A connection's own count of leases. A replacement connection starts a new one, so nothing
/// an earlier connection did counts for it.
struct Generation {
    leases: watch::Sender<Activity>,
    idle: Option<Arc<Idle>>,
}

impl Generation {
    fn new(idle: Option<Arc<Idle>>) -> Arc<Self> {
        Arc::new(Self {
            leases: watch::Sender::new(Activity {
                held: 0,
                behind: 0,
                released: 0,
                idle_since: Instant::now(),
                retired: false,
            }),
            idle,
        })
    }

    fn hold(&self) {
        self.leases.send_modify(|activity| activity.held += 1);
    }

    fn release(&self) {
        self.leases.send_modify(|activity| {
            activity.held -= 1;
            activity.released += 1;
            activity.idle_since = Instant::now();
        });
        self.wake();
    }

    fn retire(&self) {
        self.leases.send_modify(|activity| activity.retired = true);
    }

    fn wake(&self) {
        if let Some(idle) = &self.idle {
            idle.changed.notify_one();
        }
    }
}

/// Counts a lease as waiting behind the calls while it lives, so the idle stop is not held up
/// by work that has not begun.
struct Behind<'a>(&'a Generation);

impl<'a> Behind<'a> {
    fn new(generation: &'a Generation) -> Self {
        generation
            .leases
            .send_modify(|activity| activity.behind += 1);
        generation.wake();
        Self(generation)
    }
}

impl Drop for Behind<'_> {
    fn drop(&mut self) {
        self.0.leases.send_modify(|activity| activity.behind -= 1);
    }
}

struct State<L: Link> {
    phase: Phase,
    since: SystemTime,
    failure: Option<String>,
    retry: Option<SystemTime>,
    link: Option<Arc<L>>,
    attempt: Option<Arc<Attempt<L>>>,
    shutdown: Option<watch::Receiver<Option<Result<(), String>>>>,
    generation: Arc<Generation>,
    // When an idle check last found the link held, which counts as use.
    held_at: Instant,
    hold: Option<String>,
    cold_note: Option<&'static str>,
    // Set while the reaper stops an idle link; holds how the stop ended once it has.
    stopping: Option<watch::Receiver<Option<Result<(), String>>>>,
}

#[derive(PartialEq)]
enum Acquire<S, L, A> {
    Shutdown,
    Wait(S),
    Reuse(L),
    Join(A),
    Start(A),
}

// Publish the attempt under the same lock that decides which caller starts it.
fn acquire<S: Clone, L: Clone, A: Clone>(
    shutdown: bool,
    stopping: Option<&S>,
    link: &mut Option<L>,
    attempt: &mut Option<A>,
    is_closed: impl FnOnce(&L) -> bool,
    new_attempt: impl FnOnce() -> A,
) -> Acquire<S, L, A> {
    if shutdown {
        return Acquire::Shutdown;
    }
    if let Some(stopping) = stopping {
        return Acquire::Wait(stopping.clone());
    }
    if let Some(current) = link {
        if !is_closed(current) {
            return Acquire::Reuse(current.clone());
        }
        *link = None;
    }
    if let Some(pending) = attempt {
        return Acquire::Join(pending.clone());
    }
    let pending = new_attempt();
    *attempt = Some(pending.clone());
    Acquire::Start(pending)
}

#[derive(PartialEq)]
enum IdleCheck<T, H> {
    Busy,
    Until(T),
    Held(H),
    Expired,
}

fn check_idle<T: Ord + Add<Duration, Output = T>, H>(
    held: usize,
    behind: usize,
    idle_since: T,
    held_at: T,
    timeout: Duration,
    now: impl FnOnce() -> T,
    hold: impl FnOnce() -> Option<H>,
) -> IdleCheck<T, H> {
    if held > behind {
        return IdleCheck::Busy;
    }
    let deadline = idle_since.max(held_at) + timeout;
    if now() < deadline {
        return IdleCheck::Until(deadline);
    }
    match hold() {
        Some(reason) => IdleCheck::Held(reason),
        None => IdleCheck::Expired,
    }
}

/// What the reaper does next, as decided under the state lock.
enum Step<L> {
    Wait,
    Until(Instant),
    Held(Instant),
    Stop(Arc<L>, watch::Sender<Option<Result<(), String>>>),
}

impl<L: Link> State<L> {
    fn lease(&mut self, link: Arc<L>) -> Lease<L> {
        self.generation.hold();
        self.hold = None;
        Lease {
            link,
            generation: Arc::clone(&self.generation),
        }
    }

    /// Makes `link` the running connection, on a count of its own that retires the last one.
    fn connected(&mut self, link: Arc<L>, idle: Option<Arc<Idle>>) {
        self.generation.retire();
        self.generation = Generation::new(idle);
        self.held_at = Instant::now();
        self.hold = None;
        self.cold_note = None;
        self.link = Some(link);
        self.phase = Phase::Running;
        self.since = SystemTime::now();
        self.failure = None;
        self.retry = None;
    }

    fn reap_step(&mut self, idle: Duration) -> Step<L> {
        let Some(link) = self
            .link
            .clone()
            .filter(|link| self.phase == Phase::Running && !link.is_closed())
        else {
            return Step::Wait;
        };
        let activity = *self.generation.leases.borrow();
        match check_idle(
            activity.held,
            activity.behind,
            activity.idle_since,
            self.held_at,
            idle,
            Instant::now,
            || link.idle_hold(),
        ) {
            IdleCheck::Busy => return Step::Wait,
            IdleCheck::Until(deadline) => return Step::Until(deadline),
            IdleCheck::Held(reason) => {
                self.hold = Some(reason);
                self.held_at = Instant::now();
                return Step::Held(self.held_at + idle);
            }
            IdleCheck::Expired => {}
        }
        let (finished, stopping) = watch::channel(None);
        self.link = None;
        self.hold = None;
        self.stopping = Some(stopping);
        self.phase = Phase::Stopping;
        self.since = SystemTime::now();
        Step::Stop(link, finished)
    }
}

/// The idle stop of one supervisor: how long a server may sit unused, and how the lease
/// side tells the reaper that something changed.
struct Idle {
    timeout: Duration,
    changed: Notify,
    #[cfg(test)]
    decided: Notify,
}

pub(crate) struct Supervisor<L: Link> {
    connect: Arc<dyn Fn() -> BoxFuture<'static, Result<Arc<L>, StartFailure>> + Send + Sync>,
    state: Arc<Mutex<State<L>>>,
    idle: Option<Arc<Idle>>,
    // Ends the reaper task when the supervisor is dropped.
    _reaper: Option<DropGuard>,
}

impl<L: Link> Supervisor<L> {
    /// The connect future must release partially initialized resources when dropped. With an
    /// `idle` time, a link that has no lease for that long is stopped and the next lease starts
    /// a new one.
    pub(crate) fn new(
        connect: Arc<dyn Fn() -> BoxFuture<'static, Result<Arc<L>, StartFailure>> + Send + Sync>,
        initial: Result<Option<Arc<L>>, String>,
        idle: Option<Duration>,
    ) -> Arc<Self> {
        let (link, failure) = match initial {
            Ok(link) => (link, None),
            Err(detail) => (None, Some(detail)),
        };
        let phase = if link.is_some() {
            Phase::Running
        } else {
            Phase::Stopped
        };
        let idle = idle.map(|timeout| {
            Arc::new(Idle {
                timeout,
                changed: Notify::new(),
                #[cfg(test)]
                decided: Notify::new(),
            })
        });
        let state = Arc::new(Mutex::new(State {
            phase,
            since: SystemTime::now(),
            failure,
            retry: None,
            link,
            attempt: None,
            shutdown: None,
            generation: Generation::new(idle.clone()),
            held_at: Instant::now(),
            hold: None,
            cold_note: None,
            stopping: None,
        }));
        let reaper = idle.as_ref().map(|idle| {
            let stop = CancellationToken::new();
            let (state, idle, cancelled) = (Arc::clone(&state), Arc::clone(idle), stop.clone());
            tokio::spawn(async move {
                tokio::select! {
                    () = cancelled.cancelled() => {}
                    () = Self::reap(state, idle) => {}
                }
            });
            stop.drop_guard()
        });
        Arc::new(Self {
            connect,
            state,
            idle,
            _reaper: reaper,
        })
    }

    fn wake(&self) {
        if let Some(idle) = &self.idle {
            idle.changed.notify_one();
        }
    }

    /// Resolves after the reaper next holds a link or finishes stopping one.
    #[cfg(test)]
    pub(crate) async fn decided(&self) {
        let idle = self.idle.as_ref().expect("a supervisor with an idle time");
        idle.decided.notified().await;
    }

    // Observe the same lease generation as release_unused. A lease that finished
    // before the subscription counts too.
    pub(crate) async fn wait_for_claim(&self, discovered: &Arc<L>) {
        let mut leases = {
            let state = self.state.lock().unwrap();
            if !state
                .link
                .as_ref()
                .is_some_and(|link| Arc::ptr_eq(link, discovered))
            {
                return;
            }
            state.generation.leases.subscribe()
        };
        // A retired or dropped generation has no link left to hand off.
        let _ = leases
            .wait_for(|a| a.held != 0 || a.released != 0 || a.retired)
            .await;
    }

    /// Stop the discovery link only if no caller has claimed it during publication.
    pub(crate) async fn release_unused(&self, discovered: &Arc<L>) {
        let step = {
            let mut state = self.state.lock().unwrap();
            let activity = *state.generation.leases.borrow();
            if state.shutdown.is_some()
                || activity.held != 0
                || activity.released != 0
                || !state
                    .link
                    .as_ref()
                    .is_some_and(|link| Arc::ptr_eq(link, discovered))
            {
                return;
            }
            state.reap_step(Duration::ZERO)
        };
        if let Step::Stop(link, finished) = step {
            Self::finish_stop(&self.state, link, finished).await;
        }
    }

    async fn finish_stop(
        self_state: &Mutex<State<L>>,
        link: Arc<L>,
        finished: watch::Sender<Option<Result<(), String>>>,
    ) {
        let stopped = link.stop().await;
        let cold_note = link.cold_note();
        if let Err(error) = &stopped {
            crate::report(format_args!("stopping an idle server: {error}"));
        }
        {
            let mut state = self_state.lock().unwrap();
            state.stopping = None;
            if state.shutdown.is_none() {
                state.phase = Phase::Stopped;
                state.since = SystemTime::now();
                state.failure = stopped.clone().err();
                state.cold_note = cold_note;
            }
        }
        finished.send_replace(Some(stopped));
    }

    async fn reap(state: Arc<Mutex<State<L>>>, idle: Arc<Idle>) {
        loop {
            let notified = idle.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let step = {
                let mut state = state.lock().unwrap();
                if state.shutdown.is_some() {
                    return;
                }
                state.reap_step(idle.timeout)
            };
            let deadline = match step {
                Step::Wait => None,
                Step::Until(deadline) => Some(deadline),
                Step::Held(deadline) => {
                    #[cfg(test)]
                    idle.decided.notify_one();
                    Some(deadline)
                }
                Step::Stop(link, finished) => {
                    Self::finish_stop(&state, link, finished).await;
                    #[cfg(test)]
                    idle.decided.notify_one();
                    continue;
                }
            };
            match deadline {
                // The deadline moves when a lease is released, so each wake-up decides again.
                Some(deadline) => {
                    tokio::select! {
                        () = tokio::time::sleep_until(deadline) => {}
                        () = &mut notified => {}
                    }
                }
                None => notified.await,
            }
        }
    }

    /// A lease on the running link, starting one if there is none. Dropping the lease releases
    /// it.
    pub(crate) async fn lease(self: &Arc<Self>) -> Result<Lease<L>, NotRunning> {
        let attempt = loop {
            let mut stopping = {
                let mut guard = self.state.lock().unwrap();
                let state = &mut *guard;
                match acquire(
                    state.shutdown.is_some(),
                    state.stopping.as_ref(),
                    &mut state.link,
                    &mut state.attempt,
                    |link| link.is_closed(),
                    Attempt::new,
                ) {
                    Acquire::Shutdown => return Err(NotRunning::new("shutting down")),
                    Acquire::Wait(stopping) => stopping,
                    Acquire::Reuse(link) => return Ok(state.lease(link)),
                    Acquire::Join(attempt) => break attempt,
                    Acquire::Start(attempt) => {
                        state.phase = Phase::Starting;
                        state.since = SystemTime::now();
                        Self::spawn_start(Arc::clone(self), Arc::clone(&attempt));
                        break attempt;
                    }
                }
            };
            // The sender goes away only with the supervisor, which no waiter outlives; either
            // way the state is read again.
            let _ = stopping.wait_for(Option::is_some).await;
        };
        let link = match attempt.result().await {
            Ok(link) => link,
            Err(failure) => return Err(NotRunning::failed(failure)),
        };
        // The attempt's link is held only while this same lock section still finds it running.
        let mut state = self.state.lock().unwrap();
        if state.shutdown.is_some() {
            return Err(NotRunning::new("shutting down"));
        }
        let held = state
            .link
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &link) && !current.is_closed());
        if !held {
            return Err(NotRunning {
                message: "connection no longer available".to_string(),
            });
        }
        Ok(state.lease(link))
    }

    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.state.lock().unwrap().generation.leases.borrow().held
    }

    #[cfg(test)]
    pub(crate) fn link(&self) -> Option<Arc<L>> {
        self.state.lock().unwrap().link.clone()
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        let mut state = self.state.lock().unwrap();
        let closed = state.phase == Phase::Running
            && state.link.as_ref().is_some_and(|link| link.is_closed());
        if closed {
            state.phase = Phase::Stopped;
            state.since = SystemTime::now();
            state.failure = Some("connection closed".to_string());
        }
        Snapshot {
            phase: state.phase,
            since: state.since,
            failure: state.failure.clone(),
            note: match state.phase {
                Phase::Running => state.link.as_ref().and_then(|link| link.note()),
                Phase::Stopped if state.failure.is_none() => state.cold_note.map(str::to_owned),
                _ => None,
            },
            retry: state.retry,
            hold: state.hold.clone().filter(|_| state.phase == Phase::Running),
        }
    }

    /// Records when the next retry of a failed server is due.
    pub(crate) fn schedule_retry(&self, at: SystemTime) {
        self.state.lock().unwrap().retry = Some(at);
    }

    /// Marks a discovery retry as running. False once shutdown has begun.
    pub(crate) fn begin_retry(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.shutdown.is_some() {
            return false;
        }
        state.phase = Phase::Starting;
        state.since = SystemTime::now();
        state.retry = None;
        true
    }

    /// Returns a server whose retry failed to the failed state with the new reason.
    pub(crate) fn retry_failed(&self, detail: String) {
        let mut state = self.state.lock().unwrap();
        if state.shutdown.is_some() {
            return;
        }
        state.phase = Phase::Stopped;
        state.since = SystemTime::now();
        state.failure = Some(detail);
    }

    /// Takes the link a successful retry connected. Once shutdown has begun the link comes back
    /// for the caller to stop.
    pub(crate) fn adopt(&self, link: Arc<L>) -> Result<(), Arc<L>> {
        let mut state = self.state.lock().unwrap();
        if state.shutdown.is_some() {
            return Err(link);
        }
        state.connected(link, self.idle.clone());
        drop(state);
        self.wake();
        Ok(())
    }

    /// Cancels a pending connect and waits for link cleanup, returning how the stop ended. Later
    /// leases fail with "shutting down".
    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        let mut completion = {
            let mut state = self.state.lock().unwrap();
            if let Some(completion) = &state.shutdown {
                completion.clone()
            } else {
                let (finished, completion) = watch::channel::<Option<Result<(), String>>>(None);
                state.shutdown = Some(completion.clone());
                state.phase = Phase::Stopping;
                state.since = SystemTime::now();
                let attempt = state.attempt.clone();
                if let Some(attempt) = &attempt {
                    attempt.cancel.cancel();
                }
                let idle_stop = state.stopping.clone();
                self.wake();
                let shared_state = Arc::clone(&self.state);
                tokio::spawn(async move {
                    if let Some(attempt) = attempt {
                        // The start task installs a link that connected late before it stores
                        // its outcome, so the stop below covers it.
                        let _ = attempt.result().await;
                    }
                    // The reaper owns the link it took, so shutdown waits for that stop and
                    // reports how it ended.
                    let idle_stopped = match idle_stop {
                        // The sender lives in the reaper task, which ends only with the
                        // supervisor, so a closed channel here has no stop result to report.
                        Some(mut idle_stop) => idle_stop
                            .wait_for(Option::is_some)
                            .await
                            .ok()
                            .and_then(|stopped| stopped.clone()),
                        None => None,
                    };
                    let link = shared_state.lock().unwrap().link.take();
                    let stopped = match link {
                        Some(link) => link.stop().await,
                        None => idle_stopped.unwrap_or(Ok(())),
                    };
                    let mut state = shared_state.lock().unwrap();
                    state.phase = Phase::Stopped;
                    state.since = SystemTime::now();
                    finished.send_replace(Some(stopped));
                });
                completion
            }
        };
        let finished = completion
            .wait_for(Option::is_some)
            .await
            .expect("the shutdown task marks completion before dropping its sender");
        finished
            .clone()
            .expect("wait_for returns only a stored stop result")
    }

    // The attempt runs in a spawned task so that dropping a waiting caller cannot cancel it.
    fn spawn_start(this: Arc<Self>, attempt: Arc<Attempt<L>>) {
        let connect = Arc::clone(&this.connect);
        tokio::spawn(async move {
            let outcome = tokio::select! {
                // A ready link must reach stop even when cancellation is also ready.
                biased;
                // The detached task owns completion. A connector panic must still wake every waiter.
                outcome = AssertUnwindSafe(async { connect().await }).catch_unwind() => Some(match outcome {
                    Ok(result) => result,
                    Err(_) => Err(StartFailure::new("connector panicked".to_string())),
                }),
                () = attempt.cancel.cancelled() => None,
            };
            let mut state = this.state.lock().unwrap();
            if state.shutdown.is_some() {
                // A link that connected after shutdown began is handed to the shutdown task,
                // which stops it and reports the result to every shutdown caller.
                if let Some(Ok(link)) = outcome {
                    state.link = Some(link);
                }
                attempt.store(Err(StartFailure::new("shutting down".to_string())));
                state.attempt = None;
                return;
            }
            let outcome = outcome.expect("only shutdown cancels a start");
            let ready = match &outcome {
                Ok(link) => {
                    // The connection's count exists, with the link's own lease in it, before
                    // any waiter is woken: nothing a caller does after the wakeup is missed.
                    state.connected(Arc::clone(link), this.idle.clone());
                    Some(state.lease(Arc::clone(link)))
                }
                Err(failure) => {
                    state.since = SystemTime::now();
                    state.phase = Phase::Stopped;
                    state.failure = Some(failure.detail.clone());
                    None
                }
            };
            attempt.store(outcome);
            state.attempt = None;
            drop(state);
            if let Some(lease) = ready {
                Arc::clone(&lease.link).ready(lease);
            }
        });
    }
}

/// A held connection: dereferences to the link and counts as held for its connection until
/// dropped.
pub(crate) struct Lease<L: Link> {
    link: Arc<L>,
    generation: Arc<Generation>,
}

impl<L: Link> Lease<L> {
    /// Waits until a call has finished on this connection and none is running, so background
    /// work runs behind the first call, not beside it. False if the connection was replaced
    /// first.
    pub(crate) async fn behind_calls(&self) -> bool {
        let _waiting = Behind::new(&self.generation);
        self.generation
            .leases
            .subscribe()
            .wait_for(|activity| activity.retired || (activity.released > 0 && activity.held <= 1))
            .await
            .map(|activity| !activity.retired)
            .expect("the connection's count outlives its leases")
    }

    #[cfg(test)]
    pub(crate) fn activity(&self) -> watch::Receiver<Activity> {
        self.generation.leases.subscribe()
    }
}

impl<L: Link> Deref for Lease<L> {
    type Target = L;

    fn deref(&self) -> &L {
        &self.link
    }
}

impl<L: Link> Drop for Lease<L> {
    fn drop(&mut self) {
        self.generation.release();
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn callers_share_a_single_start() {
        let shutdown: bool = kani::any();
        let stopping: Option<u8> = kani::any();
        let original: Option<u8> = kani::any();
        let pending: Option<u8> = kani::any();
        let closed: bool = kani::any();
        let fresh: u8 = kani::any();
        let mut link = original;
        let mut attempt = pending;
        let mut starts = 0;

        // Two lock acquisitions with no intervening connection or stop completion.
        let mut request = || {
            acquire(
                shutdown,
                stopping.as_ref(),
                &mut link,
                &mut attempt,
                |_| closed,
                || {
                    starts += 1;
                    fresh
                },
            )
        };
        let first = request();
        let second = request();
        assert!(starts <= 1);
        if shutdown || stopping.is_some() {
            let expected = match stopping {
                Some(wait) if !shutdown => Acquire::Wait(wait),
                _ => Acquire::Shutdown,
            };
            assert!(first == expected && second == expected);
            assert!(starts == 0 && link == original && attempt == pending);
            kani::cover!(
                shutdown && stopping.is_some(),
                "shutdown overrides idle stop"
            );
            kani::cover!(!shutdown, "wait for an idle stop");
        } else if let Some(live) = original.filter(|_| !closed) {
            assert!(first == Acquire::Reuse(live) && second == first);
            assert!(starts == 0 && link == original && attempt == pending);
            kani::cover!(pending.is_none(), "reuse a live server");
        } else {
            let shared = pending.unwrap_or(fresh);
            assert!(link.is_none() && attempt == Some(shared));
            assert!(second == Acquire::Join(shared));
            if pending.is_some() {
                assert!(starts == 0 && first == second);
                kani::cover!(original.is_none(), "join a pending start");
            } else {
                assert!(starts == 1 && first == Acquire::Start(shared));
                kani::cover!(original.is_none(), "first use");
                kani::cover!(original.is_some(), "replace a closed server");
            }
        }
    }

    fn time() -> Duration {
        let seconds: u64 = kani::any();
        let nanos: u32 = kani::any();
        // Two timestamps and a subsecond carry must fit in a Duration.
        kani::assume(seconds <= u64::MAX / 2 && nanos < 1_000_000_000);
        Duration::new(seconds, nanos)
    }

    #[kani::proof]
    fn idle_stop_requires_quiet_and_no_hold() {
        let held: usize = kani::any();
        let behind: usize = kani::any();
        kani::assume(behind <= held);
        let since = time();
        let last_hold = time();
        let timeout = time();
        let now = time();
        let reason: Option<u8> = kani::any();
        let mut probed = false;
        let action = check_idle(
            held,
            behind,
            since,
            last_hold,
            timeout,
            || now,
            || {
                probed = true;
                reason
            },
        );

        let elapsed = |then| now.checked_sub(then).is_some_and(|age| age >= timeout);
        let due = elapsed(since) && elapsed(last_hold);
        assert!(probed == (held == behind && due));
        assert!((action == IdleCheck::Expired) == (probed && reason.is_none()));
        if held != behind {
            assert!(action == IdleCheck::Busy);
            kani::cover!(due, "active call past the deadline");
        } else if !due {
            let IdleCheck::Until(deadline) = action else {
                panic!("expected a deadline")
            };
            assert!(deadline.checked_sub(timeout) == Some(since.max(last_hold)));
            kani::cover!(elapsed(since), "a hold extended the deadline");
        } else if let Some(hold) = reason {
            assert!(action == IdleCheck::Held(hold));
            kani::cover!(held == 0, "keep a held server");
        } else {
            kani::cover!(behind > 0, "only background waiters remain");
            kani::cover!(
                held == 0 && now.checked_sub(since) == Some(timeout),
                "exact deadline"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    struct FakeLink {
        closed: AtomicBool,
        stops: AtomicUsize,
        stop_delay: Duration,
        hold: Mutex<Option<String>>,
    }

    impl FakeLink {
        fn new() -> Arc<Self> {
            Self::with_stop_delay(Duration::ZERO)
        }

        fn with_stop_delay(stop_delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                closed: AtomicBool::new(false),
                stops: AtomicUsize::new(0),
                stop_delay,
                hold: Mutex::new(None),
            })
        }
    }

    impl Link for FakeLink {
        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Relaxed)
        }

        fn idle_hold(&self) -> Option<String> {
            self.hold.lock().unwrap().clone()
        }

        fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                if !self.stop_delay.is_zero() {
                    tokio::time::sleep(self.stop_delay).await;
                }
                self.closed.store(true, Ordering::Relaxed);
                self.stops.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })
        }
    }

    #[derive(Clone)]
    enum Step {
        Serve(Duration, Arc<FakeLink>),
        Fail(Duration, String),
        Panic,
    }

    type Connect =
        Arc<dyn Fn() -> BoxFuture<'static, Result<Arc<FakeLink>, StartFailure>> + Send + Sync>;

    fn scripted_connect(steps: Vec<Step>) -> (Arc<AtomicUsize>, Connect) {
        let calls = Arc::new(AtomicUsize::new(0));
        let steps = Arc::new(steps);
        let counter = Arc::clone(&calls);
        let connect: Connect = Arc::new(move || {
            let index = counter.fetch_add(1, Ordering::Relaxed);
            let step = steps.get(index).cloned().unwrap_or_else(|| {
                Step::Fail(Duration::ZERO, format!("no scripted connect step {index}"))
            });
            let (delay, outcome) = match step {
                Step::Serve(delay, link) => (delay, Ok(link)),
                Step::Fail(delay, detail) => (delay, Err(StartFailure::new(detail))),
                Step::Panic => return Box::pin(async { panic!("simulated connector failure") }),
            };
            Box::pin(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                outcome
            })
        });
        (calls, connect)
    }

    #[tokio::test(start_paused = true)]
    async fn callers_share_one_connect_and_dropping_a_waiter_does_not_cancel_it() {
        let link = FakeLink::new();
        let (calls, connect) = scripted_connect(vec![Step::Serve(
            Duration::from_secs(10),
            Arc::clone(&link),
        )]);
        let supervisor = Supervisor::new(connect, Ok(None), None);

        let mut first = Box::pin(supervisor.lease());
        assert!(first.as_mut().now_or_never().is_none());
        drop(first);

        let mut second = Box::pin(supervisor.lease());
        assert!(second.as_mut().now_or_never().is_none());

        tokio::time::advance(Duration::from_secs(10)).await;

        let lease = tokio::time::timeout(Duration::from_secs(30), second)
            .await
            .expect("the shared connect must finish after the first caller dropped")
            .unwrap();
        assert!(Arc::ptr_eq(&lease.link, &link));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(supervisor.snapshot().phase, Phase::Running);
    }

    #[tokio::test(start_paused = true)]
    async fn eight_concurrent_leases_call_connect_once() {
        let link = FakeLink::new();
        let (calls, connect) =
            scripted_connect(vec![Step::Serve(Duration::from_secs(1), Arc::clone(&link))]);
        let supervisor = Supervisor::new(connect, Ok(None), None);

        let mut waiters: Vec<_> = (0..8).map(|_| Box::pin(supervisor.lease())).collect();
        for waiter in &mut waiters {
            assert!(waiter.as_mut().now_or_never().is_none());
        }

        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let mut leases = Vec::new();
        for waiter in waiters {
            leases.push(waiter.await.unwrap());
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        for lease in &leases {
            assert!(Arc::ptr_eq(&lease.link, &link));
        }
        assert_eq!(supervisor.snapshot().phase, Phase::Running);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_connect_fails_every_waiter_and_the_next_lease_starts_fresh() {
        let link = FakeLink::new();
        let (calls, connect) = scripted_connect(vec![
            Step::Fail(Duration::from_secs(1), "connection refused".to_string()),
            Step::Serve(Duration::from_secs(1), Arc::clone(&link)),
        ]);
        let supervisor = Supervisor::new(connect, Ok(None), None);

        let mut first = Box::pin(supervisor.lease());
        assert!(first.as_mut().now_or_never().is_none());
        let mut second = Box::pin(supervisor.lease());
        assert!(second.as_mut().now_or_never().is_none());

        tokio::time::advance(Duration::from_secs(1)).await;

        let first = first
            .await
            .err()
            .expect("the failed connect must reach every waiter");
        let second = second
            .await
            .err()
            .expect("the failed connect must reach every waiter");
        assert_eq!(first.to_string(), "server not running: connection refused");
        assert_eq!(second.to_string(), "server not running: connection refused");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let snapshot = supervisor.snapshot();
        assert_eq!(snapshot.phase, Phase::Stopped);
        assert_eq!(snapshot.failure.as_deref(), Some("connection refused"));

        // The next lease starts a fresh attempt at once: no cooldown, no retry loop.
        let mut third = Box::pin(supervisor.lease());
        assert!(third.as_mut().now_or_never().is_none());
        assert_eq!(supervisor.snapshot().phase, Phase::Starting);

        tokio::time::advance(Duration::from_secs(1)).await;
        let lease = third.await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(Arc::ptr_eq(&lease.link, &link));
        let snapshot = supervisor.snapshot();
        assert_eq!(snapshot.phase, Phase::Running);
        assert_eq!(snapshot.failure, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connector_panic_releases_all_waiters_and_allows_a_fresh_start() {
        let link = FakeLink::new();
        let (calls, connect) = scripted_connect(vec![
            Step::Panic,
            Step::Serve(Duration::ZERO, Arc::clone(&link)),
        ]);
        let supervisor = Supervisor::new(connect, Ok(None), None);
        let waiters = async { tokio::join!(supervisor.lease(), supervisor.lease()) };
        let (first, second) = tokio::time::timeout(Duration::from_secs(1), waiters)
            .await
            .expect("a panicking connector left callers waiting");
        for result in [first, second] {
            assert_eq!(
                result.err().expect("connect must fail").to_string(),
                "server not running: connector panicked"
            );
        }
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let lease = supervisor.lease().await.unwrap();
        assert!(Arc::ptr_eq(&lease.link, &link));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_running_link_is_replaced_by_a_new_connect() {
        let first = FakeLink::new();
        let second = FakeLink::new();
        // The first lease takes the fast path and never connects; only the replacement does.
        let (calls, connect) =
            scripted_connect(vec![Step::Serve(Duration::ZERO, Arc::clone(&second))]);
        let supervisor = Supervisor::new(connect, Ok(Some(Arc::clone(&first))), None);
        assert_eq!(supervisor.snapshot().phase, Phase::Running);

        let held = supervisor.lease().await.unwrap();
        assert!(Arc::ptr_eq(&held.link, &first));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        drop(held);

        first.closed.store(true, Ordering::Relaxed);

        let replaced = supervisor.lease().await.unwrap();
        assert!(Arc::ptr_eq(&replaced.link, &second));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(supervisor.snapshot().phase, Phase::Running);
        // The closed link is dead already; a replacement does not stop it.
        assert_eq!(first.stops.load(Ordering::Relaxed), 0);
        drop(replaced);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_racing_shutdown_fails_instead_of_slipping_past_the_phase_change() {
        let link = FakeLink::new();
        let (calls, connect) =
            scripted_connect(vec![Step::Serve(Duration::ZERO, Arc::clone(&link))]);
        let supervisor = Supervisor::new(connect, Ok(None), None);

        let mut first = Box::pin(supervisor.lease());
        assert!(first.as_mut().now_or_never().is_none());

        // The advance drives the spawned connect to completion while the waiter future stays
        // unpolled: the attempt installs its link, and only then does shutdown run.
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(supervisor.snapshot().phase, Phase::Running);

        supervisor.shutdown().await.unwrap();
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);

        let error = first
            .await
            .err()
            .expect("a lease racing shutdown must fail, never slip past the phase change");
        assert_eq!(error.to_string(), "server not running: shutting down");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(link.stops.load(Ordering::Relaxed), 1);
        assert_eq!(supervisor.snapshot().failure, None);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_continues_when_the_first_caller_is_dropped() {
        let link = FakeLink::with_stop_delay(Duration::from_secs(4));
        let (calls, connect) = scripted_connect(vec![]);
        let supervisor = Supervisor::new(connect, Ok(Some(Arc::clone(&link))), None);

        let mut first = Box::pin(supervisor.shutdown());
        assert!(first.as_mut().now_or_never().is_none());
        tokio::task::yield_now().await;
        assert_eq!(supervisor.snapshot().phase, Phase::Stopping);
        drop(first);

        let mut second = Box::pin(supervisor.shutdown());
        assert!(second.as_mut().now_or_never().is_none());
        assert_eq!(link.stops.load(Ordering::Relaxed), 0);

        tokio::time::timeout(Duration::from_secs(8), second)
            .await
            .expect("shutdown must finish after the first caller dropped")
            .unwrap();
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
        assert_eq!(link.stops.load(Ordering::Relaxed), 1);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_initial_failure_is_a_stopped_server_that_the_next_lease_connects() {
        let link = FakeLink::new();
        let (calls, connect) =
            scripted_connect(vec![Step::Serve(Duration::ZERO, Arc::clone(&link))]);
        let supervisor = Supervisor::new(connect, Err("connection refused".to_string()), None);
        let snapshot = supervisor.snapshot();
        assert_eq!(snapshot.phase, Phase::Stopped);
        assert_eq!(snapshot.failure.as_deref(), Some("connection refused"));
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        let lease = supervisor.lease().await.unwrap();
        assert!(Arc::ptr_eq(&lease.link, &link));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(supervisor.snapshot().failure, None);
    }

    struct StopFails;

    impl Link for StopFails {
        fn is_closed(&self) -> bool {
            false
        }

        fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async { Err("closing: broken pipe".to_string()) })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_stop_reaches_every_shutdown_caller() {
        let supervisor = Supervisor::new(
            Arc::new(|| Box::pin(std::future::pending())),
            Ok(Some(Arc::new(StopFails))),
            None,
        );
        let mut first = Box::pin(supervisor.shutdown());
        assert!(first.as_mut().now_or_never().is_none());
        let second = supervisor.shutdown();
        assert_eq!(first.await, Err("closing: broken pipe".to_string()));
        assert_eq!(second.await, Err("closing: broken pipe".to_string()));
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
    }

    // Mutation: stop the late link in the start task again -> shutdown returns Ok.
    #[tokio::test(start_paused = true)]
    async fn a_failed_stop_of_a_link_that_connected_during_shutdown_reaches_the_caller() {
        let supervisor = Supervisor::new(
            Arc::new(|| Box::pin(async { Ok(Arc::new(StopFails)) })),
            Ok(None),
            None,
        );
        let mut lease = Box::pin(supervisor.lease());
        assert!(lease.as_mut().now_or_never().is_none());
        let mut shutdown = Box::pin(supervisor.shutdown());
        assert!(shutdown.as_mut().now_or_never().is_none());

        assert_eq!(shutdown.await, Err("closing: broken pipe".to_string()));
        let error = lease.await.err().expect("shutdown ends the start");
        assert_eq!(error.to_string(), "server not running: shutting down");
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_link_is_reported_without_a_connect() {
        let link = FakeLink::new();
        let (calls, connect) = scripted_connect(vec![]);
        let supervisor = Supervisor::new(connect, Ok(Some(Arc::clone(&link))), None);
        assert_eq!(supervisor.snapshot().phase, Phase::Running);

        supervisor.state.lock().unwrap().since = std::time::UNIX_EPOCH;
        link.closed.store(true, Ordering::Relaxed);
        let snapshot = supervisor.snapshot();
        assert_ne!(snapshot.since, std::time::UNIX_EPOCH);
        assert_eq!(snapshot.since, supervisor.snapshot().since);
        assert_eq!(snapshot.phase, Phase::Stopped);
        assert_eq!(snapshot.failure.as_deref(), Some("connection closed"));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_link_cannot_be_leased_after_connect() {
        let link = FakeLink::new();
        link.closed.store(true, Ordering::Relaxed);
        let (_, connect) = scripted_connect(vec![Step::Serve(Duration::ZERO, link)]);
        let supervisor = Supervisor::new(connect, Ok(None), None);

        let error = supervisor.lease().await.err().expect("the link closed");
        assert_eq!(error.to_string(), "connection no longer available");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_a_pending_connect() {
        let (started, connecting) = tokio::sync::oneshot::channel();
        let started = Mutex::new(Some(started));
        let supervisor = Supervisor::<FakeLink>::new(
            Arc::new(move || {
                started.lock().unwrap().take().unwrap().send(()).unwrap();
                Box::pin(std::future::pending())
            }),
            Ok(None),
            None,
        );
        let mut lease = Box::pin(supervisor.lease());
        assert!(lease.as_mut().now_or_never().is_none());
        connecting.await.unwrap();

        tokio::time::timeout(Duration::from_secs(1), supervisor.shutdown())
            .await
            .expect("shutdown must finish even if connect never completes")
            .unwrap();
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
        assert_eq!(supervisor.snapshot().failure, None);
        let error = lease.await.err().expect("shutdown cancels the lease");
        assert_eq!(error.to_string(), "server not running: shutting down");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_waits_for_a_start_in_flight_then_stops() {
        let link = FakeLink::with_stop_delay(Duration::from_secs(4));
        let (calls, connect) =
            scripted_connect(vec![Step::Serve(Duration::ZERO, Arc::clone(&link))]);
        let supervisor = Supervisor::new(connect, Ok(None), None);

        let mut lease = Box::pin(supervisor.lease());
        assert!(lease.as_mut().now_or_never().is_none());
        assert_eq!(supervisor.snapshot().phase, Phase::Starting);

        let mut shutdown = Box::pin(supervisor.shutdown());
        assert!(shutdown.as_mut().now_or_never().is_none());
        assert_eq!(supervisor.snapshot().phase, Phase::Stopping);

        // The advance pumps the connect task: it hands the link it made to the shutdown task and
        // ends the attempt, so the lease fails while the stop, and with it shutdown, still runs.
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(supervisor.snapshot().phase, Phase::Stopping);
        assert_eq!(link.stops.load(Ordering::Relaxed), 0);
        assert!(shutdown.as_mut().now_or_never().is_none());
        let error = lease
            .await
            .err()
            .expect("the attempt failed with the shutdown detail");
        assert_eq!(error.to_string(), "server not running: shutting down");
        assert_eq!(supervisor.snapshot().phase, Phase::Stopping);
        assert_eq!(link.stops.load(Ordering::Relaxed), 0);

        // Parking on shutdown lets the runtime reach the stop's deadline on its own.
        shutdown.await.unwrap();
        assert_eq!(link.stops.load(Ordering::Relaxed), 1);
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);

        let error = supervisor
            .lease()
            .await
            .err()
            .expect("a lease after shutdown must fail");
        assert_eq!(error.to_string(), "server not running: shutting down");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(link.stops.load(Ordering::Relaxed), 1);
    }

    const IDLE: Duration = Duration::from_secs(600);

    async fn decided(supervisor: &Supervisor<FakeLink>) {
        tokio::time::timeout(Duration::from_secs(1), supervisor.decided())
            .await
            .expect("the reaper decides once the idle time has passed");
    }

    // Mutation: do not spawn the reaper in `Supervisor::new` -> `decided` times out.
    #[tokio::test(start_paused = true)]
    async fn an_idle_server_stops_after_the_timeout() {
        let link = FakeLink::new();
        let (calls, connect) =
            scripted_connect(vec![Step::Serve(Duration::ZERO, Arc::clone(&link))]);
        let supervisor = Supervisor::new(connect, Ok(None), Some(IDLE));
        drop(supervisor.lease().await.unwrap());

        tokio::time::advance(Duration::from_secs(599)).await;
        assert_eq!(supervisor.snapshot().phase, Phase::Running);
        tokio::time::advance(Duration::from_secs(2)).await;
        decided(&supervisor).await;

        let snapshot = supervisor.snapshot();
        assert_eq!(snapshot.phase, Phase::Stopped);
        assert_eq!(snapshot.failure, None);
        assert!(link.is_closed());
        assert_eq!(link.stops.load(Ordering::Relaxed), 1);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    // The server failed at mount and was down for longer than the idle time before a retry
    // connected it. Mutation: keep the old connection's count in `Supervisor::adopt` -> the link
    // stops at once; skip the wake-up there -> it never stops.
    #[tokio::test(start_paused = true)]
    async fn an_adopted_server_is_idle_for_the_timeout_from_its_adoption() {
        let link = FakeLink::new();
        let (_, connect) = scripted_connect(Vec::new());
        let supervisor = Supervisor::new(connect, Err("refused".to_string()), Some(IDLE));
        tokio::time::advance(IDLE * 2).await;

        assert!(supervisor.begin_retry());
        assert!(supervisor.adopt(Arc::clone(&link)).is_ok());
        tokio::task::yield_now().await;
        assert_eq!(supervisor.snapshot().phase, Phase::Running);
        tokio::time::advance(IDLE - Duration::from_secs(1)).await;
        assert_eq!(supervisor.snapshot().phase, Phase::Running);
        assert_eq!(link.stops.load(Ordering::Relaxed), 0);

        tokio::time::advance(Duration::from_secs(2)).await;
        decided(&supervisor).await;
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
        assert_eq!(link.stops.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn discovery_release_keeps_a_link_claimed_during_publication() {
        let link = FakeLink::new();
        let (_, connect) = scripted_connect(Vec::new());
        let supervisor = Supervisor::new(connect, Ok(Some(Arc::clone(&link))), Some(IDLE));
        let lease = supervisor.lease().await.unwrap();
        supervisor.release_unused(&link).await;
        assert_eq!(link.stops.load(Ordering::Relaxed), 0);
        drop(lease);
        supervisor.release_unused(&link).await;
        assert_eq!(link.stops.load(Ordering::Relaxed), 0);
        supervisor.shutdown().await.unwrap();
    }

    // A start and an adopted retry leave the same state behind. Mutation: leave `retry` out of
    // `State::connected` -> the snapshot still shows the due retry.
    #[tokio::test(start_paused = true)]
    async fn a_started_and_an_adopted_server_are_running_in_the_same_way() {
        for adopted in [false, true] {
            let link = FakeLink::new();
            let (_, connect) =
                scripted_connect(vec![Step::Serve(Duration::ZERO, Arc::clone(&link))]);
            let supervisor = Supervisor::new(connect, Err("refused".to_string()), Some(IDLE));
            supervisor.schedule_retry(SystemTime::now() + IDLE);
            tokio::time::advance(IDLE * 2).await;
            let failed = supervisor.snapshot();
            assert_eq!(failed.phase, Phase::Stopped);
            assert!(failed.retry.is_some());

            if adopted {
                assert!(supervisor.adopt(Arc::clone(&link)).is_ok());
            } else {
                drop(supervisor.lease().await.unwrap());
            }
            tokio::task::yield_now().await;
            let running = supervisor.snapshot();
            assert_eq!(running.phase, Phase::Running, "adopted: {adopted}");
            assert_eq!(running.failure, None, "adopted: {adopted}");
            assert_eq!(running.retry, None, "adopted: {adopted}");
            tokio::time::advance(IDLE - Duration::from_secs(1)).await;
            assert_eq!(supervisor.snapshot().phase, Phase::Running);
            tokio::time::advance(Duration::from_secs(2)).await;
            decided(&supervisor).await;
            assert_eq!(link.stops.load(Ordering::Relaxed), 1, "adopted: {adopted}");
        }
    }

    // Mutation: drop the `held > behind` condition in `State::reap_step` -> the phase leaves
    // `Running` while the lease is held.
    #[tokio::test(start_paused = true)]
    async fn a_call_in_flight_is_never_reaped() {
        let link = FakeLink::new();
        let (_, connect) = scripted_connect(vec![Step::Serve(Duration::ZERO, Arc::clone(&link))]);
        let supervisor = Supervisor::new(connect, Ok(None), Some(IDLE));
        let lease = supervisor.lease().await.unwrap();

        tokio::time::advance(IDLE * 10).await;
        tokio::task::yield_now().await;
        assert_eq!(supervisor.snapshot().phase, Phase::Running);
        assert_eq!(link.stops.load(Ordering::Relaxed), 0);

        drop(lease);
        tokio::time::advance(IDLE + Duration::from_secs(1)).await;
        decided(&supervisor).await;
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
        assert_eq!(link.stops.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_acquire_racing_the_reaper_gets_a_live_session() {
        let (first, second) = (FakeLink::new(), FakeLink::new());
        let (calls, connect) = scripted_connect(vec![
            Step::Serve(Duration::ZERO, Arc::clone(&first)),
            Step::Serve(Duration::ZERO, Arc::clone(&second)),
        ]);
        let supervisor = Supervisor::new(connect, Ok(None), Some(IDLE));
        drop(supervisor.lease().await.unwrap());

        tokio::time::advance(IDLE).await;
        let lease = supervisor.lease().await.unwrap();

        assert!(!lease.is_closed());
        if Arc::ptr_eq(&lease.link, &first) {
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            assert_eq!(first.stops.load(Ordering::Relaxed), 0);
        } else {
            assert!(Arc::ptr_eq(&lease.link, &second));
            assert_eq!(calls.load(Ordering::Relaxed), 2);
            assert_eq!(first.stops.load(Ordering::Relaxed), 1);
        }
    }

    // Mutation: stop a held link anyway in `State::reap_step` -> the stop count is 1 at once.
    #[tokio::test(start_paused = true)]
    async fn a_held_server_is_kept_and_checked_again_one_idle_time_later() {
        let link = FakeLink::new();
        *link.hold.lock().unwrap() = Some("Fake.app".to_string());
        let (_, connect) = scripted_connect(vec![Step::Serve(Duration::ZERO, Arc::clone(&link))]);
        let supervisor = Supervisor::new(connect, Ok(None), Some(IDLE));
        drop(supervisor.lease().await.unwrap());

        tokio::time::advance(IDLE).await;
        decided(&supervisor).await;
        let snapshot = supervisor.snapshot();
        assert_eq!(snapshot.phase, Phase::Running);
        assert_eq!(snapshot.hold.as_deref(), Some("Fake.app"));
        assert_eq!(link.stops.load(Ordering::Relaxed), 0);

        *link.hold.lock().unwrap() = None;
        tokio::time::advance(IDLE).await;
        decided(&supervisor).await;
        let snapshot = supervisor.snapshot();
        assert_eq!(snapshot.phase, Phase::Stopped);
        assert_eq!(snapshot.hold, None);
        assert_eq!(link.stops.load(Ordering::Relaxed), 1);
    }

    // Mutation: let `lease` start a connect while `stopping` is set -> two servers overlap and
    // the second connect is already counted.
    #[tokio::test(start_paused = true)]
    async fn a_lease_during_an_idle_stop_starts_a_new_server_after_the_stop() {
        let first = FakeLink::with_stop_delay(Duration::from_secs(4));
        let second = FakeLink::new();
        let (calls, connect) = scripted_connect(vec![
            Step::Serve(Duration::ZERO, Arc::clone(&first)),
            Step::Serve(Duration::ZERO, Arc::clone(&second)),
        ]);
        let supervisor = Supervisor::new(connect, Ok(None), Some(IDLE));
        drop(supervisor.lease().await.unwrap());
        tokio::time::advance(IDLE).await;
        tokio::task::yield_now().await;
        assert_eq!(supervisor.snapshot().phase, Phase::Stopping);

        let mut lease = Box::pin(supervisor.lease());
        assert!(lease.as_mut().now_or_never().is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        tokio::time::advance(Duration::from_secs(4)).await;
        let lease = lease.await.unwrap();
        assert!(Arc::ptr_eq(&lease.link, &second));
        assert_eq!(first.stops.load(Ordering::Relaxed), 1);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(supervisor.snapshot().phase, Phase::Running);
    }

    // Mutation: do not wait for `stopping` in the shutdown task -> shutdown returns while the
    // idle stop is still running.
    #[tokio::test(start_paused = true)]
    async fn shutdown_waits_for_an_idle_stop_in_progress() {
        let link = FakeLink::with_stop_delay(Duration::from_secs(4));
        let (_, connect) = scripted_connect(vec![Step::Serve(Duration::ZERO, Arc::clone(&link))]);
        let supervisor = Supervisor::new(connect, Ok(None), Some(IDLE));
        drop(supervisor.lease().await.unwrap());
        tokio::time::advance(IDLE).await;
        tokio::task::yield_now().await;
        assert_eq!(supervisor.snapshot().phase, Phase::Stopping);

        let mut shutdown = Box::pin(supervisor.shutdown());
        assert!(shutdown.as_mut().now_or_never().is_none());
        assert_eq!(link.stops.load(Ordering::Relaxed), 0);

        tokio::time::advance(Duration::from_secs(4)).await;
        shutdown.await.unwrap();
        assert_eq!(link.stops.load(Ordering::Relaxed), 1);
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
    }

    struct SlowStopFails;

    impl Link for SlowStopFails {
        fn is_closed(&self) -> bool {
            false
        }

        fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(4)).await;
                Err("closing: broken pipe".to_string())
            })
        }
    }

    // Mutation: send only `true` when the idle stop ends -> shutdown finds no link and returns Ok.
    #[tokio::test(start_paused = true)]
    async fn a_failed_idle_stop_in_progress_reaches_the_shutdown_caller() {
        let supervisor = Supervisor::new(
            Arc::new(|| Box::pin(async { Ok(Arc::new(SlowStopFails)) })),
            Ok(None),
            Some(IDLE),
        );
        drop(supervisor.lease().await.unwrap());
        tokio::time::advance(IDLE).await;
        tokio::task::yield_now().await;
        assert_eq!(supervisor.snapshot().phase, Phase::Stopping);

        let mut shutdown = Box::pin(supervisor.shutdown());
        assert!(shutdown.as_mut().now_or_never().is_none());

        tokio::time::advance(Duration::from_secs(4)).await;
        assert_eq!(shutdown.await, Err("closing: broken pipe".to_string()));
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
    }

    // Mutation: share one lease count between connections -> the old call's release counts
    // for the new connection and it is stopped while its own call runs.
    #[tokio::test(start_paused = true)]
    async fn a_lease_of_a_replaced_connection_does_not_release_the_new_one() {
        let (first, second) = (FakeLink::new(), FakeLink::new());
        let (_, connect) = scripted_connect(vec![
            Step::Serve(Duration::ZERO, Arc::clone(&first)),
            Step::Serve(Duration::ZERO, Arc::clone(&second)),
        ]);
        let supervisor = Supervisor::new(connect, Ok(None), Some(IDLE));
        let old = supervisor.lease().await.unwrap();
        first.closed.store(true, Ordering::Relaxed);
        let call = supervisor.lease().await.unwrap();
        assert!(Arc::ptr_eq(&call.link, &second));

        drop(old);
        tokio::time::advance(IDLE * 10).await;
        tokio::task::yield_now().await;
        assert_eq!(supervisor.snapshot().phase, Phase::Running);
        assert_eq!(second.stops.load(Ordering::Relaxed), 0);

        drop(call);
        tokio::time::advance(IDLE + Duration::from_secs(1)).await;
        decided(&supervisor).await;
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
        assert_eq!(second.stops.load(Ordering::Relaxed), 1);
    }

    // Keeps the lease it is handed at start, the way a link with background work does.
    struct Busy {
        lease: Mutex<Option<Lease<Busy>>>,
        closed: AtomicBool,
    }

    impl Busy {
        fn started() -> BoxFuture<'static, Result<Arc<Busy>, StartFailure>> {
            Box::pin(async {
                Ok(Arc::new(Busy {
                    lease: Mutex::new(None),
                    closed: AtomicBool::new(false),
                }))
            })
        }

        fn background_lease(&self) -> Lease<Busy> {
            self.lease
                .lock()
                .unwrap()
                .take()
                .expect("the start gave a lease")
        }
    }

    impl Link for Busy {
        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Relaxed)
        }

        fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                self.lease.lock().unwrap().take();
                Ok(())
            })
        }

        fn ready(self: &Arc<Self>, lease: Lease<Self>) {
            *self.lease.lock().unwrap() = Some(lease);
        }

        fn note(&self) -> Option<String> {
            Some("revalidating".to_string())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_started_link_holds_a_lease_and_its_note_shows_only_while_running() {
        let supervisor = Supervisor::new(Arc::new(Busy::started), Ok(None), None);
        assert_eq!(supervisor.snapshot().note, None);

        drop(
            tokio::time::timeout(Duration::from_secs(30), supervisor.lease())
                .await
                .expect("the start must wake its waiter")
                .unwrap(),
        );
        assert_eq!(supervisor.held(), 1);
        assert_eq!(supervisor.snapshot().note.as_deref(), Some("revalidating"));

        tokio::time::timeout(Duration::from_secs(30), supervisor.shutdown())
            .await
            .expect("shutdown must release the lease")
            .unwrap();
        assert_eq!(supervisor.held(), 0);
        assert_eq!(supervisor.snapshot().note, None);
    }

    #[tokio::test(start_paused = true)]
    async fn background_work_waits_for_the_calls_after_a_start_to_finish() {
        let supervisor = Supervisor::new(Arc::new(Busy::started), Ok(None), None);
        let first = tokio::time::timeout(Duration::from_secs(30), supervisor.lease())
            .await
            .expect("the start must wake its waiter")
            .unwrap();
        let second = supervisor.lease().await.unwrap();
        let background = first.background_lease();
        let mut behind = Box::pin(background.behind_calls());

        assert!(behind.as_mut().now_or_never().is_none());
        drop(first);
        // Another call is still running.
        assert!(behind.as_mut().now_or_never().is_none());
        drop(second);
        assert_eq!(behind.as_mut().now_or_never(), Some(true));
    }

    #[tokio::test(start_paused = true)]
    async fn a_replaced_connection_ends_the_wait_behind_its_calls() {
        let supervisor = Supervisor::new(Arc::new(Busy::started), Ok(None), None);
        let first = supervisor.lease().await.unwrap();
        let old = first.background_lease();
        let mut old_wait = Box::pin(old.behind_calls());
        assert!(old_wait.as_mut().now_or_never().is_none());

        first.closed.store(true, Ordering::Relaxed);
        drop(first);
        let second = supervisor.lease().await.unwrap();
        assert_eq!(old_wait.as_mut().now_or_never(), Some(false));

        // The new connection counts its own calls: it has had none yet.
        let new = second.background_lease();
        let mut new_wait = Box::pin(new.behind_calls());
        assert!(new_wait.as_mut().now_or_never().is_none());
        drop(second);
        assert_eq!(new_wait.as_mut().now_or_never(), Some(true));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_message_replaces_the_generic_text_and_keeps_the_detail_for_status() {
        let supervisor = Supervisor::<FakeLink>::new(
            Arc::new(|| {
                Box::pin(async {
                    Err(StartFailure::new("refused".to_string()).with_message("custom".to_string()))
                })
            }),
            Ok(None),
            None,
        );
        let error = tokio::time::timeout(Duration::from_secs(30), supervisor.lease())
            .await
            .expect("the start must wake its waiter")
            .err()
            .expect("the start fails");
        assert_eq!(error.to_string(), "custom");
        assert_eq!(supervisor.snapshot().failure.as_deref(), Some("refused"));
    }

    // Mutation: stop counting a lease behind the calls in `State::reap_step` -> the server
    // that nobody called after its start stays up.
    #[tokio::test(start_paused = true)]
    async fn a_server_nobody_called_after_its_start_is_stopped_when_idle() {
        let supervisor = Supervisor::new(Arc::new(Busy::started), Ok(None), Some(IDLE));
        let mut abandoned = Box::pin(supervisor.lease());
        assert!(abandoned.as_mut().now_or_never().is_none());
        drop(abandoned);
        tokio::task::yield_now().await;
        let background = supervisor
            .link()
            .expect("the start finished without its caller")
            .background_lease();
        let mut behind = Box::pin(background.behind_calls());
        assert!(behind.as_mut().now_or_never().is_none());

        tokio::time::advance(IDLE + Duration::from_secs(1)).await;
        tokio::time::timeout(Duration::from_secs(1), supervisor.decided())
            .await
            .expect("the reaper decides once the idle time has passed");

        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
    }

    // Mutation: ignore `held` in `State::reap_step` -> the phase leaves `Running` while the
    // background work holds its lease.
    #[tokio::test(start_paused = true)]
    async fn a_server_with_background_work_is_kept_until_the_work_ends() {
        let supervisor = Supervisor::new(Arc::new(Busy::started), Ok(None), Some(IDLE));
        let call = supervisor.lease().await.unwrap();
        let background = call.background_lease();
        let mut behind = Box::pin(background.behind_calls());
        assert!(behind.as_mut().now_or_never().is_none());
        drop(call);
        assert_eq!(behind.as_mut().now_or_never(), Some(true));
        drop(behind);

        tokio::time::advance(IDLE * 10).await;
        tokio::task::yield_now().await;
        assert_eq!(supervisor.snapshot().phase, Phase::Running);

        drop(background);
        tokio::time::advance(IDLE + Duration::from_secs(1)).await;
        tokio::time::timeout(Duration::from_secs(1), supervisor.decided())
            .await
            .expect("the reaper decides once the idle time has passed");
        assert_eq!(supervisor.snapshot().phase, Phase::Stopped);
    }
}
