//! Retries the discovery of a server that failed at mount, with a growing delay, until it
//! succeeds or the mount shuts down.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use futures::future::BoxFuture;
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::supervisor::{Link, Supervisor};

const FIRST_DELAY: Duration = Duration::from_secs(1);
const LAST_DELAY: Duration = Duration::from_secs(60);

/// How one retry ended.
pub(crate) enum Attempt {
    Done,
    Failed(String),
    Cancelled,
}

/// Moves the next retry forward on the first access to a failed server's directory. Later
/// accesses leave the delays alone, so a loop of `ls` cannot hammer the server.
#[derive(Default)]
pub(crate) struct Access {
    touched: AtomicBool,
    wake: Notify,
    pub(crate) tools: Notify,
    completion: Option<watch::Receiver<()>>,
}

impl Access {
    pub(crate) fn deferred() -> (Self, watch::Sender<()>) {
        let (sender, completion) = watch::channel(());
        (
            Self {
                completion: Some(completion),
                ..Self::default()
            },
            sender,
        )
    }

    pub(crate) fn request(&self) -> Option<watch::Receiver<()>> {
        let completion = self.completion.as_ref()?;
        if completion.has_changed().is_err() {
            return None;
        }
        self.tools.notify_one();
        Some(completion.clone())
    }

    #[cfg(test)]
    pub(crate) fn touched(&self) -> bool {
        self.touched.load(Ordering::Relaxed)
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn request_tools(&self) {
        self.tools.notify_one();
    }

    pub(crate) fn touch(&self) {
        // Deferred discovery already spent the first access on starting the server.
        if self.completion.is_some() {
            return;
        }
        if !self.touched.swap(true, Ordering::Relaxed) {
            self.wake.notify_one();
        }
    }
}

/// Starts retrying a failed server. The first retry is on the schedule before this returns, so
/// `status` shows it from the start. With `immediate` the first attempt is the server's first
/// discovery: it runs at once, and only a failure of it starts the schedule.
pub(crate) fn spawn<L: Link>(
    tasks: &mut JoinSet<()>,
    supervisor: Arc<Supervisor<L>>,
    access: Arc<Access>,
    cancelled: watch::Receiver<()>,
    immediate: bool,
    completion: Option<watch::Sender<()>>,
    attempt: impl FnMut() -> BoxFuture<'static, Attempt> + Send + 'static,
) {
    if !immediate {
        supervisor.schedule_retry(SystemTime::now() + FIRST_DELAY);
    }
    tasks.spawn(async move {
        run(
            &supervisor,
            &access,
            cancelled,
            immediate,
            completion,
            attempt,
        )
        .await
    });
}

async fn run<L: Link>(
    supervisor: &Supervisor<L>,
    access: &Access,
    mut cancelled: watch::Receiver<()>,
    mut immediate: bool,
    mut completion: Option<watch::Sender<()>>,
    mut attempt: impl FnMut() -> BoxFuture<'static, Attempt>,
) {
    if completion.is_some() {
        tokio::select! {
            biased;
            _ = cancelled.changed() => return,
            () = access.tools.notified() => {}
        }
    }
    let mut delay = FIRST_DELAY;
    loop {
        if !immediate {
            let due = Instant::now() + delay;
            tokio::select! {
                biased;
                _ = cancelled.changed() => return,
                () = access.wake.notified() => {}
                () = tokio::time::sleep_until(due) => {}
            }
        }
        if !supervisor.begin_retry() {
            return;
        }
        match attempt().await {
            Attempt::Done | Attempt::Cancelled => return,
            Attempt::Failed(detail) => {
                supervisor.retry_failed(detail);
                // The first outcome releases every reader, including on shutdown or abort.
                drop(completion.take());
                if !std::mem::take(&mut immediate) {
                    delay = (delay * 2).min(LAST_DELAY);
                }
                supervisor.schedule_retry(SystemTime::now() + delay);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::supervisor::{Phase, StartFailure};

    struct NoLink;

    impl Link for NoLink {
        fn is_closed(&self) -> bool {
            true
        }

        fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct Retrying {
        supervisor: Arc<Supervisor<NoLink>>,
        access: Arc<Access>,
        calls: Arc<AtomicUsize>,
        cancel: watch::Sender<()>,
        tasks: JoinSet<()>,
    }

    fn retrying(outcomes: Vec<Attempt>) -> Retrying {
        retrying_from(outcomes, false, Access::default(), None)
    }

    fn retrying_from(
        outcomes: Vec<Attempt>,
        immediate: bool,
        access: Access,
        completion: Option<watch::Sender<()>>,
    ) -> Retrying {
        let supervisor = Supervisor::new(
            Arc::new(|| Box::pin(async { Err(StartFailure::new("not used".to_string())) })),
            Err("refused".to_string()),
            None,
        );
        let access = Arc::new(access);
        let calls = Arc::new(AtomicUsize::new(0));
        let (cancel, cancelled) = watch::channel(());
        let mut tasks = JoinSet::new();
        let mut outcomes = outcomes.into_iter();
        let counter = Arc::clone(&calls);
        spawn(
            &mut tasks,
            Arc::clone(&supervisor),
            Arc::clone(&access),
            cancelled,
            immediate,
            completion,
            move || {
                counter.fetch_add(1, Ordering::Relaxed);
                let outcome = outcomes.next().expect("no scripted outcome left");
                Box::pin(async move { outcome })
            },
        );
        Retrying {
            supervisor,
            access,
            calls,
            cancel,
            tasks,
        }
    }

    impl Retrying {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }

        fn seconds_to_next_retry(&self) -> u64 {
            self.supervisor
                .snapshot()
                .retry
                .expect("a failed server shows its next retry")
                .duration_since(SystemTime::now())
                .unwrap()
                .as_secs_f64()
                .round() as u64
        }
    }

    #[tokio::test(start_paused = true)]
    async fn delays_double_up_to_the_cap_and_the_status_shows_each_one() {
        let mut outcomes: Vec<_> = (0..8)
            .map(|n| Attempt::Failed(format!("down {n}")))
            .collect();
        outcomes.push(Attempt::Done);
        let mut retrying = retrying(outcomes);
        let mut seen = Vec::new();
        for attempt in 1..=8 {
            seen.push(retrying.seconds_to_next_retry());
            while retrying.calls() < attempt {
                tokio::time::advance(Duration::from_millis(500)).await;
            }
            tokio::task::yield_now().await;
            assert_eq!(
                retrying.supervisor.snapshot().failure,
                Some(format!("down {}", attempt - 1))
            );
        }
        assert_eq!(seen, [1, 2, 4, 8, 16, 32, 60, 60]);
        while retrying.calls() < 9 {
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        retrying.tasks.join_next().await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_discovery_runs_at_once_and_its_failure_waits_the_first_delay() {
        let mut retrying = retrying_from(
            vec![Attempt::Failed("down".into()), Attempt::Done],
            true,
            Access::default(),
            None,
        );
        while retrying.calls() < 1 {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        assert_eq!(
            retrying.supervisor.snapshot().failure.as_deref(),
            Some("down")
        );
        assert_eq!(retrying.seconds_to_next_retry(), 1);
        tokio::time::advance(FIRST_DELAY).await;
        retrying.tasks.join_next().await.unwrap().unwrap();
        assert_eq!(retrying.calls(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn finishing_the_first_lazy_read_does_not_start_a_second_attempt() {
        let (access, completion) = Access::deferred();
        let mut retrying = retrying_from(
            vec![Attempt::Failed("down".into()), Attempt::Done],
            true,
            access,
            Some(completion),
        );
        let mut reader = retrying.access.request().unwrap();
        assert!(reader.changed().await.is_err());
        retrying.access.touch();
        tokio::time::advance(FIRST_DELAY / 2).await;
        tokio::task::yield_now().await;
        assert_eq!(
            retrying.calls(),
            1,
            "the first reader forced an extra start"
        );
        assert_eq!(
            retrying.supervisor.snapshot().failure.as_deref(),
            Some("down")
        );
        tokio::time::advance(FIRST_DELAY).await;
        retrying.tasks.join_next().await.unwrap().unwrap();
        assert_eq!(retrying.calls(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_first_access_brings_a_retry_forward() {
        let mut retrying = retrying(vec![Attempt::Failed("again".into()), Attempt::Done]);
        retrying.access.touch();
        retrying.access.touch();
        while retrying.calls() < 1 {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        assert_eq!(
            retrying.supervisor.snapshot().failure.as_deref(),
            Some("again")
        );
        // The failure leaves a delay of two seconds that another access does not shorten.
        retrying.access.touch();
        tokio::time::advance(Duration::from_millis(1900)).await;
        assert_eq!(retrying.calls(), 1);
        tokio::time::advance(Duration::from_millis(100)).await;
        retrying.tasks.join_next().await.unwrap().unwrap();
        assert_eq!(retrying.calls(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_stops_the_wait_without_another_attempt() {
        let mut retrying = retrying(Vec::new());
        tokio::task::yield_now().await;
        retrying.cancel.send_replace(());
        retrying.tasks.join_next().await.unwrap().unwrap();
        assert_eq!(retrying.calls(), 0);
        assert_eq!(retrying.supervisor.snapshot().phase, Phase::Stopped);
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_that_comes_due_after_shutdown_never_starts() {
        let mut retrying = retrying(Vec::new());
        retrying.supervisor.shutdown().await.unwrap();
        tokio::time::advance(FIRST_DELAY).await;
        retrying.tasks.join_next().await.unwrap().unwrap();
        assert_eq!(retrying.calls(), 0);
    }
}
