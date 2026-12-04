//! A separate process can close a replaced Wayland connection even when
//! the GTK process is stopped, frozen, or has no CPU time. It is the `ilia`
//! binary itself, started again with `HELPER_VAR` set (see `slot`), so no
//! other program needs installing; it uses nothing but a few system calls.
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixListener;
use std::time::Duration;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C)]
struct Credentials {
    pid: i32,
    uid: u32,
    gid: u32,
}

extern "C" {
    fn poll(fds: *mut PollFd, count: usize, timeout: i32) -> i32;
    fn shutdown(fd: i32, how: i32) -> i32;
    fn getuid() -> u32;
    fn getsockopt(
        fd: i32,
        level: i32,
        option: i32,
        value: *mut std::ffi::c_void,
        size: *mut u32,
    ) -> i32;
}

/// Set in the environment of the helper process.
pub const HELPER_VAR: &str = "ILIA_WINDOW_RETIRE";

pub fn run() {
    use std::os::fd::AsRawFd;
    // The parent passes a retirement listener, its lifetime pipe and its
    // compositor connection as descriptors 3, 4 and 5, respectively.
    // SAFETY: the parent transfers these descriptors only to this helper.
    let listener = unsafe { UnixListener::from_raw_fd(3) };
    let mut fds = [
        PollFd {
            fd: 3,
            events: 1,
            revents: 0,
        },
        PollFd {
            fd: 4,
            events: 1,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: both descriptors and the poll array stay live.
        if unsafe { poll(fds.as_mut_ptr(), fds.len(), -1) } < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if fds[1].revents != 0 {
            // The window closed normally: only drop our duplicate, without
            // shutting down the GTK process's reusable display connection.
            return;
        }
        let Ok((mut stream, _)) = listener.accept() else {
            continue;
        };
        let mut credentials = Credentials {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut size = std::mem::size_of::<Credentials>() as u32;
        // SAFETY: SO_PEERCRED writes this fixed-size credential structure.
        let authenticated = unsafe {
            getsockopt(
                stream.as_raw_fd(),
                1,
                17,
                (&mut credentials as *mut Credentials).cast(),
                &mut size,
            ) == 0
                && credentials.uid == getuid()
        };
        if !authenticated
            || stream
                .set_read_timeout(Some(Duration::from_millis(250)))
                .is_err()
        {
            continue;
        }
        let mut intent = [0];
        if stream.read_exact(&mut intent).is_ok() && intent == [b'R'] {
            // SAFETY: descriptor 5 is the shared compositor socket. Shutdown
            // affects the parent too, even if it cannot run to close its fd.
            let ended = unsafe { shutdown(5, 2) } == 0;
            let _ = stream.write_all(if ended { b"K" } else { b"E" });
            return;
        }
    }
}
