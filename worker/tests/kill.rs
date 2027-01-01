use std::os::unix::process::ExitStatusExt;
use std::process::Command;

use nix::sys::signal::Signal;
use nix::unistd::{setpgid, Pid};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn test_kill_stops_the_running_job() {
    // `/kill` signals the whole process group, so this test, alone in its binary, gets its own.
    setpgid(Pid::from_raw(0), Pid::from_raw(0)).unwrap();
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let job = tokio::task::spawn_blocking(move || child.wait().unwrap());
    let (kill_tx, kill_rx) = tokio::sync::mpsc::unbounded_channel();
    kill_tx.send(()).unwrap();
    let kill = CancellationToken::new();

    let status = janitor_worker::wait_for_job(job, kill_rx, &kill)
        .await
        .unwrap();

    assert_eq!(status.signal(), Some(Signal::SIGTERM as i32));
    assert!(kill.is_cancelled());
    assert!(kill_tx.send(()).is_err());
}
