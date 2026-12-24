//! Tells the user why ModelMeter could not start.
//!
//! A release build has no console, so an error while opening the database
//! would otherwise end the app without a trace.

use std::path::{Path, PathBuf};

use modelmeter_core::{config::data_dir, logging::mask_private};

/// Written next to the database.
const REPORT_FILE: &str = "modelmeter-startup-error.txt";

const TITLE: &str = "ModelMeter could not start";

/// Reports that the database could not be opened, and ends the app.
pub fn exit_with(error: &anyhow::Error) -> ! {
    let details = details(error);
    tracing::error!("startup failed: {details}");
    let file = write_report(&details);
    let message = message(&details, file.as_deref());
    eprintln!("{TITLE}\n\n{message}");
    #[cfg(windows)]
    show_box(TITLE, &message);
    std::process::exit(1);
}

/// The error and its causes on one line. A database error can quote the SQL
/// it came from, hence the masking.
fn details(error: &anyhow::Error) -> String {
    mask_private(&format!("{error:#}"))
}

/// `None` if the file cannot be written.
fn write_report(details: &str) -> Option<PathBuf> {
    let file = data_dir().ok()?.join(REPORT_FILE);
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %z").to_string();
    std::fs::write(&file, report(details, &time)).ok()?;
    Some(file)
}

fn report(details: &str, time: &str) -> String {
    format!(
        "{TITLE}\n\nTime: {time}\nVersion: {}\n\nThe database could not be opened:\n{details}\n\n\
         Your data has not been changed.\n",
        env!("CARGO_PKG_VERSION")
    )
}

fn message(details: &str, file: Option<&Path>) -> String {
    let mut text = format!(
        "The database could not be opened:\n{details}\n\nYour data has not been changed."
    );
    if let Some(file) = file {
        text.push_str(&format!("\n\nThis message has been saved in:\n{}", file.display()));
    }
    text
}

/// Shows a message box and waits until it is closed.
#[cfg(windows)]
#[allow(unsafe_code)]
fn show_box(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND,
    };
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (title, text) = (wide(title), wide(text));
    // SAFETY: both strings end with a zero and outlive the call; a message box
    // without an owner window is allowed.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn the_texts_say_what_failed_that_data_is_safe_and_where_the_file_is() {
        let error = anyhow::anyhow!("Access is denied. (os error 5)")
            .context("failed to write C:\\data\\modelmeter.db.pre-v8.bak")
            .context("failed to back up database before migrating");
        let details = details(&error);
        let message = message(&details, Some(Path::new("C:\\data\\modelmeter-startup-error.txt")));
        let report = report(&details, "2026-12-23 12:00:00 +0000");
        for text in [&message, &report] {
            assert!(text.contains("failed to back up database before migrating"), "{text}");
            assert!(text.contains("modelmeter.db.pre-v8.bak"), "{text}");
            assert!(text.contains("Access is denied"), "{text}");
            assert!(text.contains("Your data has not been changed."), "{text}");
        }
        assert!(message.contains("C:\\data\\modelmeter-startup-error.txt"), "{message}");
        assert!(report.contains("2026-12-23 12:00:00") && report.contains("Version: "), "{report}");
        assert!(!super::message(&details, None).contains("saved in"));
    }

    #[test]
    fn a_key_quoted_in_an_error_is_masked() {
        let error = anyhow::anyhow!("near \"KEY\" in ATTACH DATABASE 'x' AS enc KEY '{KEY}'")
            .context("failed to export database to encrypted copy");
        let details = details(&error);
        assert!(!details.contains(&KEY[..16]), "{details}");
        assert!(details.contains("failed to export database"), "{details}");
    }
}
