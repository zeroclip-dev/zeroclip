//! "Merge saves close together": whether a Save Clip press extends the previous clip instead of
//! writing a second file. Pure decision, no I/O; the engine acts on it. All times are in the
//! DVR's stream time ([`Hns`]), so a pause or a window change doesn't skew them.

use std::path::PathBuf;

use crate::time::Hns;

/// The last clip the user saved, kept so a quick second press can extend it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastSave {
    /// Where its footage starts in stream time.
    pub start: Hns,
    /// When it was saved: the end of its footage in stream time.
    pub at: Hns,
    /// The clip file.
    pub path: PathBuf,
    /// Every save press it holds, earliest first (one for a plain clip, more once merged).
    pub saves: Vec<Hns>,
}

/// What a save press does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergePlan {
    /// Write a new, separate clip.
    Separate,
    /// Write one clip from `from` to now, replacing the previous file.
    Extend {
        /// Where the merged clip starts: the previous clip's start.
        from: Hns,
        /// The save moments to bookmark, earliest first: the previous ones, then now.
        saves: Vec<Hns>,
    },
}

/// Decides a save at `now`. `window_secs` is `dvr.merge_window_secs` (0 turns merging off) and
/// `buffer_oldest` is the oldest footage the DVR still holds. Merges only when the previous save
/// was less than `window_secs` ago and its start hasn't rolled out of the buffer.
#[must_use]
pub fn merge_plan(
    prev: Option<&LastSave>,
    now: Hns,
    window_secs: u32,
    buffer_oldest: Hns,
) -> MergePlan {
    let Some(prev) = prev else { return MergePlan::Separate };
    let ago = now - prev.at;
    if window_secs == 0
        || ago < Hns::ZERO
        || ago >= Hns::from_secs(i64::from(window_secs))
        || prev.start < buffer_oldest
    {
        return MergePlan::Separate;
    }
    let mut saves = prev.saves.clone();
    saves.push(now);
    MergePlan::Extend { from: prev.start, saves }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(secs: i64) -> Hns {
        Hns::from_secs(secs)
    }

    fn last(start: i64, at: i64, saves: &[i64]) -> LastSave {
        LastSave {
            start: s(start),
            at: s(at),
            path: PathBuf::from("a.mp4"),
            saves: saves.iter().map(|&t| s(t)).collect(),
        }
    }

    #[test]
    fn off_when_zero_or_nothing_before() {
        assert_eq!(merge_plan(Some(&last(0, 30, &[30])), s(31), 0, s(0)), MergePlan::Separate);
        assert_eq!(merge_plan(None, s(31), 10, s(0)), MergePlan::Separate);
    }

    #[test]
    fn outside_the_window_is_separate() {
        let prev = last(0, 30, &[30]);
        assert_eq!(merge_plan(Some(&prev), s(40), 10, s(0)), MergePlan::Separate);
        assert_eq!(merge_plan(Some(&prev), s(50), 10, s(0)), MergePlan::Separate);
    }

    #[test]
    fn start_rolled_out_of_the_buffer_is_separate() {
        let prev = last(0, 30, &[30]);
        assert_eq!(merge_plan(Some(&prev), s(35), 10, s(1)), MergePlan::Separate);
    }

    #[test]
    fn inside_the_window_extends_with_both_markers() {
        let prev = last(0, 30, &[30]);
        assert_eq!(
            merge_plan(Some(&prev), s(35), 10, s(0)),
            MergePlan::Extend { from: s(0), saves: vec![s(30), s(35)] }
        );
    }

    #[test]
    fn a_chain_keeps_every_marker() {
        let merged = last(0, 35, &[30, 35]);
        assert_eq!(
            merge_plan(Some(&merged), s(40), 10, s(0)),
            MergePlan::Extend { from: s(0), saves: vec![s(30), s(35), s(40)] }
        );
    }
}
