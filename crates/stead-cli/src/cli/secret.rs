//! `stead secret …`: manage secrets in Steady's secret store without ever echoing values.

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::mem;
use std::os::fd::{AsRawFd, RawFd};

use clap::Subcommand;
use serde_json::json;
use stead_protocol::request::{RequestBody, ResponseBody};
use stead_protocol::settings::{
    MAX_SECRET_LEN, MAX_SECRET_NAME_LEN, RESERVED_SECRET_PREFIX, SecretText,
};

use super::link::{Failure, Link};
use super::{Cli, ExitStatus};

/// Verbs for Steady's secret store.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum SecretCommand {
    /// Store a secret, reading the value from stdin or a hidden TTY prompt.
    Set {
        /// Secret name (cannot be blank, contain control characters, exceed 256 bytes, or start
        /// with `steady.`).
        name: String,
    },
    /// List secret names in Steady's store.
    List,
    /// Remove a secret from Steady's store.
    Rm {
        /// Secret name to remove.
        name: String,
    },
}

/// Runs `command` against Steady's secret store over `link`.
pub(super) fn run(
    command: &SecretCommand,
    cli: &Cli,
    link: &mut Link<'_>,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    match command {
        SecretCommand::Set { name } => {
            check_name(name)?;
            let value = read_secret_value(name)?;
            let ResponseBody::SecretSet = link.call(
                RequestBody::SecretSet {
                    name: name.clone(),
                    value,
                },
                |_| {},
            )?
            else {
                return Err(unexpected_response());
            };
            report(
                cli,
                stdout,
                &json!({ "name": name }),
                &format!("set {name}"),
            )?;
            Ok(ExitStatus::Ok)
        }
        SecretCommand::List => {
            let ResponseBody::SecretList { names } = link.call(RequestBody::SecretList, |_| {})?
            else {
                return Err(unexpected_response());
            };
            if cli.json {
                let text = serde_json::to_string(&names)
                    .map_err(|error| Failure::request(format!("can't encode JSON: {error}")))?;
                write_line(stdout, &text)?;
            } else {
                for name in &names {
                    write_line(stdout, name)?;
                }
            }
            Ok(ExitStatus::Ok)
        }
        SecretCommand::Rm { name } => {
            check_name(name)?;
            let ResponseBody::SecretRemoved =
                link.call(RequestBody::SecretRemove { name: name.clone() }, |_| {})?
            else {
                return Err(unexpected_response());
            };
            report(
                cli,
                stdout,
                &json!({ "name": name }),
                &format!("removed {name}"),
            )?;
            Ok(ExitStatus::Ok)
        }
    }
}

fn check_name(name: &str) -> Result<(), Failure> {
    if name.starts_with(RESERVED_SECRET_PREFIX) {
        return Err(Failure::request(format!(
            "names that start with `{RESERVED_SECRET_PREFIX}` are for Steady's own secrets"
        )));
    }
    if name.trim().is_empty()
        || name.len() > MAX_SECRET_NAME_LEN
        || name.chars().any(char::is_control)
    {
        return Err(Failure::request(format!(
            "a secret's name can't be blank, have control characters or be longer than \
             {MAX_SECRET_NAME_LEN} bytes"
        )));
    }
    Ok(())
}

fn read_secret_value(name: &str) -> Result<SecretText, Failure> {
    let stdin = io::stdin();
    let raw = if stdin.is_terminal() {
        let mut stderr = io::stderr();
        let _ = write!(stderr, "Secret value for '{name}': ");
        let _ = stderr.flush();
        let _echo = EchoGuard::disable(stdin.as_raw_fd())?;
        let mut line = Vec::new();
        // Allow room for the max secret length plus a trailing CRLF.
        let read = stdin
            .lock()
            .take((MAX_SECRET_LEN + 3) as u64)
            .read_until(b'\n', &mut line);
        drop(_echo);
        let _ = writeln!(stderr);
        let _ = stderr.flush();
        read.map_err(|error| Failure::request(format!("can't read secret value: {error}")))?;
        line
    } else {
        let mut bytes = Vec::new();
        stdin
            .lock()
            .take((MAX_SECRET_LEN + 3) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| Failure::request(format!("can't read secret value: {error}")))?;
        bytes
    };

    let mut text = String::from_utf8(raw)
        .map_err(|_| Failure::request("the secret value is not valid UTF-8"))?;
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    if text.is_empty() || text.len() > MAX_SECRET_LEN {
        return Err(Failure::request(format!(
            "a secret can't be empty or longer than {MAX_SECRET_LEN} bytes"
        )));
    }
    Ok(SecretText(text))
}

/// Disables terminal echo on `fd` and restores the original `termios` on drop.
struct EchoGuard {
    fd: RawFd,
    original: libc::termios,
}

impl EchoGuard {
    fn disable(fd: RawFd) -> Result<Self, Failure> {
        // SAFETY: `termios` is plain data where zeroing is valid; `tcgetattr` initializes it on
        // success and `tcsetattr` reads it back unchanged except with `ECHO` cleared.
        unsafe {
            let mut original: libc::termios = mem::zeroed();
            if libc::tcgetattr(fd, &mut original) != 0 {
                return Err(Failure::request(format!(
                    "can't read terminal settings: {}",
                    io::Error::last_os_error()
                )));
            }
            let mut hidden = original;
            hidden.c_lflag &= !(libc::ECHO | libc::ECHONL);
            if libc::tcsetattr(fd, libc::TCSANOW, &hidden) != 0 {
                return Err(Failure::request(format!(
                    "can't disable terminal echo: {}",
                    io::Error::last_os_error()
                )));
            }
            Ok(Self { fd, original })
        }
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        // SAFETY: `self.original` came from a successful `tcgetattr` on `self.fd`.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
        }
    }
}

fn report(
    cli: &Cli,
    stdout: &mut impl Write,
    json_value: &serde_json::Value,
    plain: &str,
) -> Result<(), Failure> {
    if cli.json {
        write_line(stdout, &json_value.to_string())
    } else if cli.quiet {
        Ok(())
    } else {
        write_line(stdout, plain)
    }
}

fn write_line(stdout: &mut impl Write, line: &str) -> Result<(), Failure> {
    stdout
        .write_all(line.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
        .map_err(|error| Failure::output(&error))
}

fn unexpected_response() -> Failure {
    Failure::request("Steady answered with something this stead doesn't expect")
}
