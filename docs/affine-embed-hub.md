# Embedding the hub views into AFFiNE (owner runbook)

Issue: activity-daemon#121 (milestone affine-stage-1). Applied 2026-12-16.

The hub dashboard rides inside the AFFiNE workspace
(http://workspace.joechowhk.internal) as three views on a stable origin:

| View | URL |
| --- | --- |
| Machine | `http://hub.joechowhk.internal/#machine` |
| Calendar | `http://hub.joechowhk.internal/#cal` |
| Timesheet review | `http://hub.joechowhk.internal/#ts` |

All three work directly in a browser tab today. What differs is **how they
get into an AFFiNE page** — AFFiNE 0.27.4 imposes two constraints that this
runbook works around:

1. **The embed block only accepts `https://` URLs.** Its generic provider
   validates the protocol and silently downgrades anything else to a link
   card. That is why the hub vhost has an https twin (`tls internal`, the
   git-vhost pattern from #40) — see `docs/affine-applied/`.
2. **The embed block sandboxes its iframe** (`sandbox="allow-scripts"`):
   localStorage throws, same-origin API calls need CORS, and file
   downloads/popups are blocked. The hub side of that (CORS + preference
   storage hardening) ships with the branch for #121 and reaches the
   running hub only through the normal release pipeline (Gitea Actions →
   GitHub Releases → container rebuild).

## Path A — embed blocks (the intended end state)

Needs: (a) this branch merged **and released** into the running hub, (b)
one-time CA trust below. Without (a) the panels render but crash while
loading (pre-CORS hub); without (b) the iframe stays blank.

### One-time: trust the devbox caddy root CA

```powershell
wsl -d Ubuntu-24.04 -- bash -c "podman exec devbox-caddy cat /data/caddy/pki/authorities/local/root.crt > /mnt/c/Users/JoeCHK/Downloads/caddy-root.crt"
certutil -addstore -user Root C:\Users\JoeCHK\Downloads\caddy-root.crt
```

Restart the browser afterwards. (Verified 2026-12-16: the CA is "Caddy
Local Authority - 2026 ECC Root", valid to 2036; Windows curl without
`-k` fails until this is done.)

### Create the page

1. Open the AFFiNE workspace → **New Page**, name it e.g. `Hub Dashboard`.
2. Type `/` on an empty line → pick **Embed** (group "Content & Media";
   if missing, enable Settings → workspace → Experimental features →
   **Embed Iframe Block** first).
3. Paste the URL, press Enter. Repeat per section:

   ```
   https://hub.joechowhk.internal/#machine
   https://hub.joechowhk.internal/#cal
   https://hub.joechowhk.internal/#ts
   ```

4. Add a heading above each embed (`/` → Heading 2: Machine / Calendar /
   Timesheet). Embeds default to ~400 px tall; drag the handle to resize.

Paste-order tip: use the **https** URLs exactly as above — the http form is
rejected by the embed block (constraint 1).

## Path B — works today, plain http (code-block preview)

No CA trust, no hub release needed. Costs: authored as code, and the
preview shell loads one public asset (`https://affine.run/static/
container.html`), so it needs internet access.

1. New Page `Hub Dashboard` → `/` → **Code Block** → set language `html`.
2. Paste one block per view; the preview renders below the code:

   ```html
   <iframe src="http://hub.joechowhk.internal/#machine"
           style="width:100%;height:600px;border:0"></iframe>
   ```

   (swap `#machine` → `#cal` → `#ts` per block)

This iframe is sandboxed **with** same-origin kept, so the hub behaves
exactly as in a normal tab (preferences persist, exports work).

## Verify (both paths)

- [ ] Each panel polls on its own (30s) — make a foreground change on the
      daemon device and watch the Machine view update without a reload.
- [ ] Timesheet review: open a question, evidence frames play back in the
      player (wheel-zoom/pan work).
- [ ] Answer a question → it leaves the queue; Skip → next; regenerate →
      new draft → **Approve** → day marked approved.
- [ ] Browser console: no mixed-content or iframe errors (everything is
      plain http except the Path A embed, which is https-in-http — allowed).
- [ ] Known embed-block limitation: file export (xlsx) inside a Path A
      embed is blocked by AFFiNE's sandbox — use Path B or the hub tab for
      exports.

## Infra record (what was applied, and why this shape)

| File (devbox WSL) | Change | Also committed |
| --- | --- | --- |
| `~/.config/containers/systemd/activity-server.container` | `Network=devbox-shared.network` added (backup `…bak-121-20261216`) | `docs/affine-applied/activity-server.container` |
| `/opt/infrastructure/Caddyfile` | `http://hub.joechowhk.internal` + `https://hub.joechowhk.internal` blocks (backup `Caddyfile.bak-121-20261216`) | `docs/affine-applied/caddyfile-hub-block.conf` |

**Upstream choice:** the hub container previously had no podman network and
only a published port (`0.0.0.0:8080`). Joining `devbox-shared` (house
syntax `Network=devbox-shared.network`, like every other vhost upstream)
lets caddy reach it by container name — the alternative (proxying to the
host-side gateway/published port) would hard-code a podman-internal
address into the Caddyfile. Tradeoff: the hub is now name-reachable by
every container on that network; acceptable because its APIs were already
reachable host-wide via `:8080` and carry no auth. The restart recreates
the container (data is a bind mount; ~seconds of downtime). Caddy restart
used the safe sequence from `docs/affine-selfhost.md` — never bare
`systemctl --user restart devbox-caddy` (tunnel shares caddy's netns).

**Verified live 2026-12-16:** `http://hub.joechowhk.internal` (200 on `/`,
`/assets/app.js`, `/api/machines`) from WSL and Windows; `https://…` 200
with `-k`, untrusted-cert failure without (expected until CA step); all
existing vhosts (workspace / git / tm1craft / timesheet) still answer.
Hub headers carry no `X-Frame-Options` / CSP, so nothing blocks the embed;
the hub CORS/storage hardening ships via the normal binary pipeline.
