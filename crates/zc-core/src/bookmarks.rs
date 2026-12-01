//! Bookmarks: moments marked while a recording runs, kept beside the video so the editor and the
//! player can show them. One plain-text file per video, one line per bookmark: the time in
//! milliseconds from the start of the video, optionally followed by a tab and the id of the
//! auto-clip event that made it (`kill`, `multi_kill`, ...), so events show as markers too.
//! Appending a line is all a bookmark costs, so a crash
//! never loses the earlier ones.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::time::Hns;

/// Where `video`'s bookmarks live: the same name with the extension `bookmarks`.
#[must_use]
pub fn sidecar(video: &Path) -> PathBuf {
    video.with_extension("bookmarks")
}

/// A moment on a video's timeline: a plain bookmark (`kind` is `None`) or an auto-clip event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Marker {
    /// Position from the start of the video.
    pub at: Hns,
    /// The auto-clip event id, see [`crate::auto_clip::event_name`].
    pub kind: Option<String>,
}

fn parse_line(line: &str) -> Option<Marker> {
    let (ms, kind) = line.split_once('\t').unwrap_or((line, ""));
    let at = Hns::from_millis(ms.trim().parse::<i64>().ok()?);
    let kind = Some(kind.trim()).filter(|k| !k.is_empty()).map(str::to_owned);
    Some(Marker { at, kind })
}

fn format_line(marker: &Marker) -> String {
    let ms = marker.at.as_millis().max(0);
    match &marker.kind {
        Some(kind) => format!("{ms}\t{kind}"),
        None => ms.to_string(),
    }
}

/// The markers of `video`, earliest first. A missing or unreadable file is no markers, and lines
/// that don't start with a number are skipped.
#[must_use]
pub fn load_markers(video: &Path) -> Vec<Marker> {
    let text = std::fs::read_to_string(sidecar(video)).unwrap_or_default();
    let mut marks: Vec<Marker> = text.lines().filter_map(parse_line).collect();
    marks.sort_by_key(|m| m.at);
    marks
}

/// The times of all of `video`'s markers, earliest first.
#[must_use]
pub fn load(video: &Path) -> Vec<Hns> {
    load_markers(video).into_iter().map(|m| m.at).collect()
}

/// Adds `marker` to `video`'s file.
///
/// # Errors
/// When the file can't be opened or written.
pub fn add_marker(video: &Path, marker: &Marker) -> io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(sidecar(video))?;
    writeln!(file, "{}", format_line(marker))
}

/// Adds a plain bookmark at `at` to `video`'s file.
///
/// # Errors
/// When the file can't be opened or written.
pub fn add(video: &Path, at: Hns) -> io::Result<()> {
    add_marker(video, &Marker { at, kind: None })
}

/// The markers inside `start..=end`, moved so `start` is zero: what a clip cut from that window
/// of a longer timeline keeps.
#[must_use]
pub fn shifted_window(markers: &[Marker], start: Hns, end: Hns) -> Vec<Marker> {
    markers
        .iter()
        .filter(|m| m.at >= start && m.at <= end)
        .map(|m| Marker { at: m.at - start, kind: m.kind.clone() })
        .collect()
}

/// Moves `from`'s bookmarks along when the video is renamed to `to`. Nothing to move is fine.
pub fn rename(from: &Path, to: &Path) {
    let (old, new) = (sidecar(from), sidecar(to));
    if old.is_file() {
        let _ = std::fs::rename(old, new);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmarks_are_kept_in_order_and_follow_a_rename() {
        let dir = std::env::temp_dir().join(format!("zc-bookmarks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("a clip.mp4");
        assert!(load(&video).is_empty());
        add(&video, Hns::from_secs(30)).unwrap();
        add(&video, Hns::from_secs(5)).unwrap();
        assert_eq!(load(&video), [Hns::from_secs(5), Hns::from_secs(30)]);
        let renamed = dir.join("b clip.mp4");
        rename(&video, &renamed);
        assert!(load(&video).is_empty());
        assert_eq!(load(&renamed).len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn events_round_trip_and_old_lines_still_parse() {
        let m = Marker { at: Hns::from_secs(2), kind: Some("kill".into()) };
        assert_eq!(format_line(&m), "2000\tkill");
        assert_eq!(parse_line("2000\tkill"), Some(m));
        assert_eq!(parse_line("1500"), Some(Marker { at: Hns::from_millis(1500), kind: None }));
        assert_eq!(parse_line("1500\t "), Some(Marker { at: Hns::from_millis(1500), kind: None }));
        assert_eq!(parse_line("nope\tkill"), None);
    }

    #[test]
    fn a_window_keeps_its_markers_shifted() {
        let mk = |s, k: Option<&str>| Marker { at: Hns::from_secs(s), kind: k.map(str::to_owned) };
        let all = [mk(5, None), mk(12, Some("kill")), mk(20, Some("ace")), mk(40, None)];
        let got = shifted_window(&all, Hns::from_secs(10), Hns::from_secs(30));
        assert_eq!(got, [mk(2, Some("kill")), mk(10, Some("ace"))]);
    }
}
