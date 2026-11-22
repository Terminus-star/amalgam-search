//! How a query matches an application: a port of normandy-launcher's app
//! matcher (`launcher/src/search.rs`: `score_app`, `score_action`,
//! `rank_items`, `subsequence`, `word_ranges`, `match_apps`), so the launcher
//! can ask ams instead and rank exactly as before. The constants, the order
//! of the checks and the tests are the launcher's. Two differences:
//! * the functions take plain fields (`AppFields`) instead of the launcher's
//!   GIO entries, which ams does not use outside the GUI;
//! * `score_app` also says which field matched first (`AppMatch::field`), for
//!   the socket reply's `detail.field`; no score changes.
use crate::query::Mode;
use std::collections::HashSet;

/// What of an application is matched.
#[derive(Clone, Copy, Debug, Default)]
pub struct AppFields<'a> {
    /// The translated `Name`.
    pub name: &'a str,
    /// The untranslated `Name`.
    pub name_plain: &'a str,
    pub generic: &'a str,
    pub keywords: &'a [String],
    pub categories: &'a [String],
    /// The jump-list actions' names.
    pub actions: &'a [String],
    /// The Exec line: an application whose Exec line a better-ranked one
    /// already has (a twin) is left out.
    pub commandline: &'a str,
}

/// Which field a match was found in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Name,
    NamePlain,
    Generic,
    Keywords,
    Categories,
    Action,
}
impl Field {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::NamePlain => "name_plain",
            Self::Generic => "generic_name",
            Self::Keywords => "keywords",
            Self::Categories => "categories",
            Self::Action => "action",
        }
    }
}

/// How an application matched: a tier (0 low: categories / actions, 1
/// middle: fields, 2 high: the exact name) and a score inside it. Compared
/// tier first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppMatch {
    pub tier: u8,
    pub score: f64,
    pub field: Field,
}

impl AppMatch {
    /// One number that sorts like (tier, score): the tier in the thousands.
    pub fn relevance(self) -> f64 {
        self.tier as f64 * 1.0e12 + self.score
    }
}

/// The Levenshtein distance of two strings.
fn levenshtein(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push(
                (prev[j] + usize::from(ca != cb))
                    .min(prev[j + 1] + 1)
                    .min(cur[j] + 1),
            );
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Where `word` occurs in `field`, allowing one edit (a typo) when the word
/// has 3 or more characters: the edits (0 or 1), the length of the part
/// matched and its start.
fn typo_find(word: &[char], field: &[char]) -> Option<(usize, usize, usize)> {
    let n = word.len();
    if n == 0 {
        return None;
    }
    if let Some(p) = field.windows(n).position(|w| w == word) {
        return Some((0, n, p));
    }
    if n < 3 {
        return None;
    }
    for start in 0..field.len() {
        for len in [n, n - 1, n + 1] {
            if start + len <= field.len() && levenshtein(word, &field[start..start + len]) == 1 {
                return Some((1, len, start));
            }
        }
    }
    None
}

/// A word against one field: (score, matched without edits, matched at the
/// field's start). The score is the closeness (fewer edits are better), plus
/// 4 when perfect, 3 when the match is as long as the word, 2 at the start,
/// plus the Levenshtein similarity of the word and the whole field.
fn word_score(word: &[char], field: &[char]) -> Option<(f64, bool, bool)> {
    let (edits, len, pos) = typo_find(word, field)?;
    let n = word.len() as f64;
    let mut score = (1.0 - edits as f64 / n) * 10.0;
    if edits == 0 {
        score += 4.0;
    }
    if len >= word.len() {
        score += 3.0;
    }
    if pos == 0 {
        score += 2.0;
    }
    score += (1.0 - levenshtein(word, field) as f64 / word.len().max(field.len()) as f64) * 10.0;
    Some((score, edits == 0, pos == 0))
}

/// A field's contribution: every word must match inside it, else nothing.
/// 110 x weight when a word starts the field, 100 x weight when a word
/// matched perfectly, plus the words' scores x weight.
fn field_total(words: &[Vec<char>], text: &str, weight: f64) -> Option<f64> {
    let field: Vec<char> = text.to_lowercase().chars().collect();
    let (mut sum, mut starts, mut perfect) = (0.0, false, false);
    for w in words {
        let (s, p, st) = word_score(w, &field)?;
        sum += s;
        perfect |= p;
        starts |= st;
    }
    Some(
        (if starts { 110.0 } else { 0.0 } * weight)
            + (if perfect { 100.0 } else { 0.0 } * weight)
            + sum * weight,
    )
}

/// The keywords field is strict: for every word some keyword must start with
/// it (and so contain all of it).
fn keywords_total(words: &[Vec<char>], keywords: &[String], weight: f64) -> Option<f64> {
    let (mut sum, mut starts, mut perfect) = (0.0, false, false);
    for w in words {
        let best = keywords
            .iter()
            .map(|k| k.to_lowercase().chars().collect::<Vec<char>>())
            .filter(|k| k.starts_with(w))
            .filter_map(|k| word_score(w, &k))
            .max_by(|a, b| a.0.total_cmp(&b.0))?;
        sum += best.0;
        perfect |= best.1;
        starts |= best.2;
    }
    Some(
        (if starts { 110.0 } else { 0.0 } * weight)
            + (if perfect { 100.0 } else { 0.0 } * weight)
            + sum * weight,
    )
}

/// How well `query` matches an application (None: not at all). The whole
/// name equal to the query is the top tier. Else every query word must match
/// within a field for that field to count (name 100, untranslated name 75,
/// generic name 50, keywords 25), and the score is the fields' total over
/// their number. Else, from 5 characters on, every word being part of a
/// category (0.4, 0.6 when a category is the query, +0.04).
pub fn score_app(query: &str, f: &AppFields) -> Option<AppMatch> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }
    if f.name.to_lowercase() == q {
        return Some(AppMatch {
            tier: 2,
            score: 1.0e9,
            field: Field::Name,
        });
    }
    let words: Vec<Vec<char>> = q.split_whitespace().map(|w| w.chars().collect()).collect();
    let mut contributions: Vec<(Field, f64)> = Vec::new();
    let mut add = |field: Field, total: Option<f64>| {
        if let Some(total) = total {
            contributions.push((field, total));
        }
    };
    add(Field::Name, field_total(&words, f.name, 100.0));
    if !f.name_plain.is_empty() {
        add(Field::NamePlain, field_total(&words, f.name_plain, 75.0));
    }
    if !f.generic.is_empty() {
        add(Field::Generic, field_total(&words, f.generic, 50.0));
    }
    add(Field::Keywords, keywords_total(&words, f.keywords, 25.0));
    if let Some(&(field, _)) = contributions.first() {
        let total: f64 = contributions.iter().map(|c| c.1).sum();
        return Some(AppMatch {
            tier: 1,
            score: total / contributions.len() as f64,
            field,
        });
    }
    if q.chars().count() >= 5 {
        let cats: Vec<String> = f.categories.iter().map(|c| c.to_lowercase()).collect();
        if q.split_whitespace()
            .all(|w| cats.iter().any(|c| c.contains(w)))
        {
            let base = if cats.contains(&q) { 0.6 } else { 0.4 };
            return Some(AppMatch {
                tier: 0,
                score: base + 0.04,
                field: Field::Categories,
            });
        }
    }
    None
}

/// How a jump-list action's name matches `query` (from 3 characters on):
/// inside it 0.5, +0.05 at its start, equal 0.65 and the top tier.
pub fn score_action(query: &str, action: &str) -> Option<AppMatch> {
    let q = query.trim().to_lowercase();
    if q.chars().count() < 3 {
        return None;
    }
    let a = action.to_lowercase();
    let (tier, score) = if a == q {
        (2, 0.65)
    } else if a.starts_with(&q) {
        (0, 0.55)
    } else if a.contains(&q) {
        (0, 0.5)
    } else {
        return None;
    };
    Some(AppMatch {
        tier,
        score,
        field: Field::Action,
    })
}

/// One thing the applications offer for a query: the application (index into
/// the list), or one of its actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AppItem {
    App(usize),
    Action { app: usize, action: usize },
}
impl AppItem {
    pub fn app(self) -> usize {
        match self {
            Self::App(i) | Self::Action { app: i, .. } => i,
        }
    }
}

/// The applications (and, with `actions`, their jump-list actions) matching
/// `query`, best first (ties by name). An application whose Exec line was
/// already seen (a better-ranked twin) is left out.
pub fn rank_items(query: &str, apps: &[AppFields], actions: bool) -> Vec<(AppItem, AppMatch)> {
    let mut found: Vec<(AppItem, AppMatch)> = Vec::new();
    for (i, f) in apps.iter().enumerate() {
        if let Some(m) = score_app(query, f) {
            found.push((AppItem::App(i), m));
        }
        if actions {
            for (a, name) in f.actions.iter().enumerate() {
                if let Some(m) = score_action(query, name) {
                    found.push((AppItem::Action { app: i, action: a }, m));
                }
            }
        }
    }
    let name_of = |it: &AppItem| apps[it.app()].name.to_lowercase();
    found.sort_by(|a, b| {
        b.1.tier
            .cmp(&a.1.tier)
            .then_with(|| b.1.score.total_cmp(&a.1.score))
            .then_with(|| name_of(&a.0).cmp(&name_of(&b.0)))
    });
    let mut seen: HashSet<&str> = HashSet::new();
    found.retain(|(item, _)| match item {
        AppItem::App(i) => {
            let c = apps[*i].commandline;
            c.is_empty() || seen.insert(c)
        }
        AppItem::Action { .. } => true,
    });
    found
}

/// One application (or action) a search found.
#[derive(Clone, Debug, PartialEq)]
pub struct AppHit {
    pub item: AppItem,
    /// Higher is better (only comparable within one call).
    pub score: f64,
    /// The tier for Exact matches (see `AppMatch`); 1 for Fuzzy ones.
    pub tier: u8,
    pub field: Field,
    /// `[start, end)` byte ranges of the app's NAME that matched (sorted,
    /// merged; on character boundaries).
    pub ranges: Vec<(usize, usize)>,
}

/// The name's characters with their byte offsets, each lower-cased to one
/// character (so positions stay those of the original name, whatever
/// lower-casing does to the byte lengths).
fn lowered(text: &str) -> Vec<(usize, char, usize)> {
    text.char_indices()
        .map(|(i, c)| (i, c.to_lowercase().next().unwrap_or(c), c.len_utf8()))
        .collect()
}

/// Sorted, merged byte ranges.
fn merge_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Where each word of `query` first occurs in `name` (case-insensitive), as
/// byte ranges of `name`: the highlight of an Exact match. A word that matched
/// another field (keywords, generic name) or only with a typo has no range.
pub fn word_ranges(query: &str, name: &str) -> Vec<(usize, usize)> {
    let chars = lowered(name);
    let mut out = Vec::new();
    for word in query.split_whitespace() {
        let w: Vec<char> = word
            .chars()
            .map(|c| c.to_lowercase().next().unwrap_or(c))
            .collect();
        if w.is_empty() || w.len() > chars.len() {
            continue;
        }
        if let Some(p) = chars
            .windows(w.len())
            .position(|win| win.iter().map(|c| c.1).eq(w.iter().copied()))
        {
            let last = chars[p + w.len() - 1];
            out.push((chars[p].0, last.0 + last.2));
        }
    }
    merge_ranges(out)
}

/// Whether the character at `i` starts a word: the first one, one after a
/// non-alphanumeric character, or an upper-case letter after a lower-case one
/// (`VirtualBox`).
fn word_start(text: &[char], i: usize) -> bool {
    i == 0
        || !text[i - 1].is_alphanumeric()
        || (text[i].is_uppercase() && text[i - 1].is_lowercase())
}

/// Fuzzy = the query's letters IN ORDER somewhere in `text` (a subsequence;
/// spaces in the query are ignored, case-insensitive). None when they are not
/// all there. The score rewards what people mean: 1 per letter, +2 for a
/// letter right after the previous one (a run), +3 for a letter that starts a
/// word; a little off for every letter skipped between two matches (0.05)
/// and for a late start (0.02 per character). Of all the ways the letters can
/// be placed, the best scoring one is found (dynamic programming: for each
/// query letter and each place in the text, the best score of the letters so
/// far ending there; linear in the text per letter, because the gap penalty
/// is linear). Returns (score, matched byte ranges of `text`).
pub fn subsequence(query: &str, text: &str) -> Option<(f64, Vec<(usize, usize)>)> {
    let q: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect();
    let low = lowered(text);
    let (m, n) = (q.len(), low.len());
    if m == 0 || m > n {
        return None;
    }
    let orig: Vec<char> = text.chars().collect();
    const GAP: f64 = 0.05;
    let bonus = |j: usize| 1.0 + if word_start(&orig, j) { 3.0 } else { 0.0 };
    // best[i][j]: the best score of q[..=i] with q[i] on text[j];
    // from[i][j]: where q[i - 1] then was
    let mut best = vec![vec![f64::NEG_INFINITY; n]; m];
    let mut from = vec![vec![0usize; n]; m];
    for j in 0..n {
        if low[j].1 == q[0] {
            best[0][j] = bonus(j) - 0.02 * j as f64;
        }
    }
    for i in 1..m {
        // the best `best[i - 1][k] + GAP * k` over k <= j - 2 (a jump over
        // j - k - 1 letters costs GAP each)
        let mut run: (f64, usize) = (f64::NEG_INFINITY, 0);
        for j in 1..n {
            if j >= 2 {
                let v = best[i - 1][j - 2] + GAP * (j - 2) as f64;
                if v > run.0 {
                    run = (v, j - 2);
                }
            }
            if low[j].1 != q[i] {
                continue;
            }
            let (adjacent, gap) = (best[i - 1][j - 1] + 2.0, run.0 - GAP * (j - 1) as f64);
            let (score, k) = if adjacent >= gap {
                (adjacent, j - 1)
            } else {
                (gap, run.1)
            };
            if score > f64::NEG_INFINITY {
                best[i][j] = score + bonus(j);
                from[i][j] = k;
            }
        }
    }
    let (mut j, score) = best[m - 1]
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, s)| s.is_finite())
        .fold((0, f64::NEG_INFINITY), |a, b| if b.1 > a.1 { b } else { a });
    if !score.is_finite() {
        return None;
    }
    let mut picked = vec![j; m];
    for i in (1..m).rev() {
        j = from[i][j];
        picked[i - 1] = j;
    }
    let ranges = merge_ranges(
        picked
            .iter()
            .map(|&p| (low[p].0, low[p].0 + low[p].2))
            .collect(),
    );
    Some((score, ranges))
}

/// The matches for `query` in `mode`, best first:
/// * Exact: the launcher's matching (`rank_items`: name, word starts,
///   substrings, keywords, one typo; with `actions`, the jump-list actions
///   too), the name's occurrences of the query words highlighted;
/// * Fuzzy: the letters in order (`subsequence`) in the name, by its score,
///   ties in the list's order (A to Z);
/// * Both: the Exact matches first (in their order), then the Fuzzy-only
///   applications.
///
/// A twin with the same Exec line is left out. An empty query matches
/// nothing (the caller lists every app instead).
pub fn match_apps(query: &str, mode: Mode, apps: &[AppFields], actions: bool) -> Vec<AppHit> {
    if query.trim().is_empty() {
        return Vec::new();
    }
    let exact = || -> Vec<AppHit> {
        rank_items(query, apps, actions)
            .into_iter()
            .map(|(item, m)| AppHit {
                item,
                score: m.relevance(),
                tier: m.tier,
                field: m.field,
                ranges: match item {
                    AppItem::App(i) => word_ranges(query, apps[i].name),
                    AppItem::Action { .. } => Vec::new(),
                },
            })
            .collect()
    };
    let fuzzy = || -> Vec<AppHit> {
        let mut found: Vec<AppHit> = apps
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                subsequence(query, f.name).map(|(score, ranges)| AppHit {
                    item: AppItem::App(i),
                    score,
                    tier: 1,
                    field: Field::Name,
                    ranges,
                })
            })
            .collect();
        found.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then(a.item.app().cmp(&b.item.app()))
        });
        let mut seen: HashSet<&str> = HashSet::new();
        found.retain(|h| {
            let c = apps[h.item.app()].commandline;
            c.is_empty() || seen.insert(c)
        });
        found
    };
    match mode {
        Mode::Exact => exact(),
        Mode::Fuzzy => fuzzy(),
        Mode::Both => {
            let mut out = exact();
            let have: HashSet<AppItem> = out.iter().map(|h| h.item).collect();
            out.extend(fuzzy().into_iter().filter(|h| !have.contains(&h.item)));
            out
        }
    }
}

// The launcher's tests (`launcher/src/search.rs`), with its fixtures built
// from plain fields.
#[cfg(test)]
mod tests {
    use super::*;

    fn fields<'a>(
        name: &'a str,
        generic: &'a str,
        keywords: &'a [String],
        categories: &'a [String],
    ) -> AppFields<'a> {
        AppFields {
            name,
            name_plain: name,
            generic,
            keywords,
            categories,
            ..AppFields::default()
        }
    }

    fn score(query: &str, f: &AppFields) -> f64 {
        score_app(query, f).map_or(-1.0, |m| m.relevance())
    }

    fn tier_score(m: Option<AppMatch>) -> Option<(u8, f64)> {
        m.map(|m| (m.tier, m.score))
    }

    #[test]
    fn the_scorer_follows_the_services_runner() {
        let none: Vec<String> = vec![];
        let fire_kw = vec!["firewall".to_string(), "network".to_string()];
        let firefox = fields("Firefox", "Web Browser", &none, &none);
        let fw = fields("Network Guard", "Security", &fire_kw, &none);
        assert_eq!(
            score_app("firefox", &firefox).unwrap().tier,
            2,
            "the whole name is the top tier"
        );
        assert_eq!(
            score_app("FIREFOX", &firefox).unwrap().tier,
            2,
            "case does not matter"
        );
        assert!(
            score("fire", &firefox) > score("fire", &fw),
            "a name starting with the word beats a keyword"
        );
        assert!(
            score_app("fire", &fw).is_some(),
            "the keyword is found at all"
        );
        assert!(
            score_app("firfox", &firefox).is_some_and(|m| m.tier == 1),
            "one typo still finds it"
        );
        assert!(
            score_app("frfx", &firefox).is_none(),
            "more than one edit does not"
        );
        assert!(score("firefox", &firefox) > score("firfox", &firefox));
        let editor = fields("Kate", "Text Editor", &none, &none);
        assert!(
            score_app("text edit", &editor).is_some(),
            "two words found in the generic name"
        );
        assert!(
            score_app("text zzz", &editor).is_none(),
            "every word must match in one field"
        );
        let kw = vec!["terminal".to_string()];
        let konsole = fields("Konsole", "", &kw, &none);
        assert!(
            score_app("term", &konsole).is_some(),
            "a keyword starting with the word"
        );
        assert!(
            score_app("inal", &konsole).is_none(),
            "keywords are strict: they must start with the word"
        );
        assert!(score_app("   ", &firefox).is_none());
    }

    #[test]
    fn categories_and_actions_have_length_limits() {
        let none: Vec<String> = vec![];
        let cats = vec!["Network".to_string(), "WebBrowser".to_string()];
        let f = fields("Zzz", "", &none, &cats);
        assert!(
            score_app("netw", &f).is_none(),
            "under five characters categories are ignored"
        );
        let m = score_app("network", &f).unwrap();
        assert_eq!(m.tier, 0);
        assert!(
            (m.score - 0.64).abs() < 1e-9,
            "a category equal to the query: 0.6 + 0.04"
        );
        let webb = vec!["webbrowser".to_string()];
        assert!(
            (score_app("webb", &fields("Zzz", "", &none, &webb)).map_or(0.0, |m| m.score)).abs()
                < 1e-9,
            "four characters: still nothing"
        );
        assert!(
            (score_app("brows", &f).unwrap().score - 0.44).abs() < 1e-9,
            "inside a category: 0.4 + 0.04"
        );
        assert!(
            score_action("ne", "New Window").is_none(),
            "under three characters actions are ignored"
        );
        assert_eq!(
            tier_score(score_action("new", "New Window")),
            Some((0, 0.55)),
            "at the start"
        );
        assert_eq!(
            tier_score(score_action("win", "New Window")),
            Some((0, 0.5)),
            "inside"
        );
        assert_eq!(
            tier_score(score_action("new window", "New Window")),
            Some((2, 0.65)),
            "equal: high tier"
        );
        assert!(score_action("zzz", "New Window").is_none());
    }

    #[test]
    fn the_field_names_where_the_match_was_found() {
        let none: Vec<String> = vec![];
        let kw = vec!["terminal".to_string()];
        let cats = vec!["System".to_string()];
        let konsole = fields("Konsole", "Terminal Emulator", &kw, &cats);
        let field = |q: &str| score_app(q, &konsole).map(|m| m.field);
        assert_eq!(field("konsole"), Some(Field::Name));
        assert_eq!(field("kons"), Some(Field::Name));
        assert_eq!(
            field("emul"),
            Some(Field::Generic),
            "only the generic name has it"
        );
        assert_eq!(
            field("term"),
            Some(Field::Generic),
            "the first field that matched, by weight order"
        );
        assert_eq!(field("system"), Some(Field::Categories));
        let plain = AppFields {
            name: "Dateien",
            name_plain: "Files",
            ..fields("", "", &none, &none)
        };
        assert_eq!(
            score_app("files", &plain).map(|m| m.field),
            Some(Field::NamePlain)
        );
    }

    #[test]
    fn fuzzy_is_the_letters_in_order_with_their_byte_ranges() {
        assert_eq!(
            subsequence("ffx", "Firefox").map(|m| m.1),
            Some(vec![(0, 1), (4, 5), (6, 7)])
        );
        assert_eq!(
            subsequence("xf", "Firefox"),
            None,
            "out of order is no match"
        );
        assert_eq!(
            subsequence("fz", "Firefox"),
            None,
            "a missing letter is no match"
        );
        assert_eq!(
            subsequence("FIRE", "firefox").map(|m| m.1),
            Some(vec![(0, 4)]),
            "case-insensitive, one run"
        );
        assert_eq!(
            subsequence("vs code", "Visual Studio Code").map(|m| m.1),
            Some(vec![(0, 1), (7, 8), (14, 18)]),
            "spaces in the query are ignored"
        );
        // byte ranges of the ORIGINAL name, on character boundaries
        assert_eq!(
            subsequence("ét", "Éditeur de texte").map(|m| m.1),
            Some(vec![(0, 2), (12, 13)]),
            "É is two bytes; the t that starts a word wins"
        );
        assert_eq!(subsequence("", "Firefox"), None);
    }

    #[test]
    fn fuzzy_scores_runs_and_word_starts_higher() {
        let s = |q: &str, t: &str| subsequence(q, t).unwrap().0;
        assert!(
            s("kon", "Konsole") > s("kon", "KDE Connect"),
            "a run at the start beats letters spread out"
        );
        assert!(
            s("vb", "VirtualBox") > s("vb", "Vivaldi Browser Beta X"),
            "a camel-case word start counts like a word start"
        );
        assert!(
            s("code", "Code") > s("code", "Xcode"),
            "the start of the name beats the middle"
        );
        // the best start wins: "fox" at the end of "Firefox Foxit" is a run
        // either way, but the word start "Fox" wins
        assert_eq!(
            subsequence("fox", "Firefox Foxit").map(|m| m.1),
            Some(vec![(8, 11)])
        );
    }

    fn app<'a>(name: &'a str, commandline: &'a str) -> AppFields<'a> {
        AppFields {
            name,
            commandline,
            ..AppFields::default()
        }
    }

    #[test]
    fn match_apps_exact_fuzzy_and_both() {
        let apps = [
            app("KDE Connect", "kdeconnect-app"),
            app("Kcalc", "kcalc"),
            app("Dolphin", "dolphin"),
        ];
        let idx = |hits: &[AppHit]| hits.iter().map(|h| h.item.app()).collect::<Vec<_>>();
        let exact = match_apps("kc", Mode::Exact, &apps, false);
        assert_eq!(idx(&exact), [1], "Exact: the substring only");
        assert_eq!(exact[0].ranges, [(0, 2)]);
        let fuzzy = match_apps("kc", Mode::Fuzzy, &apps, false);
        assert_eq!(
            idx(&fuzzy),
            [0, 1],
            "Fuzzy: both, by score (two word starts beat a run of two)"
        );
        assert_eq!(fuzzy[0].ranges, [(0, 1), (4, 5)]);
        let both = match_apps("kc", Mode::Both, &apps, false);
        assert_eq!(
            idx(&both),
            [1, 0],
            "Both: the exact match first, then the fuzzy-only one"
        );
        assert_eq!(
            both[1].ranges,
            [(0, 1), (4, 5)],
            "each keeps its own highlight"
        );
        assert!(match_apps("  ", Mode::Both, &apps, false).is_empty());
        assert!(match_apps("zq", Mode::Fuzzy, &apps, false).is_empty());
    }

    #[test]
    fn exact_highlights_where_each_word_occurs_in_the_name() {
        assert_eq!(
            word_ranges("studio vis", "Visual Studio Code"),
            [(0, 3), (7, 13)]
        );
        assert_eq!(
            word_ranges("browser", "Firefox"),
            Vec::<(usize, usize)>::new(),
            "matched elsewhere (keywords): no highlight"
        );
        assert_eq!(word_ranges("ÉDI", "Éditeur"), [(0, 4)]);
    }

    #[test]
    fn twins_and_actions_in_the_ranking() {
        let actions = vec!["New Private Window".to_string()];
        let apps = [
            AppFields {
                actions: &actions,
                ..app("Firefox", "firefox %u")
            },
            app("Firefox", "firefox %u"),
            app("Firefox Nightly", "firefox-nightly"),
        ];
        let ranked = rank_items("firefox", &apps, false);
        let items: Vec<AppItem> = ranked.iter().map(|r| r.0).collect();
        assert_eq!(
            items,
            [AppItem::App(0), AppItem::App(2)],
            "the twin with the same Exec line is left out"
        );
        let with_actions = match_apps("private", Mode::Exact, &apps, true);
        assert_eq!(with_actions[0].item, AppItem::Action { app: 0, action: 0 });
        assert_eq!(with_actions[0].field, Field::Action);
        assert!(
            with_actions[0].ranges.is_empty(),
            "an action has no name highlight"
        );
        assert!(
            match_apps("private", Mode::Exact, &apps, false).is_empty(),
            "actions only when asked"
        );
    }
}
