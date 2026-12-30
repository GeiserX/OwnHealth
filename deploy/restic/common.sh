# Shared settings for the restic scripts. Sourced, not run.
#
# Every command runs in a one-off `admin` container: the app image, which ships restic and the
# PostgreSQL 17 client, connected as the database owner, with RESTIC_REPOSITORY and
# RESTIC_PASSWORD_FILE in its environment (restic.env, or .env on older installs). Run the scripts from
# the folder that holds compose.yaml. OWNHEALTH_RUN replaces the `docker compose ...` prefix, for
# example OWNHEALTH_RUN="" to run everything on this machine.

# The staging directory sits on the data volume, so `ownhealth backup` hard-links the blobs into it
# instead of copying them. restic stores it under this path; restore.sh and restore-test.sh read it back.
STAGING=${OWNHEALTH_BACKUP_STAGING:-/data/backups/staging}
SCRATCH=${OWNHEALTH_RESTORE_DIR:-/data/backups/restore}
SNAPSHOT=${1:-latest}

log() { printf '%s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >&2; }

# The time restic prints for a snapshot (2026-12-25T10:11:12.123456789+01:00) in seconds since 1970,
# or nothing when it is not such a time. In awk, because `date -d` reads this form only in GNU date.
epoch_of() {
  printf '%s\n' "$1" | awk '
    /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]:[0-9][0-9]:[0-9][0-9](\.[0-9]+)?(Z|[+-][0-9][0-9]:[0-9][0-9])$/ {
      y = substr($0, 1, 4) + 0; m = substr($0, 6, 2) + 0; d = substr($0, 9, 2) + 0
      s = substr($0, 12, 2) * 3600 + substr($0, 15, 2) * 60 + substr($0, 18, 2)
      if ($0 !~ /Z$/) {
        z = substr($0, length($0) - 5)
        off = substr(z, 2, 2) * 3600 + substr(z, 5, 2) * 60
        s += (z ~ /^-/) ? off : -off
      }
      if (m <= 2) { y--; m += 12 } # count from March, so a leap day ends its year
      days = 365 * y + int(y / 4) - int(y / 100) + int(y / 400) + int((153 * (m - 3) + 2) / 5) + d - 719469
      printf "%.0f\n", days * 86400 + s
    }'
}

# Seconds since 1970 as RFC 3339 in UTC. GNU and busybox date take -d @N, BSD date takes -r N.
utc() { date -u -d "@$1" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -r "$1" +%Y-%m-%dT%H:%M:%SZ; }
