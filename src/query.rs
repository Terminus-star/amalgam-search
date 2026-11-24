use crate::{
    fold::fold,
    index::{Entry, Kind, Snapshot},
    table::{DirCursor, NO_DATE, NO_DIR, Table},
};
use anyhow::{Context, Result, bail};
use regex::bytes::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Debug)]
enum Expr {
    All,
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    Text {
        regex: Regex,
        path: bool,
    },
    Literal {
        /// The needle as typed (for `case:`), and its folded form, which is
        /// what case- and accent-insensitive matching compares.
        needle: Needle,
        path: bool,
        case: bool,
        /// `wholeword:`: the match may not touch letters or digits.
        whole: bool,
        /// For path literals: which parent directories contain the needle,
        /// computed once per query instead of once per entry.
        dir_hits: Vec<bool>,
    },
    /// Name wildcards with one literal part: `x*`, `*x` and `x`-with-`*`s at
    /// both ends become prefix, suffix or substring checks instead of a regex.
    Affix {
        needle: Needle,
        case: bool,
        prefix: bool,
    },
    Kind(Kind),
    Ext(Vec<Vec<u8>>),
    Size(Range),
    Date(Range),
    /// `dc:` creation date.
    Created(Range),
    /// `dupe:` results that share a name, a size or their contents with
    /// another result of the other terms. Evaluated after them.
    Dupe(DupeBy),
    /// `empty:` folders with nothing indexed inside.
    Empty,
    /// `parent:<folder>` entries directly inside the folder; `dir` ids found in `prepare`.
    Parent {
        path: Vec<u8>,
        dirs: Vec<bool>,
    },
    /// `child:<name>` folders with an entry of that name; rows found in `prepare`.
    Child {
        needle: Needle,
        rows: Vec<bool>,
    },
    /// `content:<text>` files whose contents contain the text. Slow: each
    /// candidate file is read, so it is evaluated last, only on the rows the
    /// other terms left.
    Content {
        needle: Needle,
        case: bool,
    },
    /// `fuzzy:<text>` names that contain the text's characters in order
    /// (frizbee's Smith-Waterman, no typos); accent- and case-insensitive
    /// unless `case:`. Its score orders results under `Sort::Relevance`.
    /// Fewer than 2 characters match nothing, so typing the first letter
    /// does not scan every name.
    Fuzzy {
        needle: Needle,
        case: bool,
        /// Filled from a [`FuzzyCache`] before evaluation, if the caller has one.
        hits: Option<Arc<Bits>>,
    },
}
/// What `dupe:` compares: `dupe:` and `dupe:name` the name, `dupe:size`
/// the size, `dupe:content` the size and then the contents; combined with
/// `;` (`dupe:name;size`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DupeBy {
    name: bool,
    size: bool,
    content: bool,
}
impl DupeBy {
    fn parse(text: &str) -> Result<Self> {
        let mut by = Self::default();
        for part in text.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            match part.to_ascii_lowercase().as_str() {
                "name" => by.name = true,
                "size" => by.size = true,
                "content" | "contents" => by.content = true,
                other => bail!("dupe: compares name, size or content, not “{other}”"),
            }
        }
        if by == Self::default() {
            by.name = true;
        }
        Ok(by)
    }
}
/// Rows of `rows` that share what `by` compares with another of them.
/// Contents are compared only within groups of equal size: first the
/// start of each file, then whole files where the starts agree.
fn duplicates(
    table: &Table,
    mut rows: Vec<usize>,
    by: DupeBy,
    cancel: &dyn Fn() -> bool,
) -> Result<Bits> {
    let mut bits = Bits::zeros(table.len());
    let sized = by.size || by.content;
    if sized {
        rows.retain(|&i| table.row(i).kind == Kind::File && table.row(i).size > 0);
    }
    let key = |i: usize| {
        (
            by.name.then(|| table.name(i)),
            sized.then(|| table.row(i).size),
        )
    };
    rows.sort_unstable_by(|&a, &b| key(a).cmp(&key(b)).then(a.cmp(&b)));
    let hasher = (
        std::collections::hash_map::RandomState::new(),
        std::collections::hash_map::RandomState::new(),
    );
    let mut buffer = vec![0_u8; 1 << 16];
    for group in rows.chunk_by(|&a, &b| key(a) == key(b)) {
        if group.len() < 2 {
            continue;
        }
        if !by.content {
            group.iter().for_each(|&i| bits.set(i));
            continue;
        }
        // The start of each file, then (if the files are larger) all of it.
        let mut candidates = vec![group.to_vec()];
        for whole in [false, true] {
            let mut next = Vec::new();
            for rows in candidates {
                if whole && table.row(rows[0]).size <= buffer.len() as u64 {
                    next.push(rows);
                    continue;
                }
                let mut digests = Vec::with_capacity(rows.len());
                for i in rows {
                    if cancel() {
                        bail!("Query cancelled");
                    }
                    if let Some(digest) = digest(table, i, whole, &hasher, &mut buffer, cancel)? {
                        digests.push((digest, i));
                    }
                }
                digests.sort_unstable();
                for same in digests.chunk_by(|a, b| a.0 == b.0) {
                    if same.len() > 1 {
                        next.push(same.iter().map(|(_, i)| *i).collect());
                    }
                }
            }
            candidates = next;
        }
        for rows in candidates {
            rows.iter().for_each(|&i| bits.set(i));
        }
    }
    Ok(bits)
}
/// A 128-bit hash of the start of a file, or of all of it. None when the
/// file cannot be read.
fn digest(
    table: &Table,
    i: usize,
    whole: bool,
    hasher: &(
        std::collections::hash_map::RandomState,
        std::collections::hash_map::RandomState,
    ),
    buffer: &mut [u8],
    cancel: &dyn Fn() -> bool,
) -> Result<Option<u128>> {
    use std::hash::{BuildHasher, Hasher};
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    let path = table.path(i);
    let Ok(mut file) = std::fs::File::open(std::ffi::OsStr::from_bytes(&path)) else {
        return Ok(None);
    };
    let (mut a, mut b) = (hasher.0.build_hasher(), hasher.1.build_hasher());
    let mut chunks = 0_u32;
    loop {
        let read = match file.read(buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Ok(None),
        };
        a.write(&buffer[..read]);
        b.write(&buffer[..read]);
        if !whole {
            break;
        }
        chunks += 1;
        if chunks.is_multiple_of(64) && cancel() {
            bail!("Query cancelled");
        }
    }
    Ok(Some(u128::from(a.finish()) << 64 | u128::from(b.finish())))
}
/// Files larger than this are not read for `content:`.
const CONTENT_MAX_BYTES: u64 = 16 << 20;
/// Whether a file's contents contain `needle` (ASCII case-insensitive
/// unless `case`), reading into a reusable buffer.
fn file_contains(
    path: &std::path::Path,
    size: u64,
    needle: &Needle,
    case: bool,
    buffer: &mut Vec<u8>,
) -> bool {
    use std::io::Read;
    if size > CONTENT_MAX_BYTES || needle.raw.is_empty() {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    buffer.clear();
    if file
        .by_ref()
        .take(CONTENT_MAX_BYTES)
        .read_to_end(buffer)
        .is_err()
    {
        return false;
    }
    contains_bytes(buffer, needle.bytes(case), case, false)
}
#[derive(Debug)]
struct Needle {
    raw: Box<[u8]>,
    folded: Box<[u8]>,
}
impl Needle {
    fn new(text: &str) -> Self {
        Self {
            raw: text.as_bytes().into(),
            folded: fold(text.as_bytes()).into(),
        }
    }
    /// Whether a `fuzzy:` needle is under 2 characters, so it matches nothing.
    fn too_short_for_fuzzy(&self) -> bool {
        String::from_utf8_lossy(&self.raw).chars().nth(1).is_none()
    }
    /// The bytes compared against unfolded text: exact for `case:`,
    /// otherwise the folded form (which the scanner compares ignoring ASCII case).
    fn bytes(&self, case: bool) -> &[u8] {
        if case { &self.raw } else { &self.folded }
    }
}
#[derive(Debug)]
struct Range {
    min: i128,
    max: i128,
}
impl Range {
    fn contains(&self, n: i128) -> bool {
        n >= self.min && n <= self.max
    }
}
#[derive(Debug, PartialEq)]
enum Token {
    Word(String, bool),
    Open,
    Close,
    Or,
    Not,
}

fn lex(input: &str) -> Result<Vec<Token>> {
    let mut out = Vec::new();
    let mut text = String::new();
    let mut quoted = false;
    let mut literal_prefix = false;
    let flush = |out: &mut Vec<Token>, text: &mut String, literal: &mut bool| {
        if !text.is_empty() {
            out.push(Token::Word(std::mem::take(text), *literal));
        }
        *literal = false;
    };
    for c in input.chars() {
        if c == '"' {
            if !quoted && text.is_empty() {
                literal_prefix = true;
            }
            quoted = !quoted;
            continue;
        }
        if quoted {
            text.push(c);
            continue;
        }
        if c.is_whitespace() {
            flush(&mut out, &mut text, &mut literal_prefix);
            continue;
        }
        // Comparators belong to metadata atoms, not grouping tokens.
        if (c == '<' || c == '>') && matches!(text.as_str(), "size:" | "dm:" | "dc:") {
            text.push(c);
            continue;
        }
        if matches!(c, '<' | '>' | '|' | '!') {
            flush(&mut out, &mut text, &mut literal_prefix);
            out.push(match c {
                '<' => Token::Open,
                '>' => Token::Close,
                '|' => Token::Or,
                _ => Token::Not,
            });
        } else {
            text.push(c);
        }
    }
    if quoted {
        bail!("Unclosed quote");
    }
    flush(&mut out, &mut text, &mut literal_prefix);
    Ok(out)
}
struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
    /// How plain words match (`SearchRequest::mode`).
    mode: Mode,
}
impl Parser {
    // Everything evaluates OR before implicit AND.
    fn and(&mut self) -> Result<Expr> {
        let mut terms = vec![self.or()?];
        while self.pos < self.tokens.len() && self.tokens[self.pos] != Token::Close {
            terms.push(self.or()?);
        }
        Ok(if terms.len() == 1 {
            terms.remove(0)
        } else {
            Expr::And(terms)
        })
    }
    fn or(&mut self) -> Result<Expr> {
        let mut terms = vec![self.atom()?];
        while self.tokens.get(self.pos) == Some(&Token::Or) {
            self.pos += 1;
            terms.push(self.atom()?);
        }
        Ok(if terms.len() == 1 {
            terms.remove(0)
        } else {
            Expr::Or(terms)
        })
    }
    fn atom(&mut self) -> Result<Expr> {
        self.depth += 1;
        if self.depth > 64 {
            bail!("Query nesting exceeds 64 levels");
        }
        let result = match self.tokens.get(self.pos) {
            Some(Token::Not) => {
                self.pos += 1;
                // `!word` excludes names containing the word in every mode:
                // read fuzzily, it would exclude any name with the word's
                // letters in order. `!fuzzy:word` still asks for that.
                let mode = std::mem::replace(&mut self.mode, Mode::Exact);
                let inner = self.atom();
                self.mode = mode;
                Expr::Not(Box::new(inner?))
            }
            Some(Token::Open) => {
                self.pos += 1;
                let e = self.and()?;
                if self.tokens.get(self.pos) != Some(&Token::Close) {
                    bail!("Missing closing >");
                }
                self.pos += 1;
                e
            }
            Some(Token::Word(text, literal)) => {
                let e = term(text, *literal, self.mode)?;
                self.pos += 1;
                e
            }
            _ => bail!("Expected a search term near token {}", self.pos + 1),
        };
        self.depth -= 1;
        Ok(result)
    }
}
fn number(text: &str) -> Result<i128> {
    let t = text.to_ascii_lowercase();
    let split = t
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(t.len());
    let n: f64 = t[..split].parse().context("Expected a nonnegative size")?;
    let multiplier: f64 = match &t[split..] {
        "" | "b" => 1.,
        "kb" | "kib" => 1024.,
        "mb" | "mib" => 1024_f64.powi(2),
        "gb" | "gib" => 1024_f64.powi(3),
        "tb" | "tib" => 1024_f64.powi(4),
        unit => bail!("Unknown size unit: {unit}"),
    };
    if !n.is_finite() || n < 0. || n * multiplier > u64::MAX as f64 {
        bail!("Size out of range");
    }
    Ok((n * multiplier) as i128)
}
/// A date or period in local time, matching the times shown in the
/// results list, as the first and last second it covers. Calendar periods
/// (`today`, `thisweek`, `2026`, `2026-10`, `2026-10-15`) run from local
/// midnight to midnight, so 23- and 25-hour DST days work; weeks start on
/// Monday. `last7days` (or `past7days`) is a rolling period ending now.
fn date(text: &str) -> Result<(i128, i128)> {
    use chrono::{Datelike, NaiveDate, TimeZone};
    const HELP: &str = "Use a date (2026-10-15, 2026-10, 2026), today, yesterday, \
        thisweek, lastweek, thismonth, lastmonth, thisyear, lastyear or last7days";
    let now = chrono::Local::now();
    let today = now.date_naive();
    let text = text.to_ascii_lowercase();
    let midnight = |day: NaiveDate| -> Result<i128> {
        let local = day.and_hms_opt(0, 0, 0).context("Invalid date")?;
        Ok(chrono::Local
            .from_local_datetime(&local)
            .earliest()
            .map_or_else(|| local.and_utc().timestamp(), |t| t.timestamp()) as i128)
    };
    let span = |first: Option<NaiveDate>, next: Option<NaiveDate>| -> Result<(i128, i128)> {
        let (first, next) = (
            first.context("Date out of range")?,
            next.context("Date out of range")?,
        );
        Ok((midnight(first)?, midnight(next)? - 1))
    };
    let month = |year: i32, month: u32| {
        let first = NaiveDate::from_ymd_opt(year, month, 1);
        span(
            first,
            first.and_then(|d| d.checked_add_months(chrono::Months::new(1))),
        )
    };
    let year = |year: i32| {
        span(
            NaiveDate::from_ymd_opt(year, 1, 1),
            NaiveDate::from_ymd_opt(year + 1, 1, 1),
        )
    };
    let monday = today - chrono::Duration::days(i64::from(today.weekday().num_days_from_monday()));
    let day = chrono::Duration::days(1);
    let week = chrono::Duration::weeks(1);
    match text.as_str() {
        "today" => return span(Some(today), today.succ_opt()),
        "yesterday" => return span(today.pred_opt(), Some(today)),
        "thisweek" => return span(Some(monday), Some(monday + week)),
        "lastweek" => return span(Some(monday - week), Some(monday)),
        "thismonth" => return month(today.year(), today.month()),
        "lastmonth" => {
            let last = today.with_day(1).and_then(|d| d.pred_opt()).context(HELP)?;
            return month(last.year(), last.month());
        }
        "thisyear" => return year(today.year()),
        "lastyear" => return year(today.year() - 1),
        _ => {}
    }
    if let Some(rest) = text
        .strip_prefix("last")
        .or_else(|| text.strip_prefix("past"))
    {
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        let count: u32 = rest[..digits].parse().context(HELP)?;
        let end = now.timestamp() as i128;
        let start = match rest[digits..].trim_end_matches('s') {
            "min" | "minute" => now - chrono::Duration::minutes(i64::from(count)),
            "hour" => now - chrono::Duration::hours(i64::from(count)),
            "day" => now - day * count as i32,
            "week" => now - week * count as i32,
            "month" => now
                .checked_sub_months(chrono::Months::new(count))
                .context("Date out of range")?,
            "year" => now
                .checked_sub_months(chrono::Months::new(count.saturating_mul(12)))
                .context("Date out of range")?,
            _ => bail!(HELP),
        };
        return Ok((start.timestamp() as i128, end));
    }
    let parts: Vec<&str> = text.split('-').collect();
    let number = |s: &str| {
        s.parse::<u32>()
            .ok()
            .filter(|_| s.chars().all(|c| c.is_ascii_digit()))
    };
    match parts.as_slice() {
        [y] if y.len() == 4 => year(number(y).context(HELP)? as i32),
        [y, m] if y.len() == 4 => month(
            number(y).context(HELP)? as i32,
            number(m).filter(|m| (1..=12).contains(m)).context(HELP)?,
        ),
        _ => {
            let d = NaiveDate::parse_from_str(&text, "%Y-%m-%d").context(HELP)?;
            span(Some(d), d.succ_opt())
        }
    }
}
fn range(text: &str, is_date: bool) -> Result<Range> {
    let val = |s: &str| -> Result<(i128, i128)> {
        if is_date {
            date(s)
        } else {
            let n = number(s)?;
            Ok((n, n))
        }
    };
    let r = if let Some((a, b)) = text.split_once("..") {
        Range {
            min: val(a)?.0,
            max: val(b)?.1,
        }
    } else if let Some(s) = text.strip_prefix(">=") {
        Range {
            min: val(s)?.0,
            max: i128::MAX,
        }
    } else if let Some(s) = text.strip_prefix("<=") {
        Range {
            min: i128::MIN,
            max: val(s)?.1,
        }
    } else if let Some(s) = text.strip_prefix('>') {
        Range {
            min: val(s)?.1 + 1,
            max: i128::MAX,
        }
    } else if let Some(s) = text.strip_prefix('<') {
        Range {
            min: i128::MIN,
            max: val(s)?.0 - 1,
        }
    } else {
        let (min, max) = val(text)?;
        Range { min, max }
    };
    if r.min > r.max {
        bail!("Range starts after its end");
    }
    Ok(r)
}
/// One search word. `literal`: it was quoted. `mode`: how plain unquoted
/// words match; quoted text, wildcards, `path:` and `wholeword:` stay exact.
fn term(input: &str, literal: bool, mode: Mode) -> Result<Expr> {
    let mut text = input;
    let mut case = false;
    let mut path = false;
    let mut regex = false;
    let mut whole = false;
    if !literal {
        loop {
            if let Some(s) = text.strip_prefix("case:") {
                case = true;
                text = s;
            } else if let Some(s) = text.strip_prefix("path:") {
                path = true;
                text = s;
            } else if let Some(s) = text
                .strip_prefix("wholeword:")
                .or_else(|| text.strip_prefix("ww:"))
            {
                whole = true;
                text = s;
            } else if let Some(s) = text.strip_prefix("regex:") {
                regex = true;
                text = s;
                break;
            } else {
                break;
            }
        }
        if !regex {
            match text {
                "file:" => return Ok(Expr::Kind(Kind::File)),
                "folder:" => return Ok(Expr::Kind(Kind::Folder)),
                "dupe:" => return Ok(Expr::Dupe(DupeBy::parse("")?)),
                "empty:" => return Ok(Expr::Empty),
                _ => {}
            }
            if let Some(s) = text
                .strip_prefix("parent:")
                .or_else(|| text.strip_prefix("infolder:"))
            {
                if s.is_empty() {
                    bail!("parent: requires a folder path");
                }
                let mut path = s.as_bytes().to_vec();
                while path.len() > 1 && path.ends_with(b"/") {
                    path.pop();
                }
                return Ok(Expr::Parent {
                    path,
                    dirs: Vec::new(),
                });
            }
            if let Some(s) = text.strip_prefix("dupe:") {
                return Ok(Expr::Dupe(DupeBy::parse(s)?));
            }
            if let Some(s) = text.strip_prefix("child:") {
                if s.is_empty() {
                    bail!("child: requires a file or folder name");
                }
                return Ok(Expr::Child {
                    needle: Needle::new(s),
                    rows: Vec::new(),
                });
            }
            if let Some(s) = text.strip_prefix("dc:") {
                return Ok(Expr::Created(range(s, true)?));
            }
            if let Some(s) = text.strip_prefix("content:") {
                if s.is_empty() {
                    bail!("content: requires text to look for");
                }
                return Ok(Expr::Content {
                    needle: Needle::new(s),
                    case,
                });
            }
            if let Some(s) = text.strip_prefix("fuzzy:") {
                if path {
                    bail!("fuzzy: matches file names only; remove path:");
                }
                return Ok(Expr::Fuzzy {
                    needle: Needle::new(s),
                    case,
                    hits: None,
                });
            }
            if let Some((_, _, extensions)) = TYPE_FILTERS.iter().find(|(_, m, _)| *m == text) {
                return Ok(Expr::Ext(
                    extensions
                        .split(';')
                        .map(|e| e.as_bytes().to_vec())
                        .collect(),
                ));
            }
            if let Some(s) = text.strip_prefix("ext:") {
                if s.is_empty() {
                    bail!("ext: requires an extension");
                }
                return Ok(Expr::Ext(
                    s.split(';')
                        .map(|s| s.trim_start_matches('.').to_ascii_lowercase().into_bytes())
                        .collect(),
                ));
            }
            if let Some(s) = text.strip_prefix("size:") {
                return Ok(Expr::Size(range(s, false)?));
            }
            if let Some(s) = text.strip_prefix("dm:") {
                return Ok(Expr::Date(range(s, true)?));
            }
            if text.starts_with(':') {
                bail!(
                    "Choose a search operator from the list, or quote names that contain a colon"
                );
            }
            if text.contains(':') {
                bail!("Unknown modifier; quote filenames containing a colon");
            }
        }
    }
    if text.is_empty() {
        bail!("Modifier needs a value");
    }
    path |= text.contains('/');
    if mode != Mode::Exact && !literal && !regex && !path && !whole && !text.contains(['*', '?']) {
        let fuzzy = Expr::Fuzzy {
            needle: Needle::new(text),
            case,
            hits: None,
        };
        if mode == Mode::Fuzzy {
            return Ok(fuzzy);
        }
        // Both: an exact match counts even where fuzzy matches nothing (a
        // one-letter word), and `search` ranks exact matches first.
        return Ok(Expr::Or(vec![
            Expr::Literal {
                needle: Needle::new(text),
                path: false,
                case,
                whole: false,
                dir_hits: Vec::new(),
            },
            fuzzy,
        ]));
    }
    if !regex && !text.contains(['*', '?']) {
        return Ok(Expr::Literal {
            needle: Needle::new(text),
            path,
            case,
            whole,
            dir_hits: Vec::new(),
        });
    }
    if !regex && !path && !text.contains('?') {
        let inner = text.trim_start_matches('*').trim_end_matches('*');
        let (lead, trail) = (text.starts_with('*'), text.ends_with('*'));
        if !inner.is_empty() && !inner.contains('*') {
            let needle = Needle::new(inner);
            match (lead, trail) {
                (true, true) => {
                    return Ok(Expr::Literal {
                        needle,
                        path: false,
                        case,
                        whole,
                        dir_hits: Vec::new(),
                    });
                }
                (false, true) => {
                    return Ok(Expr::Affix {
                        needle,
                        case,
                        prefix: true,
                    });
                }
                (true, false) => {
                    return Ok(Expr::Affix {
                        needle,
                        case,
                        prefix: false,
                    });
                }
                (false, false) => {}
            }
        }
    }
    let pattern = if regex {
        text.to_owned()
    } else if text.contains(['*', '?']) {
        let mut p = String::from("(?s)^");
        for c in text.chars() {
            match c {
                '*' => p.push_str(if path { "[^/]*" } else { ".*" }),
                '?' => p.push_str(if path { "[^/]" } else { "." }),
                _ => p.push_str(&regex::escape(&c.to_string())),
            }
        }
        p.push('$');
        p
    } else {
        regex::escape(text)
    };
    let regex = RegexBuilder::new(&pattern)
        .unicode(false)
        .case_insensitive(!case)
        .size_limit(2_000_000)
        .build()
        .context("Invalid or overly complex regex")?;
    Ok(Expr::Text { regex, path })
}
fn affix_bytes(name: &[u8], needle: &[u8], case: bool, prefix: bool) -> bool {
    if name.len() < needle.len() {
        return false;
    }
    let part = if prefix {
        &name[..needle.len()]
    } else {
        &name[name.len() - needle.len()..]
    };
    if case {
        part == needle
    } else {
        part.eq_ignore_ascii_case(needle)
    }
}
/// Prefix or suffix test; accent-insensitive for names with non-ASCII bytes.
fn affix(name: &[u8], needle: &Needle, case: bool, prefix: bool) -> bool {
    affix_bytes(name, needle.bytes(case), case, prefix)
        || (!case && !name.is_ascii() && affix_bytes(&fold(name), &needle.folded, false, prefix))
}
/// Positions where `needle` occurs in `hay`, ignoring ASCII case unless `case`.
fn occurrences<'a>(
    hay: &'a [u8],
    needle: &'a [u8],
    case: bool,
) -> impl Iterator<Item = usize> + 'a {
    let (first, upper) = if case || needle.is_empty() {
        (
            needle.first().copied().unwrap_or(0),
            needle.first().copied().unwrap_or(0),
        )
    } else {
        (
            needle[0].to_ascii_lowercase(),
            needle[0].to_ascii_uppercase(),
        )
    };
    memchr::memchr2_iter(first, upper, hay).filter(move |&i| {
        hay.get(i..i + needle.len()).is_some_and(|s| {
            if case {
                s == needle
            } else {
                s.eq_ignore_ascii_case(needle)
            }
        })
    })
}
fn contains_bytes(hay: &[u8], needle: &[u8], case: bool, whole: bool) -> bool {
    if needle.is_empty() {
        return true;
    }
    if !whole {
        return if case {
            memchr::memmem::find(hay, needle).is_some()
        } else {
            occurrences(hay, needle, false).next().is_some()
        };
    }
    occurrences(hay, needle, case).any(|i| {
        let word = |b: u8| b.is_ascii_alphanumeric() || b >= 0x80;
        let before = i > 0 && word(hay[i - 1]);
        let after = hay.get(i + needle.len()).is_some_and(|b| word(*b));
        !before && !after
    })
}
/// Substring test; accent-insensitive for text with non-ASCII bytes.
fn contains(hay: &[u8], needle: &Needle, case: bool, whole: bool) -> bool {
    contains_bytes(hay, needle.bytes(case), case, whole)
        || (!case && !hay.is_ascii() && contains_bytes(&fold(hay), &needle.folded, false, whole))
}
/// The text `fuzzy:` scores for a name: as stored for `case:` and ASCII
/// names, otherwise folded like plain words, so accents never block a match.
fn fuzzy_text(name: &[u8], case: bool) -> std::borrow::Cow<'_, [u8]> {
    if case || name.is_ascii() {
        name.into()
    } else {
        fold(name).into()
    }
}
fn fuzzy_matcher(needle: &Needle, case: bool) -> frizbee::Matcher {
    let casing = if case {
        frizbee::CaseMatching::Respect
    } else {
        frizbee::CaseMatching::Ignore
    };
    // Index order: callers set bits or pick a page themselves, so frizbee
    // need not sort each batch by score.
    let config = frizbee::Config::default()
        .casing(casing)
        .sort(frizbee::SortStrategy::IndexAsc);
    frizbee::Matcher::new(
        String::from_utf8_lossy(needle.bytes(case)).as_ref(),
        &config,
    )
}
/// frizbee's score for `text`, or `None` unless all the needle's characters
/// appear in it in order. Non-UTF-8 bytes become U+FFFD, which matches nothing.
fn fuzzy_score(matcher: &mut frizbee::Matcher, text: &[u8]) -> Option<u16> {
    matcher
        .match_one(String::from_utf8_lossy(text).as_ref(), 0)
        .map(|m| m.score)
}
/// The most threads one search may use; 0 means all cores but one.
static THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Caps the threads each search uses in this process (`ams search --threads`);
/// 0 restores the default, all cores but one.
pub fn set_threads(threads: usize) {
    THREADS.store(threads, Ordering::Relaxed);
}
fn scan_threads() -> usize {
    match THREADS.load(Ordering::Relaxed) {
        0 => std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1)),
        n => n,
    }
}
/// Items a scan thread claims at a time and hands frizbee as one batch.
const FUZZY_BATCH: usize = 4096;
/// The items `k` in `0..count` whose `text(k)` matches, with their scores, in
/// no particular order; `text` returns `None` for items to skip. Runs on all
/// but one core, like fzf and frizbee, each thread claiming the next batch.
/// Only the calling thread runs `cancel`, so it need not be `Sync`; the others
/// stop at their next batch when it fires.
fn fuzzy_scan<'t>(
    matcher: &frizbee::Matcher,
    count: usize,
    text: &(dyn Fn(usize) -> Option<&'t [u8]> + Sync),
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<(usize, u16)>> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let work = |cancel: &dyn Fn() -> bool| {
        let mut matcher = matcher.clone();
        let (mut hits, mut batch, mut items) = (Vec::new(), Vec::new(), Vec::new());
        while !stop.load(Relaxed) {
            if cancel() {
                stop.store(true, Relaxed);
                break;
            }
            let start = next.fetch_add(FUZZY_BATCH, Relaxed);
            if start >= count {
                break;
            }
            batch.clear();
            items.clear();
            for k in start..count.min(start + FUZZY_BATCH) {
                let Some(t) = text(k) else { continue };
                match std::str::from_utf8(t) {
                    Ok(s) => {
                        batch.push(s);
                        items.push(k);
                    }
                    // Rare names that are not UTF-8 take the slow path alone.
                    Err(_) => hits.extend(fuzzy_score(&mut matcher, t).map(|s| (k, s))),
                }
            }
            let found = matcher.match_list(&batch);
            hits.extend(found.iter().map(|m| (items[m.index as usize], m.score)));
        }
        hits
    };
    let threads = scan_threads().clamp(1, count.div_ceil(FUZZY_BATCH).max(1));
    let hits = std::thread::scope(|s| {
        let others: Vec<_> = (1..threads).map(|_| s.spawn(|| work(&|| false))).collect();
        let mut hits = work(cancel);
        for other in others {
            hits.extend(other.join().expect("fuzzy scan thread panicked"));
        }
        hits
    });
    if stop.load(Relaxed) {
        bail!("Query cancelled");
    }
    Ok(hits)
}
/// What besides the match makes a result likely to be the one wanted, added
/// to its score under `Sort::Relevance` (weights measured on a 4M-entry index
/// in scratch/fuzzy-proto): a shallow path, no build or cache folder on the
/// way, and (with `SearchRequest::recent`) a recent change or a recent open.
struct Signals<'t> {
    folders: &'t FolderSignals,
    now: i64,
    /// Time signals on.
    recent: bool,
    /// Rows you opened recently and when (from `crate::recent`), with the
    /// clock they are measured against: unlike changes, opens are not part
    /// of the index, so they age from the present.
    opened: Option<Arc<HashMap<u32, i64>>>,
    clock: i64,
}
/// Per folder: its depth (folders on its path) and whether it is or lies in
/// a noise folder. Depends only on the table, so it is built once per table
/// (kept in its `FuzzyMemo`).
pub(crate) struct FolderSignals {
    depth: Vec<u16>,
    noisy: Vec<bool>,
}
const DEPTH_PENALTY: i64 = 3;
const NOISE_PENALTY: i64 = 60;
const RECENT_BONUS: i64 = 30;
/// A file you opened is a stronger hint than one that changed (builds and
/// syncs change many files nobody looks for).
const OPENED_BONUS: i64 = 60;
/// Both bonuses fall linearly to 0 over this time.
const RECENT_SECONDS: i64 = 30 * 86_400;
/// Folders of generated or cached files, rarely what a search is after.
const NOISE: &[&[u8]] = &[
    b"node_modules",
    b".git",
    b".cache",
    b"target",
    b"__pycache__",
    b".venv",
    b"venv",
    b"site-packages",
    b".npm",
    b".gradle",
    b".m2",
    b"registry",
    b"Trash",
    b"$Recycle.Bin",
    b"WinSxS",
];
/// Matched ignoring case: Windows writes `Temp` and `LocalCache`.
const NOISE_ANY_CASE: &[&[u8]] = &[b"cache", b"caches", b"localcache", b"temp", b"tmp"];
fn is_noise(name: &[u8]) -> bool {
    NOISE.contains(&name)
        || name.starts_with(b".Trash-")
        || NOISE_ANY_CASE.iter().any(|n| name.eq_ignore_ascii_case(n))
}
impl<'t> Signals<'t> {
    /// `now` is the index's scan time, so the same index ranks changes the
    /// same way. `recent` turns the time signals on.
    fn new(table: &'t Table, now: i64, recent: bool) -> Self {
        let memo = table.fuzzy_memo();
        let folders = memo.folders.get_or_init(|| FolderSignals::new(table));
        Self {
            folders,
            now,
            recent,
            opened: recent.then(|| memo.opened(table)),
            clock: crate::index::now() as i64,
        }
    }
}
/// Linear decay: `bonus` at age 0, nothing from `RECENT_SECONDS` on (or for
/// a time in the future).
fn fading(bonus: i64, age: i64) -> i64 {
    if (0..RECENT_SECONDS).contains(&age) {
        bonus * (RECENT_SECONDS - age) / RECENT_SECONDS
    } else {
        0
    }
}
impl FolderSignals {
    fn new(table: &Table) -> Self {
        let dirs = table.dirs();
        let (mut depth, mut noisy) = (
            Vec::with_capacity(dirs.len()),
            Vec::with_capacity(dirs.len()),
        );
        for i in 0..dirs.len() {
            // Folder ids are in path order, so a parent comes first. A
            // folder's own name can hold several components (a root, or a
            // folder whose parent is not indexed), so count them all.
            let parent = dirs.parent(i) as usize;
            let (d, n): (u16, bool) = if parent < i {
                (depth[parent], noisy[parent])
            } else {
                (0, false)
            };
            let (count, noise) = dirs
                .name(i)
                .split(|&b| b == b'/')
                .filter(|p| !p.is_empty())
                .fold((0u16, false), |(c, z), p| {
                    (c.saturating_add(1), z || is_noise(p))
                });
            depth.push(d.saturating_add(count));
            noisy.push(n || noise);
        }
        Self { depth, noisy }
    }
}
impl Signals<'_> {
    fn of(&self, table: &Table, i: usize) -> i64 {
        let row = table.row(i);
        // Depth counts the folders on the path to the entry.
        let (depth, noisy) = match row.dir {
            NO_DIR => (0, false),
            dir => (
                i64::from(self.folders.depth[dir as usize]),
                self.folders.noisy[dir as usize],
            ),
        };
        let noisy = noisy || (row.kind == Kind::Folder && is_noise(table.name(i)));
        let mut recent = 0;
        if self.recent {
            recent += fading(RECENT_BONUS, self.now - row.modified);
            if let Some(&opened) = self.opened.as_ref().and_then(|o| o.get(&(i as u32))) {
                recent += fading(OPENED_BONUS, self.clock - opened);
            }
        }
        recent - DEPTH_PENALTY * depth - if noisy { NOISE_PENALTY } else { 0 }
    }
}

/// The text `fuzzy:` matches for a row: the name as stored for `case:` and
/// ASCII names, otherwise its copy in `folded` (the table's folded names).
fn fuzzy_row_text<'t>(
    table: &'t Table,
    folded: &'t crate::table::Folded,
    row: u32,
    case: bool,
) -> Option<&'t [u8]> {
    let name = table.name(row as usize);
    if case || name.is_ascii() {
        return Some(name);
    }
    let k = folded.rows.binary_search(&row).ok()?;
    Some(folded.get(k))
}
/// The rows whose names match `needle`: all of them, or only those in
/// `within` (the hits of a needle this one extends).
fn fuzzy_bits(
    table: &Table,
    needle: &Needle,
    case: bool,
    within: Option<&Bits>,
    cancel: &dyn Fn() -> bool,
) -> Result<Bits> {
    let mut bits = Bits::zeros(table.len());
    if needle.too_short_for_fuzzy() {
        return Ok(bits);
    }
    let matcher = fuzzy_matcher(needle, case);
    if let Some(within) = within {
        let rows: Vec<u32> = within.ones_iter().map(|i| i as u32).collect();
        let folded = table.folded();
        let text = |k: usize| fuzzy_row_text(table, folded, rows[k], case);
        for (k, _) in fuzzy_scan(&matcher, rows.len(), &text, cancel)? {
            bits.set(rows[k] as usize);
        }
        return Ok(bits);
    }
    // Every row: ASCII names as stored, then (unless `case:`) the folded
    // copies of the others, two passes with no lookups.
    let names = |i| {
        let name = table.name(i);
        (case || name.is_ascii()).then_some(name)
    };
    for (i, _) in fuzzy_scan(&matcher, table.len(), &names, cancel)? {
        bits.set(i);
    }
    if !case {
        let folded = table.folded();
        let text = |k| Some(folded.get(k));
        for (k, _) in fuzzy_scan(&matcher, folded.len(), &text, cancel)? {
            bits.set(folded.rows[k] as usize);
        }
    }
    Ok(bits)
}

/// A table's recent `fuzzy:` hits. Typing a letter makes a needle that
/// contains the previous one's characters in order, so every name it matches
/// matched the previous one too: only those hits are scanned again (fzf's
/// per-query cache). This holds because frizbee, with no typos allowed,
/// matches exactly the names that contain the needle's characters in order.
/// Living in the [`Table`], the hits can only ever be for that table; a copy
/// of the table starts empty.
#[derive(Default)]
pub(crate) struct FuzzyMemo {
    cache: Mutex<FuzzyCache>,
    /// Per folder: depth and whether in a noise folder (see `Signals`),
    /// built on the first relevance query.
    folders: std::sync::OnceLock<FolderSignals>,
    /// The rows of recently opened files, for the `crate::recent` version
    /// they were looked up for.
    opened: Mutex<Option<(u64, OpenedRows)>>,
}
/// Rows of recently opened files, with when (Unix seconds).
type OpenedRows = Arc<HashMap<u32, i64>>;
impl Clone for FuzzyMemo {
    fn clone(&self) -> Self {
        Self::default()
    }
}
impl std::fmt::Debug for FuzzyMemo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FuzzyMemo")
    }
}
impl FuzzyMemo {
    fn lock(&self) -> std::sync::MutexGuard<'_, FuzzyCache> {
        // A panic mid-update leaves at worst a stale entry list, still valid.
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// Which rows are recently opened files, and when: each path from
    /// `crate::recent` looked up in the table (a binary search over paths,
    /// about a millisecond for a thousand files), redone only when the
    /// desktop's records change.
    fn opened(&self, table: &Table) -> Arc<HashMap<u32, i64>> {
        let accessed = crate::recent::accessed();
        let mut slot = self.opened.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((version, rows)) = slot.as_ref()
            && *version == accessed.version
        {
            return rows.clone();
        }
        let rows = Arc::new(rows_of(table, &accessed.times));
        *slot = Some((accessed.version, rows.clone()));
        rows
    }
}
/// The rows of the paths in `times` that the table holds, with their times.
fn rows_of(table: &Table, times: &HashMap<Vec<u8>, i64>) -> HashMap<u32, i64> {
    let mut rows = HashMap::new();
    let mut path = Vec::new();
    for (wanted, &time) in times {
        let i = table.lower_bound(wanted);
        if i < table.len() {
            table.write_path(i, &mut path);
            if path == *wanted {
                rows.insert(i as u32, time);
            }
        }
    }
    rows
}
#[derive(Default)]
struct FuzzyCache {
    /// Oldest first.
    recent: VecDeque<CachedFuzzy>,
}
struct CachedFuzzy {
    needle: Vec<u8>,
    case: bool,
    count: usize,
    hits: Arc<Bits>,
}
impl FuzzyCache {
    /// Needles kept: enough for backspacing over a few letters, about
    /// 0.5 MB each on a 3.9M-entry index.
    const KEEP: usize = 8;
    /// The cached hits for `needle`, or else the smallest cached set that
    /// must contain them (`exact` says which).
    fn best(&self, needle: &[u8], case: bool) -> Option<(Arc<Bits>, bool)> {
        if let Some(c) = self
            .recent
            .iter()
            .find(|c| c.case == case && c.needle == needle)
        {
            return Some((c.hits.clone(), true));
        }
        // Only ASCII needles: frizbee compares those byte for byte, so
        // "bytes in order" is exactly its rule.
        if !needle.is_ascii() {
            return None;
        }
        self.recent
            .iter()
            .filter(|c| c.case == case && c.needle.is_ascii() && subsequence(&c.needle, needle))
            .min_by_key(|c| c.count)
            .map(|c| (c.hits.clone(), false))
    }
    fn remember(&mut self, needle: Vec<u8>, case: bool, hits: Arc<Bits>) {
        self.recent
            .retain(|c| !(c.case == case && c.needle == needle));
        if self.recent.len() == Self::KEEP {
            self.recent.pop_front();
        }
        let count = hits.count();
        self.recent.push_back(CachedFuzzy {
            needle,
            case,
            count,
            hits,
        });
    }
}
/// Whether `short`'s bytes all appear in `long`, in order.
fn subsequence(short: &[u8], long: &[u8]) -> bool {
    let mut rest = long.iter();
    short.iter().all(|b| rest.any(|l| l == b))
}

/// What a query can ask about one entry, whether it is a materialized
/// [`Entry`] or a row of the compact [`Table`].
trait View {
    fn name(&self) -> &[u8];
    fn kind(&self) -> Kind;
    fn size(&self) -> u64;
    fn modified(&self) -> i64;
    fn created(&self) -> i64;
    fn path(&mut self) -> &[u8];
    fn path_contains(
        &mut self,
        needle: &Needle,
        case: bool,
        whole: bool,
        _dir_hits: &[bool],
    ) -> bool {
        contains(self.path(), needle, case, whole)
    }
    /// The parent folder path, without a trailing slash.
    fn parent_path(&mut self) -> Option<Vec<u8>> {
        let path = self.path();
        if path == b"/" {
            return None;
        }
        Some(match path.iter().rposition(|b| *b == b'/') {
            Some(0) => b"/".to_vec(),
            Some(i) => path[..i].to_vec(),
            None => Vec::new(),
        })
    }
    /// Table-wide facts (duplicates, folder contents) are only known to rows.
    fn row(&self) -> Option<usize> {
        None
    }
    fn empty_folder(&self) -> bool {
        false
    }
}
impl View for &Entry {
    fn name(&self) -> &[u8] {
        Entry::name(self)
    }
    fn kind(&self) -> Kind {
        self.kind
    }
    fn size(&self) -> u64 {
        self.size
    }
    fn modified(&self) -> i64 {
        self.modified
    }
    fn created(&self) -> i64 {
        self.created
    }
    fn path(&mut self) -> &[u8] {
        &self.path
    }
}
struct RowView<'a> {
    table: &'a Table,
    index: usize,
    scratch: &'a mut Vec<u8>,
    cursor: &'a mut DirCursor,
    built: bool,
}
impl View for RowView<'_> {
    fn name(&self) -> &[u8] {
        self.table.name(self.index)
    }
    fn kind(&self) -> Kind {
        self.table.row(self.index).kind
    }
    fn size(&self) -> u64 {
        self.table.row(self.index).size
    }
    fn modified(&self) -> i64 {
        self.table.row(self.index).modified
    }
    fn created(&self) -> i64 {
        self.table.row(self.index).created
    }
    fn path(&mut self) -> &[u8] {
        if !self.built {
            self.table
                .write_path_with(self.cursor, self.index, self.scratch);
            self.built = true;
        }
        self.scratch
    }
    fn parent_path(&mut self) -> Option<Vec<u8>> {
        self.table.dir_path(self.index)
    }
    fn row(&self) -> Option<usize> {
        Some(self.index)
    }
    fn empty_folder(&self) -> bool {
        self.table.is_empty_folder(self.index)
    }
    fn path_contains(
        &mut self,
        needle: &Needle,
        case: bool,
        whole: bool,
        dir_hits: &[bool],
    ) -> bool {
        let (_, _, rows) = self.table.parts();
        let dir = rows[self.index].dir;
        let Some(dir_path) = self.table.dir_path_with(self.cursor, self.index) else {
            return contains(self.table.name(self.index), needle, case, whole);
        };
        if !whole && dir_hits.get(dir as usize) == Some(&true) {
            return true;
        }
        if whole {
            return contains(self.path(), needle, case, true);
        }
        // Remaining matches must touch the separator or the name: check the
        // last needle-1 bytes of the folder, the separator and the name.
        let keep = needle.raw.len().saturating_sub(1).min(dir_path.len());
        self.scratch.clear();
        self.scratch
            .extend_from_slice(&dir_path[dir_path.len() - keep..]);
        if !dir_path.ends_with(b"/") {
            self.scratch.push(b'/');
        }
        self.scratch.extend_from_slice(self.table.name(self.index));
        self.built = false;
        contains(self.scratch, needle, case, false)
    }
}

impl Expr {
    fn prepare(&mut self, table: &Table) {
        match self {
            Self::And(v) | Self::Or(v) => v.iter_mut().for_each(|x| x.prepare(table)),
            Self::Not(x) => x.prepare(table),
            Self::Literal {
                needle,
                path: true,
                case,
                dir_hits,
                ..
            } => {
                let mut hits = vec![false; table.dirs().len()];
                table
                    .dirs()
                    .for_each_path(|i, d| hits[i] = contains(d, needle, *case, false));
                *dir_hits = hits;
            }
            Self::Parent { path, dirs } => {
                let mut hits = vec![false; table.dirs().len()];
                table.dirs().find(path, |i| hits[i] = true);
                *dirs = hits;
            }
            Self::Child { needle, rows } => {
                let dir_rows = table.dir_rows();
                let mut parents = vec![false; table.len()];
                for i in 0..table.len() {
                    let dir = table.row(i).dir;
                    if dir != NO_DIR
                        && dir_rows[dir as usize] != u32::MAX
                        && name_is(table.name(i), needle)
                    {
                        parents[dir_rows[dir as usize] as usize] = true;
                    }
                }
                *rows = parents;
            }
            _ => {}
        }
    }
    fn matches(&self, e: &mut impl View) -> bool {
        match self {
            Self::All => true,
            Self::And(v) => v.iter().all(|x| x.matches(e)),
            Self::Or(v) => v.iter().any(|x| x.matches(e)),
            Self::Not(x) => !x.matches(e),
            Self::Text { regex, path } => {
                if *path {
                    regex.is_match(e.path())
                } else {
                    regex.is_match(e.name())
                }
            }
            Self::Literal {
                needle,
                path,
                case,
                whole,
                dir_hits,
            } => {
                if *path {
                    e.path_contains(needle, *case, *whole, dir_hits)
                } else {
                    contains(e.name(), needle, *case, *whole)
                }
            }
            Self::Affix {
                needle,
                case,
                prefix,
            } => affix(e.name(), needle, *case, *prefix),
            Self::Kind(k) => e.kind() == *k,
            Self::Ext(v) => {
                e.kind() == Kind::File && {
                    let name = e.name();
                    name.iter().rposition(|b| *b == b'.').is_some_and(|i| {
                        v.iter().any(|ext| name[i + 1..].eq_ignore_ascii_case(ext))
                    })
                }
            }
            Self::Size(r) => sized(e.kind()) && r.contains(e.size() as i128),
            Self::Date(r) => r.contains(e.modified() as i128),
            Self::Created(r) => e.created() != NO_DATE && r.contains(e.created() as i128),
            // Duplicates are a property of a set of results, not of one entry.
            Self::Dupe(_) => false,
            Self::Empty => e.empty_folder(),
            Self::Parent { path, .. } => e.parent_path().as_deref() == Some(path.as_slice()),
            Self::Child { rows, .. } => e.row().is_some_and(|i| rows.get(i) == Some(&true)),
            Self::Content { needle, case } => {
                use std::os::unix::ffi::OsStrExt;
                e.kind() == Kind::File && {
                    let size = e.size();
                    let path = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(e.path()));
                    file_contains(&path, size, needle, *case, &mut Vec::new())
                }
            }
            Self::Fuzzy { needle, case, .. } => {
                if needle.too_short_for_fuzzy() {
                    return false;
                }
                let mut matcher = fuzzy_matcher(needle, *case);
                fuzzy_score(&mut matcher, &fuzzy_text(e.name(), *case)).is_some()
            }
        }
    }
    /// Terms evaluated after the others of an AND, on their results:
    /// reading files is slow, and duplicates are among those results.
    fn evaluated_last(&self) -> bool {
        matches!(self, Self::Content { .. } | Self::Dupe(_))
    }
    /// The `fuzzy:` terms whose scores rank a result (not those under `!`).
    /// Whether a term compares entries with each other across the index
    /// (`dupe:`, `child:`, `empty:`), so it must see one whole table rather
    /// than the saved table and a delta separately.
    fn needs_whole_table(&self) -> bool {
        match self {
            Self::And(v) | Self::Or(v) => v.iter().any(Self::needs_whole_table),
            Self::Not(x) => x.needs_whole_table(),
            Self::Dupe(_) | Self::Child { .. } | Self::Empty => true,
            _ => false,
        }
    }
    fn fuzzy_terms<'a>(&'a self, out: &mut Vec<(&'a Needle, bool)>) {
        match self {
            Self::And(v) | Self::Or(v) => v.iter().for_each(|x| x.fuzzy_terms(out)),
            Self::Fuzzy { needle, case, .. } if !needle.too_short_for_fuzzy() => {
                out.push((needle, *case));
            }
            _ => {}
        }
    }
    /// Gives every `fuzzy:` term its hits through the table's memo, scanning
    /// only an earlier needle's hits when it can. The lock is held only to
    /// look up and to store, never while scanning, so searches overlap.
    fn fill_fuzzy(&mut self, table: &Table, cancel: &dyn Fn() -> bool) -> Result<()> {
        match self {
            Self::And(v) | Self::Or(v) => {
                for x in v {
                    x.fill_fuzzy(table, cancel)?;
                }
            }
            Self::Not(x) => x.fill_fuzzy(table, cancel)?,
            Self::Fuzzy { needle, case, hits } if !needle.too_short_for_fuzzy() => {
                let memo = table.fuzzy_memo();
                let key = needle.bytes(*case).to_vec();
                let found = memo.lock().best(&key, *case);
                let bits = match found {
                    Some((bits, true)) => bits,
                    Some((within, false)) => {
                        Arc::new(fuzzy_bits(table, needle, *case, Some(&within), cancel)?)
                    }
                    None => Arc::new(fuzzy_bits(table, needle, *case, None, cancel)?),
                };
                memo.lock().remember(key, *case, bits.clone());
                *hits = Some(bits);
            }
            _ => {}
        }
        Ok(())
    }
}
/// Files have a size; folders carry the total of the files inside them.
fn sized(kind: Kind) -> bool {
    matches!(kind, Kind::File | Kind::Folder)
}
/// Whole-name match, ignoring case and accents.
fn name_is(name: &[u8], needle: &Needle) -> bool {
    name.eq_ignore_ascii_case(&needle.folded) || (!name.is_ascii() && fold(name) == *needle.folded)
}
/// One bit per table row.
#[derive(Clone)]
struct Bits {
    words: Vec<u64>,
    len: usize,
}
impl std::fmt::Debug for Bits {
    // A summary: printing every word of a 3.9M-row table is no help.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Bits({} of {})", self.count(), self.len)
    }
}
impl Bits {
    fn zeros(len: usize) -> Self {
        Self {
            words: vec![0; len.div_ceil(64)],
            len,
        }
    }
    fn ones(len: usize) -> Self {
        let mut bits = Self {
            words: vec![u64::MAX; len.div_ceil(64)],
            len,
        };
        bits.trim();
        bits
    }
    fn trim(&mut self) {
        if !self.len.is_multiple_of(64)
            && let Some(last) = self.words.last_mut()
        {
            *last &= (1_u64 << (self.len % 64)) - 1;
        }
    }
    fn set(&mut self, i: usize) {
        self.words[i / 64] |= 1 << (i % 64);
    }
    fn get(&self, i: usize) -> bool {
        self.words[i / 64] & (1 << (i % 64)) != 0
    }
    fn and(&mut self, other: &Self) {
        self.words
            .iter_mut()
            .zip(&other.words)
            .for_each(|(a, b)| *a &= b);
    }
    fn or(&mut self, other: &Self) {
        self.words
            .iter_mut()
            .zip(&other.words)
            .for_each(|(a, b)| *a |= b);
    }
    fn invert(&mut self) {
        self.words.iter_mut().for_each(|a| *a = !*a);
        self.trim();
    }
    /// Clears the rows set in `words` (the same layout: row `i` is bit
    /// `i % 64` of word `i / 64`), such as a delta's removed rows.
    fn and_not_words(&mut self, words: &[u64]) {
        self.words.iter_mut().zip(words).for_each(|(a, b)| *a &= !b);
    }
    fn count(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }
    fn is_empty(&self) -> bool {
        self.words.iter().all(|w| *w == 0)
    }
    fn ones_iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.words.iter().enumerate().flat_map(|(w, &word)| {
            let mut word = word;
            std::iter::from_fn(move || {
                (word != 0).then(|| {
                    let bit = word.trailing_zeros() as usize;
                    word &= word - 1;
                    w * 64 + bit
                })
            })
        })
    }
}

/// How common a byte is in file names; searches start from the rarest
/// byte of the needle so fewer candidate positions need checking.
fn commonness(b: u8) -> u8 {
    match b.to_ascii_lowercase() {
        b'q' | b'z' | b'x' | b'j' => 0,
        b'k' | b'v' => 1,
        b'w' | b'y' | b'b' | b'g' | b'f' | b'0'..=b'9' => 2,
        b'p' | b'h' | b'u' | b'm' | b'c' | b' ' => 3,
        b'd' | b'l' => 4,
        b'r' | b's' | b'n' | b'i' | b'o' => 5,
        b't' | b'a' | b'e' | b'.' | b'-' | b'_' => 6,
        _ => 1,
    }
}

/// Scans one buffer of back-to-back entries for `needle` and calls `found`
/// with the index of each entry that contains it. Hit positions map to
/// entries with one forward cursor, so the whole buffer is read once.
fn scan(
    buffer: &[u8],
    entries: usize,
    range: impl Fn(usize) -> (usize, usize),
    needle: &[u8],
    case: bool,
    cancel: &dyn Fn() -> bool,
    mut found: impl FnMut(usize),
) -> Result<()> {
    let n = needle.len();
    if n == 0 || entries == 0 {
        return Ok(());
    }
    let mut entry = 0;
    let mut skip_to = 0;
    let mut checks = 0_u32;
    let mut hit = |start: usize, found: &mut dyn FnMut(usize)| -> Option<usize> {
        // Advance to the entry holding `start`, then require the match to
        // end inside that same entry.
        while entry < entries {
            let (offset, end) = range(entry);
            if start < end {
                if start >= offset && start + n <= end {
                    found(entry);
                    return Some(end);
                }
                return None;
            }
            entry += 1;
        }
        None
    };
    if case {
        let finder = memchr::memmem::Finder::new(needle);
        let mut from = 0;
        while let Some(k) = finder.find(&buffer[from..]) {
            let start = from + k;
            checks += 1;
            if checks.is_multiple_of(65_536) && cancel() {
                bail!("Query cancelled");
            }
            from = hit(start, &mut found).unwrap_or(start + 1);
        }
    } else {
        let at = (0..n).min_by_key(|i| commonness(needle[*i])).unwrap_or(0);
        let (lower, upper) = (
            needle[at].to_ascii_lowercase(),
            needle[at].to_ascii_uppercase(),
        );
        for pos in memchr::memchr2_iter(lower, upper, buffer) {
            checks += 1;
            if checks.is_multiple_of(65_536) && cancel() {
                bail!("Query cancelled");
            }
            let Some(start) = pos.checked_sub(at) else {
                continue;
            };
            if start < skip_to
                || start + n > buffer.len()
                || !buffer[start..start + n].eq_ignore_ascii_case(needle)
            {
                continue;
            }
            if let Some(end) = hit(start, &mut found) {
                skip_to = end;
            }
        }
    }
    Ok(())
}

/// Runs `work` over `0..count` in chunks that up to `scan_threads()` threads
/// claim in turn, and gathers what it returns. Only the calling thread runs
/// `cancel` (it need not be `Sync`); the others see a stop flag it raises.
/// Work on one chunk of rows, given a "should I stop?" check.
type ChunkWork<'a, T> =
    dyn Fn(std::ops::Range<usize>, &dyn Fn() -> bool) -> Result<Vec<T>> + Sync + 'a;
fn parallel_chunks<T: Send>(
    count: usize,
    chunk: usize,
    cancel: &dyn Fn() -> bool,
    work: &ChunkWork<'_, T>,
) -> Result<Vec<T>> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    // No rows, no chunks: `work` may assume its range is not empty.
    if count == 0 {
        return Ok(Vec::new());
    }
    let threads = scan_threads().clamp(1, count.div_ceil(chunk).max(1));
    if threads == 1 {
        return work(0..count, cancel);
    }
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let run = |cancel: &dyn Fn() -> bool| -> Result<Vec<T>> {
        let stopping = || {
            let now = stop.load(Relaxed) || cancel();
            if now {
                stop.store(true, Relaxed);
            }
            now
        };
        let mut out = Vec::new();
        while !stop.load(Relaxed) {
            let start = next.fetch_add(chunk, Relaxed);
            if start >= count {
                break;
            }
            match work(start..count.min(start + chunk), &stopping) {
                Ok(found) => out.extend(found),
                Err(e) => {
                    stop.store(true, Relaxed);
                    return Err(e);
                }
            }
        }
        Ok(out)
    };
    std::thread::scope(|s| {
        let others: Vec<_> = (1..threads).map(|_| s.spawn(|| run(&|| false))).collect();
        let mut out = run(cancel);
        for other in others {
            let theirs = other.join().expect("scan thread panicked");
            out = match (out, theirs) {
                (Ok(mut a), Ok(b)) => {
                    a.extend(b);
                    Ok(a)
                }
                (Err(e), _) | (_, Err(e)) => Err(e),
            };
        }
        out
    })
}

/// Rows whose name contains `needle`: one pass over the shared names buffer
/// (in parallel slices of rows, whose names lie back to back) and, unless
/// `case:`, one over the folded names of non-ASCII rows.
fn name_hits(
    table: &Table,
    needle: &Needle,
    case: bool,
    whole: bool,
    cancel: &dyn Fn() -> bool,
) -> Result<Bits> {
    let (names, _, rows) = table.parts();
    let mut bits = Bits::zeros(rows.len());
    let range = |i: usize| {
        let (offset, len) = rows[i].name_range();
        (offset as usize, offset as usize + len as usize)
    };
    let found = parallel_chunks(rows.len(), 1 << 16, cancel, &|chunk, cancel| {
        // This slice of rows owns one slice of the buffer.
        let (base, _) = range(chunk.start);
        let (_, end) = range(chunk.end - 1);
        let mut hits = Vec::new();
        scan(
            &names[base..end],
            chunk.len(),
            |i| {
                let (start, stop) = range(chunk.start + i);
                (start - base, stop - base)
            },
            needle.bytes(case),
            case,
            cancel,
            |i| hits.push(chunk.start + i),
        )?;
        Ok(hits)
    })?;
    for i in found {
        bits.set(i);
    }
    if !case {
        let folded = table.folded();
        scan(
            &folded.bytes,
            folded.len(),
            |k| folded.range(k),
            &needle.folded,
            false,
            cancel,
            |k| bits.set(folded.rows[k] as usize),
        )?;
    }
    if whole {
        // Keep only the rows where an occurrence stands as a whole word.
        let hits: Vec<usize> = bits.ones_iter().collect();
        bits = Bits::zeros(rows.len());
        for i in hits {
            if contains(table.name(i), needle, case, true) {
                bits.set(i);
            }
        }
    }
    Ok(bits)
}

impl Expr {
    /// Evaluates the whole query over a table, one tight pass per term.
    fn eval(&self, table: &Table, cancel: &dyn Fn() -> bool) -> Result<Bits> {
        self.eval_within(table, None, cancel)
    }
    /// Like `eval`, but a term that reads files only looks at `candidates`.
    fn eval_within(
        &self,
        table: &Table,
        candidates: Option<&Bits>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Bits> {
        let len = table.len();
        let per_row = |test: &mut dyn FnMut(usize) -> bool| -> Result<Bits> {
            let mut bits = Bits::zeros(len);
            for i in 0..len {
                if i % 65_536 == 0 && cancel() {
                    bail!("Query cancelled");
                }
                if test(i) {
                    bits.set(i);
                }
            }
            Ok(bits)
        };
        Ok(match self {
            Self::All => Bits::ones(len),
            Self::And(terms) => {
                // Cheap terms first; terms that read files then only test
                // the rows those left.
                let (slow, fast): (Vec<&Expr>, Vec<&Expr>) =
                    terms.iter().partition(|t| t.evaluated_last());
                let mut bits = match fast.first() {
                    Some(first) => first.eval_within(table, candidates, cancel)?,
                    None => Bits::ones(len),
                };
                for term in fast.iter().skip(1) {
                    if bits.is_empty() {
                        break;
                    }
                    bits.and(&term.eval_within(table, candidates, cancel)?);
                }
                for term in slow {
                    if bits.is_empty() {
                        break;
                    }
                    bits.and(&term.eval_within(table, Some(&bits), cancel)?);
                }
                bits
            }
            Self::Or(terms) => {
                let mut bits = terms[0].eval_within(table, candidates, cancel)?;
                for term in &terms[1..] {
                    bits.or(&term.eval_within(table, candidates, cancel)?);
                }
                bits
            }
            Self::Not(term) => {
                let mut bits = term.eval_within(table, candidates, cancel)?;
                bits.invert();
                bits
            }
            Self::Content { needle, case } => {
                let mut bits = Bits::zeros(len);
                let mut buffer = Vec::new();
                let mut path = Vec::new();
                let rows: Vec<usize> = match candidates {
                    Some(c) => c.ones_iter().collect(),
                    None => (0..len).collect(),
                };
                for i in rows {
                    if cancel() {
                        bail!("Query cancelled");
                    }
                    let row = table.row(i);
                    if row.kind != Kind::File || row.size > CONTENT_MAX_BYTES {
                        continue;
                    }
                    table.write_path(i, &mut path);
                    use std::os::unix::ffi::OsStrExt;
                    let file = std::path::Path::new(std::ffi::OsStr::from_bytes(&path));
                    if file_contains(file, row.size, needle, *case, &mut buffer) {
                        bits.set(i);
                    }
                }
                bits
            }
            Self::Literal {
                needle,
                path: false,
                case,
                whole,
                ..
            } => name_hits(table, needle, *case, *whole, cancel)?,
            Self::Literal {
                needle,
                path: true,
                case,
                whole,
                dir_hits,
            } => {
                if *whole || needle.raw.contains(&b'/') {
                    // The match may cross the folder/name separator.
                    let mut scratch = Vec::new();
                    let mut cursor = DirCursor::default();
                    per_row(&mut |index| {
                        RowView {
                            table,
                            index,
                            scratch: &mut scratch,
                            cursor: &mut cursor,
                            built: false,
                        }
                        .path_contains(needle, *case, *whole, dir_hits)
                    })?
                } else {
                    // Without a '/', a match lies wholly in the folder or the name.
                    let mut bits = name_hits(table, needle, *case, false, cancel)?;
                    let (_, _, rows) = table.parts();
                    for (i, row) in rows.iter().enumerate() {
                        if row.dir != NO_DIR && dir_hits[row.dir as usize] {
                            bits.set(i);
                        }
                    }
                    bits
                }
            }
            Self::Text { regex, path: false } => per_row(&mut |i| regex.is_match(table.name(i)))?,
            Self::Text { regex, path: true } => {
                let mut scratch = Vec::new();
                let mut cursor = DirCursor::default();
                per_row(&mut |i| {
                    table.write_path_with(&mut cursor, i, &mut scratch);
                    regex.is_match(&scratch)
                })?
            }
            Self::Affix {
                needle,
                case,
                prefix,
            } => per_row(&mut |i| affix(table.name(i), needle, *case, *prefix))?,
            Self::Kind(kind) => per_row(&mut |i| table.row(i).kind == *kind)?,
            Self::Ext(extensions) => per_row(&mut |i| {
                table.row(i).kind == Kind::File && {
                    let name = table.name(i);
                    name.iter().rposition(|b| *b == b'.').is_some_and(|dot| {
                        extensions
                            .iter()
                            .any(|ext| name[dot + 1..].eq_ignore_ascii_case(ext))
                    })
                }
            })?,
            Self::Size(range) => per_row(&mut |i| {
                let row = table.row(i);
                sized(row.kind) && range.contains(row.size as i128)
            })?,
            Self::Date(range) => per_row(&mut |i| range.contains(table.row(i).modified as i128))?,
            Self::Created(range) => per_row(&mut |i| {
                let created = table.row(i).created;
                created != NO_DATE && range.contains(created as i128)
            })?,
            Self::Child { rows, .. } => per_row(&mut |i| rows.get(i) == Some(&true))?,
            Self::Dupe(by) => {
                let rows: Vec<usize> = match candidates {
                    Some(c) => c.ones_iter().collect(),
                    None => (0..len).collect(),
                };
                duplicates(table, rows, *by, cancel)?
            }
            Self::Empty => per_row(&mut |i| table.is_empty_folder(i))?,
            Self::Fuzzy { needle, case, hits } => match hits {
                Some(hits) => Bits::clone(hits),
                None => fuzzy_bits(table, needle, *case, None, cancel)?,
            },
            Self::Parent { dirs, .. } => per_row(&mut |i| {
                let dir = table.row(i).dir;
                dir != NO_DIR && dirs.get(dir as usize) == Some(&true)
            })?,
        })
    }
}
pub struct Query(Expr);
impl Query {
    /// The folded text of the positive literal terms (for highlighting
    /// matches in results); `case:` terms keep their case.
    pub fn highlight_terms(&self) -> Vec<Vec<u8>> {
        fn walk(expr: &Expr, out: &mut Vec<Vec<u8>>) {
            match expr {
                Expr::And(v) | Expr::Or(v) => v.iter().for_each(|x| walk(x, out)),
                Expr::Literal { needle, .. } | Expr::Affix { needle, .. } => {
                    out.push(needle.folded.to_vec())
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        walk(&self.0, &mut out);
        out.sort();
        out.dedup();
        out.retain(|t| !t.is_empty());
        out
    }
    /// Byte ranges of `name` that the query matched, sorted and merged, for
    /// highlighting: plain words wherever they occur (ignoring case and
    /// accents, as the search does) and the letters a `fuzzy:` term matched.
    /// Matching is done on the folded name and mapped back. A `fuzzy:` term
    /// with non-ASCII letters is not highlighted.
    pub fn name_ranges(&self, name: &str) -> Vec<(u32, u32)> {
        /// Marks the whole character of `name` that starts at byte `start`.
        fn mark(marks: &mut [bool], name: &str, start: usize) {
            if !name.is_char_boundary(start) || start >= name.len() {
                return;
            }
            let end = name[start..]
                .char_indices()
                .nth(1)
                .map_or(name.len(), |(i, _)| start + i);
            marks[start..end].iter_mut().for_each(|m| *m = true);
        }
        let (folded, offsets) = crate::fold::fold_with_offsets(name);
        let mut marks = vec![false; name.len()];
        // A folded byte maps back to the character it came from.
        let unfold = |at: usize| offsets.get(at).copied();
        for term in self.highlight_terms() {
            for hit in memchr::memmem::find_iter(&folded, &term) {
                for at in (hit..hit + term.len()).filter_map(unfold) {
                    mark(&mut marks, name, at);
                }
            }
        }
        let mut terms = Vec::new();
        self.0.fuzzy_terms(&mut terms);
        for (needle, case) in terms {
            if !needle.bytes(case).is_ascii() {
                continue;
            }
            // A word the name contains as typed is shown where it occurs,
            // not as letters scattered over the name.
            let haystack = if case { name.as_bytes() } else { &folded };
            let word = needle.bytes(case);
            let mut whole = false;
            for hit in memchr::memmem::find_iter(haystack, word) {
                whole = true;
                for at in hit..hit + word.len() {
                    if let Some(start) = if case { Some(at) } else { unfold(at) } {
                        mark(&mut marks, name, start);
                    }
                }
            }
            if whole {
                continue;
            }
            let mut matcher = fuzzy_matcher(needle, case);
            // `case:` compares the name as written; positions in it are its own.
            let text = if case { name.as_bytes() } else { &folded };
            let Ok(text) = std::str::from_utf8(text) else {
                continue;
            };
            if let Some(found) = matcher.match_one_indices(text, 0) {
                for at in found.indices {
                    let at = at as usize;
                    if let Some(start) = if case { Some(at) } else { unfold(at) } {
                        mark(&mut marks, name, start);
                    }
                }
            }
        }
        let mut ranges = Vec::new();
        let mut start = None;
        for (i, &m) in marks.iter().chain([&false]).enumerate() {
            match (m, start) {
                (true, None) => start = Some(i),
                (false, Some(s)) => {
                    ranges.push((s as u32, i as u32));
                    start = None;
                }
                _ => {}
            }
        }
        ranges
    }
    pub fn parse(input: &str) -> Result<Self> {
        Self::parse_mode(input, Mode::Exact)
    }
    /// `parse`, with plain words matching as `mode` says.
    pub fn parse_mode(input: &str, mode: Mode) -> Result<Self> {
        if input.len() > 4096 {
            bail!("Query exceeds 4096 bytes");
        }
        let tokens = lex(input)?;
        if tokens.is_empty() {
            return Ok(Self(Expr::All));
        }
        let mut p = Parser {
            tokens,
            pos: 0,
            depth: 0,
            mode,
        };
        let expr = p.and()?;
        if p.pos != p.tokens.len() {
            bail!("Unexpected closing >");
        }
        Ok(Self(expr))
    }
    pub fn matches(&self, entry: &Entry) -> bool {
        self.0.matches(&mut &*entry)
    }
}
/// Type filters: menu label, search macro (as in Everything) and the
/// extensions it stands for. Linux executables rarely have an extension,
/// so there is no executable filter.
pub const TYPE_FILTERS: &[(&str, &str, &str)] = &[
    (
        "Audio",
        "audio:",
        "aac;ac3;aif;aifc;aiff;amr;ape;au;flac;m4a;m4b;mid;midi;mka;mp2;mp3;mpc;oga;ogg;opus;ra;wav;wma;wv",
    ),
    (
        "Compressed",
        "zip:",
        "7z;ace;apk;arj;bz2;cab;cpio;deb;gz;iso;jar;lz;lz4;lzma;rar;rpm;tar;tbz2;tgz;txz;tzst;xz;z;zip;zst",
    ),
    (
        "Document",
        "doc:",
        "csv;doc;docm;docx;dot;dotx;epub;htm;html;key;md;numbers;odg;odp;ods;odt;pages;pdf;pps;ppsx;ppt;pptm;pptx;rtf;tex;txt;xls;xlsb;xlsm;xlsx;xps",
    ),
    (
        "Picture",
        "pic:",
        "arw;avif;bmp;cr2;cr3;dng;gif;heic;heif;ico;jfif;jpe;jpeg;jpg;jxl;nef;orf;png;psd;raf;raw;rw2;svg;tga;tif;tiff;webp;xcf",
    ),
    // No `ts`: MPEG transport streams have it, but on a computer used for
    // programming it is TypeScript (25,783 of one index's 27,597 matches).
    // `ext:ts` still finds either.
    (
        "Video",
        "video:",
        "3g2;3gp;asf;avi;flv;m2ts;m4v;mkv;mov;mp4;mpeg;mpg;mts;mxf;ogm;ogv;rm;rmvb;vob;webm;wmv",
    ),
];
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
pub enum Sort {
    #[default]
    Name,
    Path,
    Size,
    Modified,
    /// Folders first, then by extension, then by name.
    Type,
    Created,
    /// The number of entries inside a folder.
    Items,
    /// Best `fuzzy:` score first; ties in name order.
    Relevance,
}
/// How plain words match. Quoted text, wildcards and filters (`ext:`,
/// `path:`, `ww:`, ...) mean the same in every mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Everything-style: the name contains the word.
    #[default]
    Exact,
    /// The name contains the word's letters in order (`fuzzy:word`).
    Fuzzy,
    /// Either; under `Sort::Relevance` every exact match comes first.
    Both,
}
/// Added to the score of a row the query matches exactly, in `Mode::Both`:
/// more than any fuzzy score plus signals, so exact matches stay on top.
const EXACT_FIRST: i64 = 1 << 24;
/// The extension of a file name (after the last dot; none for `.hidden`).
pub fn extension(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|b| *b == b'.') {
        Some(i) if i > 0 => &name[i + 1..],
        _ => &[],
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    pub sort: Sort,
    pub descending: bool,
    pub limit: usize,
    pub offset: usize,
    /// Echoed in the response, so a client can drop answers to stale queries.
    #[serde(default)]
    pub id: Option<u64>,
    /// Also return each result's score, matched ranges and MIME type.
    #[serde(default)]
    pub details: bool,
    /// Over the socket: a newer request in the same session stops this one
    /// if it is still running (one session per search box, say).
    #[serde(default)]
    pub session: Option<String>,
    /// Plain words match fuzzily, as if each were a `fuzzy:` term; quoted
    /// text and filters (`ext:`, `path:`, ...) keep their meaning. The same
    /// as `mode: fuzzy`, kept for older clients.
    #[serde(default)]
    pub fuzzy: bool,
    /// How plain words match.
    #[serde(default)]
    pub mode: Mode,
    /// Under `Sort::Relevance`, favour files changed or opened recently
    /// (opened: from the desktop's records, see `recent`). Off ranks by the
    /// match and the path alone.
    #[serde(default = "yes")]
    pub recent: bool,
}
fn yes() -> bool {
    true
}
impl SearchRequest {
    /// `mode`, or `Mode::Fuzzy` when an older client set `fuzzy`.
    pub fn mode(&self) -> Mode {
        if self.fuzzy { Mode::Fuzzy } else { self.mode }
    }
}
impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            sort: Sort::Name,
            descending: false,
            limit: 1000,
            offset: 0,
            id: None,
            details: false,
            session: None,
            fuzzy: false,
            mode: Mode::Exact,
            recent: true,
        }
    }
}
/// What a client may show next to a result (`SearchRequest::details`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detail {
    /// The relevance score (`Sort::Relevance` orders by it): fuzzy match
    /// plus path signals. Higher is better; it can be negative.
    pub score: i64,
    /// Byte ranges of the name that the query matched, as `[start, end)`.
    pub ranges: Vec<(u32, u32)>,
    /// From the system's MIME database, by name; `inode/directory` for folders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SearchResponse {
    pub entries: Vec<Entry>,
    pub total: usize,
    pub generation: u64,
    pub elapsed_ms: f64,
    /// The request's `id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    /// One per entry, when the request asked for `details`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<Detail>,
}
/// Searches the index: the saved table, and the changes since it was saved
/// when there are any (`Snapshot::delta`). With changes, each part is searched
/// for the page's worth of results and the two lists are merged in the
/// requested order, so the saved table is never copied to apply them. The
/// few operators that compare entries across the index search one merged
/// table instead (built once per delta).
pub fn search(
    snapshot: &Snapshot,
    request: &SearchRequest,
    cancellation: Option<(&AtomicU64, u64)>,
) -> Result<SearchResponse> {
    let limit = request.limit.min(10_000);
    let Some(delta) = snapshot.delta.as_deref().filter(|d| !d.is_empty()) else {
        return search_one(
            snapshot,
            &snapshot.entries,
            None,
            request,
            (limit, false),
            cancellation,
        )
        .map(|(response, _)| response);
    };
    let started = std::time::Instant::now();
    if Query::parse_mode(&request.query, request.mode())?
        .0
        .needs_whole_table()
    {
        let whole = delta.merged(&snapshot.entries);
        return search_one(snapshot, whole, None, request, (limit, false), cancellation)
            .map(|(response, _)| response);
    }
    // Each part's best `offset + limit`, then one merge.
    let want = request.offset.saturating_add(limit);
    let window = SearchRequest {
        offset: 0,
        limit: want,
        ..request.clone()
    };
    let removed = Some(delta.removed_words());
    let (saved, saved_scores) = search_one(
        snapshot,
        &snapshot.entries,
        removed,
        &window,
        (want, true),
        cancellation,
    )?;
    let (added, added_scores) = search_one(
        snapshot,
        delta.added(),
        None,
        &window,
        (want, true),
        cancellation,
    )?;
    let total = saved.total + added.total;
    let with_details = |response: SearchResponse, scores: Vec<i64>| {
        let details = response
            .details
            .into_iter()
            .map(Some)
            .chain(std::iter::repeat(None));
        let scores = scores.into_iter().map(Some).chain(std::iter::repeat(None));
        response
            .entries
            .into_iter()
            .zip(details)
            .zip(scores)
            .map(|((entry, detail), score)| (entry, detail, score.unwrap_or(0)))
            .collect::<Vec<_>>()
    };
    let mut left = with_details(saved, saved_scores).into_iter().peekable();
    let mut right = with_details(added, added_scores).into_iter().peekable();
    let order = merge_order(request);
    let mut page = Vec::with_capacity(limit);
    let mut skipped = 0;
    while page.len() < limit {
        let next = match (left.peek(), right.peek()) {
            (Some(a), Some(b)) => {
                if order((&a.0, a.2), (&b.0, b.2)).is_le() {
                    left.next()
                } else {
                    right.next()
                }
            }
            (Some(_), None) => left.next(),
            (None, Some(_)) => right.next(),
            (None, None) => None,
        };
        let Some(next) = next else { break };
        if skipped < request.offset {
            skipped += 1;
            continue;
        }
        page.push(next);
    }
    let details = if request.details {
        page.iter()
            .filter_map(|(_, detail, _)| detail.clone())
            .collect()
    } else {
        Vec::new()
    };
    Ok(SearchResponse {
        entries: page.into_iter().map(|(entry, _, _)| entry).collect(),
        total,
        generation: snapshot.generation,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.,
        id: request.id,
        details,
    })
}

/// The order `search_one` gives each sort, for merging two of its pages:
/// the same keys, with path order where it breaks ties by row (rows are in
/// path order). `score` is the relevance score (other sorts ignore it).
fn merge_order(
    request: &SearchRequest,
) -> impl Fn((&Entry, i64), (&Entry, i64)) -> std::cmp::Ordering + '_ {
    use crate::table::{name_cmp, path_cmp};
    move |(a, score_a), (b, score_b)| {
        let path = || path_cmp(&a.path, &b.path);
        let order = match request.sort {
            Sort::Name => name_cmp(a.name(), b.name()).then_with(path),
            Sort::Path => path(),
            Sort::Size => a.size.cmp(&b.size).then_with(path),
            Sort::Modified => a.modified.cmp(&b.modified).then_with(path),
            Sort::Created => a.created.cmp(&b.created).then_with(path),
            Sort::Items => a.items.cmp(&b.items).then_with(path),
            Sort::Type => (a.kind != Kind::Folder)
                .cmp(&(b.kind != Kind::Folder))
                .then_with(|| {
                    let lower = |e: &Entry| extension(e.name()).to_ascii_lowercase();
                    lower(a).cmp(&lower(b))
                })
                .then_with(|| name_cmp(a.name(), b.name()))
                .then_with(path),
            Sort::Relevance => score_b
                .cmp(&score_a)
                .then_with(|| name_cmp(a.name(), b.name()))
                .then_with(path),
        };
        if request.descending {
            order.reverse()
        } else {
            order
        }
    }
}

/// One table's search: `removed` rows (a delta's) never match. Also returns
/// the relevance score of each result when ordering by relevance (for
/// merging pages), else nothing.
fn search_one(
    snapshot: &Snapshot,
    table: &Table,
    removed: Option<&[u64]>,
    request: &SearchRequest,
    (limit, scores): (usize, bool),
    cancellation: Option<(&AtomicU64, u64)>,
) -> Result<(SearchResponse, Vec<i64>)> {
    let started = std::time::Instant::now();
    let cancelled = || cancellation.is_some_and(|(a, n)| a.load(Ordering::Relaxed) != n);
    if cancelled() {
        bail!("Query cancelled");
    }
    let mode = request.mode();
    let mut query = Query::parse_mode(&request.query, mode)?;
    query.0.prepare(table);
    query.0.fill_fuzzy(table, &cancelled)?;
    let mut bits = match query.0 {
        Expr::All => None,
        _ => Some(query.0.eval(table, &cancelled)?),
    };
    if let Some(removed) = removed {
        let bits = bits.get_or_insert_with(|| Bits::ones(table.len()));
        bits.and_not_words(removed);
    }
    // Both: the rows the query matches read exactly, ranked above the
    // fuzzy-only ones (one more evaluation, only when the order needs it).
    let exact = if mode == Mode::Both
        && (request.sort == Sort::Relevance || request.details)
        && !matches!(query.0, Expr::All)
    {
        let mut exact = Query::parse_mode(&request.query, Mode::Exact)?;
        exact.0.prepare(table);
        exact.0.fill_fuzzy(table, &cancelled)?;
        Some(exact.0.eval(table, &cancelled)?)
    } else {
        None
    };
    let wanted = |i: usize| bits.as_ref().is_none_or(|b| b.get(i));
    let total = bits.as_ref().map_or(table.len(), Bits::count);
    let page: Vec<u32> = if total <= request.offset || limit == 0 {
        Vec::new()
    } else {
        match request.sort {
            // Rows are stored in path order and names have a cached order, so
            // these sorts walk an existing order and stop after one page.
            Sort::Name => {
                let order = table.name_order();
                let take = |order: &mut dyn Iterator<Item = u32>| -> Vec<u32> {
                    order
                        .filter(|i| wanted(*i as usize))
                        .skip(request.offset)
                        .take(limit)
                        .collect()
                };
                if request.descending {
                    take(&mut order.iter().rev().copied())
                } else {
                    take(&mut order.iter().copied())
                }
            }
            Sort::Path => {
                let rows = 0..table.len() as u32;
                let order: &mut dyn Iterator<Item = u32> = if request.descending {
                    &mut rows.rev()
                } else {
                    &mut { rows }
                };
                order
                    .filter(|i| wanted(*i as usize))
                    .skip(request.offset)
                    .take(limit)
                    .collect()
            }
            Sort::Relevance => {
                let mut terms = Vec::new();
                query.0.fuzzy_terms(&mut terms);
                let hits: Vec<u32> = match &bits {
                    Some(bits) => bits.ones_iter().map(|i| i as u32).collect(),
                    None => (0..table.len() as u32).collect(),
                };
                // Only hits are scored: the other terms already ruled the rest
                // out. Each term scores them in one parallel pass, reading the
                // folded copy of non-ASCII names rather than folding again.
                let mut scored: Vec<(i64, u32)> = hits.iter().map(|&i| (0, i)).collect();
                let folded = table.folded();
                for (needle, case) in terms {
                    let text = |k: usize| fuzzy_row_text(table, folded, hits[k], case);
                    let matcher = fuzzy_matcher(needle, case);
                    for (k, score) in fuzzy_scan(&matcher, hits.len(), &text, &cancelled)? {
                        scored[k].0 += i64::from(score);
                    }
                }
                let now = match snapshot.scanned_at {
                    0 => crate::index::now() as i64,
                    at => at as i64,
                };
                let signals = Signals::new(table, now, request.recent);
                // Large hit sets (short queries) are scored on all threads.
                let part = scored.len().div_ceil(scan_threads()).max(1 << 14);
                std::thread::scope(|s| {
                    for chunk in scored.chunks_mut(part) {
                        let (signals, exact) = (&signals, exact.as_ref());
                        s.spawn(move || {
                            for (score, row) in chunk {
                                let row = *row as usize;
                                *score += signals.of(table, row);
                                if exact.is_some_and(|e| e.get(row)) {
                                    *score += EXACT_FIRST;
                                }
                            }
                        });
                    }
                });
                let compare = |a: &(i64, u32), b: &(i64, u32)| {
                    let order =
                        b.0.cmp(&a.0)
                            .then_with(|| {
                                crate::table::name_cmp(
                                    table.name(a.1 as usize),
                                    table.name(b.1 as usize),
                                )
                            })
                            .then(a.1.cmp(&b.1));
                    if request.descending {
                        order.reverse()
                    } else {
                        order
                    }
                };
                let needed = request.offset.saturating_add(limit).min(total);
                if scored.len() > 65_536 {
                    // Many hits share a score, so comparing names would cost
                    // most of the query. Like fzf, pack the order into one
                    // integer instead: score, then the position in the cached
                    // name order (`name_cmp`, ties by row, as `compare`).
                    let order = table.name_order();
                    let mut rank = vec![0u32; table.len()];
                    for (position, &row) in order.iter().enumerate() {
                        rank[row as usize] = position as u32;
                    }
                    // Inverting every bit reverses the order for `descending`.
                    let flip = if request.descending { u64::MAX } else { 0 };
                    let mut keys: Vec<u64> = scored
                        .iter()
                        .map(|&(score, row)| {
                            // Signed scores to unsigned in the same order,
                            // highest first.
                            let score = score.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
                            let high = u32::MAX - ((score as i32 as u32) ^ 0x8000_0000);
                            let key = (u64::from(high) << 32) | u64::from(rank[row as usize]);
                            key ^ flip
                        })
                        .collect();
                    if needed < keys.len() {
                        keys.select_nth_unstable(needed);
                        keys.truncate(needed);
                    }
                    keys.sort_unstable();
                    keys.into_iter()
                        .skip(request.offset)
                        .take(limit)
                        .map(|key| order[((key ^ flip) as u32) as usize])
                        .collect()
                } else {
                    if needed < scored.len() {
                        scored.select_nth_unstable_by(needed, compare);
                        scored.truncate(needed);
                    }
                    scored.sort_unstable_by(compare);
                    scored
                        .into_iter()
                        .skip(request.offset)
                        .take(limit)
                        .map(|(_, i)| i)
                        .collect()
                }
            }
            Sort::Size | Sort::Modified | Sort::Type | Sort::Created | Sort::Items => {
                let mut hits: Vec<u32> = match &bits {
                    Some(bits) => bits.ones_iter().map(|i| i as u32).collect(),
                    None => (0..table.len() as u32).collect(),
                };
                // Item counts live in a side table; a dense copy keeps each
                // comparison a plain lookup.
                let items = matches!(request.sort, Sort::Items).then(|| table.item_counts());
                let key = |i: &u32| {
                    let row = table.row(*i as usize);
                    match request.sort {
                        Sort::Size => row.size as i128,
                        Sort::Created => row.created as i128,
                        Sort::Items => items.as_ref().map_or(0, |c| i128::from(c[*i as usize])),
                        _ => row.modified as i128,
                    }
                };
                let by_type = |a: &u32, b: &u32| {
                    let (a, b) = (*a as usize, *b as usize);
                    let folder = |i: usize| table.row(i).kind != Kind::Folder;
                    let lower =
                        |i: usize| extension(table.name(i)).iter().map(u8::to_ascii_lowercase);
                    folder(a)
                        .cmp(&folder(b))
                        .then_with(|| lower(a).cmp(lower(b)))
                        .then_with(|| crate::table::name_cmp(table.name(a), table.name(b)))
                };
                let compare = |a: &u32, b: &u32| {
                    let order = if request.sort == Sort::Type {
                        by_type(a, b)
                    } else {
                        key(a).cmp(&key(b))
                    }
                    .then(a.cmp(b));
                    if request.descending {
                        order.reverse()
                    } else {
                        order
                    }
                };
                // Only order the requested prefix; sorting every match to show
                // one page wastes both latency and CPU.
                let needed = request.offset.saturating_add(limit).min(total);
                if needed < hits.len() {
                    hits.select_nth_unstable_by(needed, compare);
                    hits.truncate(needed);
                }
                hits.sort_unstable_by(compare);
                hits.into_iter().skip(request.offset).take(limit).collect()
            }
        }
    };
    let details = if request.details {
        details(
            &query,
            snapshot,
            table,
            &page,
            request.recent,
            exact.as_ref(),
        )
    } else {
        Vec::new()
    };
    let scores = if scores && request.sort == Sort::Relevance {
        relevance(
            &query,
            snapshot,
            table,
            &page,
            request.recent,
            exact.as_ref(),
        )
    } else {
        Vec::new()
    };
    Ok((
        SearchResponse {
            entries: page.into_iter().map(|i| table.entry(i as usize)).collect(),
            total,
            generation: snapshot.generation,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.,
            id: request.id,
            details,
        },
        scores,
    ))
}

/// The relevance score of each row of a page, as `Sort::Relevance` orders
/// by it (the score in `details`, without its ranges and MIME type).
fn relevance(
    query: &Query,
    snapshot: &Snapshot,
    table: &Table,
    page: &[u32],
    recent: bool,
    exact: Option<&Bits>,
) -> Vec<i64> {
    let mut terms = Vec::new();
    query.0.fuzzy_terms(&mut terms);
    let mut matchers: Vec<_> = terms
        .iter()
        .map(|&(needle, case)| (fuzzy_matcher(needle, case), case))
        .collect();
    let now = match snapshot.scanned_at {
        0 => crate::index::now() as i64,
        at => at as i64,
    };
    let signals = Signals::new(table, now, recent);
    page.iter()
        .map(|&row| {
            let row = row as usize;
            let name = table.name(row);
            let fuzzy: i64 = matchers
                .iter_mut()
                .filter_map(|(m, case)| fuzzy_score(m, &fuzzy_text(name, *case)))
                .map(i64::from)
                .sum();
            let first = if exact.is_some_and(|e| e.get(row)) {
                EXACT_FIRST
            } else {
                0
            };
            fuzzy + signals.of(table, row) + first
        })
        .collect()
}

/// The score, matched ranges and MIME type of each row of a page; the score
/// is what `Sort::Relevance` orders by (`recent`, and `exact` in Both mode).
fn details(
    query: &Query,
    snapshot: &Snapshot,
    table: &Table,
    page: &[u32],
    recent: bool,
    exact: Option<&Bits>,
) -> Vec<Detail> {
    let mut terms = Vec::new();
    query.0.fuzzy_terms(&mut terms);
    let mut matchers: Vec<_> = terms
        .iter()
        .map(|&(needle, case)| (fuzzy_matcher(needle, case), case))
        .collect();
    let now = match snapshot.scanned_at {
        0 => crate::index::now() as i64,
        at => at as i64,
    };
    let signals = Signals::new(table, now, recent);
    page.iter()
        .map(|&row| {
            let row = row as usize;
            let name = table.name(row);
            let fuzzy: i64 = matchers
                .iter_mut()
                .filter_map(|(m, case)| fuzzy_score(m, &fuzzy_text(name, *case)))
                .map(i64::from)
                .sum();
            let mime = match table.row(row).kind {
                Kind::Folder => Some("inode/directory".to_owned()),
                Kind::Link => Some("inode/symlink".to_owned()),
                _ => crate::mime::by_name(name).map(str::to_owned),
            };
            let first = if exact.is_some_and(|e| e.get(row)) {
                EXACT_FIRST
            } else {
                0
            };
            Detail {
                score: fuzzy + signals.of(table, row) + first,
                // Ranges are byte offsets, so only for names that are text.
                ranges: std::str::from_utf8(name)
                    .map_or_else(|_| Vec::new(), |n| query.name_ranges(n)),
                mime,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Entry;

    /// The fast table evaluator must agree with the simple per-entry check.
    #[test]
    fn table_evaluation_matches_per_entry_evaluation() {
        let names = [
            "/data/Projects/src/main.rs",
            "/data/Projects/src/lib.RS",
            "/data/Projects/README.md",
            "/data/Projects/readme-old.txt",
            "/data/Projects/notes/abab.txt",
            "/data/Projects/notes/aba",
            "/data/photos/IMG_0001.JPG",
            "/data/photos/a b c.png",
            "/data/photos/source map.json",
            "/data/x.json",
            "/data",
            "/srcfiles/thing",
            "/",
            "/data/Projects/Știință.txt",
            "/data/photos/École/été.jpg",
            "/data/photos/École",
            "/data/Übung/straße.txt",
        ];
        let entries: Vec<Entry> = names
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let kind = if p.ends_with("Projects")
                    || p.ends_with("École")
                    || *p == "/data"
                    || *p == "/"
                {
                    Kind::Folder
                } else {
                    Kind::File
                };
                Entry::new(
                    p.as_bytes().to_vec(),
                    kind,
                    (i as u64) << 20,
                    1_700_000_000 + i as i64,
                )
            })
            .collect();
        let table = Table::from_entries(entries);
        let materialized = table.entries();
        for query in [
            "",
            "a",
            "aba",
            "abab",
            "ab",
            "readme",
            "case:readme",
            "case:README",
            "md",
            "*.json",
            "*.JSON",
            "case:*.JSON",
            "main*",
            "*a*",
            "*.rs",
            "ext:rs",
            "pic:",
            "doc: | zip:",
            "file:",
            "folder:",
            "path:src",
            "path:src/",
            "path:/src",
            "path:projects/src/m",
            "s/m",
            "path:data",
            "!a",
            "a | json",
            "<a json> | readme",
            "size:>4mb",
            "a?c",
            "regex:^lib",
            "path:regex:^/data/p",
            "dm:2023-11-14",
            "dc:2023-11-14",
            "photos/",
            "sourc",
            "stiinta",
            "ȘTIINȚĂ",
            "ecole",
            "path:ecole",
            "path:école/",
            "ete",
            "strasse",
            "ss*",
            "*ta.txt",
            "case:Știință",
            "wholeword:main",
            "ww:mai",
            "ww:path:src",
            "ww:data/Projects",
            "parent:/data/photos/",
            "infolder:/data",
            "size:>4mb",
            "folder: size:>0",
            "fuzzy:mrs",
            "fuzzy:rdm",
            "fuzzy:RDM",
            "case:fuzzy:RDM",
            "case:fuzzy:rdm",
            "fuzzy:stnt",
            "fuzzy:ȘTIINȚĂ",
            "case:fuzzy:Știință",
            "fuzzy:ete",
            "fuzzy:zzz",
            "!fuzzy:rdm",
            "fuzzy:img jpg",
            "fuzzy:md | fuzzy:json",
            "fuzzy:st ext:txt",
            "fuzzy:s",
            "!fuzzy:s",
            "fuzzy:",
        ] {
            let mut q = Query::parse(query).unwrap();
            q.0.prepare(&table);
            let bits = q.0.eval(&table, &|| false).unwrap();
            for (i, entry) in materialized.iter().enumerate() {
                assert_eq!(
                    bits.get(i),
                    q.matches(entry),
                    "query {query:?} on {:?}",
                    entry.display_path()
                );
            }
        }
    }

    #[test]
    fn parallel_exact_scan_matches_each_entry_across_chunks() {
        // Over three 65,536-row chunks; names vary so hits fall at chunk
        // edges too, and some are accented (the folded pass).
        let words = ["Readme.md", "notes", "readme-old.txt", "Café-readme", "zz"];
        let entries = (0..200_000)
            .map(|i| {
                let path = format!("/d/{}/{}{i}", i % 113, words[i % words.len()]);
                Entry::new(path.into_bytes(), Kind::File, 1, 1)
            })
            .collect();
        let table = Table::from_entries(entries);
        let mut query = Query::parse("readme").unwrap();
        query.0.prepare(&table);
        let bits = query.0.eval(&table, &|| false).unwrap();
        // The bitset scan against the per-entry matcher, row by row.
        let want: Vec<usize> = (0..table.len())
            .filter(|&i| query.matches(&table.entry(i)))
            .collect();
        let got: Vec<usize> = bits.ones_iter().collect();
        assert_eq!(got.len(), 120_000);
        assert_eq!(got, want);
    }

    #[test]
    fn fuzzy_mode_makes_plain_words_fuzzy_and_leaves_the_rest() {
        let kinds = |q: &str| -> Vec<&'static str> {
            let expr = Query::parse_mode(q, Mode::Fuzzy).unwrap().0;
            let one = |e: &Expr| match e {
                Expr::Fuzzy { .. } => "fuzzy",
                Expr::Literal { .. } => "exact",
                Expr::Ext(_) => "ext",
                Expr::Not(_) => "not",
                _ => "other",
            };
            match &expr {
                Expr::And(v) => v.iter().map(one).collect(),
                e => vec![one(e)],
            }
        };
        assert_eq!(kinds("lnotes"), ["fuzzy"]);
        assert_eq!(kinds("lnotes ext:md"), ["fuzzy", "ext"]);
        // Quoted text, paths and whole words stay exact.
        assert_eq!(kinds("\"exact name\""), ["exact"]);
        assert_eq!(kinds("docs/ lnotes"), ["exact", "fuzzy"]);
        assert_eq!(kinds("ww:notes"), ["exact"]);
        assert_eq!(kinds("!tmp"), ["not"]);
        // Without the mode, plain words are exact as always.
        assert!(matches!(
            Query::parse("lnotes").unwrap().0,
            Expr::Literal { .. }
        ));
    }

    #[test]
    fn match_ranges_cover_words_and_fuzzy_letters() {
        let ranges = |q: &str, name: &str| Query::parse(q).unwrap().name_ranges(name);
        // A plain word, ignoring case.
        assert_eq!(ranges("notes", "Learning-Notes.md"), [(9, 14)]);
        // A plain word on an accented name covers whole characters.
        assert_eq!(ranges("stiinta", "Știință.txt"), [(0, 10)]);
        // Fuzzy letters land on the characters they matched, in order.
        let name = "learning-notes.md";
        let got = ranges("fuzzy:lnts", name);
        let letters: String = got
            .iter()
            .map(|&(s, e)| &name[s as usize..e as usize])
            .collect();
        assert_eq!(letters, "lnts");
        // Accented: `s` and `t` of `stnt` map back onto Ș and ț (2 bytes each).
        let name = "Știință";
        let got = ranges("fuzzy:stnt", name);
        let picked: String = got
            .iter()
            .map(|&(s, e)| &name[s as usize..e as usize])
            .collect();
        assert_eq!(picked.chars().count(), 4, "{got:?}");
        assert!(
            got.iter()
                .all(|&(s, e)| name.is_char_boundary(s as usize)
                    && name.is_char_boundary(e as usize))
        );
        // Nothing matched, nothing marked.
        assert!(ranges("zzz", "notes.md").is_empty());
    }

    #[test]
    fn details_come_only_when_asked_with_the_id() {
        let entries = vec![
            Entry::new(b"/r/docs".to_vec(), Kind::Folder, 0, 1),
            Entry::new(b"/r/docs/notes.md".to_vec(), Kind::File, 1, 1),
        ];
        let snapshot = Snapshot {
            entries: Table::from_entries(entries).into(),
            ..Default::default()
        };
        let mut request = SearchRequest {
            query: "o".into(),
            id: Some(41),
            ..Default::default()
        };
        let plain = search(&snapshot, &request, None).unwrap();
        assert_eq!(plain.id, Some(41));
        assert!(plain.details.is_empty());
        request.details = true;
        let rich = search(&snapshot, &request, None).unwrap();
        assert_eq!(rich.details.len(), rich.entries.len());
        let folder = rich
            .entries
            .iter()
            .position(|e| e.name() == b"docs")
            .unwrap();
        assert_eq!(
            rich.details[folder].mime.as_deref(),
            Some("inode/directory")
        );
        assert_eq!(rich.details[folder].ranges, [(1, 2)]);
    }

    #[test]
    fn relevance_prefers_shallow_recent_and_clean_paths() {
        let now = 1_800_000_000;
        let entry = |path: &str, age_days: i64| {
            Entry::new(
                path.as_bytes().to_vec(),
                Kind::File,
                1,
                now - age_days * 86_400,
            )
        };
        // The same name everywhere, so the fuzzy scores are equal.
        let entries = vec![
            entry("/r/a/b/c/d/notes.md", 400),
            entry("/r/notes.md", 400),
            entry("/r/x/notes.md", 1),
            entry("/r/x/node_modules/pkg/notes.md", 1),
            entry("/r/.Trash-1000/files/notes.md", 1),
        ];
        let snapshot = Snapshot {
            entries: Table::from_entries(entries).into(),
            scanned_at: now as u64,
            ..Default::default()
        };
        let paths = |query: &str| -> Vec<String> {
            let request = SearchRequest {
                query: query.into(),
                sort: Sort::Relevance,
                ..Default::default()
            };
            search(&snapshot, &request, None)
                .unwrap()
                .entries
                .iter()
                .map(|e| e.display_path())
                .collect()
        };
        let expected = [
            // Recent, two folders down (+29 - 6) beats old in one (-3).
            "/r/x/notes.md",
            "/r/notes.md",
            "/r/a/b/c/d/notes.md",
            // Inside a noise folder: last, however recent.
            "/r/.Trash-1000/files/notes.md",
            "/r/x/node_modules/pkg/notes.md",
        ];
        assert_eq!(paths("fuzzy:notes"), expected);
        // Without fuzzy terms, relevance is the signals alone.
        assert_eq!(paths("notes"), expected);
    }

    #[test]
    fn fuzzy_terms_rank_by_relevance() {
        let entries = [
            "/p/scripts/fm-fzf",
            "/p/firmware/fmt-fuzz.c",
            "/p/a/fmfzf.txt",
            "/p/Știință.txt",
            "/p/readme.md",
        ]
        .iter()
        .map(|p| Entry::new(p.as_bytes().to_vec(), Kind::File, 1, 1_700_000_000))
        .collect();
        let snapshot = Snapshot {
            entries: Table::from_entries(entries).into(),
            ..Default::default()
        };
        let names = |query: &str| -> Vec<String> {
            let request = SearchRequest {
                query: query.into(),
                sort: Sort::Relevance,
                ..Default::default()
            };
            search(&snapshot, &request, None)
                .unwrap()
                .entries
                .iter()
                .map(|e| String::from_utf8_lossy(e.name()).into_owned())
                .collect()
        };
        // A contiguous match outranks one with a gap; non-matches are left out.
        assert_eq!(names("fuzzy:fmfzf"), ["fmfzf.txt", "fm-fzf"]);
        assert_eq!(names("fuzzy:stnt"), ["Știință.txt"]);
        // Under 2 characters: no error while typing, and no results.
        assert!(names("fuzzy:").is_empty());
        assert!(names("fuzzy:e").is_empty());
        assert!(names("fuzzy:ș").is_empty());
        assert_eq!(names("fuzzy:șț"), ["Știință.txt"]);
        assert!(Query::parse("path:fuzzy:xy").is_err());
    }

    #[test]
    fn parallel_fuzzy_pages_match_a_brute_force_ranking() {
        // Enough rows for many scan batches and for the packed-key ordering
        // (`et`: over 65,536 hits; `nte`: under). Names repeat, need folding,
        // or differ only in case, accents or numbers, where `name_cmp` falls
        // back to bytes and then rows.
        let words = [
            "note", "Netbook", "été", "settings", "beta", "zzz", "Note", "NOTE", "nöte", "notE",
            "note2", "note10",
        ];
        let entries = (0..80_000)
            .map(|i| {
                let path = format!("/d/{}/{}-{}.txt", i % 97, words[i % words.len()], i % 5_000);
                Entry::new(path.into_bytes(), Kind::File, 1, 1_700_000_000)
            })
            .collect();
        let snapshot = Snapshot {
            entries: Table::from_entries(entries).into(),
            ..Default::default()
        };
        let table = &snapshot.entries;
        for (needle, descending) in [
            ("et", false),
            ("et", true),
            ("nte", false),
            ("nte", true),
            ("ntbk", false),
        ] {
            let mut matcher = fuzzy_matcher(&Needle::new(needle), false);
            let mut expected: Vec<(u16, usize)> = (0..table.len())
                .filter_map(|i| {
                    let score = fuzzy_score(&mut matcher, &fuzzy_text(table.name(i), false))?;
                    Some((score, i))
                })
                .collect();
            expected.sort_by(|a, b| {
                let order = b.0.cmp(&a.0).then_with(|| {
                    crate::table::name_cmp(table.name(a.1), table.name(b.1)).then(a.1.cmp(&b.1))
                });
                if descending { order.reverse() } else { order }
            });
            let request = SearchRequest {
                query: format!("fuzzy:{needle}"),
                sort: Sort::Relevance,
                descending,
                offset: 50,
                limit: 100,
                ..Default::default()
            };
            let response = search(&snapshot, &request, None).unwrap();
            assert_eq!(response.total, expected.len(), "{needle}");
            let want: Vec<Vec<u8>> = expected[50..150]
                .iter()
                .map(|&(_, i)| table.path(i))
                .collect();
            let got: Vec<Vec<u8>> = response.entries.iter().map(|e| e.path.to_vec()).collect();
            assert_eq!(got, want, "{needle} descending={descending}");
        }
    }

    #[test]
    fn fuzzy_cache_gives_the_same_results_as_a_full_scan() {
        let words = [
            "learning-notes",
            "LNotes",
            "lemon",
            "été-noté",
            "notes",
            "zzz",
        ];
        let snapshot_of = |table: Table| Snapshot {
            entries: table.into(),
            ..Default::default()
        };
        let entries = (0..20_000)
            .map(|i| {
                let path = format!("/d/{}/{}-{i}.md", i % 13, words[i % words.len()]);
                Entry::new(path.into_bytes(), Kind::File, 1, 1_700_000_000)
            })
            .collect();
        let snapshot = snapshot_of(Table::from_entries(entries));
        let check = |snapshot: &Snapshot, query: &str| {
            let request = SearchRequest {
                query: query.into(),
                sort: Sort::Relevance,
                limit: 10_000,
                ..Default::default()
            };
            let paths = |r: SearchResponse| -> Vec<Box<[u8]>> {
                r.entries.into_iter().map(|e| e.path).collect()
            };
            // A copy of the table starts with an empty memo: a full scan.
            let full = search(
                &snapshot_of(Table::clone(&snapshot.entries)),
                &request,
                None,
            )
            .unwrap();
            let cached = search(snapshot, &request, None).unwrap();
            assert_eq!(cached.total, full.total, "{query}");
            assert_eq!(paths(cached), paths(full), "{query}");
        };
        // Typing, backspacing, case, accents, negation and OR, and needles with
        // punctuation and digits (frizbee takes them literally, as letters).
        for query in [
            "fuzzy:.m",
            "fuzzy:.md",
            "fuzzy:-1",
            "fuzzy:-12",
            "fuzzy:-12.",
            "fuzzy:!l",
            "fuzzy:!ln",
            "fuzzy:^l",
            "fuzzy:^ln",
            "fuzzy:'n",
            "fuzzy:'no",
            "fuzzy:l",
            "fuzzy:ln",
            "fuzzy:lno",
            "fuzzy:lnot",
            "fuzzy:lnotes",
            "fuzzy:lnot",
            "fuzzy:ln",
            "case:fuzzy:LN",
            "case:fuzzy:LNo",
            "fuzzy:et",
            "fuzzy:été",
            "fuzzy:étén",
            "!fuzzy:lno",
            "fuzzy:nt | fuzzy:ntz",
            "fuzzy:ntz",
        ] {
            check(&snapshot, query);
        }
        let memo = |s: &Snapshot| s.entries.fuzzy_memo().lock().recent.len();
        assert_eq!(memo(&snapshot), FuzzyCache::KEEP);
        assert_eq!(memo(&snapshot_of(Table::clone(&snapshot.entries))), 0);
    }

    #[test]
    fn bits_tail_and_iteration() {
        let mut bits = Bits::ones(70);
        assert_eq!(bits.count(), 70);
        bits.invert();
        assert!(bits.is_empty());
        bits.set(3);
        bits.set(69);
        assert_eq!(bits.ones_iter().collect::<Vec<_>>(), [3, 69]);
    }

    #[test]
    fn date_words_and_periods() {
        use chrono::{Datelike, Local, NaiveDate, TimeZone};
        let at = |y, m, d| {
            Local
                .from_local_datetime(
                    &NaiveDate::from_ymd_opt(y, m, d)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap(),
                )
                .earliest()
                .unwrap()
                .timestamp() as i128
        };
        assert_eq!(date("2026").unwrap(), (at(2026, 1, 1), at(2027, 1, 1) - 1));
        assert_eq!(
            date("2024-02").unwrap(),
            (at(2024, 2, 1), at(2024, 3, 1) - 1)
        );
        assert_eq!(
            date("2026-10-15").unwrap(),
            (at(2026, 10, 15), at(2026, 10, 16) - 1)
        );
        let today = Local::now().date_naive();
        let now = Local::now().timestamp() as i128;
        let (start, end) = date("today").unwrap();
        assert!(start <= now && now <= end);
        for word in ["thisweek", "thismonth", "THISYEAR"] {
            let (start, end) = date(word).unwrap();
            assert!(start <= now && now <= end, "{word}");
        }
        let (week_start, _) = date("thisweek").unwrap();
        assert_eq!(date("lastweek").unwrap().1, week_start - 1);
        let (month_start, _) = date("thismonth").unwrap();
        assert_eq!(date("lastmonth").unwrap().1, month_start - 1);
        assert_eq!(date("lastyear").unwrap().0, at(today.year() - 1, 1, 1));
        let (start, end) = date("last7days").unwrap();
        assert!(
            (end - start - 7 * 86400).abs() <= 3600,
            "a DST change shifts by an hour at most"
        );
        assert!((end - now).abs() <= 2);
        assert!(date("past2hours").unwrap().0 >= now - 2 * 3600 - 2);
        for bad in ["lastfortnight", "last7", "2026-13", "20261", "someday"] {
            assert!(date(bad).is_err(), "{bad}");
        }
        // Periods combine with comparisons and ranges.
        let q = Query::parse("dm:>=thismonth").unwrap();
        let recent = Entry::new(b"/a".to_vec(), Kind::File, 1, now as i64);
        let old = Entry::new(b"/b".to_vec(), Kind::File, 1, (month_start - 1) as i64);
        assert!(q.matches(&recent) && !q.matches(&old));
        assert!(Query::parse("dc:2025..lastmonth").is_ok());
    }
}

#[cfg(test)]
mod mode_tests {
    use super::*;
    use crate::index::Entry;

    fn snapshot(paths: &[(&str, i64)], now: i64) -> Snapshot {
        let entries = paths
            .iter()
            .map(|(p, age_days)| {
                Entry::new(
                    p.as_bytes().to_vec(),
                    Kind::File,
                    1,
                    now - age_days * 86_400,
                )
            })
            .collect();
        Snapshot {
            entries: Table::from_entries(entries).into(),
            scanned_at: now as u64,
            ..Default::default()
        }
    }
    fn names(snapshot: &Snapshot, request: SearchRequest) -> Vec<String> {
        search(snapshot, &request, None)
            .unwrap()
            .entries
            .iter()
            .map(|e| e.display_name())
            .collect()
    }

    #[test]
    fn both_mode_puts_every_exact_match_before_fuzzy_ones() {
        let now = 1_800_000_000;
        // The fuzzy-only names are shallower and newer, so without the
        // exact-first rule they would win.
        let s = snapshot(
            &[
                ("/r/a/b/c/lnotes-old.txt", 400),
                ("/r/a/b/c/my-lnotes.md", 400),
                ("/r/learning-notes.md", 0),
                ("/r/linux-notes.rst", 0),
                ("/r/readme.md", 0),
            ],
            now,
        );
        let request = |mode| SearchRequest {
            query: "lnotes".into(),
            sort: Sort::Relevance,
            mode,
            ..Default::default()
        };
        let both = names(&s, request(Mode::Both));
        assert_eq!(both.len(), 4);
        let mut exact: Vec<_> = both[..2].to_vec();
        exact.sort();
        assert_eq!(exact, ["lnotes-old.txt", "my-lnotes.md"]);
        // Exact finds only the two; fuzzy finds all four, the new ones first.
        assert_eq!(names(&s, request(Mode::Exact)).len(), 2);
        let fuzzy = names(&s, request(Mode::Fuzzy));
        assert_eq!(fuzzy.len(), 4);
        assert!(fuzzy[0] == "learning-notes.md" || fuzzy[0] == "linux-notes.rst");
        // A one-letter word: too short for fuzzy, still found exactly.
        let one = SearchRequest {
            query: "x".into(),
            sort: Sort::Relevance,
            mode: Mode::Both,
            ..Default::default()
        };
        assert_eq!(names(&s, one), ["linux-notes.rst", "lnotes-old.txt"]);
        // An old client's `fuzzy: true` still means fuzzy.
        let old = SearchRequest {
            fuzzy: true,
            ..request(Mode::Exact)
        };
        assert_eq!(names(&s, old).len(), 4);
    }

    #[test]
    fn recent_toggle_turns_the_time_signals_on_and_off() {
        let now = 1_800_000_000;
        let s = snapshot(&[("/r/a-old.md", 400), ("/r/b-new.md", 0)], now);
        let request = |recent| SearchRequest {
            query: "md".into(),
            sort: Sort::Relevance,
            recent,
            ..Default::default()
        };
        assert_eq!(names(&s, request(true)), ["b-new.md", "a-old.md"]);
        // Off: equal scores, so name order.
        assert_eq!(names(&s, request(false)), ["a-old.md", "b-new.md"]);
    }

    #[test]
    fn recently_opened_rows_get_their_bonus() {
        let now = 1_800_000_000;
        let s = snapshot(&[("/r/a.md", 400), ("/r/b.md", 400)], now);
        let table = &s.entries;
        let times = HashMap::from([
            (b"/r/b.md".to_vec(), now - 86_400),
            (b"/elsewhere/c.md".to_vec(), now),
        ]);
        let opened = rows_of(table, &times);
        let b = (0..table.len())
            .find(|&i| table.name(i) == b"b.md")
            .unwrap();
        assert_eq!(opened, HashMap::from([(b as u32, now - 86_400)]));
        let signals = Signals {
            folders: table
                .fuzzy_memo()
                .folders
                .get_or_init(|| FolderSignals::new(table)),
            now,
            recent: true,
            opened: Some(Arc::new(opened)),
            clock: now,
        };
        let a = 1 - b;
        // A day old: 29/30 of the bonus.
        assert_eq!(
            signals.of(table, b) - signals.of(table, a),
            OPENED_BONUS * 29 / 30
        );
        let off = Signals {
            recent: false,
            ..signals
        };
        assert_eq!(off.of(table, b), off.of(table, a));
    }

    #[test]
    fn negated_words_stay_exact_in_every_mode() {
        let now = 1_800_000_000;
        let s = snapshot(&[("/r/draft-notes.md", 1), ("/r/dark-rafts.md", 1)], now);
        for mode in [Mode::Exact, Mode::Fuzzy, Mode::Both] {
            let request = SearchRequest {
                query: "md !draft".into(),
                mode,
                ..Default::default()
            };
            // Only the name containing "draft" is excluded, not the one
            // with d-r-a-f-t in order.
            assert_eq!(names(&s, request), ["dark-rafts.md"], "{mode:?}");
        }
        let fuzzy = SearchRequest {
            query: "md !fuzzy:draft".into(),
            ..Default::default()
        };
        assert!(names(&s, fuzzy).is_empty());
    }

    #[test]
    fn both_mode_highlights_whole_words_not_scattered_letters() {
        let q = Query::parse_mode("notes", Mode::Both).unwrap();
        assert_eq!(q.name_ranges("my-notes.md"), [(3, 8)]);
        // No whole word: the fuzzy letters.
        let q = Query::parse_mode("nts", Mode::Both).unwrap();
        assert_eq!(q.name_ranges("notes"), [(0, 1), (2, 3), (4, 5)]);
    }
}

#[cfg(test)]
mod empty_index {
    use super::*;

    /// A new data folder, or an index still loading, has no rows; every kind
    /// of search must answer "nothing" rather than fail.
    #[test]
    fn every_mode_and_sort_answers_an_empty_index() {
        let snapshot = Snapshot::default();
        for mode in [Mode::Exact, Mode::Fuzzy, Mode::Both] {
            for sort in [Sort::Name, Sort::Path, Sort::Relevance] {
                for query in ["notes", "n", "ext:md", "\"a b\"", "!x"] {
                    let request = SearchRequest {
                        query: query.into(),
                        sort,
                        mode,
                        details: true,
                        ..Default::default()
                    };
                    let response = search(&snapshot, &request, None).unwrap();
                    assert_eq!(response.total, 0, "{query} {mode:?} {sort:?}");
                }
            }
        }
    }
}

#[cfg(test)]
mod delta_search {
    use super::*;
    use crate::delta::Delta;
    use crate::index::Entry;

    /// A small deterministic random source (no dependency needed).
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }
    }
    const WORDS: &[&str] = &[
        "notes",
        "readme",
        "main",
        "lnotes",
        "data",
        "x",
        "Știință",
        "b-notes",
    ];
    const EXTS: &[&str] = &["txt", "md", "rs", "PNG", ""];

    fn file(rng: &mut Lcg, folder: &str) -> Entry {
        let word = WORDS[rng.next(WORDS.len() as u64) as usize];
        let ext = EXTS[rng.next(EXTS.len() as u64) as usize];
        let name = if ext.is_empty() {
            format!("{word}{}", rng.next(50))
        } else {
            format!("{word}{}.{ext}", rng.next(50))
        };
        Entry::new(
            format!("{folder}/{name}").into_bytes(),
            Kind::File,
            rng.next(10_000),
            1_800_000_000 - rng.next(90 * 86_400) as i64,
        )
    }
    /// `count` files at most: a name drawn twice is kept once, as a folder
    /// can hold it once.
    fn files_in(rng: &mut Lcg, folder: &str, count: u64) -> Vec<Entry> {
        let mut files: Vec<Entry> = (0..count).map(|_| file(rng, folder)).collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files.dedup_by(|a, b| a.path == b.path);
        files
    }

    /// Searching the saved table plus a delta gives what searching a table
    /// rebuilt with the same entries gives: same entries, order, totals and
    /// details, for every sort, direction, page and kind of query.
    #[test]
    fn a_delta_searches_like_a_rebuilt_table() {
        let mut rng = Lcg(7);
        let folders = ["/r/a", "/r/a/deep", "/r/b", "/r/c", "/r/d/e"];
        let mut current: Vec<Entry> = folders
            .iter()
            .flat_map(|f| files_in(&mut rng, f, 40))
            .collect();
        let base = Table::from_entries(current.clone());
        let mut delta = Delta::new(base.len());
        // Rescans: a folder's files (not its subfolders') are replaced.
        for round in 0..12 {
            let folder = folders[rng.next(folders.len() as u64) as usize];
            let count = rng.next(30);
            let fresh = files_in(&mut rng, folder, count);
            // A rescan of the folder sees its own files anew and its
            // subfolders' files as they are now.
            let inside = |e: &Entry| crate::table::within(&e.path, folder.as_bytes());
            let direct =
                |e: &Entry| e.path.rsplitn(2, |b| *b == b'/').nth(1) == Some(folder.as_bytes());
            let below: Vec<Entry> = current
                .iter()
                .filter(|e| inside(e) && !direct(e))
                .cloned()
                .collect();
            current.retain(|e| !inside(e));
            let mut subtree = fresh;
            subtree.extend(below);
            current.extend(subtree.iter().cloned());
            delta = delta.replace(&base, folder.as_bytes(), &Table::from_entries(subtree));
            assert_eq!(delta.len(&base), current.len(), "round {round}");
        }
        let with_delta = Snapshot {
            entries: base.into(),
            scanned_at: 1_800_000_000,
            delta: Some(std::sync::Arc::new(delta)),
            ..Default::default()
        };
        let rebuilt = Snapshot {
            entries: Table::from_entries(current).into(),
            scanned_at: 1_800_000_000,
            ..Default::default()
        };
        let queries = [
            ("", Mode::Exact),
            ("notes", Mode::Exact),
            ("x", Mode::Exact),
            ("ext:md;txt", Mode::Exact),
            ("!readme", Mode::Exact),
            ("path:/r/a/", Mode::Exact),
            ("<main | data> ext:rs", Mode::Exact),
            ("ștIINȚĂ", Mode::Exact),
            ("nts", Mode::Fuzzy),
            ("lnotes", Mode::Both),
            ("dupe:", Mode::Exact),
        ];
        let sorts = [
            Sort::Name,
            Sort::Path,
            Sort::Size,
            Sort::Modified,
            Sort::Type,
            Sort::Created,
            Sort::Items,
            Sort::Relevance,
        ];
        let mut checked = 0;
        for (query, mode) in queries {
            for sort in sorts {
                for descending in [false, true] {
                    for (offset, limit) in [(0, 5), (0, 1000), (7, 9), (60, 25)] {
                        let request = SearchRequest {
                            query: query.into(),
                            sort,
                            descending,
                            offset,
                            limit,
                            mode,
                            details: true,
                            ..Default::default()
                        };
                        let a = search(&with_delta, &request, None).unwrap();
                        let b = search(&rebuilt, &request, None).unwrap();
                        let what = format!(
                            "{query:?} {mode:?} {sort:?} desc={descending} {offset}+{limit}"
                        );
                        assert_eq!(a.total, b.total, "total: {what}");
                        let paths = |r: &SearchResponse| -> Vec<String> {
                            r.entries.iter().map(|e| e.display_path()).collect()
                        };
                        assert_eq!(paths(&a), paths(&b), "{what}");
                        assert_eq!(a.details, b.details, "details: {what}");
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 11 * 8 * 2 * 4);
    }
}
