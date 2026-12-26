//! What a running process is called and where it is, as far as a PTY holder's reports need it.

use std::path::PathBuf;

/// A process that is still running.
pub(crate) struct Process {
    /// The program as it was started, without its directory: `node`, not the `node-MainThread`
    /// that Node calls its process. It is the system's name for the process when that can't be
    /// read.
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

/// The name of the program in `argv0`, the first of a process's arguments.
///
/// A program can overwrite its arguments with a title, such as `npm install @scope/pkg` or
/// `nginx: master process /usr/sbin/nginx`. That begins with the program's name, where a path
/// with spaces in it, such as `/opt/My App/bin/tool`, has a `/` in its first word already.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn program_name(argv0: &[u8]) -> Option<String> {
    let first_word = argv0.split(|&byte| byte == b' ').next()?;
    let name = if first_word.len() < argv0.len() && !first_word.contains(&b'/') {
        first_word.strip_suffix(b":").unwrap_or(first_word)
    } else {
        argv0.rsplit(|&byte| byte == b'/').next()?
    };
    // A login shell is started as `-zsh`.
    let name = name.strip_prefix(b"-").unwrap_or(name);
    (!name.is_empty()).then(|| String::from_utf8_lossy(name).into_owned())
}

#[cfg(target_os = "linux")]
mod os {
    use std::fs;
    use std::os::unix::ffi::OsStrExt;

    use super::{Process, program_name};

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
        let arguments = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let argv0 = arguments.split(|&byte| byte == 0).next();
        Some(Process {
            name: argv0
                .and_then(program_name)
                .unwrap_or_else(|| name.to_owned()),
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
    use std::ptr;

    use super::{Process, program_name};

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
        let started_as = argv0(pid).and_then(|argv0| program_name(&argv0));
        let name = started_as.unwrap_or_else(|| {
            // The longer one of its two names can be empty.
            let name = Some(text(&info.pbi_name))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| text(&info.pbi_comm));
            String::from_utf8_lossy(&name).into_owned()
        });
        // SAFETY: as above.
        let paths: Option<libc::proc_vnodepathinfo> =
            unsafe { pid_info(pid, libc::PROC_PIDVNODEPATHINFO) };
        let directory = paths
            .map(|paths| text(paths.pvi_cdir.vip_path.as_flattened()))
            .filter(|path| !path.is_empty())
            .map(|path| PathBuf::from(OsString::from_vec(path)));
        Some(Process { name, directory })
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

    /// The first argument the process was started with. Only the arguments of this user's
    /// processes can be read.
    fn argv0(pid: libc::pid_t) -> Option<Vec<u8>> {
        let mut longest: libc::c_int = 0;
        // SAFETY: KERN_ARGMAX is a `c_int`, which `longest` is.
        unsafe {
            sysctl(
                &mut [libc::CTL_KERN, libc::KERN_ARGMAX],
                (&raw mut longest).cast(),
                mem::size_of::<libc::c_int>(),
            )
        }?;
        // A shorter buffer would get the end of the arguments, not the start.
        let mut buf = vec![0; usize::try_from(longest).ok()?];
        // SAFETY: `buf` is valid for writes of its length.
        let len = unsafe {
            sysctl(
                &mut [libc::CTL_KERN, libc::KERN_PROCARGS2, pid],
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        }?;
        // The number of arguments, the executable's path, zeroes, and then the arguments.
        let (count, rest) = buf.get(..len)?.split_first_chunk()?;
        if libc::c_int::from_ne_bytes(*count) < 1 {
            return None;
        }
        let rest = &rest[rest.iter().position(|&byte| byte == 0)?..];
        let arguments = &rest[rest.iter().position(|&byte| byte != 0)?..];
        arguments
            .split(|&byte| byte == 0)
            .next()
            .map(<[u8]>::to_vec)
    }

    /// Reads the value called `name` into `value`, and returns its length in bytes.
    ///
    /// # Safety
    ///
    /// `value` must be valid for writes of `len` bytes.
    unsafe fn sysctl(
        name: &mut [libc::c_int],
        value: *mut libc::c_void,
        mut len: usize,
    ) -> Option<usize> {
        let name_len = libc::c_uint::try_from(name.len()).ok()?;
        // SAFETY: the caller guarantees `value`, and `name` is valid for its length.
        let result = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                name_len,
                value,
                &raw mut len,
                ptr::null_mut(),
                0,
            )
        };
        (result == 0).then_some(len)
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

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::program_name;

    #[test]
    fn a_program_is_named_without_its_directory_or_the_dash_of_a_login_shell() {
        for (argv0, name) in [
            ("nvim", Some("nvim")),
            ("/usr/bin/lazygit", Some("lazygit")),
            ("-zsh", Some("zsh")),
            ("/bin/", None),
            ("", None),
        ] {
            assert_eq!(program_name(argv0.as_bytes()).as_deref(), name, "{argv0}");
        }
    }

    #[test]
    fn a_program_that_set_a_process_title_is_named_by_its_first_word() {
        for (title, name) in [
            ("npm install @scope/pkg", "npm"),
            ("npm run dev", "npm"),
            ("npm exec @scope/tool", "npm"),
            ("puma 6.4.2 (tcp://localhost:3000) [myapp]", "puma"),
            ("nginx: master process /usr/sbin/nginx", "nginx"),
        ] {
            assert_eq!(
                program_name(title.as_bytes()).as_deref(),
                Some(name),
                "{title}"
            );
        }
    }

    #[test]
    fn a_path_with_spaces_is_not_taken_for_a_process_title() {
        for path in ["/opt/My App/bin/tool", "./My App/bin/tool"] {
            assert_eq!(
                program_name(path.as_bytes()).as_deref(),
                Some("tool"),
                "{path}"
            );
        }
    }
}
