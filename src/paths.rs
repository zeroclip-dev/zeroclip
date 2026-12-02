//! Where ZeroClip keeps its files.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context as _;
use directories::{ProjectDirs, UserDirs};

/// Resolved locations. On Windows:
///
/// | What | Where |
/// |---|---|
/// | settings | `%APPDATA%\ZeroClip\config\settings.toml` |
/// | logs | `%LOCALAPPDATA%\ZeroClip\data\logs\` |
/// | metadata database | `%LOCALAPPDATA%\ZeroClip\data\zeroclip.db` |
/// | shared links | `%LOCALAPPDATA%\ZeroClip\data\share_links.json` |
/// | recordings (default) | `<Videos>\ZeroClip\` |
#[derive(Clone, Debug)]
pub struct AppPaths {
    /// The settings file.
    pub settings_file: PathBuf,
    /// Rolling log files.
    pub logs_dir: PathBuf,
    /// Program icons, as PNGs, for the game list.
    pub icons_dir: PathBuf,
    /// Game titles found for executables, so each is looked up once.
    pub game_names_file: PathBuf,
    /// The links shared to Litterbox, for the Shared links screen.
    pub share_links_file: PathBuf,
    /// The metadata database (waveform cache).
    pub db_file: PathBuf,
    /// Where recordings go unless the settings say otherwise.
    pub default_output_dir: PathBuf,
}

impl AppPaths {
    /// Resolves the standard locations for the current user.
    pub fn resolve() -> anyhow::Result<Self> {
        let project = ProjectDirs::from("", "", "ZeroClip")
            .context("couldn't find the user's home folder")?;
        let videos = UserDirs::new()
            .and_then(|user| user.video_dir().map(Path::to_path_buf))
            .unwrap_or_else(|| project.data_local_dir().to_path_buf());
        Ok(Self {
            settings_file: project.config_dir().join("settings.toml"),
            logs_dir: project.data_local_dir().join("logs"),
            icons_dir: project.data_local_dir().join("icons"),
            game_names_file: project.data_local_dir().join("game_names.json"),
            share_links_file: project.data_local_dir().join("share_links.json"),
            db_file: project.data_local_dir().join("zeroclip.db"),
            default_output_dir: videos.join("ZeroClip"),
        })
    }
}

/// Monotonic suffix so concurrent atomic writes in the same process never share a temp filename.
static ATOMIC_SEQ: AtomicU64 = AtomicU64::new(0);

/// Builds a unique temporary path beside `path` using the current PID and an atomic counter.
fn unique_temp_path(path: &Path) -> PathBuf {
    let seq = ATOMIC_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut name =
        path.file_name().map(OsStr::to_os_string).unwrap_or_else(|| OsString::from("file"));
    name.push(format!(".{pid}.{seq}.tmp"));
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(name),
        _ => PathBuf::from(name),
    }
}

/// Atomically writes `bytes` to `path` via a unique temp file in the same directory, flushes it
/// to disk (`sync_all`), and renames it into place. Removes the temp file on failure.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = unique_temp_path(path);
    let write_result = (|| -> io::Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(bytes)?;
        // Flush before the rename, or a power cut can leave the target pointing at empty data.
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_creates_dirs_replaces_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!("zc-atomic-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("data.txt");

        write_atomic(&path, b"first").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");

        write_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");

        let entries: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("data.txt")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_temp_paths_never_collide() {
        let path = Path::new("settings.toml");
        let a = unique_temp_path(path);
        let b = unique_temp_path(path);
        assert_ne!(a, b);
    }
}
