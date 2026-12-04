use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use gio::prelude::*;
use gtk::gdk;
use gtk::prelude::*;

use crate::apps::{AppListPage, ApplicationsPage};
use crate::args::Args;
use crate::calculator::{self, CalculatorPage};
use crate::filter::{match_fields, query_words, Match};
use crate::keybindings::KeybindingsPage;
use crate::menu::MenuPage;
use crate::notifications::RoficationPage;
use crate::page_files::{PageFile, Rows};
use crate::page_table;
use crate::panels::{self, bluetooth::BluetoothPage, power::PowerPage, wifi::WifiPage};
use crate::terminal::CommandPage;
use crate::textlist::TextListPage;
use crate::tracker::TrackerPage;
use crate::windows::WindowsPage;

#[derive(Clone, Copy)]
pub struct Page {
    pub id: &'static str,
    pub name: &'static str,
    pub icon: &'static str,
    pub key: char,
    pub help: &'static str,
    pub bindings: &'static [(&'static str, &'static str)],
}

pub trait DialogPage {
    fn initialize(&self) {}
    fn get_root(&self) -> gtk::Widget;
    fn on_entry_changed(&self) {}
    fn on_entry_activated(&self) {}
    fn get_id(&self) -> &str;
    /// The tab title, as markup.
    fn get_name(&self) -> &str;
    fn get_icon_name(&self) -> &str;
    fn get_help(&self) -> &str;
    fn get_keybindings(&self) -> BTreeMap<&'static str, &'static str>;
    fn key_event(&self, _event: &gdk::EventKey) -> bool {
        false
    }
    /// Offers a key to the page before the window's own key bindings. A page
    /// showing content of its own over its list, such as a form, returns
    /// true for the keys it takes.
    fn capture_key_event(&self, _event: &gdk::EventKey) -> bool {
        false
    }
    /// Whether the page acts on a key that is not one of the dialog's own
    /// (Escape, Enter, typing, navigation, the shared Ctrl and Alt keys).
    /// On X11 such a key stays with ilia even when the window manager binds
    /// it.
    fn uses_key(&self, _event: &gdk::EventKey) -> bool {
        false
    }
    /// The letter that selects the page with Alt.
    fn get_keybinding(&self) -> Option<char>;
    fn show(&self) {}
    /// Another page takes this page's place in the notebook.
    fn hide(&self) {}
    /// Left and Right move the entry's text cursor rather than the
    /// notebook's page.
    fn edits_with_arrow_keys(&self) -> bool {
        false
    }
    /// Whether the page is starting an app, or waiting on an action, and
    /// closes the window itself once it is done: losing the keyboard focus
    /// meanwhile does not close it.
    fn is_launching(&self) -> bool {
        false
    }
}

impl DialogPage for Page {
    fn get_root(&self) -> gtk::Widget {
        gtk::ListBox::new().upcast()
    }

    fn get_id(&self) -> &str {
        self.id
    }

    fn get_name(&self) -> &str {
        self.name
    }

    fn get_icon_name(&self) -> &str {
        self.icon
    }

    fn get_help(&self) -> &str {
        self.help
    }

    fn get_keybindings(&self) -> BTreeMap<&'static str, &'static str> {
        self.bindings.iter().copied().collect()
    }

    fn get_keybinding(&self) -> Option<char> {
        Some(self.key)
    }
}

pub const PAGES: &[Page] = &[
    Page { id: "apps", name: "<u>A</u>pplications", icon: "view-app-grid-symbolic", key: 'a', help: "This dialog allows for the launching of desktop applications. Initially all desktop apps are presented. The user may filter the list in the top text box. The arrow keys may be used to select from the list, and enter or clicking on an item will launch it. Applications that offer additional actions, such as opening a new window, are marked with › at the end of their row: the right arrow key, or a click on the mark, shows the actions under the application, and the left arrow key hides them. While they are shown, typing narrows them. Actions are also listed on their own, as \"Application: Action\", once the filter text names them, and a filter written as \"application:action\" lists the actions of the matching applications.", bindings: &[("enter", "Launch Application"), ("ctrl+=", "Add Application"), ("ctrl+shift+c", "Copy Program Path"), ("ctrl+delete", "Hide Application"), ("ctrl+z", "Undo Hide"), ("ctrl+f", "Add or Remove Favorite"), ("alt+up", "Move Favorite Up"), ("alt+down", "Move Favorite Down"), ("ctrl+enter", "Launch on a New Workspace"), ("right", "Show Actions"), ("left", "Hide Actions")] },
    Page { id: "terminal", name: "<u>C</u>ommands", icon: "utilities-terminal", key: 'c', help: "This dialog allows for the executing commands on the user path. Initially all commands are presented. The user may filter the list in the top text box. The arrow keys may be used to select from the list, and enter or clicking on an item will launch it. If no item matches, enter runs the typed command line, including any arguments.", bindings: &[("enter", "Execute Command")] },
    Page { id: "notifications", name: "<u>N</u>otifications", icon: "mail-message-new", key: 'n', help: "This dialog manages desktop notifications. Initially all desktop apps are presented. The user may filter the list in the top text box.", bindings: &[("del", "Delete Notification"), ("shift del", "Delete All Notifications")] },
    Page { id: "keybindings", name: "<u>K</u>eybindings", icon: "input-keyboard", key: 'k', help: "This dialog allows for viewing desktop keybindings. Initially all keybindings are presented. The user may filter the list in the top text box. The arrow keys may be used to select from the list, and enter or clicking on an item will perform the keybinding action.", bindings: &[("enter", "Invoke Keybinding")] },
    Page { id: "textlist", name: "TextList", icon: "utilities-terminal", key: 't', help: "This dialog presents a filterable list of items to select from. If no item matches, enter returns the typed text.", bindings: &[("enter", "Select Item")] },
    Page { id: "windows", name: "<u>W</u>indows", icon: "window-new", key: 'w', help: "This dialog allows for navigating between open windows in the desktop environment.  Selecting a window from the list will cause it to be viewed on screen and focused.", bindings: &[("enter", "Navigate to Window")] },
    Page { id: "tracker", name: "<u>F</u>iles", icon: "emblem-documents", key: 'f', help: "This dialog allows for searching for files based on content. Type in a text query, hit enter and select from the list of files which contain the search string to open it.", bindings: &[("enter", "Open File")] },
    Page { id: "calculator", name: "Ca<u>l</u>culator", icon: "accessories-calculator", key: 'l', help: calculator::HELP, bindings: &[("enter", "Print and Copy Answer")] },
    Page { id: "wifi", name: "<u>W</u>i-Fi", icon: "network-wireless-symbolic", key: 'w', help: panels::wifi::HELP, bindings: &[("enter", "Connect, Disconnect or Switch Wi-Fi On")] },
    Page { id: "bluetooth", name: "<u>B</u>luetooth", icon: "bluetooth-symbolic", key: 'b', help: panels::bluetooth::HELP, bindings: &[("enter", "Connect, Disconnect or Pair Device")] },
    Page { id: "power", name: "<u>P</u>ower", icon: "power-profile-balanced-symbolic", key: 'p', help: panels::power::HELP, bindings: &[("enter", "Switch to Profile")] },
];

impl Page {
    /// Whether the page works under the window manager `wm_name`: `i3`,
    /// `sway`, or `Unknown` for any other.
    pub fn available_under(&self, wm_name: &str) -> bool {
        page_table::available_under(self.id, wm_name)
    }
}

/// A filter over `model`. gtk-rs 0.18's `TreeModelFilter::new` takes a
/// second reference to the filter GTK returns, so that filter, its rows and
/// its child model are never freed: harmless while the process ends with
/// its window, a leak of every list in a resident launcher.
pub fn filter_model(model: &impl IsA<gtk::TreeModel>) -> gtk::TreeModelFilter {
    use glib::translate::{FromGlibPtrFull, ToGlibPtr};
    // SAFETY: gtk_tree_model_filter_new returns a new filter, transfer
    // full; from_glib_full takes over exactly that reference.
    unsafe {
        gtk::TreeModel::from_glib_full(gtk::ffi::gtk_tree_model_filter_new(
            model.as_ref().to_glib_none().0,
            std::ptr::null_mut(),
        ))
        .unsafe_cast()
    }
}

/// Calls `quit` once `microseconds` have passed, without blocking the main
/// loop meanwhile: a newer call can take the window's place while a launch
/// waits out the `post-launch-sleep` setting. A wait too long for a GLib
/// timeout (a negative setting read as unsigned) waits as long as one can.
pub fn quit_after(microseconds: u64, quit: Rc<dyn Fn()>) {
    let milliseconds = (microseconds / 1000).min(u64::from(u32::MAX));
    glib::timeout_add_local_once(Duration::from_millis(milliseconds), move || quit());
}

/// The keys that act on the highlighted row: Return and the keypad Enter.
pub fn is_enter_key(key: &gdk::keys::Key) -> bool {
    matches!(
        *key,
        gdk::keys::constants::Return
            | gdk::keys::constants::KP_Enter
            | gdk::keys::constants::ISO_Enter
    )
}

/// Highlights the first row of `view`, the best match for a new filter
/// text, and returns its path. The arrow keys and Ctrl+n/p move the view's
/// cursor: a refilter keeps that row highlighted when it still matches, or
/// moves the highlight to a neighbouring row when it does not.
pub fn select_first_row(view: &gtk::TreeView) -> gtk::TreePath {
    let first = gtk::TreePath::new_first();
    if view.model().and_then(|model| model.iter_first()).is_some() {
        // Also selects the row and scrolls to it.
        view.set_cursor(&first, None::<&gtk::TreeViewColumn>, false);
    }
    first
}

/// Highlights the row at `position` of `view`, or its last row when it has
/// no row there, and returns its path; with no rows, nothing is highlighted.
pub fn select_row_near(view: &gtk::TreeView, position: i32) -> Option<gtk::TreePath> {
    let selection = view.selection();
    selection.set_mode(gtk::SelectionMode::Single);
    let rows = view.model().map_or(0, |model| model.iter_n_children(None));
    if rows == 0 {
        selection.unselect_all();
        return None;
    }
    let path = gtk::TreePath::from_indicesv(&[position.clamp(0, rows - 1)]);
    view.set_cursor(&path, None::<&gtk::TreeViewColumn>, false);
    Some(path)
}

/// The position of the highlighted row of `view`.
pub fn selected_position(view: &gtk::TreeView) -> Option<i32> {
    let (model, iter) = view.selection().selected()?;
    model.path(&iter)?.indices().first().copied()
}

/// Rebuilds the rows `view` shows through `filter` for a cause other than a
/// new filter text: `rebuild` sorts and refilters them. The row highlighted
/// before stays highlighted while it is still listed, wherever it now
/// stands. Otherwise the row now at its position is highlighted, or the
/// last row when the list has become shorter, or none when it is empty.
/// With nothing highlighted before, the first row is. Returns the path
/// highlighted.
pub fn rebuild_keeping_selection(
    view: &gtk::TreeView,
    filter: &gtk::TreeModelFilter,
    rebuild: impl FnOnce(),
) -> Option<gtk::TreePath> {
    // The child model's iters last as long as its rows, whatever their order
    // and whether the filter shows them.
    let before = view
        .selection()
        .selected()
        .map(|(_, iter)| filter.convert_iter_to_child_iter(&iter));
    let position = selected_position(view).unwrap_or(0);
    rebuild();
    let kept = before
        .and_then(|child| filter.convert_child_iter_to_iter(&child))
        .and_then(|iter| filter.path(&iter));
    match kept {
        Some(path) => {
            view.selection().set_mode(gtk::SelectionMode::Single);
            view.set_cursor(&path, None::<&gtk::TreeViewColumn>, false);
            Some(path)
        }
        None => select_row_near(view, position),
    }
}

/// The filter of a page whose rows match through folded copies of their
/// text, kept in model columns. With subsequence matching on, rows that
/// match only by subsequence are listed after the others.
pub struct RowFilter {
    words: RefCell<Vec<String>>,
    folded_columns: &'static [u32],
    subsequence: Cell<bool>,
}

impl RowFilter {
    pub fn new(folded_columns: &'static [u32], subsequence: bool) -> Rc<Self> {
        Rc::new(Self {
            words: RefCell::default(),
            folded_columns,
            subsequence: Cell::new(subsequence),
        })
    }

    /// Turns subsequence matching on or off; whether that changed it.
    pub fn set_subsequence(&self, subsequence: bool) -> bool {
        self.subsequence.replace(subsequence) != subsequence
    }

    /// Takes the words of a new filter text.
    pub fn set_text(&self, text: &str) {
        *self.words.borrow_mut() = query_words(text);
    }

    /// How the row at `iter` matches the filter words, or `None` when it
    /// is not listed.
    pub fn row_match(&self, model: &gtk::TreeModel, iter: &gtk::TreeIter) -> Option<Match> {
        let fields: Vec<String> = self
            .folded_columns
            .iter()
            .map(|&column| {
                model
                    .value(iter, column as i32)
                    .get::<String>()
                    .unwrap_or_default()
            })
            .collect();
        let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
        match_fields(&self.words.borrow(), &fields, self.subsequence.get())
    }

    /// Sorts `model` by how its rows match (see [`Match`]), then by the text
    /// in `column` as GTK sorts strings: the page's usual order. Call it
    /// again after `set_text` to sort the rows for the new words.
    pub fn sort(self: &Rc<Self>, model: &gtk::ListStore, column: u32) {
        let row_filter = self.clone();
        model.set_sort_func(gtk::SortColumn::Index(column), move |model, a, b| {
            let text = |iter| {
                model
                    .value(iter, column as i32)
                    .get::<glib::GString>()
                    .unwrap_or_default()
            };
            row_filter
                .row_match(model, a)
                .cmp(&row_filter.row_match(model, b))
                .then_with(|| text(a).as_gstr().collate(text(b)))
        });
    }
}

/// Keeps a page that filters through `row_filter` in step with the
/// `fuzzy-matching` setting while the launcher runs: when another program
/// changes it, the rows are matched and sorted again for the same filter
/// text, keeping the highlighted row (see [`rebuild_keeping_selection`]).
pub fn follow_fuzzy_setting(
    settings: &gio::Settings,
    row_filter: &Rc<RowFilter>,
    model: &gtk::ListStore,
    sort_column: u32,
    filter: &gtk::TreeModelFilter,
    view: &gtk::TreeView,
    path: &Rc<RefCell<gtk::TreePath>>,
) {
    let (row_filter, model, filter, view, path) = (
        row_filter.clone(),
        model.clone(),
        filter.clone(),
        view.clone(),
        path.clone(),
    );
    settings.connect_changed(Some(FUZZY_MATCHING), move |settings, _| {
        if row_filter.set_subsequence(settings.boolean(FUZZY_MATCHING)) {
            let selected = rebuild_keeping_selection(&view, &filter, || {
                row_filter.sort(&model, sort_column);
                filter.refilter();
            });
            *path.borrow_mut() = selected.unwrap_or_else(gtk::TreePath::new_first);
        }
    });
}

/// The setting that turns subsequence matching on.
pub const FUZZY_MATCHING: &str = "fuzzy-matching";

pub fn find(name: &str) -> Option<&'static Page> {
    PAGES.iter().find(|page| page.id.eq_ignore_ascii_case(name))
}

pub fn create(
    page: &'static Page,
    args: &Args,
    settings: &gio::Settings,
    entry: &gtk::Entry,
    quit: Rc<dyn Fn()>,
    wm_name: &str,
    is_wayland: bool,
) -> Rc<dyn DialogPage> {
    match page.id {
        "apps" => ApplicationsPage::new(settings.clone(), entry.clone(), wm_name, quit),
        "terminal" => Rc::new(CommandPage::new(entry.clone(), args.has("-q"), quit)),
        "keybindings" => Rc::new(KeybindingsPage::new(
            settings.clone(),
            entry.clone(),
            wm_name.to_owned(),
            quit,
        )),
        "textlist" => TextListPage::new(settings.clone(), entry.clone(), args, quit),
        "notifications" => Rc::new(RoficationPage::new(settings.clone(), entry.clone(), quit)),
        "tracker" => TrackerPage::new(settings.clone(), entry.clone(), quit),
        "windows" => Rc::new(WindowsPage::new(
            settings.clone(),
            entry.clone(),
            wm_name.to_owned(),
            is_wayland,
            quit,
        )),
        "calculator" => CalculatorPage::new(entry.clone(), quit),
        "wifi" => WifiPage::new(entry.clone(), quit),
        "bluetooth" => BluetoothPage::new(entry.clone(), quit),
        "power" => PowerPage::new(entry.clone(), quit),
        _ => Rc::new(*page),
    }
}

/// The page a page file defines; `key` is the letter that selects it. A
/// menu page opens at the submenus `level` (from the top) and runs bindings
/// of the window manager `wm_name`.
pub fn create_from_file(
    file: &PageFile,
    key: Option<char>,
    settings: &gio::Settings,
    entry: &gtk::Entry,
    quit: Rc<dyn Fn()>,
    wm_name: &str,
    level: Vec<usize>,
) -> Rc<dyn DialogPage> {
    match file.rows {
        Rows::Menu(_) => MenuPage::new(
            settings.clone(),
            entry.clone(),
            file,
            key,
            quit,
            wm_name,
            level,
        ),
        Rows::Apps(_) => Rc::new(AppListPage::new(
            settings.clone(),
            entry.clone(),
            file,
            key,
            quit,
        )),
        Rows::Items(_) | Rows::Command(_) => {
            TextListPage::from_page_file(settings.clone(), entry.clone(), file, key, quit)
        }
    }
}
