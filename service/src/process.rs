//! Stopping child processes that are no longer wanted.

use nix::sys::signal::{kill, killpg, Signal};
use nix::unistd::Pid;
use std::time::Duration;
use tokio::process::Child;

/// How to stop a child process that is still running: send it SIGTERM,
/// give it `term_timeout` to exit, then send it SIGKILL and wait up to
/// `kill_timeout` for it to go.
#[derive(Debug, Clone, Copy)]
pub struct Termination {
    /// What the child is, for log messages.
    pub name: &'static str,
    /// Signal the child's process group instead of only the child. The
    /// child must lead its own group (`Command::process_group(0)`).
    pub process_group: bool,
    /// How long the child gets to exit after SIGTERM.
    pub term_timeout: Duration,
    /// How long to wait for the child to go after SIGKILL.
    pub kill_timeout: Duration,
}

impl Termination {
    /// Stop `child` if it is still running. SIGTERM is sent before this
    /// returns, so it is not lost if the runtime shuts down. Waiting and
    /// SIGKILL happen in a task on the current tokio runtime.
    pub fn stop(self, mut child: Child) {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        let Some(pid) = child.id() else {
            return;
        };
        self.signal(pid, Signal::SIGTERM);
        tokio::spawn(async move { self.reap(child, pid).await });
    }

    /// Send `signal` to the child or its group. A child that is already
    /// gone (ESRCH) is fine, other errors are logged.
    fn signal(&self, pid: u32, signal: Signal) {
        let pid = Pid::from_raw(pid as i32);
        let result = if self.process_group {
            killpg(pid, signal)
        } else {
            kill(pid, signal)
        };
        match result {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
            Err(e) => log::warn!("{}: failed to send {} to {}: {}", self.name, signal, pid, e),
        }
    }

    async fn reap(self, mut child: Child, pid: u32) {
        if tokio::time::timeout(self.term_timeout, child.wait())
            .await
            .is_ok()
        {
            return;
        }
        self.signal(pid, Signal::SIGKILL);
        if tokio::time::timeout(self.kill_timeout, child.wait())
            .await
            .is_err()
        {
            log::warn!(
                "{} {} still alive {}s after SIGKILL",
                self.name,
                pid,
                self.kill_timeout.as_secs()
            );
        }
    }
}

/// Scope guard that stops its child with [`Termination::stop`] when it
/// is dropped, for example when the future that owns it is cancelled.
/// It must be dropped inside a tokio runtime.
pub struct StopOnDrop {
    child: Option<Child>,
    termination: Termination,
}

impl StopOnDrop {
    pub fn new(child: Child, termination: Termination) -> Self {
        Self {
            child: Some(child),
            termination,
        }
    }

    pub fn child(&mut self) -> &mut Child {
        self.child.as_mut().expect("only taken on drop")
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            self.termination.stop(child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    const TERMINATION: Termination = Termination {
        name: "test child",
        process_group: false,
        term_timeout: Duration::from_secs(1),
        kill_timeout: Duration::from_secs(5),
    };

    type Lines = tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>;

    /// Start `sh -c script`, in its own process group if `group` is set,
    /// and return it with its first line and the rest of its output.
    async fn start(script: &str, group: bool) -> (Child, String, Lines) {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", script]).stdout(Stdio::piped());
        if group {
            command.process_group(0);
        }
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(stdout));
        let line = lines.next_line().await.unwrap().unwrap();
        (child, line, lines)
    }

    fn running(pid: Pid) -> bool {
        kill(pid, None).is_ok()
    }

    /// Wait up to `limit` for `pid` to be gone. SIGKILL it if it is not.
    async fn gone_within(pid: Pid, limit: Duration) -> bool {
        let deadline = std::time::Instant::now() + limit;
        while std::time::Instant::now() < deadline {
            if !running(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = kill(pid, Signal::SIGKILL);
        false
    }

    fn pid_of(child: &Child) -> Pid {
        Pid::from_raw(child.id().unwrap() as i32)
    }

    #[tokio::test]
    async fn test_dropped_child_gets_sigterm() {
        let (child, _, mut lines) = start(
            "trap 'echo term; exit 0' TERM; echo ready; while :; do sleep 0.05; done",
            false,
        )
        .await;
        let pid = pid_of(&child);
        drop(StopOnDrop::new(child, TERMINATION));
        // The trap only runs for SIGTERM, and before the SIGKILL that
        // follows `term_timeout` later.
        let line = tokio::time::timeout(TERMINATION.term_timeout, lines.next_line()).await;
        assert_eq!(line.unwrap().unwrap().as_deref(), Some("term"));
        assert!(gone_within(pid, TERMINATION.term_timeout).await);
    }

    #[tokio::test]
    async fn test_child_ignoring_sigterm_is_killed_after_term_timeout() {
        let (child, _, _lines) = start("trap '' TERM; echo ready; exec sleep 30", false).await;
        let pid = pid_of(&child);
        drop(StopOnDrop::new(child, TERMINATION));
        tokio::time::sleep(TERMINATION.term_timeout / 2).await;
        assert!(running(pid), "killed before term_timeout");
        assert!(gone_within(pid, TERMINATION.term_timeout * 2).await);
    }

    #[tokio::test]
    async fn test_process_group_reaches_grandchildren() {
        let (child, grandchild, _lines) =
            start("sleep 30 & echo $!; while :; do sleep 0.05; done", true).await;
        let pid = pid_of(&child);
        let grandchild = Pid::from_raw(grandchild.parse().unwrap());
        drop(StopOnDrop::new(
            child,
            Termination {
                process_group: true,
                ..TERMINATION
            },
        ));
        assert!(gone_within(pid, TERMINATION.term_timeout).await);
        assert!(gone_within(grandchild, TERMINATION.term_timeout).await);
    }

    #[tokio::test]
    async fn test_without_process_group_only_the_child_is_signalled() {
        let (child, grandchild, _lines) =
            start("sleep 30 & echo $!; while :; do sleep 0.05; done", true).await;
        let pid = pid_of(&child);
        let grandchild = Pid::from_raw(grandchild.parse().unwrap());
        drop(StopOnDrop::new(child, TERMINATION));
        assert!(gone_within(pid, TERMINATION.term_timeout).await);
        assert!(running(grandchild));
        let _ = kill(grandchild, Signal::SIGKILL);
    }
}
