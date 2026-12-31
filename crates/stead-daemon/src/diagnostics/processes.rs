//! The processes of this machine, as far as the holders' children are concerned.

use std::io;

/// A process that hasn't ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Process {
    pub pid: u32,
    pub parent: u32,
    /// Its command line.
    pub command: String,
    /// The memory it has resident.
    pub rss_bytes: u64,
}

/// Every process that there is now.
#[cfg(target_os = "linux")]
pub(super) fn all() -> io::Result<Vec<Process>> {
    let mut processes = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let name = entry?.file_name();
        if let Some(pid) = name.to_str().and_then(|name| name.parse().ok()) {
            // One that ended meanwhile has nothing left to read.
            processes.extend(read(pid));
        }
    }
    Ok(processes)
}

#[cfg(target_os = "linux")]
fn read(pid: u32) -> Option<Process> {
    let file = |name: &str| std::fs::read(format!("/proc/{pid}/{name}")).ok();
    let status = file("status")?;
    let status = String::from_utf8_lossy(&status);
    let field = |name: &str| {
        let line = status.lines().find_map(|line| line.strip_prefix(name))?;
        line.split_whitespace().next()
    };
    // A zombie has ended.
    if field("State:")? == "Z" {
        return None;
    }
    let command = file("cmdline")?;
    let command = command
        .split(|&byte| byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    let resident = field("VmRSS:").and_then(|kib| kib.parse::<u64>().ok());
    Some(Process {
        pid,
        parent: field("PPid:")?.parse().ok()?,
        command,
        rss_bytes: resident.unwrap_or(0) * 1024,
    })
}

/// Every process that there is now.
#[cfg(not(target_os = "linux"))]
pub(super) fn all() -> io::Result<Vec<Process>> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-axww", "-o", "pid=,ppid=,rss=,state=,command="])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!("`ps` failed: {}", output.status)));
    }
    Ok(parse_ps(&String::from_utf8_lossy(&output.stdout)))
}

/// What `ps -o pid=,ppid=,rss=,state=,command=` prints, with `rss` in KiB.
#[cfg(any(not(target_os = "linux"), test))]
fn parse_ps(printed: &str) -> Vec<Process> {
    let next = |line: &mut &str| {
        let (field, rest) = line.trim_start().split_once(char::is_whitespace)?;
        let field = field.to_owned();
        *line = rest;
        Some(field)
    };
    let process = |mut line: &str| {
        let pid = next(&mut line)?.parse().ok()?;
        let parent = next(&mut line)?.parse().ok()?;
        let resident: u64 = next(&mut line)?.parse().ok()?;
        let is_zombie = next(&mut line)?.starts_with('Z');
        (!is_zombie).then(|| Process {
            pid,
            parent,
            command: line.trim().to_owned(),
            rss_bytes: resident * 1024,
        })
    };
    printed.lines().filter_map(process).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_output_gives_each_process_that_has_not_ended() {
        let printed = "    1     0   1024 Ss   /sbin/launchd\n  \
                       42     1      8 S+   claude -p  --verbose\n  \
                       43     1      0 Z    (claude)\n";
        let process = |pid, parent, kib: u64, command: &str| Process {
            pid,
            parent,
            command: command.to_owned(),
            rss_bytes: kib * 1024,
        };
        assert_eq!(
            parse_ps(printed),
            [
                process(1, 0, 1024, "/sbin/launchd"),
                process(42, 1, 8, "claude -p  --verbose"),
            ]
        );
    }
}
