//! Headless UI tests: the real `SqlKraftApp` driven through egui_kittest, with no window or GPU.
//! Widgets are found by their AccessKit label or role, like a screen reader would.
//!
//! Each test uses settings in its own temp directory (never the user's), no Claude Code bridge,
//! and stubbed Open / Save dialogs.

mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui_kittest::kittest::{By, Queryable};
use egui_kittest::{Harness, kittest::NodeT};
use eframe::egui::{self, accesskit::Role};
use sqlkraft::app::{FileDialogs, SqlKraftApp};
use sqlkraft::settings::Settings;

/// A temp directory removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("sqlkraft-ui-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Open / Save dialogs that answer with preset paths and record what was asked.
#[derive(Clone, Default)]
struct StubDialogs {
    open: Arc<Mutex<Option<PathBuf>>>,
    save: Arc<Mutex<Option<PathBuf>>>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl FileDialogs for StubDialogs {
    fn open_sql(&self) -> Option<PathBuf> {
        self.asked.lock().unwrap().push("open_sql".into());
        self.open.lock().unwrap().clone()
    }

    fn save_sql(&self, file_name: &str) -> Option<PathBuf> {
        self.asked.lock().unwrap().push(format!("save_sql {file_name}"));
        self.save.lock().unwrap().clone()
    }

    fn save_csv(&self, file_name: &str) -> Option<PathBuf> {
        self.asked.lock().unwrap().push(format!("save_csv {file_name}"));
        self.save.lock().unwrap().clone()
    }
}

struct Ui {
    harness: Harness<'static, SqlKraftApp>,
    dialogs: StubDialogs,
    dir: TempDir,
    _rt: tokio::runtime::Runtime,
}

impl Ui {
    fn start(settings: Settings) -> Self {
        let dir = TempDir::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let handle = rt.handle().clone();
        let dialogs = StubDialogs::default();
        let stub = dialogs.clone();
        let settings = Settings { dir: Some(dir.0.clone()), claude_bridge: false, ..settings };
        let harness = Harness::builder()
            .with_size(egui::vec2(1400.0, 900.0))
            // Not every input in the app has an accessible name yet (e.g. the editor).
            .with_accessibility_check(false)
            // The test context has only egui's bundled fonts, without emoji (📝, 💾, ...).
            .allow_missing_glyphs()
            .build_eframe(move |cc| {
                let mut app = SqlKraftApp::with_settings(&cc.egui_ctx, handle, settings);
                app.set_file_dialogs(stub);
                app
            });
        Self { harness, dialogs, dir, _rt: rt }
    }

    fn has(&self, label: &str) -> bool {
        self.harness.query_by_label(label).is_some()
    }

    fn click(&mut self, label: &str) {
        self.harness.get_by_label(label).click();
        self.harness.run_ok();
    }

    /// Steps frames (in real time) until `done` holds, for work on background threads.
    fn wait_until(&mut self, what: &str, timeout: Duration, done: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        while !done(self) {
            assert!(start.elapsed() < timeout, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
            self.harness.step();
        }
        self.harness.run_ok();
    }

    fn editor_text(&self) -> String {
        self.harness.get_by_role(Role::MultilineTextInput).value().unwrap_or_default()
    }

    /// Writes `text` to a `.sql` file and opens it through File > Open (the stubbed dialog).
    fn open_file(&mut self, name: &str, text: &str) -> PathBuf {
        let path = self.dir.0.join(name);
        std::fs::write(&path, text).unwrap();
        *self.dialogs.open.lock().unwrap() = Some(path.clone());
        self.click("File");
        self.click(&keys("Open File…\tCtrl+O"));
        path
    }

    /// Picks PostgreSQL as the connect dialog's server type.
    fn choose_postgres(&mut self) {
        self.harness.get(By::new().role(Role::ComboBox).value("SQL Server")).click();
        self.harness.run_ok();
        self.click("PostgreSQL");
    }

    /// Fills in and submits the connect dialog; returns the start of the server node's label.
    fn connect(&mut self, info: &sqlkraft::db::ConnectionInfo) -> String {
        // The fields have no accessible names, so find them by what they hold (the defaults
        // are `localhost` / `sa`) and by role.
        let field = |value: &'static str| By::new().role(Role::TextInput).value(value);
        self.harness.get(field("localhost")).set_text_value_accesskit(&info.server);
        self.harness.run_ok();
        let postgres = info.engine == sqlkraft::engine::Engine::Postgres;
        if postgres {
            self.choose_postgres();
        }
        if info.auth.needs_password() {
            self.harness.get(field(if postgres { "postgres" } else { "sa" })).set_text_value_accesskit(&info.user);
            self.harness.run_ok();
            self.harness.get_by_role(Role::PasswordInput).set_text_value_accesskit(&info.password);
            self.harness.run_ok();
        } else {
            // No SQLKRAFT_TEST_USER: pick the same authentication the fixture used.
            self.harness.get(By::new().role(Role::ComboBox).value("SQL Server Authentication")).click();
            self.harness.run_ok();
            self.click(info.auth.label());
        }
        let encrypt = sqlkraft::db::Encrypt::default();
        if info.encrypt != encrypt {
            self.harness.get(By::new().role(Role::ComboBox).value(encrypt.label(info.engine))).click();
            self.harness.run_ok();
            self.click(info.encrypt.label(info.engine));
        }
        self.harness.get_by_label("Connect").click();
        self.harness.step();

        let connected = format!("{} ({}", info.server, info.engine.label());
        self.wait_until("the server to connect", Duration::from_secs(30), |ui| {
            ui.harness.query_by_label_contains(&connected).is_some()
        });
        assert!(!self.has("Connect to Server"));
        connected
    }
}

/// A node's visible text: AccessKit keeps a `Role::Label`'s text in its value.
fn text_of(n: &egui_kittest::kittest::AccessKitNode<'_>) -> Option<String> {
    if n.role() == Role::Label { n.value() } else { n.label() }
}

/// A label that is `text`, or ends with ` text` (tree nodes carry an icon prefix).
fn tree_label(text: &str) -> By<'_> {
    By::new().predicate(move |n| text_of(n).is_some_and(|l| l == text || l.ends_with(&format!(" {text}"))))
}

#[test]
fn starts_with_no_servers_and_the_connect_dialog() {
    let mut ui = Ui::start(Settings::default());
    assert!(ui.has("Connect to Server"));
    assert!(ui.has("Not connected. Click Connect to add a server."));
    assert!(ui.has(&keys("Press Ctrl+N or click “New Query” to open a query window.")));

    ui.click("Cancel");
    assert!(!ui.has("Connect to Server"));

    // With nothing connected, New Query asks for a connection first (like SSMS).
    ui.click("📝 New Query");
    assert!(ui.has("Connect to Server"));
    ui.click("Cancel");
    assert!(!ui.has("Connect to Server"));
    assert!(ui.has(&keys("Press Ctrl+N or click “New Query” to open a query window.")));
}

#[test]
fn choosing_postgres_adapts_the_connect_dialog() {
    let mut ui = Ui::start(Settings::default());
    assert!(ui.has("Authentication:"));
    let login = |ui: &Ui, v: &'static str| ui.harness.query(By::new().role(Role::TextInput).value(v)).is_some();
    assert!(login(&ui, "sa"));
    ui.choose_postgres();
    assert!(!ui.has("Authentication:"), "PostgreSQL only has user and password");
    assert!(login(&ui, "postgres") && !login(&ui, "sa"), "the usual login follows the server type");

    // Optional means something else than on SQL Server, where it still encrypts the login.
    ui.harness.get(By::new().role(Role::ComboBox).value("Mandatory")).click();
    ui.harness.run_ok();
    assert!(ui.has("Optional (if the server supports it)") && !ui.has("Optional (login only)"));
}

/// PostgreSQL through the window: connect, browse, the menus, Select Top 1000 and a script.
#[test]
fn live_postgres_connect_browse_and_query() {
    let Some(info) = common::pg_config() else {
        eprintln!("skipped: set SQLKRAFT_TEST_PG_SERVER to run PostgreSQL live tests");
        return;
    };
    // A read-only look at the catalog every server has; the live_postgres tests cover more.
    let mut ui = Ui::start(Settings::default());
    let connected = ui.connect(&info);
    ui.expand(&connected, &["Databases", "postgres"]);
    ui.wait_until("the database folders", Duration::from_secs(10), |ui| ui.harness.query(tree_label("Materialized Views")).is_some());
    ui.harness.get(tree_label("postgres")).click_secondary();
    ui.harness.run_ok();
    assert!(ui.has("Copy name") && !ui.has("Tasks"), "no backup, restore or shrink");
    ui.click("New Query");

    ui.wait_until("the query window's database", Duration::from_secs(10), |ui| db_combo(ui).as_deref() == Some("postgres"));
    ui.harness.get_by_role(Role::MultilineTextInput).focus();
    ui.harness.run_ok();
    ui.harness.get_by_role(Role::MultilineTextInput).type_text("SELECT $$it; works$$ AS \"Answer\", 42 AS n; SELECT 'second' AS s;");
    ui.harness.run_ok();
    ui.harness.key_press(egui::Key::F5);
    ui.wait_until("the results", Duration::from_secs(10), |ui| ui.has("it; works") && ui.has("second"));
    assert!(ui.has("Answer") && ui.has("42"));

    // The safety prompt knows PostgreSQL's TRUNCATE, which needs no TABLE.
    ui.harness.get_by_role(Role::MultilineTextInput).focus();
    ui.harness.run_ok();
    ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    ui.harness.get_by_role(Role::MultilineTextInput).type_text("TRUNCATE nothing_here");
    ui.harness.run_ok();
    ui.harness.key_press(egui::Key::F5);
    ui.harness.run_ok();
    assert!(ui.harness.query_by_label_contains("removes every row").is_some());
    ui.click("Cancel");
}

#[test]
fn settings_stay_in_the_given_directory() {
    let mut ui = Ui::start(Settings::default());
    ui.click("Cancel");
    ui.click("View");
    ui.click("Dark theme");
    let saved = std::fs::read_to_string(ui.dir.0.join("settings.json")).expect("settings saved in the temp dir");
    assert!(saved.contains("\"dark_mode\": false"), "{saved}");
}

#[test]
fn open_file_typing_marks_the_tab_dirty() {
    let mut ui = Ui::start(Settings::default());
    ui.click("Cancel");
    ui.open_file("hello.sql", "SELECT 1");
    assert_eq!(ui.dialogs.asked.lock().unwrap().as_slice(), ["open_sql"]);
    assert!(ui.has("hello.sql"), "the tab is named after the file");
    assert_eq!(ui.editor_text(), "SELECT 1");

    let editor = ui.harness.get_by_role(Role::MultilineTextInput);
    editor.focus();
    ui.harness.run_ok();
    ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::End);
    ui.harness.get_by_role(Role::MultilineTextInput).type_text(" + 1");
    ui.harness.run_ok();

    assert_eq!(ui.editor_text(), "SELECT 1 + 1");
    assert!(ui.has("hello.sql*"), "a changed tab is marked with *");
}

#[test]
fn closing_a_dirty_tab_asks_to_save() {
    let mut ui = Ui::start(Settings::default());
    ui.click("Cancel");
    let path = ui.open_file("dirty.sql", "");
    ui.harness.get_by_role(Role::MultilineTextInput).focus();
    ui.harness.run_ok();
    ui.harness.get_by_role(Role::MultilineTextInput).type_text("SELECT 2");
    ui.harness.run_ok();
    assert!(ui.has("dirty.sql*"));

    // Cancel keeps the tab and its text.
    ui.click("×");
    assert!(ui.has("Save changes to dirty.sql?"));
    ui.click("Cancel");
    assert!(!ui.has("Save changes to dirty.sql?"));
    assert!(ui.has("dirty.sql*"));

    // Save writes the file (it already has a path, so no dialog) and closes the tab.
    ui.click("×");
    ui.click("Save");
    assert!(!ui.has("Save changes to dirty.sql?"));
    assert!(ui.harness.query_by_role(Role::MultilineTextInput).is_none(), "tab closed");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "SELECT 2");
    assert_eq!(ui.dialogs.asked.lock().unwrap().as_slice(), ["open_sql"]);
}

#[test]
fn dont_save_closes_without_writing_and_save_as_uses_the_dialog() {
    let mut ui = Ui::start(Settings::default());
    ui.click("Cancel");
    let path = ui.open_file("keep.sql", "SELECT 3");
    ui.harness.get_by_role(Role::MultilineTextInput).focus();
    ui.harness.run_ok();
    ui.harness.get_by_role(Role::MultilineTextInput).type_text("-- ");
    ui.harness.run_ok();

    // Save As asks the (stubbed) dialog for a new path.
    let copy = ui.dir.0.join("copy.sql");
    *ui.dialogs.save.lock().unwrap() = Some(copy.clone());
    ui.click("File");
    ui.click("Save As…");
    assert!(ui.has("copy.sql"), "the tab is renamed to the saved file");
    let saved = std::fs::read_to_string(&copy).unwrap();
    assert!(saved.contains("SELECT 3") && saved.len() > "SELECT 3".len(), "{saved:?}");
    assert_eq!(ui.dialogs.asked.lock().unwrap().last().unwrap(), "save_sql keep.sql");

    ui.harness.get_by_role(Role::MultilineTextInput).focus();
    ui.harness.run_ok();
    ui.harness.get_by_role(Role::MultilineTextInput).type_text("x");
    ui.harness.run_ok();
    ui.click("×");
    ui.click("Don't Save");
    assert!(ui.harness.query_by_role(Role::MultilineTextInput).is_none(), "tab closed");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), saved, "Don't Save leaves the file alone");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "SELECT 3");
}

/// Connects through the dialog, opens a query, then expands the fixture database down to a
/// stored procedure and scripts it with its context menu.
#[test]
fn live_connect_and_script_procedure_as_create() {
    let info = live_or_skip!();
    let fixture = common::Fixture::new(info.clone());
    let mut ui = Ui::start(Settings::default());
    let connected = ui.connect(&info);

    // New Query now reuses the connection.
    ui.click("📝 New Query");
    assert!(ui.harness.query_by_label_contains("SQLQuery1.sql").is_some());

    // Expand Server > Databases > <fixture db> > Programmability > Stored Procedures.
    let server_label = text_of(&ui.harness.get_by_label_contains(&connected).accesskit_node()).unwrap();
    for step in [server_label.as_str(), "Databases", fixture.db.as_str(), "Programmability", "Stored Procedures"] {
        let what = format!("tree node {step}");
        ui.wait_until(&what, Duration::from_secs(30), |ui| ui.harness.query(tree_label(step)).is_some());
        let node = ui.harness.get(tree_label(step));
        node.scroll_to_me();
        ui.harness.run_ok();
        ui.harness.get(tree_label(step)).click();
        ui.harness.run_ok();
    }

    ui.wait_until("dbo.GetCustomer", Duration::from_secs(30), |ui| ui.harness.query(tree_label("dbo.GetCustomer")).is_some());
    ui.harness.get(tree_label("dbo.GetCustomer")).scroll_to_me();
    ui.harness.run_ok();
    ui.harness.get(tree_label("dbo.GetCustomer")).click_secondary();
    ui.harness.run_ok();
    ui.click("Script as CREATE");

    ui.wait_until("the script tab", Duration::from_secs(30), |ui| {
        ui.harness.query_by_label_contains("CREATE PROCEDURE GetCustomer").is_some() && ui.editor_text().contains("CREATE")
    });
    let text = ui.editor_text();
    // `CREATE OR ALTER PROCEDURE` on SQL Server 2016 SP1+, `CREATE PROCEDURE` before.
    assert!(text.contains("CREATE") && text.contains("PROCEDURE dbo.GetCustomer"), "{text}");
    assert!(text.contains(&format!("USE [{}]", fixture.db)), "{text}");
}

/// With a database highlighted in the Object Explorer, Ctrl+N (and New Query) opens the query in
/// that database; a node outside any database gives the server's default.
#[test]
fn live_new_query_uses_the_highlighted_database() {
    let info = live_or_skip!();
    let fixture = common::Fixture::new(info.clone());
    let mut ui = Ui::start(Settings::default());
    let connected = ui.connect(&info);

    let server_label = text_of(&ui.harness.get_by_label_contains(&connected).accesskit_node()).unwrap();
    for step in [server_label.as_str(), "Databases", fixture.db.as_str()] {
        let what = format!("tree node {step}");
        ui.wait_until(&what, Duration::from_secs(30), |ui| ui.harness.query(tree_label(step)).is_some());
        ui.harness.get(tree_label(step)).scroll_to_me();
        ui.harness.run_ok();
        ui.harness.get(tree_label(step)).click();
        ui.harness.run_ok();
    }

    // The fixture database is highlighted: Ctrl+N opens a query there.
    ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::N);
    ui.harness.run_ok();
    assert!(ui.harness.query_by_label_contains("SQLQuery1.sql").is_some());
    ui.wait_until("SQLQuery1 to use the fixture database", Duration::from_secs(30), |ui| {
        db_combo(ui).as_deref() == Some(fixture.db.as_str())
    });

    // The server node is in no database, so the toolbar's New Query uses the login's default
    // database rather than the active tab's.
    ui.harness.get(tree_label(&server_label)).click();
    ui.harness.run_ok();
    ui.click("📝 New Query");
    assert!(ui.harness.query_by_label_contains("SQLQuery2.sql").is_some());
    ui.wait_until("SQLQuery2 to connect", Duration::from_secs(30), |ui| {
        db_combo(ui).is_some_and(|d| d != "<database>")
    });
    assert_ne!(db_combo(&ui).as_deref(), Some(fixture.db.as_str()));
}

/// The active tab's database picker text.
fn db_combo(ui: &Ui) -> Option<String> {
    let combo = ui.harness.query(By::new().role(Role::ComboBox))?;
    let node = combo.accesskit_node();
    node.value().or_else(|| node.label())
}

/// The results pane keeps its height while it has little to show (e.g. the moment a query
/// starts and the old results are cleared). It used to shrink to its content and stay small.
#[test]
fn results_pane_keeps_its_height_when_empty() {
    let mut ui = Ui::start(Settings::default());
    ui.click("Cancel");
    ui.open_file("q.sql", "SELECT 1");
    // Show the (empty) results pane, let a few frames settle, then hide and show it again.
    for _ in 0..2 {
        ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::R);
        for _ in 0..5 {
            ui.harness.step();
        }
    }
    ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::R);
    for _ in 0..5 {
        ui.harness.step();
    }
    let top = ui.harness.get_by_label_contains("Results (").rect().min.y;
    // The window is 900 px high; the pane starts at roughly 45% of the editor area, not a sliver.
    assert!(top < 650.0, "results pane collapsed: its top edge is at y = {top}");
}

/// A result set wider than the window can be scrolled sideways to its last column.
#[test]
fn live_wide_results_scroll_horizontally() {
    let info = live_or_skip!();
    let mut ui = Ui::start(Settings::default());
    ui.connect(&info);
    ui.click("📝 New Query");
    let cols: Vec<String> = (1..=40).map(|i| format!("{i} AS [a_fairly_long_column_name_{i:02}]")).collect();
    ui.harness.get_by_role(Role::MultilineTextInput).set_text_value_accesskit(&format!("SELECT {}", cols.join(", ")));
    ui.harness.run_ok();
    ui.harness.key_press(egui::Key::F5);
    ui.wait_until("the result grid", Duration::from_secs(30), |ui| ui.harness.query_by_label("a_fairly_long_column_name_01").is_some());

    let last = "a_fairly_long_column_name_40";
    let x = |ui: &Ui| ui.harness.query_by_label(last).map(|n| n.rect().max.x);
    assert!(x(&ui).is_none_or(|x| x > 1400.0), "the last column should start off-screen");
    if let Some(n) = ui.harness.query_by_label(last) {
        n.scroll_to_me();
    }
    for _ in 0..5 {
        ui.harness.step();
    }
    let x = x(&ui).expect("the last column header is laid out");
    assert!(x <= 1400.0, "could not scroll to the last column: its right edge is at x = {x}");
}

/// A wide result set's vertical scroll bar stays beside the visible part of the grid, where it
/// can be dragged. It used to sit at the far right of the whole table, off screen.
#[test]
fn live_wide_results_scroll_vertically_from_an_on_screen_bar() {
    let info = live_or_skip!();
    let mut ui = Ui::start(Settings::default());
    ui.connect(&info);
    ui.click("📝 New Query");
    // Text values, so the only numbers in the grid are its row numbers.
    let cols: Vec<String> = (1..=40).map(|i| format!("'v{i}' AS [a_fairly_long_column_name_{i:02}]")).collect();
    let sql = format!("SELECT TOP 500 {} FROM sys.all_objects", cols.join(", "));
    ui.harness.get_by_role(Role::MultilineTextInput).set_text_value_accesskit(&sql);
    ui.harness.run_ok();
    ui.harness.key_press(egui::Key::F5);
    ui.wait_until("the result grid", Duration::from_secs(30), |ui| ui.harness.query_by_label("a_fairly_long_column_name_01").is_some());
    for _ in 0..5 {
        ui.harness.step();
    }
    let row = |ui: &Ui, n: &str| ui.harness.query(By::new().predicate(|node| text_of(node).as_deref() == Some(n))).map(|r| r.rect());
    assert!(row(&ui, "1").is_some(), "the first row is shown");
    assert!(row(&ui, "500").is_none(), "the last row starts off-screen");

    let bar = ui.harness.get_by_label("Rows scroll bar").rect();
    assert!(bar.max.x <= 1400.0, "the scroll bar is off screen: {bar:?}");
    assert!(bar.y_range().contains(row(&ui, "1").unwrap().center().y), "the bar spans the rows: {bar:?}");

    // Drag the bar from its top to the bottom of the window.
    let x = bar.center().x;
    let from = egui::pos2(x, bar.top() + 2.0);
    ui.harness.hover_at(from);
    ui.harness.event(egui::Event::PointerButton { pos: from, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() });
    ui.harness.step();
    for i in 1..=10 {
        ui.harness.hover_at(egui::pos2(x, from.y + 50.0 * i as f32));
        ui.harness.step();
    }
    let to = egui::pos2(x, 900.0);
    ui.harness.event(egui::Event::PointerButton { pos: to, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() });
    for _ in 0..5 {
        ui.harness.step();
    }
    assert!(row(&ui, "500").is_some(), "dragging the bar scrolls to the last row");
}

/// F5 on a DELETE without WHERE asks first: Cancel runs nothing, Execute Anyway runs it.
#[test]
fn live_delete_without_where_asks_before_running() {
    let info = live_or_skip!();
    let mut ui = Ui::start(Settings::default());
    ui.connect(&info);
    ui.click("📝 New Query");
    // The table doesn't exist, so the server's error is the proof that the DELETE was sent.
    // (A run with errors shows the Messages tab, not the grid.)
    let sql = "SELECT 1\nDELETE FROM dbo.NoSuchTable";
    ui.harness.get_by_role(Role::MultilineTextInput).set_text_value_accesskit(sql);
    ui.harness.run_ok();
    let server_error = |ui: &Ui| {
        ui.harness
            .query(By::new().predicate(|n| text_of(n).is_some_and(|t| t.contains("Invalid object name"))))
            .is_some()
    };

    ui.harness.key_press(egui::Key::F5);
    ui.harness.run_ok();
    assert!(ui.has("⚠ Change every row?"));
    assert!(ui.has("Line 2: DELETE dbo.NoSuchTable has no WHERE clause"));
    ui.click("Cancel");
    assert!(!ui.has("⚠ Change every row?"));
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(50));
        ui.harness.step();
    }
    assert!(!server_error(&ui), "Cancel must not run the query");

    ui.harness.key_press(egui::Key::F5);
    ui.harness.run_ok();
    ui.click("Execute Anyway");
    ui.wait_until("the server's error for the DELETE", Duration::from_secs(30), server_error);
}

/// Highlighting part of a commented-out line runs just the highlight, from F5 and from the
/// toolbar's Execute button. The UPDATE has no WHERE, so the confirm prompt, which names the
/// statement and its line, shows what would run without sending anything.
#[test]
fn live_execute_runs_only_the_highlighted_text() {
    let info = live_or_skip!();
    let mut ui = Ui::start(Settings::default());
    ui.connect(&info);
    ui.click("📝 New Query");
    let update = "UPDATE dbo.NoSuchTable SET a = 1";
    let sql = format!("SELECT 1\n-- {update}");
    ui.harness.get_by_role(Role::MultilineTextInput).set_text_value_accesskit(&sql);
    ui.harness.run_ok();
    // Shift+Left from the end highlights the UPDATE but not the `-- ` before it.
    let select_update = |ui: &mut Ui| {
        ui.harness.get_by_role(Role::MultilineTextInput).focus();
        ui.harness.run_ok();
        ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::End);
        for _ in 0..update.len() {
            ui.harness.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowLeft);
        }
        ui.harness.run_ok();
    };

    select_update(&mut ui);
    ui.harness.key_press(egui::Key::F5);
    ui.harness.run_ok();
    assert!(ui.has("⚠ Change every row?"), "F5 runs the highlighted UPDATE");
    assert!(ui.has("Line 2: UPDATE dbo.NoSuchTable has no WHERE clause"));
    ui.click("Cancel");

    // A real click: the press and the release come in different frames.
    select_update(&mut ui);
    let at = ui.harness.get_by_label("▶ Execute").rect().center();
    ui.harness.event(egui::Event::PointerMoved(at));
    ui.harness.run_ok();
    for pressed in [true, false] {
        let button = egui::PointerButton::Primary;
        ui.harness.event(egui::Event::PointerButton { pos: at, button, pressed, modifiers: egui::Modifiers::NONE });
        ui.harness.run_ok();
    }
    assert!(ui.has("⚠ Change every row?"), "the Execute button runs the highlighted UPDATE");
    assert!(ui.has("Line 2: UPDATE dbo.NoSuchTable has no WHERE clause"));
    ui.click("Cancel");

    // Opening the menu takes the focus from the editor, which drops its highlight.
    select_update(&mut ui);
    ui.click("Query");
    ui.click(&keys("Execute\tF5"));
    assert!(ui.has("⚠ Change every row?"), "Query > Execute runs the highlighted UPDATE");
    assert!(ui.has("Line 2: UPDATE dbo.NoSuchTable has no WHERE clause"));
    ui.click("Cancel");
}

/// Columns size themselves to their data (within limits), and a new run in the same tab
/// re-sizes them instead of keeping the previous result set's widths.
#[test]
fn live_columns_auto_size_to_data() {
    let info = live_or_skip!();
    let mut ui = Ui::start(Settings::default());
    ui.connect(&info);
    ui.click("📝 New Query");

    // `marker` is text that only the new result set contains.
    let run = |ui: &mut Ui, sql: &str, marker: &str| {
        ui.harness.get_by_role(Role::MultilineTextInput).set_text_value_accesskit(sql);
        ui.harness.run_ok();
        ui.harness.key_press(egui::Key::F5);
        ui.wait_until("the result grid", Duration::from_secs(30), |ui| {
            ui.harness.query(By::new().predicate(|n| text_of(n).is_some_and(|t| t.contains(marker)))).is_some()
        });
        for _ in 0..5 {
            ui.harness.step();
        }
    };
    // Column widths from the left edges of consecutive header labels.
    let widths = |ui: &Ui, names: &[&str]| -> Vec<f32> {
        let xs: Vec<f32> = names.iter().map(|n| ui.harness.get_by_label(n).rect().min.x).collect();
        xs.windows(2).map(|w| w[1] - w[0]).collect()
    };

    run(
        &mut ui,
        "SELECT 7 AS n1, 'abcdefghijklmnopqrstuvwxyz0123' AS t30, REPLICATE('x', 2000) AS huge, 1 AS z",
        "abcdefghijklmnopqrstuvwxyz0123",
    );
    let w = widths(&ui, &["n1", "t30", "huge", "z"]);
    assert!(w[0] < 90.0, "a one-digit column stays narrow: {w:?}");
    assert!((150.0..330.0).contains(&w[1]), "30 characters fit, without lots of slack: {w:?}");
    assert!((380.0..440.0).contains(&w[2]), "very long text is capped at the maximum: {w:?}");

    // Same tab, new data: the first column is now wide, and must grow.
    run(&mut ui, "SELECT REPLICATE('y', 45) AS n1, 7 AS t30, 1 AS huge, 1 AS z", "yyyyyyyyyy");
    let w = widths(&ui, &["n1", "t30", "huge", "z"]);
    assert!(w[0] > 250.0, "the first column re-sized for the new data: {w:?}");
    assert!(w[2] < 90.0, "the capped column shrank back for one-digit data: {w:?}");
}

/// Keywords are offered without a connection; Enter accepts, but on a word already typed out
/// it is a new line; with the auto-popup turned off only Ctrl+Space shows the list.
#[test]
fn completion_offers_keywords_and_can_be_turned_off() {
    let mut ui = Ui::start(Settings::default());
    ui.click("Cancel");
    ui.open_file("kw.sql", "");
    ui.harness.get_by_role(Role::MultilineTextInput).focus();
    ui.harness.run_ok();
    ui.harness.get_by_role(Role::MultilineTextInput).type_text("Sel");
    ui.harness.run_ok();
    assert!(ui.harness.query(suggestion("SELECT keyword")).is_some(), "typing two letters opens the list");
    ui.harness.key_press(egui::Key::Enter);
    ui.harness.run_ok();
    assert_eq!(ui.editor_text(), "SELECT");

    ui.harness.get_by_role(Role::MultilineTextInput).type_text(" 1 GO");
    ui.harness.run_ok();
    assert!(ui.harness.query(suggestion("GO keyword")).is_some());
    ui.harness.key_press(egui::Key::Enter);
    ui.harness.run_ok();
    assert_eq!(ui.editor_text(), "SELECT 1 GO\n", "Enter after a complete word is a new line");
    assert!(ui.harness.query(By::new().role(Role::ListBoxOption)).is_none());

    ui.click("View");
    ui.click("Show completion list while typing");
    let saved = std::fs::read_to_string(ui.dir.0.join("settings.json")).unwrap();
    assert!(saved.contains("\"completion_auto_popup\": false"), "{saved}");
    ui.harness.key_press(egui::Key::Escape);
    ui.harness.run_ok();
    ui.harness.get_by_role(Role::MultilineTextInput).focus();
    ui.harness.run_ok();
    ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::End);
    ui.harness.get_by_role(Role::MultilineTextInput).type_text("PRIN");
    ui.harness.run_ok();
    assert!(ui.harness.query(By::new().role(Role::ListBoxOption)).is_none(), "no list while typing");
    ui.harness.key_press_modifiers(egui::Modifiers::CTRL, egui::Key::Space);
    ui.harness.run_ok();
    assert!(ui.harness.query(suggestion("PRINT keyword")).is_some(), "Ctrl+Space still shows it");
    ui.harness.key_press(egui::Key::Tab);
    ui.harness.run_ok();
    assert_eq!(ui.editor_text(), "SELECT 1 GO\nPRINT");
}

/// A completion list row whose accessible label (`name kind detail`) starts with `start`.
fn suggestion(start: &str) -> By<'_> {
    By::new().role(Role::ListBoxOption).predicate(move |n| n.label().is_some_and(|l| l.starts_with(start)))
}

/// Completion in a query on the fixture database: `dbo.Cu` offers Customers (and, after it,
/// ActiveCustomers) and Tab accepts Customers; `c.` after `FROM dbo.Customers c` offers its
/// columns (Esc closes the list, Ctrl+Space brings it back, Enter accepts); stored procedures
/// are offered after EXEC.
#[test]
fn live_completion_offers_tables_and_alias_columns() {
    let info = live_or_skip!();
    let fixture = common::Fixture::new(info.clone());
    let mut ui = Ui::start(Settings::default());
    let connected = ui.connect(&info);

    // Server > Databases > (fixture db) > New Query.
    let server_label = text_of(&ui.harness.get_by_label_contains(&connected).accesskit_node()).unwrap();
    for step in [server_label.as_str(), "Databases"] {
        let what = format!("tree node {step}");
        ui.wait_until(&what, Duration::from_secs(30), |ui| ui.harness.query(tree_label(step)).is_some());
        ui.harness.get(tree_label(step)).scroll_to_me();
        ui.harness.run_ok();
        ui.harness.get(tree_label(step)).click();
        ui.harness.run_ok();
    }
    let db = fixture.db.as_str();
    ui.wait_until("the fixture database node", Duration::from_secs(30), |ui| ui.harness.query(tree_label(db)).is_some());
    ui.harness.get(tree_label(db)).scroll_to_me();
    ui.harness.run_ok();
    ui.harness.get(tree_label(db)).click_secondary();
    ui.harness.run_ok();
    ui.click("New Query");
    ui.wait_until("the query tab to connect", Duration::from_secs(30), |ui| db_combo(ui).as_deref() == Some(&*db));

    ui.harness.get_by_role(Role::MultilineTextInput).focus();
    ui.harness.run_ok();
    ui.harness.get_by_role(Role::MultilineTextInput).type_text("SELECT * FROM dbo.Cu");
    ui.harness.run_ok();
    ui.wait_until("Customers to be offered", Duration::from_secs(30), |ui| ui.harness.query(suggestion("Customers table dbo")).is_some());
    assert!(ui.harness.query(suggestion("ActiveCustomers")).is_some(), "names containing Cu are offered too, after the prefix matches");
    ui.harness.key_press(egui::Key::Tab);
    ui.harness.run_ok();
    assert_eq!(ui.editor_text(), "SELECT * FROM dbo.Customers");
    assert!(ui.harness.query(By::new().role(Role::ListBoxOption)).is_none(), "accepting closes the list");

    // Replace the text, put the caret after `SELECT ` and type `c.`.
    ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    ui.harness.get_by_role(Role::MultilineTextInput).type_text("SELECT  FROM dbo.Customers c");
    ui.harness.run_ok();
    ui.harness.key_press(egui::Key::Home);
    for _ in 0.."SELECT ".len() {
        ui.harness.key_press(egui::Key::ArrowRight);
    }
    ui.harness.run_ok();
    ui.harness.get_by_role(Role::MultilineTextInput).type_text("c.");
    ui.harness.run_ok();
    ui.wait_until("the columns of c", Duration::from_secs(30), |ui| ui.harness.query(suggestion("Balance column")).is_some());
    for col in ["Id column int", "Name column nvarchar(100)", "Email column", "CreatedAt column", "Notes column", "Shout column"] {
        assert!(ui.harness.query(suggestion(col)).is_some(), "{col} offered");
    }

    ui.harness.key_press(egui::Key::Escape);
    ui.harness.run_ok();
    assert!(ui.harness.query(By::new().role(Role::ListBoxOption)).is_none(), "Esc closes the list");
    ui.harness.key_press_modifiers(egui::Modifiers::CTRL, egui::Key::Space);
    ui.harness.run_ok();
    assert!(ui.harness.query(suggestion("Balance column")).is_some(), "Ctrl+Space reopens it");
    ui.harness.key_press(egui::Key::Enter);
    ui.harness.run_ok();
    assert_eq!(ui.editor_text(), "SELECT c.Balance FROM dbo.Customers c");

    // Stored procedures after EXEC: by part of the name, and schema-qualified as typed.
    for (typed, expected) in [("EXEC stomer", "EXEC GetCustomer"), ("EXEC dbo.GetCu", "EXEC dbo.GetCustomer")] {
        ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        ui.harness.get_by_role(Role::MultilineTextInput).type_text(typed);
        ui.harness.run_ok();
        let what = format!("GetCustomer to be offered for {typed}");
        ui.wait_until(&what, Duration::from_secs(30), |ui| ui.harness.query(suggestion("GetCustomer procedure")).is_some());
        ui.harness.key_press(egui::Key::Tab);
        ui.harness.run_ok();
        assert_eq!(ui.editor_text(), expected);
    }

    // Its parameters: the list opens on the `@`, and Tab inserts `@Id = `.
    ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    ui.harness.get_by_role(Role::MultilineTextInput).type_text("EXEC dbo.GetCustomer @");
    ui.harness.run_ok();
    ui.wait_until("@Id to be offered", Duration::from_secs(30), |ui| ui.harness.query(suggestion("@Id parameter int")).is_some());
    ui.harness.key_press(egui::Key::Tab);
    ui.harness.run_ok();
    assert_eq!(ui.editor_text(), "EXEC dbo.GetCustomer @Id = ");
    assert!(ui.harness.query(By::new().role(Role::ListBoxOption)).is_none(), "nothing more to offer for the value");
}

/// Experimental value suggestions on `dbo.Places` (see `common::PLACES`): off by default, so
/// `WHERE c.City = 'ma` offers nothing; turned on in the View menu, it offers the matching
/// values, prefix matches first and then by count, and Tab inserts the quoted value.
fn editor() -> By<'static> {
    By::new().role(Role::MultilineTextInput)
}

/// A fixture with `dbo.Places`, and the app with `settings` connected to it with a query tab
/// on it whose catalog has loaded.
fn places_query(info: &sqlkraft::db::ConnectionInfo, settings: Settings) -> (common::Fixture, Ui) {
    let fixture = common::Fixture::new(info.clone());
    fixture.seed(&fixture.db, common::PLACES);
    let mut ui = Ui::start(settings);
    let connected = ui.connect(info);
    let db = fixture.db.clone();
    ui.expand(&connected, &["Databases"]);
    ui.node_menu(&db, "New Query");
    ui.wait_until("the query tab to connect", Duration::from_secs(30), |ui| db_combo(ui).as_deref() == Some(&*db));
    ui.harness.get(editor()).focus();
    ui.harness.run_ok();
    // Columns are offered once the catalog has loaded.
    ui.harness.get(editor()).type_text("SELECT * FROM dbo.Places c WHERE c.Ci");
    ui.harness.run_ok();
    ui.wait_until("the columns of c", Duration::from_secs(30), |ui| ui.harness.query(suggestion("City column")).is_some());
    (fixture, ui)
}

impl Ui {
    /// Replaces the editor's text by typing `text`.
    fn retype(&mut self, text: &str) {
        self.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        self.harness.get(editor()).type_text(text);
        self.harness.run_ok();
    }

    /// Steps frames in real time for `ms` (longer than the value lookup's typing pause).
    fn idle(&mut self, ms: u64) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(ms) {
            std::thread::sleep(Duration::from_millis(50));
            self.harness.step();
        }
    }

    fn offered(&self) -> Vec<String> {
        self.harness.query_all(By::new().role(Role::ListBoxOption)).filter_map(|n| n.accesskit_node().label()).collect()
    }
}

#[test]
fn live_value_suggestions_offer_common_values_when_turned_on() {
    let info = live_or_skip!();
    let (_fixture, mut ui) = places_query(&info, Settings::default());
    let query = "SELECT * FROM dbo.Places c WHERE c.City = 'ma";
    ui.retype(query);
    ui.idle(1500);
    assert!(ui.harness.query(By::new().role(Role::ListBoxOption)).is_none(), "off by default: no values");

    ui.click("View");
    ui.click("Suggest column values (experimental)");
    let saved = std::fs::read_to_string(ui.dir.0.join("settings.json")).unwrap();
    assert!(saved.contains("\"value_suggestions\": true"), "{saved}");
    ui.harness.key_press(egui::Key::Escape);
    ui.harness.run_ok();
    ui.harness.get(editor()).focus();
    ui.harness.run_ok();
    ui.retype(query);
    ui.wait_until("values of City", Duration::from_secs(30), |ui| ui.harness.query(suggestion("Madison value 5")).is_some());
    assert_eq!(
        ui.offered(),
        ["Madison value 5", "Marshfield value 3", "Mauston value 2", "Mayville value 2", "Manitowoc value 1", "Wautoma value 4"],
    );
    ui.harness.key_press(egui::Key::Tab);
    ui.harness.run_ok();
    assert_eq!(ui.editor_text(), "SELECT * FROM dbo.Places c WHERE c.City = N'Madison'");
    assert!(ui.harness.query(By::new().role(Role::ListBoxOption)).is_none(), "accepting closes the list");

    // A narrower search is answered from the cache, and a varchar column gets '...'.
    ui.retype("SELECT * FROM dbo.Places c WHERE c.City = 'mad");
    assert_eq!(ui.offered(), ["Madison value 5"], "at once, from the cache (no typing pause)");
    ui.retype("SELECT * FROM dbo.Places c WHERE c.Code IN ('x', 'W");
    ui.wait_until("values of Code", Duration::from_secs(30), |ui| ui.harness.query(suggestion("wi value 27")).is_some());
    ui.harness.key_press(egui::Key::Enter);
    ui.harness.run_ok();
    assert_eq!(ui.editor_text(), "SELECT * FROM dbo.Places c WHERE c.Code IN ('x', 'wi'");
}

/// A table above the size threshold gets values only on Ctrl+Space; with the scan capped
/// below the table's size the counts are marked approximate.
#[test]
fn live_value_suggestions_on_large_tables_need_ctrl_space() {
    let info = live_or_skip!();
    let settings = Settings { value_suggestions: true, value_auto_max_table_rows: 20, value_scan_rows: 10, ..Default::default() };
    let (_fixture, mut ui) = places_query(&info, settings);
    ui.retype("SELECT * FROM dbo.Places c WHERE c.City = '");
    ui.idle(1500);
    assert!(ui.offered().is_empty(), "27 rows is above the threshold: {:?}", ui.offered());
    ui.harness.key_press_modifiers(egui::Modifiers::CTRL, egui::Key::Space);
    ui.harness.run_ok();
    ui.wait_until("values after Ctrl+Space", Duration::from_secs(30), |ui| !ui.offered().is_empty());
    let offered = ui.offered();
    assert!(offered.iter().all(|l| l.contains(" value ~")), "{offered:?}");
    let total: u64 = offered.iter().map(|l| l.rsplit('~').next().unwrap().parse::<u64>().unwrap()).sum();
    assert_eq!(total, 10, "only 10 rows were read: {offered:?}");
}

impl Ui {
    /// Expands each tree node in `path` (waiting for it to load), starting at the server.
    fn expand(&mut self, connected: &str, path: &[&str]) {
        let server_label = text_of(&self.harness.get_by_label_contains(connected).accesskit_node()).unwrap();
        for step in std::iter::once(server_label.as_str()).chain(path.iter().copied()) {
            let what = format!("tree node {step}");
            self.wait_until(&what, Duration::from_secs(30), |ui| ui.harness.query(tree_label(step)).is_some());
            self.harness.get(tree_label(step)).scroll_to_me();
            self.harness.run_ok();
            self.harness.get(tree_label(step)).click();
            self.harness.run_ok();
        }
    }

    /// Opens a tree node's context menu and picks `item`.
    fn node_menu(&mut self, node: &str, item: &str) {
        let what = format!("tree node {node}");
        self.wait_until(&what, Duration::from_secs(30), |ui| ui.harness.query(tree_label(node)).is_some());
        self.harness.get(tree_label(node)).scroll_to_me();
        self.harness.run_ok();
        self.harness.get(tree_label(node)).click_secondary();
        self.harness.run_ok();
        self.click(item);
    }

    fn set_field(&mut self, label: &str, value: &str) {
        self.harness.get_by_label(label).set_text_value_accesskit(value);
        self.harness.run_ok();
    }

    /// Visible text containing `part` (labels keep their text in the value).
    fn shows(&self, part: &str) -> bool {
        self.harness.query(By::new().predicate(|n| text_of(n).is_some_and(|t| t.contains(part)))).is_some()
    }
}

/// Tables → New Table…: two columns, one of them the key, become a CREATE TABLE script in a
/// new query tab on the right database.
#[test]
fn live_new_table_scripts_create_table() {
    let info = live_or_skip!();
    let fixture = common::Fixture::new(info.clone());
    let db = fixture.db.as_str();
    let mut ui = Ui::start(Settings::default());
    let connected = ui.connect(&info);
    ui.expand(&connected, &["Databases", db]);
    ui.node_menu("Tables", "New Table…");
    assert!(ui.has(&format!("New Table - {db}")), "the designer window opens");

    ui.set_field("Table name", "Widgets");
    ui.set_field("Column name 1", "Id");
    assert_eq!(ui.harness.get_by_label("Column name 1").value().as_deref(), Some("Id"));
    ui.set_field("Data type 1", "int");
    assert_eq!(ui.harness.get_by_label("Column name 1").value().as_deref(), Some("Id"));
    ui.click("Primary key 1");
    ui.click("Add Column");
    assert_eq!(ui.harness.get_by_label("Column name 2").value().as_deref(), Some("Column2"));
    ui.set_field("Column name 2", "Label");
    ui.set_field("Length 2", "80");

    // Drag handles: add a third column, drag it above the first, then remove it with its
    // X button. Each step is checked through the column names' order.
    ui.click("Add Column");
    ui.set_field("Column name 3", "Moved");
    let names = |ui: &Ui| -> Vec<String> {
        (1..=3).filter_map(|n| ui.harness.query_by_label(&format!("Column name {n}")).and_then(|f| f.value())).collect()
    };
    let grip = ui.harness.get_by_label("Drag to move column 3").rect().center();
    let top = ui.harness.get_by_label("Drag to move column 1").rect();
    ui.harness.hover_at(grip);
    ui.harness.step();
    ui.harness.drag_at(grip);
    ui.harness.step();
    for k in 1..=6 {
        let y = grip.y + (top.top() + 2.0 - grip.y) * k as f32 / 6.0;
        ui.harness.hover_at(egui::pos2(grip.x, y));
        ui.harness.step();
    }
    ui.harness.drop_at(egui::pos2(grip.x, top.top() + 2.0));
    ui.harness.run_ok();
    assert_eq!(names(&ui), ["Moved", "Id", "Label"], "dragging the third column above the first");
    ui.click("Remove column 1");
    assert_eq!(names(&ui), ["Id", "Label"], "the X removes the column");
    ui.click("Generate Script");

    ui.wait_until("the script tab", Duration::from_secs(30), |ui| ui.editor_text().contains("CREATE TABLE"));
    assert!(!ui.has(&format!("New Table - {db}")), "the designer closes");
    let text = ui.editor_text();
    assert!(text.starts_with(&format!("USE [{db}];\nGO\n")), "{text}");
    assert!(text.contains("CREATE TABLE [dbo].[Widgets]"), "{text}");
    assert!(text.contains("    [Id] int NOT NULL,\n"), "primary key columns don't allow nulls: {text}");
    assert!(text.contains("    [Label] nvarchar(80) NULL,\n"), "{text}");
    assert!(text.contains("CONSTRAINT [PK_Widgets] PRIMARY KEY CLUSTERED ([Id] ASC)"), "{text}");
    ui.wait_until("the tab to connect to the database", Duration::from_secs(30), |ui| db_combo(ui).as_deref() == Some(&*db));
}

/// Design on dbo.Customers loads its columns; an identity change is refused with a message,
/// and adding a default becomes an ALTER TABLE script.
#[test]
fn live_design_scripts_alter_table() {
    let info = live_or_skip!();
    let fixture = common::Fixture::new(info.clone());
    let db = fixture.db.as_str();
    let mut ui = Ui::start(Settings::default());
    let connected = ui.connect(&info);
    ui.expand(&connected, &["Databases", db, "Tables"]);
    ui.node_menu("dbo.Customers", "Design");

    let title = format!("Design dbo.Customers - {db}");
    assert!(ui.has(&title));
    ui.wait_until("the table definition", Duration::from_secs(30), |ui| ui.has("Column name 7"));
    assert_eq!(ui.harness.get_by_label("Column name 6").value().as_deref(), Some("Notes"));
    assert_eq!(ui.harness.get_by_label("Data type 4").value().as_deref(), Some("decimal"));
    assert_eq!(ui.harness.get_by_label("Precision 4").value().as_deref(), Some("18"));
    assert!(ui.shows("AS (upper([Name]))"), "the computed column is shown");
    assert!(ui.shows("No changes to script."));

    ui.click("Identity 1");
    assert!(ui.shows("not supported yet — it needs a table rebuild"), "identity changes are refused");
    ui.click("Identity 1");
    assert!(!ui.shows("needs a table rebuild"));

    ui.set_field("Default 6", "N''");
    assert!(!ui.shows("No changes to script."));
    ui.click("Generate Script");
    ui.wait_until("the script tab", Duration::from_secs(30), |ui| ui.editor_text().contains("ALTER TABLE"));
    assert!(!ui.has(&title), "the designer closes");
    let text = ui.editor_text();
    assert!(text.starts_with(&format!("USE [{db}];\nGO\n")), "{text}");
    assert!(text.contains("BEGIN TRANSACTION;"), "{text}");
    assert!(text.contains("ALTER TABLE [dbo].[Customers] ADD CONSTRAINT [DF_Customers_Notes] DEFAULT (N'') FOR [Notes];"), "{text}");
    assert_eq!(text.matches("ALTER TABLE").count(), 1, "only the change is scripted: {text}");
}

/// Shortcut labels say Cmd+ on macOS, like the app's own `keys` helper.
/// Ctrl+F finds in the script, counting matches; Enter steps; Ctrl+H replaces; Esc closes.
#[test]
fn find_and_replace_in_the_editor() {
    let mut ui = Ui::start(Settings::default());
    ui.click("Cancel");
    ui.open_file("find.sql", "SELECT a FROM t
WHERE a = 1 AND b = 'a'
");
    ui.harness.get_by_role(Role::MultilineTextInput).focus();
    ui.harness.run_ok();
    ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
    ui.harness.run_ok();
    assert!(ui.has("Find"), "Ctrl+F opens the find bar");
    assert!(!ui.has("Replace All"));

    ui.harness.get_by_label("Find").type_text("a");
    ui.harness.run_ok();
    assert!(ui.has("1 of 4"), "a, a, the A of AND, 'a'");
    ui.click("\"ab\"");
    assert!(ui.has("1 of 3"), "whole word skips AND");
    ui.harness.get_by_label("Find").focus();
    ui.harness.run_ok();
    ui.harness.key_press(egui::Key::Enter);
    ui.harness.run_ok();
    assert!(ui.has("2 of 3"), "Enter goes to the next match");
    ui.harness.key_press(egui::Key::F3);
    ui.harness.run_ok();
    assert!(ui.has("3 of 3"));
    ui.harness.key_press(egui::Key::F3);
    ui.harness.run_ok();
    assert!(ui.has("1 of 3"), "and wraps around");

    ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::H);
    ui.harness.run_ok();
    ui.harness.get_by_label("Replace with").focus();
    ui.harness.run_ok();
    ui.harness.get_by_label("Replace with").type_text("x");
    ui.harness.run_ok();
    ui.click("Replace All");
    assert_eq!(ui.editor_text(), "SELECT x FROM t
WHERE x = 1 AND b = 'x'
");
    assert!(ui.has("Replaced 3 occurrences"));
    assert!(ui.has("No results"));
    assert!(ui.has("find.sql*"), "replacing marks the tab dirty");

    ui.harness.get_by_label("Find").focus();
    ui.harness.run_ok();
    ui.harness.key_press(egui::Key::Escape);
    ui.harness.run_ok();
    assert!(!ui.has("Replace All"), "Esc closes the bar");
}

/// The tab list finds a tab by its text, switches to it, and closes the tabs with nothing to
/// save; Ctrl+Tab cycles.
#[test]
fn tab_list_searches_switches_and_closes_clean_tabs() {
    let mut ui = Ui::start(Settings::default());
    ui.click("Cancel");
    ui.open_file("a.sql", "SELECT 1 FROM Customers");
    ui.open_file("b.sql", "-- month end
UPDATE Orders SET x = 1");
    ui.open_file("c.sql", "");
    assert_eq!(ui.editor_text(), "");

    ui.harness.key_press_modifiers(egui::Modifiers::CTRL, egui::Key::Tab);
    ui.harness.run_ok();
    assert_eq!(ui.editor_text(), "SELECT 1 FROM Customers", "Ctrl+Tab wraps to the first tab");
    ui.harness.key_press_modifiers(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::Tab);
    ui.harness.run_ok();
    assert_eq!(ui.editor_text(), "", "Ctrl+Shift+Tab goes back");

    ui.click("Tab list");
    assert!(ui.has("3 query windows, none with unsaved changes"));
    ui.harness.get_by_label("Search tabs").type_text("orders");
    ui.harness.run_ok();
    assert!(ui.harness.query_by_label_contains("UPDATE Orders SET x = 1").is_some(), "shows the line that matched");
    assert!(ui.harness.query_by_label_contains("Customers").is_none(), "a.sql doesn't match");
    ui.harness.key_press(egui::Key::Enter);
    ui.harness.run_ok();
    assert_eq!(ui.editor_text(), "-- month end
UPDATE Orders SET x = 1", "Enter opens the first match");
    assert!(!ui.has("Search tabs"), "and closes the list");

    let editor = ui.harness.get_by_role(Role::MultilineTextInput);
    editor.focus();
    ui.harness.run_ok();
    ui.harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::End);
    ui.harness.get_by_role(Role::MultilineTextInput).type_text(";");
    ui.harness.run_ok();
    assert!(ui.has("b.sql*"));

    ui.click("Tab list");
    assert!(ui.has("3 query windows, 1 with unsaved changes (*)"));
    ui.click("Close tabs with no unsaved changes (2)");
    assert!(ui.has("b.sql*"));
    assert!(!ui.has("a.sql") && !ui.has("c.sql"));
}

fn keys(text: &str) -> String {
    if cfg!(target_os = "macos") { text.replace("Ctrl+", "Cmd+") } else { text.to_owned() }
}

/// Opens `text` in a new tab and puts the caret at its start.
fn edit(ui: &mut Ui, text: &str) {
    ui.click("Cancel");
    ui.open_file("multi.sql", text);
    ui.harness.get_by_role(Role::MultilineTextInput).focus();
    ui.harness.run_ok();
    // Select all, then Left: the caret at the very start.
    press(ui, egui::Modifiers::COMMAND, egui::Key::A, 1);
    press(ui, egui::Modifiers::NONE, egui::Key::ArrowLeft, 1);
}

fn press(ui: &mut Ui, modifiers: egui::Modifiers, key: egui::Key, times: usize) {
    for _ in 0..times {
        ui.harness.key_press_modifiers(modifiers, key);
        ui.harness.run_ok();
    }
}

fn type_in_editor(ui: &mut Ui, text: &str) {
    ui.harness.get_by_role(Role::MultilineTextInput).type_text(text);
    ui.harness.run_ok();
}

const SHIFT_ALT: egui::Modifiers = egui::Modifiers { alt: true, shift: true, ..egui::Modifiers::NONE };

/// Shift+Alt+arrows make a box selection, like Visual Studio; typing goes on every line of it,
/// and Esc goes back to one caret.
#[test]
fn box_selection_types_on_every_line() {
    let mut ui = Ui::start(Settings::default());
    edit(&mut ui, "SELECT a\nSELECT b\nSELECT c\nSELECT d");
    press(&mut ui, SHIFT_ALT, egui::Key::ArrowDown, 2);
    type_in_editor(&mut ui, "--");
    assert_eq!(ui.editor_text(), "--SELECT a\n--SELECT b\n--SELECT c\nSELECT d");

    // A box with width: columns 2..8 of the same lines.
    press(&mut ui, SHIFT_ALT, egui::Key::ArrowRight, 6);
    type_in_editor(&mut ui, "PRINT");
    assert_eq!(ui.editor_text(), "--PRINT a\n--PRINT b\n--PRINT c\nSELECT d");
    press(&mut ui, egui::Modifiers::NONE, egui::Key::Backspace, 5);
    assert_eq!(ui.editor_text(), "-- a\n-- b\n-- c\nSELECT d");

    press(&mut ui, egui::Modifiers::NONE, egui::Key::Escape, 1);
    type_in_editor(&mut ui, "x");
    assert_eq!(ui.editor_text(), "-- a\n-- b\n--x c\nSELECT d", "one caret again, where the box's moving corner was");
}

/// Shift+Alt+. selects the word at the caret, then adds its next match; Ctrl+Alt+click adds a
/// caret; Alt+drag makes a box with the mouse.
#[test]
fn several_carets_from_matches_and_the_mouse() {
    let mut ui = Ui::start(Settings::default());
    edit(&mut ui, "SELECT id, name, id FROM t WHERE id > 0");
    press(&mut ui, egui::Modifiers::NONE, egui::Key::ArrowRight, 8);
    press(&mut ui, SHIFT_ALT, egui::Key::Period, 2);
    type_in_editor(&mut ui, "x");
    assert_eq!(ui.editor_text(), "SELECT x, name, x FROM t WHERE id > 0", "only the first two matches");
    press(&mut ui, egui::Modifiers::NONE, egui::Key::Escape, 1);

    // Alt+drag from the start of line 1 down into line 3: a column of carets at column 0.
    ui.harness.get_by_role(Role::MultilineTextInput).focus();
    ui.harness.run_ok();
    press(&mut ui, egui::Modifiers::COMMAND, egui::Key::A, 1);
    type_in_editor(&mut ui, "a\nb\nc\nd");
    let rect = ui.harness.get_by_role(Role::MultilineTextInput).rect();
    let row = ui.harness.ctx.fonts_mut(|f| f.row_height(&egui::FontId::monospace(Settings::default().editor_font_size)));
    // In the TextEdit's left margin, so column 0; its top margin is 2 points.
    let (x, y) = (rect.left() + 1.0, rect.top() + 2.0 + row * 0.5);
    let alt = egui::Modifiers::ALT;
    ui.harness.event(egui::Event::ModifiersChanged(alt));
    ui.harness.hover_at(egui::pos2(x, y));
    ui.harness.run_ok();
    ui.harness.event(egui::Event::PointerButton { pos: egui::pos2(x, y), button: egui::PointerButton::Primary, pressed: true, modifiers: alt });
    ui.harness.run_ok();
    ui.harness.hover_at(egui::pos2(x, y + row * 2.0));
    ui.harness.run_ok();
    ui.harness.event(egui::Event::PointerButton { pos: egui::pos2(x, y + row * 2.0), button: egui::PointerButton::Primary, pressed: false, modifiers: alt });
    ui.harness.event(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
    ui.harness.run_ok();
    type_in_editor(&mut ui, "> ");
    assert_eq!(ui.editor_text(), "> a\n> b\n> c\nd");
    press(&mut ui, egui::Modifiers::NONE, egui::Key::Escape, 1);

    // Ctrl+Alt+click on line 4 adds a caret to the one at the end of line 3.
    press(&mut ui, egui::Modifiers::NONE, egui::Key::End, 1);
    let ctrl_alt = egui::Modifiers { alt: true, ctrl: true, command: !cfg!(target_os = "macos"), ..egui::Modifiers::NONE };
    let at = egui::pos2(rect.right() - 4.0, y + row * 3.0);
    ui.harness.event(egui::Event::ModifiersChanged(ctrl_alt));
    ui.harness.hover_at(at);
    ui.harness.run_ok();
    ui.harness.event(egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: ctrl_alt });
    ui.harness.run_ok();
    ui.harness.event(egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: ctrl_alt });
    ui.harness.event(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
    ui.harness.run_ok();
    type_in_editor(&mut ui, ";");
    assert_eq!(ui.editor_text(), "> a\n> b\n> c;\nd;");
}

/// Alt+Up/Down move lines, Ctrl+D duplicates, Tab / Shift+Tab indent the selected lines, and
/// Ctrl+K Ctrl+C / Ctrl+K Ctrl+U comment and uncomment them.
#[test]
fn line_commands_in_the_editor() {
    let mut ui = Ui::start(Settings::default());
    edit(&mut ui, "FROM t\nSELECT *");
    let alt = egui::Modifiers::ALT;
    press(&mut ui, alt, egui::Key::ArrowDown, 1);
    assert_eq!(ui.editor_text(), "SELECT *\nFROM t");
    press(&mut ui, egui::Modifiers::COMMAND, egui::Key::D, 1);
    assert_eq!(ui.editor_text(), "SELECT *\nFROM t\nFROM t");
    press(&mut ui, alt, egui::Key::ArrowUp, 2);
    assert_eq!(ui.editor_text(), "FROM t\nSELECT *\nFROM t", "the copy moved up, the caret with it");

    press(&mut ui, egui::Modifiers::COMMAND, egui::Key::A, 1);
    press(&mut ui, egui::Modifiers::NONE, egui::Key::Tab, 1);
    assert_eq!(ui.editor_text(), "\tFROM t\n\tSELECT *\n\tFROM t");
    press(&mut ui, egui::Modifiers::SHIFT, egui::Key::Tab, 1);
    assert_eq!(ui.editor_text(), "FROM t\nSELECT *\nFROM t");

    press(&mut ui, egui::Modifiers::COMMAND, egui::Key::K, 1);
    press(&mut ui, egui::Modifiers::COMMAND, egui::Key::C, 1);
    assert_eq!(ui.editor_text(), "--FROM t\n--SELECT *\n--FROM t");
    press(&mut ui, egui::Modifiers::COMMAND, egui::Key::K, 1);
    press(&mut ui, egui::Modifiers::COMMAND, egui::Key::U, 1);
    assert_eq!(ui.editor_text(), "FROM t\nSELECT *\nFROM t");
}

/// Enter starts the new line with the indent of the line it was pressed on; one undo-able edit.
#[test]
fn enter_keeps_the_indent() {
    let mut ui = Ui::start(Settings::default());
    edit(&mut ui, "SELECT a\n\t  , b");
    press(&mut ui, egui::Modifiers::NONE, egui::Key::End, 1);
    press(&mut ui, egui::Modifiers::NONE, egui::Key::Enter, 1);
    assert_eq!(ui.editor_text(), "SELECT a\n\n\t  , b", "nothing to keep");
    press(&mut ui, egui::Modifiers::NONE, egui::Key::ArrowDown, 1);
    press(&mut ui, egui::Modifiers::NONE, egui::Key::End, 1);
    press(&mut ui, egui::Modifiers::NONE, egui::Key::Enter, 1);
    type_in_editor(&mut ui, ", 1");
    assert_eq!(ui.editor_text(), "SELECT a\n\n\t  , b\n\t  , 1");
    // In the middle of a line, the rest of it moves down to the same indent.
    press(&mut ui, egui::Modifiers::NONE, egui::Key::ArrowLeft, 1);
    press(&mut ui, egui::Modifiers::NONE, egui::Key::Enter, 1);
    assert_eq!(ui.editor_text(), "SELECT a\n\n\t  , b\n\t  , \n\t  1");
    press(&mut ui, egui::Modifiers::COMMAND, egui::Key::Z, 1);
    assert_eq!(ui.editor_text(), "SELECT a\n\n\t  , b\n\t  , 1");
}
