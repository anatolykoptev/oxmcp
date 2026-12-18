//! Starts a server on its first call: one shared connect attempt that every caller waits on,
//! replaced when the connection closes, and stopped cleanly at shutdown.

use std::fmt;
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use futures::future::BoxFuture;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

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

/// The leases of one connection: how many are held, how many have been released, and whether
/// the connection has been replaced.
#[derive(Clone, Copy, Default)]
pub(crate) struct Activity {
    pub(crate) held: usize,
    pub(crate) released: u64,
    pub(crate) retired: bool,
}

/// A connection's own count of leases. A replacement connection starts a new one, so nothing
/// an earlier connection did counts for it.
#[derive(Default)]
struct Generation(watch::Sender<Activity>);

impl Generation {
    fn hold(&self) {
        self.0.send_modify(|activity| activity.held += 1);
    }

    fn release(&self) {
        self.0.send_modify(|activity| {
            activity.held -= 1;
            activity.released += 1;
        });
    }

    fn retire(&self) {
        self.0.send_modify(|activity| activity.retired = true);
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
}

impl<L: Link> State<L> {
    fn lease(&self, link: Arc<L>) -> Lease<L> {
        self.generation.hold();
        Lease {
            link,
            generation: Arc::clone(&self.generation),
        }
    }
}

pub(crate) struct Supervisor<L: Link> {
    connect: Arc<dyn Fn() -> BoxFuture<'static, Result<Arc<L>, StartFailure>> + Send + Sync>,
    state: Arc<Mutex<State<L>>>,
}

impl<L: Link> Supervisor<L> {
    /// The connect future must release partially initialized resources when dropped.
    pub(crate) fn new(
        connect: Arc<dyn Fn() -> BoxFuture<'static, Result<Arc<L>, StartFailure>> + Send + Sync>,
        initial: Result<Option<Arc<L>>, String>,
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
        Arc::new(Self {
            connect,
            state: Arc::new(Mutex::new(State {
                phase,
                since: SystemTime::now(),
                failure,
                retry: None,
                link,
                attempt: None,
                shutdown: None,
                generation: Arc::default(),
            })),
        })
    }

    /// A lease on the running link, starting one if there is none. Dropping the lease releases
    /// it.
    pub(crate) async fn lease(self: &Arc<Self>) -> Result<Lease<L>, NotRunning> {
        let attempt = {
            let mut state = self.state.lock().unwrap();
            if state.shutdown.is_some() {
                return Err(NotRunning::new("shutting down"));
            }
            if let Some(link) = state.link.clone() {
                if !link.is_closed() {
                    return Ok(state.lease(link));
                }
                state.link = None;
            }
            match state.attempt.clone() {
                Some(attempt) => attempt,
                None => {
                    let attempt = Attempt::new();
                    state.attempt = Some(Arc::clone(&attempt));
                    state.phase = Phase::Starting;
                    state.since = SystemTime::now();
                    Self::spawn_start(Arc::clone(self), Arc::clone(&attempt));
                    attempt
                }
            }
        };
        let link = match attempt.result().await {
            Ok(link) => link,
            Err(failure) => return Err(NotRunning::failed(failure)),
        };
        // The attempt's link is held only while this same lock section still finds it running.
        let state = self.state.lock().unwrap();
        if state.shutdown.is_some() {
            return Err(NotRunning::new("shutting down"));
        }
        let held = state
            .link
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &link) && !current.is_closed());
        if !held {
            return Err(NotRunning::new("server exited"));
        }
        Ok(state.lease(link))
    }

    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.state.lock().unwrap().generation.0.borrow().held
    }

    #[cfg(test)]
    pub(crate) fn link(&self) -> Option<Arc<L>> {
        self.state.lock().unwrap().link.clone()
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        let mut state = self.state.lock().unwrap();
        let exited = state.phase == Phase::Running
            && state.link.as_ref().is_some_and(|link| link.is_closed());
        if exited {
            state.phase = Phase::Stopped;
            state.since = SystemTime::now();
            state.failure = Some("server exited".to_string());
        }
        Snapshot {
            phase: state.phase,
            since: state.since,
            failure: state.failure.clone(),
            note: state
                .link
                .as_ref()
                .filter(|_| state.phase == Phase::Running)
                .and_then(|link| link.note()),
            retry: state.retry,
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
        state.link = Some(link);
        state.phase = Phase::Running;
        state.since = SystemTime::now();
        state.failure = None;
        state.retry = None;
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
                let shared_state = Arc::clone(&self.state);
                tokio::spawn(async move {
                    if let Some(attempt) = attempt {
                        // The start task installs a link that connected late before it stores
                        // its outcome, so the stop below covers it.
                        let _ = attempt.result().await;
                    }
                    let link = shared_state.lock().unwrap().link.take();
                    let stopped = match link {
                        Some(link) => link.stop().await,
                        None => Ok(()),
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
                outcome = async { connect().await } => Some(outcome),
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
            state.since = SystemTime::now();
            let ready = match &outcome {
                Ok(link) => {
                    // The connection's count exists, with the link's own lease in it, before
                    // any waiter is woken: nothing a caller does after the wakeup is missed.
                    state.generation.retire();
                    state.generation = Arc::default();
                    state.link = Some(link.clone());
                    state.phase = Phase::Running;
                    state.failure = None;
                    Some(state.lease(Arc::clone(link)))
                }
                Err(failure) => {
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
        self.generation
            .0
            .subscribe()
            .wait_for(|activity| activity.retired || (activity.released > 0 && activity.held <= 1))
            .await
            .map(|activity| !activity.retired)
            .expect("the connection's count outlives its leases")
    }

    #[cfg(test)]
    pub(crate) fn activity(&self) -> watch::Receiver<Activity> {
        self.generation.0.subscribe()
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use futures::FutureExt;

    use super::*;

    struct FakeLink {
        closed: AtomicBool,
        stops: AtomicUsize,
        stop_delay: Duration,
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
            })
        }
    }

    impl Link for FakeLink {
        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Relaxed)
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
        let supervisor = Supervisor::new(connect, Ok(None));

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
        let supervisor = Supervisor::new(connect, Ok(None));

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
        let supervisor = Supervisor::new(connect, Ok(None));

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
    async fn a_closed_running_link_is_replaced_by_a_new_connect() {
        let first = FakeLink::new();
        let second = FakeLink::new();
        // The first lease takes the fast path and never connects; only the replacement does.
        let (calls, connect) =
            scripted_connect(vec![Step::Serve(Duration::ZERO, Arc::clone(&second))]);
        let supervisor = Supervisor::new(connect, Ok(Some(Arc::clone(&first))));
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
        let supervisor = Supervisor::new(connect, Ok(None));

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
        let supervisor = Supervisor::new(connect, Ok(Some(Arc::clone(&link))));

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
        let supervisor = Supervisor::new(connect, Err("connection refused".to_string()));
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
    async fn a_closed_link_is_reported_as_exited_without_a_connect() {
        let link = FakeLink::new();
        let (calls, connect) = scripted_connect(vec![]);
        let supervisor = Supervisor::new(connect, Ok(Some(Arc::clone(&link))));
        assert_eq!(supervisor.snapshot().phase, Phase::Running);

        supervisor.state.lock().unwrap().since = std::time::UNIX_EPOCH;
        link.closed.store(true, Ordering::Relaxed);
        let snapshot = supervisor.snapshot();
        assert_ne!(snapshot.since, std::time::UNIX_EPOCH);
        assert_eq!(snapshot.since, supervisor.snapshot().since);
        assert_eq!(snapshot.phase, Phase::Stopped);
        assert_eq!(snapshot.failure.as_deref(), Some("server exited"));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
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
        let supervisor = Supervisor::new(connect, Ok(None));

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
        let supervisor = Supervisor::new(Arc::new(Busy::started), Ok(None));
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
        let supervisor = Supervisor::new(Arc::new(Busy::started), Ok(None));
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
        let supervisor = Supervisor::new(Arc::new(Busy::started), Ok(None));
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
        );
        let error = tokio::time::timeout(Duration::from_secs(30), supervisor.lease())
            .await
            .expect("the start must wake its waiter")
            .err()
            .expect("the start fails");
        assert_eq!(error.to_string(), "custom");
        assert_eq!(supervisor.snapshot().failure.as_deref(), Some("refused"));
    }
}
