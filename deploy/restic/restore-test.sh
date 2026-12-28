#!/bin/sh
# Prove a backup restores: take a restic snapshot (default: the latest), load it into a scratch
# database next to the live one with the profile keys from keyring.json, and compare row counts, blob
# hashes and every profile's state_hash with the manifest written at backup time. Prints the report.
#
# A restore that works says nothing about how old the snapshot is, so the run logs that apart and writes
# it to backups/restore-test.json on the data volume (deploy/README.md "Restore test"). Set
# OWNHEALTH_BACKUP_MAX_AGE_HOURS to the age a snapshot may have. Exit codes:
#   0  the restore works; with a maximum age set, the snapshot is also within it
#   3  the restore works, but the snapshot is older than the maximum age, or its time is in the future
#   1  no snapshot, or a difference; any other code is a restic or docker error
#
#   ./deploy/restic/restore-test.sh            # the latest snapshot
#   ./deploy/restic/restore-test.sh 4be1a2c3   # one snapshot
#   cron: 45 4 * * 0 cd /opt/ownhealth && OWNHEALTH_BACKUP_MAX_AGE_HOURS=26 ./deploy/restic/restore-test.sh >> backup.log 2>&1
#
# The live database and blob store are only read. A backup that was never restored counts as missing.
set -eu
. "$(dirname "$0")/common.sh"
RUN=${OWNHEALTH_RUN-docker compose run --rm -T admin}
MAX_AGE=${OWNHEALTH_BACKUP_MAX_AGE_HOURS:-}

# Each run restores into a folder of its own, so a run never deletes the archive that another run's
# check is still reading. A folder whose run started a day ago or more is one a stopped run left.
# Anything else there is a leftover too: versions before 1.0 restored straight into the folder.
CHECKED=$(date +%s)
HERE="$SCRATCH/run-$CHECKED-$$"

STATE=running ID='' TAKEN='' AGE='' FINISHED=''
quoted() { if [ -n "$1" ]; then printf '"%s"' "$1"; else printf null; fi; }
# Replace the record in one step, unless a run that started later owns it: that one may be stopped before it
# has verified anything. The start times come from the clock, so a clock that was set back must not decide
# who owns the record: a run that began in the future by now writes nothing, and a record more than a minute
# ahead is replaced. It fails when an older record is still there.
record() {
  STARTED=${HERE##*/run-}
  if [ "$(date +%s)" -lt "${STARTED%-*}" ]; then
    log "the clock was set back since this run started, so it cannot tell which run is the latest"
    return 1
  fi
  case $STATE in current | overdue | future | no_schedule) ok=true ;; *) ok=false ;; esac
  json=$(printf '{"run":"%s","state":"%s","verified":%s,"checked_at":"%s"' "${HERE##*/}" "$STATE" "$ok" "$(utc "$CHECKED")"
    printf ',"snapshot_id":%s,"snapshot_time":%s' "$(quoted "$ID")" "$(quoted "${TAKEN:+$(utc "$TAKEN")}")"
    printf ',"snapshot_age_seconds":%s,"max_age_hours":%s' "${AGE:-null}" "${MAX_AGE:-null}"
    printf ',"restore_finished_at":%s' "$(quoted "${FINISHED:+$(utc "$FINISHED")}")"
    printf ',"restore_seconds":%s}' "$([ -z "$FINISHED" ] && echo null || echo $((FINISHED - CHECKED)))")
  # shellcheck disable=SC2016 # expanded by the inner shell
  $RUN sh -c 'f=${OWNHEALTH_DATA_DIR:-/data}/backups/restore-test.json
    d=${f%/*} me=${2#run-}
    mkdir -p "$d" || { [ ! -e "$f" ]; exit; }
    [ ! -d "$f" ] || { echo "$f is a folder" >&2; exit 1; }
    exec 9<"$d" || exit 1
    if command -v flock >/dev/null; then flock -w 60 9 || exit 1; fi # one run at a time from here on
    owner=
    if [ -e "$f" ]; then
      owner=$(sed -n "s/^{\"run\":\"run-\([0-9][0-9]*-[0-9][0-9]*\)\".*/\1/p" "$f") || exit 1
    fi
    if [ -n "$owner" ] && [ "${owner%-*}" -le $(($(date +%s) + 60)) ] &&
      { [ "${owner%-*}" -gt "${me%-*}" ] ||
        { [ "${owner%-*}" -eq "${me%-*}" ] && [ "${owner#*-}" -gt "${me#*-}" ]; }; }; then
      echo "a run that started later owns $f, so this run leaves it" >&2
      exit 0
    fi
    { printf "%s\n" "$1" >"$f.$2" && mv -f "$f.$2" "$f"; } ||
      { rm -f "$f.$2"; [ ! -e "$f" ]; }' record "$json" "${HERE##*/}"
}
failed() { # exit code, reason
  log "restore test FAILED: $2"
  if [ "$1" -eq 3 ]; then exit 1; fi # 3 is kept for a restore that works
  exit "$1"
}

# A bad setting must not end up in the record, and must not leave the record of an older run either.
BAD=
case $MAX_AGE in 0* | *[!0-9]* | ???????*) BAD=$MAX_AGE MAX_AGE='' ;; esac
# Until this run has verified something, the record must not show the result of an older run.
record || failed 1 "the record of the last run could not be replaced (the error is above)"
# Remove this run's folder however the run ends: a restore that fails part way would leave its partial
# copy for a day, and a retry meanwhile would restore a second copy beside it.
finish() {
  $RUN rm -rf "$HERE" || true
  if [ "$STATE" = running ]; then STATE=failed; fi
  record || log "the record could not be written; it still says that this run verified nothing"
}
trap finish EXIT
[ -z "$BAD" ] || failed 1 "OWNHEALTH_BACKUP_MAX_AGE_HOURS=$BAD is not a whole number of hours, such as 26"

# shellcheck disable=SC2016 # expanded by the inner shell
$RUN sh -c 'now=$(date +%s); for d in "$1"/* "$1"/.[!.]* "$1"/..?*; do
  [ -e "$d" ] || [ -L "$d" ] || continue
  case ${d##*/} in
    run-*)
      t=${d##*/run-}; t=${t%%-*}
      case $t in "" | *[!0-9]*) ;; *) [ $((now - t)) -ge 86400 ] || continue ;; esac
      ;;
  esac
  rm -rf "$d"
done' sweep "$SCRATCH" || failed "$?" "the folder for restores could not be cleaned (the error is above)"
# With no match restic warns and gives an empty list with exit code 0, so that is "missing" and not "failed".
# Name the snapshot once: "latest" may name a newer one by the time restic restores it, and the age must
# be that of the snapshot that was checked.
status=0
LIST=$($RUN restic snapshots --json --host ownhealth --tag ownhealth -- "$SNAPSHOT") || status=$?
[ "$status" -eq 0 ] || failed "$status" "restic could not list snapshot $SNAPSHOT (its error is above)"
CHECKED=$(date +%s)
# restic ignores --host and --tag for an explicit id, so check them here, as restore.sh does.
field() { printf '%s\n' "$LIST" | tr ',' '\n' | sed -n "s/.*\"$1\": *\"\([^\"]*\)\".*/\1/p"; }
# Whole strings, so a ] inside a tag does not end the list.
TAGS=$(printf '%s\n' "$LIST" | sed -nE 's/.*"tags": *\[(("([^"\\]|\\.)*",?)*)\].*/\1/p')
FOUND=$(field id)
case $FOUND in "" | *[!0-9a-f]*) FOUND='' ;; esac
[ "$(field hostname)" = ownhealth ] || FOUND=''
case ",$TAGS," in *',"ownhealth",'*) ;; *) FOUND='' ;; esac
if [ -z "$FOUND" ]; then
  STATE=missing
  failed 1 "no backup: $SNAPSHOT is not one snapshot with host ownhealth and tag ownhealth"
fi
ID=$FOUND
TAKEN=$(epoch_of "$(field time)")
[ -n "$TAKEN" ] || failed 1 "restic gave no time for snapshot $ID"
AGE=$((CHECKED - TAKEN)) # both in whole seconds, so the age can be up to a second off

log "restic restore $ID"
$RUN restic restore --quiet --host ownhealth --tag ownhealth "$ID:$STAGING" --target "$HERE" >&2 || status=$?
[ "$status" -eq 0 ] || failed "$status" "restic could not restore snapshot $ID (its error is above)"
$RUN ownhealth verify-restore "$HERE" || status=$?
[ "$status" -eq 0 ] || failed "$status" "snapshot $ID did not pass the check"

FINISHED=$(date +%s)
if [ "$FINISHED" -lt "$CHECKED" ]; then
  FINISHED=''
  failed 1 "the clock was set back during the check, so the age of the snapshot is not known; run it again"
fi
log "snapshot $ID was taken at $(utc "$TAKEN"); the restore took $((FINISHED - CHECKED)) s"
if [ "$AGE" -lt 0 ]; then
  STATE=future
  WHY="the time of the snapshot is in the future, so its age is unknown"
elif [ -z "$MAX_AGE" ]; then
  STATE=no_schedule
  WHY="the snapshot is $((AGE / 3600)) h old; OWNHEALTH_BACKUP_MAX_AGE_HOURS is not set, so this run does not say if the backup is recent enough"
elif [ "$AGE" -gt $((MAX_AGE * 3600)) ]; then
  STATE=overdue
  WHY="the snapshot is $((AGE / 3600)) h old, over the maximum of $MAX_AGE h, so a newer backup is overdue"
else
  STATE=current
  WHY="the snapshot is $((AGE / 3600)) h old, within the maximum of $MAX_AGE h, so the backup is current"
fi
if [ -n "$MAX_AGE" ] && [ "$STATE" != current ]; then
  log "restore test NOT CURRENT: the restore works, but $WHY"
  exit 3
fi
log "restore test passed"
log "$WHY"
