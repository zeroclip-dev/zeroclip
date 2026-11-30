//! Litterbox (<https://litterbox.catbox.moe>): anonymous temporary file hosting.
//!
//! No account is needed. Files up to 1 GB are accepted and the link expires after 72 hours.
//! The upload API is documented at <https://litterbox.catbox.moe/tools.php>.
//!
//! We shell out to the `curl.exe` that Windows 10 (1803+) and 11 ship, so the app needs no
//! HTTP or TLS crate for this.

use std::io;
use std::path::Path;
use std::process::Command;

use crate::UploadError;

/// Litterbox's size cap.
pub const MAX_BYTES: u64 = 1_000_000_000;

const API_URL: &str = "https://litterbox.catbox.moe/resources/internals/api.php";

/// Uploads `path` and returns the 72-hour link. Blocking: call it off the UI thread.
pub fn upload(path: &Path) -> Result<String, UploadError> {
    let size = std::fs::metadata(path).map_err(|e| UploadError::Network(e.to_string()))?.len();
    if size > MAX_BYTES {
        return Err(UploadError::TooLarge { size, limit: MAX_BYTES });
    }
    let shown = path.display().to_string();
    // The path goes inside a quoted curl form value, so a quote would end it early.
    if shown.contains('"') {
        return Err(UploadError::Rejected("the file name contains a double quote".into()));
    }

    let mut cmd = Command::new("curl.exe");
    cmd.args(["--silent", "--show-error", "--max-time", "1800", "-F", "reqtype=fileupload", "-F"])
        .args(["time=72h", "-F"])
        .arg(format!("fileToUpload=@\"{shown}\""))
        .arg(API_URL);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window flashes while curl runs.
        cmd.creation_flags(0x0800_0000);
    }

    let out = cmd.output().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            UploadError::Network(
                "curl.exe was not found; it ships with Windows 10 1803 and later".into(),
            )
        } else {
            UploadError::Network(e.to_string())
        }
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stderr = stderr.trim();
        return Err(UploadError::Network(if stderr.is_empty() {
            format!("curl exited with {}", out.status)
        } else {
            stderr.to_string()
        }));
    }
    parse_response(&String::from_utf8_lossy(&out.stdout))
}

/// Litterbox replies with the bare URL on success and an error text otherwise.
fn parse_response(body: &str) -> Result<String, UploadError> {
    let body = body.trim();
    if body.starts_with("https://") && !body.contains(char::is_whitespace) {
        Ok(body.to_string())
    } else if body.is_empty() {
        Err(UploadError::Rejected("empty reply from Litterbox".into()))
    } else {
        Err(UploadError::Rejected(body.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_with_trailing_newline_is_accepted() {
        assert_eq!(
            parse_response("https://litter.catbox.moe/abc.mp4\n"),
            Ok("https://litter.catbox.moe/abc.mp4".to_string())
        );
    }

    #[test]
    fn error_text_is_rejected() {
        assert!(matches!(parse_response("<html>oops</html>"), Err(UploadError::Rejected(_))));
        assert!(matches!(parse_response("https://x.moe/a b"), Err(UploadError::Rejected(_))));
    }

    #[test]
    fn empty_reply_is_rejected() {
        assert_eq!(
            parse_response("  \n"),
            Err(UploadError::Rejected("empty reply from Litterbox".into()))
        );
    }
}
