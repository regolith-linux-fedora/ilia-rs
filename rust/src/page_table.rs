//! What a command line asks for, worked out without GTK: the built-in page
//! names, the window manager the session runs, and where page files live.
//! The launcher binary routes calls with it before any GTK library is
//! loaded (see `client::route`); the dialog code uses the same data.

use std::ffi::{CStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::args::Args;

/// The built-in pages, in the order `pages::PAGES` lists them.
pub const PAGE_IDS: &[&str] = &[
    "apps",
    "terminal",
    "notifications",
    "keybindings",
    "textlist",
    "windows",
    "tracker",
    "calculator",
    "wifi",
    "bluetooth",
    "power",
];

/// The built-in pages `-a` loads.
pub const ALL_PAGE_IDS: &[&str] = &[
    "apps",
    "terminal",
    "notifications",
    "keybindings",
    "windows",
    "tracker",
    "calculator",
];

/// The pages that need i3 or sway, which are not offered under any other
/// window manager.
pub const WM_PAGE_IDS: &[&str] = &["keybindings", "windows"];

/// The file name ending of a page file.
pub const PAGE_FILE_SUFFIX: &[u8] = b".page";

/// The built-in page called `name`, in any letter case.
pub fn find_id(name: &str) -> Option<&'static str> {
    PAGE_IDS
        .iter()
        .copied()
        .find(|id| id.eq_ignore_ascii_case(name))
}

/// Whether the built-in page `id` works under the window manager `wm_name`:
/// `i3`, `sway`, or `Unknown` for any other.
pub fn available_under(id: &str, wm_name: &str) -> bool {
    !WM_PAGE_IDS.contains(&id) || matches!(wm_name, "i3" | "sway")
}

/// The page name a command line asks for: `-p`, less a menu path after the
/// first `/`, or `Apps` without `-p`.
pub fn asked_page(args: &Args) -> &str {
    let asked = args.value("-p").unwrap_or("Apps");
    asked.split_once('/').map_or(asked, |(page, _)| page)
}

/// The built-in page a command line asks for, if it can be shown: with -a
/// only the general pages are loaded, so textlist cannot be chosen.
pub fn focus_page_id(args: &Args) -> Option<&'static str> {
    let all = args.has("-a");
    find_id(asked_page(args)).filter(|id| !all || ALL_PAGE_IDS.contains(id))
}

/// The window manager of the session: `sway` or `i3` when its socket
/// variable is set, otherwise `Unknown`. A variable that is set but empty
/// counts as unset.
pub fn wm_name() -> &'static str {
    let has_socket = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    detect_wm(has_socket("SWAYSOCK"), has_socket("I3SOCK"))
}

pub fn detect_wm(has_sway_socket: bool, has_i3_socket: bool) -> &'static str {
    if has_sway_socket {
        "sway"
    } else if has_i3_socket {
        "i3"
    } else {
        "Unknown"
    }
}

/// The folders searched for page files, the personal one first:
/// `ilia/pages` under `XDG_CONFIG_HOME` (or `~/.config`), then under each
/// of `XDG_CONFIG_DIRS` (or `/etc/xdg`).
pub fn page_dirs() -> Vec<PathBuf> {
    let blank = |value: &OsString| value.as_bytes().iter().all(u8::is_ascii_whitespace);
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !blank(value))
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"));
    let config_dirs = std::env::var_os("XDG_CONFIG_DIRS")
        .filter(|value| !blank(value))
        .unwrap_or_else(|| OsString::from("/etc/xdg"));
    std::iter::once(config_home)
        .chain(std::env::split_paths(&config_dirs).filter(|dir| !dir.as_os_str().is_empty()))
        .map(|dir| dir.join("ilia").join("pages"))
        .collect()
}

/// The home folder as GLib finds it: `HOME`, or the password database
/// when `HOME` is unset or empty.
fn home_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        return PathBuf::from(home);
    }
    // SAFETY: getpwuid returns null or a record that stays valid until the
    // next lookup; its directory is copied at once.
    unsafe {
        let record = libc::getpwuid(libc::getuid());
        if !record.is_null() && !(*record).pw_dir.is_null() {
            let dir = CStr::from_ptr((*record).pw_dir).to_bytes().to_vec();
            return PathBuf::from(OsString::from_vec(dir));
        }
    }
    PathBuf::from("/")
}

/// Whether a page file could define a page called `name` (any letter case),
/// or any page at all when `name` is `None`: some folder of `dirs` holds a
/// file with that name and the `.page` ending. The file is not read, so it
/// may still turn out to be unusable.
pub fn page_file_present(dirs: &[PathBuf], name: Option<&str>) -> bool {
    dirs.iter().any(|dir| {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.filter_map(Result::ok).any(|entry| {
                let file_name = entry.file_name();
                let Some(stem) = file_name.as_bytes().strip_suffix(PAGE_FILE_SUFFIX) else {
                    return false;
                };
                is_page_name(stem)
                    && name.is_none_or(|name| stem.eq_ignore_ascii_case(name.as_bytes()))
                    && is_file(&entry.path())
            })
        })
    })
}

/// Whether `name` may name a page file's page: ASCII letters, digits, `-`
/// and `_`, at least one of them (see `page_files`).
pub fn is_page_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Symbolic links count as the file they point to.
fn is_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

#[cfg(test)]
mod tests {
    use super::{asked_page, detect_wm, focus_page_id, page_file_present};
    use crate::args::Args;

    #[test]
    fn the_asked_page_drops_a_menu_path() {
        assert_eq!(asked_page(&Args::parse(["ilia"])), "Apps");
        assert_eq!(
            asked_page(&Args::parse(["ilia", "-p", "tools/net"])),
            "tools"
        );
        assert_eq!(
            asked_page(&Args::parse(["ilia", "-p", "Terminal"])),
            "Terminal"
        );
    }

    #[test]
    fn all_pages_leave_out_the_pages_that_need_a_call_of_their_own() {
        let focus = |args: &[&str]| focus_page_id(&Args::parse(args.iter().copied()));
        assert_eq!(focus(&["ilia"]), Some("apps"));
        assert_eq!(focus(&["ilia", "-p", "CALCULATOR"]), Some("calculator"));
        assert_eq!(
            focus(&["ilia", "-a", "-p", "calculator"]),
            Some("calculator")
        );
        assert_eq!(focus(&["ilia", "-a", "-p", "textlist"]), None);
        assert_eq!(focus(&["ilia", "-a", "-p", "wifi"]), None);
        assert_eq!(focus(&["ilia", "-p", "nope"]), None);
    }

    #[test]
    fn the_window_manager_follows_its_socket() {
        assert_eq!(detect_wm(true, true), "sway");
        assert_eq!(detect_wm(false, true), "i3");
        assert_eq!(detect_wm(false, false), "Unknown");
    }

    #[test]
    fn page_files_are_found_by_name_in_any_letter_case() {
        let dir = std::env::temp_dir().join(format!("ilia-page-table-{}", std::process::id()));
        let pages = dir.join("ilia").join("pages");
        std::fs::create_dir_all(&pages).unwrap();
        let dirs = vec![dir.join("missing"), pages.clone()];
        assert!(!page_file_present(&dirs, None));
        std::fs::create_dir(pages.join("folder.page")).unwrap();
        assert!(!page_file_present(&dirs, None), "a folder is no page file");
        std::fs::write(pages.join("my tools.page"), "[Ilia Page]\n").unwrap();
        std::fs::write(pages.join(".page"), "[Ilia Page]\n").unwrap();
        assert!(
            !page_file_present(&dirs, None),
            "no page may have these names"
        );
        assert!(!page_file_present(&dirs, Some("my tools")));
        assert!(!page_file_present(&dirs, Some("")));
        std::fs::write(pages.join("Tools.page"), "[Ilia Page]\n").unwrap();
        assert!(page_file_present(&dirs, None));
        assert!(page_file_present(&dirs, Some("tools")));
        assert!(!page_file_present(&dirs, Some("tool")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
