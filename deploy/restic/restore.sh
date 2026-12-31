#!/bin/sh
# Restore a restic snapshot (default: the latest) into a fresh OwnHealth stack: a new database volume
# and a new data volume, with the app not started yet. The profile keys come from keyring.json in the
# keyring folder, which is not in the snapshot; without it, or when it lacks a key of the snapshot,
# nothing is loaded. OWNHEALTH_ALLOW_MISSING_KEYS=1 loads every record anyway, and the files only of
# the profiles whose key the keyring holds (deploy/README.md "Restore"). Nothing is loaded either when a
# file of the snapshot is missing or damaged. OWNHEALTH_ALLOW_MISSING_FILES=1 loads everything else and
# says at the end that the restore is incomplete, also when restic itself cannot read a file: it then runs
# restic a second time, and goes on only when that fails too. Afterwards it checks every
# profile's state_hash against the manifest and exits 1 on any difference. `docker compose up -d`
# afterwards runs the admin service, which grants the app role its rows on the restored tables. Steps:
# deploy/README.md "Restore".
#
#   docker compose up -d db
#   ./deploy/restic/restore.sh
#   docker compose up -d
set -eu
. "$(dirname "$0")/common.sh"
RUN=${OWNHEALTH_RUN-docker compose run --rm -T admin}
FLAGS=
CHOSEN=
TRIES=1
if [ "${OWNHEALTH_ALLOW_MISSING_KEYS:-}" = 1 ]; then
  FLAGS=--allow-missing-keys
  CHOSEN='OWNHEALTH_ALLOW_MISSING_KEYS=1 '
fi
if [ "${OWNHEALTH_ALLOW_MISSING_FILES:-}" = 1 ]; then
  FLAGS="$FLAGS --allow-missing-files"
  CHOSEN="${CHOSEN}OWNHEALTH_ALLOW_MISSING_FILES=1 "
  TRIES=2
fi

# The dump carries the app role's grants, so the role must exist before pg_restore loads them.
# compose.yaml mounts app-role.sh into the admin container; elsewhere (OWNHEALTH_RUN="") it is skipped.
ROLE=${OWNHEALTH_APP_ROLE_SCRIPT:-/opt/ownhealth-db/app-role.sh}
# Name the snapshot once: a retry of a restore that stopped must load the same one, and "latest" may
# name a newer snapshot by then (deploy/README.md "Restore").
if ! LIST=$($RUN restic snapshots --json --host ownhealth --tag ownhealth "$SNAPSHOT"); then
  log "restic could not list snapshot $SNAPSHOT (its error is above)"
  exit 1
fi
# restic ignores --host and --tag for an explicit id, so check them here. The list is one line of JSON.
ID=$(printf '%s\n' "$LIST" | tr ',' '\n' | sed -n 's/.*"short_id": *"\([0-9a-f]*\)".*/\1/p')
HOST=$(printf '%s\n' "$LIST" | tr ',' '\n' | sed -n 's/.*"hostname": *"\([^"]*\)".*/\1/p')
TAGS=$(printf '%s\n' "$LIST" | sed -n 's/.*"tags": *\[\([^]]*\)\].*/\1/p')
case $ID in "" | *[!0-9a-f]*) HOST= ;; esac
case "$HOST,$TAGS," in
  'ownhealth,'*'"ownhealth",'*) ;;
  *)
    log "$SNAPSHOT is not one snapshot with host ownhealth and tag ownhealth"
    exit 1
    ;;
esac
# A retry from a new shell must reach the same Compose project.
AGAIN=${COMPOSE_PROJECT_NAME:+COMPOSE_PROJECT_NAME=$COMPOSE_PROJECT_NAME }
START=$AGAIN
AGAIN=$AGAIN$CHOSEN
log "restoring snapshot $ID; to retry this restore, run it again with the same id: ${AGAIN}./deploy/restic/restore.sh $ID"
# Its own run folder, like restore-test.sh, so a restore test that runs meanwhile leaves it alone.
HERE="$SCRATCH/run-$(date +%s)-$$"
# Other run folders are left to restore-test.sh's sweep of stale ones.
# restic exits 1 when it could not read some of the files, and restores the others. A short outage gives the
# same code, so one failure is not enough to go on without them. Every other code stops, and so does a database
# dump or a manifest that restic cannot read.
status=0
REPORT=$($RUN sh -c "fetch() {
    restic restore --quiet --host ownhealth --tag ownhealth '$ID:$STAGING' --target '$HERE' >&2 && return
    code=\$?
    [ \$code -eq 1 ] && [ $TRIES -eq 2 ] || return \$code
    echo 'restic could not read everything in snapshot $ID (its errors are above): trying once more' >&2
    restic restore --quiet --host ownhealth --tag ownhealth '$ID:$STAGING' --target '$HERE' >&2 && return
    code=\$?
    [ \$code -eq 1 ] || return \$code
    # Never go on with a dump or a manifest that restic could not read: fetch these two again by themselves.
    # An include that matches nothing ends with 0 too, so look for the files, and load the ones from here.
    if ! restic restore --quiet --host ownhealth --tag ownhealth '$ID:$STAGING' --target '$HERE/again' \
      --include /db.dump --include /manifest.json >&2 ||
      [ ! -s '$HERE/again/db.dump' ] || [ ! -s '$HERE/again/manifest.json' ] ||
      ! mv -f '$HERE/again/db.dump' '$HERE/again/manifest.json' '$HERE/'; then
      echo 'restic cannot read the database dump or the manifest of snapshot $ID: restore another snapshot.' \
        'Nothing was loaded' >&2
      return 1
    fi
    echo 'restic could not read everything in snapshot $ID the second time either (its errors are above):' \
      'going on with the files it could read, because OWNHEALTH_ALLOW_MISSING_FILES=1 is set' >&2
  }
  { [ ! -f '$ROLE' ] || sh '$ROLE'; } && fetch \
  && ownhealth restore $FLAGS '$HERE'; status=\$?; rm -rf '$HERE'; exit \$status") || status=$?
[ -z "$REPORT" ] || printf '%s\n' "$REPORT"
[ "$status" -eq 0 ] || exit "$status"
case $REPORT in
  *'"fault": '*) log "restored WITHOUT the files named above, so this install is incomplete; start the app with: ${START}docker compose up -d" ;;
  *) log "restored; start the app with: ${START}docker compose up -d" ;;
esac
