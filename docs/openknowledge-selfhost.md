# OpenKnowledge self-host runbook (ok.joechowhk.internal)

Issue: activity-daemon#129 (milestone Knowledge Secretary, KS-2). Deployed
2026-12-16. Stack: OpenKnowledge 1.0.0-beta.0 (the CLI behind the
`ok.joechowhk.internal` editor + MCP brain of the knowledge secretary) in a
custom Node 24 image, rootless podman quadlet on the devbox (WSL
Ubuntu-24.04), ingress via devbox-caddy at
**https://ok.joechowhk.internal** (`tls internal`, tailnet/WARP-only via
the dnsmasq wildcard). Originally plain http like every .internal vhost;
switched to the documented TLS upgrade the same day (#129 regression
follow-up): the UI needs a **secure context** — `crypto.randomUUID` is
exposed by browsers only on https/localhost, and the plain-http tab
crashed on load ("crypto.randomUUID is not a function"). See the vhost
section below and the verification record.

Copies of every applied file live in `docs/ok-applied/` (no secrets exist in
this stack — see the no-auth caveat below; MCP session tokens in the
committed evidence are redacted). Source of truth on the box: the paths
below.

## Layout

| What | Path (on devbox WSL) |
| --- | --- |
| Containerfile + ok-serve | `/opt/openknowledge/` |
| Quadlet | `~/.config/containers/systemd/openknowledge.container` |
| Brain folder (markdown, git repo) | `/srv/openknowledge/brain` |
| Derived server state (project.sqlite, server-authority.sqlite) | `/srv/openknowledge/state` |
| Caddyfile vhost | `/opt/infrastructure/Caddyfile` (block: `ok.joechowhk.internal`, scheme-less + `tls internal`) |

Box rules honoured: `/opt` holds definitions, `/srv` holds data; the
container joins `devbox-shared.network` only — the caddy vhost resolves it
as `openknowledge:3312`. No PublishPort — the tailnet reaches the brain only
through caddy. The brain folder itself is a git repo (`main` branch; commit
history IS the retention story — see Backup below).

## Why a built image, not runtime npm install

`Containerfile` FROM `docker.io/library/node:24-slim` (v24.24.0 at build
time; the CLI's engines floor is >=24.2.0 and the WSL host node is v22, so
the container is the only home). The npm install happens at BUILD time for
two reasons: (1) restarts must not re-fetch npm — a runtime install into an
ephemeral container FS means every boot needs the network and 2 minutes;
(2) the version is pinned in the file, so image rebuilds are reproducible.
`node:24-slim` (Debian glibc) over alpine because the CLI depends on
better-sqlite3, whose prebuilt binaries are linux-x64-gnu — musl would need
a compiler toolchain in the image.

## npm gotcha: the `latest` tag is a placeholder

`npm i -g @inkeep/openknowledge` installs **0.0.1, a reserved-name
placeholder** whose own description says "Not released on npm yet; install
the app from https://openknowledge.ai/download". The real CLI only exists
under the `beta` dist-tag — pin `@inkeep/openknowledge@1.0.0-beta.0`
explicitly (what the Containerfile does). npm also gates one install script
(`@parcel/watcher`); it is skipped by the allowScripts policy and the server
runs fine without it (file watching degrades, verified across this whole
deployment).

## The app is local-first — how the vhost reaches it

Five deliberate defenses in the product had to be routed around for the
vhost exposure the issue mandates (all verified live):

1. **Loopback bind** — the server binds `127.0.0.1` only
   (`.openknowledge/config.yml` states it; no `--host` flag, no env
   override). Route: `ok-serve` socat-forwards `0.0.0.0:3312` →
   `127.0.0.1:3311` inside the container netns. External consumers (caddy,
   cross-container MCP clients) target **3312**.
2. **Forwarding-header refusal** — any request carrying `X-Forwarded-For`
   (etc.) is refused 403 `urn:openknowledge:error:host-not-allowed` ("a
   local server serves only this machine"). Route: the caddy block strips
   the forwarding headers (`header_up -X-Forwarded-…`).
3. **Loopback-Host refusal** — `/api`, `/v1` and `/brain-mcp` admit only a
   loopback Host header (`localhost`, `127.0.0.1`, `[::1]`). Route: the
   caddy block rewrites `header_up Host localhost:3312`.
4. **Origin gate** (`api-origin-gate`, #129 regression 2) — requests
   carrying an `Origin` header are admitted only for the app's single
   self-origin (`e.origin ?? i.host`-derived: `http://localhost:3312`
   through the Host rewrite; probed live: that one passes, everything
   else 403 `urn:openknowledge:error:invalid-origin`, including
   `Origin: null`). **No config allowlist exists** — the gate's
   `admitOrigin`/`isOriginAllowed` extension points are code-level hooks
   injected by embedding layers (desktop app), not settings. Browsers send
   Origin on same-origin non-GET requests (and every WebSocket
   handshake), so after the TLS fix the editor shell loaded but every
   write ping 403'd and the UI showed "This brain's server stopped /
   edits buffered in this window". Route: the caddy block strips Origin
   entirely (`header_up -Origin`) — the gate admits no-Origin clients by
   design (that is the documented CLI/agent path), and the browser calls
   are same-origin, so CORS never blocks them (the app emits no
   Access-Control-Allow-Origin on admitted requests — verified live;
   Referer is not consulted by the gate — verified live).
5. **Self-derived collabUrl** (#129 regression 3) — the app's
   `/api/config` builds `collabUrl` from the request it sees, and through
   the loopback-Host rewrite that answer is `ws://localhost:3312/collab`
   — an address reachable only on the SERVER's loopback. The browser
   obeys it, the collab WebSocket dies `ERR_CONNECTION_REFUSED` (close
   1006) and the UI reports "This brain's server stopped". No header
   rewrite can fix this one: the app is plain http behind the edge and
   can never emit `wss` itself. Route: caddy answers `/api/config`
   itself (the `handle` block in the ok vhost) with a static JSON
   override whose `collabUrl` is the page-origin
   `wss://ok.joechowhk.internal/collab`; every other field mirrors the
   live upstream shape (2026-12-17 snapshot). Provisioning steps and the
   re-provision-after-app-upgrades caveat are in the collabUrl regression
   fix below.

Net effect: once a request reaches the app it is treated as machine-local
and fully trusted. The ONLY access control for the whole brain is the
`.internal` posture (tailnet/WARP + the dnsmasq wildcard) — same as every
other .internal vhost, but here the app itself adds nothing on top. **Do
not ever add a `.dev` tunnel alias for this vhost**; that would publish an
unauthenticated knowledge base to the internet.

TLS (since the #129 regression follow-up, same day): the vhost is
**scheme-less with `tls internal`** — TLS terminates at caddy with the
devbox Caddy CA (the git-vhost pattern), and the http leg 308s to https.
The upstream path is untouched: caddy still speaks plain http to the socat
forwarder with the same header surgery, so all local-first defenses above
behave identically on both legs (re-verified live after the switch —
see the verification record). The scheme-less form (vs the git vhost's
http+https twin blocks) is deliberate: the plain-http UI was the broken
one, so the http leg must redirect, not answer.

## NO-AUTH caveat (acceptance 5, read before sharing anything)

- There is no login, no token gate, no role model in play: the editor UI at
  https://ok.joechowhk.internal is a fully-privileged local session for
  anyone on the tailnet.
- The MCP endpoint needs no bearer token — only the loopback Host header
  (which any client can send).
- `openknowledge rotate-token` exists for Cloud/agent pairing, not for this
  server surface.
- Accepted risk recorded in the issue (#129 acceptance 5). Revisit if the
  tailnet ever grows beyond the owner's devices.
- **Security note (Origin strip, #129 regression 2)**: the origin gate was
  the app's last "is this really my own UI?" check, and caddy now strips
  Origin before the app sees it — so browser-origin traffic (editor
  writes, WebSocket collab) is admitted through caddy exactly like agent
  traffic. The app's own defenses (loopback bind, host/origin gates) no
  longer constrain what passes the vhost at all; **the `.internal` DNS
  posture (tailnet/WARP + dnsmasq wildcard) remains the sole network
  gate**, consistent with the no-auth caveat above. Nothing about the
  direct container-to-container MCP path changes.
- **Security note (collabUrl override, #129 regression 3)**: with the
  `/api/config` override in place the browser-edit flow is now FULLY
  admitted through caddy — TLS termination, Origin strip, and the
  page-origin collabUrl override — so the app sees vhost traffic
  exactly like machine-local traffic. Nothing changes about exposure:
  **the `.internal` DNS posture (tailnet/WARP + dnsmasq wildcard)
  remains the sole network gate**, consistent with the no-auth caveat
  above; the direct container-to-container MCP path is untouched.
- **Owner browser note (TLS)**: the cert is issued by the devbox Caddy
  internal CA, so the FIRST visit warns until the Caddy root CA is trusted.
  Trusting the CA is the OWNER's decision (PM will offer the install);
  clicking through the warning also restores full functionality — either
  way the page loads in a secure context and `crypto.randomUUID` works.

## In-app chat agent (OpenCode, #140)

The wiki's in-app chat panel drives CLI agents over ACP: the app scans for
`claude, codex, cursor, gemini, opencode, pi` (acp-harness) and offers the
ones it finds; with none present the panel shows "No agents enabled".
opencode is the only candidate that fits the LAN-only posture —
open-source, key-free, configurable against an OpenAI-compatible endpoint.
Installed in the image since #140 (2026-12-17):

- **Binary**: `npm install -g --omit=dev opencode-ai@1.19.6` in the
  Containerfile (version pinned; the platform binary rides in the
  package's optionalDependencies). It lands on `/usr/local/bin` — on the
  app's non-login PATH, which is what the acp-harness direct probe checks
  FIRST; only when that probe misses does it fall back to a login-shell
  PATH capture (which cannot succeed in a container — that is the
  `login-shell PATH capture failed; harness absence unverified` WARN seen
  for the five absent CLIs).
- **Provider config**: `/opt/openknowledge/opencode.json` (COPYed to
  `/root/.config/opencode/opencode.json` in the image) — provider
  `lemonade` → `http://172.25.160.1:11434/v1`, model
  `Qwen4-35B-A3B-GGUF` (the same endpoint as the secretary), `share:
  "disabled"`, default model pinned.
- **Phone-home kill-switches** (quadlet `Environment=` lines; the app's
  mergedEnv() passes container env to the spawned agent process):
  `OPENCODE_DISABLE_AUTOUPDATE`, `OPENCODE_DISABLE_MODELS_FETCH`
  (models.dev sync), `OPENCODE_DISABLE_DEFAULT_PLUGINS`,
  `OPENCODE_DISABLE_LSP_DOWNLOAD`, `OPENCODE_DISABLE_EXTERNAL_SKILLS`,
  `OPENCODE_DISABLE_CHANNEL_DB` — flag names verified against the 1.19.6
  binary strings.
- **Defence in depth**: podman `--add-host` blocks (`PodmanArgs=` in the
  quadlet) pin `opencode.ai`, `api.opencode.ai`, `models.dev`,
  `registry.npmjs.org`, `npmjs.org`, `sentry.io`, `api.iconify.design` to
  0.0.0.0 in the container's `/etc/hosts` — podman manages that file at
  runtime, so image-baked entries would be shadowed; `--add-host`
  survives runtime management. Zero-external verified live: a completion
  succeeds with every blocked domain resolving to 0.0.0.0 and the only
  reachable endpoint being Lemonade
  (`docs/ok-applied/evidence-opencode-swap/`).

Gotchas recorded so nobody relearns them:

- **V1 config format**: opencode-ai 1.19.6 is a V1 engine. The provider
  block must be the V1 shape — `"provider"` (singular) + `"npm"` +
  `"options"`. The V2 `"providers"` key from the current opencode.ai docs
  is silently OMITTED on V1 (log line: `configuration compatibility
  diagnostic … "Omitted native setting that cannot be represented in
  V1"`) and the provider vanishes — `Provider not found: lemonade`.
- **Quadlet keys on podman 4.9 (Ubuntu 24.04)**: `Env=` and `AddHost=`
  are NOT supported — the quadlet generator ABORTS the whole unit
  (journal: `unsupported key 'Env' in group 'Container'`), systemd keeps
  serving a `not-found` unit while the old container runs on WITHOUT a
  restart policy. Use `Environment=` and `PodmanArgs=--add-host=…`, and
  after editing any quadlet on this box verify with a manual generator
  run BEFORE `daemon-reload`:
  `/usr/lib/systemd/user-generators/podman-user-generator /tmp/out /tmp/out /etc`.
- **Dynamic gateway IP**: `172.25.160.1` is the WSL gateway to the
  Windows host and it has changed before — same caveat as the
  secretary's Lemonade endpoint (docs/knowledge-secretary.md BYOK /
  Lemonade sections; both consumers break together, fix both). If the
  chat stops answering after a WSL/Windows network change: get the new
  gateway (`ip route | grep default` in WSL), update `baseURL` in
  `/opt/openknowledge/opencode.json`, rebuild
  (`cd /opt/openknowledge && podman build -t localhost/openknowledge:1.0.0-beta.0 .`),
  restart the unit.
- **Chat agent reach**: the spawned agent runs as root in the container
  with cwd `/brain` — its bash/edit tools operate on the brain folder,
  i.e. the same trust level as the editor UI (the no-auth caveat above
  applies unchanged).

## Day-2 operations

```bash
systemctl --user start openknowledge.service
systemctl --user stop openknowledge.service     # graceful: releases locks
systemctl --user status openknowledge.service
podman ps --format '{{.Names}} {{.Status}}' | grep openknowledge
journalctl --user -u openknowledge.service -f   # container stdout/stderr
podman logs openknowledge                        # server banner + warnings
```

Health: podman-native healthcheck (fetch `127.0.0.1:3312` in-container,
30s interval) — `Up (healthy)` in `podman ps` is the green light.

Restart ingress (vhost changes) — WARNING, tunnel coupling: the
devbox-exception cloudflared tunnel shares caddy's network namespace, so
follow the exact sequence in docs/affine-selfhost.md ("Restart the
ingress"). Tested twice during this deployment (2026-12-16), zero wedges.

## Crash/lock recovery (beta-software corner)

State machine observed live:

- **Clean stop** (systemctl stop / SIGTERM): the server removes its
  `server_authority` row and `server.lock`; next start is clean.
- **Unclean kill** (SIGKILL / power loss): stale authority row (pid 1) +
  stale lock are left behind. The NEXT start self-heals — log lines
  `took over a lease left by another holder` (fence token increments) and
  `Corrupt lock file … replacing` — and was serving again ~35s after boot
  in the live test.
- **The wedge to know about**: overlapping/parallel `start` attempts renew
  the dead holder's lease between them, so each attempt prints
  `OpenKnowledge is already opening this folder (pid 1)` (pid 1 is the
  container init, always "alive"), waits 120s, then refuses with
  `OK_START_ERROR … was not ready within 120 seconds`. This bit during
  initial bring-up (several manual attempts racing each other). Recovery:
  make sure nothing is attempting (stop the unit), wait out the 240s lease
  TTL, start again. Last-resort surgery (snapshot first, then delete the
  two stale rows) is documented here only because it was needed once:

```bash
systemctl --user stop openknowledge.service
cp /srv/openknowledge/state/local/server-authority.sqlite /tmp/sa-backup.sqlite
cp /srv/openknowledge/state/brains/<brain-id>/project.sqlite /tmp/project-backup.sqlite
podman run --rm -v /srv/openknowledge/state:/st \
  localhost/openknowledge:1.0.0-beta.0 node -e "
const B=require('/usr/local/lib/node_modules/@inkeep/openknowledge/node_modules/better-sqlite3');
const sa=new B('/st/local/server-authority.sqlite');
sa.prepare('DELETE FROM server_authority WHERE pid=1').run(); sa.close();
const p=new B('/st/brains/<brain-id>/project.sqlite');
p.prepare('DELETE FROM leases').run(); p.close();"
rm -f /srv/openknowledge/brain/.openknowledge/local/server.lock \
      /srv/openknowledge/brain/.openknowledge/local/last-port
systemctl --user start openknowledge.service
```

(the brain-id is the `brn_…` directory name under
`/srv/openknowledge/state/brains/`; the sqlite module path is the npm
global layout inside the image.)

## MCP write path (what the secretary skill will call)

The secretary skill itself is KS-3 (issue #130): its daily loop, the
`ks_mcp.mjs` client it uses for this path, deployment and the live-cycle
record live in **docs/knowledge-secretary.md** (canonical skill copies in
`docs/ks-applied/`). This section documents the underlying endpoint.

- Endpoint: `http://openknowledge:3312/brain-mcp` from any devbox-shared
  container (streamable HTTP MCP; `Host: localhost:3312` header required —
  defense 3 above). This container-to-container path does NOT touch caddy
  and is unaffected by the TLS switch (re-verified live). Through the
  vhost: `https://ok.joechowhk.internal/brain-mcp` (curl needs `-k` until
  the owner trusts the Caddy CA).
- Handshake: POST `initialize` (protocol 2025-03-26) → capture the
  `mcp-session-id` response header → POST `notifications/initialized` →
  then `tools/list` / `tools/call`.
- Tools (13): `exec, properties, versions, skills, skill_registry, search,
  comments, trash, upload, read_asset, links, settings, brains`. The write
  path the stage plan names is **exec / properties / comments**:
  - `exec` = bash against the brain folder (text files only, brain-root
    cwd, redirection/pipes supported) — page create/update ride on it.
  - `comments` op kinds: `create` (`target: {kind:"document"}`, or passage
    /property targets; `visibility: shared|private`; required: kind,
    visibility, body), `list`, `get`, `update`, `delete`,
    `create_message`, … — the question carrier.
- Verifier: `scripts/ok-mcp-verify.mjs` in this repo. Run from any
  devbox-shared container (evidence JSON per step lands in `/evidence`):

```bash
podman run --rm --network systemd-devbox-shared \
  -v /mnt/c/Users/JoeCHK/activity-daemon/main/scripts/ok-mcp-verify.mjs:/client/ok-mcp-verify.mjs:ro \
  -v /tmp/ok-mcp-evidence:/evidence \
  --entrypoint node localhost/openknowledge:1.0.0-beta.0 \
  /client/ok-mcp-verify.mjs openknowledge write
```

Committed request/response evidence: `docs/ok-applied/evidence/` (full
write run) and `docs/ok-applied/evidence-post-restart/` (handshake after a
service restart; its `tools/list` response was byte-identical to the
primary run's, so only the request is kept). MCP session IDs in the
committed evidence are redacted — they are credentials for the session
they belong to.

## Backup / retention (acceptance 3)

- The brain folder is plain markdown + a git repo (`main`). Content
  retention = git history; page-level version history and Trash are also
  app-managed (`versions` / `trash` MCP tools).
- `.openknowledge/local/` (machine identity, locks, session tokens) is
  auto-ignored by the app's own `.openknowledge/.gitignore` and never
  committed.
- `/srv/openknowledge` is NOT yet in the offsite r2-backup set — same
  posture as AFFiNE at its stage 1; a future issue can add it. The
  `state/` dir is derived (rebuilt from markdown with
  `openknowledge start --reimport` if lost), so the git repo is the real
  asset to protect.
- Database rebuild: `systemctl --user stop openknowledge.service`, then a
  one-off `podman run … openknowledge start --reimport --idle-shutdown off
  -p 3311` in the brain, then start the unit again.

## Upgrade (release path)

1. Check the newest beta: `npm view @inkeep/openknowledge dist-tags`
   (useful reference: the upstream docs at docs.openknowledge.com).
2. Bump the pinned version in BOTH the `Containerfile` and the quadlet
   `Image=` tag; rebuild:
   `cd /opt/openknowledge && podman build -t localhost/openknowledge:<ver> .`
3. `systemctl --user daemon-reload && systemctl --user restart
   openknowledge.service`, watch `podman logs`, then run the MCP verifier
   (`write` mode) and curl the vhost.

## Verification record (2026-12-16, live)

- Build: `localhost/openknowledge:1.0.0-beta.0` (node v24.24.0 in-image;
  CLI banner `openknowledge v1.0.0-beta.0`).
- Service: `openknowledge.service` active, container `Up (healthy)`;
  survives `systemctl --user restart` — canary page (create + update)
  intact after restart, UI/MCP answering again.
- Editor UI: `curl -sI https://ok.joechowhk.internal` → HTTP/2 200
  (`Content-Type: text/html`, OpenKnowledge SPA) from WSL **and** from the
  Windows host (`curl.exe -k` → 200). Diagnosed live before the fix: the
  served main bundle (`assets/index-D3XSCimg.js`) contains the
  `randomUUID` call that crashed the plain-http tab.
- MCP write path from ANOTHER container on devbox-shared (throwaway from
  the same image): create page (`exec` mkdir+cat, `wrote […ks2-canary.md
  op=create bytes=182]`), readback, update page (append, version
  `…e84.1` → `…e84.2`), comment thread created
  (`thr_7dz8m2xxcd8yn9zwfxg5cbtyw1`, shared, document target) and listed
  back — evidence files committed under `docs/ok-applied/evidence/`.
- Brain git repo: initialized on `main`; `.gitignore` + the app's own
  `.openknowledge/.gitignore` keep machine-local state (`local/`,
  `worktrees/`) out; 2 commits (init + settings/canary).
- Caddy restart sequence run 2x per the affine runbook; no wedges; other
  vhosts verified untouched (`workspace`, `hub` unaffected).

### TLS regression fix (2026-12-16, live; #129 follow-up)

- Symptom (owner): ok.joechowhk.internal tab errors on load —
  "crypto.randomUUID is not a function". Diagnosis confirmed: secure
  contexts (https/localhost) only expose `crypto.randomUUID`; the main
  bundle calls it and the vhost was plain http.
- Fix: the ok vhost block switched to the documented future path —
  scheme-less site block + `tls internal` (Caddy CA, git-vhost pattern);
  http leg auto-308s to https. Applied with the documented
  cloudflared-coupled reload sequence (3rd run, no wedge).
- Verified after the switch:
  - `curl -skI https://ok.joechowhk.internal` → HTTP/2 200 (WSL);
    `curl.exe -sk` → 200 (Windows).
  - `curl -sI http://ok.joechowhk.internal` → 308 Permanent Redirect,
    `Location: https://ok.joechowhk.internal/`.
  - Cert issuer: `CN=Caddy Local Authority - ECC Intermediate` (the devbox
    internal CA — owner sees a cert warning until the CA is trusted).
  - Header surgery intact on both legs: `/v1/docs` over https → 200 (the
    loopback-Host and forwarding-header rewrites still pass the app's
    local-first checks).
  - Other vhosts unaffected: hub http 200 / https 200, git http 200 /
    https 200, timesheet-prod untouched; `devbox-caddy` and
    `devbox-cloudflared` active, no podman wedge.
  - Container-to-container MCP (openknowledge:3312 direct, no caddy):
    full verifier `write` run green — update (version `…e84.2` → `…e84.3`)
    and comment thread `thr_78zyg0rjg28hqsjg8d2j39gb9m` created + listed.
    (The `create` step's overwrite-unread refusal is the app's correct
    concurrency guard against re-running the verifier on an existing
    canary — the MCP transport itself answered 200.)
- Owner follow-up (PM): offer the Caddy root CA trust install; until then
  the browser cert warning click-through restores the full UI.

### Origin-gate regression fix (2026-12-17, live; #129 follow-up 2)

- Symptom (owner): editor shell loads but the app reports "This brain's
  server stopped / Your edits are kept in this window. Restart the server
  to keep saving." Server was healthy the whole time — the logs showed 403
  `urn:openknowledge:error:invalid-origin` from `api-origin-gate`.
- Diagnosis confirmed live: browsers send `Origin` on same-origin non-GET
  requests and WS handshakes; the gate admits only the app's single
  self-origin (`http://localhost:3312` as seen through the Host rewrite —
  probed: that value 200, the vhost origin and every other value 403,
  `Origin: null` also 403, Referer ignored). No config allowlist exists
  (gate hooks are code-level injection points, not settings).
- Fix: `header_up -Origin` in the ok vhost block — Origin stripped before
  the app; the gate's documented no-Origin (CLI/agent) admission path
  applies. Browser calls are same-origin so CORS never blocks them
  (verified: the app emits no Access-Control-Allow-Origin on admitted
  requests). Applied with the documented cloudflared-coupled reload
  sequence (4th run, no wedge).
- Before/after (WSL, `https://ok.joechowhk.internal/v1/docs` with
  `Origin: https://ok.joechowhk.internal`):
  - Before the fix: **403** `urn:openknowledge:error:invalid-origin`.
  - After the fix: **200**. Same for the UI page and from Windows
    (`curl.exe -k` + Origin → 200).
  - Write path with browser Origin: POST `/brain-mcp` `tools/call` (`exec`
    `true`) → **200**, exitCode 0.
- Unaffected paths re-verified after the fix: container-to-container MCP
  (openknowledge:3312 direct) full verifier `write` run green — update
  (version `…e84.3` → `…e84.4`, commentCount 2) and comment thread
  `thr_072j5ye6gv91n9m76zpd30q4q2` created + listed; TLS legs unchanged
  (https 200 / http 308); hub http+https 200, git http 200; caddy +
  cloudflared active, no wedge.

### collabUrl regression fix (2026-12-17, live; #129 follow-up 3)

- Symptom (owner): third "This brain's server stopped" regression. The
  server was healthy throughout — the collab WebSocket was the failure:
  the browser got `ERR_CONNECTION_REFUSED` and the socket closed 1006.
- Root cause confirmed live: `/api/config` derives `collabUrl` from the
  request Host — `localhost:3312` after the loopback-Host rewrite — so
  the app answered `ws://localhost:3312/collab`, an address only
  reachable on the server's own loopback. The browser obeyed it and
  could not connect (defense 5 above). Header surgery cannot fix this:
  the app is plain http behind the edge and can never emit `wss`
  itself.
- Fix: the ok vhost block gained a `handle /api/config` block — caddy
  serves this one endpoint itself from a static JSON provisioned into
  the caddy data volume
  (`devbox-caddy-data:/data/static/ok-api-config.json`; mirror:
  docs/ok-applied/ok-api-config.json). `collabUrl` is the page-origin
  `wss://ok.joechowhk.internal/collab`; every other field mirrors the
  live upstream response (2026-12-17 snapshot). Inline `respond` bodies
  are unusable here — Caddyfile placeholder expansion eats the JSON
  braces — hence the static file. The `handle` block takes `/api/config`
  out of the `reverse_proxy` path; every other route still goes upstream
  with the header surgery unchanged.
- Provisioning / re-provisioning: the override JSON lives in the caddy
  data volume and survives caddy restarts, but an APP upgrade can change
  the upstream `/api/config` shape and leave the static override stale —
  re-run the diff below after app upgrades.
  1. Diff against the live upstream: comment out the `handle
     /api/config` block in the ok vhost, reload caddy (the documented
     cloudflared-coupled sequence in docs/affine-selfhost.md),
     `curl -sk https://ok.joechowhk.internal/api/config`, diff the
     output against docs/ok-applied/ok-api-config.json, restore the
     block, reload again.
  2. If the shape changed: update docs/ok-applied/ok-api-config.json to
     match (keeping `collabUrl` at the page-origin wss value), provision
     it into the volume
     (`podman cp docs/ok-applied/ok-api-config.json
     devbox-caddy:/data/static/ok-api-config.json`), keep it
     world-readable (the live file is 0755).
  3. Verify: `curl -sk https://ok.joechowhk.internal/api/config`
     returns the override with
     `"collabUrl": "wss://ok.joechowhk.internal/collab"`.
- Verification record (PM-verified 2026-12-17, live):
  - `/api/config` through the vhost serves the override JSON with the
    page-origin wss collabUrl — byte-identical to the
    docs/ok-applied/ok-api-config.json mirror.
  - The collab WebSocket itself is proven through this vhost: upgrade
    handshake accepted and the connection stable for 35s with Origin
    stripped (defense 4's no-Origin admission carries this path too).

### OpenCode chat agent (2026-12-17, live; #140)

- Image rebuilt with `opencode-ai@1.19.6` + the provider config; quadlet
  gained six `Environment=` kill-switches and seven `--add-host` DNS
  blocks. Container recreated (`systemctl --user restart`): healthy again
  in ~35s. First swap attempt hit the podman-4.9 quadlet-key gotcha above
  (`Env=` unsupported, generator aborted the unit while the old container
  kept running without a restart policy); fixed with
  `Environment=`/`PodmanArgs=` and a manual generator run before
  `daemon-reload` — the documented procedure now.
- Brain survived the swap: knowledge/ pages unmodified (git status clean
  for knowledge/), owner-created untracked dirs (`.agents/`, `Project/`)
  intact. The git deltas visible around the swap (3 ks3-* canary
  deletions, the Project/ move) are pre-swap owner activity — journal
  timestamps 01:27-01:39, swap at 01:58.
- Harness detection: the app's direct probe (`isLaunchable` over the app
  process PATH — the same lookup replicated live in-container) resolves
  `opencode` at `/usr/local/bin/opencode`, so the acp-harness reports it
  present without ever reaching the login-shell PATH capture that fails
  in a container (the WARN the five absent CLIs still log). The WARN
  batch therefore shrinks to claude/codex/cursor/gemini/pi.
- OpenCode completion through Lemonade, inside the LIVE container (env
  kill-switches + DNS blocks in effect): "What is 17 multiplied by 4?"
  answered "68"; the streamed call logs `providerID=lemonade
  modelID=Qwen4-35B-A3B-GGUF`. Evidence:
  `docs/ok-applied/evidence-opencode-swap/opencode-completion.txt`.
- Zero-external verified: the completion succeeds with opencode.ai,
  models.dev, npmjs, sentry, iconify all resolving to 0.0.0.0 in the
  container and no egress other than the Lemonade endpoint; no runtime
  npm fetch (the provider SDK resolves from the binary bundle; no
  data-dir package install observed).
- Regression sweep after the swap (evidence:
  `docs/ok-applied/evidence-opencode-swap/post-swap-sweep.txt`): MCP
  verifier full `write` run green (10/10 steps HTTP 200, canary create +
  readback + update + comment thread, evidence JSONs in the same dir);
  collab WS `/collab/thread` through the vhost upgrades **101** (live
  browser traffic reconnected + synthetic probe); ok https 200 / http
  308; hub + git 200/200 on both legs; caddy + cloudflared active, no
  wedge.
- Owner browser-side step (panel shows the agent and a chat turn
  replies) remains with the owner per the issue.
