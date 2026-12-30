//! The SQL editor widget and its syntax highlighting.

use eframe::egui::epaint::text::ByteIndex;
use eframe::egui::{self, Color32, FontId, RichText, TextFormat, text::LayoutJob};

use super::completion_popup::{self, CompletionOpts, MetaCache};
use super::multi_caret;
use super::query_tab::QueryTab;
use crate::engine::Engine;
use crate::sql::Tok;

pub(super) fn editor(ui: &mut egui::Ui, tab: &mut QueryTab, font_size: f32, dark: bool, meta: &mut MetaCache, opts: &CompletionOpts) {
    let font = FontId::monospace(font_size);
    let id = egui::Id::unique(("editor_text", tab.id));
    // Before the TextEdit, so the popup's keys never reach it.
    let keys = completion_popup::before_edit(ui.ctx(), id, &tab.completion);
    let reveal = super::find::before_editor(ui.ctx(), id, tab);
    multi_caret::leave_for_egui_keys(ui.ctx(), id, &tab.text, &mut tab.multi);
    multi_caret::before_edit(ui.ctx(), id, &mut tab.text, &mut tab.multi);
    let find_key = tab.find.highlight_key();
    // Without the focus the TextEdit shows no selection, so the editor paints the kept one.
    let focused = ui.memory(|m| m.has_focus(id));
    let kept = tab.selection.filter(|(a, b)| !focused && a != b);
    let find = &tab.find;
    let engine = tab.engine();
    let cache = &mut tab.highlight_cache;
    let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, wrap_width: f32| {
        let text = buf.as_str();
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            text.hash(&mut h);
            engine.hash(&mut h);
            find_key.hash(&mut h);
            kept.hash(&mut h);
            h.finish()
        };
        let mut job = match cache {
            Some((h, s, d, job)) if *h == hash && *s == font_size && *d == dark => job.clone(),
            _ => {
                let mut job = highlight(engine, text, &font, dark);
                if let Some((a, b)) = kept {
                    paint_inactive_selection(&mut job, text, a, b, dark);
                }
                find.paint_matches(&mut job, dark);
                *cache = Some((hash, font_size, dark, job.clone()));
                job
            }
        };
        job.wrap.max_width = wrap_width;
        ui.fonts_mut(|f| f.layout_job(job))
    };

    let line_count = tab.text.split('\n').count().max(1);
    let gutter: String = (1..=line_count).map(|n| format!("{n}\n")).collect();
    let gutter_width = (line_count.to_string().len() as f32 + 1.0) * font_size * 0.62;

    let output = egui::ScrollArea::both()
        .id_salt(("editor", tab.id))
        .auto_shrink(false)
        .show(ui, |ui| {
            ui.horizontal_top(|ui| {
                ui.add_sized(
                    [gutter_width, 0.0],
                    egui::Label::new(RichText::new(gutter).font(font.clone()).color(Color32::from_gray(120)))
                        .selectable(false),
                );
                let look = multi_caret::hide_egui_cursor(ui, &tab.multi);
                // Below the text: the selections of the extra carets.
                let under = ui.painter().add(egui::Shape::Noop);
                let output = egui::TextEdit::multiline(&mut tab.text)
                    .id(id)
                    .code_editor()
                    .font(font.clone())
                    .desired_width(f32::INFINITY)
                    .desired_rows(30)
                    .lock_focus(true)
                    .frame(egui::Frame::NONE)
                    .layouter(&mut layouter)
                    .show(ui);
                if tab.focus_editor {
                    output.response.response.request_focus();
                    tab.focus_editor = false;
                }
                if output.response.response.has_focus() || output.response.response.clicked() {
                    tab.grid_has_focus = false;
                }
                if let Some((a, b)) = reveal {
                    // The match may be off screen; the editor only scrolls to its own cursor
                    // while it has the focus.
                    let origin = output.galley_pos.to_vec2() - egui::vec2(output.galley.rect.left(), 0.0);
                    let rect = output.galley.pos_from_cursor(egui::text::CCursor::new(a))
                        .union(output.galley.pos_from_cursor(egui::text::CCursor::new(b)))
                        .translate(origin)
                        .expand(font_size);
                    ui.scroll_to_rect(rect, Some(egui::Align::Center));
                }
                multi_caret::after_edit(ui, id, &tab.text, &mut tab.multi, &output, &font, look, tab.selection, under);
                if let Some(r) = tab.multi.primary_range() {
                    tab.selection = Some(r);
                } else if let Some(r) = output.cursor_range {
                    let (a, b) = (r.primary.index.0, r.secondary.index.0);
                    tab.selection = Some((a.min(b), a.max(b)));
                } else if let Some((a, b)) = tab.selection {
                    // Unfocused (a menu or another pane took the focus): egui drops the
                    // highlight, but Execute must still run just the highlighted text, so keep
                    // it, and hand it back to egui for when the focus returns by keyboard.
                    let n = tab.text.chars().count();
                    let (a, b) = (a.min(n), b.min(n));
                    tab.selection = Some((a, b));
                    let mut state = output.state.clone();
                    let range = egui::text::CCursorRange::two(egui::text::CCursor::new(a), egui::text::CCursor::new(b));
                    state.cursor.set_char_range(Some(range));
                    state.store(ui.ctx(), id);
                }
                output
            })
            .inner
        })
        .inner;
    if tab.multi.active() {
        completion_popup::dismiss(&mut tab.completion);
    } else {
        completion_popup::after_edit(ui, id, tab, &output, keys, meta, opts);
    }
}

/// Greys the background of chars `a..b`: the selection, shown while the editor is unfocused.
fn paint_inactive_selection(job: &mut LayoutJob, text: &str, a: usize, b: usize, dark: bool) {
    let byte = |c: usize| text.char_indices().nth(c).map_or(text.len(), |(i, _)| i);
    let (a, b) = (byte(a), byte(b));
    let bg = if dark { Color32::from_gray(75) } else { Color32::from_gray(205) };
    let mut sections = Vec::with_capacity(job.sections.len() + 2);
    for s in std::mem::take(&mut job.sections) {
        let (start, end) = (s.byte_range.start.0, s.byte_range.end.0);
        let cuts = [start, a.clamp(start, end), b.clamp(start, end), end];
        for w in cuts.windows(2).filter(|w| w[0] < w[1]) {
            let mut piece = s.clone();
            piece.byte_range = ByteIndex(w[0])..ByteIndex(w[1]);
            if w[0] >= a && w[1] <= b {
                piece.format.background = bg;
            }
            sections.push(piece);
        }
    }
    job.sections = sections;
}

fn highlight(engine: Engine, text: &str, font: &FontId, dark: bool) -> LayoutJob {
    let (kw, func, string, comment, number, var, op, ident) = if dark {
        (
            Color32::from_rgb(86, 156, 214),
            Color32::from_rgb(220, 140, 220),
            Color32::from_rgb(214, 157, 133),
            Color32::from_rgb(87, 166, 74),
            Color32::from_rgb(181, 206, 168),
            Color32::from_rgb(156, 220, 254),
            Color32::from_gray(160),
            Color32::from_gray(220),
        )
    } else {
        (
            Color32::from_rgb(0, 0, 255),
            Color32::from_rgb(255, 0, 255),
            Color32::from_rgb(163, 21, 21),
            Color32::from_rgb(0, 128, 0),
            Color32::from_rgb(9, 134, 88),
            Color32::from_rgb(0, 112, 140),
            Color32::from_gray(110),
            Color32::from_gray(10),
        )
    };
    let mut job = LayoutJob::default();
    for (tok, range) in engine.tokenize(text) {
        let color = match tok {
            Tok::Keyword => kw,
            Tok::Function => func,
            Tok::String => string,
            Tok::Comment => comment,
            Tok::Number => number,
            Tok::Variable => var,
            Tok::Operator => op,
            Tok::Identifier | Tok::Whitespace => ident,
        };
        job.append(&text[range], 0.0, TextFormat::simple(font.clone(), color));
    }
    job
}
