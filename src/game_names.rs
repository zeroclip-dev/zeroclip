//! Finds a proper title ("Counter-Strike 2") for a game's executable ("cs2.exe").
//!
//! Tried in order, cheapest first: the local Steam library, the Epic Games launcher's manifests,
//! the on-disk cache, then one Steam store search. The search sends only the cleaned game name
//! (never a path or anything else), and a failed request is not cached, so offline just retries
//! later. Blocking: call it off the UI thread.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use zc_core::game_name::clean_exe_name;
use zc_core::profile::exe_name;

/// Serializes read-modify-write updates to `game_names.json` so concurrent lookups never clobber
/// each other's cached entries. Never held across network requests.
static CACHE_LOCK: Mutex<()> = Mutex::new(());

/// The title for `exe`, or `None` when nothing better than [`clean_exe_name`] was found.
pub fn lookup(cache_file: &Path, exe: &str) -> Option<String> {
    if let Some(title) = crate::ui::art::steam_title(exe).or_else(|| epic_title(exe)) {
        return Some(title);
    }
    let key = exe_name(exe).to_ascii_lowercase();
    {
        let _guard = CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cache = read_cache(cache_file);
        if let Some(known) = cache.get(&key) {
            return (!known.is_empty()).then(|| known.clone());
        }
    }
    // A failed request leaves the cache alone; an answer, even "no match", is kept.
    let found = steam_store_search(&clean_exe_name(exe)).ok()?;
    update_cache(cache_file, key, found.clone().unwrap_or_default());
    found
}

/// Title from an Epic launcher manifest whose launch executable is `exe`.
fn epic_title(exe: &str) -> Option<String> {
    let dir =
        Path::new(&std::env::var_os("ProgramData")?).join(r"Epic\EpicGamesLauncher\Data\Manifests");
    let want = exe_name(exe);
    std::fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
        let text = std::fs::read_to_string(entry.path()).ok()?;
        epic_title_from_manifest(&text, want)
    })
}

/// The `DisplayName` of an Epic `.item` manifest (JSON) launching `exe`.
fn epic_title_from_manifest(json: &str, exe: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let launch = v.get("LaunchExecutable")?.as_str()?;
    if !exe_name(launch).eq_ignore_ascii_case(exe) {
        return None;
    }
    let name = v.get("DisplayName")?.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Searches the Steam store (no key needed). `Ok(None)` is a real "no such game".
fn steam_store_search(name: &str) -> anyhow::Result<Option<String>> {
    let url = format!(
        "https://store.steampowered.com/api/storesearch/?l=english&cc=us&term={}",
        percent_encode(name)
    );
    let body = crate::update::curl(&url, None, 10, 1 << 20)?;
    Ok(best_match(&String::from_utf8_lossy(&body), name))
}

/// The first search result whose name starts with `wanted` (ignoring case and punctuation), so a
/// loose hit such as a sequel's DLC for a one-word exe name is not taken for the game.
fn best_match(json: &str, wanted: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let want = squash(wanted);
    if want.is_empty() {
        return None;
    }
    let names: Vec<&str> =
        v.get("items")?.as_array()?.iter().filter_map(|i| i.get("name")?.as_str()).collect();
    let exact = names.iter().find(|n| squash(n) == want);
    exact.or_else(|| names.iter().find(|n| squash(n).starts_with(&want))).map(|n| (*n).to_owned())
}

/// Lower-case letters and digits only, for comparing titles.
fn squash(s: &str) -> String {
    s.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect()
}

fn percent_encode(s: &str) -> String {
    s.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
        out
    })
}

fn read_cache(path: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn update_cache(path: &Path, key: String, value: String) {
    let _guard = CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cache = read_cache(path);
    cache.insert(key, value);
    write_cache(path, &cache);
}

fn write_cache(path: &Path, cache: &HashMap<String, String>) {
    // A cache that fails to save only costs one more lookup next time.
    if let Ok(bytes) = serde_json::to_vec(cache) {
        let _ = crate::paths::write_atomic(path, &bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epic_manifest_matches_on_launch_exe() {
        let json = r#"{"DisplayName":"Fortnite","LaunchExecutable":"FortniteGame/Binaries/Win64/FortniteClient-Win64-Shipping.exe"}"#;
        assert_eq!(
            epic_title_from_manifest(json, "fortniteclient-win64-shipping.exe").as_deref(),
            Some("Fortnite")
        );
        assert_eq!(epic_title_from_manifest(json, "other.exe"), None);
        assert_eq!(epic_title_from_manifest("not json", "a.exe"), None);
    }

    #[test]
    fn search_result_must_start_with_the_wanted_name() {
        let json = r#"{"items":[{"name":"Hades II"},{"name":"Hades"}]}"#;
        assert_eq!(best_match(json, "Hades").as_deref(), Some("Hades"), "exact beats prefix");
        assert_eq!(best_match(json, "hades 2").as_deref(), None);
        assert_eq!(
            best_match(r#"{"items":[{"name":"Hades II"}]}"#, "Hades").as_deref(),
            Some("Hades II")
        );
        assert_eq!(best_match(json, "Hollow Knight"), None);
        assert_eq!(best_match("{}", "Hades"), None);
        assert_eq!(best_match(json, ""), None);
    }

    #[test]
    fn terms_are_percent_encoded() {
        assert_eq!(percent_encode("Rainbow Six & Co"), "Rainbow%20Six%20%26%20Co");
    }

    #[test]
    fn concurrent_cache_updates_preserve_every_entry() {
        let dir = std::env::temp_dir().join(format!("zc-game-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache_file = dir.join("game_names.json");

        std::thread::scope(|scope| {
            for i in 0..8 {
                let path = cache_file.clone();
                scope.spawn(move || {
                    update_cache(&path, format!("game{i}.exe"), format!("Game {i}"));
                });
            }
        });

        let cache = read_cache(&cache_file);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(cache.len(), 8);
        for i in 0..8 {
            assert_eq!(
                cache.get(&format!("game{i}.exe")).map(String::as_str),
                Some(format!("Game {i}").as_str())
            );
        }
    }
}
