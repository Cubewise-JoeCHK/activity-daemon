//! Knowledge Secretary daily semantic bundle (KS-1, issue #128).
//!
//! `GET /api/secretary/bundle/{day}` - ONE day's semantic material for the
//! knowledge secretary skill as a single read-only JSON document:
//!
//! - `frame_analyses`: the day's `frame-analysis` events (the hub worker's
//!   per-frame activity/category/confidence reads).
//! - `window_sessions`: the day's `window-watcher` sessions, unmerged -
//!   window titles are semantic material, so nothing aggregates them away
//!   (the playback band merges per app; this bundle must not).
//! - `meetings`: the day's `meeting-audio` start/stop spans with each
//!   meeting's transcript text from `media/transcripts/<YYYYMMDDTHHMMSS>.txt`
//!   (the file name is the recording's device-local start slug, joined by
//!   the start row's own offset - never the hub's timezone), plus the
//!   day's transcript files that match no in-day start row (span lost or
//!   the start fell outside the day) - a transcript never disappears from
//!   its day's bundle.
//!
//! Day scope: the hub-local calendar day (midnight to midnight), the same
//! convention as the daily itinerary drafts - a row belongs when its own
//! UTC offset says so. Malformed rows (data that is not a JSON object) are
//! skipped, the same rule the drafts read applies.
//!
//! Every item carries the row's timing and device at the top level and the
//! stored payload verbatim under `data` - the endpoint is a pure reader
//! and never reshapes or renames stored fields. An unparseable transcript
//! file degrades to `transcript: null` plus `transcript_error`; it never
//! fails the bundle.
//!
//! Read-only contract (issue #128): the handler runs `query_event_rows_in`
//! reads and transcript file reads only - nothing in the store, the
//! buckets or the media tree is written, and no schema changes.
//!
//! Token policy: an owner-facing `/api` read, open per the `/api`
//! precedent (crate docs); the secretary skill reaches it over the
//! tailnet. Storage and file work run on `spawn_blocking`, exactly like
//! the other read endpoints.

use std::path::Path;

use activity_core::{CoreError, EventRow, BUCKET_FRAME_ANALYSIS, BUCKET_WINDOW};
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use chrono::{DateTime, Duration as ChronoDuration, FixedOffset, NaiveDate, NaiveDateTime};
use refiner_timesheet::parse_day;
use serde_json::{json, Value};

use crate::timesheet::{local_day_bounds, row_in_day};
use crate::web::{map_local, parse_instant};
use crate::{bad_request, internal_error, json_response, valid_component, AppState};

/// The client recorder's meeting span bucket (`state: "start"` /
/// `"stop"` pairs); transcripts are keyed to these spans by start slug.
/// Same bucket the playback read pairs (`timesheet` module).
const BUCKET_MEETING_AUDIO: &str = "meeting-audio";

/// Routes for the Knowledge Secretary bundle (merged into `build_router`,
/// unguarded - see the token policy note in the module docs).
pub fn secretary_router() -> Router<AppState> {
    Router::new().route("/api/secretary/bundle/{day}", get(api_secretary_bundle))
}

async fn api_secretary_bundle(
    State(state): State<AppState>,
    AxumPath(day): AxumPath<String>,
) -> Response {
    if !valid_component(&day) {
        return bad_request("day must be YYYY-MM-DD");
    }
    let day = match parse_day(&day) {
        Ok(day) => day,
        Err(e) => return bad_request(e),
    };
    let outcome = tokio::task::spawn_blocking(move || bundle_payload(&state, day)).await;
    match outcome {
        Ok(Ok(payload)) => json_response(StatusCode::OK, payload),
        Ok(Err(e)) => internal_error(e),
        Err(e) => internal_error(format!("bundle task failed: {e}")),
    }
}

/// One day's transcript file as found under `media/transcripts/`:
/// `slug` is the parsed file-name start (device-local wall clock), `text`
/// the file body - `Err` carries the read failure (reported per file,
/// never fatal).
struct TranscriptFile {
    slug: NaiveDateTime,
    filename: String,
    text: Result<String, String>,
}

/// `<YYYYMMDDTHHMMSS>.txt` -> its start instant. Non-matching names are
/// not transcripts; wrong calendar values (month 13, hour 25) fail the
/// parse and are skipped the same way.
fn parse_transcript_slug(filename: &str) -> Option<NaiveDateTime> {
    let stem = filename.strip_suffix(".txt")?;
    NaiveDateTime::parse_from_str(stem, "%Y%m%dT%H%M%S").ok()
}

/// The day's transcript files from the flat `media/transcripts/` directory
/// (the transcriber's output layout), ascending by slug. A missing
/// directory is an empty day, not an error.
fn day_transcripts(media_dir: &Path, day: NaiveDate) -> Vec<TranscriptFile> {
    let dir = media_dir.join("transcripts");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Ok(filename) = entry.file_name().into_string() else {
            continue;
        };
        let Some(slug) = parse_transcript_slug(&filename) else {
            continue;
        };
        if slug.date() != day {
            continue;
        }
        let text = std::fs::read_to_string(entry.path()).map_err(|e| e.to_string());
        found.push(TranscriptFile {
            slug,
            filename,
            text,
        });
    }
    found.sort_by_key(|file| file.slug);
    found
}

/// The stored payload of one row as a JSON object guard: malformed rows
/// (not JSON, or not an object) are skipped - a pure reader cannot fix
/// them, it reports the rest (the drafts read applies the same rule).
fn row_data_object(row: &EventRow) -> Option<Value> {
    let data: Value = serde_json::from_str(&row.data).ok()?;
    if !data.is_object() {
        return None;
    }
    Some(data)
}

/// One frame analysis: the row is an instant (`ts`, duration is 0 by
/// write contract), the stored payload echoed under `data`.
fn frame_analysis_item(row: &EventRow) -> Option<Value> {
    let data = row_data_object(row)?;
    Some(json!({ "ts": row.ts_start, "device": row.device, "data": data }))
}

/// One window session: `end` = start + the row's duration, the stored
/// `{app, title}` payload echoed under `data`.
fn window_session_item(row: &EventRow) -> Option<Value> {
    let data = row_data_object(row)?;
    let start = parse_instant(&row.ts_start).ok()?;
    let end = (start + ChronoDuration::seconds(row.duration_s as i64)).to_rfc3339();
    Some(json!({
        "start": row.ts_start,
        "end": end,
        "device": row.device,
        "data": data,
    }))
}

/// Meeting spans from the day's `meeting-audio` rows: each `state: "start"`
/// pairs with the next `state: "stop"`; a start without an in-day stop
/// (still recording, or the stop fell outside the day) collapses to a
/// zero-length span; orphan stops are ignored - exactly the playback
/// pairing rule.
fn meeting_spans(rows: &[EventRow], day: NaiveDate) -> Vec<(DateTime<FixedOffset>, Value)> {
    let mut spans = Vec::new();
    let mut open: Option<(String, String, Value)> = None;
    for row in rows {
        if !row_in_day(row, day) {
            continue;
        }
        let Ok(data) = serde_json::from_str::<Value>(&row.data) else {
            continue;
        };
        match data.get("state").and_then(Value::as_str) {
            Some("start") => open = Some((row.ts_start.clone(), row.device.clone(), data)),
            Some("stop") => {
                if let Some((start, device, start_data)) = open.take() {
                    push_span(&mut spans, &start, &row.ts_start, &device, start_data);
                }
            }
            _ => {}
        }
    }
    if let Some((start, device, start_data)) = open {
        push_span(&mut spans, &start, &start, &device, start_data);
    }
    spans
}

/// One closed span (or still-open start collapsed to zero length), keyed
/// for sorting by its parsed start instant.
fn push_span(
    spans: &mut Vec<(DateTime<FixedOffset>, Value)>,
    start: &str,
    end: &str,
    device: &str,
    start_data: Value,
) {
    let start_ts = match parse_instant(start) {
        Ok(ts) => ts,
        Err(_) => return,
    };
    spans.push((
        start_ts,
        json!({
            "start": start,
            "end": end,
            "device": device,
            "data": start_data,
        }),
    ));
}

/// The transcript fields of one meeting entry: the matched file's text and
/// name, or nulls - plus `transcript_error` when the file could not be
/// read. Always the same key set so consumers walk one shape.
fn transcript_fields(file: Option<&TranscriptFile>) -> Value {
    match file {
        None => json!({
            "transcript": Value::Null,
            "transcript_file": Value::Null,
            "transcript_error": Value::Null,
        }),
        Some(file) => match &file.text {
            Ok(text) => json!({
                "transcript": text,
                "transcript_file": file.filename,
                "transcript_error": Value::Null,
            }),
            Err(e) => json!({
                "transcript": Value::Null,
                "transcript_file": file.filename,
                "transcript_error": e,
            }),
        },
    }
}

/// Assemble the day's meetings: paired spans first (each joined to its
/// start-slug transcript), then the day's unmatched transcript files as
/// span-less entries (`end`, `device`, `data` null), ascending by start.
/// The join key is the start row's OWN wall clock (the device offset that
/// named the transcript file, `%Y%m%dT%H%M%S` of `15:00+08:00` is
/// `150000`) - never the hub's timezone, so the join is identical on a
/// UTC hub and on the +08:00 hub.
fn meeting_payloads(
    meeting_rows: &[EventRow],
    day: NaiveDate,
    transcripts: Vec<TranscriptFile>,
) -> Vec<Value> {
    let mut by_slug: Vec<(String, TranscriptFile)> = transcripts
        .into_iter()
        .map(|file| (file.slug.format("%Y%m%dT%H%M%S").to_string(), file))
        .collect();
    let mut meetings: Vec<(DateTime<FixedOffset>, Value)> = Vec::new();
    for (start_ts, mut span) in meeting_spans(meeting_rows, day) {
        let slug = start_ts.format("%Y%m%dT%H%M%S").to_string();
        let index = by_slug.iter().position(|(key, _)| *key == slug);
        let file = index.map(|i| by_slug.remove(i).1);
        let fields = transcript_fields(file.as_ref());
        span["transcript"] = fields["transcript"].clone();
        span["transcript_file"] = fields["transcript_file"].clone();
        span["transcript_error"] = fields["transcript_error"].clone();
        meetings.push((start_ts, span));
    }
    for (_, file) in by_slug {
        let fields = transcript_fields(Some(&file));
        let start = map_local(file.slug);
        meetings.push((
            start,
            json!({
                "start": start.to_rfc3339(),
                "end": Value::Null,
                "device": Value::Null,
                "data": Value::Null,
                "transcript": fields["transcript"].clone(),
                "transcript_file": fields["transcript_file"].clone(),
                "transcript_error": fields["transcript_error"].clone(),
            }),
        ));
    }
    meetings.sort_by_key(|(start, _)| *start);
    meetings.into_iter().map(|(_, value)| value).collect()
}

/// The whole bundle (issue #128 AC 1): three sections over the one day,
/// nothing else. Storage failures (lock, query) are the only `Err` side.
fn bundle_payload(state: &AppState, day: NaiveDate) -> Result<Value, CoreError> {
    let (from, to) = local_day_bounds(day)?;
    let (analysis_rows, window_rows, meeting_rows) = {
        let db = state
            .db
            .lock()
            .map_err(|_| CoreError::Config("database lock poisoned".to_string()))?;
        let analyses =
            db.query_event_rows_in(Some(BUCKET_FRAME_ANALYSIS), None, Some(&from), Some(&to))?;
        let windows = db.query_event_rows_in(Some(BUCKET_WINDOW), None, Some(&from), Some(&to))?;
        let meetings =
            db.query_event_rows_in(Some(BUCKET_MEETING_AUDIO), None, Some(&from), Some(&to))?;
        (analyses, windows, meetings)
    };
    let frame_analyses: Vec<Value> = analysis_rows
        .iter()
        .filter(|row| row_in_day(row, day))
        .filter_map(frame_analysis_item)
        .collect();
    let window_sessions: Vec<Value> = window_rows
        .iter()
        .filter(|row| row_in_day(row, day))
        .filter_map(window_session_item)
        .collect();
    let transcripts = day_transcripts(state.media_dir(), day);
    let meetings = meeting_payloads(&meeting_rows, day, transcripts);
    Ok(json!({
        "day": day.format("%Y-%m-%d").to_string(),
        "frame_analyses": frame_analyses,
        "window_sessions": window_sessions,
        "meetings": meetings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_slug_parses_exact_layout_only() {
        assert_eq!(
            parse_transcript_slug("20261113T150209.txt"),
            Some(
                NaiveDateTime::parse_from_str("20261113T150209", "%Y%m%dT%H%M%S")
                    .expect("valid slug")
            )
        );
        for bad in [
            "20261113T150209",         // not .txt
            "20261113T150209.txt.txt", // still .txt but stem too long
            "meeting.txt",             // no slug
            "2026-11-13.txt",          // wrong layout
            "20261313T150209.txt",     // month 13 fails the calendar parse
            "20261113T250000.txt",     // hour 25 fails the calendar parse
        ] {
            assert!(
                parse_transcript_slug(bad).is_none(),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn transcript_fields_shape_is_stable() {
        let file = TranscriptFile {
            slug: NaiveDateTime::parse_from_str("20261113T150209", "%Y%m%dT%H%M%S")
                .expect("valid slug"),
            filename: "20261113T150209.txt".to_string(),
            text: Ok("lines".to_string()),
        };
        let ok = transcript_fields(Some(&file));
        assert_eq!(ok["transcript"], "lines");
        assert_eq!(ok["transcript_file"], "20261113T150209.txt");
        assert_eq!(ok["transcript_error"], Value::Null);

        let broken = TranscriptFile {
            text: Err("permission denied".to_string()),
            ..file
        };
        let err = transcript_fields(Some(&broken));
        assert_eq!(err["transcript"], Value::Null);
        assert_eq!(err["transcript_file"], "20261113T150209.txt");
        assert_eq!(err["transcript_error"], "permission denied");

        let none = transcript_fields(None);
        assert_eq!(none["transcript"], Value::Null);
        assert_eq!(none["transcript_file"], Value::Null);
        assert_eq!(none["transcript_error"], Value::Null);
    }

    #[test]
    fn meeting_spans_pair_start_stop_and_collapse_open_starts() {
        let day = NaiveDate::parse_from_str("2026-11-13", "%Y-%m-%d").expect("day");
        let span_row = |hour: u32, state: &str| EventRow {
            id: hour as i64,
            bucket: BUCKET_MEETING_AUDIO.to_string(),
            ts_start: format!("2026-11-13T{hour:02}:00:00+08:00"),
            duration_s: 0.0,
            data: json!({ "state": state, "trigger": "manual" }).to_string(),
            device: "laptop".to_string(),
            synced: true,
        };
        let rows = vec![
            span_row(9, "start"),
            span_row(10, "stop"),
            span_row(11, "start"),
            span_row(12, "start"),
            span_row(13, "stop"),
        ];
        let spans = meeting_spans(&rows, day);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].1["start"], "2026-11-13T09:00:00+08:00");
        assert_eq!(spans[0].1["end"], "2026-11-13T10:00:00+08:00");
        assert_eq!(spans[0].1["data"]["trigger"], "manual");
        // the 11:00 start is replaced by the 12:00 start (same rule as
        // playback); the 12:00 start pairs with the 13:00 stop
        assert_eq!(spans[1].1["start"], "2026-11-13T12:00:00+08:00");
        assert_eq!(spans[1].1["end"], "2026-11-13T13:00:00+08:00");
    }
}
