#!/usr/bin/env python3
"""One-time backfill of meeting and chat summaries into the OpenKnowledge brain.

Stage 1 of the knowledge-secretary KB line (activity-daemon issue #143, rev 4).
Reads the hub's captured media read-only (``media/transcripts/`` and
``media/chats/``), summarizes each meeting and each chat-day through the
Lemonade Qwen endpoint (OpenAI-compatible, tailnet-local), and publishes one
Markdown document per meeting / chat-day under
``Meeting & Conversation/meetings|chats/YYYY/MM/`` in the brain.

Document contract (issue #143 rev 4, user-locked):

- Frontmatter on every doc: ``date``, ``type`` (meeting|chat),
  ``project_guess`` (one of the six active codes, comma-joined candidates, or
  empty), ``project_confidence`` (0..1), ``needs_review`` and
  ``source_audio``/``source_transcript`` (meetings) or ``source_chat`` (chats).
- Uncertainty is metadata-only: an uncertain attribution stays in its normal
  path with ``needs_review: true`` and 專案代碼 rendered as 待定 in the body.
  A definite code is never fabricated.
- Financial figures (amounts, pricing, rates) never appear in summaries: the
  model is instructed to omit them, generated fields are scrubbed of currency
  patterns before publishing, and the ``sweep`` subcommand re-checks every
  published doc.

Idempotent: every document create carries a deterministic ``idempotencyKey``
(UUID5 of the brain path) and an already-existing document is skipped unless
``--rewrite`` explicitly replaces its content through the versioned write API.
Re-running never duplicates documents.

TLS: the brain vhost is served through Caddy's internal CA, which is not in
the WSL trust store; pass ``--insecure`` for those runs (traffic stays on the
tailnet either way).

Stdlib only (Python 3.12, Ubuntu-24.04). Examples::

    python3 scripts/kb_backfill.py meetings --dry-run --only 20261104T125613 --insecure
    python3 scripts/kb_backfill.py chats --dry-run --only 2026-12-08 --insecure
    python3 scripts/kb_backfill.py meetings --insecure
    python3 scripts/kb_backfill.py chats --insecure
    python3 scripts/kb_backfill.py sweep --insecure
"""

import argparse
import hashlib
import html.parser
import json
import os
import re
import ssl
import sys
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request
import uuid
import datetime

BRAIN_BASE_DEFAULT = "https://ok.joechowhk.internal"
BRAIN_ID_DEFAULT = "brn_01m9zdf1gffjvbc29t172w04j3"
BRAIN_ROOT = "Meeting & Conversation"
LEMONADE_BASE_DEFAULT = "http://100.90.73.98:11434/v1"
LEMONADE_MODEL_DEFAULT = "Qwen4-35B-A3B-GGUF"
MEDIA_DIR_DEFAULT = os.path.expanduser("~/activity-server-data")
CONFIDENCE_MIN = 0.5
TRANSCRIPT_MAX_CHARS = 60000
DAY_PAYLOAD_MAX_CHARS = 80000
CHAT_MESSAGE_MAX_CHARS = 300
CHAT_MAX_MESSAGES = 50
LLM_TIMEOUT_SECONDS = 900
LLM_MAX_TOKENS = 16384
LLM_ATTEMPTS = 3
BRAIN_ATTEMPTS = 3
JOE_USER_ID = "f4380c91-2618-4250-84d3-528a39d22400"
JOE_DISPLAY_NAME = "Joe Chow"
JOE_ADDRESS_RE = re.compile(r"\bJoe\b")
INTERNAL_CODE = "C000P000"
REVIEW_PLACEHOLDER = "（摘要未產出，需人工檢視）"
FINANCIAL_OMITTED = "（財務細節略）"

PROJECT_CODES_PROMPT = """專案代碼判斷規則：
- 內容明確屬於且只屬於一個專案時，才輸出該代碼。
- 內容明顯是 Cubewise 內部事務（與任何客戶專案無關）時，輸出 "{internal}"。
- 不確定、多個專案都可能、或訊息不足時，"專案代碼" 輸出空字串，並把可能的代碼列入 "候選"。
- 對客戶專案的判斷信心低於 {threshold} 時視同不確定。""".format(internal=INTERNAL_CODE, threshold=CONFIDENCE_MIN)

CURRENCY_CODE_RE = re.compile(
    r"\b(?:HKD|USD|RMB|CNY|CNH|EUR|GBP|JPY|TWD|NTD|SGD|AUD|CAD|CHF|MOP)\b", re.IGNORECASE
)
CURRENCY_SYMBOL_RE = re.compile(r"[$¥€£]")
CURRENCY_CODE_FIGURE_RE = re.compile(
    r"(?:HKD|USD|RMB|CNY|CNH|EUR|GBP|JPY|TWD|NTD|SGD|AUD|CAD)\s*[$¥€£]?\s*\d[\d,.]*[KkMm]?"
    r"|\d[\d,.]*[KkMm]?\s*(?:HKD|USD|RMB|CNY|CNH|EUR|GBP|JPY|TWD|NTD|SGD|AUD|CAD)",
    re.IGNORECASE,
)
CURRENCY_SYMBOL_FIGURE_RE = re.compile(r"[$¥€£]\s*\d[\d,.]*[KkMm]?")
CURRENCY_UNIT_FIGURE_RE = re.compile(
    r"\d[\d,.]*\s*(?:萬|千|百萬|億)?\s*(?:港元|港幣|人民幣|美元|歐元|英鎊|日圓|日元|台幣|新台幣|蚊|元)"
)
KEYWORDS_FIGURE_RE = re.compile(
    r"(?:報價|價格|價錢|單價|費用|成本|收費|折扣|報酬|費率|預算|金額)[^。\n]{0,12}(?<![A-Za-z])\d"
    r"|(?<!\d)(?!(?:19|20)\d{2}\s*年)\d[^。\n]{0,12}(?:報價|價格|價錢|單價|費用|成本|收費|折扣|報酬|費率|預算|金額)"
)
SCRUB_RES = (
    CURRENCY_CODE_FIGURE_RE,
    CURRENCY_SYMBOL_FIGURE_RE,
    CURRENCY_UNIT_FIGURE_RE,
    CURRENCY_CODE_RE,
    CURRENCY_SYMBOL_RE,
)
SWEEP_RES = (
    ("currency-symbol", CURRENCY_SYMBOL_RE),
    ("currency-code", CURRENCY_CODE_RE),
    ("currency-unit-figure", CURRENCY_UNIT_FIGURE_RE),
    ("keyword-adjacent-number", KEYWORDS_FIGURE_RE),
)


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=("meetings", "chats", "sweep"))
    parser.add_argument("--base-url", default=BRAIN_BASE_DEFAULT)
    parser.add_argument("--brain-id", default=BRAIN_ID_DEFAULT)
    parser.add_argument("--lemonade-url", default=LEMONADE_BASE_DEFAULT)
    parser.add_argument("--model", default=LEMONADE_MODEL_DEFAULT)
    parser.add_argument("--media-dir", default=MEDIA_DIR_DEFAULT)
    parser.add_argument("--limit", type=int, default=None, help="Process only the first N items (chronological).")
    parser.add_argument("--only", default=None, help="Process one item: meeting timestamp (20261104T125613) or chat date (2026-12-08).")
    parser.add_argument("--rewrite", action="store_true", help="Replace content of already-existing documents instead of skipping.")
    parser.add_argument("--dry-run", action="store_true", help="Render documents and print previews; write nothing.")
    parser.add_argument("--insecure", action="store_true", help="Skip TLS verification (Caddy internal CA on the brain vhost).")
    args = parser.parse_args(argv)
    return args


def load_project_codes(config_path):
    """Return the active project strings from the hub config, as (code, full) pairs."""
    with open(config_path, "rb") as config_file:
        config = tomllib.load(config_file)
    projects = config.get("timesheet", {}).get("active_projects", [])
    pairs = []
    for full in projects:
        code = full.split(" - ", 1)[0].strip()
        if code:
            pairs.append((code, full))
    if not pairs:
        raise SystemExit(f"no active_projects found in {config_path}")
    return pairs


def find_transcripts(media_dir):
    """Map meeting timestamp -> transcript path for every transcript file."""
    transcripts_dir = os.path.join(media_dir, "media", "transcripts")
    transcripts = {}
    for name in os.listdir(transcripts_dir):
        if name.endswith(".txt") and len(name) >= 19:
            transcripts[name[:15]] = os.path.join(transcripts_dir, name)
    return dict(sorted(transcripts.items()))


def find_audio_files(media_dir, timestamp):
    """Return the recording paths of one meeting, sorted by channel."""
    audio_dir = os.path.join(media_dir, "media", "audio")
    matches = []
    for dirpath, _dirnames, filenames in os.walk(audio_dir):
        for name in filenames:
            if name.startswith(timestamp) and name.endswith(".wav"):
                matches.append(os.path.join(dirpath, name))
    return sorted(matches)


def find_chat_days(media_dir):
    """Map chat date (YYYY-MM-DD) -> sorted list of chat JSON paths."""
    chats_dir = os.path.join(media_dir, "media", "chats")
    days = {}
    for dirpath, _dirnames, filenames in os.walk(chats_dir):
        parts = os.path.relpath(dirpath, chats_dir).split(os.sep)
        if len(parts) != 3:
            continue
        year, month, day = parts
        if not (year.isdigit() and month.isdigit() and day.isdigit()):
            continue
        date = f"{year}-{month}-{day}"
        jsons = sorted(
            os.path.join(dirpath, name) for name in filenames if name.endswith(".json")
        )
        if jsons:
            days[date] = jsons
    return dict(sorted(days.items()))


class _TextExtractor(html.parser.HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.parts = []
        self._skip_depth = 0

    def handle_starttag(self, tag, attrs):
        if tag in ("script", "style"):
            self._skip_depth += 1

    def handle_endtag(self, tag):
        if tag in ("script", "style") and self._skip_depth:
            self._skip_depth -= 1

    def handle_data(self, data):
        if not self._skip_depth:
            self.parts.append(data)


def strip_html(html_text):
    """Reduce a Teams HTML message body to one line of plain text."""
    extractor = _TextExtractor()
    try:
        extractor.feed(html_text or "")
    except Exception:
        return re.sub(r"<[^>]+>", " ", html_text or "").strip()
    return " ".join(" ".join(extractor.parts).split())


def to_hong_kong_time(iso_text):
    """Convert a Graph UTC timestamp to HH:MM Hong Kong local time."""
    try:
        moment = datetime.datetime.fromisoformat(iso_text.replace("Z", "+00:00"))
        return (moment + datetime.timedelta(hours=8)).strftime("%H:%M")
    except (ValueError, AttributeError, TypeError):
        return "??:??"


def scrub_financials(text):
    """Replace currency-figure patterns in model-produced text."""
    cleaned = text
    for pattern in SCRUB_RES:
        cleaned = pattern.sub(FINANCIAL_OMITTED, cleaned)
    return cleaned


def clamp_confidence(value):
    try:
        confidence = float(value)
    except (TypeError, ValueError):
        return 0.0
    return max(0.0, min(1.0, confidence))


def decide_attribution(code, confidence, candidates, known_codes):
    """Resolve one model attribution into (frontmatter guess, needs_review).

    A code is definite only when it is one of the known codes, its confidence
    reaches CONFIDENCE_MIN, and no rival candidates are listed. Otherwise the
    guess is the comma-joined valid candidates and the doc needs review.
    """
    valid = set(known_codes)
    conf = clamp_confidence(confidence)
    candidate_list = [c for c in dict.fromkeys(candidates or []) if c in valid]
    if code in valid and not candidate_list and conf >= CONFIDENCE_MIN:
        return code, False
    pool = list(dict.fromkeys(([code] if code in valid else []) + candidate_list))
    return ",".join(pool), True


def extract_json(content, expect_list=False):
    """Parse the model reply leniently (markdown fences and stray prose tolerated)."""
    text = (content or "").strip()
    text = re.sub(r"^```[a-zA-Z]*\s*", "", text)
    text = re.sub(r"\s*```$", "", text)
    opener, closer = ("[", "]") if expect_list else ("{", "}")
    start = text.find(opener)
    end = text.rfind(closer)
    if start < 0 or end <= start:
        raise ValueError(f"no JSON {'array' if expect_list else 'object'} in reply")
    return json.loads(text[start : end + 1])


def llm_complete(base_url, model, system_prompt, user_prompt):
    """One chat completion through the Lemonade OpenAI-compatible endpoint.

    When a reasoning-model pass returns an empty ``content`` (the answer
    landed only inside ``reasoning_content``), the retry disables thinking
    via ``chat_template_kwargs`` so the JSON answer arrives in ``content``.
    """

    def build_body(disable_thinking):
        body = {
            "model": model,
            "messages": [
                {"role": "system", "content": system_prompt},
                {"role": "user", "content": user_prompt},
            ],
            "temperature": 0,
            "max_tokens": LLM_MAX_TOKENS,
        }
        if disable_thinking:
            body["chat_template_kwargs"] = {"enable_thinking": False}
        return json.dumps(body).encode("utf-8")

    last_error = None
    disable_thinking = False
    for attempt in range(1, LLM_ATTEMPTS + 1):
        try:
            request = urllib.request.Request(
                f"{base_url.rstrip('/')}/chat/completions",
                data=build_body(disable_thinking),
                headers={"Content-Type": "application/json"},
            )
            with urllib.request.urlopen(request, timeout=LLM_TIMEOUT_SECONDS) as response:
                payload = json.load(response)
            choice = payload["choices"][0]["message"]
            content = choice.get("content") or ""
            if not content.strip():
                if not disable_thinking:
                    disable_thinking = True
                    continue
                raise ValueError(
                    f"empty completion content (finish_reason={payload['choices'][0].get('finish_reason')})"
                )
            return content
        except (urllib.error.HTTPError, urllib.error.URLError, OSError, ValueError, KeyError, IndexError) as error:
            last_error = error
            if isinstance(error, urllib.error.HTTPError) and 400 <= error.code < 500 and error.code != 429:
                break
            if attempt < LLM_ATTEMPTS:
                time.sleep(5 * attempt)
    raise RuntimeError(f"lemonade completion failed after {LLM_ATTEMPTS} attempt(s): {last_error}")


SYSTEM_PROMPT = """你是一個嚴謹的會議與通訊摘要助手，為個人知識庫產生繁體中文摘要。
鐵則：
1. 只根據提供的資料摘要，絕不編造；資料沒有的資訊寧可留空。
2. 任何欄位都不得出現金額、價格、費率、報價、折扣、預算或任何財務數字；遇到時以「（財務細節略）」代替。
3. 以繁體中文輸出（專名與代碼可保留原文）。
4. 只輸出要求的 JSON，不要其他文字或說明。"""


def build_meeting_prompt(transcript_text, project_pairs):
    codes_block = "\n".join(f"- {full}" for _code, full in project_pairs)
    return f"""請根據以下會議逐字稿，輸出一個 JSON 物件，欄位：
- "主題": 一句話繁體中文主題
- "參與者": 逐字稿中可辨認的參與者名字陣列（無法辨認時輸出空陣列）
- "關鍵決定": 會議中明確達成的決定陣列，每項一句話；沒有則輸出空陣列
- "待辦事項": 會議中提到的後續行動陣列，每項一句話並盡量註明負責人；沒有則輸出空陣列
- "專案代碼": 只能從下方六個代碼中選一個代碼，或輸出空字串
- "專案信心": 0 到 1 的小數，表示專案判斷的信心
- "專案原因": 一句話說明專案判斷依據
- "候選": 當多個專案都可能時，列出候選代碼的陣列；否則輸出空陣列

{PROJECT_CODES_PROMPT}

六個專案代碼：
{codes_block}

逐字稿標記說明：[mic] 為本方聲音，[loopback] 為遠端參與者的聲音。
逐字稿（過長時已截斷）：
{transcript_text}"""


def build_chat_prompt(day_payload, project_pairs):
    codes_block = "\n".join(f"- {full}" for _code, full in project_pairs)
    return f"""以下是某一天多個 Teams 聊天的訊息（每個聊天都與我 Joe Chow 相關）。請為每個聊天產生一行繁體中文摘要。
輸出一個 JSON 陣列，每個聊天一個元素，欄位：
- "chatid": 原封不動回填聊天標頭的 chatid
- "主題": 以第一人稱「我」的角度寫一句話——別人問了我什麼、我回覆或承諾了什麼、或影響我工作的決定；不是整段對話的中性摘要。純寒暄就直說（例如「同事寒暄，與工作無關」）
- "專案代碼"、"專案信心"、"專案原因"、"候選": 按下方規則為該聊天判斷

{PROJECT_CODES_PROMPT}

六個專案代碼：
{codes_block}

聊天資料（過長時已截斷）：
{day_payload}"""


def joe_message_match(message):
    """Classify one message's Joe involvement: from / mention / addressed / None."""
    if not isinstance(message, dict):
        return None
    sender = (message.get("from") or {}).get("user") or {}
    if sender.get("id") == JOE_USER_ID or sender.get("displayName") == JOE_DISPLAY_NAME:
        return "from"
    for mention in message.get("mentions") or []:
        mentioned = (mention.get("mentioned") or {}).get("user") or {}
        if mentioned.get("id") == JOE_USER_ID or mentioned.get("displayName") == JOE_DISPLAY_NAME:
            return "mention"
    text = strip_html((message.get("body") or {}).get("content"))
    if JOE_ADDRESS_RE.search(text):
        return "addressed"
    return None


def chat_qualifies(document):
    """True when Joe sent, was mentioned in, or was addressed in the capture."""
    for message in document.get("data") or []:
        if joe_message_match(message):
            return True
    return False


def filter_qualifying_chats(chat_files):
    """Split chat files into (qualifying, dropped) by the Joe-involvement rule."""
    qualifying = []
    dropped = 0
    for path in chat_files:
        with open(path, encoding="utf-8") as chat_file:
            document = json.load(chat_file)
        if chat_qualifies(document):
            qualifying.append(path)
        else:
            dropped += 1
    return qualifying, dropped


def build_day_payload(date, chat_files):
    """Render one chat-day's messages for the model, with per-chat budgets."""
    budget = max(2000, DAY_PAYLOAD_MAX_CHARS // max(1, len(chat_files)))
    blocks = []
    for index, path in enumerate(chat_files, start=1):
        with open(path, encoding="utf-8") as chat_file:
            document = json.load(chat_file)
        chat_id = document.get("chatid") or os.path.basename(path)
        topic = document.get("topic") or "（無主題）"
        lines = [f"=== 聊天 {index} ===", f"chatid: {chat_id}", f"topic: {topic}", "messages:"]
        used = 0
        truncated = False
        for message in (document.get("data") or [])[:CHAT_MAX_MESSAGES]:
            if not isinstance(message, dict) or message.get("messageType") not in (None, "message"):
                continue
            text = strip_html((message.get("body") or {}).get("content"))[:CHAT_MESSAGE_MAX_CHARS]
            if not text:
                continue
            sender = ((message.get("from") or {}).get("user") or {}).get("displayName") or "（未知）"
            line = f"[{to_hong_kong_time(message.get('createdDateTime'))}] {sender}: {text}"
            if used + len(line) > budget:
                truncated = True
                break
            lines.append(line)
            used += len(line)
        if truncated:
            lines.append("（此聊天訊息過多，已截斷）")
        if len(lines) == 4:
            lines.append("（當日無訊息）")
        blocks.append("\n".join(lines))
    return "\n\n".join(blocks)


def yaml_str(value):
    return '"' + str(value).replace("\\", "\\\\").replace('"', '\\"').replace("\n", " ") + '"'


def meeting_doc_path(timestamp):
    year, month = timestamp[:4], timestamp[4:6]
    stamp = f"{timestamp[0:4]}-{timestamp[4:6]}-{timestamp[6:8]}-{timestamp[9:15]}"
    return f"{BRAIN_ROOT}/meetings/{year}/{month}/{stamp}.md"


def chat_doc_path(date):
    year, month = date.split("-")[0], date.split("-")[1]
    return f"{BRAIN_ROOT}/chats/{year}/{month}/{date}.md"


def meeting_frontmatter(timestamp, guess, confidence, needs_review, audio_paths, transcript_rel):
    date_text = f"{timestamp[0:4]}-{timestamp[4:6]}-{timestamp[6:8]}T{timestamp[9:11]}:{timestamp[11:13]}:{timestamp[13:15]}+08:00"
    audio_lines = "\n".join(f"  - {yaml_str(path)}" for path in audio_paths)
    return (
        "---\n"
        f"date: {yaml_str(date_text)}\n"
        "type: meeting\n"
        f"project_guess: {yaml_str(guess)}\n"
        f"project_confidence: {confidence:.2f}\n"
        f"needs_review: {'true' if needs_review else 'false'}\n"
        "source_audio:\n"
        f"{audio_lines}\n"
        f"source_transcript: {yaml_str(transcript_rel)}\n"
        "---\n"
    )


def render_meeting_doc(timestamp, analysis, project_map, audio_paths, transcript_rel):
    """Render one meeting document (frontmatter + 五欄位 body)."""
    known_codes = list(project_map)
    guess, needs_review = decide_attribution(
        str(analysis.get("專案代碼") or "").strip(),
        analysis.get("專案信心"),
        [str(c).strip() for c in (analysis.get("候選") or [])],
        known_codes,
    )
    title = scrub_financials(str(analysis.get("主題") or "").strip()) or "會議（主題未產出）"
    if not str(analysis.get("主題") or "").strip():
        needs_review = True
    confidence = clamp_confidence(analysis.get("專案信心"))
    reason = scrub_financials(str(analysis.get("專案原因") or "").strip())
    if needs_review:
        candidates = [c for c in guess.split(",") if c]
        suffix = f"；候選：{'、'.join(candidates)}" if candidates else ""
        code_line = f"- **專案代碼**：待定（{reason or '無法判斷'}{suffix}）"
    else:
        code_line = f"- **專案代碼**：{project_map[guess]}"
    participants = [scrub_financials(str(name).strip()) for name in (analysis.get("參與者") or []) if str(name).strip()]
    participants_line = "、".join(participants) if participants else "（無法辨認）"
    decisions = [scrub_financials(str(item).strip()) for item in (analysis.get("關鍵決定") or []) if str(item).strip()]
    todos = [scrub_financials(str(item).strip()) for item in (analysis.get("待辦事項") or []) if str(item).strip()]

    def bullets(items):
        return "\n".join(f"- {item}" for item in items) if items else "（無）"

    body = (
        f"# {title}\n\n"
        f"- **日期時間**：{timestamp[0:4]}-{timestamp[4:6]}-{timestamp[6:8]} {timestamp[9:11]}:{timestamp[11:13]}（香港時間）\n"
        f"{code_line} ｜ **歸檔信心**：{confidence:.2f}\n"
        f"- **參與者**：{participants_line}\n"
        f"- **來源錄音**：{'、'.join('`' + path + '`' for path in audio_paths)}\n"
        f"- **來源逐字稿**：`{transcript_rel}`\n\n"
        "## 關鍵決定\n\n"
        f"{bullets(decisions)}\n\n"
        "## 待辦事項\n\n"
        f"{bullets(todos)}\n"
    )
    frontmatter = meeting_frontmatter(timestamp, guess, confidence, needs_review, audio_paths, transcript_rel)
    return guess, needs_review, frontmatter + "\n" + body


def render_chat_doc(date, chat_files, reply_items, project_map):
    """Render one chat-day document: one Joe-centric row per qualifying chat."""
    known_codes = list(project_map)
    qualifying, dropped = filter_qualifying_chats(chat_files)
    chat_files = qualifying
    by_chat_id = {}
    for item in reply_items:
        if isinstance(item, dict) and item.get("chatid"):
            by_chat_id[str(item["chatid"])] = item
    rows = []
    chat_guesses = []
    chat_confidences = []
    all_definite = True
    definite_codes = set()
    for path in chat_files:
        with open(path, encoding="utf-8") as chat_file:
            document = json.load(chat_file)
        chat_id = document.get("chatid") or os.path.basename(path)
        topic_field = document.get("topic") or ""
        item = by_chat_id.get(chat_id)
        if item is None:
            topic_line = REVIEW_PLACEHOLDER
            code = ""
            confidence = 0.0
            candidates = []
            all_definite = False
        else:
            topic_line = scrub_financials(str(item.get("主題") or "").strip()) or REVIEW_PLACEHOLDER
            if not str(item.get("主題") or "").strip():
                all_definite = False
            code = str(item.get("專案代碼") or "").strip()
            confidence = clamp_confidence(item.get("專案信心"))
            candidates = [str(c).strip() for c in (item.get("候選") or []) if str(c).strip()]
        guess, needs_review = decide_attribution(code, confidence, candidates, known_codes)
        if needs_review or not guess:
            all_definite = False
        else:
            definite_codes.add(guess)
        chat_guesses.append(guess)
        chat_confidences.append(confidence)
        label = topic_field or f"（無主題 {hashlib.sha256(chat_id.encode('utf-8')).hexdigest()[:8]}）"
        if not needs_review and guess:
            cell_code = guess
        elif guess and "," not in guess:
            cell_code = f"待定（低信心，偏向 {guess}）"
        elif guess:
            cell_code = "待定（候選：" + "、".join(guess.split(",")) + "）"
        else:
            cell_code = "待定"

        def clean_cell(text):
            return text.replace("|", "/").replace("\n", " ")

        rows.append(f"| {clean_cell(label)} | {clean_cell(topic_line)} | {clean_cell(cell_code)} | {confidence:.2f} |")

    if all_definite and len(definite_codes) == 1:
        doc_guess = next(iter(definite_codes))
        needs_review = False
    else:
        doc_guess = ",".join(sorted({code for guess in chat_guesses for code in guess.split(",") if code}))
        needs_review = True
    doc_confidence = min(chat_confidences) if chat_confidences else 0.0

    if doc_guess:
        code_line = f"- **專案代碼**：{doc_guess}"
    else:
        code_line = "- **專案代碼**：待定"
    frontmatter = (
        "---\n"
        f"date: {yaml_str(date)}\n"
        "type: chat\n"
        f"project_guess: {yaml_str(doc_guess)}\n"
        f"project_confidence: {doc_confidence:.2f}\n"
        f"needs_review: {'true' if needs_review else 'false'}\n"
        f"source_chat: {yaml_str('media/chats/' + date.replace('-', '/'))}\n"
        "---\n"
    )
    body = (
        f"# Teams 聊天摘要 — {date}\n\n"
        f"{code_line} ｜ **歸檔信心**：{doc_confidence:.2f}\n"
        f"- **來源**：`media/chats/{date.replace('-', '/')}`（共 {len(chat_files)} 個與我相關的聊天"
        + (f"，已略過 {dropped} 個與我無關的對話" if dropped else "")
        + "）\n\n"
        "| 聊天 | 當日主題 | 專案判斷 | 信心 |\n"
        "|---|---|---|---|\n"
        + "\n".join(rows)
        + "\n"
    )
    return doc_guess, needs_review, frontmatter + "\n" + body


class Brain:
    """Minimal REST client for the OpenKnowledge brain (write via API only)."""

    def __init__(self, base_url, brain_id, insecure=False):
        self.base_url = base_url.rstrip("/")
        self.brain_id = brain_id
        self.context = ssl._create_unverified_context() if insecure else ssl.create_default_context()
        self.session_id = str(uuid.uuid4())
        self.session_name = "kb-backfill-issue143"

    def _request(self, method, path, payload=None):
        url = f"{self.base_url}{path}"
        data = json.dumps(payload).encode("utf-8") if payload is not None else None
        last_error = None
        for attempt in range(1, BRAIN_ATTEMPTS + 1):
            request = urllib.request.Request(
                url,
                data=data,
                method=method.upper(),
                headers={
                    "Content-Type": "application/json",
                    "openknowledge-brain-id": self.brain_id,
                    "openknowledge-session-id": self.session_id,
                    "openknowledge-session-name": self.session_name,
                },
            )
            try:
                with urllib.request.urlopen(request, context=self.context, timeout=120) as response:
                    return response.status, json.load(response)
            except urllib.error.HTTPError as error:
                body_text = error.read().decode("utf-8", "replace")
                body = json.loads(body_text) if body_text.strip().startswith("{") else {"raw": body_text}
                if error.code in (502, 503, 504) and attempt < BRAIN_ATTEMPTS:
                    last_error = f"HTTP {error.code} {body_text[:200]}"
                    time.sleep(5 * attempt)
                    continue
                return error.code, body
            except (urllib.error.URLError, OSError) as error:
                last_error = str(error)
                if attempt < BRAIN_ATTEMPTS:
                    time.sleep(5 * attempt)
                    continue
                raise RuntimeError(f"{method.upper()} {path} transport failed: {error}") from error
        raise RuntimeError(f"{method.upper()} {path} failed after {BRAIN_ATTEMPTS} attempt(s): {last_error}")

    def document_exists(self, brain_path):
        status, _body = self._request(
            "get",
            f"/v1/brains/{self.brain_id}/documents/lookup?path={urllib.parse.quote(brain_path, safe='')}",
        )
        if status == 200:
            return True
        if status == 404:
            return False
        raise RuntimeError(f"lookup {brain_path} failed: HTTP {status}")

    def create_document(self, brain_path, content, summary):
        """Create one document; returns 'created' or 'exists' (409 handled)."""
        status, body = self._request(
            "post",
            f"/v1/brains/{self.brain_id}/documents",
            {
                "path": brain_path,
                "content": content,
                "summary": summary,
                "idempotencyKey": str(uuid.uuid5(uuid.NAMESPACE_URL, f"urn:activity-daemon:kb-backfill:{brain_path}")),
            },
        )
        if status == 201:
            return "created"
        if status == 409:
            return "exists"
        raise RuntimeError(f"create {brain_path} failed: HTTP {status} {json.dumps(body, ensure_ascii=False)[:300]}")

    def read_document(self, brain_path):
        """Return (document, etag, content) for a brain-relative path."""
        status, body = self._request(
            "get",
            f"/v1/brains/{self.brain_id}/documents/content?path={urllib.parse.quote(brain_path, safe='')}",
        )
        if status != 200:
            raise RuntimeError(f"read {brain_path} failed: HTTP {status} {json.dumps(body, ensure_ascii=False)[:300]}")
        return body.get("document") or {}, body.get("etag") or "", body.get("content") or ""

    def trash_document(self, brain_path):
        """Move one document to the brain trash (soft delete, recoverable)."""
        status, body = self._request(
            "get",
            f"/v1/brains/{self.brain_id}/documents/lookup?path={urllib.parse.quote(brain_path, safe='')}",
        )
        if status == 404:
            return "absent"
        if status != 200:
            raise RuntimeError(f"lookup {brain_path} failed: HTTP {status}")
        status, deleted = self._request("delete", f"/v1/brains/{self.brain_id}/documents/{body['id']}")
        if status != 200:
            raise RuntimeError(f"trash {brain_path} failed: HTTP {status} {json.dumps(deleted, ensure_ascii=False)[:300]}")
        return "trashed"

    def replace_document(self, brain_path, content, summary):
        """Replace one document's content through the versioned write API."""
        document, etag, _current = self.read_document(brain_path)
        document_id = document.get("id")
        if not document_id or not etag:
            raise RuntimeError(f"replace {brain_path}: missing document id or etag")
        status, body = self._request(
            "post",
            f"/v1/brains/{self.brain_id}/documents/{document_id}/content/write",
            {"content": content, "mode": "replace", "ifMatch": etag, "summary": summary},
        )
        if status != 200:
            raise RuntimeError(f"replace {brain_path} failed: HTTP {status} {json.dumps(body, ensure_ascii=False)[:300]}")
        return "replaced"

    def list_documents(self, path_prefixes):
        """List brain documents under any of the given path prefixes."""
        items = []
        cursor = None
        while True:
            query = {"limit": "100"}
            if cursor:
                query["cursor"] = cursor
            status, body = self._request(
                "get", f"/v1/brains/{self.brain_id}/space/documents?{urllib.parse.urlencode(query)}"
            )
            if status != 200:
                raise RuntimeError(f"list documents failed: HTTP {status} {json.dumps(body, ensure_ascii=False)[:300]}")
            for item in body.get("items", []):
                if any(item.get("path", "").startswith(prefix) for prefix in path_prefixes):
                    items.append(item)
            cursor = body.get("nextCursor")
            if not cursor:
                return items

    def read_document_by_id(self, document_id):
        status, body = self._request("get", f"/v1/brains/{self.brain_id}/documents/{document_id}/content")
        if status != 200:
            raise RuntimeError(f"read document {document_id} failed: HTTP {status}")
        return body.get("content") or ""


def read_transcript(path):
    with open(path, encoding="utf-8") as transcript_file:
        text = transcript_file.read()
    if len(text) > TRANSCRIPT_MAX_CHARS:
        text = text[:TRANSCRIPT_MAX_CHARS] + f"\n……（逐字稿過長，僅保留前 {TRANSCRIPT_MAX_CHARS} 字）"
    return text


def relative_media_path(media_dir, path):
    return os.path.relpath(path, media_dir).replace(os.sep, "/")


def publish_meetings(args, brain, project_pairs):
    """Summarize and publish one document per meeting transcript."""
    project_map = {code: full for code, full in project_pairs}
    transcripts = find_transcripts(args.media_dir)
    if args.only:
        transcripts = {ts: path for ts, path in transcripts.items() if ts == args.only}
        if not transcripts:
            raise SystemExit(f"no transcript matches --only {args.only}")
    if args.limit is not None:
        transcripts = dict(list(transcripts.items())[: args.limit])
    print(f"{len(transcripts)} meeting(s) to summarize (model {args.model})", flush=True)
    failures = []
    published = {"created": 0, "exists": 0, "replaced": 0, "skipped_dry": 0}
    for index, (timestamp, transcript_path) in enumerate(transcripts.items(), start=1):
        brain_path = meeting_doc_path(timestamp)
        audio_paths = [relative_media_path(args.media_dir, p) for p in find_audio_files(args.media_dir, timestamp)]
        transcript_rel = relative_media_path(args.media_dir, transcript_path)
        print(f"[{index}/{len(transcripts)}] {timestamp} -> {brain_path}", flush=True)
        try:
            exists = False
            if not args.dry_run:
                exists = brain.document_exists(brain_path)
                if exists and not args.rewrite:
                    print("  exists, skipped", flush=True)
                    published["exists"] += 1
                    continue
            prompt = build_meeting_prompt(read_transcript(transcript_path), project_pairs)
            reply = llm_complete(args.lemonade_url, args.model, SYSTEM_PROMPT, prompt)
            analysis = extract_json(reply)
            _guess, _review, content = render_meeting_doc(timestamp, analysis, project_map, audio_paths, transcript_rel)
            if args.dry_run:
                print(f"  --- dry-run preview of {brain_path} ---", flush=True)
                print("\n".join(content.splitlines()[:18]), flush=True)
                published["skipped_dry"] += 1
                continue
            summary = f"kb-backfill 會議摘要 {timestamp[0:4]}-{timestamp[4:6]}-{timestamp[6:8]} {timestamp[9:11]}:{timestamp[11:13]}"
            if exists and args.rewrite:
                outcome = brain.replace_document(brain_path, content, summary)
            else:
                outcome = brain.create_document(brain_path, content, summary)
            published[outcome] = published.get(outcome, 0) + 1
            print(f"  {outcome}", flush=True)
        except (RuntimeError, ValueError, json.JSONDecodeError, OSError) as error:
            print(f"  FAILED {timestamp}: {error}", flush=True)
            failures.append(timestamp)
            continue
    print(f"done: {published}; failures: {len(failures)}", flush=True)
    if failures:
        print("failed meetings: " + ", ".join(failures), flush=True)
        return 1
    return 0


def publish_chats(args, brain, project_pairs):
    """Summarize and publish one document per chat day with Joe involvement."""
    project_map = {code: full for code, full in project_pairs}
    days = find_chat_days(args.media_dir)
    if args.only:
        days = {date: files for date, files in days.items() if date == args.only}
        if not days:
            raise SystemExit(f"no chat day matches --only {args.only}")
    if args.limit is not None:
        days = dict(list(days.items())[: args.limit])
    print(f"{len(days)} chat day(s) to summarize (model {args.model}, Joe-centric)", flush=True)
    failures = []
    published = {"created": 0, "exists": 0, "replaced": 0, "trashed": 0, "no_joe": 0, "skipped_dry": 0}
    dropped_total = 0
    for index, (date, chat_files) in enumerate(days.items(), start=1):
        brain_path = chat_doc_path(date)
        try:
            qualifying, dropped = filter_qualifying_chats(chat_files)
            dropped_total += dropped
            print(
                f"[{index}/{len(days)}] {date} ({len(qualifying)} Joe chats, {dropped} skipped) -> {brain_path}",
                flush=True,
            )
            if not qualifying:
                if not args.dry_run:
                    outcome = brain.trash_document(brain_path)
                    published[outcome] = published.get(outcome, 0) + 1
                    print(f"  no Joe chats: {outcome}", flush=True)
                else:
                    published["no_joe"] += 1
                    print("  no Joe chats: no doc (dry-run)", flush=True)
                continue
            exists = False
            if not args.dry_run:
                exists = brain.document_exists(brain_path)
                if exists and not args.rewrite:
                    print("  exists, skipped", flush=True)
                    published["exists"] += 1
                    continue
            payload = build_day_payload(date, qualifying)
            prompt = build_chat_prompt(payload, project_pairs)
            reply = llm_complete(args.lemonade_url, args.model, SYSTEM_PROMPT, prompt)
            reply_items = extract_json(reply, expect_list=True)
            if not isinstance(reply_items, list):
                raise ValueError("reply is not a JSON array")
            _guess, _review, content = render_chat_doc(date, chat_files, reply_items, project_map)
            if args.dry_run:
                print(f"  --- dry-run preview of {brain_path} ---", flush=True)
                print("\n".join(content.splitlines()[:24]), flush=True)
                published["skipped_dry"] += 1
                continue
            summary = f"kb-backfill 聊天摘要 {date}"
            if exists and args.rewrite:
                outcome = brain.replace_document(brain_path, content, summary)
            else:
                outcome = brain.create_document(brain_path, content, summary)
            published[outcome] = published.get(outcome, 0) + 1
            print(f"  {outcome}", flush=True)
        except (RuntimeError, ValueError, json.JSONDecodeError, OSError) as error:
            print(f"  FAILED {date}: {error}", flush=True)
            failures.append(date)
            continue
    print(f"chats dropped (no Joe involvement): {dropped_total}", flush=True)
    print(f"done: {published}; failures: {len(failures)}", flush=True)
    if failures:
        print("failed days: " + ", ".join(failures), flush=True)
        return 1
    return 0


def sweep(args, brain):
    """Scan every published backfill document for financial-figure patterns."""
    prefixes = (f"{BRAIN_ROOT}/meetings/", f"{BRAIN_ROOT}/chats/")
    documents = brain.list_documents(prefixes)
    print(f"sweeping {len(documents)} document(s) under {BRAIN_ROOT}/meetings|chats", flush=True)
    hits_total = 0
    for document in documents:
        content = brain.read_document_by_id(document["id"])
        doc_hits = []
        for line_number, line in enumerate(content.splitlines(), start=1):
            for pattern_name, pattern in SWEEP_RES:
                if pattern.search(line):
                    doc_hits.append((pattern_name, line_number, line.strip()[:160]))
        if doc_hits:
            hits_total += len(doc_hits)
            print(f"HITS {document['path']}", flush=True)
            for pattern_name, line_number, line_text in doc_hits[:10]:
                print(f"  [{pattern_name}] line {line_number}: {line_text}", flush=True)
            if len(doc_hits) > 10:
                print(f"  ... and {len(doc_hits) - 10} more", flush=True)
    print(f"sweep done: {hits_total} finding(s) across {len(documents)} document(s)", flush=True)
    return 1 if hits_total else 0


def main(argv=None):
    args = parse_args(argv)
    config_path = os.path.join(args.media_dir, "config.toml")
    project_pairs = load_project_codes(config_path)
    print(f"project codes: {', '.join(code for code, _ in project_pairs)}", flush=True)
    brain = Brain(args.base_url, args.brain_id, insecure=args.insecure)
    if args.target == "meetings":
        return publish_meetings(args, brain, project_pairs)
    if args.target == "chats":
        return publish_chats(args, brain, project_pairs)
    return sweep(args, brain)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
