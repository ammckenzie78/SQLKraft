//! Visual Studio-style multi-line editing in the query editor, on top of egui's single-cursor
//! `TextEdit` (the text operations are in [`crate::multiedit`]):
//!
//! - Alt+drag, or Shift+Alt+arrows, makes a box (column) selection; typing, Backspace, Delete,
//!   cut, copy and paste then work on every line of it.
//! - Ctrl+Alt+click adds a caret; Shift+Alt+. adds the next match of the selection (the word
//!   at the caret first), Shift+Alt+; selects every match. Esc goes back to one caret.
//! - Alt+Up / Alt+Down move the selected lines, Ctrl+D duplicates, Tab / Shift+Tab indent and
//!   outdent the selected lines, Ctrl+K Ctrl+C / Ctrl+K Ctrl+U comment and uncomment them.
//! - Enter indents the new line like the one it was pressed on.
//!
//! While there is more than one caret this module owns the editing keys (it takes them out
//! of the input before the `TextEdit` sees them) and paints the carets and selections itself;
//! egui's own cursor follows the primary caret, invisibly.

use eframe::egui::{self, Color32, Event, FontId, Id, Key, Modifiers, Pos2, Rect, Shape, Stroke, layers::ShapeIdx, pos2, vec2};
use egui::text::{CCursor, CCursorRange};

use crate::multiedit::{self as me, Dir, Doc, LineCmd, LineCol, Move, Multi, Point, Sel};

#[derive(Default)]
pub(super) struct MultiCaret {
    /// Set while there is more than one caret, or a box selection.
    pub(super) multi: Option<Multi>,
    /// Where an Alt+drag started.
    drag: Option<LineCol>,
    /// Ctrl+K was pressed: the next key finishes the chord.
    chord: bool,
    /// The carets moved by keyboard: scroll the primary one into view.
    reveal: bool,
}

impl MultiCaret {
    /// Whether this module, not egui, draws the carets.
    pub(super) fn active(&self) -> bool {
        self.multi.is_some() || self.drag.is_some()
    }

    /// The char range Execute should run: the primary selection while there are several.
    pub(super) fn primary_range(&self) -> Option<(usize, usize)> {
        self.multi.as_ref().map(|m| (m.primary().start().idx, m.primary().end().idx))
    }

    /// Back to egui's single cursor, unless this is still several carets or a box.
    fn settle(&mut self) -> Option<Sel> {
        match &self.multi {
            Some(m) if m.block.is_none() && m.sels.len() == 1 && self.drag.is_none() => {
                let s = m.primary();
                self.multi = None;
                Some(s)
            }
            _ => None,
        }
    }
}

enum Act {
    Nothing,
    Insert(String),
    NewLine,
    Paste(String),
    Copy,
    Cut,
    Backspace,
    Delete,
    Move(Move, bool),
    Block(Dir),
    NextMatch,
    AllMatches,
    Lines(LineCmd),
    MoveLines(bool),
    Duplicate,
    /// Esc: back to the primary caret.
    Collapse,
}

fn sel_of(r: CCursorRange) -> Sel {
    Sel::range(r.secondary.index.0, r.primary.index.0)
}

fn store_cursor(ctx: &egui::Context, id: Id, text: &str, anchor: usize, head: usize) {
    let n = text.chars().count();
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(anchor.min(n)), CCursor::new(head.min(n)))));
    egui::TextEdit::store_state(ctx, id, state);
}

fn is_shift_alt(m: &Modifiers) -> bool {
    m.alt && m.shift && !m.command && !m.ctrl
}

/// Enter as egui's `TextEdit` takes it: Shift doesn't matter.
fn is_enter(e: &Event) -> bool {
    matches!(e, Event::Key { key: Key::Enter, pressed: true, modifiers: m, .. } if !m.alt && !m.ctrl && !m.command)
}

/// Before the `TextEdit`: takes the keys this module handles out of the input and applies them
/// to `text`.
pub(super) fn before_edit(ctx: &egui::Context, id: Id, text: &mut String, mc: &mut MultiCaret) {
    if !ctx.memory(|m| m.has_focus(id)) {
        mc.chord = false;
        return;
    }
    if ctx.input(|i| i.events.is_empty()) {
        return;
    }
    let state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    let mut single = state.cursor.char_range().map_or(Sel::caret(Point::at(0)), sel_of);
    let (multiline, indent) = {
        let doc = Doc::new(text);
        let (a, b) = doc.line_span(single);
        (a != b, doc.indent_before(single.start().idx))
    };
    let multi = mc.multi.is_some();

    let mut acts = Vec::new();
    ctx.input_mut(|i| {
        // Alt shortcuts can also arrive as typed text on some platforms; drop it.
        let alt_shortcut = i.events.iter().any(|e| {
            matches!(e, Event::Key { pressed: true, modifiers, .. } if modifiers.alt && !modifiers.ctrl && !modifiers.command)
        });
        let mut keep = Vec::with_capacity(i.events.len());
        for e in std::mem::take(&mut i.events) {
            if alt_shortcut && matches!(e, Event::Text(_)) {
                continue;
            }
            match classify(&e, &mut mc.chord, multi, multiline) {
                Some(a) => acts.push(a),
                // With one caret Enter stays egui's, so it keeps its place among the typed text
                // and in the undo history; it only gets the indent added.
                None if !multi && !indent.is_empty() && is_enter(&e) => keep.push(Event::Text(format!("\n{indent}"))),
                None => keep.push(e),
            }
        }
        i.events = keep;
    });
    if acts.is_empty() {
        return;
    }

    for act in acts {
        let mut m = mc.multi.take();
        match act {
            Act::Nothing => {}
            Act::MoveLines(up) => {
                let s = m.take().map_or(single, |m| m.primary());
                single = me::move_lines(text, s, up).unwrap_or(s);
            }
            Act::Duplicate => {
                let s = m.take().map_or(single, |m| m.primary());
                single = me::duplicate(text, s);
            }
            Act::Lines(cmd) => match &mut m {
                Some(m) => m.lines(text, cmd),
                None => single = me::line_command(text, &[single], cmd)[0],
            },
            Act::Block(dir) => m = Some(me::extend_block(text, m.as_ref(), single, dir)),
            Act::NextMatch | Act::AllMatches => {
                let mut mm = m.take().unwrap_or_else(|| Multi::new(vec![single], 0));
                if matches!(act, Act::NextMatch) {
                    mm.add_next_match(text);
                } else {
                    mm.add_all_matches(text);
                }
                if mm.sels.len() == 1 {
                    single = mm.primary();
                } else {
                    m = Some(mm);
                }
            }
            Act::Collapse => {
                if let Some(mm) = m.take() {
                    single = Sel::caret(mm.primary().head);
                }
            }
            Act::Insert(s) => m.iter_mut().for_each(|m| m.insert(text, &s)),
            Act::NewLine => m.iter_mut().for_each(|m| m.new_line(text)),
            Act::Paste(s) => m.iter_mut().for_each(|m| m.paste(text, &s)),
            Act::Backspace => m.iter_mut().for_each(|m| m.backspace(text)),
            Act::Delete => m.iter_mut().for_each(|m| m.delete(text)),
            Act::Move(mv, extend) => m.iter_mut().for_each(|m| m.move_carets(text, mv, extend)),
            Act::Copy => {
                if let Some(t) = m.as_ref().and_then(|m| m.copy(text)) {
                    ctx.copy_text(t);
                }
            }
            Act::Cut => {
                if let Some(t) = m.as_mut().and_then(|m| m.cut(text)) {
                    ctx.copy_text(t);
                }
            }
        }
        mc.multi = m;
        if let Some(s) = mc.settle() {
            single = s;
        }
    }
    let s = mc.multi.as_ref().map_or(single, |m| Sel::caret(m.primary().head));
    store_cursor(ctx, id, text, s.anchor.idx, s.head.idx);
    mc.reveal = true;
}

/// What a key does, or `None` to leave it to egui. Ctrl+K starts a chord in `chord`.
fn classify(e: &Event, chord: &mut bool, multi: bool, multiline: bool) -> Option<Act> {
    if std::mem::take(chord) {
        match e {
            // Ctrl+C arrives as a copy, not as a key.
            Event::Copy => return Some(Act::Lines(LineCmd::Comment)),
            Event::Key { key: Key::C, pressed: true, modifiers, .. } if modifiers.command => {
                return Some(Act::Lines(LineCmd::Comment));
            }
            Event::Key { key: Key::U, pressed: true, modifiers, .. } if modifiers.command => {
                return Some(Act::Lines(LineCmd::Uncomment));
            }
            // Only another key or text ends the chord, not releases, modifiers or the mouse.
            Event::Key { pressed: true, .. } | Event::Text(_) | Event::Paste(_) | Event::Cut => {}
            _ => *chord = true,
        }
    }
    match e {
        Event::Key { key, pressed: true, modifiers: m, physical_key, .. } => {
            let k = *key;
            let plain = !m.alt && !m.command && !m.ctrl;
            if m.command && !m.alt && !m.shift && k == Key::K {
                *chord = true;
                return Some(Act::Nothing);
            }
            if m.alt && !m.shift && !m.command && !m.ctrl && matches!(k, Key::ArrowUp | Key::ArrowDown) {
                return Some(Act::MoveLines(k == Key::ArrowUp));
            }
            if m.command && !m.alt && !m.shift && k == Key::D {
                return Some(Act::Duplicate);
            }
            if is_shift_alt(m) {
                let physical = physical_key.unwrap_or(k);
                return match k {
                    Key::ArrowUp => Some(Act::Block(Dir::Up)),
                    Key::ArrowDown => Some(Act::Block(Dir::Down)),
                    Key::ArrowLeft => Some(Act::Block(Dir::Left)),
                    Key::ArrowRight => Some(Act::Block(Dir::Right)),
                    _ if k == Key::Period || physical == Key::Period => Some(Act::NextMatch),
                    _ if matches!(k, Key::Semicolon | Key::Colon) || physical == Key::Semicolon => Some(Act::AllMatches),
                    _ => None,
                };
            }
            if plain && k == Key::Tab && (multi || multiline) {
                return Some(if multi && !m.shift {
                    Act::Insert("\t".into())
                } else {
                    Act::Lines(if m.shift { LineCmd::Outdent } else { LineCmd::Indent })
                });
            }
            if !multi {
                return None;
            }
            let word = m.command;
            match k {
                Key::Backspace => Some(Act::Backspace),
                Key::Delete => Some(Act::Delete),
                Key::Enter => Some(Act::NewLine),
                Key::Escape => Some(Act::Collapse),
                Key::ArrowLeft => Some(Act::Move(if word { Move::WordLeft } else { Move::Left }, m.shift)),
                Key::ArrowRight => Some(Act::Move(if word { Move::WordRight } else { Move::Right }, m.shift)),
                Key::ArrowUp if !word => Some(Act::Move(Move::Up, m.shift)),
                Key::ArrowDown if !word => Some(Act::Move(Move::Down, m.shift)),
                Key::Home => Some(Act::Move(if word { Move::DocStart } else { Move::Home }, m.shift)),
                Key::End => Some(Act::Move(if word { Move::DocEnd } else { Move::End }, m.shift)),
                // Ctrl+A / Ctrl+Z / Ctrl+Y: see `leave_for_egui_keys`.
                _ => None,
            }
        }
        Event::Text(t) if multi => Some(if t == "\n" || t == "\r" { Act::Nothing } else { Act::Insert(t.clone()) }),
        Event::Paste(t) if multi => Some(Act::Paste(t.clone())),
        Event::Copy if multi => Some(Act::Copy),
        Event::Cut if multi => Some(Act::Cut),
        _ => None,
    }
}

/// Ctrl+A, Ctrl+Z and Ctrl+Y act on the whole text with one cursor: leave multi-caret mode
/// first, before egui's `TextEdit` handles them.
pub(super) fn leave_for_egui_keys(ctx: &egui::Context, id: Id, text: &str, mc: &mut MultiCaret) {
    let Some(m) = &mc.multi else { return };
    let leave = ctx.input(|i| {
        i.events.iter().any(|e| {
            matches!(e, Event::Key { key: Key::A | Key::Z | Key::Y, pressed: true, modifiers, .. } if modifiers.command)
        })
    });
    if leave {
        let p = m.primary();
        mc.multi = None;
        store_cursor(ctx, id, text, p.anchor.idx, p.head.idx);
    }
}

/// The colors egui would use, saved before the editor hides its own cursor and selection.
#[derive(Clone, Copy)]
pub(super) struct Look {
    pub(super) selection: Color32,
    pub(super) caret: Stroke,
}

/// Hides egui's own cursor and selection while this module draws them; returns the colors.
pub(super) fn hide_egui_cursor(ui: &mut egui::Ui, mc: &MultiCaret) -> Look {
    let v = ui.visuals_mut();
    let look = Look { selection: v.selection.bg_fill, caret: v.text_cursor.stroke };
    if mc.active() {
        v.selection.bg_fill = Color32::TRANSPARENT;
        v.selection.stroke.color = Color32::TRANSPARENT;
        v.text_cursor.stroke = Stroke::NONE;
    }
    look
}

/// After the `TextEdit`: the mouse (Alt+drag, Ctrl+Alt+click) and the painting. `kept` is the
/// selection as of the last frame; `under` a shape slot reserved below the text.
#[allow(clippy::too_many_arguments)]
pub(super) fn after_edit(
    ui: &egui::Ui,
    id: Id,
    text: &str,
    mc: &mut MultiCaret,
    output: &egui::text_edit::TextEditOutput,
    font: &FontId,
    look: Look,
    kept: Option<(usize, usize)>,
    under: ShapeIdx,
) {
    let (pressed, down, mods, pos) =
        ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.modifiers, i.pointer.interact_pos()));
    if !mc.active() && !(pressed && mods.alt) {
        return;
    }
    let galley = &output.galley;
    let origin = output.galley_pos - vec2(galley.rect.left(), 0.0);
    let (cw, rh) = ui.fonts_mut(|f| (f.glyph_width(font, ' '), f.row_height(font)));
    let doc = Doc::new(text);
    let cell = |p: Pos2| {
        let rel = p - origin;
        LineCol {
            line: ((rel.y / rh).floor().max(0.0) as usize).min(doc.lines() - 1),
            col: (rel.x / cw).round().max(0.0) as usize,
        }
    };

    let resp = &output.response.response;
    if pressed && let Some(p) = pos.filter(|p| resp.rect.contains(*p)) {
        if mods.alt && (mods.ctrl || mods.command) && !mods.shift {
            let idx = galley.cursor_from_pos(p - origin).index.0;
            let mut m = mc.multi.take().unwrap_or_else(|| {
                let (a, b) = kept.unwrap_or((idx, idx));
                Multi::new(vec![Sel::range(a, b)], 0)
            });
            m.add_caret(Point::at(idx));
            mc.multi = Some(m);
        } else if mods.alt && !mods.shift {
            let c = cell(p);
            mc.drag = Some(c);
            mc.multi = Some(Multi::block(&doc, c, c));
        } else {
            mc.multi = None;
            mc.drag = None;
        }
    }
    if let Some(a) = mc.drag {
        if down {
            if let Some(p) = pos {
                mc.multi = Some(Multi::block(&doc, a, cell(p)));
            }
        } else {
            mc.drag = None;
            // An Alt+click with no drag is just a click.
            if mc.multi.as_ref().is_some_and(|m| m.sels.len() == 1 && m.primary().anchor == m.primary().head) {
                mc.multi = None;
            }
        }
    }
    let _ = mc.settle();

    let Some(m) = &mc.multi else { return };
    // egui's cursor follows the primary caret, so it scrolls to it and the focus stays put.
    store_cursor(ui.ctx(), id, text, m.primary().head.idx, m.primary().head.idx);
    // Esc goes back to one caret, so from the next frame on it mustn't take the focus away.
    let filter = egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true };
    ui.memory_mut(|mem| mem.set_focus_lock_filter(id, filter));

    let x = |col: usize| origin.x + col as f32 * cw;
    let y = |line: usize| origin.y + line as f32 * rh;
    let mut under_text = Vec::new();
    let painter = ui.painter();
    for s in &m.sels {
        let (a, b) = (doc.linecol(s.start()), doc.linecol(s.end()));
        if s.start() != s.end() {
            for l in a.line..=b.line {
                let c0 = if l == a.line { a.col } else { 0 };
                let c1 = if l == b.line { b.col } else { doc.line_width(l) + 1 };
                let r = Rect::from_min_max(pos2(x(c0), y(l)), pos2(x(c1), y(l) + rh));
                under_text.push(Shape::rect_filled(r, 0.0, look.selection));
            }
        }
        let h = doc.linecol(s.head);
        let stroke = Stroke::new(look.caret.width.max(1.5), look.caret.color);
        painter.line_segment([pos2(x(h.col), y(h.line)), pos2(x(h.col), y(h.line) + rh)], stroke);
    }
    painter.set(under, Shape::Vec(under_text));
    if std::mem::take(&mut mc.reveal) {
        let h = doc.linecol(m.primary().head);
        let r = Rect::from_min_max(pos2(x(h.col), y(h.line)), pos2(x(h.col) + cw, y(h.line) + rh));
        ui.scroll_to_rect(r.expand(cw), None);
    }
}
