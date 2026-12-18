#!/usr/bin/env python3
"""Nightly summaries producer for the Meeting & Conversation brain section.

For a target day (default: yesterday, Asia/Hong_Kong) plus a short lookback
window, it builds a deterministic work plan from the archived sources and
completes it:

- Meetings (media/audio/YYYY/MM/DD/<ts>_*_{mic,loopback}.wav grouped by
  timestamp, media/transcripts/<ts>.txt): a meeting with a transcript gets a
  summary page written by the opencode agent in the openknowledge container
  (same supervision pattern as project-assistant-daily.sh); a meeting whose
  transcript does not exist yet gets an honest "無逐字稿" placeholder page
  written directly by this script. A placeholder is upgraded to a real
  summary once the transcript appears - never fabricated content.
- Chats (media/chats/YYYY/MM/DD/*.json archives): one daily page per chat
  day, written by the agent from script-built message digests.

Idempotent: pages that already exist (and are valid) are never rewritten, so
rerunning the same day does not duplicate writes. Staged inputs live under
<brain>/.summaries-inbox/<day>/ (gitignored, atomically overwritten per run).

Exit contract: 0 = plan complete (or nothing to do); 2 = usage; 3 = agent
turns unfinished within their attempts/deadline; 4 = agent reported a
failure. Logs: ~/.local/state/summaries/run-<timestamp>.log

Called by the nightly-chain flow's summaries trigger mode (issue #150);
manual backfill: summaries_daily.py YYYY-MM-DD. Deployment: copy to
~/.local/bin on the devbox (canonical copy: scripts/summaries_daily.py).
"""

from __future__ import annotations

import fcntl
import html
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from datetime import date, datetime, timedelta
from pathlib import Path
from zoneinfo import ZoneInfo

HKT = ZoneInfo("Asia/Hong_Kong")

MEDIA_ROOT_DEFAULT = Path.home() / "activity-server-data"
BRAIN_ROOT_DEFAULT = Path("/srv/openknowledge/brain")
SECTION = "Meeting & Conversation"
INBOX_DIRNAME = ".summaries-inbox"
LOOKBACK_DAYS = 2
TURN_ATTEMPTS = 2
TURN_TIMEOUT_SECONDS = 20 * 60
HOST_GUARD_EXTRA_SECONDS = 10 * 60
RUN_DEADLINE_SECONDS = 100 * 60
GATEWAY_CONTAINER = "openknowledge"
MARK_DONE = "SUMMARY-DONE"
MARK_STOP = "SUMMARIES-STOPPED"

TIMESTAMP_LENGTH = len("YYYYMMDDTHHMMSS")
TRANSCRIPT_TS_RE = re.compile(r"^\d{8}T\d{6}$")
FRONTMATTER_RE = re.compile(r"\A---\s*\n(.*?)\n---", re.DOTALL)
PLACEHOLDER_FLAG = "transcript_pending: true"

STATE_DIR = Path.home() / ".local" / "state" / "summaries"

PAGE_SPEC = """\
# Meeting & Conversation 頁面格式規範（summaries 產生器）

只用來源內容寫頁：不得虛構參與者、決定、待辦或主題；無法辨認就照實寫「（無法辨認）」或「待定」。日期一律香港時間。

## 會議頁（type: meeting）

Frontmatter（YAML）：

```
---
date: "<YYYY-MM-DDTHH:MM:SS+08:00>"
type: meeting
project_guess: "<專案代碼逗號分隔，不確定就留空>"
project_confidence: <0-1 小數>
needs_review: true
source_audio:
  - "<每個錄音檔的相對路徑，照 sources.txt 原樣列出>"
source_transcript: "<逐字稿相對路徑，照 sources.txt 原樣>"
---
```

內文（標題自行從內容概括，一行）：

```
# <會議內容概括標題>

- **日期時間**：<YYYY-MM-DD HH:MM>（香港時間）
- **專案代碼**：<待定（理由；候選：代碼、代碼）或代碼> ｜ **歸檔信心**：<0-1>
- **參與者**：<可從內容辨認才寫名字，否則（無法辨認）>
- **來源錄音**：<每個路徑，反引號包住，頓號分隔>
- **來源逐字稿**：`<路徑>`

## 關鍵決定

- <逐字稿中實際作出的決定；沒有就寫「逐字稿中沒有明確決定」>

## 待辦事項

- <逐字稿中實際提到的後續工作；沒有就寫「逐字稿中沒有提到待辦」>
```

project_guess 可參考 /brain/Project/ 資料夾名稱內的專案代碼；不確定就留空、信心寫低。needs_review 永遠 true。

## 聊天日頁（type: chat）

Frontmatter（YAML）：

```
---
date: "<YYYY-MM-DD>"
type: chat
project_guess: "<同上>"
project_confidence: <0-1>
needs_review: true
source_chat: "media/chats/<YYYY>/<MM>/<DD>"
---
```

內文：

```
# Teams 聊天摘要 — <YYYY-MM-DD>

- **專案代碼**：<同上格式> ｜ **歸檔信心**：<0-1>
- **來源**：`media/chats/<YYYY>/<MM>/<DD>`（共 <N> 個聊天<，已略過 <M> 個與我無關的對話，如有>）

| 聊天 | 當日主題 | 專案判斷 | 信心 |
|---|---|---|---|
| <聊天主題或（無主題 短id）> | <該聊天當天實際談到的內容概括> | <待定（候選）或代碼> | <0-1> |
```

每個聊天 digest 對應表格一行。與工作無關的寒暄聊天也要列入，主題如實寫「寒暄，與工作內容無關」。
"""


@dataclass
class MeetingSource:
    timestamp: str
    audio_paths: list[str] = field(default_factory=list)
    transcript_path: str | None = None


@dataclass
class PlanItem:
    action: str
    day: date
    detail: str


def resolve_day(arg: str | None, now: datetime) -> date:
    if arg is None:
        return (now - timedelta(days=1)).date()
    try:
        return datetime.strptime(arg, "%Y-%m-%d").date()
    except ValueError:
        raise SystemExit(2) from None


def meeting_day_dir(media_root: Path, day: date) -> Path:
    return media_root / "media" / "audio" / f"{day:%Y}" / f"{day:%m}" / f"{day:%d}"


def discover_meetings(media_root: Path, day: date) -> dict[str, MeetingSource]:
    """Group the day's meeting WAVs by timestamp and attach transcripts."""
    meetings: dict[str, MeetingSource] = {}
    audio_dir = meeting_day_dir(media_root, day)
    if audio_dir.is_dir():
        for wav in sorted(audio_dir.glob("*.wav")):
            stem = wav.stem
            channel = stem.rsplit("_", 1)[-1]
            timestamp = stem[:TIMESTAMP_LENGTH]
            if channel not in ("mic", "loopback") or not TRANSCRIPT_TS_RE.match(timestamp):
                continue
            rel = wav.relative_to(media_root).as_posix()
            source = meetings.setdefault(timestamp, MeetingSource(timestamp=timestamp))
            source.audio_paths.append(rel)
    transcripts_dir = media_root / "media" / "transcripts"
    if transcripts_dir.is_dir():
        for transcript in sorted(transcripts_dir.glob("*.txt")):
            timestamp = transcript.stem
            if not TRANSCRIPT_TS_RE.match(timestamp):
                continue
            if datetime.strptime(timestamp, "%Y%m%dT%H%M%S").date() != day:
                continue
            source = meetings.setdefault(timestamp, MeetingSource(timestamp=timestamp))
            source.transcript_path = transcript.relative_to(media_root).as_posix()
    return dict(sorted(meetings.items()))


def meeting_datetime(timestamp: str) -> datetime:
    return datetime.strptime(timestamp, "%Y%m%dT%H%M%S").replace(tzinfo=HKT)


def meeting_page_path(brain_root: Path, timestamp: str) -> Path:
    moment = meeting_datetime(timestamp)
    return (
        brain_root
        / SECTION
        / "meetings"
        / f"{moment:%Y}"
        / f"{moment:%m}"
        / f"{moment:%Y-%m-%d}-{timestamp[9:]}.md"
    )


def chats_page_path(brain_root: Path, day: date) -> Path:
    return brain_root / SECTION / "chats" / f"{day:%Y}" / f"{day:%m}" / f"{day.isoformat()}.md"


def chat_archive_dir(media_root: Path, day: date) -> Path:
    return media_root / "media" / "chats" / f"{day:%Y}" / f"{day:%m}" / f"{day:%d}"


def chat_archives(media_root: Path, day: date) -> list[Path]:
    archive_dir = chat_archive_dir(media_root, day)
    if not archive_dir.is_dir():
        return []
    return sorted(archive_dir.glob("*.json"))


def page_frontmatter(page: Path) -> str:
    try:
        text = page.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        return ""
    match = FRONTMATTER_RE.match(text)
    return match.group(1) if match else ""


def is_placeholder(page: Path) -> bool:
    return PLACEHOLDER_FLAG in page_frontmatter(page)


def is_valid_page(page: Path, expected_type: str, expected_date: str) -> bool:
    frontmatter = page_frontmatter(page)
    if not frontmatter:
        return False
    if PLACEHOLDER_FLAG in frontmatter:
        return False
    if not re.search(rf"^type:\s*{re.escape(expected_type)}\s*$", frontmatter, re.MULTILINE):
        return False
    if not re.search(rf'^date:\s*"?{re.escape(expected_date)}', frontmatter, re.MULTILINE):
        return False
    try:
        return len(page.read_text(encoding="utf-8")) > 200
    except (OSError, UnicodeDecodeError):
        return False


def write_atomic(target: Path, content: str) -> None:
    target.parent.mkdir(parents=True, exist_ok=True)
    handle, part_name = tempfile.mkstemp(dir=target.parent, suffix=".part")
    with os.fdopen(handle, "w", encoding="utf-8") as part_file:
        part_file.write(content)
    os.replace(part_name, target)


def placeholder_page(meeting: MeetingSource) -> str:
    moment = meeting_datetime(meeting.timestamp)
    audio_lines = "".join(f'  - "{path}"\n' for path in meeting.audio_paths)
    audio_field = f"source_audio:\n{audio_lines}" if meeting.audio_paths else ""
    audio_bullet = ""
    if meeting.audio_paths:
        links = "、".join(f"`{path}`" for path in meeting.audio_paths)
        audio_bullet = f"- **來源錄音**：{links}\n"
    return (
        "---\n"
        f'date: "{moment:%Y-%m-%dT%H:%M:%S+08:00}"\n'
        "type: meeting\n"
        "needs_review: true\n"
        f"{PLACEHOLDER_FLAG}\n"
        f"{audio_field}"
        "---\n"
        "\n"
        f"# 會議 {moment:%Y-%m-%d %H:%M} — 無逐字稿\n"
        "\n"
        f"- **日期時間**：{moment:%Y-%m-%d %H:%M}（香港時間）\n"
        "- **狀態**：無逐字稿。錄音已歸檔，逐字稿尚未產生；本頁如實標記，"
        "待逐字稿出現後由總結產生器（summaries_daily.py）重跑補寫真正總結。\n"
        f"{audio_bullet}"
    )


def strip_html(content: str) -> str:
    text = re.sub(r"<br\s*/?>", "\n", content)
    text = re.sub(r"</p>\s*<p[^>]*>", "\n", text)
    text = re.sub(r"<[^>]+>", "", text)
    text = html.unescape(text)
    return text.strip()


def message_sender(message: dict) -> str:
    sender = message.get("from") or {}
    if isinstance(sender, dict):
        user = sender.get("user") or {}
        if isinstance(user, dict) and user.get("displayName"):
            return user["displayName"]
        application = sender.get("application") or {}
        if isinstance(application, dict) and application.get("displayName"):
            return application["displayName"]
    return "（未知）"


def digest_chat(archive: Path) -> str:
    """One chat archive -> readable transcript-style digest (HKT times)."""
    with archive.open(encoding="utf-8") as archive_file:
        payload = json.load(archive_file)
    short_id = archive.stem.rsplit(".", 1)[-1]
    topic = payload.get("topic") or f"（無主題 {short_id}）"
    lines = [f"# 聊天：{topic}", ""]
    messages = [m for m in payload.get("data", []) if m.get("messageType") == "message"]
    messages.sort(key=lambda m: m.get("createdDateTime") or "")
    for message in messages:
        created = message.get("createdDateTime") or ""
        try:
            moment = datetime.fromisoformat(created.replace("Z", "+00:00")).astimezone(HKT)
            stamp = f"{moment:%H:%M}"
        except ValueError:
            stamp = "??:??"
        body = (message.get("body") or {}).get("content") or ""
        text = strip_html(body) if isinstance(body, str) else ""
        if not text:
            continue
        lines.append(f"[{stamp}] {message_sender(message)}: {text}")
    return "\n".join(lines) + "\n"


def ensure_gitignore(brain_root: Path) -> None:
    gitignore = brain_root / ".gitignore"
    try:
        existing = gitignore.read_text(encoding="utf-8")
    except OSError:
        existing = ""
    if ".summaries-inbox/" not in existing:
        write_atomic(gitignore, existing.rstrip("\n") + "\n# summaries producer staging (scripts/summaries_daily.py)\n.summaries-inbox/\n")


def stage_inbox(
    brain_root: Path, day: date, media_root: Path,
    meetings: dict[str, MeetingSource], archives: list[Path],
) -> Path:
    inbox = brain_root / INBOX_DIRNAME / day.isoformat()
    (inbox / "out").mkdir(parents=True, exist_ok=True)
    write_atomic(inbox / "PAGE-SPEC.md", PAGE_SPEC)
    for meeting in meetings.values():
        if not meeting.transcript_path:
            continue
        transcript = media_root / meeting.transcript_path
        write_atomic(inbox / f"meeting-{meeting.timestamp}.transcript.txt", transcript.read_text(encoding="utf-8"))
        sources = [f"source_transcript: {meeting.transcript_path}"]
        sources += [f"source_audio: {path}" for path in meeting.audio_paths]
        write_atomic(inbox / f"meeting-{meeting.timestamp}.sources.txt", "\n".join(sources) + "\n")
    for index, archive in enumerate(archives, start=1):
        write_atomic(inbox / f"chat-{index:02d}.txt", digest_chat(archive))
    return inbox


def meeting_turn_prompt(inbox: Path, day: date, timestamp: str) -> str:
    return (
        f"排程總結產生器 turn：會議 {timestamp}（{day.isoformat()}）。"
        f"讀取 {inbox}/meeting-{timestamp}.transcript.txt（逐字稿全文）與 "
        f"{inbox}/meeting-{timestamp}.sources.txt（來源路徑），嚴格按照 {inbox}/PAGE-SPEC.md 的會議頁格式，"
        f"把總結頁寫到 {inbox}/out/meeting-{timestamp}.page.md。"
        "只根據逐字稿內容總結：不得虛構參與者、決定或待辦；無法辨認就寫（無法辨認）或待定。"
        "若頁面本身已存在（本是無逐字稿的佔頁）且已填 project_guess／project_confidence，"
        "新頁 frontmatter 必須保留那些原值，不得清掉。"
        f"直接做，不要描述步驟。寫完後，回覆以一行 {MARK_DONE} 結束；"
        f"若無法完成，回覆以一行 {MARK_STOP} 加原因結束。"
    )


def chats_turn_prompt(inbox: Path, day: date, digests: list[str]) -> str:
    listed = "、".join(digests)
    return (
        f"排程總結產生器 turn：{day.isoformat()} 的 Teams 聊天日頁。"
        f"讀取 {inbox}/ 下的全部聊天 digest（{listed}），嚴格按照 {inbox}/PAGE-SPEC.md 的聊天日頁格式，"
        f"把該日一頁的聊天摘要寫到 {inbox}/out/chats.page.md。"
        "每個聊天 digest 對應表格一行；只根據 digest 內容概括：不得虛構主題或判斷。"
        f"直接做，不要描述步驟。寫完後，回覆以一行 {MARK_DONE} 結束；"
        f"若無法完成，回覆以一行 {MARK_STOP} 加原因結束。"
    )


def log_tail(log_path: Path, lines: int = 200) -> str:
    try:
        return "\n".join(log_path.read_text(encoding="utf-8", errors="replace").splitlines()[-lines:])
    except OSError:
        return ""


def says_marker(log_path: Path, marker: str) -> bool:
    text = re.sub(r"\x1b\[[0-9;]*m", "", log_tail(log_path))
    return any(line.lstrip(" #*-").startswith(marker) for line in text.splitlines())


def run_agent_turn(title: str, prompt: str, log_path: Path) -> int:
    """One supervised opencode turn in the openknowledge container."""
    guard = TURN_TIMEOUT_SECONDS + HOST_GUARD_EXTRA_SECONDS
    command = [
        "timeout", "--kill-after=5m", f"{guard}s",
        "podman", "exec", "-w", "/brain", GATEWAY_CONTAINER,
        "timeout", "--kill-after=2m", f"{TURN_TIMEOUT_SECONDS // 60}m",
        "opencode", "run", "--title", title, prompt,
    ]
    with log_path.open("a", encoding="utf-8") as log_file:
        result = subprocess.run(command, stdout=log_file, stderr=log_file, check=False)
    return result.returncode


def complete_turn(
    label: str, title: str, prompt: str, out_path: Path, expected_type: str,
    expected_date: str, final_path: Path, log_path: Path, deadline: float,
) -> bool:
    """Run the agent turn until its output page is valid or attempts run out."""
    for attempt in range(1, TURN_ATTEMPTS + 1):
        if time.monotonic() >= deadline:
            print(f"=== {label}: run deadline reached before attempt {attempt}", file=sys.stderr, flush=True)
            return False
        print(f"--- {label} attempt {attempt} {datetime.now(HKT).isoformat()}", file=sys.stderr, flush=True)
        run_agent_turn(title, prompt, log_path)
        if is_valid_page(out_path, expected_type, expected_date):
            write_atomic(final_path, out_path.read_text(encoding="utf-8"))
            print(f"=== {label} done (attempt {attempt})", file=sys.stderr, flush=True)
            return True
        if final_path.exists() and is_valid_page(final_path, expected_type, expected_date):
            print(f"=== {label} done (agent wrote the final page directly; adopted)", file=sys.stderr, flush=True)
            return True
        if says_marker(log_path, MARK_STOP):
            print(f"=== {label} stopped by agent (attempt {attempt})", file=sys.stderr, flush=True)
            return False
    print(f"=== {label} unfinished after {TURN_ATTEMPTS} attempts (log: {log_path})", file=sys.stderr, flush=True)
    return False


def build_plan(
    brain_root: Path, media_root: Path, days: list[date],
) -> tuple[list[PlanItem], dict[date, dict[str, MeetingSource]], dict[date, list[Path]]]:
    items: list[PlanItem] = []
    meetings_by_day: dict[date, dict[str, MeetingSource]] = {}
    archives_by_day: dict[date, list[Path]] = {}
    for day in days:
        meetings = discover_meetings(media_root, day)
        meetings_by_day[day] = meetings
        archives = chat_archives(media_root, day)
        archives_by_day[day] = archives
        for timestamp, meeting in meetings.items():
            page = meeting_page_path(brain_root, timestamp)
            if page.exists():
                if is_placeholder(page) and meeting.transcript_path:
                    items.append(PlanItem("meeting-upgrade", day, timestamp))
                continue
            if meeting.transcript_path:
                items.append(PlanItem("meeting-summarize", day, timestamp))
            elif meeting.audio_paths:
                items.append(PlanItem("meeting-placeholder", day, timestamp))
        if archives and not chats_page_path(brain_root, day).exists():
            items.append(PlanItem("chats-page", day, str(len(archives))))
    return items, meetings_by_day, archives_by_day


def execute_plan(
    items: list[PlanItem],
    meetings_by_day: dict[date, dict[str, MeetingSource]],
    archives_by_day: dict[date, list[Path]],
    brain_root: Path,
    media_root: Path,
    log_path: Path,
) -> int:
    deadline = time.monotonic() + RUN_DEADLINE_SECONDS
    stamp = datetime.now(HKT).strftime("%H%M%S")
    items_by_day: dict[date, list[PlanItem]] = {}
    for item in items:
        items_by_day.setdefault(item.day, []).append(item)
    for day, day_items in items_by_day.items():
        meetings = meetings_by_day[day]
        archives = archives_by_day[day]
        inbox = None
        if any(item.action != "meeting-placeholder" for item in day_items):
            inbox = stage_inbox(brain_root, day, media_root, meetings, archives)
        for item in day_items:
            if item.action == "meeting-placeholder":
                write_atomic(
                    meeting_page_path(brain_root, item.detail),
                    placeholder_page(meetings[item.detail]),
                )
                print(f"placeholder page written for {item.detail} ({day})", file=sys.stderr, flush=True)
                continue
            if item.action in ("meeting-summarize", "meeting-upgrade"):
                meeting = meetings[item.detail]
                if not meeting.transcript_path:
                    print(f"meeting {item.detail}: transcript vanished, skipped", file=sys.stderr, flush=True)
                    continue
                moment = meeting_datetime(item.detail)
                ok = complete_turn(
                    label=f"meeting-{item.detail}",
                    title=f"summaries meeting {item.detail} {stamp}",
                    prompt=meeting_turn_prompt(inbox, day, item.detail),
                    out_path=inbox / "out" / f"meeting-{item.detail}.page.md",
                    expected_type="meeting",
                    expected_date=f"{moment:%Y-%m-%dT%H:%M:%S+08:00}",
                    final_path=meeting_page_path(brain_root, item.detail),
                    log_path=log_path,
                    deadline=deadline,
                )
            else:
                digests = [path.name for path in sorted(inbox.glob("chat-*.txt"))]
                ok = complete_turn(
                    label=f"chats-{day}",
                    title=f"summaries chats {day.isoformat()} {stamp}",
                    prompt=chats_turn_prompt(inbox, day, digests),
                    out_path=inbox / "out" / "chats.page.md",
                    expected_type="chat",
                    expected_date=day.isoformat(),
                    final_path=chats_page_path(brain_root, day),
                    log_path=log_path,
                    deadline=deadline,
                )
            if not ok:
                return 4 if says_marker(log_path, MARK_STOP) else 3
    return 0


def log_path_for_run() -> Path:
    STATE_DIR.mkdir(parents=True, exist_ok=True)
    return STATE_DIR / f"run-{datetime.now(HKT):%Y%m%d-%H%M%S}.log"


def main(argv: list[str]) -> int:
    day_arg: str | None = None
    media_root = MEDIA_ROOT_DEFAULT
    brain_root = BRAIN_ROOT_DEFAULT
    plan_only = False
    index = 0
    while index < len(argv):
        arg = argv[index]
        if arg == "--plan":
            plan_only = True
        elif arg in ("--media-root", "--brain-root"):
            index += 1
            if index >= len(argv):
                print(f"usage: {arg} needs a directory", file=sys.stderr)
                return 2
            if arg == "--media-root":
                media_root = Path(argv[index])
            else:
                brain_root = Path(argv[index])
        elif day_arg is None:
            day_arg = arg
        else:
            print(f"usage: unexpected argument {arg!r}", file=sys.stderr)
            return 2
        index += 1
    day = resolve_day(day_arg, datetime.now(HKT))
    days = [day - timedelta(offset) for offset in range(LOOKBACK_DAYS + 1)]

    items, meetings_by_day, archives_by_day = build_plan(brain_root, media_root, days)
    if plan_only:
        for item in items:
            print(f"plan: {item.action} {item.day} {item.detail}")
        if not items:
            print(f"plan: nothing to do for {day} (lookback {LOOKBACK_DAYS}d)")
        return 0
    if not items:
        print(f"nothing to do for {day} (lookback {LOOKBACK_DAYS}d)", file=sys.stderr, flush=True)
        return 0

    STATE_DIR.mkdir(parents=True, exist_ok=True)
    with (STATE_DIR / "lock").open("w") as lock_file:
        try:
            fcntl.flock(lock_file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            print("another summaries run is in progress; exiting", file=sys.stderr, flush=True)
            return 0
        ensure_gitignore(brain_root)
        log_path = log_path_for_run()
        with log_path.open("a", encoding="utf-8") as log_file:
            print(f"start {datetime.now(HKT).isoformat()} day={day} items={len(items)}", file=log_file, flush=True)
            result = execute_plan(items, meetings_by_day, archives_by_day, brain_root, media_root, log_path)
            print(f"end {datetime.now(HKT).isoformat()} result={result}", file=log_file, flush=True)
        return result


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
