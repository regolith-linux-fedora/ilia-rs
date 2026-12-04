//! Starting the session's resident launcher; see `client` for the call.

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use gio::prelude::*;

use crate::channel::{self, Kind};
use crate::client::{call, call_with_timeout, environment, Reply};
use crate::resident::{LISTEN_FD_VAR, RESIDENT_KEY, SCHEMA};

/// A resident this call has just started gets longer to accept the call
/// than one that was already running: it still has to connect to the
/// display.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether the `resident-mode` setting is on. Without the key (an older
/// schema installed) calls stay standalone.
pub fn resident_mode_enabled() -> bool {
    let Some(schema) =
        gio::SettingsSchemaSource::default().and_then(|source| source.lookup(SCHEMA, true))
    else {
        return false;
    };
    if !schema.has_key(RESIDENT_KEY) {
        return false;
    }
    gio::Settings::new_full(&schema, None::<&gio::SettingsBackend>, None).boolean(RESIDENT_KEY)
}

/// Starts a resident for this session and hands it the command line.
/// Returns `None` when resident mode is off or no resident could take it.
pub fn start_resident(raw_args: &[OsString]) -> Option<i32> {
    let env = environment();
    let address = channel::address(channel::current_uid(), &env).ok()?;
    let listener = match UnixListener::bind_addr(&address) {
        Ok(listener) => listener,
        // Another call has just started one: use it.
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            return match call(raw_args, Kind::Show) {
                Reply::Finished(status) => Some(status),
                _ => None,
            };
        }
        Err(_) => return None,
    };
    if single_threaded() {
        // A copy of this process needs no second process start: it shares
        // the libraries already loaded. It checks the setting itself, and
        // quits at once when resident mode is off.
        fork_resident(listener).ok()?;
        if !resident_mode_enabled() {
            return None;
        }
    } else {
        if !resident_mode_enabled() {
            return None;
        }
        spawn_resident(raw_args, &listener).ok()?;
        drop(listener);
    }
    match call_with_timeout(raw_args, Kind::Show, STARTUP_TIMEOUT) {
        Reply::Finished(status) => Some(status),
        _ => None,
    }
}

/// Leaves a resident for this session behind, waiting for calls, unless
/// one already answers or resident mode is off.
pub fn start_idle_resident(raw_args: &[OsString]) {
    if !resident_mode_enabled() {
        return;
    }
    let env = environment();
    let Ok(address) = channel::address(channel::current_uid(), &env) else {
        return;
    };
    // Bound by the session's resident, or by a call starting one.
    let Ok(listener) = UnixListener::bind_addr(&address) else {
        return;
    };
    let _ = spawn_resident(raw_args, &listener);
}

/// Only a single-threaded process can go on running in a forked copy.
fn single_threaded() -> bool {
    std::fs::read_dir("/proc/self/task").is_ok_and(|tasks| tasks.count() == 1)
}

/// Continues as the resident in a forked copy of this process, detached
/// from the caller, with the bound socket as descriptor 3 and none of the
/// caller's other descriptors.
fn fork_resident(listener: UnixListener) -> io::Result<()> {
    const TARGET: RawFd = 3;
    // SAFETY: the process is single-threaded, so the copy may go on
    // running Rust code.
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            let listener_fd = listener.into_raw_fd();
            // SAFETY: plain descriptor and process calls in the new copy.
            unsafe {
                libc::setsid();
                libc::chdir(c"/".as_ptr());
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
                for fd in 0..3 {
                    libc::dup2(null, fd);
                }
                if listener_fd != TARGET {
                    libc::dup2(listener_fd, TARGET);
                }
                libc::close_range(TARGET as libc::c_uint + 1, libc::c_uint::MAX, 0);
                std::process::exit(crate::resident::run(UnixListener::from_raw_fd(TARGET)));
            }
        }
        _ => Ok(()),
    }
}

/// Runs this executable again as the resident, detached from the caller,
/// with the bound socket as descriptor 3.
fn spawn_resident(raw_args: &[OsString], listener: &UnixListener) -> io::Result<()> {
    const TARGET: RawFd = 3;
    let executable = std::env::current_exe()?;
    let listener_fd = listener.as_raw_fd();
    let mut command = Command::new(executable);
    if let Some(name) = raw_args.first() {
        command.arg0(name);
    }
    command
        .env(LISTEN_FD_VAR, TARGET.to_string())
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if listener_fd == TARGET {
                if libc::fcntl(TARGET, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::dup2(listener_fd, TARGET) == -1 {
                return Err(io::Error::last_os_error());
            }
            libc::close_range(TARGET as libc::c_uint + 1, libc::c_uint::MAX, 0);
            Ok(())
        });
    }
    command.spawn().map(drop)
}
