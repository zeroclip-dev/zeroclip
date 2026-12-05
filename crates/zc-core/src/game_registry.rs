//! The games ZeroClip knows by executable name: a display name, a Steam app id when there is one,
//! and the auto clip feed that reads the game's events, when ZeroClip has one. Read from
//! `data/games.json`, which is compiled into the app, so a game is added by adding an entry.

use std::sync::OnceLock;

use serde::Deserialize;

use crate::auto_clip::AutoGame;
use crate::game_name::clean_exe_name;
use crate::profile::exe_name;

/// The bundled list. Each entry is one game; `feed` names an auto clip source (`cs2`,
/// `war_thunder`) and is absent for games that have no feed yet.
const GAMES_JSON: &str = include_str!("../data/games.json");

/// One game the registry knows.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct KnownGame {
    /// The executable file name, as the game ships it.
    pub exe: String,
    /// The name shown in the app.
    pub name: String,
    /// The Steam app id, when the game is on Steam.
    #[serde(default)]
    pub steam_app_id: Option<u32>,
    /// The auto clip source that reads this game's events, when there is one.
    #[serde(default)]
    pub feed: Option<String>,
}

/// Every known game, in file order. An unreadable list yields none, which the tests catch.
#[must_use]
pub fn all() -> &'static [KnownGame] {
    static GAMES: OnceLock<Vec<KnownGame>> = OnceLock::new();
    GAMES.get_or_init(|| serde_json::from_str(GAMES_JSON).unwrap_or_default())
}

/// The known game for `exe` (a file name or a path). Matching ignores ASCII case.
#[must_use]
pub fn find(exe: &str) -> Option<&'static KnownGame> {
    let name = exe_name(exe);
    if name.is_empty() {
        return None;
    }
    all().iter().find(|g| g.exe.eq_ignore_ascii_case(name))
}

/// The auto clip source a known game names, as an [`AutoGame`]. `None` for games without one.
#[must_use]
pub fn auto_game(exe: &str) -> Option<AutoGame> {
    match find(exe)?.feed.as_deref()? {
        "cs2" => Some(AutoGame::Cs2),
        "war_thunder" => Some(AutoGame::WarThunder),
        _ => None,
    }
}

/// The name to show for `exe`: the registry's name, or one worked out from the file name.
#[must_use]
pub fn display_name(exe: &str) -> String {
    find(exe).map_or_else(|| clean_exe_name(exe), |g| g.name.clone())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn the_bundled_list_parses_and_is_not_empty() {
        assert!(all().len() >= 6, "games.json failed to parse or is empty");
    }

    #[test]
    fn every_executable_appears_once() {
        let mut seen = HashSet::new();
        for game in all() {
            assert!(seen.insert(game.exe.to_ascii_lowercase()), "duplicate {}", game.exe);
        }
    }

    #[test]
    fn finds_a_game_by_path_or_bare_name_ignoring_case() {
        assert_eq!(find(r"D:\Games\cs2.exe").map(|g| g.name.as_str()), Some("Counter-Strike 2"));
        assert!(find("CS2.EXE").is_some());
        assert!(find("nothing-here.exe").is_none());
        assert!(find("").is_none());
    }

    #[test]
    fn feeds_map_to_auto_games() {
        assert_eq!(auto_game("cs2.exe"), Some(AutoGame::Cs2));
        assert_eq!(auto_game("aces.exe"), Some(AutoGame::WarThunder));
        assert_eq!(auto_game("dota2.exe"), None, "known, but no feed yet");
        assert_eq!(auto_game("unknown.exe"), None);
    }

    #[test]
    fn names_come_from_the_registry_or_the_file_name() {
        assert_eq!(display_name("dota2.exe"), "Dota 2");
        assert_eq!(display_name("Hades-Win64-Shipping.exe"), "Hades");
    }
}
