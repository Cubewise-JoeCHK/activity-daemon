//! Event payload construction for the buckets this plugin writes
//! (issue #6 / #76 / ADR #16):
//!
//! - `media` index rows: `{kind:"audio"|"video", path, bytes, sha16,
//!   producer}` - one per finished recording file. ADR rev 5: file first,
//!   index row after.
//! - `meeting-video` plain events (video sessions, #76) / `meeting-audio`
//!   plain events (WAV-fallback sessions): `{state:"start"|"stop",
//!   trigger, ...}` - the timesheet consumes these spans. A session's
//!   start and stop always land in the same bucket.
//!
//! `path` in `media` rows is relative to the data dir with forward slashes,
//! matching the ADR layout `media/<kind>/<YYYY>/<MM>/<DD>/...`.
//! `sha16` is the first 16 hex chars of the SHA-256 over the file content.

use activity_core::{EventEnvelope, BUCKET_MEDIA};
use sha2::{Digest, Sha256};

use crate::recording::RecordMode;

/// Producer tag on every media index row from this plugin.
pub const PRODUCER: &str = "watcher-audio";

/// Well-known bucket for meeting audio spans.
pub const BUCKET_MEETING_AUDIO: &str = "meeting-audio";

/// Bucket for meeting spans recorded as video (#76).
pub const BUCKET_MEETING_VIDEO: &str = "meeting-video";

/// First 16 hex chars of SHA-256 over `bytes` (the `sha16` contract).
pub fn sha16_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let hex = format!("{digest:x}");
    hex[..16].to_string()
}

/// Stream a file from disk and compute its `sha16` without loading it into
/// memory.
pub fn sha16_file(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let hex = format!("{:x}", hasher.finalize());
    Ok(hex[..16].to_string())
}

/// Build a `media` bucket index row for one finished recording file.
/// `kind` is `audio` (WAV) or `video` (MP4, #76).
pub fn media_event(
    kind: &str,
    started_rfc3339: &str,
    duration_s: f64,
    rel_path: &str,
    bytes: u64,
    sha16: &str,
) -> EventEnvelope {
    EventEnvelope {
        bucket: BUCKET_MEDIA.to_string(),
        timestamp: started_rfc3339.to_string(),
        duration_s,
        data: serde_json::json!({
            "kind": kind,
            "path": rel_path,
            "bytes": bytes,
            "sha16": sha16,
            "producer": PRODUCER,
        }),
    }
}

/// Build a start/stop event for a recording session in its mode's bucket:
/// `meeting-video` for video sessions, `meeting-audio` for WAV fallback
/// (#76).
#[allow(clippy::too_many_arguments)]
pub fn meeting_event(
    mode: RecordMode,
    timestamp_rfc3339: &str,
    state: &str,
    trigger_label: &str,
    source: &str,
    process: Option<&str>,
    detect_mode: Option<&str>,
    duration_s: f64,
) -> EventEnvelope {
    EventEnvelope {
        bucket: mode.event_bucket().to_string(),
        timestamp: timestamp_rfc3339.to_string(),
        duration_s,
        data: serde_json::json!({
            "state": state,
            "trigger": trigger_label,
            "source": source,
            "process": process,
            "detect_mode": detect_mode,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::StreamKind;

    #[test]
    fn sha16_matches_sha256_prefix() {
        // sha256("abc") = ba7816bf8f01cfea414140de5dae2223...
        assert_eq!(sha16_bytes(b"abc"), "ba7816bf8f01cfea");
        assert_eq!(sha16_bytes(b""), "e3b0c44298fc1c14");
    }

    #[test]
    fn sha16_file_streams_content() {
        let dir = std::env::temp_dir().join(format!("watcher-audio-sha-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("f.bin");
        std::fs::write(&path, b"abc").expect("write");
        assert_eq!(sha16_file(&path).expect("sha"), "ba7816bf8f01cfea");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_event_payload_matches_adr() {
        let env = media_event(
            "audio",
            "2026-11-04T09:14:32+08:00",
            123.5,
            "media/audio/x.wav",
            48000,
            "deadbeefdeadbeef",
        );
        assert_eq!(env.bucket, "media");
        assert_eq!(env.timestamp, "2026-11-04T09:14:32+08:00");
        assert!((env.duration_s - 123.5).abs() < 1e-9);
        assert_eq!(env.data["kind"], "audio");
        assert_eq!(env.data["path"], "media/audio/x.wav");
        assert_eq!(env.data["bytes"], 48000);
        assert_eq!(env.data["sha16"], "deadbeefdeadbeef");
        assert_eq!(env.data["producer"], "watcher-audio");

        let video = media_event(
            "video",
            "2026-12-05T09:14:32+08:00",
            60.0,
            "media/video/2026/12/05/meet.mp4",
            1_000_000,
            "deadbeefdeadbeef",
        );
        assert_eq!(video.data["kind"], "video");
        assert_eq!(video.data["path"], "media/video/2026/12/05/meet.mp4");
    }

    #[test]
    fn media_kind_matches_stream() {
        assert_eq!(StreamKind::Mic.media_kind(), "audio");
        assert_eq!(StreamKind::Loopback.media_kind(), "audio");
        assert_eq!(StreamKind::Video.media_kind(), "video");
        assert_eq!(StreamKind::Video.label(), "video");
    }

    #[test]
    fn record_mode_maps_to_buckets() {
        assert_eq!(RecordMode::Video.event_bucket(), "meeting-video");
        assert_eq!(RecordMode::AudioFallback.event_bucket(), "meeting-audio");
    }

    #[test]
    fn meeting_event_start_and_stop_payloads() {
        let start = meeting_event(
            RecordMode::Video,
            "2026-11-04T09:14:32+08:00",
            "start",
            "auto_ms-teams",
            "auto",
            Some("ms-teams.exe"),
            Some("audio-session"),
            0.0,
        );
        assert_eq!(
            start.bucket, "meeting-video",
            "video sessions use #76 bucket"
        );
        assert_eq!(start.data["state"], "start");
        assert_eq!(start.data["trigger"], "auto_ms-teams");
        assert_eq!(start.data["process"], "ms-teams.exe");
        assert_eq!(start.data["detect_mode"], "audio-session");

        let stop = meeting_event(
            RecordMode::Video,
            "2026-11-04T10:00:00+08:00",
            "stop",
            "manual",
            "cli",
            None,
            None,
            2728.0,
        );
        assert_eq!(
            stop.bucket, "meeting-video",
            "stop pairs with the start bucket"
        );
        assert_eq!(stop.data["state"], "stop");
        assert_eq!(stop.data["trigger"], "manual");
        assert_eq!(stop.data["process"], serde_json::Value::Null);
        assert_eq!(stop.data["detect_mode"], serde_json::Value::Null);
        assert!((stop.duration_s - 2728.0).abs() < 1e-9);

        let wav_start = meeting_event(
            RecordMode::AudioFallback,
            "2026-11-04T09:14:32+08:00",
            "start",
            "manual",
            "hotkey",
            None,
            None,
            0.0,
        );
        assert_eq!(
            wav_start.bucket, "meeting-audio",
            "WAV-fallback sessions keep the audio bucket"
        );
    }
}
