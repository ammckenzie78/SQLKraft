//! Find / Replace in the query editor (Ctrl+F, Ctrl+H, F3).

use std::hash::{Hash, Hasher};
use std::ops::Range;

use eframe::egui::{self, Color32, Key, RichText, text::LayoutJob};
use eframe::egui::epaint::text::ByteIndex;

use super::query_tab::QueryTab;
use crate::sql;

#[derive(Default)]
pub(super) struct FindState {
    pub(super) open: bool,
    pub(super) show_replace: bool,
    pub(super) query: String,
    pub(super) replacement: String,
    pub(super) match_case: bool,
    pub(super) whole_word: bool,
    /// Byte ranges into the tab's text, for the inputs hashed in `key`.
    matches: Vec<Range<usize>>,
    key: u64,
    query_key: u64,
    /// Index into `matches`.
    current: Option<usize>,
    /// Put the keyboard focus in the Find field (and select its text) next frame.
    pub(super) focus_query: bool,
    /// Select the current match in the editor and scroll it into view next frame.
    reveal: bool,
    /// After Replace, move on to the first match at or after this byte.
    resume_from: Option<usize>,
    /// Shown after Replace All.
    note: Option<String>,
}

fn hash_of(parts: impl Hash) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

impl FindState {
    /// Opens the bar. `seed` (the editor's selection, when it is a short single line) replaces
    /// the search text.
    pub(super) fn open(&mut self, replace: bool, seed: Option<String>, last_query: &str) {
        if let Some(seed) = seed {
            self.query = seed;
        } else if self.query.is_empty() {
            self.query = last_query.to_string();
        }
        self.open = true;
        self.show_replace |= replace;
        self.focus_query = true;
        self.note = None;
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.note = None;
    }

    /// Brings the matches up to date with `text`; `cursor` (a byte offset) picks the first
    /// match when the search text changes, so the search starts where you are.
    fn refresh(&mut self, text: &str, cursor: usize) {
        let query_key = hash_of((&self.query, self.match_case, self.whole_word));
        let key = hash_of((text, query_key));
        if key == self.key {
            return;
        }
        self.key = key;
        self.matches = sql::find_all(text, &self.query, self.match_case, self.whole_word);
        let from = if let Some(at) = self.resume_from.take() {
            Some(at)
        } else if query_key != self.query_key {
            self.query_key = query_key;
            self.reveal = true;
            Some(cursor)
        } else {
            None
        };
        self.current = match from {
            _ if self.matches.is_empty() => None,
            Some(at) => Some(self.matches.iter().position(|m| m.start >= at).unwrap_or(0)),
            None => self.current.map(|c| c.min(self.matches.len() - 1)),
        };
    }

    fn step(&mut self, text: &str, cursor: usize, forward: bool) {
        self.refresh(text, cursor);
        let n = self.matches.len();
        if n == 0 {
            return;
        }
        self.current = Some(match self.current {
            Some(c) if forward => (c + 1) % n,
            Some(c) => (c + n - 1) % n,
            None if forward => self.matches.iter().position(|m| m.start >= cursor).unwrap_or(0),
            None => self.matches.iter().rposition(|m| m.start < cursor).unwrap_or(n - 1),
        });
        self.reveal = true;
        self.note = None;
    }

    /// A hash of what the highlighting depends on, for the editor's layout cache.
    pub(super) fn highlight_key(&self) -> u64 {
        if self.open { hash_of((self.key, self.current)) } else { 0 }
    }

    /// Marks the matches in an editor layout: all of them faintly, the current one strongly.
    pub(super) fn paint_matches(&self, job: &mut LayoutJob, dark: bool) {
        if !self.open || self.matches.is_empty() {
            return;
        }
        let (all, current) = if dark {
            (Color32::from_rgba_unmultiplied(120, 110, 40, 150), Color32::from_rgb(150, 100, 20))
        } else {
            (Color32::from_rgb(255, 240, 150), Color32::from_rgb(255, 170, 60))
        };
        let mut sections = Vec::with_capacity(job.sections.len() + 2 * self.matches.len());
        let mut m = 0;
        for s in std::mem::take(&mut job.sections) {
            let (mut at, s_end) = (s.byte_range.start.0, s.byte_range.end.0);
            while at < s_end {
                while m < self.matches.len() && self.matches[m].end <= at {
                    m += 1;
                }
                let (end, bg) = match self.matches.get(m) {
                    Some(r) if r.start <= at => {
                        (r.end.min(s_end), Some(if Some(m) == self.current { current } else { all }))
                    }
                    Some(r) => (r.start.min(s_end), None),
                    None => (s_end, None),
                };
                let mut piece = s.clone();
                piece.byte_range = ByteIndex(at)..ByteIndex(end);
                if let Some(bg) = bg {
                    piece.format.background = bg;
                }
                sections.push(piece);
                at = end;
            }
        }
        job.sections = sections;
    }
}

/// The selection, when it can seed a search: one short line.
pub(super) fn seed_from_selection(tab: &QueryTab) -> Option<String> {
    let (a, b) = tab.selection?;
    if a == b || b - a > 200 {
        return None;
    }
    let s: String = tab.text.chars().skip(a).take(b - a).collect();
    (!s.contains('\n')).then_some(s)
}

fn cursor_byte(tab: &QueryTab) -> usize {
    let c = tab.selection.map_or(0, |(a, _)| a);
    tab.text.char_indices().nth(c).map_or(tab.text.len(), |(b, _)| b)
}

/// F3 / Shift+F3.
pub(super) fn find_next(tab: &mut QueryTab, forward: bool) {
    let cursor = cursor_byte(tab);
    tab.find.step(&tab.text, cursor, forward);
}

/// Called before the editor is drawn: selects the current match in the editor when it moved.
/// Returns the char range to scroll into view once the editor is laid out.
pub(super) fn before_editor(ctx: &egui::Context, editor_id: egui::Id, tab: &mut QueryTab) -> Option<(usize, usize)> {
    if !tab.find.open {
        return None;
    }
    let cursor = cursor_byte(tab);
    tab.find.refresh(&tab.text, cursor);
    if !std::mem::take(&mut tab.find.reveal) {
        return None;
    }
    let r = tab.find.matches.get(tab.find.current?)?.clone();
    let a = tab.text[..r.start].chars().count();
    let b = a + tab.text[r.clone()].chars().count();
    let mut state = egui::TextEdit::load_state(ctx, editor_id).unwrap_or_default();
    state.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(a), egui::text::CCursor::new(b))));
    egui::TextEdit::store_state(ctx, editor_id, state);
    tab.selection = Some((a, b));
    Some((a, b))
}

/// The Find / Replace bar above the editor. Returns true when it wants the editor focused.
pub(super) fn find_bar(ui: &mut egui::Ui, tab: &mut QueryTab) -> bool {
    let mut focus_editor = false;
    let cursor = cursor_byte(tab);
    tab.find.refresh(&tab.text, cursor);
    let enter = ui.input(|i| i.key_pressed(Key::Enter));
    let shift = ui.input(|i| i.modifiers.shift);
    let escape = ui.input(|i| i.key_pressed(Key::Escape));

    ui.horizontal(|ui| {
        let toggle = if tab.find.show_replace { "▼" } else { "▶" };
        if ui.small_button(toggle).on_hover_text("Toggle Replace (Ctrl+H)").clicked() {
            tab.find.show_replace = !tab.find.show_replace;
        }
        let field_id = egui::Id::unique(("find_query", tab.id));
        let field = egui::TextEdit::singleline(&mut tab.find.query)
            .id(field_id)
            .hint_text("Find")
            .desired_width(240.0)
            .show(ui);
        let resp = field.response.response.accessible_name("Find").on_hover_text("Enter: next match · Shift+Enter: previous · Esc: close");
        if std::mem::take(&mut tab.find.focus_query) {
            resp.request_focus();
            let mut state = field.state;
            let len = tab.find.query.chars().count();
            state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(len),
            )));
            state.store(ui.ctx(), field_id);
        }
        if resp.changed() {
            tab.find.note = None;
        }
        if (resp.lost_focus() || resp.has_focus()) && enter {
            tab.find.step(&tab.text, cursor, !shift);
            resp.request_focus();
        }
        if (resp.lost_focus() || resp.has_focus()) && escape {
            tab.find.close();
            focus_editor = true;
        }

        if ui.selectable_label(tab.find.match_case, "Aa").on_hover_text("Match case").clicked() {
            tab.find.match_case = !tab.find.match_case;
        }
        if ui.selectable_label(tab.find.whole_word, "\"ab\"").on_hover_text("Match whole word").clicked() {
            tab.find.whole_word = !tab.find.whole_word;
        }
        tab.find.refresh(&tab.text, cursor);
        let n = tab.find.matches.len();
        let status = match (n, tab.find.current) {
            _ if tab.find.query.is_empty() => String::new(),
            (0, _) => "No results".to_string(),
            (n, Some(c)) => format!("{} of {n}", c + 1),
            (n, None) => format!("{n} found"),
        };
        let color = if n == 0 && !tab.find.query.is_empty() { Color32::from_rgb(220, 80, 80) } else { ui.visuals().weak_text_color() };
        ui.add_sized([80.0, ui.spacing().interact_size.y], egui::Label::new(RichText::new(status).color(color)));
        if ui.add_enabled(n > 0, egui::Button::new("▲")).on_hover_text("Previous match (Shift+F3)").clicked() {
            tab.find.step(&tab.text, cursor, false);
        }
        if ui.add_enabled(n > 0, egui::Button::new("▼")).on_hover_text("Next match (F3)").clicked() {
            tab.find.step(&tab.text, cursor, true);
        }
        if ui.button("×").on_hover_text("Close (Esc)").accessible_name("Close Find").clicked() {
            tab.find.close();
            focus_editor = true;
        }
    });

    if tab.find.show_replace && tab.find.open {
        ui.horizontal(|ui| {
            ui.add_space(ui.spacing().interact_size.y + ui.spacing().item_spacing.x);
            let resp = ui.add(egui::TextEdit::singleline(&mut tab.find.replacement).hint_text("Replace").desired_width(240.0)).accessible_name("Replace with");
            if resp.lost_focus() && enter {
                replace_current(tab);
                resp.request_focus();
            }
            if (resp.lost_focus() || resp.has_focus()) && escape {
                tab.find.close();
                focus_editor = true;
            }
            let n = tab.find.matches.len();
            if ui.add_enabled(tab.find.current.is_some(), egui::Button::new("Replace")).clicked() {
                replace_current(tab);
            }
            if ui.add_enabled(n > 0, egui::Button::new("Replace All")).clicked() {
                replace_all(tab);
            }
            if let Some(note) = &tab.find.note {
                ui.label(RichText::new(note).weak());
            }
        });
    }
    focus_editor
}

fn replace_current(tab: &mut QueryTab) {
    let cursor = cursor_byte(tab);
    tab.find.refresh(&tab.text, cursor);
    let Some(r) = tab.find.current.and_then(|c| tab.find.matches.get(c)).cloned() else { return };
    tab.text.replace_range(r.clone(), &tab.find.replacement);
    tab.find.resume_from = Some(r.start + tab.find.replacement.len());
    tab.find.reveal = true;
    tab.find.note = None;
}

fn replace_all(tab: &mut QueryTab) {
    let cursor = cursor_byte(tab);
    tab.find.refresh(&tab.text, cursor);
    let matches = std::mem::take(&mut tab.find.matches);
    let mut out = String::with_capacity(tab.text.len());
    let mut at = 0;
    for r in &matches {
        out.push_str(&tab.text[at..r.start]);
        out.push_str(&tab.find.replacement);
        at = r.end;
    }
    out.push_str(&tab.text[at..]);
    tab.text = out;
    // The kept selection pointed into the old text.
    tab.selection = None;
    tab.find.key = 0;
    tab.find.note = Some(format!("Replaced {} occurrence{}", matches.len(), if matches.len() == 1 { "" } else { "s" }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_splits_sections_at_matches() {
        let text = "select a from t where a = 1";
        let mut state = FindState { open: true, query: "a".into(), ..Default::default() };
        state.refresh(text, 0);
        assert_eq!(state.matches.len(), 2);
        assert_eq!(state.current, Some(0));
        let mut job = LayoutJob::default();
        let fmt = egui::TextFormat::default();
        // Sections that don't line up with the matches.
        job.append(&text[..10], 0.0, fmt.clone());
        job.append(&text[10..], 0.0, fmt);
        state.paint_matches(&mut job, false);
        let marked: Vec<&str> = job
            .sections
            .iter()
            .filter(|s| s.format.background != Color32::TRANSPARENT)
            .map(|s| &text[s.byte_range.start.0..s.byte_range.end.0])
            .collect();
        assert_eq!(marked, ["a", "a"]);
        let covered: usize = job.sections.iter().map(|s| s.byte_range.end.0 - s.byte_range.start.0).sum();
        assert_eq!(covered, text.len());
    }

    #[test]
    fn steps_wrap_and_start_at_the_cursor() {
        let text = "x a x a x a";
        let mut s = FindState { open: true, query: "a".into(), ..Default::default() };
        s.refresh(text, 4);
        assert_eq!(s.current, Some(1), "starts at the first match after the cursor");
        s.step(text, 4, true);
        assert_eq!(s.current, Some(2));
        s.step(text, 4, true);
        assert_eq!(s.current, Some(0), "wraps");
        s.step(text, 4, false);
        assert_eq!(s.current, Some(2));
    }
}
