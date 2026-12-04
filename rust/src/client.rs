//! The calling side of resident mode: hand the command line to the
//! session's resident launcher and wait for it.
//!
//! Nothing here uses GTK: the launcher binary runs it before it loads any
//! GTK library, so a call the resident answers costs no GTK start-up.

use std::ffi::OsString;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crate::args::Args;
use crate::channel::{self, Kind, ACCEPTED};
use crate::page_table::{
    asked_page, available_under, focus_page_id, page_dirs, page_file_present, wm_name,
};

/// A resident that has not accepted a call within this time is bypassed.
// Leave time for the replaced caller to observe the takeover and exit
// within one second, including the status reader's polling interval.
const ACCEPT_TIMEOUT: Duration = Duration::from_millis(750);
/// How often a waiting call looks for a stopped window holder, and a caller
/// whose window is shown for a call that takes it over.
const CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Carries the takeover name a bypassing call bound (see `call`) from the
/// binary into the dialog code, which holds it until its window is up.
pub const TAKEOVER_FD_VAR: &str = "ILIA_TAKEOVER_FD";
/// The takeover name this process bound and still holds, or -1.
static TAKEOVER: AtomicI32 = AtomicI32::new(-1);

/// Hands over the session's `takeover` name, if this process bound it while
/// passing over a stopped window holder: from this compilation's call, or
/// from the binary through `TAKEOVER_FD_VAR`.
pub fn take_takeover() -> Option<OwnedFd> {
    let fd = TAKEOVER.swap(-1, Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: the descriptor of a listener this process bound and left
        // open for exactly this hand-over.
        return Some(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    let value = std::env::var_os(TAKEOVER_FD_VAR)?;
    // Programs the launcher starts must not see it.
    std::env::remove_var(TAKEOVER_FD_VAR);
    let fd: RawFd = value.to_str()?.parse().ok()?;
    let mut listening: libc::c_int = 0;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `length` bytes into `listening`.
    let status = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ACCEPTCONN,
            (&mut listening as *mut libc::c_int).cast(),
            &mut length,
        )
    };
    // SAFETY: the binary left this listening socket open for the hand-over.
    (status == 0 && listening != 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Keeps the takeover name bound past the call, for `take_takeover`.
fn keep_takeover(listener: Option<UnixListener>) {
    if let Some(listener) = listener {
        let old = TAKEOVER.swap(listener.into_raw_fd(), Ordering::Relaxed);
        if old >= 0 {
            // SAFETY: a descriptor this process owned and nobody took.
            drop(unsafe { OwnedFd::from_raw_fd(old) });
        }
    }
}

/// What a call to the resident came to.
#[derive(Debug, Eq, PartialEq)]
pub enum Reply {
    /// The resident handled the request; exit with this status.
    Finished(i32),
    /// There is a resident, but it did not accept the call in time.
    Unresponsive,
    /// No resident took the call.
    Unavailable,
}

impl Reply {
    /// How a call that did not finish is passed on to the dialog code.
    // The binary passes it on; the library only decodes it.
    #[allow(dead_code)]
    pub fn code(&self) -> i32 {
        match self {
            Reply::Finished(_) => 0,
            Reply::Unresponsive => 1,
            Reply::Unavailable => 2,
        }
    }

    /// The outcome of a call already made, from `code`; `None` when no call
    /// was made yet.
    pub fn from_code(code: i32) -> Option<Self> {
        match code {
            1 => Some(Reply::Unresponsive),
            2 => Some(Reply::Unavailable),
            _ => None,
        }
    }
}

/// How a command line is handled when resident mode is on.
#[derive(Debug, Eq, PartialEq)]
pub enum Route {
    /// The resident shows it.
    Serve,
    /// This process shows it, after the resident closed any dialog it shows.
    /// These are the pages whose state outlives their window: `textlist`
    /// reads stdin, `tracker` keeps its search library, the Wi-Fi,
    /// Bluetooth and power panels watch their services for as long as the
    /// process runs, and page files run commands the process waits for
    /// when it exits.
    ShowHere,
    /// This process handles it alone, leaving the resident as it is: the
    /// call ends with an error before anything is shown.
    FailHere,
}

/// The built-in pages that run in the calling process (see `ShowHere`).
const STANDALONE_PAGES: &[&str] = &["textlist", "tracker", "wifi", "bluetooth", "power"];

pub fn route(args: &Args) -> Route {
    route_with(args, wm_name(), &page_dirs())
}

fn route_with(args: &Args, wm_name: &str, page_dirs: &[PathBuf]) -> Route {
    // Whatever the page, a missing stylesheet ends the call before anything
    // is shown.
    if stylesheet_missing(args) {
        return Route::FailHere;
    }
    let all = args.has("-a");
    let asked = asked_page(args);
    let Some(id) = focus_page_id(args) else {
        // A page file's page, or an unknown page: that one ends the call
        // with an error, unless -a still shows the general pages after it.
        return if all || page_file_present(page_dirs, Some(asked)) {
            Route::ShowHere
        } else {
            Route::FailHere
        };
    };
    let menu_path = args.value("-p").is_some_and(|page| page.contains('/'));
    // Built-in pages have no menus, and the window manager pages need i3
    // or sway: both end the call with an error, unless -a shows the
    // general pages instead of a missing one.
    if menu_path || (!all && !available_under(id, wm_name)) {
        return Route::FailHere;
    }
    if STANDALONE_PAGES.contains(&id) || (all && page_file_present(page_dirs, None)) {
        return Route::ShowHere;
    }
    Route::Serve
}

/// Whether the call names a `-t` stylesheet that does not exist: it then
/// ends with an error instead of showing the dialog. GIO reads an empty
/// path as the working directory, which exists (the dialog then reports
/// that it cannot load it and uses the built-in style).
pub fn stylesheet_missing(args: &Args) -> bool {
    args.value("-t")
        .is_some_and(|path| !path.is_empty() && std::fs::metadata(path).is_err())
}

/// Makes sure descriptors 0, 1 and 2 are open, so they can be passed on and
/// no socket created later takes their place.
pub fn ensure_standard_fds() {
    for fd in 0..3 {
        // SAFETY: F_GETFD only queries the descriptor.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
            // SAFETY: open returns the lowest free descriptor, this one.
            unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR) };
        }
    }
}

pub fn environment() -> Vec<(OsString, OsString)> {
    std::env::vars_os().collect()
}

fn current_umask() -> u32 {
    // SAFETY: umask cannot fail; the old value is restored at once.
    unsafe {
        let mask = libc::umask(0o022);
        libc::umask(mask);
        mask as u32
    }
}

/// Sends the command line to the session's resident and waits for it.
pub fn call(raw_args: &[OsString], kind: Kind) -> Reply {
    call_with_timeout(raw_args, kind, ACCEPT_TIMEOUT)
}

pub fn call_with_timeout(raw_args: &[OsString], kind: Kind, timeout: Duration) -> Reply {
    let env = environment();
    let Ok(address) = channel::address(channel::current_uid(), &env) else {
        return Reply::Unavailable;
    };
    let Ok(stream) = UnixStream::connect_addr(&address) else {
        return Reply::Unavailable;
    };
    // Another user may have bound this name: never hand it the call.
    if channel::peer_uid(&stream) != Some(channel::current_uid()) {
        return Reply::Unavailable;
    }
    let Some(cwd) = open_cwd() else {
        // A resident cannot reach this working directory; run here.
        return Reply::Unresponsive;
    };
    let started = Instant::now();
    let deadline = started + timeout;
    let message = channel::encode(
        kind,
        raw_args,
        &env,
        current_umask(),
        &channel::program_identity(),
    );
    let fds: [RawFd; channel::REQUEST_FDS] = [0, 1, 2, cwd.as_raw_fd()];
    if stream.set_write_timeout(Some(timeout)).is_err()
        || channel::send_with_fds(&stream, &message, &fds).is_err()
    {
        return Reply::Unresponsive;
    }
    drop(cwd);
    let uid = channel::current_uid();
    // Bound once this call finds the session's shown window held by a
    // stopped process: that window's caller has been replaced (see
    // `read_status`). A call that goes on to show its own window keeps it.
    let mut takeover: Option<UnixListener> = None;
    let mut holder_seen = false;
    loop {
        let slice = deadline.min(Instant::now() + CHECK_INTERVAL);
        match read_byte_until(&stream, slice) {
            Ok(Some(ACCEPTED)) => break,
            Ok(Some(_)) | Err(_) => return Reply::Unavailable,
            // Closing the connection withdraws the request.
            Ok(None) if Instant::now() >= deadline => {
                if takeover.is_none() {
                    takeover = channel::takeover(uid, &env)
                        .and_then(|address| UnixListener::bind_addr(&address))
                        .ok();
                }
                keep_takeover(takeover);
                return Reply::Unresponsive;
            }
            Ok(None) if !holder_seen => {
                let Some(holder) = channel::stopped_window_holder(uid, &env) else {
                    continue;
                };
                holder_seen = true;
                takeover = channel::takeover(uid, &env)
                    .and_then(|address| UnixListener::bind_addr(&address))
                    .ok();
                // A stopped resident cannot accept the call: bypass it now.
                if channel::is_resident(holder, uid, &env) {
                    keep_takeover(takeover);
                    return Reply::Unresponsive;
                }
            }
            Ok(None) => {}
        }
    }
    drop(takeover);
    if channel::send_byte(&stream, channel::COMMIT).is_err() {
        return Reply::Finished(1);
    }
    match read_status(&stream, uid, &env) {
        Some(status) => Reply::Finished(status),
        // The resident went away with the request still open.
        None => Reply::Finished(1),
    }
}

/// Waits for the resident's final message and returns the exit status it
/// carries; `None` when the resident went away. A later call that takes
/// over while the process showing this call's window is stopped, or that
/// had to end that process, replaces the request: it ends with status 0,
/// as a replaced request does.
fn read_status(stream: &UnixStream, uid: u32, env: &[(OsString, OsString)]) -> Option<i32> {
    let mut status = [0u8; 5];
    let mut filled = 0;
    if stream.set_read_timeout(Some(CHECK_INTERVAL)).is_err() {
        return None;
    }
    while filled < status.len() {
        match (&*stream).read(&mut status[filled..]) {
            Ok(0) => return channel::takeover_pending(uid, env).then_some(0),
            Ok(read) => filled += read,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if filled == 0 && channel::takeover_pending(uid, env) {
                    return Some(0);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    (status[0] == channel::FINISHED)
        .then(|| i32::from_le_bytes([status[1], status[2], status[3], status[4]]))
}

/// One byte from `stream`, or `None` once `deadline` passes.
fn read_byte_until(stream: &UnixStream, deadline: Instant) -> io::Result<Option<u8>> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        stream.set_read_timeout(Some(left))?;
        let mut byte = [0u8; 1];
        match (&*stream).read(&mut byte) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(_) => return Ok(Some(byte[0])),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn open_cwd() -> Option<OwnedFd> {
    // SAFETY: open with a static path; the result is checked.
    let fd = unsafe {
        libc::open(
            c".".as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    // SAFETY: a non-negative result is a new descriptor owned here.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::{route_with, Reply, Route};
    use crate::args::Args;
    use std::path::PathBuf;

    /// Routes under i3, with no page files.
    fn route_i3(args: &Args) -> Route {
        route_with(args, "i3", &[])
    }

    #[test]
    fn panels_and_page_files_run_in_the_caller() {
        let route = |args: &[&str], wm: &str, dirs: &[PathBuf]| {
            route_with(&Args::parse(args.iter().copied()), wm, dirs)
        };
        for page in ["wifi", "bluetooth", "power"] {
            assert_eq!(route(&["ilia", "-p", page], "sway", &[]), Route::ShowHere);
        }
        assert_eq!(
            route(&["ilia", "-p", "calculator"], "i3", &[]),
            Route::Serve
        );
        // The window manager pages fail before anything is shown elsewhere,
        // unless -a shows the general pages.
        assert_eq!(
            route(&["ilia", "-p", "windows"], "Unknown", &[]),
            Route::FailHere
        );
        assert_eq!(
            route(&["ilia", "-a", "-p", "windows"], "Unknown", &[]),
            Route::Serve
        );
        // A built-in page has no menus.
        assert_eq!(
            route(&["ilia", "-p", "apps/net"], "i3", &[]),
            Route::FailHere
        );

        let dir = std::env::temp_dir().join(format!("ilia-route-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dirs = vec![dir.clone()];
        assert_eq!(
            route(&["ilia", "-p", "tools"], "i3", &dirs),
            Route::FailHere
        );
        assert_eq!(route(&["ilia", "-a"], "i3", &dirs), Route::Serve);
        std::fs::write(dir.join("tools.page"), "[Ilia Page]\n").unwrap();
        assert_eq!(
            route(&["ilia", "-p", "Tools"], "i3", &dirs),
            Route::ShowHere
        );
        assert_eq!(
            route(&["ilia", "-p", "tools/net"], "i3", &dirs),
            Route::ShowHere
        );
        // -a lists the page files too.
        assert_eq!(route(&["ilia", "-a"], "i3", &dirs), Route::ShowHere);
        assert_eq!(route(&["ilia", "-p", "apps"], "i3", &dirs), Route::Serve);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pages_that_use_the_terminal_run_in_the_caller() {
        assert_eq!(route_i3(&Args::parse(["ilia"])), Route::Serve);
        assert_eq!(
            route_i3(&Args::parse(["ilia", "-p", "Terminal", "-q"])),
            Route::Serve
        );
        assert_eq!(
            route_i3(&Args::parse(["ilia", "-a", "-p", "windows"])),
            Route::Serve
        );
        assert_eq!(
            route_i3(&Args::parse(["ilia", "-p", "textlist"])),
            Route::ShowHere
        );
        assert_eq!(
            route_i3(&Args::parse(["ilia", "-p", "tracker"])),
            Route::ShowHere
        );
        assert_eq!(
            route_i3(&Args::parse(["ilia", "-a", "-p", "tracker"])),
            Route::ShowHere
        );
        // -a cannot show the textlist page: the general pages follow an error.
        assert_eq!(
            route_i3(&Args::parse(["ilia", "-a", "-p", "textlist"])),
            Route::ShowHere
        );
        assert_eq!(
            route_i3(&Args::parse(["ilia", "-a", "-p", "nope"])),
            Route::ShowHere
        );
        assert_eq!(
            route_i3(&Args::parse(["ilia", "-p", "nope"])),
            Route::FailHere
        );
    }

    #[test]
    fn a_missing_stylesheet_fails_in_the_caller_on_every_page() {
        let missing = std::env::temp_dir().join(format!("ilia-gone-{}.css", std::process::id()));
        let missing = missing.to_string_lossy().into_owned();
        for args in [
            vec!["ilia", "-p", "textlist", "-t", missing.as_str()],
            vec!["ilia", "-p", "tracker", "-t", missing.as_str()],
            vec!["ilia", "-a", "-p", "nope", "-t", missing.as_str()],
            vec!["ilia", "-p", "nope", "-t", missing.as_str()],
        ] {
            assert_eq!(
                route_i3(&Args::parse(args.clone())),
                Route::FailHere,
                "{args:?}"
            );
        }
    }

    #[test]
    fn a_missing_stylesheet_fails_in_the_caller() {
        let missing = std::env::temp_dir().join(format!("ilia-missing-{}.css", std::process::id()));
        let missing = missing.to_string_lossy().into_owned();
        assert_eq!(
            route_i3(&Args::parse(["ilia", "-t", missing.as_str()])),
            Route::FailHere
        );
        let present = std::env::temp_dir().join(format!("ilia-present-{}.css", std::process::id()));
        std::fs::write(&present, "* {}\n").unwrap();
        let present_arg = present.to_string_lossy().into_owned();
        assert_eq!(
            route_i3(&Args::parse(["ilia", "-t", present_arg.as_str()])),
            Route::Serve
        );
        std::fs::remove_file(present).unwrap();
    }

    #[test]
    fn an_unfinished_call_survives_the_trip_to_the_dialog_code() {
        for reply in [Reply::Unresponsive, Reply::Unavailable] {
            assert_eq!(Reply::from_code(reply.code()), Some(reply));
        }
        assert_eq!(Reply::from_code(0), None);
    }
}
