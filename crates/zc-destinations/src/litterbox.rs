//! Litterbox (<https://litterbox.catbox.moe>): anonymous temporary file hosting.
//!
//! No account is needed. Files up to 1 GB are accepted and the link expires after 72 hours.
//! The upload API is documented at <https://litterbox.catbox.moe/tools.php>.
//!
//! When Litterbox fails (it has outages) and the file is at most 200 MB, the user may choose
//! [`upload_permanent`]: Catbox (<https://catbox.moe>), its sibling, whose links never expire.
//!
//! We shell out to the `curl.exe` that Windows 10 (1803+) and 11 ship, so the app needs no
//! HTTP or TLS crate for this.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::UploadError;

/// Litterbox's size cap.
pub const MAX_BYTES: u64 = 1_000_000_000;

/// How long Litterbox keeps a file: the `time=72h` sent by [`upload`].
pub const LIFETIME_SECS: u64 = 72 * 3600;

/// Maximum number of characters retained from a remote error body or curl stderr.
const MAX_ERR_CHARS: usize = 512;

/// Platform null sink for discarding curl response bodies.
const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Catbox's size cap, the permanent host.
const CATBOX_MAX_BYTES: u64 = 200_000_000;

/// One upload target: where to POST, the extra form fields, and the host its links live on.
struct Host {
    api_url: &'static str,
    /// `name=value` form fields sent besides the file.
    fields: &'static [&'static str],
}

const LITTERBOX: Host = Host {
    api_url: "https://litterbox.catbox.moe/resources/internals/api.php",
    // `time=72h` is LIFETIME_SECS.
    fields: &["reqtype=fileupload", "time=72h"],
};
const CATBOX: Host =
    Host { api_url: "https://catbox.moe/user/api.php", fields: &["reqtype=fileupload"] };

const LITTERBOX_LINK_PREFIX: &str = "https://litter.catbox.moe/";
const CATBOX_LINK_PREFIX: &str = "https://files.catbox.moe/";

/// Common curl hardening flags. `-q` MUST remain the very first argument to disable `.curlrc`.
const CURL_BASE_ARGS: &[&str] = &[
    "-q",
    "--globoff",
    "--proto",
    "=https",
    "--proto-redir",
    "=https",
    "--tlsv1.2",
    "--connect-timeout",
    "15",
    "--speed-limit",
    "1024",
    "--speed-time",
    "30",
];

/// Uploads `path` to Litterbox and returns its 72-hour link. Blocking: call it off the UI thread.
pub fn upload(path: &Path) -> Result<String, UploadError> {
    let size = upload_size(path, MAX_BYTES)?;
    upload_to(&LITTERBOX, path, size)
}

/// Uploads `path` to Catbox and returns its link, which never expires (see [`is_permanent`]) and
/// can't be deleted: call it only when the user explicitly chose that. Blocking.
pub fn upload_permanent(path: &Path) -> Result<String, UploadError> {
    let size = upload_size(path, CATBOX_MAX_BYTES)?;
    upload_to(&CATBOX, path, size)
}

/// Whether to offer [`upload_permanent`] after [`upload`] failed with `error` on a file of `size`
/// bytes: the host failed, and Catbox takes a file that big.
#[must_use]
pub fn can_offer_permanent(error: &UploadError, size: u64) -> bool {
    matches!(error, UploadError::Network(_) | UploadError::Rejected(_))
        && (1..=CATBOX_MAX_BYTES).contains(&size)
}

/// The size of `path`, if it is a non-empty regular file of at most `limit` bytes.
fn upload_size(path: &Path, limit: u64) -> Result<u64, UploadError> {
    let meta = std::fs::metadata(path).map_err(|e| UploadError::Network(e.to_string()))?;
    if !meta.is_file() {
        return Err(UploadError::Rejected("upload path is not a regular file".into()));
    }
    let size = meta.len();
    if size == 0 {
        return Err(UploadError::Rejected("cannot upload an empty file".into()));
    }
    if size > limit {
        return Err(UploadError::TooLarge { size, limit });
    }
    Ok(size)
}

/// Whether `url` is a Catbox link, which never expires.
#[must_use]
pub fn is_permanent(url: &str) -> bool {
    url.starts_with(CATBOX_LINK_PREFIX)
}

/// One upload attempt to `host`.
fn upload_to(host: &Host, path: &Path, size: u64) -> Result<String, UploadError> {
    let form_field = build_form_file_arg(path)?;
    let args = upload_args(host, &form_field);
    let out = curl().args(&args).stdin(Stdio::null()).output().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            UploadError::Network(
                "curl.exe was not found; it ships with Windows 10 1803 and later".into(),
            )
        } else {
            UploadError::Network(truncate_err(&e.to_string()))
        }
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stderr = truncate_err(stderr.trim());
        return Err(UploadError::Network(if stderr.is_empty() {
            format!("curl exited with {}", out.status)
        } else {
            stderr
        }));
    }
    parse_upload_output(&String::from_utf8_lossy(&out.stdout), size)
}

/// Formats and escapes `fileToUpload=@"<path>";filename="<name>"` for curl's `-F` parser.
fn build_form_file_arg(path: &Path) -> Result<String, UploadError> {
    let Some(raw) = path.to_str() else {
        return Err(UploadError::Rejected("file path is not valid UTF-8".into()));
    };
    if raw.is_empty() {
        return Err(UploadError::Rejected("empty file path".into()));
    }
    if raw.chars().any(|c| matches!(c, '\0' | '\r' | '\n' | '"')) {
        return Err(UploadError::Rejected(
            "file path contains a disallowed character (NUL, newline, or double quote)".into(),
        ));
    }
    // Avoid bare `-` which curl treats as stdin in `-F @-`.
    let safe_path = if raw == "-" { "./-" } else { raw };
    // Inside curl's double-quoted `-F` value, `\` introduces an escape sequence, so double it.
    let escaped = safe_path.replace('\\', r"\\");
    let name = upload_name(path);
    Ok(format!(r#"fileToUpload=@"{escaped}";filename="{name}""#))
}

/// Builds the full argument list for an upload to `host`.
fn upload_args(host: &Host, form_file_arg: &str) -> Vec<String> {
    let mut args: Vec<String> = CURL_BASE_ARGS.iter().map(|s| (*s).to_owned()).collect();
    args.extend(
        ["--silent", "--show-error", "--max-time", "1800", "-w", "\n%{http_code}"]
            .into_iter()
            .map(str::to_owned),
    );
    for field in host.fields {
        args.push("-F".to_owned());
        args.push((*field).to_owned());
    }
    args.extend(["-F", form_file_arg, "--", host.api_url].into_iter().map(str::to_owned));
    args
}

/// Builds the full argument list for a Litterbox HEAD status check.
fn check_args(url: &str) -> Vec<String> {
    let mut args: Vec<String> = CURL_BASE_ARGS.iter().map(|s| (*s).to_owned()).collect();
    args.extend(
        [
            "--silent",
            "--head",
            "--max-time",
            "10",
            "-o",
            NULL_DEVICE,
            "-w",
            "%{http_code}",
            "--",
            url,
        ]
        .into_iter()
        .map(str::to_owned),
    );
    args
}

/// Resolves the system `curl.exe` explicitly (`%SystemRoot%\System32\curl.exe` on Windows)
/// so a `curl.exe` planted in the working directory or `PATH` is never executed.
fn curl_exe() -> PathBuf {
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| r"C:\Windows".into());
        Path::new(&root).join("System32").join("curl.exe")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("curl")
    }
}

/// `curl.exe` without a console window.
fn curl() -> Command {
    let mut cmd = Command::new(curl_exe());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window flashes while curl runs.
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Truncates an error message safely on a UTF-8 character boundary to at most [`MAX_ERR_CHARS`].
fn truncate_err(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= MAX_ERR_CHARS {
        return trimmed.to_owned();
    }
    let truncated: String = trimmed.chars().take(MAX_ERR_CHARS).collect();
    format!("{truncated}...")
}

/// Returns true only for a bare HTTPS link hosted on `litter.catbox.moe` or `files.catbox.moe`
/// with a clean file path (no `@` userinfo, no port, no query/fragment, no whitespace/control
/// chars, no `..`).
#[must_use]
pub fn is_allowed_link(url: &str) -> bool {
    let Some(path) =
        url.strip_prefix(LITTERBOX_LINK_PREFIX).or_else(|| url.strip_prefix(CATBOX_LINK_PREFIX))
    else {
        return false;
    };
    !path.is_empty()
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains("..")
        && path.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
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
    if !is_allowed_link(url) {
        return LinkCheck::Unknown;
    }
    let args = check_args(url);
    let out = curl().args(&args).stdin(Stdio::null()).output();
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

/// Parses curl stdout formatted with `-w "\n%{http_code}"` and validates both HTTP status and
/// the returned Litterbox URL.
fn parse_upload_output(output: &str, size: u64) -> Result<String, UploadError> {
    let Some((body, code_raw)) = output.rsplit_once('\n') else {
        return Err(UploadError::Rejected("malformed response from Litterbox".into()));
    };
    let code: u16 = code_raw
        .trim()
        .parse()
        .map_err(|_| UploadError::Rejected("invalid HTTP status from Litterbox".into()))?;
    match code {
        200..=299 => parse_response(body),
        413 => Err(UploadError::TooLarge { size, limit: MAX_BYTES }),
        _ => {
            let detail = truncate_err(body);
            if detail.is_empty() {
                Err(UploadError::Rejected(format!("Litterbox returned HTTP {code}")))
            } else {
                Err(UploadError::Rejected(format!("HTTP {code}: {detail}")))
            }
        }
    }
}

/// Litterbox replies with the bare `https://litter.catbox.moe/...` URL on success and an error
/// text otherwise.
fn parse_response(body: &str) -> Result<String, UploadError> {
    let body = body.trim();
    if is_allowed_link(body) {
        Ok(body.to_string())
    } else if body.is_empty() {
        Err(UploadError::Rejected("empty reply from Litterbox".into()))
    } else {
        Err(UploadError::Rejected(truncate_err(body)))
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
    fn catbox_links_are_accepted_and_permanent() {
        let url = "https://files.catbox.moe/6sqy6h.mp4";
        assert_eq!(parse_response(&format!("{url}\n")), Ok(url.to_string()));
        assert!(is_permanent(url));
        assert!(!is_permanent("https://litter.catbox.moe/abc.mp4"));
        assert!(!is_allowed_link("https://files.catbox.moe.evil.example/a.mp4"));
        assert!(!is_allowed_link("https://catbox.moe/a.mp4"));
    }

    #[test]
    fn error_text_and_untrusted_hosts_are_rejected() {
        assert!(matches!(parse_response("<html>oops</html>"), Err(UploadError::Rejected(_))));
        assert!(matches!(parse_response("https://x.moe/a b"), Err(UploadError::Rejected(_))));
        assert!(matches!(
            parse_response("https://evil.example/abc.mp4"),
            Err(UploadError::Rejected(_))
        ));
        assert!(matches!(
            parse_response("https://litter.catbox.moe.evil.example/abc.mp4"),
            Err(UploadError::Rejected(_))
        ));
        assert!(matches!(
            parse_response("https://user@litter.catbox.moe/abc.mp4"),
            Err(UploadError::Rejected(_))
        ));
        assert!(matches!(
            parse_response("https://litter.catbox.moe/../secret"),
            Err(UploadError::Rejected(_))
        ));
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
    fn non_allowlisted_urls_are_not_checked() {
        assert_eq!(check("http://litter.catbox.moe/a.mp4"), LinkCheck::Unknown);
        assert_eq!(check("--version"), LinkCheck::Unknown);
        assert_eq!(check("https://example.com/a.mp4"), LinkCheck::Unknown);
        assert_eq!(check("https://litter.catbox.moe@evil.com/a.mp4"), LinkCheck::Unknown);
    }

    #[test]
    fn empty_reply_is_rejected() {
        assert_eq!(
            parse_response("  \n"),
            Err(UploadError::Rejected("empty reply from Litterbox".into()))
        );
    }

    #[test]
    fn curl_args_start_with_q_and_harden_transport() {
        let up = upload_args(&LITTERBOX, r#"fileToUpload=@"C:\\clips\\a.mp4";filename="a.mp4""#);
        assert_eq!(up.first().map(String::as_str), Some("-q"));
        assert!(up.contains(&"--globoff".to_owned()));
        assert!(up.windows(2).any(|w| w == ["--proto", "=https"]));
        assert!(up.windows(2).any(|w| w == ["--proto-redir", "=https"]));
        assert!(up.contains(&"--tlsv1.2".to_owned()));
        assert!(up.windows(2).any(|w| w == ["--connect-timeout", "15"]));
        assert!(up.windows(2).any(|w| w == ["--speed-limit", "1024"]));
        assert!(up.windows(2).any(|w| w == ["--speed-time", "30"]));
        assert_eq!(&up[up.len() - 2..], ["--", LITTERBOX.api_url]);
        assert!(up.windows(2).any(|w| w == ["-F", "time=72h"]));

        // Catbox keeps files forever, so it must not be sent a lifetime.
        let cat = upload_args(&CATBOX, r#"fileToUpload=@"a.mp4";filename="a.mp4""#);
        assert_eq!(&cat[cat.len() - 2..], ["--", CATBOX.api_url]);
        assert!(!cat.iter().any(|a| a.starts_with("time=")));
        assert!(cat.windows(2).any(|w| w == ["-F", "reqtype=fileupload"]));

        let chk = check_args("https://litter.catbox.moe/abc.mp4");
        assert_eq!(chk.first().map(String::as_str), Some("-q"));
        assert!(chk.windows(2).any(|w| w == ["-o", NULL_DEVICE]));
        assert_eq!(&chk[chk.len() - 2..], ["--", "https://litter.catbox.moe/abc.mp4"]);
    }

    #[cfg(windows)]
    #[test]
    fn curl_exe_resolves_to_system32() {
        let exe = curl_exe();
        let lower = exe.to_string_lossy().to_ascii_lowercase();
        assert!(lower.ends_with(r"\system32\curl.exe"), "unexpected curl path: {lower}");
    }

    #[test]
    fn form_file_arg_escapes_backslashes_and_rejects_control_or_quotes() {
        let escaped = build_form_file_arg(Path::new(r"C:\clips\my clip.mp4")).unwrap();
        assert_eq!(escaped, r#"fileToUpload=@"C:\\clips\\my clip.mp4";filename="my-clip.mp4""#);
        for bad in ["bad\"quote.mp4", "bad\nline.mp4", "bad\rline.mp4", "bad\0nul.mp4"] {
            assert!(
                matches!(build_form_file_arg(Path::new(bad)), Err(UploadError::Rejected(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn parse_upload_output_checks_http_status_and_truncates_errors() {
        assert_eq!(
            parse_upload_output("https://litter.catbox.moe/ok.mp4\n200", 123),
            Ok("https://litter.catbox.moe/ok.mp4".into())
        );
        assert_eq!(
            parse_upload_output("too big\n413", 999),
            Err(UploadError::TooLarge { size: 999, limit: MAX_BYTES })
        );
        let huge_err = format!("{}\n500", "x".repeat(2000));
        let err = parse_upload_output(&huge_err, 123).unwrap_err();
        match err {
            UploadError::Rejected(msg) => {
                assert!(msg.starts_with("HTTP 500: "), "{msg}");
                assert!(msg.len() <= MAX_ERR_CHARS + 20, "untruncated error length {}", msg.len());
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn permanent_upload_is_offered_only_for_host_failures_that_fit() {
        let down = UploadError::Network("down".into());
        assert!(can_offer_permanent(&down, CATBOX_MAX_BYTES));
        assert!(can_offer_permanent(&UploadError::Rejected("HTTP 500".into()), 1));
        assert!(!can_offer_permanent(&down, CATBOX_MAX_BYTES + 1));
        assert!(!can_offer_permanent(&down, 0));
        let big = UploadError::TooLarge { size: 2, limit: 1 };
        assert!(!can_offer_permanent(&big, 2));
    }

    #[test]
    fn upload_rejects_empty_file_and_directory() {
        let dir = std::env::temp_dir().join(format!("zc-litterbox-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.mp4");
        std::fs::write(&empty, b"").unwrap();

        assert!(matches!(upload(&dir), Err(UploadError::Rejected(_))));
        assert!(matches!(upload(&empty), Err(UploadError::Rejected(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
