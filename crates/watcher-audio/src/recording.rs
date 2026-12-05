//! Shared recording types exchanged between the run loop (`daemon`) and the
//! capture worker (Windows: WASAPI + GDI + Media Foundation). Cross-platform
//! definitions only.

use std::path::PathBuf;

/// Which stream of a recording a sink/file belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    /// Microphone (manual + auto trigger).
    Mic,
    /// System loopback / speakers (remote voices arrive via the speakers;
    /// best-effort for every trigger since #76).
    Loopback,
    /// The single MP4 of a video session (#76): the file holds every
    /// stream, so it is reported once, not per audio stream.
    Video,
}

impl StreamKind {
    pub fn label(&self) -> &'static str {
        match self {
            StreamKind::Mic => "mic",
            StreamKind::Loopback => "loopback",
            StreamKind::Video => "video",
        }
    }

    /// The `media` index row `kind` for a finalized file of this stream
    /// (#76): MP4s index as `video`, WAVs as `audio`.
    pub fn media_kind(&self) -> &'static str {
        match self {
            StreamKind::Mic | StreamKind::Loopback => "audio",
            StreamKind::Video => "video",
        }
    }
}

/// How a session is being recorded, decided by the capture worker when the
/// session opens (#76).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordMode {
    /// One MP4 under `media/video/` (screen + audio).
    Video,
    /// Audio-only WAV files under `media/audio/` - the fallback taken when
    /// the video leg cannot open or fails mid-session.
    AudioFallback,
}

impl RecordMode {
    /// The `meeting-*` event bucket for sessions of this mode (#76):
    /// `meeting-video` for video, `meeting-audio` for WAV fallback.
    pub fn event_bucket(&self) -> &'static str {
        match self {
            RecordMode::Video => crate::events::BUCKET_MEETING_VIDEO,
            RecordMode::AudioFallback => crate::events::BUCKET_MEETING_AUDIO,
        }
    }
}

/// One command for the capture worker.
#[derive(Debug, Clone)]
pub enum CaptureCommand {
    Start(StartSpec),
    Stop,
}

/// Reported by the capture worker on the done channel. `Started` confirms
/// the session opened (with the concrete output mode - video or the WAV
/// fallback); exactly one `Started` precedes the session's `Finished`.
#[derive(Debug, Clone)]
pub enum WorkerMessage {
    Started { spec: StartSpec, mode: RecordMode },
    Finished(FinishedRecording),
}

/// What and how to record. Produced by the run loop from a state-machine
/// transition.
#[derive(Debug, Clone)]
pub struct StartSpec {
    /// Trigger label for logs and events (`manual`, `auto_ms-teams`).
    pub trigger_label: String,
    /// Matched conferencing process (auto trigger only).
    pub process: Option<String>,
    /// Manual source (`hotkey` | `cli`), empty string for auto.
    pub source: &'static str,
    /// Detection mode label for auto (`audio-session` | `process-running`).
    pub detect_mode: Option<&'static str>,
    /// Base path without stream suffix/extension of the WAV fallback
    /// (see `naming::base_path`; under `media/audio/`).
    pub base_path: PathBuf,
    /// Base path without suffix/extension of the MP4 (#76; under
    /// `media/video/`). The video attempt writes
    /// `<video_base_path>_video.mp4`; on fallback this stays unused and
    /// the session records WAVs at `base_path`.
    pub video_base_path: PathBuf,
    /// Target frame rate of the MP4 video track (`video.fps` config).
    pub video_fps: u32,
    /// Whether to capture the system loopback in addition to the mic
    /// (best-effort: a failed loopback never fails the session).
    pub with_loopback: bool,
    /// Recording start time, RFC3339 with local offset.
    pub started_rfc3339: String,
}

/// One finished (renamed into place) recording file.
#[derive(Debug, Clone, PartialEq)]
pub struct FinalizedFile {
    /// Final path on disk.
    pub path: PathBuf,
    /// Path relative to the data dir with forward slashes (index payload).
    pub rel_path: String,
    /// Size in bytes (WAV: incl. header; MP4: total file size).
    pub bytes: u64,
    /// First 16 hex chars of the SHA-256 over the file content (`sha16`).
    pub sha16: String,
    /// Which stream this file holds.
    pub stream: StreamKind,
}

/// Reported by the capture worker on the done channel after a recording
/// finishes (successfully or not). Exactly one per `CaptureCommand::Start`.
#[derive(Debug, Clone)]
pub struct FinishedRecording {
    /// The spec the recording was started with.
    pub spec: StartSpec,
    /// Actual capture duration in seconds.
    pub duration_s: f64,
    /// Finalized files (may be empty if capture failed outright).
    pub files: Vec<FinalizedFile>,
    /// Non-empty when capture failed outright (no data recorded).
    pub error: Option<String>,
}
