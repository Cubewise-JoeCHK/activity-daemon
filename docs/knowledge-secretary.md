# Knowledge Secretary runbook (gateway skill, daily loop)

Issue: activity-daemon#130 (milestone Knowledge Secretary, KS-3). Parent
design: #127 (D1–D7, PM-locked). Deployed 2026-12-16. The 秘書 itself: an
OpenClaw gateway skill that runs daily after the hub's timesheet daily
compile (00:15 hub-local), pulls the KS-1 semantic bundle for the day that
just completed, judges what deserves to survive the day, maintains topic
notes with source footnotes in the OpenKnowledge brain (KS-2), embeds
questions as comment threads where evidence is uncertain, keeps the
待答問題 aggregate page current, and folds the owner's comment answers
back into the notes on the next run.

Pivot honoured (comment on #130, 2026-12-16): notes/questions live in the
self-hosted **OpenKnowledge** brain, not AFFiNE (retired, #133
decommission). Questions ride the brain's comment threads; answer folding
reads owner replies on the next run.

## Architecture (one day)

```
 00:15 hub: daily compile (issue #99, [timesheet] daily_compile)
 00:45 gateway automation knowledge-secretary-daily (Asia/Hong_Kong)
   │  --system-event payload wakes the main-session agent (mode: live)
   ▼
 agent turn (model: Lemonade Qwen4-35B-A3B-GGUF via llm.joechowhk.internal)
   1. ks_fetch_bundle.mjs <yesterday>   hub bundle → workspace memory copy
   │                                    + mechanical digest (verbatim rows)
   2. brain survey                      ks_mcp.mjs ls/cat/threads/search
   3. fold answers                      owner replies → note passages,
   │                                    threads resolved, 待答問題 moved
   4. judge                             topics → create/update/merge/archive
   │                                    plan; uncertainty → questions
   5. write                             ks_mcp.mjs write + comment-passage,
   │                                    待答問題 updated (never delete)
   6. report                            繁體中文 summary in the session
```

Design locks and where they live:

| Design | Implementation |
|---|---|
| D1 executor | gateway skill `knowledge-secretary` (Automations + agent turn); NOT a hub refiner |
| D2 trigger | `--cron "45 0 * * *"` `--tz Asia/Hong_Kong`, after the compile window |
| D3 note form | topic pages under `knowledge/` in the brain; daily flow stays in the timesheet domain |
| D4 questions | `comment-passage` threads anchored to the uncertain quote + entries on `knowledge/待答問題.md` |
| D5 permissions | create/update/move/resolve ONLY; `ks_mcp.mjs` exposes no delete/rm/trash at all; every note carries a Sources section |
| D6 sources | frame analyses + window sessions + meeting transcripts (hub bundle) + owner answers (thread replies) |
| D7 gate | direct write, no approval queue; audit = the agent turn's session summary + per-note footnotes |

## Where things live

| What | Path |
|---|---|
| Canonical copies (this repo) | `docs/ks-applied/` — `SKILL.md`, `scripts/ks_fetch_bundle.mjs`, `scripts/ks_mcp.mjs` |
| Deployed skill (devbox WSL) | `/srv/openclaw/workspace/skills/knowledge-secretary/` (same layout) |
| Gateway workspace in-container | `/home/node/.openclaw/workspace/` (the mount of the path above) |
| Day working files | `/srv/openclaw/workspace/memory/knowledge-secretary/<day>/` — `bundle.json` (raw), `digest.md` (mechanical) |
| Brain notes | `/srv/openknowledge/brain/knowledge/` (topic pages + `待答問題.md` + `archive/`), via MCP only |
| Automation | gateway job `knowledge-secretary-daily` (see below) |

The repo copy is canonical (the timesheet-secretary convention: workspace
is the runtime, the repo documents and holds what is applied). To change
the skill: edit `docs/ks-applied/`, copy to the deployed path, no gateway
restart needed (workspace files are read per turn).

## The two prerequisite repairs (2026-12-16, this deployment)

D1 mandates the gateway's local-LLM path; both halves of it were broken by
the Lemonade re-provisioning on the Windows box (now serving only
`Qwen4-35B-A3B-GGUF`, `Qwen4-35B-A3B-Gufo`, `Whisper-Large-v3-Turbo`):

1. **Caddy upstream stale LAN IP** — the `llm.joechowhk.internal` vhost
   upstream pointed at `192.168.0.10:11434`, the Windows host's old LAN
   address; the host now answers on `192.168.1.27` (Wi-Fi DHCP), so every
   gateway turn 502'd. Fixed in `/opt/infrastructure/Caddyfile` (backup:
   `Caddyfile.bak-ks3-20261216` next to it), caddy + cloudflared restarted
   per the documented sequence in docs/affine-selfhost.md ("Restart the
   ingress"). All vhosts verified after (llm/hub/ok/git all 200).
   **Follow-up for the PM**: the infra repo edit is uncommitted on the
   box (the file already carried uncommitted #137 work) — committing it
   belongs to the infrastructure project, not this repo. Wi-Fi DHCP means
   this IP can rotate again; the symptom (gateway turns 502 with
   `provider internal error`) points here first.
2. **Gateway model id** — `openclaw.json` pinned
   `Qwen3.6-35B-A3B-MTP-GGUF`, which Lemonade no longer serves. Updated
   `models.providers.ollama.models[0].{id,name}` and
   `agents.defaults.model` to `ollama/Qwen4-35B-A3B-GGUF` (contextWindow
   262144 unchanged; Lemonade reports the same context length). Backup:
   `/srv/openclaw/state/openclaw.json.bak-ks3-20261216`. Gateway
   restarted; `models status` shows the new default; a live agent turn
   answers.

**Known collateral, NOT fixed here (timesheet-secretary's subsystem):**
`memory.search.model` still pins `Qwen3-Embedding-0.6B-GGUF`, which the
re-provisioned Lemonade no longer serves — vector memory search fails at
query time (`fallback: "none"`). Agent turns work; the timesheet
secretary's recall is degraded until that project re-pins an embedding
model (or re-loads one on Lemonade).

## Deployment / update

```bash
# from a worktree containing docs/ks-applied/ (WSL view: /mnt/c/...)
cp docs/ks-applied/SKILL.md /srv/openclaw/workspace/skills/knowledge-secretary/
cp docs/ks-applied/ks_mcp.mjs docs/ks-applied/ks_fetch_bundle.mjs \
   /srv/openclaw/workspace/skills/knowledge-secretary/scripts/
chmod +x /srv/openclaw/workspace/skills/knowledge-secretary/scripts/*.mjs

# smoke: both scripts answer from the gateway container
podman exec openclaw-gateway node \
  /home/node/.openclaw/workspace/skills/knowledge-secretary/scripts/ks_mcp.mjs ls
podman exec openclaw-gateway node \
  /home/node/.openclaw/workspace/skills/knowledge-secretary/scripts/ks_fetch_bundle.mjs \
  "$(date -d yesterday +%F)"
```

Config surfaces (all optional, defaults baked into the scripts):

- `KS_HUB_BASE_URL` (default `http://hub.joechowhk.internal`)
- `KS_OK_MCP_URL` (default `http://openknowledge:3312/brain-mcp`; the
  client always sends `Host: localhost:3312` — the brain's loopback-Host
  defense, see docs/openknowledge-selfhost.md)

Brain git retention: the OpenKnowledge app does NOT auto-commit the brain
folder; the skill (running in the gateway container) cannot see the brain
mount. After notable runs, snapshot the writes from WSL:

```bash
cd /srv/openknowledge/brain && git add -A && git commit -m "knowledge-secretary: <scope>"
```

## The automation

```bash
podman exec openclaw-gateway node dist/index.js automations add \
  --name knowledge-secretary-daily \
  --cron "45 0 * * *" --tz Asia/Hong_Kong --exact \
  --session main \
  --system-event "knowledge-secretary daily run (system event, mode: live): the hub has compiled yesterday's drafts. Run the knowledge secretary daily loop for YESTERDAY (TZ=Asia/Hong_Kong date -d yesterday +%F) exactly per skills/knowledge-secretary/SKILL.md, mode: live. If the skill scripts, the hub bundle or the brain are unreachable, report the failure and stop - never fabricate."
podman exec openclaw-gateway node dist/index.js automations list
```

Manage: `automations list|get|edit|disable|enable|rm` (same CLI; see the
timesheet OPENCLAW.md 提醒節奏 section for the quirks — manual
`automations run` is a quiet debug path; to watch a real trigger, create a
one-shot `--at "2m"` job with the same payload).

Manual runs (from the Control UI chat or the CLI agent turn):

- 乾跑 review: 「knowledge-secretary 乾跑 <YYYY-MM-DD>」 → full plan, no writes.
- Live for one day: 「knowledge-secretary run <YYYY-MM-DD> mode: live」.

## Owner answer flow

Open https://ok.joechowhk.internal → `knowledge/<page>` → reply in the
question thread. The next run (scheduled or manual) folds the answer into
the passage verbatim, resolves the thread, and moves the 待答問題 entry
to 「已答」. Answering is the only thing the owner ever has to do.

## Guarantees and how they are enforced

- **Verbatim discipline** (#28 lesson): coded in SKILL.md hard rules 1–2
  AND in the pipeline — the digest is mechanical (grouping/counting only,
  titles/activities/evidence/transcripts byte-for-byte, explicit
  truncation markers). Judgment lives in the agent; fabricated facts are
  the one forbidden output; uncertainty must become a question.
- **No delete**: `ks_mcp.mjs` has no rm/trash/delete surface (comments:
  create/reply/status only; files: write/append/mv only; paths guarded
  against `/`-absolute and `..` escape — refusals exit 2). SKILL.md rule
  3 forbids destructive paths through any other tool. The brain's own
  trash/versioning is the last-resort net.
- **LAN-only** (#27 posture): the loop's only endpoints are the hub vhost
  and the container-local MCP URL; both scripts accept env overrides but
  default to the internal names. No external network call exists in the
  skill.
- **Dry-run**: Step 5 of the loop prints the full plan (per-note actions
  + question anchors + folding) and writes nothing.

## Verification record (2026-12-16, live)

All runs against real data (hub v0.3.5, bundle `2026-12-15`: 41 frame
analyses / 346 window sessions / 3 meetings, no transcripts that day).

**Script contract** (from the gateway container, against the live brain):

- `ks_fetch_bundle.mjs 2026-12-15` → `{"ok":true,...,"stats":{"frame_analyses":41,
  "window_sessions":346,"meetings":3,"transcripts":0}}`; raw `bundle.json` +
  verbatim `digest.md` land in workspace `memory/knowledge-secretary/2026-12-15/`.
- `ks_mcp.mjs` every subcommand exercised live (write/cat/append/mv/ls/
  search/comments/threads/comment-doc/comment-passage/comment-reply/
  comment-status). Passage anchors verified (text target with `quote`,
  `passage: {kind:"current"}` in the reply).
- Exit codes via scripted probe: guard refusals (absolute path, `..`
  escape) and unknown command → 2; transport failure (unroutable MCP URL)
  → 3; success → 0.

**Dry-run** (AC 5): agent turn `ks-dryrun-1215`, mode dry-run → full plan
printed (4 topic notes with frame references, 4 questions with anchor
quotes, 「唔保留嘅材料」 skip list) and ZERO brain writes — verified by
`git rev-parse HEAD` unchanged (e2e6e1f) and no `knowledge/` directory
after the run. The plan preserved the evidence's own typo verbatim
(`workspace.joechohwk.internal`) and asked a question about it instead of
correcting it — the verbatim discipline (AC 3) demonstrated in behaviour,
not just prompt text.

**Live cycle 1** (AC 1/6): agent turn `ks-live-1215-a`, mode live →
`knowledge/SLIM_CCD-TM1.md` + `knowledge/AFFINE-integration.md` created
(cautious verbs, [S1]–[S6] footnotes citing bundle frames/sessions +
dates), 3 passage-anchored question threads
(`thr_21t4ddxd558yqbsaeftqs6mc8p`, `thr_4hvv0z2trq84r8hqbch26wk2x7`,
`thr_7qqed5nych85avcmatxb1bw4fy`), `knowledge/待答問題.md` created (待答 3 /
已答 0 / 已封存 0). Skip list documented in the session summary.

**Live cycle 2 — answer folding** (AC 2): a simulated owner reply planted
into `thr_7qqed5nych85avcmatxb1bw4fy` with a distinct MCP client name
(`owner-test-sim`, message `cmt_14ttjhkntq88nvv3y9bmz4yxq5`). Next run
(`ks-live-1215-b`) folded it: `> 已解答（2026-12-16）：<answer verbatim>`
appended at the passage, knowledge paragraph added, Sources gained
`[S3] owner answer in thread thr_…`, thread resolved, 待答問題 entry moved
待答 → 已答 with the answer text preserved verbatim. The two SLIM threads
(no owner reply) stayed open; the `research/` canary threads were
correctly out of scope (`knowledge/**` only).

**Automation** (AC 1): `knowledge-secretary-daily` created
(id `edcfd0b7-64ac-4d2f-b010-73f659f484df`, `45 0 * * *` exact,
`Asia/Hong_Kong`, main session, system-event payload, enabled). Trigger
path proven with a one-shot `--at 2m` dry-run job: fired at the exact
second, ran the full loop (4m44s agent turn), `status: ok`,
self-deleted (`--delete-after-run`) — `automations runs` record kept as
evidence. The daily job takes its first real fire at 00:45 HKT (2026-12-17).

**Non-destructive** (AC 4): `ks_mcp.mjs` has no rm/trash/delete surface
(comments: list/create/create_message/update-status only; files:
cat/ls/write/append/mv only; brain-relative path guards refuse `/` and
`..`). Live cycles wrote only. Brain snapshot committed additively
(c8dada8, 6 files, 94 insertions) — the app does NOT auto-commit, so a
manual/ops git commit is part of the retention story (candidates for a
future cron job; parking lot).

**LAN-only** (AC 7): code grep — the only endpoints in both scripts are
`http://hub.joechowhk.internal` and `http://openknowledge:3312/brain-mcp`
(env-overridable, both internal names); no other network constructor
exists in the skill. Nothing outside the devbox/tailnet is contacted.

**Incident during cycle 2**: the live run found `write`/`append` could
never pass the brain's `overwrite-unread` guard — the guard requires the
read inside the SAME exec command, my two-call read-then-write never
satisfied it. Fixed (single-command read + quoted-heredoc write, unique
delimiter), synced to the canonical repo copy, re-verified: overwrite of
an existing page, create-then-overwrite, guard refusals still exit 2.

**Post-review hardening** (same day): `mv` learned a no-clobber refusal
(an existing destination would have been silently overwritten — deletion
in a no-delete tool; now exits 4 with a clear message, destination
untouched), and the usage guards gained correct arity checks (a missing
`<to>`/`<quote>` argument had crashed with exit 3 instead of the usage
refusal; now exit 2). All re-verified live from the gateway container
after syncing the canonical copies.
