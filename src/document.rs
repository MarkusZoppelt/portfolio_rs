//! Dated Markdown files, such as decision records and weekly reports.
//!
//! The command line and [`AppState`](crate::AppState) both use
//! [`write_dated_document`]. This way, they treat existing files and dry runs
//! the same.

use chrono::Local;
use eyre::{bail, Result, WrapErr};
use std::path::{Path, PathBuf};

/// The title of a decision record if the user does not give one.
pub const DEFAULT_DECISION_TITLE: &str = "Portfolio Rebalance Review";

/// Returns the local date as `YYYY-MM-DD`.
pub fn today() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

/// Returns the path of the weekly report for `date` in the workspace `dir`.
///
/// # Examples
///
/// ```
/// use portfolio_rs::document::weekly_report_path;
/// use std::path::Path;
///
/// let path = weekly_report_path(Path::new("finance"), "2026-01-31");
/// assert_eq!(path, Path::new("finance/portfolio/reports/2026-01-31-weekly.md"));
/// ```
pub fn weekly_report_path(dir: &Path, date: &str) -> PathBuf {
    dir.join(format!("portfolio/reports/{date}-weekly.md"))
}

/// Returns the path of a new decision record in the workspace `dir`.
///
/// The file name contains the current date and the title in lowercase, with
/// dashes instead of spaces.
pub fn decision_path(dir: &Path, title: &str) -> PathBuf {
    let slug = title
        .to_lowercase()
        .replace(' ', "-")
        .replace(|c: char| !c.is_alphanumeric() && c != '-', "");
    dir.join(format!("portfolio/decisions/{}-{slug}.md", today()))
}

/// Writes `content` to a new file at `file_path`.
///
/// Missing directories are created. If `dry_run` is `true`, the function does
/// nothing and always succeeds.
///
/// `kind` and `hint` are only used in error messages. `kind` names the
/// document, for example `decision record`. `hint` tells the user what to do if
/// the file exists, for example `Use a different title.`
///
/// # Errors
///
/// Returns an error if the file already exists or cannot be written. An
/// existing file is never replaced.
pub fn write_dated_document(
    file_path: &Path,
    content: &str,
    dry_run: bool,
    kind: &str,
    hint: &str,
) -> Result<()> {
    if dry_run {
        return Ok(());
    }

    if file_path.exists() {
        bail!(
            "{} already exists at {}. {}",
            kind,
            file_path.display(),
            hint
        );
    }

    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent)
            .wrap_err_with(|| format!("failed to create directory: {}", parent.display()))?;
    }
    crate::services::atomic_write::write_new_private(file_path, content.as_bytes())
        .wrap_err_with(|| format!("failed to write {}: {}", kind, file_path.display()))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_write_dated_document_creates_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("sub/doc.md");

        write_dated_document(&path, "hello", false, "document", "hint").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
    }

    #[test]
    fn test_write_dated_document_refuses_overwrite() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("doc.md");
        std::fs::write(&path, "existing").unwrap();

        let err = write_dated_document(&path, "new", false, "document", "Try again.").unwrap_err();
        assert!(err.to_string().contains("Try again."));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "existing");
    }

    #[test]
    fn test_write_dated_document_dry_run_never_writes_or_trips_guard() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("doc.md");

        // Dry-run on a file that doesn't exist yet: must not write.
        write_dated_document(&path, "preview", true, "document", "hint").unwrap();
        assert!(!path.exists());

        // Dry-run on a file that already exists: must not error either.
        std::fs::write(&path, "existing").unwrap();
        write_dated_document(&path, "preview", true, "document", "hint").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "existing");

        // A subsequent real write against the same path must not be blocked
        // by the earlier dry-run.
        std::fs::remove_file(&path).unwrap();
        write_dated_document(&path, "real", false, "document", "hint").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "real");
    }

    #[test]
    fn test_paths() {
        let dir = Path::new("/tmp/ws");
        assert_eq!(
            weekly_report_path(dir, "2026-01-05"),
            Path::new("/tmp/ws/portfolio/reports/2026-01-05-weekly.md")
        );
        let today = today();
        assert_eq!(today.len(), 10, "{today}");
        assert_eq!(
            decision_path(dir, "Trim Crypto & Gold!"),
            dir.join(format!("portfolio/decisions/{today}-trim-crypto--gold.md"))
        );
    }

    #[test]
    fn test_write_dated_document_reports_unwritable_paths() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("file");
        std::fs::write(&file, "").unwrap();
        let err =
            write_dated_document(&file.join("doc.md"), "x", false, "document", "hint").unwrap_err();
        assert!(
            err.to_string().starts_with("failed to create directory: "),
            "{err}"
        );

        // A path without a parent cannot be written either.
        let err = write_dated_document(Path::new(""), "x", false, "report", "hint").unwrap_err();
        assert_eq!(err.to_string(), "failed to write report: ");
    }
}
