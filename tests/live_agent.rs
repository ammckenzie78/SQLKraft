//! SQL Server Agent in Object Explorer and the Properties pane, against a live server. See
//! `tests/common/mod.rs` for setup.
//!
//! The login must be able to create jobs (sysadmin, or `SQLAgentUserRole` in msdb) and read the
//! msdb job tables (sysadmin, or SELECT on them: CI grants it). Agent itself needn't be running.

mod common;

use common::Fixture;
use sqlkraft::explorer::NodeKind;
use sqlkraft::properties;
use sqlkraft::sql::quote_literal;

/// Deletes the job when the test ends, pass or fail.
struct Job<'a> {
    f: &'a Fixture,
    name: String,
}

impl Drop for Job<'_> {
    fn drop(&mut self) {
        let sql = format!("EXEC msdb.dbo.sp_delete_job @job_name = {}, @delete_unused_schedule = 1", quote_literal(&self.name));
        if let Err(e) = self.f.try_fetch(&sql) {
            eprintln!("warning: could not delete test job {}: {e:#}", self.name);
        }
    }
}

fn labels(children: &[(String, NodeKind)]) -> Vec<&str> {
    children.iter().map(|(l, _)| l.as_str()).collect()
}

#[test]
fn agent_jobs_steps_and_schedules() {
    let f = Fixture::empty(live_or_skip!());
    if let Err(e) = f.try_fetch("SELECT TOP (0) 1 FROM msdb.dbo.sysjobsteps") {
        if std::env::var("SQLKRAFT_TEST_REQUIRED").is_ok_and(|v| v == "1") {
            panic!("the test login can't read msdb's job tables: {e:#}");
        }
        eprintln!("skipped: the test login can't read msdb's job tables: {e:#}");
        return;
    }

    // Quotes and brackets in every name, to prove they are escaped.
    let name = format!("{} O'Brien]", f.db);
    let lit = quote_literal(&name);
    let job = Job { f: &f, name: name.clone() };
    f.exec(&format!(
        "DECLARE @id uniqueidentifier;
         EXEC msdb.dbo.sp_add_job @job_name = {lit}, @enabled = 0, @description = N'Nightly ''things''', @job_id = @id OUTPUT;
         EXEC msdb.dbo.sp_add_jobstep @job_id = @id, @step_name = N'Count [rows]', @subsystem = N'TSQL',
              @database_name = N'master', @command = N'SELECT COUNT(*) FROM sys.objects;',
              @on_success_action = 4, @on_success_step_id = 2, @retry_attempts = 3, @retry_interval = 5;
         EXEC msdb.dbo.sp_add_jobstep @job_id = @id, @step_name = N'Done', @subsystem = N'TSQL', @command = N'SELECT 1;';
         EXEC msdb.dbo.sp_add_jobschedule @job_id = @id, @name = N'Weekdays O''Clock', @freq_type = 8,
              @freq_interval = 62, @freq_recurrence_factor = 1, @active_start_time = 23000,
              @active_start_date = 20260105;
         EXEC msdb.dbo.sp_add_jobserver @job_id = @id;"
    ));

    assert!(labels(&f.browse(&[])).contains(&"SQL Server Agent"));
    assert_eq!(labels(&f.browse(&["SQL Server Agent"])), ["Jobs"]);

    // Disabled shows as an icon badge, not in the label.
    let label = name.clone();
    let jobs = f.browse(&["SQL Server Agent", "Jobs"]);
    let (_, job_kind) = jobs.iter().find(|(l, _)| *l == label).unwrap_or_else(|| panic!("{label} not in {:?}", labels(&jobs)));
    let NodeKind::Job { job_id, name: job_name } = job_kind else { panic!("{job_kind:?}") };
    assert_eq!(job_name, &name);

    let path = ["SQL Server Agent", "Jobs", label.as_str()];
    assert_eq!(labels(&f.browse(&path)), ["Steps", "Schedules"]);
    let steps = f.browse(&[path.as_slice(), &["Steps"]].concat());
    assert_eq!(labels(&steps), ["1. Count [rows] (T-SQL)", "2. Done (T-SQL)"]);
    assert_eq!(steps[0].1, NodeKind::JobStep { job_id: job_id.clone(), step_id: 1, name: "Count [rows]".into() });
    let schedules = f.browse(&[path.as_slice(), &["Schedules"]].concat());
    assert_eq!(labels(&schedules), ["Weekdays O'Clock"]);

    let props = |kind: &NodeKind| -> Vec<(String, String)> {
        let q = properties::query(kind).unwrap();
        let rows = f.try_fetch(&q.sql).unwrap_or_else(|e| panic!("{kind:?}: {e:#}\n{}", q.sql));
        let props = q.parse(&rows).unwrap_or_else(|e| panic!("{kind:?}: {e}"));
        println!("--- {kind:?}");
        for p in &props {
            println!("  [{}] {} = {}", p.category, p.label, p.value);
        }
        props.into_iter().map(|p| (p.label.to_string(), p.value)).collect()
    };
    let get = |props: &[(String, String)], label: &str| {
        props.iter().find(|(l, _)| l == label).map(|(_, v)| v.clone()).unwrap_or_else(|| panic!("no {label}"))
    };

    let p = props(&NodeKind::AgentFolder);
    assert!(!get(&p, "Jobs").is_empty());

    let p = props(job_kind);
    assert_eq!(get(&p, "Name"), name);
    assert_eq!(get(&p, "Enabled"), "False");
    assert_eq!(get(&p, "Description"), "Nightly 'things'");
    assert_eq!(get(&p, "Steps"), "2");
    assert_eq!(get(&p, "Schedules"), "1");
    assert_eq!(get(&p, "Outcome"), "", "never run");

    let p = props(&steps[0].1);
    assert_eq!(get(&p, "Type"), "T-SQL");
    assert_eq!(get(&p, "Database"), "master");
    assert_eq!(get(&p, "Command"), "SELECT COUNT(*) FROM sys.objects;");
    assert_eq!(get(&p, "On success"), "Go to step 2");
    assert_eq!(get(&p, "On failure"), "Quit the job reporting failure");
    assert_eq!(get(&p, "Retry attempts"), "3");

    let p = props(&schedules[0].1);
    assert_eq!(get(&p, "Enabled"), "True");
    assert_eq!(
        get(&p, "Summary"),
        "Every week on Monday, Tuesday, Wednesday, Thursday, Friday at 02:30:00, starting 2026-01-05"
    );
    drop(job);
}
