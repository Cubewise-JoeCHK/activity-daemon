//! Integration tests for the Question Cards answer seam (issue #161):
//! `POST /api/questions/answer` and
//! `GET /api/questions/answer/status/{*path}` against a stub gateway
//! (a local axum server standing in for `openclaw-gateway:18789`). No live
//! gateway is needed: the stub proves the hub POSTs the documented payload
//! with the bearer token, and the status walks submitted → processing →
//! done/failed off the stubbed turn.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use server::answer::{
    extract_verbatim_answer, AnswerState, GatewayConfig, QUESTION_CARD_SESSION_PREFIX,
};
use server::{build_router, AppState};
use tower::ServiceExt;

/// Self-cleaning temp directory (the db, media root and the fixture
/// Question/ folder live in here).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("activity-server-answers-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One recorded gateway call: the headers the hub must set and the raw
/// body bytes (for the verbatim round-trip assertion).
#[derive(Clone)]
struct RecordedCall {
    authorization: Option<String>,
    session_key: Option<String>,
    uri: String,
    body: Bytes,
}

/// What the stub gateway answers after `delay`.
#[derive(Clone)]
struct StubReply {
    status: StatusCode,
    content: String,
    delay: Duration,
}

impl StubReply {
    fn folded() -> StubReply {
        StubReply {
            status: StatusCode::OK,
            content: "fold done\nQUESTION-CARD-FOLDED <path>".to_string(),
            delay: Duration::ZERO,
        }
    }

    fn folded_after(delay: Duration) -> StubReply {
        StubReply {
            delay,
            ..StubReply::folded()
        }
    }
}

/// The stub gateway: an axum server on an ephemeral loopback port recording
/// every call and answering the configured reply.
async fn spawn_stub_gateway(reply: StubReply) -> (String, Arc<Mutex<Vec<RecordedCall>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let handler_calls = calls.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(
            move |headers: HeaderMap, uri: Uri, body: Bytes| async move {
                tokio::time::sleep(reply.delay).await;
                handler_calls
                    .lock()
                    .expect("stub call lock")
                    .push(RecordedCall {
                        authorization: headers
                            .get("Authorization")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned),
                        session_key: headers
                            .get("x-openclaw-session-key")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned),
                        uri: uri.to_string(),
                        body,
                    });
                (
                    reply.status,
                    Json(json!({
                        "choices": [{ "message": { "content": reply.content } }]
                    })),
                )
                    .into_response()
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("stub bind");
    let addr = listener.local_addr().expect("stub addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("stub serve");
    });
    (format!("http://{addr}"), calls)
}

fn gateway_for(base_url: &str) -> GatewayConfig {
    GatewayConfig {
        base_url: base_url.to_string(),
        bearer_token: "test-token-161".to_string(),
    }
}

/// State with the fixture Question/ mount and (optionally) the gateway
/// pointed at the stub - mirroring the quadlet wiring
/// (`ACTIVITY_QUESTIONS_DIR` + `OPENCLAW_GATEWAY_TOKEN`).
fn test_state_with_questions(tag: &str, gateway: Option<GatewayConfig>) -> (TempDir, AppState) {
    let dir = TempDir::new(tag);
    let questions_root = dir.0.join("Question");
    std::fs::create_dir_all(&questions_root).expect("questions root");
    let state = AppState::open(&dir.0.join("activity.db"), dir.0.join("media"))
        .expect("test app state")
        .with_questions_dir(Some(questions_root))
        .with_answer_gateway(gateway);
    (dir, state)
}

/// Write one pending question file on the mount, the way the brain does.
fn write_question(root: &std::path::Path, day: &str, filename: &str, content: &str) {
    let folder = root.join(day);
    std::fs::create_dir_all(&folder).expect("day folder");
    std::fs::write(folder.join(filename), content).expect("question file");
}

async fn submit(app: &Router, body: &Value) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/questions/answer")
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("request"),
        )
        .await
        .expect("oneshot");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    let parsed = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, parsed)
}

async fn get_status(app: &Router, question_path: &str) -> (StatusCode, Value) {
    let encoded = question_path.replace(' ', "%20");
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/questions/answer/status/{encoded}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("oneshot");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    let parsed = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, parsed)
}

/// Poll until the status endpoint reports `want` (or the budget runs out).
async fn poll_status(
    app: &Router,
    question_path: &str,
    want: AnswerState,
    budget: Duration,
) -> Value {
    let want = want.as_str();
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let (status, body) = get_status(app, question_path).await;
        assert_eq!(status, StatusCode::OK, "status body: {body}");
        if body["state"] == json!(want) {
            return body;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "status never reached {want}: {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A canary-shaped family-A card on the fixture mount.
const CANARY: &str = "# Question 1 · 2026-12-26 · 10:00–10:10 canary test question?\n\
     \n\
     **項目**：待定\n\
     **來源**：`Timesheet/2026-12.md`（10:00–10:10）\n\
     \n\
     ## 內文\n\
     \n\
     canary body for the answer seam\n";

/// The verbatim fixture: \r\n, tabs, quotes, backslash, CJK, fullwidth
/// punctuation, emoji, a near-marker line (no >>>) and a trailing newline.
const VERBATIM_ANSWER: &str = "11:48–12:31 係 A486P008 Chubb QA。\r\n\t留意 \"Chubb virtual desktop\" 同 A660P001 MIXUE 唔同：\\backslash `code` 更要小心\n\
     第三行 👍 全寬標點：ＡＢＣ（）——\n\
     ANSWER-VERBATIM-161 (near-marker, harmless without >>>)\n";

const QUESTION_PATH: &str = "2026-12-26/question 1.md";

/// AC1+AC2: the submit endpoint round-trips the answer byte-exact inside
/// the documented payload, POSTed to the gateway API with the bearer token
/// and a per-submit session key.
#[tokio::test]
async fn answer_round_trips_verbatim_to_the_gateway_with_bearer_token() {
    let (base_url, calls) = spawn_stub_gateway(StubReply::folded()).await;
    let (dir, state) = test_state_with_questions("verbatim", Some(gateway_for(&base_url)));
    write_question(
        &dir.0.join("Question"),
        "2026-12-26",
        "question 1.md",
        CANARY,
    );
    let app = build_router(state);

    let (status, body) = submit(
        &app,
        &json!({
            "question_path": QUESTION_PATH,
            "answer": VERBATIM_ANSWER,
            "project": "A486P008",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "body: {body}");
    assert_eq!(body["question_path"], QUESTION_PATH);
    assert_eq!(body["state"], "submitted");

    poll_status(
        &app,
        QUESTION_PATH,
        AnswerState::Done,
        Duration::from_secs(10),
    )
    .await;

    let recorded = calls.lock().expect("stub call lock");
    assert_eq!(recorded.len(), 1, "exactly one gateway POST");
    let call = &recorded[0];
    assert_eq!(call.authorization.as_deref(), Some("Bearer test-token-161"));
    let session_key = call.session_key.as_deref().expect("session key header");
    assert!(
        session_key.starts_with(QUESTION_CARD_SESSION_PREFIX),
        "per-submit session key: {session_key}"
    );
    session_key[QUESTION_CARD_SESSION_PREFIX.len()..]
        .parse::<u64>()
        .expect("monotonic counter suffix");
    assert_eq!(call.uri, "/v1/chat/completions");

    let payload: Value = serde_json::from_slice(&call.body).expect("stub body json");
    assert_eq!(payload["model"], "openclaw");
    let message = &payload["messages"][0];
    assert_eq!(message["role"], "user");
    let content = message["content"].as_str().expect("user content");
    assert!(
        content.contains(&format!("question_path: {QUESTION_PATH}")),
        "the payload carries the question path: {content}"
    );
    assert!(content.contains("project: A486P008"));
    assert_eq!(
        extract_verbatim_answer(content),
        Some(VERBATIM_ANSWER),
        "the answer must survive the round trip byte-exact"
    );
}

/// AC4: the status endpoint walks submitted → processing → done against a
/// stubbed turn.
#[tokio::test]
async fn status_walks_submitted_processing_done_against_a_stubbed_turn() {
    let (base_url, _) =
        spawn_stub_gateway(StubReply::folded_after(Duration::from_millis(1500))).await;
    let (dir, state) = test_state_with_questions("walk", Some(gateway_for(&base_url)));
    write_question(
        &dir.0.join("Question"),
        "2026-12-26",
        "question 1.md",
        CANARY,
    );
    let app = build_router(state);

    let (status, body) = submit(
        &app,
        &json!({ "question_path": QUESTION_PATH, "answer": "答覆", "project": null }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "body: {body}");

    let (status, first) = get_status(&app, QUESTION_PATH).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        first["state"] == "submitted" || first["state"] == "processing",
        "first poll right after accept: {first}"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (_, mid) = get_status(&app, QUESTION_PATH).await;
    assert_eq!(
        mid["state"], "processing",
        "the turn is still in flight: {mid}"
    );
    assert_eq!(mid["detail"], Value::Null);

    let done = poll_status(
        &app,
        QUESTION_PATH,
        AnswerState::Done,
        Duration::from_secs(15),
    )
    .await;
    let submitted_at = done["submitted_at"].as_str().expect("submitted_at");
    let updated_at = done["updated_at"].as_str().expect("updated_at");
    // both RFC3339 with the same Z offset - lexicographic is chronological
    assert!(
        submitted_at <= updated_at,
        "updated_at must not precede submitted_at: {done}"
    );
}

/// AC4 failure half: a gateway HTTP error lands as failed with a detail
/// that never carries the bearer token.
#[tokio::test]
async fn gateway_http_failure_lands_as_failed_without_leaking_the_token() {
    let (base_url, _) = spawn_stub_gateway(StubReply {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        content: "boom".to_string(),
        delay: Duration::ZERO,
    })
    .await;
    let (dir, state) = test_state_with_questions("httpfail", Some(gateway_for(&base_url)));
    write_question(
        &dir.0.join("Question"),
        "2026-12-26",
        "question 1.md",
        CANARY,
    );
    let app = build_router(state);

    let (status, _) = submit(
        &app,
        &json!({ "question_path": QUESTION_PATH, "answer": "答覆" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let failed = poll_status(
        &app,
        QUESTION_PATH,
        AnswerState::Failed,
        Duration::from_secs(10),
    )
    .await;
    let detail = failed["detail"].as_str().expect("failure detail");
    assert!(
        detail.contains("HTTP 500"),
        "detail names the gateway answer: {detail}"
    );
    assert!(
        !detail.contains("test-token-161"),
        "the failure detail must never carry the token: {detail}"
    );
}

/// A QUESTION-CARD-FAILED marker in the reply lands as failed with the
/// turn's reason.
#[tokio::test]
async fn turn_reported_failure_marker_lands_as_failed() {
    let (base_url, _) = spawn_stub_gateway(StubReply {
        status: StatusCode::OK,
        content: "attempted\nQUESTION-CARD-FAILED brain refused the comment".to_string(),
        delay: Duration::ZERO,
    })
    .await;
    let (dir, state) = test_state_with_questions("markerfail", Some(gateway_for(&base_url)));
    write_question(
        &dir.0.join("Question"),
        "2026-12-26",
        "question 1.md",
        CANARY,
    );
    let app = build_router(state);

    let (status, _) = submit(
        &app,
        &json!({ "question_path": QUESTION_PATH, "answer": "答覆" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let failed = poll_status(
        &app,
        QUESTION_PATH,
        AnswerState::Failed,
        Duration::from_secs(10),
    )
    .await;
    let detail = failed["detail"].as_str().expect("failure detail");
    assert!(
        detail.contains("brain refused the comment"),
        "the turn's reason is carried: {detail}"
    );
}

/// A 200 turn without any end marker is a failure, not a silent done.
#[tokio::test]
async fn turn_without_end_marker_is_failed_not_done() {
    let (base_url, _) = spawn_stub_gateway(StubReply {
        status: StatusCode::OK,
        content: "I did some work.".to_string(),
        delay: Duration::ZERO,
    })
    .await;
    let (dir, state) = test_state_with_questions("nomarker", Some(gateway_for(&base_url)));
    write_question(
        &dir.0.join("Question"),
        "2026-12-26",
        "question 1.md",
        CANARY,
    );
    let app = build_router(state);

    let (status, _) = submit(
        &app,
        &json!({ "question_path": QUESTION_PATH, "answer": "答覆" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let failed = poll_status(
        &app,
        QUESTION_PATH,
        AnswerState::Failed,
        Duration::from_secs(10),
    )
    .await;
    let detail = failed["detail"].as_str().expect("failure detail");
    assert!(
        detail.contains("without a QUESTION-CARD-FOLDED marker"),
        "detail: {detail}"
    );
}

/// A path with no file on the mount is refused before anything triggers,
/// and leaves no status entry behind.
#[tokio::test]
async fn missing_question_file_answers_404_and_triggers_nothing() {
    let (base_url, calls) = spawn_stub_gateway(StubReply::folded()).await;
    let (dir, state) = test_state_with_questions("missing", Some(gateway_for(&base_url)));
    write_question(
        &dir.0.join("Question"),
        "2026-12-26",
        "question 1.md",
        CANARY,
    );
    let app = build_router(state);

    let (status, body) = submit(
        &app,
        &json!({ "question_path": "2026-12-25/question 9.md", "answer": "答覆" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    let (status, body) = get_status(&app, "2026-12-25/question 9.md").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no status entry: {body}");
    assert!(
        calls.lock().expect("stub call lock").is_empty(),
        "no gateway POST"
    );
}

/// No gateway token configured: the endpoint answers 503 (loud
/// misconfiguration), never a fake acceptance.
#[tokio::test]
async fn unconfigured_gateway_answers_503() {
    let (dir, state) = test_state_with_questions("nogateway", None);
    write_question(
        &dir.0.join("Question"),
        "2026-12-26",
        "question 1.md",
        CANARY,
    );
    let app = build_router(state);

    let (status, body) = submit(
        &app,
        &json!({ "question_path": QUESTION_PATH, "answer": "答覆" }),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
    assert!(
        body.as_str()
            .expect("plain text")
            .contains("OPENCLAW_GATEWAY_TOKEN"),
        "the message names the missing knob: {body}"
    );
}

/// No Question/ mount configured: same loud 503, naming that knob.
#[tokio::test]
async fn unconfigured_questions_mount_answers_503() {
    let (base_url, _) = spawn_stub_gateway(StubReply::folded()).await;
    let dir = TempDir::new("nomount");
    let state = AppState::open(&dir.0.join("activity.db"), dir.0.join("media"))
        .expect("test app state")
        .with_answer_gateway(Some(gateway_for(&base_url)));
    let app = build_router(state);

    let (status, body) = submit(
        &app,
        &json!({ "question_path": QUESTION_PATH, "answer": "答覆" }),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
    assert!(
        body.as_str()
            .expect("plain text")
            .contains("ACTIVITY_QUESTIONS_DIR"),
        "the message names the missing knob: {body}"
    );
}

/// A path already submitted or processing answers 409; done paths may be
/// resubmitted (the status resets), and each attempt gets its own gateway
/// session.
#[tokio::test]
async fn duplicate_submit_conflicts_until_done_then_resets() {
    let (base_url, calls) =
        spawn_stub_gateway(StubReply::folded_after(Duration::from_millis(1200))).await;
    let (dir, state) = test_state_with_questions("dup", Some(gateway_for(&base_url)));
    write_question(
        &dir.0.join("Question"),
        "2026-12-26",
        "question 1.md",
        CANARY,
    );
    let app = build_router(state);

    let (status, _) = submit(
        &app,
        &json!({ "question_path": QUESTION_PATH, "answer": "第一 次" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let (status, body) = submit(
        &app,
        &json!({ "question_path": QUESTION_PATH, "answer": "第二次" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "body: {body}");

    poll_status(
        &app,
        QUESTION_PATH,
        AnswerState::Done,
        Duration::from_secs(15),
    )
    .await;

    // the fixture mount keeps the file (only the real gateway turn folds
    // it), so a resubmission after done is accepted and resets the status
    let (status, body) = submit(
        &app,
        &json!({ "question_path": QUESTION_PATH, "answer": "第三次" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "body: {body}");
    let (status, body) = get_status(&app, QUESTION_PATH).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["state"] == "submitted" || body["state"] == "processing",
        "resubmission reset the status: {body}"
    );

    poll_status(
        &app,
        QUESTION_PATH,
        AnswerState::Done,
        Duration::from_secs(15),
    )
    .await;

    let recorded = calls.lock().expect("stub call lock");
    assert_eq!(recorded.len(), 2, "one gateway POST per attempt");
    let first = recorded[0].session_key.as_deref().expect("first key");
    let second = recorded[1].session_key.as_deref().expect("second key");
    assert_ne!(first, second, "each attempt gets its own session");
}

/// Malformed submits answer 400, trigger nothing and leave no status.
#[tokio::test]
async fn malformed_submits_answer_400_and_trigger_nothing() {
    let (base_url, calls) = spawn_stub_gateway(StubReply::folded()).await;
    let (dir, state) = test_state_with_questions("malformed", Some(gateway_for(&base_url)));
    write_question(
        &dir.0.join("Question"),
        "2026-12-26",
        "question 1.md",
        CANARY,
    );
    let app = build_router(state);

    for (name, body, want) in [
        (
            "empty path",
            json!({ "question_path": "", "answer": "答覆" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "absolute path",
            json!({ "question_path": "/etc/passwd", "answer": "答覆" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "traversal",
            json!({ "question_path": "2026-12-26/../secrets.md", "answer": "答覆" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "empty answer",
            json!({ "question_path": QUESTION_PATH, "answer": "" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "close marker in answer",
            json!({ "question_path": QUESTION_PATH, "answer": "可以咩\nANSWER-VERBATIM-161>>>" }),
            StatusCode::BAD_REQUEST,
        ),
        // a body the Json extractor itself refuses: axum's framework
        // default for malformed JSON shapes
        (
            "missing answer field",
            json!({ "question_path": QUESTION_PATH }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, body_value) = submit(&app, &body).await;
        assert_eq!(status, want, "{name} must be {want}, got: {body_value}");
    }
    let (status, _) = get_status(&app, QUESTION_PATH).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no status entry");
    assert!(
        calls.lock().expect("stub call lock").is_empty(),
        "no gateway POST"
    );
}

/// A status path the hub never saw answers 404.
#[tokio::test]
async fn unknown_status_path_answers_404() {
    let (base_url, _) = spawn_stub_gateway(StubReply::folded()).await;
    let (_dir, state) = test_state_with_questions("unknown", Some(gateway_for(&base_url)));
    let app = build_router(state);
    let (status, body) = get_status(&app, "2026-12-26/question 1.md").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        body.as_str()
            .expect("plain text")
            .contains("no answer submitted"),
        "body: {body}"
    );
}
