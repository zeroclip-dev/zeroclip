//! The links shared to Litterbox (or Catbox, when Litterbox failed), kept in `share_links.json` so
//! the Shared links screen can show which are still live. Litterbox deletes a file
//! `LIFETIME_SECS` after upload, so the clock alone says when a link expires; a Catbox link never
//! expires. The screen also asks the server (see `ui/links.rs`).

use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use zc_destinations::litterbox::{LIFETIME_SECS, is_permanent};

/// One shared clip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedLink {
    pub url: String,
    /// The clip's file name when it was shared.
    pub name: String,
    /// Unix seconds.
    pub shared_at: u64,
    /// Unix seconds; the link is dead from this second on. `None` for a permanent link.
    #[serde(default)]
    pub expires_at: Option<u64>,
}

/// What the clock says about a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    Live {
        remaining_secs: u64,
    },
    /// Never expires (Catbox).
    Permanent,
    Expired,
}

impl LinkState {
    /// Whether the link should still work: not expired by the clock.
    pub fn is_live(self) -> bool {
        !matches!(self, Self::Expired)
    }
}

impl SharedLink {
    /// The state at `now` (unix seconds). The expiry second itself is already expired.
    pub fn state(&self, now: u64) -> LinkState {
        let Some(expires_at) = self.expires_at else { return LinkState::Permanent };
        match expires_at.checked_sub(now) {
            Some(remaining_secs) if remaining_secs > 0 => LinkState::Live { remaining_secs },
            _ => LinkState::Expired,
        }
    }
}

/// "2 days left", "5 h left", "12 min left".
pub fn remaining_label(secs: u64) -> String {
    const HOUR: u64 = 3_600;
    if secs >= 48 * HOUR {
        format!("{} days left", secs / (24 * HOUR))
    } else if secs >= HOUR {
        format!("{} h left", secs / HOUR)
    } else if secs >= 60 {
        format!("{} min left", secs / 60)
    } else {
        "less than a minute left".to_owned()
    }
}

/// The current unix time in seconds.
pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Every link shared so far, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareLinks {
    pub links: Vec<SharedLink>,
}

impl ShareLinks {
    /// Reads `path`. A missing file is an empty list; a damaged one is too, with a warning.
    pub fn load(path: &Path) -> Self {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                tracing::warn!(error = %e, "couldn't read the shared links file");
                return Self::default();
            }
        };
        serde_json::from_str(&text).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "the shared links file is damaged; starting empty");
            Self::default()
        })
    }

    /// Writes to a unique temp file next to `path`, flushes it, and renames it over, so a crash
    /// or concurrent save can't leave half a file.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        crate::paths::write_atomic(path, &bytes)
    }

    /// Records a link shared at `now`.
    pub fn add(&mut self, name: String, url: String, now: u64) {
        let expires_at = (!is_permanent(&url)).then_some(now + LIFETIME_SECS);
        self.links.insert(0, SharedLink { url, name, shared_at: now, expires_at });
    }

    /// Forgets `url`. The file stays on the host (until it expires, for Litterbox).
    pub fn remove(&mut self, url: &str) {
        self.links.retain(|l| l.url != url);
    }

    /// Drops every link the clock says is expired; returns how many.
    pub fn clear_expired(&mut self, now: u64) -> usize {
        let before = self.links.len();
        self.links.retain(|l| l.state(now).is_live());
        before - self.links.len()
    }

    pub fn len(&self) -> usize {
        self.links.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(url: &str, shared_at: u64) -> SharedLink {
        SharedLink {
            url: url.into(),
            name: "clip.mp4".into(),
            shared_at,
            expires_at: Some(shared_at + LIFETIME_SECS),
        }
    }

    #[test]
    fn catbox_links_never_expire() {
        let mut s = ShareLinks::default();
        s.add("a.mp4".into(), "https://files.catbox.moe/a.mp4".into(), 10);
        assert_eq!(s.links[0].expires_at, None);
        assert_eq!(s.links[0].state(u64::MAX), LinkState::Permanent);
        assert_eq!(s.clear_expired(u64::MAX), 0);
    }

    #[test]
    fn old_file_without_permanent_links_still_loads() {
        let json = r#"{"links":[{"url":"https://litter.catbox.moe/a.mp4","name":"a","shared_at":5,"expires_at":99}]}"#;
        let s: ShareLinks = serde_json::from_str(json).unwrap();
        assert_eq!(s.links[0].expires_at, Some(99));
    }

    #[test]
    fn expiry_second_is_expired() {
        let l = link("https://x/a", 1_000);
        let end = 1_000 + LIFETIME_SECS;
        assert_eq!(l.state(1_000), LinkState::Live { remaining_secs: LIFETIME_SECS });
        assert_eq!(l.state(end - 1), LinkState::Live { remaining_secs: 1 });
        assert_eq!(l.state(end), LinkState::Expired);
        assert_eq!(l.state(end + 1), LinkState::Expired);
    }

    #[test]
    fn labels_pick_a_unit() {
        assert_eq!(remaining_label(72 * 3_600), "3 days left");
        assert_eq!(remaining_label(48 * 3_600), "2 days left");
        assert_eq!(remaining_label(48 * 3_600 - 1), "47 h left");
        assert_eq!(remaining_label(5 * 3_600 + 10), "5 h left");
        assert_eq!(remaining_label(3_600), "1 h left");
        assert_eq!(remaining_label(3_599), "59 min left");
        assert_eq!(remaining_label(12 * 60), "12 min left");
        assert_eq!(remaining_label(59), "less than a minute left");
        assert_eq!(remaining_label(0), "less than a minute left");
    }

    #[test]
    fn add_puts_newest_first() {
        let mut s = ShareLinks::default();
        s.add("a.mp4".into(), "https://x/a".into(), 10);
        s.add("b.mp4".into(), "https://x/b".into(), 20);
        assert_eq!(s.len(), 2);
        assert_eq!(s.links[0].url, "https://x/b");
        assert_eq!(s.links[0].expires_at, Some(20 + LIFETIME_SECS));
    }

    #[test]
    fn remove_drops_only_that_link() {
        let mut s = ShareLinks::default();
        s.add("a".into(), "https://x/a".into(), 10);
        s.add("b".into(), "https://x/b".into(), 20);
        s.remove("https://x/a");
        assert_eq!(s.len(), 1);
        assert_eq!(s.links[0].url, "https://x/b");
    }

    #[test]
    fn clear_expired_keeps_live_links() {
        let mut s = ShareLinks::default();
        s.add("old".into(), "https://x/old".into(), 0);
        s.add("new".into(), "https://x/new".into(), 100_000);
        assert_eq!(s.clear_expired(LIFETIME_SECS), 1);
        assert_eq!(s.links.len(), 1);
        assert_eq!(s.links[0].url, "https://x/new");
        assert_eq!(s.clear_expired(LIFETIME_SECS), 0);
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zc-share-links-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("share_links.json");
        let mut s = ShareLinks::default();
        s.add("a.mp4".into(), "https://x/a".into(), 10);
        s.save(&path).unwrap();
        assert!(!path.with_extension("json.tmp").exists());
        assert_eq!(ShareLinks::load(&path), s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_or_corrupt_file_loads_empty() {
        let dir = temp_dir("corrupt");
        let path = dir.join("share_links.json");
        assert_eq!(ShareLinks::load(&path), ShareLinks::default());
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(ShareLinks::load(&path), ShareLinks::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
