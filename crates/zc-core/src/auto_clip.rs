//! Auto clips: the games ZeroClip can watch, the events it can save a clip for, and each
//! profile's switches. Pure data; the event sources live in `zc-engine`.

use serde::{Deserialize, Serialize};

use crate::profile::exe_name;

/// Games that share what happens in them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoGame {
    /// Counter-Strike 2, through Game State Integration.
    Cs2,
    /// War Thunder, through its local API.
    WarThunder,
    /// Deadlock, by reading its kill banner off the captured frames (OCR).
    Deadlock,
    /// Rainbow Six Siege, through the per-round replay files it writes after each round.
    Siege,
}

/// One thing that can happen in a game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventInfo {
    /// Stable id, stored in profiles.
    pub id: &'static str,
    /// What a toast and a clip title call it.
    pub name: &'static str,
    /// What the toggle chip says.
    pub chip: &'static str,
    /// Whether a new profile has it on.
    pub default_on: bool,
}

const fn ev(id: &'static str, name: &'static str, default_on: bool) -> EventInfo {
    EventInfo { id, name, chip: name, default_on }
}

const MULTI_KILL: EventInfo =
    EventInfo { id: "multi_kill", name: "Multi-kill", chip: "Multi-kill (2+)", default_on: true };

const CS2_EVENTS: [EventInfo; 8] = [
    ev("kill", "Kill", false),
    ev("headshot", "Headshot", false),
    MULTI_KILL,
    ev("ace", "Ace", true),
    ev("mvp", "Round MVP", true),
    ev("bomb_planted", "Bomb planted", false),
    ev("bomb_defused", "Bomb defused", true),
    ev("death", "Death", false),
];

const WT_EVENTS: [EventInfo; 4] = [
    ev("kill", "Kill", true),
    MULTI_KILL,
    ev("set_afire", "Set on fire", false),
    ev("death", "Death", false),
];

const DL_EVENTS: [EventInfo; 2] = [ev("kill", "Kill", true), MULTI_KILL];
const SIEGE_EVENTS: [EventInfo; 4] = [
    ev("kill", "Kill", false),
    ev("headshot", "Headshot", false),
    MULTI_KILL,
    ev("ace", "Ace", true),
];

/// Event ids, most notable first. Decides the title of a clip that joins several events.
const NOTABLE: [&str; 9] = [
    "ace",
    "multi_kill",
    "mvp",
    "bomb_defused",
    "headshot",
    "bomb_planted",
    "kill",
    "set_afire",
    "death",
];

impl AutoGame {
    /// The game running `exe` (a file name or a path), if auto clips support it.
    #[must_use]
    pub fn from_exe(exe: &str) -> Option<Self> {
        let name = exe_name(exe);
        [Self::Cs2, Self::WarThunder, Self::Deadlock, Self::Siege]
            .into_iter()
            .find(|g| g.exes().iter().any(|e| e.eq_ignore_ascii_case(name)))
    }

    /// Every executable name the game runs as. The first is the one its profile is keyed by.
    #[must_use]
    pub fn exes(self) -> &'static [&'static str] {
        match self {
            Self::Cs2 => &["cs2.exe"],
            Self::WarThunder => &["aces.exe"],
            // The BattlEye and Vulkan launchers run as their own executables.
            Self::Deadlock => &["project8.exe", "deadlock.exe"],
            Self::Siege => &["RainbowSix.exe", "RainbowSix_Vulkan.exe", "RainbowSix_BE.exe"],
        }
    }

    /// The executable the game's profile is keyed by.
    #[must_use]
    pub fn exe(self) -> &'static str {
        match self {
            Self::Cs2 => "cs2.exe",
            Self::WarThunder => "aces.exe",
            Self::Deadlock => "project8.exe",
            Self::Siege => "RainbowSix.exe",
        }
    }

    /// The game's name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Cs2 => "Counter-Strike 2",
            Self::WarThunder => "War Thunder",
            Self::Deadlock => "Deadlock",
            Self::Siege => "Rainbow Six Siege",
        }
    }

    /// The events the game offers, in the order the profile shows them.
    #[must_use]
    pub fn events(self) -> &'static [EventInfo] {
        match self {
            Self::Cs2 => &CS2_EVENTS,
            Self::WarThunder => &WT_EVENTS,
            Self::Deadlock => &DL_EVENTS,
            Self::Siege => &SIEGE_EVENTS,
        }
    }
}

/// An event's display name, from its id.
#[must_use]
pub fn event_name(id: &str) -> Option<&'static str> {
    CS2_EVENTS
        .iter()
        .chain(&WT_EVENTS)
        .chain(&DL_EVENTS)
        .chain(&SIEGE_EVENTS)
        .find(|e| e.id == id)
        .map(|e| e.name)
}

/// The id of the more notable of two events (the first wins a tie).
#[must_use]
pub fn more_notable<'a>(a: &'a str, b: &'a str) -> &'a str {
    let rank = |id: &str| NOTABLE.iter().position(|n| *n == id).unwrap_or(NOTABLE.len());
    if rank(b) < rank(a) { b } else { a }
}

/// Summarizes one or more combined auto-clip event ids into a concise, Windows-filename-safe
/// display title (e.g. `"2 Kills + Bomb defused"`, `"Ace + Bomb planted"`, `"Multi-kill"`).
#[must_use]
pub fn summarize_events(events: &[String]) -> String {
    let mut kill_count = 0usize;
    let mut has_ace = false;
    let mut has_multi = false;
    let mut has_hs = false;
    let mut secondary: Vec<&'static str> = Vec::new();

    for id in events {
        match id.as_str() {
            "kill" => kill_count += 1,
            "ace" => has_ace = true,
            "multi_kill" => has_multi = true,
            "headshot" => has_hs = true,
            other => {
                if !matches!(other, "") && !secondary.iter().any(|&s| s == other) {
                    if let Some(known) = NOTABLE.iter().copied().find(|&n| n == other) {
                        secondary.push(known);
                    }
                }
            }
        }
    }

    secondary.sort_by_key(|id| NOTABLE.iter().position(|n| n == id).unwrap_or(NOTABLE.len()));

    let primary = if has_ace || kill_count >= 5 {
        Some("Ace".to_owned())
    } else if kill_count >= 2 {
        Some(format!("{kill_count} Kills"))
    } else if has_multi {
        Some("Multi-kill".to_owned())
    } else if has_hs {
        Some("Headshot".to_owned())
    } else if kill_count == 1 {
        Some("Kill".to_owned())
    } else {
        None
    };

    let mut parts: Vec<String> = Vec::new();
    if let Some(p) = primary {
        parts.push(p);
    }
    for id in secondary.into_iter().take(2) {
        if let Some(name) = event_name(id) {
            parts.push(name.to_owned());
        }
    }

    if parts.is_empty() { "Event".to_owned() } else { parts.join(" + ") }
}

/// Display label for an auto-clip event id or pre-summarized title (e.g. `"multi_kill"` ->
/// `"Multi-kill"`, `"2 Kills + Bomb defused"` -> `"2 Kills + Bomb defused"`).
#[must_use]
pub fn display_event_label(raw: &str) -> String {
    event_name(raw).map(str::to_owned).unwrap_or_else(|| {
        let trimmed = raw.trim();
        if trimmed.is_empty() { "Event".to_owned() } else { trimmed.to_owned() }
    })
}

/// The label in a saved clip's file name: `Auto - Ace`. The Clips screen shows it as `Auto · Ace`.
#[must_use]
pub fn file_label(id: &str) -> String {
    format!("Auto - {}", display_event_label(id))
}

/// The port CS2 posts its game state to. The config file names it, and the engine listens on it.
pub const CS2_PORT: u16 = 27632;

/// The file name CS2 looks for in `game/csgo/cfg` to learn where to send its game state.
pub const CS2_CFG_FILE: &str = "gamestate_integration_zeroclip.cfg";

/// The text of CS2's Game State Integration file: where to post, the secret to sign with, and the
/// parts of the game to report (the player's own counters, the round and the map).
#[must_use]
pub fn cs2_cfg(token: &str) -> String {
    format!(
        "\"ZeroClip\"\n{{\n\
         \t\"uri\" \"http://127.0.0.1:{CS2_PORT}/\"\n\
         \t\"timeout\" \"5.0\"\n\
         \t\"buffer\" \"0.1\"\n\
         \t\"throttle\" \"0.1\"\n\
         \t\"heartbeat\" \"10.0\"\n\
         \t\"auth\"\n\t{{\n\t\t\"token\" \"{token}\"\n\t}}\n\
         \t\"data\"\n\t{{\n\
         \t\t\"provider\" \"1\"\n\
         \t\t\"map\" \"1\"\n\
         \t\t\"round\" \"1\"\n\
         \t\t\"player_id\" \"1\"\n\
         \t\t\"player_state\" \"1\"\n\
         \t\t\"player_match_stats\" \"1\"\n\
         \t}}\n}}\n"
    )
}

/// A fresh random secret for the config file: 128 bits as hex, from the OS-seeded hasher keys the
/// standard library already uses to protect its hash maps.
#[must_use]
pub fn new_token() -> String {
    use std::hash::{BuildHasher, Hasher, RandomState};
    let word = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", word(), word())
}

/// A profile's auto clip switches.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoClips {
    /// Save a clip when something happens in this game.
    pub enabled: bool,
    /// Ids of the events that save a clip. `None` means the game's defaults.
    pub events: Option<Vec<String>>,
    /// The player's in-game name (War Thunder only: its API doesn't say who you are).
    pub nickname: String,
}

impl AutoClips {
    /// Whether event `id` of `game` saves a clip.
    #[must_use]
    pub fn is_on(&self, game: AutoGame, id: &str) -> bool {
        match &self.events {
            Some(ids) => ids.iter().any(|i| i == id),
            None => game.events().iter().any(|e| e.id == id && e.default_on),
        }
    }

    /// Ids of the events that save a clip, in the game's order.
    #[must_use]
    pub fn active_events(&self, game: AutoGame) -> Vec<String> {
        game.events().iter().filter(|e| self.is_on(game, e.id)).map(|e| e.id.to_owned()).collect()
    }

    /// Flips event `id` of `game`.
    pub fn toggle(&mut self, game: AutoGame, id: &str) {
        let mut ids = self.active_events(game);
        match ids.iter().position(|i| i == id) {
            Some(at) => {
                ids.remove(at);
            }
            None => ids.push(id.to_owned()),
        }
        self.events = Some(ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn games_are_found_by_exe_name() {
        assert_eq!(AutoGame::from_exe(r"C:\x\CS2.exe"), Some(AutoGame::Cs2));
        assert_eq!(AutoGame::from_exe("aces.exe"), Some(AutoGame::WarThunder));
        assert_eq!(AutoGame::from_exe("Project8.exe"), Some(AutoGame::Deadlock));
        assert_eq!(AutoGame::from_exe("deadlock.exe"), Some(AutoGame::Deadlock));
        assert_eq!(AutoGame::from_exe(r"E:\S\RainbowSix_BE.exe"), Some(AutoGame::Siege));
        assert_eq!(AutoGame::from_exe("rainbowsix_vulkan.exe"), Some(AutoGame::Siege));
        assert_eq!(AutoGame::from_exe("valorant.exe"), None);
        assert_eq!(AutoGame::from_exe("*"), None);
    }

    #[test]
    fn defaults_follow_the_game() {
        let a = AutoClips::default();
        assert_eq!(a.active_events(AutoGame::Cs2), ["multi_kill", "ace", "mvp", "bomb_defused"]);
        assert_eq!(a.active_events(AutoGame::WarThunder), ["kill", "multi_kill"]);
        assert_eq!(a.active_events(AutoGame::Deadlock), ["kill", "multi_kill"]);
        assert_eq!(a.active_events(AutoGame::Siege), ["multi_kill", "ace"]);
    }

    #[test]
    fn toggling_keeps_the_games_order() {
        let mut a = AutoClips::default();
        a.toggle(AutoGame::Cs2, "kill");
        a.toggle(AutoGame::Cs2, "ace");
        assert_eq!(a.active_events(AutoGame::Cs2), ["kill", "multi_kill", "mvp", "bomb_defused"]);
        assert!(a.is_on(AutoGame::Cs2, "kill") && !a.is_on(AutoGame::Cs2, "ace"));
    }

    #[test]
    fn an_old_profile_without_auto_clips_loads_with_defaults() {
        let a: AutoClips = toml::from_str("").unwrap();
        assert!(!a.enabled && a.events.is_none() && a.nickname.is_empty());
        let round: AutoClips = toml::from_str(&toml::to_string(&a).unwrap()).unwrap();
        assert_eq!(round, a);
    }

    #[test]
    fn cs2_cfg_names_the_port_the_token_and_the_data_it_needs() {
        let cfg = cs2_cfg("abc123");
        assert!(cfg.starts_with("\"ZeroClip\"\n{"));
        assert!(cfg.contains("\"uri\" \"http://127.0.0.1:27632/\""));
        assert!(cfg.contains("\"token\" \"abc123\""));
        for key in ["provider", "map", "round", "player_id", "player_state", "player_match_stats"] {
            assert!(cfg.contains(&format!("\"{key}\" \"1\"")), "{key}");
        }
        assert_eq!(cfg.matches('{').count(), cfg.matches('}').count());
    }

    #[test]
    fn tokens_are_32_hex_digits_and_differ() {
        let (a, b) = (new_token(), new_token());
        assert!(a.len() == 32 && a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
    #[test]
    fn the_more_notable_event_names_a_joined_clip() {
        assert_eq!(more_notable("kill", "ace"), "ace");
        assert_eq!(more_notable("multi_kill", "kill"), "multi_kill");
        assert_eq!(more_notable("death", "death"), "death");
        assert_eq!(file_label("multi_kill"), "Auto - Multi-kill");
    }

    #[test]
    fn summarize_events_builds_count_and_mixed_titles() {
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert_eq!(summarize_events(&s(&["kill", "kill", "multi_kill"])), "2 Kills");
        assert_eq!(
            summarize_events(&s(&["kill", "headshot", "kill", "bomb_defused"])),
            "2 Kills + Bomb defused"
        );
        assert_eq!(summarize_events(&s(&["kill", "mvp"])), "Kill + Round MVP");
        assert_eq!(summarize_events(&s(&["kill", "kill", "kill", "kill", "kill"])), "Ace");
        assert_eq!(summarize_events(&s(&["ace", "bomb_planted"])), "Ace + Bomb planted");
        assert_eq!(summarize_events(&s(&["headshot", "death"])), "Headshot + Death");
        assert_eq!(summarize_events(&[]), "Event");
        assert_eq!(display_event_label("multi_kill"), "Multi-kill");
        assert_eq!(display_event_label("2 Kills + Bomb defused"), "2 Kills + Bomb defused");
        assert_eq!(file_label("2 Kills + Bomb defused"), "Auto - 2 Kills + Bomb defused");
    }
}
