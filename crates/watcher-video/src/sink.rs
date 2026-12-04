//! The `.part` file lifecycle shared by every recording sink: bounded
//! writes, atomic rename on finalize, discard when never finalized.
//!
//! Mirrors `watcher-audio::sink::WavSink`'s behaviour (issue #75): the
//! file exists as `<final>.part` while recording and is renamed to the
//! final name only on finalize, so a crash never leaves half-named
//! recordings behind. Unlike the WAV sink, an un-finalized part file is
//! removed when the sink is dropped - a truncated MP4 is unplayable, so
//! it is never kept.

use std::fs;
use std::io;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Total size cap for one MP4 (mirrors the WAV sink's just-under-4-GiB
/// bound; bounded writes). At the placeholder 2 Mbps video + 128 kbps
/// audio this is roughly four hours of meeting video.
pub const MAX_MP4_TOTAL_BYTES: u64 = 0xFFFF_0000;

/// Tracks one `<final>.mp4.part` from creation to rename or discard.
/// The Windows sink (`crate::mf`) owns the Media Foundation handles and
/// calls [`PartFile::account`] with the on-disk length after each sample.
pub struct PartFile {
    part_path: PathBuf,
    final_path: PathBuf,
    total_bytes: u64,
    finished: bool,
    discarded: bool,
}

impl PartFile {
    /// Create parent directories and the empty `.part` file. The sink's
    /// byte stream opens (and truncates) this same path afterwards.
    pub fn begin(final_path: PathBuf) -> io::Result<Self> {
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let part = part_path(&final_path);
        fs::File::create(&part)?;
        Ok(PartFile {
            part_path: part,
            final_path,
            total_bytes: 0,
            finished: false,
            discarded: false,
        })
    }

    /// The path being written (`<final>.mp4.part`).
    pub fn part_path(&self) -> &Path {
        &self.part_path
    }

    /// The path the file will have after finalize.
    pub fn final_path(&self) -> &Path {
        &self.final_path
    }

    /// Bytes on disk so far (per the last [`PartFile::account`]).
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Whether the part file was finalized (or discarded).
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Account the current on-disk length after one more sample. The
    /// guard is sample-atomic (an encoded frame cannot be split), so the
    /// cap can be exceeded by at most one sample before the error fires.
    pub fn account(&mut self, on_disk_len: u64) -> io::Result<()> {
        self.total_bytes = on_disk_len;
        if on_disk_len > MAX_MP4_TOTAL_BYTES {
            return Err(io::Error::new(
                ErrorKind::FileTooLarge,
                "recording exceeded the MP4 size limit; stream truncated",
            ));
        }
        Ok(())
    }

    /// Rename the `.part` file to the final name (an existing final file
    /// wins, mirroring `WavSink`), report the total byte count. Idempotent
    /// once finished; callers may finalize after a size-guard error to
    /// keep what was recorded (same as the WAV sink). Errors after
    /// [`PartFile::discard`] - there is no file left to finalize.
    pub fn finish(&mut self) -> io::Result<u64> {
        if self.discarded {
            return Err(io::Error::other(
                "recording was aborted; the .part file was discarded",
            ));
        }
        if !self.finished {
            if !self.final_path.exists() {
                fs::rename(&self.part_path, &self.final_path)?;
            }
            self.finished = true;
        }
        Ok(self.total_bytes)
    }

    /// Delete the `.part` file (e.g. an abandoned recording) and mark the
    /// lifecycle over, suppressing the drop-time discard.
    pub fn discard(&mut self) {
        if !self.finished {
            let _ = fs::remove_file(&self.part_path);
            self.finished = true;
            self.discarded = true;
        }
    }

    /// Pretend the file is at `total` bytes (size-cap tests without
    /// allocating 4 GiB). Windows-only because the only caller is the
    /// Media Foundation sink's test module.
    #[cfg(all(test, windows))]
    pub(crate) fn set_total_for_tests(&mut self, total: u64) {
        self.total_bytes = total;
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if !self.finished {
            let _ = fs::remove_file(&self.part_path);
        }
    }
}

/// The in-progress twin of a final file: `<final>.mp4.part`.
pub fn part_path(final_path: &Path) -> PathBuf {
    let mut s = final_path.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("watcher-video-{tag}-{nanos}"));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn part_path_appends_mp4_part_suffix() {
        assert_eq!(
            part_path(Path::new("/data/x/rec.mp4")),
            Path::new("/data/x/rec.mp4.part")
        );
    }

    #[test]
    fn begin_creates_part_then_finish_renames() {
        let dir = temp_dir("lifecycle");
        let final_path = dir.join("20261205T090000_manual_video.mp4");
        let mut part = PartFile::begin(final_path.clone()).expect("begin");

        assert!(
            part.part_path().exists(),
            ".part must exist while recording"
        );
        assert!(!final_path.exists(), "final must not exist yet");
        assert_eq!(
            part.part_path(),
            final_path.with_file_name("20261205T090000_manual_video.mp4.part")
        );

        part.account(1_234).expect("account");
        assert_eq!(part.total_bytes(), 1_234);

        let n = part.finish().expect("finish");
        assert_eq!(n, 1_234);
        assert!(!part.part_path().exists());
        assert!(final_path.exists());

        // Second finish reports the same size and does nothing.
        assert_eq!(part.finish().expect("finish twice"), 1_234);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn finish_keeps_part_when_final_already_exists() {
        let dir = temp_dir("final-wins");
        let final_path = dir.join("collide.mp4");
        fs::write(&final_path, b"existing").expect("seed final");
        let mut part = PartFile::begin(final_path.clone()).expect("begin");
        part.finish().expect("finish");
        // Final untouched, part left behind for retention.
        assert_eq!(fs::read(&final_path).expect("read"), b"existing");
        assert!(part.part_path().exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn drop_without_finish_discards_the_part() {
        let dir = temp_dir("drop-discards");
        let final_path = dir.join("abandoned.mp4");
        {
            let part = PartFile::begin(final_path.clone()).expect("begin");
            assert!(part.part_path().exists());
            // Dropped without finalize here.
        }
        assert!(!final_path.exists(), "no final file");
        assert_eq!(
            fs::read_dir(&dir).expect("dir").count(),
            0,
            ".part must be gone after drop without finalize"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn discard_removes_part_and_suppresses_drop() {
        let dir = temp_dir("discard");
        let final_path = dir.join("aborted.mp4");
        let mut part = PartFile::begin(final_path.clone()).expect("begin");
        part.discard();
        assert!(part.is_finished());
        assert!(!part.part_path().exists());
        // Finalizing after a discard must not pretend a file exists.
        assert!(part.finish().is_err(), "finish after discard must error");
        // Discarding again (or dropping now) is a no-op.
        part.discard();
        drop(part);
        assert!(!final_path.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn account_guard_rejects_beyond_the_cap() {
        let dir = temp_dir("guard");
        let mut part = PartFile::begin(dir.join("big.mp4")).expect("begin");

        part.account(MAX_MP4_TOTAL_BYTES)
            .expect("exactly the cap is fine");
        let err = part
            .account(MAX_MP4_TOTAL_BYTES + 1)
            .expect_err("beyond the cap");
        assert_eq!(err.kind(), ErrorKind::FileTooLarge);
        // The over-cap length is still recorded so finalize keeps what's there.
        assert_eq!(part.total_bytes(), MAX_MP4_TOTAL_BYTES + 1);
        part.finish().expect("finalize after refusal");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn begin_creates_parent_directories() {
        let dir = temp_dir("nested");
        let final_path = dir.join("2026").join("12").join("05").join("x.mp4");
        let part = PartFile::begin(final_path.clone()).expect("begin nested");
        assert!(part.part_path().exists());
        let _ = fs::remove_dir_all(dir);
    }
}
