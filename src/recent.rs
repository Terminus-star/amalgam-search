//! When you last opened each file, from the desktop rather than the
//! filesystem (mounts are often `noatime`, so access times never change):
//!
//! - the freedesktop recent-files list, `$XDG_DATA_HOME/recently-used.xbel`,
//!   written by GTK and KDE applications when they open a file;
//! - with the `activity` feature, KDE's activity database
//!   (`kactivitymanagerd/resources/database`), which also records files
//!   opened from Dolphin and the launcher.
//!
//! Both are re-read only when one of their files changes, checked at most
//! every [`CHECK_EVERY`], so a search pays for this about once a minute.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// Paths you opened, with the last time (Unix seconds).
#[derive(Debug, Default)]
pub struct Accessed {
    /// Changes whenever the sources were re-read with a different result.
    pub version: u64,
    pub times: HashMap<Vec<u8>, i64>,
}

/// How often a search may look at the sources' modification times.
const CHECK_EVERY: Duration = Duration::from_secs(5);

struct Cache {
    checked: Instant,
    stamp: Vec<Option<SystemTime>>,
    accessed: Arc<Accessed>,
}
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")))
        .unwrap_or_default()
}
fn xbel_path() -> PathBuf {
    data_home().join("recently-used.xbel")
}
fn activity_path() -> PathBuf {
    data_home().join("kactivitymanagerd/resources/database")
}
/// The files whose changes mean re-reading (the database writes its
/// write-ahead log first, so that is watched too).
fn sources() -> Vec<PathBuf> {
    let db = activity_path();
    let mut wal = db.clone().into_os_string();
    wal.push("-wal");
    vec![xbel_path(), db, wal.into()]
}

/// The current access times, re-read if a source changed. Never fails: a
/// missing or unreadable source just contributes nothing.
pub fn accessed() -> Arc<Accessed> {
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(c) = cache.as_ref()
        && c.checked.elapsed() < CHECK_EVERY
    {
        return c.accessed.clone();
    }
    let stamp: Vec<_> = sources()
        .iter()
        .map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
        .collect();
    if let Some(c) = cache.as_mut()
        && c.stamp == stamp
    {
        c.checked = Instant::now();
        return c.accessed.clone();
    }
    let mut times = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(xbel_path()) {
        merge(&mut times, parse_xbel(&text));
    }
    merge(&mut times, read_activity(&activity_path()));
    let version = cache.as_ref().map_or(1, |c| c.accessed.version + 1);
    let accessed = Arc::new(Accessed { version, times });
    *cache = Some(Cache {
        checked: Instant::now(),
        stamp,
        accessed: accessed.clone(),
    });
    accessed
}

fn merge(into: &mut HashMap<Vec<u8>, i64>, from: Vec<(Vec<u8>, i64)>) {
    for (path, time) in from {
        let slot = into.entry(path).or_insert(time);
        *slot = (*slot).max(time);
    }
}

/// `(path, last use)` for each local file in an XBEL recent-files list: the
/// later of its `visited` and `modified` times (KDE updates only `modified`).
pub fn parse_xbel(text: &str) -> Vec<(Vec<u8>, i64)> {
    let attribute = |tag: &str, name: &str| -> Option<String> {
        let start = tag.find(&format!(" {name}=\""))? + name.len() + 3;
        let end = tag[start..].find('"')? + start;
        Some(unescape(&tag[start..end]))
    };
    let time = |value: Option<String>| {
        value
            .and_then(|v| chrono::DateTime::parse_from_rfc3339(&v).ok())
            .map(|d| d.timestamp())
    };
    text.split("<bookmark ")
        .skip(1)
        .filter_map(|rest| {
            // The split took the space before the first attribute; put it
            // back so every attribute is found by " name=".
            let tag = format!(" {}", &rest[..rest.find('>')?]);
            let path = file_uri_path(&attribute(&tag, "href")?)?;
            let used = time(attribute(&tag, "visited")).max(time(attribute(&tag, "modified")))?;
            Some((path, used))
        })
        .collect()
}

/// XML's predefined entities, as XBEL attributes use them.
fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The path of a local `file://` URI, percent-decoded; None for other schemes
/// and remote hosts.
fn file_uri_path(uri: &str) -> Option<Vec<u8>> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut path = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(h), Some(l)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            )
        {
            path.push((h * 16 + l) as u8);
            i += 3;
        } else {
            path.push(bytes[i]);
            i += 1;
        }
    }
    while path.len() > 1 && path.ends_with(b"/") {
        path.pop();
    }
    Some(path)
}

/// Local paths and their last use from KDE's activity database, opened
/// read-only (the activity manager keeps writing it meanwhile).
#[cfg(feature = "activity")]
fn read_activity(db: &Path) -> Vec<(Vec<u8>, i64)> {
    use rusqlite::{Connection, OpenFlags};
    let read = || -> rusqlite::Result<Vec<(Vec<u8>, i64)>> {
        let connection = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(Duration::from_millis(200))?;
        let mut statement = connection.prepare(
            "SELECT targettedResource, MAX(lastUpdate) FROM ResourceScoreCache \
             WHERE targettedResource LIKE '/%' GROUP BY targettedResource",
        )?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?.into_bytes(), row.get::<_, i64>(1)?))
            })?
            .collect()
    };
    if !db.exists() {
        return Vec::new();
    }
    read().unwrap_or_default()
}
#[cfg(not(feature = "activity"))]
fn read_activity(_db: &Path) -> Vec<(Vec<u8>, i64)> {
    Vec::new()
}

/// How much each application was used (desktop id → KDE's activity score,
/// for `search_apps`' `used` and `most_used`): the `cachedScore` of each
/// `applications:<id>` resource summed over the agents that reported it, in
/// `activity` and the global ones; with no activity, every activity counts.
/// The same query as normandy-launcher's `usage_scores`. Read-only; empty
/// when the database is missing or unreadable.
pub fn app_usage(activity: Option<&str>) -> HashMap<String, f64> {
    read_usage(&activity_path(), activity)
}
#[cfg(feature = "activity")]
fn read_usage(db: &Path, activity: Option<&str>) -> HashMap<String, f64> {
    use rusqlite::{Connection, OpenFlags};
    let read = || -> rusqlite::Result<HashMap<String, f64>> {
        let connection = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(Duration::from_millis(200))?;
        let mut statement = connection.prepare(
            "SELECT targettedResource, SUM(cachedScore) FROM ResourceScoreCache \
             WHERE targettedResource LIKE 'applications:%' \
             AND (?1 IS NULL OR usedActivity IN (?1, ':global', ':any')) \
             GROUP BY targettedResource",
        )?;
        let mut out = HashMap::new();
        for row in statement.query_map([activity], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<f64>>(1)?))
        })? {
            let (resource, score) = row?;
            if let Some(id) = resource.strip_prefix("applications:") {
                *out.entry(id.to_string()).or_insert(0.0) += score.unwrap_or(0.0);
            }
        }
        Ok(out)
    };
    if !db.exists() {
        return HashMap::new();
    }
    read().unwrap_or_default()
}
#[cfg(not(feature = "activity"))]
fn read_usage(_db: &Path, _activity: Option<&str>) -> HashMap<String, f64> {
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// normandy-launcher's fixture: kactivitymanagerd's real schema, several
    /// activities and agents, and a file resource that is not an app.
    #[cfg(feature = "activity")]
    #[test]
    fn app_usage_sums_agents_in_the_activity_and_global() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("database");
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE ResourceScoreCache (usedActivity TEXT, initiatingAgent TEXT, targettedResource TEXT, scoreType INTEGER, cachedScore FLOAT, firstUpdate INTEGER, lastUpdate INTEGER, PRIMARY KEY(usedActivity, initiatingAgent, targettedResource));
                 INSERT INTO ResourceScoreCache VALUES ('ACT', 'org.kde.plasma.kicker', 'applications:firefox.desktop', 0, 20.0, 1, 2);
                 INSERT INTO ResourceScoreCache VALUES ('ACT', 'org.kde.krunner', 'applications:firefox.desktop', 0, 5.0, 1, 2);
                 INSERT INTO ResourceScoreCache VALUES ('ACT', 'org.kde.libtaskmanager', 'applications:org.kde.dolphin.desktop', 0, 30.0, 1, 2);
                 INSERT INTO ResourceScoreCache VALUES (':global', 'org.kde.plasma.kicker', 'applications:org.kde.konsole.desktop', 0, 7.0, 1, 2);
                 INSERT INTO ResourceScoreCache VALUES ('OTHER', 'org.kde.plasma.kicker', 'applications:steam.desktop', 0, 99.0, 1, 2);
                 INSERT INTO ResourceScoreCache VALUES ('ACT', 'org.kde.dolphin', 'file:///home/x/notes.txt', 0, 50.0, 1, 2);",
            )
            .unwrap();
        drop(connection);
        let in_act = read_usage(&db, Some("ACT"));
        assert_eq!(in_act.get("firefox.desktop"), Some(&25.0), "agents summed");
        assert_eq!(in_act.get("org.kde.dolphin.desktop"), Some(&30.0));
        assert_eq!(
            in_act.get("org.kde.konsole.desktop"),
            Some(&7.0),
            "global counts in every activity"
        );
        assert_eq!(
            in_act.get("steam.desktop"),
            None,
            "another activity does not"
        );
        assert_eq!(in_act.len(), 3, "files are not apps");
        let every = read_usage(&db, None);
        assert_eq!(
            every.get("steam.desktop"),
            Some(&99.0),
            "no activity: every activity counts"
        );
        assert!(read_usage(&dir.path().join("missing"), None).is_empty());
    }

    #[test]
    fn xbel_gives_local_files_with_their_last_use() {
        let text = r#"<?xml version="1.0"?>
<xbel version="1.0">
  <bookmark href="file:///home/u/My%20Notes/a&amp;b.md" added="2026-11-01T10:00:00Z"
            modified="2026-11-11T07:41:06Z" visited="2026-11-02T08:00:00.123456Z">
  </bookmark>
  <bookmark href="file:///home/u/%C8%98tiin%C8%9B%C4%83.txt" modified="2026-11-03T00:00:00Z"/>
  <bookmark href="https://example.org/" modified="2026-11-03T00:00:00Z"/>
  <bookmark href="file://otherhost/share/x" modified="2026-11-03T00:00:00Z"/>
</xbel>"#;
        let found = parse_xbel(text);
        assert_eq!(
            found,
            vec![
                (b"/home/u/My Notes/a&b.md".to_vec(), 1_794_382_866),
                ("/home/u/Știință.txt".as_bytes().to_vec(), 1_793_664_000),
            ]
        );
    }
}
