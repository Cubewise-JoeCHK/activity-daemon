# docs/affine-applied/ — mirrors of the deployed AFFiNE files

**The AFFiNE stack is RETIRED (2026-12-16, activity-daemon#133).** These
mirrors are kept as the revival reference; nothing was deleted on the box.
Full retirement record and revival steps: the RETIRED banner at the top of
`docs/affine-selfhost.md`.

Per-file status after retirement:

| File | Live-box counterpart | Status |
| --- | --- | --- |
| `affine.container` | `~/.config/containers/systemd/affine.container` | on disk, unit **masked** (stopped) |
| `affine-postgres.container` | `~/.config/containers/systemd/affine-postgres.container` | on disk, unit **masked** (stopped) |
| `affine-redis.container` | `~/.config/containers/systemd/affine-redis.container` | on disk, unit **masked** (stopped) |
| `affine.network` | `~/.config/containers/systemd/affine.network` | on disk, unit **masked** (stopped) |
| `affine.target` | `~/.config/systemd/user/affine.target` | on disk, unit **disabled** |
| `affine-migration.service` | `~/.config/systemd/user/affine-migration.service` | on disk, unit **static** (reachable only via the target) |
| `affine.env.example` | `/opt/affine/quadlets/env/affine.env` (real values, 0600) | on disk, unused while stopped |
| `affine-postgres.env.example` | `/opt/affine/quadlets/env/affine-postgres.env` (real values, 0600) | on disk, unused while stopped |
| `config.json` | `/opt/affine/config/config.json` (real crypto key, never committed) | on disk, unused while stopped |
| `healthcheck.js` | `/opt/affine/config/healthcheck.js` | on disk |
| `backup.sh` | `/opt/affine/scripts/backup.sh` | on disk; **cron removed** (#133) — dumps are manual-only now |
| `caddyfile-block.conf` | (none — block removed from `/opt/infrastructure/Caddyfile`) | **NOT APPLIED**, revival reference only |

Data retained on the box: `/srv/affine/{postgres,storage,backups}`, including
the final verified dump `affine-db-20261216-210106.sql.gz` (94 KB,
restore-tested 91/91 tables).

Env files are mirrored as `.example` — the real ones hold a generated
password and are never committed.
