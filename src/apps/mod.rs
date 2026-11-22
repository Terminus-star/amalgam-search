//! Application search for normandy-launcher's `search_apps` socket command
//! (the contract is in docs/socket-protocol.md). `score` holds the matchers
//! and `desktop` the reading of `.desktop` files, both ported from the
//! launcher; this module is the list they work on: the applications a menu
//! shows, in its A to Z order.
pub mod desktop;
pub mod live;
pub mod score;
pub mod search;

use desktop::{Action, Env, Text};
use std::{
    collections::HashSet,
    ffi::CString,
    path::{Path, PathBuf},
};

/// One application a menu shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    /// The desktop id (`org.kde.dolphin.desktop`).
    pub id: String,
    /// The `.desktop` file it was read from.
    pub path: PathBuf,
    pub text: Text,
    /// When its `.desktop` file was last modified (Unix seconds, 0 unknown):
    /// the "Newest" order.
    pub installed: i64,
}

/// The applications, in the menu's A to Z order.
#[derive(Debug, Default)]
pub struct Apps {
    apps: Vec<Indexed>,
}

#[derive(Debug)]
struct Indexed {
    app: App,
    action_names: Vec<String>,
}

impl std::ops::Deref for Indexed {
    type Target = App;
    fn deref(&self) -> &App {
        &self.app
    }
}

impl Apps {
    /// The applications `env` describes: every visible desktop file, each id
    /// once (the user's file winning), minus what the user hid with
    /// kmenuedit, sorted like the menu (`sort_key`).
    pub fn load(env: &Env) -> Self {
        let menu = env.config_dir.join("menus/applications-kmenuedit.menu");
        let hidden = kmenuedit_hidden(&std::fs::read_to_string(menu).unwrap_or_default());
        let collator = Collator::new();
        let mut apps: Vec<(SortKey, Indexed)> = desktop::desktop_files(env)
            .into_iter()
            .filter(|(id, _)| !hidden.contains(id))
            .filter_map(|(id, path)| {
                let text = desktop::read(&path, env)?;
                let installed = installed_time(&path);
                let action_names = text.actions.iter().map(|a| a.name.clone()).collect();
                let key = sort_key(&text.name, &id, &collator);
                Some((
                    key,
                    Indexed {
                        app: App {
                            id,
                            path,
                            text,
                            installed,
                        },
                        action_names,
                    },
                ))
            })
            .collect();
        apps.sort_by(|a, b| a.0.cmp(&b.0));
        Self {
            apps: apps.into_iter().map(|(_, app)| app).collect(),
        }
    }
    pub fn len(&self) -> usize {
        self.apps.len()
    }
    pub fn is_empty(&self) -> bool {
        self.apps.is_empty()
    }
    pub fn get(&self, i: usize) -> Option<&App> {
        self.apps.get(i).map(|a| &a.app)
    }
    pub fn iter(&self) -> impl Iterator<Item = &App> {
        self.apps.iter().map(|a| &a.app)
    }
    /// What the matchers look at, in the same order.
    pub fn fields(&self) -> Vec<score::AppFields<'_>> {
        self.apps
            .iter()
            .map(|a| score::AppFields {
                actions: &a.action_names,
                ..a.app.fields_without_actions()
            })
            .collect()
    }
    /// The actions of application `i`.
    pub fn actions(&self, i: usize) -> &[Action] {
        self.apps.get(i).map_or(&[], |a| &a.app.text.actions)
    }
}

impl App {
    fn fields_without_actions(&self) -> score::AppFields<'_> {
        score::AppFields {
            name: &self.text.name,
            name_plain: &self.text.name_plain,
            generic: &self.text.generic_name,
            keywords: &self.text.keywords,
            categories: &self.text.categories,
            actions: &[],
            commandline: &self.text.exec,
        }
    }
}

/// When the file was last modified, in Unix seconds (0 when unknown).
fn installed_time(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64)
}

/// The desktop ids kmenuedit hides: those listed under `<Include>` of the
/// `.hidden` menu (kmenuedit's way of hiding an entry: an Exclude in its old
/// menu plus an Include in `.hidden`, a group Kickoff does not show) and not
/// included in another menu of that file (a move). The rules of the system
/// menu file (categories) are NOT evaluated: an entry that only the system
/// menu would hide is not caught. Ported from the launcher's
/// `kmenuedit_hidden` (`launcher/src/data.rs`) unchanged.
pub fn kmenuedit_hidden(xml: &str) -> HashSet<String> {
    let unescape = |s: &str| {
        s.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    };
    let (mut stack, mut menus): (Vec<&str>, Vec<String>) = (Vec::new(), Vec::new());
    let mut included: Vec<(String, String)> = Vec::new();
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        let after = &rest[lt + 1..];
        let Some(gt) = after.find('>') else {
            break;
        };
        let tag = &after[..gt];
        rest = &after[gt + 1..];
        if tag.starts_with('!') || tag.starts_with('?') {
            continue;
        }
        if let Some(end) = tag.strip_prefix('/') {
            while let Some(top) = stack.pop() {
                if top == end.trim() {
                    break;
                }
            }
            if end.trim() == "Menu" {
                menus.pop();
            }
            continue;
        }
        if tag.ends_with('/') {
            continue;
        }
        let name = tag.split_whitespace().next().unwrap_or("");
        stack.push(name);
        if name == "Menu" {
            menus.push(String::new());
        }
        let parent = stack.len().checked_sub(2).map(|i| stack[i]);
        let text = || unescape(rest[..rest.find('<').unwrap_or(rest.len())].trim());
        match (name, parent) {
            ("Name", Some("Menu")) => {
                if let Some(last) = menus.last_mut() {
                    *last = text();
                }
            }
            ("Filename", Some("Include")) => {
                included.push((menus.last().cloned().unwrap_or_default(), text()))
            }
            _ => {}
        }
    }
    let elsewhere: HashSet<&str> = included
        .iter()
        .filter(|(menu, _)| menu != ".hidden")
        .map(|(_, f)| f.as_str())
        .collect();
    included
        .iter()
        .filter(|(menu, f)| menu == ".hidden" && !elsewhere.contains(f.as_str()))
        .map(|(_, f)| f.clone())
        .collect()
}

/// Kickoff's group of an application, from its name (appentry.cpp
/// `groupName`): `#` for a digit, `&` for punctuation, a symbol or a space,
/// the first consonant (choseong) of a Hangul syllable, else the first
/// letter upper-cased.
///
/// The launcher asks GLib for the character's Unicode category; ams has no
/// GLib outside the GUI, so it uses Rust's: `#` for any numeric character
/// (GLib: decimal digits only, so a Roman numeral `Ⅻ` differs) and `&` for
/// anything neither alphabetic nor numeric.
pub fn app_group(name: &str) -> String {
    let Some(first) = name.chars().next() else {
        return String::new();
    };
    if first.is_numeric() {
        return "#".to_string();
    }
    if !first.is_alphabetic() {
        return "&".to_string();
    }
    // a precomposed Hangul syllable (U+AC00..U+D7A3): 588 syllables per
    // leading consonant, which are U+1100.. in order
    let code = first as u32;
    if (0xAC00..=0xD7A3).contains(&code) {
        return char::from_u32(0x1100 + (code - 0xAC00) / 588)
            .map(String::from)
            .unwrap_or_default();
    }
    first.to_uppercase().collect()
}

/// Group rank, group and name by the locale's collation, then the id.
type SortKey = (u8, Vec<u8>, Vec<u8>, String);

/// The menu's order (appsmodel.cpp `sortEntries`): group first (`#`, then
/// `&`, then letters by the locale's collation), then the name by the same
/// collation; the desktop id breaks ties.
fn sort_key(name: &str, id: &str, collator: &Collator) -> SortKey {
    let group = app_group(name);
    let rank = match group.as_str() {
        "#" => 0,
        "&" => 1,
        _ => 2,
    };
    (
        rank,
        collator.key(&group),
        collator.key(name),
        id.to_string(),
    )
}

/// Collation keys in the user's locale (`LC_COLLATE` from the environment):
/// `strxfrm`, which GLib's `g_utf8_collate_key` (what the launcher uses) also
/// ends in. Unlike GLib, the text is not Unicode-normalised first, so a name
/// written with combining accents may sort apart from its precomposed twin.
///
/// The locale is set for this thread only while a key is made (`newlocale`,
/// `uselocale`): `setlocale` would change it for the whole process, and is
/// not safe while other threads run.
struct Collator {
    locale: libc::locale_t,
}

impl Collator {
    fn new() -> Self {
        let empty = CString::default();
        // SAFETY: newlocale with a valid mask, an empty (environment) name
        // and no base; a null result means "use byte order", handled below.
        let locale =
            unsafe { libc::newlocale(libc::LC_COLLATE_MASK, empty.as_ptr(), std::ptr::null_mut()) };
        Self { locale }
    }
    /// A key whose byte order is the text's collation order.
    fn key(&self, text: &str) -> Vec<u8> {
        let Ok(c) = CString::new(text) else {
            return text.as_bytes().to_vec();
        };
        if self.locale.is_null() {
            return text.as_bytes().to_vec();
        }
        // SAFETY: `self.locale` is a valid locale object for as long as
        // `self` lives; the previous thread locale is restored before
        // returning. strxfrm writes at most `len` bytes and returns the full
        // size needed, so a second call with that size completes it.
        unsafe {
            let previous = libc::uselocale(self.locale);
            let needed = libc::strxfrm(std::ptr::null_mut(), c.as_ptr(), 0);
            let mut out = vec![0_u8; needed + 1];
            libc::strxfrm(out.as_mut_ptr().cast(), c.as_ptr(), out.len());
            libc::uselocale(previous);
            out.truncate(needed);
            out
        }
    }
}

impl Drop for Collator {
    fn drop(&mut self) {
        if !self.locale.is_null() {
            // SAFETY: made by newlocale and no longer in use by any thread
            // (`key` restores the previous locale before returning).
            unsafe { libc::freelocale(self.locale) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn kmenuedit_hidden_entries_and_moves() {
        let xml = r#"<!DOCTYPE Menu><Menu><Name>Applications</Name>
            <Menu><Name>.hidden</Name><Include><Filename>steam.desktop</Filename><Filename>moved.desktop</Filename></Include></Menu>
            <Menu><Name>Games</Name><Include><Filename>moved.desktop</Filename></Include></Menu>
            <Menu><Name>.hidden</Name><Include><Filename>a&amp;b.desktop</Filename></Include></Menu>
            </Menu>"#;
        let hidden = kmenuedit_hidden(xml);
        assert!(hidden.contains("steam.desktop"));
        assert!(
            !hidden.contains("moved.desktop"),
            "also included elsewhere: a move, not a hide"
        );
        assert!(hidden.contains("a&b.desktop"), "entities are unescaped");
        assert!(kmenuedit_hidden("").is_empty());
    }

    #[test]
    fn groups_follow_kickoff() {
        assert_eq!(app_group("7-Zip"), "#");
        assert_eq!(app_group("(Old) Tool"), "&");
        assert_eq!(app_group(" Space"), "&");
        assert_eq!(app_group("éditeur"), "É");
        assert_eq!(app_group("한글"), "\u{1112}");
        assert_eq!(app_group(""), "");
    }

    #[test]
    fn the_list_is_visible_apps_minus_hidden_in_menu_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut env = desktop::tests::env(root);
        env.locales.clear();
        let bin = root.join("bin/tool");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let apps = root.join("user/applications");
        std::fs::create_dir_all(&apps).unwrap();
        for (file, name) in [
            ("b.desktop", "beta"),
            ("a.desktop", "Alpha"),
            ("n.desktop", "3D Viewer"),
            ("p.desktop", "(Tools)"),
            ("h.desktop", "Hidden"),
        ] {
            std::fs::write(
                apps.join(file),
                format!("[Desktop Entry]\nType=Application\nName={name}\nExec=tool\nActions=x;\n[Desktop Action x]\nName=Do {name}\nExec=tool x\n"),
            )
            .unwrap();
        }
        let menus = root.join("config/menus");
        std::fs::create_dir_all(&menus).unwrap();
        std::fs::write(
            menus.join("applications-kmenuedit.menu"),
            "<Menu><Menu><Name>.hidden</Name><Include><Filename>h.desktop</Filename></Include></Menu></Menu>",
        )
        .unwrap();
        let list = Apps::load(&env);
        let names: Vec<&str> = list.iter().map(|a| a.text.name.as_str()).collect();
        assert_eq!(
            names,
            ["3D Viewer", "(Tools)", "Alpha", "beta"],
            "# first, then &, then letters regardless of case; kmenuedit's hidden one is left out"
        );
        let fields = list.fields();
        assert_eq!(fields[2].name, "Alpha");
        assert_eq!(fields[2].actions, ["Do Alpha"]);
        assert_eq!(list.actions(2)[0].exec, "tool x");
        assert!(list.get(0).unwrap().installed > 0);
        let hits = score::match_apps("alp", crate::query::Mode::Exact, &fields, false);
        assert_eq!(hits.iter().map(|h| h.item.app()).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn collation_keys_order_like_the_locale() {
        let c = Collator::new();
        // Whatever the locale, a key compares like the text for plain ASCII
        // letters of one case.
        assert!(c.key("apple") < c.key("banana"));
        assert!(c.key("") < c.key("a"));
    }
}
