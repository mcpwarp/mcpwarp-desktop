//! The "new version available" notice. One task per app run while the
//! setting is on: a check [`FIRST_CHECK`] after it starts, then [`EVERY`]
//! after GitHub answered or [`RETRY`] after a check that couldn't find out
//! (`mcpwarp_core::update`; failures are quiet). The timers count time the
//! app is running and awake. Turning the setting off aborts the task and
//! clears a shown notice; turning it on starts a fresh task.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mcpwarp_core::update::{self, Checked, Update};
use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tokio::task::JoinHandle;

use crate::events;

const FIRST_CHECK: Duration = Duration::from_secs(30);
const EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// After a failure: at launch the network may not be up yet.
const RETRY: Duration = Duration::from_secs(60 * 60);

/// What `snapshot` carries, `update_check_set` returns and
/// `update:changed` sends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpdateView {
    pub enabled: bool,
    pub available: Option<Update>,
}

#[derive(Default)]
struct Inner {
    /// Running exactly while the setting is on.
    task: Option<JoinHandle<()>>,
    available: Option<Update>,
    /// Bumped by every start and stop, so an aborted task that already had
    /// its answer can't bring a notice back.
    generation: u64,
}

impl Inner {
    fn view(&self) -> UpdateView {
        UpdateView {
            enabled: self.task.is_some(),
            available: self.available.clone(),
        }
    }
}

#[derive(Default)]
pub struct UpdateCheck(Arc<Mutex<Inner>>);

impl UpdateCheck {
    pub fn view(&self) -> UpdateView {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).view()
    }

    /// Starts or stops checking for a release newer than this app, at
    /// GitHub or `MCPWARP_RELEASES_URL`; changes go out as `update:changed`.
    pub fn set(&self, app: &AppHandle, enabled: bool) -> UpdateView {
        let url = update::releases_url(|k| std::env::var(k).ok());
        let current = app.package_info().version.to_string();
        let app = app.clone();
        self.toggle(
            enabled,
            move || {
                let (url, current) = (url.clone(), current.clone());
                async move { update::check(&url, &current).await }
            },
            move |view| {
                let _ = app.emit(events::UPDATE_CHANGED, view);
            },
        )
    }

    /// `publish` gets the view whenever it changes.
    fn toggle<C, F, P>(&self, enabled: bool, check: C, publish: P) -> UpdateView
    where
        C: Fn() -> F + Send + 'static,
        F: Future<Output = Checked> + Send + 'static,
        P: Fn(&UpdateView) + Send + Sync + 'static,
    {
        let publish = Arc::new(publish);
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.view();
        if enabled && inner.task.is_none() {
            inner.generation += 1;
            // Tokio's, not Tauri's: callers are on Tauri's runtime, tests on
            // their own paused one.
            inner.task = Some(tokio::spawn(run(
                self.0.clone(),
                inner.generation,
                check,
                publish.clone(),
            )));
        } else if !enabled && let Some(task) = inner.task.take() {
            inner.generation += 1;
            task.abort();
            inner.available = None;
        }
        let after = inner.view();
        if after != before {
            publish(&after);
        }
        after
    }
}

async fn run<C, F, P>(inner: Arc<Mutex<Inner>>, generation: u64, check: C, publish: Arc<P>)
where
    C: Fn() -> F,
    F: Future<Output = Checked>,
    P: Fn(&UpdateView),
{
    let mut wait = FIRST_CHECK;
    loop {
        tokio::time::sleep(wait).await;
        let checked = check().await;
        wait = if checked == Checked::Failed {
            RETRY
        } else {
            EVERY
        };
        let Checked::Newer(found) = checked else {
            continue;
        };
        let mut now = inner.lock().unwrap_or_else(|e| e.into_inner());
        if now.generation != generation || now.available.as_ref() == Some(&found) {
            continue;
        }
        tracing::info!(version = found.version, "a newer mcpwarp is out");
        now.available = Some(found);
        publish(&now.view());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::sleep;

    const SECOND: Duration = Duration::from_secs(1);

    fn newer(version: &str) -> Checked {
        Checked::Newer(Update {
            version: version.into(),
            url: format!("https://example.invalid/v{version}"),
        })
    }

    type Published = Arc<Mutex<Vec<UpdateView>>>;

    fn recorder() -> (Published, impl Fn(&UpdateView) + Send + Sync + 'static) {
        let log = Published::default();
        let sink = log.clone();
        (log, move |v: &UpdateView| {
            sink.lock().unwrap().push(v.clone())
        })
    }

    /// Answers `answers` in turn, then `NotNewer`; counts its calls.
    fn scripted(
        answers: impl IntoIterator<Item = Checked>,
    ) -> (
        Arc<AtomicUsize>,
        impl Fn() -> std::future::Ready<Checked> + Send + 'static,
    ) {
        let calls = Arc::new(AtomicUsize::new(0));
        let queue = Mutex::new(answers.into_iter().collect::<VecDeque<_>>());
        let counter = calls.clone();
        let check = move || {
            counter.fetch_add(1, Ordering::SeqCst);
            std::future::ready(
                queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Checked::NotNewer),
            )
        };
        (calls, check)
    }

    fn calls(c: &AtomicUsize) -> usize {
        c.load(Ordering::SeqCst)
    }

    fn found(views: &Published) -> Vec<String> {
        views
            .lock()
            .unwrap()
            .iter()
            .filter_map(|v| v.available.as_ref().map(|u| u.version.clone()))
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_check_waits_then_publishes_a_newer_version() {
        let u = UpdateCheck::default();
        let (log, publish) = recorder();
        let (n, check) = scripted([newer("0.2.0")]);
        let view = u.toggle(true, check, publish);
        assert_eq!(
            view,
            UpdateView {
                enabled: true,
                available: None
            }
        );
        sleep(FIRST_CHECK - SECOND).await;
        assert_eq!(calls(&n), 0);
        sleep(2 * SECOND).await;
        assert_eq!(calls(&n), 1);
        assert_eq!(u.view().available.unwrap().version, "0.2.0");
        assert_eq!(log.lock().unwrap().last(), Some(&u.view()));
        assert_eq!(found(&log), ["0.2.0"]);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_newer_publishes_nothing_and_waits_a_day() {
        let u = UpdateCheck::default();
        let (log, publish) = recorder();
        let (n, check) = scripted([Checked::NotNewer]);
        u.toggle(true, check, publish);
        sleep(FIRST_CHECK + SECOND).await;
        assert_eq!(calls(&n), 1);
        assert_eq!(log.lock().unwrap().len(), 1, "only the switch turning on");
        sleep(EVERY - 2 * SECOND).await;
        assert_eq!(calls(&n), 1);
        sleep(2 * SECOND).await;
        assert_eq!(calls(&n), 2);
        assert!(found(&log).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_check_is_retried_after_an_hour() {
        let u = UpdateCheck::default();
        let (log, publish) = recorder();
        let (n, check) = scripted([Checked::Failed, newer("0.2.0")]);
        u.toggle(true, check, publish);
        sleep(FIRST_CHECK + SECOND).await;
        assert_eq!(calls(&n), 1);
        sleep(RETRY - 2 * SECOND).await;
        assert_eq!(calls(&n), 1);
        sleep(2 * SECOND).await;
        assert_eq!(calls(&n), 2);
        assert_eq!(found(&log), ["0.2.0"]);
    }

    #[tokio::test(start_paused = true)]
    async fn turning_off_during_a_check_drops_its_result() {
        let u = UpdateCheck::default();
        let (log, publish) = recorder();
        let gate = Arc::new(tokio::sync::Notify::new());
        let started = Arc::new(AtomicUsize::new(0));
        let check = {
            let (gate, started) = (gate.clone(), started.clone());
            move || {
                started.fetch_add(1, Ordering::SeqCst);
                let gate = gate.clone();
                async move {
                    gate.notified().await;
                    newer("0.2.0")
                }
            }
        };
        u.toggle(true, check, publish);
        sleep(FIRST_CHECK + SECOND).await;
        assert_eq!(calls(&started), 1, "the check is in flight");
        let off = u.toggle(false, scripted([]).1, |_: &UpdateView| {});
        assert!(!off.enabled);
        gate.notify_waiters();
        sleep(EVERY).await;
        assert_eq!(u.view().available, None);
        assert!(found(&log).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_from_before_a_toggle_never_publishes() {
        let u = UpdateCheck::default();
        u.toggle(true, scripted([]).1, |_: &UpdateView| {});
        let stale = u.0.lock().unwrap().generation;
        u.toggle(false, scripted([]).1, |_: &UpdateView| {});
        // The aborted task's loop, had it got its answer anyway.
        let (log, publish) = recorder();
        let (n, check) = scripted([newer("0.2.0")]);
        let still_running = tokio::time::timeout(
            FIRST_CHECK + SECOND,
            run(u.0.clone(), stale, check, Arc::new(publish)),
        )
        .await;
        assert!(still_running.is_err());
        assert_eq!(calls(&n), 1);
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(u.view().available, None);
    }

    #[tokio::test(start_paused = true)]
    async fn off_then_on_starts_over() {
        let u = UpdateCheck::default();
        let (log, publish) = recorder();
        let (old, check) = scripted([newer("0.2.0")]);
        u.toggle(true, check, publish);
        sleep(10 * SECOND).await;
        let (log2, publish2) = recorder();
        u.toggle(false, scripted([]).1, publish2);
        let (n, check) = scripted([newer("0.3.0")]);
        let (log3, publish3) = recorder();
        u.toggle(true, check, publish3);
        // Past when the old task would have checked; the new one waits its own delay.
        sleep(FIRST_CHECK - 5 * SECOND).await;
        assert_eq!((calls(&old), calls(&n)), (0, 0));
        sleep(10 * SECOND).await;
        assert_eq!((calls(&old), calls(&n)), (0, 1));
        assert!(found(&log).is_empty());
        assert!(found(&log2).is_empty());
        assert_eq!(found(&log3), ["0.3.0"]);
    }

    #[tokio::test(start_paused = true)]
    async fn turning_off_clears_the_notice() {
        let u = UpdateCheck::default();
        let (_, publish) = recorder();
        let (_, check) = scripted([newer("0.2.0")]);
        u.toggle(true, check, publish);
        sleep(FIRST_CHECK + SECOND).await;
        assert!(u.view().available.is_some());
        let (log, publish) = recorder();
        let off = u.toggle(false, scripted([]).1, publish);
        let cleared = UpdateView {
            enabled: false,
            available: None,
        };
        assert_eq!(off, cleared);
        assert_eq!(u.view(), cleared);
        assert_eq!(*log.lock().unwrap(), [cleared]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_same_release_again_is_not_sent_again() {
        let u = UpdateCheck::default();
        let (log, publish) = recorder();
        let (n, check) = scripted([newer("0.2.0"), newer("0.2.0"), newer("0.3.0")]);
        u.toggle(true, check, publish);
        sleep(FIRST_CHECK + SECOND).await;
        sleep(EVERY).await;
        assert_eq!(calls(&n), 2);
        assert_eq!(found(&log), ["0.2.0"]);
        sleep(EVERY).await;
        assert_eq!(found(&log), ["0.2.0", "0.3.0"]);
    }
}
