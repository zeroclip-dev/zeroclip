//! Focus prompt: what a focus change to another app means while a game is tracked.
//!
//! Pure decision logic. The engine owns the debounces and the banner state; this module says
//! what each focus change means, and which pairs have been asked about.

use std::time::Duration;

use crate::auto_clip::AutoGame;
use crate::profile::exe_name;

/// How long a candidate must keep focus before the user is asked, so alt-tab flicks don't
/// prompt.
pub const DEBOUNCE: Duration = Duration::from_secs(3);

/// How long an unprofiled fullscreen game must keep focus before it is auto-tracked with the
/// default profile, so transient splash screens don't accidentally start capture.
pub const AUTO_TRACK_DEBOUNCE: Duration = Duration::from_millis(1500);

/// Windows shell hosts that are never a game candidate and never clear an open focus prompt.
const SHELL_EXES: &[&str] = &[
    "explorer.exe",
    "SearchHost.exe",
    "SearchApp.exe",
    "ShellExperienceHost.exe",
    "StartMenuExperienceHost.exe",
    "TextInputHost.exe",
    "LockApp.exe",
    "ScreenClippingHost.exe",
    "SnippingTool.exe",
    "dwm.exe",
];

/// System/game overlays and crosshair apps that take focus transiently without leaving the game.
const OVERLAY_EXES: &[&str] = &[
    "GameBar.exe",
    "GameBarFTServer.exe",
    "GameOverlayUI.exe",
    "steamwebhelper.exe",
    "NVIDIA Overlay.exe",
    "nvsphelper64.exe",
    "OpenCrosshair.exe",
    "CrosshairX.exe",
];

/// Common desktop tools, browsers, media players, launchers, and Steam utilities that should not
/// be auto-tracked or prompted as games unless the user explicitly created a profile for them.
const NON_GAME_EXES: &[&str] = &[
    "WindowsTerminal.exe",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "Code.exe",
    "devenv.exe",
    "brave.exe",
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "opera.exe",
    "vivaldi.exe",
    "Discord.exe",
    "Spotify.exe",
    "wmux.exe",
    "Taskmgr.exe",
    "ApplicationFrameHost.exe",
    "SystemSettings.exe",
    "steam.exe",
    "EpicGamesLauncher.exe",
    "EpicWebHelper.exe",
    "Battle.net.exe",
    "Agent.exe",
    "EADesktop.exe",
    "RiotClientServices.exe",
    "RiotClientUx.exe",
    "RiotClientCrashHandler.exe",
    "SocialClubHelper.exe",
    "obs64.exe",
    "vlc.exe",
    "mpv.exe",
    "mpc-hc64.exe",
    "wallpaper32.exe",
    "wallpaper64.exe",
    "LosslessScaling.exe",
    "Soundpad.exe",
    "blender.exe",
    "aseprite.exe",
    "vrmonitor.exe",
    "vrserver.exe",
];

/// Exact non-game bare executable names for generic launchers/installers/patchers.
const NON_GAME_GENERIC_EXES: &[&str] =
    &["launcher.exe", "setup.exe", "install.exe", "patcher.exe", "config.exe"];

/// Case-insensitive stem substrings identifying anti-cheat, crash handlers, updaters,
/// uninstallers, prerequisites, or bootstrappers that must never be auto-tracked as games.
const NON_GAME_STEM_SUBSTRINGS: &[&str] = &[
    "easyanticheat",
    "battleye",
    "crashreport",
    "crashhandler",
    "crashpad",
    "updater",
    "unins",
    "vcredist",
    "dxsetup",
    "ue4prereq",
    "ueprereq",
    "bootstrapper",
];

/// Normalized lowercase path markers (with `/` separators) for known PC game store libraries.
const KNOWN_STORE_PATH_MARKERS: &[&str] = &[
    "/steamapps/common/",
    "/epic games/",
    "/riot games/",
    "/xboxgames/",
    "/gog galaxy/games/",
    "/gog games/",
    "/ubisoft/ubisoft game launcher/games/",
    "/ea games/",
    "/origin games/",
    "/rockstar games/",
    "/hoyoplay/games/",
    "/genshin impact/",
    "/star rail/",
    "/wuthering waves/",
];

fn matches_any(exe: &str, list: &[&str]) -> bool {
    let name = exe_name(exe);
    !name.is_empty() && list.iter().any(|entry| name.eq_ignore_ascii_case(entry))
}

fn is_excluded_utility_stem(name: &str) -> bool {
    if AutoGame::from_exe(name).is_some() {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with("_be.exe") || NON_GAME_GENERIC_EXES.iter().any(|exact| lower == *exact) {
        return true;
    }
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    NON_GAME_STEM_SUBSTRINGS.iter().any(|needle| stem.contains(needle))
}

fn is_known_store_path(exe_path: &str) -> bool {
    let normalized = exe_path.replace('\\', "/").to_ascii_lowercase();
    KNOWN_STORE_PATH_MARKERS.iter().any(|marker| normalized.contains(marker))
}

/// Windows shell hosts (taskbar, Start, search, lock screen, snipping, DWM). Never a candidate.
#[must_use]
pub fn is_shell(exe: &str) -> bool {
    matches_any(exe, SHELL_EXES)
}

/// Transient overlays (Xbox Game Bar, Steam overlay, NVIDIA overlay, crosshair apps).
/// Focusing these must never pause capture, prompt, or clear an open focus prompt.
#[must_use]
pub fn is_transient_overlay(exe: &str) -> bool {
    matches_any(exe, OVERLAY_EXES)
}

/// True when `exe` is either a Windows shell host or a transient overlay.
#[must_use]
pub fn is_shell_or_overlay(exe: &str) -> bool {
    is_shell(exe) || is_transient_overlay(exe)
}

/// True when `exe` is a desktop tool, browser, launcher, utility, anti-cheat, installer, or
/// crash reporter that should not be auto-tracked as a game unless the user explicitly profiled it.
#[must_use]
pub fn is_non_game_app(exe: &str) -> bool {
    let name = exe_name(exe);
    !name.is_empty() && (matches_any(name, NON_GAME_EXES) || is_excluded_utility_stem(name))
}

/// Multi-signal classification of a foreground executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameDetection {
    /// Excluded (shell, overlay, utility, anti-cheat, launcher) or unprofiled windowed non-store
    /// app.
    NotGame,
    /// Tier 1: user created an explicit profile for this executable (overrides all denylists).
    Profiled,
    /// Tier 3: located under a known game-store install path (auto-detects even when windowed).
    KnownStorePath,
    /// Tier 4: standalone unprofiled fullscreen window not on any Tier 2 exclusion list.
    FullscreenHeuristic,
}

/// Pure, zero-I/O four-tier classifier for foreground executables:
/// 1. Explicit profile (`profiled == true`) overrides all exclusions.
/// 2. Shell/overlay, desktop utility, launcher, anti-cheat, or crash handler exclusions.
/// 3. Known game-store install path (works in windowed and borderless modes).
/// 4. Standalone fullscreen heuristic.
#[must_use]
pub fn classify_game_exe(exe_path: &str, profiled: bool, fullscreen: bool) -> GameDetection {
    if exe_name(exe_path).is_empty() {
        return GameDetection::NotGame;
    }
    if profiled {
        return GameDetection::Profiled;
    }
    if is_shell_or_overlay(exe_path) || is_non_game_app(exe_path) {
        return GameDetection::NotGame;
    }
    if is_known_store_path(exe_path) {
        return GameDetection::KnownStorePath;
    }
    if fullscreen {
        return GameDetection::FullscreenHeuristic;
    }
    GameDetection::NotGame
}

/// The app that took focus, as the decision needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Focused<'a> {
    /// The executable: a full path (preferred, enables Tier 3 store-path detection) or a bare
    /// file name.
    pub exe: &'a str,
    /// The profile set has an explicit profile for it.
    pub profiled: bool,
    /// The window covers its monitor, or is borderless on it (zc-input reports this).
    pub fullscreen: bool,
    /// ZeroClip's own window. Never prompts.
    pub ours: bool,
}

/// What a focus change does to the tracked game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusAction {
    /// Nothing changes: not a candidate, the tracked game itself, or a pair already asked.
    Ignore,
    /// Nothing is tracked and a profiled game took focus, so it is tracked at once.
    Track,
    /// Nothing is tracked and an unprofiled game (known store path or standalone fullscreen) took
    /// focus; track it with the default profile once it keeps focus for [`AUTO_TRACK_DEBOUNCE`].
    TrackAfterDebounce,
    /// A candidate for a game other than the tracked one: ask once it keeps focus for
    /// [`DEBOUNCE`].
    Ask,
}

/// Decides what a focus change means. `tracked` is the tracked game's exe, if any, and
/// `already_asked` says the (tracked, candidate) pair has prompted this session.
#[must_use]
pub fn on_focus(tracked: Option<&str>, focused: Focused<'_>, already_asked: bool) -> FocusAction {
    if focused.ours || is_shell_or_overlay(focused.exe) || exe_name(focused.exe).is_empty() {
        return FocusAction::Ignore;
    }
    let detection = classify_game_exe(focused.exe, focused.profiled, focused.fullscreen);
    let is_candidate = detection != GameDetection::NotGame;
    match tracked {
        None if detection == GameDetection::Profiled => FocusAction::Track,
        None if is_candidate => FocusAction::TrackAfterDebounce,
        None => FocusAction::Ignore,
        Some(current) if same_game(current, focused.exe) => {
            if focused.profiled {
                FocusAction::Track
            } else {
                FocusAction::Ignore
            }
        }
        Some(_) if already_asked => FocusAction::Ignore,
        Some(_) if is_candidate => FocusAction::Ask,
        Some(_) => FocusAction::Ignore,
    }
}

/// Whether two executables are the same game: equal file names, ignoring ASCII case.
#[must_use]
pub fn same_game(a: &str, b: &str) -> bool {
    exe_name(a).eq_ignore_ascii_case(exe_name(b))
}

/// The key a (current, candidate) pair is remembered by: lowercase file names.
#[must_use]
pub fn pair_key(current: &str, candidate: &str) -> (String, String) {
    (exe_name(current).to_ascii_lowercase(), exe_name(candidate).to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CS2: &str = r"C:\Games\cs2.exe";
    const R6: &str = r"D:\Games\RainbowSix.exe";
    const DISCORD: &str = r"C:\Apps\Discord.exe";
    const GAME: &str = r"E:\Games\Windowed.exe";

    fn app(exe: &str) -> Focused<'_> {
        Focused { exe, profiled: false, fullscreen: false, ours: false }
    }

    fn profiled(exe: &str) -> Focused<'_> {
        Focused { profiled: true, ..app(exe) }
    }

    fn fullscreen(exe: &str) -> Focused<'_> {
        Focused { fullscreen: true, ..app(exe) }
    }

    #[test]
    fn focus_prompt_profiled_game_is_tracked_when_nothing_is() {
        assert_eq!(on_focus(None, profiled(CS2), false), FocusAction::Track);
    }

    #[test]
    fn focus_prompt_unprofiled_windowed_or_non_game_app_is_ignored_when_idle() {
        assert_eq!(on_focus(None, app(DISCORD), false), FocusAction::Ignore);
        assert_eq!(on_focus(None, fullscreen(DISCORD), false), FocusAction::Ignore);
        assert_eq!(on_focus(None, fullscreen("chrome.exe"), false), FocusAction::Ignore);
        assert_eq!(on_focus(None, fullscreen("WindowsTerminal.exe"), false), FocusAction::Ignore);
        assert_eq!(on_focus(None, fullscreen("Code.exe"), false), FocusAction::Ignore);
    }

    #[test]
    fn focus_prompt_unprofiled_fullscreen_game_tracks_after_debounce_when_idle() {
        assert_eq!(on_focus(None, fullscreen(GAME), false), FocusAction::TrackAfterDebounce);
        assert_eq!(on_focus(None, app(GAME), false), FocusAction::Ignore);
    }

    #[test]
    fn focus_prompt_explicit_profile_overrides_non_game_denylist() {
        assert_eq!(on_focus(None, profiled(DISCORD), false), FocusAction::Track);
        assert_eq!(on_focus(None, profiled("chrome.exe"), false), FocusAction::Track);
        assert_eq!(on_focus(Some(CS2), profiled("obs64.exe"), false), FocusAction::Ask);
    }

    #[test]
    fn focus_prompt_same_game_is_tracked_again_not_asked() {
        assert_eq!(on_focus(Some("cs2.exe"), profiled(CS2), false), FocusAction::Track);
        assert_eq!(on_focus(Some(CS2), profiled(r"X:\cs2.exe"), false), FocusAction::Track);
        assert_eq!(on_focus(Some("cs2.exe"), app(CS2), false), FocusAction::Ignore);
    }

    #[test]
    fn focus_prompt_profiled_second_game_is_a_candidate() {
        assert_eq!(on_focus(Some(CS2), profiled(R6), false), FocusAction::Ask);
    }

    #[test]
    fn focus_prompt_fullscreen_unprofiled_app_is_a_candidate() {
        assert_eq!(on_focus(Some(CS2), fullscreen(GAME), false), FocusAction::Ask);
    }

    #[test]
    fn focus_prompt_windowed_unprofiled_app_never_prompts() {
        assert_eq!(on_focus(Some(CS2), app(DISCORD), false), FocusAction::Ignore);
    }

    #[test]
    fn focus_prompt_shell_overlays_and_own_window_never_prompt() {
        for exe in [
            r"C:\Windows\explorer.EXE",
            r"C:\Windows\SystemApps\SearchHost.exe",
            "SearchApp.exe",
            "ShellExperienceHost.exe",
            "StartMenuExperienceHost.exe",
            "TextInputHost.exe",
            "LockApp.exe",
            "ScreenClippingHost.exe",
            "SnippingTool.exe",
            "GameBar.exe",
            "GameBarFTServer.exe",
            "GameOverlayUI.exe",
            "steamwebhelper.exe",
            "NVIDIA Overlay.exe",
            "nvsphelper64.exe",
            "OpenCrosshair.exe",
            "CrosshairX.exe",
            "dwm.exe",
        ] {
            assert_eq!(on_focus(Some(CS2), app(exe), false), FocusAction::Ignore, "{exe}");
            assert_eq!(on_focus(Some(CS2), fullscreen(exe), false), FocusAction::Ignore, "{exe}");
            assert_eq!(on_focus(None, fullscreen(exe), false), FocusAction::Ignore, "{exe}");
            assert!(is_shell_or_overlay(exe), "{exe}");
        }
        let own = Focused { ours: true, ..fullscreen(GAME) };
        assert_eq!(on_focus(Some(CS2), own, false), FocusAction::Ignore);
        // Fullscreen non-game apps never prompt while another game is tracked unless profiled.
        assert_eq!(on_focus(Some(CS2), fullscreen("chrome.exe"), false), FocusAction::Ignore);
    }

    #[test]
    fn focus_prompt_non_game_denylist_covers_tools_browsers_and_launchers() {
        for exe in [
            "WindowsTerminal.exe",
            "cmd.exe",
            "powershell.exe",
            "pwsh.exe",
            "Code.exe",
            "devenv.exe",
            "brave.exe",
            "chrome.exe",
            "msedge.exe",
            "firefox.exe",
            "Discord.exe",
            "Spotify.exe",
            "wmux.exe",
            "Taskmgr.exe",
            "ApplicationFrameHost.exe",
            "SystemSettings.exe",
            "steam.exe",
            "EpicGamesLauncher.exe",
            "Battle.net.exe",
            "EADesktop.exe",
            "obs64.exe",
        ] {
            assert!(is_non_game_app(&exe.to_ascii_lowercase()), "{exe}");
        }
        assert!(!is_non_game_app(CS2));
        assert!(!is_non_game_app(GAME));
    }

    #[test]
    fn store_path_games_auto_detect_even_when_windowed() {
        for path in [
            r"E:\SteamLibrary\steamapps\common\Deadlock\deadlock.exe",
            r"C:\Program Files\Epic Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe",
            r"C:\Riot Games\VALORANT\live\ShooterGame\Binaries\Win64\VALORANT-Win64-Shipping.exe",
            r"C:\XboxGames\Palworld\Content\Palworld-WinGDK-Shipping.exe",
            r"C:\Program Files (x86)\GOG Galaxy\Games\Cyberpunk 2077\bin\x64\Cyberpunk2077.exe",
            r"D:\GOG Games\Baldur's Gate 3\bin\bg3.exe",
            r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\Far Cry 6\bin\FarCry6.exe",
            r"C:\Program Files\EA Games\Apex Legends\r5apex.exe",
            r"C:\Program Files (x86)\Origin Games\Titanfall2\Titanfall2.exe",
            r"C:\Program Files\Rockstar Games\Grand Theft Auto V\GTA5.exe",
            r"C:\Program Files\HoYoPlay\games\ZenlessZoneZero\ZenlessZoneZero.exe",
            r"C:\Games\Genshin Impact\GenshinImpact.exe",
            r"D:\Star Rail\Game\StarRail.exe",
            r"D:\Wuthering Waves\Wuthering Waves Game\Client\Binaries\Win64\Client-Win64-Shipping.exe",
        ] {
            assert_eq!(
                classify_game_exe(path, false, false),
                GameDetection::KnownStorePath,
                "windowed store game should auto-detect: {path}"
            );
            assert_eq!(
                on_focus(None, app(path), false),
                FocusAction::TrackAfterDebounce,
                "idle windowed store game should debounce-track: {path}"
            );
            assert_eq!(
                on_focus(Some(CS2), app(path), false),
                FocusAction::Ask,
                "windowed store game should prompt to switch when another game is tracked: {path}"
            );
        }
    }

    #[test]
    fn steam_utilities_and_anti_cheat_are_excluded_even_under_game_folders() {
        for excluded in [
            r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\wallpaper64.exe",
            r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\wallpaper32.exe",
            r"E:\SteamLibrary\steamapps\common\Lossless Scaling\LosslessScaling.exe",
            r"C:\Program Files (x86)\Steam\bin\cef\cef.win7x64\steamwebhelper.exe",
            r"C:\Program Files (x86)\Steam\steamapps\common\Soundpad\Soundpad.exe",
            r"E:\SteamLibrary\steamapps\common\War Thunder\aces_BE.exe",
            r"E:\SteamLibrary\steamapps\common\SomeGame\Engine\Binaries\Win64\CrashReportClient.exe",
            r"C:\Riot Games\Riot Client\RiotClientUx.exe",
            r"C:\Riot Games\Riot Client\RiotClientServices.exe",
            r"C:\Riot Games\Riot Client\RiotClientCrashHandler.exe",
            r"E:\SteamLibrary\steamapps\common\SomeGame\launcher.exe",
            r"E:\SteamLibrary\steamapps\common\SomeGame\EasyAntiCheat\EasyAntiCheat_EOS.exe",
            r"E:\SteamLibrary\steamapps\common\SomeGame\BattlEye\BattlEye.exe",
            r"C:\Games\SomeGame\unins000.exe",
            r"C:\Games\SomeGame\UE4PrereqSetup_x64.exe",
            r"C:\Games\SomeGame\vcredist_x64.exe",
            r"C:\Games\SomeGame\setup.exe",
        ] {
            assert_eq!(
                classify_game_exe(excluded, false, true),
                GameDetection::NotGame,
                "excluded even if fullscreen under store folder: {excluded}"
            );
            assert_eq!(
                on_focus(None, fullscreen(excluded), false),
                FocusAction::Ignore,
                "{excluded}"
            );
        }
    }

    #[test]
    fn standalone_fullscreen_game_and_explicit_profile_override() {
        const CUSTOM: &str = r"D:\MyGames\Custom.exe";
        assert_eq!(classify_game_exe(CUSTOM, false, false), GameDetection::NotGame);
        assert_eq!(classify_game_exe(CUSTOM, false, true), GameDetection::FullscreenHeuristic);
        assert_eq!(on_focus(None, fullscreen(CUSTOM), false), FocusAction::TrackAfterDebounce);

        // Fullscreen browsers/tools are excluded unless explicitly profiled.
        for tool in [
            r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe",
            r"C:\Tools\Microsoft VS Code\Code.exe",
            r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal\WindowsTerminal.exe",
        ] {
            assert_eq!(classify_game_exe(tool, false, true), GameDetection::NotGame, "{tool}");
            assert_eq!(on_focus(None, fullscreen(tool), false), FocusAction::Ignore, "{tool}");
            assert_eq!(classify_game_exe(tool, true, false), GameDetection::Profiled, "{tool}");
            assert_eq!(on_focus(None, profiled(tool), false), FocusAction::Track, "{tool}");
        }

        // Explicit profile overrides even launcher/utility exclusions.
        assert_eq!(
            classify_game_exe(
                r"E:\SteamLibrary\steamapps\common\Lossless Scaling\LosslessScaling.exe",
                true,
                false
            ),
            GameDetection::Profiled
        );
        assert_eq!(on_focus(None, profiled("LosslessScaling.exe"), false), FocusAction::Track);
    }

    #[test]
    fn focus_prompt_empty_exe_is_ignored() {
        assert_eq!(on_focus(Some(CS2), profiled(""), false), FocusAction::Ignore);
        assert_eq!(on_focus(None, profiled(""), false), FocusAction::Ignore);
    }

    #[test]
    fn focus_prompt_repeat_pair_does_not_ask_again() {
        assert_eq!(on_focus(Some(CS2), profiled(R6), true), FocusAction::Ignore);
        assert_eq!(on_focus(Some(CS2), fullscreen(GAME), true), FocusAction::Ignore);
    }

    #[test]
    fn focus_prompt_pair_key_ignores_case_and_path() {
        assert_eq!(pair_key(CS2, R6), ("cs2.exe".into(), "rainbowsix.exe".into()));
        assert_eq!(pair_key("CS2.EXE", "cs2.exe"), pair_key("cs2.exe", "CS2.exe"));
        assert!(same_game(CS2, "CS2.exe"));
        assert!(!same_game(CS2, R6));
    }

    #[test]
    fn siege_be_and_vulkan_exes_are_not_excluded_by_be_denylist() {
        let r6_be = r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\Tom Clancy's Rainbow Six Siege\RainbowSix_BE.exe";
        let r6_vk = r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\Tom Clancy's Rainbow Six Siege\RainbowSix_Vulkan.exe";
        assert!(!is_non_game_app(r6_be));
        assert!(!is_non_game_app(r6_vk));
        assert_eq!(classify_game_exe(r6_be, false, false), GameDetection::KnownStorePath);
        assert_eq!(classify_game_exe(r6_vk, false, false), GameDetection::KnownStorePath);
        // Other BattlEye launchers like War Thunder's aces_BE.exe stay excluded.
        assert!(is_non_game_app(r"E:\SteamLibrary\steamapps\common\War Thunder\aces_BE.exe"));
    }
}
