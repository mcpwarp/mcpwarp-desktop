//! Glue: one run of a child, its bridge attached to an [`Endpoint`]. The
//! endpoint outlives the run; a supervisor starts a new run after an exit.
//! A child that serves HTTP itself runs without either
//! ([`StdioServer::start_web`]).

use std::io;
use std::time::Duration;

use tokio::sync::{oneshot, watch};

use crate::pipe::Bridge;
use crate::process::{ChildProcess, Exit, LaunchSpec, StopTimings};
use crate::{BridgeEvent, Endpoint, EventSink, stderr};

/// How long a dead child's last stdout may take to reach the bridge.
const STDOUT_DRAIN: Duration = Duration::from_millis(200);

/// A grandchild may still hold an output pipe open: stop reading after
/// [`stderr::DRAIN`], so no line lands after `Exited`.
async fn drain(mut task: tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(stderr::DRAIN, &mut task)
        .await
        .is_err()
    {
        task.abort();
        // Resolves once the task is gone, mid-line or not.
        let _ = task.await;
    }
}

/// A running child. Dropping it stops the child gracefully in the
/// background.
pub struct StdioServer {
    pid: u32,
    stop: Option<oneshot::Sender<()>>,
    exit: watch::Receiver<Option<Exit>>,
}

impl StdioServer {
    /// Spawns the child and serves `endpoint` through it. Emits `Spawned`,
    /// stderr lines, and `Exited` once it is gone.
    pub fn start(
        spec: &LaunchSpec,
        endpoint: &Endpoint,
        timings: StopTimings,
        events: EventSink,
    ) -> io::Result<Self> {
        let (mut child, pipes) = ChildProcess::spawn(spec)?;
        let pid = child.pid();
        events(BridgeEvent::Spawned { pid });
        let bridge = Bridge::new(
            pipes.stdout,
            pipes.stdin,
            endpoint.config().clone(),
            events.clone(),
        );
        endpoint.attach(bridge.clone());
        let stderr_task = tokio::spawn(stderr::pump(pipes.stderr, events.clone()));
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (exit_tx, exit_rx) = watch::channel(None);
        tokio::spawn(async move {
            let exit = tokio::select! {
                e = child.wait() => e,
                // Sent, or the handle was dropped: stop either way.
                _ = stop_rx => {
                    bridge.close_input();
                    child.stop(timings).await
                }
                // Stdout closed or a write to stdin failed, but the child
                // lives on: it can't serve, so stop it and let the supervisor
                // restart it.
                () = bridge.closed() => {
                    bridge.close_input();
                    child.stop(timings).await
                }
            };
            let _ = tokio::time::timeout(STDOUT_DRAIN, bridge.closed()).await;
            bridge.close();
            drain(stderr_task).await;
            events(BridgeEvent::Exited(exit.clone()));
            exit_tx.send_replace(Some(exit));
        });
        Ok(Self {
            pid,
            stop: Some(stop_tx),
            exit: exit_rx,
        })
    }

    /// Spawns a child that serves HTTP itself (docs/PHASE3.md §10): no
    /// bridge and no endpoint. Its stdout lines go out as `StdoutNoise`
    /// and its stderr lines as `Stderr`; stdin stays open and unused until
    /// the stop, so a server that quits on EOF keeps running.
    pub fn start_web(
        spec: &LaunchSpec,
        timings: StopTimings,
        events: EventSink,
    ) -> io::Result<Self> {
        let (mut child, pipes) = ChildProcess::spawn(spec)?;
        let pid = child.pid();
        events(BridgeEvent::Spawned { pid });
        let stdout_task = tokio::spawn(stderr::pump_as(
            pipes.stdout,
            events.clone(),
            BridgeEvent::StdoutNoise,
        ));
        let stderr_task = tokio::spawn(stderr::pump(pipes.stderr, events.clone()));
        let stdin = pipes.stdin;
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (exit_tx, exit_rx) = watch::channel(None);
        tokio::spawn(async move {
            let exit = tokio::select! {
                e = child.wait() => e,
                _ = stop_rx => {
                    drop(stdin);
                    child.stop(timings).await
                }
            };
            drain(stdout_task).await;
            drain(stderr_task).await;
            events(BridgeEvent::Exited(exit.clone()));
            exit_tx.send_replace(Some(exit));
        });
        Ok(Self {
            pid,
            stop: Some(stop_tx),
            exit: exit_rx,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Resolves when the child has exited (on its own or stopped).
    pub async fn wait(&mut self) -> Exit {
        let r = self.exit.wait_for(Option::is_some).await;
        match r {
            Ok(e) => e.clone().expect("checked"),
            Err(_) => Exit {
                code: None,
                signal: None,
                uptime: Duration::ZERO,
            },
        }
    }

    /// Graceful stop; returns the exit.
    pub async fn stop(mut self) -> Exit {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        self.wait().await
    }
}
