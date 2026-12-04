use std::cell::{Cell, RefCell};
use std::os::fd::RawFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering};

use gio::prelude::*;
use gtk::prelude::*;
use gtk_layer_shell::LayerShell;

use crate::apps;
use crate::args::Args;
use crate::dialog;
use crate::menu;
use crate::page_table;
use crate::slot::WindowSlot;
use crate::textlist;

const DEFAULT_CSS: &str = r#"                .root_box {
                    margin: 8px;
                }

                window {
                    border-style: dotted;
                    border-width: 1px;
                }

                .filter_entry {
                    border: none;
                    background: none;
                    min-height: 36px;
                    min-width: 320px;
                }

                .notebook {
                    border: none;
                }

                .keybindings {
                    font-family: monospace;
                }
            "#;

/// A D-Bus connection kept for as long as the application runs.
pub type SharedConnection = Rc<RefCell<Option<gio::DBusConnection>>>;

const APPLICATION_ID: &str = "org.regolith.launcher";

/// Shows the dialog in this process, which ends with it. Like the unchanged
/// launcher, it first replaces the ilia process registered on the session
/// bus, but only one of this user's session: the name it registers is the
/// session's own (see `session_application_id`). Sessions sharing a bus
/// thus never replace one another, however their first calls interleave:
/// taking the name over is one atomic request to the bus, with no check of
/// its owner beforehand that another session could overtake.
///
/// Within the session, the window slot decides which call shows its window
/// (see `slot`): this call takes it before GTK starts, closing the window
/// that is up, and a later call taking it before this window is up ends
/// this process with status 0. The bus name follows the slot: a process
/// that has the slot keeps running when a later process takes the name.
pub fn run(args: Args) -> i32 {
    if opens_apps_page(&args) {
        // Start reading the desktop files now, on worker threads, so that it
        // overlaps with GTK's start-up. GTK sets the locale only while it
        // starts, so set it first: GLib translates the desktop files' Name
        // and Keywords as it reads them.
        // SAFETY: no other thread is running yet, and the argument is a valid
        // C string.
        unsafe {
            libc::setlocale(libc::LC_ALL, c"".as_ptr());
        }
        apps::prefetch_apps();
    }
    let env: Vec<_> = std::env::vars_os().collect();
    let slot = WindowSlot::new(&env, Rc::new(|| {}));
    if let Some(slot) = &slot {
        slot.reserve();
    }
    run_with_flags(
        args,
        &session_application_id(crate::channel::current_uid(), &env),
        gio::ApplicationFlags::REPLACE | gio::ApplicationFlags::ALLOW_REPLACEMENT,
        slot,
    )
}

/// The name a process showing its own window registers on the session
/// bus: the launcher's, qualified by the user and the session `env`
/// belongs to (the same session variables that name its resident).
fn session_application_id(uid: u32, env: &[(std::ffi::OsString, std::ffi::OsString)]) -> String {
    format!(
        "{APPLICATION_ID}.u{uid}_s{:016x}",
        crate::channel::session_hash(env)
    )
}

/// Runs a call that ends with an error before anything is shown without
/// registering on the session bus, so a window that is up stays up.
pub fn run_unregistered(args: Args) -> i32 {
    run_with_flags(
        args,
        APPLICATION_ID,
        gio::ApplicationFlags::NON_UNIQUE,
        None,
    )
}

/// Runs the dialog. `reserved` is the session's window slot when the call
/// took it already; otherwise the slot is taken when the window is built.
fn run_with_flags(
    args: Args,
    application_id: &str,
    flags: gio::ApplicationFlags,
    reserved: Option<Rc<WindowSlot>>,
) -> i32 {
    let wm_name = page_table::wm_name();
    let app = gtk::Application::new(Some(application_id), flags);
    if reserved.is_some()
        && glib::subclass::signal::SignalId::lookup("name-lost", gio::Application::static_type())
            .is_some()
    {
        // The slot replaces this process's window, not the bus name.
        app.connect_local("name-lost", false, |_| Some(true.to_value()));
    }
    let exit_status = Rc::new(Cell::new(0));
    let seat = Rc::new(RefCell::new(None::<gtk::gdk::Seat>));
    let status_for_activate = exit_status.clone();
    let seat_for_activate = seat.clone();
    // The system bus connection that watches for a suspend. Its signal
    // subscription ends when the connection is freed, so the application
    // keeps it.
    let system_bus: SharedConnection = Rc::new(RefCell::new(None));
    // The session's window slot while this process shows its window.
    let slot = Rc::new(RefCell::new(reserved));
    let slot_for_activate = slot.clone();
    app.connect_activate(move |app| {
        let is_wayland = is_wayland_display();
        let app_for_close = app.clone();
        let on_close: Rc<dyn Fn()> = Rc::new(move || dialog::quit_application(&app_for_close));
        match dialog::build(
            app,
            &args,
            seat_for_activate.clone(),
            wm_name,
            is_wayland,
            on_close.clone(),
        ) {
            Ok(window) => {
                if !prepare_window(&window, is_wayland) {
                    status_for_activate.set(1);
                    app.quit();
                    return;
                }
                let Ok(provider) = style_provider(&args) else {
                    status_for_activate.set(1);
                    app.quit();
                    return;
                };
                install_style(&window, provider.as_ref());
                let (window_for_signal, seat_for_signal) =
                    (window.clone(), seat_for_activate.clone());
                let close: Rc<dyn Fn()> = Rc::new(move || {
                    dialog::quit(&window_for_signal, &seat_for_signal, on_close.as_ref())
                });
                close_on_sleep_or_lock(
                    app,
                    &system_bus,
                    close.clone(),
                    Rc::new(|message: &str| eprintln!("{message}")),
                );
                // One window per session: a window of this session that is
                // up closes first, and a later one closes this one.
                let reserved = slot_for_activate.borrow().clone();
                if let Some(reserved) = reserved {
                    reserved.set_on_claimed(close);
                    if !reserved.claim(&window) {
                        window.close();
                        app.quit();
                        return;
                    }
                } else {
                    let env: Vec<_> = std::env::vars_os().collect();
                    if let Some(claimed) = WindowSlot::new(&env, close) {
                        if !claimed.claim(&window) {
                            window.close();
                            app.quit();
                            return;
                        }
                        *slot_for_activate.borrow_mut() = Some(claimed);
                    }
                }
                window.show_all();
                if !is_wayland {
                    match dialog::grab_inputs(&window) {
                        Some(grabbed) => *seat_for_activate.borrow_mut() = Some(grabbed),
                        None => {
                            eprint!("Failed to acquire access to input devices, aborting.");
                            status_for_activate.set(1);
                            app.quit();
                        }
                    }
                }
            }
            Err(()) => {
                status_for_activate.set(1);
                app.quit();
            }
        }
    });
    let seat_for_shutdown = seat.clone();
    app.connect_shutdown(move |_| {
        if let Some(seat) = seat_for_shutdown.borrow_mut().take() {
            seat.ungrab();
        }
        if let Some(slot) = slot.borrow_mut().take() {
            slot.release();
        }
    });
    // A terminating signal closes the launcher like any other way out, so
    // the commands its pages started end with it.
    let signalled = Rc::new(Cell::new(None::<i32>));
    if let Some(signals) = catch_terminating_signals() {
        let (app, signalled) = (app.clone(), signalled.clone());
        glib::source::unix_fd_add_local(signals, glib::IOCondition::IN, move |fd, _| {
            if let Some(signal) = read_signal(fd) {
                signalled.set(signalled.get().or(Some(signal)));
                app.quit();
            }
            glib::ControlFlow::Continue
        });
    }
    app.run_with_args(&["ilia"]);
    // A panel's last requests to its service, such as ending a Bluetooth
    // discovery, reach the bus before the launcher exits.
    crate::panels::finish();
    // Page commands still running end with the launcher; a command a
    // choice started gets a moment to finish. A signal that came while the
    // main loop was ending, or comes while the launcher waits here, counts
    // too.
    textlist::stop_commands();
    menu::stop_commands();
    if let Some(signal) = signalled.get().or_else(pending_signal) {
        end_by_signal(signal);
    }
    textlist::wait_for_launched();
    if let Some(signal) = pending_signal() {
        end_by_signal(signal);
    }
    exit_status.get()
}

/// The terminating signals the launcher catches to close cleanly. Others,
/// SIGKILL among them, end it at once; the commands its menu pages started
/// still end with it (their guardian stops them, see `menu`). SIGTRAP is
/// left alone: it is how GLib stops on a fatal error.
const TERMINATING_SIGNALS: [libc::c_int; 12] = [
    libc::SIGTERM,
    libc::SIGINT,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGALRM,
    libc::SIGABRT,
    libc::SIGXCPU,
    libc::SIGXFSZ,
    libc::SIGPROF,
    libc::SIGVTALRM,
];

/// The end of the pipe the signal handler writes caught signals to, or -1.
static SIGNAL_WRITER: AtomicI32 = AtomicI32::new(-1);
/// The end of that pipe the main loop reads them from, or -1.
static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_terminating_signal(signal: libc::c_int) {
    let writer = SIGNAL_WRITER.load(Ordering::Relaxed);
    if writer < 0 {
        return;
    }
    // SAFETY: only async-signal-safe calls, on a live one-byte buffer;
    // errno is restored for the code the signal interrupted.
    unsafe {
        let errno = *libc::__errno_location();
        let byte = signal as u8;
        libc::write(writer, std::ptr::addr_of!(byte).cast(), 1);
        *libc::__errno_location() = errno;
    }
}

/// Catches the terminating signals that still have their default action at
/// start-up, so that each becomes a byte to read on the returned
/// descriptor; `None` when they cannot be caught. A signal ignored, or
/// handled by something loaded before the launcher (a profiler's SIGPROF,
/// say), is left as it is.
pub fn catch_terminating_signals() -> Option<RawFd> {
    let mut fds = [-1; 2];
    // SAFETY: `fds` is a live array of the two descriptors pipe2 fills in.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return None;
    }
    SIGNAL_PIPE.store(fds[0], Ordering::Relaxed);
    SIGNAL_WRITER.store(fds[1], Ordering::Relaxed);
    for signal in TERMINATING_SIGNALS {
        // SAFETY: all-zero sigaction structures are valid; sigaction reads
        // and writes only the live structures passed, and the handler is
        // async-signal-safe.
        unsafe {
            let mut current: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut current) != 0
                || current.sa_sigaction != libc::SIG_DFL
            {
                continue;
            }
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_terminating_signal as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
    Some(fds[0])
}

/// The first caught signal not yet read, if any.
pub fn pending_signal() -> Option<i32> {
    let signals = SIGNAL_PIPE.load(Ordering::Relaxed);
    if signals < 0 {
        return None;
    }
    read_signal(signals)
}

/// The first signal waiting on the descriptor `fd`, reading all of them.
pub fn read_signal(fd: RawFd) -> Option<i32> {
    let mut first = None;
    let mut buffer = [0u8; 16];
    loop {
        // SAFETY: `buffer` is a live, writable buffer of the length given.
        let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        match usize::try_from(read) {
            Ok(read) if read > 0 => first = first.or(Some(i32::from(buffer[0]))),
            _ if read < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            _ => return first,
        }
    }
}

/// Ends the launcher as `signal` would have ended it, without a core dump.
pub fn end_by_signal(signal: i32) {
    // SAFETY: setrlimit reads the live structure passed; restoring the
    // default action and raising a signal touch no memory of this process.
    unsafe {
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        libc::setrlimit(libc::RLIMIT_CORE, &none);
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// Whether the dialog shows the Applications page: always with `-a`, and
/// with `-p apps` or no `-p` at all.
pub fn opens_apps_page(args: &Args) -> bool {
    args.has("-a")
        || args
            .value("-p")
            .unwrap_or("apps")
            .eq_ignore_ascii_case("apps")
}

/// Makes a built dialog a layer surface on Wayland. False, after saying
/// why, when the compositor cannot show one.
pub fn prepare_window(window: &gtk::Window, is_wayland: bool) -> bool {
    if is_wayland {
        if !gtk_layer_shell::is_supported() {
            eprint!("The wayland compositor does not support the layer-shell protocol, aborting.");
            return false;
        }
        window.init_layer_shell();
        window.set_layer(gtk_layer_shell::Layer::Overlay);
        window.set_keyboard_mode(gtk_layer_shell::KeyboardMode::Exclusive);
    }
    true
}

/// Closes the dialog when the system is about to suspend or the screen gets
/// locked. On X11 ilia grabs the keyboard and pointer, and while it does the
/// screen locker cannot lock. `report` receives the message saying why
/// suspends cannot be watched, if that is so.
pub fn close_on_sleep_or_lock(
    app: &gtk::Application,
    system_bus: &SharedConnection,
    close: Rc<dyn Fn()>,
    report: Rc<dyn Fn(&str)>,
) {
    close_on_lock(app, close.clone());
    close_on_sleep(system_bus, close, move |result| {
        if let Err(message) = result {
            report(&message);
        }
    });
}

/// Calls `close` when the session's screensaver locks the screen.
pub fn close_on_lock(app: &gtk::Application, close: Rc<dyn Fn()>) {
    if let Some(session_bus) = app.dbus_connection() {
        session_bus.signal_subscribe(
            Some("org.gnome.ScreenSaver"),
            Some("org.gnome.ScreenSaver"),
            Some("ActiveChanged"),
            Some("/org/gnome/ScreenSaver"),
            None,
            gio::DBusSignalFlags::NONE,
            sleep_or_lock_handler(close),
        );
    }
}

/// Connects to the system bus and calls `close` on logind's
/// `PrepareForSleep(true)`. The connection is kept in `system_bus`, whose
/// subscription lasts as long as it. `done` gets `Ok` once subscribed, or
/// the message a failed connection makes ilia print. Each call tries
/// again, so a bus that was missing can be picked up later.
pub fn close_on_sleep(
    system_bus: &SharedConnection,
    close: Rc<dyn Fn()>,
    done: impl FnOnce(Result<(), String>) + 'static,
) {
    let system_bus = system_bus.clone();
    gio::bus_get(
        gio::BusType::System,
        None::<&gio::Cancellable>,
        move |result| match result {
            Ok(bus) => {
                // Already watching through an earlier connection attempt.
                if system_bus.borrow().is_none() {
                    bus.signal_subscribe(
                        Some("org.freedesktop.login1"),
                        Some("org.freedesktop.login1.Manager"),
                        Some("PrepareForSleep"),
                        Some("/org/freedesktop/login1"),
                        None,
                        gio::DBusSignalFlags::NONE,
                        sleep_or_lock_handler(close),
                    );
                    system_bus.replace(Some(bus));
                }
                done(Ok(()));
            }
            Err(error) => done(Err(format!(
                "Cannot watch for suspend: {}",
                error.message()
            ))),
        },
    );
}

/// A signal handler calling `close` for a suspend or a screen lock.
fn sleep_or_lock_handler(
    close: Rc<dyn Fn()>,
) -> impl Fn(&gio::DBusConnection, &str, &str, &str, &str, &glib::Variant) + Clone + 'static {
    move |_, _, _, interface, signal, parameters| {
        if is_sleep_or_lock_signal(interface, signal, parameters) {
            close();
        }
    }
}

/// True for the D-Bus signals that announce a suspend or a screen lock:
/// logind's `PrepareForSleep(true)` and the screensaver's
/// `ActiveChanged(true)`.
fn is_sleep_or_lock_signal(interface: &str, signal: &str, parameters: &glib::Variant) -> bool {
    let is_sleep = interface == "org.freedesktop.login1.Manager" && signal == "PrepareForSleep";
    let is_lock = interface == "org.gnome.ScreenSaver" && signal == "ActiveChanged";
    (is_sleep || is_lock)
        && parameters
            .get::<(bool,)>()
            .is_some_and(|(starting,)| starting)
}

/// Whether GDK connected to a Wayland compositor. Asking GDK rather than the
/// environment also covers sessions without `XDG_SESSION_TYPE` (sway started
/// from a TTY) and `GDK_BACKEND=x11`.
pub fn is_wayland_display() -> bool {
    gtk::gdk::Display::default()
        .is_some_and(|display| display.type_().name() == "GdkWaylandDisplay")
}

/// The style the call asks for: the `-t` stylesheet, none with `-n`, or the
/// built-in style. `Err` after reporting a missing stylesheet.
pub fn style_provider(args: &Args) -> Result<Option<gtk::CssProvider>, ()> {
    let mut provider = gtk::CssProvider::new();
    if let Some(path) = args.value("-t") {
        // Resolve through GFile like the reference: a relative path is
        // reported (and loaded) as its absolute form.
        let file = gio::File::for_path(path);
        let shown = file
            .path()
            .map(|resolved| resolved.display().to_string())
            .unwrap_or_else(|| path.to_owned());
        if !file.query_exists(None::<&gio::Cancellable>) {
            eprintln!("File '{shown}' does not exist.");
            return Err(());
        }
        if let Err(error) = provider.load_from_file(&file) {
            // A bad rule must not keep the launcher from opening: say what
            // is wrong and fall back to the built-in style.
            eprintln!(
                "Failed to load stylesheet '{shown}', using the default style: {}",
                error.message()
            );
            provider = gtk::CssProvider::new();
            if provider.load_from_data(DEFAULT_CSS.as_bytes()).is_err() {
                return Err(());
            }
        }
    } else if args.has("-n") {
        return Ok(None);
    } else if provider.load_from_data(DEFAULT_CSS.as_bytes()).is_err() {
        return Err(());
    }
    Ok(Some(provider))
}

/// Applies a style to the dialog's screen.
pub fn install_style(window: &gtk::Window, provider: Option<&gtk::CssProvider>) {
    if let (Some(provider), Some(screen)) = (provider, gtk::prelude::WidgetExt::screen(window)) {
        gtk::StyleContext::add_provider_for_screen(
            &screen,
            provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER,
        );
    }
}

/// Takes a style applied with [`install_style`] off the dialog's screen.
pub fn remove_style(window: &gtk::Window, provider: Option<&gtk::CssProvider>) {
    if let (Some(provider), Some(screen)) = (provider, gtk::prelude::WidgetExt::screen(window)) {
        gtk::StyleContext::remove_provider_for_screen(&screen, provider);
    }
}

#[cfg(test)]
mod tests {
    use super::{is_sleep_or_lock_signal, opens_apps_page, session_application_id};
    use crate::args::Args;
    use glib::prelude::ToVariant;
    use std::ffi::OsString;

    #[test]
    fn standalone_windows_register_their_own_sessions_name() {
        let env = |pairs: &[(&str, &str)]| -> Vec<(OsString, OsString)> {
            pairs
                .iter()
                .map(|(key, value)| (OsString::from(key), OsString::from(value)))
                .collect()
        };
        let x11 = env(&[("DISPLAY", ":1"), ("I3SOCK", "/run/i3"), ("LANG", "C")]);
        let id = session_application_id(1000, &x11);
        assert!(gio::Application::id_is_valid(&id), "{id}");
        assert!(id.starts_with("org.regolith.launcher.u1000_s"), "{id}");
        // Only the session variables count.
        let relocalized = env(&[("LANG", "de_DE"), ("I3SOCK", "/run/i3"), ("DISPLAY", ":1")]);
        assert_eq!(session_application_id(1000, &relocalized), id);
        // Another session on the same bus, or another user, gets another name.
        let sway = env(&[("WAYLAND_DISPLAY", "wayland-1"), ("SWAYSOCK", "/run/sway")]);
        assert_ne!(session_application_id(1000, &sway), id);
        assert_ne!(session_application_id(1001, &x11), id);
        let empty_socket = env(&[("DISPLAY", ":1"), ("I3SOCK", ""), ("LANG", "C")]);
        let unset_socket = env(&[("DISPLAY", ":1"), ("LANG", "C")]);
        assert_ne!(
            session_application_id(1000, &empty_socket),
            session_application_id(1000, &unset_socket)
        );
    }

    #[test]
    fn desktop_files_are_read_early_only_for_the_applications_page() {
        let opens = |args: &[&str]| opens_apps_page(&Args::parse(args.iter().copied()));
        assert!(opens(&["ilia"]));
        assert!(opens(&["ilia", "-p", "apps"]));
        assert!(opens(&["ilia", "-p", "Apps"]));
        assert!(opens(&["ilia", "-a", "-p", "windows"]));
        assert!(!opens(&["ilia", "-p", "textlist"]));
        assert!(!opens(&["ilia", "-p", "keybindings"]));
        assert!(!opens(&["ilia", "-p", "windows"]));
    }

    #[test]
    fn suspend_and_lock_signals_close_the_dialog() {
        let starting = (true,).to_variant();
        let ending = (false,).to_variant();
        let sleep = "org.freedesktop.login1.Manager";
        let lock = "org.gnome.ScreenSaver";
        assert!(is_sleep_or_lock_signal(sleep, "PrepareForSleep", &starting));
        assert!(is_sleep_or_lock_signal(lock, "ActiveChanged", &starting));
        // Resume and unlock.
        assert!(!is_sleep_or_lock_signal(sleep, "PrepareForSleep", &ending));
        assert!(!is_sleep_or_lock_signal(lock, "ActiveChanged", &ending));
        // Other signals, and unexpected arguments.
        assert!(!is_sleep_or_lock_signal(
            sleep,
            "PrepareForShutdown",
            &starting
        ));
        assert!(!is_sleep_or_lock_signal(
            lock,
            "WakeUpScreen",
            &().to_variant()
        ));
        assert!(!is_sleep_or_lock_signal(
            sleep,
            "PrepareForSleep",
            &("true",).to_variant()
        ));
        assert!(!is_sleep_or_lock_signal(
            sleep,
            "PrepareForSleep",
            &().to_variant()
        ));
        assert!(!is_sleep_or_lock_signal(
            sleep,
            "PrepareForSleep",
            &true.to_variant()
        ));
    }
}
