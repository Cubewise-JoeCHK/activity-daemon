//! Windows Media Foundation Sink Writer wrapper: BGRA + PCM in,
//! H.264 + AAC MP4 out, in real time (issue #75).
//!
//! The sink writes through an explicit `MFCreateMPEG4MediaSink` on an
//! `IMFByteStream` opened on `<final>.mp4.part`, so the container is
//! always MP4 regardless of the file extension (`.part` would otherwise
//! not be recognized). Target (encoded) types are fixed when the media
//! sink is created; the Sink Writer then inserts the inbox H.264/AAC
//! software encoders between our input types (NV12 / PCM) and those
//! targets. Finalize writes the `moov` index, after which the `.part`
//! file is renamed; a sink dropped without finalize discards the part
//! file ([`crate::sink::PartFile`]).
//!
//! Create, use and drop on one thread (COM/MF apartment rules).

use std::io;
use std::io::ErrorKind;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use log::info;
use windows::core::PCWSTR;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    self as mf, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateFile, MFCreateMPEG4MediaSink,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromMediaSink,
    MFMediaType_Audio, MFMediaType_Video, MFShutdown, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFSTARTUP_LITE, MF_ACCESSMODE_WRITE, MF_FILEFLAGS_NONE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_OPENMODE_DELETE_IF_EXIST, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use crate::conv::bgra_to_nv12_scaled;
use crate::frame::{cap_to_1080p, Frame};
use crate::sink::{PartFile, MAX_MP4_TOTAL_BYTES};

/// Video encode parameters for one sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoParams {
    /// Native capture width (capped to the 1080p box at create).
    pub width: u16,
    /// Native capture height (capped to the 1080p box at create).
    pub height: u16,
    /// Frames per second fed to the encoder.
    pub fps: u32,
    /// H.264 target bitrate in bits per second.
    pub bitrate_bps: u32,
}

impl VideoParams {
    /// Issue #75 placeholder: the given native size at [`crate::DEFAULT_FPS`]
    /// and [`crate::DEFAULT_VIDEO_BITRATE_BPS`].
    pub fn placeholder(native_width: u16, native_height: u16) -> VideoParams {
        VideoParams {
            width: native_width,
            height: native_height,
            fps: crate::DEFAULT_FPS,
            bitrate_bps: crate::DEFAULT_VIDEO_BITRATE_BPS,
        }
    }
}

/// Audio encode parameters for one sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioParams {
    /// PCM input sample rate.
    pub sample_rate: u32,
    /// 1 = mic, 2 = loopback.
    pub channels: u16,
    /// AAC target bitrate in bits per second.
    pub bitrate_bps: u32,
}

impl AudioParams {
    /// Issue #75 placeholder: [`crate::DEFAULT_AUDIO_SAMPLE_RATE`] with the
    /// mono/stereo AAC placeholder bitrate.
    pub fn placeholder(channels: u16) -> AudioParams {
        AudioParams {
            sample_rate: crate::DEFAULT_AUDIO_SAMPLE_RATE,
            channels,
            bitrate_bps: if channels <= 1 {
                crate::DEFAULT_AAC_BITRATE_BPS_MONO
            } else {
                crate::DEFAULT_AAC_BITRATE_BPS_STEREO
            },
        }
    }
}

/// Real-time MP4 sink: `<final>.mp4.part` while writing, atomic rename on
/// [`Mp4Sink::finalize`], part file discarded when dropped un-finalized.
pub struct Mp4Sink {
    part: PartFile,
    writer: Option<mf::IMFSinkWriter>,
    byte_stream: Option<mf::IMFByteStream>,
    com_owned: bool,
    mf_started: bool,
    out_w: u16,
    out_h: u16,
    fps: u32,
    sample_rate: u32,
    channels: u16,
    video_frames: u64,
    audio_frames: u64,
}

impl Mp4Sink {
    /// Start an MP4 recording at `final_path`. The final encode
    /// resolution is `video.width x video.height` capped to the 1080p
    /// box; every frame handed to [`Mp4Sink::write_video_frame`] is
    /// scaled to it. Frames and PCM are timestamped by arrival order at
    /// the fixed `fps` / `sample_rate` grid (real-time recording).
    pub fn create(
        final_path: PathBuf,
        video: VideoParams,
        audio: AudioParams,
    ) -> io::Result<Mp4Sink> {
        validate(&video, &audio)?;
        let (out_w, out_h) = cap_to_1080p(video.width, video.height);
        let part = PartFile::begin(final_path)?;

        let mut sink = Mp4Sink {
            part,
            writer: None,
            byte_stream: None,
            com_owned: false,
            mf_started: false,
            out_w,
            out_h,
            fps: video.fps,
            sample_rate: audio.sample_rate,
            channels: audio.channels,
            video_frames: 0,
            audio_frames: 0,
        };
        if let Err(err) = sink.start(&video, &audio) {
            sink.release();
            sink.part.discard();
            return Err(err);
        }
        info!(
            "mp4 sink opened: {} ({}x{} @ {}fps, {}bps video, AAC {}Hz {}ch)",
            sink.part.final_path().display(),
            sink.out_w,
            sink.out_h,
            sink.fps,
            video.bitrate_bps,
            sink.sample_rate,
            sink.channels
        );
        Ok(sink)
    }

    /// The COM/MF/encoder pipeline setup, run once from [`Mp4Sink::create`].
    fn start(&mut self, video: &VideoParams, audio: &AudioParams) -> io::Result<()> {
        // SAFETY: thread-level COM + Media Foundation init; both are
        // ref-counted globals paired with CoUninitialize/MFShutdown in
        // [`Mp4Sink::release`].
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr != RPC_E_CHANGED_MODE {
                self.com_owned = hr.is_ok();
            }
            mf::MFStartup(MF_VERSION, MFSTARTUP_LITE).map_err(|e| mf_err("MFStartup", e))?;
            self.mf_started = true;
        }

        let h264_out = video_output_type(video, self.out_w, self.out_h)?;
        let aac_out = audio_output_type(audio)?;
        let nv12_in = video_input_type(self.out_w, self.out_h, video.fps)?;
        let pcm_in = audio_input_type(audio)?;

        let writer = self.open_writer(&h264_out, &aac_out, &nv12_in, &pcm_in)?;
        self.writer = Some(writer);
        Ok(())
    }

    /// Open the MP4 byte stream + media sink + sink writer.
    fn open_writer(
        &mut self,
        h264_out: &mf::IMFMediaType,
        aac_out: &mf::IMFMediaType,
        nv12_in: &mf::IMFMediaType,
        pcm_in: &mf::IMFMediaType,
    ) -> io::Result<mf::IMFSinkWriter> {
        // SAFETY: the URL is a NUL-terminated wide string that outlives
        // the call; every handle below is stored or dropped on error.
        let byte_stream = unsafe {
            let mut wide: Vec<u16> = self
                .part
                .part_path()
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect();
            MFCreateFile(
                MF_ACCESSMODE_WRITE,
                MF_OPENMODE_DELETE_IF_EXIST,
                MF_FILEFLAGS_NONE,
                PCWSTR(wide.as_mut_ptr()),
            )
            .map_err(|e| mf_err("MFCreateFile", e))?
        };
        self.byte_stream = Some(byte_stream);

        // SAFETY: media sink + sink writer creation; the writer takes its
        // own COM reference to the sink and the byte stream.
        let writer = unsafe {
            let media_sink = MFCreateMPEG4MediaSink(
                self.byte_stream.as_ref().expect("just stored"),
                h264_out,
                aac_out,
            )
            .map_err(|e| mf_err("MFCreateMPEG4MediaSink", e))?;
            let writer = MFCreateSinkWriterFromMediaSink(&media_sink, None)
                .map_err(|e| mf_err("MFCreateSinkWriterFromMediaSink", e))?;
            writer
                .SetInputMediaType(VIDEO_STREAM, nv12_in, None)
                .map_err(|e| mf_err("SetInputMediaType(video)", e))?;
            writer
                .SetInputMediaType(AUDIO_STREAM, pcm_in, None)
                .map_err(|e| mf_err("SetInputMediaType(audio)", e))?;
            writer
                .BeginWriting()
                .map_err(|e| mf_err("BeginWriting", e))?;
            writer
        };
        Ok(writer)
    }

    /// Convert one BGRA frame (any capture size) to the capped encode
    /// resolution and append it as the next 1/fps video sample.
    pub fn write_video_frame(&mut self, frame: &Frame) -> io::Result<()> {
        if self.part.total_bytes() >= MAX_MP4_TOTAL_BYTES {
            return Err(size_limit_error());
        }
        let nv12 = bgra_to_nv12_scaled(frame, self.out_w, self.out_h)?;
        let sample = self.sample_from_bytes(&nv12, true)?;
        let writer = self.writer_ref()?;
        // SAFETY: plain MF sample plumbing; the writer is alive above.
        unsafe {
            writer
                .WriteSample(VIDEO_STREAM, &sample)
                .map_err(|e| mf_err("WriteSample(video)", e))?;
        }
        self.video_frames += 1;
        self.account_disk_size()
    }

    /// Append one chunk of interleaved 16-bit PCM (byte length must be a
    /// multiple of the block align).
    pub fn write_audio(&mut self, pcm: &[u8]) -> io::Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        if self.part.total_bytes() >= MAX_MP4_TOTAL_BYTES {
            return Err(size_limit_error());
        }
        let block_align = self.channels as usize * 2;
        if !pcm.len().is_multiple_of(block_align) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "PCM chunk of {} byte(s) is not a multiple of the {block_align}-byte block align",
                    pcm.len()
                ),
            ));
        }
        let sample = self.sample_from_bytes(pcm, false)?;
        let writer = self.writer_ref()?;
        // SAFETY: plain MF sample plumbing; the writer is alive above.
        unsafe {
            writer
                .WriteSample(AUDIO_STREAM, &sample)
                .map_err(|e| mf_err("WriteSample(audio)", e))?;
        }
        self.audio_frames += pcm_frames(pcm, self.channels);
        self.account_disk_size()
    }

    /// Bytes on disk so far (mirrors `WavSink::bytes_written`).
    pub fn bytes_written(&self) -> u64 {
        self.part.total_bytes()
    }

    /// The path the file will have after finalize.
    pub fn final_path(&self) -> &Path {
        self.part.final_path()
    }

    /// Finalize the MP4 (write the `moov` index), flush and release the
    /// Media Foundation handles, then rename `.part` to the final name.
    /// Mirrors `WavSink::finalize`: callable after a size-guard error to
    /// keep the recording, and safe to call twice.
    pub fn finalize(&mut self) -> io::Result<u64> {
        if let Some(writer) = &self.writer {
            // SAFETY: synchronous MF finalize; the writer outlives the call.
            unsafe {
                writer.Finalize().map_err(|e| mf_err("Finalize", e))?;
            }
        }
        self.release();
        let total = self.part.finish()?;
        info!(
            "mp4 sink finalized: {} ({total} byte(s))",
            self.part.final_path().display()
        );
        Ok(total)
    }

    /// Abandon the recording: release the handles and delete the `.part`
    /// file (also the drop behaviour when never finalized).
    pub fn abort(&mut self) {
        self.release();
        self.part.discard();
    }

    fn writer_ref(&self) -> io::Result<&mf::IMFSinkWriter> {
        self.writer
            .as_ref()
            .ok_or_else(|| io::Error::other("mp4 sink already finalized or aborted"))
    }

    /// Wrap `bytes` into an MF sample timestamped at the next grid slot.
    fn sample_from_bytes(&self, bytes: &[u8], video: bool) -> io::Result<mf::IMFSample> {
        let (time, duration) = if video {
            (
                self.video_frames as i64 * TICKS_PER_SECOND / i64::from(self.fps),
                TICKS_PER_SECOND / i64::from(self.fps),
            )
        } else {
            (
                self.audio_frames as i64 * TICKS_PER_SECOND / i64::from(self.sample_rate),
                pcm_frames(bytes, self.channels) as i64 * TICKS_PER_SECOND
                    / i64::from(self.sample_rate),
            )
        };
        // SAFETY: buffer lock/unlock around a plain copy into MF-owned
        // memory; the sample holds a reference to the buffer.
        unsafe {
            let buffer = MFCreateMemoryBuffer(bytes.len() as u32)
                .map_err(|e| mf_err("MFCreateMemoryBuffer", e))?;
            let mut dst: *mut u8 = std::ptr::null_mut();
            buffer
                .Lock(&mut dst, None, None)
                .map_err(|e| mf_err("buffer Lock", e))?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            buffer
                .SetCurrentLength(bytes.len() as u32)
                .map_err(|e| mf_err("SetCurrentLength", e))?;
            buffer.Unlock().map_err(|e| mf_err("buffer Unlock", e))?;

            let sample = MFCreateSample().map_err(|e| mf_err("MFCreateSample", e))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| mf_err("AddBuffer", e))?;
            sample
                .SetSampleTime(time)
                .map_err(|e| mf_err("SetSampleTime", e))?;
            sample
                .SetSampleDuration(duration)
                .map_err(|e| mf_err("SetSampleDuration", e))?;
            Ok(sample)
        }
    }

    /// Update the size guard from the byte stream's real on-disk length.
    fn account_disk_size(&mut self) -> io::Result<()> {
        let byte_stream = self
            .byte_stream
            .as_ref()
            .ok_or_else(|| io::Error::other("mp4 sink already finalized or aborted"))?;
        // SAFETY: plain length query on the open byte stream.
        let len = unsafe {
            byte_stream
                .GetLength()
                .map_err(|e| mf_err("GetLength", e))?
        };
        self.part.account(len)
    }

    /// Release COM/MF handles in order (writer, byte stream, MF, COM).
    /// The `.part` discard is left to [`PartFile`]'s own Drop, which runs
    /// after this once the file handles are actually gone.
    fn release(&mut self) {
        self.writer.take();
        if let Some(byte_stream) = self.byte_stream.take() {
            // SAFETY: flush before shutdown so buffered bytes reach disk.
            unsafe {
                let _ = byte_stream.Flush();
            }
        }
        // SAFETY: ref-counted global teardown, paired with start().
        unsafe {
            if self.mf_started {
                self.mf_started = false;
                let _ = MFShutdown();
            }
            if self.com_owned {
                self.com_owned = false;
                CoUninitialize();
            }
        }
    }
}

impl Drop for Mp4Sink {
    fn drop(&mut self) {
        self.release();
    }
}

impl std::fmt::Debug for Mp4Sink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mp4Sink")
            .field("final_path", &self.part.final_path().display().to_string())
            .field("bytes_written", &self.part.total_bytes())
            .field("video_frames", &self.video_frames)
            .field("audio_frames", &self.audio_frames)
            .finish_non_exhaustive()
    }
}

/// MF 100-nanosecond tick units per second.
const TICKS_PER_SECOND: i64 = 10_000_000;

/// MPEG-4 media sink stream order: video (0) then audio (1).
const VIDEO_STREAM: u32 = 0;
const AUDIO_STREAM: u32 = 1;

/// PCM frames (per-channel samples) in a byte chunk of 16-bit audio.
fn pcm_frames(bytes: &[u8], channels: u16) -> u64 {
    bytes.len() as u64 / (u64::from(channels) * 2)
}

fn size_limit_error() -> io::Error {
    io::Error::new(
        ErrorKind::FileTooLarge,
        "recording exceeded the MP4 size limit; stream truncated",
    )
}

fn validate(video: &VideoParams, audio: &AudioParams) -> io::Result<()> {
    if video.width == 0 || video.height == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "video width/height must be non-zero",
        ));
    }
    if video.fps == 0 || video.bitrate_bps == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "video fps and bitrate must be non-zero",
        ));
    }
    if audio.sample_rate == 0 || audio.bitrate_bps == 0 || audio.channels == 0 || audio.channels > 2
    {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "audio must be mono or stereo with non-zero rate and bitrate",
        ));
    }
    Ok(())
}

fn mf_err(step: &str, e: windows::core::Error) -> io::Error {
    io::Error::other(format!("Media Foundation {step} failed: {e}"))
}

fn video_output_type(video: &VideoParams, w: u16, h: u16) -> io::Result<mf::IMFMediaType> {
    // SAFETY: attribute setters on a locally owned media type.
    unsafe {
        let vt = MFCreateMediaType().map_err(|e| mf_err("MFCreateMediaType", e))?;
        vt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| mf_err("video out MAJOR_TYPE", e))?;
        vt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .map_err(|e| mf_err("video out SUBTYPE", e))?;
        vt.SetUINT32(&MF_MT_AVG_BITRATE, video.bitrate_bps)
            .map_err(|e| mf_err("video out AVG_BITRATE", e))?;
        vt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| mf_err("video out INTERLACE_MODE", e))?;
        vt.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))
            .map_err(|e| mf_err("video out FRAME_SIZE", e))?;
        vt.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(video.fps) << 32) | 1)
            .map_err(|e| mf_err("video out FRAME_RATE", e))?;
        vt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)
            .map_err(|e| mf_err("video out PIXEL_ASPECT_RATIO", e))?;
        Ok(vt)
    }
}

fn video_input_type(w: u16, h: u16, fps: u32) -> io::Result<mf::IMFMediaType> {
    // SAFETY: attribute setters on a locally owned media type.
    unsafe {
        let vt = MFCreateMediaType().map_err(|e| mf_err("MFCreateMediaType", e))?;
        vt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| mf_err("video in MAJOR_TYPE", e))?;
        vt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| mf_err("video in SUBTYPE", e))?;
        vt.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))
            .map_err(|e| mf_err("video in FRAME_SIZE", e))?;
        vt.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)
            .map_err(|e| mf_err("video in FRAME_RATE", e))?;
        Ok(vt)
    }
}

fn audio_output_type(audio: &AudioParams) -> io::Result<mf::IMFMediaType> {
    // SAFETY: attribute setters on a locally owned media type.
    unsafe {
        let at = MFCreateMediaType().map_err(|e| mf_err("MFCreateMediaType", e))?;
        at.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| mf_err("audio out MAJOR_TYPE", e))?;
        at.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
            .map_err(|e| mf_err("audio out SUBTYPE", e))?;
        at.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, audio.sample_rate)
            .map_err(|e| mf_err("audio out SAMPLES_PER_SECOND", e))?;
        at.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(audio.channels))
            .map_err(|e| mf_err("audio out NUM_CHANNELS", e))?;
        at.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, audio.bitrate_bps / 8)
            .map_err(|e| mf_err("audio out AVG_BYTES_PER_SECOND", e))?;
        Ok(at)
    }
}

fn audio_input_type(audio: &AudioParams) -> io::Result<mf::IMFMediaType> {
    let block_align = audio.channels * 2;
    // SAFETY: attribute setters on a locally owned media type.
    unsafe {
        let at = MFCreateMediaType().map_err(|e| mf_err("MFCreateMediaType", e))?;
        at.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| mf_err("audio in MAJOR_TYPE", e))?;
        at.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
            .map_err(|e| mf_err("audio in SUBTYPE", e))?;
        at.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, audio.sample_rate)
            .map_err(|e| mf_err("audio in SAMPLES_PER_SECOND", e))?;
        at.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(audio.channels))
            .map_err(|e| mf_err("audio in NUM_CHANNELS", e))?;
        at.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(|e| mf_err("audio in BITS_PER_SAMPLE", e))?;
        at.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, u32::from(block_align))
            .map_err(|e| mf_err("audio in BLOCK_ALIGNMENT", e))?;
        at.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            audio.sample_rate * u32::from(block_align),
        )
        .map_err(|e| mf_err("audio in AVG_BYTES_PER_SECOND", e))?;
        Ok(at)
    }
}

// ---- Windows tests ------------------------------------------------------
//
// The encode smoke tests run wherever an NV12->H264 Media Foundation
// encoder MFT exists (real Windows machines and headless CI); they skip
// vacuously when none is registered (e.g. "N" editions without the
// Media Feature Pack).

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::part_path;
    use windows::Win32::Media::MediaFoundation::{
        MFTEnumEx, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ALL, MFT_REGISTER_TYPE_INFO,
    };
    use windows::Win32::System::Com::CoTaskMemFree;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("watcher-video-mf-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn sine_pcm(seconds: u32, channels: u16) -> Vec<u8> {
        let total = seconds as usize * 48_000;
        let mut pcm = Vec::with_capacity(total * 2);
        for n in 0..total {
            let v = (8_000.0 * (2.0 * std::f32::consts::TAU * 440.0 * n as f32 / 48_000.0).sin())
                as i16;
            for _ in 0..channels {
                pcm.extend_from_slice(&v.to_le_bytes());
            }
        }
        pcm
    }

    /// Write a 10 ms chunk-by-chunk copy of `pcm` into the sink.
    fn feed_audio(sink: &mut Mp4Sink, pcm: &[u8]) -> io::Result<()> {
        let ten_ms = 48_000 / 100 * 2; // 10 ms of 16-bit PCM per channel
        let mut rest = pcm;
        while !rest.is_empty() {
            let take = ten_ms.min(rest.len());
            sink.write_audio(&rest[..take])?;
            rest = &rest[take..];
        }
        Ok(())
    }

    fn any_encoder_nv12_to_h264() -> bool {
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut count = 0u32;
        let mut activates: *mut Option<mf::IMFActivate> = std::ptr::null_mut();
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

    fn skip_without_encoder() -> bool {
        if !any_encoder_nv12_to_h264() {
            eprintln!("skipping: no NV12->H264 encoder MFT registered on this machine");
            return true;
        }
        false
    }

    #[test]
    fn mp4_sink_encodes_a_playable_mp4() {
        if skip_without_encoder() {
            return;
        }
        let dir = temp_dir("smoke");
        let final_path = dir.join("20261205T090000_manual_video.mp4");
        let part = part_path(&final_path);
        let mut sink = Mp4Sink::create(
            final_path.clone(),
            VideoParams::placeholder(320, 240),
            AudioParams::placeholder(1),
        )
        .expect("create sink");

        // 2 seconds, interleaved in time: 10 frames at 5 fps, each
        // followed by its 200 ms slice of sine audio (10 ms chunks).
        let audio = sine_pcm(2, 1);
        let per_frame = audio.len() / 10;
        for seed in 0..10u8 {
            sink.write_video_frame(&Frame::synthetic(320, 240, seed))
                .expect("write frame");
            feed_audio(&mut sink, &audio[seed as usize * per_frame..][..per_frame])
                .expect("write audio slice");
            assert!(part.exists(), ".part must exist while recording");
            assert!(!final_path.exists(), "final must not exist yet");
        }

        assert!(sink.bytes_written() > 0);
        let n = sink.finalize().expect("finalize");
        assert_eq!(n, sink.bytes_written());
        assert!(!part.exists(), ".part must be renamed away");
        let bytes = std::fs::read(&final_path).expect("read final mp4");
        assert!(bytes.len() > 32);
        assert_eq!(&bytes[4..8], b"ftyp", "MP4 file type box at offset 4");
        assert!(
            bytes.windows(4).any(|w| w == b"moov"),
            "moov index must exist after finalize"
        );
        assert!(
            bytes.windows(4).any(|w| w == b"avc1"),
            "an H.264 video track must be present"
        );
        assert!(
            bytes.windows(4).any(|w| w == b"mp4a"),
            "an AAC audio track must be present"
        );

        // Finalize twice keeps the same total (mirrors WavSink).
        assert_eq!(sink.finalize().expect("finalize twice"), n);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn abandoned_sink_discards_the_part_file() {
        if skip_without_encoder() {
            return;
        }
        let dir = temp_dir("abandon");
        let final_path = dir.join("20261205T090500_manual_video.mp4");
        {
            let mut sink = Mp4Sink::create(
                final_path.clone(),
                VideoParams::placeholder(320, 240),
                AudioParams::placeholder(1),
            )
            .expect("create sink");
            sink.write_video_frame(&Frame::synthetic(320, 240, 0))
                .expect("write frame");
            sink.write_audio(&sine_pcm(1, 1)[..960])
                .expect("write audio");
            // Dropped without finalize: the .part file must go.
        }
        assert!(!final_path.exists(), "no final file without finalize");
        assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mp4_sink_refuses_writes_beyond_the_size_cap() {
        if skip_without_encoder() {
            return;
        }
        let dir = temp_dir("cap");
        let final_path = dir.join("20261205T091000_manual_video.mp4");
        let mut sink = Mp4Sink::create(
            final_path,
            VideoParams::placeholder(320, 240),
            AudioParams::placeholder(2),
        )
        .expect("create sink");
        // Simulate the cap without allocating 4 GiB: the guard refuses
        // once the accounted total reaches the limit (WAV behaviour).
        sink.part.set_total_for_tests(MAX_MP4_TOTAL_BYTES);
        let err = sink
            .write_video_frame(&Frame::synthetic(320, 240, 0))
            .expect_err("video write must refuse beyond the cap");
        assert_eq!(err.kind(), ErrorKind::FileTooLarge);
        let err = sink
            .write_audio(&sine_pcm(1, 2)[..960 * 2])
            .expect_err("audio write must refuse beyond the cap");
        assert_eq!(err.kind(), ErrorKind::FileTooLarge);
        sink.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn params_placeholder_defaults_match_issue_75() {
        let video = VideoParams::placeholder(2560, 1440);
        assert_eq!(video.fps, crate::DEFAULT_FPS);
        assert_eq!(video.bitrate_bps, crate::DEFAULT_VIDEO_BITRATE_BPS);
        let mono = AudioParams::placeholder(1);
        assert_eq!(mono.sample_rate, crate::DEFAULT_AUDIO_SAMPLE_RATE);
        assert_eq!(mono.bitrate_bps, crate::DEFAULT_AAC_BITRATE_BPS_MONO);
        let stereo = AudioParams::placeholder(2);
        assert_eq!(stereo.bitrate_bps, crate::DEFAULT_AAC_BITRATE_BPS_STEREO);
    }

    #[test]
    fn create_rejects_invalid_params() {
        let dir = temp_dir("invalid");
        let bad_video = VideoParams {
            width: 0,
            height: 240,
            fps: 5,
            bitrate_bps: 2_000_000,
        };
        let err = Mp4Sink::create(dir.join("a.mp4"), bad_video, AudioParams::placeholder(1))
            .expect_err("zero width must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        let err = Mp4Sink::create(
            dir.join("b.mp4"),
            VideoParams::placeholder(320, 240),
            AudioParams {
                sample_rate: 48_000,
                channels: 3,
                bitrate_bps: 96_000,
            },
        )
        .expect_err("three channels must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        // Nothing was created for rejected params.
        assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pcm_frames_counts_16bit_samples() {
        assert_eq!(pcm_frames(&[0u8; 8], 1), 4);
        assert_eq!(pcm_frames(&[0u8; 8], 2), 2);
        assert_eq!(pcm_frames(&[], 1), 0);
    }
}
