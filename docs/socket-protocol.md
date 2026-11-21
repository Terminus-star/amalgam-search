# Socket protocol

How other programs (launchers, file-manager plugins, scripts) talk to a running
Amalgam Search, the daemon (`ams daemon`) or the window (`ams`), which serves the
same socket. `ams search --live` uses it too.

## Connection

- **Socket:** `search.sock` in the data folder (`ams paths` prints it). If that
  path would be 100 bytes or longer, it is `$XDG_RUNTIME_DIR/amalgam-search/<hash>-search.sock`
  instead. Mode 0600: only you can connect.
- **Framing:** connect, write **one JSON object and a newline**, read **one JSON
  line** back; the service then closes the connection. One request per
  connection.
- **Limits:** requests up to 4 MiB; replies up to 64 MiB; 3 s to send the
  request.

## Searching

```json
{"command": "search", "query": "fuzzy:lnotes ext:md", "sort": "Relevance",
 "descending": false, "limit": 20, "offset": 0,
 "id": 7, "session": "launcher-1", "details": true, "fuzzy": false}
```

| Field | Meaning |
|---|---|
| `query` | Everything-style syntax, as typed in the window ([manual](manual.md)); `fuzzy:` terms included |
| `sort` | `Name`, `Path`, `Size`, `Modified`, `Type`, `Created`, `Items` or `Relevance` |
| `descending`, `limit` (≤ 10,000), `offset` | paging |
| `id` *(optional)* | echoed back, so you can drop answers to stale queries |
| `session` *(optional)* | a newer request with the same session stops this one if it is still running; it then answers `"error": "Query cancelled"`. Use one session per search box |
| `details` *(optional)* | also return each result's score, matched ranges and MIME type (a little slower) |
| `mode` *(optional)* | how plain words match: `"exact"` (default, Everything-style), `"fuzzy"` (as `fuzzy:word`) or `"both"` (either; under `Relevance` every exact match comes first). Quoted text, wildcards and filters (`ext:`, `path:`, `ww:`) stay exact |
| `fuzzy` *(optional)* | `true` is the same as `"mode": "fuzzy"` (kept for older clients) |
| `recent` *(optional, default `true`)* | under `Relevance`, favour files changed recently (by modification time, up to +30 over 30 days) or opened recently (from the desktop's recent-files list and KDE's activity database, up to +60 over 30 days). `false` ranks by the match and the path alone |

The reply:

```json
{"search": {
   "entries": [{"path": [47, 104, ...], "name_start": 27, "kind": "file",
                "size": 266092, "modified": 1793996333, "created": 1793995488,
                "items": 0}],
   "total": 44, "generation": 2450, "elapsed_ms": 1.8, "id": 7,
   "details": [{"score": 117, "ranges": [[0, 1], [9, 14]], "mime": "text/markdown"}]},
 "status": {"phase": "idle", "entries": 3901423, "...": "..."},
 "error": null}
```

- **`path`** is the raw path bytes, because Linux file names need not be UTF-8.
  `name_start` is where the name begins. Decode with UTF-8 (replacing invalid
  bytes) for display; use the bytes to open the file.
- **`kind`**: `file`, `folder`, `link` or `other`. Dates are Unix seconds;
  `created` is `-9223372036854775808` when the filesystem does not record it.
  `items` counts a folder's entries; `size` of a folder is the total of its files.
- **`details`** (when asked), one per entry, in the same order:
  - `score`: what `Relevance` sorts by: the fuzzy match plus path signals
    (shallow paths, no cache or build folders, and with `recent` recent
    changes and opens). Higher is better; it can be negative; only compare
    scores within one answer. In `"both"` mode exact matches carry an extra
    16,777,216 (2^24), which is what puts them first.
  - `ranges`: `[start, end)` byte ranges **of the name** that matched (plain
    words and `fuzzy:` letters), for highlighting.
  - `mime`: from the system's shared-mime-info glob rules, by name only;
    `inode/directory` for folders, `inode/symlink` for links; absent if unknown.
- **`error`**: a message when the request failed (a bad query, say); `search` is
  then null.

## Searching applications

For application launchers (written for normandy-launcher, whose matcher it
ports). Answered by the running daemon or window only; `ams search` does not
use it.

```json
{"command": "search_apps", "query": "text edit", "mode": "both",
 "sort": "relevance", "descending": false, "limit": 20, "offset": 0,
 "actions": true, "activity": "c9a5…", "details": true,
 "session": "launcher-apps", "id": 3}
```

| Field | Meaning |
|---|---|
| `query` *(default empty)* | the words typed. Empty lists every app the menu shows |
| `mode` *(default `"exact"`)* | `"exact"`: the launcher's own matching, unchanged. It looks at the name, untranslated name, generic name and keywords, allows one typo per word, and checks categories from five letters on. `"fuzzy"`: the query's letters in order in the name. `"both"`: exact matches first, then fuzzy-only ones |
| `sort` *(default `"relevance"`)* | `relevance` (best first; A to Z for an empty query), `name` (the menu's A to Z), `most_used` (KDE's activity score), `newest` (the `.desktop` file's date). Ties keep the relevance order, or A to Z |
| `descending` *(default `false`)* | `false` is each sort's natural direction: best, A to Z, most used, newest first. `true` reverses it |
| `limit` *(default 20)*, `offset` | paging |
| `actions` *(optional)* | also match the apps' jump-list actions (exact matching; from three letters) |
| `activity` *(optional)* | the KDE activity whose usage counts for `used` and `most_used` (plus the global ones); none: every activity |
| `details` *(optional)* | add each matched item's `detail` |
| `session`, `id` *(optional)* | as for `search`. Sessions are per name, so `launcher-apps` and `launcher-files` never cancel each other |

The reply:

```json
{"apps": {
   "items": [{"id": "org.kde.kate.desktop",
              "path": "/usr/share/applications/org.kde.kate.desktop",
              "name": "Kate", "name_plain": "Kate", "generic_name": "Text Editor",
              "comment": "…", "keywords": ["…"], "categories": ["Qt", "KDE", "Utility"],
              "exec": "kate -b %U", "icon": "kate", "startup_wm_class": "",
              "actions": [{"id": "newSession", "name": "New Session", "exec": "kate --startanon"}],
              "installed": 1793990000, "used": 12.5,
              "detail": {"score": 7820.0, "tier": 1, "field": "generic_name", "ranges": []}}],
   "total": 1, "elapsed_ms": 0.4, "id": 3},
 "status": {"apps": {"phase": "ready", "count": 236, "watching": true}, "...": "..."},
 "error": null}
```

- **Which apps:** the `.desktop` files a Plasma menu shows, following the
  launcher's rules.
  - They come from the XDG `applications/` folders, with your own copy of an
    entry winning.
  - Entries marked `Hidden` or `NoDisplay`, or excluded by `TryExec`,
    `OnlyShowIn`/`NotShowIn` or the Qt-platform keys, are left out, as are
    entries kmenuedit has hidden.
  - An entry needs an `Exec` program that is found, or `DBusActivatable`.
  - A second entry with the same `Exec` line as a better-ranked one is left out.
- **Text:** names, comments and keywords are in your language (`LANGUAGE`,
  `LC_ALL`, `LC_MESSAGES`, `LANG`, as GLib reads them). `name_plain` is the
  untranslated `Name`; `exec` and `icon` are exactly as written. Icons are not
  looked up.
- **`action`:** present when the item is a jump-list action that matched,
  rather than the app itself; it's then one of the app's `actions`.
- **`used`:** KDE's activity score for the app, summed over the agents that
  reported it (Kickoff, KRunner, the task manager …). 0 if never used, or when
  ams is built without the `activity` feature.
- **`detail`:**
  - `tier`: 2 is the whole name, 1 a field match, 0 a category or action.
  - `score`: higher is better within a tier; compare only within one reply.
  - `field`: where the match was found: `name`, `name_plain`, `generic_name`,
    `keywords`, `categories` or `action`.
  - `ranges`: `[start, end)` byte ranges of `name` that matched, for
    highlighting. Empty when the match was in another field.
- **`status.apps`:**
  - `phase` is `off` until the first `search_apps`, then `loading` (that
    first request waits, up to 10 s), then `ready`.
  - `count` is the number of apps.
  - `watching` says whether the app folders and `~/.config/menus` are watched.
    If they can't be (the inotify limit, say), each request checks their
    dates instead.
- The app list is read again after a change, about 0.3 s after the last
  event. Only the `applications/` folders and `~/.config/menus` are watched.

## Other commands

`{"command": "status"}`, `{"command": "rescan"}`, `{"command": "pause", "paused": true}`,
`{"command": "watch", "after": <revision>}` (waits up to 55 s for a status change),
`{"command": "settings"}` and `{"command": "set_settings", "settings": {...}}`.
Every reply carries the current `status`.

## Command line

`ams search` exits **0** when something matched, **1** when nothing did and
**2** on an error, as fzf and grep do (130 after Ctrl+C). `--json` prints the
reply above, with `details`.

## Example (Python)

```python
import json, socket
def search(sock_path, query, **fields):
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(sock_path)
        s.sendall(json.dumps({"command": "search", "query": query, **fields}).encode() + b"\n")
        return json.loads(s.makefile("rb").readline())
```
