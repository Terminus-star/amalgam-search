//! fuzzy-proto: how expensive is fuzzy matching over File Minnow's whole index?
//!
//! Reads an Everything file list (EFU) on stdin, as printed by
//!     file-minnow search --efu ''
//! keeps only the paths, laid out like File Minnow's table (one shared byte
//! buffer plus offsets), then times three strategies for each query, once
//! against file names and once against full paths:
//!   A  brute      nucleo scores every row, on one thread
//!   B  prefilter  a cheap "the letters appear in order" check first, so nucleo
//!                 only scores the rows that survive it
//!   C  parallel   B split across all CPU cores (std::thread::scope)
//! B and C are checked against A: they must return exactly the same top hits.
//!
//! A last section compares plain full-path scores with ranked ones, where
//! nucleo's score is adjusted by four signals (see the RANK_ constants), and
//! reports where an expected file lands in each list.
//!
//! Usage: file-minnow search --efu '' 2>/dev/null | fuzzy-proto [query ...]
//!        file-minnow search --efu '' 2>/dev/null | fuzzy-proto --sweep
//! --sweep only times strategy C at a range of thread counts.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io::{self, Read};
use std::ops::Range;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

/// How many best hits each search keeps, like one page of results.
const TOP_K: usize = 100;

/// Queries used when none are given on the command line.
const DEFAULT_QUERIES: &[&str] = &[
    "fmfzf",     // scattered letters of "fm-fzf"
    "srmain",    // spans folder and file name: src/main.rs
    "handoff",   // an ordinary word
    "dcy",       // very short: matches a lot
    "invoice",   // a word that may not exist
    "readme md", // two atoms, both must match
    "zqxj",      // rare letters: almost nothing survives the prefilter
    "fshere",    // scattered letters of "fsearch-here"
    "lnotes",    // scattered letters of "learning-notes.md"
];

// Ranking signals, added to nucleo's score (which is roughly 80-230 here).
/// Added when the query also matches within the file name (the zf idea).
const RANK_NAME_BONUS: i64 = 40;
/// Subtracted per '/' in the path, so shallow paths beat deep ones.
const RANK_DEPTH_PENALTY: i64 = 3;
/// Subtracted once if the path runs through one of NOISE_FOLDERS.
const RANK_NOISE_PENALTY: i64 = 60;
/// Added for a file modified just now, falling linearly to 0 at RANK_RECENT_DAYS.
const RANK_RECENT_BONUS: i64 = 30;
const RANK_RECENT_DAYS: i64 = 30;

/// Folders whose contents are rarely what someone is looking for.
const NOISE_FOLDERS: &[&[u8]] = &[
    b"/node_modules/",
    b"/.cache/",
    b"/.git/",
    b"/AppData/",
    b"/Extensions/",
];

/// For the ranking check: a query, and a piece of the path we hope ranks first.
const EXPECTED: &[(&str, &str)] = &[
    ("fmfzf", "/scripts/fm-fzf"),
    ("srmain", "/src/main.rs"),
    ("handoff", "handoff.md"),
    ("fshere", "/fsearch-here"),
    ("lnotes", "/learning-notes.md"),
];

/// All paths in one buffer, like File Minnow's table. Row i is
/// bytes[starts[i]..starts[i + 1]], and its file name begins at name_at[i].
/// mtime[i] is its Date Modified in Unix seconds.
struct Paths {
    bytes: Vec<u8>,
    starts: Vec<u32>,
    name_at: Vec<u32>,
    mtime: Vec<u32>,
}

impl Paths {
    fn len(&self) -> usize {
        self.name_at.len()
    }

    fn row(&self, i: usize, name_only: bool) -> &[u8] {
        let start = if name_only {
            self.name_at[i]
        } else {
            self.starts[i]
        } as usize;
        &self.bytes[start..self.starts[i + 1] as usize]
    }
}

/// Parse the first column of an EFU file (CSV): a double-quoted path in which
/// a literal quote is written as "". The header line is skipped.
fn parse_efu(input: &[u8]) -> Paths {
    let mut paths = Paths {
        bytes: Vec::with_capacity(input.len() * 3 / 4),
        starts: vec![0],
        name_at: Vec::new(),
        mtime: Vec::new(),
    };
    let mut i = next_line(input, 0);
    while i < input.len() {
        if input[i] != b'"' {
            // Not a quoted path (an empty or malformed line): skip it.
            i = next_line(input, i);
            continue;
        }
        i += 1;
        let mut name_start = paths.bytes.len();
        while i < input.len() {
            let b = input[i];
            if b == b'"' {
                if input.get(i + 1) == Some(&b'"') {
                    paths.bytes.push(b'"');
                    i += 2;
                    continue;
                }
                i += 1; // the closing quote
                break;
            }
            paths.bytes.push(b);
            if b == b'/' {
                name_start = paths.bytes.len();
            }
            i += 1;
        }
        assert!(paths.bytes.len() < u32::MAX as usize, "paths exceed 4 GiB");
        paths.name_at.push(name_start as u32);
        paths.starts.push(paths.bytes.len() as u32);
        paths.mtime.push(parse_mtime(input, i));
        i = next_line(input, i);
    }
    paths
}

/// Date Modified from the rest of an EFU line (",size,filetime,..."), in Unix
/// seconds. EFU dates are Windows FILETIMEs: 100 ns steps since 1601-01-01,
/// which is 11,644,473,600 seconds before the Unix epoch. 0 if unreadable.
fn parse_mtime(input: &[u8], i: usize) -> u32 {
    let line = &input[i..next_line(input, i)];
    let field = line.split(|&b| b == b',').nth(2).unwrap_or(b"");
    let filetime: u64 = std::str::from_utf8(field)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    (filetime / 10_000_000)
        .saturating_sub(11_644_473_600)
        .min(u32::MAX as u64) as u32
}

/// Index just past the next newline at or after `i`.
fn next_line(input: &[u8], i: usize) -> usize {
    match input[i..].iter().position(|&b| b == b'\n') {
        Some(n) => i + n + 1,
        None => input.len(),
    }
}

/// The lowercase ASCII words a row must contain, letter by letter in order,
/// for nucleo to have any chance of matching it. Words using fzf operators
/// (! ^ ' $) or non-ASCII characters are left to nucleo alone.
fn prefilter_words(query: &str) -> Vec<Vec<u8>> {
    query
        .split_whitespace()
        .filter(|w| w.is_ascii() && !w.starts_with(['!', '^', '\'']) && !w.ends_with('$'))
        .map(|w| w.to_ascii_lowercase().into_bytes())
        .collect()
}

/// True if every letter of `word` appears in `hay` in order, ignoring ASCII
/// case. A non-ASCII byte means nucleo's Unicode folding (é matches e) might
/// still match, so the row is passed through rather than wrongly dropped.
fn in_order(hay: &[u8], word: &[u8]) -> bool {
    let mut want = word.iter();
    let Some(mut next) = want.next() else {
        return true;
    };
    for &b in hay {
        if b >= 0x80 {
            return true;
        }
        if b.to_ascii_lowercase() == *next {
            match want.next() {
                Some(n) => next = n,
                None => return true,
            }
        }
    }
    false
}

/// One hit: its score (signed, since ranking penalties can go below zero),
/// then the earlier row wins ties.
type Hit = (i64, Reverse<usize>);

/// The best TOP_K hits, kept in a min-heap so the worst one is cheap to drop.
type TopK = BinaryHeap<Reverse<Hit>>;

struct Job<'a> {
    paths: &'a Paths,
    pattern: &'a Pattern,
    words: &'a [Vec<u8>],
    config: &'a Config,
    name_only: bool,
    /// Adjust full-path scores with the RANK_ signals (needs name_only = false).
    rank: bool,
    /// The current time in Unix seconds, for the recency bonus.
    now: u32,
}

/// Score `rows` and return the top hits plus how many rows reached nucleo.
fn search(job: &Job, rows: Range<usize>, prefilter: bool) -> (TopK, usize) {
    let mut matcher = Matcher::new(job.config.clone());
    let mut buf = Vec::new();
    let mut top = TopK::new();
    let mut scored = 0;
    for i in rows {
        let hay = job.paths.row(i, job.name_only);
        if prefilter && !job.words.iter().all(|w| in_order(hay, w)) {
            continue;
        }
        scored += 1;
        let text: Cow<str> = String::from_utf8_lossy(hay);
        let Some(score) = job
            .pattern
            .score(Utf32Str::new(&text, &mut buf), &mut matcher)
        else {
            continue;
        };
        let score = if job.rank {
            score as i64 + rank_adjustment(job, i, hay, &mut matcher, &mut buf)
        } else {
            score as i64
        };
        top.push(Reverse((score, Reverse(i))));
        if top.len() > TOP_K {
            top.pop();
        }
    }
    (top, scored)
}

/// The four ranking signals for row `i`, whose full path `path` already matched.
fn rank_adjustment(
    job: &Job,
    i: usize,
    path: &[u8],
    matcher: &mut Matcher,
    buf: &mut Vec<char>,
) -> i64 {
    let mut adjust = 0;

    // Name first: a second nucleo call, on the file name alone.
    let name = String::from_utf8_lossy(job.paths.row(i, true));
    if job
        .pattern
        .score(Utf32Str::new(&name, buf), matcher)
        .is_some()
    {
        adjust += RANK_NAME_BONUS;
    }

    // Depth: count the folder levels.
    let depth = path.iter().filter(|&&b| b == b'/').count() as i64;
    adjust -= RANK_DEPTH_PENALTY * depth;

    // Noise folders: a plain substring search (slow but simple for a prototype).
    let noisy = NOISE_FOLDERS
        .iter()
        .any(|folder| path.windows(folder.len()).any(|w| w == *folder));
    if noisy {
        adjust -= RANK_NOISE_PENALTY;
    }

    // Recency: full bonus now, falling linearly to 0 after RANK_RECENT_DAYS.
    let age_days = (job.now as i64 - job.paths.mtime[i] as i64).max(0) / 86_400;
    adjust += (RANK_RECENT_BONUS * (RANK_RECENT_DAYS - age_days)).max(0) / RANK_RECENT_DAYS;

    adjust
}

/// Logical CPUs this process may use (respects affinity), or 4 if unknown.
fn all_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

/// Strategy C: split the rows into one slice per thread, then merge the heaps.
fn search_parallel(job: &Job, threads: usize) -> (TopK, usize) {
    let chunk = job.paths.len().div_ceil(threads);
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let rows = (t * chunk).min(job.paths.len())..((t + 1) * chunk).min(job.paths.len());
                s.spawn(move || search(job, rows, true))
            })
            .collect();
        let mut top = TopK::new();
        let mut scored = 0;
        for handle in handles {
            let (part, n) = handle.join().expect("search thread panicked");
            scored += n;
            for hit in part {
                top.push(hit);
                if top.len() > TOP_K {
                    top.pop();
                }
            }
        }
        (top, scored)
    })
}

/// Hits from best to worst.
fn ranked(top: &TopK) -> Vec<Hit> {
    let mut hits: Vec<Hit> = top.iter().map(|Reverse(h)| *h).collect();
    hits.sort_unstable_by(|a, b| b.cmp(a));
    hits
}

fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let out = f();
    (out, start.elapsed())
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1000.0)
}

/// A field from /proc/self/status (VmRSS, VmHWM), in MiB.
fn proc_mib(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find(|l| l.starts_with(field))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|kb| kb.parse::<u64>().ok())
        .map_or(0, |kb| kb / 1024)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let sweep = args.first().is_some_and(|a| a == "--sweep");
    let queries: Vec<String> = if args.is_empty() || sweep {
        DEFAULT_QUERIES.iter().map(|q| q.to_string()).collect()
    } else {
        args
    };

    let (paths, load) = timed(|| {
        let mut input = Vec::new();
        io::stdin()
            .lock()
            .read_to_end(&mut input)
            .expect("reading stdin");
        parse_efu(&input)
    });
    let mib = |bytes: usize| bytes / (1024 * 1024);
    let offsets = (paths.starts.len() + paths.name_at.len()) * size_of::<u32>();
    println!(
        "loaded {} paths in {:.1} s: path bytes {} MiB + offsets {} MiB; RSS now {} MiB",
        paths.len(),
        load.as_secs_f64(),
        mib(paths.bytes.len()),
        mib(offsets),
        proc_mib("VmRSS:"),
    );
    println!("threads for C: {}", all_threads());
    if sweep {
        thread_sweep(&paths);
        return;
    }

    let targets = [
        ("file name", true, Config::DEFAULT),
        ("full path", false, Config::DEFAULT.match_paths()),
    ];
    for (label, name_only, config) in targets {
        println!("\n== fuzzy against the {label} ==");
        println!(
            "{:<11} {:>11} {:>11} {:>11} {:>10} {:>8}  same top {TOP_K}?",
            "query", "A brute", "B prefilt", "C parallel", "scored B", "hits"
        );
        let mut tops = Vec::new();
        for query in &queries {
            let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
            let words = prefilter_words(query);
            let job = Job {
                paths: &paths,
                pattern: &pattern,
                words: &words,
                config: &config,
                name_only,
                rank: false,
                now: 0,
            };
            let ((a, _), ta) = timed(|| search(&job, 0..paths.len(), false));
            let ((b, scored_b), tb) = timed(|| search(&job, 0..paths.len(), true));
            let ((c, _), tc) = timed(|| search_parallel(&job, all_threads()));
            let (ra, rb, rc) = (ranked(&a), ranked(&b), ranked(&c));
            let same = if ra == rb && ra == rc { "yes" } else { "NO" };
            println!(
                "{:<11} {:>11} {:>11} {:>11} {:>10} {:>8}  {same}",
                query,
                ms(ta),
                ms(tb),
                ms(tc),
                scored_b,
                ra.len()
            );
            tops.push((query, ra));
        }
        println!("-- best 3 per query --");
        for (query, hits) in tops {
            for (score, Reverse(i)) in hits.iter().take(3) {
                let path = String::from_utf8_lossy(paths.row(*i, false));
                println!("{query:<11} {score:>5}  {path}");
            }
        }
    }
    rank_report(&paths);
    println!(
        "\npeak RSS {} MiB (includes the raw EFU text held while loading)",
        proc_mib("VmHWM:")
    );
}

/// Full-path search with and without the RANK_ signals: the time each takes,
/// and the position of the first path containing the expected piece.
fn rank_report(paths: &Paths) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as u32);
    let config = Config::DEFAULT.match_paths();
    println!("\n== ranking: plain full-path score vs ranked (name, depth, noise, recency) ==");
    println!(
        "{:<9} {:<20} {:>10} {:>10} {:>8} {:>8}",
        "query", "expected", "plain", "ranked", "rank p", "rank r"
    );
    let mut best = Vec::new();
    for (query, expected) in EXPECTED {
        let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
        let words = prefilter_words(query);
        let mut job = Job {
            paths,
            pattern: &pattern,
            words: &words,
            config: &config,
            name_only: false,
            rank: false,
            now,
        };
        let ((plain, _), tp) = timed(|| search_parallel(&job, all_threads()));
        job.rank = true;
        let ((ranked_top, _), tr) = timed(|| search_parallel(&job, all_threads()));
        let position = |top: &TopK| {
            ranked(top)
                .iter()
                .position(|(_, Reverse(i))| {
                    let path = paths.row(*i, false);
                    path.windows(expected.len())
                        .any(|w| w == expected.as_bytes())
                })
                .map_or(format!(">{TOP_K}"), |p| (p + 1).to_string())
        };
        println!(
            "{:<9} {:<20} {:>10} {:>10} {:>8} {:>8}",
            query,
            expected,
            ms(tp),
            ms(tr),
            position(&plain),
            position(&ranked_top)
        );
        best.push((query, ranked(&ranked_top)));
    }
    println!("-- best 5 per query, ranked --");
    for (query, hits) in best {
        for (score, Reverse(i)) in hits.iter().take(5) {
            let path = String::from_utf8_lossy(paths.row(*i, false));
            println!("{query:<9} {score:>5}  {path}");
        }
    }
}

/// Strategy C at 1, 2, 4, ... threads up to all_threads(): the fastest of
/// three runs each, and the speed-up over one thread. Shows where adding
/// threads stops paying off (memory bandwidth, SMT, slow slices).
fn thread_sweep(paths: &Paths) {
    let cases = [
        ("handoff", true, Config::DEFAULT),
        ("srmain", false, Config::DEFAULT.match_paths()),
        ("readme md", false, Config::DEFAULT.match_paths()),
    ];
    let mut counts: Vec<usize> = (0..)
        .map(|p| 1 << p)
        .take_while(|&n| n < all_threads())
        .collect();
    counts.push(all_threads());
    for (query, name_only, config) in cases {
        let target = if name_only { "file name" } else { "full path" };
        println!("\n== {query:?} against the {target} ==");
        println!(
            "{:>8} {:>11} {:>9} {:>11}",
            "threads", "best of 3", "speed-up", "efficiency"
        );
        let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
        let words = prefilter_words(query);
        let job = Job {
            paths,
            pattern: &pattern,
            words: &words,
            config: &config,
            name_only,
            rank: false,
            now: 0,
        };
        let mut single = None;
        for &threads in &counts {
            let best = (0..3)
                .map(|_| timed(|| search_parallel(&job, threads)).1)
                .min()
                .unwrap_or_default();
            let base = *single.get_or_insert(best);
            let speed_up = base.as_secs_f64() / best.as_secs_f64();
            println!(
                "{threads:>8} {:>11} {speed_up:>8.1}x {:>10.0}%",
                ms(best),
                100.0 * speed_up / threads as f64
            );
        }
    }
}
