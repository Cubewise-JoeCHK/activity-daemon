# Nightly chain wiring (prefect-phase1, #146)

Trigger and completion signal for every leg of the nightly chain, verified
live on the devbox (2026-12-17/18). The flow that consumes this wiring is
`flows/nightly_chain.py`; the shadow-phase modes and what #147 flips are in
the mode table at the bottom.

Time base: all times Asia/Hong_Kong. The flow is scheduled 00:30 HKT and
runs the legs in order: compile check -> chat archive -> knowledge
secretary -> summaries -> project-assistant.

## 1. Compile check (always verify)

- **Producer**: the hub's own `[timesheet] daily_compile` (~00:15 HKT
  nightly) writing yesterday's drafts into bucket `timesheet-draft`. It
  STAYS in the hub - the flow never triggers it.
- **Signal**: `GET http://127.0.0.1:8080/api/timesheet/draft?date=<YYYY-MM-DD>`
  -> `{"day", "drafts": [...], "status": {"count", "generated_at"}}`.
- **Pass rule**: `drafts` non-empty AND `generated_at` parsed and within
  the last 6 hours (tonight's generation, not last night's). Poll every
  5 min, 30-min budget, then the step fails (Prefect retries 2x on top).
- Verified live: 2026-12-17 drafts were `count=0, generated_at=null` at
  00:08 and compiled shortly after ~00:15 (the exact window the poll
  covers).

## 2. Chat archive (verify by default)

- **Producer (legacy, stays)**: systemd user timer `chat-archiver.timer`,
  `OnCalendar=*-*-* 00:30:00 Asia/Hong_Kong` (same minute as the flow -
  see grace note below). Service: `chat-archiver.service`, one-shot,
  exit codes 0 clean / 1 partial / 2 fatal; run duration ~2-3 min
  (00:30:01 -> 00:32:49 measured on 2026-12-17).
- **Secrets**: the Power Automate `sig=` URLs live only in
  `~/.config/containers/systemd/chat-archiver.env` (mode 600). The flow
  never reads them.
- **Completion signal**: `systemctl --user show chat-archiver.service`
  -> `ActiveState`, `Result`, `ExecMainStatus`, `ExecMainExitTimestamp`.
  Pass = a run whose `ExecMainExitTimestamp` is fresh (>= chain start
  minus a 10-minute grace) with `ExecMainStatus=0` and `Result=success`.
  While `ActiveState` is active/activating the step waits. Corroboration
  (logged, not gated): `~/chat-archiver-data/state.json` gains a
  `days.<YYYY-MM-DD>` marker dict for the target day every run
  (archived/empty/noaccess per chat-day; absent only if no chats were
  listed at all). Uploads land under
  `~/activity-server-data/media/chats/YYYY/M/D/<archive>.json`.
- **Trigger mode** (post-#147): `systemctl --user start
  chat-archiver.service` - the flow refuses when the timer is still
  enabled, so the cutover cannot double-run the night.

## 3. Knowledge secretary (verify or trigger)

- **Producer (legacy, stays)**: openclaw-gateway automation
  `edcfd0b7-64ac-4d2f-b010-73f659f484df` ("Knowledge Secretary daily
  loop"), `cron 45 0 * * *` in `Asia/Hong_Kong` (00:45 HKT), agent turn
  ~2.5 min (measured `lastDurationMs=154952`), writes knowledge pages +
  comments into the brain.
- **Completion signal**:
  `podman exec openclaw-gateway node dist/index.js automations get
  edcfd0b7-...` -> JSON with `state.lastRunAtMs` (epoch ms of run
  START), `state.lastRunStatus` (`ok`/`error`), `state.lastDurationMs`,
  `state.consecutiveErrors`, and top-level `updatedAtMs` (epoch ms the
  state was last written = run END). The "unsettled" window is
  observable: after `lastRunAtMs` advances, `updatedAtMs` still points at
  the previous night until the turn finishes - so pass requires
  `lastRunStatus=ok` AND `lastRunAtMs` fresh (>= chain start minus
  10-min grace) AND `updatedAtMs >= lastRunAtMs` (the status reflects
  THIS run). Poll every 60 s, 60-min budget.
- **Trigger mode** (built in #151; deployed default stays `verify` until
  #147's cutover): the gateway CLI DOES have a manual run -
  `automations run <id>` ("Run an automation now (debug)"), correcting the
  earlier note here that claimed no manual-run subcommand exists (probe
  2026-12-18, `automations --help` lists `run` and `runs`). The flow
  enqueues with `podman exec openclaw-gateway node dist/index.js
  automations run edcfd0b7-...` (no `--wait`, fire-and-forget) and then
  polls `automations runs --id edcfd0b7-... --limit 10` for a new
  `action:"finished"` entry whose `runAtMs` (epoch ms of run START) is >=
  the moment the trigger was requested. Entry `status=ok` passes;
  `error`/`skipped` fails the step. Poll every 60 s, 60-min budget. History
  entries also carry `completionStatus` (`succeeded`/`failed`),
  `durationMs`, `error`; entries are newest-first. The gateway enforces
  its own ~10-min execution cap on the turn (observed 2026-12-17: a run
  recorded `status=error`, "cron: job execution timed out", after
  `durationMs≈600000`), so any manual run settles well inside the budget.
- **No-double-run guard**: the flow refuses to trigger while the
  automation is still `enabled: true` - the gateway's own 00:45 cron
  would fire the same night and the KS would run twice. Same pattern as
  the chat-archiver timer guard. Disabling the automation is #147's
  cutover step (before flipping this leg to `trigger`).

## 4. Meeting/conversation summaries (skip at deploy; verify wired for #147)

**Discovery result: no nightly producer exists yet.** This leg has no
trigger to shadow and nothing to verify on a normal night. Evidence
(2026-12-17):

- The whole `Meeting & Conversation/` brain section was created in two
  backfill batches that day: meetings pages (~52 files) appeared 06:25-06:26
  in one bulk operation, chats pages (~40 files) appeared one-per-minute
  12:29-13:09. Nothing exists from earlier days; there is no recurring
  schedule behind them.
- No producer anywhere in the schedulers:
  - user crontab: 4 entries, none related; no root access to check root
    cron (passwordless sudo unavailable);
  - systemd user timers: chat-archiver (00:30), project-assistant
    (disabled), disk-report, r2-backup, tm1craft-release - none at 06:25;
  - openclaw gateway automations: heartbeat (30 min), Knowledge Secretary
    (00:45), Memory Dreaming (03:00), skill review (weekly) - none match;
  - the hub (activity-server) runs only the timesheet compile; no STT or
    summarizer job in `crates/server`;
  - secretary-api has internal digests (CHECKIN_TIMES/EOD_TIME/DIGEST_TIME)
    for work-hours evidence, unrelated.
- The upstream the summaries depend on is `scripts/transcribe_meetings.py`
  (meeting WAVs -> `media/transcripts/<slug>.txt` via Lemonade STT). On
  2026-12-17 a transcription batch ran 03:52-05:47 - unscheduled (no cron,
  timer, or hub job), i.e. hand-run as part of the same manual effort.
- The writer is the interactive agent workflow in the openknowledge
  container (opencode agent via the wiki chat panel - a "Gentle Dog"
  editor session was live on the section's docs at 06:00). It reads the
  transcripts and writes
  `Meeting & Conversation/chats/YYYY/MM/<day>.md` (only for days that had
  chats) and `Meeting & Conversation/meetings/YYYY/MM/<day>-HHMMSS.md`
  (only for days that had meetings).
- Who drove the agent at 06:00/12:29 is owner-side knowledge (interactive
  sessions; no automation record exists). **The owner confirms intent for
  the nightly cadence; #150 wires the producer** (a scripted summarizer
  called from the flow's trigger mode - see below); **#147 flips the
  mode** after a manual backfill succeeds.

**Producer (wired by #150)**: `scripts/summaries_daily.py`, deployed to
`~/.local/bin/summaries_daily.py` on the host (same pattern as the
project-assistant runner). For the target day (default yesterday HKT)
plus a 2-day lookback it plans deterministically from the archives:

- a meeting with a transcript gets a summary page written by one
  supervised opencode turn in the openknowledge container (inputs staged
  under `/brain/.summaries-inbox/<day>/`, page adopted only after a
  frontmatter validation pass);
- a meeting whose transcript is missing gets an honest「無逐字稿」
  placeholder page written by the script itself (frontmatter
  `transcript_pending: true`) and is upgraded automatically once the
  transcript appears - never fabricated content;
- a chat day with archives gets its daily page the same agent way, from
  script-built message digests.

Idempotent: existing valid pages are never rewritten, so rerunning the
same day duplicates nothing. Exit 0 = plan complete, 3 = turns
unfinished, 4 = agent stopped; logs under `~/.local/state/summaries/`.
The transcription upstream stays hand-run
(`scripts/transcribe_meetings.py`); until it covers a meeting, the
placeholder stands in for the summary.

**Flow behaviour**: deployed default stays `skip` - the step logs an
explicit configuration skip pointing here, so the nightly chain stays
green and project-assistant still runs. `trigger` mode now runs the
producer (issue #150); `verify` mode waits (60-min budget, 60 s poll)
for any file under the section modified after chain start. Cutover per
AC3: after a manual backfill of one day succeeds
(`~/.local/bin/summaries_daily.py 2026-12-16`), flip the deployed
default to `trigger` (or `verify`) - that flip and the 7-OK-night
accumulation belong to #147.

## 5. Project-assistant (trigger from day one)

- **Producer**: `~/.local/bin/project-assistant-daily.sh live` on the
  host (this is the ONLY trigger - its legacy systemd timer
  `project-assistant.timer`, 01:30 HKT, is disabled and the unit never
  ran).
- **Behaviour**: supervised opencode run in the brain (up to 4 attempts x
  30 min), flock-protected (a second concurrent run exits 0 via the
  skip path), logs under `~/.local/state/project-assistant/run-*.log`.
- **Exit contract**: 0 = DONE marker seen; 2 = usage; 3 = unfinished
  after all attempts; 4 = agent reported STOPPED. Non-zero -> the step
  fails (retries 2x, then the chain aborts).
- **Timing shift vs the old timer**: the flow runs this leg after
  summaries instead of at 01:30. In the current posture (summaries
  skipped) that lands ~00:35-01:00 - earlier than the disabled timer's
  01:30. Fine (it processes yesterday's drafts, which exist from 00:15),
  but noted for the watched first night.

## Race and grace notes

- The flow (00:30) and chat-archiver.timer (00:30) fire the same minute;
  the verify step therefore accepts a completed run whose exit timestamp
  is up to 10 minutes BEFORE chain start (`LEGACY_RUN_GRACE`), and
  rejects anything older (last night's exit is ~23.5 h stale). The same
  grace applies to the KS signal.
- Every verify-mode step has a 60-min budget; every step carries 2
  Prefect retries at 5-min intervals; final failure aborts the chain
  (no skip-past) - the next leg never runs on an upstream failure.

## Mode table (deployed defaults = shadow posture; #147 flips)

| Leg | Modes supported | Deployed default | #147 flips to |
| --- | --- | --- | --- |
| compile check | verify (always) | verify | unchanged (hub keeps the compile) |
| chat archive | verify / trigger / skip | verify | trigger (disable the timer FIRST - the flow refuses otherwise) |
| knowledge secretary | verify / trigger / skip | verify | trigger (disable the automation FIRST - the flow refuses otherwise) |
| summaries | verify / trigger / skip | skip | producer wired by #150; #147 flips to trigger (or verify) after a manual backfill succeeds |
| project-assistant | trigger / skip | trigger | unchanged |

Dry run (`dry: true` from the UI or CLI) checks the wiring of all five
legs (endpoint shape, timer/unit state, automation JSON + run history,
brain section, runner + disabled timer) and reports the last legacy
outcomes - no waits, no triggers.
