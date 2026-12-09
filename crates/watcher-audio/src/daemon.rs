//! The watcher-audio run loop (`daemon`): owns the trigger state machine,
//! the two trigger channels (hotkey + control file), the conferencing
//! detector, the capture worker and the retention sweeper.
//!
//! Blocking loop with a ~500 ms tick; every subsystem failure is logged and
//! absorbed - the daemon must survive flaky devices, broken hotkeys and
//! missing audio hardware (issue #6 robustness contract).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use activity_core::{Config, Db, EventEnvelope};

use crate::control::{poll_control_file, ControlAction, ControlFileOutcome};
use crate::detect::ConferenceWatcher;
use crate::logging::Log;
use crate::machine::{ActiveRecording, Source, StopReason, Transition, Trigger, TriggerMachine};
use crate::recording::{CaptureCommand, FinishedRecording, RecordMode, StartSpec, WorkerMessage};
use crate::retention::{sweep, RetentionBudget};

/// Grace period between the conferencing session ending and the auto
/// recording stopping (seconds), default per issue #6.
pub const DEFAULT_GRACE_STOP_S: u64 = 10;
/// Test-only environment override for the grace period. Production reads
/// `audio.grace_stop_s` from the config file exclusively (issue #7 moved
/// the field into core's `AudioConfig`).
pub const ENV_GRACE_STOP_S: &str = "ACTIVITY_AUDIO_GRACE_STOP_S";
/// Environment override for the data dir (matches the CLI's `ACTIVITY_DB`
/// convention of resolving data under the working directory otherwise).
pub const ENV_DATA_DIR: &str = "ACTIVITY_DATA_DIR";
/// Main loop tick.
const TICK_MS: u64 = 500;
/// Conferencing detector cadence (issue #6: 2 s).
const DETECT_INTERVAL: Duration = Duration::from_secs(2);
/// Retention sweep cadence (issue #6: hourly).
const RETENTION_INTERVAL: Duration = Duration::from_secs(3600);
/// Backoff after a failed capture start so a broken device does not cause a
/// hot start/fail loop while a conference is detected.
const CAPTURE_RETRY_BACKOFF: Duration = Duration::from_secs(30);
/// Max wait for capture finalization on shutdown.
const SHUTDOWN_FINALIZE_TIMEOUT: Duration = Duration::from_secs(5);

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Resolve the daemon data dir: `ACTIVITY_DATA_DIR` overrides (tests and
/// probes), otherwise core's `Config.data_dir` (ADR rev 5 layout root).
pub fn resolve_data_dir(cfg: &Config) -> PathBuf {
    std::env::var_os(ENV_DATA_DIR)
        .map(PathBuf::from)
        .unwrap_or_else(|| cfg.data_dir.clone())
}

/// Effective grace period in seconds: `audio.grace_stop_s` from the core
/// config (default [`DEFAULT_GRACE_STOP_S`]). In test builds only, the
/// `ACTIVITY_AUDIO_GRACE_STOP_S` environment variable overrides the config.
pub fn grace_stop_s(cfg: &Config) -> u64 {
    #[cfg(test)]
    if let Some(v) = std::env::var(ENV_GRACE_STOP_S)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v <= 3600)
    {
        return v;
    }
    cfg.audio.grace_stop_s
}

/// Run the meeting-audio watcher until `shutdown` is set. **Blocking**;
/// call from a dedicated thread in the daemon process:
///
/// ```no_run
/// # use activity_core::{Config, Db};
/// # use std::sync::atomic::AtomicBool;
/// # fn demo(cfg: Config, db: Db, shutdown: AtomicBool) -> anyhow::Result<()> {
/// let shutdown_flag = std::sync::Arc::new(shutdown);
/// watcher_audio::run(&cfg, &db, &shutdown_flag)?;
/// # Ok(())
/// # }
/// ```
///
/// Responsibilities per issue #6 and #76: manual trigger (hotkey +
/// `record.json` control file), conferencing auto-trigger (active audio
/// session, stop after a grace period), meeting video (one MP4 per
/// recording via the watcher-video sink; audio-only WAV fallback when the
/// video leg fails), rolling retention (hourly), and event rows in the
/// `media` + `meeting-video`/`meeting-audio` buckets. Subsystem errors are
/// logged and absorbed; this function returns only when `shutdown` is set.
pub fn run(cfg: &Config, db: &Db, shutdown: &AtomicBool) -> anyhow::Result<()> {
    let data_dir = resolve_data_dir(cfg);
    let media_root = data_dir.join("media").join("audio");
    let video_root = data_dir.join("media").join("video");
    let control_path = data_dir.join("record.json");
    let log = Log::open(&data_dir.join("logs").join("audio.log"));

    log.info(&format!(
        "starting; data_dir={} device={}",
        data_dir.display(),
        cfg.sync.device_name
    ));
    for root in [&media_root, &video_root] {
        if let Err(e) = std::fs::create_dir_all(root) {
            log.warn(&format!("cannot create media root {}: {e}", root.display()));
        }
    }

    // WASAPI needs COM on this thread (detector polls from the run loop).
    // Without it, session enumeration fails and detection silently degrades
    // to the process-running fallback.
    #[cfg(windows)]
    {
        if !wasapi::initialize_mta().is_ok() {
            log.warn("COM (MTA) initialization failed on the run loop thread");
        }
    }

    let grace_s = grace_stop_s(cfg);
    log.info(&format!(
        "auto-trigger grace period: {grace_s}s (audio.grace_stop_s)"
    ));
    log.info(&format!(
        "control file channel: {} ({{\"action\":\"start\"|\"stop\",\"trigger\":\"cli\"}})",
        control_path.display()
    ));

    // Capture worker.
    let (cmd_tx, cmd_rx) = mpsc::channel::<CaptureCommand>();
    let (done_tx, done_rx) = mpsc::channel::<WorkerMessage>();
    let worker = spawn_capture_worker(cmd_rx, done_tx, &data_dir, log.clone());
    let capture_available = worker.is_some();
    if !capture_available {
        log.warn("recording is only implemented on Windows; manual and auto triggers are ignored");
    }

    // Hotkey channel (thread exits when hotkey_shutdown flips to true).
    let (hotkey_tx, hotkey_rx) = mpsc::channel::<()>();
    let hotkey_shutdown = Arc::new(AtomicBool::new(false));
    let hotkey_thread =
        spawn_hotkey_listener(&cfg.audio.hotkey, hotkey_tx, hotkey_shutdown.clone(), &log);

    // Conferencing detector.
    let mut detector: Box<dyn ConferenceWatcher> = make_detector(&cfg.audio.process_list, &log);

    let mut machine = TriggerMachine::new();
    // Output mode the capture worker confirmed for the current session
    // (#76): the meeting start/stop events of the session go to that
    // mode's bucket. `None` = the worker has not confirmed a session (no
    // events are emitted for unconfirmed sessions).
    let mut active_mode: Option<RecordMode> = None;
    let mut last_detect = Instant::now() - DETECT_INTERVAL; // poll immediately
    let mut last_retention = Instant::now() - RETENTION_INTERVAL; // sweep immediately
    let mut auto_suppressed_until: Option<Instant> = None;

    loop {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }

        // 1. Hotkey toggles.
        while let Ok(()) = hotkey_rx.try_recv() {
            if machine.is_recording() {
                handle_manual_stop(
                    &mut machine,
                    active_mode,
                    &cmd_tx,
                    db,
                    &cfg.sync.device_name,
                    &log,
                );
            } else {
                handle_manual_request(
                    &mut machine,
                    Source::Hotkey,
                    capture_available,
                    &cmd_tx,
                    &media_root,
                    &video_root,
                    cfg.video.fps,
                    &log,
                );
            }
        }

        // 2. Control file (CLI channel), every tick.
        match poll_control_file(&control_path, true) {
            ControlFileOutcome::Command(cmd) => match cmd.action {
                ControlAction::Start => handle_manual_request(
                    &mut machine,
                    Source::Cli,
                    capture_available,
                    &cmd_tx,
                    &media_root,
                    &video_root,
                    cfg.video.fps,
                    &log,
                ),
                ControlAction::Stop => {
                    handle_manual_stop(
                        &mut machine,
                        active_mode,
                        &cmd_tx,
                        db,
                        &cfg.sync.device_name,
                        &log,
                    );
                }
            },
            ControlFileOutcome::Invalid(note) => {
                log.warn(&format!("invalid record.json ({note}); file moved aside"));
            }
            ControlFileOutcome::Absent => {}
        }

        // 3. Conferencing detection every 2 s.
        if last_detect.elapsed() >= DETECT_INTERVAL {
            last_detect = Instant::now();
            match detector.poll() {
                Some(hit) => handle_conference_active(
                    &mut machine,
                    &hit.process,
                    hit.mode.label(),
                    capture_available,
                    &cmd_tx,
                    &media_root,
                    &video_root,
                    cfg.video.fps,
                    auto_suppressed_until,
                    &log,
                ),
                None => {
                    // No conference seen: the grace window of an ongoing
                    // auto recording keeps ticking (nothing to do here;
                    // auto_seen is only refreshed on positive polls).
                }
            }
        }

        // 4. Grace expiry for auto recordings.
        if machine.auto_grace_expired(now_unix(), grace_s) {
            if let Some(Transition::Stopped { recording, .. }) =
                machine.stop(StopReason::AutoSessionLost, now_unix())
            {
                log.info(&format!(
                    "auto recording stopped after {grace_s}s grace: {}",
                    recording.trigger.label()
                ));
                let _ = cmd_tx.send(CaptureCommand::Stop);
                if let Some(mode) = active_mode {
                    insert_event_logged(
                        db,
                        &crate::events::meeting_event(
                            mode,
                            &now_rfc3339(),
                            "stop",
                            &recording.trigger.label(),
                            "auto",
                            recording.process.as_deref(),
                            recording.detect_mode,
                            now_unix().saturating_sub(recording.started_at_unix) as f64,
                        ),
                        &cfg.sync.device_name,
                        &log,
                    );
                }
            }
        }

        // 5. Worker reports: session starts (event bucket per confirmed
        // output mode) and finished recordings (media index rows).
        while let Ok(msg) = done_rx.try_recv() {
            match msg {
                WorkerMessage::Started { spec, mode } => {
                    handle_session_started(&spec, mode, db, &cfg.sync.device_name, &log);
                    active_mode = Some(mode);
                }
                WorkerMessage::Finished(finished) => {
                    let failed_auto = handle_finished_recording(
                        &mut machine,
                        finished,
                        active_mode,
                        db,
                        &cfg.sync.device_name,
                        &log,
                    );
                    active_mode = None;
                    if failed_auto {
                        auto_suppressed_until = Some(Instant::now() + CAPTURE_RETRY_BACKOFF);
                    }
                }
            }
        }

        // 6. Retention sweep every hour (audio tree, then the video tree
        // of the v0.3.0 recorder - #77; empty until #76 ships).
        if last_retention.elapsed() >= RETENTION_INTERVAL {
            last_retention = Instant::now();
            run_retention_sweep(
                &data_dir,
                &media_root,
                &RetentionBudget {
                    max_age_days: cfg.audio.max_age_days,
                    max_total_mb: cfg.audio.max_total_mb,
                },
                "audio",
                db,
                &log,
            );
            run_retention_sweep(
                &data_dir,
                &video_root,
                &RetentionBudget {
                    max_age_days: cfg.video.max_age_days,
                    max_total_mb: cfg.video.max_total_mb,
                },
                "video",
                db,
                &log,
            );
        }

        std::thread::sleep(Duration::from_millis(TICK_MS));
    }

    // ---- shutdown: stop any recording, flush its files, stop threads ----
    if machine.is_recording() {
        if let Some(Transition::Stopped { recording, .. }) =
            machine.stop(StopReason::Shutdown, now_unix())
        {
            let source = if matches!(recording.trigger, Trigger::Auto(_)) {
                "auto".to_string()
            } else {
                recording.source.label().to_string()
            };
            let _ = cmd_tx.send(CaptureCommand::Stop);
            if let Some(mode) = active_mode {
                insert_event_logged(
                    db,
                    &crate::events::meeting_event(
                        mode,
                        &now_rfc3339(),
                        "stop",
                        &recording.trigger.label(),
                        &source,
                        recording.process.as_deref(),
                        recording.detect_mode,
                        now_unix().saturating_sub(recording.started_at_unix) as f64,
                    ),
                    &cfg.sync.device_name,
                    &log,
                );
            }
        }
    }
    drop(cmd_tx); // worker finalizes any in-flight recording and exits
    hotkey_shutdown.store(true, Ordering::Relaxed);

    let deadline = Instant::now() + SHUTDOWN_FINALIZE_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            log.warn("capture worker did not report back in time during shutdown");
            break;
        }
        match done_rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
            Ok(WorkerMessage::Started { spec, mode }) => {
                handle_session_started(&spec, mode, db, &cfg.sync.device_name, &log);
            }
            Ok(WorkerMessage::Finished(finished)) => {
                insert_media_rows(&finished, db, &cfg.sync.device_name, &log)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if let Some(handle) = worker {
        let _ = handle.join();
    }
    if let Some(handle) = hotkey_thread {
        let _ = handle.join();
    }
    log.info("watcher-audio stopped");
    Ok(())
}

/// Handle a manual start request (hotkey toggle when idle / control-file
/// start). The session's mode (video vs WAV fallback) is confirmed later
/// by the worker's `Started` report, which is when the start event is
/// written.
#[allow(clippy::too_many_arguments)]
fn handle_manual_request(
    machine: &mut TriggerMachine,
    source: Source,
    capture_available: bool,
    cmd_tx: &mpsc::Sender<CaptureCommand>,
    media_root: &Path,
    video_root: &Path,
    video_fps: u32,
    log: &Log,
) {
    if !capture_available {
        log.warn("start request ignored: capture unavailable on this platform");
        return;
    }
    let Some(Transition::Started(rec)) = machine.start_manual(source, now_unix()) else {
        log.info(&format!(
            "start request ignored: already recording ({})",
            machine
                .active()
                .map(|a| a.trigger.label())
                .unwrap_or_default()
        ));
        return;
    };
    log.info("manual recording requested (screen+mic video, best-effort loopback)");
    send_start(cmd_tx, &rec, media_root, video_root, video_fps, log);
}

/// Handle an explicit manual stop (hotkey toggle while recording / control
/// file stop). Manual stop wins over auto recordings. The stop event goes
/// to the session's confirmed bucket; sessions the worker never confirmed
/// have no start event and get no stop event either.
fn handle_manual_stop(
    machine: &mut TriggerMachine,
    mode: Option<RecordMode>,
    cmd_tx: &mpsc::Sender<CaptureCommand>,
    db: &Db,
    device: &str,
    log: &Log,
) {
    let Some(Transition::Stopped { recording, .. }) = machine.stop(StopReason::Manual, now_unix())
    else {
        log.info("stop request ignored: not recording");
        return;
    };
    let _ = cmd_tx.send(CaptureCommand::Stop);
    let source = if matches!(recording.trigger, Trigger::Auto(_)) {
        "auto".to_string()
    } else {
        recording.source.label().to_string()
    };
    log.info(&format!("manual stop: {}", recording.trigger.label()));
    if let Some(mode) = mode {
        insert_event_logged(
            db,
            &crate::events::meeting_event(
                mode,
                &now_rfc3339(),
                "stop",
                &recording.trigger.label(),
                &source,
                recording.process.as_deref(),
                recording.detect_mode,
                now_unix().saturating_sub(recording.started_at_unix) as f64,
            ),
            device,
            log,
        );
    }
}

/// The capture worker confirmed a session opened: log the confirmed output
/// mode (fallback is loud) and write the start event into the mode's
/// bucket (#76).
fn handle_session_started(spec: &StartSpec, mode: RecordMode, db: &Db, device: &str, log: &Log) {
    match mode {
        RecordMode::Video => log.info(&format!(
            "recording confirmed: {} (video MP4)",
            spec.trigger_label
        )),
        RecordMode::AudioFallback => log.error(&format!(
            "VIDEO FALLBACK: {} records audio-only WAV (screen capture or video encoder unavailable)",
            spec.trigger_label
        )),
    }
    insert_event_logged(
        db,
        &crate::events::meeting_event(
            mode,
            &spec.started_rfc3339,
            "start",
            &spec.trigger_label,
            spec.source,
            spec.process.as_deref(),
            spec.detect_mode,
            0.0,
        ),
        device,
        log,
    );
}

/// Handle a positive detector poll.
#[allow(clippy::too_many_arguments)]
fn handle_conference_active(
    machine: &mut TriggerMachine,
    process: &str,
    detect_mode: &'static str,
    capture_available: bool,
    cmd_tx: &mpsc::Sender<CaptureCommand>,
    media_root: &Path,
    video_root: &Path,
    video_fps: u32,
    auto_suppressed_until: Option<Instant>,
    log: &Log,
) {
    match machine.active() {
        Some(rec) if matches!(rec.trigger, Trigger::Auto(_)) => {
            // Ongoing auto recording: refresh the grace window.
            machine.auto_seen(now_unix());
        }
        Some(_rec) => {
            // Manual recording in progress: no double start, nothing to do.
        }
        None => {
            if !capture_available {
                return;
            }
            if auto_suppressed_until.is_some_and(|until| Instant::now() < until) {
                log.warn("auto start suppressed briefly: last capture attempt failed");
                return;
            }
            let Some(Transition::Started(rec)) =
                machine.start_auto(process.to_string(), detect_mode, now_unix())
            else {
                return;
            };
            log.info(&format!(
                "auto recording requested: {} (detect: {detect_mode})",
                rec.trigger.label()
            ));
            send_start(cmd_tx, &rec, media_root, video_root, video_fps, log);
        }
    }
}

/// Build the worker StartSpec and hand it to the capture worker.
fn send_start(
    cmd_tx: &mpsc::Sender<CaptureCommand>,
    rec: &ActiveRecording,
    media_root: &Path,
    video_root: &Path,
    video_fps: u32,
    log: &Log,
) {
    let spec = build_start_spec(rec, media_root, video_root, chrono::Local::now(), video_fps);
    if let Err(e) = cmd_tx.send(CaptureCommand::Start(spec)) {
        log.error(&format!("capture worker unreachable: {e}"));
    }
}

/// Build the spec for a starting recording: the WAV fallback base lives
/// under `media/audio`, the MP4 base under `media/video` (#76). Loopback
/// capture is best-effort for every trigger (a failed loopback never
/// fails the session - ADR rev 4, #76).
fn build_start_spec(
    rec: &ActiveRecording,
    media_root: &Path,
    video_root: &Path,
    now_local: chrono::DateTime<chrono::Local>,
    video_fps: u32,
) -> StartSpec {
    StartSpec {
        trigger_label: rec.trigger.label(),
        process: rec.process.clone(),
        source: if matches!(rec.trigger, Trigger::Auto(_)) {
            "auto"
        } else {
            rec.source.label()
        },
        detect_mode: rec.detect_mode,
        base_path: crate::naming::base_path(media_root, &now_local, &rec.trigger),
        video_base_path: crate::naming::base_path(video_root, &now_local, &rec.trigger),
        video_fps,
        with_loopback: true,
        started_rfc3339: now_local.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    }
}

/// A recording finished: insert `media` index rows (one per file, kind per
/// file type - #76). If the worker reported an outright failure while the
/// machine still thinks we are recording, stop the machine (capture
/// failure must not kill the daemon); the stop event only goes out when
/// the worker had confirmed the session. Returns true if an
/// auto-triggered capture failed (caller applies a retry backoff).
fn handle_finished_recording(
    machine: &mut TriggerMachine,
    finished: FinishedRecording,
    mode: Option<RecordMode>,
    db: &Db,
    device: &str,
    log: &Log,
) -> bool {
    let FinishedRecording {
        spec,
        duration_s,
        files,
        error,
    } = finished;

    if let Some(err) = &error {
        log.error(&format!("capture failed ({}): {err}", spec.trigger_label));
        let was_auto = spec.source == "auto";
        if machine.is_recording() {
            let _ = machine.stop(StopReason::CaptureFailed, now_unix());
            if let Some(mode) = mode {
                insert_event_logged(
                    db,
                    &crate::events::meeting_event(
                        mode,
                        &now_rfc3339(),
                        "stop",
                        &spec.trigger_label,
                        spec.source,
                        spec.process.as_deref(),
                        spec.detect_mode,
                        duration_s,
                    ),
                    device,
                    log,
                );
            }
        }
        return was_auto;
    }

    insert_media_rows_impl(&spec, duration_s, &files, db, device, log);
    false
}

fn insert_media_rows(finished: &FinishedRecording, db: &Db, device: &str, log: &Log) {
    if finished.error.is_some() {
        return;
    }
    insert_media_rows_impl(
        &finished.spec,
        finished.duration_s,
        &finished.files,
        db,
        device,
        log,
    );
}

fn insert_media_rows_impl(
    spec: &StartSpec,
    duration_s: f64,
    files: &[crate::recording::FinalizedFile],
    db: &Db,
    device: &str,
    log: &Log,
) {
    for file in files {
        log.info(&format!(
            "recording finalized: {} ({} bytes, sha16 {})",
            file.rel_path, file.bytes, file.sha16
        ));
        insert_event_logged(
            db,
            &crate::events::media_event(
                file.stream.media_kind(),
                &spec.started_rfc3339,
                duration_s,
                &file.rel_path,
                file.bytes,
                &file.sha16,
            ),
            device,
            log,
        );
    }
    if files.is_empty() {
        log.warn(&format!(
            "recording finished with no files ({})",
            spec.trigger_label
        ));
    }
}

/// One hourly retention sweep over `media_root` (the audio or the video
/// tree): delete oldest-first within the configured budget, sparing files
/// whose `media` index row is not synced yet (ADR rev 5). `kind` selects
/// which `media` rows count as unsynced protection and labels the log.
fn run_retention_sweep(
    data_dir: &Path,
    media_root: &Path,
    budget: &RetentionBudget,
    kind: &str,
    db: &Db,
    log: &Log,
) {
    let protected = unsynced_media_paths(db, kind, log);
    let outcome = sweep(data_dir, media_root, budget, &protected);
    for path in &outcome.deleted {
        log.info(&format!("retention deleted: {}", path.display()));
    }
    for path in &outcome.removed_part_files {
        log.info(&format!(
            "retention removed stale part file: {}",
            path.display()
        ));
    }
    for err in &outcome.errors {
        log.warn(&format!("retention delete failed: {err}"));
    }
    if outcome.protected_unsynced > 0 {
        log.info(&format!(
            "retention spared {} not-yet-synced {kind} file(s)",
            outcome.protected_unsynced
        ));
    }
    if !outcome.deleted.is_empty() || !outcome.removed_part_files.is_empty() {
        log.info(&format!(
            "retention sweep done ({kind}): {} file(s) deleted, {} part file(s) removed",
            outcome.deleted.len(),
            outcome.removed_part_files.len()
        ));
    }
}

/// Relative paths (forward slashes) of `kind` media files whose `media`
/// index row is not synced to the hub yet. These are never pruned (ADR
/// rev 5).
fn unsynced_media_paths(db: &Db, kind: &str, log: &Log) -> HashSet<String> {
    const LIMIT: u32 = 100_000;
    let mut out = HashSet::new();
    let rows = match db.fetch_unsynced_events(LIMIT) {
        Ok(rows) => rows,
        Err(e) => {
            log.warn(&format!(
                "cannot read unsynced events ({e}); retention disabled this sweep"
            ));
            return out;
        }
    };
    if rows.len() as u32 >= LIMIT {
        log.warn("unsynced set truncated at limit; some files may be spared longer than needed");
    }
    for row in rows {
        if row.bucket != activity_core::BUCKET_MEDIA {
            continue;
        }
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&row.data) else {
            continue;
        };
        if data["kind"] == kind {
            if let Some(path) = data["path"].as_str() {
                out.insert(path.to_string());
            }
        }
    }
    out
}

fn insert_event_logged(db: &Db, event: &EventEnvelope, device: &str, log: &Log) {
    if let Err(e) = db.insert_event(event, device) {
        log.error(&format!(
            "DB insert failed for bucket {}: {e}",
            event.bucket
        ));
    }
}

// ---------------------------------------------------------------------------
// Platform seams (Windows real implementations, no-op elsewhere)
// ---------------------------------------------------------------------------

/// Spawn the capture worker. `None` on non-Windows (no capture support).
#[cfg(windows)]
fn spawn_capture_worker(
    cmd_rx: mpsc::Receiver<CaptureCommand>,
    done_tx: mpsc::Sender<WorkerMessage>,
    data_dir: &Path,
    log: Log,
) -> Option<std::thread::JoinHandle<()>> {
    Some(crate::win_capture::spawn_worker(
        cmd_rx, done_tx, data_dir, log,
    ))
}

#[cfg(not(windows))]
fn spawn_capture_worker(
    _cmd_rx: mpsc::Receiver<CaptureCommand>,
    _done_tx: mpsc::Sender<WorkerMessage>,
    _data_dir: &Path,
    _log: Log,
) -> Option<std::thread::JoinHandle<()>> {
    None
}

/// Spawn the hotkey listener thread. `None` if unavailable/disabled.
#[cfg(windows)]
fn spawn_hotkey_listener(
    hotkey_cfg: &str,
    tx: mpsc::Sender<()>,
    shutdown: Arc<AtomicBool>,
    log: &Log,
) -> Option<std::thread::JoinHandle<()>> {
    match crate::hotkey::HotKeySpec::parse(hotkey_cfg) {
        Ok(spec) => Some(crate::win_hotkey::spawn_hotkey(
            spec,
            tx,
            shutdown,
            log.clone(),
        )),
        Err(e) => {
            log.warn(&format!(
                "hotkey config '{hotkey_cfg}' invalid ({e}); hotkey disabled, control file still works"
            ));
            None
        }
    }
}

#[cfg(not(windows))]
fn spawn_hotkey_listener(
    _hotkey_cfg: &str,
    _tx: mpsc::Sender<()>,
    _shutdown: Arc<AtomicBool>,
    _log: &Log,
) -> Option<std::thread::JoinHandle<()>> {
    None
}

/// Build the conferencing detector for this platform.
#[cfg(windows)]
fn make_detector(process_list: &[String], log: &Log) -> Box<dyn ConferenceWatcher> {
    if process_list.is_empty() {
        log.info("auto-trigger disabled: audio.process_list is empty");
    } else {
        log.info("detection mode: audio-session (preferred), process-running fallback on errors");
    }
    log.info(&format!(
        "silence watch: WARN when nothing is detected for {}s, then every {}s",
        crate::detect::SILENCE_FIRST_WARN_S,
        crate::detect::SILENCE_REPEAT_WARN_S
    ));
    Box::new(crate::win_detector::ConferencingDetector::new(
        process_list,
        log.clone(),
    ))
}

#[cfg(not(windows))]
fn make_detector(_process_list: &[String], log: &Log) -> Box<dyn ConferenceWatcher> {
    log.warn("conferencing auto-trigger unavailable on this platform");
    Box::new(crate::detect::NullWatcher)
}

#[cfg(test)]
mod video_tests {
    use super::*;
    use crate::recording::{FinalizedFile, StreamKind};
    use chrono::TimeZone;

    fn fake_now(
        y: i32,
        mo: u32,
        d: u32,
        h: u32,
        mi: u32,
        s: u32,
    ) -> chrono::DateTime<chrono::Local> {
        chrono::Local.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
    }

    /// #76: every recording carries both base paths - WAV fallback under
    /// `media/audio`, MP4 under `media/video` - and the config fps.
    #[test]
    fn start_spec_targets_video_and_wav_trees() {
        let mut machine = TriggerMachine::new();
        let Some(Transition::Started(rec)) =
            machine.start_auto("ms-teams.exe".into(), "audio-session", 1000)
        else {
            panic!("auto start from idle must transition");
        };
        let now = fake_now(2026, 12, 5, 9, 14, 32);
        let spec = build_start_spec(
            &rec,
            Path::new("/d/media/audio"),
            Path::new("/d/media/video"),
            now,
            7,
        );
        assert_eq!(
            spec.base_path,
            PathBuf::from("/d/media/audio/2026/12/05/20261205T091432_auto_ms-teams")
        );
        assert_eq!(
            spec.video_base_path,
            PathBuf::from("/d/media/video/2026/12/05/20261205T091432_auto_ms-teams")
        );
        assert_eq!(
            crate::naming::video_file(&spec.video_base_path),
            PathBuf::from("/d/media/video/2026/12/05/20261205T091432_auto_ms-teams_video.mp4")
        );
        assert_eq!(spec.video_fps, 7, "fps comes from the [video] config");
        assert!(
            spec.with_loopback,
            "loopback is best-effort for every trigger"
        );
        assert_eq!(
            spec.started_rfc3339,
            now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        );
        // Events carry the raw trigger label; the file names sanitize it.
        assert_eq!(spec.trigger_label, "auto_ms-teams.exe");
        assert_eq!(spec.source, "auto");
    }

    /// #76: manual recordings capture screen+mic video too - the spec is
    /// built the same way, only the labels differ.
    #[test]
    fn manual_spec_targets_video_tree() {
        let mut machine = TriggerMachine::new();
        let Some(Transition::Started(rec)) = machine.start_manual(Source::Cli, 1000) else {
            panic!("manual start from idle must transition");
        };
        let spec = build_start_spec(
            &rec,
            Path::new("/d/media/audio"),
            Path::new("/d/media/video"),
            fake_now(2026, 12, 5, 10, 0, 0),
            5,
        );
        assert_eq!(spec.trigger_label, "manual");
        assert_eq!(spec.source, "cli");
        assert_eq!(
            spec.video_base_path,
            PathBuf::from("/d/media/video/2026/12/05/20261205T100000_manual")
        );
        assert_eq!(
            crate::naming::video_file(&spec.video_base_path),
            PathBuf::from("/d/media/video/2026/12/05/20261205T100000_manual_video.mp4")
        );
        assert_eq!(
            spec.base_path,
            PathBuf::from("/d/media/audio/2026/12/05/20261205T100000_manual")
        );
    }

    /// #76: the media index rows carry the kind per file - `video` for the
    /// MP4, `audio` for WAV fallback files.
    #[test]
    fn media_rows_carry_kind_per_file() {
        let db = Db::open_in_memory().expect("db");
        let mut machine = TriggerMachine::new();
        let Some(Transition::Started(rec)) = machine.start_manual(Source::Hotkey, 1000) else {
            panic!("start");
        };
        let spec = build_start_spec(
            &rec,
            Path::new("/d/media/audio"),
            Path::new("/d/media/video"),
            fake_now(2026, 12, 5, 10, 0, 0),
            5,
        );
        let files = vec![
            FinalizedFile {
                path: PathBuf::from("/d/media/video/2026/12/05/20261205T100000_manual_video.mp4"),
                rel_path: "media/video/2026/12/05/20261205T100000_manual_video.mp4".to_string(),
                bytes: 100_000,
                sha16: "aa16bb16cc16dd16".to_string(),
                stream: StreamKind::Video,
            },
            FinalizedFile {
                path: PathBuf::from("/d/media/audio/2026/12/05/20261205T100000_manual_mic.wav"),
                rel_path: "media/audio/2026/12/05/20261205T100000_manual_mic.wav".to_string(),
                bytes: 480,
                sha16: "bb16cc16dd16aa16".to_string(),
                stream: StreamKind::Mic,
            },
        ];
        insert_media_rows_impl(&spec, 12.0, &files, &db, "laptop", &Log::stderr_only());
        let rows = db.fetch_unsynced_events(10).expect("rows");
        let kinds: Vec<(String, String)> = rows
            .iter()
            .filter(|r| r.bucket == activity_core::BUCKET_MEDIA)
            .map(|r| {
                let data: serde_json::Value = serde_json::from_str(&r.data).expect("json");
                (
                    data["kind"].as_str().expect("kind").to_string(),
                    data["path"].as_str().expect("path").to_string(),
                )
            })
            .collect();
        assert!(kinds.contains(&(
            "video".to_string(),
            "media/video/2026/12/05/20261205T100000_manual_video.mp4".to_string()
        )));
        assert!(kinds.contains(&(
            "audio".to_string(),
            "media/audio/2026/12/05/20261205T100000_manual_mic.wav".to_string()
        )));
    }

    /// #76 grace stop (fake clock): the grace semantics are unchanged and
    /// the stop event of a video session lands in the `meeting-video`
    /// bucket, paired with its start.
    #[test]
    fn grace_stop_of_video_session_targets_meeting_video_bucket() {
        let mut m = TriggerMachine::new();
        assert!(m
            .start_auto("teams".into(), "audio-session", 1000)
            .is_some());
        m.auto_seen(1008);
        assert!(!m.auto_grace_expired(1017, 10), "within grace");
        assert!(m.auto_grace_expired(1018, 10), "grace honoured");
        let Some(Transition::Stopped { recording, .. }) = m.stop(StopReason::AutoSessionLost, 1018)
        else {
            panic!("grace stop must transition");
        };
        let duration_s = 1018u64.saturating_sub(recording.started_at_unix) as f64;
        let ev = crate::events::meeting_event(
            RecordMode::Video,
            "2026-12-05T10:00:18+08:00",
            "stop",
            &recording.trigger.label(),
            "auto",
            recording.process.as_deref(),
            recording.detect_mode,
            duration_s,
        );
        assert_eq!(ev.bucket, "meeting-video");
        assert_eq!(ev.data["state"], "stop");
        assert_eq!(ev.data["trigger"], "auto_teams");
        assert!((ev.duration_s - 18.0).abs() < 1e-9);
    }
}

#[cfg(test)]
mod grace_tests {
    use super::*;

    /// One sequential test: the env override is process-global, so the two
    /// concerns must not race each other across parallel test threads.
    #[test]
    fn grace_comes_from_config_env_is_test_only_override() {
        let mut cfg = Config::default();
        assert_eq!(grace_stop_s(&cfg), 10);
        cfg.audio.grace_stop_s = 42;
        assert_eq!(grace_stop_s(&cfg), 42);

        // Test builds honor the env override; production builds never see
        // this branch (the read is #[cfg(test)]-gated).
        std::env::set_var(ENV_GRACE_STOP_S, "7");
        assert_eq!(grace_stop_s(&cfg), 7);
        std::env::remove_var(ENV_GRACE_STOP_S);
        assert_eq!(grace_stop_s(&cfg), 42);
        // Out-of-range values are ignored.
        std::env::set_var(ENV_GRACE_STOP_S, "99999");
        assert_eq!(grace_stop_s(&cfg), 42);
        std::env::remove_var(ENV_GRACE_STOP_S);
    }
}

#[cfg(test)]
mod retention_tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "watcher-audio-daemon-rt-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn set_mtime(path: &Path, age_days: f64) {
        let mtime = SystemTime::now() - Duration::from_secs_f64(age_days * 86_400.0);
        let file = std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open for mtime");
        file.set_modified(mtime).expect("set mtime");
    }

    fn insert_video_row(db: &Db, rel: &str) -> i64 {
        db.insert_media_index(
            "video",
            rel,
            1000,
            "aa16bb16cc16dd16",
            "watcher-audio",
            "laptop",
        )
        .expect("insert video index row")
    }

    #[test]
    fn unsynced_media_paths_filter_by_kind() {
        let db = Db::open_in_memory().expect("db");
        db.insert_media_index(
            "audio",
            "media/audio/2026/12/04/meet.m4a",
            10,
            "aa16bb16cc16dd16",
            "watcher-audio",
            "laptop",
        )
        .expect("audio row");
        insert_video_row(&db, "media/video/2026/12/04/meet.mp4");
        db.insert_event(
            &EventEnvelope {
                bucket: "window-watcher".to_string(),
                timestamp: "2026-12-04T09:00:00+08:00".to_string(),
                duration_s: 1.0,
                data: serde_json::json!({"app": "x"}),
            },
            "laptop",
        )
        .expect("plain row");

        let log = Log::stderr_only();
        let audio = unsynced_media_paths(&db, "audio", &log);
        let video = unsynced_media_paths(&db, "video", &log);
        assert_eq!(
            audio,
            ["media/audio/2026/12/04/meet.m4a".to_string()]
                .into_iter()
                .collect()
        );
        assert_eq!(
            video,
            ["media/video/2026/12/04/meet.mp4".to_string()]
                .into_iter()
                .collect()
        );
    }

    /// #77: the video sweep mirrors the audio rule - files whose `media`
    /// row is not synced yet are never deleted, even when far outside the
    /// budget; only synced files age out (delete-on-ack stays the sole
    /// deletion path for synced files).
    #[test]
    fn video_sweep_spares_unsynced_and_deletes_expired_synced() {
        let dir = temp_dir("videosweep");
        let db = Db::open_in_memory().expect("db");
        let video_root = dir.join("media").join("video").join("2026").join("01");
        std::fs::create_dir_all(&video_root).expect("mkdir video tree");

        let unsynced = video_root.join("unsynced_meet.mp4");
        std::fs::write(&unsynced, vec![0u8; 1000]).expect("write unsynced");
        set_mtime(&unsynced, 120.0);
        insert_video_row(&db, "media/video/2026/01/unsynced_meet.mp4");

        let synced = video_root.join("synced_meet.mp4");
        std::fs::write(&synced, vec![0u8; 1000]).expect("write synced");
        set_mtime(&synced, 120.0);
        let synced_row = insert_video_row(&db, "media/video/2026/01/synced_meet.mp4");
        db.mark_synced(&[synced_row]).expect("mark synced");

        let log = Log::stderr_only();
        let budget = RetentionBudget {
            max_age_days: 60,
            max_total_mb: 10 * 1024,
        };
        run_retention_sweep(&dir, &video_root, &budget, "video", &db, &log);

        assert!(
            unsynced.exists(),
            "the budget must never delete an unsynced video"
        );
        assert!(
            !synced.exists(),
            "an expired synced video must age out of the budget"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Windows-only end-to-end test (#76): the real `run` loop (machine +
/// worker + WASAPI + GDI + Media Foundation) records a short manual
/// meeting through the control-file channel and produces one playable
/// MP4 under `media/video/` with `meeting-video` start/stop events and a
/// `media` index row (kind video) - and no WAV files. Skips vacuously on
/// machines without a mic, speakers, the primary screen or the inbox
/// H.264 encoder (headless CI).
#[cfg(all(test, windows))]
mod machine_loop_video_tests {
    use super::*;
    use crate::win_capture::ScreenIn;
    use std::time::Duration;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("watcher-audio-loop-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// Whether this machine can run the whole video pipeline right now.
    fn video_pipeline_ready() -> bool {
        // WASAPI enumeration and MFTEnumEx need COM on this thread (the
        // production run loop initializes it; the test thread must too).
        let com = wasapi::initialize_mta();
        let audio = || -> anyhow::Result<()> {
            let enumerator = wasapi::DeviceEnumerator::new()?;
            enumerator.get_default_device(&wasapi::Direction::Capture)?;
            enumerator.get_default_device(&wasapi::Direction::Render)?;
            Ok(())
        };
        let screen = crate::win_screen::PrimaryScreenSource::new()
            .capture()
            .is_ok();
        let encoder = crate::win_capture::test_probe::has_h264_encoder_mft();
        let ready = com.is_ok() && audio().is_ok() && screen && encoder;
        if !ready {
            eprintln!(
                "skipping: video pipeline not ready (com={com:?}, audio={:?}, screen={screen}, encoder={encoder})",
                audio()
            );
        }
        ready
    }

    /// Atomic control-file write, mirroring the CLI contract.
    fn write_control(data_dir: &Path, action: &str) {
        let tmp = data_dir.join("record.json.tmp");
        std::fs::write(
            &tmp,
            format!("{{\"action\":\"{action}\",\"trigger\":\"cli\"}}"),
        )
        .expect("write control tmp");
        std::fs::rename(&tmp, data_dir.join("record.json")).expect("rename control");
    }

    fn wait_until(deadline_s: u64, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(deadline_s);
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        pred()
    }

    fn collect_files(root: &Path, extension: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case(extension))
                {
                    out.push(path);
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn machine_loop_records_real_mp4_video() {
        if !video_pipeline_ready() {
            return;
        }
        let dir = temp_dir("manual");
        let db_path = dir.join("loop-test.db");

        let cfg = Config {
            data_dir: dir.clone(),
            audio: activity_core::AudioConfig {
                process_list: vec!["definitely-not-running-app.exe".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };

        // Bootstrap the schema once so the daemon's and the observer's
        // connections never race on the initial WAL/journal-mode pragma.
        drop(Db::open_db(&db_path).expect("bootstrap db"));

        let daemon_db_path = db_path.clone();
        let daemon_cfg = cfg.clone();
        let shutdown = Arc::new(AtomicBool::new(false));
        let daemon_shutdown = shutdown.clone();
        let daemon = std::thread::spawn(move || {
            let db = Db::open_db(&daemon_db_path).expect("daemon db");
            run(&daemon_cfg, &db, &daemon_shutdown).expect("run loop")
        });

        // A second connection for assertions (same file, WAL-safe);
        // opened after the daemon had its connection so the two inits do
        // not collide, with retries for extra safety.
        std::thread::sleep(Duration::from_millis(1000));
        let observer = {
            let mut db = None;
            for _ in 0..10 {
                match Db::open_db(&db_path) {
                    Ok(opened) => {
                        db = Some(opened);
                        break;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(500)),
                }
            }
            db.expect("observer db after retries")
        };

        // 1. Start a manual recording through the control-file channel.
        write_control(&dir, "start");
        let video_root = dir.join("media").join("video");
        assert!(
            wait_until(20, || !collect_files(&video_root, "part").is_empty()),
            "video session must open a .part MP4 under media/video"
        );

        // 2. Record roughly two seconds of real screen+audio.
        std::thread::sleep(Duration::from_millis(2000));

        // 3. Stop and wait for the media index row (kind video).
        write_control(&dir, "stop");
        let got_video_row = wait_until(20, || {
            observer
                .fetch_unsynced_events(1000)
                .expect("fetch rows")
                .iter()
                .any(|row| {
                    row.bucket == activity_core::BUCKET_MEDIA
                        && row.data.contains("\"kind\":\"video\"")
                })
        });
        shutdown.store(true, Ordering::Relaxed);
        daemon.join().expect("daemon thread");

        assert!(got_video_row, "a media index row of kind video must arrive");

        // 4. The MP4 exists, is playable-looking, and no WAV was written.
        let mp4s = collect_files(&video_root, "mp4");
        assert_eq!(mp4s.len(), 1, "exactly one MP4, got {:?}", mp4s);
        let name = mp4s[0]
            .file_name()
            .expect("file name")
            .to_string_lossy()
            .to_string();
        assert!(
            name.ends_with("_manual_video.mp4") && name.len() >= 25,
            "MP4 name must follow <ts>_manual_video.mp4, got {name}"
        );
        let bytes = std::fs::read(&mp4s[0]).expect("read mp4");
        assert!(bytes.len() > 32);
        assert_eq!(&bytes[4..8], b"ftyp", "MP4 file type box");
        assert!(bytes.windows(4).any(|w| w == b"moov"), "moov index");
        assert!(bytes.windows(4).any(|w| w == b"avc1"), "H.264 track");
        assert!(bytes.windows(4).any(|w| w == b"mp4a"), "AAC track");
        assert!(
            collect_files(&dir.join("media").join("audio"), "wav").is_empty(),
            "no WAV files when video succeeds"
        );

        // 5. Index row + meeting-video start/stop pairs in the DB.
        let rows = observer.fetch_unsynced_events(1000).expect("rows");
        let mut meeting_starts = 0;
        let mut meeting_stops = 0;
        let mut video_rows = 0;
        for row in &rows {
            let data: serde_json::Value = serde_json::from_str(&row.data).expect("json");
            match row.bucket.as_str() {
                activity_core::BUCKET_MEDIA => {
                    assert_eq!(data["kind"], "video");
                    assert_eq!(data["producer"], "watcher-audio");
                    assert!(data["bytes"].as_u64().expect("bytes") > 0);
                    video_rows += 1;
                }
                crate::events::BUCKET_MEETING_VIDEO => match data["state"].as_str() {
                    Some("start") => meeting_starts += 1,
                    Some("stop") => meeting_stops += 1,
                    other => panic!("unexpected meeting-video state {other:?}"),
                },
                _ => {}
            }
        }
        assert_eq!(video_rows, 1, "one media row for one MP4");
        assert_eq!(meeting_starts, 1, "one meeting-video start");
        assert_eq!(meeting_stops, 1, "one meeting-video stop");

        // Drop both connections before removing the temp dir (open SQLite
        // files are undeletable on Windows).
        drop(observer);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
