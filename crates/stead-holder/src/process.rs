//! What a running process is called and where it is, as far as a PTY holder's reports need it.

use std::path::PathBuf;

/// A process that is still running.
pub(crate) struct Process {
    pub name: String,
    /// Its working directory, unless that is gone or can't be read.
    pub directory: Option<PathBuf>,
}

/// The process that leads the process group `group`, or another one in it when the leader has
/// ended, as in `cat file | less`.
pub(crate) fn in_group(group: libc::pid_t) -> Option<Process> {
    os::describe(group, group).or_else(|| {
        os::candidates(group)
            .into_iter()
            .find_map(|pid| os::describe(pid, group))
    })
}

#[cfg(target_os = "linux")]
mod os {
    use std::fs;
    use std::os::unix::ffi::OsStrExt;

    use super::Process;

    /// The process `pid`, when it runs and is in `group`.
    pub fn describe(pid: libc::pid_t, group: libc::pid_t) -> Option<Process> {
        // `pid (name) state parent group ...`, where the name can hold anything.
        let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
        let stat = String::from_utf8_lossy(&stat);
        let (before, after) = stat.rsplit_once(')')?;
        let (_, name) = before.split_once('(')?;
        let mut fields = after.split_ascii_whitespace();
        let state = fields.next()?;
        let its_group = fields.nth(1)?.parse::<libc::pid_t>().ok()?;
        if its_group != group || matches!(state, "Z" | "X") {
            return None;
        }
        let directory = fs::read_link(format!("/proc/{pid}/cwd"))
            .ok()
            .filter(|directory| !directory.as_os_str().as_bytes().ends_with(b" (deleted)"));
        Some(Process {
            name: name.to_owned(),
            directory,
        })
    }

    /// Every process, because Linux can't list those of one group.
    pub fn candidates(_group: libc::pid_t) -> Vec<libc::pid_t> {
        fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect()
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::ffi::{OsString, c_char};
    use std::mem;
    use std::os::unix::ffi::OsStringExt;
    use std::path::PathBuf;

    use super::Process;

    /// `SZOMB` in `sys/proc.h`.
    const ZOMBIE: u32 = 5;

    /// The process `pid`, when it runs and is in `group`.
    pub fn describe(pid: libc::pid_t, group: libc::pid_t) -> Option<Process> {
        // SAFETY: this is the type that the flavor fills in. It is plain data, for which zeroes
        // are valid.
        let info: libc::proc_bsdinfo = unsafe { pid_info(pid, libc::PROC_PIDTBSDINFO) }?;
        if libc::pid_t::try_from(info.pbi_pgid) != Ok(group) || info.pbi_status == ZOMBIE {
            return None;
        }
        // The longer one of its two names can be empty.
        let name = Some(text(&info.pbi_name))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| text(&info.pbi_comm));
        // SAFETY: as above.
        let paths: Option<libc::proc_vnodepathinfo> =
            unsafe { pid_info(pid, libc::PROC_PIDVNODEPATHINFO) };
        let directory = paths
            .map(|paths| text(paths.pvi_cdir.vip_path.as_flattened()))
            .filter(|path| !path.is_empty())
            .map(|path| PathBuf::from(OsString::from_vec(path)));
        Some(Process {
            name: String::from_utf8_lossy(&name).into_owned(),
            directory,
        })
    }

    pub fn candidates(group: libc::pid_t) -> Vec<libc::pid_t> {
        let mut pids = vec![0; 256];
        let len = mem::size_of_val(pids.as_slice()) as libc::c_int;
        // SAFETY: `pids` is valid for writes of `len` bytes.
        unsafe { libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), len) };
        // What it didn't fill in is still 0.
        pids.retain(|&pid| pid > 0);
        pids
    }

    /// # Safety
    ///
    /// `T` must be the plain struct that `flavor` fills in, for which zeroes are valid.
    unsafe fn pid_info<T>(pid: libc::pid_t, flavor: libc::c_int) -> Option<T> {
        // SAFETY: the caller guarantees that zeroes are a valid `T` and that the flavor fits it,
        // and `info` is valid for writes of its size.
        unsafe {
            let mut info: T = mem::zeroed();
            let size = mem::size_of::<T>() as libc::c_int;
            let written = libc::proc_pidinfo(pid, flavor, 0, (&raw mut info).cast(), size);
            (written == size).then_some(info)
        }
    }

    /// The bytes before the first 0.
    fn text(chars: &[c_char]) -> Vec<u8> {
        chars
            .iter()
            .map(|&char| char as u8)
            .take_while(|&byte| byte != 0)
            .collect()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod os {
    use super::Process;

    pub fn describe(_pid: libc::pid_t, _group: libc::pid_t) -> Option<Process> {
        None
    }

    pub fn candidates(_group: libc::pid_t) -> Vec<libc::pid_t> {
        Vec::new()
    }
}
