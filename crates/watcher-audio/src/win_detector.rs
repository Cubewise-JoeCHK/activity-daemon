//! Conferencing detector (Windows only, `#[cfg(windows)]`).
//!
//! Preferred mode (`audio-session`): enumerate the active WASAPI audio
//! sessions of every render device (`IAudioSessionManager2` /
//! `IAudioSessionEnumerator`, wrapped by the `wasapi` crate as
//! `AudioSessionManager` / `AudioSessionEnumerator`) and match the owning
//! process image name against `audio.process_list`. `SessionState::Active`
//! means the session actually has a running stream - the app is in a call,
//! not merely running.
//!
//! Fallback mode (`process-running`): when session enumeration fails for a
//! poll (no audio device, restricted COM, driver trouble), check running
//! processes (Toolhelp32 snapshot) against the same list. May over-trigger;
//! the mode in use is returned with every hit and logged by the caller so
//! the active mode is always visible.

use std::time::{SystemTime, UNIX_EPOCH};

use wasapi::{DeviceEnumerator, Direction, SessionState};

use crate::detect::{
    process_matches, ConferenceHit, ConferenceWatcher, DetectionMode, SilenceOutcome, SilenceWatch,
    SILENCE_FIRST_WARN_S, SILENCE_REPEAT_WARN_S,
};
use crate::logging::Log;

/// Guard so one poll cannot take forever on exotic session lists.
const MAX_SESSIONS_PER_DEVICE: i32 = 512;
const MAX_DEVICES_PER_POLL: usize = 32;

/// What one healthy audio-session poll observed (issue #74 observability:
/// a no-hit poll must be able to say why it found nothing).
struct SessionScan {
    hit: Option<ConferenceHit>,
    /// Image names of all active sessions seen, sorted and deduped.
    active_sessions: Vec<String>,
    /// Render devices inspected this poll.
    devices_checked: usize,
    /// Of those, devices whose session manager/enumerator failed (their
    /// sessions were invisible to this poll).
    devices_failed: usize,
}

impl SessionScan {
    /// Why this scan found no conference (WARN evidence text).
    fn no_hit_evidence(&self) -> String {
        if self.devices_checked > 0 && self.devices_failed >= self.devices_checked {
            return format!(
                "session enumeration failed on all {} render device(s)",
                self.devices_failed
            );
        }
        let skipped = if self.devices_failed > 0 {
            format!(
                ", {} device(s) unreadable (enumeration failed)",
                self.devices_failed
            )
        } else {
            String::new()
        };
        if self.active_sessions.is_empty() {
            return format!(
                "no active audio sessions on {} render device(s){skipped}",
                self.devices_checked
            );
        }
        format!(
            "active audio sessions (none match audio.process_list): {}{skipped}",
            self.active_sessions.join(", ")
        )
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Conferencing detector for Windows.
pub struct ConferencingDetector {
    /// Normalized lowercase process names, all ending in `.exe`.
    wanted: Vec<String>,
    /// Tracks mode transitions so changes are logged once.
    last_mode: Option<DetectionMode>,
    /// Rate-limited "nothing found" warnings (issue #74).
    silence: SilenceWatch,
    /// Last mismatch set logged, so the same set is not repeated.
    last_mismatch: Option<Vec<String>>,
    log: Log,
}

impl ConferencingDetector {
    pub fn new(process_list: &[String], log: Log) -> ConferencingDetector {
        let mut wanted: Vec<String> = process_list
            .iter()
            .map(|n| crate::detect::normalize_config_name(n))
            .collect();
        wanted.sort();
        wanted.dedup();
        ConferencingDetector {
            wanted,
            last_mode: None,
            silence: SilenceWatch::new(SILENCE_FIRST_WARN_S, SILENCE_REPEAT_WARN_S),
            last_mismatch: None,
            log,
        }
    }

    fn matches(&self, image_name: &str) -> bool {
        process_matches(&self.wanted, image_name)
    }

    /// Log the active-session image names when none matches and the set
    /// changed since the last log (issue #74: the real session owner must
    /// become visible so the owner can decide on the match list).
    fn log_mismatch(&mut self, active_sessions: &[String]) {
        if active_sessions.is_empty() {
            return;
        }
        if self.last_mismatch.as_deref() != Some(active_sessions) {
            self.log.info(&format!(
                "no configured process holds an active audio session; \
                 active sessions now: {}",
                active_sessions.join(", ")
            ));
        }
        self.last_mismatch = Some(active_sessions.to_vec());
    }

    /// Preferred: active audio sessions on the render devices.
    fn poll_audio_sessions(&mut self) -> anyhow::Result<SessionScan> {
        let enumerator = DeviceEnumerator::new()?;
        let collection = enumerator.get_device_collection(&Direction::Render)?;
        let mut scan = SessionScan {
            hit: None,
            active_sessions: Vec::new(),
            devices_checked: 0,
            devices_failed: 0,
        };
        for device in &collection {
            if scan.devices_checked >= MAX_DEVICES_PER_POLL {
                break;
            }
            let Ok(device) = device else {
                scan.devices_failed += 1;
                continue;
            };
            scan.devices_checked += 1;
            let Ok(manager) = device.get_iaudiosessionmanager() else {
                scan.devices_failed += 1;
                continue;
            };
            let Ok(sessions) = manager.get_audiosessionenumerator() else {
                scan.devices_failed += 1;
                continue;
            };
            let Ok(count) = sessions.get_count() else {
                scan.devices_failed += 1;
                continue;
            };
            for i in 0..count.min(MAX_SESSIONS_PER_DEVICE) {
                let Ok(control) = sessions.get_session(i) else {
                    continue;
                };
                let Ok(state) = control.get_state() else {
                    continue;
                };
                if state != SessionState::Active {
                    continue;
                }
                let Ok(pid) = control.get_process_id() else {
                    continue;
                };
                let Some(name) = process_image_name(pid) else {
                    continue;
                };
                if self.matches(&name) {
                    scan.hit = Some(ConferenceHit {
                        process: name,
                        mode: DetectionMode::AudioSession,
                    });
                    return Ok(scan);
                }
                scan.active_sessions.push(name);
            }
        }
        scan.active_sessions.sort();
        scan.active_sessions.dedup();
        Ok(scan)
    }

    /// Fallback: configured process is running (regardless of audio).
    fn poll_running_processes(&mut self) -> anyhow::Result<Option<ConferenceHit>> {
        for entry in running_process_names()? {
            if self.matches(&entry) {
                return Ok(Some(ConferenceHit {
                    process: entry,
                    mode: DetectionMode::ProcessFallback,
                }));
            }
        }
        Ok(None)
    }
}

impl ConferenceWatcher for ConferencingDetector {
    fn poll(&mut self) -> Option<ConferenceHit> {
        let now_unix = unix_now();
        let scan = match self.poll_audio_sessions() {
            Ok(scan) => scan,
            Err(e) => {
                // Preferred mode unavailable for this poll: fall back and
                // make the degraded mode visible in the log.
                let fallback = self.poll_running_processes().unwrap_or(None);
                let mode = fallback.as_ref().map(|h| h.mode);
                if self.last_mode != mode {
                    self.log.warn(&format!(
                        "audio-session detection unavailable ({e:#}); \
                         using process-running fallback (may over-trigger)"
                    ));
                }
                self.last_mode = mode;
                if let SilenceOutcome::WarnDue { silent_for_s } = self.silence.note_miss(now_unix) {
                    self.log.warn(&format!(
                        "no conference detected for {silent_for_s}s: audio-session \
                         enumeration unavailable (last error: {e:#}); process-running \
                         fallback in use, no configured process running"
                    ));
                }
                return fallback;
            }
        };
        // Session enumeration worked this poll; remember healthy mode.
        self.last_mode = Some(DetectionMode::AudioSession);
        if let Some(hit) = scan.hit {
            self.silence.note_hit();
            return Some(hit);
        }
        self.log_mismatch(&scan.active_sessions);
        if let SilenceOutcome::WarnDue { silent_for_s } = self.silence.note_miss(now_unix) {
            self.log.warn(&format!(
                "no conference detected for {silent_for_s}s: {}",
                scan.no_hit_evidence()
            ));
        }
        None
    }
}

/// Query the image name (basename) of a process id via
/// `OpenProcess` + `QueryFullProcessImageNameW`. `None` if the process
/// exited meanwhile or access is denied.
pub fn process_image_name(pid: u32) -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return None;
    }
    // SAFETY: plain Win32 handle use, handle closed on all paths.
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return None;
        };
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(HANDLE(handle.0));
        if result.is_err() || size == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..size as usize]);
        let basename = full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string();
        Some(basename)
    }
}

/// All active audio sessions across render devices as (pid, image name).
/// Debugging helper backing `examples/detect_probe.rs`.
pub fn active_session_processes() -> anyhow::Result<Vec<(u32, String)>> {
    let enumerator = DeviceEnumerator::new()?;
    let collection = enumerator.get_device_collection(&Direction::Render)?;
    let mut out = Vec::new();
    for device in &collection {
        let Ok(device) = device else { continue };
        let Ok(manager) = device.get_iaudiosessionmanager() else {
            continue;
        };
        let Ok(sessions) = manager.get_audiosessionenumerator() else {
            continue;
        };
        let Ok(count) = sessions.get_count() else {
            continue;
        };
        for i in 0..count.min(MAX_SESSIONS_PER_DEVICE) {
            let Ok(control) = sessions.get_session(i) else {
                continue;
            };
            let Ok(state) = control.get_state() else {
                continue;
            };
            if state != SessionState::Active {
                continue;
            }
            let Ok(pid) = control.get_process_id() else {
                continue;
            };
            let name = process_image_name(pid).unwrap_or_else(|| "<unknown>".to_string());
            out.push((pid, name));
        }
    }
    Ok(out)
}

/// Snapshot of running process image basenames (Toolhelp32).
pub fn running_process_names() -> anyhow::Result<Vec<String>> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    // SAFETY: snapshot handle is closed on all paths; entry struct is
    // initialized via default() then dwSize is set as required.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let mut names = Vec::new();
        let mut entry = PROCESSENTRY32W {
            dwSize: u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(u32::MAX),
            ..Default::default()
        };
        if Process32FirstW(HANDLE(snapshot.0), &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(entry.szExeFile.len());
                names.push(String::from_utf16_lossy(&entry.szExeFile[..len]));
                if Process32NextW(HANDLE(snapshot.0), &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(HANDLE(snapshot.0));
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detector_normalizes_and_matches_config_list() {
        let d = ConferencingDetector::new(
            &[
                "Teams.exe".to_string(),
                "teams".to_string(),
                "Zoom.exe".to_string(),
            ],
            Log::stderr_only(),
        );
        // Normalized duplicates collapse, keep sorted order.
        assert_eq!(
            d.wanted,
            vec!["teams.exe".to_string(), "zoom.exe".to_string()]
        );
        assert!(d.matches("Teams.exe"));
        assert!(!d.matches(r"C:\bin\ms-teams.exe"));
        assert!(!d.matches("Skype.exe"));
        assert_eq!(d.last_mode, None, "no poll yet");
    }

    #[test]
    fn empty_process_list_never_matches() {
        let d = ConferencingDetector::new(&[], Log::stderr_only());
        assert_eq!(d.wanted.len(), 0);
        assert!(!d.matches("Teams.exe"));
    }

    #[test]
    fn running_process_names_works_on_this_machine() {
        // Smoke test: the snapshot must list at least our own process.
        let names = running_process_names().expect("toolhelp snapshot");
        assert!(!names.is_empty());
    }

    #[test]
    fn no_hit_evidence_names_the_reason() {
        let all_failed = SessionScan {
            hit: None,
            active_sessions: vec![],
            devices_checked: 3,
            devices_failed: 3,
        };
        assert_eq!(
            all_failed.no_hit_evidence(),
            "session enumeration failed on all 3 render device(s)"
        );
        let empty = SessionScan {
            hit: None,
            active_sessions: vec![],
            devices_checked: 2,
            devices_failed: 0,
        };
        assert_eq!(
            empty.no_hit_evidence(),
            "no active audio sessions on 2 render device(s)"
        );
        let mismatch = SessionScan {
            hit: None,
            active_sessions: vec!["chrome.exe".to_string(), "spotify.exe".to_string()],
            devices_checked: 1,
            devices_failed: 0,
        };
        assert_eq!(
            mismatch.no_hit_evidence(),
            "active audio sessions (none match audio.process_list): chrome.exe, spotify.exe"
        );
        let partial = SessionScan {
            hit: None,
            active_sessions: vec!["chrome.exe".to_string()],
            devices_checked: 2,
            devices_failed: 1,
        };
        assert_eq!(
            partial.no_hit_evidence(),
            "active audio sessions (none match audio.process_list): chrome.exe, \
             1 device(s) unreadable (enumeration failed)",
            "a partially-blind scan must say so"
        );
    }

    #[test]
    fn mismatch_logs_once_per_set_change() {
        let dir = std::env::temp_dir().join(format!("watcher-audio-mm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = Log::open(&dir.join("audio.log"));
        let mut d = ConferencingDetector::new(&["Teams.exe".to_string()], log.clone());
        let set_a = vec!["chrome.exe".to_string(), "spotify.exe".to_string()];
        let set_b = vec!["chrome.exe".to_string()];
        d.log_mismatch(&set_a);
        d.log_mismatch(&set_a);
        d.log_mismatch(&[]);
        d.log_mismatch(&set_b);
        drop(log);
        drop(d);
        let content = std::fs::read_to_string(dir.join("audio.log")).expect("read log");
        let lines: Vec<&str> = content
            .lines()
            .filter(|l| l.contains("active sessions now"))
            .collect();
        assert_eq!(
            lines.len(),
            2,
            "same set logs once, empty set logs nothing, changed set logs again: {content}"
        );
        assert!(lines[0].contains("chrome.exe, spotify.exe"));
        assert!(lines[1].contains("chrome.exe") && !lines[1].contains("spotify.exe"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
