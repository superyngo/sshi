//! Cancelling a running `run` / `exec`: Esc in the TUI, Ctrl-C on the CLI (B96).

use std::sync::Arc;

use tokio::sync::watch;

/// Shared by an operation and whoever may cancel it.
#[derive(Debug, Clone)]
pub struct CancelFlag {
    flag: Arc<watch::Sender<bool>>,
    /// Whether [`CancelFlag::arm`] listens for Ctrl-C (CLI only).
    ctrl_c: bool,
}

impl Default for CancelFlag {
    fn default() -> Self {
        Self {
            flag: Arc::new(watch::Sender::new(false)),
            ctrl_c: false,
        }
    }
}

impl CancelFlag {
    /// A flag that Ctrl-C sets once [`CancelFlag::arm`] has been called.
    pub fn on_ctrl_c() -> Self {
        Self {
            ctrl_c: true,
            ..Self::default()
        }
    }

    pub fn cancel(&self) {
        self.flag.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.flag.borrow()
    }

    /// Resolves once cancelled.
    pub async fn cancelled(&self) {
        // Cannot fail: `self` keeps the sender alive.
        let _ = self.flag.subscribe().wait_for(|c| *c).await;
    }

    /// Start listening for Ctrl-C: the first one cancels, a second one quits
    /// at once. Call it once connected, so that Ctrl-C at a password prompt
    /// still just quits.
    pub fn arm(&self) {
        if !self.ctrl_c {
            return;
        }
        let flag = self.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                flag.cancel();
                if tokio::signal::ctrl_c().await.is_ok() {
                    std::process::exit(130);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B96: a clone sees the cancel, including one that happened before it waits.
    #[tokio::test]
    async fn cancel_reaches_clones_and_late_waiters() {
        let flag = CancelFlag::default();
        let other = flag.clone();
        assert!(!other.is_cancelled());
        flag.cancel();
        assert!(other.is_cancelled());
        other.cancelled().await;
    }
}
