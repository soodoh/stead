//! A holder's child process, as `holders_list` tells of it.

use std::io;

use crate::harnesses::incompatible::children;

/// A process that hasn't ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Process {
    pub pid: u32,
    /// Its command line.
    pub command: String,
    /// The memory it has resident.
    pub rss_bytes: u64,
}

/// The child of the holder `holder`, which has one until that ends.
pub(super) fn child_of(holder: u32) -> io::Result<Option<Process>> {
    let holder = libc::pid_t::try_from(holder).map_err(io::Error::other)?;
    for pid in children(holder)? {
        if let Ok(pid) = u32::try_from(pid)
            && let Some(process) = read(pid)?
        {
            return Ok(Some(process));
        }
    }
    Ok(None)
}

/// The process `pid`, unless it has ended.
#[cfg(target_os = "linux")]
fn read(pid: u32) -> io::Result<Option<Process>> {
    // One that ended meanwhile has nothing left to read.
    let file = |name: &str| std::fs::read(format!("/proc/{pid}/{name}")).ok();
    let (Some(status), Some(command)) = (file("status"), file("cmdline")) else {
        return Ok(None);
    };
    let status = String::from_utf8_lossy(&status);
    let field = |name: &str| {
        let line = status.lines().find_map(|line| line.strip_prefix(name))?;
        line.split_whitespace().next()
    };
    // A zombie has ended.
    if field("State:") == Some("Z") {
        return Ok(None);
    }
    let command = command
        .split(|&byte| byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    let resident = field("VmRSS:").and_then(|kib| kib.parse::<u64>().ok());
    Ok(Some(Process {
        pid,
        command,
        rss_bytes: resident.unwrap_or(0) * 1024,
    }))
}

/// The process `pid`, unless it has ended.
#[cfg(not(target_os = "linux"))]
fn read(pid: u32) -> io::Result<Option<Process>> {
    // It fails for a process that has ended, and prints nothing.
    let output = std::process::Command::new("/bin/ps")
        .args(["-ww", "-o", "rss=,state=,command=", "-p", &pid.to_string()])
        .output()?;
    Ok(parse_ps(pid, &String::from_utf8_lossy(&output.stdout)))
}

/// What `ps -o rss=,state=,command=` prints of the process `pid`, with `rss` in KiB.
#[cfg(any(not(target_os = "linux"), test))]
fn parse_ps(pid: u32, printed: &str) -> Option<Process> {
    let (resident, rest) = printed.trim().split_once(char::is_whitespace)?;
    let (state, command) = rest.trim_start().split_once(char::is_whitespace)?;
    let resident: u64 = resident.parse().ok()?;
    (!state.starts_with('Z')).then(|| Process {
        pid,
        command: command.trim_start().to_owned(),
        rss_bytes: resident * 1024,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_output_gives_a_process_that_has_not_ended() {
        assert_eq!(
            parse_ps(42, "     8 S+   claude -p  --verbose\n"),
            Some(Process {
                pid: 42,
                command: "claude -p  --verbose".to_owned(),
                rss_bytes: 8 * 1024,
            })
        );
        assert_eq!(parse_ps(43, "     0 Z    (claude)\n"), None);
        assert_eq!(parse_ps(44, ""), None);
    }
}
