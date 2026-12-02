//! Loading and saving `settings.toml`.

use std::path::{Path, PathBuf};
use std::sync::{OnceLock, mpsc};

use anyhow::Context as _;
use zc_core::settings::Settings;

/// Loads settings, falling back to defaults when the file is missing. A file that
/// doesn't parse is moved aside to `settings.toml.bak` (so the user's edits aren't
/// lost) and defaults are used.
pub fn load(path: &Path) -> Settings {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::info!(path = %path.display(), "no settings file yet; using defaults");
            return Settings::default();
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "couldn't read settings; using defaults");
            return Settings::default();
        }
    };
    match toml::from_str(&text) {
        Ok(mut settings) => {
            Settings::sanitize_loaded(&mut settings);
            settings
        }
        Err(e) => {
            let backup = path.with_extension("toml.bak");
            tracing::warn!(error = %e, backup = %backup.display(), "settings file is invalid; using defaults");
            if let Err(e) = std::fs::rename(path, &backup) {
                tracing::warn!(error = %e, "couldn't back up the invalid settings file");
            }
            Settings::default()
        }
    }
}

enum WriteJob {
    Save { path: PathBuf, text: String, reply: Option<mpsc::Sender<anyhow::Result<()>>> },
    Flush(mpsc::Sender<()>),
}

static WRITER: OnceLock<Option<mpsc::Sender<WriteJob>>> = OnceLock::new();

fn writer() -> Option<&'static mpsc::Sender<WriteJob>> {
    WRITER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<WriteJob>();
            let spawned = std::thread::Builder::new()
                .name("zc-settings-writer".into())
                .spawn(move || writer_loop(rx));
            match spawned {
                Ok(_) => Some(tx),
                Err(error) => {
                    tracing::warn!(%error, "couldn't start settings writer thread");
                    None
                }
            }
        })
        .as_ref()
}

fn writer_loop(rx: mpsc::Receiver<WriteJob>) {
    let mut pending: Option<WriteJob> = None;
    loop {
        let job = match pending.take() {
            Some(job) => job,
            None => match rx.recv() {
                Ok(job) => job,
                Err(_) => return,
            },
        };
        match job {
            WriteJob::Save { path, mut text, reply } => {
                // Coalesce consecutive fire-and-forget saves to the same file so rapid window
                // resizes or volume tweaks perform one atomic sync instead of many.
                if reply.is_none() {
                    while let Ok(next) = rx.try_recv() {
                        match next {
                            WriteJob::Save { path: next_path, text: next_text, reply: None }
                                if next_path == path =>
                            {
                                text = next_text;
                            }
                            other => {
                                pending = Some(other);
                                break;
                            }
                        }
                    }
                }
                let result = write_settings_text(&path, &text);
                match reply {
                    Some(tx) => {
                        let _ = tx.send(result);
                    }
                    None => {
                        if let Err(error) = result {
                            tracing::warn!(
                                path = %path.display(),
                                error = %format!("{error:#}"),
                                "couldn't save settings"
                            );
                        }
                    }
                }
            }
            WriteJob::Flush(tx) => {
                let _ = tx.send(());
            }
        }
    }
}

fn write_settings_text(path: &Path, text: &str) -> anyhow::Result<()> {
    crate::paths::write_atomic(path, text.as_bytes())
        .with_context(|| format!("couldn't write {}", path.display()))?;
    tracing::info!(path = %path.display(), "settings saved");
    Ok(())
}

/// Saves settings atomically and synchronously through the serialized settings writer, so an
/// explicit save is strictly ordered after any prior [`save_async`] call and returns any I/O error.
pub fn save(path: &Path, settings: &Settings) -> anyhow::Result<()> {
    let text = toml::to_string_pretty(settings).context("couldn't serialise settings")?;
    if let Some(tx) = writer() {
        let (reply_tx, reply_rx) = mpsc::channel();
        if tx
            .send(WriteJob::Save {
                path: path.to_path_buf(),
                text: text.clone(),
                reply: Some(reply_tx),
            })
            .is_ok()
            && let Ok(result) = reply_rx.recv()
        {
            return result;
        }
    }
    write_settings_text(path, &text)
}

/// Queues an atomic settings save on the background writer thread without blocking the UI thread
/// on `sync_all()`. Consecutive async saves to the same path are coalesced in order.
pub fn save_async(path: &Path, settings: &Settings) {
    let text = match toml::to_string_pretty(settings) {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!(%error, "couldn't serialise settings");
            return;
        }
    };
    if let Some(tx) = writer()
        && tx
            .send(WriteJob::Save { path: path.to_path_buf(), text: text.clone(), reply: None })
            .is_ok()
    {
        return;
    }
    if let Err(error) = write_settings_text(path, &text) {
        tracing::warn!(path = %path.display(), error = %format!("{error:#}"), "couldn't save settings");
    }
}

/// Waits for every previously queued [`save_async`] write to finish on disk. Call on shutdown.
pub fn flush() {
    if let Some(tx) = writer() {
        let (done_tx, done_rx) = mpsc::channel();
        if tx.send(WriteJob::Flush(done_tx)).is_ok() {
            let _ = done_rx.recv();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A fresh, empty directory for one test.
    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("zeroclip-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = scratch_dir("missing");
        assert_eq!(load(&dir.join("settings.toml")), Settings::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = scratch_dir("round-trip");
        let path = dir.join("nested").join("settings.toml");
        let mut settings = Settings::default();
        settings.video.fps = 144;
        save(&path, &settings).unwrap();
        assert_eq!(load(&path), settings);
        assert!(!path.with_extension("toml.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_file_is_backed_up_and_replaced_by_defaults() {
        let dir = scratch_dir("invalid");
        let path = dir.join("settings.toml");
        std::fs::write(&path, "video = [not toml").unwrap();
        assert_eq!(load(&path), Settings::default());
        assert!(path.with_extension("toml.bak").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_async_and_sync_preserve_order() {
        let dir = scratch_dir("async-order");
        let path = dir.join("settings.toml");
        for fps in [30_u32, 60, 120, 144] {
            let mut s = Settings::default();
            s.video.fps = fps;
            save_async(&path, &s);
        }
        let mut final_settings = Settings::default();
        final_settings.video.fps = 240;
        save(&path, &final_settings).unwrap();
        flush();
        assert_eq!(load(&path).video.fps, 240);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
