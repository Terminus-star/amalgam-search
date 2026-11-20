# Amalgam Search

Instant file and folder search for Linux, in the spirit of
[Everything](https://www.voidtools.com/) on Windows: one live index of your file names,
answered in milliseconds, shared by a desktop window, a command line (`ams`) and your
desktop's own search (KRunner, GNOME Activities).

The goal is one engine with two equal front ends: the GTK window and a terminal UI with
the same features, both offering exact Everything-style search and fuzzy search.

## Status

Version 0.9.0. What works today:

- **Live index.** Folders are indexed once and kept current with inotify; at start-up
  only folders that changed are read again.
- **Everything-style syntax.** Space (AND), `|` (OR), `!` (NOT), `< >` grouping,
  wildcards, `ext:`, `size:`, `dm:` / `dc:`, `path:`, `parent:`, `child:`, `dupe:`,
  `empty:`, `regex:`, `content:` and type filters such as `pic:` and `doc:`.
- **GTK window.** Sortable columns, highlighting, preview and thumbnails, bookmarks and
  history, file actions with Undo, a global shortcut and a tray icon.
- **Command line.** `ams search`, `index`, `daemon`, `status`, `changes` and more, with
  JSON, NUL-separated and Everything file list (`.efu`) output.
- **Desktop integration.** KRunner and GNOME search providers, and "Search Here" in the
  folder menus of Dolphin, Nemo, Nautilus, Caja and Thunar.

Planned, not built yet:

- **Fuzzy search** in the engine, opt-in next to exact search, on file names first, with
  ranking by name match, folder depth, noise folders and recency.
- **Parallel search** that scales with the machine's threads, with cancellation of stale
  searches.
- **A terminal UI** with the same search and actions as the window, sharing one app
  core with it.

The design work behind these is in [docs/](docs/): the comparison of existing search
tools, the coding standards and the fuzzy-search prototype's measurements.

## Measured here

On a 16-core Ryzen AI Max+ 395, release build:

| | |
|---|---|
| Entries in the index | 3,901,423 (home folder plus a Windows partition) |
| Index file on disk | 295 MB |
| `ams search --live`, 2 million entries | 27–45 ms per query |
| Window with a 2-million-entry index | about 380 MB of memory |
| Fuzzy prototype, file names, 4 million paths | 8–33 ms on 32 threads |

See [docs/performance.md](docs/performance.md) for a fuller breakdown measured on
another machine, and how to run the benchmarks yourself.

## Build and run

Install Rust and the GTK 3 development files:

| Distribution | Command |
|---|---|
| Arch, CachyOS, Manjaro | `sudo pacman -S --needed base-devel rust gtk3` |
| Debian, Ubuntu, Linux Mint | `sudo apt install build-essential pkg-config libgtk-3-dev` |
| Fedora | `sudo dnf install gcc pkg-config gtk3-devel` |
| openSUSE | `sudo zypper install gcc pkg-config gtk3-devel` |

```bash
git clone git@github.com:Terminus-star/amalgam-search.git
cd amalgam-search
cargo build --release --locked
./target/release/ams gui --root "$HOME"
```

The indexed folders are saved, so later starts need only `ams gui`. Without GTK,
`cargo build --release --locked --no-default-features` builds the command line and
daemon only.

`scripts/package.py` builds a `.deb` and a portable `.tar.gz`; see
[docs/install.md](docs/install.md) for installing per user, desktop integration,
autostart and the background service. There are no published releases yet.

## Use

```bash
ams search 'ext:pdf invoice'           # from the saved index
ams search 'dm:thisweek pic:' --live   # from the running window or daemon
ams show --in ~/Projects               # open the window scoped to a folder
ams changes --since 7d                 # what changed in the indexed folders
```

The full syntax, keyboard shortcuts and options are in the
[user manual](docs/manual.md).

## Development

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --locked --no-default-features --target-dir target/headless
```

The desktop integration tests run on a private X server and D-Bus session; see
[CONTRIBUTING.md](CONTRIBUTING.md). Code style and runtime rules are in
[docs/coding-standards.md](docs/coding-standards.md).

## Licence

Licensed under either of [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your
option.

Amalgam Search is not affiliated with or endorsed by voidtools. "Everything" is the name
of voidtools' Windows search tool and is mentioned only to describe what this is similar to.
