use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use super::Event;
use super::keys::{Bind, Cmd, Keymap};
use crate::config::{ListPreview, Position};
use crate::term::{self, Click, Key};
use crate::theme::{Palette, bg, fg};

/// The most entries one folder lists.
pub const CAP: usize = 10_000;
const BATCH: Duration = Duration::from_millis(30);
const HEADER_ROWS: usize = 3;
/// A smaller preview is hidden.
const MIN_PREVIEW_COLS: u16 = 30;
const MIN_PREVIEW_ROWS: u16 = 8;
/// The list keeps this much, whatever `size` asks.
const MIN_LIST_COLS: u16 = 40;
const MIN_LIST_ROWS: u16 = 10;
const SKIPPED: [&str; 5] = [".git", "node_modules", ".venv", "vendor", "target"];

/// Nerd Font icons, from the private use area: `nf-fa-folder`, `nf-fa-folder_open` (the selected folder),
/// `nf-oct-markdown`, and `nf-fa-arrow_circle_up` (the way up).
const ICON_DIR: char = '\u{f07b}';
const ICON_DIR_OPEN: char = '\u{f07c}';
const ICON_FILE: char = '\u{f48a}';
const ICON_UP: char = '\u{f0aa}';

/// A block of cells, from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub col: u16,
    pub row: u16,
    pub cols: u16,
    pub rows: u16,
}

/// How the rows between the header and the hint row are shared. Cells count from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Split {
    pub list_col: u16,
    pub list_row: u16,
    pub list_cols: usize,
    pub list_rows: usize,
    pub preview: Option<Area>,
}

impl Split {
    /// The list row under the mouse at `col`, `row`, which count from 1.
    fn row_at(&self, col: u16, row: u16) -> Option<usize> {
        let c = usize::from(col.checked_sub(1)?);
        let in_cols = (usize::from(self.list_col)..usize::from(self.list_col) + self.list_cols).contains(&c);
        row.checked_sub(self.list_row + 1).map(usize::from).filter(|&r| r < self.list_rows && in_cols)
    }

    /// Whether the cell at `col`, `row`, which count from 1, is in the preview.
    fn in_preview(&self, col: u16, row: u16) -> bool {
        self.preview.is_some_and(|a| col > a.col && col <= a.col + a.cols && row > a.row && row <= a.row + a.rows)
    }

    /// The line between the list and the preview: a column (true) or a row (false), and its index.
    fn border(&self) -> Option<(bool, u16)> {
        let a = self.preview?;
        Some(if a.col > self.list_col {
            (true, a.col - 1)
        } else if self.list_col > a.col {
            (true, a.col + a.cols)
        } else if a.row > self.list_row {
            (false, a.row - 1)
        } else {
            (false, a.row + a.rows)
        })
    }
}

/// `hidden` is Ctrl-t's.
pub fn split(pv: &ListPreview, hidden: bool, cols: u16, rows: u16) -> Split {
    let top = HEADER_ROWS as u16;
    let body = rows.saturating_sub(top + 1).max(1);
    let whole = Split { list_col: 0, list_row: top, list_cols: usize::from(cols), list_rows: usize::from(body), preview: None };
    let (side, size) = if cols >= pv.narrow_columns { (Some(pv.position), pv.size) } else { (pv.narrow_position.side(), pv.narrow_size.unwrap_or(pv.size)) };
    let Some(side) = side.filter(|_| !hidden) else { return whole };
    let picked = match side {
        Position::Right | Position::Left => {
            let room = size.of(cols).min(cols.saturating_sub(MIN_LIST_COLS + 1));
            let list = cols.saturating_sub(room + 1);
            (room >= MIN_PREVIEW_COLS && body >= MIN_PREVIEW_ROWS).then(|| {
                let (list_col, col) = if side == Position::Right { (0, list + 1) } else { (room + 1, 0) };
                Split { list_col, list_row: top, list_cols: usize::from(list), list_rows: usize::from(body), preview: Some(Area { col, row: top, cols: room, rows: body }) }
            })
        }
        Position::Top | Position::Bottom => {
            let room = size.of(body).min(body.saturating_sub(MIN_LIST_ROWS + 1));
            let list = body.saturating_sub(room + 1);
            (room >= MIN_PREVIEW_ROWS && cols >= MIN_PREVIEW_COLS).then(|| {
                let (list_row, row) = if side == Position::Bottom { (top, top + list + 1) } else { (top + room + 1, top) };
                Split { list_col: 0, list_row, list_cols: usize::from(cols), list_rows: usize::from(list), preview: Some(Area { col: 0, row, cols, rows: room }) }
            })
        }
    };
    picked.unwrap_or(whole)
}

/// What a row is. The list shows them in this order: the way up, then folders, then files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Up,
    Dir,
    File,
}

pub struct Entry {
    pub path: PathBuf,
    /// The name in its folder, without control characters. `..` for the way up.
    pub name: String,
    pub kind: Kind,
    pub mtime: SystemTime,
    /// Git ignores it, so it is drawn dimmed.
    pub ignored: bool,
}

impl Entry {
    fn icon(&self, selected: bool) -> char {
        match self.kind {
            Kind::Up => ICON_UP,
            Kind::Dir if selected => ICON_DIR_OPEN,
            Kind::Dir => ICON_DIR,
            Kind::File => ICON_FILE,
        }
    }

    fn color(&self, pal: &Palette) -> String {
        fg(match self.kind {
            _ if self.ignored => pal.fg_muted,
            Kind::File => pal.fg,
            Kind::Up | Kind::Dir => pal.link,
        })
    }
}

/// The list's order: by kind, then by name with case ignored, then by name.
fn order(e: &Entry) -> (Kind, String, String) {
    (e.kind, e.name.to_lowercase(), e.name.clone())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Pick {
    Nothing,
    Redraw,
    Open(PathBuf),
    Close,
    Suspend,
    Quit,
}

struct Row {
    item: usize,
    hits: Vec<u32>,
}

/// The preview's scroll for one file, in rows. `ahead` is a scroll asked for past what is drawn.
#[derive(Debug, PartialEq, Eq)]
struct Scroll {
    path: PathBuf,
    rows: u32,
    max: u32,
    end: bool,
    ahead: u32,
}

/// What a selected folder holds, drawn as text where a file's preview goes. `all` is Ctrl-g's when it was read.
struct Peek {
    path: PathBuf,
    all: bool,
    entries: Vec<Entry>,
}

pub struct Picker {
    /// The top folder: the list never goes above it.
    pub root: PathBuf,
    /// The folder shown: `root`, or a folder under it.
    pub dir: PathBuf,
    /// A one-off message shown in the header, such as a file that failed to open.
    pub note: Option<String>,
    entries: Vec<Entry>,
    rows: Vec<Row>,
    query: String,
    sel: usize,
    top: usize,
    done: bool,
    rx: Option<Receiver<(Vec<Entry>, bool)>>,
    stop: Arc<AtomicBool>,
    matcher: Matcher,
    /// A press landed in the list, so the next release is a click. A release alone ends a drag begun on the page.
    pressed: bool,
    pv: ListPreview,
    hidden: bool,
    scroll: Option<Scroll>,
    all: bool,
    wake: Option<Sender<Event>>,
    /// The entry to select once it is listed: the open file after Ctrl-p, or the folder left by `..`.
    want: Option<PathBuf>,
    /// The selection stays on the first entry as batches arrive, until a key moves it.
    fresh: bool,
    peek: Option<Peek>,
}

/// The folder the list starts from: the git repo that holds `start`, else `cwd`.
pub fn scope(start: &Path, cwd: &Path) -> PathBuf {
    start.ancestors().find(|d| d.join(".git").exists()).map_or_else(|| cwd.to_path_buf(), Path::to_path_buf)
}

pub fn listed(p: &Path) -> bool {
    crate::config::get().file_list.shows(p)
}

pub fn readmes(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    let mut found: Vec<PathBuf> =
        entries.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_file() && p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("readme")) && listed(p)).collect();
    found.sort_by_key(|p| (!p.extension().is_some_and(|e| e.eq_ignore_ascii_case("md")), p.clone()));
    found
}

fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// A folder, or a file `listed` takes. Links count as what they point to.
fn entry(path: PathBuf, ignored: bool) -> Option<Entry> {
    let meta = std::fs::metadata(&path).ok()?;
    let kind = if meta.is_dir() {
        Kind::Dir
    } else if meta.is_file() && listed(&path) {
        Kind::File
    } else {
        return None;
    };
    let name = clean(&path.file_name()?.to_string_lossy());
    Some(Entry { name, kind, mtime: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), path, ignored })
}

/// Whether a walk may give `e`: not a folder in `SKIPPED`, nor one with its own `.git`. A link to a folder counts
/// as a folder.
fn wanted(e: &ignore::DirEntry) -> bool {
    let skipped = || SKIPPED.iter().any(|s| e.file_name() == *s) || e.path().join(".git").exists();
    e.depth() == 0 || !e.path().is_dir() || !skipped()
}

/// Calls `found` with each folder and listed file directly in `dir`: the usual ones, then with `all` the hidden
/// ones, then the ones Git ignores, marked `ignored`. The hidden and ignored ones leave out what `wanted` refuses,
/// and `.ignore` files hide entries from every pass. It stops when `found` returns false.
fn read_folder(dir: &Path, all: bool, mut found: impl FnMut(Entry) -> bool) {
    let walker = || {
        let mut w = ignore::WalkBuilder::new(dir);
        w.require_git(false).max_depth(Some(1));
        w
    };
    let mut passes = vec![(walker(), false)];
    if all {
        let mut hidden = walker();
        hidden.hidden(false).filter_entry(wanted);
        passes.push((hidden, false));
    }
    let mut ignored = walker();
    ignored.standard_filters(false).ignore(true).parents(true).hidden(!all).filter_entry(wanted);
    passes.push((ignored, true));
    let mut seen = std::collections::HashSet::new();
    for (pass, ignored) in passes {
        for e in pass.build().flatten() {
            if e.depth() == 0 || !seen.insert(e.path().to_path_buf()) {
                continue;
            }
            let Some(it) = entry(e.into_path(), ignored) else { continue };
            if !found(it) {
                return;
            }
        }
    }
}

/// Lists `dir` on a thread and sends the entries in batches. Each batch also wakes the event loop. It stops once
/// `stop` is set.
fn walk(dir: PathBuf, all: bool, tx: Sender<(Vec<Entry>, bool)>, wake: Sender<Event>, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut batch = Vec::new();
        let mut sent = Instant::now();
        let mut count = 0;
        let mut gone = false;
        read_folder(&dir, all, |e| {
            if count >= CAP || stop.load(Ordering::Relaxed) {
                return false;
            }
            batch.push(e);
            count += 1;
            if sent.elapsed() >= BATCH {
                if tx.send((std::mem::take(&mut batch), false)).is_err() || wake.send(Event::Listed).is_err() {
                    gone = true;
                    return false;
                }
                sent = Instant::now();
            }
            true
        });
        if gone {
            return;
        }
        let _ = tx.send((batch, true));
        let _ = wake.send(Event::Listed);
    });
}

fn counted(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `text` cut to `max` cells, with the chars at `hits` (sorted char indices) in `hit`, the rest in `base`.
fn styled(text: &str, hits: &[u32], max: usize, base: &str, hit: &str) -> (String, usize) {
    let mut out = String::from(base);
    let mut w = 0;
    let total = term::width(text);
    let room = if total > max { max.saturating_sub(1) } else { max };
    let mut on = false;
    for (i, (at, c)) in text.char_indices().enumerate() {
        let wide = term::width(&text[..at + c.len_utf8()]);
        if wide > room {
            break;
        }
        let want = hits.binary_search(&(i as u32)).is_ok();
        if want != on {
            out.push_str(if want { hit } else { base });
            on = want;
        }
        out.push(c);
        w = wide;
    }
    if total > max && max > 0 {
        out.push_str(base);
        out.push('…');
        w += 1;
    }
    (out, w)
}

/// What the preview shows, for its label. Names are paths in the list.
pub enum Shows<'a> {
    Nothing,
    File(&'a str),
    Stale(&'a str),
    Loading,
    Failed(&'a str),
}

impl<'a> Shows<'a> {
    pub fn of(selected: Option<&'a str>, shown: Option<&'a str>, failed: bool) -> Shows<'a> {
        match (shown, selected) {
            (Some(s), Some(c)) if s == c => Shows::File(s),
            (Some(s), _) => Shows::Stale(s),
            (None, Some(c)) if failed => Shows::Failed(c),
            (None, Some(_)) => Shows::Loading,
            (None, None) => Shows::Nothing,
        }
    }
}

/// Names the file the preview shows, so a preview kept from the last file is never taken for the selected one.
/// Empty when it doesn't fit in `max` cells.
pub fn label(shows: Shows, max: usize) -> String {
    let (name, suffix) = match shows {
        Shows::Nothing => return String::new(),
        Shows::File(n) => (n, ""),
        Shows::Stale(n) => (n, " · loading…"),
        Shows::Loading => ("", "loading…"),
        Shows::Failed(n) => (n, " · can't show"),
    };
    let room = max.saturating_sub(2 + term::width(suffix));
    if (name.is_empty() && max < 2 + term::width(suffix)) || (!name.is_empty() && room < 4) {
        return String::new();
    }
    format!(" {}{suffix} ", tail(name, room).0)
}

/// The end of `s` in `max` cells, after a `…` when cut, so a long path keeps its folder name.
fn tail(s: &str, max: usize) -> (String, usize) {
    if term::width(s) <= max {
        return (s.to_string(), term::width(s));
    }
    if max == 0 {
        return (String::new(), 0);
    }
    let kept = ending(s, max - 1);
    (format!("…{kept}"), term::width(kept) + 1)
}

fn ending(s: &str, max: usize) -> &str {
    let inside = |c: char| matches!(c, '\u{200d}' | '\u{20e3}' | '\u{fe00}'..='\u{fe0f}' | '\u{1f3fb}'..='\u{1f3ff}') || crate::render::bidi::is_mark(c);
    let mut kept = "";
    for (i, c) in s.char_indices().rev() {
        if inside(c) || s[..i].ends_with('\u{200d}') {
            continue;
        }
        if term::width(&s[i..]) > max {
            break;
        }
        kept = &s[i..];
    }
    kept
}

fn home_short(p: &Path) -> String {
    let s = p.display().to_string();
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() && (s == h || s.starts_with(&format!("{h}/"))) => format!("~{}", &s[h.len()..]),
        _ => s,
    }
}

impl Picker {
    pub fn new(root: PathBuf) -> Picker {
        Picker {
            dir: root.clone(),
            root,
            note: None,
            entries: Vec::new(),
            rows: Vec::new(),
            query: String::new(),
            sel: 0,
            top: 0,
            done: false,
            rx: None,
            stop: Arc::default(),
            matcher: Matcher::new(Config::DEFAULT),
            pressed: false,
            pv: crate::config::get().file_list.preview,
            hidden: !crate::config::get().file_list.preview.show_by_default,
            scroll: None,
            all: false,
            wake: None,
            want: None,
            fresh: true,
            peek: None,
        }
    }

    pub fn configure(&mut self, old: &ListPreview, new: &ListPreview) {
        self.pv = *new;
        if old.show_by_default != new.show_by_default {
            self.hidden = !new.show_by_default;
        }
    }

    pub fn split(&self, cols: u16, rows: u16) -> Split {
        split(&self.pv, self.hidden, cols, rows)
    }

    /// The selected file first, then the files beside it. Empty when a folder or `..` is selected: only files
    /// preview as pages.
    pub fn around(&self) -> Vec<(&Path, SystemTime)> {
        let file = |i: usize| self.rows.get(i).map(|r| &self.entries[r.item]).filter(|e| e.kind == Kind::File).map(|e| (e.path.as_path(), e.mtime));
        let Some(first) = file(self.sel) else { return Vec::new() };
        let mut out = vec![first];
        out.extend(self.sel.checked_add(1).and_then(file));
        out.extend(self.sel.checked_sub(1).and_then(file));
        out
    }

    /// Moves the list to the folder `start` belongs in, unless `start` is already under the root.
    /// A new root clears the filter and shows the root. Returns whether the root changed.
    pub fn follow(&mut self, start: &Path, cwd: &Path) -> bool {
        if start.starts_with(&self.root) {
            return false;
        }
        let root = scope(start, cwd);
        if root == self.root {
            return false;
        }
        self.dir = root.clone();
        self.root = root;
        self.query.clear();
        true
    }

    /// Shows `folder`, or the root when `folder` is outside it, and selects `file` once it is listed. Another
    /// folder clears the filter. Takes effect on the next `list`.
    pub fn open_in(&mut self, folder: &Path, file: Option<&Path>) {
        let to = if folder.starts_with(&self.root) { folder } else { self.root.as_path() };
        if to != self.dir {
            self.dir = to.to_path_buf();
            self.query.clear();
        }
        self.want = file.map(Path::to_path_buf);
    }

    /// Stops the walk, if one is running. The next `list` starts over.
    pub fn halt(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Starts listing the folder again, keeping the filter. Below the root, `..` comes first.
    pub fn list(&mut self, wake: Sender<Event>) {
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.entries.clear();
        self.rows.clear();
        (self.sel, self.top) = (0, 0);
        self.scroll = None;
        self.peek = None;
        self.done = false;
        self.fresh = true;
        self.pressed = false;
        self.stop.store(true, Ordering::Relaxed);
        self.stop = Arc::default();
        self.wake = Some(wake.clone());
        if self.dir != self.root
            && let Some(up) = self.dir.parent()
        {
            self.entries.push(Entry { path: up.to_path_buf(), name: "..".into(), kind: Kind::Up, mtime: SystemTime::UNIX_EPOCH, ignored: false });
        }
        self.resort();
        walk(self.dir.clone(), self.all, tx, wake, self.stop.clone());
    }

    /// Waits up to `limit` for the walker's first batch, so a small folder shows whole at once.
    pub fn first_batch(&mut self, limit: Duration) {
        if let Some(Ok((entries, done))) = self.rx.as_ref().map(|rx| rx.recv_timeout(limit)) {
            self.entries.extend(entries);
            self.done |= done;
        }
        self.receive();
        self.resort();
    }

    /// Takes the batches the walker sent. Returns whether the list changed.
    pub fn receive(&mut self) -> bool {
        let Some(rx) = &self.rx else { return false };
        let mut got = false;
        while let Ok((entries, done)) = rx.try_recv() {
            self.entries.extend(entries);
            self.done |= done;
            got = true;
        }
        if got {
            self.resort();
        }
        got
    }

    /// Sorts the entries and filters them again. Selects the entry asked for once it is listed, else the first
    /// entry until a key moves the selection, else the same entry as before.
    fn resort(&mut self) {
        let keep = self.selected().map(Path::to_path_buf);
        self.entries.sort_by_cached_key(order);
        self.filter();
        let at = |p: &Path| self.rows.iter().position(|r| self.entries[r.item].path == p);
        let (wanted, kept) = (self.want.as_deref().and_then(at), keep.as_deref().and_then(at));
        if let Some(i) = wanted {
            self.sel = i;
            self.want = None;
            self.fresh = false;
        } else if self.fresh {
            self.sel = self.first();
        } else if let Some(i) = kept {
            self.sel = i;
        }
        if self.done {
            self.want = None;
        }
    }

    /// The first row after `..`, or 0.
    fn first(&self) -> usize {
        self.rows.iter().position(|r| self.entries[r.item].kind != Kind::Up).unwrap_or(0)
    }

    /// Keeps the entries whose name matches the filter, in the list's order. `..` always stays.
    fn filter(&mut self) {
        let pattern = Pattern::parse(&self.query, CaseMatching::Smart, Normalization::Smart);
        let mut buf = Vec::new();
        let mut rows = Vec::new();
        for (i, e) in self.entries.iter().enumerate() {
            if self.query.is_empty() || e.kind == Kind::Up {
                rows.push(Row { item: i, hits: vec![] });
                continue;
            }
            // Utf32Str::new counts graphemes, or bytes, in a name with combining marks (common in
            // macOS file names), but the hits are drawn per char, so it gets the chars.
            buf.clear();
            buf.extend(e.name.chars());
            let text = if e.name.is_ascii() { Utf32Str::Ascii(e.name.as_bytes()) } else { Utf32Str::Unicode(&buf) };
            let mut hits = Vec::new();
            if pattern.indices(text, &mut self.matcher, &mut hits).is_some() {
                hits.sort_unstable();
                hits.dedup();
                rows.push(Row { item: i, hits });
            }
        }
        self.rows = rows;
        self.sel = self.sel.min(self.rows.len().saturating_sub(1));
    }

    fn chosen(&self) -> Option<&Entry> {
        self.rows.get(self.sel).map(|r| &self.entries[r.item])
    }

    pub fn selected(&self) -> Option<&Path> {
        self.chosen().map(|e| e.path.as_path())
    }

    /// The selected folder, when a folder or `..` is selected.
    pub fn selected_folder(&self) -> Option<&Path> {
        self.chosen().filter(|e| e.kind != Kind::File).map(|e| e.path.as_path())
    }

    fn scroll(&self) -> Option<&Scroll> {
        self.scroll.as_ref().filter(|s| Some(s.path.as_path()) == self.selected())
    }

    pub fn preview_rows(&self) -> u32 {
        self.scroll().map_or(0, |s| s.rows)
    }

    /// Caps the scroll at `max` rows and applies any scroll asked for past the old cap. Only a known `end` pulls it
    /// back.
    pub fn limit_preview(&mut self, max: u32, end: bool) {
        let Some(path) = self.selected().map(Path::to_path_buf) else { return };
        let (rows, ahead) = self.scroll().map_or((0, 0), |s| (s.rows, s.ahead));
        let max = if end { max } else { max.max(rows) };
        let to = rows.saturating_add(ahead).min(max);
        let ahead = if end { 0 } else { rows.saturating_add(ahead) - to };
        self.scroll = Some(Scroll { path, rows: to, max, end, ahead });
    }

    pub fn set_preview_rows(&mut self, rows: u32) {
        let Some(path) = self.selected().map(Path::to_path_buf) else { return };
        let (max, end) = self.scroll().map_or((0, false), |s| (s.max, s.end));
        self.scroll = Some(Scroll { path, rows, max: max.max(rows), end, ahead: 0 });
    }

    fn scroll_preview(&mut self, down: bool, by: u32) -> Pick {
        let sel = self.selected().map(Path::to_path_buf);
        let Some(s) = self.scroll.as_mut().filter(|s| Some(&s.path) == sel.as_ref()) else { return Pick::Nothing };
        let (rows, ahead) = (s.rows, s.ahead);
        if down {
            let want = rows.saturating_add(ahead).saturating_add(by);
            s.rows = want.min(s.max);
            // Past what is drawn, the rest waits for the next part.
            s.ahead = if s.end { 0 } else { want - s.rows };
        } else {
            (s.rows, s.ahead) = (rows.saturating_sub(by), 0);
        }
        if (s.rows, s.ahead) == (rows, ahead) { Pick::Nothing } else { Pick::Redraw }
    }

    fn move_by(&mut self, d: isize) -> Pick {
        self.fresh = false;
        self.want = None;
        let last = self.rows.len().saturating_sub(1);
        let to = self.sel.saturating_add_signed(d).min(last);
        if to == self.sel {
            return Pick::Nothing;
        }
        self.sel = to;
        Pick::Redraw
    }

    fn edit(&mut self, f: impl FnOnce(&mut String)) -> Pick {
        let before = self.query.clone();
        f(&mut self.query);
        if self.query == before {
            return Pick::Nothing;
        }
        self.top = 0;
        self.filter();
        self.sel = self.first();
        Pick::Redraw
    }

    /// Opens the selected file, or lists the selected folder. `..` selects the folder it leaves.
    fn choose(&mut self) -> Pick {
        let Some((path, kind)) = self.chosen().map(|e| (e.path.clone(), e.kind)) else { return Pick::Nothing };
        match kind {
            Kind::File => Pick::Open(path),
            Kind::Dir => self.enter(path, None),
            Kind::Up => {
                let left = self.dir.clone();
                self.enter(path, Some(left))
            }
        }
    }

    fn enter(&mut self, dir: PathBuf, select: Option<PathBuf>) -> Pick {
        self.dir = dir;
        self.query.clear();
        self.want = select;
        let wake = self.wake.clone().unwrap_or_else(|| mpsc::channel().0);
        self.list(wake);
        Pick::Redraw
    }

    pub fn handle(&mut self, key: Key, cols: u16, rows: u16) -> Pick {
        let noted = self.note.take().is_some();
        let before = self.selected().map(Path::to_path_buf);
        let pick = self.key(key, self.split(cols, rows));
        if self.selected() != before.as_deref() {
            self.scroll = None;
        }
        match pick {
            Pick::Nothing if noted => Pick::Redraw,
            p => p,
        }
    }

    fn key(&mut self, key: Key, split: Split) -> Pick {
        let page = split.list_rows as isize;
        if let (Some(a), Some(cmd)) = (split.preview, crate::config::get().keys.preview(key)) {
            let screen = u32::from(a.rows).saturating_sub(2).max(1);
            return match cmd {
                Cmd::PreviewLineDown | Cmd::PreviewLineUp => self.scroll_preview(cmd == Cmd::PreviewLineDown, 1),
                _ => self.scroll_preview(cmd == Cmd::PreviewScreenDown, screen),
            };
        }
        match key {
            Key::Enter => self.choose(),
            Key::Esc => Pick::Close,
            Key::Ctrl('c') => Pick::Quit,
            Key::Ctrl('z') => Pick::Suspend,
            Key::Ctrl('t') => {
                self.hidden = !self.hidden;
                Pick::Redraw
            }
            Key::Ctrl('g') => {
                self.all = !self.all;
                if let Some(wake) = self.wake.clone() {
                    self.want = self.selected().map(Path::to_path_buf);
                    self.list(wake);
                }
                Pick::Redraw
            }
            Key::WheelUp(col, row) | Key::WheelDown(col, row) if split.in_preview(col, row) => self.scroll_preview(matches!(key, Key::WheelDown(..)), super::app::WHEEL),
            Key::Up | Key::Ctrl('p') | Key::WheelUp(..) => self.move_by(-1),
            Key::Down | Key::Ctrl('n') | Key::WheelDown(..) => self.move_by(1),
            Key::PageUp => self.move_by(-page),
            Key::PageDown => self.move_by(page),
            Key::Home => self.move_by(isize::MIN / 2),
            Key::End => self.move_by(isize::MAX / 2),
            Key::Backspace => self.edit(|q| {
                q.pop();
            }),
            Key::Ctrl('u') => self.edit(String::clear),
            Key::Ctrl('w') => self.edit(|q| {
                let keep = q.trim_end().char_indices().rfind(|(_, c)| c.is_whitespace()).map_or(0, |(i, c)| i + c.len_utf8());
                q.truncate(keep);
            }),
            Key::Char(c) if !c.is_control() => self.edit(|q| q.push(c)),
            Key::Mouse(Click::Press, col, row) => {
                self.pressed = split.row_at(col, row).is_some();
                Pick::Nothing
            }
            Key::Mouse(Click::Release, _, _) if !std::mem::take(&mut self.pressed) => Pick::Nothing,
            Key::Mouse(Click::Release, col, row) => match split.row_at(col, row).map(|r| r + self.top).filter(|&i| i < self.rows.len()) {
                Some(i) => {
                    (self.sel, self.fresh, self.want) = (i, false, None);
                    self.choose()
                }
                None => Pick::Nothing,
            },
            _ => Pick::Nothing,
        }
    }

    pub fn typed(&self, cols: u16) -> Option<String> {
        Some(term::printable(&self.query)).filter(|q| term::width(q) <= usize::from(cols).saturating_sub(4))
    }

    /// Draws the list over the whole screen, then puts the cursor at the end of the filter.
    pub fn draw(&mut self, out: &mut String, cols: u16, rows: u16, pal: &Palette) {
        let split = self.split(cols, rows);
        let cols = usize::from(cols);
        let shown = split.list_rows;
        let list_w = split.list_cols;
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + shown {
            self.top = self.sel + 1 - shown;
        }
        let (dim, text, bright) = (fg(pal.fg_muted), fg(pal.fg), format!("\x1b[1m{}", fg(pal.fg_bright)));
        let reset = pal.reset();
        // Not ESC[2J: Rex deletes unplaced images on a full clear, and the kept previews are unplaced.
        out.push_str(&reset);
        for r in 1..=rows {
            out.push_str(&format!("\x1b[{r};1H\x1b[2K"));
        }
        let with = if self.all { " with hidden" } else { "" };
        let total = self.entries.iter().filter(|e| e.kind != Kind::Up).count();
        let dirs = self.entries.iter().filter(|e| e.kind == Kind::Dir).count();
        let ups = self.rows.iter().filter(|r| self.entries[r.item].kind == Kind::Up).count();
        let count = if let Some(n) = &self.note {
            term::printable(n)
        } else if !self.done {
            format!("{}{with}, listing…", counted(total, "entry", "entries"))
        } else if total >= CAP {
            format!("first {CAP} entries{with}")
        } else if self.query.is_empty() {
            format!("{}, {}{with}", counted(dirs, "folder", "folders"), counted(total - dirs, "file", "files"))
        } else {
            format!("{} of {}{with}", self.rows.len() - ups, counted(total, "entry", "entries"))
        };
        let (where_, ww) = tail(&term::printable(&home_short(&self.dir)), cols.saturating_sub(term::width(&count) + 4));
        let pad = cols.saturating_sub(ww + term::width(&count) + 2);
        out.push_str(&format!("\x1b[1;1H {bright}{where_}{reset}{}{dim}{count}{reset}", " ".repeat(pad)));
        let (q, qw) = term::fit(&term::printable(&self.query), cols.saturating_sub(4));
        out.push_str(&format!("\x1b[2;1H {bright}>{reset} {text}{q}{reset}"));
        out.push_str(&format!("\x1b[3;1H {}{}{reset}", fg(pal.border), "─".repeat(cols.saturating_sub(2))));
        if self.done && self.rows.len() == ups {
            let msg = if total == 0 { "No folders or Markdown files here" } else { "No entries match" };
            out.push_str(&format!("\x1b[{};{}H{dim}{msg}{reset}", usize::from(split.list_row) + 1 + ups, split.list_col + 3));
        }
        self.top = self.top.min(self.rows.len());
        let visible = &self.rows[self.top..self.rows.len().min(self.top + shown)];
        for (n, r) in visible.iter().enumerate() {
            let e = &self.entries[r.item];
            let active = self.top + n == self.sel;
            let bg = if active { bg(pal.selection_bg) } else { String::new() };
            let base = format!("{reset}{bg}{}", e.color(pal));
            let (name, nw) = styled(&e.name, &r.hits, list_w.saturating_sub(4), &base, &format!("{bg}{bright}"));
            // The selection's background runs the list's whole width.
            let pad = " ".repeat(list_w.saturating_sub(3 + nw));
            out.push_str(&format!("\x1b[{};{}H{base} {} {name}{base}{pad}{reset}", usize::from(split.list_row) + 1 + n, split.list_col + 1, e.icon(active)));
        }
        if let Some(a) = split.preview {
            self.draw_peek(out, a, pal);
        }
        if let (Some(a), Some((vertical, at))) = (split.preview, split.border()) {
            let line = fg(pal.border);
            if vertical {
                for r in a.row..a.row + a.rows {
                    out.push_str(&format!("\x1b[{};{}H{line}│{reset}", r + 1, at + 1));
                }
            } else {
                out.push_str(&format!("\x1b[{};2H{line}{}{reset}", at + 1, "─".repeat(cols.saturating_sub(2))));
            }
        }
        let mut hints: Vec<(String, &str)> =
            [("↑↓", "move"), ("Enter", "open"), ("Esc", "back"), ("Ctrl-u", "clear"), ("Ctrl-t", "preview"), ("Ctrl-g", "hidden")].map(|(k, l)| (k.to_string(), l)).into();
        // Before Ctrl-g's, so it fits in 80 columns.
        if split.preview.is_some()
            && let Some(k) = scroll_hint(&crate::config::get().keys)
        {
            hints.insert(hints.len() - 1, (k, "scroll"));
        }
        let mut bottom = String::new();
        let mut bw = 1;
        for (k, l) in hints {
            let w = term::width(&k) + term::width(l) + 3;
            if bw + w > cols {
                break;
            }
            bottom.push_str(&format!("{}{k}{dim} {l}  ", fg(pal.fg_bright)));
            bw += w;
        }
        out.push_str(&format!("\x1b[{rows};1H{} {bottom}{}{reset}", bg(pal.bar_bg), " ".repeat(cols.saturating_sub(bw))));
        out.push_str(&format!("\x1b[2;{}H\x1b[?25h", 4 + qw));
    }

    /// With a folder or `..` selected, lists what it holds in the preview's area, with its name above.
    fn draw_peek(&mut self, out: &mut String, a: Area, pal: &Palette) {
        let Some(path) = self.selected_folder().map(Path::to_path_buf) else { return };
        if self.peek.as_ref().is_none_or(|p| p.path != path || p.all != self.all) {
            let mut entries = Vec::new();
            read_folder(&path, self.all, |e| {
                entries.push(e);
                entries.len() < CAP
            });
            entries.sort_by_cached_key(order);
            self.peek = Some(Peek { path: path.clone(), all: self.all, entries });
        }
        let Some(peek) = &self.peek else { return };
        let (dim, reset) = (fg(pal.fg_muted), pal.reset());
        let room = usize::from(a.cols).saturating_sub(4);
        let fits = usize::from(a.rows);
        let more = peek.entries.len() > fits;
        let take = if more { fits.saturating_sub(1) } else { peek.entries.len() };
        for (r, e) in (a.row + 1..).zip(&peek.entries[..take]) {
            let color = e.color(pal);
            let (name, _) = styled(&e.name, &[], room, &color, &color);
            out.push_str(&format!("\x1b[{r};{}H{color}{} {name}{reset}", a.col + 2, e.icon(false)));
        }
        if more {
            out.push_str(&format!("\x1b[{};{}H{dim}… {} more{reset}", a.row + a.rows, a.col + 2, peek.entries.len() - take));
        }
        if peek.entries.is_empty() {
            out.push_str(&format!("\x1b[{};{}H{dim}No folders or Markdown files{reset}", a.row + 1, a.col + 2));
        }
        let rel = path.strip_prefix(&self.root).unwrap_or(&path);
        let name = if rel.as_os_str().is_empty() { path.file_name().map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy()) } else { rel.to_string_lossy() };
        let text = label(Shows::File(&format!("{}/", term::printable(&name))), usize::from(a.cols).saturating_sub(4));
        if !text.is_empty() && a.row > 0 {
            out.push_str(&format!("\x1b[{};{}H{dim}{text}{reset}", a.row, a.col + 3));
        }
    }
}

fn scroll_hint(keys: &Keymap) -> Option<String> {
    let name = |c| keys.binds(c).next().map(Bind::name);
    match (name(Cmd::PreviewLineDown), name(Cmd::PreviewLineUp)) {
        (Some(d), Some(u)) => Some(match (d.starts_with("Ctrl-"), u.strip_prefix("Ctrl-")) {
            (true, Some(short)) => format!("{d}/{short}"),
            _ => format!("{d}/{u}"),
        }),
        (Some(k), None) | (None, Some(k)) => Some(k),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{NarrowPosition, Size};

    #[test]
    fn a_name_counts_whole_emoji() {
        for text in ["⚙\u{fe0f} set", "👍🏽 ok", "👨\u{200d}💻 dev", "سلام"] {
            assert_eq!(styled(text, &[], 20, "", ""), (text.to_string(), term::width(text)));
        }
        assert_eq!(tail("notes/👍🏽/سلام", 6), ("…/سلام".to_string(), 6));
        assert_eq!(styled("👍🏽👍🏽👍🏽", &[], 5, "", ""), ("👍🏽👍🏽…".to_string(), 5));
    }

    #[test]
    fn listed_by_default_is_md_or_markdown_in_any_case() {
        for f in ["a.md", "a.MD", "a.markdown", "dir.d/a.Markdown"] {
            assert!(listed(Path::new(f)), "{f}");
        }
        for f in ["a.mdx", "a.mdown", "a.mkd", "a.txt", "md", "a.md.bak"] {
            assert!(!listed(Path::new(f)), "{f}");
        }
    }

    fn dark() -> Palette {
        crate::theme::builtin("github-dark").unwrap().palette
    }

    #[test]
    fn a_light_theme_paints_the_list_light() {
        let light = crate::theme::builtin("github-light").unwrap().palette;
        let mut p = picker(vec![folder("d"), file("a.md"), file("b.md")]);
        p.handle(Key::Down, 60, 10);
        let mut out = String::new();
        p.draw(&mut out, 60, 10, &light);
        let colors = [light.bg, light.fg, light.fg_muted, light.fg_bright, light.selection_bg, light.bar_bg, light.border, light.link];
        let drawn = crate::viewer::sgr_colors(&out);
        for c in colors {
            assert!(drawn.contains(&c), "{c:?} not drawn");
        }
        assert!(drawn.iter().all(|c| colors.contains(c)), "{drawn:?}");
        assert!(out.starts_with(&format!("\x1b[0m{}\x1b[1;1H\x1b[2K", crate::theme::bg(light.bg))));
        assert!(!out.contains("\x1b[2J"), "a full clear drops the previews in Rex");
    }

    fn entry_of(name: &str, kind: Kind) -> Entry {
        Entry { path: PathBuf::from("/r").join(name), name: name.into(), kind, mtime: SystemTime::UNIX_EPOCH, ignored: false }
    }

    fn file(name: &str) -> Entry {
        entry_of(name, Kind::File)
    }

    fn folder(name: &str) -> Entry {
        entry_of(name, Kind::Dir)
    }

    fn picker(entries: Vec<Entry>) -> Picker {
        let mut p = Picker::new(PathBuf::from("/r"));
        p.done = true;
        p.entries.extend(entries);
        p.resort();
        p
    }

    fn names(p: &Picker) -> Vec<&str> {
        p.rows.iter().map(|r| p.entries[r.item].name.as_str()).collect()
    }

    fn typed(p: &mut Picker, s: &str) {
        for c in s.chars() {
            p.handle(Key::Char(c), 80, 24);
        }
    }

    /// A folder for one test, emptied first. `files` ending in `/` are folders.
    fn tree(tag: &str, files: &[&str]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mddog-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in files {
            let p = dir.join(f);
            if f.ends_with('/') {
                std::fs::create_dir_all(p).unwrap();
            } else {
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, "# T\n").unwrap();
            }
        }
        std::fs::canonicalize(dir).unwrap()
    }

    /// Waits for the walk to end, then gives the rows' names in order.
    fn walked(p: &mut Picker) -> Vec<String> {
        let until = Instant::now() + Duration::from_secs(5);
        while !p.done && Instant::now() < until {
            p.receive();
        }
        names(p).into_iter().map(String::from).collect()
    }

    fn ignored(p: &Picker) -> Vec<&str> {
        p.rows.iter().map(|r| &p.entries[r.item]).filter(|e| e.ignored).map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn hits_count_chars_in_decomposed_names() {
        let mut p = picker(vec![file("cafe\u{301}.md"), file("re\u{301}sume\u{301}.md")]);
        typed(&mut p, "md");
        let hits: Vec<Vec<u32>> = p.rows.iter().map(|r| r.hits.clone()).collect();
        assert_eq!(hits, [vec![6, 7], vec![9, 10]]);
    }

    #[test]
    fn p01_folders_first_then_files_a_to_z() {
        let p = picker(vec![file("b.md"), folder("zeta"), file("A.md"), folder("Alpha"), file("c.md")]);
        assert_eq!(names(&p), ["Alpha", "zeta", "A.md", "b.md", "c.md"]);
        assert_eq!(p.selected(), Some(Path::new("/r/Alpha")));
    }

    #[test]
    fn p02_typing_filters_names_in_this_folder() {
        let mut p = picker(vec![folder("docs"), file("README.md"), file("readme-notes.md"), file("x.md")]);
        typed(&mut p, "readme");
        assert_eq!(names(&p), ["readme-notes.md", "README.md"]);
        assert_eq!(p.rows[1].hits, [0, 1, 2, 3, 4, 5]);
        p.handle(Key::Ctrl('u'), 80, 24);
        assert_eq!(p.rows.len(), 4);
        typed(&mut p, "doc");
        assert_eq!(names(&p), ["docs"], "folders match by name too");
        typed(&mut p, "zzz");
        assert!(p.rows.is_empty());
        assert_eq!(p.handle(Key::Enter, 80, 24), Pick::Nothing);
    }

    #[test]
    fn p03_arrows_and_ctrl_n_p_move() {
        let mut p = picker(vec![file("a.md"), file("b.md"), file("c.md")]);
        assert_eq!(p.handle(Key::Down, 80, 24), Pick::Redraw);
        p.handle(Key::Ctrl('n'), 80, 24);
        assert_eq!(p.selected(), Some(Path::new("/r/c.md")));
        assert_eq!(p.handle(Key::Down, 80, 24), Pick::Nothing);
        p.handle(Key::Ctrl('p'), 80, 24);
        p.handle(Key::Up, 80, 24);
        assert_eq!(p.selected(), Some(Path::new("/r/a.md")));
        p.handle(Key::End, 80, 24);
        assert_eq!(p.selected(), Some(Path::new("/r/c.md")));
        p.handle(Key::Home, 80, 24);
        assert_eq!(p.selected(), Some(Path::new("/r/a.md")));
    }

    #[test]
    fn p04_enter_opens_and_esc_closes() {
        let mut p = picker(vec![file("a.md"), file("b.md")]);
        p.handle(Key::Down, 80, 24);
        assert_eq!(p.handle(Key::Enter, 80, 24), Pick::Open(PathBuf::from("/r/b.md")));
        assert_eq!(p.handle(Key::Esc, 80, 24), Pick::Close);
        assert_eq!(p.handle(Key::Ctrl('c'), 80, 24), Pick::Quit);
        assert_eq!(p.handle(Key::Char('q'), 80, 24), Pick::Redraw);
    }

    #[test]
    fn p05_click_opens_a_row() {
        let mut p = picker(vec![file("a.md"), file("b.md")]);
        let mut click = |row| {
            p.handle(Key::Mouse(Click::Press, 5, row), 80, 24);
            p.handle(Key::Mouse(Click::Release, 5, row), 80, 24)
        };
        assert_eq!(click(5), Pick::Open(PathBuf::from("/r/b.md")));
        assert_eq!(click(9), Pick::Nothing);
        assert_eq!(click(2), Pick::Nothing);
        // The release of a drag begun on the page, before Ctrl-p opened the list.
        assert_eq!(p.handle(Key::Mouse(Click::Release, 5, 5), 80, 24), Pick::Nothing);
    }

    #[test]
    fn enter_on_a_folder_lists_it_and_clears_the_filter() {
        let dir = tree("enter", &["a.md", "sub/b.md", "sub/deep/c.md", "sub/notes.txt"]);
        let (wake, _w) = mpsc::channel();
        let mut p = Picker::new(dir.clone());
        p.list(wake);
        assert_eq!(walked(&mut p), ["sub", "a.md"]);
        typed(&mut p, "su");
        assert_eq!(p.handle(Key::Enter, 80, 24), Pick::Redraw);
        assert_eq!((p.dir.as_path(), p.query.as_str()), (dir.join("sub").as_path(), ""));
        assert_eq!(walked(&mut p), ["..", "deep", "b.md"]);
        assert_eq!(p.selected(), Some(dir.join("sub/deep").as_path()), "the first entry after .. is selected");
        // A click on a folder does what Enter does.
        p.handle(Key::Mouse(Click::Press, 5, 5), 80, 24);
        assert_eq!(p.handle(Key::Mouse(Click::Release, 5, 5), 80, 24), Pick::Redraw);
        assert_eq!(walked(&mut p), ["..", "c.md"]);
        assert_eq!(p.handle(Key::Enter, 80, 24), Pick::Open(dir.join("sub/deep/c.md")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dot_dot_goes_up_and_selects_the_folder_left() {
        let dir = tree("up", &["a.md", "sub/b.md", "sub/deep/c.md"]);
        let (wake, _w) = mpsc::channel();
        let mut p = Picker::new(dir.clone());
        p.open_in(&dir.join("sub/deep"), None);
        p.list(wake);
        assert_eq!(walked(&mut p), ["..", "c.md"]);
        p.handle(Key::Home, 80, 24);
        assert_eq!(p.handle(Key::Enter, 80, 24), Pick::Redraw);
        assert_eq!(walked(&mut p), ["..", "deep", "b.md"]);
        assert_eq!(p.selected(), Some(dir.join("sub/deep").as_path()));
        p.handle(Key::Home, 80, 24);
        p.handle(Key::Enter, 80, 24);
        assert_eq!(walked(&mut p), ["sub", "a.md"], "no .. at the root");
        assert_eq!(p.selected(), Some(dir.join("sub").as_path()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn typing_keeps_dot_dot_and_selects_the_first_match() {
        let mut p = picker(vec![file("a.md"), file("b.md")]);
        p.dir = PathBuf::from("/r/sub");
        p.entries.push(entry_of("..", Kind::Up));
        p.resort();
        typed(&mut p, "b");
        assert_eq!(names(&p), ["..", "b.md"]);
        assert_eq!(p.selected(), Some(Path::new("/r/b.md")));
        typed(&mut p, "zz");
        assert_eq!(names(&p), [".."]);
        let mut out = String::new();
        p.draw(&mut out, 80, 24, &dark());
        assert!(out.contains("No entries match"));
    }

    #[test]
    fn ctrl_p_opens_in_the_file_s_folder_with_it_selected() {
        let dir = tree("open-in", &["a.md", "sub/b.md", "sub/c.md", "sub/d.md"]);
        let (wake, _w) = mpsc::channel();
        let mut p = Picker::new(dir.clone());
        p.query = "x".into();
        p.open_in(&dir.join("sub"), Some(&dir.join("sub/c.md")));
        assert_eq!(p.query, "", "another folder clears the filter");
        p.list(wake.clone());
        assert_eq!(walked(&mut p), ["..", "b.md", "c.md", "d.md"]);
        assert_eq!(p.selected(), Some(dir.join("sub/c.md").as_path()));
        // A folder outside the root shows the root.
        p.open_in(Path::new("/"), None);
        p.list(wake);
        assert_eq!(walked(&mut p), ["sub", "a.md"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn around_skips_folders() {
        let mut p = picker(vec![folder("d"), file("a.md"), file("b.md")]);
        assert!(p.around().is_empty(), "a selected folder has no page to preview");
        p.handle(Key::Down, 80, 24);
        let names = |p: &Picker| p.around().iter().map(|(f, _)| f.file_name().unwrap().to_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(names(&p), ["a.md", "b.md"]);
        assert_eq!(p.selected_folder(), None);
        p.handle(Key::Up, 80, 24);
        assert_eq!(p.selected_folder(), Some(Path::new("/r/d")));
    }

    #[test]
    fn a_selected_folder_previews_its_entries_as_text() {
        let dir = tree("peek", &["a.md", "docs/x.md", "docs/inner/", "docs/y.txt", "empty/"]);
        let (wake, _w) = mpsc::channel();
        let mut p = Picker::new(dir.clone());
        (p.pv, p.hidden) = (ListPreview::default(), false);
        p.list(wake);
        walked(&mut p);
        assert_eq!(p.selected(), Some(dir.join("docs").as_path()));
        let mut out = String::new();
        p.draw(&mut out, 150, 40, &dark());
        // At 150x40 the preview starts at column 76 and row 4, with its label on row 3.
        let link = fg(dark().link);
        assert!(out.contains(&format!("\x1b[4;77H{link}{ICON_DIR} {link}inner")), "{out}");
        assert!(out.contains(&format!("{ICON_FILE} {}x.md", fg(dark().fg))));
        assert!(!out.contains("y.txt"));
        assert!(out.contains(" docs/ "), "the label names the folder");
        p.handle(Key::Down, 150, 40);
        let mut out = String::new();
        p.draw(&mut out, 150, 40, &dark());
        assert!(out.contains("No folders or Markdown files"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_relist_after_scrolling_draws() {
        let (wake, _w) = mpsc::channel();
        let mut p = picker((0..50).map(|i| file(&format!("f{i:02}.md"))).collect());
        p.handle(Key::End, 80, 10);
        p.draw(&mut String::new(), 80, 10, &dark());
        assert!(p.top > 0);
        p.root = std::env::temp_dir().join("mddog-no-such-dir");
        p.dir = p.root.clone();
        p.list(wake);
        p.draw(&mut String::new(), 80, 10, &dark());
        assert_eq!(p.top, 0, "the emptied list scrolls back to its top");
    }

    #[test]
    fn ctrl_w_deletes_after_wide_space() {
        let mut p = picker(vec![]);
        typed(&mut p, "a\u{3000}b");
        p.handle(Key::Ctrl('w'), 80, 24);
        assert_eq!(p.query, "a\u{3000}");
    }

    #[test]
    fn a_note_cannot_send_escapes() {
        let mut p = picker(vec![]);
        p.note = Some("Can't open \x1b]0;x\x07a.md".into());
        let mut out = String::new();
        p.draw(&mut out, 80, 10, &dark());
        assert!(!out.contains("\x1b]0;"));
    }

    #[test]
    fn a_new_batch_keeps_the_selection() {
        let mut p = picker(vec![file("a.md"), file("b.md")]);
        p.handle(Key::Down, 80, 24);
        p.entries.extend(vec![file("0.md")]);
        p.resort();
        assert_eq!(p.selected(), Some(Path::new("/r/b.md")));
    }

    #[test]
    fn scope_is_the_git_root_or_the_folder() {
        let dir = std::env::temp_dir().join(format!("mddog-scope-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("repo/.git")).unwrap();
        std::fs::create_dir_all(dir.join("repo/docs")).unwrap();
        std::fs::create_dir_all(dir.join("plain")).unwrap();
        assert_eq!(scope(&dir.join("repo/docs"), &dir), dir.join("repo"));
        assert_eq!(scope(&dir.join("plain"), &dir.join("plain")), dir.join("plain"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_list_follows_the_file_to_another_repo() {
        let dir = std::env::temp_dir().join(format!("mddog-follow-{}", std::process::id()));
        for d in ["a/.git", "a/docs", "a/sub/.git", "b/.git", "b/docs", "notes"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let mut p = Picker::new(dir.join("a"));
        p.query = "x".into();
        assert!(!p.follow(&dir.join("a/docs"), &dir));
        assert!(!p.follow(&dir.join("a/sub"), &dir), "a repo inside the root keeps the root");
        assert_eq!(p.query, "x");
        assert!(p.follow(&dir.join("b/docs"), &dir));
        assert_eq!((p.root.as_path(), p.dir.as_path(), p.query.as_str()), (dir.join("b").as_path(), dir.join("b").as_path(), ""));
        // A list of a plain folder keeps it for its own files and follows a file into a repo.
        let mut p = Picker::new(dir.join("notes"));
        assert!(!p.follow(&dir.join("notes"), &dir));
        assert!(p.follow(&dir.join("b/docs"), &dir));
        assert_eq!(p.root, dir.join("b"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn walk_skips_hidden_and_other_files_and_marks_ignored_ones() {
        let dir = tree("walk", &["a.md", "b.MD", "c.markdown", "d.txt", "e.mdx", ".hidden/e.md", ".h.md", "ignored/f.md", "sub/g.md", "empty/", "scripts/run.sh"]);
        std::fs::write(dir.join(".gitignore"), "ignored/\nb.MD\nd.txt\n").unwrap();
        let (wake, _w) = mpsc::channel();
        let mut p = Picker::new(dir.clone());
        p.list(wake);
        assert_eq!(walked(&mut p), ["empty", "ignored", "scripts", "sub", "a.md", "b.MD", "c.markdown"], "folders show even without Markdown inside");
        assert_eq!(ignored(&p), ["ignored", "b.MD"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ctrl_g_adds_hidden_entries_but_not_dependencies() {
        let dir = tree(
            "walk-all",
            &[
                "a.md",
                ".h.md",
                ".i.md",
                "ign.md",
                ".claude/plan.md",
                "notes/n.md",
                "node_modules/pkg/README.md",
                ".venv/lib/README.md",
                "target/doc/x.md",
                "vendor/tracked.md",
                ".git/x.md",
                "clone/.git/HEAD",
                "clone/README.md",
            ],
        );
        std::fs::write(dir.join(".gitignore"), "notes/\nnode_modules/\n.venv/\ntarget/\nclone/\nign.md\n.i.md\n").unwrap();
        std::fs::create_dir(dir.join("web")).unwrap();
        std::fs::write(dir.join("web/.gitignore"), "node_modules\n").unwrap();
        std::os::unix::fs::symlink(dir.join("node_modules"), dir.join("web/node_modules")).unwrap();
        let (wake, _w) = mpsc::channel();
        let mut p = Picker::new(dir.clone());
        p.list(wake);
        assert_eq!(walked(&mut p), ["notes", "vendor", "web", "a.md", "ign.md"]);
        p.handle(Key::Down, 80, 24);
        typed(&mut p, "a");
        assert_eq!(p.handle(Key::Ctrl('g'), 80, 24), Pick::Redraw);
        assert_eq!(p.query, "a", "the filter stays");
        p.handle(Key::Ctrl('u'), 80, 24);
        assert_eq!(walked(&mut p), [".claude", "notes", "vendor", "web", ".h.md", ".i.md", "a.md", "ign.md"]);
        assert_eq!(ignored(&p), ["notes", ".i.md", "ign.md"], "a hidden entry is dimmed only when Git ignores it too");
        assert_eq!(p.selected(), Some(dir.join("a.md").as_path()), "the selection stays");
        let mut out = String::new();
        p.draw(&mut out, 100, 24, &dark());
        assert!(out.contains("with hidden"), "the header says hidden entries show");
        p.handle(Key::Ctrl('g'), 80, 24);
        assert_eq!(walked(&mut p), ["notes", "vendor", "web", "a.md", "ign.md"]);
        p.enter(dir.join("web"), None);
        assert_eq!(walked(&mut p), [".."], "a link to a dependency folder stays out too");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_ignored_folder_opens_with_its_entries_in_normal_colors() {
        let dir = tree("walk-inside", &["campaigns/north/n.md", "campaigns/c.md", "campaigns/draft.md"]);
        std::fs::write(dir.join(".gitignore"), "campaigns/\ndraft.md\n").unwrap();
        let (wake, _w) = mpsc::channel();
        let mut p = Picker::new(dir.clone());
        p.list(wake);
        assert_eq!(walked(&mut p), ["campaigns"]);
        assert_eq!(ignored(&p), ["campaigns"]);
        assert_eq!(p.handle(Key::Enter, 80, 24), Pick::Redraw);
        assert_eq!(walked(&mut p), ["..", "north", "c.md", "draft.md"]);
        assert_eq!(ignored(&p), ["draft.md"], "only a rule that names the entry itself dims it");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_dot_ignore_file_still_hides_entries() {
        let dir = tree("walk-dot-ignore", &["a.md", "b.md", "gone/x.md", "kept/y.md"]);
        std::fs::write(dir.join(".gitignore"), "gone/\nkept/\n").unwrap();
        std::fs::write(dir.join(".ignore"), "gone/\nb.md\n").unwrap();
        let (wake, _w) = mpsc::channel();
        let mut p = Picker::new(dir.clone());
        p.list(wake);
        assert_eq!(walked(&mut p), ["kept", "a.md"]);
        p.handle(Key::Ctrl('g'), 80, 24);
        assert_eq!(walked(&mut p), ["kept", "a.md"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ignored_entries_are_dimmed_in_the_list_and_the_folder_preview() {
        let dir = tree("dimmed", &["sub/own/x.md", "sub/off/y.md", "sub/off.md", "off/z.md"]);
        std::fs::write(dir.join(".gitignore"), "off/\noff.md\n").unwrap();
        let (wake, _w) = mpsc::channel();
        let mut p = Picker::new(dir.clone());
        p.list(wake);
        assert_eq!(walked(&mut p), ["off", "sub"]);
        let (dim, link, sel) = (fg(dark().fg_muted), fg(dark().link), bg(dark().selection_bg));
        let mut out = String::new();
        p.draw(&mut out, 130, 24, &dark());
        assert!(out.contains(&format!("{sel}{dim} {ICON_DIR_OPEN} ")), "dimmed while selected too: {out}");
        assert!(out.contains(&format!("{link} {ICON_DIR} ")), "{out}");
        p.handle(Key::Down, 130, 24);
        out.clear();
        p.draw(&mut out, 130, 24, &dark());
        for want in [format!("{dim}{ICON_DIR} {dim}off"), format!("{link}{ICON_DIR} {link}own"), format!("{dim}{ICON_FILE} {dim}off.md")] {
            assert!(out.contains(&want), "{want:?} not in {out}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rows_fit_the_width_and_mark_matches() {
        let mut p = picker(vec![file("a-very-long-file-name-that-goes-on-and-on.md")]);
        typed(&mut p, "long");
        let mut out = String::new();
        p.draw(&mut out, 40, 10, &dark());
        assert!(out.contains(&format!("{ICON_FILE} ")));
        assert!(out.contains('…'));
        assert!(out.contains(&bg(dark().selection_bg)), "the selection is a bar");
        assert_eq!(tail("/a/long/path", 6), ("…/path".to_string(), 6));
        assert_eq!(tail("/a", 6), ("/a".to_string(), 2));
        let (s, w) = styled("abcdef", &[1, 2], 4, "B", "H");
        assert_eq!((s.as_str(), w), ("BaHbcB…", 4));
    }

    #[test]
    fn the_header_counts_folders_and_files() {
        let mut p = picker(vec![folder("d"), file("a.md"), file("b.md")]);
        let mut out = String::new();
        p.draw(&mut out, 80, 24, &dark());
        assert!(out.contains("1 folder, 2 files"), "{out}");
        typed(&mut p, "a");
        let mut out = String::new();
        p.draw(&mut out, 80, 24, &dark());
        assert!(out.contains("1 of 3 entries"));
    }

    #[test]
    fn icons_show_the_kind_and_an_open_folder_when_selected() {
        assert_eq!(folder("d").icon(true), ICON_DIR_OPEN);
        assert_eq!(folder("d").icon(false), ICON_DIR);
        assert_eq!(file("a.md").icon(true), ICON_FILE);
        assert_eq!(entry_of("..", Kind::Up).icon(false), ICON_UP);
    }

    #[test]
    fn a_long_name_is_cut_at_the_end() {
        let (s, w) = styled("a-very-long-name.md", &[], 8, "", "");
        assert_eq!((s.as_str(), w), ("a-very-…", 8));
    }

    fn pv(f: impl FnOnce(&mut ListPreview)) -> ListPreview {
        let mut p = ListPreview::default();
        f(&mut p);
        p
    }

    #[test]
    fn the_preview_goes_right_when_wide_and_below_when_narrow() {
        let d = ListPreview::default();
        let right = split(&d, false, 150, 40);
        assert_eq!((right.list_col, right.list_row, right.list_cols, right.list_rows), (0, 3, 74, 36));
        assert_eq!(right.preview, Some(Area { col: 75, row: 3, cols: 75, rows: 36 }));
        assert_eq!(right.border(), Some((true, 74)));
        let bottom = split(&d, false, 100, 40);
        assert_eq!((bottom.list_cols, bottom.list_rows), (100, 17));
        assert_eq!(bottom.preview, Some(Area { col: 0, row: 21, cols: 100, rows: 18 }));
        assert_eq!(bottom.border(), Some((false, 20)));
        // The list keeps 10 rows, and a preview under 8 rows is hidden.
        assert_eq!(split(&d, false, 100, 24).preview.map(|a| a.rows), Some(9));
        assert_eq!(split(&d, false, 100, 20).preview, None);
        assert_eq!(split(&d, true, 200, 60).preview, None);
    }

    #[test]
    fn every_position_and_size_is_honored_within_the_minimums() {
        let left = split(&pv(|p| (p.position, p.size) = (Position::Left, Size::Cells(50))), false, 150, 40);
        assert_eq!(left.preview, Some(Area { col: 0, row: 3, cols: 50, rows: 36 }));
        assert_eq!((left.list_col, left.list_cols, left.border()), (51, 99, Some((true, 50))));
        let top = split(&pv(|p| p.position = Position::Top), false, 150, 40);
        assert_eq!(top.preview, Some(Area { col: 0, row: 3, cols: 150, rows: 18 }));
        assert_eq!((top.list_row, top.list_rows, top.border()), (22, 17, Some((false, 21))));
        // A size that would squeeze the list stops at the list's 40 columns.
        assert_eq!(split(&pv(|p| p.size = Size::Percent(95)), false, 150, 40).list_cols, 40);
        let narrow = pv(|p| (p.narrow_position, p.narrow_size) = (NarrowPosition::Top, Some(Size::Cells(12))));
        assert_eq!(split(&narrow, false, 100, 40).preview, Some(Area { col: 0, row: 3, cols: 100, rows: 12 }));
        assert_eq!(split(&pv(|p| p.narrow_position = NarrowPosition::Hidden), false, 100, 40).preview, None);
        // Too narrow for the list and a preview side by side.
        assert_eq!(split(&pv(|p| p.narrow_columns = 0), false, 60, 40).preview, None);
    }

    #[test]
    fn ctrl_t_hides_the_preview_and_a_click_on_it_opens_nothing() {
        let mut p = picker(vec![file("a.md"), file("b.md")]);
        p.pv = ListPreview::default();
        p.hidden = false;
        assert!(p.split(150, 40).preview.is_some());
        assert_eq!(p.handle(Key::Ctrl('t'), 150, 40), Pick::Redraw);
        assert_eq!(p.split(150, 40).preview, None);
        p.handle(Key::Ctrl('t'), 150, 40);
        p.handle(Key::Mouse(Click::Press, 100, 4), 150, 40);
        assert_eq!(p.handle(Key::Mouse(Click::Release, 100, 4), 150, 40), Pick::Nothing);
        p.handle(Key::Mouse(Click::Press, 10, 4), 150, 40);
        assert_eq!(p.handle(Key::Mouse(Click::Release, 10, 4), 150, 40), Pick::Open(PathBuf::from("/r/a.md")));
        // With the preview on the left, the list's rows are to its right.
        p.pv.position = Position::Left;
        p.handle(Key::Mouse(Click::Press, 100, 5), 150, 40);
        assert_eq!(p.handle(Key::Mouse(Click::Release, 100, 5), 150, 40), Pick::Open(PathBuf::from("/r/b.md")));
    }

    #[test]
    fn a_reload_takes_the_new_preview_and_keeps_ctrl_t_unless_the_default_changed() {
        let mut p = picker(vec![file("a.md")]);
        let shown = ListPreview { show_by_default: true, ..ListPreview::default() };
        let left = ListPreview { position: Position::Left, ..shown };
        p.hidden = true;
        p.configure(&shown, &left);
        assert_eq!((p.pv.position, p.hidden), (Position::Left, true));
        p.configure(&left, &ListPreview { show_by_default: false, ..left });
        assert!(p.hidden);
        p.configure(&ListPreview { show_by_default: false, ..left }, &left);
        assert!(!p.hidden);
    }

    #[test]
    fn around_is_the_selection_then_its_neighbors() {
        let mut p = picker(vec![file("a.md"), file("b.md"), file("c.md")]);
        let names = |p: &Picker| p.around().iter().map(|(f, _)| f.file_name().unwrap().to_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(names(&p), ["a.md", "b.md"]);
        p.handle(Key::Down, 80, 24);
        assert_eq!(names(&p), ["b.md", "c.md", "a.md"]);
    }

    #[test]
    fn the_label_names_the_file_the_preview_shows() {
        assert_eq!(label(Shows::File("docs/a.md"), 40), " docs/a.md ");
        assert_eq!(label(Shows::Stale("docs/a.md"), 40), " docs/a.md · loading… ");
        assert_eq!(label(Shows::Loading, 40), " loading… ");
        assert_eq!(label(Shows::Failed("b.md"), 40), " b.md · can't show ");
        let l = label(Shows::Stale("fixtures/math/transformer-blocks-readme.md"), 30);
        assert_eq!(l, " …blocks-readme.md · loading… ");
        assert_eq!(term::width(&l), 30);
        assert_eq!(label(Shows::File("a.md"), 3), "");
        let l = |sel, shown, failed| label(Shows::of(sel, shown, failed), 40);
        assert_eq!(l(Some("a.md"), Some("a.md"), false), " a.md ");
        assert_eq!(l(Some("b.md"), Some("a.md"), false), " a.md · loading… ");
        assert_eq!(l(Some("b.md"), None, false), " loading… ");
        assert_eq!(l(Some("b.md"), None, true), " b.md · can't show ");
    }

    #[test]
    fn a_click_needs_its_press_and_release_on_list_rows() {
        let mut p = picker(vec![file("a.md"), file("b.md")]);
        (p.pv, p.hidden) = (ListPreview::default(), false);
        // At 150x40 the list takes columns 1 to 74, the line is column 75, and the preview starts at 76.
        let click = |p: &mut Picker, press: (u16, u16), release: (u16, u16)| {
            p.handle(Key::Mouse(Click::Press, press.0, press.1), 150, 40);
            p.handle(Key::Mouse(Click::Release, release.0, release.1), 150, 40)
        };
        assert_eq!(click(&mut p, (100, 4), (10, 4)), Pick::Nothing, "a drag from the preview opens nothing");
        assert_eq!(click(&mut p, (75, 4), (75, 4)), Pick::Nothing, "the line between them isn't a row");
        assert_eq!(click(&mut p, (74, 4), (74, 4)), Pick::Open(PathBuf::from("/r/a.md")));
    }

    #[test]
    fn a_preview_needs_both_its_minimum_width_and_height() {
        // Wide enough beside the list, but too short: 11 rows leave 7 for the preview.
        assert_eq!(split(&ListPreview::default(), false, 150, 11).preview, None);
        // Tall enough below the list, but too narrow.
        let below = pv(|p| (p.position, p.narrow_columns) = (Position::Bottom, 0));
        assert_eq!(split(&below, false, 25, 40).preview, None);
        assert!(split(&below, false, 30, 40).preview.is_some());
    }

    #[test]
    fn the_wheel_over_the_preview_scrolls_it_and_elsewhere_moves_the_selection() {
        let mut p = picker(vec![file("a.md"), file("b.md"), file("c.md")]);
        (p.pv, p.hidden) = (ListPreview::default(), false);
        // At 150x40 the preview takes columns 76 to 150 and rows 4 to 39.
        let a = Some(Path::new("/r/a.md"));
        p.limit_preview(30, true);
        assert_eq!(p.handle(Key::WheelDown(100, 10), 150, 40), Pick::Redraw);
        assert_eq!((p.selected(), p.preview_rows()), (a, 3));
        assert_eq!(p.handle(Key::WheelUp(100, 10), 150, 40), Pick::Redraw);
        assert_eq!(p.handle(Key::WheelUp(100, 10), 150, 40), Pick::Nothing);
        assert_eq!((p.selected(), p.preview_rows()), (a, 0));
        assert_eq!(p.handle(Key::WheelDown(10, 5), 150, 40), Pick::Redraw);
        assert_eq!((p.selected(), p.preview_rows()), (Some(Path::new("/r/b.md")), 0));
        assert_eq!(p.handle(Key::WheelDown(75, 10), 150, 40), Pick::Redraw, "the line between them moves the selection");
        assert_eq!(p.selected(), Some(Path::new("/r/c.md")));
        p.handle(Key::WheelUp(10, 5), 150, 40);
        p.handle(Key::Ctrl('t'), 150, 40);
        p.limit_preview(30, true);
        assert_eq!(p.handle(Key::WheelDown(100, 10), 150, 40), Pick::Redraw);
        assert_eq!((p.selected(), p.preview_rows()), (Some(Path::new("/r/c.md")), 0), "with the preview hidden the wheel moves the selection");
    }

    #[test]
    fn the_preview_scroll_stops_at_its_end_and_starts_over_on_another_file() {
        let mut p = picker(vec![file("a.md"), file("b.md")]);
        (p.pv, p.hidden) = (ListPreview::default(), false);
        let wheel = |p: &mut Picker, down: bool| p.handle(if down { Key::WheelDown(100, 10) } else { Key::WheelUp(100, 10) }, 150, 40);
        assert_eq!(wheel(&mut p, true), Pick::Nothing, "nothing drawn yet, nothing to scroll");
        p.limit_preview(4, true);
        assert_eq!(wheel(&mut p, true), Pick::Redraw);
        assert_eq!(p.preview_rows(), 3);
        assert_eq!(wheel(&mut p, true), Pick::Redraw);
        assert_eq!(p.preview_rows(), 4);
        assert_eq!(wheel(&mut p, true), Pick::Nothing);
        p.limit_preview(2, true);
        assert_eq!(p.preview_rows(), 2);
        p.handle(Key::Down, 150, 40);
        assert_eq!(p.preview_rows(), 0);
        p.handle(Key::Up, 150, 40);
        assert_eq!(p.preview_rows(), 0, "back on the first file, it starts at the top");
        p.limit_preview(4, true);
        wheel(&mut p, true);
        typed(&mut p, "zzz");
        p.handle(Key::Ctrl('u'), 150, 40);
        assert_eq!(p.preview_rows(), 0, "a filter that loses the file starts it over at the top");
        p.limit_preview(4, true);
        wheel(&mut p, true);
        p.list(mpsc::channel().0);
        assert_eq!(p.scroll, None);
    }

    #[test]
    fn the_preview_keys_scroll_it_and_keep_the_selection() {
        let mut p = picker(vec![file("a.md"), file("b.md")]);
        (p.pv, p.hidden) = (ListPreview::default(), false);
        // At 150x40 the preview has 36 rows, so a screen is 34.
        let a = Some(Path::new("/r/a.md"));
        let key = |p: &mut Picker, c| (p.handle(Key::Ctrl(c), 150, 40), p.preview_rows());
        assert_eq!(key(&mut p, 'e'), (Pick::Nothing, 0), "nothing drawn yet, nothing to scroll");
        p.limit_preview(100, true);
        assert_eq!(key(&mut p, 'e'), (Pick::Redraw, 1));
        assert_eq!(key(&mut p, 'f'), (Pick::Redraw, 35));
        assert_eq!(key(&mut p, 'f'), (Pick::Redraw, 69));
        assert_eq!(key(&mut p, 'b'), (Pick::Redraw, 35));
        assert_eq!(key(&mut p, 'y'), (Pick::Redraw, 34));
        assert_eq!(key(&mut p, 'b'), (Pick::Redraw, 0));
        assert_eq!(key(&mut p, 'y'), (Pick::Nothing, 0));
        assert_eq!(p.selected(), a);
        p.handle(Key::Ctrl('t'), 150, 40);
        assert_eq!(key(&mut p, 'e'), (Pick::Nothing, 0), "with the preview hidden they do nothing");
        assert_eq!(key(&mut p, 'f'), (Pick::Nothing, 0));
        assert_eq!(p.selected(), a);
    }

    #[test]
    fn a_scroll_past_what_is_drawn_stays_until_the_end_is_known() {
        let mut p = picker(vec![file("a.md")]);
        (p.pv, p.hidden) = (ListPreview::default(), false);
        p.set_preview_rows(50);
        p.limit_preview(10, false);
        assert_eq!(p.preview_rows(), 50);
        assert_eq!(p.handle(Key::WheelUp(100, 10), 150, 40), Pick::Redraw);
        assert_eq!(p.preview_rows(), 47);
        p.limit_preview(20, true);
        assert_eq!(p.preview_rows(), 20);
        // Past what is drawn, Ctrl-f goes as far as it can and the rest waits for the next part.
        p.limit_preview(30, false);
        assert_eq!(p.handle(Key::Ctrl('f'), 150, 40), Pick::Redraw);
        assert_eq!(p.preview_rows(), 30);
        p.limit_preview(100, false);
        assert_eq!(p.preview_rows(), 54);
        // At a known end there is nothing further to wait for.
        p.limit_preview(60, true);
        assert_eq!(p.handle(Key::Ctrl('f'), 150, 40), Pick::Redraw);
        assert_eq!(p.handle(Key::Ctrl('f'), 150, 40), Pick::Nothing);
        p.limit_preview(100, false);
        assert_eq!(p.preview_rows(), 60);
    }

    #[test]
    fn the_hint_row_names_the_preview_keys_while_it_shows() {
        let pal = crate::theme::builtin("github-light").unwrap().palette;
        let mut p = picker(vec![file("a.md")]);
        (p.pv, p.hidden) = (ListPreview::default(), false);
        let mut out = String::new();
        p.draw(&mut out, 80, 40, &pal);
        assert!(out.contains("Ctrl-e/y") && !out.contains("Ctrl-g"), "{out}");
        p.hidden = true;
        let mut out = String::new();
        p.draw(&mut out, 80, 40, &pal);
        assert!(!out.contains("Ctrl-e/y") && out.contains("Ctrl-g"));
        let map = Keymap::build(&[("preview_line_down".to_string(), vec!["Down".to_string()])].into(), &mut vec![], &mut vec![]);
        assert_eq!(scroll_hint(&map).as_deref(), Some("↓/Ctrl-y"));
    }

    #[test]
    fn no_selection_means_no_label() {
        assert_eq!(label(Shows::of(None, None, false), 40), "");
    }
}
