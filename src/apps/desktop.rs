//! Reading the desktop's applications: which `.desktop` files there are (the
//! XDG `applications/` folders), which of them a menu shows, and their text.
//! The rules are normandy-launcher's (`launcher/src/data.rs`:
//! `desktop_files`, `desktop_entry_visible`, `app_text`), which follow
//! Kickoff; the launcher reads the files with GLib, ams with
//! `freedesktop-desktop-entry`.
use freedesktop_desktop_entry::DesktopEntry;
use std::{
    collections::HashSet,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

/// What decides what is shown and in which language.
#[derive(Clone, Debug, PartialEq)]
pub struct Env {
    /// The desktop names (`XDG_CURRENT_DESKTOP`, KDE when empty).
    pub desktops: Vec<String>,
    /// `wayland` or `xcb`, as Qt names its platform plugin.
    pub platform: String,
    /// The languages for translated keys, best first (`de_DE`, ...).
    pub locales: Vec<String>,
    /// `$XDG_DATA_HOME`, then `$XDG_DATA_DIRS`, each once.
    pub data_dirs: Vec<PathBuf>,
    /// `$XDG_CONFIG_HOME`, for kmenuedit's menu file.
    pub config_dir: PathBuf,
    /// Where `TryExec` and `Exec` programs are looked up.
    pub path: Vec<PathBuf>,
}

impl Env {
    pub fn current() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let home = PathBuf::from(var("HOME").unwrap_or_default());
        let mut desktops: Vec<String> = var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .filter(|d| !d.is_empty())
            .map(str::to_string)
            .collect();
        if desktops.is_empty() {
            desktops.push("KDE".to_string());
        }
        let platform = if var("XDG_SESSION_TYPE").is_some_and(|t| t == "x11") {
            "xcb"
        } else {
            "wayland"
        };
        let absolute = |p: String| Some(PathBuf::from(p)).filter(|p| p.is_absolute());
        let mut data_dirs = vec![
            var("XDG_DATA_HOME")
                .and_then(absolute)
                .unwrap_or_else(|| home.join(".local/share")),
        ];
        let system = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        for dir in system.split(':').filter_map(|d| absolute(d.to_string())) {
            if !data_dirs.contains(&dir) {
                data_dirs.push(dir);
            }
        }
        Self {
            desktops,
            platform: platform.to_string(),
            locales: locales(&var),
            data_dirs,
            config_dir: var("XDG_CONFIG_HOME")
                .and_then(absolute)
                .unwrap_or_else(|| home.join(".config")),
            path: std::env::split_paths(&var("PATH").unwrap_or_default()).collect(),
        }
    }
}

/// The languages GLib would use for translated keys (`g_get_language_names`):
/// `LANGUAGE` (a `:` list), else the first of `LC_ALL`, `LC_MESSAGES`, `LANG`;
/// the encoding (`.UTF-8`) dropped, a modifier (`@euro`) kept. `C` and
/// `POSIX` mean untranslated. The `de_DE` → `de` fallback is the reader's.
fn locales(var: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let first = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|name| var(name));
    let mut list: Vec<String> = Vec::new();
    let names = match var("LANGUAGE") {
        // GLib ignores LANGUAGE when the locale is C (as gettext does).
        Some(languages) if first.as_deref().is_some_and(|f| f != "C" && f != "POSIX") => languages,
        _ => first.unwrap_or_default(),
    };
    for name in names.split(':') {
        let (base, modifier) = match name.split_once('@') {
            Some((base, modifier)) => (base, Some(modifier)),
            None => (name, None),
        };
        let base = base.split('.').next().unwrap_or_default();
        if base.is_empty() || base == "C" || base == "POSIX" {
            continue;
        }
        let name = match modifier {
            Some(m) => format!("{base}@{m}"),
            None => base.to_string(),
        };
        if !list.contains(&name) {
            list.push(name);
        }
    }
    list
}

/// Every desktop file as (desktop id, path): the first data folder's
/// `applications` first; a folder's name is joined to the id with `-`
/// (`kde4/foo.desktop` is `kde4-foo.desktop`); symlinked folders are not
/// entered; an id found again further down the list is dropped (the earlier
/// folder wins, as the XDG spec says).
pub fn desktop_files(env: &Env) -> Vec<(String, PathBuf)> {
    fn walk(dir: &Path, prefix: &str, depth: usize, out: &mut Vec<(String, PathBuf)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if depth < 8 {
                    walk(&path, &format!("{prefix}{name}-"), depth + 1, out);
                }
            } else if name.ends_with(".desktop")
                && std::fs::metadata(&path).is_ok_and(|m| m.is_file())
            {
                out.push((format!("{prefix}{name}"), path));
            }
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for dir in &env.data_dirs {
        let mut found = Vec::new();
        walk(&dir.join("applications"), "", 0, &mut found);
        out.extend(found.into_iter().filter(|(id, _)| seen.insert(id.clone())));
    }
    out
}

/// Is `program` there: an absolute path that is an executable file, or a
/// name found as one on `PATH`?
fn program_exists(program: &str, env: &Env) -> bool {
    let executable = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.starts_with('/') {
        return executable(Path::new(program));
    }
    !program.contains('/') && env.path.iter().any(|dir| executable(&dir.join(program)))
}

/// The program of an `Exec` line: its first word, without the quotes the
/// spec allows around it.
fn exec_program(exec: &str) -> &str {
    let exec = exec.trim_start();
    match exec.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or_default(),
        None => exec.split_whitespace().next().unwrap_or_default(),
    }
}

/// Would Kickoff list this desktop entry? `Type` is Application (a missing
/// one counts as Application), not `Hidden` or `NoDisplay`, `TryExec`
/// resolves, `OnlyShowIn` / `NotShowIn` match the desktop (OnlyShowIn alone
/// decides if present), and the `X-KDE-OnlyShowOnQtPlatforms` /
/// `X-KDE-NotShowOnQtPlatforms` lists allow the platform.
///
/// One more rule stands in for GIO, which the launcher's list goes through
/// (`gio::AppInfo::all`): an entry must have an `Exec` whose program is
/// found, or be D-Bus activated. (An approximation of GIO's checks, compared
/// with its list by `examples/compare_apps.rs`.)
pub fn visible(entry: &DesktopEntry, env: &Env) -> bool {
    let key = |k: &str| entry.desktop_entry(k);
    let flag = |k: &str| key(k).is_some_and(|v| v == "true");
    if flag("Hidden") || flag("NoDisplay") {
        return false;
    }
    if key("Type").is_some_and(|t| t != "Application") {
        return false;
    }
    if key("TryExec").is_some_and(|t| !t.is_empty() && !program_exists(t, env)) {
        return false;
    }
    let listed =
        |value: &str, names: &[String]| value.split(';').any(|v| names.iter().any(|n| n == v));
    if let Some(only) = key("OnlyShowIn") {
        if !listed(only, &env.desktops) {
            return false;
        }
    } else if key("NotShowIn").is_some_and(|not| listed(not, &env.desktops)) {
        return false;
    }
    let platform = [env.platform.clone()];
    if key("X-KDE-OnlyShowOnQtPlatforms").is_some_and(|only| !listed(only, &platform)) {
        return false;
    }
    if key("X-KDE-NotShowOnQtPlatforms").is_some_and(|not| listed(not, &platform)) {
        return false;
    }
    match key("Exec").filter(|e| !e.trim().is_empty()) {
        Some(exec) => program_exists(exec_program(exec), env),
        None => flag("DBusActivatable"),
    }
}

/// A jump-list action: its id (`[Desktop Action <id>]`), name and Exec line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    pub id: String,
    pub name: String,
    pub exec: String,
}

/// The text of one desktop entry, as the launcher reads it (`app_text`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Text {
    /// The translated `Name`.
    pub name: String,
    /// The untranslated `Name`.
    pub name_plain: String,
    pub generic_name: String,
    pub comment: String,
    pub keywords: Vec<String>,
    pub categories: Vec<String>,
    /// The `Exec` line as written.
    pub exec: String,
    /// `Icon` exactly as written (a name or a path; ams does not look it up).
    pub icon: String,
    pub startup_wm_class: String,
    /// Actions with both a name and an Exec line.
    pub actions: Vec<Action>,
}

/// Reads `path` and returns its text if a menu would show it.
pub fn read(path: &Path, env: &Env) -> Option<Text> {
    let entry = DesktopEntry::from_path(path, Some(&env.locales)).ok()?;
    if !visible(&entry, env) {
        return None;
    }
    let owned =
        |v: Option<std::borrow::Cow<'_, str>>| v.map(|v| v.into_owned()).unwrap_or_default();
    let name = owned(entry.name(&env.locales));
    if name.is_empty() {
        return None;
    }
    let actions = entry
        .actions()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|id| {
            let name = entry.action_name(id, &env.locales)?.into_owned();
            let exec = entry.action_exec(id)?.to_string();
            (!name.is_empty() && !exec.is_empty()).then(|| Action {
                id: id.to_string(),
                name,
                exec,
            })
        })
        .collect();
    Some(Text {
        name,
        name_plain: entry.desktop_entry("Name").unwrap_or_default().to_string(),
        generic_name: owned(entry.generic_name(&env.locales)),
        comment: owned(entry.comment(&env.locales)),
        keywords: entry
            .keywords(&env.locales)
            .unwrap_or_default()
            .into_iter()
            .map(|k| k.into_owned())
            .filter(|k| !k.is_empty())
            .collect(),
        categories: entry
            .categories()
            .unwrap_or_default()
            .into_iter()
            .filter(|c| !c.is_empty())
            .map(str::to_string)
            .collect(),
        exec: entry.exec().unwrap_or_default().to_string(),
        icon: entry.icon().unwrap_or_default().to_string(),
        startup_wm_class: entry.startup_wm_class().unwrap_or_default().to_string(),
        actions,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn env(root: &Path) -> Env {
        Env {
            desktops: vec!["KDE".into()],
            platform: "wayland".into(),
            locales: vec!["de_DE".into()],
            data_dirs: vec![root.join("user"), root.join("system")],
            config_dir: root.join("config"),
            path: vec![root.join("bin")],
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn the_language_list_follows_glib() {
        let vars = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(locales(&vars(&[("LANG", "de_DE.UTF-8")])), ["de_DE"]);
        assert_eq!(
            locales(&vars(&[
                ("LANG", "en_US.UTF-8"),
                ("LC_MESSAGES", "fr_FR.UTF-8")
            ])),
            ["fr_FR"],
            "LC_MESSAGES before LANG"
        );
        assert_eq!(
            locales(&vars(&[
                ("LANG", "de_DE.UTF-8"),
                ("LANGUAGE", "pt_BR:pt:en")
            ])),
            ["pt_BR", "pt", "en"],
            "LANGUAGE wins"
        );
        assert!(
            locales(&vars(&[("LANG", "C"), ("LANGUAGE", "de")])).is_empty(),
            "the C locale ignores LANGUAGE"
        );
        assert_eq!(
            locales(&vars(&[("LANG", "sr_RS.UTF-8@latin")])),
            ["sr_RS@latin"]
        );
    }

    #[test]
    fn visibility_ids_and_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let env = env(root);
        let bin = root.join("bin/tool");
        write(&bin, "");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let app = |extra: &str| {
            format!("[Desktop Entry]\nType=Application\nName=Tool\nExec=tool %f\n{extra}")
        };
        write(
            &root.join("user/applications/shown.desktop"),
            &app(
                "Name[de]=Werkzeug\nGenericName=Helper\nComment=Does things\nKeywords=fix;mend;\nCategories=Utility;\n\
             Icon=tool-icon\nStartupWMClass=ToolWin\nActions=new;bad;\n\n\
             [Desktop Action new]\nName=New Window\nName[de]=Neues Fenster\nExec=tool --new\n\n\
             [Desktop Action bad]\nName=No Exec\n",
            ),
        );
        write(
            &root.join("user/applications/nodisplay.desktop"),
            &app("NoDisplay=true"),
        );
        write(
            &root.join("user/applications/missing.desktop"),
            "[Desktop Entry]\nType=Application\nName=Gone\nExec=not-there\n",
        );
        write(
            &root.join("user/applications/tryexec.desktop"),
            &app("TryExec=not-there"),
        );
        write(
            &root.join("user/applications/gnome.desktop"),
            &app("OnlyShowIn=GNOME;"),
        );
        write(
            &root.join("user/applications/notkde.desktop"),
            &app("NotShowIn=KDE;"),
        );
        write(
            &root.join("user/applications/x11.desktop"),
            &app("X-KDE-OnlyShowOnQtPlatforms=xcb;"),
        );
        write(
            &root.join("user/applications/link.desktop"),
            "[Desktop Entry]\nType=Link\nName=Site\nURL=https://x\n",
        );
        write(
            &root.join("user/applications/dbus.desktop"),
            "[Desktop Entry]\nType=Application\nName=Service\nDBusActivatable=true\n",
        );
        write(
            &root.join("user/applications/quoted.desktop"),
            "[Desktop Entry]\nType=Application\nName=Q\nExec=\"tool\" --x\n",
        );
        write(&root.join("user/applications/kde4/old.desktop"), &app(""));
        // The same id in the system folder: the user's copy wins.
        write(
            &root.join("system/applications/shown.desktop"),
            &app("Name=System Copy"),
        );
        write(&root.join("system/applications/other.desktop"), &app(""));

        let files = desktop_files(&env);
        let ids: Vec<&str> = files.iter().map(|(id, _)| id.as_str()).collect();
        assert!(
            ids.contains(&"kde4-old.desktop"),
            "a subfolder joins the id with -"
        );
        assert_eq!(ids.iter().filter(|i| **i == "shown.desktop").count(), 1);
        let shown_path = &files
            .iter()
            .find(|(id, _)| id == "shown.desktop")
            .unwrap()
            .1;
        assert!(
            shown_path.starts_with(root.join("user")),
            "the user's copy wins"
        );

        let visible: Vec<&str> = files
            .iter()
            .filter(|(_, p)| read(p, &env).is_some())
            .map(|(id, _)| id.as_str())
            .collect();
        assert_eq!(
            visible,
            [
                "dbus.desktop",
                "kde4-old.desktop",
                "quoted.desktop",
                "shown.desktop",
                "other.desktop"
            ],
            "hidden by NoDisplay, a missing program, TryExec, OnlyShowIn, NotShowIn, the Qt platform, or not an application"
        );

        let text = read(shown_path, &env).unwrap();
        assert_eq!(
            (text.name.as_str(), text.name_plain.as_str()),
            ("Werkzeug", "Tool"),
            "translated for de_DE via de"
        );
        assert_eq!(text.generic_name, "Helper");
        assert_eq!(text.comment, "Does things");
        assert_eq!(text.keywords, ["fix", "mend"]);
        assert_eq!(text.categories, ["Utility"]);
        assert_eq!(text.exec, "tool %f");
        assert_eq!(
            (text.icon.as_str(), text.startup_wm_class.as_str()),
            ("tool-icon", "ToolWin")
        );
        assert_eq!(
            text.actions,
            [Action {
                id: "new".into(),
                name: "Neues Fenster".into(),
                exec: "tool --new".into()
            }],
            "an action without an Exec line is left out"
        );
    }
}
