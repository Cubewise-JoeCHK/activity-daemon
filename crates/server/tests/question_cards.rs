//! Integration tests for the Question Cards pending queue (issue #160):
//! `GET /api/questions` against a fixture `Question/` folder laid out the
//! way the brain writes it (`Question/YYYY-MM-DD/*.md`, one question one
//! file per the intake README). The folder is mounted through
//! `AppState::with_questions_dir` exactly as the quadlet mount feeds the
//! production hub.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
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
        let dir = std::env::temp_dir().join(format!("activity-server-questions-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A state whose `Question/` mount is the fixture folder, mirroring the
/// quadlet (`Volume=.../brain/Question:/brain/Question:ro` +
/// `ACTIVITY_QUESTIONS_DIR=/brain/Question`).
fn test_state_with_questions(tag: &str) -> (TempDir, AppState) {
    let dir = TempDir::new(tag);
    let questions_root = dir.0.join("Question");
    std::fs::create_dir_all(&questions_root).expect("questions root");
    let state = AppState::open(&dir.0.join("activity.db"), dir.0.join("media"))
        .expect("test app state")
        .with_questions_dir(Some(questions_root));
    (dir, state)
}

async fn get_queue(app: &axum::Router) -> (StatusCode, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/questions")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("oneshot");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    // error endpoints answer plain text - keep it decodable as a JSON string
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

/// Write one question file the way the brain does.
fn write_question(root: &Path, day: &str, filename: &str, content: &str) {
    let folder = root.join(day);
    std::fs::create_dir_all(&folder).expect("day folder");
    std::fs::write(folder.join(filename), content).expect("question file");
}

/// A family-A card WITH a clip table (the 2026-12-21 real-file shape).
const WITH_CLIPS: &str = "# Question 1 · 2026-12-21 · 11:48–12:31 開頭 frame 係 Chubb 虛擬桌面——呢段屬 MIXUE QA 定係混咗 A486P008？\n\
     \n\
     **項目**：待定（候選：A660P001、A486P008）\n\
     **來源**：`Timesheet/2026-12.md`（11:48–12:31）\n\
     \n\
     ## 內文\n\
     \n\
     Access Chubb virtual desktop environment via browser portal. Troubleshoot TM1 access permissions.\n\
     \n\
     ## 片段\n\
     \n\
     **11:48–12:31 · SearchHost.exe、explorer.exe 等 · 顯示 2 張**（點擊放大）\n\
     \n\
     | 11:48:42 | 11:53:02 |\n\
     |---|---|\n\
     | ![11:48:42](https://hub.joechowhk.internal/api/timesheet/frame/85d3a0b46179cda1?date=2026-12-21) | ![11:53:02](https://hub.joechowhk.internal/api/timesheet/frame/1ba1afb030ed5ffd?date=2026-12-21) |\n\
     \n\
     在 Hub 完整重播：https://hub.joechowhk.internal/#timesheet（日期選 2026-12-21）\n";

/// A family-A clip-less card (the 2026-12-24 real-file shape).
const CLIP_LESS: &str =
    "# Question 1 · 2026-12-24 · 03:09–03:29 呢 21 分鐘（League of Legends）係咪工作？\n\
     \n\
     **項目**：待定\n\
     **來源**：`Timesheet/2026-12.md`（03:09–03:29，21m）\n\
     \n\
     ## 內文\n\
     \n\
     Idle on desktop with no active work visible.\n\
     \n\
     ## 片段\n\
     \n\
     **03:09–03:29 沒有截圖。**\n\
     \n\
     在 Hub 完整重播：https://hub.joechowhk.internal/#timesheet（日期選 2026-12-24）\n";

/// A gateway-planted named card (the 2026-12-21 real-file shape: no
/// Question-N title, bold metadata bullets, 問題/證據 sections).
const NAMED_FAMILY_B: &str = "# Netbird↔Tailscale DNS 重疊係永久定temporary？\n\
     \n\
     - **日期**：2026-12-21（evidence day）／2026-12-21（asked）\n\
     - **錨定 page**：Project/C000-Cubewise/C000P000/knowledge/Netbird-Tailscale-DNS.md\n\
     - **Thread**：thr_5m2qcb1eb29hcb3mn50t92aevj\n\
     \n\
     ## 問題\n\
     \n\
     Netbird 解析唔到 cat.cubewise.asia 嘅 DNS，呢個重疊係永久嘅設定決定，定係過渡性嘅 workaround？\n\
     \n\
     ## 證據\n\
     \n\
     - hub bundle 2026-12-21 — frame analyses at 13:00-13:05 (F25-F32)\n";

/// AC parser coverage, all four shapes in one live-shaped tree: clip
/// tables, clip-less files, named files, spaces in filenames - plus the
/// exclusions (intake README, non-date folders, non-md files).
#[tokio::test]
async fn queue_lists_all_card_shapes_grouped_by_day_newest_first() {
    let (dir, state) = test_state_with_questions("shapes");
    let root = dir.0.join("Question");
    write_question(&root, "2026-12-21", "question 1.md", WITH_CLIPS);
    write_question(
        &root,
        "2026-12-21",
        "netbird-tailscale-dns-permanent.md",
        NAMED_FAMILY_B,
    );
    write_question(&root, "2026-12-24", "question 1.md", CLIP_LESS);
    // the intake contract and non-card debris never enumerate
    std::fs::write(root.join("README.md"), "one question one file").expect("readme");
    std::fs::write(
        root.join("CTF-CARE-2022-project-mapping.md"),
        "a root note, not a question",
    )
    .expect("root note");
    std::fs::create_dir_all(root.join("notes")).expect("non-date folder");
    std::fs::write(root.join("notes").join("question 1.md"), "# not a card").expect("misplaced");
    std::fs::write(
        root.join("2026-12-24").join("scratch.txt"),
        "non-md files stay out",
    )
    .expect("txt file");

    let app = build_router(state);
    let (status, queue) = get_queue(&app).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(queue["total"], 3);

    let days = queue["days"].as_array().expect("days array");
    assert_eq!(days.len(), 2, "README/root note/non-date folder excluded");
    assert_eq!(days[0]["date"], "2026-12-24", "newest day first");
    assert_eq!(days[1]["date"], "2026-12-21");

    // newest day: the clip-less card
    let newest = days[0]["questions"].as_array().expect("questions array");
    assert_eq!(newest.len(), 1, ".txt excluded");
    assert_eq!(newest[0]["path"], "2026-12-24/question 1.md", "spaces kept");
    assert!(newest[0]["title"]
        .as_str()
        .expect("title")
        .starts_with("Question 1 · 2026-12-24"));
    assert_eq!(newest[0]["project"], "待定");
    assert_eq!(
        newest[0]["source"],
        "`Timesheet/2026-12.md`（03:09–03:29，21m）"
    );
    assert_eq!(newest[0]["frames"], json!([]), "clip-less card");
    assert_eq!(
        newest[0]["replay_url"],
        "https://hub.joechowhk.internal/#timesheet"
    );

    // previous day: clip table + named family-B card, filename order
    let older = days[1]["questions"].as_array().expect("questions array");
    assert_eq!(older.len(), 2);
    assert_eq!(
        older[0]["path"],
        "2026-12-21/netbird-tailscale-dns-permanent.md"
    );
    assert_eq!(
        older[0]["title"],
        "Netbird↔Tailscale DNS 重疊係永久定temporary？"
    );
    assert_eq!(
        older[0]["body"],
        "Netbird 解析唔到 cat.cubewise.asia 嘅 DNS，呢個重疊係永久嘅設定決定，定係過渡性嘅 workaround？"
    );
    assert_eq!(older[0]["project"], Value::Null, "family-B has no 項目");
    assert_eq!(older[0]["source"], Value::Null);
    assert_eq!(older[0]["frames"], json!([]), "證據 has no image links");
    assert_eq!(older[1]["path"], "2026-12-21/question 1.md");
    assert_eq!(
        older[1]["body"],
        "Access Chubb virtual desktop environment via browser portal. Troubleshoot TM1 access permissions."
    );
    let frames = older[1]["frames"].as_array().expect("frames array");
    assert_eq!(frames.len(), 2, "clip table parsed");
    assert_eq!(frames[0]["ts"], "11:48:42");
    assert_eq!(
        frames[0]["url"],
        "https://hub.joechowhk.internal/api/timesheet/frame/85d3a0b46179cda1?date=2026-12-21"
    );
    assert_eq!(frames[1]["ts"], "11:53:02");
    assert_eq!(
        older[1]["replay_url"],
        "https://hub.joechowhk.internal/#timesheet"
    );
}

#[tokio::test]
async fn empty_mount_answers_an_empty_not_missing_queue() {
    let (dir, state) = test_state_with_questions("empty");
    // the intake README alone is a mounted-but-empty queue (everything
    // answered and folded away)
    std::fs::write(
        dir.0.join("Question").join("README.md"),
        "one question one file",
    )
    .expect("readme");
    let app = build_router(state);
    let (status, queue) = get_queue(&app).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(queue["days"], json!([]));
    assert_eq!(queue["total"], 0);
}

#[tokio::test]
async fn unconfigured_mount_answers_503_not_a_fake_empty_queue() {
    let dir = TempDir::new("unconfigured");
    let state =
        AppState::open(&dir.0.join("activity.db"), dir.0.join("media")).expect("test app state");
    let app = build_router(state);
    let (status, body) = get_queue(&app).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body.as_str()
            .expect("plain text body")
            .contains("ACTIVITY_QUESTIONS_DIR"),
        "the message names the missing knob"
    );
}

#[tokio::test]
async fn broken_mount_answers_500_never_a_silent_short_queue() {
    let dir = TempDir::new("broken");
    let missing = dir.0.join("Question");
    let state = AppState::open(&dir.0.join("activity.db"), dir.0.join("media"))
        .expect("test app state")
        .with_questions_dir(Some(missing));
    let app = build_router(state);
    let (status, body) = get_queue(&app).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        body.as_str()
            .expect("plain text body")
            .contains("storage error"),
        "the mount failure is reported, not swallowed"
    );
}
