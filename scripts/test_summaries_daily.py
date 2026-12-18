"""Unit tests for the summaries producer's plan/verify logic (issue #150).

Run on the devbox (stdlib only, POSIX flock):
    python3 -m unittest test_summaries_daily -v
"""

from __future__ import annotations

import json
import tempfile
import unittest
from datetime import date, datetime
from pathlib import Path
from unittest import mock

import summaries_daily as sd

DAY = date(2026, 12, 16)
MEETING_TS = "20261216T100000"
MEETING_ISO = "2026-12-16T10:00:00+08:00"


def make_fixture(root: Path) -> tuple[Path, Path]:
    media = root / "media-root"
    brain = root / "brain"
    audio_dir = media / "media" / "audio" / "2026" / "12" / "16"
    audio_dir.mkdir(parents=True)
    for channel in ("mic", "loopback"):
        (audio_dir / f"{MEETING_TS}_auto_ms-teams_{channel}.wav").write_bytes(b"wav")
    (audio_dir / f"20261216T150000_auto_ms-teams_mic.wav").write_bytes(b"wav")
    (audio_dir / "stray.wav").write_bytes(b"wav")
    transcripts = media / "media" / "transcripts"
    transcripts.mkdir(parents=True)
    (transcripts / f"{MEETING_TS}.txt").write_text("[00:00:01] [mic] hello world\n", encoding="utf-8")
    (transcripts / "20261217T090000.txt").write_text("other day\n", encoding="utf-8")
    chats_dir = media / "media" / "chats" / "2026" / "12" / "16"
    chats_dir.mkdir(parents=True)
    (chats_dir / "19_x_thread.v2.abcdef.json").write_text(
        json.dumps(
            {
                "chatid": "19:x@unq.gbl.spaces",
                "topic": None,
                "date": "2026-12-16",
                "data": [
                    {
                        "messageType": "message",
                        "createdDateTime": "2026-12-16T09:37:53.931Z",
                        "from": {"user": {"displayName": "Joe Chow"}},
                        "body": {"contentType": "html", "content": "<p>did you do <b>any</b> support?</p>"},
                    },
                    {
                        "messageType": "systemEventMessage",
                        "createdDateTime": "2026-12-16T09:38:00.000Z",
                        "body": {"content": "added a member"},
                    },
                ],
            }
        ),
        encoding="utf-8",
    )
    (brain / sd.SECTION).mkdir(parents=True)
    (brain / ".gitignore").write_text("*.swp\n", encoding="utf-8")
    return media, brain


def valid_meeting_page() -> str:
    return (
        "---\n"
        f'date: "{MEETING_ISO}"\n'
        "type: meeting\n"
        "needs_review: true\n"
        'source_transcript: "media/transcripts/20261216T100000.txt"\n'
        "---\n"
        "\n"
        "# A meeting about something\n"
        "\n"
        "- body content long enough to pass the validator\n" * 3
    )


def valid_chats_page() -> str:
    return (
        "---\n"
        'date: "2026-12-16"\n'
        "type: chat\n"
        "needs_review: true\n"
        "---\n"
        "\n"
        "# Teams 聊天摘要 — 2026-12-16\n"
        "\n"
        "- **專案代碼**：待定 ｜ **歸檔信心**：0.20\n"
        "- **來源**：`media/chats/2026/12/16`（共 1 個聊天）\n"
        "\n"
        "| 聊天 | 當日主題 | 專案判斷 | 信心 |\n"
        "|---|---|---|---|\n"
        "| （無主題 abcdef） | something real | 待定 | 0.3 |\n"
    )


class SummariesTestCase(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        root = Path(self._tmp.name)
        self.media, self.brain = make_fixture(root)
        self.state = root / "state"
        patcher = mock.patch.object(sd, "STATE_DIR", self.state)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.addCleanup(self._tmp.cleanup)

    def plan(self, day: date = DAY):
        items, meetings, archives = sd.build_plan(self.brain, self.media, [day])
        return items, meetings, archives


class TestDiscoverMeetings(SummariesTestCase):
    def test_groups_wavs_and_transcripts(self):
        meetings = sd.discover_meetings(self.media, DAY)
        self.assertEqual(sorted(meetings), ["20261216T100000", "20261216T150000"])
        first = meetings[MEETING_TS]
        self.assertEqual(len(first.audio_paths), 2)
        self.assertEqual(first.transcript_path, "media/transcripts/20261216T100000.txt")
        self.assertIsNone(meetings["20261216T150000"].transcript_path)

    def test_transcript_only_meeting(self):
        other_day = date(2026, 12, 17)
        meetings = sd.discover_meetings(self.media, other_day)
        self.assertEqual(list(meetings), ["20261217T090000"])
        self.assertEqual(meetings["20261217T090000"].audio_paths, [])

    def test_unexpected_filenames_ignored(self):
        meetings = sd.discover_meetings(self.media, DAY)
        self.assertNotIn("stray", meetings)
        self.assertEqual(len(meetings["20261216T150000"].audio_paths), 1)


class TestBuildPlan(SummariesTestCase):
    def test_fresh_day(self):
        items, _, _ = self.plan()
        self.assertEqual(
            [(item.action, item.detail) for item in items],
            [
                ("meeting-summarize", MEETING_TS),
                ("meeting-placeholder", "20261216T150000"),
                ("chats-page", "1"),
            ],
        )

    def test_existing_pages_skipped(self):
        page = sd.meeting_page_path(self.brain, MEETING_TS)
        page.parent.mkdir(parents=True, exist_ok=True)
        page.write_text(valid_meeting_page(), encoding="utf-8")
        sd.write_atomic(sd.chats_page_path(self.brain, DAY), valid_chats_page())
        items, _, _ = self.plan()
        self.assertEqual(
            [(item.action, item.detail) for item in items],
            [("meeting-placeholder", "20261216T150000")],
        )

    def test_placeholder_upgraded_when_transcript_appears(self):
        page = sd.meeting_page_path(self.brain, MEETING_TS)
        page.parent.mkdir(parents=True, exist_ok=True)
        meeting = sd.MeetingSource(timestamp=MEETING_TS, audio_paths=["media/audio/x.wav"])
        page.write_text(sd.placeholder_page(meeting), encoding="utf-8")
        items, _, _ = self.plan()
        self.assertIn(("meeting-upgrade", MEETING_TS), [(item.action, item.detail) for item in items])

    def test_placeholder_kept_without_transcript(self):
        page = sd.meeting_page_path(self.brain, "20261216T150000")
        page.parent.mkdir(parents=True, exist_ok=True)
        meeting = sd.MeetingSource(timestamp="20261216T150000", audio_paths=["media/audio/y.wav"])
        page.write_text(sd.placeholder_page(meeting), encoding="utf-8")
        items, _, _ = self.plan()
        self.assertEqual([item.action for item in items if "150000" in item.detail], [])


class TestPlaceholderPage(SummariesTestCase):
    def test_content_is_honest_marker(self):
        meeting = sd.MeetingSource(timestamp=MEETING_TS, audio_paths=["media/audio/2026/12/16/a.wav"])
        text = sd.placeholder_page(meeting)
        self.assertIn("無逐字稿", text)
        self.assertIn(sd.PLACEHOLDER_FLAG, text)
        self.assertIn('date: "2026-12-16T10:00:00+08:00"', text)
        self.assertIn('  - "media/audio/2026/12/16/a.wav"', text)
        self.assertNotIn("## 關鍵決定", text)

    def test_placeholder_is_not_a_valid_summary(self):
        meeting = sd.MeetingSource(timestamp=MEETING_TS)
        with tempfile.TemporaryDirectory() as tmp:
            page = Path(tmp) / "p.md"
            page.write_text(sd.placeholder_page(meeting), encoding="utf-8")
            self.assertFalse(sd.is_valid_page(page, "meeting", MEETING_ISO))
            self.assertTrue(sd.is_placeholder(page))


class TestIsValidPage(SummariesTestCase):
    def test_valid_meeting_page(self):
        with tempfile.TemporaryDirectory() as tmp:
            page = Path(tmp) / "p.md"
            page.write_text(valid_meeting_page(), encoding="utf-8")
            self.assertTrue(sd.is_valid_page(page, "meeting", MEETING_ISO))

    def test_unquoted_yaml_date_accepted(self):
        page_text = valid_meeting_page().replace(f'date: "{MEETING_ISO}"', f"date: {MEETING_ISO}")
        with tempfile.TemporaryDirectory() as tmp:
            page = Path(tmp) / "p.md"
            page.write_text(page_text, encoding="utf-8")
            self.assertTrue(sd.is_valid_page(page, "meeting", MEETING_ISO))

    def test_wrong_type_or_date_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            page = Path(tmp) / "p.md"
            page.write_text(valid_chats_page(), encoding="utf-8")
            self.assertFalse(sd.is_valid_page(page, "meeting", MEETING_ISO))
            self.assertFalse(sd.is_valid_page(page, "chat", "2026-12-17"))

    def test_missing_frontmatter_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            page = Path(tmp) / "p.md"
            page.write_text("just text, no frontmatter, " * 20, encoding="utf-8")
            self.assertFalse(sd.is_valid_page(page, "meeting", MEETING_ISO))


class TestDigestChat(SummariesTestCase):
    def test_digest_strips_html_and_converts_time(self):
        archive = sd.chat_archive_dir(self.media, DAY) / "19_x_thread.v2.abcdef.json"
        digest = sd.digest_chat(archive)
        self.assertIn("# 聊天：（無主題 abcdef）", digest)
        self.assertIn("[17:37] Joe Chow: did you do any support?", digest)
        self.assertNotIn("systemEventMessage", digest)
        self.assertNotIn("<p>", digest)


class TestEndToEndIdempotency(SummariesTestCase):
    def fake_turn(self, out_content_by_name):
        def fake_run_agent_turn(title, prompt, log_path):
            for name, content in out_content_by_name.items():
                target = self.brain / ".summaries-inbox" / "2026-12-16" / "out" / name
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text(content, encoding="utf-8")
            return 0

        return fake_run_agent_turn

    def run_main(self, plan_only: bool) -> int:
        args = [
            DAY.isoformat(),
            "--media-root", str(self.media),
            "--brain-root", str(self.brain),
        ]
        if plan_only:
            args.append("--plan")
        return sd.main(args)

    def test_second_run_makes_no_writes(self):
        outs = {
            f"meeting-{MEETING_TS}.page.md": valid_meeting_page(),
            "chats.page.md": valid_chats_page(),
        }
        with mock.patch.object(sd, "run_agent_turn", side_effect=self.fake_turn(outs)):
            self.assertEqual(self.run_main(plan_only=False), 0)
        self.assertTrue(sd.meeting_page_path(self.brain, MEETING_TS).exists())
        self.assertTrue(sd.chats_page_path(self.brain, DAY).exists())
        mtimes = {
            path: path.stat().st_mtime_ns
            for path in sorted((self.brain / sd.SECTION).rglob("*.md"))
        }
        with mock.patch.object(sd, "run_agent_turn", side_effect=self.fake_turn(outs)) as agent:
            self.assertEqual(self.run_main(plan_only=False), 0)
            agent.assert_not_called()
        self.assertEqual(
            {path: path.stat().st_mtime_ns for path in sorted((self.brain / sd.SECTION).rglob("*.md"))},
            mtimes,
        )

    def test_plan_only_writes_nothing(self):
        self.assertEqual(self.run_main(plan_only=True), 0)
        self.assertFalse((self.brain / ".summaries-inbox").exists())
        self.assertFalse(sd.meeting_page_path(self.brain, MEETING_TS).exists())
        self.assertEqual((self.brain / ".gitignore").read_text(encoding="utf-8"), "*.swp\n")

    def test_gitignore_appended_once(self):
        outs = {
            f"meeting-{MEETING_TS}.page.md": valid_meeting_page(),
            "chats.page.md": valid_chats_page(),
        }
        with mock.patch.object(sd, "run_agent_turn", side_effect=self.fake_turn(outs)):
            self.assertEqual(self.run_main(plan_only=False), 0)
        gitignore = (self.brain / ".gitignore").read_text(encoding="utf-8")
        self.assertEqual(gitignore.count(".summaries-inbox/"), 1)


class TestResolveDay(unittest.TestCase):
    def test_default_is_yesterday(self):
        now = datetime(2026, 12, 18, 0, 35, 0, tzinfo=sd.HKT)
        self.assertEqual(sd.resolve_day(None, now), date(2026, 12, 17))

    def test_bad_date_exits_usage(self):
        with self.assertRaises(SystemExit) as raised:
            sd.resolve_day("2026-13-99", datetime.now(sd.HKT))
        self.assertEqual(raised.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
