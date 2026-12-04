# Ilia (Rust)

Build from this directory with `cargo build --release --locked`.
The binary is `target/release/ilia`. Cargo
resolves the locked dependencies from crates.io; the only crate outside the
gtk-rs graph is `libc`, for `dlopen` and a few system calls. The SPARQL library (`libtinysparql-3.0.so.0`, or
`libtracker-sparql-3.0.so.0` on older systems) is not linked: the Files page
loads it the first time it searches, so every other page works without it.
`sparql.rs`, which wraps its C calls in a safe API, holds nearly all the
`unsafe`; the rest is three libc calls in `textlist.rs` that end a page
file's command with its whole process group and reap it, one
`faccessat(2)` in `program_path.rs` that checks a program is executable,
one GTK call in `clipboard_keeper.rs` that gtk-rs has no binding for, and
the libxkbcommon calls in `xkb.rs` that build sway's keymap for the
Keybindings page (libxkbcommon is linked; GTK already depends on it),
`setlocale` in `application.rs` before the desktop files are read, GLib's
search tokenizer in `entries.rs`, which gtk-rs does not wrap, the
hand-over of the entries read on worker threads in `apps.rs`, two calls in
`apps.rs` for desktop-entry actions (the theme's `horizontal-separator`,
which gtk-rs reads into a value GTK refuses, and a state-set hook on GTK's
text-cell accessibles that reports an app's row whose open actions are all
narrowed away as expandable and expanded), and the Xlib
and XTEST calls in `x11.rs` that pass the desktop's keys on and read the
display's resource database (libX11 and libXtst are linked). Resident mode
adds the system calls of its sockets and processes: `dlopen` of the dialog
code in `main.rs`; descriptor passing and peer credentials in `channel.rs`;
`dup2`, `fchdir`, `umask` and the environment of the call being shown in
`resident.rs`; the hand-over of listening sockets between processes in
`client.rs`, `remote.rs` and `lib.rs`; the X11 unmap and the Wayland
connection hand-over in `slot.rs`; `poll`/`shutdown` in
`retire_helper.rs`; and `pages::filter_model`, through which every list
filter is made: gtk-rs 0.18's `TreeModelFilter::new` takes a second
reference to the filter GTK returns, so no filter (nor its rows) was ever
freed, which only a resident launcher, building list after list, notices.

This is the complete port. All seven pages are real: Applications,
Keybindings and Windows, and the Commands (terminal),
Notifications, TextList, and Files (Tracker) pages. The Calculator page,
and the Wi-Fi, Bluetooth and power panels, are ported ahead of upstream. The dialog shell is
complete as well: stylesheet modes, Alt+letter page switching, Alt+plus /
Alt+minus resizing with `window-width`/`window-height` persistence, the Help
page and its entry desensitizing, the Ctrl entry-editing keys, focus-loss and
click-outside quitting, and the seat-grab retry with its failure messages.

Module map:

- `rofication.rs`, `notifications.rs`: the rofication socket client
  (`/tmp/rofi_notification_daemon`, read-until-EOF `list`, `del:`, `delm:`)
  and the notifications page.
- `sparql.rs`, `tracker.rs`: the run-time SPARQL binding and the Files page,
  which searches on worker threads once typing pauses.
- `entries.rs`: reading the desktop entries as GLib lists them (desktop
  ids, directory precedence, hidden entries) on reader threads that a
  stuck file does not hold up, and GLib's search ranking over them, for
  the Windows page's icons while the Applications page reads them, and the
  actions each entry declares (its `Actions` key and `[Desktop Action]`
  groups, named in the user's language). The Applications page starts the
  read before GTK (`apps.rs`) and fills in its list when it arrives; there
  an app's actions are rows beneath its own, shown with Right, and rows of
  their own for the filter.
- `launch.rs`: starting an Applications-page entry as its desktop file
  describes it (Exec field codes, Path, `Terminal=true`, the scope, and
  `DBusActivatable=true` activation over the session bus), and its actions
  the same way, with the action's Exec line or an `ActivateAction` call.
- `terminal.rs`: the Commands page (asynchronous PATH scan, launches through
  the `systemd-run` wrapper in `runner.rs`).
- `textlist.rs`: the TextList page (stdin read on a background thread, so
  complete lines join the list while the input is still open).
- `filter.rs`: the filter matching shared by the pages: folding, the
  every-word rule, and subsequences with their spans.
- `icons.rs`: the reference icon-loader order shared by the new pages.
- `calculator/`: the Calculator page. `expression.rs` reads the typed
  expression and writes it out for libqalculate with its grouping spelled
  out, `evaluation.rs` works it out in the `ilia-calculator` helper
  (`src/calculator-helper.cc`, built by meson against libqalculate; one
  process per expression, killed when the text changes or after three
  seconds), and `answer.rs` rounds and formats the value with the decimal
  mark of the locale's numbers, which the helper reports. Enter prints the
  answer and copies it through `clipboard_keeper.rs`. On this page Left and
  Right move the entry's text cursor, and switch pages only from either end
  of the text with nothing selected.
- `input_sources.rs`: the desktop's layout-switch shortcut while ilia is
  open (gnome-flashback's input-source D-Bus service on X11).
- `wm_keys.rs`, `wm_bindings.rs`, `x11.rs`: window-manager and desktop keys
  while ilia is open. On X11 the keys ilia does not use itself (the
  dialog's own in `dialog.rs`, and those a page names with
  `DialogPage::uses_key`) are matched against i3's bindings in its current
  mode (read over IPC at each press, so mode changes and reloads count) and
  the binding is run over IPC once the grab is released; the desktop's
  media, brightness, calculator and Print keys are pressed again through
  XTEST for the program that grabs them. On sway a `binding` event
  subscription closes ilia, unless the binding only switches the keyboard
  layout. A window-manager socket that cannot be used is reported once on
  stderr and then left alone.
- `keybindings.rs`: the Keybindings page, which runs the chosen binding's
  command over IPC (`ipc.rs`) as the window manager holds it. i3 reports its
  configuration with the variables applied; sway's is read in `ipc.rs` as
  sway reads it (continued lines joined, includes in place, variables and
  resource-service values where they are used). An include's argument is
  expanded in Rust the way glibc's `wordexp` expands it for sway, rather
  than through `wordexp` itself, which reads the process's working
  directory and can set its environment. A row shows its comment's key text while its
  bindings are what they are with no resource set, and its bound keys
  otherwise.
- `xkb.rs`: the key a key code gives in a layout, from libxkbcommon, for
  sway's configured keymap.
- `new_workspace.rs`: Ctrl+Enter on the Applications page. The next free
  workspace number comes from GET_WORKSPACES (`ipc.rs`), its name from the
  `wm.workspace.NN.name` resource (under X11 the root window's resource
  database, read in `x11.rs` and decoded as i3 decodes it; under sway the
  resource service, as `keybindings.rs` reads it), and the switch command
  quotes the name so that i3 or sway reads it back verbatim. The page
  starts the app once the window manager has answered the switch. The
  favourites themselves (`favorite-apps`, Ctrl+f, Alt+Up/Alt+Down, the star
  column and their place in the order) live in `apps.rs`.
- `page_files.rs`: pages defined in key files (`ilia/pages/*.page` under
  the XDG configuration directories): discovery, precedence and parsing.
  Their pages live in `apps.rs` (`Apps` rows, launched like the
  Applications page) and `textlist.rs` (`Items` and `ItemsCommand` rows,
  the command read on a background thread in its own process group). A
  page file's `Entries` and `[Entry <id>]` groups are read into a `Menu`
  here too, with the checks that skip one entry or the whole file.
- `menu.rs`: menu pages. Rows, submenu navigation, search by path and the
  `When`/`State` commands, each run directly in its own process group by a
  watcher thread that stops the group after 2 seconds. Binding rows take
  their key text and command from the Keybindings page's own rows
  (`keybindings::page_bindings`), read once per session. A small guardian
  process, forked the first time a command starts, ends the groups still
  running when its socket to ilia closes, so they end even when ilia is
  killed; `application.rs` turns the usual terminating signals into a
  clean exit that stops them first, then ends as the signal would have.
- `add_app_form.rs`, `new_entry.rs`: the Applications page's add-application
  form (the `+` button below the list, or Ctrl+=), shown inside the window
  over the list, and the desktop entry it checks and writes to the user's
  applications directory.
- `program_path.rs`: the program behind a desktop entry, as the
  Applications page's strip names it (the `Exec` words, `env` wrappers,
  the search path, links, and session-bus entries), also for an action's
  Exec line.
- `clipboard_keeper.rs`: the path copied with Ctrl+Shift+C and the answer
  confirmed on the Calculator page, which stay pasteable after the window
  closes: handed to an X11 clipboard manager, or served by ilia, running on
  without a window, until the clipboard holds something else.
- `panels/`: the Wi-Fi, Bluetooth and power panels (`-p wifi`,
  `-p bluetooth`, `-p power`). `mod.rs` holds what they share: the
  three-cell list with its filter, pinned and followed highlight and
  passphrase prompt; the system-bus service a panel follows by its bus
  name (`watch`), with its async reads, five-second actions and signal
  subscriptions; and the `Journal` that replays signals onto answers that
  were on their way while the signals came, so an answer never undoes a
  newer change. `wifi.rs` reads NetworkManager object by object (each
  answer stands alone, so one object that never answers holds back only its
  own row), `bluetooth.rs` reads BlueZ through its object manager and
  starts and stops discovery, and `power.rs` reads power-profiles-daemon
  under either of its bus names. The listing rules (`networks`,
  `sorted_devices`, `rows`) are pure functions with unit tests.
- `help.rs`: the Help page, the last tab in both modes. It describes the
  page in view before it was opened (`dialog.rs` tells it which): that
  page's name, help text and keys, then the keys every page shares, in a
  list that scrolls in the room the text leaves.
- `dialog.rs`, `application.rs`: the shell, which also picks the pages the
  current window manager (i3, sway or other) can show. With `-a` each page
  keeps its own entry text: switching pages puts the left page's text away
  and brings back the new page's.
- Resident mode (the `resident-mode` setting). `main.rs` is the `ilia`
  command; with meson it links no GTK and loads the dialog code (`lib.rs`,
  `ilia-gui.so`) only for calls the resident does not answer. GTK-free
  modules it compiles in itself: `cli.rs` (help, version, argument
  decoding), `page_table.rs` (page names, the window manager, page-file
  folders), `client.rs` (which calls the resident answers, handing a call
  over and waiting for its status), `channel.rs` (the per-session abstract
  sockets, the request with its four descriptors, peer credentials,
  `program_identity`) and `retire_helper.rs`. `remote.rs` starts a resident,
  `resident.rs` is the resident: one dialog per request, built under the
  caller's streams, directory, umask and environment, and nothing between
  requests; it keeps the desktop entries it read (`apps::refresh_entries`)
  while no desktop file changes. `slot.rs` keeps one window per session,
  also across windows of
  processes of their own, and passes a stopped holder over: on X11 it unmaps
  the holder's window, on Wayland a helper (the `ilia` binary started again
  as `ilia-window-retire`) holds a duplicate of the holder's compositor
  connection and shuts it down on request.

## Meson cutover

The meson build no longer declares the `vala` language and has no Vala
target. `meson compile` runs `meson-build.sh`, which builds this crate
(target directory inside the meson build tree) and exposes the binary as
`build/src/ilia`. It builds the dialog code (`src/lib.rs`) as a shared object,
`build/src/ilia-gui.so`, and then the binary with `--cfg ilia_split`, which
links no GTK library and loads that object only when a call needs the dialog
code: a call that the session's resident instance answers starts without
loading GTK. The binary looks for `ilia-gui.so` beside itself first, then
where meson installs it (`$libdir/ilia`, passed to the crate as
`ILIA_GUI_LIBRARY`). A plain `cargo build --release --locked` links the
library into the binary instead. `meson install` installs the payload of the
Vala build, the `ilia` binary, the gschema XML (its compilation is skipped
under `DESTDIR`), and the `data/local` and `doc` copies, plus
`ilia-gui.so`; no desktop or appdata file. The Vala unit-test target retired with the
Vala sources (its `systemd_escape` and `compare_desktop_apps` vectors live on
as crate unit tests); `meson test` runs a `-v` smoke test of the built binary.
`debian/control` builds with `cargo` and `rustc` instead of `valac`.

The Calculator page adds a C++ target: `ilia-calculator`, linked against
libqalculate (`libqalculate-dev` in `debian/control`) and installed into
`libexecdir`. It is built as `build/src/ilia-calculator`, beside the launcher,
which looks for it there first; meson passes the installed path to the crate
as `ILIA_CALCULATOR_HELPER` (a plain `cargo build` falls back to
`/usr/libexec/ilia-calculator`). `meson test` also runs
`test/calculator-helper.sh`, which checks the built helper's replies to the
expressions the page writes, among them parts with no value that the rest
of the expression would cancel (`0*(1.5!)`, `(-3)!^0`).

## Probes

`smoke-bootstrap.sh` is the bootstrap probe with the compositor-page coverage.
With no WM socket and no rofication daemon it now expects the reference's
single `Error: load_notifications failed: ...` line from the notifications
page as well (one line for `-p notifications`; three lines in `-a` modes, in
the reference order keybindings, windows, notifications).


### Cutover probe (`smoke-cutover.sh`)

`./rust/smoke-cutover.sh` (from the repository root; `ILIA_BINARY` overrides
`rust/target/release/ilia`, `ILIA_SOURCE_ROOT` overrides the checkout) runs unprivileged under a private Xvfb display, a private
D-Bus session whose only activatable service is the accessibility bus (so no
Tracker miner exists), and private `HOME`/`TMPDIR`/`XDG_*` dirs with a
compiled schema copy. Each case starts a fresh `ilia` with a private `bin`
dir as its whole `PATH` and the `parity.fakes`, and prints one
`ok: <case>` line: terminal quiet and `x-terminal-emulator -e` launches
(wrapper-before-target transcripts) and running an unmatched typed command;
textlist selection, filtered selection, `-l`/`-i`, and printing unmatched
typed text; notifications
single delete (`list`, `del:11`, `list`) and both filtered multi-deletes
against the fake daemon on `/tmp/rofi_notification_daemon` (removed at
teardown); Tracker no-miner; stylesheet modes (`-t` missing file, `-t` file,
`-n`, default); `Alt+w` page switching in `-a` mode observed through the
AT-SPI helper; `Alt+plus`/`Alt+minus` resize with persistence read from the
keyfile gsettings backend; focus-loss quit (focus moved to another window,
then the seat grab broken with the XKB `XF86Ungrab` action, since GDK ignores
focus moves reported while grabbed); and the meson build (setup, compile,
start/Escape of `build/src/ilia`, then a `DESTDIR`-staged install checked for
the binary, gschema XML, `share/ilia` and `share/doc/ilia` copies, no
desktop/appdata file, no compiled schemas, nothing outside the stage).
The GUI cases also pass against the Vala reference binary.

## Validation

Against the parity harness:

- `cargo fmt --check`: passed.
- `cargo test --locked`: 49 unit and 5 CLI integration tests passed.
- `cargo build --release --locked`: passed without warnings.
- Full parity suite against the Rust binary (`target/release/ilia`): 23 passed,
  0 failed.
- `smoke-bootstrap.sh`: passed.
- `smoke-cutover.sh`: all 20 cases passed (unprivileged); its GUI cases also
  pass against the Vala reference.
- Cutover with a failing `valac` stub first on `PATH`: `meson setup`,
  `meson compile`, and `meson test` passed; the full parity suite passed
  against the meson-built binary; a `DESTDIR`-staged `meson install` produced
  `usr/local/bin/ilia`, the gschema XML, and the `share/ilia` and
  `share/doc/ilia` copies, with no desktop or appdata file and no compiled
  schema.

## Known limits

- Launch results: gio-rs reports a launch that returns `FALSE` without a
  `GError` as success, so the reference's message-only failure lines
  (`Error: execute_command failed`, `Error: execute_app failed`) cannot be
  produced from safe Rust. GIO sets an error whenever a launch fails, so the
  observable failure paths are the `<prefix>: <message>` forms, which are
  reproduced.
- Text that is not valid UTF-8 is shown lossily, since GTK string values must
  be UTF-8; TextList keeps the bytes of such stdin lines and prints them back
  unchanged.
- History overflow retains 32 entries: the oldest entry is discarded and the
  newly launched desktop ID remains last. The Applications page keeps
  its `icon-size=0` behavior: icon loading is skipped and stderr stays clean
  instead of constructing the reference's invalid 0x0 blank pixbuf.
- Native Wayland checks compositor support, initializes the GTK window as an
  overlay layer-shell surface, requests exclusive keyboard input, and skips
  the X11 seat grab. An unsupported compositor exits with the pinned message.
