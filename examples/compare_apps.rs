//! Compares ams's application list (`apps::Apps::load`) with the one
//! normandy-launcher builds (`launcher/src/data.rs` `load_apps`): GIO's
//! installed applications, filtered by the launcher's own visibility rules
//! read with GLib, minus kmenuedit's hidden entries. ams cannot use GIO
//! outside the GUI, so it approximates GIO's checks; this shows where the
//! two lists differ. Read-only. Needs the `gui` feature (GIO).
//!
//! `cargo run --release --example compare_apps`
#[cfg(feature = "gui")]
fn main() {
    use amalgam_search::apps::{Apps, desktop, kmenuedit_hidden};
    use gtk::{gio, glib, prelude::*};
    use std::collections::{BTreeSet, HashSet};

    // What gtk::init does in the launcher: take the locale from the
    // environment, so GLib's collation keys follow it. (Done first, while
    // this is the only thread.)
    let empty = std::ffi::CString::default();
    // SAFETY: single-threaded at this point; an empty name means "from the
    // environment".
    unsafe { libc::setlocale(libc::LC_ALL, empty.as_ptr()) };
    let env = desktop::Env::current();
    let list = Apps::load(&env);
    let mine: BTreeSet<String> = list.iter().map(|a| a.id.clone()).collect();

    // The launcher's `desktop_entry_visible`, copied with GLib's KeyFile.
    let visible = |file: &glib::KeyFile| -> bool {
        let group = "Desktop Entry";
        let text = |key: &str| file.string(group, key).map(|s| s.to_string()).ok();
        let flag = |key: &str| file.boolean(group, key).unwrap_or(false);
        if flag("Hidden") || flag("NoDisplay") {
            return false;
        }
        if text("Type").is_some_and(|t| t != "Application") {
            return false;
        }
        if text("TryExec")
            .is_some_and(|t| !t.is_empty() && glib::find_program_in_path(&t).is_none())
        {
            return false;
        }
        let listed =
            |value: &str, names: &[String]| value.split(';').any(|v| names.iter().any(|n| n == v));
        if let Some(only) = text("OnlyShowIn") {
            if !listed(&only, &env.desktops) {
                return false;
            }
        } else if text("NotShowIn").is_some_and(|not| listed(&not, &env.desktops)) {
            return false;
        }
        let platform = [env.platform.clone()];
        if text("X-KDE-OnlyShowOnQtPlatforms").is_some_and(|only| !listed(&only, &platform)) {
            return false;
        }
        if text("X-KDE-NotShowOnQtPlatforms").is_some_and(|not| listed(&not, &platform)) {
            return false;
        }
        true
    };
    let installed: HashSet<String> = gio::AppInfo::all()
        .iter()
        .filter_map(|a| a.id().map(|id| id.to_string()))
        .collect();
    let menu = env.config_dir.join("menus/applications-kmenuedit.menu");
    let hidden = kmenuedit_hidden(&std::fs::read_to_string(menu).unwrap_or_default());
    let launcher: BTreeSet<String> = desktop::desktop_files(&env)
        .into_iter()
        .filter(|(id, path)| {
            let file = glib::KeyFile::new();
            !hidden.contains(id)
                && file.load_from_file(path, glib::KeyFileFlags::NONE).is_ok()
                && visible(&file)
                && installed.contains(id)
        })
        .map(|(id, _)| id)
        .collect();
    println!(
        "ams: {} apps, launcher (GIO): {} apps",
        mine.len(),
        launcher.len()
    );
    for id in mine.difference(&launcher) {
        println!("only in ams:      {id}");
    }
    for id in launcher.difference(&mine) {
        println!("only in launcher: {id}");
    }

    // The names GIO gives (translated), and the launcher's order: group rank,
    // then GLib's collation key of the group and of the name, then the id.
    let by_id: std::collections::HashMap<String, gio::AppInfo> = gio::AppInfo::all()
        .into_iter()
        .filter_map(|a| a.id().map(|id| (id.to_string(), a)))
        .collect();
    let mut names_differ = 0;
    for app in list.iter() {
        if let Some(info) = by_id.get(&app.id)
            && info.name() != app.text.name.as_str()
        {
            names_differ += 1;
            println!(
                "name differs:     {} ams {:?}, GIO {:?}",
                app.id,
                app.text.name,
                info.name()
            );
        }
    }
    let group_rank = |name: &str| match amalgam_search::apps::app_group(name).as_str() {
        "#" => 0,
        "&" => 1,
        _ => 2,
    };
    let mut glib_order: Vec<(&str, &str)> = list
        .iter()
        .map(|a| (a.text.name.as_str(), a.id.as_str()))
        .collect();
    glib_order.sort_by_cached_key(|(name, id)| {
        let group = amalgam_search::apps::app_group(name);
        (
            group_rank(name),
            glib::CollationKey::from(&group),
            glib::CollationKey::from(*name),
            id.to_string(),
        )
    });
    let ams_order: Vec<&str> = list.iter().map(|a| a.id.as_str()).collect();
    let glib_ids: Vec<&str> = glib_order.iter().map(|(_, id)| *id).collect();
    let moved = ams_order
        .iter()
        .zip(&glib_ids)
        .filter(|(a, b)| a != b)
        .count();
    println!(
        "names: {names_differ} differ; A to Z order: {moved} of {} positions differ from GLib's collation",
        ams_order.len()
    );
    for (i, (a, b)) in ams_order
        .iter()
        .zip(&glib_ids)
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .take(10)
    {
        println!("  position {i}: ams {a}, GLib {b}");
    }
}

#[cfg(not(feature = "gui"))]
fn main() {
    eprintln!("compare_apps needs the gui feature (GIO)");
}
