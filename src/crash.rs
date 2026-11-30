//! Crash reports. Windows release builds have no console, so a panic's message would otherwise
//! vanish with the window. The hook appends it (with a backtrace) to `crash.log` in the config
//! directory and, on Windows, says where in a message box before the process exits.

use std::backtrace::Backtrace;
use std::io::Write as _;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};

/// The file panics are appended to.
pub fn log_path() -> Option<PathBuf> {
    crate::settings::config_dir().map(|d| d.join("crash.log"))
}

/// Installs the panic hook. The default hook still runs first, so a console (debug builds,
/// `cargo run`) shows the panic as usual.
pub fn install() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        let report = report(info, &Backtrace::force_capture());
        let written = log_path().and_then(|p| append(&p, &report).ok().map(|()| p));
        notify(written.as_deref());
    }));
}

/// The text written for one panic: when, version, thread, message, location and backtrace.
pub fn report(info: &PanicHookInfo<'_>, backtrace: &Backtrace) -> String {
    let message = info
        .payload()
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| info.payload().downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".into());
    let location = info.location().map(|l| l.to_string()).unwrap_or_else(|| "(unknown)".into());
    let thread = std::thread::current().name().unwrap_or("(unnamed)").to_string();
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!(
        "==== SQLKraft {} panicked (unix time {secs}) ====\nthread: {thread}\nat: {location}\n{message}\n\nbacktrace:\n{backtrace}\n\n",
        env!("CARGO_PKG_VERSION")
    )
}

fn append(path: &Path, report: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(report.as_bytes())
}

/// Tells the user, when there is no console to read: a message box on Windows release builds.
fn notify(log: Option<&Path>) {
    #[cfg(all(windows, not(debug_assertions)))]
    {
        let detail = match log {
            Some(p) => format!("SQLKraft hit an internal error and has to close.\n\nDetails were saved to:\n{}", p.display()),
            None => "SQLKraft hit an internal error and has to close.".to_string(),
        };
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("SQLKraft crashed")
            .set_description(detail)
            .set_buttons(rfd::MessageButtons::Ok)
            .show();
    }
    #[cfg(not(all(windows, not(debug_assertions))))]
    let _ = log;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn report_has_message_location_and_version() {
        let seen = Arc::new(Mutex::new(String::new()));
        let out = seen.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            *out.lock().unwrap() = report(info, &Backtrace::disabled());
        }));
        let _ = std::panic::catch_unwind(|| panic!("cell {} out of range", 7));
        std::panic::set_hook(previous);
        let text = seen.lock().unwrap().clone();
        assert!(text.contains("cell 7 out of range"), "{text}");
        assert!(text.contains("src") && text.contains("crash.rs"), "{text}");
        assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
    }

    #[test]
    fn append_creates_the_directory_and_keeps_earlier_reports() {
        let dir = std::env::temp_dir().join(format!("sqlkraft-crash-{}", std::process::id()));
        let path = dir.join("nested").join("crash.log");
        append(&path, "one\n").unwrap();
        append(&path, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
