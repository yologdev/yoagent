//! A child process that leads its own process group, and killing that group
//! safely.
//!
//! A command started with `process_group(0)` leads a group whose id is the
//! command's own process id. Everything the command starts stays in the
//! group unless it leaves on purpose, so killing the group takes a launcher's
//! children with it. The id is only safe to signal while the leader has not
//! been collected (waited for): once it has, the system may hand the same
//! number to an unrelated process or group.
//!
//! These two functions are what yoagent's own MCP stdio transport uses
//! ([`StdioOptions::own_process_group`](crate::mcp::StdioOptions::own_process_group)),
//! public so that a crate starting processes for an agent (a plugin host)
//! follows the same rules instead of copying them. Unix only.

/// Where a process-group leader stands, as [`leader`] sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Leader {
    /// The process is still running.
    Running,
    /// The process has exited and has not been collected: its id, and so its
    /// group's id, is still held.
    Exited,
}

/// The child process `pid` of this process, looked at **without collecting
/// it** (`waitid` with `WNOWAIT`), so its id stays held.
///
/// `None` when `pid` is not a child this process can still wait for: it was
/// already collected, it never was a child, or the process ignores
/// `SIGCHLD` (the system then collects children itself).
///
/// Never blocks.
pub fn leader(pid: u32) -> Option<Leader> {
    let pid = libc::id_t::try_from(pid).ok()?;
    // SAFETY: `info` is a zeroed `siginfo_t` we own, written by `waitid`
    // only; `WNOWAIT` leaves a zombie for its owner to collect, `WNOHANG`
    // never blocks. `si_signo` stays 0 while the child runs (the struct
    // was zeroed; some systems do not fill it then) and is SIGCHLD once
    // it has exited.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let ok = libc::waitid(
            libc::P_PID,
            pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) == 0;
        if !ok {
            let e = std::io::Error::last_os_error();
            // ECHILD: not a child of ours (any more), the expected answer.
            if e.raw_os_error() != Some(libc::ECHILD) {
                tracing::debug!(pid, "looking at a process-group leader: {e}");
            }
        }
        ok.then_some(if info.si_signo == libc::SIGCHLD {
            Leader::Exited
        } else {
            Leader::Running
        })
    }
}

/// Kill (`SIGKILL`) the process group led by this process's child `pid`,
/// if that child is still this process's to wait for — running, or exited
/// and not yet collected ([`leader`] answers `Some`).
///
/// `Ok(true)`: the group was signalled, or was already empty. `Ok(false)`:
/// `pid` is no longer this process's uncollected child, so nothing was
/// signalled — its number may belong to something else by now. `Err`: the
/// system refused the signal; macOS does so (`EPERM`) for a group that holds
/// nothing but its exited leader, where there was nothing left to kill.
///
/// The caller must make sure nothing collects the child between this
/// function's look and its signal: hold the lock that guards the child
/// handle, and do not call `wait` / `try_wait` on it concurrently.
pub fn kill(pid: u32) -> std::io::Result<bool> {
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return Ok(false);
    };
    if leader(pid).is_none() {
        return Ok(false);
    }
    // SAFETY: `killpg` takes two integers and touches no memory of ours.
    // The leader is ours and uncollected (just asked): the id is still its
    // group's.
    if unsafe { libc::killpg(pgid, libc::SIGKILL) } == -1 {
        let e = std::io::Error::last_os_error();
        // ESRCH: the group is already gone.
        if e.raw_os_error() != Some(libc::ESRCH) {
            return Err(e);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    #[test]
    fn a_leader_is_seen_running_then_exited_and_never_after_it_is_collected() {
        let mut child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        assert_eq!(leader(pid), Some(Leader::Running));
        assert!(kill(pid).unwrap());
        // Killed but not collected: seen as exited, however often asked.
        let mut state = leader(pid);
        for _ in 0..500 {
            if state == Some(Leader::Exited) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            state = leader(pid);
        }
        assert_eq!(state, Some(Leader::Exited));
        assert_eq!(leader(pid), Some(Leader::Exited));
        // An exited, uncollected leader's group may still be signalled.
        // macOS answers EPERM for a group holding nothing but that zombie.
        match kill(pid) {
            Ok(true) => {}
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => {}
            other => panic!("unexpected: {other:?}"),
        }
        child.wait().unwrap();
        // Collected: no longer ours, and nothing is signalled.
        assert_eq!(leader(pid), None);
        assert!(!kill(pid).unwrap());
    }

    #[test]
    fn a_process_that_is_not_a_child_is_left_alone() {
        // This process itself is nobody's child here.
        assert_eq!(leader(std::process::id()), None);
        assert!(!kill(std::process::id()).unwrap());
    }
}
