//! Visual Studio-style multi-line editing on plain text: box (column) selection, multiple
//! carets, and the line commands (move, duplicate, indent, comment). These are the text
//! operations only; `app::multi_caret` maps keys and the mouse onto them.
//!
//! Positions are char indices. A [`Point`] may sit past the end of its line ("virtual space"),
//! which only a box selection makes: typing there pads the line with spaces, as in Visual
//! Studio, so a column of carets stays a column.

use std::collections::BTreeSet;

/// egui draws a tab as four spaces wide, with no tab stops; columns count the same way.
pub const TAB_WIDTH: usize = 4;

fn width(c: char) -> usize {
    if c == '\t' { TAB_WIDTH } else { 1 }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$')
}

/// A place in the text: a char index, plus columns past the end of its line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Point {
    pub idx: usize,
    pub virt: usize,
}

impl Point {
    pub fn at(idx: usize) -> Self {
        Self { idx, virt: 0 }
    }
}

/// One selection; `head` is where its caret is. Empty when the two are equal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Sel {
    pub anchor: Point,
    pub head: Point,
}

impl Sel {
    pub fn caret(p: Point) -> Self {
        Self { anchor: p, head: p }
    }

    pub fn range(anchor: usize, head: usize) -> Self {
        Self { anchor: Point::at(anchor), head: Point::at(head) }
    }

    pub fn start(&self) -> Point {
        self.anchor.min(self.head)
    }

    pub fn end(&self) -> Point {
        self.anchor.max(self.head)
    }

    pub fn is_empty(&self) -> bool {
        self.start().idx == self.end().idx
    }
}

/// A line and a display column (a tab counts [`TAB_WIDTH`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LineCol {
    pub line: usize,
    pub col: usize,
}

/// The text as chars, with where each line starts.
pub struct Doc {
    pub chars: Vec<char>,
    starts: Vec<usize>,
}

impl Doc {
    pub fn new(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        let mut starts = vec![0];
        starts.extend(chars.iter().enumerate().filter(|(_, c)| **c == '\n').map(|(i, _)| i + 1));
        Self { chars, starts }
    }

    pub fn lines(&self) -> usize {
        self.starts.len()
    }

    pub fn line_of(&self, idx: usize) -> usize {
        match self.starts.binary_search(&idx.min(self.chars.len())) {
            Ok(l) => l,
            Err(l) => l - 1,
        }
    }

    pub fn line_start(&self, line: usize) -> usize {
        self.starts[line.min(self.lines() - 1)]
    }

    /// Where the line's text ends, before its `\n`.
    pub fn line_end(&self, line: usize) -> usize {
        self.starts.get(line + 1).map_or(self.chars.len(), |s| s - 1)
    }

    /// The display width of the whole line.
    pub fn line_width(&self, line: usize) -> usize {
        self.chars[self.line_start(line)..self.line_end(line)].iter().map(|&c| width(c)).sum()
    }

    pub fn col_of(&self, p: Point) -> usize {
        let start = self.line_start(self.line_of(p.idx));
        self.chars[start..p.idx.min(self.chars.len())].iter().map(|&c| width(c)).sum::<usize>() + p.virt
    }

    pub fn linecol(&self, p: Point) -> LineCol {
        LineCol { line: self.line_of(p.idx), col: self.col_of(p) }
    }

    /// The point at display column `col` of `line`: the nearer side of a tab it falls inside,
    /// and past the line's end in virtual space if `virtual_space`, else at the end.
    pub fn point_at(&self, line: usize, col: usize, virtual_space: bool) -> Point {
        let line = line.min(self.lines() - 1);
        let (start, end) = (self.line_start(line), self.line_end(line));
        let mut acc = 0;
        for (i, &c) in self.chars[start..end].iter().enumerate() {
            let (i, w) = (start + i, width(c));
            if acc + w > col {
                return Point::at(if (col - acc) * 2 < w { i } else { i + 1 });
            }
            acc += w;
        }
        Point { idx: end, virt: if virtual_space { col - acc.min(col) } else { 0 } }
    }

    fn slice(&self, a: usize, b: usize) -> String {
        self.chars[a..b].iter().collect()
    }

    /// The lines a selection covers; one that ends at the start of a line leaves that line out.
    pub fn line_span(&self, s: Sel) -> (usize, usize) {
        let (a, b) = (s.start().idx, s.end().idx);
        let (l0, mut l1) = (self.line_of(a), self.line_of(b));
        if b > a && l1 > l0 && b == self.line_start(l1) {
            l1 -= 1;
        }
        (l0, l1)
    }

    /// The spaces and tabs the line of `idx` starts with, up to `idx`: what a new line made
    /// there starts with too.
    pub fn indent_before(&self, idx: usize) -> String {
        let start = self.line_start(self.line_of(idx));
        self.chars[start..idx.min(self.chars.len())].iter().take_while(|c| matches!(c, ' ' | '\t')).collect()
    }

    fn word_around(&self, idx: usize) -> Option<(usize, usize)> {
        let mut a = idx.min(self.chars.len());
        let mut b = a;
        while a > 0 && is_word(self.chars[a - 1]) {
            a -= 1;
        }
        while b < self.chars.len() && is_word(self.chars[b]) {
            b += 1;
        }
        (a < b).then_some((a, b))
    }
}

/// How a key moves the carets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Move {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    WordLeft,
    WordRight,
    DocStart,
    DocEnd,
}

/// Which way Shift+Alt+arrow grows a box selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Up,
    Down,
    Left,
    Right,
}

/// A replacement of chars `from..to`, leaving the caret at `caret` (its index counted from
/// `from`, in the new text).
struct Edit {
    from: usize,
    to: usize,
    insert: Vec<char>,
    caret: Point,
}

impl Edit {
    fn none(p: Point) -> Self {
        Self { from: p.idx, to: p.idx, insert: Vec::new(), caret: Point { idx: 0, virt: p.virt } }
    }
}

/// Applies `edits` (in text order, not overlapping) and returns where each caret ends up.
fn apply(chars: &mut Vec<char>, edits: Vec<Edit>) -> Vec<Point> {
    let mut out = vec![Point::default(); edits.len()];
    for (k, e) in edits.into_iter().enumerate().rev() {
        let delta = e.insert.len() as isize - (e.to - e.from) as isize;
        let from = e.from;
        let caret = e.caret;
        chars.splice(e.from..e.to, e.insert);
        for o in &mut out[k + 1..] {
            o.idx = o.idx.saturating_add_signed(delta);
        }
        out[k] = Point { idx: from + caret.idx, virt: caret.virt };
    }
    out
}

/// Several selections edited together, made by a box selection or by adding carets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Multi {
    /// In text order, not overlapping.
    pub sels: Vec<Sel>,
    /// The one egui's own cursor follows (the last added, or the box's moving corner).
    pub primary: usize,
    /// The corners (anchor, head) of the box selection the selections came from.
    pub block: Option<(LineCol, LineCol)>,
}

impl Multi {
    pub fn new(sels: Vec<Sel>, primary: usize) -> Self {
        let mut m = Self { sels, primary, block: None };
        m.normalize();
        m
    }

    /// The box with corners `anchor` and `head`: one selection per line, in virtual space
    /// where a line is shorter than the box.
    pub fn block(doc: &Doc, anchor: LineCol, head: LineCol) -> Self {
        let last = doc.lines() - 1;
        let anchor = LineCol { line: anchor.line.min(last), ..anchor };
        let head = LineCol { line: head.line.min(last), ..head };
        let (lo, hi) = (anchor.line.min(head.line), anchor.line.max(head.line));
        let sels = (lo..=hi)
            .map(|l| Sel { anchor: doc.point_at(l, anchor.col, true), head: doc.point_at(l, head.col, true) })
            .collect();
        Self { sels, primary: head.line - lo, block: Some((anchor, head)) }
    }

    /// Adds a caret (Ctrl+Alt+click) and makes it the primary one.
    pub fn add_caret(&mut self, p: Point) {
        self.sels.push(Sel::caret(p));
        self.primary = self.sels.len() - 1;
        self.block = None;
        self.normalize();
    }

    pub fn primary(&self) -> Sel {
        self.sels[self.primary.min(self.sels.len() - 1)]
    }

    /// More than one caret, or a box (which may be a single line while it is being dragged).
    pub fn is_multi(&self) -> bool {
        self.sels.len() > 1
    }

    /// Sorts the selections and merges the ones that overlap.
    fn normalize(&mut self) {
        let p = self.primary();
        let mut sels = std::mem::take(&mut self.sels);
        sels.sort_by_key(|s| (s.start(), s.end()));
        let mut out: Vec<Sel> = Vec::with_capacity(sels.len());
        self.primary = 0;
        for s in sels {
            if let Some(last) = out.last_mut() {
                let touch = s.start().idx == last.end().idx && (s.is_empty() || last.is_empty());
                if s.start() < last.end() || s.start() == last.start() || touch {
                    let (a, b) = (last.start().min(s.start()), last.end().max(s.end()));
                    *last = Sel { anchor: a, head: b };
                    if s == p {
                        self.primary = out.len() - 1;
                    }
                    continue;
                }
            }
            if s == p {
                self.primary = out.len();
            }
            out.push(s);
        }
        self.sels = out;
    }

    /// Replaces every selection by what `f` makes of it. A box stays a box (now with no
    /// width, at the primary caret's column) unless the edit added or removed lines.
    fn edit_each(&mut self, text: &mut String, mut f: impl FnMut(&Doc, usize, Sel) -> Edit) {
        let doc = Doc::new(text);
        let edits: Vec<Edit> = self.sels.iter().enumerate().map(|(i, s)| f(&doc, i, *s)).collect();
        let lines = doc.lines();
        let mut chars = doc.chars;
        let points = apply(&mut chars, edits);
        *text = chars.into_iter().collect();
        let doc = Doc::new(text);
        if let Some((a, h)) = self.block
            && doc.lines() == lines
        {
            let col = doc.col_of(points[self.primary.min(points.len() - 1)]);
            *self = Self::block(&doc, LineCol { line: a.line, col }, LineCol { line: h.line, col });
        } else {
            self.sels = points.into_iter().map(Sel::caret).collect();
            self.block = None;
            self.normalize();
        }
    }

    /// Types `s` at every caret, replacing what each selects.
    pub fn insert(&mut self, text: &mut String, s: &str) {
        let s: Vec<char> = s.chars().collect();
        self.edit_each(text, |_, _, sel| replace(sel, &s));
    }

    /// Enter: a new line at every caret, indented like the one it is on.
    pub fn new_line(&mut self, text: &mut String) {
        self.edit_each(text, |doc, _, sel| {
            let mut s = vec!['\n'];
            s.extend(doc.indent_before(sel.start().idx).chars());
            replace(sel, &s)
        });
    }

    /// Pastes `s`: one line per caret when it has a line for each, else all of it at each.
    pub fn paste(&mut self, text: &mut String, s: &str) {
        let trimmed = s.strip_suffix('\n').unwrap_or(s);
        let parts: Vec<Vec<char>> = trimmed.split('\n').map(|l| l.chars().collect()).collect();
        if self.sels.len() > 1 && parts.len() == self.sels.len() {
            self.edit_each(text, |_, i, sel| replace(sel, &parts[i]));
        } else {
            self.insert(text, s);
        }
    }

    pub fn backspace(&mut self, text: &mut String) {
        let block = self.block.is_some();
        self.edit_each(text, |doc, _, sel| {
            if !sel.is_empty() {
                return delete(sel);
            }
            let p = sel.head;
            if p.virt > 0 {
                return Edit::none(Point { idx: p.idx, virt: p.virt - 1 });
            }
            // A box never joins lines.
            if p.idx == 0 || (block && p.idx == doc.line_start(doc.line_of(p.idx))) {
                return Edit::none(p);
            }
            Edit { from: p.idx - 1, to: p.idx, insert: Vec::new(), caret: Point::default() }
        });
    }

    pub fn delete(&mut self, text: &mut String) {
        let block = self.block.is_some();
        self.edit_each(text, |doc, _, sel| {
            if !sel.is_empty() {
                return delete(sel);
            }
            let p = sel.head;
            let at_end = p.idx >= doc.chars.len() || (block && doc.chars[p.idx] == '\n');
            if p.virt > 0 || at_end {
                return Edit::none(p);
            }
            Edit { from: p.idx, to: p.idx + 1, insert: Vec::new(), caret: Point::default() }
        });
    }

    /// The selected text, a line per selection; `None` when nothing is selected.
    pub fn copy(&self, text: &str) -> Option<String> {
        if self.sels.iter().all(Sel::is_empty) {
            return None;
        }
        let doc = Doc::new(text);
        Some(self.sels.iter().map(|s| doc.slice(s.start().idx, s.end().idx)).collect::<Vec<_>>().join("\n"))
    }

    /// Copies, then deletes what was selected.
    pub fn cut(&mut self, text: &mut String) -> Option<String> {
        let copied = self.copy(text)?;
        self.edit_each(text, |_, _, sel| if sel.is_empty() { Edit::none(sel.head) } else { delete(sel) });
        Some(copied)
    }

    /// Moves every caret; with `extend` (Shift) it drags its selection along. Leaves box mode.
    pub fn move_carets(&mut self, text: &str, mv: Move, extend: bool) {
        let doc = Doc::new(text);
        self.block = None;
        for s in &mut self.sels {
            let (anchor, head) = (Point::at(s.anchor.idx), Point::at(s.head.idx));
            let collapse = !extend && anchor != head && matches!(mv, Move::Left | Move::Right);
            let new = if collapse {
                if mv == Move::Left { anchor.min(head) } else { anchor.max(head) }
            } else {
                Point::at(step(&doc, head, s.head.virt, mv))
            };
            *s = if extend { Sel { anchor, head: new } } else { Sel::caret(new) };
        }
        self.normalize();
    }

    /// Adds the next match of the primary selection (Shift+Alt+.); with an empty primary,
    /// selects the word it is in first.
    pub fn add_next_match(&mut self, text: &str) {
        let doc = Doc::new(text);
        let p = self.primary();
        if p.is_empty() {
            if let Some((a, b)) = doc.word_around(p.head.idx) {
                self.sels[self.primary] = Sel::range(a, b);
                self.normalize();
            }
            return;
        }
        let needle = &doc.chars[p.start().idx..p.end().idx];
        let found = matches(&doc.chars, needle);
        let taken = |a: usize| self.sels.iter().any(|s| s.start().idx < a + needle.len() && a < s.end().idx);
        let after = found.iter().find(|&&a| a >= p.end().idx && !taken(a));
        let next = after.or_else(|| found.iter().find(|&&a| !taken(a)));
        if let Some(&a) = next {
            let sel = Sel::range(a, a + needle.len());
            self.sels.push(sel);
            self.primary = self.sels.len() - 1;
            self.block = None;
            self.normalize();
        }
    }

    /// Selects every match of the primary selection (Shift+Alt+;).
    pub fn add_all_matches(&mut self, text: &str) {
        let doc = Doc::new(text);
        let mut p = self.primary();
        if p.is_empty() {
            let Some((a, b)) = doc.word_around(p.head.idx) else { return };
            p = Sel::range(a, b);
        }
        let needle = &doc.chars[p.start().idx..p.end().idx];
        let mut sels: Vec<Sel> = matches(&doc.chars, needle).into_iter().map(|a| Sel::range(a, a + needle.len())).collect();
        let primary = sels.iter().position(|s| s.start().idx == p.start().idx).unwrap_or(0);
        if sels.is_empty() {
            sels.push(p);
        }
        *self = Self::new(sels, primary);
    }

    /// Puts each selection's lines through a line command (indent, comment, ...).
    pub fn lines(&mut self, text: &mut String, cmd: LineCmd) {
        let sels = line_command(text, &self.sels, cmd);
        self.sels = sels;
        self.block = None;
        self.normalize();
    }
}

fn replace(sel: Sel, s: &[char]) -> Edit {
    let (a, b) = (sel.start(), sel.end());
    let mut insert = vec![' '; a.virt];
    insert.extend_from_slice(s);
    let n = insert.len();
    Edit { from: a.idx, to: b.idx, insert, caret: Point::at(n) }
}

fn delete(sel: Sel) -> Edit {
    let (a, b) = (sel.start(), sel.end());
    Edit { from: a.idx, to: b.idx, insert: Vec::new(), caret: Point { idx: 0, virt: a.virt } }
}

/// Non-overlapping matches of `needle`, ignoring case.
fn matches(hay: &[char], needle: &[char]) -> Vec<usize> {
    let eq = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        if hay[i..i + needle.len()].iter().zip(needle).all(|(&a, &b)| eq(a, b)) {
            out.push(i);
            i += needle.len();
        } else {
            i += 1;
        }
    }
    out
}

/// Where `mv` takes a caret at `p` (with `virt` columns of virtual space).
fn step(doc: &Doc, p: Point, virt: usize, mv: Move) -> usize {
    let c = &doc.chars;
    let line = doc.line_of(p.idx);
    match mv {
        Move::Left => p.idx.saturating_sub(1),
        Move::Right => (p.idx + 1).min(c.len()),
        Move::Up | Move::Down => {
            let col = doc.col_of(Point { idx: p.idx, virt });
            let target = match mv {
                Move::Up if line == 0 => return 0,
                Move::Up => line - 1,
                _ if line + 1 >= doc.lines() => return c.len(),
                _ => line + 1,
            };
            doc.point_at(target, col, false).idx
        }
        Move::Home => {
            let start = doc.line_start(line);
            let mut first = start;
            while first < doc.line_end(line) && c[first].is_whitespace() {
                first += 1;
            }
            if p.idx == first { start } else { first }
        }
        Move::End => doc.line_end(line),
        Move::WordLeft => {
            let mut i = p.idx;
            while i > 0 && c[i - 1].is_whitespace() && c[i - 1] != '\n' {
                i -= 1;
            }
            if i > 0 && is_word(c[i - 1]) {
                while i > 0 && is_word(c[i - 1]) {
                    i -= 1;
                }
            } else {
                i = i.saturating_sub(1);
            }
            i
        }
        Move::WordRight => {
            let mut i = p.idx;
            if i < c.len() && is_word(c[i]) {
                while i < c.len() && is_word(c[i]) {
                    i += 1;
                }
            } else if i < c.len() {
                i += 1;
            }
            while i < c.len() && c[i].is_whitespace() && c[i] != '\n' {
                i += 1;
            }
            i
        }
        Move::DocStart => 0,
        Move::DocEnd => c.len(),
    }
}

/// Grows (or starts) a box selection by one line or column toward `dir`, from the corners of
/// `from` (the current box, else the primary selection's anchor and head).
pub fn extend_block(text: &str, from: Option<&Multi>, single: Sel, dir: Dir) -> Multi {
    let doc = Doc::new(text);
    let (anchor, mut head) = match from.and_then(|m| m.block) {
        Some(b) => b,
        None => {
            let s = from.map_or(single, Multi::primary);
            (doc.linecol(s.anchor), doc.linecol(s.head))
        }
    };
    match dir {
        Dir::Up => head.line = head.line.saturating_sub(1),
        Dir::Down => head.line = (head.line + 1).min(doc.lines() - 1),
        Dir::Left => head.col = head.col.saturating_sub(1),
        Dir::Right => head.col += 1,
    }
    Multi::block(&doc, anchor, head)
}

/// The line commands; each works on every line a selection touches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineCmd {
    Indent,
    Outdent,
    Comment,
    Uncomment,
}

/// Applies `cmd` to the lines of `sels` and returns the selections moved along with the text.
pub fn line_command(text: &mut String, sels: &[Sel], cmd: LineCmd) -> Vec<Sel> {
    let doc = Doc::new(text);
    let lines: BTreeSet<usize> = sels
        .iter()
        .flat_map(|s| {
            let (a, b) = doc.line_span(*s);
            a..=b
        })
        .collect();
    let leading = |l: usize| {
        let (s, e) = (doc.line_start(l), doc.line_end(l));
        doc.chars[s..e].iter().take_while(|c| **c == ' ' || **c == '\t').count()
    };
    let blank = |l: usize| leading(l) == doc.line_end(l) - doc.line_start(l);
    // (position, chars removed, text inserted)
    let mut edits: Vec<(usize, usize, &str)> = Vec::new();
    match cmd {
        LineCmd::Indent => {
            edits.extend(lines.iter().filter(|&&l| !blank(l)).map(|&l| (doc.line_start(l), 0, "\t")));
        }
        LineCmd::Outdent => {
            for &l in &lines {
                let s = doc.line_start(l);
                let n = if doc.chars.get(s) == Some(&'\t') {
                    1
                } else {
                    doc.chars[s..doc.line_end(l)].iter().take(TAB_WIDTH).take_while(|c| **c == ' ').count()
                };
                if n > 0 {
                    edits.push((s, n, ""));
                }
            }
        }
        LineCmd::Comment => {
            let indent = lines.iter().filter(|&&l| !blank(l)).map(|&l| leading(l)).min();
            if let Some(indent) = indent {
                edits.extend(lines.iter().filter(|&&l| !blank(l)).map(|&l| (doc.line_start(l) + indent, 0, "--")));
            }
        }
        LineCmd::Uncomment => {
            for &l in &lines {
                let at = doc.line_start(l) + leading(l);
                if doc.chars.get(at) == Some(&'-') && doc.chars.get(at + 1) == Some(&'-') {
                    edits.push((at, 2, ""));
                }
            }
        }
    }
    let map = |p: Point| {
        let mut idx = p.idx as isize;
        for &(at, removed, inserted) in &edits {
            if at < p.idx {
                let gone = removed.min(p.idx - at);
                idx += inserted.chars().count() as isize - gone as isize;
            }
        }
        Point::at(idx.max(0) as usize)
    };
    let out = sels.iter().map(|s| Sel { anchor: map(s.anchor), head: map(s.head) }).collect();
    let mut chars = doc.chars;
    for &(at, removed, inserted) in edits.iter().rev() {
        chars.splice(at..at + removed, inserted.chars());
    }
    *text = chars.into_iter().collect();
    out
}

/// Alt+Up / Alt+Down: swaps the lines `sel` covers with the line above or below. `None` at
/// the top or bottom.
pub fn move_lines(text: &mut String, sel: Sel, up: bool) -> Option<Sel> {
    let doc = Doc::new(text);
    let (l0, l1) = doc.line_span(sel);
    if (up && l0 == 0) || (!up && l1 + 1 >= doc.lines()) {
        return None;
    }
    let mut lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    let shift: isize;
    if up {
        let above = lines.remove(l0 - 1);
        shift = -(above.chars().count() as isize + 1);
        lines.insert(l1, above);
    } else {
        let below = lines.remove(l1 + 1);
        shift = below.chars().count() as isize + 1;
        lines.insert(l0, below);
    }
    *text = lines.join("\n");
    let mv = |p: Point| Point::at(p.idx.saturating_add_signed(shift));
    Some(Sel { anchor: mv(sel.anchor), head: mv(sel.head) })
}

/// Ctrl+D: duplicates the selection (and selects the copy), or with none the caret's line
/// (and puts the caret on the copy).
pub fn duplicate(text: &mut String, sel: Sel) -> Sel {
    let doc = Doc::new(text);
    let mut chars = doc.chars.clone();
    if sel.is_empty() {
        let l = doc.line_of(sel.head.idx);
        let (s, e) = (doc.line_start(l), doc.line_end(l));
        let mut copy = vec!['\n'];
        copy.extend_from_slice(&doc.chars[s..e]);
        let n = copy.len();
        chars.splice(e..e, copy);
        *text = chars.into_iter().collect();
        Sel::caret(Point::at(sel.head.idx + n))
    } else {
        let (a, b) = (sel.start().idx, sel.end().idx);
        let copy: Vec<char> = doc.chars[a..b].to_vec();
        chars.splice(b..b, copy);
        *text = chars.into_iter().collect();
        Sel::range(b, b + (b - a))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lc(line: usize, col: usize) -> LineCol {
        LineCol { line, col }
    }

    #[test]
    fn columns_count_tabs_as_four() {
        let doc = Doc::new("a\tb\nxy");
        assert_eq!(doc.col_of(Point::at(2)), 5);
        assert_eq!(doc.point_at(0, 5, false), Point::at(2));
        assert_eq!(doc.point_at(0, 2, false), Point::at(1), "nearer the tab's start");
        assert_eq!(doc.point_at(0, 4, false), Point::at(2), "nearer its end");
        assert_eq!(doc.point_at(1, 5, true), Point { idx: 6, virt: 3 });
        assert_eq!(doc.point_at(1, 5, false), Point::at(6));
    }

    #[test]
    fn typing_into_a_box_of_carets_types_on_every_line() {
        let mut text = "SELECT a\nSELECT b\nSELECT c".to_owned();
        let doc = Doc::new(&text);
        let mut m = Multi::block(&doc, lc(0, 0), lc(2, 0));
        m.insert(&mut text, "--");
        assert_eq!(text, "--SELECT a\n--SELECT b\n--SELECT c");
        assert_eq!(m.block, Some((lc(0, 2), lc(2, 2))), "still a column of carets");
        m.backspace(&mut text);
        m.backspace(&mut text);
        m.backspace(&mut text);
        assert_eq!(text, "SELECT a\nSELECT b\nSELECT c", "never joins lines at column 0");
    }

    #[test]
    fn typing_over_a_box_replaces_each_lines_part() {
        let mut text = "a1 = x\nb22 = y\nc = z".to_owned();
        let doc = Doc::new(&text);
        // Columns 0..2 on all three lines.
        let mut m = Multi::block(&doc, lc(0, 0), lc(2, 2));
        assert_eq!(m.copy(&text).as_deref(), Some("a1\nb2\nc "));
        m.insert(&mut text, "Q");
        assert_eq!(text, "Q = x\nQ2 = y\nQ= z");
    }

    #[test]
    fn short_lines_are_padded_in_virtual_space() {
        let mut text = "abcdef\nab\nabcdef".to_owned();
        let doc = Doc::new(&text);
        let mut m = Multi::block(&doc, lc(0, 4), lc(2, 4));
        m.insert(&mut text, "|");
        assert_eq!(text, "abcd|ef\nab  |\nabcd|ef");
        // Back in virtual space, Backspace only moves the caret.
        let mut text = "abcdef\nab\nabcdef".to_owned();
        let mut m = Multi::block(&Doc::new(&text), lc(0, 4), lc(2, 4));
        m.backspace(&mut text);
        assert_eq!(text, "abcef\nab\nabcef");
        assert_eq!(m.block, Some((lc(0, 3), lc(2, 3))));
    }

    #[test]
    fn delete_in_a_box_stays_on_its_line() {
        let mut text = "ab\ncd".to_owned();
        let mut m = Multi::block(&Doc::new(&text), lc(0, 2), lc(1, 2));
        m.delete(&mut text);
        assert_eq!(text, "ab\ncd");
        let mut m = Multi::block(&Doc::new(&text), lc(0, 1), lc(1, 1));
        m.delete(&mut text);
        assert_eq!(text, "a\nc");
    }

    #[test]
    fn paste_gives_each_caret_its_line() {
        let mut text = "x\ny\nz".to_owned();
        let mut m = Multi::block(&Doc::new(&text), lc(0, 1), lc(2, 1));
        m.paste(&mut text, "1\n2\n3\n");
        assert_eq!(text, "x1\ny2\nz3");
        m.paste(&mut text, "ab");
        assert_eq!(text, "x1ab\ny2ab\nz3ab", "otherwise all of it at each");
    }

    #[test]
    fn carets_move_together_and_merge() {
        let text = "abc\nabc";
        let mut m = Multi::new(vec![Sel::caret(Point::at(1)), Sel::caret(Point::at(5))], 1);
        m.move_carets(text, Move::End, false);
        assert_eq!(m.sels, vec![Sel::caret(Point::at(3)), Sel::caret(Point::at(7))]);
        m.move_carets(text, Move::Left, true);
        assert_eq!(m.copy(text).as_deref(), Some("c\nc"));
        m.move_carets(text, Move::Down, false);
        assert_eq!(m.sels, vec![Sel::caret(Point::at(6)), Sel::caret(Point::at(7))]);
        m.move_carets(text, Move::Down, false);
        assert_eq!(m.sels, vec![Sel::caret(Point::at(7))], "carets that meet merge");
    }

    #[test]
    fn carets_on_one_line_edit_in_order() {
        let mut text = "a, b, c".to_owned();
        let mut m = Multi::new((0..3).map(|i| Sel::caret(Point::at(i * 3 + 1))).collect(), 0);
        m.insert(&mut text, "1");
        assert_eq!(text, "a1, b1, c1");
        m.backspace(&mut text);
        m.backspace(&mut text);
        assert_eq!(text, ", , ");
    }

    #[test]
    fn new_lines_keep_the_indent() {
        let doc = Doc::new("a\n\t  b c\n    ");
        assert_eq!(doc.indent_before(1), "");
        assert_eq!(doc.indent_before(2), "", "before the indent");
        assert_eq!(doc.indent_before(3), "\t", "inside it");
        assert_eq!(doc.indent_before(7), "\t  ");
        assert_eq!(doc.indent_before(13), "    ", "a line of only spaces");

        let mut text = "  a\n\tb\nc".to_owned();
        let mut m = Multi::new([3, 6, 8].map(|i| Sel::caret(Point::at(i))).to_vec(), 0);
        m.new_line(&mut text);
        m.insert(&mut text, "x");
        assert_eq!(text, "  a\n  x\n\tb\n\tx\nc\nx");
    }

    #[test]
    fn next_match_selects_the_word_then_each_match() {
        let text = "SELECT id FROM t WHERE ID = 1 AND id > 0";
        let mut m = Multi::new(vec![Sel::caret(Point::at(8))], 0);
        m.add_next_match(text);
        assert_eq!(m.copy(text).as_deref(), Some("id"));
        m.add_next_match(text);
        m.add_next_match(text);
        assert_eq!(m.sels.len(), 3, "ignoring case");
        assert_eq!(m.copy(text).as_deref(), Some("id\nID\nid"));
        let mut all = Multi::new(vec![Sel::caret(Point::at(8))], 0);
        all.add_all_matches(text);
        assert_eq!(all.sels, m.sels);
    }

    #[test]
    fn shift_alt_arrows_grow_a_box_from_the_caret() {
        let text = "abc\nabc\nabc";
        let m = extend_block(text, None, Sel::caret(Point::at(1)), Dir::Down);
        let m = extend_block(text, Some(&m), m.primary(), Dir::Down);
        let m = extend_block(text, Some(&m), m.primary(), Dir::Right);
        assert_eq!(m.block, Some((lc(0, 1), lc(2, 2))));
        assert_eq!(m.copy(text).as_deref(), Some("b\nb\nb"));
    }

    #[test]
    fn line_commands() {
        let mut text = "SELECT a\n  FROM t\n\nWHERE 1 = 1".to_owned();
        let all = [Sel::range(0, text.chars().count())];
        let sels = line_command(&mut text, &all, LineCmd::Comment);
        assert_eq!(text, "--SELECT a\n--  FROM t\n\n--WHERE 1 = 1", "at the smallest indent; blank lines left alone");
        assert_eq!(sels[0].end().idx, text.chars().count());
        line_command(&mut text, &sels, LineCmd::Uncomment);
        assert_eq!(text, "SELECT a\n  FROM t\n\nWHERE 1 = 1");

        let mut text = "a\n  b\nc".to_owned();
        // Ends at the start of line 2, so only lines 0 and 1.
        let sels = line_command(&mut text, &[Sel::range(0, 6)], LineCmd::Indent);
        assert_eq!(text, "\ta\n\t  b\nc");
        assert_eq!(sels[0], Sel::range(0, 8));
        line_command(&mut text, &sels, LineCmd::Outdent);
        line_command(&mut text, &[Sel::range(0, 6)], LineCmd::Outdent);
        assert_eq!(text, "a\nb\nc");
    }

    #[test]
    fn move_and_duplicate_lines() {
        let mut text = "one\ntwo\nthree".to_owned();
        let sel = move_lines(&mut text, Sel::caret(Point::at(5)), true).unwrap();
        assert_eq!(text, "two\none\nthree");
        assert_eq!(sel, Sel::caret(Point::at(1)), "the caret moves with its line");
        assert!(move_lines(&mut text, sel, true).is_none(), "nothing above the first line");
        let sel = move_lines(&mut text, Sel::range(0, 7), false).unwrap();
        assert_eq!(text, "three\ntwo\none");
        assert_eq!(sel, Sel::range(6, 13));

        let mut text = "ab\ncd".to_owned();
        let sel = duplicate(&mut text, Sel::caret(Point::at(1)));
        assert_eq!(text, "ab\nab\ncd");
        assert_eq!(sel, Sel::caret(Point::at(4)));
        let sel = duplicate(&mut text, Sel::range(6, 8));
        assert_eq!(text, "ab\nab\ncdcd");
        assert_eq!(sel, Sel::range(8, 10));
    }
}
