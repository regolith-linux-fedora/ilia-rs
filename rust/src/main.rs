//! The `ilia` command. A call that the session's resident instance answers
//! is handled here without GTK; everything else runs the dialog code in the
//! `ilia` library (`src/lib.rs`).
//!
//! Loading the GTK libraries costs a new process several milliseconds before
//! `main` even runs, more than the rest of a served call. So the meson build
//! compiles the library as a private shared object, `ilia-gui.so`, and this
//! binary (built with `--cfg ilia_split`; see `meson-build.sh`) loads it only
//! when it is needed: from beside the binary, as in the build tree, or else
//! from where meson installs it (`ILIA_GUI_LIBRARY` at build time; see
//! `channel::gui_library`). A plain cargo build links the library as usual.

// The binary compiles the GTK-free modules it uses itself, so that nothing
// here references the GTK-linked library in the meson build.
#[allow(dead_code)]
#[path = "args.rs"]
mod args;
#[allow(dead_code)]
#[path = "channel.rs"]
mod channel;
#[allow(dead_code)]
#[path = "cli.rs"]
mod cli;
#[allow(dead_code)]
#[path = "client.rs"]
mod client;
#[allow(dead_code)]
#[path = "page_table.rs"]
mod page_table;
#[path = "retire_helper.rs"]
mod retire_helper;

use std::ffi::OsString;
use std::os::fd::IntoRawFd;

use channel::Kind;
use client::{Reply, Route};

/// Set in a resident being started; see `resident::LISTEN_FD_VAR`.
const LISTEN_FD_VAR: &str = "ILIA_RESIDENT_LISTEN_FD";

fn main() {
    // The helper a Wayland window's process leaves behind (see `slot`).
    if std::env::var_os(retire_helper::HELPER_VAR).is_some() {
        retire_helper::run();
        return;
    }
    let raw_args: Vec<OsString> = std::env::args_os().collect();
    // A resident being started: that is all dialog code.
    if std::env::var_os(LISTEN_FD_VAR).is_some() {
        std::process::exit(gui::main(&raw_args, 0));
    }
    let args = cli::parse_args(raw_args.iter().cloned());
    if let Some(output) = cli::early_output(&args) {
        print!("{output}");
        return;
    }
    client::ensure_standard_fds();
    let mut attempt = 0;
    if client::route(&args) == Route::Serve {
        // The resident instance checks the resident-mode setting itself: a
        // running one has it on.
        match client::call(&raw_args, Kind::Show) {
            Reply::Finished(status) => std::process::exit(status),
            reply => attempt = reply.code(),
        }
    }
    if let Some(takeover) = client::take_takeover() {
        std::env::set_var(client::TAKEOVER_FD_VAR, takeover.into_raw_fd().to_string());
    }
    std::process::exit(gui::main(&raw_args, attempt));
}

#[cfg(not(ilia_split))]
mod gui {
    use std::ffi::OsString;

    pub fn main(raw_args: &[OsString], attempt: i32) -> i32 {
        ilia::gui_main(raw_args, attempt)
    }
}

#[cfg(ilia_split)]
mod gui {
    use std::ffi::{c_char, c_int, CStr, CString, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const ENTRY: &CStr = c"ilia_gui_main";

    type Entry = unsafe extern "C" fn(c_int, *const *const c_char, c_int) -> c_int;

    pub fn main(raw_args: &[OsString], attempt: i32) -> i32 {
        let entry = match load() {
            Ok(entry) => entry,
            Err(message) => {
                eprintln!("ilia: cannot load the launcher library: {message}");
                return 1;
            }
        };
        // Arguments come from the kernel: none contains a NUL byte.
        let args: Vec<CString> = raw_args
            .iter()
            .map(|arg| CString::new(arg.as_bytes()).unwrap_or_default())
            .collect();
        let mut argv: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
        argv.push(std::ptr::null());
        let argc = c_int::try_from(args.len()).unwrap_or(c_int::MAX);
        // SAFETY: argv holds argc valid strings and the library's entry has
        // this signature.
        unsafe { entry(argc, argv.as_ptr(), attempt) }
    }

    /// Loads the dialog library: beside this binary, or else where meson
    /// installs it (see `channel::gui_library`).
    fn load() -> Result<Entry, String> {
        // A split build always knows where meson installs the library.
        let path = crate::channel::gui_library().ok_or("no library path")?;
        if !path.is_file() {
            return Err(format!("{}: not found", path.display()));
        }
        open(&path)
    }

    fn open(path: &Path) -> Result<Entry, String> {
        let name = CString::new(path.as_os_str().as_bytes()).map_err(|error| error.to_string())?;
        // SAFETY: the path names a shared object of this build. Global, as a
        // linked library would be, for modules GTK loads later.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
        if handle.is_null() {
            return Err(dl_error());
        }
        // SAFETY: a symbol lookup in the library just loaded.
        let symbol = unsafe { libc::dlsym(handle, ENTRY.as_ptr()) };
        if symbol.is_null() {
            return Err(dl_error());
        }
        // SAFETY: ilia_gui_main has the Entry signature.
        Ok(unsafe { std::mem::transmute::<*mut libc::c_void, Entry>(symbol) })
    }

    fn dl_error() -> String {
        // SAFETY: dlerror returns a message owned by the loader, or null.
        let message = unsafe { libc::dlerror() };
        if message.is_null() {
            "unknown error".to_owned()
        } else {
            // SAFETY: a NUL-terminated message from the loader.
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        }
    }
}
