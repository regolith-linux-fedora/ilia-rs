//! Resident mode: one hidden launcher per user and session that shows the
//! dialog for later calls, so it opens without starting a process.
//!
//! The first call of a session starts the resident (see `remote`). Every
//! request builds a new dialog from the current desktop entries, settings
//! and window manager state, exactly as a fresh process would, and runs
//! with the calling process's standard streams, environment, working
//! directory and umask while it is shown. Between requests the resident
//! shows nothing, holds no grab and only waits on its sockets.
//!
//! What a cold start prints while starting up, GTK's own messages, the
//! resident records once and repeats on the standard error of every
//! request it shows, so that each caller sees the same output a cold start
//! would have given it. Whether suspends can be watched may change while
//! it is hidden (the system bus starts later): until it is connected, each
//! request tries again and gets the message of its own attempt.

use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::rc::{Rc, Weak};
use std::sync::OnceLock;
use std::time::Duration;

use gio::prelude::*;
use gtk::prelude::*;

use crate::application::{
    catch_terminating_signals, close_on_lock, close_on_sleep, end_by_signal, install_style,
    is_wayland_display, opens_apps_page, pending_signal, prepare_window, read_signal, remove_style,
    style_provider, SharedConnection,
};
use crate::channel::{self, Kind, Request, ACCEPTED, COMMIT, DECLINED};
use crate::dialog::{self, SharedSeat};
use crate::slot::WindowSlot;
use crate::{apps, ipc, keybindings, page_table, panels};

/// Set by the caller that starts a resident: the descriptor of the socket
/// it bound for the session.
pub const LISTEN_FD_VAR: &str = "ILIA_RESIDENT_LISTEN_FD";
pub const SCHEMA: &str = "org.regolith-linux.ilia";
pub const RESIDENT_KEY: &str = "resident-mode";

/// How long a caller may take to send its request and to commit to it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
/// After the window manager's socket closes, how often and how many times
/// to look for it again before retiring (i3 restarts in place).
const WM_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const WM_RETRIES: u32 = 8;

/// The listening socket a starting caller passed down, if this process is
/// a resident being started.
pub fn inherited_listener() -> Option<UnixListener> {
    let value = std::env::var_os(LISTEN_FD_VAR)?;
    // Programs the resident launches must not see it.
    std::env::remove_var(LISTEN_FD_VAR);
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
    // SAFETY: the starting caller handed this listening socket over.
    (status == 0 && listening != 0).then(|| unsafe { UnixListener::from_raw_fd(fd) })
}

/// Runs the resident until it retires.
pub fn run(listener: UnixListener) -> i32 {
    // The caller saw the setting on; it may have been switched off since.
    if !crate::remote::resident_mode_enabled() {
        return 0;
    }
    // SAFETY: F_SETFD only changes this descriptor's flags; programs the
    // resident launches must not hold the session's socket.
    let cloexec = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    if cloexec == -1 || listener.set_nonblocking(true).is_err() {
        return 1;
    }
    let own_env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let wm_name = page_table::wm_name();
    // GTK reports problems with its modules, theme or display while it
    // starts, which happens once here.
    let capture = Cell::new(StderrCapture::begin());
    // Not unique on the session bus: residents of other sessions may share
    // it, and calls reach this one over its own socket.
    let app = gtk::Application::new(
        Some("org.regolith.launcher"),
        gio::ApplicationFlags::NON_UNIQUE,
    );
    let listener = Cell::new(Some(listener));
    let resident = Rc::new(RefCell::new(None::<Rc<Resident>>));
    let resident_for_activate = resident.clone();
    app.connect_activate(move |app| {
        if let Some(listener) = listener.take() {
            guard_closed_window_accessibles();
            let started = Resident::start(app, listener, own_env.clone(), wm_name);
            if let Some(capture) = capture.take() {
                *started.startup_messages.borrow_mut() = capture.finish();
            }
            *resident_for_activate.borrow_mut() = Some(started);
        }
    });
    // A terminating signal ends the resident like a cold launcher: the
    // dialog shown closes, its caller exits, and then the process ends as
    // the signal would have ended it.
    let signalled = Rc::new(Cell::new(None::<i32>));
    let signals = catch_terminating_signals();
    // SIGUSR2 is how a newer call ends a holder of the session's window
    // that is unresponsive (see `slot`): it keeps its default action.
    // SAFETY: restoring a default action touches no memory of this process.
    unsafe { libc::signal(libc::SIGUSR2, libc::SIG_DFL) };
    if let Some(signals) = signals {
        let (resident, signalled) = (resident.clone(), signalled.clone());
        glib::source::unix_fd_add_local(signals, glib::IOCondition::IN, move |fd, _| {
            if let Some(signal) = read_signal(fd) {
                signalled.set(signalled.get().or(Some(signal)));
                if let Some(resident) = resident.borrow().as_ref() {
                    resident.quit();
                }
            }
            glib::ControlFlow::Continue
        });
    }
    app.run_with_args(&["ilia"]);
    if let Some(signal) = signalled.get().or_else(pending_signal) {
        end_by_signal(signal);
    }
    0
}

/// The calling process of the request being shown.
struct Caller {
    id: u64,
    stream: UnixStream,
    /// stdin, stdout, stderr and the working directory.
    fds: Vec<OwnedFd>,
    env: Vec<(OsString, OsString)>,
    umask: u32,
    /// Notices the caller going away while its dialog is shown.
    watch: Option<glib::SourceId>,
}

struct Showing {
    window: gtk::Window,
    seat: SharedSeat,
    provider: Option<gtk::CssProvider>,
    status: i32,
    caller: Caller,
}

struct Resident {
    app: gtk::Application,
    _hold: gio::ApplicationHoldGuard,
    own_env: Vec<(OsString, OsString)>,
    own_umask: u32,
    /// `channel::program_identity` of this process.
    program: Vec<u8>,
    uid: u32,
    wm_name: &'static str,
    is_wayland: bool,
    settings: Option<gio::Settings>,
    null: OwnedFd,
    listener: RefCell<Option<(UnixListener, glib::SourceId)>>,
    showing: RefCell<Option<Showing>>,
    /// The request whose streams, environment and directory are in effect.
    entered: Cell<Option<u64>>,
    next_id: Cell<u64>,
    retiring: Cell<bool>,
    system_bus: SharedConnection,
    wm_watch: RefCell<Option<(UnixStream, glib::SourceId)>>,
    /// Held while a dialog is shown: one window per session.
    slot: RefCell<Option<Rc<WindowSlot>>>,
    /// What this process printed while starting up.
    startup_messages: RefCell<Vec<u8>>,
    /// A system bus connection attempt is under way.
    connecting: Cell<bool>,
    /// The request last told why suspends cannot be watched.
    told_suspend: Cell<Option<u64>>,
}

impl Resident {
    fn start(
        app: &gtk::Application,
        listener: UnixListener,
        own_env: Vec<(OsString, OsString)>,
        wm_name: &'static str,
    ) -> Rc<Self> {
        let null = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")
            .map(OwnedFd::from)
            .expect("/dev/null");
        let settings = gio::SettingsSchemaSource::default()
            .and_then(|source| source.lookup(SCHEMA, true))
            .filter(|schema| schema.has_key(RESIDENT_KEY))
            .map(|schema| gio::Settings::new_full(&schema, None::<&gio::SettingsBackend>, None));
        let resident = Rc::new(Self {
            app: app.clone(),
            _hold: app.hold(),
            own_env,
            own_umask: current_umask(),
            program: channel::program_identity(),
            uid: channel::current_uid(),
            wm_name,
            is_wayland: is_wayland_display(),
            settings,
            null,
            listener: RefCell::new(None),
            showing: RefCell::new(None),
            entered: Cell::new(None),
            next_id: Cell::new(1),
            retiring: Cell::new(false),
            system_bus: Rc::new(RefCell::new(None)),
            wm_watch: RefCell::new(None),
            slot: RefCell::new(None),
            startup_messages: RefCell::new(Vec::new()),
            connecting: Cell::new(false),
            told_suspend: Cell::new(None),
        });
        let weak = Rc::downgrade(&resident);
        *resident.slot.borrow_mut() = WindowSlot::new(
            &resident.own_env,
            Rc::new(move || {
                if let Some(resident) = weak.upgrade() {
                    resident.dismiss();
                }
            }),
        );
        resident.listen(listener);
        resident.follow_setting();
        resident.watch_window_manager();
        close_on_lock(app, resident.dismisser());
        resident.watch_suspend();
        resident
    }

    /// Closes the shown dialog, for as long as the resident lives.
    fn dismisser(self: &Rc<Self>) -> Rc<dyn Fn()> {
        let weak = Rc::downgrade(self);
        Rc::new(move || {
            if let Some(resident) = weak.upgrade() {
                resident.dismiss();
            }
        })
    }

    /// Connects to the system bus to close the dialog on a suspend, unless
    /// connected or trying already. A failure goes to the request shown
    /// when it is known, as a cold start of that request would print it
    /// once its window is up; the next request tries again. Once connected
    /// the resident stays so: when the bus goes away, GLib ends the
    /// process and the next call starts a new one.
    fn watch_suspend(self: &Rc<Self>) {
        if self.connecting.get() || self.system_bus.borrow().is_some() {
            return;
        }
        self.connecting.set(true);
        let weak = Rc::downgrade(self);
        close_on_sleep(&self.system_bus, self.dismisser(), move |result| {
            let Some(resident) = weak.upgrade() else {
                return;
            };
            resident.connecting.set(false);
            let Err(message) = result else {
                return;
            };
            let shown = resident
                .showing
                .borrow()
                .as_ref()
                .map(|showing| showing.caller.id);
            if shown.is_some() && shown != resident.told_suspend.get() {
                eprintln!("{message}");
                resident.told_suspend.set(shown);
            }
        });
    }

    fn listen(self: &Rc<Self>, listener: UnixListener) {
        let weak = Rc::downgrade(self);
        let source =
            glib::unix_fd_add_local(listener.as_raw_fd(), glib::IOCondition::IN, move |_, _| {
                match weak.upgrade() {
                    Some(resident) => resident.accept_calls(),
                    None => glib::ControlFlow::Break,
                }
            });
        *self.listener.borrow_mut() = Some((listener, source));
    }

    /// Retires when `resident-mode` is switched off.
    fn follow_setting(self: &Rc<Self>) {
        let Some(settings) = &self.settings else {
            self.retire();
            return;
        };
        let weak = Rc::downgrade(self);
        settings.connect_changed(Some(RESIDENT_KEY), move |settings, key| {
            if let Some(resident) = weak.upgrade() {
                if !settings.boolean(key) {
                    resident.retire();
                }
            }
        });
        // GSettings reports changes of keys that were read.
        if !settings.boolean(RESIDENT_KEY) {
            self.retire();
        }
    }

    fn accept_calls(self: &Rc<Self>) -> glib::ControlFlow {
        loop {
            let accepted = match self.listener.borrow().as_ref() {
                Some((listener, _)) => listener.accept(),
                // Retired while handling a call.
                None => return glib::ControlFlow::Break,
            };
            match accepted {
                Ok((stream, _)) => self.handle(stream),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return glib::ControlFlow::Continue,
            }
        }
    }

    fn handle(self: &Rc<Self>, stream: UnixStream) {
        if channel::peer_uid(&stream) != Some(self.uid)
            || stream.set_nonblocking(false).is_err()
            || stream.set_read_timeout(Some(REQUEST_TIMEOUT)).is_err()
            || stream.set_write_timeout(Some(REQUEST_TIMEOUT)).is_err()
        {
            return;
        }
        let Ok(request) = channel::receive(&stream) else {
            return;
        };
        if !channel::environment_matches(&self.own_env, &request.env)
            || request.program != self.program
        {
            // This process cannot follow the caller's locations, locale or
            // settings backend, or it runs another build of the launcher
            // (upgraded since it started): let the call start its own
            // resident.
            self.retire_listener();
            let _ = channel::send_byte(&stream, DECLINED);
            self.quit();
            return;
        }
        if self.retiring.get() || channel::send_byte(&stream, ACCEPTED).is_err() {
            let _ = channel::send_byte(&stream, DECLINED);
            return;
        }
        // A caller that gave up waiting has closed the connection: its
        // request must not be shown any more.
        let mut commit = [0u8; 1];
        if !matches!((&stream).read(&mut commit), Ok(1)) || commit[0] != COMMIT {
            return;
        }
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(None);
        match request.kind {
            Kind::Dismiss => {
                self.dismiss();
                let _ = (&stream).write_all(&channel::finished_message(0));
            }
            Kind::Show => self.show(request, stream),
        }
    }

    fn show(self: &Rc<Self>, request: Request, stream: UnixStream) {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let args = crate::cli::parse_args(request.args);
        let caller = Caller {
            id,
            stream,
            fds: request.fds,
            env: request.env,
            umask: request.umask,
            watch: None,
        };
        // Messages go to the caller's stderr, launched programs start with
        // its environment and in its directory, and a relative -t path is
        // the caller's.
        self.enter(&caller);
        // What a cold start would have printed while starting up, stamped
        // with the time as GLib stamps its messages.
        let startup_messages = self.startup_messages.borrow();
        if !startup_messages.is_empty() {
            let _ = io::stderr().write_all(&restamp(&startup_messages, &glib_timestamp()));
        }
        drop(startup_messages);
        // A cold start connects to the system bus as it starts: so does
        // the request, as long as the resident is not connected. It needs
        // the caller's environment, which names the bus.
        self.watch_suspend();
        // A new process would read the desktop entries and the window
        // manager's bindings now; so does every request.
        apps::refresh_entries();
        keybindings::forget_session_rows();
        if opens_apps_page(&args) {
            apps::prefetch_apps();
        }
        let seat: SharedSeat = Rc::new(RefCell::new(None));
        let weak = Rc::downgrade(self);
        let on_close: Rc<dyn Fn()> = Rc::new(move || {
            if let Some(resident) = weak.upgrade() {
                resident.finish(id);
            }
        });
        let built = dialog::build(
            &self.app,
            &args,
            seat.clone(),
            self.wm_name,
            self.is_wayland,
            on_close,
        )
        .and_then(|window| {
            if !prepare_window(&window, self.is_wayland) {
                window.close();
                return Err(());
            }
            match style_provider(&args) {
                Ok(provider) => Ok((window, provider)),
                Err(()) => {
                    window.close();
                    Err(())
                }
            }
        });
        let Ok((window, provider)) = built else {
            // A failing call leaves a shown dialog alone.
            self.release(caller, 1);
            if let Some(showing) = self.showing.borrow().as_ref() {
                self.enter(&showing.caller);
            }
            return;
        };
        // The new call replaces the shown one: there is one dialog at most,
        // also counting windows that calls show themselves.
        self.close_current();
        install_style(&window, provider.as_ref());
        let slot = self.slot.borrow().clone();
        if let Some(slot) = slot {
            if !slot.claim(&window) {
                window.close();
                self.release(caller, 0);
                return;
            }
        }
        window.show_all();
        let mut status = 0;
        if !self.is_wayland {
            match dialog::grab_inputs(&window) {
                Some(grabbed) => *seat.borrow_mut() = Some(grabbed),
                None => {
                    eprint!("Failed to acquire access to input devices, aborting.");
                    status = 1;
                }
            }
        }
        // Send the window to the display server now: work the pages queued
        // (the Commands page's PATH scan) would otherwise delay it.
        gtk::prelude::WidgetExt::display(&window).flush();
        let mut caller = caller;
        let weak = Rc::downgrade(self);
        caller.watch = Some(glib::unix_fd_add_local(
            caller.stream.as_raw_fd(),
            glib::IOCondition::IN | glib::IOCondition::HUP | glib::IOCondition::ERR,
            move |_, _| {
                if let Some(resident) = weak.upgrade() {
                    resident.caller_gone(id);
                }
                glib::ControlFlow::Break
            },
        ));
        *self.showing.borrow_mut() = Some(Showing {
            window,
            seat,
            provider,
            status,
            caller,
        });
        if status != 0 {
            self.finish(id);
        }
    }

    /// The dialog of request `id` closed itself.
    fn finish(&self, id: u64) {
        let showing = {
            let mut slot = self.showing.borrow_mut();
            if slot.as_ref().map(|showing| showing.caller.id) != Some(id) {
                return;
            }
            slot.take()
        };
        if let Some(showing) = showing {
            self.close(showing);
        }
        self.after_request();
    }

    /// A caller exited while its dialog was shown: close the dialog.
    fn caller_gone(&self, id: u64) {
        if let Some(showing) = self.showing.borrow_mut().as_mut() {
            if showing.caller.id == id {
                // Its source ends with this callback.
                showing.caller.watch = None;
            }
        }
        self.finish(id);
    }

    /// Closes the shown dialog, if any, as Escape would.
    fn dismiss(&self) {
        let current = self
            .showing
            .borrow()
            .as_ref()
            .map(|showing| showing.caller.id);
        if let Some(id) = current {
            self.finish(id);
        }
    }

    fn close_current(&self) {
        let showing = self.showing.borrow_mut().take();
        if let Some(showing) = showing {
            self.close(showing);
        }
    }

    fn close(&self, showing: Showing) {
        let Showing {
            window,
            seat,
            provider,
            status,
            caller,
        } = showing;
        if let Some(seat) = seat.borrow_mut().take() {
            seat.ungrab();
        }
        window.hide();
        window.close();
        remove_style(&window, provider.as_ref());
        panels::finish();
        let slot = self.slot.borrow().clone();
        if let Some(slot) = slot {
            slot.release();
        }
        self.release(caller, status);
    }

    /// Ends a request: the caller exits with `status`. Its streams are
    /// released first, so whoever reads them sees them close with it.
    fn release(&self, caller: Caller, status: i32) {
        if self.entered.get() == Some(caller.id) {
            self.leave();
        }
        let Caller {
            stream, fds, watch, ..
        } = caller;
        if let Some(watch) = watch {
            watch.remove();
        }
        drop(fds);
        let _ = (&stream).write_all(&channel::finished_message(status));
    }

    fn after_request(&self) {
        if self.retiring.get() && self.showing.borrow().is_none() {
            self.app.quit();
        }
    }

    /// Takes on the caller's streams, directory, umask and environment.
    fn enter(&self, caller: &Caller) {
        flush_output();
        for (target, fd) in caller.fds[..3].iter().enumerate() {
            // SAFETY: both descriptors are open; dup2 replaces the target.
            unsafe { libc::dup2(fd.as_raw_fd(), target as RawFd) };
        }
        // SAFETY: fchdir and umask only change process attributes.
        unsafe {
            libc::fchdir(caller.fds[3].as_raw_fd());
            libc::umask(caller.umask as libc::mode_t);
        }
        replace_environment(&caller.env);
        self.entered.set(Some(caller.id));
    }

    /// Back to the resident's own attributes, holding none of the caller's.
    fn leave(&self) {
        flush_output();
        for target in 0..3 {
            // SAFETY: both descriptors are open; dup2 replaces the target.
            unsafe { libc::dup2(self.null.as_raw_fd(), target) };
        }
        // SAFETY: chdir and umask only change process attributes.
        unsafe {
            libc::chdir(c"/".as_ptr());
            libc::umask(self.own_umask as libc::mode_t);
        }
        replace_environment(&self.own_env);
        self.entered.set(None);
    }

    /// Stops answering calls: new calls start a resident of their own.
    fn retire_listener(&self) {
        if let Some((listener, source)) = self.listener.borrow_mut().take() {
            source.remove();
            drop(listener);
        }
    }

    /// `resident-mode` was switched off: quit once no dialog is shown.
    fn retire(&self) {
        self.retiring.set(true);
        self.retire_listener();
        self.after_request();
    }

    fn quit(&self) {
        self.retire_listener();
        self.close_current();
        self.app.quit();
    }

    /// Quits when the window manager goes away. Its IPC socket closes then;
    /// the display server going away ends GDK's connection by itself.
    fn watch_window_manager(self: &Rc<Self>) {
        let Some(stream) = self.connect_window_manager() else {
            return;
        };
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let weak = Rc::downgrade(self);
        let source = glib::unix_fd_add_local(
            stream.as_raw_fd(),
            glib::IOCondition::IN | glib::IOCondition::HUP | glib::IOCondition::ERR,
            move |_, _| {
                let Some(resident) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if resident.window_manager_connected() {
                    return glib::ControlFlow::Continue;
                }
                resident.wm_watch.borrow_mut().take();
                resident.find_window_manager_again();
                glib::ControlFlow::Break
            },
        );
        *self.wm_watch.borrow_mut() = Some((stream, source));
    }

    /// A connection to the window manager's IPC socket: the one the
    /// session's variables name, or else, on X11, the one i3 announces on
    /// the root window (a session may run without `I3SOCK`).
    fn connect_window_manager(&self) -> Option<UnixStream> {
        if self.is_wayland {
            ipc::connect(self.wm_name).ok()
        } else {
            ipc::connect_x11(self.wm_name).ok()
        }
    }

    fn window_manager_connected(&self) -> bool {
        let watch = self.wm_watch.borrow();
        let Some((stream, _)) = watch.as_ref() else {
            return false;
        };
        let mut buffer = [0u8; 4096];
        loop {
            match (&*stream).read(&mut buffer) {
                Ok(0) => return false,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return true,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
    }

    fn find_window_manager_again(self: &Rc<Self>) {
        let weak: Weak<Self> = Rc::downgrade(self);
        let attempts = Cell::new(0);
        glib::timeout_add_local(WM_RETRY_INTERVAL, move || {
            let Some(resident) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if resident.connect_window_manager().is_some() {
                resident.watch_window_manager();
                return glib::ControlFlow::Break;
            }
            attempts.set(attempts.get() + 1);
            if attempts.get() >= WM_RETRIES {
                resident.quit();
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }
}

type ChildCount = unsafe extern "C" fn(*mut gtk::atk::ffi::AtkObject) -> libc::c_int;
type ChildAt = unsafe extern "C" fn(
    *mut gtk::atk::ffi::AtkObject,
    libc::c_int,
) -> *mut gtk::atk::ffi::AtkObject;

/// GTK's own window accessible methods, wrapped by
/// [`guard_closed_window_accessibles`].
static WINDOW_ACCESSIBLE: OnceLock<(Option<ChildCount>, Option<ChildAt>)> = OnceLock::new();

/// GTK 3's window accessible counts and lists the window's children without
/// checking that the window still exists. The accessibility bridge keeps an
/// accessible it has reported for a while after its window is gone, and an
/// assistive client asking about a closed window then makes GTK print a
/// `gtk_container_forall` critical warning, which would land on the standard
/// error of the call being served. A cold launcher never outlives its window,
/// so the resident answers such questions as for a window without children.
fn guard_closed_window_accessibles() {
    // SAFETY: class references of registered GObject types, kept for the
    // life of the process. The window accessible's class structure starts
    // with AtkObjectClass, whose two child methods are swapped once, before
    // any window exists, for wrappers that call the originals.
    unsafe {
        // The window class registers its accessible type when initialised.
        glib::gobject_ffi::g_type_class_ref(gtk::ffi::gtk_window_get_type());
        let type_ = glib::gobject_ffi::g_type_from_name(c"GtkWindowAccessible".as_ptr());
        if type_ == glib::gobject_ffi::G_TYPE_INVALID {
            return;
        }
        let class =
            glib::gobject_ffi::g_type_class_ref(type_) as *mut gtk::atk::ffi::AtkObjectClass;
        if class.is_null() || WINDOW_ACCESSIBLE.get().is_some() {
            return;
        }
        let _ = WINDOW_ACCESSIBLE.set(((*class).get_n_children, (*class).ref_child));
        (*class).get_n_children = Some(window_child_count);
        (*class).ref_child = Some(window_child_at);
    }
}

/// Whether the accessible's window is gone.
unsafe fn window_gone(object: *mut gtk::atk::ffi::AtkObject) -> bool {
    gtk::ffi::gtk_accessible_get_widget(object.cast()).is_null()
}

unsafe extern "C" fn window_child_count(object: *mut gtk::atk::ffi::AtkObject) -> libc::c_int {
    match WINDOW_ACCESSIBLE.get() {
        Some((Some(original), _)) if !window_gone(object) => original(object),
        _ => 0,
    }
}

unsafe extern "C" fn window_child_at(
    object: *mut gtk::atk::ffi::AtkObject,
    index: libc::c_int,
) -> *mut gtk::atk::ffi::AtkObject {
    match WINDOW_ACCESSIBLE.get() {
        Some((_, Some(original))) if !window_gone(object) => original(object, index),
        _ => std::ptr::null_mut(),
    }
}

/// The current local time as GLib's log handler prints it, `HH:MM:SS.mmm`.
fn glib_timestamp() -> String {
    glib::DateTime::now_local()
        .ok()
        .and_then(|now| {
            let time = now.format("%H:%M:%S").ok()?;
            Some(format!("{time}.{:03}", now.microsecond() / 1000))
        })
        .unwrap_or_default()
}

/// `messages` with the first GLib timestamp (`: HH:MM:SS.mmm: `) of each
/// line replaced by `stamp`.
fn restamp(messages: &[u8], stamp: &str) -> Vec<u8> {
    const PATTERN: &[u8] = b": 00:00:00.000: ";
    if stamp.len() != PATTERN.len() - 4 {
        return messages.to_vec();
    }
    let matches = |window: &[u8]| {
        window.iter().zip(PATTERN).all(|(byte, pattern)| {
            if *pattern == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == pattern
            }
        })
    };
    let mut result = Vec::with_capacity(messages.len());
    for line in messages.split_inclusive(|byte| *byte == b'\n') {
        let mut line = line.to_vec();
        if let Some(at) = line.windows(PATTERN.len()).position(matches) {
            line[at + 2..at + 2 + stamp.len()].copy_from_slice(stamp.as_bytes());
        }
        result.extend_from_slice(&line);
    }
    result
}

/// Collects what this process writes to its standard error, from `begin`
/// to `finish`.
struct StderrCapture {
    saved: OwnedFd,
    file: File,
}

impl StderrCapture {
    fn begin() -> Option<Self> {
        // SAFETY: memfd_create with a static name and F_DUPFD_CLOEXEC on an
        // open descriptor; both results are checked.
        let (memory, saved) = unsafe {
            (
                libc::memfd_create(c"ilia-startup".as_ptr(), libc::MFD_CLOEXEC),
                libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3),
            )
        };
        // SAFETY: non-negative results are new descriptors owned here.
        let memory = (memory >= 0).then(|| unsafe { File::from_raw_fd(memory) });
        let saved = (saved >= 0).then(|| unsafe { OwnedFd::from_raw_fd(saved) });
        let (file, saved) = (memory?, saved?);
        // SAFETY: both descriptors are open; dup2 replaces descriptor 2.
        if unsafe { libc::dup2(file.as_raw_fd(), 2) } == -1 {
            return None;
        }
        Some(Self { saved, file })
    }

    fn finish(mut self) -> Vec<u8> {
        // SAFETY: both descriptors are open; dup2 replaces descriptor 2.
        unsafe { libc::dup2(self.saved.as_raw_fd(), 2) };
        let mut captured = Vec::new();
        if self.file.rewind().is_ok() {
            let _ = self.file.read_to_end(&mut captured);
        }
        captured
    }
}

fn current_umask() -> u32 {
    // SAFETY: umask cannot fail; the old value is restored at once.
    unsafe {
        let mask = libc::umask(0o022);
        libc::umask(mask);
        mask as u32
    }
}

fn flush_output() {
    let _ = io::stdout().flush();
    // SAFETY: flushes every C stdio stream (GLib's g_print among them).
    unsafe { libc::fflush(std::ptr::null_mut()) };
}

/// Makes the process environment exactly `target`.
fn replace_environment(target: &[(OsString, OsString)]) {
    let current: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let (removed, set) = environment_changes(&current, target);
    for key in removed {
        std::env::remove_var(key);
    }
    for (key, value) in set {
        std::env::set_var(key, value);
    }
}

/// The variables to remove and to set to turn `current` into `target`.
fn environment_changes<'a>(
    current: &'a [(OsString, OsString)],
    target: &'a [(OsString, OsString)],
) -> (Vec<&'a OsStr>, Vec<(&'a OsStr, &'a OsStr)>) {
    let find = |list: &'a [(OsString, OsString)], key: &OsStr| {
        list.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_os_str())
    };
    let removed = current
        .iter()
        .map(|(key, _)| key.as_os_str())
        .filter(|key| find(target, key).is_none())
        .collect();
    let set = target
        .iter()
        .filter(|(key, value)| find(current, key) != Some(value.as_os_str()))
        .map(|(key, value)| (key.as_os_str(), value.as_os_str()))
        .collect();
    (removed, set)
}

#[cfg(test)]
mod tests {
    use super::environment_changes;
    use std::ffi::{OsStr, OsString};

    fn env(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect()
    }

    #[test]
    fn startup_messages_get_the_current_glib_timestamp() {
        let recorded = b"Gtk-Message: 01:37:03.188: Failed to load module \"x\"\n\
(ilia:7): Gtk-WARNING **: 01:37:03.190: theme: 12:00:00.000: kept\n\
plain line\n";
        assert_eq!(
            super::restamp(recorded, "09:08:07.006"),
            b"Gtk-Message: 09:08:07.006: Failed to load module \"x\"\n\
(ilia:7): Gtk-WARNING **: 09:08:07.006: theme: 12:00:00.000: kept\n\
plain line\n"
                .to_vec()
        );
        assert_eq!(
            super::restamp(b"no stamp", "09:08:07.006"),
            b"no stamp".to_vec()
        );
        assert_eq!(super::glib_timestamp().len(), 12);
    }

    #[test]
    fn the_environment_becomes_exactly_the_callers() {
        let resident = env(&[
            ("PATH", "/usr/bin"),
            ("WLR_LIBINPUT_NO_DEVICES", "1"),
            ("HOME", "/h"),
        ]);
        let caller = env(&[
            ("PATH", "/opt/bin:/usr/bin"),
            ("HOME", "/h"),
            ("CALLER", "one=two\nthree"),
        ]);
        let (removed, set) = environment_changes(&resident, &caller);
        assert_eq!(removed, vec![OsStr::new("WLR_LIBINPUT_NO_DEVICES")]);
        assert_eq!(
            set,
            vec![
                (OsStr::new("PATH"), OsStr::new("/opt/bin:/usr/bin")),
                (OsStr::new("CALLER"), OsStr::new("one=two\nthree")),
            ]
        );
        let (removed, set) = environment_changes(&caller, &caller);
        assert!(removed.is_empty() && set.is_empty());
    }
}
