//! Question Cards pending queue (issue #160).
//!
//! `GET /api/questions` - the brain's pending questions as structured JSON,
//! read straight off the read-only mount of the OpenKnowledge brain's
//! `Question/` folder (quadlet change; see `docs/hub-applied/`). The brain
//! stays the single home of the questions (一事一家): the endpoint is a
//! pure reader and nothing lands in the hub DB.
//!
//! Layout contract (the project-assistant's intake): one question one file
//! under `Question/YYYY-MM-DD/`. Two shapes live in the wild and both must
//! parse:
//!
//! - script cards: `# Question N · <date> · <span> ...`, bold fields
//!   `**項目**` / `**來源**`, sections `## 內文` and `## 片段` (either a
//!   markdown clip table of `![ts](frame-url)` images or a 沒有截圖 line
//!   plus a hub replay link);
//! - gateway-planted named cards (any filename): H1 title, bold-field
//!   metadata, question under `## 問題`, evidence under `## 證據`.
//!
//! Tolerant rules: missing fields parse as `null`; the question body falls
//! back from `## 內文` to `## 問題`; day folders must be exactly
//! `YYYY-MM-DD`, so `Question/README.md` (the intake contract, not a card)
//! and stray root notes never appear; only `*.md` files inside day folders
//! enumerate. Each file must still be readable - a broken mount answers
//! 500, it never silently shortens the owner's queue.
//!
//! Token policy: an owner-facing `/api` read, open per the `/api`
//! precedent (crate docs). Directory and file work runs on
//! `spawn_blocking`, exactly like the other read endpoints.

use std::path::{Path, PathBuf};

use activity_core::CoreError;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use chrono::NaiveDate;
use serde_json::{json, Value};

use crate::{internal_error, json_response, AppState};

/// Routes for the Question Cards queue (merged into `build_router`).
pub fn questions_router() -> Router<AppState> {
    Router::new().route("/api/questions", get(api_list_questions))
}

async fn api_list_questions(State(state): State<AppState>) -> Response {
    let Some(root) = state.questions_dir.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "question cards not configured (set ACTIVITY_QUESTIONS_DIR)",
        )
            .into_response();
    };
    let outcome = tokio::task::spawn_blocking(move || pending_queue_payload(&root)).await;
    match outcome {
        Ok(Ok(payload)) => json_response(StatusCode::OK, payload),
        Ok(Err(e)) => internal_error(e),
        Err(e) => internal_error(format!("question queue task failed: {e}")),
    }
}

/// One 片段 frame: `ts` is the image alt text (the frame's timestamp label),
/// `url` the frame link the hub already serves.
struct QuestionFrame {
    ts: String,
    url: String,
}

/// One pending question file, parsed tolerantly (missing fields stay
/// `None` and serialize as `null`).
struct QuestionCard {
    /// Question-root-relative path (`2026-12-24/question 1.md`) - the
    /// card's identity, the key the answer seam (issue #161) will address.
    path: String,
    title: String,
    project: Option<String>,
    source: Option<String>,
    body: Option<String>,
    frames: Vec<QuestionFrame>,
    replay_url: Option<String>,
}

/// The whole pending queue: every `YYYY-MM-DD/*.md` card under the mount,
/// grouped by day, newest day first, files within a day by name.
fn pending_queue_payload(root: &Path) -> Result<Value, CoreError> {
    let mut days = day_folders(root)?;
    days.sort_by(|(a, _), (b, _)| b.cmp(a));
    let mut day_payloads = Vec::with_capacity(days.len());
    let mut total = 0usize;
    for (date, folder) in days {
        let cards = day_cards(date, &folder)?;
        total += cards.len();
        day_payloads.push(json!({
            "date": date.format("%Y-%m-%d").to_string(),
            "questions": cards.into_iter().map(|card| card_json(&card)).collect::<Vec<_>>(),
        }));
    }
    Ok(json!({ "days": day_payloads, "total": total }))
}

/// The `YYYY-MM-DD`-shaped subdirectories of the Question root, ascending.
/// Files at the root (the intake README, stray notes) never match.
fn day_folders(root: &Path) -> Result<Vec<(NaiveDate, PathBuf)>, CoreError> {
    let entries = std::fs::read_dir(root).map_err(CoreError::Io)?;
    let mut days = Vec::new();
    for entry in entries {
        let entry = entry.map_err(CoreError::Io)?;
        if !entry.file_type().map_err(CoreError::Io)?.is_dir() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if let Ok(date) = NaiveDate::parse_from_str(&name, "%Y-%m-%d") {
            days.push((date, entry.path()));
        }
    }
    days.sort_by_key(|(date, _)| *date);
    Ok(days)
}

/// One day's cards, ascending by filename - named cards and `question N.md`
/// files interleave deterministically.
fn day_cards(date: NaiveDate, folder: &Path) -> Result<Vec<QuestionCard>, CoreError> {
    let entries = std::fs::read_dir(folder).map_err(CoreError::Io)?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(CoreError::Io)?;
        if !entry.file_type().map_err(CoreError::Io)?.is_file() {
            continue;
        }
        let Ok(filename) = entry.file_name().into_string() else {
            continue;
        };
        let is_markdown = filename
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("md"));
        if !is_markdown {
            continue;
        }
        files.push((filename, entry.path()));
    }
    files.sort_by(|(a, _), (b, _)| a.cmp(b));
    let date = date.format("%Y-%m-%d");
    let mut cards = Vec::with_capacity(files.len());
    for (filename, path) in files {
        let content = std::fs::read_to_string(&path).map_err(CoreError::Io)?;
        cards.push(parse_question_card(format!("{date}/{filename}"), &content));
    }
    Ok(cards)
}

/// Split the file into its H1 title, the preamble between title and the
/// first `## ` heading, and the `## <name>` sections. A file without an H1
/// still parses (the filename stands in as the title).
fn parse_question_card(path: String, content: &str) -> QuestionCard {
    let mut title: Option<String> = None;
    let mut preamble = String::new();
    let mut sections: Vec<(String, String)> = Vec::new();
    for line in content.lines() {
        if title.is_none() && line.starts_with("# ") {
            title = Some(line[2..].trim().to_string());
            continue;
        }
        if let Some(heading) = line.strip_prefix("## ") {
            sections.push((heading.trim().to_string(), String::new()));
            continue;
        }
        match sections.last_mut() {
            Some((_, body)) => {
                body.push_str(line);
                body.push('\n');
            }
            None => {
                preamble.push_str(line);
                preamble.push('\n');
            }
        }
    }
    let section = |name: &str| {
        sections
            .iter()
            .find(|(heading, _)| heading == name)
            .map(|(_, body)| body.trim().to_string())
            .filter(|body| !body.is_empty())
    };
    let title = title.unwrap_or_else(|| {
        Path::new(&path)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(&path)
            .to_string()
    });
    QuestionCard {
        path,
        title,
        project: bold_field(&preamble, "項目"),
        source: bold_field(&preamble, "來源"),
        body: section("內文").or_else(|| section("問題")),
        frames: section("片段")
            .map(|raw| extract_frames(&raw))
            .unwrap_or_default(),
        replay_url: section("片段").and_then(|raw| first_bare_link(&raw)),
    }
}

/// A bold metadata field in the preamble: `**<name>**` followed by an
/// optional fullwidth or ASCII colon and the value. Bullet prefixes (`-
/// **日期**：...`) are tolerated; a missing or empty field is `None`.
fn bold_field(preamble: &str, name: &str) -> Option<String> {
    let marker = format!("**{name}**");
    for line in preamble.lines() {
        let line = line.trim().trim_start_matches('-').trim();
        if let Some(idx) = line.find(&marker) {
            let value = line[idx + marker.len()..]
                .trim()
                .trim_start_matches(['：', ':'])
                .trim();
            return (!value.is_empty()).then(|| value.to_string());
        }
    }
    None
}

/// Every `![ts](url)` image in the 片段 section, in file order. Broken
/// markers (unclosed alt or url) stop the scan - a half-written table is
/// not a card frame.
fn extract_frames(section: &str) -> Vec<QuestionFrame> {
    let mut frames = Vec::new();
    let mut rest = section;
    while let Some(start) = rest.find("![") {
        let Some(close_alt) = rest[start..].find("](") else {
            break;
        };
        let alt = &rest[start + 2..start + close_alt];
        let url_start = start + close_alt + 2;
        let Some(close_url) = rest[url_start..].find(')') else {
            break;
        };
        let ts = alt.trim().to_string();
        let url = rest[url_start..url_start + close_url].trim().to_string();
        if !ts.is_empty() && !url.is_empty() {
            frames.push(QuestionFrame { ts, url });
        }
        rest = &rest[url_start + close_url + 1..];
    }
    frames
}

/// The first bare `http(s)://` link in the section that is not one of the
/// frame image urls - the hub replay link (`在 Hub 完整重播：...`). The
/// token ends at whitespace or a bracket (`）`/`）`-family, ASCII parens,
/// angle quotes), so the trailing `（日期選 ...）` note never joins the url.
fn first_bare_link(section: &str) -> Option<String> {
    let frames = extract_frames(section);
    let frame_urls: Vec<&str> = frames.iter().map(|frame| frame.url.as_str()).collect();
    let mut rest = section;
    while let Some(idx) = rest.find("http") {
        let candidate = &rest[idx..];
        if candidate.starts_with("http://") || candidate.starts_with("https://") {
            let end = candidate
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, ')' | '(' | '（' | '）' | '<' | '>')
                })
                .unwrap_or(candidate.len());
            let token = &candidate[..end];
            if !frame_urls.contains(&token) {
                return Some(token.to_string());
            }
        }
        rest = &rest[idx + 4..];
    }
    None
}

fn card_json(card: &QuestionCard) -> Value {
    json!({
        "path": card.path,
        "title": card.title,
        "project": card.project,
        "source": card.source,
        "body": card.body,
        "frames": card
            .frames
            .iter()
            .map(|frame| json!({ "ts": frame.ts, "url": frame.url }))
            .collect::<Vec<_>>(),
        "replay_url": card.replay_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real family-A card: clip table, bold fields, replay link.
    const FAMILY_A: &str = "# Question 1 · 2026-12-21 · 11:48–12:31 呢段係咪工作？\n\
         \n\
         **項目**：待定（候選：A660P001、A486P008）\n\
         **來源**：`Timesheet/2026-12.md`（11:48–12:31）\n\
         \n\
         ## 內文\n\
         \n\
         Access Chubb virtual desktop environment via browser portal.\n\
         \n\
         ## 片段\n\
         \n\
         **11:48–12:31 · 顯示 2 張**（點擊放大）\n\
         \n\
         | 11:48:42 | 11:53:02 |\n\
         |---|---|\n\
         | ![11:48:42](https://hub.joechowhk.internal/api/timesheet/frame/85d3a0b4?date=2026-12-21) | ![11:53:02](https://hub.joechowhk.internal/api/timesheet/frame/1ba1afb0?date=2026-12-21) |\n\
         \n\
         在 Hub 完整重播：https://hub.joechowhk.internal/#timesheet（日期選 2026-12-21）\n";

    #[test]
    fn family_a_card_parses_fields_frames_and_replay() {
        let card = parse_question_card("2026-12-21/question 1.md".to_string(), FAMILY_A);
        assert_eq!(card.path, "2026-12-21/question 1.md");
        assert_eq!(
            card.title,
            "Question 1 · 2026-12-21 · 11:48–12:31 呢段係咪工作？"
        );
        assert_eq!(
            card.project.as_deref(),
            Some("待定（候選：A660P001、A486P008）")
        );
        assert_eq!(
            card.source.as_deref(),
            Some("`Timesheet/2026-12.md`（11:48–12:31）")
        );
        assert_eq!(
            card.body.as_deref(),
            Some("Access Chubb virtual desktop environment via browser portal.")
        );
        assert_eq!(card.frames.len(), 2);
        assert_eq!(card.frames[0].ts, "11:48:42");
        assert_eq!(
            card.frames[0].url,
            "https://hub.joechowhk.internal/api/timesheet/frame/85d3a0b4?date=2026-12-21"
        );
        assert_eq!(card.frames[1].ts, "11:53:02");
        assert_eq!(
            card.replay_url.as_deref(),
            Some("https://hub.joechowhk.internal/#timesheet")
        );
    }

    #[test]
    fn clip_less_card_has_no_frames_but_keeps_the_replay_link() {
        let card = parse_question_card(
            "2026-12-24/question 1.md".to_string(),
            "# Question 1 · 2026-12-24 · 03:09–03:29 係咪工作？\n\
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
             在 Hub 完整重播：https://hub.joechowhk.internal/#timesheet（日期選 2026-12-24）\n",
        );
        assert!(card.frames.is_empty());
        assert_eq!(
            card.replay_url.as_deref(),
            Some("https://hub.joechowhk.internal/#timesheet")
        );
        assert_eq!(card.project.as_deref(), Some("待定"));
    }

    /// A gateway-planted named card: no Question-N title, metadata bullets,
    /// question under `## 問題`, evidence without image links.
    const FAMILY_B: &str = "# Netbird↔Tailscale DNS 重疊係永久定temporary？\n\
         \n\
         - **日期**：2026-12-21（evidence day）／2026-12-21（asked）\n\
         - **錨定 page**：Project/C000-Cubewise/C000P000/knowledge/Netbird-Tailscale-DNS.md\n\
         - **Thread**：thr_5m2qcb1eb29hcb3mn50t92aevj\n\
         \n\
         ## 問題\n\
         \n\
         Netbird 解析唔到 cat.cubewise.asia 嘅 DNS，想問呢個重疊係永久定過渡性？\n\
         \n\
         ## 證據\n\
         \n\
         - hub bundle 2026-12-21 — frame analyses at 13:00-13:05 (F25-F32)\n";

    #[test]
    fn named_card_parses_via_question_section_without_bold_fields() {
        let card = parse_question_card(
            "2026-12-21/netbird-tailscale-dns-permanent.md".to_string(),
            FAMILY_B,
        );
        assert_eq!(card.title, "Netbird↔Tailscale DNS 重疊係永久定temporary？");
        assert_eq!(
            card.body.as_deref(),
            Some("Netbird 解析唔到 cat.cubewise.asia 嘅 DNS，想問呢個重疊係永久定過渡性？")
        );
        assert_eq!(card.project, None, "family-B carries no 項目 bold field");
        assert_eq!(card.source, None);
        assert!(card.frames.is_empty());
        assert_eq!(card.replay_url, None);
    }

    #[test]
    fn missing_headings_and_empty_fields_stay_null_not_empty_strings() {
        let card = parse_question_card(
            "2026-12-16/question 1.md".to_string(),
            "# Question 1 · 2026-12-16\n**項目**：\n",
        );
        assert_eq!(card.title, "Question 1 · 2026-12-16");
        assert_eq!(card.project, None);
        assert_eq!(card.source, None);
        assert_eq!(card.body, None);
        assert_eq!(card.replay_url, None);
    }

    #[test]
    fn file_without_h1_falls_back_to_the_file_stem() {
        let card = parse_question_card(
            "2026-12-16/loose note.md".to_string(),
            "just some text\n## 內文\nbody\n",
        );
        assert_eq!(card.title, "loose note");
        assert_eq!(card.body.as_deref(), Some("body"));
    }

    #[test]
    fn frames_scan_stops_at_a_broken_marker() {
        let frames = extract_frames(
            "![09:00](https://hub/j1) text ![broken](https://hub/j2 more) tail ![trapped",
        );
        assert_eq!(
            frames.len(),
            2,
            "alt may contain spaces; trapped has no ]( and never parses"
        );
        assert_eq!(frames[1].ts, "broken");
        assert_eq!(frames[1].url, "https://hub/j2 more");
    }

    #[test]
    fn bold_field_tolerates_ascii_colon_and_bullets() {
        let preamble = "- **來源**: chat log 2026-12-16\n**項目**：A660P001\n";
        assert_eq!(
            bold_field(preamble, "來源"),
            Some("chat log 2026-12-16".to_string())
        );
        assert_eq!(bold_field(preamble, "項目"), Some("A660P001".to_string()));
        assert_eq!(bold_field(preamble, "來源2"), None);
    }
}
