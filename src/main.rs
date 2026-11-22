use amalgam_search::{
    config, index,
    query::{self, SearchRequest, Sort},
    service::{self, Request, Runtime},
    store,
};
use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use std::{io::Write, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "Fast native Linux filename search")]
struct Args {
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}
#[derive(Subcommand)]
enum Command {
    /// Scan selected folders and atomically save an index
    Index {
        #[arg(long, required = true)]
        root: Vec<PathBuf>,
    },
    /// Search the saved index, or a running daemon with --live
    Search {
        #[arg(default_value = "")]
        query: String,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Result order (default: relevance with --mode fuzzy or both,
        /// otherwise name)
        #[arg(long, value_enum)]
        sort: Option<Sort>,
        #[arg(long)]
        descending: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, conflicts_with = "json")]
        null: bool,
        /// Write an Everything file list (EFU) of all matches
        #[arg(long, conflicts_with_all = ["json", "null"])]
        efu: bool,
        #[arg(long)]
        live: bool,
        /// How plain words match: exact (Everything-style), fuzzy (as
        /// `fuzzy:word`) or both (exact matches first); quoted text and
        /// filters such as ext: stay exact
        #[arg(long, value_enum, default_value_t = query::Mode::Exact)]
        mode: query::Mode,
        /// The same as --mode fuzzy
        #[arg(long, conflicts_with = "mode")]
        fuzzy: bool,
        /// Under relevance order, do not favour recently changed or opened files
        #[arg(long)]
        no_recent: bool,
        /// Most threads to search with (default: all cores but one); not
        /// passed on to a daemon with --live
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=1024))]
        threads: Option<u64>,
    },
    /// Maintain a live index and serve a local Unix socket (runs in the
    /// foreground; SIGTERM, SIGINT or SIGHUP stop it cleanly)
    Daemon {
        #[arg(long)]
        root: Vec<PathBuf>,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
        rescan_seconds: Option<u64>,
        /// Stop (saving first) after this many seconds with no requests;
        /// a connected window keeps it running
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
        exit_when_idle: Option<u64>,
    },
    /// Show saved-index or daemon status
    Status {
        #[arg(long)]
        live: bool,
    },
    /// Ask the daemon to reconcile all folders
    Rescan,
    /// Pause background indexing (search remains available)
    Pause,
    /// Resume indexing and reconcile changes
    Resume,
    /// Stop the background index service
    Stop,
    /// Read preferences or apply a validated JSON preferences file
    Config {
        #[arg(long)]
        import: Option<PathBuf>,
        #[arg(long)]
        live: bool,
    },
    /// Open the desktop window (what the application launcher runs)
    Gui {
        #[arg(long)]
        root: Vec<PathBuf>,
        #[arg(long)]
        hidden: bool,
        #[arg(long)]
        search: Option<String>,
    },
    /// Search in the terminal (default command): type to search, Enter
    /// opens; ^F switches Exact/Fuzzy/Both, ^R "Recent first", F1 help
    Tui,
    /// Show the existing window, or start it
    Show {
        query: Option<String>,
        /// Search inside this folder (a file manager's "Search here")
        #[arg(long = "in", value_name = "FOLDER")]
        folder: Option<std::path::PathBuf>,
    },
    /// Toggle the existing window, or start it
    Toggle,
    /// Quit the desktop app (leaves a separately started daemon running)
    Quit,
    /// Report desktop integration state
    WindowStatus,
    /// Print where this data directory's index, settings and sockets are
    Paths,
    /// Answer GNOME Shell and KRunner searches over D-Bus (started by D-Bus)
    SearchProvider,
    /// Show what changed in the indexed folders, newest first
    Changes {
        /// How far back: minutes, hours, days or weeks (30m, 12h, 7d, 2w)
        #[arg(long, default_value = "1d")]
        since: String,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
}
/// Exit codes as fzf and grep use them: 0 found something, 1 found nothing,
/// 2 failed. (An interrupted search ends with 130, the shell's code for Ctrl+C.)
const NO_MATCH: i32 = 1;
const FAILED: u8 = 2;

fn main() -> std::process::ExitCode {
    // glibc gives each new thread its own malloc pool ("arena", up to 8 per
    // core) and keeps memory freed there for that pool. The daemon's many
    // short-lived search and scan threads left ~100 MB freed but kept this
    // way (measured: 101 MB idle after start-up with the default, 4 MB with
    // two). Two pools shared by every thread reuse it instead. Set before
    // any thread starts.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only sets an allocator option; no thread exists yet.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e:#}");
            std::process::ExitCode::from(FAILED)
        }
    }
}

fn run() -> Result<()> {
    let args = Args::parse();
    let custom_dir = args.data_dir.clone();
    if custom_dir.is_none()
        && let Err(e) = store::migrate_old_name(&store::cache_home(), &config::config_home())
    {
        eprintln!("Could not copy the index and settings from the previous name: {e:#}");
    }
    let dir = store::prepare(&args.data_dir.unwrap_or_else(store::default_dir))?;
    // Plain `ams` is the terminal interface; the window is `ams gui`, which
    // the launcher entry, autostart and file-manager menus run.
    match args.command.unwrap_or(Command::Tui) {
        Command::Index { root } => {
            let (preferences, settings) = config::open_for_roots(&root, &dir)?;
            let _lock = store::writer_lock(&dir)?;
            let settings = preferences.save(settings.revision, settings)?;
            let generation = match store::load(&dir) {
                Ok(s) => s.generation + 1,
                Err(e) => {
                    eprintln!("Preserving unreadable index before rebuild: {e}");
                    store::quarantine(&dir)?;
                    1
                }
            };
            let s =
                index::scan_config(&settings.index, &dir, generation, None, &|| false, &|_| {})?
                    .expect("uncancellable scan");
            store::save(&dir, &s)?;
            println!(
                "Indexed {} entries, {} traversal errors. Saved to {}",
                s.entries.len(),
                s.error_count,
                dir.display()
            );
            for e in s.errors {
                eprintln!("{e}");
            }
        }
        Command::Search {
            query,
            limit,
            offset,
            sort,
            descending,
            json,
            null,
            efu,
            live,
            mode,
            fuzzy,
            no_recent,
            threads,
        } => {
            if let Some(threads) = threads {
                query::set_threads(threads as usize);
            }
            let mode = if fuzzy { query::Mode::Fuzzy } else { mode };
            // Fuzzy matches are only useful best first.
            let sort = sort.unwrap_or(if mode == query::Mode::Exact {
                Sort::Name
            } else {
                Sort::Relevance
            });
            let mut req = SearchRequest {
                query,
                limit,
                offset,
                sort,
                descending,
                // JSON readers get each result's score, ranges and MIME type.
                details: json,
                mode,
                recent: !no_recent,
                ..Default::default()
            };
            if efu {
                // Every match, page by page.
                let saved = if live { None } else { Some(store::load(&dir)?) };
                let stdout = std::io::stdout();
                let mut out = std::io::BufWriter::new(stdout.lock());
                amalgam_search::efu::write_header(&mut out)?;
                req.limit = 10_000;
                req.offset = 0;
                loop {
                    let page = match &saved {
                        Some(s) => query::search(s, &req, None)?,
                        None => {
                            let r = service::request(&dir, &Request::Search(req.clone()))?;
                            if let Some(e) = r.error {
                                bail!(e);
                            }
                            r.search
                                .ok_or_else(|| anyhow::anyhow!("Missing response"))?
                        }
                    };
                    for e in &page.entries {
                        writeln!(out, "{}", amalgam_search::efu::line(e))?;
                    }
                    req.offset += page.entries.len();
                    if page.entries.is_empty() || req.offset >= page.total {
                        break;
                    }
                }
                out.flush()?;
                if req.offset == 0 {
                    std::process::exit(NO_MATCH);
                }
                return Ok(());
            }
            let response = if live {
                let r = service::request(&dir, &Request::Search(req))?;
                if let Some(e) = r.error {
                    bail!(e);
                }
                r.search
                    .ok_or_else(|| anyhow::anyhow!("Missing response"))?
            } else {
                let s = store::load(&dir)?;
                if s.generation == 0 {
                    bail!("No index yet. Run: ams index --root /your/folder");
                }
                query::search(&s, &req, None)?
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&response)?);
            } else {
                let stdout = std::io::stdout();
                let mut out = stdout.lock();
                for e in &response.entries {
                    out.write_all(&e.path)?;
                    out.write_all(if null { b"\0" } else { b"\n" })?;
                }
                eprintln!(
                    "{} matches · {:.2} ms · generation {}{}",
                    response.total,
                    response.elapsed_ms,
                    response.generation,
                    if live {
                        ""
                    } else {
                        " · saved snapshot (use --live for daemon)"
                    }
                );
            }
            if response.total == 0 {
                std::io::stdout().flush()?;
                std::process::exit(NO_MATCH);
            }
        }
        Command::Daemon {
            root,
            rescan_seconds,
            exit_when_idle,
        } => {
            // Before the runtime starts its threads, so they inherit the
            // blocked signals and one thread alone receives them.
            let signals = amalgam_search::signals::block();
            let (preferences, mut settings) = config::open_for_roots(&root, &dir)?;
            if let Some(seconds) = rescan_seconds {
                for root in &mut settings.index.roots {
                    root.schedule = config::Schedule::Interval { seconds };
                }
            }
            let runtime = Runtime::configured(settings, dir.clone(), preferences)?;
            let handle = runtime.handle.clone();
            // A stop signal is an `ams stop`: the runtime saves pending
            // updates and the socket is removed before exiting.
            signals.on_signal(move || handle.shutdown());
            service::serve(
                &runtime,
                &dir,
                exit_when_idle.map(std::time::Duration::from_secs),
            )?;
        }
        Command::Status { live } => {
            if live {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &service::request(&dir, &Request::Status)?.status
                    )?
                );
            } else {
                let s = store::load(&dir)?;
                println!(
                    "{} entries · generation {} · scanned {} · {} traversal errors",
                    s.len(),
                    s.generation,
                    s.scanned_at,
                    s.error_count
                );
                for root in index::root_paths(&s.roots) {
                    println!("{}", root.display());
                }
            }
        }
        Command::Rescan => {
            let r = service::request(&dir, &Request::Rescan)?;
            if let Some(e) = r.error {
                bail!(e);
            }
            println!("Rescan requested");
        }
        command @ (Command::Pause | Command::Resume | Command::Stop) => {
            let request = match command {
                Command::Pause => Request::Pause { paused: true },
                Command::Resume => Request::Pause { paused: false },
                _ => Request::Shutdown,
            };
            let response = service::request(&dir, &request)?;
            if let Some(error) = response.error {
                bail!(error);
            }
            println!("Command accepted");
        }
        Command::Config { import, live } => {
            if live {
                let request = if let Some(path) = import {
                    Request::SetSettings {
                        settings: Box::new(serde_json::from_slice(&std::fs::read(path)?)?),
                    }
                } else {
                    Request::Settings
                };
                let response = service::request(&dir, &request)?;
                if let Some(error) = response.error {
                    bail!(error);
                }
                println!("{}", serde_json::to_string_pretty(&response.settings)?);
            } else {
                let preferences = config::ConfigStore::for_data_dir(&dir);
                let settings = if let Some(path) = import {
                    let _lock = store::writer_lock(&dir)?;
                    let settings: config::Settings = serde_json::from_slice(&std::fs::read(path)?)?;
                    preferences.save(settings.revision, settings)?
                } else {
                    preferences.load()?
                };
                println!("{}", serde_json::to_string_pretty(&settings)?);
            }
        }
        Command::Show { query, folder } => {
            // A quoted folder path with a trailing slash matches everything inside it.
            let query = match folder {
                Some(folder) => {
                    let folder = folder.canonicalize().unwrap_or(folder);
                    let mut text = folder.to_string_lossy().into_owned();
                    if !text.ends_with('/') {
                        text.push('/');
                    }
                    let scoped = format!("\"{}\"", text.replace('"', ""));
                    // A trailing space, so what the user types next is a new term.
                    Some(match query {
                        Some(q) if !q.trim().is_empty() => format!("{scoped} {q}"),
                        _ => format!("{scoped} "),
                    })
                }
                None => query,
            };
            #[cfg(feature = "gui")]
            amalgam_search::ui::run_with_options(
                Vec::new(),
                dir,
                amalgam_search::ui::LaunchOptions {
                    query,
                    ..Default::default()
                },
            )?;
            #[cfg(not(feature = "gui"))]
            {
                let _ = query;
                bail!("Built without GUI support");
            }
        }
        Command::Toggle => {
            #[cfg(feature = "gui")]
            amalgam_search::ui::run_with_options(
                Vec::new(),
                dir,
                amalgam_search::ui::LaunchOptions {
                    toggle: true,
                    ..Default::default()
                },
            )?;
            #[cfg(not(feature = "gui"))]
            bail!("Built without GUI support");
        }
        Command::Changes { since, limit, json } => {
            let digits = since.trim_end_matches(|c: char| c.is_ascii_alphabetic());
            let amount: i64 = digits.parse().map_err(|_| {
                anyhow::anyhow!("Use --since with a number and m, h, d or w (such as 7d)")
            })?;
            let unit = match &since[digits.len()..] {
                "m" | "min" => 60,
                "h" => 3600,
                "" | "d" => 86_400,
                "w" => 7 * 86_400,
                other => bail!("Unknown unit {other}: use m, h, d or w"),
            };
            let from = index::now() as i64 - amount.saturating_mul(unit);
            let changes: Vec<_> = amalgam_search::journal::Journal::new(&dir)
                .read(from)
                .into_iter()
                .take(limit)
                .collect();
            let mut out = std::io::stdout().lock();
            if json {
                serde_json::to_writer_pretty(&mut out, &changes)?;
                writeln!(out)?;
            } else {
                use chrono::TimeZone;
                for c in changes {
                    let time = chrono::Local
                        .timestamp_opt(c.time, 0)
                        .earliest()
                        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_default();
                    match &c.to {
                        Some(to) => writeln!(
                            out,
                            "{time}  {:<8} {} → {}",
                            c.label(),
                            c.path.display(),
                            to.display()
                        )?,
                        None => {
                            writeln!(out, "{time}  {:<8} {}", c.action.label(), c.path.display())?
                        }
                    }
                }
            }
        }
        Command::SearchProvider => {
            #[cfg(feature = "gui")]
            amalgam_search::search_provider::serve(&dir, custom_dir)?;
            #[cfg(not(feature = "gui"))]
            {
                let _ = custom_dir;
                bail!("Built without GUI support");
            }
        }
        Command::Paths => {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "data_dir": dir,
                    "index": dir.join("index.bin"),
                    "settings": config::ConfigStore::for_data_dir(&dir).path,
                    "search_socket": store::socket_path(&dir, "search.sock"),
                    "ui_socket": store::socket_path(&dir, "ui.sock"),
                }))?
            );
        }
        command @ (Command::Quit | Command::WindowStatus) => {
            #[cfg(feature = "gui")]
            {
                let action = if matches!(command, Command::Quit) {
                    amalgam_search::desktop::WindowAction::Quit
                } else {
                    amalgam_search::desktop::WindowAction::Status
                };
                let state = amalgam_search::desktop::send_window(&dir, &action)?;
                println!("{}", serde_json::to_string_pretty(&state)?);
            }
            #[cfg(not(feature = "gui"))]
            {
                let _ = command;
                bail!("Built without GUI support");
            }
        }
        Command::Tui => {
            #[cfg(feature = "tui")]
            amalgam_search::tui::run(&dir)?;
            #[cfg(not(feature = "tui"))]
            bail!("Built without the terminal interface; rebuild with the tui feature");
        }
        Command::Gui {
            root,
            hidden,
            search,
        } => {
            #[cfg(feature = "gui")]
            {
                amalgam_search::ui::run_with_options(
                    root,
                    dir,
                    amalgam_search::ui::LaunchOptions {
                        query: search,
                        hidden,
                        ..Default::default()
                    },
                )?;
            }
            #[cfg(not(feature = "gui"))]
            {
                let _ = (root, hidden, search);
                bail!("Built without GUI support; rebuild with default features");
            }
        }
    }
    Ok(())
}
