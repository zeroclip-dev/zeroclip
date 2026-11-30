//! Game exit prompt: what happens to the DVR buffer when the tracked game's process ends.
//!
//! Pure decision logic. The engine owns the buffer, the clock and the save; this module says
//! what an exit means and how the question ends (Save, Discard, or a timeout that discards).

use std::time::{Duration, Instant};

/// How long the question stays open. Long enough to alt-tab back to ZeroClip or reach it from
/// the tray; short enough that the old game's footage doesn't linger. Unanswered means discard.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);

/// What the tracked game's exit means for the buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnExit {
    /// Nothing worth asking about (nothing buffered): just let go of the game.
    Release,
    /// A non-zero exit code is a crash or a kill: the existing crash rescue handles it.
    Rescue,
    /// A normal quit with footage in the buffer: ask whether to save it.
    Ask,
}

/// Decides what a game exit means. `has_footage` is whether the DVR holds anything to save.
#[must_use]
pub fn on_exit(exit_code: u32, has_footage: bool) -> OnExit {
    match (exit_code, has_footage) {
        (0, true) => OnExit::Ask,
        (0, false) => OnExit::Release,
        _ => OnExit::Rescue,
    }
}

/// The user's answer to the question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitChoice {
    /// Save the buffer as a clip of this game, then start a fresh buffer.
    Save,
    /// Drop the buffer and start a fresh one.
    Discard,
}

/// What the engine does next for an open question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitStep {
    /// Still waiting for an answer.
    Wait,
    /// Save the buffer, then clear it.
    Save,
    /// Clear the buffer.
    Discard,
}

/// An open question about a game that has exited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitPrompt {
    /// The exited game's process id, so a relaunch of the same exe isn't mistaken for it.
    pub pid: u32,
    /// The exited game's exe file name.
    pub game: String,
    due: Instant,
}

impl ExitPrompt {
    /// Opens the question at `now`.
    #[must_use]
    pub fn new(pid: u32, game: String, now: Instant) -> Self {
        Self { pid, game, due: now + ANSWER_TIMEOUT }
    }

    /// When an unanswered question gives up.
    #[must_use]
    pub fn due(&self) -> Instant {
        self.due
    }

    /// The next step: the answer if there is one, a discard once the time is up, else wait.
    #[must_use]
    pub fn step(&self, answer: Option<ExitChoice>, now: Instant) -> ExitStep {
        match answer {
            Some(ExitChoice::Save) => ExitStep::Save,
            Some(ExitChoice::Discard) => ExitStep::Discard,
            None if now >= self.due => ExitStep::Discard,
            None => ExitStep::Wait,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_exit_clean_quit_with_footage_asks() {
        assert_eq!(on_exit(0, true), OnExit::Ask);
    }

    #[test]
    fn game_exit_clean_quit_with_empty_buffer_just_releases() {
        assert_eq!(on_exit(0, false), OnExit::Release);
    }

    #[test]
    fn game_exit_crash_goes_to_the_rescue() {
        assert_eq!(on_exit(1, true), OnExit::Rescue);
        assert_eq!(on_exit(0xC000_0005, false), OnExit::Rescue);
    }

    #[test]
    fn game_exit_answer_decides_and_silence_waits() {
        let t0 = Instant::now();
        let prompt = ExitPrompt::new(42, "cs2.exe".into(), t0);
        assert_eq!(prompt.step(None, t0), ExitStep::Wait);
        assert_eq!(prompt.step(Some(ExitChoice::Save), t0), ExitStep::Save);
        assert_eq!(prompt.step(Some(ExitChoice::Discard), t0), ExitStep::Discard);
    }

    #[test]
    fn game_exit_timeout_discards() {
        let t0 = Instant::now();
        let prompt = ExitPrompt::new(42, "cs2.exe".into(), t0);
        let almost = t0 + ANSWER_TIMEOUT - Duration::from_millis(1);
        assert_eq!(prompt.step(None, almost), ExitStep::Wait);
        assert_eq!(prompt.step(None, prompt.due()), ExitStep::Discard);
        // A late Save still saves: the answer wins over the clock.
        assert_eq!(prompt.step(Some(ExitChoice::Save), prompt.due()), ExitStep::Save);
    }
}
