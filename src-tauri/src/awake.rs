//! "Keep this computer awake": an idle-sleep assertion held on a dedicated
//! thread. On Windows the assertion belongs to the thread that made it, so
//! it must be created and released on one long-lived thread, never on a
//! pool thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use tokio::sync::oneshot;

/// The assertion is held only while all three hold.
pub fn should_hold(enabled: bool, signed_in: bool, traffic_stopped: bool) -> bool {
    enabled && signed_in && !traffic_stopped
}

enum Msg {
    Hold(oneshot::Sender<Result<(), String>>),
    Release(oneshot::Sender<()>),
}

/// Owns the assertion thread. The thread exits when this is dropped.
pub struct Awake {
    tx: mpsc::Sender<Msg>,
    held: AtomicBool,
}

impl Default for Awake {
    fn default() -> Self {
        Self::new()
    }
}

impl Awake {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<Msg>();
        let spawned = std::thread::Builder::new()
            .name("keep-awake".into())
            .spawn(move || {
                let mut current: Option<keepawake::KeepAwake> = None;
                while let Ok(msg) = rx.recv() {
                    match msg {
                        Msg::Hold(reply) => {
                            let r = match current {
                                Some(_) => Ok(()),
                                None => keepawake::Builder::default()
                                    .display(false)
                                    .idle(true)
                                    .sleep(true)
                                    .reason("Keeping your MCP servers reachable")
                                    .app_name("mcpwarp")
                                    .app_reverse_domain("io.mcpwarp.desktop")
                                    .create()
                                    .map(|a| current = Some(a))
                                    .map_err(|e| e.to_string()),
                            };
                            let _ = reply.send(r);
                        }
                        Msg::Release(reply) => {
                            current = None;
                            let _ = reply.send(());
                        }
                    }
                }
            });
        if let Err(e) = spawned {
            tracing::error!(error = %e, "could not start the keep-awake thread");
        }
        Self {
            tx,
            held: AtomicBool::new(false),
        }
    }

    pub fn is_held(&self) -> bool {
        self.held.load(Ordering::SeqCst)
    }

    fn send(&self, msg: Msg) -> bool {
        self.tx.send(msg).is_ok()
    }

    /// Takes the assertion if it is not held yet.
    pub async fn hold(&self) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        if !self.send(Msg::Hold(reply)) {
            return Err("the keep-awake thread is not running".into());
        }
        let r = rx
            .await
            .unwrap_or_else(|_| Err("the keep-awake thread stopped".into()));
        self.held.store(r.is_ok(), Ordering::SeqCst);
        r
    }

    /// Lets the computer sleep again. A no-op if nothing is held.
    pub async fn release(&self) {
        let (reply, rx) = oneshot::channel();
        if self.send(Msg::Release(reply)) {
            let _ = rx.await;
        }
        self.held.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_only_when_on_signed_in_and_serving() {
        let table = [
            // enabled, signed_in, stopped => hold
            (false, false, false, false),
            (false, false, true, false),
            (false, true, false, false),
            (false, true, true, false),
            (true, false, false, false),
            (true, false, true, false),
            (true, true, false, true),
            (true, true, true, false),
        ];
        for (enabled, signed_in, stopped, want) in table {
            assert_eq!(
                should_hold(enabled, signed_in, stopped),
                want,
                "enabled={enabled} signed_in={signed_in} stopped={stopped}"
            );
        }
    }
}
