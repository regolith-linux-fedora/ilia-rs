//! One ilia window per session, however it was started.
//!
//! The process whose window is up (the resident, or a call showing its own
//! window) holds the session's window slot: a listening abstract socket
//! named after the user and session, like the resident's. A process about
//! to put up a window connects to the holder first. The holder closes its
//! window, which ends its request and releases its input grab and the
//! slot, and answers with one byte; then the new window goes up.
//!
//! A holder that does not answer in time (a stopped process) is passed
//! over. On X11 its window is unmapped instead, which ends the input grab
//! it still holds, and the new holder takes the slot once it is free. The
//! stopped process finds the connection waiting when it resumes and closes
//! its window then, so a request given up on never comes back. A Wayland
//! client cannot take another client's surface off the screen, so there a
//! stopped holder is ended instead (see `replaced_stopped_holder`).
//!
//! A process may also only look at who holds the slot: it connects and
//! sends `channel::SLOT_PROBE`, and the holder keeps its window.
//!
//! A window goes up only once its process holds the slot. A call showing
//! its own window takes the slot before GTK even starts (`reserve`), so
//! the call that took it last is the one whose window is shown: an earlier
//! call taken over before its window is up exits at once, with status 0,
//! without showing anything (`watch_pending`). Two calls that both found
//! the slot free again bind it in turn; the one that loses asks the winner
//! to close, like any later call, rather than showing a window of its own.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use glib::translate::ToGlibPtr;
use gtk::prelude::*;

use crate::channel;

/// The total time a call may spend acquiring the slot. A holder that
/// does not answer is passed over before another window is mapped.
const ANSWER_TIMEOUT: Duration = Duration::from_millis(1000);
/// How often a holder that has not answered yet is checked for being
/// stopped.
const ANSWER_POLL: Duration = Duration::from_millis(50);
/// How many holders a call asks to close before it gives up on taking the
/// slot: each one asked has closed, so this only bounds a pathological
/// stream of new holders.
const MAX_ROUNDS: usize = 64;
/// How often a passed-over holder's slot is tried again.
const RETRY_INTERVAL: Duration = Duration::from_millis(100);
/// The holder's answer: its window is closed.
const CLOSED: u8 = b'K';
/// Sent by a process that takes the slot over.
const CLAIM: u8 = b'C';
/// How long a holder waits for a connecting process to say what it wants.
const INTENT_TIMEOUT: Duration = Duration::from_millis(250);

/// How long the takeover name stays bound after this process got the slot.
const TAKEOVER_LINGER: Duration = Duration::from_secs(1);

/// Set once this process ended a stopped holder to take its place.
static REPLACED_STOPPED_HOLDER: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The session's `takeover` name, bound while this process passes over
    /// a stopped holder (see `channel::takeover`): the caller of the stopped
    /// holder's window watches for it and exits, replaced.
    static TAKEOVER: RefCell<Option<OwnedFd>> = const { RefCell::new(None) };
}

/// Holds the takeover name a call of this process bound before showing its
/// own window.
pub fn hold_takeover(takeover: OwnedFd) {
    TAKEOVER.with(|held| *held.borrow_mut() = Some(takeover));
}

fn bind_takeover(env: &[(OsString, OsString)], uid: u32) {
    TAKEOVER.with(|held| {
        let mut held = held.borrow_mut();
        if held.is_none() {
            *held = channel::takeover(uid, env)
                .and_then(|address| UnixListener::bind_addr(&address))
                .ok()
                .map(OwnedFd::from);
        }
    });
}

/// Gives the takeover name up a while after this process got the slot, so
/// that the replaced caller has seen it.
fn release_takeover_later() {
    if TAKEOVER.with(|held| held.borrow().is_none()) {
        return;
    }
    glib::timeout_add_local_once(TAKEOVER_LINGER, || {
        TAKEOVER.with(|held| held.borrow_mut().take());
    });
}

/// Whether this process ended a stopped holder of its session's slot; the
/// session's resident instance may have been that holder.
pub fn replaced_stopped_holder() -> bool {
    REPLACED_STOPPED_HOLDER.load(Ordering::Relaxed)
}

/// What became of the process holding the slot when asked to close.
#[derive(Debug, Eq, PartialEq)]
enum Holder {
    /// Its window is closed, or there is no holder any more.
    Closed,
    /// This user's process did not answer in time.
    Silent(i32),
    /// This user's process `pid` is stopped and cannot answer.
    Stopped(i32),
    /// Another user's process holds the name.
    Foreign,
}

pub struct WindowSlot {
    address: SocketAddr,
    /// The session's environment, which names its takeover socket.
    env: Vec<(OsString, OsString)>,
    /// The root window property that names the holder's X11 window.
    property: String,
    uid: u32,
    /// Closes this process's window when another one takes over.
    on_claimed: RefCell<Rc<dyn Fn()>>,
    /// The bound slot, and the main loop source answering takeovers once
    /// the window is up.
    held: RefCell<Option<(UnixListener, Option<glib::SourceId>)>>,
    /// Answers takeovers while the slot is held before the window is up.
    pending: RefCell<Option<PendingWatch>>,
    /// The holder `reserve` could not take the slot from.
    passed_over: RefCell<Option<Holder>>,
    retry: RefCell<Option<glib::SourceId>>,
    /// The X11 window to name while the slot is held.
    window: Cell<Option<u64>>,
    published: Cell<bool>,
    retirement: RefCell<Option<Retirement>>,
}

/// The thread that ends this process when a later call takes the slot
/// over before this process's window is up.
struct PendingWatch {
    /// Written to stop the thread.
    wake: OwnedFd,
    thread: JoinHandle<()>,
}

impl WindowSlot {
    /// The slot of the session `env` belongs to. `None` when the session
    /// has no usable name.
    pub fn new(env: &[(OsString, OsString)], on_claimed: Rc<dyn Fn()>) -> Option<Rc<Self>> {
        let uid = channel::current_uid();
        let (address, hash) = channel::window_slot(uid, env).ok()?;
        if !channel::is_resident(std::process::id() as i32, uid, env) {
            install_standalone_replacement_exit();
        }
        Some(Rc::new(Self {
            address,
            env: env.to_vec(),
            property: format!("_ILIA_WINDOW_{uid}_{hash:016x}"),
            uid,
            on_claimed: RefCell::new(on_claimed),
            held: RefCell::new(None),
            pending: RefCell::new(None),
            passed_over: RefCell::new(None),
            retry: RefCell::new(None),
            window: Cell::new(None),
            published: Cell::new(false),
            retirement: RefCell::new(None),
        }))
    }

    /// Sets what closes this process's window when another one takes over.
    pub fn set_on_claimed(&self, on_claimed: Rc<dyn Fn()>) {
        *self.on_claimed.borrow_mut() = on_claimed;
    }

    /// Takes the slot for a window this process has yet to build, closing
    /// the window of its holder, before GTK starts. Until `claim` puts the
    /// window up, a later call taking the slot over ends this process with
    /// status 0: that call replaces this one, which shows nothing.
    pub fn reserve(self: &Rc<Self>) {
        match self.acquire() {
            None => self.watch_pending(),
            Some(holder) => *self.passed_over.borrow_mut() = Some(holder),
        }
    }

    /// Takes the slot for `window`, closing the window of its holder, if
    /// `reserve` has not already. Only a successful claim may show it.
    pub fn claim(self: &Rc<Self>, window: &gtk::Window) -> bool {
        self.window.set(x11_window_id(window));
        if self.retirement.borrow().is_none() {
            *self.retirement.borrow_mut() = Retirement::start(self.uid, &self.env);
        }
        let passed_over = self.passed_over.borrow_mut().take();
        if self.held.borrow().is_none() {
            let holder = match passed_over {
                // Asked while reserving already: take the slot only if it
                // has become free since.
                Some(holder) => (!self.bind_listener()).then_some(holder),
                None => self.acquire(),
            };
            if let Some(holder) = holder {
                if matches!(holder, Holder::Foreign) {
                    // Never replace another user's holder.
                    self.release();
                    return false;
                }
                self.pass_over(holder);
                self.retry_later();
                return true;
            }
        }
        self.stop_watching_pending();
        self.serve();
        self.publish();
        release_takeover_later();
        true
    }

    /// Gives the slot up: this process shows no window any more.
    pub fn release(&self) {
        self.retirement.borrow_mut().take();
        self.unpublish();
        self.stop_watching_pending();
        if let Some((listener, source)) = self.held.borrow_mut().take() {
            if let Some(source) = source {
                source.remove();
            }
            drop(listener);
        }
        if let Some(retry) = self.retry.borrow_mut().take() {
            retry.remove();
        }
        self.passed_over.borrow_mut().take();
        self.window.set(None);
    }

    /// Binds the slot, asking each holder in turn to close. `None` once
    /// bound; otherwise the holder that neither closed nor went away.
    /// Another call may bind the slot a holder has just freed: that call is
    /// then the holder asked next, so a window only ever goes up in the
    /// process that holds the slot.
    fn acquire(&self) -> Option<Holder> {
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        for _ in 0..MAX_ROUNDS {
            if self.bind_listener() {
                return None;
            }
            match self.ask_holder_to_close(deadline) {
                Holder::Closed => {}
                holder => {
                    if self.bind_listener() {
                        return None;
                    }
                    if matches!(holder, Holder::Stopped(_) | Holder::Silent(_)) {
                        bind_takeover(&self.env, self.uid);
                    }
                    return Some(holder);
                }
            }
        }
        // A pathological stream of replacements has no single holder
        // that this call may safely pass over.
        Some(Holder::Foreign)
    }

    /// Puts this process's window up past a holder that did not close.
    fn pass_over(&self, holder: Holder) {
        match holder {
            Holder::Stopped(pid) | Holder::Silent(pid) if !is_x11() => {
                let kill_holder = matches!(holder, Holder::Stopped(_))
                    || channel::is_resident(pid, self.uid, &self.env);
                if !kill_holder {
                    // Queue the standalone caller's successful exit before
                    // disconnecting GDK. Target its main thread so the exit
                    // handler runs before it can dispatch a fatal display error
                    // when it next gets CPU. A stopped holder still needs KILL.
                    // SAFETY: tgkill sends a signal to this user's authenticated
                    // holder, whose process ID also names its main thread.
                    unsafe { libc::syscall(libc::SYS_tgkill, pid, pid, libc::SIGUSR2) };
                }
                // Shutdown through an independently scheduled helper: even
                // a signalled SCHED_IDLE process may get no CPU to exit.
                let disconnected = retire_holder(self.uid, &self.env, pid);
                if disconnected || !kill_holder {
                    if let Some(display) = gtk::gdk::Display::default() {
                        display.sync();
                        display.sync();
                    }
                }
                // SAFETY: kill only sends a signal, to this user's process.
                if kill_holder && unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
                    REPLACED_STOPPED_HOLDER.store(true, Ordering::Relaxed);
                }
            }
            Holder::Stopped(_) | Holder::Silent(_) => self.unmap_holder_window(),
            Holder::Closed | Holder::Foreign => {}
        }
    }

    fn bind_listener(&self) -> bool {
        if self.held.borrow().is_some() {
            return true;
        }
        let Ok(listener) = UnixListener::bind_addr(&self.address) else {
            return false;
        };
        if listener.set_nonblocking(true).is_err() {
            return false;
        }
        *self.held.borrow_mut() = Some((listener, None));
        true
    }

    /// Answers takeovers in the main loop: the window is going up.
    fn serve(self: &Rc<Self>) {
        let mut held = self.held.borrow_mut();
        let Some((listener, source @ None)) = held.as_mut() else {
            return;
        };
        let weak = Rc::downgrade(self);
        *source = Some(glib::unix_fd_add_local(
            listener.as_raw_fd(),
            glib::IOCondition::IN,
            move |_, _| match weak.upgrade() {
                Some(slot) => slot.answer(),
                None => glib::ControlFlow::Break,
            },
        ));
    }

    /// Ends this process when another call takes the slot over before the
    /// window is up. The main loop may not run until then, so a thread
    /// answers instead; `stop_watching_pending` ends it before the window
    /// goes up, and from then on the main loop answers.
    fn watch_pending(&self) {
        let Some(listener) = self.held.borrow().as_ref().map(|(l, _)| l.as_raw_fd()) else {
            return;
        };
        let mut pipe = [-1; 2];
        // SAFETY: pipe2 fills in two descriptors, owned below.
        if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return;
        }
        // SAFETY: both descriptors were just created and are owned here.
        let (wait, wake) =
            unsafe { (OwnedFd::from_raw_fd(pipe[0]), OwnedFd::from_raw_fd(pipe[1])) };
        let uid = self.uid;
        let spawned = std::thread::Builder::new()
            .name("ilia-slot".into())
            .spawn(move || exit_when_taken_over(listener, wait, uid));
        if let Ok(thread) = spawned {
            *self.pending.borrow_mut() = Some(PendingWatch { wake, thread });
        }
    }

    fn stop_watching_pending(&self) {
        let Some(PendingWatch { wake, thread }) = self.pending.borrow_mut().take() else {
            return;
        };
        // SAFETY: a one-byte write to the pipe this process owns.
        unsafe { libc::write(wake.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
        let _ = thread.join();
    }

    /// Another process takes over: close the window, then say so.
    fn answer(&self) -> glib::ControlFlow {
        loop {
            let accepted = match self.held.borrow().as_ref() {
                Some((listener, _)) => listener.accept(),
                None => return glib::ControlFlow::Break,
            };
            match accepted {
                Ok((stream, _)) => {
                    // Only the same user's calls take this user's window.
                    if channel::peer_uid(&stream) != Some(self.uid) || !wants_window(&stream) {
                        continue;
                    }
                    let on_claimed = self.on_claimed.borrow().clone();
                    on_claimed();
                    // The input grab must be gone at the server before the
                    // new window asks for one.
                    if let Some(display) = gtk::gdk::Display::default() {
                        display.sync();
                    }
                    self.release();
                    let _ = (&stream).write_all(&[CLOSED]);
                    return glib::ControlFlow::Break;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return glib::ControlFlow::Continue,
            }
        }
    }

    /// Asks the holder to close its window.
    fn ask_holder_to_close(&self, deadline: Instant) -> Holder {
        let Ok(stream) = UnixStream::connect_addr(&self.address) else {
            // Nobody listens: the slot has just become free.
            return Holder::Closed;
        };
        // Another user may have bound this name: it gets no say over this
        // user's windows, nor they over its.
        let pid = match channel::peer_credentials(&stream) {
            Some((pid, uid)) if uid == self.uid => pid,
            _ => return Holder::Foreign,
        };
        // A holder that is stopped now reads this when it resumes.
        let _ = channel::send_byte(&stream, CLAIM);
        // A stopped holder cannot answer.
        let stopped = || channel::process_stopped(pid).then_some(pid);
        if let Some(pid) = stopped() {
            return Holder::Stopped(pid);
        }
        // This call already waited for this resident before starting
        // GTK. Do not spend another timeout waiting for its window slot.
        let bypassed = TAKEOVER.with(|held| held.borrow().is_some())
            && channel::is_resident(pid, self.uid, &self.env);
        if bypassed
            || Instant::now() >= deadline
            || stream.set_read_timeout(Some(ANSWER_POLL)).is_err()
        {
            return Holder::Silent(pid);
        }
        let mut byte = [0u8; 1];
        loop {
            match (&stream).read(&mut byte) {
                // The answer, or the holder went away.
                Ok(_) => return Holder::Closed,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    if let Some(pid) = stopped() {
                        return Holder::Stopped(pid);
                    }
                    if Instant::now() >= deadline {
                        return Holder::Silent(pid);
                    }
                }
                // The holder went away before taking the connection.
                Err(_) => return Holder::Closed,
            }
        }
    }

    fn retry_later(self: &Rc<Self>) {
        if self.retry.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local(RETRY_INTERVAL, move || {
            let Some(slot) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if slot.bind_listener() {
                slot.retry.borrow_mut().take();
                slot.serve();
                slot.publish();
                release_takeover_later();
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        *self.retry.borrow_mut() = Some(source);
    }

    /// Names the window on the X11 root window, so that a call passing a
    /// stopped holder over can unmap it.
    fn publish(&self) {
        let (Some(window), Some(root)) = (self.window.get(), x11_root()) else {
            return;
        };
        gtk::gdk::property_change(
            &root,
            &gtk::gdk::Atom::intern(&self.property),
            &gtk::gdk::Atom::intern("STRING"),
            8,
            gtk::gdk::PropMode::Replace,
            gtk::gdk::ChangeData::UChars(window.to_string().as_bytes()),
        );
        self.published.set(true);
        if let Some(display) = gtk::gdk::Display::default() {
            display.flush();
        }
    }

    fn unpublish(&self) {
        if !self.published.replace(false) {
            return;
        }
        if let Some(root) = x11_root() {
            gtk::gdk::property_delete(&root, &gtk::gdk::Atom::intern(&self.property));
        }
    }

    /// Unmaps the window a holder that did not answer named. Its input
    /// grab ends with it: X releases a grab whose window stops being
    /// viewable.
    fn unmap_holder_window(&self) {
        let Some(root) = x11_root() else {
            return;
        };
        let Some((_, _, data)) = gtk::gdk::property_get(
            &root,
            &gtk::gdk::Atom::intern(&self.property),
            &gtk::gdk::Atom::intern("STRING"),
            0,
            32,
            0,
        ) else {
            return;
        };
        let Some(window) = std::str::from_utf8(&data)
            .ok()
            .and_then(|text| text.trim_end_matches('\0').parse::<libc::c_ulong>().ok())
        else {
            return;
        };
        let Some(display) = gtk::gdk::Display::default() else {
            return;
        };
        let raw: *mut gtk::gdk::ffi::GdkDisplay = display.to_glib_none().0;
        // SAFETY: plain Xlib calls on GDK's own connection; X errors (the
        // window is gone already) are trapped and ignored.
        unsafe {
            gdk_x11_display_error_trap_push(raw);
            XUnmapWindow(gdk_x11_display_get_xdisplay(raw), window);
            gdk_x11_display_error_trap_pop_ignored(raw);
        }
        display.sync();
    }
}

/// Whether a process that connected to the slot takes it over, rather than
/// only probing who holds it. One that has gone away already is a process
/// that gave up waiting for a stopped holder: its request still replaces
/// this window.
fn wants_window(stream: &UnixStream) -> bool {
    if stream.set_read_timeout(Some(INTENT_TIMEOUT)).is_err() {
        return true;
    }
    let mut byte = [0u8; 1];
    loop {
        match (&*stream).read(&mut byte) {
            Ok(0) => return true,
            Ok(_) => return byte[0] != channel::SLOT_PROBE,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// The thread of `WindowSlot::watch_pending`: waits on the slot's
/// `listener` until `wait` becomes readable, and ends the process, with
/// status 0, when one of this user's calls takes the slot over. The
/// window is not up, so there is nothing to close, and the caller of this
/// process is replaced. The listener stays open until the thread is joined.
fn exit_when_taken_over(listener: RawFd, wait: OwnedFd, uid: u32) {
    loop {
        let mut fds = [
            libc::pollfd {
                fd: listener,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wait.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: poll on two descriptors that stay open meanwhile.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if fds[0].revents & !libc::POLLIN != 0 {
            return;
        }
        if fds[0].revents == 0 {
            if fds[1].revents != 0 {
                return;
            }
            continue;
        }
        // Drain queued claims before honoring the wake-up. Otherwise a
        // starved watcher could hand a cancelled request back to GTK.
        // SAFETY: accept4 on the listening socket; a returned descriptor is
        // owned by the stream.
        let fd = unsafe {
            libc::accept4(
                listener,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if fd < 0 {
            match io::Error::last_os_error().kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => continue,
                _ => return,
            }
        }
        // SAFETY: a new descriptor owned here.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        if channel::peer_uid(&stream) == Some(uid) && wants_window(&stream) {
            // SAFETY: _exit ends the process without running anything else.
            unsafe { libc::_exit(0) };
        }
    }
}

// A passed-over standalone caller must return success even if GDK's
// compositor connection has already been retired. The replacement signal is
// delivered to its main thread before that thread returns to GDK; unlike a
// main-loop callback or a watcher thread, it cannot lose a scheduling race to
// GDK's fatal display-error path. Pending callers still drain queued CLAIMs.
fn install_standalone_replacement_exit() {
    extern "C" fn exit_replaced(_: libc::c_int) {
        // SAFETY: _exit is async-signal-safe and runs no GTK or Rust cleanup.
        unsafe { libc::_exit(0) };
    }
    // SAFETY: sigaction and sigset operations receive initialized local
    // storage. Only standalone processes install this handler; SIGUSR2 is
    // reserved for a same-user slot replacement and unblocked on this thread.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = exit_replaced as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut());
        let mut signals: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGUSR2);
        libc::sigprocmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut());
    }
}

fn is_x11() -> bool {
    gtk::gdk::Display::default().is_some_and(|display| display.type_().name() == "GdkX11Display")
}

fn x11_root() -> Option<gtk::gdk::Window> {
    if !is_x11() {
        return None;
    }
    gtk::gdk::Screen::default().and_then(|screen| screen.root_window())
}

fn x11_window_id(window: &gtk::Window) -> Option<u64> {
    if !is_x11() {
        return None;
    }
    window.realize();
    let gdk_window = window.window()?;
    let raw: *mut gtk::gdk::ffi::GdkWindow = gdk_window.to_glib_none().0;
    // SAFETY: the window belongs to the X11 display.
    Some(unsafe { gdk_x11_window_get_xid(raw) })
}

#[link(name = "gdk-3")]
extern "C" {
    fn gdk_x11_window_get_xid(window: *mut gtk::gdk::ffi::GdkWindow) -> libc::c_ulong;
    fn gdk_x11_display_get_xdisplay(display: *mut gtk::gdk::ffi::GdkDisplay) -> *mut libc::c_void;
    fn gdk_x11_display_error_trap_push(display: *mut gtk::gdk::ffi::GdkDisplay);
    fn gdk_x11_display_error_trap_pop_ignored(display: *mut gtk::gdk::ffi::GdkDisplay);
}

#[link(name = "X11")]
extern "C" {
    fn XUnmapWindow(display: *mut libc::c_void, window: libc::c_ulong) -> libc::c_int;
}

/// An independently scheduled process holding a duplicate of this
/// window's Wayland socket. A replacement can shut that connection down
/// even when GTK cannot run; closing the window normally ends the helper.
struct Retirement {
    lifetime: Option<OwnedFd>,
    child: std::process::Child,
}

impl Drop for Retirement {
    fn drop(&mut self) {
        self.lifetime.take();
        let _ = self.child.wait();
    }
}

fn retirement_address(uid: u32, env: &[(OsString, OsString)], pid: i32) -> io::Result<SocketAddr> {
    use std::os::linux::net::SocketAddrExt;
    let (_, hash) = channel::window_slot(uid, env)?;
    SocketAddr::from_abstract_name(format!(
        "org.regolith-linux.ilia/{uid}/{hash:016x}/retire/{pid}"
    ))
}

fn retire_holder(uid: u32, env: &[(OsString, OsString)], pid: i32) -> bool {
    let Ok(address) = retirement_address(uid, env, pid) else {
        return false;
    };
    let Ok(mut stream) = UnixStream::connect_addr(&address) else {
        return false;
    };
    if channel::peer_uid(&stream) != Some(uid)
        || stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .is_err()
        || stream
            .set_write_timeout(Some(Duration::from_millis(250)))
            .is_err()
        || stream.write_all(b"R").is_err()
    {
        return false;
    }
    let mut answer = [0];
    stream.read_exact(&mut answer).is_ok() && answer == [CLOSED]
}

impl Retirement {
    fn start(uid: u32, env: &[(OsString, OsString)]) -> Option<Self> {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let display = gtk::gdk::Display::default()?;
        if display.type_().name() != "GdkWaylandDisplay" {
            return None;
        }
        let raw: *mut gtk::gdk::ffi::GdkDisplay = display.to_glib_none().0;
        // SAFETY: this is GDK's live Wayland display.
        let socket = unsafe { wl_display_get_fd(gdk_wayland_display_get_wl_display(raw)) };
        let address = retirement_address(uid, env, std::process::id() as i32).ok()?;
        let listener = UnixListener::bind_addr(&address).ok()?;
        let mut pipe = [-1; 2];
        // SAFETY: pipe2 creates two owned descriptors, wrapped immediately.
        if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return None;
        }
        let (wait, lifetime) =
            unsafe { (OwnedFd::from_raw_fd(pipe[0]), OwnedFd::from_raw_fd(pipe[1])) };
        // Duplicate above the destination descriptors so pre_exec cannot
        // overwrite a source while it transfers the three descriptors.
        let sources = [listener.as_raw_fd(), wait.as_raw_fd(), socket];
        let mut owned = Vec::new();
        for source in sources {
            // SAFETY: fcntl duplicates a live descriptor; the result is owned.
            let duplicate = unsafe { libc::fcntl(source, libc::F_DUPFD_CLOEXEC, 10) };
            if duplicate < 0 {
                return None;
            }
            owned.push(unsafe { OwnedFd::from_raw_fd(duplicate) });
        }
        let sources = [
            owned[0].as_raw_fd(),
            owned[1].as_raw_fd(),
            owned[2].as_raw_fd(),
        ];
        // The launcher binary, even if a newer one has replaced its file.
        let mut command = Command::new("/proc/self/exe");
        command
            .arg0("ilia-window-retire")
            .env_clear()
            .env("ILIA_WINDOW_RETIRE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only descriptor syscalls run between fork and exec.
        unsafe {
            command.pre_exec(move || {
                for (index, source) in sources.into_iter().enumerate() {
                    if libc::dup2(source, index as i32 + 3) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if libc::close_range(6, libc::c_uint::MAX, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().ok()?;
        Some(Self {
            lifetime: Some(lifetime),
            child,
        })
    }
}

#[link(name = "gdk-3")]
extern "C" {
    fn gdk_wayland_display_get_wl_display(
        display: *mut gtk::gdk::ffi::GdkDisplay,
    ) -> *mut std::ffi::c_void;
}

#[link(name = "wayland-client")]
extern "C" {
    fn wl_display_get_fd(display: *mut std::ffi::c_void) -> libc::c_int;
}

#[cfg(test)]
mod tests {
    use crate::channel::process_stopped;

    #[test]
    fn a_running_process_is_not_stopped() {
        assert!(!process_stopped(std::process::id() as i32));
        assert!(!process_stopped(-1));
    }
}
