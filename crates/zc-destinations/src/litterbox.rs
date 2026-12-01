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

/// How long Litterbox keeps a file: the `time=72h` sent by [`upload`].
pub const LIFETIME_SECS: u64 = 72 * 3600;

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
    let name = upload_name(path);

    let mut cmd = curl();
    cmd.args(["--silent", "--show-error", "--max-time", "1800", "-F", "reqtype=fileupload", "-F"])
        // `time=72h` is LIFETIME_SECS.
        .args(["time=72h", "-F"])
        // `filename=` replaces the name sent to Litterbox; the file on disk keeps its own.
        .arg(format!("fileToUpload=@\"{shown}\";filename=\"{name}\""))
        .arg(API_URL);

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

/// `curl.exe` without a console window.
fn curl() -> Command {
    let mut cmd = Command::new("curl.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window flashes while curl runs.
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Whether a shared link still works.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkCheck {
    /// The server serves the file.
    Live,
    /// The server says it is gone (expired or deleted).
    Gone,
    /// No usable answer: offline, timed out, or an odd status.
    Unknown,
}

/// Asks the server whether `url` is still served, with a HEAD request. Blocking: call it off the
/// UI thread.
pub fn check(url: &str) -> LinkCheck {
    // Only https links, which also means nothing curl could read as an option.
    if !url.starts_with("https://") {
        return LinkCheck::Unknown;
    }
    let out = curl()
        .args(["--silent", "--head", "--max-time", "10", "-o", "NUL", "-w", "%{http_code}"])
        .args(["--url", url])
        .output();
    match out {
        Ok(out) => classify(String::from_utf8_lossy(&out.stdout).trim()),
        Err(_) => LinkCheck::Unknown,
    }
}

/// Maps the HTTP status curl printed (`000` when it got no answer).
fn classify(status: &str) -> LinkCheck {
    match status {
        "200" => LinkCheck::Live,
        "404" | "410" => LinkCheck::Gone,
        _ => LinkCheck::Unknown,
    }
}

/// The file name sent to Litterbox. Its server answers "500 Internal Server Error" to a name with
/// a non-ASCII character, and auto clips are called "Auto · Kill …", so every character that
/// isn't an ASCII letter, digit, `-` or `_` becomes `-`. The extension is kept when it is plain.
fn upload_name(path: &Path) -> String {
    let clean = |text: &str| -> String {
        let mut out = String::new();
        for c in text.chars() {
            let c = if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' };
            // One dash for a run of replaced characters ("Auto · Kill" is not "Auto---Kill").
            if c != '-' || !out.ends_with('-') {
                out.push(c);
            }
        }
        out.trim_matches('-').to_owned()
    };
    let stem = path.file_stem().map(|s| clean(&s.to_string_lossy())).unwrap_or_default();
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| "mp4".to_owned());
    format!("{}.{ext}", if stem.is_empty() { "clip" } else { &stem })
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
    fn upload_name_is_ascii_and_keeps_the_extension() {
        let name = |p: &str| upload_name(Path::new(p));
        assert_eq!(
            name(r"C:\clips\Auto · Kill 2026-11-30 (edited).MP4"),
            "Auto-Kill-2026-11-30-edited.mp4"
        );
        assert_eq!(name("plain.mp4"), "plain.mp4");
        assert_eq!(name("日本語.mkv"), "clip.mkv");
        assert_eq!(name("noext"), "noext.mp4");
        assert_eq!(name("odd.m·p4"), "odd.mp4");
    }

    #[test]
    fn status_codes_are_classified() {
        assert_eq!(classify("200"), LinkCheck::Live);
        assert_eq!(classify("404"), LinkCheck::Gone);
        assert_eq!(classify("410"), LinkCheck::Gone);
        assert_eq!(classify("500"), LinkCheck::Unknown);
        assert_eq!(classify("000"), LinkCheck::Unknown);
        assert_eq!(classify("garbage"), LinkCheck::Unknown);
    }

    #[test]
    fn non_https_urls_are_not_checked() {
        assert_eq!(check("http://litter.catbox.moe/a.mp4"), LinkCheck::Unknown);
        assert_eq!(check("--version"), LinkCheck::Unknown);
    }

    #[test]
    fn empty_reply_is_rejected() {
        assert_eq!(
            parse_response("  \n"),
            Err(UploadError::Rejected("empty reply from Litterbox".into()))
        );
    }
}
