//! Query tab state, execution, the tab strip, toolbar and status bar.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Color32, Layout, RichText, text::LayoutJob};
use tokio::sync::oneshot;

use super::completion_popup::CompletionState;
use super::dialogs::{DialogPurpose, Prompt};
use super::editor::editor;
use super::find;
use super::results::{ResultGrid, ResultView, results_pane};
use super::{ConnState, SqlKraftApp, keys};
use crate::db::{ConnectionInfo, Event, FetchResult, Message, Repaint, ServerFacts, Session};
use crate::engine::Engine;
use crate::sql;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum ExecStatus {
    Idle,
    Running,
    Succeeded,
    Errors,
    Cancelled,
}

pub(super) struct QueryTab {
    pub(super) id: u64,
    pub(super) title: String,
    pub(super) path: Option<PathBuf>,
    pub(super) text: String,
    pub(super) saved_text: String,
    pub(super) session: Option<Session>,
    pub(super) facts: Option<ServerFacts>,
    pub(super) conn: ConnState,
    pub(super) current_db: String,
    pub(super) databases: Vec<String>,
    pub(super) databases_rx: Option<oneshot::Receiver<FetchResult>>,
    pub(super) results: Vec<ResultGrid>,
    pub(super) messages: Vec<Message>,
    pub(super) status: ExecStatus,
    pub(super) started: Option<Instant>,
    pub(super) elapsed: Duration,
    pub(super) view: ResultView,
    pub(super) show_results: bool,
    /// Char range of the editor selection as of the last frame. Kept while the editor is
    /// unfocused (e.g. a menu is open), so Execute still runs just the highlighted text.
    pub(super) selection: Option<(usize, usize)>,
    /// (grid index, row, col)
    pub(super) selected_cell: Option<(usize, usize, usize)>,
    pub(super) grid_has_focus: bool,
    pub(super) highlight_cache: Option<(u64, f32, bool, LayoutJob)>,
    pub(super) focus_editor: bool,
    pub(super) completion: CompletionState,
    pub(super) find: super::find::FindState,
    /// Box selection and multiple carets in the editor.
    pub(super) multi: super::multi_caret::MultiCaret,
    /// [`sql::summarize`] of the text, keyed by a hash of the part it reads.
    summary_cache: Option<(u64, Option<String>)>,
}

impl QueryTab {
    pub(super) fn new(id: u64, title: String, text: String) -> Self {
        Self {
            id,
            title,
            path: None,
            saved_text: text.clone(),
            text,
            session: None,
            facts: None,
            conn: ConnState::Disconnected,
            current_db: String::new(),
            databases: Vec::new(),
            databases_rx: None,
            results: Vec::new(),
            messages: Vec::new(),
            status: ExecStatus::Idle,
            started: None,
            elapsed: Duration::ZERO,
            view: ResultView::Results,
            show_results: false,
            selection: None,
            selected_cell: None,
            grid_has_focus: false,
            highlight_cache: None,
            focus_editor: true,
            completion: CompletionState::default(),
            find: Default::default(),
            multi: Default::default(),
            summary_cache: None,
        }
    }

    /// The connection's engine, which decides how the text is highlighted, split and checked.
    pub(super) fn engine(&self) -> Engine {
        self.session.as_ref().map(|s| s.info.engine).unwrap_or_default()
    }

    pub(super) fn dirty(&self) -> bool {
        self.text != self.saved_text
    }

    /// What the script is about (see [`sql::summarize`]), cached.
    pub(super) fn summary(&mut self) -> Option<&str> {
        let mut end = self.text.len().min(sql::SUMMARY_SCAN_BYTES);
        while !self.text.is_char_boundary(end) {
            end -= 1;
        }
        let key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            self.text[..end].hash(&mut h);
            self.engine().hash(&mut h);
            h.finish()
        };
        if self.summary_cache.as_ref().is_none_or(|(k, _)| *k != key) {
            self.summary_cache = Some((key, sql::summarize(self.engine(), &self.text)));
        }
        self.summary_cache.as_ref().and_then(|(_, s)| s.as_deref())
    }

    /// The tab's caption: the file name for a saved file, else what the script is about, else
    /// its `SQLQueryN.sql` name. A `*` marks unsaved changes.
    pub(super) fn caption(&mut self) -> String {
        let summary = if self.path.is_none() { self.summary().map(str::to_string) } else { None };
        let mut c = summary.unwrap_or_else(|| self.title.clone());
        if self.dirty() {
            c.push('*');
        }
        c
    }

    /// `server.database (login)`, or "not connected".
    pub(super) fn connection_label(&self) -> String {
        match &self.session {
            Some(s) => {
                let db = if self.current_db.is_empty() { "" } else { &self.current_db };
                format!("{}.{db} ({})", s.info.server, s.info.display_user())
            }
            None => "not connected".into(),
        }
    }

    fn total_rows(&self) -> usize {
        self.results.iter().map(|r| r.rows.len()).sum()
    }

    pub(super) fn connect(&mut self, rt: &tokio::runtime::Handle, info: ConnectionInfo, repaint: Repaint) {
        self.attach(Session::spawn(rt, info, repaint));
    }

    pub(super) fn attach(&mut self, session: Session) {
        self.session = Some(session);
        self.conn = ConnState::Connecting;
        self.facts = None;
        self.databases.clear();
    }

    fn server_label(&self) -> String {
        match &self.session {
            Some(s) => format!("{} ({})", s.info.server, s.info.display_user()),
            None => "not connected".into(),
        }
    }
}

impl SqlKraftApp {
    // -----------------------------------------------------------------------------------------
    // Commands
    // -----------------------------------------------------------------------------------------

    /// Execute the active tab's selection (or whole text). `queue_if_connecting` lets a freshly
    /// opened "Select Top 1000" tab run as soon as its connection is up.
    pub(super) fn execute_tab(&mut self, idx: usize, queue_if_connecting: bool) {
        let Some(tab) = self.tabs.get_mut(idx) else { return };
        if tab.status == ExecStatus::Running {
            return;
        }
        let Some(session) = tab.session.as_mut() else {
            let id = tab.id;
            let info = self.default_connection().unwrap_or_else(|| self.settings.recent.first().cloned().unwrap_or_default());
            self.open_dialog(DialogPurpose::ChangeConnection(id), info);
            return;
        };
        if !queue_if_connecting && matches!(tab.conn, ConnState::Failed(_)) {
            let info = session.info.clone();
            let (rt, rp) = (self.rt.clone(), self.repaint.clone());
            tab.connect(&rt, info, rp);
        }
        let (text, offset) = match tab.selection {
            Some((a, b)) if a != b => {
                let (a, b) = (char_to_byte(&tab.text, a), char_to_byte(&tab.text, b));
                let offset = tab.text[..a].matches('\n').count();
                (tab.text[a..b].to_string(), offset)
            }
            _ => (tab.text.clone(), 0),
        };
        if self.settings.confirm_unfiltered_writes {
            let found = crate::safety::unfiltered_writes(tab.engine(), &text, offset);
            if !found.is_empty() {
                self.prompt = Some(Prompt::UnfilteredWrite { tab: tab.id, text, line_offset: offset, found });
                return;
            }
        }
        self.run_text(idx, &text, offset);
    }

    /// Runs `text` (the tab's script or selection, starting at editor line `offset`) on the
    /// tab's connection, with no further checks.
    pub(super) fn run_text(&mut self, idx: usize, text: &str, offset: usize) {
        let Some(tab) = self.tabs.get_mut(idx) else { return };
        if tab.status == ExecStatus::Running {
            return;
        }
        let batches = tab.engine().split_batches(text, offset);
        if batches.is_empty() {
            return;
        }
        let engine = tab.engine();
        let Some(session) = tab.session.as_mut() else { return };
        session.execute(batches);
        tab.completion.ran_ddl = crate::completion::script_has_ddl(engine, text);
        tab.results.clear();
        tab.messages.clear();
        tab.selected_cell = None;
        tab.status = ExecStatus::Running;
        tab.started = Some(Instant::now());
        tab.elapsed = Duration::ZERO;
        tab.show_results = true;
        tab.view = ResultView::Results;
    }

    pub(super) fn cancel_tab(&mut self, idx: usize) {
        if let Some(tab) = self.tabs.get_mut(idx) {
            if let Some(s) = tab.session.as_mut() {
                s.cancel();
            }
        }
    }

    pub(super) fn open_file(&mut self) {
        let Some(path) = self.file_dialogs.open_sql() else {
            return;
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let info = self.default_connection();
                self.new_query(info, text.clone());
                let tab = &mut self.tabs[self.active];
                tab.title = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                tab.saved_text = text;
                tab.path = Some(path);
            }
            Err(e) => self.toast(format!("Could not open file: {e}")),
        }
    }

    /// Returns true if saved.
    pub(super) fn save_tab(&mut self, idx: usize, save_as: bool) -> bool {
        let Some(tab) = self.tabs.get_mut(idx) else { return false };
        let path = match (&tab.path, save_as) {
            (Some(p), false) => p.clone(),
            _ => match self.file_dialogs.save_sql(&tab.title) {
                Some(p) => p,
                None => return false,
            },
        };
        match std::fs::write(&path, &tab.text) {
            Ok(()) => {
                tab.saved_text = tab.text.clone();
                tab.title = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                tab.path = Some(path);
                true
            }
            Err(e) => {
                self.toast(format!("Could not save: {e}"));
                false
            }
        }
    }

    pub(super) fn request_close_tab(&mut self, idx: usize) {
        let Some(tab) = self.tabs.get(idx) else { return };
        if tab.dirty() {
            self.prompt = Some(Prompt::CloseTab(tab.id));
        } else {
            self.close_tab(idx);
        }
    }

    pub(super) fn close_tab(&mut self, idx: usize) {
        if idx < self.tabs.len() {
            self.tabs.remove(idx);
            if self.active >= self.tabs.len() && self.active > 0 {
                self.active = self.tabs.len() - 1;
            } else if idx < self.active {
                self.active -= 1;
            }
        }
    }

    pub(super) fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("📝 New Query").on_hover_text(keys("Ctrl+N")).clicked() {
                self.new_query_default();
            }
            if ui.button("📂").on_hover_text(keys("Open file (Ctrl+O)")).clicked() {
                self.open_file();
            }
            // The disk glyph sits high in its line; nudge it down so it looks centred.
            let save = super::icon_button::glyph_button(ui, "💾", !self.tabs.is_empty(), 2.0);
            if save.on_hover_text(keys("Save (Ctrl+S)")).accessible_name("Save file").clicked() {
                self.save_tab(self.active, false);
            }
            ui.separator();
            let a = self.active;
            let Some(tab) = self.tabs.get_mut(a) else { return };
            let connected = tab.conn == ConnState::Connected;
            let mut chosen = None;
            ui.add_enabled_ui(connected && tab.status != ExecStatus::Running, |ui| {
                egui::ComboBox::from_id_salt("db_combo")
                    .width(180.0)
                    .selected_text(if tab.current_db.is_empty() { "<database>" } else { &tab.current_db })
                    .show_ui(ui, |ui| {
                        for db in &tab.databases {
                            if ui.selectable_label(*db == tab.current_db, db).clicked() {
                                chosen = Some(db.clone());
                            }
                        }
                    });
            });
            if let (Some(db), Some(s)) = (chosen, &tab.session) {
                s.use_database(&db);
            }
            let running = tab.status == ExecStatus::Running;
            if ui
                .add_enabled(!running, egui::Button::new(RichText::new("▶ Execute").color(Color32::from_rgb(60, 170, 60))))
                .on_hover_text(keys("F5 / Ctrl+E — runs the selection if there is one"))
                .clicked()
            {
                self.execute_tab(a, false);
            }
            if ui
                .add_enabled(running, egui::Button::new(RichText::new("■ Cancel").color(Color32::from_rgb(200, 60, 60))))
                .on_hover_text(keys("Alt+Break / Ctrl+Shift+C"))
                .clicked()
            {
                self.cancel_tab(a);
            }
            if ui.button("🔌").on_hover_text("Change connection").clicked() {
                self.change_connection(a);
            }
        });
    }

    fn tab_strip(&mut self, ui: &mut egui::Ui) {
        let mut close = None;
        let active = self.active;
        let active_id = self.tabs.get(active).map(|t| t.id);
        // Bring the active tab into view when it changes (new tab, Ctrl+Tab, the tab list).
        let reveal = active_id != self.tab_strip_shown;
        self.tab_strip_shown = active_id;
        ui.horizontal(|ui| {
            let list_width = 90.0;
            egui::ScrollArea::horizontal()
                .id_salt("tabstrip")
                .max_width((ui.available_width() - list_width).max(60.0))
                // The mouse wheel scrolls the strip, and the tab list reaches every tab: a
                // scroll bar here only gets in the way.
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (i, tab) in self.tabs.iter_mut().enumerate() {
                            let mut caption = tab.caption();
                            if tab.status == ExecStatus::Running {
                                caption = format!("⏳ {caption}");
                            }
                            let r = ui.selectable_label(i == active, caption);
                            let r = r.on_hover_ui(|ui| tab_details(ui, tab));
                            if reveal && i == active {
                                r.scroll_to_me(None);
                            }
                            if r.clicked() {
                                self.active = i;
                            }
                            if r.middle_clicked() {
                                close = Some(i);
                            }
                            if ui.small_button("×").clicked() {
                                close = Some(i);
                            }
                            ui.separator();
                        }
                    });
                });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| self.tab_list(ui, &mut close));
        });
        if let Some(i) = close {
            self.request_close_tab(i);
        }
    }

    /// The "N tabs" button and its list of every query window: what each holds, where it is
    /// connected, whether it has unsaved work; searchable by name, connection or text.
    fn tab_list(&mut self, ui: &mut egui::Ui, close: &mut Option<usize>) {
        let n = self.tabs.len();
        let unsaved = self.tabs.iter().filter(|t| t.dirty()).count();
        let mut label = RichText::new(format!("{n} tab{} ▾", if n == 1 { "" } else { "s" }));
        if unsaved > 0 {
            label = label.color(unsaved_color(ui));
        }
        let button = ui
            .button(label)
            .on_hover_text(format!("All query windows ({unsaved} with unsaved changes)"))
            .accessible_name("Tab list");
        let opened = button.clicked();
        let filter_id = egui::Id::unique("tab_list_filter");
        let mut activate = None;
        let mut close_clean = false;
        egui::Popup::menu(&button)
            .id(egui::Id::unique("tab_list"))
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_min_width(460.0);
                let filter = ui.add(
                    egui::TextEdit::singleline(&mut self.tab_filter)
                        .id(filter_id)
                        .hint_text("Search tabs: name, server, database or text")
                        .desired_width(f32::INFINITY),
                ).accessible_name("Search tabs");
                if opened {
                    filter.request_focus();
                }
                let needle = self.tab_filter.trim().to_lowercase();
                let summary = if unsaved == 0 {
                    format!("{n} query window{}, none with unsaved changes", if n == 1 { "" } else { "s" })
                } else {
                    format!("{n} query window{}, {unsaved} with unsaved changes (*)", if n == 1 { "" } else { "s" })
                };
                ui.label(RichText::new(summary).weak());
                ui.separator();
                let mut first_match = None;
                egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                    for (i, tab) in self.tabs.iter_mut().enumerate() {
                        let caption = tab.caption();
                        let conn = tab.connection_label();
                        // A line of the script that matched the search, to show why it's listed.
                        let mut hit_line = None;
                        if !needle.is_empty() {
                            let in_meta = [caption.as_str(), tab.title.as_str(), conn.as_str()]
                                .iter()
                                .any(|s| s.to_lowercase().contains(&needle))
                                || tab.path.as_ref().is_some_and(|p| p.to_string_lossy().to_lowercase().contains(&needle));
                            hit_line = tab.text.lines().find(|l| l.to_lowercase().contains(&needle)).map(|l| l.trim().to_string());
                            if !in_meta && hit_line.is_none() {
                                continue;
                            }
                        }
                        first_match.get_or_insert(i);
                        ui.horizontal(|ui| {
                            let mut job = LayoutJob::default();
                            let style = ui.style();
                            let strong = egui::TextFormat::simple(egui::TextStyle::Body.resolve(style), ui.visuals().strong_text_color());
                            let weak = egui::TextFormat::simple(egui::TextStyle::Small.resolve(style), ui.visuals().weak_text_color());
                            job.append(&caption, 0.0, egui::TextFormat {
                                color: if tab.dirty() { unsaved_color(ui) } else { strong.color },
                                ..strong
                            });
                            job.append(&format!("\n{conn} · {}", run_summary(tab)), 0.0, weak.clone());
                            if let Some(line) = &hit_line {
                                job.append(&format!("\n{}", clip_line(line, 80)), 0.0, egui::TextFormat {
                                    font_id: egui::FontId::monospace(weak.font_id.size),
                                    ..weak
                                });
                            }
                            let close_w = ui.spacing().interact_size.y + ui.spacing().item_spacing.x;
                            let row = ui.add_sized(
                                [ui.available_width() - close_w, 0.0],
                                egui::Button::selectable(i == self.active, job),
                            );
                            let row = row.on_hover_ui(|ui| tab_details(ui, tab));
                            if row.clicked() {
                                activate = Some(i);
                            }
                            if ui.small_button("×").on_hover_text("Close this query window").clicked() {
                                *close = Some(i);
                            }
                        });
                    }
                    if first_match.is_none() {
                        ui.label(RichText::new("No tab matches.").weak());
                    }
                });
                if filter.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    activate = first_match;
                }
                ui.separator();
                let clean = self.tabs.iter().filter(|t| !t.dirty() && t.status != ExecStatus::Running).count();
                if ui
                    .add_enabled(clean > 0, egui::Button::new(format!("Close tabs with no unsaved changes ({clean})")))
                    .on_hover_text("Keeps every tab marked * and any query that is still running")
                    .clicked()
                {
                    close_clean = true;
                }
                if activate.is_some() || close_clean {
                    ui.close();
                }
            });
        if let Some(i) = activate {
            self.active = i;
            self.tabs[i].focus_editor = true;
            self.tab_filter.clear();
        }
        if close_clean {
            let ids: Vec<u64> =
                self.tabs.iter().filter(|t| !t.dirty() && t.status != ExecStatus::Running).map(|t| t.id).collect();
            for id in ids {
                if let Some(i) = self.tab_index(id) {
                    self.close_tab(i);
                }
            }
        }
    }

    pub(super) fn query_area(&mut self, ui: &mut egui::Ui) {
        if self.tabs.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new(keys("Press Ctrl+N or click “New Query” to open a query window.")).weak());
            });
            return;
        }
        self.tab_strip(ui);
        // The tab strip may just have closed the last tab.
        if self.tabs.is_empty() {
            return;
        }
        ui.separator();
        let font_size = self.settings.editor_font_size;
        let opts = super::completion_popup::CompletionOpts::from(&self.settings);
        let dark = ui.visuals().dark_mode;
        let a = self.active.min(self.tabs.len() - 1);
        self.active = a;
        let mut export = false;
        let tab = &mut self.tabs[a];

        // Status bar, SSMS style.
        egui::Panel::bottom(egui::Id::unique(("status", tab.id))).show(ui, |ui| status_bar(ui, tab));

        if tab.show_results {
            egui::Panel::bottom(egui::Id::unique(("results", tab.id)))
                .resizable(true)
                .default_size(ui.available_height() * 0.45)
                .size_range(80.0..=ui.available_height() - 60.0)
                .show(ui, |ui| {
                    // egui stores a panel's size from what its content used, so fill the panel:
                    // otherwise it shrinks to a sliver whenever the pane is nearly empty (as at
                    // the start of every run) and stays that small.
                    ui.set_min_height(ui.available_height());
                    export = results_pane(ui, tab);
                });
        }

        egui::CentralPanel::default_margins().show(ui, |ui| {
            if tab.find.open {
                if find::find_bar(ui, tab) {
                    tab.focus_editor = true;
                }
                ui.separator();
            }
            editor(ui, tab, font_size, dark, &mut self.meta, &opts)
        });

        if export {
            self.export_csv(a);
        }
    }
}

pub(super) fn apply_tab_event(tab: &mut QueryTab, ev: Event, max_rows: usize) {
    match ev {
        Event::Connected(f) => {
            tab.current_db = f.database.clone();
            tab.facts = Some(f);
            tab.conn = ConnState::Connected;
            tab.databases.clear();
        }
        Event::ConnectFailed(e) => {
            tab.conn = ConnState::Failed(e.clone());
            tab.messages.push(Message::error(e));
            tab.show_results = true;
            tab.view = ResultView::Messages;
            if tab.status == ExecStatus::Running {
                tab.status = ExecStatus::Errors;
            }
        }
        Event::Disconnected(e) => {
            tab.conn = ConnState::Disconnected;
            tab.messages.push(Message::error(e));
        }
        Event::ExecStarted => {
            tab.status = ExecStatus::Running;
            tab.started = Some(Instant::now());
        }
        Event::ResultSet(columns) => {
            // Column widths are measured from the data when the grid is drawn.
            tab.results.push(ResultGrid::new(columns));
        }
        Event::Rows(rows) => {
            if let Some(grid) = tab.results.last_mut() {
                for r in rows {
                    if grid.rows.len() >= max_rows.max(1) {
                        grid.truncated = true;
                        break;
                    }
                    grid.rows.push(r);
                }
            }
        }
        Event::Message(m) => tab.messages.push(m),
        Event::DatabaseChanged(db) => {
            tab.current_db = db;
            if !tab.databases.contains(&tab.current_db) {
                tab.databases.clear();
            }
        }
        Event::ExecFinished { elapsed, cancelled, had_errors } => {
            tab.elapsed = elapsed;
            tab.started = None;
            tab.status = if cancelled {
                ExecStatus::Cancelled
            } else if had_errors {
                ExecStatus::Errors
            } else {
                ExecStatus::Succeeded
            };
            if (had_errors || tab.results.is_empty()) && !tab.messages.is_empty() {
                tab.view = ResultView::Messages;
            }
        }
    }
}

fn status_bar(ui: &mut egui::Ui, tab: &QueryTab) {
    ui.horizontal(|ui| {
        let (text, color) = match (&tab.conn, tab.status) {
            (ConnState::Connecting, _) => ("Connecting…".to_string(), Color32::from_rgb(200, 160, 40)),
            (ConnState::Failed(_), _) => ("Connection failed.".to_string(), Color32::from_rgb(220, 80, 80)),
            (ConnState::Disconnected, _) if tab.session.is_none() => ("Not connected.".to_string(), Color32::GRAY),
            (ConnState::Disconnected, _) => ("Disconnected.".to_string(), Color32::from_rgb(200, 160, 40)),
            (_, ExecStatus::Running) => ("Executing query…".to_string(), Color32::from_rgb(200, 160, 40)),
            (_, ExecStatus::Succeeded) => ("✔ Query executed successfully.".to_string(), Color32::from_rgb(80, 180, 80)),
            (_, ExecStatus::Errors) => ("⚠ Query completed with errors.".to_string(), Color32::from_rgb(220, 80, 80)),
            (_, ExecStatus::Cancelled) => ("Query was cancelled.".to_string(), Color32::from_rgb(220, 140, 60)),
            (_, ExecStatus::Idle) => ("Connected.".to_string(), Color32::from_rgb(80, 180, 80)),
        };
        ui.colored_label(color, text);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let rows = tab.total_rows();
            ui.label(format!("{rows} row{}", if rows == 1 { "" } else { "s" }));
            ui.separator();
            let elapsed = match tab.started {
                Some(s) => s.elapsed(),
                None => tab.elapsed,
            };
            let secs = elapsed.as_secs();
            ui.monospace(format!("{:02}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60));
            ui.separator();
            ui.label(if tab.current_db.is_empty() { "-" } else { &tab.current_db });
            ui.separator();
            if let Some(f) = &tab.facts {
                ui.label(format!("{} ({})", f.login, f.spid));
                ui.separator();
                ui.label(format!("{} ({})", tab.session.as_ref().map(|s| s.info.server.as_str()).unwrap_or(""), f.product_version))
                    .on_hover_text(&f.version);
            } else {
                ui.label(tab.server_label());
            }
        });
    });
    if tab.status == ExecStatus::Running {
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    }
}

fn unsaved_color(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode { Color32::from_rgb(240, 170, 70) } else { Color32::from_rgb(190, 100, 0) }
}

fn clip_line(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &s[..at]),
        None => s.to_string(),
    }
}

/// "42 lines · ran OK in 00:00:03, 120 rows", for the tab list and tooltips.
fn run_summary(tab: &QueryTab) -> String {
    let lines = tab.text.lines().count();
    let mut s = format!("{lines} line{}", if lines == 1 { "" } else { "s" });
    let secs = tab.elapsed.as_secs();
    let took = format!("{:02}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60);
    let rows = tab.total_rows();
    let rows = format!("{rows} row{}", if rows == 1 { "" } else { "s" });
    match tab.status {
        ExecStatus::Idle => {}
        ExecStatus::Running => s.push_str(" · running…"),
        ExecStatus::Succeeded => s.push_str(&format!(" · ran OK in {took}, {rows}")),
        ExecStatus::Errors => s.push_str(&format!(" · ran with errors in {took}")),
        ExecStatus::Cancelled => s.push_str(" · cancelled"),
    }
    s
}

/// A tab's hover card: its file, connection, save state, last run and the start of its text.
fn tab_details(ui: &mut egui::Ui, tab: &QueryTab) {
    ui.set_max_width(560.0);
    match &tab.path {
        Some(p) => ui.label(RichText::new(p.display().to_string()).strong()),
        None => ui.label(RichText::new(format!("{} (not saved to a file)", tab.title)).strong()),
    };
    ui.label(tab.connection_label());
    if tab.dirty() {
        ui.colored_label(unsaved_color(ui), "* Unsaved changes");
    } else if tab.path.is_some() {
        ui.label(RichText::new("No unsaved changes").weak());
    }
    ui.label(RichText::new(run_summary(tab)).weak());
    const PREVIEW_LINES: usize = 12;
    let mut lines = tab.text.lines().skip_while(|l| l.trim().is_empty());
    let preview: Vec<String> = lines.by_ref().take(PREVIEW_LINES).map(|l| clip_line(l, 100)).collect();
    if preview.is_empty() {
        ui.label(RichText::new("(empty)").weak().italics());
        return;
    }
    ui.separator();
    ui.label(RichText::new(preview.join("\n")).monospace().size(11.0));
    let more = lines.count();
    if more > 0 {
        ui.label(RichText::new(format!("… {more} more line{}", if more == 1 { "" } else { "s" })).weak());
    }
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices().nth(char_idx).map(|(b, _)| b).unwrap_or(s.len())
}
