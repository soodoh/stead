//! What a running process is called and where it is, as far as a PTY holder's reports need it.

use std::path::PathBuf;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

/// A process that is still running.
pub(crate) struct Process {
    /// The program's name from its first argument (see `program_name`): `node`, not the
    /// `node-MainThread` that Node calls its process. It is the system's name for the process
    /// when that argument can't be read.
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

/// The name of the program in `argv0`, the first of the arguments of a process that the system
/// calls `system_name` and that runs in `directory`, if that is known.
///
/// A program can overwrite its arguments with a title, such as `npm install @scope/pkg`,
/// `nginx: master process /usr/sbin/nginx` or `[celeryd: worker@host] -active-`, which begins
/// with the program's name.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn program_name(argv0: &[u8], system_name: &str, directory: Option<&Path>) -> Option<String> {
    let first_word = argv0.split(|&byte| byte == b' ').next()?;
    let titled = match first_word.strip_prefix(b"[") {
        Some(rest) => rest.split(|byte| b":]".contains(byte)).next()?,
        None => first_word.strip_suffix(b":").unwrap_or(first_word),
    };
    let titled_name = titled.rsplit(|&byte| byte == b'/').next()?;
    let is_title = first_word.len() < argv0.len()
        && (!first_word.contains(&b'/')
            || is_title_with_path(argv0, titled_name, system_name.as_bytes()));
    let name = if let Some(file) = file_at_start(argv0, directory) {
        file.rsplit(|&byte| byte == b'/').next()?
    } else if is_title {
        titled_name
    } else {
        argv0.rsplit(|&byte| byte == b'/').next()?
    };
    // A login shell is started as `-zsh`.
    let name = name.strip_prefix(b"-").unwrap_or(name);
    (!name.is_empty()).then(|| String::from_utf8_lossy(name).into_owned())
}

/// The path of an existing file that `argv0` is or begins with: all of it for
/// `/opt/My App/bin/tool`, and `/usr/bin/rspec` for the title `/usr/bin/rspec spec/a_spec.rb`.
/// Bundler sets such a title and leaves the system's name at `ruby`, so that name can't tell.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn file_at_start<'a>(argv0: &'a [u8], directory: Option<&Path>) -> Option<&'a [u8]> {
    let before_spaces = (0..argv0.len())
        .filter(|&at| argv0[at] == b' ')
        .map(|at| &argv0[..at]);
    std::iter::once(argv0)
        .chain(before_spaces)
        .map(|start| start.strip_suffix(b":").unwrap_or(start))
        .filter(|start| start.contains(&b'/'))
        .find(|start| {
            let path = Path::new(OsStr::from_bytes(start));
            match directory {
                Some(directory) => directory.join(path).is_file(),
                None => path.is_absolute() && path.is_file(),
            }
        })
}

/// Whether `argv0`, whose first word is a path to `titled_name`, is a title such as
/// `./redis-server *:6379` and not a path with spaces in it such as `/opt/My App/bin/tool`, going
/// by the system's name for the process. That is all there is to go by when `file_at_start` finds
/// no file, for example because the program has changed its directory.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_title_with_path(argv0: &[u8], titled_name: &[u8], system_name: &[u8]) -> bool {
    /// Linux cuts its names to this many bytes. macOS keeps more.
    const SHORTEST_CUT: usize = 15;
    titled_name == system_name
        || (system_name.len() >= SHORTEST_CUT && titled_name.starts_with(system_name))
        // A file's name has no `/`, so the program gave the system its title too.
        || (system_name.contains(&b'/') && argv0.starts_with(system_name))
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
                .and_then(|argv0| program_name(argv0, name, directory.as_deref()))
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
        // The longer one of its two names can be empty.
        let system_name = Some(text(&info.pbi_name))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| text(&info.pbi_comm));
        let system_name = String::from_utf8_lossy(&system_name).into_owned();
        // SAFETY: as above.
        let paths: Option<libc::proc_vnodepathinfo> =
            unsafe { pid_info(pid, libc::PROC_PIDVNODEPATHINFO) };
        let directory = paths
            .map(|paths| text(paths.pvi_cdir.vip_path.as_flattened()))
            .filter(|path| !path.is_empty())
            .map(|path| PathBuf::from(OsString::from_vec(path)));
        let name = argv0(pid)
            .and_then(|argv0| program_name(&argv0, &system_name, directory.as_deref()))
            .unwrap_or(system_name);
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

    /// The first of the process's arguments. Only the arguments of this user's processes can be
    /// read.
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
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{self, Command, Stdio};

    use super::{in_group, program_name};

    #[test]
    fn a_program_is_named_without_its_directory_or_the_dash_of_a_login_shell() {
        for (argv0, system_name, name) in [
            ("nvim", "nvim", Some("nvim")),
            ("/usr/bin/lazygit", "lazygit", Some("lazygit")),
            ("-zsh", "zsh", Some("zsh")),
            ("/bin/", "tool", None),
            ("", "tool", None),
        ] {
            assert_eq!(
                program_name(argv0.as_bytes(), system_name, None).as_deref(),
                name,
                "{argv0}"
            );
        }
    }

    #[test]
    fn a_program_that_set_a_process_title_is_named_by_its_first_word() {
        for (title, system_name, name) in [
            ("npm install @scope/pkg", "npm install @sc", "npm"),
            ("npm run dev", "npm run dev", "npm"),
            ("npm exec @scope/tool", "npm exec @scope", "npm"),
            ("puma 6.4.2 (tcp://localhost:3000) [myapp]", "ruby", "puma"),
            ("nginx: master process /usr/sbin/nginx", "nginx", "nginx"),
            (
                "[celeryd: celery@host:MainProcess] -active-",
                "[celeryd: celer",
                "celeryd",
            ),
            ("[celeryd:MainProcess] -active-", "celery", "celeryd"),
            ("[celery beat] -A app", "celery", "celery"),
        ] {
            assert_eq!(
                program_name(title.as_bytes(), system_name, None).as_deref(),
                Some(name),
                "{title}"
            );
        }
    }

    #[test]
    fn a_process_title_can_begin_with_the_path_the_program_was_started_with() {
        for (title, system_name, name) in [
            ("./redis-server *:6379", "redis-server", "redis-server"),
            (
                "/usr/local/bin/redis-server 127.0.0.1:6379",
                "redis-server",
                "redis-server",
            ),
            (
                "./redis-server unixsocket:/tmp/redis.sock",
                "redis-server",
                "redis-server",
            ),
            ("/usr/sbin/tool: worker", "tool", "tool"),
            // Linux cuts its name.
            (
                "./a-server-with-a-long-name *:80",
                "a-server-with-a",
                "a-server-with-a-long-name",
            ),
            // The program gave the system its title too.
            ("./server worker 1", "./server worker", "server"),
            ("/usr/local/bin/server worker", "/usr/local/bin/", "server"),
        ] {
            assert_eq!(
                program_name(title.as_bytes(), system_name, None).as_deref(),
                Some(name),
                "{title}"
            );
        }
    }

    #[test]
    fn a_path_with_spaces_is_not_taken_for_a_process_title() {
        for (path, system_name, name) in [
            ("/opt/My App/bin/tool", "tool", "tool"),
            ("./My App/bin/tool", "tool", "tool"),
            (
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "Google Chrome",
                "Google Chrome",
            ),
        ] {
            assert_eq!(
                program_name(path.as_bytes(), system_name, None).as_deref(),
                Some(name),
                "{path}"
            );
        }
    }

    /// A new directory that holds empty `files`.
    fn directory_with(name: &str, files: &[&str]) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("sh-process-{name}-{}", process::id()));
        for file in files {
            let file = directory.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }
        directory
    }

    #[test]
    fn a_path_ends_where_it_names_a_file() {
        let directory = directory_with(
            "names",
            &[
                "bin/rspec",
                "bin/rake",
                "bin/tool",
                "bin/tool now",
                "server",
                "My App/bin/node",
                "My App/bin/rspec",
            ],
        );
        let root = directory.to_str().unwrap();
        let names = [
            // Bundler's titles. Ruby leaves the system's name alone.
            ("{root}/bin/rspec spec/a_spec.rb", "ruby", "rspec"),
            ("{root}/bin/rake test", "ruby", "rake"),
            ("{root}/My App/bin/rspec spec/a_spec.rb", "ruby", "rspec"),
            ("{root}/bin/tool: worker /data/in.csv", "ruby", "tool"),
            ("./server worker /data/in.csv", "ruby", "server"),
            // Paths with spaces in them.
            ("{root}/My App/bin/node", "node-MainThread", "node"),
            ("My App/bin/node", "node-MainThread", "node"),
            ("{root}/bin/tool now", "ruby", "tool now"),
        ]
        .map(|(argv0, system_name, name)| {
            let argv0 = argv0.replace("{root}", root);
            let named = program_name(argv0.as_bytes(), system_name, Some(&directory));
            (argv0, named, name)
        });
        let without_directory =
            program_name(format!("{root}/bin/rake test").as_bytes(), "ruby", None);
        fs::remove_dir_all(&directory).unwrap();
        for (argv0, named, name) in names {
            assert_eq!(named.as_deref(), Some(name), "{argv0}");
        }
        assert_eq!(without_directory.as_deref(), Some("rake"));
    }

    /// What `cat` is called when it runs in `directory` with `title` as its first argument.
    fn name_of_cat(title: &str, directory: &Path) -> String {
        let mut child = Command::new("/bin/cat")
            .arg0(title)
            .current_dir(directory)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Its arguments can still be missing when `spawn` returns, but not once it answers.
        child.stdin.as_mut().unwrap().write_all(b"x").unwrap();
        let mut answer = [0];
        child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut answer)
            .unwrap();
        let process = in_group(child.id().try_into().unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
        process.unwrap().name
    }

    #[test]
    fn a_running_process_is_named_by_its_title_and_the_systems_name() {
        assert_eq!(name_of_cat("./cat *:6379", Path::new("/")), "cat");
    }

    #[test]
    fn a_running_process_is_named_by_the_file_its_title_begins_with() {
        let directory = directory_with("running", &["server"]);
        let name = name_of_cat("./server worker /data/in.csv", &directory);
        fs::remove_dir_all(&directory).unwrap();
        assert_eq!(name, "server");
    }
}
