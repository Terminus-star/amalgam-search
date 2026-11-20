# How each search system works, and how they could cover each other

Last updated: 2026-10-29. Companion to `search-amalgam-handoff.md` (read that first for the machine,
angrysearch internals and working rules). This document covers the tools the handoff listed as new or
unvetted, plus fresh findings, and compares all of them layer by layer.

Tags, as in the handoff:

- **[V]** verified on this machine.
- **[S]** read in the project's source code (file and line given in the research notes; summarised here).
- **[D]** read in documentation, README or wiki.
- **[M]** background knowledge, not checked. Treat as a lead.

Untagged sentences are analysis or design suggestions. Nothing here was built, installed or benchmarked.

## 1. First, a correction: Everything does not use SQL

The goal was phrased as "the proper SQL indexing used by Everything". That is not how Everything works:

- No voidtools page mentions SQL or a database engine **[D]** (FAQ, indexes, search pages).
- Everything keeps a **custom in-memory index** of names (plus size and date modified by default),
  saved to `Everything.db` between runs **[D/M]**. The FAQ quotes about 100 MB RAM for 1M files, so about
  100-140 bytes per file **[D]**.
- On NTFS it builds the index from the Master File Table and keeps it current from the **USN journal**,
  through the Everything service **[D/M]**. Other volumes use folder monitoring plus scheduled rescans **[D]**.
- A search is believed to be a **multithreaded linear scan** over the compact in-RAM name array **[M]**
  (`max-threads:` exists **[D]**). It is fast because the data is small and contiguous, not because of an
  inverted index.
- Sorting is instant because Everything keeps **pre-sorted index arrays** per property ("fast sort": name,
  run count and date-recently-changed always; size, dates, path, extension optional) **[D]**.

What actually makes Everything feel like Everything is therefore: a resident process, a compact RAM index,
journal-driven freshness, pre-sorted orderings, a rich query language, and one index serving every client.

SQLite is still a reasonable *option* for one part of a Linux port (an FTS5 trigram table gives a real
substring index on disk, section 3.3), but it is a design choice, not "what Everything does". None of the
mature Linux clones uses SQL for searching either. findit uses SQLite `LIKE '%q%'` and is the weakest engine
in this list.

## 2. The layers of a file-search system

Comparing "fuzzy versus SQL" mixes up layers. Every system below is a choice at each of these layers, and the
amalgam can choose per layer:

| # | Layer | Question it answers | Examples of choices |
|---|---|---|---|
| L1 | Crawl | How is the first list of paths built? | `walkdir` serial, rayon parallel, raw MFT/ext4 inode read, `updatedb` |
| L2 | Freshness | How do changes reach the index? | full rebuild, mtime-diff rebuild, inotify per folder, fanotify per FS, USN journal |
| L3 | Store | How are paths held in RAM and on disk? | full path strings, parent pointer + name, interned folder path + name |
| L4 | Candidate index | How are matching rows found without touching every row? | none (linear scan), trigram posting lists, FTS5 tokens, patricia trie |
| L5 | Matcher | Does a candidate match, and how well? | substring (`memmem`), wildcard, regex (PCRE2), token prefix, fuzzy (Smith-Waterman) |
| L6 | Order | In which order are results shown? | pre-sorted arrays, sort-after-match, fuzzy score, bm25, frecency |
| L7 | Query language | What can the user type? | Everything syntax (`ext:` `size:` `dm:` `\|` `!`), fzf syntax (`'` `^` `$` `!`), FTS5 MATCH |
| L8 | Transport | How do clients reach the index? | in-process, Unix socket, HTTP, D-Bus, WM_COPYDATA / named pipe |
| L9 | Front end | Who draws the results? | GTK/Qt/egui GUI, fzf/tv/skim TUI, KRunner, Dolphin menu, plain CLI |

Fuzzy finders (fzf, tv, skim) live only at L5-L9 and have no L1-L4. Index engines (plocate, FSearch,
Everything) live at L1-L4 and L6-L8 and use simple substring/regex at L5. That is why they combine well.

## 3. Name-index engines

### 3.1 Big table: how each engine works

| System | L1 Crawl | L2 Freshness | L3 Store | L4 Candidate index | L5 Matcher | L6 Order | L8 Transport | Maturity, licence |
|---|---|---|---|---|---|---|---|---|
| **Everything** (Windows) | NTFS MFT read **[M]**; folder scan elsewhere **[D]** | USN journal (NTFS); folder monitor + scheduled rescan (others) **[D]** | custom in-RAM, ~100-140 B/file **[D]** | none, multithreaded scan **[M]** | substring, wildcard (`*` `**` `?`), regex, whole word, case/diacritics modifiers **[D]** | pre-sorted arrays per property ("fast sort"; name, run count, date run, date recently changed always) **[D]** | WM_COPYDATA IPC v1/v2, named pipe IPC v3 (1.5), HTTP, ETP/FTP **[D]** | mature, proprietary freeware |
| **FSearch 0.3.2** | per include path **[S]**; crawl threading not checked | **new in 0.3**: per-folder fanotify (`FAN_REPORT_DFID_NAME`, not `FAN_MARK_FILESYSTEM`) or inotify, picked at **build time** **[S]** | one malloc per entry: parent pointer + flags + name + size + mtime; full path rebuilt by walking parents **[S]**, ~50-80 B + name **[M, arithmetic]** | none: linear scan split across `nproc` threads **[S]** | ASCII `strstr` fast path, UTF-16 case-folded path, PCRE2 JIT regex, wildcards compiled to regex **[S]** | pre-sorted chunked arrays for name, path, size, mtime, extension; files and folders separate **[S]** | GApplication D-Bus single instance; `-s PATTERN` prefills GUI; no query CLI, no daemon **[S]** | ~4.5k stars, last push 2026-10-26, GPL-2.0+ **[S]** |
| **File Minnow 0.9** | `walkdir` serial, sorted by name, skips `/proc /sys /dev /run` by path **[S]** | inotify per folder; ENOSPC → periodic rescan; Q_OVERFLOW → full reconcile; renames reconciled from final disk state **[S]** | 40-byte `Row` + shared name buffer + each folder path interned once; rows kept in depth-first path order, so a folder is a contiguous range **[S]**; ~63 B/entry **[D]** | none; one SIMD `memmem` pass over the whole name buffer per word, anchored on the rarest byte **[S]** | substring, wildcard fast paths, regex, `content:` (≤16 MiB per file, runs last) **[S]** | path order free; name order precomputed; size/date via `select_nth_unstable` on one page **[S]** | Unix socket, JSON lines, 0600; long-poll `Watch` for live GUIs; also a D-Bus search provider (KRunner/GNOME) **[S]** | 26 commits, 13 stars, MIT **[S]** |
| **Quarry 0.2** | recursive `read_dir`, each subdir a rayon task; skips pseudo-FS by mount type **[S]** | inotify per folder; home watched first, rest after the scan; ENOSPC → hourly refresh **[S]** | 32-byte entry: parent id + first-child/next-sibling + size + u32 mtime; one name arena **[S]**; ~75 B/file **[D]** | `memmem` prefilter over the name arena (rayon), then full predicate **[S]** | substring, wildcard, regex, `startwith:` `endwith:` **[S]** | sorts **all** matches every query, then truncates **[S]** | loopback HTTP, no auth; CLI reads `index.bin` directly, not the live index **[S]** | 8 commits in ~4 h, 0 stars, MIT **[S]** |
| **kerything** | reads NTFS MFT and ext4 inodes **from the block device**; generic scanner for btrfs **[D]** | device hotplug via libudev **[D]**; live file changes not confirmed | in-memory **[D]** | **bigram + trigram index**, the only clone with one **[D]** | substring **[D]** | not checked | root daemon `kerythingd`, socket-activated, `/run/kerythingd/kerythingd.sock`; Qt6 GUI client **[D]** | 62 stars, pushed 2026-10-27, C++26/Qt6, licence not checked |
| **everythingx** | not checked | **fanotify** (root, kernel 5.9+) + occasional full rescan **[D]** | not checked | not checked | not checked | not checked | daemon `everythingxd` + GUI + `ev` CLI **[D]** | 33 stars, pushed 2026-10-29, Go, MIT **[D]** |
| **gosearch** | full crawl of `/` at every start (~6 s / 1.1M) **[D]** | `FAN_MARK_FILESYSTEM` on `/` (root); re-reads the parent dir on each event and diffs it **[S]** | patricia trie of names + dir tree **[D]** | trie (fast prefix) **[D]** | substring, `-f` fuzzy, prefix **[D]** | not checked | CLI ↔ systemd server **[D]** | dead since 2019, GPL-3.0 |
| **angrysearch 1.0.4** | Python `scandir.walk` from `/` **[V]** | none: full rebuild by hand or cron **[V]** | SQLite FTS5, full path strings, ~229 B/row **[V]** | FTS5 unicode61 tokens **[V]** | token prefix; `LIKE` substring (slow); regex on name only **[V]** | Python sort after query **[V]** | none (read the DB) **[V]** | unmaintained-looking, GPL-2.0 |
| **plocate** | `updatedb` as root, reuses unchanged dirs **[D]** | daily timer **[V]** | compressed blocks of 32 names **[D]** | **trigram posting lists** over blocks, io_uring reads **[D]** | substring; regex = full scan; <3 chars = broader scan **[D]** | DB order | CLI only **[D]**; setgid, shows only what you could `find` **[D]** | mature, GPL-2.0 **[M]** |
| **findit** | per mount point **[S]** | none found **[S, negative grep]** | SQLite table with NOCASE B-tree indexes **[S]** | none useful (`LIKE '%q%'` cannot use a B-tree) | `LIKE`, Python regex **[S]** | SQL | PySide6 GUI **[S]** | 0 stars, GPL-3.0 |
| **Baloo** (disabled here) | KDE indexer **[D]** | inotify **[M]** | LMDB **[M]** | term → posting list **[M]** | **word prefix** only **[D/M]** | not checked | library + KIO; D-Bus for control **[M]** | KDE, LGPL/GPL **[M]** |

### 3.2 Query language coverage

| Feature | Everything **[D]** | FSearch **[S/D]** | File Minnow **[S]** | Quarry **[S]** | angrysearch **[V]** | plocate **[D]** |
|---|---|---|---|---|---|---|
| space = AND, `\|` OR, `!` NOT | yes | yes, plus `AND` `OR` `NOT` `&&` `\|\|` | yes (no bare `AND`/`OR`) | yes, plus `AND` `OR` `NOT` | AND and `-word` only | no |
| grouping | `< >` | `( )` | `< >` | `< >` | no | no |
| OR binds tighter than AND | yes by default, configurable | not checked | yes | yes | n/a | n/a |
| wildcards `*` `?` | yes, `**` crosses `\` | yes | yes | yes | no | glob |
| `regex:` | yes | yes (PCRE2) | yes | yes | name only | `-r`, full scan |
| `case:` `path:` `ww:` `file:` `folder:` | yes | yes (`exact:` too) | yes | yes (+`nocase:` `nopath:`) | no | `-i`, `-b` |
| `ext:` `size:` `dm:` | yes | yes | yes, + `dc:` | yes | no | no |
| `parent:` `child:` `empty:` `depth:` | yes | `parent:` `depth:` `childcount:` `empty:` | `parent:` `child:` `empty:` | `parent:` | no | no |
| `dupe:` | yes, many variants | no | name, size, content | no | no | no |
| `content:` | yes, slow | `contenttype:` only | yes, ≤16 MiB | no | no | no |
| macros (`audio:` `doc:` …) | yes, plus bookmarks | not checked | type filters | size classes | no | no |
| `startwith:` / `endwith:` | yes (`^:` `$:`) | no | no | yes | no | no |

Everything's full function list is much larger (hashes, media metadata, `sibling:`, `run-count:`,
`date-run:`, `regmatch0-9:`, `sort:` …) **[D]**. No Linux clone is close to full parity; a subset is the
realistic target.

### 3.3 SQLite FTS5 trigram as a candidate L4 (design option, not an existing tool)

- Trigram tokenizer gives real substring `MATCH`, and makes `LIKE` and `GLOB` use the index **[D]**.
- Terms under 3 characters match nothing through `MATCH` **[D]**; short `LIKE` patterns fall back to a scan **[M]**.
- `detail=none` is the compact option (in SQLite's own test, 134 MiB against 743 MiB for `full`), at the cost of
  `MATCH` terms longer than 3 characters; `LIKE`/`GLOB` still work **[D]**.
- `contentless_delete=1` (SQLite 3.43+) allows `DELETE` on a contentless table, which incremental updates need **[D]**.
- Ordering by size or date after `MATCH` is a sort of the matched rows; FTS5 gives no index-assisted order
  by other columns **[M]**. Pre-sorted arrays (Everything, FSearch) do this better.
- It works on this machine **[V]** (handoff section 2). Size and speed for 4M paths are **not measured**.

Comparison with the alternatives at L4:

| L4 option | Substring | Short queries | Update cost | Disk/RAM | Who uses it |
|---|---|---|---|---|---|
| none, parallel linear scan | yes | fast | trivial | smallest | Everything **[M]**, FSearch, File Minnow, Quarry |
| trigram posting lists in RAM | yes | needs bigram/scan fallback | moderate | larger | kerything (bi+tri) **[D]** |
| trigram posting lists on disk, compressed | yes | broader scan | full rebuild | small (blocks of 32) | plocate |
| SQLite FTS5 trigram | yes | `MATCH` fails <3 | row insert/delete | large unless `detail=none` | nobody yet |
| FTS5 unicode61 tokens | **no**, token prefix | ok | row insert/delete | large | angrysearch |
| patricia trie | prefix only | fast | cheap | moderate | gosearch |

At 1-4M paths a parallel `memmem` scan over a contiguous name buffer already answers in tens of ms (File
Minnow claims 9-38 ms over 1.6M **[D]**), so an extra L4 index only pays off at much larger counts or for
regex-free scoped queries. Measure before adding one.

## 4. Terminal finders and matcher libraries (L5-L9)

| System | Role | Matcher | Can re-query an external index per keystroke? | Scale notes | Licence |
|---|---|---|---|---|---|
| **fzf 0.74.5** | TUI shell + built-in matcher | FuzzyMatchV2, Smith-Waterman-like with boundary bonuses **[M]**; `--scheme=path` sets tiebreak `pathname,length` **[D]** | **yes**: `--disabled --bind 'change:reload:sleep 0.1; cmd {q}'`; `reload-sync`; `--listen` HTTP/Unix socket to push actions **[D]** | parallel matcher since 0.71; ~1 s on 3M lines for a broad query **[D, nucleo README]** | MIT **[M]** |
| **television 0.15.9** | TUI shell (channels in TOML) | frizbee in current `Cargo.toml`; earlier nucleo **[D]** | **no**: no `{q}` in source templates, source does not re-run on input; only `--watch` timer and a `reload` action **[V/D]** | whole source streamed in at startup | MIT **[D]** |
| **skim** | TUI shell **and** Rust library | `skim_v2` (default), `frizbee`, `fzy`, `arinae` (typo tolerant) **[D]** | **yes**: `sk -i -c 'cmd {q}'` **[D]** | not measured | MIT **[M]** |
| **nucleo** | matcher library (Helix) | Smith-Waterman with affine gaps, fzf-compatible scoring, memchr prefilter **[D]** | n/a (library); lock-free `Injector` for streaming candidates in **[D/M]** | "3M items in about one frame" **[D, author claim]** | MPL-2.0 **[M]** |
| **frizbee** | matcher library | SIMD Smith-Waterman, optional typo tolerance **[D]** | n/a; batch (`match_list_parallel`) **[D]** | ~4x nucleo, ~5x fzf **[D, author claim]** | not retrieved |
| **zf / fzy** | matcher (CLI) | **path-aware**: filename beats directory, per-segment when query has `/` **[D]** | no | small | MIT **[M]** |
| **ugrep -Q** | content-search TUI | regex over contents **[M]** | yes (it is the searcher) | no filename index | BSD-3 **[M]** |

Key point: tv cannot be the TUI over a live index today without a hack, while fzf and skim can. For a native
Rust TUI, embed nucleo (streaming) or frizbee (batch) and score paths zf-style.

## 5. Content and metadata indexers (cover `content:`)

| System | Index | Freshness | Matching | Interface | Fit |
|---|---|---|---|---|---|
| **Recoll** | Xapian, positional; stemming at query time **[D]** | batch or real-time monitor (inotify **[M]**) **[D]** | words, phrase, proximity, wildcards, `dir:` `ext:` `mime:` `date:` `size:` **[D/M]** | `recollq`, Qt GUI, Python API **[D/M]** | best `content:` backend, called as a subprocess; GPL |
| **LocalSearch / Tracker 3** | SQLite (FTS under SPARQL **[M]**) | miners, inotify **[M]** | word/prefix **[M]** | `localsearch search`, SPARQL over D-Bus **[D/M]** | GNOME-shaped; design reference only |
| **Baloo** | LMDB **[M]** + KFileMetaData extractors **[D]** | inotify **[M]** | word prefix **[D/M]** | `baloosearch6` (`-d` dir, `-t` type, `-l` limit) **[V]** | already integrated in Dolphin/KRunner; weak for names |
| **ugrep-indexer** | hidden `._UG#_Store` per folder, Bloom-like hashes **[D]** | mtime: changed files always searched, no stale results **[D]** | prefilter for regex/substring, no false negatives **[D]** | ugrep with the indexer (`ugrep --index` **[M]**) | substring/regex content search without tokenizing; BSD-3 |
| **ripgrep-all (rga)** | none; zstd cache of extracted text **[D]** | always current **[D]** | full ripgrep regex over PDFs, office, archives **[D]** | CLI **[D]** | "verify" stage on a shortlist |
| **Tantivy** (library) | Lucene-like segments **[D]** | `IndexWriter` commits **[D]** | words, phrase, ranges; no native substring **[D/M]** | Rust crate | own content index if one is built; MIT |

## 6. Weakness → covered by

This is the combination table: each row is a weakness of one part, and the right-hand column names what
covers it.

| Weakness | Where it shows | Covered by |
|---|---|---|
| Index goes stale | angrysearch (5 months), plocate (daily) | per-folder inotify (File Minnow, Quarry, FSearch) or fanotify (FSearch, everythingx, gosearch) |
| inotify watch limit (~493k dirs vs 524,288 here, handoff §12) | File Minnow, Quarry, FSearch-inotify | fanotify `FAN_MARK_FILESYSTEM` as a root service (gosearch, everythingx); or per-directory fanotify marks as FSearch does, which its build probe found usable without `CAP_SYS_ADMIN` on the author's platform **[S]** (verify on this kernel, and compare `fs.fanotify.max_user_marks` **[M]** with inotify's limit); or prune `.git`/caches; fallback rescan (File Minnow) |
| fanotify needs root, fails on some FS | gosearch, everythingx | inotify user-mode fallback for those mounts; periodic mtime-diff rescan (plocate's `updatedb` idea) |
| Slow first crawl | File Minnow (serial `walkdir`, 9-21 s / 1.6M) | parallel crawl (Quarry, rayon); raw MFT/ext4 inode read (kerything) |
| Token-prefix only, no mid-word match | angrysearch FTS5 unicode61, Baloo | `memmem` scan (FSearch, File Minnow, Quarry) or trigram (plocate, kerything, FTS5 trigram) |
| Regex needs a full scan | plocate, FTS5 | parallel scan is fine at 4M; extract a literal from the regex as a prefilter (Quarry does) |
| Queries under 3 characters | plocate, FTS5 trigram | linear scan fallback; bigram index (kerything) |
| Sorting a large result set per keystroke | Quarry (sorts all matches) | pre-sorted arrays (Everything, FSearch) or path-ordered storage + top-k selection (File Minnow) |
| No folder scoping | angrysearch (phrase hack) | path-ordered rows, so a folder is one contiguous range (File Minnow); `parent:` |
| No fuzzy / typo tolerance | every index engine | nucleo / frizbee / fzf on the narrowed candidate set |
| No index, cannot scale | fzf, tv, skim | the index produces the candidates; the finder only renders and re-ranks |
| tv cannot pass the query to its source | television | fzf `change:reload`, skim `-i -c`, or an embedded nucleo TUI |
| Fuzzy ranking ignores filename vs folder | fzf (partly fixed by `--scheme=path`) | zf-style path scoring; nucleo `match_paths` **[M]** |
| No CLI / no daemon | FSearch, angrysearch | a daemon with a Unix socket (File Minnow, kerything) and an `es`-style CLI |
| CLI reads a snapshot, not the live index | Quarry, File Minnow without `--live` | CLI talks to the daemon socket first, file second |
| Unauthenticated network API | Quarry HTTP | Unix socket with 0600 permissions (File Minnow) |
| Non-UTF-8 names mangled | Quarry (`to_string_lossy`), FTS5 TEXT | store raw bytes (File Minnow) |
| Permissions: a root index leaks names | any root-built index | plocate's per-user visibility check on output **[D]** |
| Name-only search | all name engines | Recoll / ugrep-indexer / rga as the `content:` backend, run only on name-filtered candidates |
| Duplicates (`dupe:`) | most clones | File Minnow's size groups → head hash → full hash |
| Dolphin search bar is closed to plugins (handoff §11) | KDE | service menu (done), KRunner D-Bus runner (File Minnow ships one), KIO worker |

## 7. One way to combine them (sketch, not decided)

```
                    ┌─────────────── daemon (one process, one index) ───────────────┐
 L1 crawl     parallel read_dir (Quarry-style); raw MFT for /mnt/windows later (kerything idea)
 L2 fresh     fanotify FAN_MARK_FILESYSTEM if root service allowed, else inotify + pruning,
              + mtime-diff rescan fallback (plocate/File Minnow idea)
 L3 store     raw-byte names, rows in path order, interned folder paths (File Minnow)
 L4 index     none at first: parallel memmem scan; add trigram only if measurements demand it
 L5 match     Everything-syntax parser (FSearch's modifier/function set as the reference),
              substring / wildcard / regex; content: delegated to Recoll or ugrep-indexer
 L6 order     pre-sorted arrays for name/path/size/mtime (Everything, FSearch)
 L8 IPC       Unix socket, JSON lines, 0600, live-update long-poll (File Minnow)
                    └────────────────────────────────────────────────────────────────┘
        │                  │                      │                       │
   es-style CLI      TUI: fzf --disabled      GUI: Everything-like     KRunner runner,
   (-n, -s, -0,      change:reload over the   columns, instant sort,   Dolphin "search
    --json, --path)  CLI now; later an        filter bar, highlight    here" (done for
                     embedded nucleo TUI      (Qt or GTK)              angrysearch)
                     with fuzzy re-rank
```

The index is authoritative for *which* files match (Everything syntax, exact semantics). The fuzzy matcher is
only used for *ranking within* those results, or as an optional mode when the query has no Everything
operators. That is how the two styles cover each other without fighting.

Reasonable alternative: fork or adopt File Minnow (MIT, has a daemon, socket, CLI, D-Bus provider, Dolphin
action, Everything syntax), add a TUI client and FSearch-style pre-sorted arrays, instead of starting fresh.
Its main weaknesses are the O(N) rebuild per update and the single-threaded query.

## 8. Next steps (cheap experiments before deciding)

1. Benchmark in `scratch/`: dump the 4.04M paths from the angrysearch DB and compare (a) a parallel `memmem`
   scan over one buffer, (b) FTS5 trigram `detail=none`, (c) plocate, for size and latency on short, medium
   and regex queries.
2. Build File Minnow with `--no-default-features` in `scratch/` and run its `search --live` against `$HOME`
   only (an inotify budget test).
3. Test `name_to_handle_at` on `/mnt/windows` to see if fanotify file handles work on the NTFS mount
   (handoff §12).
4. Read kerything's and everythingx's source (not done here): kerything for the bi/trigram structure,
   everythingx for its fanotify handling.

## 9. Gaps in this research

- Not retrieved: Everything's on-disk format and IPC structs (SDK zip), Everything 1.5 content/property
  indexing details, plocate's `db.h`, FSearch's chunked-array sizing and parallel threshold, kerything's
  licence and freshness, everythingx's internals, licences for frizbee/skim/nucleo/ugrep/rga.
- Recoll field list, Baloo storage and LocalSearch internals are mostly **[M]** (the Arch wiki was behind a bot
  wall and the KDE/GNOME pages were thin).
- All performance numbers are authors' claims except angrysearch and plocate (handoff, **[V]**).

## Appendix: sources

- Everything: `https://voidtools.com/faq/`, `/support/everything/indexes/`, `/folder_indexing/`,
  `/search_syntax/`, `/search_modifiers/`, `/search_functions/`, `/command_line_interface/`, `/http/`,
  `/etp/`, `/sdk/`, `https://www.voidtools.com/support/everything/sdk/ipc/`; IPC v3 from forum search snippets.
- FSearch: `https://github.com/cboxdoerfer/fsearch` (`src/fsearch_database_entry.c`, `fsearch_database_index_store.c`,
  `fsearch_database_file.c`, `fsearch_query_lexer.c`, `fsearch_query_parser.c`, `fsearch_query_node.c`,
  `fsearch_folder_monitor_fanotify.c`, `meson.build`, `src/fsearch.c`); wiki `Search-syntax.md`.
- File Minnow: `https://github.com/Puddings22/File-Minnow-Linux` (`Cargo.toml`, `src/table.rs`, `index.rs`,
  `store.rs`, `watch.rs`, `runtime.rs`, `service.rs`, `query.rs`, `client.rs`, `docs/performance.md`).
- Quarry: `https://github.com/fsiuhgshiqoih32/quarry` (`Cargo.toml`, `src/index.rs`, `scan.rs`, `config.rs`,
  `watch.rs`, `engine.rs`, `query.rs`, `search.rs`, `cli.rs`, `serve.rs`, `store.rs`).
- Other clones: `https://github.com/Reikooters/kerything`, `https://github.com/AlanKK/everythingx`,
  `https://github.com/ozeidan/gosearch`, `https://github.com/navid-m/findit`,
  `https://github.com/GalaStore/fuin/issues/36`, `https://github.com/codeprentice-org/change-journal`,
  `https://github.com/jhspetersson/fselect`.
- Engines: `https://sqlite.org/fts5.html`, `https://plocate.sesse.net/`, `https://man.archlinux.org/man/plocate.1`,
  `plocate-build.8`, `updatedb.8`.
- Finders: `https://github.com/junegunn/fzf` (ADVANCED.md, CHANGELOG), `https://github.com/alexpasmantier/television`
  (CHANGELOG, Cargo.toml, docs), `https://github.com/skim-rs/skim`, `https://github.com/helix-editor/nucleo`,
  `https://github.com/saghen/frizbee`, `https://github.com/natecraddock/zf`, `https://github.com/Genivia/ugrep-indexer`.
- Content: `https://www.recoll.org/pages/features.html`, `https://gnome.pages.gitlab.gnome.org/localsearch/overview.html`,
  `https://invent.kde.org/frameworks/baloo`, `https://community.kde.org/Baloo`, `https://github.com/phiresky/ripgrep-all`,
  `https://github.com/quickwit-oss/tantivy`.
