use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

use gio::prelude::*;
use gtk::gdk;
use gtk::gdk_pixbuf::Pixbuf;
use gtk::prelude::*;

use crate::filter::matches_all_words;
use crate::icons::{load_icon_from_info, load_icon_from_name};
use crate::keybindings::navigate;
use crate::pages::{quit_after, select_first_row, DialogPage};
use crate::rofication::{
    newest_first, parse_notifications, NotificationDesc, ReadCanceller, RoficationClient,
    SOCKET_PATH,
};

const ICON: u32 = 0;
const APP: u32 = 1;
const DETAIL: u32 = 2;
const ID: u32 = 3;
const APP_INFO: u32 = 4;

pub struct RoficationPage {
    inner: Rc<Inner>,
}

struct Inner {
    model: gtk::ListStore,
    filter: gtk::TreeModelFilter,
    view: gtk::TreeView,
    root: gtk::Widget,
    path: RefCell<gtk::TreePath>,
    client: RoficationClient,
    icon_size: i32,
    post_launch_sleep: u64,
    quit: Rc<dyn Fn()>,
    /// The list read in progress, if any.
    load: RefCell<Option<Load>>,
    /// Counts the reads started, so a read that a newer one replaced can
    /// tell its answer is stale.
    loads: Cell<u64>,
}

/// A list read running off the main thread: the opening read, or the one
/// that follows a deletion.
struct Load {
    canceller: ReadCanceller,
    task: glib::JoinHandle<()>,
}

/// What a failed read does: the opening read says why the list is empty;
/// the one after a deletion fails silently, as the Vala reload does, and
/// keeps the rows it has.
#[derive(Clone, Copy, PartialEq)]
enum LoadKind {
    Initial,
    Reload,
}

impl RoficationPage {
    pub fn new(settings: gio::Settings, entry: gtk::Entry, quit: Rc<dyn Fn()>) -> Self {
        let icon_size = settings.int("icon-size");
        let model = gtk::ListStore::new(&[
            Pixbuf::static_type(),
            String::static_type(),
            String::static_type(),
            String::static_type(),
            gio::DesktopAppInfo::static_type(),
        ]);
        let filter = crate::pages::filter_model(&model);
        filter.set_visible_func(move |tree_model, iter| {
            matches_query(
                entry.text().as_str(),
                &string_value(tree_model, iter, DETAIL),
                &string_value(tree_model, iter, APP),
            )
        });

        let view = gtk::TreeView::with_model(&filter);
        view.set_headers_visible(false);
        view.set_fixed_height_mode(false);
        view.set_enable_search(false);
        let icon_renderer = gtk::CellRendererPixbuf::new();
        view.append_column(&gtk::TreeViewColumn::with_attributes(
            "Icon",
            &icon_renderer,
            &[("pixbuf", ICON as i32)],
        ));
        let app_renderer = gtk::CellRendererText::new();
        view.append_column(&gtk::TreeViewColumn::with_attributes(
            "App",
            &app_renderer,
            &[("text", APP as i32)],
        ));
        let wrapping_renderer = gtk::CellRendererText::new();
        wrapping_renderer.set_wrap_mode(gtk::pango::WrapMode::Word);
        wrapping_renderer.set_wrap_width(300);
        view.append_column(&gtk::TreeViewColumn::with_attributes(
            "Body",
            &wrapping_renderer,
            &[("text", DETAIL as i32)],
        ));
        view.set_activate_on_single_click(true);

        let post_launch_sleep = settings.int("post-launch-sleep").max(0) as u64;
        let filter_for_activation = filter.clone();
        let quit_for_activation = quit.clone();
        view.connect_row_activated(move |_, row_path, _| {
            if let Some(iter) = filter_for_activation.iter(row_path) {
                execute_app_from_selection(
                    &filter_for_activation,
                    &iter,
                    post_launch_sleep,
                    &quit_for_activation,
                );
            }
        });

        let scrolled = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        scrolled.add(&view);
        scrolled.set_hexpand(true);
        scrolled.set_vexpand(true);

        Self {
            inner: Rc::new(Inner {
                model,
                filter,
                view,
                root: scrolled.upcast(),
                path: RefCell::new(gtk::TreePath::new_first()),
                client: RoficationClient::new(SOCKET_PATH),
                icon_size,
                post_launch_sleep,
                quit,
                load: RefCell::new(None),
                loads: Cell::new(0),
            }),
        }
    }
}

impl Inner {
    /// Whether the page's window is up. A resident launcher outlives the
    /// window: once it is closed, its widgets are destroyed and the
    /// standard streams in effect belong to the next call, so nothing that
    /// finishes later may touch either.
    fn is_shown(&self) -> bool {
        self.root
            .toplevel()
            .is_some_and(|window| window.is_toplevel() && window.is_visible())
    }

    /// Reads the list off the main thread, so the window keeps taking keys,
    /// and can be replaced, however slowly the daemon answers. Rows are only
    /// replaced once the read succeeded, and the selection is set again
    /// whatever the outcome. A newer read, or closing the page, ends this
    /// one: its answer is never looked at.
    fn start_load(self: &Rc<Self>, kind: LoadKind) {
        self.cancel_load();
        let generation = self.loads.get() + 1;
        self.loads.set(generation);
        let canceller = ReadCanceller::default();
        let reader = canceller.clone();
        let client = self.client;
        let inner = self.clone();
        let task = glib::MainContext::default().spawn_local(async move {
            let result = gio::spawn_blocking(move || client.read_list(Some(&reader)))
                .await
                .unwrap_or_else(|_| Err("reading notifications panicked".to_owned()));
            if inner.loads.get() != generation {
                return;
            }
            inner.load.take();
            // The answer of a closed page is dropped unread and unreported:
            // it would land in a later call's window and standard error.
            if !inner.is_shown() {
                return;
            }
            match result.and_then(|payload| parse_notifications(&payload)) {
                Ok(notifications) => inner.show_notifications(notifications),
                Err(error) if kind == LoadKind::Initial => {
                    eprintln!("Error: load_notifications failed: {error}");
                    inner.show_load_error(&error);
                    return;
                }
                Err(_) => {}
            }
            inner.set_selection();
        });
        *self.load.borrow_mut() = Some(Load { canceller, task });
    }

    /// Ends the read in progress, waking its thread if it waits on the
    /// daemon, and drops the task with everything it holds.
    fn cancel_load(&self) {
        let load = self.load.take();
        if let Some(load) = load {
            load.canceller.cancel();
            load.task.abort();
        }
    }

    fn show_notifications(&self, mut notifications: Vec<NotificationDesc>) {
        notifications.sort_by(newest_first);
        let theme = gtk::IconTheme::default();
        self.model.clear();

        for notification in notifications {
            let app_info = desktop_app_info(&notification.application);
            let icon = load_icon(
                theme.as_ref(),
                app_info.as_ref(),
                &notification.icon,
                self.icon_size,
            );
            let detail = detail_text(&notification.summary, &notification.body);
            let row = self.model.append();
            self.model.set(
                &row,
                &[
                    (ICON, &icon),
                    (APP, &notification.application),
                    (DETAIL, &detail),
                    (ID, &notification.id.to_string()),
                    (APP_INFO, &app_info),
                ],
            );
        }
    }

    /// Says in the list why it is empty. The row is no notification (its id
    /// is -1), so Delete ignores it.
    fn show_load_error(&self, error: &str) {
        self.model.clear();
        let icon = gtk::IconTheme::default()
            .and_then(|theme| load_icon_from_name(&theme, "dialog-error", self.icon_size));
        let row = self.model.append();
        self.model.set(
            &row,
            &[
                (ICON, &icon),
                (DETAIL, &load_error_text(error)),
                (ID, &"-1"),
            ],
        );
        self.set_selection();
    }

    fn set_selection(&self) {
        // After deleting the last row, highlight the new last one.
        let rows = self.filter.iter_n_children(None);
        let index = self.path.borrow().indices().first().copied().unwrap_or(0);
        if let Some(last) = clamped_row(index, rows) {
            *self.path.borrow_mut() = gtk::TreePath::from_indicesv(&[last]);
        }
        let selection = self.view.selection();
        selection.set_mode(gtk::SelectionMode::Single);
        selection.select_path(&self.path.borrow());
    }

    // The id of the highlighted notification, however it got highlighted.
    fn selected_notification_id(&self) -> Option<i32> {
        let (model, iter) = self.view.selection().selected()?;
        let id = parse_int(&string_value(&model, &iter, ID));
        (id > -1).then_some(id)
    }

    fn delete_selected_notification(self: &Rc<Self>) {
        let Some(id) = self.selected_notification_id() else {
            return;
        };
        match self.client.delete_notification_by_id(i64::from(id)) {
            // The Vala reload is an unobserved async call, so its failure
            // is silently dropped.
            Ok(()) => self.start_load(LoadKind::Reload),
            Err(error) => eprintln!("Error: delete_selected_notification failed: {error}"),
        }
    }

    fn delete_all_notifications(self: &Rc<Self>) {
        // Vala starts from a 10-element null array and appends the visible
        // ids, so the non-empty guard below always holds.
        let mut ids: Vec<Option<String>> = vec![None; 10];
        if let Some(iter) = self.filter.iter_first() {
            loop {
                ids.push(Some(string_value(&self.filter, &iter, ID)));
                if !self.filter.iter_next(&iter) {
                    break;
                }
            }
        }

        if !ids.is_empty() {
            if let Err(error) = self.client.delete_notifications_by_ids(&ids) {
                eprintln!("Error: delete_func failed: {error}");
                return;
            }
        }
        self.start_load(LoadKind::Reload);
    }
}

impl DialogPage for RoficationPage {
    fn initialize(&self) {
        // Read the list off the main thread, so the window appears and takes
        // keys even while a daemon that accepted the connection is silent.
        self.inner.start_load(LoadKind::Initial);
        // Closing the page ends the read it still waits on.
        let inner = Rc::downgrade(&self.inner);
        self.inner.view.connect_destroy(move |_| {
            if let Some(inner) = Weak::upgrade(&inner) {
                inner.cancel_load();
            }
        });
    }
    fn get_root(&self) -> gtk::Widget {
        self.inner.root.clone()
    }
    fn on_entry_changed(&self) {
        self.inner.filter.refilter();
        // A new text highlights its first match, wherever the arrow keys
        // left the highlight.
        *self.inner.path.borrow_mut() = select_first_row(&self.inner.view);
        self.inner.set_selection();
    }
    fn on_entry_activated(&self) {
        let inner = &self.inner;
        let iter = inner.filter.iter(&inner.path.borrow());
        if let Some(iter) = iter {
            execute_app_from_selection(&inner.filter, &iter, inner.post_launch_sleep, &inner.quit);
        }
    }
    fn get_id(&self) -> &'static str {
        "notifications"
    }
    fn get_name(&self) -> &'static str {
        "<u>N</u>otifications"
    }
    fn get_icon_name(&self) -> &'static str {
        "mail-message-new"
    }
    fn get_help(&self) -> &'static str {
        "This dialog manages desktop notifications. Initially all desktop apps are presented. The user may filter the list in the top text box."
    }
    fn get_keybindings(&self) -> BTreeMap<&'static str, &'static str> {
        [
            ("del", "Delete Notification"),
            ("shift del", "Delete All Notifications"),
        ]
        .into_iter()
        .collect()
    }
    fn key_event(&self, event: &gdk::EventKey) -> bool {
        if navigate(&self.inner.view, &self.inner.path, event) {
            return true;
        }
        // Keyval 65535.
        if event.keyval() == gdk::keys::constants::Delete {
            if event.state().contains(gdk::ModifierType::SHIFT_MASK) {
                self.inner.delete_all_notifications();
            } else {
                self.inner.delete_selected_notification();
            }
            return true;
        }
        false
    }
    fn get_keybinding(&self) -> Option<char> {
        Some('n')
    }
    fn show(&self) {
        self.inner.view.grab_focus();
    }
}

fn string_value(
    model: &impl glib::IsA<gtk::TreeModel>,
    iter: &gtk::TreeIter,
    column: u32,
) -> String {
    model
        .value(iter, column as i32)
        .get::<String>()
        .unwrap_or_default()
}

// Mirror Vala's `int.parse`: leading digits as a C long, truncated to int.
fn parse_int(text: &str) -> i32 {
    let text = text.trim_start();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let mut value: i64 = 0;
    for digit in digits.bytes().take_while(u8::is_ascii_digit) {
        value = value
            .saturating_mul(10)
            .saturating_add(i64::from(digit - b'0'));
    }
    (if negative {
        value.saturating_neg()
    } else {
        value
    }) as i32
}

/// The text of the row shown when the list cannot be read.
fn load_error_text(error: &str) -> String {
    format!("Could not load notifications\n{error}")
}

pub fn detail_text(summary: &str, body: &str) -> String {
    match (summary.is_empty(), body.is_empty()) {
        (false, false) => format!("{summary}\n{body}"),
        (true, false) => body.to_owned(),
        (false, true) => summary.to_owned(),
        (true, true) => "<no content>".to_owned(),
    }
}

// Each word of the query may match the detail or the application.
pub fn matches_query(query: &str, detail: &str, application: &str) -> bool {
    matches_all_words(query, &[detail, application])
}

fn desktop_app_info(application: &str) -> Option<gio::DesktopAppInfo> {
    let groups = gio::DesktopAppInfo::search(application);
    let id = groups.first()?.first()?;
    gio::DesktopAppInfo::new(id)
}

fn load_icon(
    theme: Option<&gtk::IconTheme>,
    app_info: Option<&gio::DesktopAppInfo>,
    icon_name: &str,
    icon_size: i32,
) -> Option<Pixbuf> {
    if icon_size == 0 {
        return None;
    }
    let theme = theme?;
    match app_info {
        Some(app_info) => load_icon_from_info(theme, app_info, icon_size),
        None => load_icon_from_name(theme, icon_name, icon_size),
    }
}

fn execute_app_from_selection(
    filter: &gtk::TreeModelFilter,
    iter: &gtk::TreeIter,
    post_launch_sleep: u64,
    quit: &Rc<dyn Fn()>,
) {
    let app_info = filter
        .value(iter, APP_INFO as i32)
        .get::<Option<gio::DesktopAppInfo>>()
        .ok()
        .flatten();
    // Vala passes a missing app info straight to `launch_uris`, which fails
    // its type check without setting an error, so the dialog still quits.
    let result = match &app_info {
        Some(app_info) => app_info.launch_uris(&[], None::<&gio::AppLaunchContext>),
        None => Ok(()),
    };
    match result {
        Ok(()) => quit_after(post_launch_sleep, quit.clone()),
        Err(error) => eprintln!("{}", error.message()),
    }
}

/// The row to highlight instead of `index` when it points past the last of
/// `rows` rows, as after the last row was deleted. `None` keeps `index`; an
/// empty list keeps it too.
fn clamped_row(index: i32, rows: i32) -> Option<i32> {
    (rows > 0 && index >= rows).then_some(rows - 1)
}

#[cfg(test)]
mod tests {
    use super::{clamped_row, detail_text, load_error_text, matches_query, parse_int};

    #[test]
    fn load_error_row_names_the_failure() {
        assert_eq!(
            load_error_text("Socket I/O timed out"),
            "Could not load notifications\nSocket I/O timed out"
        );
        // The row's id is not a notification id, so Delete leaves it alone.
        assert_eq!(parse_int("-1"), -1);
    }

    #[test]
    fn detail_text_covers_every_branch() {
        assert_eq!(
            detail_text("Build ready", "alpha body"),
            "Build ready\nalpha body"
        );
        assert_eq!(detail_text("", "alpha body"), "alpha body");
        assert_eq!(detail_text("Build ready", ""), "Build ready");
        assert_eq!(detail_text("", ""), "<no content>");
    }

    #[test]
    fn filter_matches_application_or_detail() {
        let builder = ("Build ready\nalpha body", "Builder");
        let messenger = ("Chat\nbeta body", "Messenger");
        let visible = |query: &str| {
            [builder, messenger]
                .iter()
                .filter(|(detail, app)| matches_query(query, detail, app))
                .map(|(_, app)| *app)
                .collect::<Vec<_>>()
        };
        // Application-only match.
        assert_eq!(visible("messenger"), ["Messenger"]);
        // Body-only match.
        assert_eq!(visible("alpha body"), ["Builder"]);
        // Summary text is part of the detail column.
        assert_eq!(visible("chat"), ["Messenger"]);
        assert_eq!(visible("body"), ["Builder", "Messenger"]);
        assert_eq!(visible(""), ["Builder", "Messenger"]);
        assert!(visible("nothing").is_empty());
        // Stored text is lowercased before matching.
        assert!(matches_query("build", "", "BUILDER"));
        // Every word must match, each in either field, in any order.
        assert_eq!(visible("BODY  messenger"), ["Messenger"]);
        assert_eq!(visible("builder beta"), Vec::<&str>::new());
    }

    #[test]
    fn filter_folds_both_fields_and_never_matches_by_subsequence() {
        // Accents, marks, case and compatibility forms are folded away in
        // the query, the detail and the application name alike.
        assert!(matches_query("cafe", "Build ready\nCAFÉ served", "Builder"));
        assert!(matches_query("CAFÉ", "cafe", ""));
        assert!(matches_query("STRASSE", "", "Straße Maps"));
        assert!(matches_query("file", "ﬁle saved", ""));
        // Each word in either field, folded.
        assert!(matches_query("pret strasse", "Café prêt", "Straße Maps"));
        // Notifications never match by subsequence.
        assert!(!matches_query("cfe", "Café", "Builder"));
    }

    #[test]
    fn id_parsing_follows_int_parse() {
        assert_eq!(parse_int("11"), 11);
        assert_eq!(parse_int("-4"), -4);
        assert_eq!(parse_int(""), 0);
        assert_eq!(parse_int("4294967307"), 11);
    }

    #[test]
    fn deleting_the_last_row_highlights_the_new_last_row() {
        assert_eq!(clamped_row(3, 3), Some(2));
        assert_eq!(clamped_row(5, 3), Some(2));
        assert_eq!(clamped_row(2, 3), None);
        assert_eq!(clamped_row(0, 1), None);
        assert_eq!(clamped_row(0, 0), None);
        assert_eq!(clamped_row(1, 0), None);
    }
}
