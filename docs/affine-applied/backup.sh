#!/bin/bash
#
# backup.sh — AFFiNE postgres dump (rootless podman), activity-daemon #120.
#
# Dumps the AFFiNE doc/metadata database (container affine-postgres) to a
# timestamped gzip under /srv/affine/backups, keeping the newest KEEP dumps.
# File/blob uploads are NOT in the dump — they live as plain files at
# /srv/affine/storage and are restored by keeping that tree; restore = stop
# the stack, empty /srv/affine/postgres, start postgres alone, then
#   podman exec -i affine-postgres psql -U affine -d affine < dump.sql
#
# Designed to run from host cron (no image dependency). Run manually to test:
#   /opt/affine/scripts/backup.sh
#
# Cron entry (daily 04:00, staggered after the 03:00 TM1 backup and before
# the 04:30 r2-backup timer) — rootless podman needs the user's runtime dir;
# user cron has no catch-up, a missed night just skips (same as the TM1 line):
#   0 4 * * * XDG_RUNTIME_DIR=/run/user/1000 /opt/affine/scripts/backup.sh >> /srv/affine/backups/cron.log 2>&1

set -uo pipefail

BACKUP_ROOT=/srv/affine/backups
CONTAINER=affine-postgres
KEEP=14
LOG_FILE="${BACKUP_ROOT}/backup.log"

log() { printf '[%s] %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*" | tee -a "$LOG_FILE" >&2; }

mkdir -p "$BACKUP_ROOT"
STAMP="$(date +%Y%m%d-%H%M%S)"
archive="${BACKUP_ROOT}/affine-db-${STAMP}.sql.gz"

state="$(podman inspect -f '{{.State.Running}}' "$CONTAINER" 2>/dev/null || echo false)"
if [ "$state" != "true" ]; then
  log "FAIL  container '${CONTAINER}' not running (state=${state})"
  exit 1
fi

if podman exec "$CONTAINER" pg_dump -U affine -d affine 2>>"$LOG_FILE" | gzip > "$archive"; then
  size="$(du -h "$archive" | cut -f1)"
  log "OK    wrote ${archive##*/} (${size})"
else
  log "FAIL  pg_dump failed (see log above)"
  rm -f "$archive"
  exit 1
fi

prune_count=0
while read -r old; do
  [ -n "$old" ] || continue
  rm -f "$old" && prune_count=$((prune_count + 1))
done < <(ls -1dt "${BACKUP_ROOT}"/affine-db-*.sql.gz 2>/dev/null | tail -n +$((KEEP + 1)))
[ "$prune_count" -gt 0 ] && log "INFO  pruned ${prune_count} old dump(s) (keeping ${KEEP})"
exit 0
