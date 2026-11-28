//! When to pause and resume playback as buds come out of and go back into the
//! ears. Kept apart from the tray so the transitions can be unit tested.

use std::time::{Duration, Instant};

use crate::media::Media;

/// A bud put back in the ear within this long resumes what removing it paused.
const RESUME_WINDOW: Duration = Duration::from_secs(180);

#[derive(Default)]
pub struct AutoPause {
    /// Set when removing a bud paused playback: the number of buds that must be
    /// back in for it to resume, and when it was paused.
    resume_to: Option<(u8, Instant)>,
}

impl AutoPause {
    /// Forgets a pending resume: the headset changed or disconnected, or the
    /// feature was turned off.
    pub fn reset(&mut self) {
        self.resume_to = None;
    }

    /// The number of buds in an ear went from `was` to `is` at `at`. Taking a
    /// bud out pauses what is playing; putting it back within RESUME_WINDOW
    /// resumes it. Taking both out (at once or one after the other) only
    /// pauses.
    pub fn on_wear(&mut self, was: u8, is: u8, at: Instant) -> Option<Media> {
        // An old pause no longer counts, neither for resuming nor for making the
        // next removal "the second bud".
        if self.resume_to.is_some_and(|(_, paused)| at.duration_since(paused) >= RESUME_WINDOW) {
            self.resume_to = None;
        }
        if is < was {
            // A pending resume means the other bud came out earlier, so both are
            // out now. Pause again anyway: playback may have been restarted by
            // hand, and pausing only touches what is playing.
            let earlier = self.resume_to.take();
            if earlier.is_none() && !(was == 2 && is == 0) {
                self.resume_to = Some((was, at));
            }
            return Some(Media::Pause);
        }
        match self.resume_to {
            Some((needed, _)) if is > was && is >= needed => {
                self.resume_to = None;
                Some(Media::Resume)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(pause: &mut AutoPause, start: Instant, steps: &[(u8, u8, u64)]) -> Vec<Option<Media>> {
        steps.iter().map(|&(was, is, secs)| pause.on_wear(was, is, start + Duration::from_secs(secs))).collect()
    }

    #[test]
    fn one_bud_out_and_back_resumes() {
        let mut p = AutoPause::default();
        let t = Instant::now();
        assert_eq!(steps(&mut p, t, &[(2, 1, 0), (1, 2, 10)]), [Some(Media::Pause), Some(Media::Resume)]);
    }

    #[test]
    fn single_bud_listener_out_and_back_resumes() {
        let mut p = AutoPause::default();
        let t = Instant::now();
        assert_eq!(steps(&mut p, t, &[(1, 0, 0), (0, 1, 10)]), [Some(Media::Pause), Some(Media::Resume)]);
    }

    #[test]
    fn both_out_at_once_only_pauses() {
        let mut p = AutoPause::default();
        let t = Instant::now();
        assert_eq!(steps(&mut p, t, &[(2, 0, 0), (0, 1, 5), (1, 2, 6)]), [Some(Media::Pause), None, None]);
    }

    #[test]
    fn both_out_one_after_the_other_only_pauses() {
        let mut p = AutoPause::default();
        let t = Instant::now();
        assert_eq!(
            steps(&mut p, t, &[(2, 1, 0), (1, 0, 5), (0, 1, 8), (1, 2, 9)]),
            [Some(Media::Pause), Some(Media::Pause), None, None]
        );
    }

    #[test]
    fn back_after_the_window_does_not_resume() {
        let mut p = AutoPause::default();
        let t = Instant::now();
        assert_eq!(steps(&mut p, t, &[(2, 1, 0), (1, 2, 180)]), [Some(Media::Pause), None]);
    }

    #[test]
    fn stale_pause_does_not_swallow_the_next_removal() {
        let mut p = AutoPause::default();
        let t = Instant::now();
        // One bud out, then (after playing on one bud for a while) the other:
        // the second removal pauses and its bud coming back resumes.
        assert_eq!(
            steps(&mut p, t, &[(2, 1, 0), (1, 0, 200), (0, 1, 210)]),
            [Some(Media::Pause), Some(Media::Pause), Some(Media::Resume)]
        );
    }

    #[test]
    fn reset_forgets_the_pending_resume() {
        let mut p = AutoPause::default();
        let t = Instant::now();
        assert_eq!(p.on_wear(2, 1, t), Some(Media::Pause));
        p.reset();
        assert_eq!(p.on_wear(1, 2, t + Duration::from_secs(5)), None);
    }

    #[test]
    fn swapping_buds_does_nothing() {
        let mut p = AutoPause::default();
        let t = Instant::now();
        assert_eq!(steps(&mut p, t, &[(1, 1, 0), (0, 0, 1)]), [None, None]);
    }

    #[test]
    fn partial_return_waits_for_both() {
        let mut p = AutoPause::default();
        let t = Instant::now();
        // Both were in; one came out (pause). Nothing else happens until the
        // count is back to two.
        assert_eq!(steps(&mut p, t, &[(2, 1, 0), (1, 1, 3), (1, 2, 4)]), [Some(Media::Pause), None, Some(Media::Resume)]);
    }
}
