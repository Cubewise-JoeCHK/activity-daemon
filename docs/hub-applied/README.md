# docs/hub-applied/ — mirrors of the deployed hub (activity-server) files

The hub quadlet's deployed state, mirrored per the `docs/ok-applied`
convention. Issue #160 added the brain `Question/` read-only mount; this
is the record of what was applied on the devbox and how it was verified
(2026-12-26).

| File | Live-box counterpart | Status |
| --- | --- | --- |
| `activity-server.container` | `~/.config/containers/systemd/activity-server.container` (project mirror: `/proj/activity-daemon/quadlets/activity-server.container`) | applied 2026-12-26, unit **active** |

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

## Live verification (2026-12-26)

- Read-only enforced: `podman exec systemd-activity-server sh -c 'echo
  probe > /brain/Question/.rw-probe-160'` → `Read-only file system`, rc=2,
  no file landed in the brain; `podman inspect` shows the mount
  `writable=false`.
- Endpoint live: a throwaway container (`activity-160-verify`,
  `localhost/activity-server:dev-160` — the branch source built on the
  box, smoke `--version` → 0.3.6) on loopback 18080 answered
  `GET /api/questions` with the **real pending queue: 13 cards over 6
  days (2026-12-24 → 2026-12-16), newest day first**. All four parser
  shapes covered by real files: clip tables (12 frames each on 12-21 /
  12-17 / 12-24 q3), clip-less (`沒有截圖` + replay link), named cards
  (family B, `## 問題` body, null 項目/來源), spaces in filenames kept
  (`question 1.md`). `Question/README.md` and the stray
  `CTF-CARE-2022-project-mapping.md` root note never enumerate.
- No disturbance: the verify container used a throwaway `/data` volume
  and was removed after; the production hub was only restarted (quadlet
  reload) and stayed on its release image.
- Hub answered throughout: direct `/health` and the
  `hub.joechowhk.internal` vhost (http + https via caddy) returned
  healthy JSON after the restart, and a card frame URL
  (`/api/timesheet/frame/85d3a0b46179cda1?date=2026-12-21`) served
  200 image/jpeg (96878 bytes).
- The production image still lacks the endpoint (release ships by
  merging the Release PR, 隨階段末統一發佈); until then
  `/api/questions` 404s on the live vhost — expected.
