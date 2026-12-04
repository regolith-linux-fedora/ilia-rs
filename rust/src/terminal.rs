use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use gio::prelude::*;
use gtk::gdk;
use gtk::prelude::*;

use crate::filter::fold_text;
use crate::keybindings::navigate;
use crate::pages::{is_enter_key, select_first_row, DialogPage};
use crate::runner::runner_app_info;

const NAME: u32 = 0;
// Below GTK's drawing: the dialog appears before the list fills.
const SCAN_PRIORITY: glib::Priority = glib::Priority::LOW;

pub struct CommandPage {
    entry: gtk::Entry,
    view: gtk::TreeView,
    root: gtk::Widget,
    path: Rc<RefCell<gtk::TreePath>>,
    // The filter text the shown list was made for.
    filtered: Rc<RefCell<String>>,
    quiet: bool,
    quit: Rc<dyn Fn()>,
}

impl CommandPage {
    pub fn new(entry: gtk::Entry, quiet: bool, quit: Rc<dyn Fn()>) -> Self {
        let model = gtk::ListStore::new(&[String::static_type()]);
        let filtered = Rc::new(RefCell::new(String::new()));
        let filter = command_filter(&model, &entry, &filtered);

        let view = gtk::TreeView::with_model(&filter);
        view.set_headers_visible(false);
        view.set_fixed_height_mode(true);
        view.set_enable_search(false);
        view.selection().set_mode(gtk::SelectionMode::Single);
        let renderer = gtk::CellRendererText::new();
        let column =
            gtk::TreeViewColumn::with_attributes("Name", &renderer, &[("text", NAME as i32)]);
        column.set_sizing(gtk::TreeViewColumnSizing::Fixed);
        view.append_column(&column);
        view.set_activate_on_single_click(true);
        let scrolled = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        scrolled.add(&view);
        scrolled.set_hexpand(true);
        scrolled.set_vexpand(true);

        let page = Self {
            entry,
            view,
            root: scrolled.upcast(),
            path: Rc::new(RefCell::new(gtk::TreePath::new_first())),
            filtered,
            quiet,
            quit,
        };
        page.connect_activation();
        page.load_commands(model);
        page
    }

    fn connect_activation(&self) {
        let quiet = self.quiet;
        let quit = self.quit.clone();
        self.view.connect_row_activated(move |view, path, _| {
            let Some(model) = view.model() else {
                return;
            };
            let Some(iter) = model.iter(path) else {
                return;
            };
            let cmd_path = string_value(&model, &iter, NAME as i32);
            if !cmd_path.is_empty() {
                execute_command(&cmd_path, quiet, &quit);
            }
        });
    }

    // Fire-and-forget scan of every PATH directory; dialog startup never
    // waits for it. The directories are read on a GIO worker thread, which
    // also puts the commands in the order the sorted store would give them
    // (GLib collation), so the main loop only appends the finished list:
    // the dialog keeps answering while the scan runs, and the list never
    // reorders under a highlight. Once the whole PATH has been walked, the
    // first row is highlighted. The scan stops when the dialog closes: the
    // worker checks a cancellable at every entry, so a resident launcher
    // goes idle once the dialog is gone, however large PATH is.
    //
    // A resident launcher keeps the last finished list. When the caller's
    // PATH value is the same and a cheap check of the directories finds
    // nothing changed, the next showing reuses it instead of listing and
    // collating every command again (see `Fingerprint`).
    fn load_commands(&self, model: gtk::ListStore) {
        let view = self.view.clone();
        let path = self.path.clone();
        let entry = self.entry.clone();
        let filtered = self.filtered.clone();
        // The PATH of this call: a resident launcher has the calling
        // process's environment only while that call's dialog is up.
        let path_var = std::env::var_os("PATH")
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let known = LAST_LISTING.with(|last| {
            last.borrow()
                .as_ref()
                .filter(|last| last.path_var == path_var)
                .map(|last| last.fingerprint)
        });
        let view_for_scan = view.clone();
        let cancellable = gio::Cancellable::new();
        let worker_cancellable = cancellable.clone();
        let scan =
            glib::MainContext::default().spawn_local_with_priority(SCAN_PRIORITY, async move {
                let scan_path = path_var.clone();
                let outcome = gio::spawn_blocking(move || {
                    scan_commands(&scan_path, known, &worker_cancellable)
                })
                .await;
                match outcome {
                    Ok(Some(Scan::Unchanged)) => {
                        let store = LAST_LISTING.with(|last| {
                            last.borrow()
                                .as_ref()
                                .filter(|last| {
                                    last.path_var == path_var && Some(last.fingerprint) == known
                                })
                                .map(|last| last.store.clone())
                        });
                        if let Some(store) = store {
                            let filter = command_filter(&store, &entry, &filtered);
                            view_for_scan.set_model(Some(&filter));
                        }
                    }
                    Ok(Some(Scan::Listed(listing, fingerprint))) => {
                        for error in &listing.errors {
                            eprintln!("Error: list_files failed: {error}");
                        }
                        for cmd_path in &listing.commands {
                            model.insert_with_values(None, &[(NAME, cmd_path)]);
                        }
                        // Only a complete, error-free listing is kept, and it
                        // is never changed afterwards: a later showing that
                        // reuses it gets exactly these rows.
                        let kept =
                            fingerprint
                                .filter(|_| listing.errors.is_empty())
                                .map(|fingerprint| LastListing {
                                    path_var,
                                    fingerprint,
                                    store: model,
                                });
                        LAST_LISTING.with(|last| *last.borrow_mut() = kept);
                    }
                    _ => {}
                }
                set_selection(&view_for_scan, &path);
            });
        // A closed dialog needs no list: a resident launcher keeps running
        // after it, idle, and the next dialog must not wait behind this scan.
        view.connect_destroy(move |_| {
            cancellable.cancel();
            scan.abort();
        });
    }

    /// The filtered list the view shows: the page's own, or the one over a
    /// reused listing.
    fn filter(&self) -> Option<gtk::TreeModel> {
        self.view.model()
    }

    fn execute_selected(&self) {
        let Some(filter) = self.filter() else {
            return;
        };
        let Some(iter) = filter.iter(&self.path.borrow()) else {
            return;
        };
        let cmd_path = string_value(&filter, &iter, NAME as i32);
        if !cmd_path.is_empty() {
            execute_command(&cmd_path, self.quiet, &self.quit);
        }
    }
}

impl DialogPage for CommandPage {
    fn get_root(&self) -> gtk::Widget {
        self.root.clone()
    }
    fn on_entry_changed(&self) {
        // A new filtered list in place of refilter(): refiltering hides the
        // rows that stopped matching one by one, and with an accessibility
        // bridge listening every hidden row is a separate event, so the
        // first key typed over a full PATH listing would cost thousands of
        // them. The first row is highlighted afterwards either way. The same
        // text (a page switch refilters too) keeps the shown list: its rows
        // would not change, and an assistive client in the middle of
        // reading them keeps a consistent table.
        let unchanged = *self.filtered.borrow() == self.entry.text().as_str();
        let store = self
            .filter()
            .and_downcast::<gtk::TreeModelFilter>()
            .and_then(|filter| filter.model())
            .filter(|_| !unchanged);
        if let Some(store) = store {
            let filter = command_filter(&store, &self.entry, &self.filtered);
            self.view.set_model(Some(&filter));
        }
        set_selection(&self.view, &self.path);
    }
    fn on_entry_activated(&self) {
        self.execute_selected();
    }
    fn get_id(&self) -> &'static str {
        "terminal"
    }
    fn get_name(&self) -> &'static str {
        "<u>C</u>ommands"
    }
    fn get_icon_name(&self) -> &'static str {
        "utilities-terminal"
    }
    fn get_help(&self) -> &'static str {
        "This dialog allows for the executing commands on the user path. Initially all commands are presented. The user may filter the list in the top text box. The arrow keys may be used to select from the list, and enter or clicking on an item will launch it. If no item matches, enter runs the typed command line, including any arguments."
    }
    fn get_keybindings(&self) -> BTreeMap<&'static str, &'static str> {
        [("enter", "Execute Command")].into_iter().collect()
    }
    fn key_event(&self, event: &gdk::EventKey) -> bool {
        if navigate(&self.view, &self.path, event) {
            return true;
        }
        if is_enter_key(&event.keyval())
            && self
                .filter()
                .is_none_or(|filter| filter.iter_first().is_none())
            && !self.entry.text().is_empty()
        {
            // No listed command matches: run the typed command line, with
            // its arguments.
            launch(
                &typed_command_line(self.entry.text().as_str(), self.quiet),
                &self.quit,
            );
            return true;
        }
        false
    }
    fn get_keybinding(&self) -> Option<char> {
        Some('c')
    }
    fn show(&self) {
        self.view.grab_focus();
    }
}

fn string_value(
    model: &impl glib::IsA<gtk::TreeModel>,
    iter: &gtk::TreeIter,
    column: i32,
) -> String {
    model
        .value(iter, column)
        .get::<String>()
        .unwrap_or_default()
}

// The whole query, trimmed, must occur in the full path as one piece,
// ignoring case: a command line typed with its arguments lists no command
// whose path merely holds each word somewhere.
fn matches_query(query: &str, cmd_path: &str) -> bool {
    fold_text(cmd_path).contains(&fold_text(query.trim()))
}

/// Highlights the first row: the best match for the text typed.
fn set_selection(view: &gtk::TreeView, path: &RefCell<gtk::TreePath>) {
    view.selection().set_mode(gtk::SelectionMode::Single);
    *path.borrow_mut() = select_first_row(view);
}

/// The rows of `store` whose full path matches every word typed in `entry`.
/// `filtered` records the text the list is made for.
fn command_filter(
    store: &impl IsA<gtk::TreeModel>,
    entry: &gtk::Entry,
    filtered: &RefCell<String>,
) -> gtk::TreeModelFilter {
    *filtered.borrow_mut() = entry.text().to_string();
    let filter = crate::pages::filter_model(store);
    let entry = entry.clone();
    filter.set_visible_func(move |tree_model, iter| {
        matches_query(
            entry.text().as_str(),
            &string_value(tree_model, iter, NAME as i32),
        )
    });
    filter
}

/// The last complete listing of this process, for the PATH value it was
/// made for, and the fingerprint of the directories it was made from.
struct LastListing {
    path_var: String,
    fingerprint: u64,
    store: gtk::ListStore,
}

thread_local! {
    static LAST_LISTING: RefCell<Option<LastListing>> = const { RefCell::new(None) };
}

/// What a worker found for a showing.
enum Scan {
    /// The directories match the fingerprint of the last listing.
    Unchanged,
    /// A new listing, and the fingerprint it may be reused under, if any.
    Listed(Listing, Option<u64>),
}

/// The scan of `path_var` for one showing, or None once `cancellable` is
/// cancelled. `known` is the fingerprint of the last listing made for the
/// same PATH value.
fn scan_commands(
    path_var: &str,
    known: Option<u64>,
    cancellable: &gio::Cancellable,
) -> Option<Scan> {
    let dirs = command_dirs(path_var);
    // Taken before listing: whatever changes from here on differs from it,
    // so a later showing lists again rather than reuse a stale list.
    let fingerprint = match fingerprint(&dirs, cancellable) {
        Fingerprint::Cancelled => return None,
        Fingerprint::Unusable => None,
        Fingerprint::Usable(value) => Some(value),
    };
    if fingerprint.is_some() && fingerprint == known {
        return Some(Scan::Unchanged);
    }
    list_commands(&dirs, cancellable).map(|listing| Scan::Listed(listing, fingerprint))
}

/// A digest of everything a listing of `dirs` depends on, cheap next to the
/// listing itself (one stat per entry; no GIO file info, access check or
/// collation key):
///
/// - each directory as named in PATH, where it resolves to, and its own
///   status, so added, removed and renamed entries change it;
/// - each entry's name and the status of the file it names, following
///   links: device, inode, type, permission bits, owner and change time.
///   A chmod (executability), a retargeted link or a replaced file changes
///   it even when the directory itself is untouched.
///
/// A digest is Unusable when a directory cannot be read (the listing then
/// reports it on every showing) or when any of these times falls in the
/// current or the previous second: a later change within the same
/// timestamp tick could otherwise go unseen.
enum Fingerprint {
    Usable(u64),
    Unusable,
    Cancelled,
}

fn fingerprint(dirs: &[String], cancellable: &gio::Cancellable) -> Fingerprint {
    let recent = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(i64::MIN, |now| now.as_secs() as i64 - 1);
    fingerprint_since(dirs, recent, cancellable)
}

/// The fingerprint of `dirs`, Unusable if any time it covers is at or
/// after second `recent` of the epoch.
fn fingerprint_since(dirs: &[String], recent: i64, cancellable: &gio::Cancellable) -> Fingerprint {
    let mut digest = DefaultHasher::new();
    let mut usable = true;
    let mut stamp = |meta: &std::fs::Metadata, hasher: &mut DefaultHasher| {
        (meta.dev(), meta.ino(), meta.mode(), meta.uid(), meta.gid()).hash(hasher);
        (
            meta.ctime(),
            meta.ctime_nsec(),
            meta.mtime(),
            meta.mtime_nsec(),
        )
            .hash(hasher);
        if meta.ctime() >= recent || meta.mtime() >= recent {
            usable = false;
        }
    };
    for dir in dirs {
        let Ok(meta) = std::fs::metadata(dir) else {
            return Fingerprint::Unusable;
        };
        dir.hash(&mut digest);
        std::fs::canonicalize(dir).ok().hash(&mut digest);
        stamp(&meta, &mut digest);
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Fingerprint::Unusable;
        };
        // Entries combine by sum, so the order readdir returns them in does
        // not matter.
        let (mut count, mut sum) = (0u64, 0u64);
        for entry in entries {
            if cancellable.is_cancelled() {
                return Fingerprint::Cancelled;
            }
            let Ok(entry) = entry else {
                return Fingerprint::Unusable;
            };
            let mut hasher = DefaultHasher::new();
            entry.file_name().hash(&mut hasher);
            match std::fs::metadata(Path::new(dir).join(entry.file_name())) {
                Ok(meta) => stamp(&meta, &mut hasher),
                Err(error) => error.kind().hash(&mut hasher),
            }
            count += 1;
            sum = sum.wrapping_add(hasher.finish());
        }
        (count, sum).hash(&mut digest);
    }
    if usable {
        Fingerprint::Usable(digest.finish())
    } else {
        Fingerprint::Unusable
    }
}

/// The commands of a PATH value, in display order, and the messages of the
/// directories that could not be read.
struct Listing {
    commands: Vec<String>,
    errors: Vec<String>,
}

/// The listing of the PATH directories `dirs`, or None once `cancellable`
/// is cancelled: the dialog that wanted it is gone, and the rest of the
/// work is dropped.
fn list_commands(dirs: &[String], cancellable: &gio::Cancellable) -> Option<Listing> {
    let mut listing = Listing {
        commands: Vec::new(),
        errors: Vec::new(),
    };
    for dir in dirs {
        let dir = gio::File::for_path(dir);
        if let Err(error) = list_commands_in_dir(&dir, &mut listing.commands, cancellable) {
            if cancellable.is_cancelled() {
                return None;
            }
            listing.errors.push(error.message().to_owned());
        }
    }
    // The order of a store sorted on the column: g_utf8_collate, whose
    // collation keys compare like the strings do. Each key is made once.
    let mut keyed = Vec::with_capacity(listing.commands.len());
    for cmd_path in listing.commands.drain(..) {
        if cancellable.is_cancelled() {
            return None;
        }
        keyed.push((glib::CollationKey::from(cmd_path.as_str()), cmd_path));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    listing.commands = keyed.into_iter().map(|(_, cmd_path)| cmd_path).collect();
    (!cancellable.is_cancelled()).then_some(listing)
}

/// The directories of a PATH value that the Commands page lists, each once.
/// Entries naming the same directory are listed once, at the first: with
/// merged /usr, /bin and /sbin are links to /usr/bin and /usr/sbin, and PATH
/// may repeat an entry. Entries that are not existing directories are skipped.
fn command_dirs(path_var: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut dirs = Vec::new();
    for dir in path_var.split(':').filter(|dir| !dir.is_empty()) {
        let Ok(canonical) = std::fs::canonicalize(dir) else {
            continue;
        };
        if canonical.is_dir() && seen.insert(canonical) {
            dirs.push(dir.to_owned());
        }
    }
    dirs
}

/// Whether a PATH directory entry is a command: an executable regular file,
/// also through symbolic links. The info must be queried following links,
/// with the standard::type and access::can-execute attributes.
fn is_command(info: &gio::FileInfo) -> bool {
    info.file_type() == gio::FileType::Regular
        && info.boolean(gio::FILE_ATTRIBUTE_ACCESS_CAN_EXECUTE.as_str())
}

fn list_commands_in_dir(
    dir: &gio::File,
    commands: &mut Vec<String>,
    cancellable: &gio::Cancellable,
) -> Result<(), glib::Error> {
    // Follow links: most commands are links (alternatives), and is_command()
    // needs their targets.
    let attributes = format!(
        "{},{},{}",
        gio::FILE_ATTRIBUTE_STANDARD_NAME.as_str(),
        gio::FILE_ATTRIBUTE_STANDARD_TYPE.as_str(),
        gio::FILE_ATTRIBUTE_ACCESS_CAN_EXECUTE.as_str()
    );
    // Every entry checks the cancellable, which fails the walk with
    // G_IO_ERROR_CANCELLED once the dialog is gone.
    let enumerator = dir.enumerate_children(
        &attributes,
        gio::FileQueryInfoFlags::NONE,
        Some(cancellable),
    )?;
    loop {
        cancellable.set_error_if_cancelled()?;
        let Some(info) = enumerator.next_file(Some(cancellable))? else {
            break;
        };
        if !is_command(&info) {
            continue;
        }
        let cmd_path = dir
            .child(info.name())
            .path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        commands.push(cmd_path);
    }
    Ok(())
}

// Vala execute_command: -q runs the path itself; otherwise the path is
// single-quoted into an x-terminal-emulator command line.
fn command_line(cmd_path: &str, quiet: bool) -> String {
    if quiet {
        cmd_path.to_owned()
    } else {
        format!("x-terminal-emulator -e '{cmd_path}'")
    }
}

// A command line typed by the user, in shell syntax: -q runs it as is;
// otherwise x-terminal-emulator runs the program and its arguments given
// after -e. AppInfo expands % field codes as in a desktop file's Exec key,
// so literal % signs are doubled.
fn typed_command_line(text: &str, quiet: bool) -> String {
    let text = text.replace('%', "%%");
    if quiet {
        text
    } else {
        format!("x-terminal-emulator -e {text}")
    }
}

fn execute_command(cmd_path: &str, quiet: bool, quit: &Rc<dyn Fn()>) {
    launch(&command_line(cmd_path, quiet), quit);
}

// A launch that fails surfaces as a GLib error and does not quit. The
// Vala false-without-error branch ("Error: execute_command failed",
// then quit) cannot occur here: gio-rs reports every failed launch as
// an error.
fn launch(commandline: &str, quit: &Rc<dyn Fn()>) {
    match gio::AppInfo::create_from_commandline(commandline, None, gio::AppInfoCreateFlags::NONE)
        .and_then(|app_info| runner_app_info(&app_info))
        .and_then(|runner| runner.launch(&[], None::<&gio::AppLaunchContext>))
    {
        Ok(()) => quit(),
        Err(error) => eprintln!("Error: execute_command failed: {}", error.message()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        command_dirs, command_line, fingerprint_since, is_command, list_commands, matches_query,
        typed_command_line, Fingerprint,
    };
    use crate::runner::runner_app_info;
    use gio::prelude::*;
    use std::os::unix::fs::PermissionsExt;

    // Parse the launched command line the way GIO does and drop the field
    // codes that expand to nothing when launching without files.
    fn wrapped_argv(commandline: &str) -> Vec<String> {
        let app_info =
            gio::AppInfo::create_from_commandline(commandline, None, gio::AppInfoCreateFlags::NONE)
                .unwrap();
        let runner = runner_app_info(&app_info).unwrap();
        let line = runner.commandline().unwrap();
        glib::shell_parse_argv(line)
            .unwrap()
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .filter(|arg| arg != "%f")
            .collect()
    }

    #[test]
    fn command_lines_match_vala_shapes() {
        assert_eq!(command_line("/bin/tool", true), "/bin/tool");
        assert_eq!(
            command_line("/bin/tool", false),
            "x-terminal-emulator -e '/bin/tool'"
        );
    }

    #[test]
    fn typed_command_lines_keep_their_arguments() {
        assert_eq!(
            typed_command_line("tool --flag 'two words'", true),
            "tool --flag 'two words'"
        );
        assert_eq!(
            typed_command_line("tool --flag 'two words'", false),
            "x-terminal-emulator -e tool --flag 'two words'"
        );
        assert_eq!(typed_command_line("printf 100%", true), "printf 100%%");
    }

    #[test]
    fn argv_shapes_go_through_the_systemd_wrapper() {
        let dir = std::env::temp_dir().join(format!("ilia-terminal-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let runner = dir.join("systemd-run");
        std::fs::write(&runner, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o755)).unwrap();
        let saved = std::env::var_os("PATH");
        std::env::set_var("PATH", &dir);

        let terminal = wrapped_argv(&command_line("/fixture bin/tool", false));
        let quiet = wrapped_argv(&command_line("/fixture/tool", true));
        let typed = wrapped_argv(&typed_command_line("/fixture/tool 'two words'", false));

        match saved {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            terminal[..4],
            ["systemd-run", "--user", "--scope", "--unit"]
        );
        assert!(terminal[4].starts_with("run_ilia_x\\x2dterminal\\x2demulator"));
        assert_eq!(
            terminal[5..],
            ["x-terminal-emulator", "-e", "/fixture bin/tool"]
        );
        assert_eq!(quiet[..4], ["systemd-run", "--user", "--scope", "--unit"]);
        assert!(quiet[4].starts_with("run_ilia_-fixture-tool"));
        assert_eq!(quiet[5..], ["/fixture/tool"]);
        assert_eq!(
            typed[5..],
            ["x-terminal-emulator", "-e", "/fixture/tool", "two words"]
        );
    }

    #[test]
    fn filter_is_case_insensitive_stripped_substring() {
        assert!(matches_query("", "/bin/anything"));
        assert!(matches_query("  \t", "/bin/anything"));
        assert!(matches_query(
            " Fixture-COMMAND\n",
            "/tmp/bin/fixture-command"
        ));
        assert!(matches_query("BIN/FIX", "/tmp/bin/Fixture-command"));
        assert!(!matches_query(
            "free-command hello",
            "/tmp/bin/free-command"
        ));
        assert!(!matches_query("fixture", "/tmp/bin/free-command"));
        assert!(matches_query("bin/FREE-", "/tmp/bin/free-command"));
        assert!(!matches_query("COMMAND  free", "/tmp/bin/free-command"));
        assert!(!matches_query("free command", "/tmp/bin/free-command"));
        assert!(!matches_query("frcmd", "/tmp/bin/free-command"));
        assert!(matches_query(" two  words ", "/tmp/bin/two  words"));
        assert!(!matches_query("two words", "/tmp/bin/two  words"));
        assert!(!matches_query("x", ""));
    }

    #[test]
    fn a_cancelled_scan_lists_nothing() {
        let dir = std::env::temp_dir().join(format!("ilia-scan-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["b-tool", "a-tool"] {
            let tool = dir.join(name);
            std::fs::write(&tool, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path_var = dir.to_string_lossy().into_owned();

        let dirs = command_dirs(&path_var);

        let cancellable = gio::Cancellable::new();
        let listing = list_commands(&dirs, &cancellable).map(|listing| listing.commands);
        cancellable.cancel();
        let cancelled = list_commands(&dirs, &cancellable).is_none();
        let _ = std::fs::remove_dir_all(&dir);

        let tool = |name: &str| dir.join(name).to_string_lossy().into_owned();
        assert_eq!(listing, Some(vec![tool("a-tool"), tool("b-tool")]));
        assert!(cancelled);
    }

    #[test]
    fn the_fingerprint_follows_entries_and_executability() {
        let dir = std::env::temp_dir().join(format!("ilia-fingerprint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tool = dir.join("tool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o644)).unwrap();
        let dirs = vec![dir.to_string_lossy().into_owned()];
        let cancellable = gio::Cancellable::new();
        let digest = || match fingerprint_since(&dirs, i64::MAX, &cancellable) {
            Fingerprint::Usable(value) => value,
            _ => panic!("no usable fingerprint"),
        };

        let plain = digest();
        let same = digest();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let executable = digest();
        std::os::unix::fs::symlink(&tool, dir.join("link")).unwrap();
        let linked = digest();
        // Just changed: a change in the same timestamp tick could go unseen.
        let fresh = matches!(
            fingerprint_since(&dirs, 0, &cancellable),
            Fingerprint::Unusable
        );
        cancellable.cancel();
        let cancelled = matches!(
            fingerprint_since(&dirs, i64::MAX, &cancellable),
            Fingerprint::Cancelled
        );
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(plain, same);
        assert_ne!(plain, executable);
        assert_ne!(executable, linked);
        assert!(fresh);
        assert!(cancelled);
    }

    #[test]
    fn command_dirs_list_each_directory_once() {
        let root = std::env::temp_dir().join(format!("ilia-command-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let usr_bin = root.join("usr/bin");
        std::fs::create_dir_all(&usr_bin).unwrap();
        let bin = root.join("bin");
        std::os::unix::fs::symlink(&usr_bin, &bin).unwrap();
        let file = root.join("file");
        std::fs::write(&file, "").unwrap();
        let missing = root.join("missing");
        let (usr_bin, bin, file, missing) = (
            usr_bin.to_str().unwrap().to_owned(),
            bin.to_str().unwrap().to_owned(),
            file.to_str().unwrap().to_owned(),
            missing.to_str().unwrap().to_owned(),
        );

        let path_var = format!("{bin}::{usr_bin}:{missing}:{file}:{bin}");
        let dirs = command_dirs(&path_var);
        let _ = std::fs::remove_dir_all(&root);

        // /bin and /usr/bin are one directory, listed under the first name.
        assert_eq!(dirs, [bin]);
        assert!(command_dirs("").is_empty());
    }

    #[test]
    fn only_executable_files_are_commands() {
        let info = |file_type, executable| {
            let info = gio::FileInfo::new();
            info.set_file_type(file_type);
            info.set_attribute_boolean(gio::FILE_ATTRIBUTE_ACCESS_CAN_EXECUTE.as_str(), executable);
            info
        };
        assert!(is_command(&info(gio::FileType::Regular, true)));
        assert!(!is_command(&info(gio::FileType::Regular, false)));
        assert!(!is_command(&info(gio::FileType::Directory, true)));
    }
}
