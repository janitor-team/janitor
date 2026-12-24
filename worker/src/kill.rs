//! Stopping the processes of a run in progress.

use nix::sys::signal::Signal;
use nix::unistd::Pid;
use std::collections::HashMap;

/// Parent pid from the contents of a `/proc/<pid>/stat` file.
fn parse_ppid(stat: &str) -> Option<i32> {
    // The command name is in parentheses and can contain spaces and
    // parentheses itself, so look past the last closing one.
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_ascii_whitespace().nth(1)?.parse().ok()
}

/// Pids of all descendants of `root`, parents before their children.
pub fn descendants(root: Pid) -> std::io::Result<Vec<Pid>> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let stat = match std::fs::read_to_string(entry.path().join("stat")) {
            Ok(stat) => stat,
            // The process went away while we were looking.
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(nix::libc::ESRCH) =>
            {
                continue
            }
            Err(e) => return Err(e),
        };
        let ppid = parse_ppid(&stat).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unable to parse /proc/{}/stat: {:?}", pid, stat),
            )
        })?;
        children.entry(ppid).or_default().push(pid);
    }

    let mut found = Vec::new();
    let mut todo = vec![root.as_raw()];
    while let Some(pid) = todo.pop() {
        for child in children.remove(&pid).unwrap_or_default() {
            found.push(Pid::from_raw(child));
            todo.push(child);
        }
    }
    Ok(found)
}

/// Send `signal` to all descendants of `root`, returning how many there were.
///
/// Processes that have been reparented away from `root`, such as daemons,
/// are not found.
pub fn signal_descendants(root: Pid, signal: Signal) -> std::io::Result<usize> {
    let pids = descendants(root)?;
    for pid in &pids {
        match nix::sys::signal::kill(*pid, signal) {
            // Already gone.
            Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(pids.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn test_parse_ppid() {
        assert_eq!(parse_ppid("12 (sleep) S 7 12 7 0 -1"), Some(7));
        assert_eq!(parse_ppid("12 (a) b) c) R 1 12 7 0 -1"), Some(1));
        assert_eq!(parse_ppid("12 sleep"), None);
    }

    #[test]
    fn test_signal_descendants() {
        let mut shell = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 600 & echo started; wait $!")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut started = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(shell.stdout.take().unwrap()),
            &mut started,
        )
        .unwrap();
        assert_eq!(started, "started\n");

        let root = Pid::from_raw(shell.id() as i32);
        assert_eq!(signal_descendants(root, Signal::SIGTERM).unwrap(), 1);
        // The shell itself was not signalled; it reports how its child died.
        assert_eq!(shell.wait().unwrap().code(), Some(143));

        let me = Pid::from_raw(std::process::id() as i32);
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        assert!(descendants(me)
            .unwrap()
            .contains(&Pid::from_raw(child.id() as i32)));
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(9));
    }
}
