//! `ams tui`: the terminal interface. Type to search; results come from the
//! running service (window or daemon) over its socket, or from an index this
//! process runs itself, the same as the window (`client::Session`).
//!
//! Split in two so the screen logic is testable without a terminal: [`View`]
//! holds what is shown and turns keys into [`Action`]s; [`run`] does the
//! input/output (terminal, searches on a worker thread, opening files).
//! Searches never block typing: each keystroke bumps a counter that cancels
//! the search still running for the previous one (as in the window).
use crate::{
    client::{Backend, RankingSaver, Session},
    index::{Entry, Kind},
    query::{Detail, Mode, SearchRequest, SearchResponse, Sort},
};
use anyhow::{Context, Result};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, List, ListItem, ListState, Paragraph},
};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

/// Results fetched per search; the status line says when there are more.
const LIMIT: usize = 1000;

/// What a key asks the input/output side to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// Only the screen changed.
    Redraw,
    /// The query or the ranking changed: search again.
    Search,
    /// The mode or "Recent first" changed: save it, then search again.
    SaveRanking,
    /// Open the selected result; `true`: its folder instead.
    Open(bool),
    Copy,
    Quit,
}

/// Which panel the keys that are not typing act on. Typing always goes to
/// the search (as in television); Tab moves to the preview to scroll it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Results,
    Preview,
}

/// What the preview shows below the selected entry's details, read on the
/// preview thread ([`load_preview`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    /// The entry it was read for.
    pub path: Box<[u8]>,
    pub body: Body,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// The first lines of a text file, made safe to print.
    Text(Vec<String>),
    /// A folder's entries (name, is a folder), folders first, and how many
    /// there are in all.
    Folder(Vec<(String, bool)>, usize),
    Binary,
    Empty,
    Error(String),
}
/// Lines of a text file shown, and bytes read for them.
const PREVIEW_LINES: usize = 200;
const PREVIEW_BYTES: u64 = 64 * 1024;
/// Entries of a folder shown.
const PREVIEW_ENTRIES: usize = 500;

/// Everything on screen.
pub struct View {
    pub query: String,
    pub mode: Mode,
    pub recent: bool,
    /// The results shown, with their matched ranges.
    pub results: Vec<(Entry, Detail)>,
    pub total: usize,
    pub elapsed_ms: f64,
    pub list: ListState,
    /// A one-off message (an error, "Opened …"), cleared by the next key.
    pub note: String,
    /// The index's own state ("3,901,423 entries", "Reconciling folders…").
    pub index: String,
    /// The search the results are for (query, mode, recent).
    pub shown: Option<Shown>,
    pub focus: Focus,
    /// The keybindings popup (F1) is open.
    pub help: bool,
    /// A search is running for what is typed (the dot in the search box).
    pub searching: bool,
    /// The preview of the selected entry, once read.
    pub preview: Option<Preview>,
    /// Lines the preview is scrolled down by.
    pub preview_scroll: u16,
    /// The home folder, shown as `~` in paths.
    pub home: Option<String>,
}
/// What identifies a search for keeping the selection: the same one again
/// (files changed on disk) keeps it, a new one starts at the top.
pub type Shown = (String, Mode, bool);
impl View {
    pub fn new(mode: Mode, recent: bool) -> Self {
        Self {
            query: String::new(),
            mode,
            recent,
            results: Vec::new(),
            total: 0,
            elapsed_ms: 0.,
            list: ListState::default(),
            note: String::new(),
            index: String::new(),
            shown: None,
            focus: Focus::Results,
            help: false,
            searching: false,
            preview: None,
            preview_scroll: 0,
            home: std::env::var("HOME")
                .ok()
                .filter(|h| h.len() > 1)
                .map(|h| h.trim_end_matches('/').to_owned()),
        }
    }
    /// Takes a preview read for `preview.path`, if that is still selected.
    pub fn set_preview(&mut self, preview: Preview) {
        if self.selected().map(|e| &e.path) == Some(&preview.path) {
            self.preview = Some(preview);
        }
    }
    /// `path` with the home folder shown as `~`, made safe to print.
    fn short(&self, path: &str) -> String {
        let shown = match &self.home {
            Some(home) if path == home => "~".to_owned(),
            Some(home) if path.starts_with(&format!("{home}/")) => {
                format!("~{}", &path[home.len()..])
            }
            _ => path.to_owned(),
        };
        printable(&shown)
    }
    /// The search for what is typed. Fuzzy, Both and "Recent first" are only
    /// useful best first; plain Exact lists by name, like the window.
    pub fn request(&self) -> SearchRequest {
        SearchRequest {
            query: self.query.clone(),
            sort: if self.mode != Mode::Exact || self.recent {
                Sort::Relevance
            } else {
                Sort::Name
            },
            limit: LIMIT,
            details: true,
            session: Some(format!("tui-{}", std::process::id())),
            mode: self.mode,
            recent: self.recent,
            ..Default::default()
        }
    }
    pub fn selected(&self) -> Option<&Entry> {
        self.list
            .selected()
            .and_then(|i| self.results.get(i))
            .map(|(e, _)| e)
    }
    /// Shows the results of search `search`. The same search again (a live
    /// update) keeps the selected file and the scroll position, so the cursor
    /// does not jump while you move through the list; a new one starts at the
    /// top.
    pub fn show(&mut self, search: Shown, response: SearchResponse) {
        let refresh = self.shown.as_ref() == Some(&search);
        let kept = self.selected().filter(|_| refresh).map(|e| e.path.clone());
        let at = self.list.selected();
        self.total = response.total;
        self.elapsed_ms = response.elapsed_ms;
        let details = response
            .details
            .into_iter()
            .chain(std::iter::repeat_with(Detail::default));
        self.results = response.entries.into_iter().zip(details).collect();
        self.shown = Some(search);
        if self.results.is_empty() {
            self.list.select(None);
        } else if refresh {
            // The same file where it moved to, or the same position.
            let found = kept.and_then(|p| self.results.iter().position(|(e, _)| e.path == p));
            let last = self.results.len() - 1;
            self.list.select(Some(found.or(at).unwrap_or(0).min(last)));
        } else {
            self.list.select(Some(0));
            *self.list.offset_mut() = 0;
        }
    }
    pub fn clear(&mut self) {
        self.results.clear();
        self.total = 0;
        self.list.select(None);
        self.shown = None;
    }
    pub fn key(&mut self, key: KeyEvent) -> Action {
        if key.kind != KeyEventKind::Press {
            return Action::Nothing;
        }
        self.note.clear();
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let page = 10;
        if control && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        // The keybindings popup takes every key until it is closed.
        if self.help {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::F(1) | KeyCode::Enter | KeyCode::Char('q' | '?')
            ) {
                self.help = false;
            }
            return Action::Redraw;
        }
        // Keys are chosen not to clash with zellij (which takes Ctrl+G, H,
        // O, B, S, T, P, N, Q and most Alt keys in its normal mode) or with
        // what a terminal itself takes. `?` opens the help too while the
        // search is empty, for terminals that keep F1 for their own help.
        match key.code {
            KeyCode::F(1) => {
                self.help = true;
                return Action::Redraw;
            }
            KeyCode::Char('?') if self.query.is_empty() && self.focus == Focus::Results => {
                self.help = true;
                return Action::Redraw;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Results => Focus::Preview,
                    Focus::Preview => Focus::Results,
                };
                return Action::Redraw;
            }
            _ => {}
        }
        // The preview's own keys (lazygit's main panel); any other letter
        // goes back to typing.
        if self.focus == Focus::Preview && !control {
            let lines = self.preview_lines() as isize;
            match key.code {
                KeyCode::Esc => self.focus = Focus::Results,
                KeyCode::Char('j') | KeyCode::Down => self.scroll_by(1, lines),
                KeyCode::Char('k') | KeyCode::Up => self.scroll_by(-1, lines),
                KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_by(page, lines),
                KeyCode::PageUp => self.scroll_by(-page, lines),
                KeyCode::Char('g') | KeyCode::Home => self.preview_scroll = 0,
                KeyCode::Char('G') | KeyCode::End => self.scroll_by(lines, lines),
                KeyCode::Char('?') => self.help = true,
                KeyCode::Char(_) | KeyCode::Backspace => {
                    self.focus = Focus::Results;
                    return self.key(key);
                }
                _ => return Action::Nothing,
            }
            return Action::Redraw;
        }
        match key.code {
            KeyCode::Esc => Action::Quit,
            KeyCode::Char('c') if control => Action::Quit,
            KeyCode::Char('f') if control => {
                self.mode = match self.mode {
                    Mode::Exact => Mode::Fuzzy,
                    Mode::Fuzzy => Mode::Both,
                    Mode::Both => Mode::Exact,
                };
                Action::SaveRanking
            }
            KeyCode::Char('r') if control => {
                self.recent = !self.recent;
                Action::SaveRanking
            }
            KeyCode::Char('d') if control => Action::Open(true),
            KeyCode::Char('y') if control => Action::Copy,
            KeyCode::Char('u') if control => {
                self.query.clear();
                Action::Search
            }
            KeyCode::Char('w') if control => {
                let kept = self.query.trim_end().len();
                let start = self.query[..kept]
                    .rfind(char::is_whitespace)
                    .map_or(0, |i| i + 1);
                self.query.truncate(start);
                Action::Search
            }
            KeyCode::Char('j') if control => self.move_by(1),
            KeyCode::Char('k') if control => self.move_by(-1),
            KeyCode::Char(c) if !control => {
                self.query.push(c);
                Action::Search
            }
            KeyCode::Backspace => {
                self.query.pop();
                Action::Search
            }
            KeyCode::Enter => Action::Open(false),
            KeyCode::Down => self.move_by(1),
            KeyCode::Up => self.move_by(-1),
            KeyCode::PageDown => self.move_by(page),
            KeyCode::PageUp => self.move_by(-page),
            _ => Action::Nothing,
        }
    }
    fn move_by(&mut self, step: isize) -> Action {
        if self.results.is_empty() {
            return Action::Nothing;
        }
        let last = self.results.len() - 1;
        let at = self.list.selected().unwrap_or(0) as isize + step;
        self.list.select(Some(at.clamp(0, last as isize) as usize));
        self.preview_scroll = 0;
        Action::Redraw
    }
    /// Lines the preview body has (for the scroll limit).
    fn preview_lines(&self) -> usize {
        match self.preview.as_ref().map(|p| &p.body) {
            Some(Body::Text(lines)) => lines.len(),
            Some(Body::Folder(entries, _)) => entries.len() + 1,
            _ => 0,
        }
    }
    fn scroll_by(&mut self, step: isize, lines: isize) {
        let at = (self.preview_scroll as isize + step).clamp(0, lines.clamp(0, u16::MAX as isize));
        self.preview_scroll = at as u16;
    }
    /// The screen, after television's layout and lazygit's panels: a search
    /// box, the results (with the modes as tabs in their title) beside a
    /// preview, and a status line of hints. Below 100 columns the preview
    /// goes under the results, and on short terminals it is left out.
    pub fn render(&mut self, frame: &mut Frame) {
        let [search, body, status] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let (results, preview) = if body.width >= 100 {
            let [r, p] =
                Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
                    .areas(body);
            (r, Some(p))
        } else if body.height >= 20 {
            let [r, p] = Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)])
                .areas(body);
            (r, Some(p))
        } else {
            (body, None)
        };
        self.draw_search(frame, search);
        self.draw_results(frame, results);
        if let Some(area) = preview {
            self.draw_preview(frame, area);
        }
        self.draw_status(frame, status);
        if self.help {
            draw_help(frame);
        }
    }
    fn draw_search(&self, frame: &mut Frame, area: Rect) {
        let position = match (self.list.selected(), self.total) {
            (_, 0) => String::new(),
            (Some(at), total) => format!(" {}/{} ", count(at + 1), count(total)),
            (None, total) => format!(" {} ", count(total)),
        };
        let block = panel(" Search ", self.focus == Focus::Results)
            .title_top(Line::styled(position, Theme::count()).right_aligned());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let prompt = Span::styled("> ", Theme::accent().add_modifier(Modifier::BOLD));
        let typed = Span::raw(printable(&self.query));
        let cursor = inner.x + (prompt.width() + typed.width()) as u16;
        frame.render_widget(Paragraph::new(Line::from(vec![prompt, typed])), inner);
        if self.searching {
            frame.render_widget(
                Line::styled("● ", Style::new().fg(Color::Yellow)).right_aligned(),
                inner,
            );
        }
        if !self.help {
            frame.set_cursor_position((cursor.min(inner.right().saturating_sub(1)), inner.y));
        }
    }
    fn draw_results(&mut self, frame: &mut Frame, area: Rect) {
        // The modes as lazygit-style tabs: the current one lit.
        let mut tabs = vec![Span::raw("[1] ")];
        for (i, mode) in [Mode::Exact, Mode::Fuzzy, Mode::Both]
            .into_iter()
            .enumerate()
        {
            if i > 0 {
                tabs.push(Span::styled(" │ ", Theme::dim()));
            }
            let style = if mode == self.mode {
                Theme::active().add_modifier(Modifier::BOLD)
            } else {
                Theme::dim()
            };
            tabs.push(Span::styled(mode_name(mode), style));
        }
        tabs.push(Span::raw(" "));
        let mut block = panel("", false).title(Line::from(tabs));
        if self.recent {
            block = block.title_top(
                Line::styled(" Recent first ", Style::new().fg(Color::Green)).right_aligned(),
            );
        }
        if let Some(at) = self.list.selected() {
            let of = if self.total > self.results.len() {
                format!(
                    " {} of {} (first {}) ",
                    at + 1,
                    count(self.total),
                    count(self.results.len())
                )
            } else {
                format!(" {} of {} ", at + 1, count(self.results.len()))
            };
            block = block.title_bottom(Line::styled(of, Theme::count()).right_aligned());
        }
        if self.results.is_empty() {
            let text = if self.query.trim().is_empty() {
                format!("Type to search · {}", self.index)
            } else if self.searching {
                "Searching…".to_owned()
            } else {
                "No matches".to_owned()
            };
            frame.render_widget(
                Paragraph::new(Line::styled(text, Theme::dim())).block(block),
                area,
            );
            return;
        }
        let matched = Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);
        // Inside the borders and the selection bar.
        let room = (area.width as usize).saturating_sub(3);
        let items: Vec<ListItem> = self
            .results
            .iter()
            .map(|(entry, detail)| {
                let name = entry.display_name();
                let folder = entry.kind == Kind::Folder;
                // Split at the matches first (their ranges are offsets in
                // the name as stored), then make each piece safe to print.
                let mut spans: Vec<Span> = highlighted(&name, &detail.ranges, matched)
                    .into_iter()
                    .map(|s| {
                        let style = if folder && s.style == Style::default() {
                            Theme::folder()
                        } else {
                            s.style
                        };
                        Span::styled(printable(&s.content), style)
                    })
                    .collect();
                if folder {
                    spans.push(Span::styled("/", Theme::folder()));
                }
                let parent = entry
                    .path_buf()
                    .parent()
                    .map(|p| self.short(&p.to_string_lossy()))
                    .unwrap_or_default();
                // The folder's end says most, so a long one loses its start.
                let used = Line::from(spans.clone()).width() + 2;
                spans.push(Span::styled(
                    format!("  {}", tail(&parent, room.saturating_sub(used))),
                    Theme::dim(),
                ));
                ListItem::new(Line::from(spans))
            })
            .collect();
        // lazygit: a blue bar on the selected line, grey while another
        // panel has the focus.
        let bar = if self.focus == Focus::Results {
            Color::Blue
        } else {
            Color::DarkGray
        };
        let list = List::new(items)
            .block(block)
            .highlight_style(Style::new().bg(bar).add_modifier(Modifier::BOLD))
            .highlight_symbol("▌");
        frame.render_stateful_widget(list, area, &mut self.list);
    }
    fn draw_preview(&self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Focus::Preview;
        let mut block = panel(" [2] Preview ", focused);
        let Some(entry) = self.selected() else {
            frame.render_widget(block, area);
            return;
        };
        let width = block.inner(area).width as usize;
        let folder = entry.kind == Kind::Folder;
        let mut lines = vec![Line::styled(
            printable(&entry.display_name()),
            if folder {
                Theme::folder()
            } else {
                Style::new()
            }
            .add_modifier(Modifier::BOLD),
        )];
        // The whole path, wrapped onto as many lines as it needs.
        let path: Vec<char> = self.short(&entry.display_path()).chars().collect();
        for piece in path.chunks(width.max(1)) {
            lines.push(Line::styled(piece.iter().collect::<String>(), Theme::dim()));
        }
        let mime = match entry.kind {
            Kind::Folder => Some("inode/directory"),
            Kind::Link => Some("inode/symlink"),
            _ => crate::mime::by_name(entry.name()),
        };
        let what = match entry.kind {
            Kind::Folder => format!(
                "{} items · {}",
                count(entry.items as usize),
                size(entry.size)
            ),
            Kind::File => size(entry.size),
            Kind::Link => "link".to_owned(),
            _ => String::new(),
        };
        let mut facts = vec![Span::raw(what)];
        if let Some(mime) = mime {
            facts.push(Span::styled(format!(" · {mime}"), Theme::dim()));
        }
        lines.push(Line::from(facts));
        for (label, time) in [("modified", entry.modified), ("created ", entry.created)] {
            if let Some(d) = date(time) {
                lines.push(Line::from(vec![
                    Span::styled(format!("{label} "), Theme::dim()),
                    Span::raw(d),
                ]));
            }
        }
        lines.push(Line::styled("─".repeat(width), Theme::dim()));
        let header = lines.len();
        match self
            .preview
            .as_ref()
            .filter(|p| p.path == entry.path)
            .map(|p| &p.body)
        {
            None => lines.push(Line::styled("Loading…", Theme::dim())),
            Some(Body::Text(text)) => lines.extend(text.iter().map(|l| Line::raw(l.as_str()))),
            Some(Body::Folder(entries, total)) => {
                for (name, is_folder) in entries {
                    lines.push(if *is_folder {
                        Line::styled(format!("{name}/"), Theme::folder())
                    } else {
                        Line::raw(name.as_str())
                    });
                }
                if *total > entries.len() {
                    lines.push(Line::styled(
                        format!("… and {} more", count(total - entries.len())),
                        Theme::dim(),
                    ));
                } else if entries.is_empty() {
                    lines.push(Line::styled("Empty folder", Theme::dim()));
                }
            }
            Some(Body::Binary) => {
                lines.push(Line::styled("Binary file: no text preview", Theme::dim()))
            }
            Some(Body::Empty) => lines.push(Line::styled("Empty file", Theme::dim())),
            Some(Body::Error(e)) => {
                lines.push(Line::styled(e.as_str(), Style::new().fg(Color::Red)))
            }
        }
        let body = lines.len() - header;
        if body > 1 {
            block = block.title_bottom(
                Line::styled(
                    format!(
                        " {}/{} ",
                        (self.preview_scroll as usize + 1).min(body),
                        body
                    ),
                    Theme::count(),
                )
                .right_aligned(),
            );
        }
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .scroll((self.preview_scroll, 0)),
            area,
        );
    }
    /// tv's status bar: a mode dot and the state on the left, hints on the
    /// right (dropped from the end on a narrow terminal), or a message.
    fn draw_status(&self, frame: &mut Frame, area: Rect) {
        let dot = match self.mode {
            Mode::Exact => Color::Cyan,
            Mode::Fuzzy => Color::Magenta,
            Mode::Both => Color::Blue,
        };
        let mut left = vec![
            Span::styled(" ● ", Style::new().fg(dot)),
            Span::raw(mode_name(self.mode)),
        ];
        if self.recent {
            left.push(Span::styled(
                " · Recent first",
                Style::new().fg(Color::Green),
            ));
        }
        if !self.query.trim().is_empty() && !self.results.is_empty() {
            left.push(Span::styled(
                format!(" · {:.1} ms", self.elapsed_ms),
                Theme::dim(),
            ));
        }
        if !self.index.is_empty() {
            left.push(Span::styled(format!(" · {}", self.index), Theme::dim()));
        }
        let left = Line::from(left);
        frame.render_widget(left.clone(), area);
        let room = (area.width as usize).saturating_sub(left.width() + 2);
        let right = if !self.note.is_empty() {
            Line::styled(
                format!("{} ", printable(&self.note)),
                Style::new().fg(Color::Magenta),
            )
        } else {
            let hints: &[(&str, &str)] = match self.focus {
                Focus::Results => &[
                    ("open", "⏎"),
                    ("folder", "^D"),
                    ("copy", "^Y"),
                    ("mode", "^F"),
                    ("recent", "^R"),
                    ("preview", "Tab"),
                    ("help", "F1"),
                ],
                Focus::Preview => &[
                    ("scroll", "j/k"),
                    ("top", "g"),
                    ("back", "Esc"),
                    ("help", "?"),
                ],
            };
            hint_line(hints, room)
        };
        frame.render_widget(right.right_aligned(), area);
    }
}

/// Styles for the screen, as named terminal colours so the terminal's own
/// palette (light or dark) applies.
struct Theme;
impl Theme {
    fn dim() -> Style {
        Style::new().fg(Color::DarkGray)
    }
    fn accent() -> Style {
        Style::new().fg(Color::Cyan)
    }
    /// The focused panel's border and the current tab, as in lazygit.
    fn active() -> Style {
        Style::new().fg(Color::Green)
    }
    fn count() -> Style {
        Style::new()
            .fg(Color::Yellow)
            .add_modifier(Modifier::ITALIC)
    }
    fn folder() -> Style {
        Style::new().fg(Color::Blue)
    }
}
/// A rounded panel; its border is green and bold when it has the focus.
fn panel(title: &str, focused: bool) -> Block<'static> {
    let border = if focused {
        Theme::active().add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(Color::Gray)
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border);
    if title.is_empty() {
        block
    } else {
        block.title(Line::styled(
            title.to_owned(),
            Style::new().add_modifier(Modifier::BOLD),
        ))
    }
}
/// `action key · action key …`, keeping as many hints as fit in `room`.
fn hint_line(hints: &[(&str, &str)], room: usize) -> Line<'static> {
    let mut spans = Vec::new();
    let mut width = 0;
    for (action, key) in hints {
        let part = action.chars().count() + key.chars().count() + 1;
        let separator = if spans.is_empty() { 0 } else { 3 };
        if width + separator + part > room {
            break;
        }
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", Theme::dim()));
        }
        spans.push(Span::styled(format!("{action} "), Theme::dim()));
        spans.push(Span::styled((*key).to_owned(), Theme::accent()));
        width += separator + part;
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}
/// Every key, in a centered popup (lazygit's `?` menu, television's help).
fn draw_help(frame: &mut Frame) {
    const KEYS: &[(&str, &str)] = &[
        ("", "Search"),
        ("typing", "search (Everything syntax, fuzzy: …)"),
        ("↑ ↓  ^K ^J", "move through the results"),
        ("PgUp PgDn", "move a page"),
        ("Enter", "open with the default application"),
        ("^D", "open the containing folder"),
        ("^Y", "copy the path"),
        ("^F", "switch Exact / Fuzzy / Both"),
        ("^R", "Recent first on or off"),
        ("^U  ^W", "clear the search, delete a word"),
        ("Tab", "focus the preview"),
        ("F1  ?", "this help (? while the search is empty)"),
        ("Esc  ^C", "quit"),
        ("", ""),
        ("", "Preview (after Tab)"),
        ("j k  ↑ ↓", "scroll"),
        ("PgUp PgDn", "scroll a page"),
        ("g  G", "top, bottom"),
        ("?", "this help"),
        ("Tab  Esc", "back to the results"),
    ];
    let area = frame.area();
    let width = 58.min(area.width.saturating_sub(4));
    let height = (KEYS.len() as u16 + 2).min(area.height.saturating_sub(2));
    let popup = Rect::new(
        area.x + (area.width.saturating_sub(width)) / 2,
        area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    );
    let lines: Vec<Line> = KEYS
        .iter()
        .map(|(key, what)| {
            if key.is_empty() {
                Line::styled(*what, Style::new().add_modifier(Modifier::BOLD))
            } else {
                Line::from(vec![
                    Span::styled(
                        format!(" {key:<12}"),
                        Theme::accent().add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(*what),
                ])
            }
        })
        .collect();
    let block = panel(" Keybindings ", true)
        .title_bottom(Line::styled(" Esc to close ", Theme::dim()).right_aligned());
    frame.render_widget(Clear, popup);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Exact => "Exact",
        Mode::Fuzzy => "Fuzzy",
        Mode::Both => "Both",
    }
}
/// `text` safe to print on a terminal: control characters (which a file
/// name or a file may contain, and which a terminal would obey, such as
/// escape sequences) become visible symbols, and tabs become spaces.
pub fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => out.push_str("    "),
            // C0 controls as their Control Pictures (␛ for Esc), DEL as ␡.
            '\0'..='\x1f' => out.push(char::from_u32(0x2400 + c as u32).unwrap_or('?')),
            '\x7f' => out.push('␡'),
            '\u{80}'..='\u{9f}' => out.push('�'),
            c => out.push(c),
        }
    }
    out
}
/// The end of `text` in at most `room` columns, `…` marking a cut. Counts
/// characters as columns, which double-width scripts overrun slightly.
fn tail(text: &str, room: usize) -> String {
    let chars = text.chars().count();
    if chars <= room {
        return text.to_owned();
    }
    if room == 0 {
        return String::new();
    }
    let keep: String = text.chars().skip(chars - (room - 1)).collect();
    format!("…{keep}")
}
/// A size in binary units, as the window shows it.
fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024. && unit < UNITS.len() - 1 {
        value /= 1024.;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
/// A Unix time in local time, or None for an unknown date.
fn date(seconds: i64) -> Option<String> {
    if seconds == crate::table::NO_DATE {
        return None;
    }
    chrono::DateTime::from_timestamp(seconds, 0).map(|d| {
        d.with_timezone(&chrono::Local)
            .format("%d %b %Y %H:%M")
            .to_string()
    })
}
/// Reads what the preview shows for `path`: a folder's entries, or the
/// first lines of a file (nothing for a binary one). Runs on the preview
/// thread; reads at most `PREVIEW_BYTES` of a file.
pub fn load_preview(path: &[u8], kind: Kind) -> Preview {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    let file = Path::new(std::ffi::OsStr::from_bytes(path));
    let body = if kind == Kind::Folder {
        match std::fs::read_dir(file) {
            Ok(entries) => {
                let mut all: Vec<(String, bool)> = entries
                    .filter_map(Result::ok)
                    .map(|e| {
                        let is_folder = e.file_type().is_ok_and(|t| t.is_dir());
                        (printable(&e.file_name().to_string_lossy()), is_folder)
                    })
                    .collect();
                all.sort_by(|a, b| {
                    b.1.cmp(&a.1)
                        .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
                });
                let total = all.len();
                all.truncate(PREVIEW_ENTRIES);
                Body::Folder(all, total)
            }
            Err(e) => Body::Error(format!("Cannot list: {e}")),
        }
    } else {
        let mut bytes = Vec::new();
        match std::fs::File::open(file).and_then(|f| f.take(PREVIEW_BYTES).read_to_end(&mut bytes))
        {
            Err(e) => Body::Error(format!("Cannot read: {e}")),
            Ok(0) => Body::Empty,
            Ok(_) if bytes.contains(&0) => Body::Binary,
            Ok(_) => Body::Text(
                String::from_utf8_lossy(&bytes)
                    .lines()
                    .take(PREVIEW_LINES)
                    .map(printable)
                    .collect(),
            ),
        }
    };
    Preview {
        path: path.into(),
        body,
    }
}
/// `text` split into spans, the byte `ranges` in `style`. Ranges that are not
/// on character boundaries (a name that is not UTF-8) are skipped.
fn highlighted<'a>(text: &str, ranges: &[(u32, u32)], style: Style) -> Vec<Span<'a>> {
    let mut spans = Vec::new();
    let mut from = 0;
    for &(start, end) in ranges {
        let (start, end) = (start as usize, end as usize);
        if start < from
            || end > text.len()
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        spans.push(Span::raw(text[from..start].to_owned()));
        spans.push(Span::styled(text[start..end].to_owned(), style));
        from = end;
    }
    spans.push(Span::raw(text[from..].to_owned()));
    spans
}
fn count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Opens `path` with the desktop's default application, detached; the
/// opener is reaped on a thread so it leaves no zombie behind.
fn open(path: &Path) -> std::io::Result<()> {
    let mut child = crate::signals::unblocked_in_child(&mut Command::new("xdg-open"))
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    thread::spawn(move || child.wait());
    Ok(())
}
/// Puts `text` on the clipboard: wl-copy or xclip when there is a display,
/// otherwise the terminal's own clipboard (OSC 52, which most terminals
/// support, some only when enabled). Returns how.
fn copy(text: &[u8]) -> Result<&'static str> {
    let tools: [(&str, &[&str], &str); 2] = [
        ("wl-copy", &[], "WAYLAND_DISPLAY"),
        ("xclip", &["-selection", "clipboard"], "DISPLAY"),
    ];
    for (program, args, display) in tools {
        if std::env::var_os(display).is_none() {
            continue;
        }
        let Ok(mut child) = crate::signals::unblocked_in_child(&mut Command::new(program))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut input) = child.stdin.take() {
            input.write_all(text)?;
        }
        thread::spawn(move || child.wait());
        return Ok(program);
    }
    let mut out = std::io::stdout();
    write!(out, "\x1b]52;c;{}\x07", base64(text))?;
    out.flush()?;
    Ok("the terminal (OSC 52)")
}
/// Standard base64 with padding, for OSC 52.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A search for the worker thread; `id` is the counter value it belongs to.
struct Job {
    id: u64,
    request: SearchRequest,
}
enum Message {
    /// A search finished: its counter value, which search, the result.
    Done(u64, Shown, Result<SearchResponse, String>),
    /// The index or the settings changed.
    Changed,
    /// The mode and "Recent first" were written: how many choices, and why
    /// it failed if it did (`client::RankingSaver`).
    Saved(usize, Option<String>),
    /// A search panicked (its message is already on the terminal).
    Failed,
    /// The preview thread read a selected entry.
    Previewed(Preview),
}

/// Runs the terminal interface until Esc or Ctrl+C.
pub fn run(dir: &Path) -> Result<()> {
    // Checked before connecting, so `ams` started without a terminal (an old
    // launcher entry, output redirected) says so at once and starts nothing.
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!("The terminal interface needs a terminal; for the window, run `ams gui`");
    }
    // SIGTERM or SIGHUP (the terminal closed) end the loop like Esc, so the
    // terminal is restored and an index this process runs is saved. Blocked
    // before the session starts its threads (see `signals`).
    let signals = crate::signals::block();
    let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stopping.clone();
    signals.on_signal(move || flag.store(true, Ordering::Relaxed));
    let session = Session::connect(&[], dir)?;
    let backend = session.backend.clone();
    let settings = backend.settings();
    let mut view = View::new(settings.ui.search_mode, settings.ui.recent_first);
    let (messages, inbox) = mpsc::channel();
    let version = Arc::new(AtomicU64::new(0));
    let jobs = worker(backend.clone(), version.clone(), messages.clone());
    let previews = previewer(messages.clone());
    // The entry the preview was last asked for.
    let mut previewed: Option<Box<[u8]>> = None;
    let changed = messages.clone();
    let _subscription = backend.on_change(move || {
        let _ = changed.send(Message::Changed);
    });
    let saved = messages.clone();
    let saver = RankingSaver::new(backend.clone(), move |count, error| {
        let _ = saved.send(Message::Saved(count, error));
    });
    // As in the window: while choices of ours are being written, a saved
    // value is an older one of ours; with none, a different one (from the
    // window, say) is followed.
    let mut pending = 0_usize;
    let follow = |view: &mut View| -> bool {
        let settings = backend.settings();
        let saved = (settings.ui.search_mode, settings.ui.recent_first);
        let differs = saved != (view.mode, view.recent);
        (view.mode, view.recent) = saved;
        differs
    };
    let mut generation = backend.status().generation;
    view.index = index_line(&backend);
    // Not `ratatui::init`, which panics without a terminal: this reports it.
    let mut terminal = ratatui::try_init()
        .context("The terminal interface needs a terminal; for the window, run `ams gui`")?;
    let result = (|terminal: &mut DefaultTerminal| -> Result<()> {
        let mut dirty = true;
        loop {
            if stopping.load(Ordering::Relaxed) {
                return Ok(());
            }
            if dirty {
                terminal.draw(|frame| view.render(frame))?;
                dirty = false;
            }
            let mut search = false;
            if event::poll(Duration::from_millis(50))? {
                if let Event::Key(key) = event::read()? {
                    match view.key(key) {
                        Action::Nothing => {}
                        Action::Redraw => dirty = true,
                        Action::Search => search = true,
                        Action::SaveRanking => {
                            pending += 1;
                            saver.save(view.mode, view.recent);
                            search = true;
                        }
                        Action::Open(folder) => {
                            if let Some(entry) = view.selected() {
                                let path = entry.path_buf();
                                let target = if folder {
                                    path.parent().unwrap_or(&path).to_path_buf()
                                } else {
                                    path.clone()
                                };
                                view.note = match open(&target) {
                                    Ok(()) => format!("Opened {}", target.display()),
                                    Err(e) => format!("Cannot open {}: {e}", target.display()),
                                };
                            }
                            dirty = true;
                        }
                        Action::Copy => {
                            if let Some(entry) = view.selected() {
                                let path = entry.path.clone();
                                view.note = match copy(&path) {
                                    Ok(how) => format!("Copied the path with {how}"),
                                    Err(e) => format!("Cannot copy: {e}"),
                                };
                            }
                            dirty = true;
                        }
                        Action::Quit => return Ok(()),
                    }
                } else {
                    // A resize, or focus: draw again.
                    dirty = true;
                }
            }
            while let Ok(message) = inbox.try_recv() {
                match message {
                    Message::Done(id, shown, result) => {
                        if id != version.load(Ordering::Relaxed) {
                            continue;
                        }
                        view.searching = false;
                        match result {
                            Ok(response) => view.show(shown, response),
                            Err(e) if e.contains("cancelled") => {}
                            Err(e) => view.note = e,
                        }
                        dirty = true;
                    }
                    Message::Previewed(preview) => {
                        view.set_preview(preview);
                        dirty = true;
                    }
                    Message::Saved(count, error) => {
                        pending = pending.saturating_sub(count);
                        if let Some(error) = error {
                            view.note = format!("Cannot save the search mode: {error}");
                        } else if pending == 0 && follow(&mut view) {
                            search = true;
                        }
                        dirty = true;
                    }
                    Message::Failed => anyhow::bail!("A search failed; see the message above"),
                    Message::Changed => {
                        view.index = index_line(&backend);
                        dirty = true;
                        if pending == 0 && follow(&mut view) {
                            search = true;
                        }
                        let now = backend.status().generation;
                        if now != generation {
                            generation = now;
                            search = true;
                        }
                    }
                }
            }
            if search {
                let id = version.fetch_add(1, Ordering::Relaxed) + 1;
                if view.query.trim().is_empty() {
                    view.clear();
                    view.searching = false;
                } else {
                    view.searching = true;
                    let _ = jobs.send(Job {
                        id,
                        request: view.request(),
                    });
                }
                dirty = true;
            }
            // A different entry is selected: read its preview.
            let selected = view.selected().map(|e| (e.path.clone(), e.kind));
            if selected.as_ref().map(|(path, _)| path) != previewed.as_ref() {
                previewed = selected.as_ref().map(|(path, _)| path.clone());
                view.preview_scroll = 0;
                if let Some(wanted) = selected {
                    let _ = previews.send(wanted);
                }
                dirty = true;
            }
        }
    })(&mut terminal);
    ratatui::restore();
    result?;
    // This process ran the index and a check is still going. Dropping the
    // session waits for it, and part of the check (the root helper's answer
    // and its merge) does not stop early yet, so say why the shell waits.
    if session.owns_index() && backend.status().scanning {
        eprintln!("Stopping the index check before exiting…");
    }
    drop(session);
    Ok(())
}

/// Starts the preview thread: it reads only the newest entry asked for, so
/// moving quickly through the list (or a slow disk) never queues reads.
fn previewer(done: mpsc::Sender<Message>) -> mpsc::Sender<(Box<[u8]>, Kind)> {
    let (wanted, queue) = mpsc::channel::<(Box<[u8]>, Kind)>();
    thread::spawn(move || {
        while let Ok(mut next) = queue.recv() {
            while let Ok(newer) = queue.try_recv() {
                next = newer;
            }
            if done
                .send(Message::Previewed(load_preview(&next.0, next.1)))
                .is_err()
            {
                break;
            }
        }
    });
    wanted
}
/// Starts the search thread. It runs only the newest job waiting, and a job
/// whose counter value is no longer current stops early (`Query cancelled`).
fn worker(
    backend: Backend,
    version: Arc<AtomicU64>,
    done: mpsc::Sender<Message>,
) -> mpsc::Sender<Job> {
    let (jobs, queue) = mpsc::channel::<Job>();
    thread::spawn(move || {
        while let Ok(mut job) = queue.recv() {
            while let Ok(newer) = queue.try_recv() {
                job = newer;
            }
            // A panic has already restored the terminal (ratatui's hook), so
            // the main loop must end too, with the reason, not carry on.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                backend
                    .search(&job.request, Some((&version, job.id)))
                    .map_err(|e| format!("{e:#}"))
            }));
            let shown = (
                job.request.query.clone(),
                job.request.mode,
                job.request.recent,
            );
            let message = match result {
                Ok(result) => Message::Done(job.id, shown, result),
                Err(_) => Message::Failed,
            };
            if done.send(message).is_err() {
                break;
            }
        }
    });
    jobs
}
fn index_line(backend: &Backend) -> String {
    let status = backend.status();
    if status.scanning && !status.message.is_empty() {
        format!("{} entries · {}", count(status.entries), status.message)
    } else {
        format!("{} entries", count(status.entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn press(view: &mut View, code: KeyCode, modifiers: KeyModifiers) -> Action {
        view.key(KeyEvent::new(code, modifiers))
    }
    fn typed(view: &mut View, text: &str) {
        for c in text.chars() {
            press(view, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    #[test]
    fn keys_edit_the_query_and_switch_the_ranking() {
        let mut view = View::new(Mode::Exact, false);
        typed(&mut view, "ext:md notes");
        assert_eq!(view.query, "ext:md notes");
        assert_eq!(view.request().sort, Sort::Name);
        assert_eq!(
            press(&mut view, KeyCode::Char('w'), KeyModifiers::CONTROL),
            Action::Search
        );
        assert_eq!(view.query, "ext:md ");
        assert_eq!(
            press(&mut view, KeyCode::Backspace, KeyModifiers::NONE),
            Action::Search
        );
        assert_eq!(view.query, "ext:md");
        // ^F cycles the mode, ^R toggles recent; both order by relevance.
        for mode in [Mode::Fuzzy, Mode::Both, Mode::Exact] {
            assert_eq!(
                press(&mut view, KeyCode::Char('f'), KeyModifiers::CONTROL),
                Action::SaveRanking
            );
            assert_eq!(view.mode, mode);
        }
        // The keys zellij keeps for itself do nothing here (they never
        // arrive inside zellij, and must not surprise anyone outside it).
        for taken in ['t', 'o', 'n', 'p', 'h', 'b', 's', 'g'] {
            assert_eq!(
                press(&mut view, KeyCode::Char(taken), KeyModifiers::CONTROL),
                Action::Nothing,
                "Ctrl+{taken}"
            );
        }
        assert_eq!(view.mode, Mode::Exact);
        assert_eq!(view.query, "ext:md");
        press(&mut view, KeyCode::Char('r'), KeyModifiers::CONTROL);
        let request = view.request();
        assert!(request.recent);
        assert_eq!((request.mode, request.sort), (Mode::Exact, Sort::Relevance));
        assert_eq!(
            press(&mut view, KeyCode::Char('u'), KeyModifiers::CONTROL),
            Action::Search
        );
        assert!(view.query.is_empty());
        assert_eq!(
            press(&mut view, KeyCode::Esc, KeyModifiers::NONE),
            Action::Quit
        );
    }

    #[test]
    fn results_draw_with_matches_marked_and_the_selection_moves() {
        let mut view = View::new(Mode::Both, true);
        typed(&mut view, "notes");
        let entry = |p: &str| Entry::new(p.as_bytes().to_vec(), Kind::File, 1, 0);
        view.show(
            ("notes".into(), Mode::Both, true),
            SearchResponse {
                entries: vec![entry("/home/u/my-notes.md"), entry("/srv/notes.txt")],
                total: 2,
                elapsed_ms: 1.5,
                details: vec![
                    Detail {
                        ranges: vec![(3, 8)],
                        ..Default::default()
                    },
                    Detail {
                        ranges: vec![(0, 5)],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        assert_eq!(view.selected().unwrap().display_name(), "my-notes.md");
        assert_eq!(
            press(&mut view, KeyCode::Down, KeyModifiers::NONE),
            Action::Redraw
        );
        assert_eq!(view.selected().unwrap().display_name(), "notes.txt");
        // Past the end it stays on the last one.
        press(&mut view, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(view.selected().unwrap().display_name(), "notes.txt");
        press(&mut view, KeyCode::Up, KeyModifiers::NONE);
        view.home = Some("/home/u".into());
        view.set_preview(Preview {
            path: b"/home/u/my-notes.md".as_slice().into(),
            body: Body::Text(vec!["# My notes".into(), "line two".into()]),
        });
        let mut terminal = Terminal::new(TestBackend::new(110, 14)).unwrap();
        terminal.draw(|frame| view.render(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y: u16| -> String {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        };
        // The search box: title, the position in the results, the query.
        assert!(row(0).starts_with("╭ Search ─"), "{:?}", row(0));
        assert!(row(0).trim_end().ends_with(" 1/2 ╮"), "{:?}", row(0));
        assert!(row(1).starts_with("│> notes"), "{:?}", row(1));
        // The results: the modes as tabs, Recent first, home as ~.
        assert!(
            row(3).starts_with("╭[1] Exact │ Fuzzy │ Both "),
            "{:?}",
            row(3)
        );
        assert!(row(3).contains(" Recent first ╮"), "{:?}", row(3));
        assert!(row(4).starts_with("│▌my-notes.md  ~ "), "{:?}", row(4));
        assert!(row(5).starts_with("│ notes.txt  /srv"), "{:?}", row(5));
        assert!(row(12).contains(" 1 of 2 ╯"), "{:?}", row(12));
        // The preview beside them: details, then the file's text.
        assert!(row(3).contains("╭ [2] Preview ─"), "{:?}", row(3));
        assert!(row(4).contains("│my-notes.md"), "{:?}", row(4));
        assert!(row(5).contains("│~/my-notes.md"), "{:?}", row(5));
        assert!(row(9).contains("│# My notes"), "{:?}", row(9));
        // The status line: mode, timing, hints.
        assert!(
            row(13).starts_with(" ● Both · Recent first · 1.5 ms"),
            "{:?}",
            row(13)
        );
        assert!(row(13).contains("open ⏎ · folder ^D"), "{:?}", row(13));
        // The matched part of the name is yellow; the rest is not.
        let yellow = |x: u16, y: u16| buffer[(x, y)].fg == Color::Yellow;
        assert!(!yellow(2, 4) && yellow(5, 4) && yellow(9, 4) && !yellow(10, 4));
        // The selected row has the blue bar while the results have the focus.
        assert_eq!(buffer[(2, 4)].bg, Color::Blue);
    }

    #[test]
    fn question_mark_is_help_only_while_the_search_is_empty() {
        let mut view = View::new(Mode::Exact, false);
        press(&mut view, KeyCode::Char('?'), KeyModifiers::NONE);
        assert!(view.help && view.query.is_empty());
        press(&mut view, KeyCode::Esc, KeyModifiers::NONE);
        // Once something is typed, ? is the one-character wildcard.
        typed(&mut view, "a?c");
        assert_eq!((view.help, view.query.as_str()), (false, "a?c"));
    }

    #[test]
    fn tab_focuses_the_preview_and_f1_shows_every_key() {
        let mut view = View::new(Mode::Exact, false);
        view.preview = Some(Preview {
            path: b"/x".as_slice().into(),
            body: Body::Text((0..50).map(|i| i.to_string()).collect()),
        });
        assert_eq!(
            press(&mut view, KeyCode::Tab, KeyModifiers::NONE),
            Action::Redraw
        );
        assert_eq!(view.focus, Focus::Preview);
        // In the preview j, k, G and g scroll, within the text.
        press(&mut view, KeyCode::Char('j'), KeyModifiers::NONE);
        press(&mut view, KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(view.preview_scroll, 2);
        press(&mut view, KeyCode::Char('k'), KeyModifiers::NONE);
        assert_eq!(view.preview_scroll, 1);
        press(&mut view, KeyCode::Char('G'), KeyModifiers::NONE);
        assert_eq!(view.preview_scroll, 50);
        press(&mut view, KeyCode::Char('g'), KeyModifiers::NONE);
        assert_eq!(view.preview_scroll, 0);
        assert!(view.query.is_empty(), "preview keys are not typed");
        // ? opens the help there; Esc closes it, then leaves the preview.
        press(&mut view, KeyCode::Char('?'), KeyModifiers::NONE);
        assert!(view.help);
        press(&mut view, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!view.help && view.focus == Focus::Preview);
        press(&mut view, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(view.focus, Focus::Results);
        // Any other letter in the preview goes back to typing.
        press(&mut view, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(
            press(&mut view, KeyCode::Char('x'), KeyModifiers::NONE),
            Action::Search
        );
        assert_eq!((view.focus, view.query.as_str()), (Focus::Results, "x"));
        // F1 from typing: the popup takes the keys until closed.
        press(&mut view, KeyCode::F(1), KeyModifiers::NONE);
        assert_eq!(
            press(&mut view, KeyCode::Char('y'), KeyModifiers::NONE),
            Action::Redraw
        );
        assert_eq!(view.query, "x");
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        terminal.draw(|frame| view.render(frame)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains(" Keybindings "));
        assert!(screen.contains("switch Exact / Fuzzy / Both"));
        press(&mut view, KeyCode::F(1), KeyModifiers::NONE);
        assert!(!view.help);
    }

    #[test]
    fn names_and_file_text_cannot_send_terminal_commands() {
        assert_eq!(printable("a\x1b[31mb"), "a␛[31mb");
        assert_eq!(printable("tab\there\x07\x7f\u{9b}"), "tab    here␇␡�");
        assert_eq!(printable("Știință"), "Știință");
        assert_eq!(tail("~/a/b/c", 10), "~/a/b/c");
        assert_eq!(tail("~/Projects/deep/folder", 9), "…p/folder");
        assert_eq!(tail("abc", 0), "");
        // A file name with an escape sequence in the results: drawn as
        // symbols, and the match after it is still marked.
        let mut view = View::new(Mode::Exact, false);
        typed(&mut view, "notes");
        view.show(
            ("notes".into(), Mode::Exact, false),
            SearchResponse {
                entries: vec![Entry::new(b"/x/\x1b[2Jnotes".to_vec(), Kind::File, 1, 0)],
                total: 1,
                details: vec![Detail {
                    ranges: vec![(4, 9)],
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal.draw(|frame| view.render(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..60).map(|x| buffer[(x, 4)].symbol()).collect();
        assert!(row.starts_with("│▌␛[2Jnotes  /x"), "{row:?}");
        assert_eq!(buffer[(6, 4)].fg, Color::Yellow);
    }

    #[test]
    fn previews_text_folders_and_binary_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let bytes = |p: &std::path::Path| p.as_os_str().as_encoded_bytes().to_vec();
        std::fs::write(path("notes.md"), "# Title\n\x1b[2Jcleared?\n").unwrap();
        std::fs::write(path("image.bin"), [0x89, b'P', 0, 1]).unwrap();
        std::fs::write(path("empty.txt"), "").unwrap();
        std::fs::create_dir(path("sub")).unwrap();
        let text = load_preview(&bytes(&path("notes.md")), Kind::File);
        assert_eq!(
            text.body,
            Body::Text(vec!["# Title".into(), "␛[2Jcleared?".into()])
        );
        assert_eq!(
            load_preview(&bytes(&path("image.bin")), Kind::File).body,
            Body::Binary
        );
        assert_eq!(
            load_preview(&bytes(&path("empty.txt")), Kind::File).body,
            Body::Empty
        );
        let folder = load_preview(&bytes(dir.path()), Kind::Folder);
        assert_eq!(
            folder.body,
            Body::Folder(
                vec![
                    ("sub".into(), true),
                    ("empty.txt".into(), false),
                    ("image.bin".into(), false),
                    ("notes.md".into(), false),
                ],
                4
            )
        );
        assert!(matches!(
            load_preview(&bytes(&path("missing")), Kind::File).body,
            Body::Error(_)
        ));
    }

    #[test]
    fn a_live_update_keeps_the_selected_file_and_a_new_search_starts_at_the_top() {
        let mut view = View::new(Mode::Exact, false);
        let page = |paths: &[&str]| SearchResponse {
            entries: paths
                .iter()
                .map(|p| Entry::new(p.as_bytes().to_vec(), Kind::File, 1, 0))
                .collect(),
            total: paths.len(),
            ..Default::default()
        };
        let search = |q: &str| (q.to_owned(), Mode::Exact, false);
        view.show(search("a"), page(&["/a1", "/a2", "/a3"]));
        press(&mut view, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(view.selected().unwrap().display_name(), "a2");
        // A file appeared above it: the same search keeps a2 selected.
        view.show(search("a"), page(&["/a0", "/a1", "/a2", "/a3"]));
        assert_eq!(view.selected().unwrap().display_name(), "a2");
        // a2 was deleted: the same position.
        view.show(search("a"), page(&["/a0", "/a1", "/a3"]));
        assert_eq!(view.selected().unwrap().display_name(), "a3");
        // Another search, or the same text in another mode: the top.
        view.show(search("a3"), page(&["/a3", "/xa3"]));
        assert_eq!(view.selected().unwrap().display_name(), "a3");
        view.show(("a3".into(), Mode::Fuzzy, false), page(&["/b", "/a3"]));
        assert_eq!(view.selected().unwrap().display_name(), "b");
    }

    #[test]
    fn base64_matches_the_standard_encoding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64("/home/ü".as_bytes()), "L2hvbWUvw7w=");
    }
}
