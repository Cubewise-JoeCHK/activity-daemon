//! Integration tests for the Knowledge Secretary daily semantic bundle
//! (KS-1, issue #128): `GET /api/secretary/bundle/{day}`, following the
//! `timesheet_draft.rs` seeding pattern. Events are seeded the way the
//! devices and the hub worker deliver them (through `POST /ingest/events`);
//! transcript files are written into the temp media root the way
//! `scripts/transcribe_meetings.py` lays them out.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use activity_core::EventEnvelope;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::TimeZone;
use serde_json::{json, Value};
use server::{build_router, AppState};
use tower::ServiceExt;

/// Self-cleaning temp directory (the db and media root live in here).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("activity-server-secretary-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_state(tag: &str) -> (TempDir, AppState) {
    let dir = TempDir::new(tag);
    let state =
        AppState::open(&dir.0.join("activity.db"), dir.0.join("media")).expect("test app state");
    (dir, state)
}

async fn body_json(res: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).expect("json body")
}

async fn get_bundle(app: &axum::Router, day: &str) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/secretary/bundle/{day}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("oneshot");
    let status = res.status();
    (status, body_json(res).await)
}

/// Status only - for error responses whose body is plain text.
async fn get_bundle_status(app: &axum::Router, day: &str) -> StatusCode {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/secretary/bundle/{day}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("oneshot");
    res.status()
}

/// Seed device events through the real ingest path.
async fn seed_events(app: &axum::Router, device: &str, events: Vec<EventEnvelope>) {
    let res = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/ingest/events")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "device": device, "events": events }).to_string(),
                ))
                .expect("request"),
        )
        .await
        .expect("oneshot");
    assert_eq!(res.status(), StatusCode::OK, "ingest must accept");
}

fn window_session(ts: &str, dur_s: f64, app_name: &str, title: &str) -> EventEnvelope {
    EventEnvelope {
        bucket: "window-watcher".to_string(),
        timestamp: ts.to_string(),
        duration_s: dur_s,
        data: json!({ "app": app_name, "title": title }),
    }
}

fn frame_analysis(ts: &str, activity: &str, confidence: f64) -> EventEnvelope {
    EventEnvelope {
        bucket: "frame-analysis".to_string(),
        timestamp: ts.to_string(),
        duration_s: 0.0,
        data: json!({
            "frame_sha16": format!("sha-{ts}"),
            "frame_path": "media/screen/2026/11/06/f.jpg",
            "activity": activity,
            "project_guess": "Internal",
            "category": "Development",
            "confidence": confidence,
            "evidence": "frame shows code",
            "model": "qwen",
            "sampled": true,
        }),
    }
}

fn meeting_span(ts: &str, state: &str, trigger: &str) -> EventEnvelope {
    EventEnvelope {
        bucket: "meeting-audio".to_string(),
        timestamp: ts.to_string(),
        duration_s: 0.0,
        data: json!({ "state": state, "trigger": trigger, "source": "hotkey" }),
    }
}

/// A transcript file in the transcriber's output layout (device-local
/// start slug, one merged .txt per meeting).
fn write_transcript(media_dir: &Path, slug: &str, text: &str) {
    let dir = media_dir.join("transcripts");
    std::fs::create_dir_all(&dir).expect("transcripts dir");
    std::fs::write(dir.join(format!("{slug}.txt")), text).expect("transcript file");
}

#[tokio::test]
async fn bundle_assembles_frames_windows_and_meeting_transcript() {
    let (dir, state) = test_state("assemble");
    let app = build_router(state);
    seed_events(
        &app,
        "laptop",
        vec![
            window_session("2026-11-06T09:00:00+08:00", 60.0, "Code.exe", "main.rs"),
            window_session("2026-11-06T09:02:00+08:00", 30.0, "chrome.exe", "Docs"),
            frame_analysis("2026-11-06T10:05:00+08:00", "reviewing diffs", 0.7),
            frame_analysis("2026-11-06T10:00:00+08:00", "writing code", 0.9),
            meeting_span("2026-11-06T10:00:00+08:00", "start", "manual"),
            meeting_span("2026-11-06T10:30:00+08:00", "stop", "manual"),
        ],
    )
    .await;
    write_transcript(
        &dir.0.join("media"),
        "20261106T100000",
        "[00:00:00] [mic] hello world\n",
    );

    let (status, bundle) = get_bundle(&app, "2026-11-06").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bundle["day"], "2026-11-06");

    // frames ascending by instant, payload echoed verbatim
    let frames = bundle["frame_analyses"].as_array().expect("frames array");
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["ts"], "2026-11-06T10:00:00+08:00");
    assert_eq!(frames[0]["device"], "laptop");
    assert_eq!(frames[0]["data"]["activity"], "writing code");
    assert_eq!(frames[0]["data"]["confidence"], 0.9);
    assert_eq!(frames[1]["ts"], "2026-11-06T10:05:00+08:00");

    // sessions keep app AND title, end from the row duration
    let sessions = bundle["window_sessions"]
        .as_array()
        .expect("sessions array");
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0]["start"], "2026-11-06T09:00:00+08:00");
    assert_eq!(sessions[0]["end"], "2026-11-06T09:01:00+08:00");
    assert_eq!(sessions[0]["data"]["app"], "Code.exe");
    assert_eq!(sessions[0]["data"]["title"], "main.rs");

    // meeting span joined to its transcript by start slug
    let meetings = bundle["meetings"].as_array().expect("meetings array");
    assert_eq!(meetings.len(), 1);
    assert_eq!(meetings[0]["start"], "2026-11-06T10:00:00+08:00");
    assert_eq!(meetings[0]["end"], "2026-11-06T10:30:00+08:00");
    assert_eq!(meetings[0]["device"], "laptop");
    assert_eq!(meetings[0]["data"]["trigger"], "manual");
    assert_eq!(meetings[0]["transcript"], "[00:00:00] [mic] hello world\n");
    assert_eq!(meetings[0]["transcript_file"], "20261106T100000.txt");
    assert_eq!(meetings[0]["transcript_error"], Value::Null);
}

#[tokio::test]
async fn bundle_day_scope_excludes_neighbour_days_and_empty_day_is_empty() {
    let (_dir, state) = test_state("scope");
    let app = build_router(state);
    seed_events(
        &app,
        "laptop",
        vec![
            window_session(
                "2026-11-05T23:59:00+08:00",
                60.0,
                "Code.exe",
                "previous day",
            ),
            window_session("2026-11-06T12:00:00+08:00", 60.0, "Code.exe", "in day"),
            window_session("2026-11-07T08:00:00+08:00", 60.0, "Code.exe", "next day"),
        ],
    )
    .await;

    let (status, bundle) = get_bundle(&app, "2026-11-06").await;
    assert_eq!(status, StatusCode::OK);
    let sessions = bundle["window_sessions"]
        .as_array()
        .expect("sessions array");
    assert_eq!(sessions.len(), 1, "only the day's own session survives");
    assert_eq!(sessions[0]["data"]["title"], "in day");

    // an unseeded day is a 200 with three empty arrays (playback contract)
    let (status, empty) = get_bundle(&app, "2026-12-25").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["frame_analyses"], json!([]));
    assert_eq!(empty["window_sessions"], json!([]));
    assert_eq!(empty["meetings"], json!([]));
}

#[tokio::test]
async fn bundle_open_meeting_and_orphan_transcript_stay_in_the_day() {
    let (dir, state) = test_state("orphan");
    let app = build_router(state);
    seed_events(
        &app,
        "laptop",
        vec![
            // still recording: no stop inside the day -> zero-length span
            meeting_span("2026-11-06T15:00:00+08:00", "start", "manual"),
        ],
    )
    .await;
    // a transcript whose meeting start row is missing entirely (span lost,
    // or the start fell outside the day): the text still belongs to this day
    write_transcript(
        &dir.0.join("media"),
        "20261106T080000",
        "[00:00:00] [mic] early",
    );

    let (status, bundle) = get_bundle(&app, "2026-11-06").await;
    assert_eq!(status, StatusCode::OK);
    let meetings = bundle["meetings"].as_array().expect("meetings array");
    assert_eq!(meetings.len(), 2, "open span + orphan transcript");

    // find by content, not position: the two entries sort by instant and
    // their relative order depends on the hub's timezone (the orphan's
    // start renders in hub-local, the span's in its own device offset)
    let orphan = meetings
        .iter()
        .find(|m| m["transcript_file"] == "20261106T080000.txt")
        .expect("orphan transcript entry");
    // the orphan's start is the slug's hub-local wall clock (the test
    // machine's offset stands in for the hub's)
    let orphan_start = chrono::Local
        .from_local_datetime(
            &chrono::NaiveDateTime::parse_from_str("20261106T080000", "%Y%m%dT%H%M%S")
                .expect("slug"),
        )
        .earliest()
        .expect("local 08:00 exists")
        .to_rfc3339();
    assert_eq!(orphan["start"], orphan_start);
    assert_eq!(orphan["end"], Value::Null);
    assert_eq!(orphan["device"], Value::Null);
    assert_eq!(orphan["data"], Value::Null);
    assert_eq!(orphan["transcript"], "[00:00:00] [mic] early");

    let span = meetings
        .iter()
        .find(|m| m["transcript_file"] == Value::Null)
        .expect("meeting span entry");
    assert_eq!(span["start"], "2026-11-06T15:00:00+08:00");
    assert_eq!(span["end"], "2026-11-06T15:00:00+08:00");
    assert_eq!(span["device"], "laptop");
    assert_eq!(span["data"]["trigger"], "manual");
    assert_eq!(span["transcript"], Value::Null);
    assert_eq!(span["transcript_error"], Value::Null);
}

#[tokio::test]
async fn bundle_rejects_malformed_day() {
    let (_dir, state) = test_state("reject");
    let app = build_router(state);
    let status = get_bundle_status(&app, "2026-99-99").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let status = get_bundle_status(&app, "not-a-date").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
