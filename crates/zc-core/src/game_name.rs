//! A readable game name from an executable file name, with no lookups: `RainbowSix.exe` becomes
//! "Rainbow Six" and `Hades-Win64-Shipping.exe` becomes "Hades". Anything better (a Steam or Epic
//! title) is found by the app and wins over this.

use crate::profile::exe_name;

/// Build and platform tags engines add to the file name. Matched case-insensitively at the end of
/// the name, repeatedly, so `Game_x64_Shipping` loses both.
const NOISE_SUFFIXES: [&str; 14] = [
    "-win64-shipping",
    "-win32-shipping",
    "-wingdk-shipping",
    "-shipping",
    "_shipping",
    "-win64",
    "_win64",
    "_x64",
    "-x64",
    "_x86",
    "-x86",
    "_dx11",
    "_dx12",
    "_vulkan",
];

/// Lowercase tokens this short that hold a digit are abbreviations (`cs2`, `rdr2`): upper case.
const ACRONYM_MAX_LEN: usize = 4;

/// The display name for `exe` (a bare file name or a path). Never empty for a non-empty input.
#[must_use]
pub fn clean_exe_name(exe: &str) -> String {
    let file = exe_name(exe).trim();
    let mut stem = match file.len().checked_sub(4).and_then(|at| file.get(at..)) {
        Some(ext) if ext.eq_ignore_ascii_case(".exe") => &file[..file.len() - 4],
        _ => file,
    };
    'strip: loop {
        for suffix in NOISE_SUFFIXES {
            if let Some(at) = stem.len().checked_sub(suffix.len())
                && at > 0
                && stem.get(at..).is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
            {
                stem = &stem[..at];
                continue 'strip;
            }
        }
        break;
    }

    let mut spaced = String::with_capacity(stem.len() + 4);
    let mut prev: Option<char> = None;
    for c in stem.chars() {
        let c = if c == '_' { ' ' } else { c };
        // "RainbowSix" -> "Rainbow Six"; acronyms and digits stay together.
        if prev.is_some_and(char::is_lowercase) && c.is_uppercase() {
            spaced.push(' ');
        }
        spaced.push(c);
        prev = Some(c);
    }

    let words: Vec<String> = spaced.split_whitespace().map(tidy_word).collect();
    if words.is_empty() { file.to_owned() } else { words.join(" ") }
}

/// Upper-cases short all-lowercase words and capitalises longer ones; mixed case is left alone.
fn tidy_word(word: &str) -> String {
    if word.chars().any(char::is_uppercase) {
        return word.to_owned();
    }
    if word.chars().count() <= ACRONYM_MAX_LEN && word.chars().any(|c| c.is_ascii_digit()) {
        return word.to_uppercase();
    }
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_engine_suffixes_and_extension() {
        assert_eq!(clean_exe_name("Hades-Win64-Shipping.exe"), "Hades");
        assert_eq!(clean_exe_name("VALORANT-Win64-Shipping.EXE"), "VALORANT");
        assert_eq!(clean_exe_name("Game_x64_Shipping.exe"), "Game");
    }

    #[test]
    fn splits_camel_case_and_underscores() {
        assert_eq!(clean_exe_name("RainbowSix.exe"), "Rainbow Six");
        assert_eq!(clean_exe_name("red_dead_redemption.exe"), "Red Dead Redemption");
    }

    #[test]
    fn short_lowercase_names_are_acronyms() {
        assert_eq!(clean_exe_name("cs2.exe"), "CS2");
        assert_eq!(clean_exe_name("rdr2.exe"), "RDR2");
        assert_eq!(clean_exe_name("deadlock.exe"), "Deadlock");
    }

    #[test]
    fn accepts_paths_and_never_returns_empty() {
        assert_eq!(clean_exe_name(r"C:\Games\Hollow Knight\hollow_knight.exe"), "Hollow Knight");
        assert!(!clean_exe_name("-Win64-Shipping.exe").is_empty());
        assert_eq!(clean_exe_name(""), "");
        assert_eq!(clean_exe_name(".exe"), ".exe");
    }
}
