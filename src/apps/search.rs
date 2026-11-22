//! The `search_apps` socket command (docs/socket-protocol.md): what is asked,
//! what comes back, and the ranking between the two. The matching is the
//! launcher's (`score`), on the list in `super::Apps`.
use super::{
    Apps,
    desktop::Action,
    score::{self, AppItem},
};
use crate::query::Mode;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

/// The orders of `search_apps`. Each has a natural direction (`descending`
/// false): best first, A to Z, most used first, newest first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppSort {
    /// The matcher's order; with an empty query, A to Z.
    #[default]
    Relevance,
    /// The menu's A to Z order.
    Name,
    /// By KDE's activity score (`used`), then A to Z.
    MostUsed,
    /// By the `.desktop` file's modification time (`installed`), then A to Z.
    Newest,
}

fn twenty() -> usize {
    20
}

/// A `search_apps` request.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppsRequest {
    /// Empty: every app the menu shows.
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub sort: AppSort,
    /// Reverse the sort's natural order.
    #[serde(default)]
    pub descending: bool,
    #[serde(default = "twenty")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    /// Also match the apps' jump-list actions (Exact and Both).
    #[serde(default)]
    pub actions: bool,
    /// The KDE activity for `used` and `most_used` (its id); none: every
    /// activity counts.
    #[serde(default)]
    pub activity: Option<String>,
    /// Also return each item's score, tier, field and matched ranges.
    #[serde(default)]
    pub details: bool,
    /// A newer request in the same session stops this one (as for files).
    #[serde(default)]
    pub session: Option<String>,
    /// Echoed in the reply.
    #[serde(default)]
    pub id: Option<u64>,
}

/// A jump-list action, as sent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionOut {
    pub id: String,
    pub name: String,
    pub exec: String,
}
impl From<&Action> for ActionOut {
    fn from(a: &Action) -> Self {
        Self {
            id: a.id.clone(),
            name: a.name.clone(),
            exec: a.exec.clone(),
        }
    }
}

/// How an item matched (`details`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Detail {
    pub score: f64,
    pub tier: u8,
    /// `name`, `name_plain`, `generic_name`, `keywords`, `categories` or
    /// `action`.
    pub field: String,
    /// `[start, end)` byte ranges of `name` that matched.
    pub ranges: Vec<[usize; 2]>,
}

/// One application in the reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppOut {
    /// The desktop id.
    pub id: String,
    /// The `.desktop` file.
    pub path: String,
    pub name: String,
    pub name_plain: String,
    pub generic_name: String,
    pub comment: String,
    pub keywords: Vec<String>,
    pub categories: Vec<String>,
    /// The `Exec` line as written.
    pub exec: String,
    /// `Icon` as written: a name or a path, not looked up.
    pub icon: String,
    pub startup_wm_class: String,
    pub actions: Vec<ActionOut>,
    /// The `.desktop` file's modification time (Unix seconds, 0 unknown).
    pub installed: i64,
    /// KDE's activity score (0 when never used or unknown).
    pub used: f64,
    /// Set when the item is an action that matched, not the app itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ActionOut>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Detail>,
}

/// The reply: `{"apps": {items, total, elapsed_ms, id}}`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AppsResponse {
    pub items: Vec<AppOut>,
    /// How many items match in all (before `offset` and `limit`).
    pub total: usize,
    pub elapsed_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
}

/// Answers `request` on `apps`, with `usage` (desktop id → activity score).
/// `cancellation`: the session's counter and this request's number; a newer
/// number means a newer request, and this one stops.
pub fn search(
    apps: &Apps,
    usage: &HashMap<String, f64>,
    request: &AppsRequest,
    cancellation: Option<(&AtomicU64, u64)>,
) -> Result<AppsResponse> {
    let started = Instant::now();
    let cancelled =
        || cancellation.is_some_and(|(counter, n)| counter.load(Ordering::Relaxed) != n);
    if cancelled() {
        bail!("Query cancelled");
    }
    let used = |i: usize| {
        apps.get(i)
            .and_then(|a| usage.get(&a.id))
            .copied()
            .unwrap_or(0.0)
    };
    let installed = |i: usize| apps.get(i).map_or(0, |a| a.installed);
    let fields = apps.fields();
    // (item, how it matched), in the matcher's order or A to Z.
    let mut found: Vec<(AppItem, Option<score::AppHit>)> = if request.query.trim().is_empty() {
        (0..apps.len()).map(|i| (AppItem::App(i), None)).collect()
    } else {
        score::match_apps(&request.query, request.mode, &fields, request.actions)
            .into_iter()
            .map(|hit| (hit.item, Some(hit)))
            .collect()
    };
    // Stable sorts: ties keep the order above (best first, or A to Z).
    match request.sort {
        AppSort::Relevance => {}
        AppSort::Name => found.sort_by_key(|(item, _)| item.app()),
        AppSort::MostUsed => found.sort_by(|a, b| used(b.0.app()).total_cmp(&used(a.0.app()))),
        AppSort::Newest => found.sort_by_key(|(item, _)| std::cmp::Reverse(installed(item.app()))),
    }
    if request.descending {
        found.reverse();
    }
    if cancelled() {
        bail!("Query cancelled");
    }
    let total = found.len();
    let items = found
        .into_iter()
        .skip(request.offset)
        .take(request.limit)
        .filter_map(|(item, hit)| {
            let i = item.app();
            let app = apps.get(i)?;
            let t = &app.text;
            let action = match item {
                AppItem::Action { action, .. } => apps.actions(i).get(action).map(ActionOut::from),
                AppItem::App(_) => None,
            };
            let detail = hit.filter(|_| request.details).map(|h| Detail {
                score: h.score,
                tier: h.tier,
                field: h.field.as_str().to_string(),
                ranges: h.ranges.iter().map(|&(a, b)| [a, b]).collect(),
            });
            Some(AppOut {
                id: app.id.clone(),
                path: app.path.to_string_lossy().into_owned(),
                name: t.name.clone(),
                name_plain: t.name_plain.clone(),
                generic_name: t.generic_name.clone(),
                comment: t.comment.clone(),
                keywords: t.keywords.clone(),
                categories: t.categories.clone(),
                exec: t.exec.clone(),
                icon: t.icon.clone(),
                startup_wm_class: t.startup_wm_class.clone(),
                actions: t.actions.iter().map(ActionOut::from).collect(),
                installed: app.installed,
                used: used(i),
                action,
                detail,
            })
        })
        .collect();
    Ok(AppsResponse {
        items,
        total,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        id: request.id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::desktop;
    use std::os::unix::fs::PermissionsExt;

    /// Four apps in a temporary data folder; Kate's file is the newest.
    fn apps() -> (tempfile::TempDir, Apps) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut env = desktop::tests::env(root);
        env.locales.clear();
        let bin = root.join("bin/tool");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let folder = root.join("user/applications");
        std::fs::create_dir_all(&folder).unwrap();
        let entries = [
            (
                "org.kde.kate.desktop",
                "Kate",
                "GenericName=Text Editor\nActions=new;\n[Desktop Action new]\nName=New Session\nExec=tool -n\n",
            ),
            (
                "firefox.desktop",
                "Firefox",
                "GenericName=Web Browser\nKeywords=internet;web;\n",
            ),
            (
                "org.kde.konsole.desktop",
                "Konsole",
                "Keywords=terminal;shell;\n",
            ),
            (
                "org.kde.dolphin.desktop",
                "Dolphin",
                "GenericName=File Manager\n",
            ),
        ];
        for (i, (id, name, extra)) in entries.iter().enumerate() {
            let path = folder.join(id);
            std::fs::write(
                &path,
                format!("[Desktop Entry]\nType=Application\nName={name}\nExec=tool {i}\n{extra}"),
            )
            .unwrap();
            let time = std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(1_000_000 * (10 - i as u64));
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(time)
                .unwrap();
        }
        (dir, Apps::load(&env))
    }

    fn request(query: &str) -> AppsRequest {
        serde_json::from_value(serde_json::json!({ "query": query })).unwrap()
    }

    fn ids(r: &AppsResponse) -> Vec<&str> {
        r.items.iter().map(|i| i.id.as_str()).collect()
    }

    #[test]
    fn an_empty_query_lists_every_app_in_each_order() {
        let (_dir, apps) = apps();
        let usage = HashMap::from([
            ("org.kde.konsole.desktop".to_string(), 9.0),
            ("firefox.desktop".to_string(), 3.0),
        ]);
        let all = search(&apps, &usage, &request(""), None).unwrap();
        assert_eq!(all.total, 4);
        assert_eq!(
            ids(&all),
            [
                "org.kde.dolphin.desktop",
                "firefox.desktop",
                "org.kde.kate.desktop",
                "org.kde.konsole.desktop"
            ],
            "A to Z"
        );
        let most = search(
            &apps,
            &usage,
            &AppsRequest {
                sort: AppSort::MostUsed,
                ..request("")
            },
            None,
        )
        .unwrap();
        assert_eq!(
            ids(&most)[..2],
            ["org.kde.konsole.desktop", "firefox.desktop"]
        );
        assert_eq!(
            ids(&most)[2..],
            ["org.kde.dolphin.desktop", "org.kde.kate.desktop"],
            "never used: A to Z"
        );
        assert_eq!(most.items[0].used, 9.0);
        let newest = search(
            &apps,
            &usage,
            &AppsRequest {
                sort: AppSort::Newest,
                ..request("")
            },
            None,
        )
        .unwrap();
        assert_eq!(ids(&newest)[0], "org.kde.kate.desktop");
        let reversed = search(
            &apps,
            &usage,
            &AppsRequest {
                sort: AppSort::Name,
                descending: true,
                ..request("")
            },
            None,
        )
        .unwrap();
        assert_eq!(ids(&reversed)[0], "org.kde.konsole.desktop", "Z to A");
        let page = search(
            &apps,
            &usage,
            &AppsRequest {
                offset: 1,
                limit: 2,
                ..request("")
            },
            None,
        )
        .unwrap();
        assert_eq!(
            (ids(&page), page.total),
            (vec!["firefox.desktop", "org.kde.kate.desktop"], 4)
        );
        assert!(
            all.items.iter().all(|i| i.detail.is_none()),
            "no match, no detail"
        );
    }

    #[test]
    fn queries_rank_and_explain_their_matches() {
        let (_dir, apps) = apps();
        let none = HashMap::new();
        let term = search(
            &apps,
            &none,
            &AppsRequest {
                details: true,
                ..request("term")
            },
            None,
        )
        .unwrap();
        assert_eq!(ids(&term), ["org.kde.konsole.desktop"]);
        let detail = term.items[0].detail.as_ref().unwrap();
        assert_eq!((detail.tier, detail.field.as_str()), (1, "keywords"));
        assert!(
            detail.ranges.is_empty(),
            "matched a keyword: nothing in the name to highlight"
        );
        let fuzzy = search(
            &apps,
            &none,
            &AppsRequest {
                mode: Mode::Fuzzy,
                details: true,
                ..request("ffx")
            },
            None,
        )
        .unwrap();
        assert_eq!(ids(&fuzzy), ["firefox.desktop"]);
        assert_eq!(
            fuzzy.items[0].detail.as_ref().unwrap().ranges,
            [[0, 1], [4, 5], [6, 7]]
        );
        let session = search(
            &apps,
            &none,
            &AppsRequest {
                actions: true,
                ..request("new session")
            },
            None,
        )
        .unwrap();
        assert_eq!(ids(&session), ["org.kde.kate.desktop"]);
        assert_eq!(
            session.items[0].action.as_ref().map(|a| a.exec.as_str()),
            Some("tool -n"),
            "the action that matched"
        );
        assert_eq!(
            session.items[0].actions.len(),
            1,
            "and the app's actions as always"
        );
        let without = search(&apps, &none, &request("new session"), None).unwrap();
        assert!(
            without.items.is_empty(),
            "actions are matched only when asked"
        );
    }

    #[test]
    fn the_request_and_reply_follow_the_contract() {
        let r: AppsRequest = serde_json::from_str(
            r#"{"query":"k","mode":"both","sort":"most_used","descending":true,"limit":5,"offset":1,
                "actions":true,"activity":"abc","details":true,"session":"launcher-apps","id":7}"#,
        )
        .unwrap();
        assert_eq!(
            (r.mode, r.sort, r.limit, r.id),
            (Mode::Both, AppSort::MostUsed, 5, Some(7))
        );
        let defaults = request("");
        assert_eq!(
            (defaults.sort, defaults.limit, defaults.descending),
            (AppSort::Relevance, 20, false)
        );
        let (_dir, apps) = apps();
        let reply = search(
            &apps,
            &HashMap::new(),
            &AppsRequest {
                id: Some(3),
                ..request("kate")
            },
            None,
        )
        .unwrap();
        let json = serde_json::to_value(&reply).unwrap();
        assert_eq!(json["id"], 3);
        let item = &json["items"][0];
        for key in [
            "id",
            "path",
            "name",
            "name_plain",
            "generic_name",
            "comment",
            "keywords",
            "categories",
            "exec",
            "icon",
            "startup_wm_class",
            "actions",
            "installed",
            "used",
        ] {
            assert!(item.get(key).is_some(), "item field {key}");
        }
        assert!(
            item.get("action").is_none() && item.get("detail").is_none(),
            "omitted when unset"
        );
    }

    #[test]
    fn a_newer_request_in_the_session_stops_this_one() {
        let (_dir, apps) = apps();
        let counter = AtomicU64::new(2);
        assert!(
            search(
                &apps,
                &HashMap::new(),
                &request("kate"),
                Some((&counter, 1))
            )
            .is_err()
        );
        assert!(
            search(
                &apps,
                &HashMap::new(),
                &request("kate"),
                Some((&counter, 2))
            )
            .is_ok()
        );
    }
}
