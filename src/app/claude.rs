//! Claude Code integration in the window: the MCP bridge, the activity log and the menu.

use std::collections::VecDeque;

use eframe::egui;

use super::{ConnState, SqlKraftApp};
use crate::mcp::ActiveQuery;
use crate::mcp::bridge::{Bridge, GuiCall, GuiConnection};
use crate::mcp::headless::connection_name;

const LOG_LINES: usize = 300;

#[derive(Default)]
pub(super) struct Claude {
    bridge: Option<(Bridge, std::sync::mpsc::Receiver<GuiCall>)>,
    clients: usize,
    log: VecDeque<(String, String)>,
    pub(super) show_log: bool,
    error: Option<String>,
    /// Tabs opened through `open_query_tab`: the only ones Claude may add to.
    tabs: std::collections::HashSet<u64>,
}

impl SqlKraftApp {
    /// Starts or stops the bridge to match the setting.
    pub(super) fn sync_claude_bridge(&mut self) {
        let want = self.settings.claude_bridge;
        if want && self.claude.bridge.is_none() {
            match Bridge::start(self.repaint.clone()) {
                Ok(b) => {
                    self.claude.bridge = Some(b);
                    self.claude.error = None;
                }
                Err(e) => self.claude.error = Some(format!("Could not start the Claude Code bridge: {e}")),
            }
        } else if !want && self.claude.bridge.is_some() {
            self.claude.bridge = None;
            self.claude.clients = 0;
        }
    }

    pub(super) fn pump_claude(&mut self) {
        let mut calls = Vec::new();
        if let Some((_, rx)) = &self.claude.bridge {
            while let Ok(c) = rx.try_recv() {
                calls.push(c);
            }
        }
        for call in calls {
            match call {
                GuiCall::Connections(reply) => {
                    let list = self.claude_connections();
                    let _ = reply.send(list);
                }
                GuiCall::ActiveQuery(reply) => {
                    let q = self.active_query();
                    let _ = reply.send(q);
                }
                GuiCall::OpenTab { sql, append_to: Some(id), reply, .. } => {
                    let r = self.append_to_claude_tab(id, &sql);
                    let _ = reply.send(r);
                }
                GuiCall::OpenTab { connection, database, sql, append_to: None, reply } => {
                    let r = self.open_claude_tab(connection, database, sql);
                    let _ = reply.send(r);
                }
                GuiCall::Log { tool, summary } => self.claude_log(&tool, &summary),
                GuiCall::ClientConnected => self.claude.clients += 1,
                GuiCall::ClientDisconnected => self.claude.clients = self.claude.clients.saturating_sub(1),
            }
        }
    }

    /// Opens a tab with Claude's script, remembering it as one Claude may add to.
    fn open_claude_tab(
        &mut self,
        connection: Option<String>,
        database: Option<String>,
        sql: String,
    ) -> anyhow::Result<crate::mcp::OpenedTab> {
        let info = connection
            .as_deref()
            .and_then(|name| self.claude_connections().into_iter().find(|c| c.name == name).map(|c| c.info));
        if let (Some(name), None) = (&connection, &info) {
            anyhow::bail!("No connection named `{name}`");
        }
        let info = match (info, database) {
            (Some(i), Some(db)) => Some(i.with_database(&db)),
            (i, _) => i,
        };
        self.new_query(info, sql);
        self.claude_log("open_query_tab", "opened a script for you to review");
        let tab = &self.tabs[self.active];
        self.claude.tabs.insert(tab.id);
        Ok(crate::mcp::OpenedTab { id: tab.id, lines: line_count(&tab.text) })
    }

    /// Adds `sql` to the end of a tab Claude opened, and shows that tab.
    fn append_to_claude_tab(&mut self, id: u64, sql: &str) -> anyhow::Result<crate::mcp::OpenedTab> {
        let Some(i) = self.tab_index(id) else {
            self.claude.tabs.remove(&id);
            anyhow::bail!("Query tab {id} is not open (the user may have closed it); open a new one");
        };
        if !self.claude.tabs.contains(&id) {
            anyhow::bail!("Query tab {id} wasn't opened by open_query_tab; only those tabs can be added to");
        }
        let tab = &mut self.tabs[i];
        // A tab the user hasn't touched stays "nothing to save", as a freshly opened one is.
        let untouched = !tab.dirty();
        tab.text.push_str(sql);
        if untouched {
            tab.saved_text.clone_from(&tab.text);
        }
        let lines = line_count(&tab.text);
        self.active = i;
        self.claude_log("open_query_tab", &format!("added {} line(s) to tab {id}", line_count(sql)));
        Ok(crate::mcp::OpenedTab { id, lines })
    }

    fn claude_log(&mut self, tool: &str, summary: &str) {
        let line = if summary.is_empty() { tool.to_string() } else { format!("{tool}  {summary}") };
        self.claude.log.push_back((chrono::Local::now().format("%H:%M:%S").to_string(), line));
        while self.claude.log.len() > LOG_LINES {
            self.claude.log.pop_front();
        }
    }

    /// Object Explorer servers first, then query-tab connections not already listed.
    fn claude_connections(&self) -> Vec<GuiConnection> {
        let mut out: Vec<GuiConnection> = Vec::new();
        for s in self.servers.iter().filter(|s| s.state == ConnState::Connected) {
            let name = connection_name(&s.info);
            if !out.iter().any(|c| c.name == name) {
                out.push(GuiConnection { name, info: s.info.clone(), writes_allowed: s.claude_writes });
            }
        }
        for t in &self.tabs {
            let Some(sess) = &t.session else { continue };
            let name = connection_name(&sess.info);
            if !out.iter().any(|c| c.name == name) {
                let mut info = sess.info.clone();
                info.database.clear();
                out.push(GuiConnection { name, info, writes_allowed: false });
            }
        }
        out
    }

    fn active_query(&self) -> Option<ActiveQuery> {
        let tab = self.tabs.get(self.active)?;
        let selection = tab.selection.filter(|(a, b)| a != b).map(|(a, b)| {
            let (a, b) = (a.min(b), a.max(b));
            tab.text.chars().skip(a).take(b - a).collect::<String>()
        });
        Some(ActiveQuery {
            title: tab.title.clone(),
            connection: tab.session.as_ref().map(|s| connection_name(&s.info)),
            database: (!tab.current_db.is_empty()).then(|| tab.current_db.clone()),
            text: tab.text.clone(),
            selection,
        })
    }

    /// The Claude menu in the menu bar, plus a status dot while Claude Code is connected.
    pub(super) fn claude_menu(&mut self, ui: &mut egui::Ui) {
        let label = if self.claude.clients > 0 { "Claude ●" } else { "Claude" };
        ui.menu_button(label, |ui| {
            if ui.checkbox(&mut self.settings.claude_bridge, "Let Claude Code use this window").changed() {
                self.settings.save();
                self.sync_claude_bridge();
            }
            ui.label(match (&self.claude.bridge, self.claude.clients) {
                (None, _) => "Off. `sqlkraft --mcp` connects on its own.".to_string(),
                (Some(_), 0) => "Waiting for Claude Code.".to_string(),
                (Some(_), n) => format!("{n} Claude Code session{} connected.", if n == 1 { "" } else { "s" }),
            });
            if let Some(e) = &self.claude.error {
                ui.colored_label(egui::Color32::from_rgb(220, 80, 80), e);
            }
            ui.separator();
            if ui.button("Copy Claude Code setup command").on_hover_text("Run it once in a terminal").clicked() {
                ui.ctx().copy_text(setup_command());
                self.toast("Copied. Run it in a terminal, then restart Claude Code.");
                ui.close();
            }
            if ui.button("Show activity").clicked() {
                self.claude.show_log = true;
                ui.close();
            }
            ui.label("Writes: right-click a server → Allow Claude to modify data.");
        });
    }

    pub(super) fn claude_log_window(&mut self, ctx: &egui::Context) {
        let mut open = self.claude.show_log;
        egui::Window::new("Claude activity").open(&mut open).default_size([560.0, 320.0]).show(ctx, |ui| {
            if self.claude.log.is_empty() {
                ui.label("Nothing yet. Tool calls from Claude Code appear here.");
            }
            egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                for (at, line) in &self.claude.log {
                    ui.horizontal_wrapped(|ui| {
                        ui.weak(at);
                        ui.monospace(line);
                    });
                }
            });
        });
        self.claude.show_log = open;
    }
}

/// `claude mcp add` for this executable, at user scope so it works in every project.
pub fn setup_command() -> String {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "sqlkraft".into());
    format!("claude mcp add --scope user sqlkraft -- \"{exe}\" --mcp")
}

fn line_count(text: &str) -> usize {
    text.lines().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    #[test]
    fn claude_can_only_add_to_its_own_open_tabs() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = std::env::temp_dir().join(format!("sqlkraft-claude-tabs-{}", uuid::Uuid::new_v4().simple()));
        let settings = Settings { dir: Some(dir.clone()), claude_bridge: false, ..Settings::default() };
        let mut app = SqlKraftApp::with_settings(&egui::Context::default(), rt.handle().clone(), settings);
        app.dialog = None;

        let first = app.open_claude_tab(None, None, "SELECT 1;\n".into()).unwrap();
        assert_eq!(first.lines, 1);
        let added = app.append_to_claude_tab(first.id, "SELECT 2;\nSELECT 3;\n").unwrap();
        assert_eq!(added, crate::mcp::OpenedTab { id: first.id, lines: 3 });
        let tab = &app.tabs[app.tab_index(first.id).unwrap()];
        assert_eq!(tab.text, "SELECT 1;\nSELECT 2;\nSELECT 3;\n");
        assert!(!tab.dirty(), "an untouched tab stays clean");

        // The user's own tab can't be added to; the Claude tab is shown when added to.
        app.new_query(None, "-- mine".into());
        let mine = app.tabs[app.active].id;
        let err = app.append_to_claude_tab(mine, "DROP TABLE x;").unwrap_err().to_string();
        assert!(err.contains("wasn't opened by open_query_tab"), "{err}");
        assert_eq!(app.tabs[app.tab_index(mine).unwrap()].text, "-- mine");
        app.append_to_claude_tab(first.id, "SELECT 4;\n").unwrap();
        assert_eq!(app.tabs[app.active].id, first.id);

        // Edits by the user are kept and still count as unsaved.
        app.tabs[app.active].text.push_str("-- edited\n");
        app.append_to_claude_tab(first.id, "SELECT 5;\n").unwrap();
        assert!(app.tabs[app.active].dirty());
        assert!(app.tabs[app.active].text.ends_with("-- edited\nSELECT 5;\n"));

        // A closed tab can't be added to.
        let i = app.tab_index(first.id).unwrap();
        app.close_tab(i);
        let err = app.append_to_claude_tab(first.id, "SELECT 6;").unwrap_err().to_string();
        assert!(err.contains("is not open"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
