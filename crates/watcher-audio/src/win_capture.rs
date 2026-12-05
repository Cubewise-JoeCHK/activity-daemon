//! Meeting capture worker (Windows only, `#[cfg(windows)]`).
//!
//! One recording session = mic (always) + system loopback (best-effort) +
//! a video leg (primary-screen MP4 via the watcher-video sink, #76). The
//! output mode is decided at session open:
//!
//! - **Video** (the normal case): screen frames (~`video.fps` config) and
//!   mixed audio go into one MP4 (`media/video/..._video.mp4`) through
//!   [`watcher_video::Mp4Sink`] (H.264 + AAC, inbox Media Foundation
//!   encoders). No WAV files are written.
//! - **WAV fallback**: when the screen capture or the encoder cannot
//!   open, the session continues audio-only on the existing WAV path
//!   (`media/audio/..._<mic|loopback>.wav`), logged loudly. A video write
//!   failure mid-session falls back the same way: the truncated MP4 part
//!   file is discarded and audio recorded from the failure point on
//!   lands in WAVs.
//!
//! Mic is mono 48 kHz, loopback stereo 48 kHz, 16-bit PCM, WASAPI
//! shared-mode polling (event-driven mode never fires for loopback
//! during silence, so polling is the robust choice). In video mode both
//! channels mix into the MP4's single audio track ([`AudioMixer`]): the
//! mic is upmixed to both stereo channels when loopback is present,
//! saturating add. The WASAPI streams are opened but not started until
//! the video leg is ready, so Media Foundation startup latency cannot
//! drop the first seconds of audio.
//!
//! Device access sits behind small seams ([`AudioIn`], [`ScreenIn`],
//! [`VideoLeg`], [`VideoStarter`]) so session assembly, the mode decision
//! and finalization are testable with scripted fakes (the fake-clock
//! machine tests); production wires WASAPI/GDI/Media Foundation.
//!
//! Robustness contract (issue #6): every device/COM error is contained.
//! The worker answers every `Start` with exactly one `Started` and one
//! `Finished` on the done channel and keeps running; a flaky device can
//! end a recording, never the daemon.

use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};
use watcher_video::{AudioParams, Frame, Mp4Sink, VideoParams, DEFAULT_AUDIO_SAMPLE_RATE};

use crate::logging::Log;
use crate::recording::{
    CaptureCommand, FinalizedFile, FinishedRecording, RecordMode, StartSpec, StreamKind,
    WorkerMessage,
};
use crate::sink::{AudioSink, WavSink};

/// Polling cadence of the capture loop.
const PUMP_INTERVAL_MS: u64 = 50;
/// Device buffer length in 100 ns units (200 ms).
const BUFFER_DURATION_HNS: i64 = 2_000_000;
/// Guard against pathological read loops per pump tick.
const MAX_READS_PER_PUMP: usize = 64;

const MIC_SAMPLE_RATE: usize = 48_000;
const LOOPBACK_SAMPLE_RATE: usize = 48_000;

// ---------------------------------------------------------------------------
// Device seams (production: WASAPI / GDI / Media Foundation; tests: fakes)
// ---------------------------------------------------------------------------

/// One live audio acquisition: 16-bit LE interleaved PCM, polled. The
/// worker owns every session object on its own thread, so the trait
/// needs no `Send`.
trait AudioIn {
    /// Start streaming. Called once, after the sinks are ready, so no
    /// audio is lost while the video leg opens.
    fn start(&mut self) -> anyhow::Result<()>;

    /// The bytes that arrived since the last poll (silence arrives as
    /// zeros). Empty = nothing this tick.
    fn poll(&mut self) -> anyhow::Result<Vec<u8>>;

    /// Stop the stream (best-effort; called on every finalize path).
    fn stop(&mut self);
}

/// WASAPI polling stream (production mic/loopback source).
struct WasapiIn {
    client: wasapi::AudioClient,
    capture: wasapi::AudioCaptureClient,
    deque: VecDeque<u8>,
    started: bool,
}

impl WasapiIn {
    /// Open (but do not start) a shared-mode polling capture stream.
    fn open(direction: Direction, sample_rate: usize, channels: usize) -> anyhow::Result<WasapiIn> {
        let enumerator = DeviceEnumerator::new()?;
        let device = enumerator.get_default_device(&direction)?;
        let mut client = device.get_iaudioclient()?;
        let format = WaveFormat::new(16, 16, &SampleType::Int, sample_rate, channels, None);
        // Note: passing Direction::Capture for a render device makes the
        // wasapi crate set AUDCLNT_STREAMFLAGS_LOOPBACK (system loopback).
        client.initialize_client(
            &format,
            &Direction::Capture,
            &StreamMode::PollingShared {
                autoconvert: true,
                buffer_duration_hns: BUFFER_DURATION_HNS,
            },
        )?;
        let capture = client.get_audiocaptureclient()?;
        Ok(WasapiIn {
            client,
            capture,
            deque: VecDeque::new(),
            started: false,
        })
    }
}

impl AudioIn for WasapiIn {
    fn start(&mut self) -> anyhow::Result<()> {
        if !self.started {
            self.client.start_stream()?;
            self.started = true;
        }
        Ok(())
    }

    fn poll(&mut self) -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        for _ in 0..MAX_READS_PER_PUMP {
            let padding = self.client.get_current_padding()?;
            if padding == 0 {
                break;
            }
            let info = self.capture.read_from_device_to_deque(&mut self.deque)?;
            let len = self.deque.len();
            if len > 0 {
                if info.flags.silent {
                    // Buffer is silence: emit zeros (content is undefined).
                    out.extend(vec![0u8; len]);
                } else {
                    let (a, b) = self.deque.as_slices();
                    out.extend_from_slice(a);
                    out.extend_from_slice(b);
                }
                self.deque.clear();
            }
        }
        Ok(out)
    }

    fn stop(&mut self) {
        if self.started {
            let _ = self.client.stop_stream();
            self.started = false;
        }
    }
}

/// One screen frame grab (production: [`crate::win_screen`], primary
/// monitor).
pub(crate) trait ScreenIn {
    fn capture(&mut self) -> anyhow::Result<Frame>;
}

/// The MP4 video leg of a session.
trait VideoLeg {
    /// Append one screen frame to the video track.
    fn write_frame(&mut self, frame: &Frame) -> io::Result<()>;
    /// Append one block-aligned PCM chunk to the audio track.
    fn write_pcm(&mut self, pcm: &[u8]) -> io::Result<()>;
    /// Finalize the MP4 (write the `moov` index) and rename the part
    /// file; returns the bytes on disk.
    fn finalize(&mut self) -> io::Result<u64>;
    /// Abandon the recording (the part file is discarded - a truncated
    /// MP4 is unplayable and never kept).
    fn abort(&mut self);
    /// The path the file will have after finalize.
    fn final_path(&self) -> &Path;
}

/// Real leg: the watcher-video Media Foundation sink (#75).
struct Mp4VideoLeg {
    sink: Mp4Sink,
}

impl VideoLeg for Mp4VideoLeg {
    fn write_frame(&mut self, frame: &Frame) -> io::Result<()> {
        self.sink.write_video_frame(frame)
    }

    fn write_pcm(&mut self, pcm: &[u8]) -> io::Result<()> {
        self.sink.write_audio(pcm)
    }

    fn finalize(&mut self) -> io::Result<u64> {
        self.sink.finalize()
    }

    fn abort(&mut self) {
        self.sink.abort()
    }

    fn final_path(&self) -> &Path {
        self.sink.final_path()
    }
}

/// Opens the video leg from the first captured screen frame (its size
/// decides the encode resolution, capped to 1080p inside the sink).
trait VideoStarter {
    fn start(
        &mut self,
        first_frame: &Frame,
        channels: u16,
        final_path: &Path,
        fps: u32,
    ) -> io::Result<Box<dyn VideoLeg>>;
}

/// Real starter: Media Foundation sink at the captured native size. The
/// bitrate stays the #75 placeholder until the config surface grows one
/// (#77 owns `[video]`).
struct MfVideoStarter;

impl VideoStarter for MfVideoStarter {
    fn start(
        &mut self,
        first_frame: &Frame,
        channels: u16,
        final_path: &Path,
        fps: u32,
    ) -> io::Result<Box<dyn VideoLeg>> {
        let video = VideoParams {
            fps,
            ..VideoParams::placeholder(first_frame.width, first_frame.height)
        };
        let audio = AudioParams {
            sample_rate: DEFAULT_AUDIO_SAMPLE_RATE,
            ..AudioParams::placeholder(channels)
        };
        let sink = Mp4Sink::create(final_path.to_path_buf(), video, audio)?;
        Ok(Box::new(Mp4VideoLeg { sink }))
    }
}

// ---------------------------------------------------------------------------
// Audio mixing (mic mono + loopback stereo -> one MP4 audio track)
// ---------------------------------------------------------------------------

/// Mixes mic (mono) and loopback (stereo) PCM into the MP4's single audio
/// track: mic upmixed to both stereo channels when loopback is present,
/// saturating add. Chunks are buffered until whole frames can be emitted,
/// so WASAPI's arbitrary read sizes stay block-aligned for the sink.
///
/// Invariant: after [`AudioMixer::mix_ready`] at most one side carries
/// leftovers, so [`AudioMixer::flush_mic_only`] (loopback silent this
/// tick) and [`AudioMixer::flush_all`] (loopback gone / finalize) never
/// scramble the timeline.
struct AudioMixer {
    channels: u16,
    mic: Vec<u8>,
    loopback: Vec<u8>,
}

impl AudioMixer {
    fn new(channels: u16) -> AudioMixer {
        AudioMixer {
            channels,
            mic: Vec::new(),
            loopback: Vec::new(),
        }
    }

    /// Feed mic PCM, return the frames ready to write.
    fn push_mic(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.mic.extend_from_slice(chunk);
        self.mix_ready()
    }

    /// Feed loopback PCM, return the frames ready to write.
    fn push_loopback(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.loopback.extend_from_slice(chunk);
        self.mix_ready()
    }

    /// The loopback delivered nothing this tick: emit the buffered mic so
    /// it does not queue up behind absent loopback data. On a stereo
    /// track the mic is upmixed to both channels.
    fn flush_mic_only(&mut self) -> Vec<u8> {
        if self.channels == 1 {
            let whole = self.mic.len() - self.mic.len() % 2;
            let out = self.mic[..whole].to_vec();
            self.mic.drain(..whole);
            return out;
        }
        // Defensive: mix_ready leaves leftovers on one side only, so a
        // nonempty loopback carry cannot coexist with mic carry here.
        if !self.loopback.is_empty() {
            return self.flush_all();
        }
        let out = upmix_stereo(&self.mic);
        self.mic.clear();
        out
    }

    /// Loopback gone or finalize: emit everything, zero-padding the
    /// shorter stream, in timeline order.
    fn flush_all(&mut self) -> Vec<u8> {
        if self.channels == 1 {
            let whole = self.mic.len() - self.mic.len() % 2;
            let out = self.mic[..whole].to_vec();
            self.mic.drain(..whole);
            return out;
        }
        let mic_frames = self.mic.len() / 2;
        let loop_frames = self.loopback.len() / 4;
        let n = mic_frames.max(loop_frames);
        let mut out = Vec::with_capacity(n * 4);
        for i in 0..n {
            let m = mono_sample(&self.mic, i).unwrap_or(0);
            let (l, r) = stereo_sample(&self.loopback, i).unwrap_or((0, 0));
            out.extend_from_slice(&m.saturating_add(l).to_le_bytes());
            out.extend_from_slice(&m.saturating_add(r).to_le_bytes());
        }
        self.mic.clear();
        self.loopback.clear();
        out
    }

    /// Emit the whole frames both sides can cover; leftovers stay.
    fn mix_ready(&mut self) -> Vec<u8> {
        if self.channels == 1 {
            let whole = self.mic.len() - self.mic.len() % 2;
            let out = self.mic[..whole].to_vec();
            self.mic.drain(..whole);
            return out;
        }
        let ready = (self.mic.len() / 2).min(self.loopback.len() / 4);
        let mut out = Vec::with_capacity(ready * 4);
        for i in 0..ready {
            let m = mono_sample(&self.mic, i).unwrap_or(0);
            let (l, r) = stereo_sample(&self.loopback, i).unwrap_or((0, 0));
            out.extend_from_slice(&m.saturating_add(l).to_le_bytes());
            out.extend_from_slice(&m.saturating_add(r).to_le_bytes());
        }
        let mic_bytes = ready * 2;
        let loop_bytes = ready * 4;
        self.mic.drain(..mic_bytes);
        self.loopback.drain(..loop_bytes);
        out
    }
}

/// Mono sample `index` (16-bit LE) of a byte buffer.
fn mono_sample(buf: &[u8], index: usize) -> Option<i16> {
    let off = index * 2;
    if off + 2 > buf.len() {
        return None;
    }
    Some(i16::from_le_bytes([buf[off], buf[off + 1]]))
}

/// Stereo sample pair `index` (16-bit LE L/R) of a byte buffer.
fn stereo_sample(buf: &[u8], index: usize) -> Option<(i16, i16)> {
    let off = index * 4;
    if off + 4 > buf.len() {
        return None;
    }
    let l = i16::from_le_bytes(buf[off..off + 2].try_into().expect("2 bytes"));
    let r = i16::from_le_bytes(buf[off + 2..off + 4].try_into().expect("2 bytes"));
    Some((l, r))
}

/// Duplicate every mono sample onto both stereo channels.
fn upmix_stereo(mono: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(mono.len() * 2);
    for chunk in mono.as_chunks::<2>().0 {
        let v = i16::from_le_bytes(*chunk);
        out.extend_from_slice(&v.to_le_bytes());
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// The loopback channel's state for one video tick.
enum LoopbackTick<'a> {
    /// The channel is alive (empty bytes = it delivered nothing).
    Alive(&'a [u8]),
    /// The channel is gone (never opened, or died earlier).
    Gone,
}

/// Pump one tick of the video leg: audio in, then (on the fps cadence) a
/// screen frame. `Err` = the video leg failed (the caller falls back to
/// WAV; the session does not end). A failed screen GRAB only pauses the
/// frames; a failed frame WRITE (encoder) falls back.
fn pump_video_leg(
    video: &mut VideoPath,
    mic_bytes: &[u8],
    loopback: LoopbackTick<'_>,
    now: Instant,
    fps: u32,
    log: &Log,
) -> anyhow::Result<()> {
    let mixed = video.mixer.push_mic(mic_bytes);
    video.leg.write_pcm(&mixed)?;
    let mixed2 = match loopback {
        LoopbackTick::Alive(loop_bytes) => {
            if loop_bytes.is_empty() {
                video.mixer.flush_mic_only()
            } else {
                video.mixer.push_loopback(loop_bytes)
            }
        }
        LoopbackTick::Gone => {
            // Save what the mixer still holds for the dead channel,
            // mixed over the mic's silence.
            let tail = video.mixer.flush_all();
            video.leg.write_pcm(&tail)?;
            Vec::new()
        }
    };
    video.leg.write_pcm(&mixed2)?;

    if now >= video.next_frame_at {
        video.next_frame_at = now + frame_interval(fps);
        match video.screen.capture() {
            Ok(frame) => {
                video.leg.write_frame(&frame)?;
                video.frame_fail_logged = false;
            }
            Err(e) => {
                if !video.frame_fail_logged {
                    log.warn(&format!("screen capture failed, frames pause: {e:#}"));
                    video.frame_fail_logged = true;
                }
            }
        }
    }
    Ok(())
}

/// Write one tick's PCM into a channel's fallback WAV sink (post-fallback
/// routing); skips dead/empty channels. A write error propagates - the
/// same rule the WAV mode applies (a failing sink ends the session and
/// finalize saves the partial file).
fn route_bytes_to_wav(channel: Option<&mut AudioChannel>, bytes: &[u8]) -> io::Result<()> {
    let Some(channel) = channel else {
        return Ok(());
    };
    if bytes.is_empty() || channel.dead {
        return Ok(());
    }
    if let Some(wav) = channel.wav.as_mut() {
        wav.write(bytes)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

/// One captured audio channel and where its bytes go.
struct AudioChannel {
    stream: Box<dyn AudioIn>,
    /// Per-channel WAV file (WAV fallback mode only).
    wav: Option<WavSink>,
    /// A channel whose stream errored stops being polled; its sink keeps
    /// what it already holds and is finalized at session end.
    dead: bool,
}

/// The video path of a session (present iff mode = Video).
struct VideoPath {
    leg: Box<dyn VideoLeg>,
    screen: Box<dyn ScreenIn>,
    mixer: AudioMixer,
    next_frame_at: Instant,
    /// Failed screen grabs are logged once until one succeeds again.
    frame_fail_logged: bool,
}

/// One recording in flight.
struct ActiveRecording {
    spec: StartSpec,
    started_at: Instant,
    mode: RecordMode,
    mic: Option<AudioChannel>,
    loopback: Option<AudioChannel>,
    video: Option<VideoPath>,
}

fn frame_interval(fps: u32) -> Duration {
    Duration::from_millis(1000 / u64::from(fps.max(1)))
}

impl ActiveRecording {
    /// Start the WASAPI streams (after all sinks are ready). A loopback
    /// start failure drops the channel (the MP4 audio track stays stereo
    /// and the mixer copes); a mic start failure fails the session.
    fn start_streams(&mut self, log: &Log) -> anyhow::Result<()> {
        let loopback_started = match self.loopback.as_mut() {
            Some(channel) => channel.stream.start().is_ok(),
            None => true,
        };
        if !loopback_started {
            log.warn("loopback start failed, recording without it");
            self.loopback = None;
        }
        if let Some(channel) = self.mic.as_mut() {
            channel
                .stream
                .start()
                .map_err(|e| anyhow::anyhow!("mic stream start failed: {e:#}"))?;
        }
        Ok(())
    }

    /// Pump one tick at `now`. `Ok(())` keeps the session going; `Err`
    /// ends it (the mic is essential; finalize saves the partial output).
    fn pump_tick(&mut self, now: Instant, log: &Log) -> anyhow::Result<()> {
        let mut mic_bytes = Vec::new();
        if let Some(channel) = self.mic.as_mut() {
            if !channel.dead {
                match channel.stream.poll() {
                    Ok(bytes) => mic_bytes = bytes,
                    Err(e) => return Err(anyhow::anyhow!("mic stream failed: {e:#}")),
                }
            }
        }
        let mut loop_bytes = Vec::new();
        if let Some(channel) = self.loopback.as_mut() {
            if !channel.dead {
                match channel.stream.poll() {
                    Ok(bytes) => loop_bytes = bytes,
                    Err(e) => {
                        log.warn(&format!(
                            "loopback stream failed, continuing without it: {e:#}"
                        ));
                        channel.dead = true;
                    }
                }
            }
        }

        let video_result = match self.video.as_mut() {
            Some(video) => {
                let fps = self.spec.video_fps;
                let loopback = match self.loopback.as_ref() {
                    Some(channel) if !channel.dead => LoopbackTick::Alive(&loop_bytes),
                    _ => LoopbackTick::Gone,
                };
                Some(pump_video_leg(video, &mic_bytes, loopback, now, fps, log))
            }
            None => None,
        };
        match video_result {
            Some(Ok(())) => return Ok(()),
            Some(Err(e)) => {
                // Video leg failure mid-session: fall back to WAV and
                // keep recording (the session does NOT end, #76).
                self.fallback_to_wav_mid_session(&format!("{e:#}"), log)?;
                route_bytes_to_wav(self.mic.as_mut(), &mic_bytes)?;
                route_bytes_to_wav(self.loopback.as_mut(), &loop_bytes)?;
                return Ok(());
            }
            None => {}
        }

        // WAV mode: bytes straight into the per-channel files.
        if let (Some(channel), false) = (self.mic.as_mut(), mic_bytes.is_empty()) {
            if let Some(wav) = channel.wav.as_mut() {
                wav.write(&mic_bytes)?;
            }
        }
        if let (Some(channel), false) = (self.loopback.as_mut(), loop_bytes.is_empty()) {
            if !channel.dead {
                if let Some(wav) = channel.wav.as_mut() {
                    wav.write(&loop_bytes)?;
                }
            }
        }
        Ok(())
    }

    /// Mid-session video failure: discard the truncated MP4 and continue
    /// audio-only on the existing WAV path (loudly logged, #76).
    fn fallback_to_wav_mid_session(&mut self, cause: &str, log: &Log) -> anyhow::Result<()> {
        if let Some(mut video) = self.video.take() {
            video.leg.abort();
        }
        log.error(&format!(
            "VIDEO FALLBACK (mid-session): {cause}; continuing audio-only WAV \
             (audio captured before the failure was in the discarded MP4)"
        ));
        for (kind, slot) in [
            (StreamKind::Mic, &mut self.mic),
            (StreamKind::Loopback, &mut self.loopback),
        ] {
            let Some(channel) = slot else { continue };
            let path = crate::naming::stream_file(&self.spec.base_path, kind);
            let (rate, channels) = match kind {
                StreamKind::Mic => (MIC_SAMPLE_RATE as u32, 1u16),
                _ => (LOOPBACK_SAMPLE_RATE as u32, 2u16),
            };
            match WavSink::create(path, rate, channels, 16) {
                Ok(wav) => channel.wav = Some(wav),
                Err(e) => {
                    if kind == StreamKind::Mic {
                        return Err(anyhow::anyhow!(
                            "mic WAV sink create failed after the \
                            video failure: {e:#}"
                        ));
                    }
                    log.warn(&format!(
                        "loopback WAV sink create failed, continuing without it: {e:#}"
                    ));
                    channel.dead = true;
                }
            }
        }
        self.mode = RecordMode::AudioFallback;
        Ok(())
    }
}

/// Open the devices and assemble a new recording session. The mic is
/// essential: if it cannot be opened the start fails outright. Loopback
/// and the video leg are best-effort (a failed video leg means the WAV
/// fallback, #76).
fn open_recording(
    spec: &StartSpec,
    starter: &mut dyn VideoStarter,
    log: &Log,
) -> anyhow::Result<ActiveRecording> {
    let loopback = match WasapiIn::open(Direction::Render, LOOPBACK_SAMPLE_RATE, 2) {
        Ok(stream) => {
            log.info("loopback capture open");
            Some(Box::new(stream) as Box<dyn AudioIn>)
        }
        Err(e) => {
            log.warn(&format!(
                "loopback open failed, recording without it: {e:#}"
            ));
            None
        }
    };
    let mic = match WasapiIn::open(Direction::Capture, MIC_SAMPLE_RATE, 1) {
        Ok(stream) => Box::new(stream) as Box<dyn AudioIn>,
        Err(e) => return Err(anyhow::anyhow!("mic open failed: {e:#}")),
    };
    let screen: Box<dyn ScreenIn> = Box::new(crate::win_screen::PrimaryScreenSource::new());
    assemble_session(spec, loopback, mic, screen, starter, log)
}

/// Everything between "devices open" and "session pumping": decide the
/// output mode, prepare sinks, start streams. Split from
/// [`open_recording`] so the fake-clock tests can drive it with fakes.
fn assemble_session(
    spec: &StartSpec,
    loopback: Option<Box<dyn AudioIn>>,
    mic: Box<dyn AudioIn>,
    screen: Box<dyn ScreenIn>,
    starter: &mut dyn VideoStarter,
    log: &Log,
) -> anyhow::Result<ActiveRecording> {
    let channels: u16 = if loopback.is_some() { 2 } else { 1 };

    // Video attempt: the first screen frame decides the encode size; the
    // encoder opens while no stream is started, so no audio is lost.
    let video = match try_open_video(spec, screen, starter, channels, log) {
        Ok(path) => Some(path),
        Err(e) => {
            log.error(&format!(
                "VIDEO FALLBACK: video unavailable ({e:#}); session records audio-only WAV"
            ));
            None
        }
    };

    let mut session = ActiveRecording {
        spec: spec.clone(),
        started_at: Instant::now(),
        mode: if video.is_some() {
            RecordMode::Video
        } else {
            RecordMode::AudioFallback
        },
        mic: Some(AudioChannel {
            stream: mic,
            wav: None,
            dead: false,
        }),
        loopback: loopback.map(|stream| AudioChannel {
            stream,
            wav: None,
            dead: false,
        }),
        video,
    };

    if let Err(e) = session.start_streams(log) {
        // The open failed outright: discard the already-opened MP4 part
        // file so nothing is left behind.
        if let Some(mut video) = session.video.take() {
            video.leg.abort();
        }
        return Err(e);
    }

    if session.video.is_none() {
        // WAV fallback: attach the per-channel files before the first
        // pump tick (the streams buffer up to 200 ms meanwhile).
        for (kind, slot) in [
            (StreamKind::Mic, &mut session.mic),
            (StreamKind::Loopback, &mut session.loopback),
        ] {
            let Some(channel) = slot else { continue };
            let path = crate::naming::stream_file(&spec.base_path, kind);
            let (rate, ch) = match kind {
                StreamKind::Mic => (MIC_SAMPLE_RATE as u32, 1u16),
                _ => (LOOPBACK_SAMPLE_RATE as u32, 2u16),
            };
            match WavSink::create(path, rate, ch, 16) {
                Ok(wav) => channel.wav = Some(wav),
                Err(e) => {
                    if kind == StreamKind::Mic {
                        return Err(anyhow::anyhow!("mic WAV sink create failed: {e:#}"));
                    }
                    log.warn(&format!(
                        "loopback WAV sink create failed, continuing without it: {e:#}"
                    ));
                    channel.dead = true;
                }
            }
        }
    }
    Ok(session)
}

/// Capture the first screen frame and open the MP4 leg. `screen` is
/// injected so tests run deterministic synthetic frames.
fn try_open_video(
    spec: &StartSpec,
    mut screen: Box<dyn ScreenIn>,
    starter: &mut dyn VideoStarter,
    channels: u16,
    log: &Log,
) -> anyhow::Result<VideoPath> {
    let first = screen
        .capture()
        .map_err(|e| anyhow::anyhow!("primary screen capture failed: {e:#}"))?;
    let final_path = crate::naming::video_file(&spec.video_base_path);
    let leg = starter
        .start(&first, channels, &final_path, spec.video_fps)
        .map_err(|e| {
            anyhow::anyhow!(
                "video encoder open failed ({}): {e:#}",
                final_path.display()
            )
        })?;
    log.info(&format!(
        "video capture open: {} ({}x{} native @ {}fps, {} audio channel(s))",
        final_path.display(),
        first.width,
        first.height,
        spec.video_fps,
        channels
    ));
    Ok(VideoPath {
        leg,
        screen,
        mixer: AudioMixer::new(channels),
        next_frame_at: Instant::now() + frame_interval(spec.video_fps),
        frame_fail_logged: false,
    })
}

/// Stop streams, flush the sinks (rename `.part` files), hash files and
/// build the finish report. The MP4 gets its remaining audio mixed in
/// before the `moov` index is written.
fn finalize_session(mut session: ActiveRecording, log: &Log, data_dir: &Path) -> FinishedRecording {
    let duration_s = session.started_at.elapsed().as_secs_f64();
    for channel in session.mic.iter_mut().chain(session.loopback.iter_mut()) {
        channel.stream.stop();
    }

    let mut files = Vec::new();
    match session.video.as_mut() {
        Some(video) => {
            let tail = video.mixer.flush_all();
            if let Err(e) = video.leg.write_pcm(&tail) {
                log.error(&format!(
                    "flushing the last audio into the MP4 failed: {e:#}"
                ));
            }
            match video.leg.finalize() {
                Ok(bytes) if bytes > 0 => {
                    let path = video.leg.final_path().to_path_buf();
                    match crate::events::sha16_file(&path) {
                        Ok(sha) => files.push(FinalizedFile {
                            rel_path: crate::naming::relative_media_path(data_dir, &path),
                            path,
                            bytes,
                            sha16: sha,
                            stream: StreamKind::Video,
                        }),
                        Err(e) => log.warn(&format!("hash failed for the MP4: {e}")),
                    }
                }
                Ok(_) => {
                    log.warn("video leg produced no data; MP4 dropped");
                    let path = video.leg.final_path().to_path_buf();
                    video.leg.abort();
                    let _ = std::fs::remove_file(&path);
                }
                Err(e) => {
                    log.error(&format!("MP4 finalize failed; recording dropped: {e:#}"));
                    video.leg.abort();
                }
            }
        }
        None => {
            for (stream, channel) in [
                (StreamKind::Mic, session.mic.take()),
                (StreamKind::Loopback, session.loopback.take()),
            ] {
                let Some(mut channel) = channel else { continue };
                let Some(mut wav) = channel.wav.take() else {
                    continue;
                };
                match wav.finalize() {
                    Ok(bytes) if bytes > 0 => {
                        let path = crate::naming::stream_file(&session.spec.base_path, stream);
                        match crate::events::sha16_file(&path) {
                            Ok(sha) => files.push(FinalizedFile {
                                rel_path: crate::naming::relative_media_path(data_dir, &path),
                                path,
                                bytes: bytes + 44,
                                sha16: sha,
                                stream,
                            }),
                            Err(e) => log.warn(&format!("hash failed for {}: {e}", path.display())),
                        }
                    }
                    Ok(_) => {
                        log.warn(&format!(
                            "{} stream produced no data (device silent/absent); file dropped",
                            stream.label()
                        ));
                        let path = crate::naming::stream_file(&session.spec.base_path, stream);
                        let _ = std::fs::remove_file(&path);
                    }
                    Err(e) => {
                        log.error(&format!(
                            "finalize failed for {} stream: {e:#}",
                            stream.label()
                        ));
                    }
                }
            }
        }
    }

    log.info(&format!(
        "recording finished: {} file(s), {:.1}s, trigger {} ({})",
        files.len(),
        duration_s,
        session.spec.trigger_label,
        match session.mode {
            RecordMode::Video => "video",
            RecordMode::AudioFallback => "audio-only WAV",
        }
    ));
    FinishedRecording {
        spec: session.spec,
        duration_s,
        files,
        error: None,
    }
}

/// The worker: owns WASAPI/GDI/MF objects on its own thread. Replies with
/// exactly one `Started` and one `Finished` per accepted `Start` on
/// `done_tx`.
fn worker_loop(
    cmd_rx: Receiver<CaptureCommand>,
    done_tx: Sender<WorkerMessage>,
    data_dir: &Path,
    log: Log,
) {
    if !wasapi::initialize_mta().is_ok() {
        log.warn("COM (MTA) initialization failed; capture may still work via auto-init");
    }
    let mut starter: Box<dyn VideoStarter> = Box::new(MfVideoStarter);
    let mut active: Option<ActiveRecording> = None;

    loop {
        // 1. Commands first so Stop is honored promptly.
        let mut stop_requested = false;
        loop {
            match cmd_rx.try_recv() {
                Ok(CaptureCommand::Start(spec)) => {
                    if active.is_some() {
                        log.warn(&format!(
                            "start ignored, already recording ({})",
                            spec.trigger_label
                        ));
                    } else {
                        match open_recording(&spec, starter.as_mut(), &log) {
                            Ok(rec) => {
                                let _ = done_tx.send(WorkerMessage::Started {
                                    spec: spec.clone(),
                                    mode: rec.mode,
                                });
                                active = Some(rec);
                            }
                            Err(e) => {
                                log.error(&format!(
                                    "capture start failed ({}): {e:#}",
                                    spec.trigger_label
                                ));
                                let _ = done_tx.send(WorkerMessage::Finished(FinishedRecording {
                                    spec,
                                    duration_s: 0.0,
                                    files: Vec::new(),
                                    error: Some(format!("{e:#}")),
                                }));
                            }
                        }
                    }
                }
                Ok(CaptureCommand::Stop) => {
                    stop_requested = true;
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    // Run loop gone: finalize and exit.
                    if let Some(rec) = active.take() {
                        let finished = finalize_session(rec, &log, data_dir);
                        let _ = done_tx.send(WorkerMessage::Finished(finished));
                    }
                    wasapi::deinitialize();
                    return;
                }
            }
        }

        // 2. Pump the active session.
        if let Some(mut rec) = active.take() {
            match rec.pump_tick(Instant::now(), &log) {
                Ok(()) => active = Some(rec),
                Err(e) => {
                    log.error(&format!("capture failure: {e:#}"));
                    let finished = finalize_session(rec, &log, data_dir);
                    let _ = done_tx.send(WorkerMessage::Finished(finished));
                }
            }
        }

        // 3. Stop finalization.
        if stop_requested && active.is_some() {
            if let Some(rec) = active.take() {
                let finished = finalize_session(rec, &log, data_dir);
                let _ = done_tx.send(WorkerMessage::Finished(finished));
            }
        }

        std::thread::sleep(Duration::from_millis(PUMP_INTERVAL_MS));
    }
}

/// Spawn the worker thread. Returns its join handle.
pub fn spawn_worker(
    cmd_rx: Receiver<CaptureCommand>,
    done_tx: Sender<WorkerMessage>,
    data_dir: &Path,
    log: Log,
) -> JoinHandle<()> {
    let data_dir = data_dir.to_path_buf();
    std::thread::Builder::new()
        .name("watcher-audio-capture".to_string())
        .spawn(move || worker_loop(cmd_rx, done_tx, &data_dir, log))
        .expect("spawn capture worker thread")
}

/// Probes used by sibling test modules (e.g. the machine-loop integration
/// test in `daemon.rs`).
#[cfg(all(test, windows))]
pub(crate) mod test_probe {
    /// Whether an NV12->H264 encoder MFT is registered (real Windows
    /// machines and stock client SKUs; "N" editions without the Media
    /// Feature Pack have none).
    pub fn has_h264_encoder_mft() -> bool {
        use windows::Win32::Media::MediaFoundation::{
            MFTEnumEx, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ALL, MFT_REGISTER_TYPE_INFO,
        };
        use windows::Win32::System::Com::CoTaskMemFree;

        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: windows::Win32::Media::MediaFoundation::MFMediaType_Video,
            guidSubtype: windows::Win32::Media::MediaFoundation::MFVideoFormat_NV12,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: windows::Win32::Media::MediaFoundation::MFMediaType_Video,
            guidSubtype: windows::Win32::Media::MediaFoundation::MFVideoFormat_H264,
        };
        let mut count = 0u32;
        let mut activates: *mut Option<windows::Win32::Media::MediaFoundation::IMFActivate> =
            std::ptr::null_mut();
        // SAFETY: enumeration plus CoTaskMemFree of the returned array.
        unsafe {
            let hr = MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_ALL,
                Some(&input),
                Some(&output),
                &mut activates,
                &mut count,
            );
            if hr.is_ok() && !activates.is_null() {
                CoTaskMemFree(Some(activates.cast()));
            }
        }
        count > 0
    }
}

// ---------------------------------------------------------------------------
// Fake-clock machine tests: session assembly, mode decision, fallback and
// finalization driven with scripted devices (no real capture hardware).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod machine_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("watcher-audio-mt-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// `media/audio/<YYYY>/<MM>/<DD>/<ts>_<trigger>` under a temp dir.
    fn spec_for(tag: &str, trigger_label: &str) -> (PathBuf, StartSpec) {
        let dir = temp_dir(tag);
        let now = chrono::Local::now();
        let spec = StartSpec {
            trigger_label: trigger_label.to_string(),
            process: if trigger_label == "manual" {
                None
            } else {
                Some("ms-teams.exe".to_string())
            },
            source: if trigger_label == "manual" {
                "cli"
            } else {
                "auto"
            },
            detect_mode: if trigger_label == "manual" {
                None
            } else {
                Some("audio-session")
            },
            base_path: crate::naming::base_path(
                &dir.join("media").join("audio"),
                &now,
                &label(trigger_label),
            ),
            video_base_path: crate::naming::base_path(
                &dir.join("media").join("video"),
                &now,
                &label(trigger_label),
            ),
            video_fps: 5,
            with_loopback: true,
            started_rfc3339: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        };
        (dir, spec)
    }

    fn label(trigger_label: &str) -> crate::machine::Trigger {
        if trigger_label == "manual" {
            crate::machine::Trigger::Manual
        } else {
            crate::machine::Trigger::Auto("ms-teams.exe".into())
        }
    }

    /// Scripted audio: one chunk per poll, empty afterwards.
    struct ScriptedIn {
        chunks: VecDeque<Vec<u8>>,
    }

    impl ScriptedIn {
        fn pcm(seconds: f32, step: i16, channels: u16) -> Vec<u8> {
            let frames = (seconds * 48_000.0) as usize;
            let mut out = Vec::with_capacity(frames * channels as usize * 2);
            for i in 0..frames {
                let v = (i32::from(step) * (i % 100) as i32) as i16;
                for _ in 0..channels {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            out
        }
    }

    impl AudioIn for ScriptedIn {
        fn start(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        fn poll(&mut self) -> anyhow::Result<Vec<u8>> {
            Ok(self.chunks.pop_front().unwrap_or_default())
        }
        fn stop(&mut self) {}
    }

    /// Fails on start (simulates a device that opened but cannot run).
    struct StartFailIn;

    impl AudioIn for StartFailIn {
        fn start(&mut self) -> anyhow::Result<()> {
            anyhow::bail!("fake start failure")
        }
        fn poll(&mut self) -> anyhow::Result<Vec<u8>> {
            Ok(Vec::new())
        }
        fn stop(&mut self) {}
    }

    /// Synthetic screen frames; can fail the first grab.
    struct FakeScreen {
        fail_first: bool,
        width: u16,
        height: u16,
        ticks: u8,
        calls: u64,
    }

    impl FakeScreen {
        fn new(fail_first: bool) -> FakeScreen {
            FakeScreen {
                fail_first,
                width: 320,
                height: 240,
                ticks: 0,
                calls: 0,
            }
        }
    }

    impl ScreenIn for FakeScreen {
        fn capture(&mut self) -> anyhow::Result<Frame> {
            self.calls += 1;
            if self.fail_first {
                self.fail_first = false;
                anyhow::bail!("fake screen failure");
            }
            let frame = Frame::synthetic(self.width, self.height, self.ticks);
            self.ticks = self.ticks.wrapping_add(1);
            Ok(frame)
        }
    }

    /// MP4 leg writing to a stub file (no encoder); can fail writes after
    /// a number of successes (mid-session video failure).
    struct FakeLeg {
        path: PathBuf,
        fail_after_writes: Option<usize>,
        writes: usize,
        frame_writes: u64,
        bytes_written: u64,
        aborted: bool,
    }

    impl FakeLeg {
        fn new(path: PathBuf) -> FakeLeg {
            FakeLeg {
                path,
                fail_after_writes: None,
                writes: 0,
                frame_writes: 0,
                bytes_written: 0,
                aborted: false,
            }
        }

        fn failing_after(path: PathBuf, after: usize) -> FakeLeg {
            FakeLeg {
                fail_after_writes: Some(after),
                ..FakeLeg::new(path)
            }
        }

        fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
            if let Some(limit) = self.fail_after_writes {
                if self.writes >= limit {
                    return Err(io::Error::other("fake video failure"));
                }
            }
            use std::io::Write;
            self.writes += 1;
            self.bytes_written += bytes.len() as u64;
            if let Some(parent) = self.path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?
                .write_all(bytes)?;
            Ok(())
        }
    }

    impl VideoLeg for FakeLeg {
        fn write_frame(&mut self, _frame: &Frame) -> io::Result<()> {
            self.frame_writes += 1;
            self.append(&[0u8; 64])
        }
        fn write_pcm(&mut self, pcm: &[u8]) -> io::Result<()> {
            if pcm.is_empty() {
                return Ok(());
            }
            self.append(pcm)
        }
        fn finalize(&mut self) -> io::Result<u64> {
            Ok(self.bytes_written)
        }
        fn abort(&mut self) {
            self.aborted = true;
            let _ = std::fs::remove_file(&self.path);
        }
        fn final_path(&self) -> &Path {
            &self.path
        }
    }

    /// Starter handing out [`FakeLeg`]s; can simulate an encoder that
    /// cannot open.
    struct FakeStarter {
        fail: bool,
    }

    impl VideoStarter for FakeStarter {
        fn start(
            &mut self,
            _first_frame: &Frame,
            _channels: u16,
            final_path: &Path,
            _fps: u32,
        ) -> io::Result<Box<dyn VideoLeg>> {
            if self.fail {
                return Err(io::Error::other("fake encoder failure"));
            }
            Ok(Box::new(FakeLeg::new(final_path.to_path_buf())))
        }
    }

    fn pump_seconds(session: &mut ActiveRecording, log: &Log, seconds: u64, step_ms: u64) {
        let mut now = Instant::now();
        for _ in 0..(seconds * 1000 / step_ms) {
            now += Duration::from_millis(step_ms);
            session
                .pump_tick(now, log)
                .expect("session must keep pumping");
        }
    }

    fn files_in(dir: &Path, extension: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&d) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == extension) {
                    out.push(path);
                }
            }
        }
        out.sort();
        out
    }

    /// #76: an auto recording produces ONE MP4 under media/video - screen
    /// frames at the configured fps, mic+loopback mixed - and no WAV
    /// files.
    #[test]
    fn auto_recording_produces_single_mp4_video() {
        let (dir, spec) = spec_for("auto-video", "auto_ms-teams");
        let log = Log::stderr_only();
        let loopback = Box::new(ScriptedIn {
            chunks: VecDeque::from([ScriptedIn::pcm(2.0, 100, 2)]),
        });
        let mic = Box::new(ScriptedIn {
            chunks: VecDeque::from([ScriptedIn::pcm(2.0, 40, 1)]),
        });
        let mut starter = FakeStarter { fail: false };
        let mut session = assemble_session(
            &spec,
            Some(loopback),
            mic,
            Box::new(FakeScreen::new(false)),
            &mut starter,
            &log,
        )
        .expect("open");
        assert_eq!(session.mode, RecordMode::Video);

        pump_seconds(&mut session, &log, 2, 50);
        let finished = finalize_session(session, &log, &dir);

        assert!(finished.error.is_none());
        assert_eq!(finished.files.len(), 1, "one MP4, no per-stream files");
        let file = &finished.files[0];
        assert_eq!(file.stream, StreamKind::Video);
        assert_eq!(file.stream.media_kind(), "video");
        assert!(
            file.rel_path.contains("media/video/")
                && file.rel_path.ends_with("_auto_ms-teams_video.mp4"),
            "MP4 must live under media/video with the #76 name, got {}",
            file.rel_path
        );
        assert!(file.bytes > 0);
        let leg_path = &file.path;
        assert!(leg_path.exists());
        assert!(
            !leg_path.with_extension("mp4.part").exists(),
            "no part left"
        );
        assert!(
            files_in(&dir.join("media").join("audio"), "wav").is_empty(),
            "no WAV files when video succeeds"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #76: manual recordings capture screen+mic video; a loopback that
    /// failed to open must not fail the recording (mono track instead).
    #[test]
    fn manual_video_survives_missing_loopback() {
        let (dir, spec) = spec_for("manual-noloop", "manual");
        let log = Log::stderr_only();
        let mic = Box::new(ScriptedIn {
            chunks: VecDeque::from([ScriptedIn::pcm(1.0, 60, 1)]),
        });
        let mut starter = FakeStarter { fail: false };
        let mut session = assemble_session(
            &spec,
            None,
            mic,
            Box::new(FakeScreen::new(false)),
            &mut starter,
            &log,
        )
        .expect("open without loopback");
        assert_eq!(
            session.mode,
            RecordMode::Video,
            "missing loopback stays video"
        );

        pump_seconds(&mut session, &log, 1, 50);
        let finished = finalize_session(session, &log, &dir);

        assert_eq!(finished.files.len(), 1);
        assert_eq!(finished.files[0].stream, StreamKind::Video);
        assert!(finished.files[0].rel_path.ends_with("_manual_video.mp4"));
        assert!(
            files_in(&dir.join("media").join("audio"), "wav").is_empty(),
            "mic-only WAVs are never written for a video session"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #76: when the video encoder cannot open, the session falls back to
    /// the existing audio-only WAV path (naming and .part semantics), the
    /// fallback is logged loudly, and no MP4 remains.
    #[test]
    fn encoder_open_failure_falls_back_to_wav() {
        let (dir, spec) = spec_for("encoder-fail", "manual");
        let log = Log::stderr_only();
        let loopback = Box::new(ScriptedIn {
            chunks: VecDeque::from([ScriptedIn::pcm(1.0, 90, 2)]),
        });
        let mic = Box::new(ScriptedIn {
            chunks: VecDeque::from([ScriptedIn::pcm(1.0, 50, 1)]),
        });
        let mut starter = FakeStarter { fail: true };
        let mut session = assemble_session(
            &spec,
            Some(loopback),
            mic,
            Box::new(FakeScreen::new(false)),
            &mut starter,
            &log,
        )
        .expect("open");
        assert_eq!(
            session.mode,
            RecordMode::AudioFallback,
            "encoder failure must switch the session to WAV"
        );

        pump_seconds(&mut session, &log, 1, 50);
        let finished = finalize_session(session, &log, &dir);

        assert!(finished.error.is_none());
        let wavs: Vec<&str> = finished.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(
            wavs.iter().all(|p| p.contains("media/audio/")),
            "fallback WAVs live under media/audio, got {wavs:?}"
        );
        assert!(
            wavs.iter().any(|p| p.ends_with("_mic.wav")),
            "mic WAV with the existing naming"
        );
        assert!(
            wavs.iter().any(|p| p.ends_with("_loopback.wav")),
            "loopback WAV with the existing naming"
        );
        for file in &finished.files {
            assert_ne!(file.stream, StreamKind::Video);
            assert_eq!(file.stream.media_kind(), "audio");
        }
        assert!(
            files_in(&dir.join("media").join("video"), "mp4").is_empty(),
            "no MP4 when the encoder cannot open"
        );
        assert!(
            files_in(&dir.join("media").join("video"), "part").is_empty(),
            "no MP4 part leftovers"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #76: a video write failure mid-session aborts the truncated MP4
    /// and the session continues audio-only WAV; the final report carries
    /// the WAV files.
    #[test]
    fn video_write_failure_mid_session_falls_back_to_wav() {
        let (dir, spec) = spec_for("mid-fail", "manual");
        let log = Log::stderr_only();
        let mic = Box::new(ScriptedIn {
            chunks: VecDeque::from(
                (0..8)
                    .map(|_| ScriptedIn::pcm(0.5, 30, 1))
                    .collect::<Vec<_>>(),
            ),
        });
        let mut starter = FakeStarter { fail: false };
        let mut session = assemble_session(
            &spec,
            None,
            mic,
            Box::new(FakeScreen::new(false)),
            &mut starter,
            &log,
        )
        .expect("open");

        // Sabotage the leg: fail from the 3rd write on.
        let video_path = session
            .video
            .as_ref()
            .map(|v| v.leg.final_path().to_path_buf())
            .expect("video leg");
        let leg = FakeLeg::failing_after(video_path.clone(), 3);
        if let Some(video) = session.video.as_mut() {
            video.leg = Box::new(leg);
        }

        // Pump until the failure trips, then keep pumping (the session
        // must continue in WAV mode).
        let mut now = Instant::now();
        let mut fell_back = false;
        for _ in 0..100 {
            now += Duration::from_millis(50);
            match session.pump_tick(now, &log) {
                Ok(()) => {
                    if session.mode == RecordMode::AudioFallback {
                        fell_back = true;
                        break;
                    }
                }
                Err(e) => panic!("mid-session fallback must keep the session alive: {e}"),
            }
        }
        assert!(fell_back, "the session must fall back within a few ticks");
        assert!(session.video.is_none(), "the truncated MP4 is dropped");
        assert!(
            !video_path.exists(),
            "the failed MP4 part file must be discarded"
        );

        // Mic data keeps flowing into the fallback WAV.
        for _ in 0..10 {
            now += Duration::from_millis(50);
            session.pump_tick(now, &log).expect("WAV continuation");
        }
        let finished = finalize_session(session, &log, &dir);
        assert!(
            finished
                .files
                .iter()
                .any(|f| f.stream == StreamKind::Mic && f.rel_path.ends_with("_mic.wav")),
            "post-failure audio lands in the existing mic WAV"
        );
        assert!(
            finished.files.iter().all(|f| f.stream != StreamKind::Video),
            "no MP4 in the report after a mid-session fallback"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stop request right after start still finalizes a playable
    /// session (the grace-stop path feeds `CaptureCommand::Stop` into
    /// exactly this finalize).
    #[test]
    fn stop_after_start_finalizes_the_video() {
        let (dir, spec) = spec_for("quick-stop", "auto_ms-teams");
        let log = Log::stderr_only();
        let mic = Box::new(ScriptedIn {
            chunks: VecDeque::from([ScriptedIn::pcm(1.0, 70, 1)]),
        });
        let mut starter = FakeStarter { fail: false };
        let mut session = assemble_session(
            &spec,
            None,
            mic,
            Box::new(FakeScreen::new(false)),
            &mut starter,
            &log,
        )
        .expect("open");
        pump_seconds(&mut session, &log, 1, 50);
        let finished = finalize_session(session, &log, &dir);
        assert_eq!(finished.files.len(), 1);
        assert!(finished.files[0].path.exists(), "MP4 finalized on stop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A mic whose stream start fails fails the session outright
    /// (the mic is essential; the worker reports an error finish).
    #[test]
    fn mic_start_failure_fails_the_session() {
        let (dir, spec) = spec_for("mic-start-fail", "manual");
        let log = Log::stderr_only();
        let mic = Box::new(StartFailIn);
        let mut starter = FakeStarter { fail: false };
        let opened = assemble_session(
            &spec,
            None,
            mic,
            Box::new(FakeScreen::new(false)),
            &mut starter,
            &log,
        );
        assert!(opened.is_err(), "mic start failure must fail the open");
        assert!(
            files_in(&dir, "part").is_empty() && files_in(&dir, "wav").is_empty(),
            "a failed open leaves no files behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Screen frames arrive at the configured cadence (~fps), not per
    /// pump tick.
    #[test]
    fn frames_follow_the_fps_cadence() {
        let (dir, spec) = spec_for("cadence", "manual");
        let log = Log::stderr_only();
        let mic = Box::new(ScriptedIn {
            chunks: VecDeque::from([ScriptedIn::pcm(1.0, 20, 1)]),
        });
        let frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut starter = CountingStarter {
            frames: std::sync::Arc::clone(&frames),
        };
        // spec_for sets 5 fps; force 2 fps for an easy assertion.
        let mut spec = spec.clone();
        spec.video_fps = 2;
        let mut session = assemble_session(
            &spec,
            None,
            mic,
            Box::new(FakeScreen::new(false)),
            &mut starter,
            &log,
        )
        .expect("open");

        // 2 s at 50 ms ticks: the first frame lands one interval after
        // open, then every 500 ms -> exactly 3 frames at t=500/1000/1500
        // (the t=2000 tick is the last one pumped, off-by-one safe: the
        // grid starts at open, ticks start ~50 ms later).
        pump_seconds(&mut session, &log, 2, 50);
        let written = frames.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            (3..=4).contains(&written),
            "2 s at 2 fps must write 3-4 frames, got {written}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Stereo mix: saturating add, and leftover loopback carries over to
    /// the next mic data.
    #[test]
    fn mixer_stereo_mix_saturates_and_carries() {
        let mut mixer = AudioMixer::new(2);
        let out = mixer.push_mic(&[0xFF, 0x7F, 0x00, 0x80]); // +32767, -32768
        assert!(out.is_empty(), "no loopback yet: nothing mixed");
        let out = mixer.push_loopback(&[
            0xFF, 0x7F, 0x00, 0x80, // frame (max, min)
            0x00, 0x00, 0x00, 0x00, // silence frame
            0x00, 0x00, 0x00, 0x00, // carried silence frame
        ]);
        assert_eq!(out.len(), 8, "two mixed frames, one loopback frame carried");
        let l = i16::from_le_bytes([out[0], out[1]]);
        let r = i16::from_le_bytes([out[2], out[3]]);
        assert_eq!(l, i16::MAX, "mic sample 0 + loopback L saturates");
        // The mono mic sample feeds both channels: R = 32767 + (-32768).
        assert_eq!(r, -1);
        // The carried loopback frame mixes with the new mic data (mic
        // sample 0 lands on both channels; sample 1 stays carried).
        let out = mixer.push_mic(&[0x01, 0x00, 0x02, 0x00]);
        assert_eq!(out.len(), 4, "carried loopback mixes with new mic");
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 1);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), 1);
        let out = mixer.flush_all();
        assert_eq!(out.len(), 4, "the leftover mic sample flushes mic-only");
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 2);
    }

    /// Mono track (no loopback): mic passes through block-aligned.
    #[test]
    fn mixer_mono_passes_mic_through() {
        let mut mixer = AudioMixer::new(1);
        let out = mixer.push_mic(&[1, 2, 3, 4]);
        assert_eq!(out, vec![1, 2, 3, 4]);
        let out = mixer.push_mic(&[5]);
        assert!(out.is_empty(), "odd bytes wait for a whole sample");
        let out = mixer.push_mic(&[6]);
        assert_eq!(out, vec![5, 6]);
    }

    /// flush_all emits everything with the shorter stream zero-padded,
    /// in timeline order.
    #[test]
    fn mixer_flush_all_zero_pads() {
        let mut mixer = AudioMixer::new(2);
        mixer.push_mic(&[0x10, 0x00, 0x20, 0x00, 0x30, 0x00]);
        let mixed = mixer.push_loopback(&[0x05, 0x00, 0x06, 0x00]);
        assert_eq!(mixed.len(), 4, "one mixed frame out");
        assert_eq!(
            i16::from_le_bytes([mixed[0], mixed[1]]),
            0x15,
            "mic+loop saturated on the left channel"
        );
        // Leftover mic (2 frames) flushes as mic-only.
        let out = mixer.flush_all();
        assert_eq!(out.len(), 8, "2 mic-only frames of stereo out");
        assert_eq!(
            i16::from_le_bytes([out[0], out[1]]),
            0x20,
            "zero-padded loopback"
        );
        assert_eq!(i16::from_le_bytes([out[4], out[5]]), 0x30);
    }

    /// A video session whose screen dies at open falls back to WAV.
    #[test]
    fn screen_failure_at_open_falls_back_to_wav() {
        let (dir, spec) = spec_for("screen-fail", "manual");
        let log = Log::stderr_only();
        let mic = Box::new(ScriptedIn {
            chunks: VecDeque::from([ScriptedIn::pcm(1.0, 10, 1)]),
        });
        let mut starter = FakeStarter { fail: false };
        let mut session = assemble_session(
            &spec,
            None,
            mic,
            Box::new(FakeScreen::new(true)),
            &mut starter,
            &log,
        )
        .expect("open");
        assert_eq!(
            session.mode,
            RecordMode::AudioFallback,
            "no first screen frame -> WAV fallback"
        );
        pump_seconds(&mut session, &log, 1, 50);
        let finished = finalize_session(session, &log, &dir);
        assert!(finished.files.iter().any(|f| f.stream == StreamKind::Mic));
        assert!(files_in(&dir.join("media").join("video"), "mp4").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Starter handing out frame-counting legs (cadence test).
    struct CountingStarter {
        frames: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl VideoStarter for CountingStarter {
        fn start(
            &mut self,
            _first_frame: &Frame,
            _channels: u16,
            _final_path: &Path,
            _fps: u32,
        ) -> io::Result<Box<dyn VideoLeg>> {
            Ok(Box::new(CountingLeg {
                frames: std::sync::Arc::clone(&self.frames),
            }))
        }
    }

    /// Test leg that only counts written frames.
    struct CountingLeg {
        frames: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl VideoLeg for CountingLeg {
        fn write_frame(&mut self, _frame: &Frame) -> io::Result<()> {
            self.frames
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
        fn write_pcm(&mut self, _pcm: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn finalize(&mut self) -> io::Result<u64> {
            Ok(0)
        }
        fn abort(&mut self) {}
        fn final_path(&self) -> &Path {
            Path::new("")
        }
    }
}
