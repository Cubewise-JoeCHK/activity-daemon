//! Meeting video watcher for activity-daemon - the MP4 recording sink
//! (issue #75, stage v0.3.0 "meeting video").
//!
//! # Design contract
//!
//! - **One MP4 per recording, in real time**: BGRA screen frames
//!   ([`Frame`], same shape as `watcher-screen`'s) plus 16-bit PCM
//!   48 kHz audio (mono mic / stereo loopback) are multiplexed into a
//!   progressive MP4 (H.264 + AAC) through the Windows Media Foundation
//!   Sink Writer. No ffmpeg, no bundled encoder: the inbox Media
//!   Foundation H.264/AAC software encoders keep the single-exe
//!   philosophy (no new third-party runtime dependency).
//! - **Encode params (placeholders until the config issue lands)**:
//!   native resolution capped to the 1080p box
//!   ([`cap_to_1080p`]), ~5 fps ([`DEFAULT_FPS`]), ~2 Mbps video
//!   ([`DEFAULT_VIDEO_BITRATE_BPS`]), AAC 48 kHz
//!   ([`DEFAULT_AUDIO_SAMPLE_RATE`]).
//! - **Crash-safe files**: written to `<final>.mp4.part` and atomically
//!   renamed to the final name on finalize ([`PartFile::finish`]); a
//!   sink dropped without finalize removes its `.part` file (a truncated
//!   MP4 is unplayable, so it is never kept).
//! - **Bounded writes**: the on-disk length is guarded at
//!   [`MAX_MP4_TOTAL_BYTES`], mirroring the WAV sink's limit behaviour.
//!
//! # Platform
//!
//! The Sink Writer wrapper ([`Mp4Sink`]) is Windows-only
//! (`#[cfg(windows)]`); frame conversion ([`conv`]), the 1080p cap
//! ([`frame`]) and the `.part` lifecycle ([`sink`]) are pure and
//! unit-tested on every platform, so Linux CI compiles and tests clean.
//! Encoder availability needs the inbox Microsoft H.264/AAC encoder MFTs
//! (standard Windows 10/11 client SKUs; "N" editions need the Media
//! Feature Pack).
//!
//! `Mp4Sink` must be created, used and dropped on one thread (COM/MF
//! apartment rules); the daemon calls it from the recording worker.

pub mod conv;
pub mod frame;
pub mod sink;

#[cfg(windows)]
pub mod mf;

pub use conv::{bgra_to_nv12_scaled, nv12_buffer_len};
pub use frame::{cap_to_1080p, Frame, MAX_VIDEO_HEIGHT, MAX_VIDEO_WIDTH};
pub use sink::{PartFile, MAX_MP4_TOTAL_BYTES};

#[cfg(windows)]
pub use mf::{AudioParams, Mp4Sink, VideoParams};

/// Target capture/encode frame rate (issue #75 placeholder).
pub const DEFAULT_FPS: u32 = 5;

/// Placeholder video bitrate (issue #75; the config section lands with
/// the integration issue #76).
pub const DEFAULT_VIDEO_BITRATE_BPS: u32 = 2_000_000;

/// Audio sample rate for the AAC track (issue #75).
pub const DEFAULT_AUDIO_SAMPLE_RATE: u32 = 48_000;

/// Placeholder AAC bitrate, mono (mic-only recordings).
pub const DEFAULT_AAC_BITRATE_BPS_MONO: u32 = 96_000;

/// Placeholder AAC bitrate, stereo (loopback recordings).
pub const DEFAULT_AAC_BITRATE_BPS_STEREO: u32 = 128_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_issue_75() {
        assert_eq!(DEFAULT_FPS, 5);
        assert_eq!(DEFAULT_VIDEO_BITRATE_BPS, 2_000_000);
        assert_eq!(DEFAULT_AUDIO_SAMPLE_RATE, 48_000);
        assert_eq!(DEFAULT_AAC_BITRATE_BPS_MONO, 96_000);
        assert_eq!(DEFAULT_AAC_BITRATE_BPS_STEREO, 128_000);
        // Size guard mirrors the WAV sink's just-under-4-GiB bound.
        assert_eq!(MAX_MP4_TOTAL_BYTES, crate::sink::MAX_MP4_TOTAL_BYTES);
    }
}
