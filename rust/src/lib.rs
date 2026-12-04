//! The launcher's dialog: GTK, the pages and the resident instance.
//!
//! The `ilia` binary handles what needs no GTK itself (help, version and
//! calls the session's resident instance answers) and enters this library
//! for everything else. A build through meson installs the library as a
//! private shared object that the binary loads only then (see
//! `src/main.rs`), so served calls start without loading GTK; a plain cargo
//! build links it directly.

mod add_app_form;
mod application;
mod apps;
mod args;
mod calculator;
mod channel;
mod cli;
mod client;
mod clipboard_keeper;
mod dialog;
mod entries;
mod filter;
mod help;
mod icons;
mod input_sources;
mod ipc;
mod keybindings;
mod launch;
mod menu;
mod new_entry;
mod new_workspace;
mod notifications;
mod page_files;
mod page_table;
mod pages;
mod panels;
mod program_path;
mod remote;
mod resident;
mod rofication;
mod runner;
mod slot;
mod sparql;
mod terminal;
mod textlist;
mod tracker;
mod windows;
mod wm_bindings;
mod wm_keys;
mod x11;
mod xkb;

use std::ffi::{c_char, c_int, CStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStringExt;

use args::Args;
use channel::Kind;
use client::{Reply, Route};

/// Runs the launcher for a command line, as the binary's `main` would.
/// `attempt` tells how a call to the resident instance the binary already
/// made ended (see `client::Reply::code`); 0 when it made none.
pub fn gui_main(raw_args: &[OsString], attempt: i32) -> i32 {
    if let Some(listener) = resident::inherited_listener() {
        return resident::run(listener);
    }
    // The takeover name the binary's call bound, if any; see `slot`.
    if let Some(takeover) = client::take_takeover() {
        slot::hold_takeover(takeover);
    }
    let args = cli::parse_args(raw_args.iter().cloned());
    let attempt = Reply::from_code(attempt);
    if attempt.is_none() {
        if let Some(output) = cli::early_output(&args) {
            print!("{output}");
            return 0;
        }
    }
    client::ensure_standard_fds();
    launch(raw_args, args, attempt)
}

/// Shows the dialog through the session's resident launcher when resident
/// mode is on, starting one if there is none, or in this process.
fn launch(raw_args: &[OsString], args: Args, attempt: Option<Reply>) -> i32 {
    match client::route(&args) {
        // With resident mode on, a call that fails before showing anything
        // leaves the window that is up and the resident alone; with it off,
        // the call replaces that window first, as the unchanged launcher
        // does.
        Route::FailHere if remote::resident_mode_enabled() => application::run_unregistered(args),
        Route::FailHere => application::run(args),
        Route::ShowHere => {
            // One dialog per session: the resident closes the one it shows.
            let _ = client::call(raw_args, Kind::Dismiss);
            run_here(raw_args, args, false)
        }
        Route::Serve => match attempt.unwrap_or_else(|| client::call(raw_args, Kind::Show)) {
            Reply::Finished(status) => status,
            // A stalled resident is bypassed; it keeps its socket.
            Reply::Unresponsive => run_here(raw_args, args, false),
            // No resident answered and the one this call started did not
            // take the call (it may have ended before accepting): the
            // dialog shows here, and a resident is still left behind.
            Reply::Unavailable => {
                remote::start_resident(raw_args).unwrap_or_else(|| run_here(raw_args, args, true))
            }
        },
    }
}

/// Shows the dialog in this process. Once it closes, a resident is left
/// behind when `leave_resident` is set, or when the window this call
/// replaced belonged to a stopped process, which had to end (see `slot`):
/// that may have been the session's resident. Either way only if no
/// resident answers by then and resident mode is on.
fn run_here(raw_args: &[OsString], args: Args, leave_resident: bool) -> i32 {
    // A call of this process that passed a stopped window holder over.
    if let Some(takeover) = client::take_takeover() {
        slot::hold_takeover(takeover);
    }
    let status = application::run(args);
    if leave_resident || slot::replaced_stopped_holder() {
        remote::start_idle_resident(raw_args);
    }
    status
}

/// The entry point the binary looks up after loading this library: runs
/// `gui_main` for the `argc` arguments in `argv` and returns the exit status.
///
/// # Safety
///
/// `argv` must point to `argc` valid NUL-terminated strings.
#[no_mangle]
pub unsafe extern "C" fn ilia_gui_main(
    argc: c_int,
    argv: *const *const c_char,
    attempt: c_int,
) -> c_int {
    let raw_args: Vec<OsString> = (0..usize::try_from(argc).unwrap_or(0))
        // SAFETY: the caller passes argc valid strings.
        .map(|index| unsafe { CStr::from_ptr(*argv.add(index)) })
        .map(|arg| OsString::from_vec(arg.to_bytes().to_vec()))
        .collect();
    // A panic must not unwind into the binary; its message is already out.
    let status = std::panic::catch_unwind(|| gui_main(&raw_args, attempt)).unwrap_or(101);
    // This library's standard output buffer is not the binary's: the binary
    // exits without knowing about it.
    let _ = std::io::stdout().flush();
    status
}
