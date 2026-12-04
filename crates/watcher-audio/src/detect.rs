//! Conferencing detection abstraction (cross-platform seam).
//!
//! # Detection strategy (issue #6, ADR rev 4 addendum)
//!
//! - **Preferred** (`audio-session`): enumerate active WASAPI audio
//!   sessions on the render devices and match the owning process name
//!   against `audio.process_list`. This detects "actually in a call",
//!   not merely a running app.
//! - **Fallback** (`process-running`): if session enumeration is not
//!   available for a poll (no audio device, COM failure), fall back to a
//!   running-process check against the same list. This can over-trigger
//!   (app running but idle) - the active mode is logged at startup and on
//!   every change, and is recorded in `meeting-audio` start events.
//!
//! On non-Windows targets a [`NullWatcher`] is used: auto-trigger never
//! fires there (recording itself is Windows-only in v0.1).

/// How a conference was detected for the current poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectionMode {
    /// Active WASAPI audio session of a configured process (preferred).
    AudioSession,
    /// Configured process is running (fallback; may over-trigger).
    ProcessFallback,
}

impl DetectionMode {
    pub fn label(&self) -> &'static str {
        match self {
            DetectionMode::AudioSession => "audio-session",
            DetectionMode::ProcessFallback => "process-running",
        }
    }
}

/// A conferencing app holding an active audio session right now.
#[derive(Debug, Clone, PartialEq)]
pub struct ConferenceHit {
    /// Matched process name (as reported by the OS, not normalized).
    pub process: String,
    /// How it was detected.
    pub mode: DetectionMode,
}

/// Conferencing detector seam.
pub trait ConferenceWatcher: Send {
    /// Poll once. `Some(hit)` = a configured conferencing app currently has
    /// an active audio session (preferred mode) or at least is running
    /// (fallback). `None` = no conference activity seen. Must never panic
    /// and must never block for long (poll cadence is 2 s).
    fn poll(&mut self) -> Option<ConferenceHit>;
}

/// Non-Windows stub: auto-trigger unavailable.
pub struct NullWatcher;

impl ConferenceWatcher for NullWatcher {
    fn poll(&mut self) -> Option<ConferenceHit> {
        None
    }
}

/// First "nothing found" warning after this much continuous silence
/// (issue #74: an idle watcher must not be indistinguishable from a dead
/// one).
pub const SILENCE_FIRST_WARN_S: u64 = 3600;
/// Repeat interval of the "nothing found" warning while silence persists.
pub const SILENCE_REPEAT_WARN_S: u64 = 6 * 3600;

/// Rate limiter for the "detection finds nothing" warning (issue #74).
///
/// Pure state over injected unix seconds so tests drive a fake clock: a
/// warning is due after `first_warn_s` of continuous no-hit polls, then
/// again every `repeat_warn_s`, until a hit resets the window.
pub struct SilenceWatch {
    first_warn_s: u64,
    repeat_warn_s: u64,
    silence_started_unix: Option<u64>,
    last_warn_unix: Option<u64>,
}

/// What [`SilenceWatch::note_miss`] decided for this poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilenceOutcome {
    /// Below the warning threshold or warned recently already.
    Quiet,
    /// Log a warning now; `silent_for_s` is how long detection has found
    /// nothing.
    WarnDue { silent_for_s: u64 },
}

impl SilenceWatch {
    pub fn new(first_warn_s: u64, repeat_warn_s: u64) -> SilenceWatch {
        SilenceWatch {
            first_warn_s,
            repeat_warn_s,
            silence_started_unix: None,
            last_warn_unix: None,
        }
    }

    /// A positive poll: the silence window resets.
    pub fn note_hit(&mut self) {
        self.silence_started_unix = None;
        self.last_warn_unix = None;
    }

    /// A no-hit poll: return whether a rate-limited warning is due now.
    pub fn note_miss(&mut self, now_unix: u64) -> SilenceOutcome {
        let started = *self.silence_started_unix.get_or_insert(now_unix);
        let silent_for_s = now_unix.saturating_sub(started);
        if silent_for_s < self.first_warn_s {
            return SilenceOutcome::Quiet;
        }
        if let Some(last) = self.last_warn_unix {
            if now_unix.saturating_sub(last) < self.repeat_warn_s {
                return SilenceOutcome::Quiet;
            }
        }
        self.last_warn_unix = Some(now_unix);
        SilenceOutcome::WarnDue { silent_for_s }
    }
}

/// Normalize a configured process name for matching: lowercase, ensure an
/// `.exe` suffix is not required by the config (both `teams` and
/// `Teams.exe` match `Teams.exe`).
pub fn normalize_config_name(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.ends_with(".exe") {
        lower
    } else {
        format!("{lower}.exe")
    }
}

/// Whether an OS-reported process image name matches the normalized want
/// list. Comparison is on the lowercased basename, exact.
pub fn process_matches(wanted: &[String], image_name: &str) -> bool {
    let basename = image_name
        .replace('/', "\\")
        .rsplit('\\')
        .next()
        .unwrap_or(image_name)
        .to_ascii_lowercase();
    wanted.contains(&basename)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_names_normalize_to_lowercase_exe() {
        assert_eq!(normalize_config_name("Teams.exe"), "teams.exe");
        assert_eq!(normalize_config_name("ms-teams"), "ms-teams.exe");
        assert_eq!(normalize_config_name(" ZOOM.EXE "), "zoom.exe");
    }

    #[test]
    fn process_matching_uses_basename_case_insensitive() {
        let wanted = vec!["teams.exe".to_string(), "zoom.exe".to_string()];
        assert!(process_matches(&wanted, "Teams.exe"));
        assert!(process_matches(
            &wanted,
            r"C:\Program Files\Zoom\bin\Zoom.exe"
        ));
        assert!(!process_matches(&wanted, "ms-teams.exe"));
        assert!(
            !process_matches(&wanted, "teamviewer.exe"),
            "no substring matches"
        );
        assert!(!process_matches(&wanted, "zoom_launcher.exe"));
    }

    #[test]
    fn null_watcher_never_fires() {
        let mut w = NullWatcher;
        assert!(w.poll().is_none());
    }

    #[test]
    fn silence_watch_warns_first_at_threshold() {
        let mut w = SilenceWatch::new(SILENCE_FIRST_WARN_S, SILENCE_REPEAT_WARN_S);
        // The first no-hit poll starts the window and never warns.
        assert_eq!(w.note_miss(1000), SilenceOutcome::Quiet);
        assert_eq!(
            w.note_miss(1000 + SILENCE_FIRST_WARN_S - 1),
            SilenceOutcome::Quiet,
            "just below the threshold"
        );
        assert_eq!(
            w.note_miss(1000 + SILENCE_FIRST_WARN_S),
            SilenceOutcome::WarnDue {
                silent_for_s: SILENCE_FIRST_WARN_S
            }
        );
    }

    #[test]
    fn silence_watch_repeats_at_the_repeat_interval_only() {
        let mut w = SilenceWatch::new(SILENCE_FIRST_WARN_S, SILENCE_REPEAT_WARN_S);
        assert_eq!(w.note_miss(0), SilenceOutcome::Quiet);
        assert_eq!(
            w.note_miss(SILENCE_FIRST_WARN_S),
            SilenceOutcome::WarnDue {
                silent_for_s: SILENCE_FIRST_WARN_S
            }
        );
        assert_eq!(
            w.note_miss(SILENCE_FIRST_WARN_S + SILENCE_REPEAT_WARN_S - 1),
            SilenceOutcome::Quiet,
            "inside the repeat window"
        );
        assert_eq!(
            w.note_miss(SILENCE_FIRST_WARN_S + SILENCE_REPEAT_WARN_S),
            SilenceOutcome::WarnDue {
                silent_for_s: SILENCE_FIRST_WARN_S + SILENCE_REPEAT_WARN_S
            }
        );
        // Many quiet polls between repeats stay quiet.
        for t in 1..(SILENCE_REPEAT_WARN_S / 60) {
            assert_eq!(
                w.note_miss(SILENCE_FIRST_WARN_S + SILENCE_REPEAT_WARN_S + t * 60),
                SilenceOutcome::Quiet
            );
        }
    }

    #[test]
    fn silence_watch_hit_resets_the_window() {
        let mut w = SilenceWatch::new(SILENCE_FIRST_WARN_S, SILENCE_REPEAT_WARN_S);
        assert_eq!(w.note_miss(0), SilenceOutcome::Quiet);
        assert_eq!(
            w.note_miss(SILENCE_FIRST_WARN_S),
            SilenceOutcome::WarnDue {
                silent_for_s: SILENCE_FIRST_WARN_S
            }
        );
        // A hit during a call clears the window; silence restarts from zero.
        w.note_hit();
        assert_eq!(
            w.note_miss(SILENCE_FIRST_WARN_S + 1),
            SilenceOutcome::Quiet,
            "a fresh window must not warn yet"
        );
        assert_eq!(
            w.note_miss(SILENCE_FIRST_WARN_S + 1 + SILENCE_FIRST_WARN_S),
            SilenceOutcome::WarnDue {
                silent_for_s: SILENCE_FIRST_WARN_S
            }
        );
    }

    #[test]
    fn silence_watch_never_warns_on_the_first_poll() {
        // Regression guard for the #74 report: a watcher that starts and
        // polls once must not spam a warning immediately.
        let mut w = SilenceWatch::new(SILENCE_FIRST_WARN_S, SILENCE_REPEAT_WARN_S);
        assert_eq!(
            w.note_miss(u64::MAX - 1),
            SilenceOutcome::Quiet,
            "window starts at the first miss"
        );
    }

    #[test]
    fn detection_mode_labels() {
        assert_eq!(DetectionMode::AudioSession.label(), "audio-session");
        assert_eq!(DetectionMode::ProcessFallback.label(), "process-running");
    }
}
