# docs/hub-applied/ — mirrors of the deployed hub (activity-server) files

The hub quadlet's deployed state, mirrored per the `docs/ok-applied`
convention. Issue #160 added the brain `Question/` read-only mount;
issue #161 added the gateway answer path (submit endpoint → one-shot
turn → processing status). This is the record of what was applied on the
devbox and how it was verified (2026-12-26).

| File | Live-box counterpart | Status |
| --- | --- | --- |
| `activity-server.container` | `~/.config/containers/systemd/activity-server.container` (project mirror: `/proj/activity-daemon/quadlets/activity-server.container`) | #160 mount applied 2026-12-26; #161 answer-path lines applied 2026-12-26 (inert until the release-image restart) |
| `devbox-hub-gateway.network` | `~/.config/containers/systemd/devbox-hub-gateway.network` | new in #161, network `systemd-devbox-hub-gateway` (subnet 10.89.3.0/24), unit **active** |

## What changed in #160

Two lines added to the `[Container]` block, both copies kept identical:

```
Volume=/srv/openknowledge/brain/Question:/brain/Question:ro
Environment=ACTIVITY_QUESTIONS_DIR=/brain/Question
```

The mount is the read seam of the Question Cards panel: the brain's
`Question/` folder (user data, single home — 一事一家) is bind-mounted
read-only and served as JSON by `GET /api/questions`. Nothing is copied
into the hub DB; the hub never writes the brain.

Rollback: remove the two lines from the live quadlet, copy it back to the
project mirror, `systemctl --user daemon-reload && systemctl --user
restart activity-server`. Pre-change unit saved at
`/tmp/activity-server.container.bak-160` (box-local, not persistent).

## What changed in #161

### Hub side (this repo + quadlet)

1. **Quadlet** — two lines added after the devbox-shared `Network=` line
   (mirror kept identical; backup at `/tmp/activity-server.container.bak-161`):

   ```
   Network=systemd-devbox-hub-gateway.network
   Environment=ACTIVITY_GATEWAY_URL=http://openclaw-gateway-gw:18789
   ```

   Inert until the hub restarts, which lands with the release image
   (Release PR merge — 隨階段末統一發佈). The running v0.3.5 hub is
   untouched and does not serve the endpoint yet (expected 404 on the
   live vhost until then).

2. **Token env** — `OPENCLAW_GATEWAY_TOKEN=<gateway auth token>` appended
   to `/proj/activity-daemon/quadlets/activity-server.env` (chmod 600,
   value mechanically copied from `/srv/openclaw/openclaw.env`; never
   printed, never committed). The env file line is the whole token
   story: the repo never sees the value.

3. **Network** — `devbox-hub-gateway.network` quadlet created and started
   (`systemd-devbox-hub-gateway`, 10.89.3.0/24). Why it exists: the
   gateway rejects gateway-authenticated routes (`/v1/*`) from any
   source inside its `gateway.trustedProxies` ranges — and those cover
   the whole devbox-shared podman network, so a cross-container bearer
   POST answered **403 "unattributable proxy-shaped traffic"**. The new
   /24 sits outside those ranges, so the hub's call takes the direct
   bearer path. Rollback: detach (`podman network disconnect
   systemd-devbox-hub-gateway openclaw-gateway`), remove the two quadlet
   lines + the network file, daemon-reload.

### Gateway side (openclaw-gateway, no restart at any point)

1. **Chat-completions endpoint enabled** —
   `podman exec openclaw-gateway node dist/index.js config set
   gateway.http.endpoints.chatCompletions.enabled true` (gateway-managed
   write, "Change will apply without restarting the gateway"; pre-change
   backup `/home/node/.openclaw/openclaw.json.bak-161-20261226`). The
   `/v1` surface then answered 200 with the bearer token, 401 without.

2. **Live network attach** —
   `podman network connect systemd-devbox-hub-gateway openclaw-gateway
   --alias openclaw-gateway-gw`. The container kept running throughout
   (started-at unchanged, 2026-12-23; `/healthz` 200 before and after).

## Live verification (2026-12-26, canary smoke)

Throwaway container `activity-161-verify` (image
`localhost/activity-server:dev-161`, built on the box from this branch;
throwaway `/data`; on both networks; the quadlet env file via
`--env-file`; removed after) against the real gateway, brain and
Question/ mount:

- Startup log: `question cards: serving /brain/Question` + `question
  answers: gateway trigger enabled (http://openclaw-gateway-gw:18789)`
  — the token reached the container through the quadlet env file.
- `GET /api/questions`: 14 cards (real pending queue 13 + canary),
  canary newest.
- One canary question file created by hand:
  `Question/2026-12-26/canary-161-answerpath.md` (marked TEST DATA in
  the body; the only brain write performed for this ticket).
- `POST /api/questions/answer` with the 161-byte canary answer
  (multi-line, full-width punctuation, emoji, `\n`) → **202**
  `{"state":"submitted"}`; status walked submitted → **processing**.
- The gateway turn (main session, chat-completions) folded it:
  verbatim answer comment planted on the canary page at 00:16:42Z
  (**byte-for-byte match** against the submitted string — parsed out of
  the brain MCP and compared, plus one trailing newline from the
  comment-posting block, the same artifact the nightly runner's heredoc
  posts leave), turn reply posted, thread **resolved** at 00:17:55Z,
  question file **removed by its exact name**. Reply end marker
  `QUESTION-CARD-FOLDED` → hub state **done** at 00:19:32Z
  (submitted_at 00:09:48Z ⇒ **9 min 44 s end-to-end**; the local model
  is the pace setter — KS nightly runs take ~6 min on it).
- Brain aftermath: `git status` delta against the pre-canary snapshot is
  exactly one line — `?? Question/2026-12-26/` appearing then
  disappearing (canary created → folded away). **Nothing else in the
  brain changed; no knowledge pages, no Timesheet edits; the aftermath
  is left uncommitted** (the brain repo carries extensive pre-existing
  uncommitted state — untouched).
- Queue after fold: 13 cards, canary gone (deck state = folder state).
- Note: once the question file is removed, the brain comment store
  answers `404 doc-not-found` for that page's threads — comment history
  is bound to the live document. #163's done-verification should not
  rely on re-reading the thread after the fold.
- Failure path also exercised live: the first submit attempt (before the
  dedicated network existed) walked submitted → processing → **failed**
  with `detail: "gateway answered HTTP 403"` (no token leak), and the
  resubmission after the fix was accepted (failed paths may resubmit).
- Production services untouched: openclaw-gateway Up 3 days, openknowledge
  healthy, production hub still on `v0.3.5` (not restarted; its env-file
  token and quadlet lines activate at the release-image restart).

## Live verification (2026-12-26, #160 record retained)

- Read-only enforced: `podman exec systemd-activity-server sh -c 'echo
  probe > /brain/Question/.rw-probe-160'` → `Read-only file system`, rc=2,
  no file landed in the brain; `podman inspect` shows the mount
  `writable=false`.
- Endpoint live on the dev image: a throwaway container on loopback
  answered `GET /api/questions` with the real pending queue (13 cards
  over 6 days, newest first), all four parser shapes covered by real
  files.
- The production image still lacks the endpoints (release ships by
  merging the Release PR, 階段末統一發佈); until then `/api/questions`
  and `/api/questions/answer` 404 on the live vhost — expected.
