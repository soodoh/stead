//! The descriptors that Steady hands to the `steady` it re-execs into.
//!
//! `STEAD_INHERITED_FDS` lists them as `<name>=<number>`, separated by commas, such as
//! `lock=4,local=11`. The two `steady`s may be of different builds, so this format may only
//! change in ways that every Steady before the change can cope with. One ignores a name it
//! doesn't know, and closes that descriptor. It makes for itself whatever it isn't given.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::ptr;

/// The environment variable that lists the descriptors.
pub const VARIABLE: &str = "STEAD_INHERITED_FDS";
/// The name of the single-instance lock, which stays locked.
const LOCK: &str = "lock";
/// The name of the Unix socket's listener.
const LOCAL: &str = "local";

/// What the Steady before this one in the same process left it.
#[derive(Default)]
pub struct Inherited {
    /// The single-instance lock's file.
    pub lock: Option<OwnedFd>,
    /// The Unix socket's listener.
    pub local: Option<OwnedFd>,
}

impl Inherited {
    /// Takes the descriptors that [`VARIABLE`] lists, and unsets it, so that no process this
    /// one starts gets either.
    ///
    /// # Safety
    ///
    /// Call this once, before the process has other threads or has opened anything.
    pub unsafe fn take() -> Self {
        let Some(value) = std::env::var_os(VARIABLE) else {
            return Self::default();
        };
        // SAFETY: the caller says there are no other threads.
        unsafe { std::env::remove_var(VARIABLE) };
        let mut inherited = Self::default();
        for (name, fd) in parse(&value.to_string_lossy()) {
            // SAFETY: F_GETFD has no memory effects.
            if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
                continue;
            }
            // SAFETY: it is open, `parse` lists it once, and the caller says that nothing in
            // this process has opened it, so nothing else owns it.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            if set_close_on_exec(fd.as_raw_fd(), true).is_err() {
                continue;
            }
            match name.as_str() {
                LOCK => inherited.lock = Some(fd),
                LOCAL => inherited.local = Some(fd),
                _ => {}
            }
        }
        inherited
    }
}

/// The descriptors `value` lists, each once and none of them standard ones.
fn parse(value: &str) -> Vec<(String, RawFd)> {
    let mut seen = BTreeSet::new();
    value
        .split(',')
        .filter_map(|descriptor| {
            let (name, fd) = descriptor.split_once('=')?;
            let fd: RawFd = fd.parse().ok()?;
            (fd > libc::STDERR_FILENO && seen.insert(fd)).then(|| (name.to_owned(), fd))
        })
        .collect()
}

/// Replaces this process with `<target> serve`, which inherits `lock` and `local`. It returns
/// only when that fails, and then leaves the process as it was.
///
/// Nothing else in the process may start another one meanwhile, because that would inherit
/// the descriptors too.
pub fn exec_serve(
    target: &Path,
    lock: BorrowedFd<'_>,
    local: BorrowedFd<'_>,
) -> io::Result<Infallible> {
    let descriptors = [(LOCK, lock.as_raw_fd()), (LOCAL, local.as_raw_fd())];
    let list = descriptors
        .map(|(name, fd)| format!("{name}={fd}"))
        .join(",");
    let target = c_string(target.as_os_str())?;
    let mut environment = Vec::new();
    for (name, value) in std::env::vars_os().filter(|(name, _)| name != VARIABLE) {
        environment.push(variable(&name, &value)?);
    }
    environment.push(variable(OsStr::new(VARIABLE), OsStr::new(&list))?);

    let error = descriptors
        .iter()
        .try_for_each(|(_, fd)| set_close_on_exec(*fd, false))
        .map_or_else(
            |error| error,
            |()| execve(&target, &[&target, c"serve"], &environment),
        );
    for (_, fd) in descriptors {
        // It can't fail: the descriptor is open.
        let _ = set_close_on_exec(fd, true);
    }
    Err(error)
}

/// Runs `execve`, and returns why it failed.
///
/// `Command::exec` isn't it: that resets the signal handling before it tries, so a Steady it
/// failed in would then die of the next `SIGPIPE`.
fn execve(program: &CStr, arguments: &[&CStr], environment: &[CString]) -> io::Error {
    let arguments: Vec<_> = arguments
        .iter()
        .map(|argument| argument.as_ptr())
        .chain([ptr::null()])
        .collect();
    let environment: Vec<_> = environment
        .iter()
        .map(|variable| variable.as_ptr())
        .chain([ptr::null()])
        .collect();
    // SAFETY: the program and every element are NUL-terminated strings that outlive the call,
    // and both arrays end with a null pointer.
    unsafe { libc::execve(program.as_ptr(), arguments.as_ptr(), environment.as_ptr()) };
    io::Error::last_os_error()
}

fn variable(name: &OsStr, value: &OsStr) -> io::Result<CString> {
    let mut variable = OsString::from(name);
    variable.push("=");
    variable.push(value);
    Ok(CString::new(variable.into_vec())?)
}

fn c_string(text: &OsStr) -> io::Result<CString> {
    Ok(CString::new(text.as_bytes())?)
}

fn set_close_on_exec(fd: RawFd, close: bool) -> io::Result<()> {
    let flags = if close { libc::FD_CLOEXEC } else { 0 };
    // SAFETY: F_SETFD has no memory effects, and FD_CLOEXEC is the only flag it sets.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_leaves_out_what_no_steady_would_hand_over() {
        assert_eq!(
            parse("lock=4,local=11,web=12"),
            [
                ("lock".to_owned(), 4),
                ("local".to_owned(), 11),
                ("web".to_owned(), 12)
            ]
        );
        assert_eq!(
            parse("lock=4,local=4,a=0,b=2,c=-1,d,e=,=x"),
            [("lock".to_owned(), 4)]
        );
        assert_eq!(parse(""), []);
    }
}
